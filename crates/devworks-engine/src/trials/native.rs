//! The explicitly invoked, accounted live trial owner. Sealed snapshots and transcripts
//! use private immutable evaluation evidence; agent tools have no read/write path to it.
use super::*;
use crate::{
    mcp_sampling::McpSampling, package_host::inference::person_grant,
    providers::driver::NativeProviders, store,
};
use devworks_core::{
    context::{InvocationContext, PrincipalKind},
    ports::{
        mcp::{SamplingCall, SamplingMessage, SamplingRefusal},
        storage::{
            ACTIVE, ApplicationStore, EvalEvidence, EvalRead, StorageError, WriteOptions,
            WriteTransaction,
        },
    },
    protocol::{ActorId, OperationId, ProjectId, Revision, provider::Digest},
    services::{
        artifacts::ArtifactService,
        evals::trial::*,
        mcp::SamplingGrant,
        router::{InferenceRouter, accounting::AttemptSelection},
        usage::accounting,
    },
};

/// Which effective setting contains the single named subject under test. Other settings
/// still participate in matching. Instructions carry the actual rendered role/skill text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubjectField {
    Instructions,
    Model,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialArm {
    pub id: Id,
    pub subject: Id,
    pub revision: Revision,
    pub subject_field: SubjectField,
    pub instructions: String,
    pub model: Id,
    pub max_tokens: u32,
    pub temperature: Option<f64>,
    pub check_id: Id,
}
#[derive(Clone, Serialize, Deserialize)]
struct Manifest {
    owner: ActorId,
    project: ProjectId,
    arm: TrialArm,
    snapshot: Digest,
    repetitions: u16,
    chunks: usize,
}
pub struct NativeTrials {
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    providers: Arc<NativeProviders>,
    router: Arc<InferenceRouter>,
    git: PathBuf,
    storage: Arc<dyn GitTransportFiles>,
}
fn invalid(s: &str) -> StorageError {
    StorageError::InvalidRecord(s.into())
}
fn digest<T: Serialize>(value: &T) -> Digest {
    sha256_hex(&serde_json::to_vec(value).expect("serializable trial metadata"))
        .try_into()
        .expect("SHA-256")
}
fn opaque(prefix: &str, parts: &impl Serialize) -> Id {
    Id::new(format!("{prefix}-{}", digest(parts).as_str())).expect("bounded SHA-256 ID")
}
fn campaign(ctx: &InvocationContext, arm: &Id) -> Id {
    opaque(
        "trial-arm",
        &(ctx.project_id(), ctx.principal(), ctx.invocation_id(), arm),
    )
}
fn project(
    ctx: &InvocationContext,
    store: &dyn ApplicationStore,
) -> Result<ProjectId, StorageError> {
    let info = store.info();
    if ctx.principal_kind() != PrincipalKind::Human
        || ctx.store_id() != &info.store_id
        || ctx.restore_epoch().get() != info.restore_epoch
    {
        return Err(StorageError::ScopeDenied);
    }
    ctx.project_id().cloned().ok_or(StorageError::ScopeDenied)
}
fn authorize(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<(), StorageError> {
    if tx.store().store_id != *ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
        || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
        || !tx
            .projects()
            .project(project)?
            .is_some_and(|p| p.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}
fn put(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    id: &Id,
    key: String,
    body: Value,
) -> Result<(), StorageError> {
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: id.clone(),
        key,
        body,
        calibration: None,
    })
}
fn saved_manifest(
    read: &dyn EvalRead,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Manifest>, StorageError> {
    read.eval_evidence(project, id, "trial/manifest")?
        .map(|v| serde_json::from_value(v).map_err(|_| invalid("invalid trial manifest")))
        .transpose()
}
impl NativeTrials {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        providers: Arc<NativeProviders>,
        router: Arc<InferenceRouter>,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
    ) -> Self {
        Self {
            store,
            artifacts,
            providers,
            router,
            git,
            storage,
        }
    }
    /// Commit the exact case, subject, model settings, and configured repetition count before spending.
    pub async fn begin(
        &self,
        ctx: &InvocationContext,
        arm: TrialArm,
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<(), StorageError> {
        if !(1..=1000).contains(&repetitions)
            || !(1..=4096).contains(&arm.max_tokens)
            || arm.instructions.len() > 32768
            || arm
                .temperature
                .is_some_and(|t| !t.is_finite() || !(0.0..=2.0).contains(&t))
        {
            return Err(invalid("invalid live trial configuration"));
        }
        let project = project(ctx, self.store.as_ref())?;
        let id = campaign(ctx, &arm.id);
        let source = serde_json::to_string(case.private_snapshot())
            .map_err(|_| invalid("snapshot unavailable"))?;
        // Row limits apply to encoded JSON. UTF-8-safe pieces fit even after JSON escaping.
        let mut chunks = Vec::new();
        let mut offset = 0;
        while offset < source.len() {
            let mut end = (offset + 64 * 1024).min(source.len());
            while !source.is_char_boundary(end) {
                end -= 1;
            }
            chunks.push(source[offset..end].to_string());
            offset = end;
        }
        let manifest = Manifest {
            owner: ctx.principal().clone(),
            project: project.clone(),
            arm,
            snapshot: case.identity.clone().try_into().expect("snapshot digest"),
            repetitions,
            chunks: chunks.len(),
        };
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            authorize(tx, &ctx, &project)?;
            let body = json!(manifest);
            if let Some(old) = tx.evals().eval_evidence(&project, &id, "trial/manifest")? {
                return if body == old {
                    Ok(())
                } else {
                    Err(invalid("trial arm already bound to different inputs"))
                };
            }
            for (i, chunk) in chunks.into_iter().enumerate() {
                put(
                    tx,
                    &project,
                    &id,
                    format!("trial/snapshot/{i}"),
                    Value::String(chunk),
                )?;
            }
            put(tx, &project, &id, "trial/manifest".into(), body)
        })
        .await
    }
    /// Reload exactly the host-sealed snapshot. Private material never enters a trial prompt.
    async fn inputs(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
    ) -> Result<(Manifest, FrozenTrial), StorageError> {
        let project = project(ctx, self.store.as_ref())?;
        let id = campaign(ctx, arm);
        let ctx = ctx.clone();
        store::read(&self.store, move |read| {
            if read.stamp().store_id != *ctx.store_id()
                || read.stamp().restore_epoch != ctx.restore_epoch().get()
                || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                || !read
                    .projects()
                    .project(&project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
            {
                return Err(StorageError::ScopeDenied);
            }
            let m = saved_manifest(read.evals(), &project, &id)?
                .ok_or_else(|| invalid("unknown trial arm"))?;
            if m.owner != *ctx.principal() || m.project != project || m.chunks > 70 {
                return Err(StorageError::ScopeDenied);
            }
            let mut text = String::new();
            for i in 0..m.chunks {
                let chunk = read
                    .evals()
                    .eval_evidence(&project, &id, &format!("trial/snapshot/{i}"))?
                    .ok_or_else(|| invalid("missing snapshot chunk"))?;
                text.push_str(
                    chunk
                        .as_str()
                        .ok_or_else(|| invalid("invalid snapshot chunk"))?,
                );
            }
            let case = FrozenTrial::freeze(
                serde_json::from_str(&text).map_err(|_| invalid("invalid trial snapshot"))?,
            )
            .map_err(invalid)?;
            if case.identity() != m.snapshot.as_str() {
                return Err(invalid("frozen trial identity mismatch"));
            }
            Ok((m, case))
        })
        .await
    }
    /// Stable per-repetition read and execution boundary for suites and paired comparisons.
    /// Replaying a completed repetition returns its receipt. Interrupted attempts replay from
    /// accounted request identities into a fresh disposable workspace.
    pub async fn repetition(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
        repetition: u16,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        let (m, case) = self.inputs(ctx, arm).await?;
        self.execute_repetition(ctx, &m, &case, repetition, cancel)
            .await
    }

    async fn execute_repetition(
        &self,
        ctx: &InvocationContext,
        m: &Manifest,
        case: &FrozenTrial,
        repetition: u16,
        cancel: Cancellation,
    ) -> Result<TrialReceipt, StorageError> {
        if repetition == 0 || repetition > m.repetitions {
            return Err(invalid("repetition outside frozen configuration"));
        }
        let campaign = campaign(ctx, &m.arm.id);
        let id = opaque("trial-run", &(&campaign, repetition));
        let (project, run_id) = (m.project.clone(), id.clone());
        if let Some(old) = store::read(&self.store, move |read| {
            load_receipt(read.evals(), &project, &run_id)
        })
        .await?
        {
            return Ok(old);
        }
        // Grant creation is a human-scoped accounting operation. Trial tools receive no
        // store, project authority, provider connection, credential, or host filesystem.
        let (store, owner, op) = (
            self.store.clone(),
            ctx.clone(),
            OperationId(ctx.invocation_id().clone()),
        );
        let grant = tokio::task::spawn_blocking(move || person_grant(store.as_ref(), &owner, &op))
            .await
            .map_err(|_| invalid("trial inference session unavailable"))?
            .map_err(|_| StorageError::ScopeDenied)?;
        let agent = Agent {
            owner: self,
            grant,
            arm: &m.arm,
        };
        let run = run_one(
            &campaign,
            case,
            repetition,
            self.git.clone(),
            self.storage.clone(),
            &agent,
            &cancel,
        )
        .await;
        let receipt = receipt(m, case, &run, id)?;
        let project = m.project.clone();
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            authorize(tx, &ctx, &project)?;
            if let Some(old) = load_receipt(tx.evals(), &project, &receipt.id)? {
                return Ok(old);
            }
            for step in run.steps {
                let entry = TrialStepEvidence {
                    id: step.request_id.clone(),
                    run: receipt.id.clone(),
                    turn: step.turn,
                    action: step.action,
                    observation: step.observation,
                    resolved: step.resolved.into_iter().map(|r| json!(r)).collect(),
                    inference: step.inference,
                };
                put(
                    tx,
                    &project,
                    &receipt.id,
                    format!("trial/step/{}", entry.id.as_str()),
                    json!(entry),
                )?;
            }
            put(
                tx,
                &project,
                &receipt.id,
                "trial/receipt".into(),
                json!(receipt),
            )?;
            Ok(receipt)
        })
        .await
    }
    /// Run all configured repetitions and return the immutable receipts and their aggregate.
    pub async fn run(
        &self,
        ctx: &InvocationContext,
        arm: &Id,
        cancel: Cancellation,
    ) -> Result<NativeTrialReport, StorageError> {
        let (m, case) = self.inputs(ctx, arm).await?;
        let mut runs = Vec::new();
        let mut receipts = Vec::new();
        for n in 1..=m.repetitions {
            let receipt = self
                .execute_repetition(ctx, &m, &case, n, cancel.clone())
                .await?;
            runs.push(TrialRun {
                repetition: n,
                steps: vec![],
                score: receipt.score,
                passed: receipt.passed,
                unavailable: receipt.unavailable.clone(),
                git_version: None,
            });
            receipts.push(receipt);
        }
        let summary = summarize(&case, runs);
        Ok(NativeTrialReport {
            source: summary.source,
            captured_at_ms: summary.captured_at_ms,
            snapshot_id: summary.snapshot_id,
            receipts,
            scored: summary.scored,
            unavailable: summary.unavailable,
            contaminated: summary.contaminated,
            pass_share: summary.pass_share,
            every_run_passed: summary.every_run_passed,
            detection_limit: summary.detection_limit,
        })
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeTrialReport {
    pub source: String,
    pub captured_at_ms: i64,
    pub snapshot_id: String,
    pub receipts: Vec<TrialReceipt>,
    pub scored: usize,
    pub unavailable: usize,
    pub contaminated: usize,
    pub pass_share: Option<f64>,
    pub every_run_passed: Option<bool>,
    pub detection_limit: String,
}

struct Agent<'a> {
    owner: &'a NativeTrials,
    grant: SamplingGrant,
    arm: &'a TrialArm,
}
impl TrialInference for Agent<'_> {
    async fn generate(
        &self,
        turn: TrialTurn,
        cancel: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        let a = self.owner;
        let sampler = McpSampling::for_evaluation(
            a.store.clone(),
            a.artifacts.clone(),
            a.providers.clone(),
            a.router.clone(),
            turn.request_id.clone(),
            self.arm.model.clone(),
        );
        let call = SamplingCall {
            ordinal: turn.turn,
            messages: vec![SamplingMessage {
                assistant: false,
                text: turn.prompt,
            }],
            system_prompt: Some(self.arm.instructions.clone()),
            max_tokens: self.arm.max_tokens,
            temperature: self.arm.temperature,
            stop_sequences: vec![],
        };
        let (out, attempt, binding) = sampler
            .sample_with_attempt(&self.grant, &call, Some(cancel.clone()))
            .await
            .map_err(|e| {
                if cancel.is_cancelled() {
                    "cancelled"
                } else {
                    match e {
                        SamplingRefusal::Unauthorized(reason)
                        | SamplingRefusal::Failed(reason)
                        | SamplingRefusal::InvalidRequest(reason) => reason,
                    }
                }
            })?;
        let attempt = attempt.ok_or("missing trial inference attempt")?.0;
        let (project, actor) = (
            self.grant.context.project_id().cloned(),
            self.grant.context.principal().clone(),
        );
        let info = store::read(&a.store, move |read| {
            let row = read
                .usage()
                .inference_attempt(&attempt)?
                .ok_or_else(|| invalid("missing trial inference attempt"))?;
            if row.actor_id != actor
                || row.project_id != project
                || row.request_id != turn.request_id
                || row.catalog_model_id != binding.model_id
            {
                return Err(StorageError::ScopeDenied);
            }
            let snap = accounting::snapshot(&row)?;
            let effort = match snap.selection {
                AttemptSelection::NativeGeneration {
                    effective_effort, ..
                } => effective_effort,
                _ => None,
            };
            Ok(TrialInferenceEvidence {
                request: turn.request_id,
                attempt,
                model: row.catalog_model_id,
                upstream: snap
                    .quoted_provider_model_id
                    .ok_or_else(|| invalid("missing admitted model"))?,
                reported_model: row.provider_model_id,
                connection: row.connection_id,
                account_revision: binding.account_revision,
                endpoint_profile: row.endpoint_profile,
                effective_effort: effort,
            })
        })
        .await
        .map_err(|_| "trial inference accounting unavailable")?;
        if out.truncated {
            return Err("trial response reached the output limit");
        }
        Ok(TrialResponse {
            text: out.text,
            inference: Some(info),
        })
    }
}

