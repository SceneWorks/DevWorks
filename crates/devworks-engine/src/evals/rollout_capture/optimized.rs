//! DW-F23 consumes the approved dataset via a new, scored native trial. Only
//! observations accepted by the pinned tokenizer and serving-boundary recorder
//! can enter this bundle. The original optimization attempt is never reused.
use super::*;
use crate::evals::runs::optimization::training;
use devworks_core::{
    fingerprint::canonical_digest,
    ports::storage::{EvalEvidence, ReadSnapshot},
    services::evals::{
        rollout_capture::{DataPermissionBinding, RolloutDestination},
        task_qualification, training_dataset, trial,
    },
};
use serde_json::json;

pub(super) const PREFIX: &str = "optimized-rollout-";
const CAPTURE_OPERATION: &str = "optimization/training-draw-v1";
const SOURCE: &str = "optimization/rollout-source-v1";

pub(crate) fn bundle_id(dataset: &Id, trial: &Id) -> Result<Id, StorageError> {
    let digest =
        canonical_digest(&json!([dataset, trial])).map_err(|_| StorageError::ScopeDenied)?;
    Id::new(format!("{PREFIX}{digest}")).map_err(|_| StorageError::ScopeDenied)
}

pub(super) fn authorize_load(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    p: &ProjectId,
    id: &Id,
) -> Result<(), StorageError> {
    if id.as_str().starts_with(PREFIX) {
        let dataset: Id = serde_json::from_value(
            read.evals()
                .eval_evidence(p, id, SOURCE)?
                .ok_or(StorageError::ScopeDenied)?,
        )
        .map_err(|_| StorageError::ScopeDenied)?;
        training::authorize_read(read, ctx, p, &dataset)?;
    }
    Ok(())
}

/// The provider preflight recognizes only a host-registered, still-authorized
/// draw. Its request must also pass the normal isolated session and artifact checks.
pub(crate) fn authorized_draw(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    p: &ProjectId,
    operation: &Id,
) -> Result<bool, StorageError> {
    let Some(value) = read
        .evals()
        .eval_evidence(p, operation, CAPTURE_OPERATION)?
    else {
        return Ok(false);
    };
    let dataset: Id = serde_json::from_value(value).map_err(|_| StorageError::ScopeDenied)?;
    if !dataset.as_str().starts_with(training::PREFIX) {
        return Err(StorageError::ScopeDenied);
    }
    training::authorize_read(read, ctx, p, &dataset)?;
    Ok(true)
}
fn d(d: &Digest) -> String {
    format!("sha256:{}", d.as_str())
}

