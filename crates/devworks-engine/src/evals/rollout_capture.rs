//! Engine orchestration for training-grade multi-turn rollout capture, pinned `core-llm`
//! prompt-token-ID parity verification, and scope/redaction-checked persistence & export
//! (DW-475 / DW-F23 E3).

pub mod optimized;
use super::{EvalSupervisor, scope};
use crate::{providers::driver::ProviderInvocation, store};
use core_llm::{
    ChatTemplate, JinjaChatTemplate, Message, RenderOptions, Tokenizer,
    qwen4::{Qwen4ChatTemplate, load_tokenizer as load_qwen4_tokenizer},
};
use devworks_core::{
    authority::redact::Redactor,
    context::InvocationContext,
    fingerprint::sha256_hex,
    ports::storage::{StorageError, WriteOptions},
    protocol::{Id, ProjectId, provider::Digest},
    services::{
        evals::rollout_capture::{
            self, BaseModelFamily, EpisodeOutcomeKind, PolicyIdentity, RewardRecord,
            RolloutCaptureError, RolloutEpisode, RolloutInterchangeBundle, RolloutRefusalAudit,
            RolloutTurn, TaskIdentity, TemplateIdentity, ToolReceiptRef,
        },
        usage::accounting::AttemptEnd,
    },
};
use std::{collections::BTreeSet, fmt, path::Path};

/// Existing Qwen renderer contract. Glimmer binds the transformed template and date instead.
/// Change it only when Qwen rendering changes, not with every runtime release.
pub const CORE_LLM_RENDERER_REVISION: &str = "runtime-2026.12.1";
pub const QWEN4_RENDERER_ID: &str = "core-llm::qwen4::Qwen4ChatTemplate";
pub const QWEN38_RENDERER_ID: &str = "core-llm::template::JinjaChatTemplate";

/// Error returned by the engine rollout capture, prompt-parity verification, and export pipeline.
#[derive(Clone, Debug)]
pub enum EngineRolloutCaptureError {
    Storage(StorageError),
    Rollout(RolloutCaptureError),
    RendererInit(String),
    RendererFailure(String),
    FamilyMismatch {
        expected: BaseModelFamily,
        renderer: BaseModelFamily,
    },
    TemplateIdentityMismatch,
    PromptTokenIdMismatch {
        expected_len: usize,
        actual_len: usize,
        first_mismatch_index: usize,
        expected_token: Option<u32>,
        actual_token: Option<u32>,
    },
    PartialAttempt(Option<AttemptEnd>),
    MissingAttemptIdentity,
    MissingSamplerObservation,
    SamplerCaptureRejected(String),
}

impl From<StorageError> for EngineRolloutCaptureError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}

impl From<RolloutCaptureError> for EngineRolloutCaptureError {
    fn from(value: RolloutCaptureError) -> Self {
        Self::Rollout(value)
    }
}

impl fmt::Display for EngineRolloutCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Rollout(e) => write!(f, "{e}"),
            Self::RendererInit(msg) => write!(f, "core-llm renderer initialization failed: {msg}"),
            Self::RendererFailure(msg) => write!(f, "core-llm prompt rendering failed: {msg}"),
            Self::FamilyMismatch { expected, renderer } => write!(
                f,
                "policy base_family {} != core-llm verifier family {}",
                expected.as_str(),
                renderer.as_str()
            ),
            Self::TemplateIdentityMismatch => {
                write!(
                    f,
                    "policy template identity does not match pinned core-llm renderer"
                )
            }
            Self::PromptTokenIdMismatch {
                expected_len,
                actual_len,
                first_mismatch_index,
                expected_token,
                actual_token,
            } => write!(
                f,
                "captured prompt_token_ids (len={actual_len}) != core-llm rendered prompt_token_ids (len={expected_len}) at index {first_mismatch_index} (expected={expected_token:?}, actual={actual_token:?})"
            ),
            Self::PartialAttempt(outcome) => {
                write!(
                    f,
                    "cannot capture non-completed inference attempt: {outcome:?}"
                )
            }
            Self::MissingAttemptIdentity => {
                write!(
                    f,
                    "provider invocation missing attempt_id or native binding"
                )
            }
            Self::MissingSamplerObservation => {
                write!(
                    f,
                    "provider invocation carried no serving-boundary sampler observation"
                )
            }
            Self::SamplerCaptureRejected(reason) => {
                write!(f, "serving-boundary sampler capture rejected: {reason}")
            }
        }
    }
}

