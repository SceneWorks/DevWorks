//! Training-grade multi-turn rollout capture and `devworks.rollout_interchange.v1` contract
//! (DW-475 / DW-F23 E3).
//!
//! Produces exact byte-for-byte schema-compatible `devworks.rollout_interchange.v1` bundles for
//! downstream RL/SFT training in `SceneWorks/inference` (`core-llm::training::interchange`),
//! capturing sampler-side prompt token IDs, sampled token IDs, processed log-probabilities,
//! sampling support, behavior-policy/template identity, trainable role loss masks, tool receipts,
//! context epochs, attempt/retry lineage, and independently reproducible episode rewards.
//!
//! Fail-closed invariants:
//! - Refuses `sealed_final` splits unconditionally (never persisted or exported).
//! - Refuses unauthorized, non-derived-authorized, denied/quarantined, or unapproved external/public
//!   destinations.
//! - Refuses partial/cancelled/truncated/filtered turns or non-completed/non-reproducible rewards.
//! - Refuses incoherent trajectories (empty prompts/samples, missing/NaN/Inf/positive logprobs,
//!   mismatched token/logprob/mask lengths, prompt/tool-output positions marked trainable (`1`),
//!   zero trainable tokens, mixed policy versions, non-monotonic turn indices or regressed context
//!   epochs, duplicate attempt IDs or colliding `(group_id, retry_index)`, mismatched grader
//!   digests, or tampered `fixture_digest`).
//! - Scans all fields and JSON keys with [`Redactor`] before persistence or export so secrets never
//!   enter durable storage or training fixtures.

use crate::{
    authority::redact::Redactor,
    fingerprint::{canonical_digest, sha256_hex},
    jcs,
    ports::storage::{EvalEvidence, EvalRead, StorageError, WriteTransaction},
    protocol::{Id, ProjectId, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub mod nano;

pub use super::training_dataset::DatasetSplit;
pub use crate::providers::sampler::{
    RolloutFinishReason, SamplerTurnObservation, SamplingSupport, SamplingSupportKind,
    is_valid_digest_ref, is_valid_sha256_hex,
};

/// Exact interchange schema version shared with `SceneWorks/inference`
/// (`core-llm::training::interchange`).
pub const ROLLOUT_INTERCHANGE_SCHEMA_VERSION: &str = "devworks.rollout_interchange.v1";

/// Storage key under `eval_evidence` for persisted rollout interchange bundles.
pub const ROLLOUT_BUNDLE_EVIDENCE_KEY: &str = "rollout_interchange/bundle";

/// Storage key prefix under `eval_evidence` for sanitized content-addressed refusal audits.
pub const ROLLOUT_REFUSAL_EVIDENCE_PREFIX: &str = "rollout_interchange/refusal";

/// Content-addressed storage key for a rollout capture refusal audit record.
pub fn rollout_refusal_evidence_key(audit_digest: &Digest) -> String {
    format!(
        "{ROLLOUT_REFUSAL_EVIDENCE_PREFIX}/{}",
        audit_digest.as_str()
    )
}

/// Format a 64-character lowercase SHA-256 hex string as a canonical `sha256:<hex>` digest ref.
pub fn format_digest_ref(hex: &str) -> Result<String, RolloutCaptureError> {
    let bare = hex.strip_prefix("sha256:").unwrap_or(hex);
    if !is_valid_sha256_hex(bare) {
        return Err(RolloutCaptureError::InvalidDigest(hex.to_owned()));
    }
    Ok(format!("sha256:{bare}"))
}

/// Compute a `sha256:<64-lowercase-hex>` digest ref for arbitrary bytes.
pub fn sha256_digest_ref(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// Destination class for exported rollout training data (`devworks.rollout_interchange.v1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutDestination {
    LocalNativeTraining,
    ExternalTraining,
    PublicDistribution,
}

impl RolloutDestination {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalNativeTraining => "local_native_training",
            Self::ExternalTraining => "external_training",
            Self::PublicDistribution => "public_distribution",
        }
    }
}

/// Explicit training data permission binding (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataPermissionBinding {
    pub training_authorized: bool,
    pub derived_data_authorized: bool,
    pub destination: RolloutDestination,
    pub external_use_approved: bool,
    pub permission_digest: String,
    pub denied_or_quarantined: bool,
}

/// Tokenizer and chat-template renderer identity (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateIdentity {
    pub tokenizer_sha256: String,
    pub chat_template_sha256: String,
    pub renderer_id: String,
    pub renderer_revision: String,
}

/// Supported base model architecture family (`devworks.rollout_interchange.v1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BaseModelFamily {
    #[serde(rename = "qwen4_moe")]
    Qwen4Moe,
    #[serde(rename = "qwen38_dense")]
    Qwen38Dense,
    #[serde(rename = "nemochonk_nano")]
    NemoChonkNano,
}

impl BaseModelFamily {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qwen4Moe => "qwen4_moe",
            Self::Qwen38Dense => "qwen38_dense",
            Self::NemoChonkNano => "nemochonk_nano",
        }
    }
}

/// Behavior-policy identity pinned on every rollout episode (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyIdentity {
    pub policy_version: String,
    pub base_family: BaseModelFamily,
    pub base_model_repo: String,
    pub base_model_revision: String,
    pub base_config_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adapter_digest: Option<String>,
    pub template: TemplateIdentity,
}

/// Frozen task, suite, grader, harness, and tool-schema identity (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskIdentity {
    pub task_id: String,
    pub case_identity: String,
    pub lineage_id: String,
    pub suite_id: String,
    pub suite_revision: String,
    pub grader_digest: String,
    pub fixture_digest: String,
    pub repo_state_digest: String,
    pub harness_revision: String,
    pub role_digest: String,
    pub tool_schema_digest: String,
}

/// Reference to a broker-executed tool receipt linked to a rollout turn
/// (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolReceiptRef {
    pub call_id: String,
    pub tool_name: String,
    pub receipt_digest: String,
    pub outcome: String,
}

/// One complete policy-sampled serving turn linked to its attempt, context epoch, tool receipts,
/// exact token IDs, processed logprobs, sampling support, and trainable role mask
/// (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutTurn {
    pub turn_index: u32,
    pub context_epoch: u32,
    pub attempt_id: String,
    pub policy_version: String,
    pub prompt_token_ids: Vec<u32>,
    pub sampled_token_ids: Vec<u32>,
    pub processed_logprobs: Vec<f32>,
    pub sampling_support: SamplingSupport,
    pub action_mask: Vec<u8>,
    pub tool_receipts: Vec<ToolReceiptRef>,
    pub finish_reason: RolloutFinishReason,
}

impl RolloutTurn {
    /// Build a validated [`RolloutTurn`] from a serving-boundary [`SamplerTurnObservation`],
    /// masking every prompt/tool-output/harness token as `0` and every policy-sampled token as
    /// `1` (or applying an optional per-sampled-token mask override that still guarantees at least
    /// one trainable `1` token and values strictly in `{0, 1}`).
    pub fn from_sampler_observation(
        turn_index: u32,
        context_epoch: u32,
        attempt_id: String,
        observation: SamplerTurnObservation,
        sampled_token_mask: Option<Vec<u8>>,
        tool_receipts: Vec<ToolReceiptRef>,
    ) -> Result<Self, RolloutCaptureError> {
        let prompt_len = observation.prompt_token_ids.len();
        let sampled_len = observation.sampled_token_ids.len();
        let mut action_mask = Vec::with_capacity(prompt_len.saturating_add(sampled_len));
        action_mask.resize(prompt_len, 0u8);
        match sampled_token_mask {
            Some(mask) => {
                if mask.len() != sampled_len {
                    return Err(RolloutCaptureError::ActionMaskLengthMismatch {
                        expected: prompt_len.saturating_add(sampled_len),
                        actual: prompt_len.saturating_add(mask.len()),
                    });
                }
                action_mask.extend_from_slice(&mask);
            }
            None => {
                action_mask.resize(prompt_len.saturating_add(sampled_len), 1u8);
            }
        }
        let turn = Self {
            turn_index,
            context_epoch,
            attempt_id,
            policy_version: observation.policy_version,
            prompt_token_ids: observation.prompt_token_ids,
            sampled_token_ids: observation.sampled_token_ids,
            processed_logprobs: observation.processed_logprobs,
            sampling_support: observation.sampling_support,
            action_mask,
            tool_receipts,
            finish_reason: observation.finish_reason,
        };
        validate_rollout_turn(&turn, &turn.policy_version)?;
        Ok(turn)
    }
}