fn receipt(
    m: &Manifest,
    case: &FrozenTrial,
    run: &TrialRun,
    id: Id,
) -> Result<TrialReceipt, StorageError> {
    let arm = &m.arm;
    let mut bindings = BTreeSet::new();
    let mut effective_models = BTreeMap::new();
    for s in &run.steps {
        let Some(b) = &s.inference else {
            if run.unavailable.is_some() && s.action.is_null() {
                continue;
            }
            return Err(invalid("unaccounted native trial step"));
        };
        effective_models.insert(b.model.as_str(), b.model.clone());
        bindings.insert(
            json!((
                b.model.clone(),
                &b.upstream,
                &b.reported_model,
                &b.connection,
                &b.account_revision,
                &b.endpoint_profile,
                &b.effective_effort
            ))
            .to_string(),
        );
    }
    let field_model = arm.subject_field == SubjectField::Model;
    let subject_content = if field_model {
        digest(&(&arm.model, &bindings))
    } else {
        sha256_hex(arm.instructions.as_bytes())
            .try_into()
            .expect("SHA-256")
    };
    let settings = TrialSettings {
        models: if field_model {
            digest(&"subject-model")
        } else {
            digest(&(&arm.model, &bindings))
        },
        tools: tools::tool_digest(),
        budgets: digest(&(MAX_TURNS, arm.max_tokens)),
        environment: digest(&(
            std::env::consts::OS,
            std::env::consts::ARCH,
            &run.git_version,
            include_str!("repository.rs"),
        )),
        other: digest(&(
            arm.temperature,
            if field_model {
                Some(&arm.instructions)
            } else {
                None
            },
            include_str!("mod.rs"),
        )),
    };
    let c = case.private_snapshot();
    Ok(TrialReceipt {
        id,
        project: m.project.clone(),
        owner: m.owner.clone(),
        repetition: run.repetition,
        subject: arm.subject.clone(),
        subject_revision: SubjectRevision {
            revision: arm.revision.clone(),
            content: subject_content,
        },
        snapshot: m.snapshot.clone(),
        fixture: digest(&(
            &c.files,
            &c.new_paths,
            c.read_only,
            c.checks_pass,
            c.review_approved,
        )),
        settings,
        configuration: TrialConfiguration {
            requested_model: arm.model.clone(),
            effective_models: effective_models.into_values().collect(),
            instructions_digest: sha256_hex(arm.instructions.as_bytes())
                .try_into()
                .expect("SHA-256"),
            max_output_tokens: arm.max_tokens,
            max_turns: MAX_TURNS,
            temperature: arm.temperature,
            read_only: c.read_only,
            git_version: run.git_version.clone(),
            operating_system: std::env::consts::OS.into(),
            architecture: std::env::consts::ARCH.into(),
        },
        isolation_verified: run.git_version.is_some()
            && run.unavailable.as_deref() != Some("contaminated"),
        check_id: arm.check_id.clone(),
        measurement: digest(&("trial-grade-v1", &arm.check_id, &c.grade)),
        score: run.score,
        passed: run.passed,
        unavailable: run.unavailable.clone(),
        detection_limit: LIMITATION.into(),
        steps: run.steps.iter().map(|s| s.request_id.clone()).collect(),
    })
}

impl crate::Runtime {
    pub fn trial_executor(
        &self,
        git: PathBuf,
        storage: Arc<dyn GitTransportFiles>,
    ) -> Option<NativeTrials> {
        Some(NativeTrials::new(
            self.store().clone(),
            self.artifacts().clone(),
            self.providers()?.clone(),
            self.turn_engine().inference_router.clone()?,
            git,
            storage,
        ))
    }
}