impl std::error::Error for EngineRolloutCaptureError {}

enum PinnedRendererKind {
    Qwen4 { template: Qwen4ChatTemplate },
    Qwen38 { template: JinjaChatTemplate },
    Glimmer { template: core_llm::glimmer::Chat },
}

/// Tensor-free prompt parity against the pinned Qwen and Glimmer renderers.
pub struct CoreLlmPromptVerifier {
    family: BaseModelFamily,
    tokenizer: Tokenizer,
    kind: PinnedRendererKind,
    template_identity: TemplateIdentity,
}

impl CoreLlmPromptVerifier {
    /// Construct a Qwen 4 (`qwen4_moe`) verifier from an in-memory `tokenizer.json` string using
    /// `core_llm::qwen4::Qwen4ChatTemplate` (zero model weights loaded).
    pub fn for_qwen4_json(
        tokenizer_json: &str,
        temporal_patch_size: usize,
    ) -> Result<Self, EngineRolloutCaptureError> {
        let tokenizer = Tokenizer::from_json(tokenizer_json)
            .map_err(|e| EngineRolloutCaptureError::RendererInit(e.to_string()))?;
        let tokenizer_sha256 = sha256_hex(tokenizer_json.as_bytes());
        let chat_template_sha256 = sha256_hex(
            format!(
                "{QWEN4_RENDERER_ID}@{CORE_LLM_RENDERER_REVISION}:temporal_patch_size={temporal_patch_size}"
            )
            .as_bytes(),
        );
        Ok(Self {
            family: BaseModelFamily::Qwen4Moe,
            tokenizer,
            kind: PinnedRendererKind::Qwen4 {
                template: Qwen4ChatTemplate::new(temporal_patch_size),
            },
            template_identity: TemplateIdentity {
                tokenizer_sha256,
                chat_template_sha256,
                renderer_id: QWEN4_RENDERER_ID.to_owned(),
                renderer_revision: CORE_LLM_RENDERER_REVISION.to_owned(),
            },
        })
    }

    /// Construct a Qwen 4 (`qwen4_moe`) verifier from a snapshot directory via
    /// `core_llm::qwen4::load_tokenizer`.
    pub fn for_qwen4_dir(
        snapshot_dir: &Path,
        temporal_patch_size: usize,
    ) -> Result<Self, EngineRolloutCaptureError> {
        let tokenizer = load_qwen4_tokenizer(snapshot_dir)
            .map_err(|e| EngineRolloutCaptureError::RendererInit(e.to_string()))?;
        let root_tok = snapshot_dir.join("tokenizer.json");
        let tok_path = if root_tok.is_file() {
            root_tok
        } else {
            snapshot_dir.join("tokenizer-compat").join("tokenizer.json")
        };
        let tok_bytes = std::fs::read(&tok_path)
            .map_err(|e| EngineRolloutCaptureError::RendererInit(e.to_string()))?;
        let tokenizer_sha256 = sha256_hex(&tok_bytes);
        let chat_template_sha256 = sha256_hex(
            format!(
                "{QWEN4_RENDERER_ID}@{CORE_LLM_RENDERER_REVISION}:temporal_patch_size={temporal_patch_size}"
            )
            .as_bytes(),
        );
        Ok(Self {
            family: BaseModelFamily::Qwen4Moe,
            tokenizer,
            kind: PinnedRendererKind::Qwen4 {
                template: Qwen4ChatTemplate::new(temporal_patch_size),
            },
            template_identity: TemplateIdentity {
                tokenizer_sha256,
                chat_template_sha256,
                renderer_id: QWEN4_RENDERER_ID.to_owned(),
                renderer_revision: CORE_LLM_RENDERER_REVISION.to_owned(),
            },
        })
    }