/// Terminal episode outcome classification (`devworks.rollout_interchange.v1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EpisodeOutcomeKind {
    Completed,
    BudgetExhausted,
    Cancelled,
    InfrastructureFailure,
    Contaminated,
}

impl EpisodeOutcomeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Cancelled => "cancelled",
            Self::InfrastructureFailure => "infrastructure_failure",
            Self::Contaminated => "contaminated",
        }
    }
}

/// Independently reproducible episode reward record (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RewardRecord {
    pub score: f64,
    pub passed: bool,
    pub grader_digest: String,
    pub evidence_digest: String,
    pub reproducible: bool,
    pub outcome_kind: EpisodeOutcomeKind,
}

/// One complete multi-turn rollout episode (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutEpisode {
    pub episode_id: String,
    pub attempt_id: String,
    pub group_id: String,
    pub retry_index: u32,
    pub task: TaskIdentity,
    pub policy: PolicyIdentity,
    pub turns: Vec<RolloutTurn>,
    pub reward: RewardRecord,
}

/// Versioned immutable scored training rollout interchange bundle
/// (`devworks.rollout_interchange.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutInterchangeBundle {
    pub schema_version: String,
    pub producer_repo: String,
    pub producer_revision: String,
    pub dataset_manifest_digest: String,
    pub fixture_digest: String,
    pub split: DatasetSplit,
    pub permissions: DataPermissionBinding,
    pub episodes: Vec<RolloutEpisode>,
}

impl RolloutInterchangeBundle {
    /// Deterministic RFC 8785 (JCS) canonical JSON serialization of this bundle.
    pub fn canonical_json(&self) -> Result<String, RolloutCaptureError> {
        let value = serde_json::to_value(self)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&value)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))
    }

    /// Recompute the expected deterministic `fixture_digest` (`sha256:<64-hex>`) over all bundle
    /// fields excluding `fixture_digest` itself.
    pub fn compute_fixture_digest(&self) -> Result<String, RolloutCaptureError> {
        compute_bundle_fixture_digest(self)
    }

    /// Verify that `self.fixture_digest` matches the recomputed canonical fixture digest.
    pub fn verify_fixture_digest(&self) -> Result<(), RolloutCaptureError> {
        let expected = self.compute_fixture_digest()?;
        if self.fixture_digest != expected {
            return Err(RolloutCaptureError::FixtureDigestMismatch {
                expected,
                actual: self.fixture_digest.clone(),
            });
        }
        Ok(())
    }
}

/// Durable storage wrapper retaining per-bundle `source_projects` alongside the immutable
/// `RolloutInterchangeBundle` so read/export paths enforce project scope on every source project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredRolloutBundleRecord {
    pub bundle_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub bundle: RolloutInterchangeBundle,
}

/// Sanitized content-addressed refusal audit record persisted when rollout capture or export is
/// refused. Contains no secret bytes, no `sealed_final` payloads, and no denied project data.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutRefusalAudit {
    pub schema_version: String,
    pub bundle_id: Id,
    pub split: DatasetSplit,
    pub source_projects: Vec<ProjectId>,
    pub reason_code: String,
    pub reason_summary: String,
    pub audit_digest: Digest,
}

impl RolloutRefusalAudit {
    pub fn build(
        bundle_id: Id,
        split: DatasetSplit,
        mut source_projects: Vec<ProjectId>,
        reason_code: impl Into<String>,
        reason_summary: impl Into<String>,
        redactor: &Redactor,
    ) -> Result<Self, RolloutCaptureError> {
        source_projects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        source_projects.dedup();
        let reason_code = redactor.redact_text(&reason_code.into());
        let reason_summary = redactor.redact_text(&reason_summary.into());
        let payload = json!({
            "schema_version": ROLLOUT_INTERCHANGE_SCHEMA_VERSION,
            "bundle_id": bundle_id,
            "split": split,
            "source_projects": source_projects,
            "reason_code": reason_code,
            "reason_summary": reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))?;
        let audit_digest = Digest::try_from(hex)
            .map_err(|e| RolloutCaptureError::IntegrityViolation(e.to_owned()))?;
        Ok(Self {
            schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
            bundle_id,
            split,
            source_projects,
            reason_code,
            reason_summary,
            audit_digest,
        })
    }