/// In-memory capture for a single new trial. Its fields cannot be filled from
/// a transcript or a caller-supplied reward.
pub(crate) struct OptimizedTrialCapture {
    dataset: Id,
    project: ProjectId,
    fresh: Id,
    model: Id,
    started_at: i64,
    recorder: RolloutEpisodeRecorder,
}
impl OptimizedTrialCapture {
    pub fn record_turn(
        &mut self,
        invocation: &ProviderInvocation,
        verifier: &CoreLlmPromptVerifier,
        messages: &[Message],
        opts: &RenderOptions<'_>,
        receipts: Vec<ToolReceiptRef>,
    ) -> Result<(), EngineRolloutCaptureError> {
        if invocation
            .result
            .binding
            .as_ref()
            .is_none_or(|b| b.model_id != self.model)
        {
            return Err(StorageError::ScopeDenied.into());
        }
        if let Some(obs) = &invocation.result.sampler_observation {
            for ids in [&obs.prompt_token_ids, &obs.sampled_token_ids] {
                let text = verifier
                    .tokenizer()
                    .decode(ids, false)
                    .map_err(|_| StorageError::ScopeDenied)?;
                rollout_capture::assert_canonical_redaction_clean(&text, &Redactor::new())?;
            }
        }
        self.recorder.record_turn_from_provider_invocation(
            invocation, verifier, messages, opts, None, receipts,
        )?;
        Ok(())
    }
}
impl EvalSupervisor {
    /// Called before the sampler dispatches its fresh trial. The existing
    /// dataset, control witness, owner and active instruction revision must agree.
    pub(crate) async fn begin_optimized_trial_capture(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        dataset: Id,
        fresh_trial: Id,
        policy: PolicyIdentity,
        retry_index: u32,
    ) -> Result<OptimizedTrialCapture, StorageError> {
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::command(), move |tx| {
            scope::authorize_tx(tx, &ctx)?;
            scope::project_tx(tx, &ctx, &project)?;
            let grant = training::approval(tx.evals(), &ctx, &project, &dataset)?
                .ok_or(StorageError::ScopeDenied)?;
            grant.validate_project(tx.projects(), &project)?;
            grant.active_suite(tx.instructions())?;
            if fresh_trial == grant.trial
                || trial::load_receipt(tx.evals(), &project, &fresh_trial)?.is_some()
            {
                return Err(StorageError::ScopeDenied);
            }
            let manifest = training_dataset::load_manifest(tx.evals(), &project, &dataset)?
                .ok_or(StorageError::ScopeDenied)?;
            let witness = task_qualification::load_qualified_witness(
                tx.evals(),
                &project,
                &dataset,
                &grant.case,
            )?
            .ok_or(StorageError::ScopeDenied)?;
            task_qualification::verify_witness_against_manifest(&witness, &manifest)
                .map_err(|_| StorageError::ScopeDenied)?;
            let [case] = manifest.splits.training.cases.as_slice() else {
                return Err(StorageError::ScopeDenied);
            };
            if case.identities.run_id.as_ref() != Some(&grant.trial)
                || case.harness.model_identity.as_ref() != Some(&grant.model)
                || witness.harness_digest.as_ref() != Some(&case.harness.harness_digest)
            {
                return Err(StorageError::ScopeDenied);
            }
            let task = TaskIdentity {
                task_id: case.lineage.task_id.as_str().into(),
                case_identity: d(&grant.case),
                lineage_id: case.lineage.lineage_id.as_str().into(),
                suite_id: witness.suite_id.as_str().into(),
                suite_revision: witness.suite_revision.as_str().into(),
                grader_digest: d(&witness.grader_digest),
                fixture_digest: d(&witness.fixture_digest),
                repo_state_digest: d(&case.repository_work_state.repository_state_digest),
                harness_revision: d(&case.harness.harness_digest),
                role_digest: d(&case.harness.role_digest),
                tool_schema_digest: d(&case.harness.tool_schema_digest),
            };
            let recorder = RolloutEpisodeRecorder::new(
                fresh_trial.as_str(),
                format!("episode-{}", fresh_trial.as_str()),
                dataset.as_str(),
                retry_index,
                task,
                policy,
            );
            let binding = json!(dataset);
            match tx
                .evals()
                .eval_evidence(&project, ctx.invocation_id(), CAPTURE_OPERATION)?
            {
                Some(old) if old != binding => return Err(StorageError::ScopeDenied),
                Some(_) => {}
                None => tx.evals().insert_eval_evidence(&EvalEvidence {
                    project_id: project.clone(),
                    run_id: ctx.invocation_id().clone(),
                    key: CAPTURE_OPERATION.into(),
                    body: binding,
                    calibration: None,
                })?,
            }
            Ok(OptimizedTrialCapture {
                dataset,
                project,
                model: grant.model,
                fresh: fresh_trial,
                started_at: tx.now_ms(),
                recorder,
            })
        })
        .await
    }

    /// Bind every captured attempt to the fresh executor's independently scored
    /// receipt, then atomically recheck the grant and publish its local bundle.
    pub(crate) async fn finish_optimized_trial_capture(
        &self,
        ctx: &InvocationContext,
        capture: OptimizedTrialCapture,
    ) -> Result<Id, StorageError> {
        let ctx = ctx.clone();
        store::write(&self.store, WriteOptions::command(), move |tx| {
            let OptimizedTrialCapture {
                dataset,
                project,
                fresh,
                model,
                started_at,
                mut recorder,
            } = capture;
            scope::authorize_tx(tx, &ctx)?;
            scope::project_tx(tx, &ctx, &project)?;
            let grant = training::approval(tx.evals(), &ctx, &project, &dataset)?
                .ok_or(StorageError::ScopeDenied)?;
            grant.validate_project(tx.projects(), &project)?;
            grant.active_suite(tx.instructions())?;
            if tx.running_image() != Some(grant.producer.clone()) {
                return Err(StorageError::ScopeDenied);
            }
            let source = trial::load_receipt(tx.evals(), &project, &grant.trial)?
                .ok_or(StorageError::ScopeDenied)?;
            let r = trial::load_receipt(tx.evals(), &project, &fresh)?
                .ok_or(StorageError::ScopeDenied)?;
            if r.id == source.id
                || r.owner != grant.actor
                || r.subject != source.subject
                || r.subject_revision != grant.candidate
                || r.case_identity.as_ref() != Some(&grant.case)
                || r.snapshot != source.snapshot
                || r.settings != source.settings
                || r.configuration.instructions_digest != source.configuration.instructions_digest
                || r.configuration.effective_models != [model.clone()]
                || r.measurement != source.measurement
                || r.measurement_binding.as_ref() != Some(&grant.measurement)
                || !r.isolation_verified
                || !r.outcome.as_ref().is_some_and(|o| o.is_completed())
                || r.unavailable.is_some()
                || r.steps.len() != recorder.turns.len()
            {
                return Err(StorageError::ScopeDenied);
            }
            for (step, turn) in r.steps.iter().zip(&mut recorder.turns) {
                let step = trial::load_step(tx.evals(), &project, &fresh, step)?
                    .ok_or(StorageError::ScopeDenied)?;
                if let Some(tool) = step.action.get("operation").and_then(|v| v.as_str()) {
                    let digest =
                        canonical_digest(&json!(step)).map_err(|_| StorageError::ScopeDenied)?;
                    turn.tool_receipts = vec![ToolReceiptRef {
                        call_id: step.id.as_str().into(),
                        tool_name: tool.into(),
                        receipt_digest: format!("sha256:{digest}"),
                        outcome: if step.observation.get("error").is_some() {
                            "error"
                        } else {
                            "returned"
                        }
                        .into(),
                    }];
                }
                let i = step.inference.ok_or(StorageError::ScopeDenied)?;
                let a = tx
                    .usage()
                    .inference_attempt(&i.attempt)?
                    .ok_or(StorageError::ScopeDenied)?;
                if i.attempt.as_str() != turn.attempt_id
                    || a.created_at_ms < started_at
                    || a.project_id.as_ref() != Some(&project)
                    || a.actor_id != grant.actor
                    || a.request_id != i.request
                    || a.catalog_model_id != model
                {
                    return Err(StorageError::ScopeDenied);
                }
            }
            let manifest = training_dataset::load_manifest(tx.evals(), &project, &dataset)?
                .ok_or(StorageError::ScopeDenied)?;
            let witness = task_qualification::load_qualified_witness(
                tx.evals(),
                &project,
                &dataset,
                &grant.case,
            )?
            .ok_or(StorageError::ScopeDenied)?;
            task_qualification::verify_witness_against_manifest(&witness, &manifest)
                .map_err(|_| StorageError::ScopeDenied)?;
            let evidence = canonical_digest(&json!([witness.evidence_digest, r]))
                .map_err(|_| StorageError::ScopeDenied)?;
            let episode = recorder
                .finalize(RewardRecord {
                    score: r.score.ok_or(StorageError::ScopeDenied)?,
                    passed: r.passed.ok_or(StorageError::ScopeDenied)?,
                    grader_digest: d(&r.measurement),
                    evidence_digest: format!("sha256:{evidence}"),
                    reproducible: witness.reproducible,
                    outcome_kind: EpisodeOutcomeKind::Completed,
                })
                .map_err(|_| StorageError::ScopeDenied)?;
            let redactor = Redactor::new();
            let permission =
                canonical_digest(&json!(grant)).map_err(|_| StorageError::ScopeDenied)?;
            let bundle = rollout_capture::seal_rollout_bundle(
                RolloutInterchangeBundle {
                    schema_version: String::new(),
                    producer_repo: "DevWorks".into(),
                    producer_revision: grant.producer.as_str().into(),
                    dataset_manifest_digest: d(&manifest.manifest_digest),
                    fixture_digest: String::new(),
                    split: training_dataset::DatasetSplit::Training,
                    permissions: DataPermissionBinding {
                        training_authorized: true,
                        derived_data_authorized: true,
                        destination: RolloutDestination::LocalNativeTraining,
                        external_use_approved: false,
                        permission_digest: format!("sha256:{permission}"),
                        denied_or_quarantined: false,
                    },
                    episodes: vec![episode],
                },
                &redactor,
            )
            .map_err(|_| StorageError::ScopeDenied)?;
            let id = bundle_id(&dataset, &fresh)?;
            match tx.evals().eval_evidence(&project, &id, SOURCE)? {
                Some(v) if v != json!(dataset) => return Err(StorageError::ScopeDenied),
                None => tx.evals().insert_eval_evidence(&EvalEvidence {
                    project_id: project.clone(),
                    run_id: id.clone(),
                    key: SOURCE.into(),
                    body: json!(dataset),
                    calibration: None,
                })?,
                _ => {}
            }
            let key = format!("optimization/captured/{}", bundle.fixture_digest);
            if tx
                .evals()
                .eval_evidence(&project, &dataset, &key)?
                .is_none()
            {
                tx.evals().insert_eval_evidence(&EvalEvidence {
                    project_id: project.clone(),
                    run_id: dataset.clone(),
                    key,
                    body: json!(true),
                    calibration: None,
                })?;
            }
            rollout_capture::persist_rollout_bundle(
                tx,
                &project,
                &id,
                std::slice::from_ref(&project),
                &bundle,
                &redactor,
            )?;
            Ok(id)
        })
        .await
    }
}