    /// Construct a Qwen 3.8 (`qwen38_dense`) verifier from an in-memory `tokenizer.json` and
    /// Jinja `chat_template` string using `core_llm::JinjaChatTemplate` (zero model weights).
    pub fn for_qwen38_json(
        tokenizer_json: &str,
        chat_template_jinja: &str,
    ) -> Result<Self, EngineRolloutCaptureError> {
        let tokenizer = Tokenizer::from_json(tokenizer_json)
            .map_err(|e| EngineRolloutCaptureError::RendererInit(e.to_string()))?;
        let template = JinjaChatTemplate::new(chat_template_jinja);
        let tokenizer_sha256 = sha256_hex(tokenizer_json.as_bytes());
        let chat_template_sha256 = sha256_hex(chat_template_jinja.as_bytes());
        Ok(Self {
            family: BaseModelFamily::Qwen38Dense,
            tokenizer,
            kind: PinnedRendererKind::Qwen38 { template },
            template_identity: TemplateIdentity {
                tokenizer_sha256,
                chat_template_sha256,
                renderer_id: QWEN38_RENDERER_ID.to_owned(),
                renderer_revision: CORE_LLM_RENDERER_REVISION.to_owned(),
            },
        })
    }

    /// Reuse the serving template, with its replay date bound before encoding.
    pub fn for_glimmer_json(
        tokenizer_json: &str,
        identity: &TemplateIdentity,
    ) -> Result<Self, EngineRolloutCaptureError> {
        let date = identity.glimmer_date()?;
        let pinned = core_llm::TemplateIdentity::official_glimmer(date)
            .map_err(|err| EngineRolloutCaptureError::RendererInit(err.to_string()))?;
        if sha256_hex(tokenizer_json.as_bytes()) != pinned.tokenizer_sha256
            || serde_json::to_value(&pinned).ok() != serde_json::to_value(identity).ok()
        {
            return Err(EngineRolloutCaptureError::TemplateIdentityMismatch);
        }
        let template = core_llm::glimmer::Chat::with_date(date)
            .map_err(|err| EngineRolloutCaptureError::RendererInit(err.to_string()))?;
        Ok(Self {
            family: BaseModelFamily::Glimmer,
            tokenizer: Tokenizer::from_json(tokenizer_json)
                .map_err(|err| EngineRolloutCaptureError::RendererInit(err.to_string()))?,
            kind: PinnedRendererKind::Glimmer { template },
            template_identity: identity.clone(),
        })
    }

    pub fn family(&self) -> BaseModelFamily {
        self.family
    }

    pub fn tokenizer(&self) -> &Tokenizer {
        &self.tokenizer
    }

    pub fn template_identity(&self) -> &TemplateIdentity {
        &self.template_identity
    }

    /// Render and encode a multi-turn conversation using the pinned `core-llm` renderer and
    /// `Tokenizer::encode_segments`, returning exact prompt token IDs.
    pub fn render_prompt_token_ids(
        &self,
        messages: &[Message],
        opts: &RenderOptions<'_>,
    ) -> Result<Vec<u32>, EngineRolloutCaptureError> {
        let segments = match &self.kind {
            PinnedRendererKind::Glimmer { template } => {
                if !opts.add_generation_prompt
                    || opts.date_string.is_some()
                    || opts.enable_thinking == Some(false)
                    || opts.preserve_thinking.is_some()
                {
                    return Err(EngineRolloutCaptureError::TemplateIdentityMismatch);
                }
                let mut request = core_llm::TextLlmRequest::new(messages.to_vec(), 1);
                request.reasoning_effort = opts.reasoning_effort;
                request.tools = opts.tools.to_vec();
                return template
                    .encode(&request, &self.tokenizer)
                    .map(|p| p.ids)
                    .map_err(|err| EngineRolloutCaptureError::RendererFailure(err.to_string()));
            }
            PinnedRendererKind::Qwen4 { template } => template.render_segments(messages, opts),
            PinnedRendererKind::Qwen38 { template } => template.render_segments(messages, opts),
        }
        .map_err(|e| EngineRolloutCaptureError::RendererFailure(e.to_string()))?;

        self.tokenizer
            .encode_segments(&segments)
            .map_err(|e| EngineRolloutCaptureError::RendererFailure(e.to_string()))
    }