    pub fn canonical_json(&self) -> Result<String, RolloutCaptureError> {
        let value = serde_json::to_value(self)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&value)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))
    }

    pub fn verify_digest(&self) -> Result<(), RolloutCaptureError> {
        let payload = json!({
            "schema_version": self.schema_version,
            "bundle_id": self.bundle_id,
            "split": self.split,
            "source_projects": self.source_projects,
            "reason_code": self.reason_code,
            "reason_summary": self.reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))?;
        if self.audit_digest.as_str() != hex {
            return Err(RolloutCaptureError::IntegrityViolation(
                "rollout refusal audit digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Fail-closed validation and capture errors for `devworks.rollout_interchange.v1`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RolloutCaptureError {
    UnsupportedSchemaVersion(String),
    SealedSplitForbidden,
    UnauthorizedPermissions(String),
    EmptyEpisodes,
    EmptyTurns {
        episode_id: String,
    },
    DuplicateEpisodeId(String),
    DuplicateAttemptId(String),
    DuplicateGroupRetry {
        group_id: String,
        retry_index: u32,
    },
    InconsistentGroupTask {
        group_id: String,
        expected_task_id: String,
        actual_task_id: String,
    },
    InconsistentGroupPolicy {
        group_id: String,
        expected_policy_version: String,
        actual_policy_version: String,
    },
    NonMonotonicTurnIndex {
        episode_id: String,
        previous: u32,
        current: u32,
    },
    RegressedContextEpoch {
        episode_id: String,
        turn_index: u32,
        previous: u32,
        current: u32,
    },
    MixedPolicyVersion {
        episode_id: String,
        turn_index: u32,
        expected: String,
        actual: String,
    },
    EmptyPromptTokenIds {
        turn_index: u32,
    },
    EmptySampledTokenIds {
        turn_index: u32,
    },
    LogprobLengthMismatch {
        turn_index: u32,
        sampled_len: usize,
        logprobs_len: usize,
    },
    InvalidLogprob {
        turn_index: u32,
        token_offset: usize,
        reason: String,
    },
    InvalidSamplingSupport {
        turn_index: u32,
        reason: String,
    },
    ActionMaskLengthMismatch {
        expected: usize,
        actual: usize,
    },
    PromptTokenMarkedTrainable {
        turn_index: u32,
        position: usize,
    },
    InvalidActionMaskValue {
        turn_index: u32,
        position: usize,
        value: u8,
    },
    NoTrainableTokens {
        turn_index: u32,
    },
    PartialOrNonTrainableTurn {
        turn_index: u32,
        finish_reason: RolloutFinishReason,
    },
    DuplicateToolCallId {
        turn_index: u32,
        call_id: String,
    },
    PartialOrUnreproducibleReward {
        episode_id: String,
        reason: String,
    },
    GraderDigestMismatch {
        episode_id: String,
        task_grader: String,
        reward_grader: String,
    },
    MissingRequiredField(String),
    InvalidDigest(String),
    FixtureDigestMismatch {
        expected: String,
        actual: String,
    },
    SecretDetected,
    CanonicalizationFailed(String),
    IntegrityViolation(String),
}

impl RolloutCaptureError {
    /// Stable machine-readable code used in sanitized refusal audit records.
    pub const fn reason_code(&self) -> &'static str {
        match self {
            Self::UnsupportedSchemaVersion(_) => "unsupported_schema_version",
            Self::SealedSplitForbidden => "sealed_split_forbidden",
            Self::UnauthorizedPermissions(_) => "unauthorized_permissions",
            Self::EmptyEpisodes => "empty_episodes",
            Self::EmptyTurns { .. } => "empty_turns",
            Self::DuplicateEpisodeId(_) => "duplicate_episode_id",
            Self::DuplicateAttemptId(_) => "duplicate_attempt_id",
            Self::DuplicateGroupRetry { .. } => "duplicate_group_retry",
            Self::InconsistentGroupTask { .. } => "inconsistent_group_task",
            Self::InconsistentGroupPolicy { .. } => "inconsistent_group_policy",
            Self::NonMonotonicTurnIndex { .. } => "non_monotonic_turn_index",
            Self::RegressedContextEpoch { .. } => "regressed_context_epoch",
            Self::MixedPolicyVersion { .. } => "mixed_policy_version",
            Self::EmptyPromptTokenIds { .. } => "empty_prompt_token_ids",
            Self::EmptySampledTokenIds { .. } => "empty_sampled_token_ids",
            Self::LogprobLengthMismatch { .. } => "logprob_length_mismatch",
            Self::InvalidLogprob { .. } => "invalid_logprob",
            Self::InvalidSamplingSupport { .. } => "invalid_sampling_support",
            Self::ActionMaskLengthMismatch { .. } => "action_mask_length_mismatch",
            Self::PromptTokenMarkedTrainable { .. } => "prompt_token_marked_trainable",
            Self::InvalidActionMaskValue { .. } => "invalid_action_mask_value",
            Self::NoTrainableTokens { .. } => "no_trainable_tokens",
            Self::PartialOrNonTrainableTurn { .. } => "partial_or_non_trainable_turn",
            Self::DuplicateToolCallId { .. } => "duplicate_tool_call_id",
            Self::PartialOrUnreproducibleReward { .. } => "partial_or_unreproducible_reward",
            Self::GraderDigestMismatch { .. } => "grader_digest_mismatch",
            Self::MissingRequiredField(_) => "missing_required_field",
            Self::InvalidDigest(_) => "invalid_digest",
            Self::FixtureDigestMismatch { .. } => "fixture_digest_mismatch",
            Self::SecretDetected => "secret_detected",
            Self::CanonicalizationFailed(_) => "canonicalization_failed",
            Self::IntegrityViolation(_) => "integrity_violation",
        }
    }
}

impl fmt::Display for RolloutCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion(v) => {
                write!(f, "unsupported rollout interchange schema_version: {v}")
            }
            Self::SealedSplitForbidden => {
                write!(
                    f,
                    "sealed_final split is strictly forbidden from rollout capture and export"
                )
            }
            Self::UnauthorizedPermissions(reason) => {
                write!(f, "unauthorized rollout training permissions: {reason}")
            }
            Self::EmptyEpisodes => write!(f, "rollout bundle contains no episodes"),
            Self::EmptyTurns { episode_id } => {
                write!(f, "episode {episode_id} contains no turns")
            }
            Self::DuplicateEpisodeId(id) => write!(f, "duplicate episode_id: {id}"),
            Self::DuplicateAttemptId(id) => write!(f, "duplicate attempt_id: {id}"),
            Self::DuplicateGroupRetry {
                group_id,
                retry_index,
            } => write!(f, "duplicate retry_index {retry_index} in group {group_id}"),
            Self::InconsistentGroupTask {
                group_id,
                expected_task_id,
                actual_task_id,
            } => write!(
                f,
                "group {group_id} mixes task identities ({expected_task_id} vs {actual_task_id})"
            ),
            Self::InconsistentGroupPolicy {
                group_id,
                expected_policy_version,
                actual_policy_version,
            } => write!(
                f,
                "group {group_id} mixes policy identities ({expected_policy_version} vs {actual_policy_version})"
            ),
            Self::NonMonotonicTurnIndex {
                episode_id,
                previous,
                current,
            } => write!(
                f,
                "episode {episode_id} turn_index is not strictly increasing ({previous} -> {current})"
            ),
            Self::RegressedContextEpoch {
                episode_id,
                turn_index,
                previous,
                current,
            } => write!(
                f,
                "episode {episode_id} turn {turn_index} context_epoch regressed ({previous} -> {current})"
            ),
            Self::MixedPolicyVersion {
                episode_id,
                turn_index,
                expected,
                actual,
            } => write!(
                f,
                "episode {episode_id} turn {turn_index} policy_version {actual} != episode policy {expected}"
            ),
            Self::EmptyPromptTokenIds { turn_index } => {
                write!(f, "turn {turn_index} has empty prompt_token_ids")
            }
            Self::EmptySampledTokenIds { turn_index } => {
                write!(f, "turn {turn_index} has empty sampled_token_ids")
            }
            Self::LogprobLengthMismatch {
                turn_index,
                sampled_len,
                logprobs_len,
            } => write!(
                f,
                "turn {turn_index} sampled_token_ids length ({sampled_len}) != processed_logprobs length ({logprobs_len})"
            ),
            Self::InvalidLogprob {
                turn_index,
                token_offset,
                reason,
            } => write!(
                f,
                "turn {turn_index} processed_logprobs[{token_offset}] invalid: {reason}"
            ),
            Self::InvalidSamplingSupport { turn_index, reason } => {
                write!(f, "turn {turn_index} invalid sampling_support: {reason}")
            }
            Self::ActionMaskLengthMismatch { expected, actual } => write!(
                f,
                "action_mask length ({actual}) != prompt_len + sampled_len ({expected})"
            ),
            Self::PromptTokenMarkedTrainable {
                turn_index,
                position,
            } => write!(
                f,
                "turn {turn_index} marks prompt/tool-output token at index {position} as trainable"
            ),
            Self::InvalidActionMaskValue {
                turn_index,
                position,
                value,
            } => write!(
                f,
                "turn {turn_index} action_mask[{position}] has invalid value {value} (must be 0 or 1)"
            ),
            Self::NoTrainableTokens { turn_index } => {
                write!(
                    f,
                    "turn {turn_index} has zero trainable tokens in action_mask"
                )
            }
            Self::PartialOrNonTrainableTurn {
                turn_index,
                finish_reason,
            } => write!(
                f,
                "turn {turn_index} has non-trainable finish_reason {:?}",
                finish_reason
            ),
            Self::DuplicateToolCallId {
                turn_index,
                call_id,
            } => write!(f, "turn {turn_index} has duplicate tool call_id: {call_id}"),
            Self::PartialOrUnreproducibleReward { episode_id, reason } => {
                write!(f, "episode {episode_id} reward refused: {reason}")
            }
            Self::GraderDigestMismatch {
                episode_id,
                task_grader,
                reward_grader,
            } => write!(
                f,
                "episode {episode_id} reward grader_digest ({reward_grader}) != task grader_digest ({task_grader})"
            ),
            Self::MissingRequiredField(field) => write!(f, "missing required field: {field}"),
            Self::InvalidDigest(value) => write!(f, "invalid sha256 digest: {value}"),
            Self::FixtureDigestMismatch { expected, actual } => write!(
                f,
                "fixture_digest mismatch: expected {expected}, got {actual}"
            ),
            Self::SecretDetected => {
                write!(f, "secret or credential pattern detected in rollout bundle")
            }
            Self::CanonicalizationFailed(msg) => write!(f, "canonical JSON failed: {msg}"),
            Self::IntegrityViolation(msg) => write!(f, "rollout integrity violation: {msg}"),
        }
    }
}