/// Scoped to the fresh native trial's provider calls. Receipt replay has no
/// sampler telemetry and cannot enter this recorder.
pub(crate) struct LiveCapture {
    capture: std::sync::Mutex<Option<OptimizedTrialCapture>>,
    verifier: std::sync::Arc<CoreLlmPromptVerifier>,
}
impl LiveCapture {
    pub(crate) fn new(
        capture: OptimizedTrialCapture,
        verifier: std::sync::Arc<CoreLlmPromptVerifier>,
    ) -> Self {
        Self {
            capture: std::sync::Mutex::new(Some(capture)),
            verifier,
        }
    }
    pub(crate) fn observe(
        &self,
        live: &ProviderInvocation,
        preamble: &str,
        call: &devworks_core::ports::mcp::SamplingCall,
    ) -> Result<String, EngineRolloutCaptureError> {
        let instructions = match &call.system_prompt {
            Some(s) => format!("{preamble}\n\n{s}"),
            None => preamble.into(),
        };
        let mut messages = vec![Message::system(instructions)];
        for m in &call.messages {
            messages.push(if m.assistant {
                Message::assistant(m.text.clone())
            } else {
                Message::user(m.text.clone())
            });
        }
        self.capture
            .lock()
            .map_err(|_| StorageError::Busy)?
            .as_mut()
            .ok_or(StorageError::ScopeDenied)?
            .record_turn(
                live,
                &self.verifier,
                &messages,
                &RenderOptions::generation(),
                vec![],
            )?;
        self.verifier
            .tokenizer()
            .decode(
                &live
                    .result
                    .sampler_observation
                    .as_ref()
                    .ok_or(EngineRolloutCaptureError::MissingSamplerObservation)?
                    .sampled_token_ids,
                true,
            )
            .map_err(|_| StorageError::ScopeDenied.into())
    }
    pub(crate) fn take(&self) -> Result<OptimizedTrialCapture, StorageError> {
        self.capture
            .lock()
            .map_err(|_| StorageError::Busy)?
            .take()
            .ok_or(StorageError::ScopeDenied)
    }
}