    /// Verify that serving-boundary captured `prompt_token_ids` match the exact token IDs
    /// produced by the pinned `core-llm` renderer for the same multi-turn prompt.
    pub fn verify_prompt_token_ids(
        &self,
        expected_family: BaseModelFamily,
        messages: &[Message],
        opts: &RenderOptions<'_>,
        captured_prompt_token_ids: &[u32],
    ) -> Result<Vec<u32>, EngineRolloutCaptureError> {
        if self.family != expected_family {
            return Err(EngineRolloutCaptureError::FamilyMismatch {
                expected: expected_family,
                renderer: self.family,
            });
        }
        let expected = self.render_prompt_token_ids(messages, opts)?;
        if captured_prompt_token_ids != expected.as_slice() {
            let first_mismatch_index = expected
                .iter()
                .zip(captured_prompt_token_ids.iter())
                .position(|(a, b)| a != b)
                .unwrap_or_else(|| expected.len().min(captured_prompt_token_ids.len()));
            return Err(EngineRolloutCaptureError::PromptTokenIdMismatch {
                expected_len: expected.len(),
                actual_len: captured_prompt_token_ids.len(),
                first_mismatch_index,
                expected_token: expected.get(first_mismatch_index).copied(),
                actual_token: captured_prompt_token_ids.get(first_mismatch_index).copied(),
            });
        }
        Ok(expected)
    }
}

/// Stateful episode recorder assembling multi-turn `RolloutTurn`s directly from DevWorks
/// serving-boundary [`ProviderInvocation`] results while enforcing `core-llm` prompt-ID parity,
/// monotonic turns & context epochs, single behavior policy, tool receipt links, and reproducible
/// terminal reward binding.
#[derive(Clone, Debug)]
pub struct RolloutEpisodeRecorder {
    episode_id: String,
    attempt_id: String,
    group_id: String,
    retry_index: u32,
    task: TaskIdentity,
    policy: PolicyIdentity,
    turns: Vec<RolloutTurn>,
    seen_attempt_ids: BTreeSet<String>,
    last_context_epoch: Option<u32>,
}

impl RolloutEpisodeRecorder {
    pub fn new(
        episode_id: impl Into<String>,
        attempt_id: impl Into<String>,
        group_id: impl Into<String>,
        retry_index: u32,
        task: TaskIdentity,
        policy: PolicyIdentity,
    ) -> Self {
        let attempt_id = attempt_id.into();
        let mut seen_attempt_ids = BTreeSet::new();
        seen_attempt_ids.insert(attempt_id.clone());
        Self {
            episode_id: episode_id.into(),
            attempt_id,
            group_id: group_id.into(),
            retry_index,
            task,
            policy,
            turns: Vec::new(),
            seen_attempt_ids,
            last_context_epoch: None,
        }
    }