impl std::error::Error for RolloutCaptureError {}

/// Compute the deterministic `sha256:<64-lowercase-hex>` fixture digest over all fields of a
/// [`RolloutInterchangeBundle`] except `fixture_digest` itself.
pub fn compute_bundle_fixture_digest(
    bundle: &RolloutInterchangeBundle,
) -> Result<String, RolloutCaptureError> {
    let payload = json!({
        "schema_version": &bundle.schema_version,
        "producer_repo": &bundle.producer_repo,
        "producer_revision": &bundle.producer_revision,
        "dataset_manifest_digest": &bundle.dataset_manifest_digest,
        "split": &bundle.split,
        "permissions": &bundle.permissions,
        "episodes": &bundle.episodes,
    });
    let hex = canonical_digest(&payload)
        .map_err(|e| RolloutCaptureError::CanonicalizationFailed(e.to_string()))?;
    Ok(format!("sha256:{hex}"))
}

/// Deterministically order episodes by `(group_id, retry_index, episode_id)`, validate all
/// invariants, compute and bind `fixture_digest`, and run [`Redactor`] secret scanning.
pub fn seal_rollout_bundle(
    mut bundle: RolloutInterchangeBundle,
    redactor: &Redactor,
) -> Result<RolloutInterchangeBundle, RolloutCaptureError> {
    bundle.schema_version = ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned();
    bundle.episodes.sort_by(|a, b| {
        a.group_id
            .cmp(&b.group_id)
            .then_with(|| a.retry_index.cmp(&b.retry_index))
            .then_with(|| a.episode_id.cmp(&b.episode_id))
    });
    validate_rollout_bundle_contents(&bundle)?;
    bundle.fixture_digest = compute_bundle_fixture_digest(&bundle)?;
    let canonical = bundle.canonical_json()?;
    assert_canonical_redaction_clean(&canonical, redactor)?;
    Ok(bundle)
}

/// Validate a single [`RolloutTurn`] against all training-grade invariants.
pub fn validate_rollout_turn(
    turn: &RolloutTurn,
    expected_policy_version: &str,
) -> Result<(), RolloutCaptureError> {
    require_non_empty(&turn.attempt_id, "turn.attempt_id")?;
    require_non_empty(&turn.policy_version, "turn.policy_version")?;
    if turn.policy_version != expected_policy_version {
        return Err(RolloutCaptureError::MixedPolicyVersion {
            episode_id: String::new(),
            turn_index: turn.turn_index,
            expected: expected_policy_version.to_owned(),
            actual: turn.policy_version.clone(),
        });
    }
    if turn.finish_reason != RolloutFinishReason::Stop {
        return Err(RolloutCaptureError::PartialOrNonTrainableTurn {
            turn_index: turn.turn_index,
            finish_reason: turn.finish_reason,
        });
    }
    if turn.prompt_token_ids.is_empty() {
        return Err(RolloutCaptureError::EmptyPromptTokenIds {
            turn_index: turn.turn_index,
        });
    }
    if turn.sampled_token_ids.is_empty() {
        return Err(RolloutCaptureError::EmptySampledTokenIds {
            turn_index: turn.turn_index,
        });
    }
    if turn.sampled_token_ids.len() != turn.processed_logprobs.len() {
        return Err(RolloutCaptureError::LogprobLengthMismatch {
            turn_index: turn.turn_index,
            sampled_len: turn.sampled_token_ids.len(),
            logprobs_len: turn.processed_logprobs.len(),
        });
    }
    for (offset, &lp) in turn.processed_logprobs.iter().enumerate() {
        if !lp.is_finite() || lp > 0.0 {
            return Err(RolloutCaptureError::InvalidLogprob {
                turn_index: turn.turn_index,
                token_offset: offset,
                reason: format!("logprob {lp} must be finite and <= 0.0"),
            });
        }
    }
    turn.sampling_support
        .validate()
        .map_err(|e| RolloutCaptureError::InvalidSamplingSupport {
            turn_index: turn.turn_index,
            reason: e.to_string(),
        })?;
    let prompt_len = turn.prompt_token_ids.len();
    let expected_mask_len = prompt_len
        .checked_add(turn.sampled_token_ids.len())
        .ok_or_else(|| RolloutCaptureError::IntegrityViolation("token count overflow".into()))?;
    if turn.action_mask.len() != expected_mask_len {
        return Err(RolloutCaptureError::ActionMaskLengthMismatch {
            expected: expected_mask_len,
            actual: turn.action_mask.len(),
        });
    }
    for (pos, &m) in turn.action_mask[..prompt_len].iter().enumerate() {
        if m != 0 {
            return Err(RolloutCaptureError::PromptTokenMarkedTrainable {
                turn_index: turn.turn_index,
                position: pos,
            });
        }
    }
    let mut trainable_count = 0usize;
    for (offset, &m) in turn.action_mask[prompt_len..].iter().enumerate() {
        match m {
            0 => {}
            1 => trainable_count += 1,
            other => {
                return Err(RolloutCaptureError::InvalidActionMaskValue {
                    turn_index: turn.turn_index,
                    position: prompt_len + offset,
                    value: other,
                });
            }
        }
    }
    if trainable_count == 0 {
        return Err(RolloutCaptureError::NoTrainableTokens {
            turn_index: turn.turn_index,
        });
    }
    let mut seen_call_ids = BTreeSet::new();
    for receipt in &turn.tool_receipts {
        require_non_empty(&receipt.call_id, "tool_receipt.call_id")?;
        require_non_empty(&receipt.tool_name, "tool_receipt.tool_name")?;
        require_non_empty(&receipt.outcome, "tool_receipt.outcome")?;
        require_digest_ref(&receipt.receipt_digest)?;
        if !seen_call_ids.insert(receipt.call_id.as_str()) {
            return Err(RolloutCaptureError::DuplicateToolCallId {
                turn_index: turn.turn_index,
                call_id: receipt.call_id.clone(),
            });
        }
    }
    Ok(())
}

/// Validate a complete [`RolloutInterchangeBundle`] fail-closed across schema, permissions,
/// split isolation, episode/turn/mask/logprob/reward coherence, `fixture_digest`, and secret
/// scanning.
pub fn validate_rollout_bundle(
    bundle: &RolloutInterchangeBundle,
    redactor: &Redactor,
) -> Result<(), RolloutCaptureError> {
    validate_rollout_bundle_contents(bundle)?;
    require_digest_ref(&bundle.fixture_digest)?;
    bundle.verify_fixture_digest()?;
    let canonical = bundle.canonical_json()?;
    assert_canonical_redaction_clean(&canonical, redactor)?;
    Ok(())
}