/// Revalidate a previously exported bundle at the training consumer. Look up the
/// immutable manifest across projects so omitting the source project cannot bypass
/// a revocation. Only the captured digest may enter the pilot.
pub(crate) fn verify_imports(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    sources: &[ProjectId],
    digests: &[(String, String)],
) -> Result<(), StorageError> {
    use devworks_core::services::evals::sealed_comparison::{
        list_all_store_project_ids, spent_split_ledger_run_id,
    };
    let ledger = spent_split_ledger_run_id();
    let projects = list_all_store_project_ids(read.projects())?;
    for (manifest, bundle) in digests {
        for p in &projects {
            let Some(v) = read.evals().eval_evidence(
                p,
                &ledger,
                &format!("optimization/training-manifest/{manifest}"),
            )?
            else {
                continue;
            };
            if !sources.contains(p) {
                return Err(StorageError::ScopeDenied);
            }
            scope::project(read, ctx, p)?;
            let dataset: Id = serde_json::from_value(v).map_err(|_| StorageError::ScopeDenied)?;
            training::authorize_read(read, ctx, p, &dataset)?;
            if read.evals().eval_evidence(
                p,
                &dataset,
                &format!("optimization/captured/{bundle}"),
            )? != Some(json!(true))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
    }
    Ok(())
}