    /// Record one complete turn directly from a DevWorks [`ProviderInvocation`] returned by
    /// `NativeProviders::produce` / `AttemptHost::drive_with_sink`.
    pub fn record_turn_from_provider_invocation(
        &mut self,
        invocation: &ProviderInvocation,
        verifier: &CoreLlmPromptVerifier,
        messages: &[Message],
        render_opts: &RenderOptions<'_>,
        sampled_token_mask: Option<Vec<u8>>,
        tool_receipts: Vec<ToolReceiptRef>,
    ) -> Result<&RolloutTurn, EngineRolloutCaptureError> {
        let result = &invocation.result;
        if !matches!(
            result.outcome,
            Some(AttemptEnd::Completed | AttemptEnd::ToolCallsReady)
        ) {
            return Err(EngineRolloutCaptureError::PartialAttempt(result.outcome));
        }
        if let Some(reason) = &result.sampler_capture_error {
            return Err(EngineRolloutCaptureError::SamplerCaptureRejected(
                reason.clone(),
            ));
        }
        let obs = result
            .sampler_observation
            .as_ref()
            .ok_or(EngineRolloutCaptureError::MissingSamplerObservation)?;
        let attempt_id = result
            .attempt_id
            .as_ref()
            .ok_or(EngineRolloutCaptureError::MissingAttemptIdentity)?
            .0
            .as_str()
            .to_owned();
        let binding = result
            .binding
            .as_ref()
            .ok_or(EngineRolloutCaptureError::MissingAttemptIdentity)?;
        let context_epoch = u32::try_from(binding.context_epoch.get()).map_err(|_| {
            EngineRolloutCaptureError::Rollout(RolloutCaptureError::IntegrityViolation(
                "negative or overflowing context_epoch".into(),
            ))
        })?;

        if &self.policy.template != verifier.template_identity() {
            return Err(EngineRolloutCaptureError::TemplateIdentityMismatch);
        }
        if self.policy.base_family == BaseModelFamily::Glimmer {
            let digest =
                devworks_core::fingerprint::canonical_digest(&serde_json::json!(self.policy))
                    .map_err(|_| EngineRolloutCaptureError::TemplateIdentityMismatch)?;
            if obs.policy_identity_sha256.as_deref() != Some(format!("sha256:{digest}").as_str()) {
                return Err(EngineRolloutCaptureError::TemplateIdentityMismatch);
            }
        }
        if obs.policy_version != self.policy.policy_version {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::MixedPolicyVersion {
                    episode_id: self.episode_id.clone(),
                    turn_index: self.turns.len() as u32,
                    expected: self.policy.policy_version.clone(),
                    actual: obs.policy_version.clone(),
                },
            ));
        }
        if let Some(prev_epoch) = self.last_context_epoch
            && context_epoch < prev_epoch
        {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::RegressedContextEpoch {
                    episode_id: self.episode_id.clone(),
                    turn_index: self.turns.len() as u32,
                    previous: prev_epoch,
                    current: context_epoch,
                },
            ));
        }
        if !self.seen_attempt_ids.insert(attempt_id.clone()) {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::DuplicateAttemptId(attempt_id),
            ));
        }

        // Exact prompt-token-ID parity check against pinned tensor-free core-llm.
        verifier.verify_prompt_token_ids(
            self.policy.base_family,
            messages,
            render_opts,
            &obs.prompt_token_ids,
        )?;

        let turn_index = u32::try_from(self.turns.len()).map_err(|_| {
            EngineRolloutCaptureError::Rollout(RolloutCaptureError::IntegrityViolation(
                "turn_index overflow".into(),
            ))
        })?;
        let turn = RolloutTurn::from_sampler_observation(
            turn_index,
            context_epoch,
            attempt_id,
            obs.clone(),
            sampled_token_mask,
            tool_receipts,
        )?;
        self.last_context_epoch = Some(context_epoch);
        self.turns.push(turn);
        Ok(self.turns.last().expect("just pushed"))
    }

    /// Finalize the recorded episode by binding an independently reproducible terminal
    /// [`RewardRecord`]. Fails closed on empty turns, non-reproducible rewards, non-completed
    /// outcomes, or mismatched grader digests.
    pub fn finalize(
        self,
        reward: RewardRecord,
    ) -> Result<RolloutEpisode, EngineRolloutCaptureError> {
        if self.turns.is_empty() {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::EmptyTurns {
                    episode_id: self.episode_id,
                },
            ));
        }
        if !reward.score.is_finite()
            || !reward.reproducible
            || reward.outcome_kind != EpisodeOutcomeKind::Completed
        {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::PartialOrUnreproducibleReward {
                    episode_id: self.episode_id,
                    reason: format!(
                        "reproducible={} outcome_kind={} score={}",
                        reward.reproducible,
                        reward.outcome_kind.as_str(),
                        reward.score
                    ),
                },
            ));
        }
        if reward.grader_digest != self.task.grader_digest {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::GraderDigestMismatch {
                    episode_id: self.episode_id,
                    task_grader: self.task.grader_digest,
                    reward_grader: reward.grader_digest,
                },
            ));
        }
        Ok(RolloutEpisode {
            episode_id: self.episode_id,
            attempt_id: self.attempt_id,
            group_id: self.group_id,
            retry_index: self.retry_index,
            task: self.task,
            policy: self.policy,
            turns: self.turns,
            reward,
        })
    }
}