fn validate_rollout_bundle_contents(
    bundle: &RolloutInterchangeBundle,
) -> Result<(), RolloutCaptureError> {
    if bundle.schema_version != ROLLOUT_INTERCHANGE_SCHEMA_VERSION {
        return Err(RolloutCaptureError::UnsupportedSchemaVersion(
            bundle.schema_version.clone(),
        ));
    }
    if bundle.split.is_sealed() {
        return Err(RolloutCaptureError::SealedSplitForbidden);
    }
    require_non_empty(&bundle.producer_repo, "producer_repo")?;
    require_non_empty(&bundle.producer_revision, "producer_revision")?;
    require_digest_ref(&bundle.dataset_manifest_digest)?;

    validate_permissions(&bundle.permissions)?;
    if bundle
        .episodes
        .iter()
        .any(|ep| ep.policy.base_family == BaseModelFamily::NemoChonkNano)
        && (bundle.split != DatasetSplit::Training
            || bundle.permissions.destination != RolloutDestination::LocalNativeTraining
            || bundle
                .episodes
                .iter()
                .any(|ep| ep.policy != bundle.episodes[0].policy))
    {
        return Err(RolloutCaptureError::IntegrityViolation(
            "Nano requires one active local training policy".into(),
        ));
    }

    if bundle.episodes.is_empty() {
        return Err(RolloutCaptureError::EmptyEpisodes);
    }

    let mut identities = RolloutIdentityTracker::default();
    let mut group_identities: BTreeMap<&str, (&TaskIdentity, &PolicyIdentity)> = BTreeMap::new();

    for episode in &bundle.episodes {
        validate_episode(episode, &mut identities, &mut group_identities)?;
    }

    Ok(())
}

/// Shared bundle-wide and cross-bundle uniqueness tracker for rollout episode, attempt, and
/// per-group retry identities. Reused by both [`validate_rollout_bundle`] and
/// [`super::training_pilot::probe_and_build_grpo_batch`] so duplicate trajectories cannot enter
/// multiple groups or optimizer steps.
#[derive(Debug, Default)]
pub(crate) struct RolloutIdentityTracker<'a> {
    seen_episode_ids: BTreeSet<&'a str>,
    seen_attempt_ids: BTreeSet<&'a str>,
    seen_group_retries: BTreeSet<(&'a str, u32)>,
}

impl<'a> RolloutIdentityTracker<'a> {
    pub(crate) fn record_episode_strict(
        &mut self,
        episode: &'a RolloutEpisode,
    ) -> Result<(), RolloutCaptureError> {
        require_non_empty(&episode.episode_id, "episode.episode_id")?;
        require_non_empty(&episode.attempt_id, "episode.attempt_id")?;
        require_non_empty(&episode.group_id, "episode.group_id")?;
        self.record_episode_id(episode.episode_id.as_str())?;
        self.record_attempt_id(episode.attempt_id.as_str())?;
        self.record_group_retry(episode.group_id.as_str(), episode.retry_index)?;
        Ok(())
    }

    /// Enforce unique non-empty `episode_id`, `episode.attempt_id`, and `turn.attempt_id` across
    /// all groups and supplied bundles without overriding per-group missing-identity diagnostics.
    pub(crate) fn record_episode_and_turn_identities(
        &mut self,
        episode: &'a RolloutEpisode,
    ) -> Result<(), RolloutCaptureError> {
        let eid = episode.episode_id.trim();
        if !eid.is_empty() {
            self.record_episode_id(eid)?;
        }
        let aid = episode.attempt_id.trim();
        if !aid.is_empty() {
            self.record_attempt_id(aid)?;
        }
        for turn in &episode.turns {
            let t_aid = turn.attempt_id.trim();
            if !t_aid.is_empty() {
                self.record_attempt_id(t_aid)?;
            }
        }
        Ok(())
    }

    pub(crate) fn record_episode_id(
        &mut self,
        episode_id: &'a str,
    ) -> Result<(), RolloutCaptureError> {
        if !self.seen_episode_ids.insert(episode_id) {
            return Err(RolloutCaptureError::DuplicateEpisodeId(
                episode_id.to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn record_attempt_id(
        &mut self,
        attempt_id: &'a str,
    ) -> Result<(), RolloutCaptureError> {
        if !self.seen_attempt_ids.insert(attempt_id) {
            return Err(RolloutCaptureError::DuplicateAttemptId(
                attempt_id.to_owned(),
            ));
        }
        Ok(())
    }

    pub(crate) fn record_group_retry(
        &mut self,
        group_id: &'a str,
        retry_index: u32,
    ) -> Result<(), RolloutCaptureError> {
        if !self.seen_group_retries.insert((group_id, retry_index)) {
            return Err(RolloutCaptureError::DuplicateGroupRetry {
                group_id: group_id.to_owned(),
                retry_index,
            });
        }
        Ok(())
    }
}

fn validate_permissions(permissions: &DataPermissionBinding) -> Result<(), RolloutCaptureError> {
    if permissions.denied_or_quarantined {
        return Err(RolloutCaptureError::UnauthorizedPermissions(
            "data is marked denied_or_quarantined".into(),
        ));
    }
    if !permissions.training_authorized {
        return Err(RolloutCaptureError::UnauthorizedPermissions(
            "training_authorized is false".into(),
        ));
    }
    if !permissions.derived_data_authorized {
        return Err(RolloutCaptureError::UnauthorizedPermissions(
            "derived_data_authorized is false".into(),
        ));
    }
    if matches!(
        permissions.destination,
        RolloutDestination::ExternalTraining | RolloutDestination::PublicDistribution
    ) && !permissions.external_use_approved
    {
        return Err(RolloutCaptureError::UnauthorizedPermissions(format!(
            "destination {} requires explicit external_use_approved=true",
            permissions.destination.as_str()
        )));
    }
    require_digest_ref(&permissions.permission_digest)?;
    Ok(())
}

fn validate_episode<'a>(
    episode: &'a RolloutEpisode,
    identities: &mut RolloutIdentityTracker<'a>,
    group_identities: &mut BTreeMap<&'a str, (&'a TaskIdentity, &'a PolicyIdentity)>,
) -> Result<(), RolloutCaptureError> {
    identities.record_episode_strict(episode)?;

    validate_task_identity(&episode.task)?;
    validate_policy_identity(&episode.policy)?;
    validate_reward(&episode.episode_id, &episode.task, &episode.reward)?;

    if let Some(&(expected_task, expected_policy)) = group_identities.get(episode.group_id.as_str())
    {
        if expected_task != &episode.task {
            return Err(RolloutCaptureError::InconsistentGroupTask {
                group_id: episode.group_id.clone(),
                expected_task_id: expected_task.task_id.clone(),
                actual_task_id: episode.task.task_id.clone(),
            });
        }
        if expected_policy != &episode.policy {
            return Err(RolloutCaptureError::InconsistentGroupPolicy {
                group_id: episode.group_id.clone(),
                expected_policy_version: expected_policy.policy_version.clone(),
                actual_policy_version: episode.policy.policy_version.clone(),
            });
        }
    } else {
        group_identities.insert(episode.group_id.as_str(), (&episode.task, &episode.policy));
    }

    if episode.turns.is_empty() {
        return Err(RolloutCaptureError::EmptyTurns {
            episode_id: episode.episode_id.clone(),
        });
    }

    let mut prev_turn_index: Option<u32> = None;
    let mut prev_context_epoch: Option<u32> = None;
    for turn in &episode.turns {
        if let Some(prev) = prev_turn_index
            && turn.turn_index <= prev
        {
            return Err(RolloutCaptureError::NonMonotonicTurnIndex {
                episode_id: episode.episode_id.clone(),
                previous: prev,
                current: turn.turn_index,
            });
        }
        if let Some(prev_epoch) = prev_context_epoch
            && turn.context_epoch < prev_epoch
        {
            return Err(RolloutCaptureError::RegressedContextEpoch {
                episode_id: episode.episode_id.clone(),
                turn_index: turn.turn_index,
                previous: prev_epoch,
                current: turn.context_epoch,
            });
        }
        prev_turn_index = Some(turn.turn_index);
        prev_context_epoch = Some(turn.context_epoch);

        validate_rollout_turn(turn, &episode.policy.policy_version).map_err(|err| match err {
            RolloutCaptureError::MixedPolicyVersion {
                turn_index,
                expected,
                actual,
                ..
            } => RolloutCaptureError::MixedPolicyVersion {
                episode_id: episode.episode_id.clone(),
                turn_index,
                expected,
                actual,
            },
            other => other,
        })?;

        if episode.policy.base_family == BaseModelFamily::NemoChonkNano {
            nano::validate_tokens(turn)?;
        }
        identities.record_attempt_id(turn.attempt_id.as_str())?;
    }
    Ok(())
}

fn validate_task_identity(task: &TaskIdentity) -> Result<(), RolloutCaptureError> {
    require_non_empty(&task.task_id, "task.task_id")?;
    require_non_empty(&task.case_identity, "task.case_identity")?;
    require_non_empty(&task.lineage_id, "task.lineage_id")?;
    require_non_empty(&task.suite_id, "task.suite_id")?;
    require_non_empty(&task.suite_revision, "task.suite_revision")?;
    require_digest_ref(&task.grader_digest)?;
    require_digest_ref(&task.fixture_digest)?;
    require_digest_ref(&task.repo_state_digest)?;
    require_non_empty(&task.harness_revision, "task.harness_revision")?;
    require_digest_ref(&task.role_digest)?;
    require_digest_ref(&task.tool_schema_digest)?;
    Ok(())
}

fn validate_policy_identity(policy: &PolicyIdentity) -> Result<(), RolloutCaptureError> {
    if policy.base_family == BaseModelFamily::NemoChonkNano
        || policy.base_model_repo.eq_ignore_ascii_case(nano::REPO)
        || policy.template.renderer_id == nano::RENDERER_ID
    {
        nano::validate_policy(policy)?;
    }
    require_non_empty(&policy.policy_version, "policy.policy_version")?;
    require_non_empty(&policy.base_model_repo, "policy.base_model_repo")?;
    require_non_empty(&policy.base_model_revision, "policy.base_model_revision")?;
    require_sha256_hex(&policy.base_config_sha256)?;
    if let Some(adapter) = &policy.adapter_digest {
        require_digest_ref(adapter)?;
    }
    require_sha256_hex(&policy.template.tokenizer_sha256)?;
    require_sha256_hex(&policy.template.chat_template_sha256)?;
    require_non_empty(&policy.template.renderer_id, "policy.template.renderer_id")?;
    require_non_empty(
        &policy.template.renderer_revision,
        "policy.template.renderer_revision",
    )?;
    Ok(())
}

fn validate_reward(
    episode_id: &str,
    task: &TaskIdentity,
    reward: &RewardRecord,
) -> Result<(), RolloutCaptureError> {
    if !reward.score.is_finite() {
        return Err(RolloutCaptureError::PartialOrUnreproducibleReward {
            episode_id: episode_id.to_owned(),
            reason: "reward.score must be finite".into(),
        });
    }
    if !reward.reproducible {
        return Err(RolloutCaptureError::PartialOrUnreproducibleReward {
            episode_id: episode_id.to_owned(),
            reason: "reward.reproducible must be true".into(),
        });
    }
    if reward.outcome_kind != EpisodeOutcomeKind::Completed {
        return Err(RolloutCaptureError::PartialOrUnreproducibleReward {
            episode_id: episode_id.to_owned(),
            reason: format!("reward.outcome_kind is {}", reward.outcome_kind.as_str()),
        });
    }
    require_digest_ref(&reward.grader_digest)?;
    require_digest_ref(&reward.evidence_digest)?;
    if reward.grader_digest != task.grader_digest {
        return Err(RolloutCaptureError::GraderDigestMismatch {
            episode_id: episode_id.to_owned(),
            task_grader: task.grader_digest.clone(),
            reward_grader: reward.grader_digest.clone(),
        });
    }
    Ok(())
}

fn require_non_empty(value: &str, field: &str) -> Result<(), RolloutCaptureError> {
    if value.trim().is_empty() {
        return Err(RolloutCaptureError::MissingRequiredField(field.to_owned()));
    }
    Ok(())
}

fn require_sha256_hex(value: &str) -> Result<(), RolloutCaptureError> {
    if !is_valid_sha256_hex(value) {
        return Err(RolloutCaptureError::InvalidDigest(value.to_owned()));
    }
    Ok(())
}

fn require_digest_ref(value: &str) -> Result<(), RolloutCaptureError> {
    if !is_valid_digest_ref(value) {
        return Err(RolloutCaptureError::InvalidDigest(value.to_owned()));
    }
    Ok(())
}

fn text_has_secret(text: &str, redactor: &Redactor) -> bool {
    redactor.redact_text(text) != text
}

fn value_has_secret(value: &Value, redactor: &Redactor) -> bool {
    redactor.redact_json(value) != *value || json_keys_have_secret(value, redactor)
}

fn json_keys_have_secret(value: &Value, redactor: &Redactor) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| text_has_secret(k, redactor) || json_keys_have_secret(v, redactor)),
        Value::Array(items) => items.iter().any(|v| json_keys_have_secret(v, redactor)),
        _ => false,
    }
}