impl EvalSupervisor {
    /// Enforce caller and per-project scope (closing TOCTOU windows inside the write tx),
    /// validate and redact-scan a `devworks.rollout_interchange.v1` bundle, and persist either
    /// the immutable bundle (when valid) or ONLY a sanitized content-addressed refusal audit
    /// (when refused).
    pub async fn persist_rollout_bundle(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        bundle_id: Id,
        source_projects: Vec<ProjectId>,
        bundle: RolloutInterchangeBundle,
        redactor: Redactor,
    ) -> Result<RolloutInterchangeBundle, EngineRolloutCaptureError> {
        if bundle_id.as_str().starts_with(optimized::PREFIX)
            || bundle_id
                .as_str()
                .starts_with(super::runs::optimization::training::PREFIX)
        {
            return Err(StorageError::ScopeDenied.into());
        }
        if source_projects.is_empty() {
            return Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::MissingRequiredField("source_projects".into()),
            ));
        }
        let auth_ctx = ctx.clone();
        let auth_owner = owner_project.clone();
        let check_projects = source_projects.clone();

        // Pre-check caller, owner project, and every source project on a read snapshot.
        let digests = [optimized::ImportBinding::from(&bundle)];
        let denied_source = store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &auth_ctx)?;
            scope::project(snapshot, &auth_ctx, &auth_owner)?;
            for project in &check_projects {
                match scope::project(snapshot, &auth_ctx, project) {
                    Ok(()) => {}
                    Err(StorageError::ScopeDenied) => return Ok(Some(project.clone())),
                    Err(other) => return Err(other),
                }
            }
            optimized::verify_imports(snapshot, &auth_ctx, &check_projects, &digests)?;
            Ok(None)
        })
        .await?;

        if denied_source.is_some() {
            let audit = RolloutRefusalAudit::build(
                bundle_id.clone(),
                bundle.split,
                source_projects.clone(),
                "source_project_denied",
                "one or more rollout source projects are denied or archived",
                &redactor,
            )?;
            let write_ctx = ctx.clone();
            let persist_redactor = redactor.clone();
            let audit_owner = owner_project.clone();
            let _ = store::write(&self.store, WriteOptions::host_state(), move |tx| {
                scope::authorize_tx(tx, &write_ctx)?;
                scope::project_tx(tx, &write_ctx, &audit_owner)?;
                rollout_capture::persist_rollout_refusal(
                    tx,
                    &audit_owner,
                    &audit,
                    &persist_redactor,
                )
            })
            .await;
            return Err(EngineRolloutCaptureError::Storage(
                StorageError::ScopeDenied,
            ));
        }

        match rollout_capture::validate_rollout_bundle(&bundle, &redactor) {
            Ok(()) => {
                let write_ctx = ctx.clone();
                let to_persist = bundle.clone();
                let persist_projects = source_projects.clone();
                let persist_redactor = redactor.clone();
                let persist_bundle_id = bundle_id.clone();
                store::write(&self.store, WriteOptions::host_state(), move |tx| {
                    // Close TOCTOU window: re-verify caller, owner project, and every source
                    // project inside the write transaction before committing.
                    scope::authorize_tx(tx, &write_ctx)?;
                    scope::project_tx(tx, &write_ctx, &owner_project)?;
                    for project in &persist_projects {
                        scope::project_tx(tx, &write_ctx, project)?;
                    }
                    optimized::verify_imports_tx(
                        tx,
                        &write_ctx,
                        &persist_projects,
                        &[optimized::ImportBinding::from(&to_persist)],
                    )?;
                    rollout_capture::persist_rollout_bundle(
                        tx,
                        &owner_project,
                        &persist_bundle_id,
                        &persist_projects,
                        &to_persist,
                        &persist_redactor,
                    )
                })
                .await?;
                Ok(bundle)
            }
            Err(err) => {
                let audit = RolloutRefusalAudit::build(
                    bundle_id,
                    bundle.split,
                    source_projects,
                    err.reason_code(),
                    err.to_string(),
                    &redactor,
                )?;
                let write_ctx = ctx.clone();
                let persist_redactor = redactor.clone();
                let persist_result =
                    store::write(&self.store, WriteOptions::host_state(), move |tx| {
                        scope::authorize_tx(tx, &write_ctx)?;
                        scope::project_tx(tx, &write_ctx, &owner_project)?;
                        let _ = rollout_capture::persist_rollout_refusal(
                            tx,
                            &owner_project,
                            &audit,
                            &persist_redactor,
                        );
                        Ok(())
                    })
                    .await;
                if let Err(StorageError::ScopeDenied) = persist_result {
                    return Err(EngineRolloutCaptureError::Storage(
                        StorageError::ScopeDenied,
                    ));
                }
                Err(EngineRolloutCaptureError::Rollout(err))
            }
        }
    }

    /// Load and verify a persisted rollout interchange bundle, enforcing caller authorization
    /// and project scope on `owner_project` AND every recorded source project.
    pub async fn load_rollout_bundle(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        bundle_id: Id,
    ) -> Result<Option<RolloutInterchangeBundle>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(record) =
                rollout_capture::load_rollout_bundle(snapshot.evals(), &owner_project, &bundle_id)?
            else {
                return Ok(None);
            };
            optimized::authorize_load(snapshot, &ctx, &owner_project, &bundle_id)?;
            if !bundle_id.as_str().starts_with(optimized::PREFIX) {
                optimized::verify_imports(
                    snapshot,
                    &ctx,
                    &record.source_projects,
                    &[optimized::ImportBinding::from(&record.bundle)],
                )?;
            }
            for project in &record.source_projects {
                scope::project(snapshot, &ctx, project)?;
            }
            Ok(Some(record.bundle))
        })
        .await
    }

    /// Load and verify a sanitized rollout refusal audit record by `audit_digest`, enforcing
    /// project scope on `owner_project` AND every recorded source project.
    pub async fn load_rollout_refusal(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        bundle_id: Id,
        audit_digest: Digest,
    ) -> Result<Option<RolloutRefusalAudit>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(audit) = rollout_capture::load_rollout_refusal(
                snapshot.evals(),
                &owner_project,
                &bundle_id,
                &audit_digest,
            )?
            else {
                return Ok(None);
            };
            for project in &audit.source_projects {
                scope::project(snapshot, &ctx, project)?;
            }
            Ok(Some(audit))
        })
        .await
    }

    /// Export a persisted rollout bundle as deterministic canonical `devworks.rollout_interchange.v1`
    /// JSON after re-enforcing project scope, fail-closed bundle invariants, and [`Redactor`]
    /// secret scanning.
    pub async fn export_rollout_bundle_json(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        bundle_id: Id,
        redactor: Redactor,
    ) -> Result<Option<String>, EngineRolloutCaptureError> {
        let Some(bundle) = self
            .load_rollout_bundle(ctx, owner_project, bundle_id)
            .await?
        else {
            return Ok(None);
        };
        rollout_capture::validate_rollout_bundle(&bundle, &redactor)?;
        Ok(Some(bundle.canonical_json()?))
    }
}