/// Fail closed if canonical JSON text, any JSON value, or any JSON object key contains a secret.
pub fn assert_canonical_redaction_clean(
    canonical_json: &str,
    redactor: &Redactor,
) -> Result<(), RolloutCaptureError> {
    if text_has_secret(canonical_json, redactor) {
        return Err(RolloutCaptureError::SecretDetected);
    }
    if let Ok(value) = serde_json::from_str::<Value>(canonical_json)
        && value_has_secret(&value, redactor)
    {
        return Err(RolloutCaptureError::SecretDetected);
    }
    Ok(())
}

/// Persist a validated, secret-free rollout interchange bundle record via
/// `EvalRepository::insert_eval_evidence`. Idempotent for identical content; refuses overwrite
/// with differing content and never persists `sealed_final`, unauthorized, or secret-bearing data.
pub fn persist_rollout_bundle(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    bundle_id: &Id,
    source_projects: &[ProjectId],
    bundle: &RolloutInterchangeBundle,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if source_projects.is_empty() {
        return Err(StorageError::InvalidRecord(
            "rollout bundle requires at least one source project".into(),
        ));
    }
    validate_rollout_bundle(bundle, redactor)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

    let mut normalized_projects = source_projects.to_vec();
    normalized_projects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    normalized_projects.dedup();

    let record = StoredRolloutBundleRecord {
        bundle_id: bundle_id.clone(),
        source_projects: normalized_projects,
        bundle: bundle.clone(),
    };
    let body = serde_json::to_value(&record).map_err(|_| {
        StorageError::InvalidRecord("cannot serialize rollout bundle record".into())
    })?;
    let canonical = jcs::canonicalize(&body)
        .map_err(|e| StorageError::InvalidRecord(format!("canonicalization failed: {e}")))?;
    if assert_canonical_redaction_clean(&canonical, redactor).is_err() {
        return Err(StorageError::ScopeDenied);
    }
    put_evidence_idempotent(
        tx,
        owner_project,
        bundle_id,
        ROLLOUT_BUNDLE_EVIDENCE_KEY,
        body,
    )
}

/// Persist ONLY a sanitized content-addressed refusal audit record under
/// `rollout_interchange/refusal/<audit_digest>`.
pub fn persist_rollout_refusal(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    audit: &RolloutRefusalAudit,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let canonical = audit
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if assert_canonical_redaction_clean(&canonical, redactor).is_err() {
        return Err(StorageError::ScopeDenied);
    }
    let key = rollout_refusal_evidence_key(&audit.audit_digest);
    put_evidence_idempotent(
        tx,
        owner_project,
        &audit.bundle_id,
        &key,
        serde_json::to_value(audit)
            .map_err(|_| StorageError::InvalidRecord("cannot serialize refusal audit".into()))?,
    )
}

/// Read and verify a stored immutable rollout interchange bundle record.
pub fn load_rollout_bundle(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    bundle_id: &Id,
) -> Result<Option<StoredRolloutBundleRecord>, StorageError> {
    let Some(value) = read.eval_evidence(owner_project, bundle_id, ROLLOUT_BUNDLE_EVIDENCE_KEY)?
    else {
        return Ok(None);
    };
    let record: StoredRolloutBundleRecord = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt rollout bundle record".into()))?;
    if &record.bundle_id != bundle_id || record.bundle.split.is_sealed() {
        return Err(StorageError::ScopeDenied);
    }
    record
        .bundle
        .verify_fixture_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

/// Read and verify a stored sanitized rollout refusal audit record by `audit_digest`.
pub fn load_rollout_refusal(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    bundle_id: &Id,
    audit_digest: &Digest,
) -> Result<Option<RolloutRefusalAudit>, StorageError> {
    let key = rollout_refusal_evidence_key(audit_digest);
    let Some(value) = read.eval_evidence(owner_project, bundle_id, &key)? else {
        return Ok(None);
    };
    let audit: RolloutRefusalAudit = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt rollout refusal audit".into()))?;
    if &audit.bundle_id != bundle_id || &audit.audit_digest != audit_digest {
        return Err(StorageError::ScopeDenied);
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(audit))
}

fn put_evidence_idempotent(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    key: &str,
    body: Value,
) -> Result<(), StorageError> {
    if let Some(existing) = tx.evals().eval_evidence(project, run, key)? {
        return if existing == body {
            Ok(())
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: run.clone(),
        key: key.to_owned(),
        body,
        calibration: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(seed: &str) -> String {
        sha256_hex(seed.as_bytes())
    }

    fn dref(seed: &str) -> String {
        format!("sha256:{}", sha256_hex(seed.as_bytes()))
    }

    fn valid_bundle() -> RolloutInterchangeBundle {
        let task = TaskIdentity {
            task_id: "task-1".into(),
            case_identity: "case-1".into(),
            lineage_id: "lin-1".into(),
            suite_id: "suite-1".into(),
            suite_revision: "1".into(),
            grader_digest: dref("grader-1"),
            fixture_digest: dref("case-fixture-1"),
            repo_state_digest: dref("repo-1"),
            harness_revision: "harness-v1".into(),
            role_digest: dref("role-1"),
            tool_schema_digest: dref("tools-1"),
        };
        let policy = PolicyIdentity {
            policy_version: "qwen4-pol-v1".into(),
            base_family: BaseModelFamily::Qwen4Moe,
            base_model_repo: "Qwen/Qwen4-35B-A3B".into(),
            base_model_revision: "rev-qwen4".into(),
            base_config_sha256: hex("qwen4-config"),
            adapter_digest: None,
            template: TemplateIdentity {
                tokenizer_sha256: hex("qwen4-tok"),
                chat_template_sha256: hex("qwen4-tpl"),
                renderer_id: "core-llm::qwen4::Qwen4ChatTemplate".into(),
                renderer_revision: "runtime-2026.12.1".into(),
            },
        };
        let support = SamplingSupport {
            support_kind: SamplingSupportKind::TopKTopPFiltered,
            temperature: 0.6,
            top_p: 0.95,
            top_k: 40,
            presence_penalty: 0.0,
            presence_penalty_generated_only: true,
            repetition_penalty: 1.0,
            repetition_context: 64,
            constraint_digest: None,
        };
        let turn0 = RolloutTurn {
            turn_index: 0,
            context_epoch: 0,
            attempt_id: "att-ep1-t0".into(),
            policy_version: "qwen4-pol-v1".into(),
            prompt_token_ids: vec![1, 2, 3],
            sampled_token_ids: vec![10, 11],
            processed_logprobs: vec![-0.2, -0.3],
            sampling_support: support.clone(),
            action_mask: vec![0, 0, 0, 1, 1],
            tool_receipts: vec![ToolReceiptRef {
                call_id: "call-1".into(),
                tool_name: "read_file".into(),
                receipt_digest: dref("rcpt-1"),
                outcome: "ok".into(),
            }],
            finish_reason: RolloutFinishReason::Stop,
        };
        let turn1 = RolloutTurn {
            turn_index: 1,
            context_epoch: 1,
            attempt_id: "att-ep1-t1".into(),
            policy_version: "qwen4-pol-v1".into(),
            prompt_token_ids: vec![1, 2, 3, 20, 21],
            sampled_token_ids: vec![12],
            processed_logprobs: vec![-0.1],
            sampling_support: support,
            action_mask: vec![0, 0, 0, 0, 0, 1],
            tool_receipts: vec![],
            finish_reason: RolloutFinishReason::Stop,
        };
        let episode = RolloutEpisode {
            episode_id: "ep-1".into(),
            attempt_id: "att-ep1".into(),
            group_id: "grp-1".into(),
            retry_index: 0,
            task,
            policy,
            turns: vec![turn0, turn1],
            reward: RewardRecord {
                score: 1.0,
                passed: true,
                grader_digest: dref("grader-1"),
                evidence_digest: dref("ev-1"),
                reproducible: true,
                outcome_kind: EpisodeOutcomeKind::Completed,
            },
        };
        let bundle = RolloutInterchangeBundle {
            schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
            producer_repo: "SceneWorks/DevWorks".into(),
            producer_revision: "dw-475-test".into(),
            dataset_manifest_digest: dref("manifest-1"),
            fixture_digest: String::new(),
            split: DatasetSplit::Training,
            permissions: DataPermissionBinding {
                training_authorized: true,
                derived_data_authorized: true,
                destination: RolloutDestination::LocalNativeTraining,
                external_use_approved: false,
                permission_digest: dref("perm-1"),
                denied_or_quarantined: false,
            },
            episodes: vec![episode],
        };
        seal_rollout_bundle(bundle, &Redactor::new()).expect("valid sealed bundle")
    }

    #[test]
    fn nano_draw_revalidates_the_independent_live_grant_and_exact_observations() {
        let mut bundle = valid_bundle();
        let episode = &mut bundle.episodes[0];
        let policy = PolicyIdentity {
            policy_version: "base".into(),
            base_family: BaseModelFamily::NemoChonkNano,
            base_model_repo: nano::REPO.into(),
            base_model_revision: nano::REVISION.into(),
            base_config_sha256: nano::CONFIG_SHA256.into(),
            adapter_digest: None,
            template: nano::template(),
        };
        episode.policy = policy.clone();
        episode.turns.truncate(1);
        let turn = &mut episode.turns[0];
        turn.policy_version = policy.policy_version.clone();
        turn.prompt_token_ids = vec![1, 3, 1100, 4];
        turn.sampled_token_ids = vec![2000, 2];
        turn.action_mask = vec![0, 0, 0, 0, 1, 1];
        turn.tool_receipts.clear();
        let mut second = episode.clone();
        second.episode_id = "ep-2".into();
        second.attempt_id = "att-ep2".into();
        second.retry_index = 1;
        second.turns[0].attempt_id = "att-ep2-t0".into();
        second.reward.passed = false;
        second.reward.score = 0.;
        second.reward.evidence_digest = dref("ev-2");
        bundle.episodes.push(second);
        let redactor = Redactor::new();
        let sealed = seal_rollout_bundle(bundle, &redactor).unwrap();
        let first = &sealed.episodes[0];
        let grant = nano::DrawGrant {
            group_id: &first.group_id,
            dataset_manifest_digest: &sealed.dataset_manifest_digest,
            permissions: &sealed.permissions,
            task: &first.task,
            policy: &policy,
            sampling: &first.turns[0].sampling_support,
            group_size: 2,
        };
        let wire = serde_json::to_string(&sealed).unwrap();
        let decoded = serde_json::from_str(&wire).unwrap();
        grant.verify(&decoded).unwrap();
        let reject = |mutated| {
            if let Ok(resealed) = seal_rollout_bundle(mutated, &redactor) {
                assert!(grant.verify(&resealed).is_err());
            }
        };
        let mut stale = sealed.clone();
        for ep in &mut stale.episodes {
            ep.policy.adapter_digest = Some(dref("adapter"));
            ep.policy.policy_version = "base-step-1".into();
            ep.turns[0].policy_version = ep.policy.policy_version.clone();
        }
        let resumed = seal_rollout_bundle(stale, &redactor).unwrap();
        assert!(grant.verify(&resumed).is_err());
        let resumed_grant = nano::DrawGrant {
            policy: &resumed.episodes[0].policy,
            ..grant
        };
        resumed_grant.verify(&resumed).unwrap();
        assert!(resumed_grant.verify(&sealed).is_err());
        let mut mixed = sealed.clone();
        mixed.episodes[1] = resumed.episodes[1].clone();
        reject(mixed);
        let mut denied = sealed.clone();
        denied.permissions.denied_or_quarantined = true;
        reject(denied);
        let mut forged = sealed.clone();
        forged.permissions.permission_digest = dref("untrusted");
        reject(forged);
        let mut replay = sealed.clone();
        replay.episodes[1].turns[0].attempt_id = first.turns[0].attempt_id.clone();
        reject(replay);
        let mut other = sealed.clone();
        for ep in &mut other.episodes {
            ep.group_id = "previous-draw".into();
        }
        reject(other);
        for id in [10, 12, 13, 24, 25, 262144] {
            let mut bad = sealed.clone();
            bad.episodes[1].turns[0].prompt_token_ids[2] = id;
            reject(bad);
        }
        let mut bad = sealed.clone();
        bad.episodes[0].turns[0].action_mask[4] = 0;
        reject(bad);
        let mut bad = sealed.clone();
        bad.episodes[0].turns[0].sampled_token_ids[1] = 3;
        reject(bad);
        let mut wrong = sealed.clone();
        for ep in &mut wrong.episodes {
            ep.policy.template.renderer_revision = hex("different");
        }
        reject(wrong);
        let mut wrong = sealed.clone();
        for ep in &mut wrong.episodes {
            ep.task.role_digest = dref("different-role");
        }
        reject(wrong);
    }

    #[test]
    fn sealed_bundle_serializes_exact_v1_schema_and_round_trips() {
        let bundle = valid_bundle();
        let json = serde_json::to_value(&bundle).unwrap();
        assert_eq!(json["schema_version"], "devworks.rollout_interchange.v1");
        assert_eq!(json["split"], "training");
        assert_eq!(json["permissions"]["destination"], "local_native_training");
        assert_eq!(json["episodes"][0]["policy"]["base_family"], "qwen4_moe");
        assert_eq!(
            json["episodes"][0]["turns"][0]["sampling_support"]["support_kind"],
            "top_k_top_p_filtered"
        );
        assert_eq!(json["episodes"][0]["turns"][0]["finish_reason"], "stop");
        assert_eq!(json["episodes"][0]["reward"]["outcome_kind"], "completed");

        let parsed: RolloutInterchangeBundle = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, bundle);
        validate_rollout_bundle(&parsed, &Redactor::new()).unwrap();
    }

    #[test]
    fn refuses_sealed_split_unauthorized_incoherent_and_partial_bundles() {
        let redactor = Redactor::new();

        // SealedFinal forbidden.
        let mut b = valid_bundle();
        b.split = DatasetSplit::SealedFinal;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::SealedSplitForbidden)
        ));

        // External without external_use_approved.
        let mut b = valid_bundle();
        b.permissions.destination = RolloutDestination::ExternalTraining;
        b.permissions.external_use_approved = false;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::UnauthorizedPermissions(_))
        ));

        // Prompt token masked as trainable.
        let mut b = valid_bundle();
        b.episodes[0].turns[0].action_mask[1] = 1;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::PromptTokenMarkedTrainable {
                turn_index: 0,
                position: 1
            })
        ));

        // Positive or NaN logprob.
        let mut b = valid_bundle();
        b.episodes[0].turns[0].processed_logprobs[0] = 0.01;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::InvalidLogprob { .. })
        ));
        let mut b = valid_bundle();
        b.episodes[0].turns[0].processed_logprobs[0] = f32::NAN;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::InvalidLogprob { .. })
        ));

        // Mixed policy version.
        let mut b = valid_bundle();
        b.episodes[0].turns[1].policy_version = "qwen4-pol-v2".into();
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::MixedPolicyVersion { .. })
        ));

        // Non-monotonic turn_index.
        let mut b = valid_bundle();
        b.episodes[0].turns[1].turn_index = 0;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::NonMonotonicTurnIndex { .. })
        ));

        // Partial finish_reason.
        let mut b = valid_bundle();
        b.episodes[0].turns[1].finish_reason = RolloutFinishReason::Cancelled;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::PartialOrNonTrainableTurn { .. })
        ));

        // Unreproducible or non-completed reward.
        let mut b = valid_bundle();
        b.episodes[0].reward.reproducible = false;
        assert!(matches!(
            seal_rollout_bundle(b, &redactor),
            Err(RolloutCaptureError::PartialOrUnreproducibleReward { .. })
        ));

        // Secret detected by Redactor.
        let mut seeded_redactor = Redactor::new();
        seeded_redactor.register("sk-supersecret-dw475-token-9999");
        let mut b = valid_bundle();
        b.producer_revision = "rev-sk-supersecret-dw475-token-9999".into();
        assert!(matches!(
            seal_rollout_bundle(b, &seeded_redactor),
            Err(RolloutCaptureError::SecretDetected)
        ));
    }

    #[test]
    fn refuses_diverging_task_or_policy_identity_within_retry_group() {
        let redactor = Redactor::new();

        let make_retry_bundle = || {
            let mut b = valid_bundle();
            let mut ep2 = b.episodes[0].clone();
            ep2.episode_id = "ep-2".into();
            ep2.attempt_id = "att-ep2".into();
            ep2.retry_index = 1;
            ep2.turns[0].attempt_id = "att-ep2-t0".into();
            ep2.turns[1].attempt_id = "att-ep2-t1".into();
            ep2.reward.score = 0.0;
            ep2.reward.passed = false;
            ep2.reward.evidence_digest = dref("ev-2");
            b.episodes.push(ep2);
            b
        };

        // Baseline retry group seals cleanly.
        assert!(seal_rollout_bundle(make_retry_bundle(), &redactor).is_ok());

        // Diverging grader_digest (with matching reward.grader_digest) inside same group MUST fail!
        let mut bad_grader = make_retry_bundle();
        let other_grader = dref("grader-diverged");
        bad_grader.episodes[1].task.grader_digest = other_grader.clone();
        bad_grader.episodes[1].reward.grader_digest = other_grader;
        assert!(matches!(
            seal_rollout_bundle(bad_grader, &redactor),
            Err(RolloutCaptureError::InconsistentGroupTask { .. })
        ));

        // Diverging policy_version (with matching turn policy_versions) inside same group MUST fail!
        let mut bad_policy_ver = make_retry_bundle();
        bad_policy_ver.episodes[1].policy.policy_version = "qwen4-pol-v2".into();
        for turn in &mut bad_policy_ver.episodes[1].turns {
            turn.policy_version = "qwen4-pol-v2".into();
        }
        assert!(matches!(
            seal_rollout_bundle(bad_policy_ver, &redactor),
            Err(RolloutCaptureError::InconsistentGroupPolicy { .. })
        ));

        // Diverging template/config digest inside same group MUST also fail!
        let mut bad_policy_cfg = make_retry_bundle();
        bad_policy_cfg.episodes[1].policy.base_config_sha256 = hex("different-config");
        assert!(matches!(
            seal_rollout_bundle(bad_policy_cfg, &redactor),
            Err(RolloutCaptureError::InconsistentGroupPolicy { .. })
        ));
    }
}
