//! Engine orchestration for freezing approved evaluation cases into immutable, split-isolated
//! training datasets (DW-473).
//!
//! Responsibilities:
//! - Enforce caller and per-candidate project scope against the coherent `ApplicationStore` on
//!   both read and write transactions (closing TOCTOU windows before persistence).
//! - Bridge frozen native trial fixtures (`FrozenTrial`) and approved suite measurements
//!   (`ResolvedSuite`) into `DatasetCaseCandidate` records without exposing private grading
//!   material, while verifying optional [`TrialReceipt`] and approved `suite.case_projects`
//!   bindings.
//! - Run the deterministic freeze/redaction/permission pipeline in `devworks-core` and persist
//!   only approved manifests, exportable `training`/`development` bundles, and sanitized
//!   quarantine/refusal audit records via `EvalRepository::insert_eval_evidence`.
//! - Never persist `sealed_final` payloads, denied project outputs, or secret bytes, and enforce
//!   per-case/per-exclusion project scope on all dataset read paths.

use super::{EvalSupervisor, scope};
use crate::{store, trials::FrozenTrial};
use devworks_core::{
    authority::redact::Redactor,
    context::InvocationContext,
    fingerprint::canonical_digest,
    ports::storage::{StorageError, WriteOptions},
    protocol::{Id, ProjectId, provider::Digest},
    services::evals::{
        measurement::ResolvedSuite,
        training_dataset::{
            self, CaseDataSurfaces, DataPermissions, DatasetCaseCandidate, DatasetFreezeRequest,
            DatasetSplit, FrozenEvalIdentities, FrozenTrainingDataset, HarnessIdentity,
            QuarantineAuditRecord, RepositoryWorkState, TaskLineage, TrainingDatasetError,
            TrainingDatasetManifest, TrainingSplitExport,
        },
        trial::TrialReceipt,
    },
};
use serde_json::{Value, json};
use std::fmt;

/// Error returned by the engine training dataset freeze pipeline.
#[derive(Clone, Debug)]
pub enum EngineTrainingDatasetError {
    Storage(StorageError),
    Dataset(TrainingDatasetError),
}

impl From<StorageError> for EngineTrainingDatasetError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}

impl From<TrainingDatasetError> for EngineTrainingDatasetError {
    fn from(value: TrainingDatasetError) -> Self {
        Self::Dataset(value)
    }
}

impl fmt::Display for EngineTrainingDatasetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Dataset(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EngineTrainingDatasetError {}

/// Inputs required to project a frozen native trial fixture and approved suite into a
/// [`DatasetCaseCandidate`].
#[derive(Clone, Debug)]
pub struct TrialCandidateSpec {
    pub split: DatasetSplit,
    pub case_id: Id,
    pub check_id: Id,
    pub lineage: TaskLineage,
    pub repository_id: Id,
    pub base_commit: String,
    pub work_state_digest: Digest,
    pub work_root_id: Option<Id>,
    pub harness: HarnessIdentity,
    pub permissions: DataPermissions,
    pub resolved_prompts: Option<Value>,
    pub broker_output: Option<Value>,
    pub sampled_tokens: Option<Value>,
    pub rewards: Option<Value>,
    pub derived_artifacts: Option<Value>,
}

/// Construct a [`DatasetCaseCandidate`] from a frozen trial snapshot, its approved suite
/// measurement, and optional recorded [`TrialReceipt`].
///
/// Private grading material (`TrialCase::grade`) is never copied into `source_payload`; only its
/// immutable `grader_digest` (`FrozenTrial::measurement_digest`) enters the dataset record.
/// When `receipt` is provided, every binding field (`project`, `snapshot`, `fixture`,
/// `case_identity`, `check_id`, `measurement`, `measurement_binding`, `isolation_verified`,
/// `unavailable`) is verified against the frozen trial and suite. When `suite.case_projects` is
/// populated, the matching approved case entry (`project`, `snapshot`, `fixture`, `check_id`,
/// `scorer_digest`) is also verified.
pub fn candidate_from_frozen_trial(
    suite: &ResolvedSuite,
    frozen: &FrozenTrial,
    receipt: Option<&TrialReceipt>,
    spec: TrialCandidateSpec,
) -> Result<DatasetCaseCandidate, TrainingDatasetError> {
    let private = frozen.private_snapshot();
    let source_payload = json!({
        "task": private.task,
        "files": private.files,
        "sourceFiles": private.source_files,
        "newPaths": private.new_paths,
        "readOnly": private.read_only,
    });
    let fixture_provenance = json!({
        "source": private.source,
        "capturedAtMs": private.captured_at_ms,
        "readOnly": private.read_only,
        "checksPass": private.checks_pass,
        "reviewApproved": private.review_approved,
    });
    let repository_state_digest = canonical_digest(&json!({
        "files": private.files,
        "sourceFiles": private.source_files,
        "newPaths": private.new_paths,
    }))
    .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))
    .and_then(|hex| {
        Digest::try_from(hex).map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))
    })?;
    let fixture_provenance_digest = canonical_digest(&fixture_provenance)
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))
        .and_then(|hex| {
            Digest::try_from(hex)
                .map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))
        })?;
    let case_identity = frozen.case_identity();
    let fixture_digest = frozen.fixture_digest();
    let grader_digest = frozen.measurement_digest(&spec.check_id);
    let case_snapshot_digest = Digest::try_from(frozen.identity().to_owned())
        .map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))?;
    let measurement_binding = suite
        .measurement
        .binding()
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;

    if !suite.case_projects.is_empty() {
        let expected = suite
            .case_projects
            .values()
            .find(|entry| entry.case_identity == case_identity)
            .ok_or_else(|| {
                TrainingDatasetError::IntegrityViolation(
                    "trial case is not declared in approved suite case_projects".into(),
                )
            })?;
        if expected.project != spec.lineage.project_id
            || expected.snapshot.as_ref().map(Digest::as_str) != Some(frozen.identity())
            || expected.fixture.as_ref() != Some(&fixture_digest)
            || !expected.permits(&spec.check_id, &grader_digest)
        {
            return Err(TrainingDatasetError::IntegrityViolation(
                "trial candidate does not match approved suite case_projects entry".into(),
            ));
        }
    }

    let (run_id, run_digest) = match receipt {
        Some(r) => {
            if r.project != spec.lineage.project_id
                || r.snapshot.as_str() != frozen.identity()
                || r.fixture != fixture_digest
                || r.case_identity.as_ref() != Some(&case_identity)
                || r.check_id != spec.check_id
                || r.measurement != grader_digest
                || r.measurement_binding.as_ref() != Some(&measurement_binding)
                || !r.isolation_verified
                || r.unavailable.is_some()
            {
                return Err(TrainingDatasetError::IntegrityViolation(
                    "trial receipt does not match frozen trial, check, or suite binding".into(),
                ));
            }
            let value = serde_json::to_value(r)
                .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
            let hex = canonical_digest(&value)
                .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
            let d = Digest::try_from(hex)
                .map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))?;
            (Some(r.id.clone()), Some(d))
        }
        None => (None, None),
    };

    Ok(DatasetCaseCandidate {
        split: spec.split,
        lineage: spec.lineage,
        identities: FrozenEvalIdentities {
            suite_id: suite.snapshot.id.clone(),
            suite_revision: suite.snapshot.revision.clone(),
            suite_content_digest: suite.measurement.suite_content.clone(),
            case_id: spec.case_id,
            case_identity,
            case_snapshot_digest,
            grader_id: spec.check_id,
            grader_digest,
            fixture_digest,
            fixture_provenance_digest,
            run_id,
            run_digest,
            measurement_binding: Some(measurement_binding),
        },
        repository_work_state: RepositoryWorkState {
            repository_id: spec.repository_id,
            base_commit: spec.base_commit,
            repository_state_digest,
            work_state_digest: spec.work_state_digest,
            work_root_id: spec.work_root_id,
        },
        harness: spec.harness,
        permissions: spec.permissions,
        surfaces: CaseDataSurfaces {
            source_payload,
            fixture_provenance,
            resolved_prompts: spec.resolved_prompts,
            broker_output: spec.broker_output,
            sampled_tokens: spec.sampled_tokens,
            rewards: spec.rewards,
            derived_artifacts: spec.derived_artifacts,
        },
    })
}

impl EvalSupervisor {
    /// Authorize caller and candidate project visibility against the store, freeze approved cases
    /// into a deterministic training dataset, re-verify authorization and active project scope
    /// inside the write transaction, and persist only approved manifest/splits and sanitized
    /// quarantine/refusal audit records.
    ///
    /// When a freeze is refused (e.g. cross-split overlap, denied project output, detected secret,
    /// or unapproved source/derived/destination), ONLY the sanitized content-addressed refusal
    /// audit record (`training_dataset/refusal/<audit_digest>`) is persisted; no manifest, split
    /// bundle, attached quarantine record, denied project payload, or secret bytes enter storage.
    pub async fn freeze_training_dataset(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        mut request: DatasetFreezeRequest,
        redactor: Redactor,
    ) -> Result<FrozenTrainingDataset, EngineTrainingDatasetError> {
        let auth_ctx = ctx.clone();
        let auth_owner = owner_project.clone();
        let candidate_projects: Vec<ProjectId> = request
            .candidates
            .iter()
            .map(|c| c.lineage.project_id.clone())
            .collect();

        // Enforce store-backed caller & project scope before running freeze/export.
        let project_allowed = store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &auth_ctx)?;
            scope::project(snapshot, &auth_ctx, &auth_owner)?;
            let mut visibility = Vec::with_capacity(candidate_projects.len());
            for project in &candidate_projects {
                match scope::project(snapshot, &auth_ctx, project) {
                    Ok(()) => visibility.push(true),
                    Err(StorageError::ScopeDenied) => visibility.push(false),
                    Err(other) => return Err(other),
                }
            }
            Ok(visibility)
        })
        .await?;

        for (candidate, visible) in request.candidates.iter_mut().zip(project_allowed) {
            if !visible {
                candidate.permissions.project_approved = false;
            }
        }

        let write_ctx = ctx.clone();
        match training_dataset::freeze_training_dataset(&request, &redactor) {
            Ok(frozen) => {
                let to_persist = frozen.clone();
                let persist_redactor = redactor.clone();
                store::write(&self.store, WriteOptions::host_state(), move |tx| {
                    // Close TOCTOU window: re-verify caller, owner_project, and every admitted
                    // case's project inside the write transaction before committing.
                    scope::authorize_tx(tx, &write_ctx)?;
                    scope::project_tx(tx, &write_ctx, &owner_project)?;
                    for case in to_persist
                        .manifest
                        .splits
                        .training
                        .cases
                        .iter()
                        .chain(&to_persist.manifest.splits.development.cases)
                        .chain(&to_persist.manifest.splits.sealed_final.cases)
                    {
                        scope::project_tx(tx, &write_ctx, &case.lineage.project_id)?;
                    }
                    super::runs::optimization::training::reserve_dataset_holdouts(
                        tx,
                        &owner_project,
                        &to_persist.manifest,
                    )?;
                    training_dataset::persist_frozen_dataset(
                        tx,
                        &owner_project,
                        &to_persist,
                        &persist_redactor,
                    )
                })
                .await?;
                Ok(frozen)
            }
            Err(err) => {
                if let Some(audit) = err.quarantine_audit().cloned() {
                    let persist_redactor = redactor.clone();
                    let persist_result =
                        store::write(&self.store, WriteOptions::host_state(), move |tx| {
                            scope::authorize_tx(tx, &write_ctx)?;
                            scope::project_tx(tx, &write_ctx, &owner_project)?;
                            // Never let an audit-persistence conflict mask the primary refusal.
                            let _ = training_dataset::persist_quarantine_audit(
                                tx,
                                &owner_project,
                                &audit,
                                &persist_redactor,
                            );
                            Ok(())
                        })
                        .await;
                    if let Err(StorageError::ScopeDenied) = persist_result {
                        return Err(EngineTrainingDatasetError::Storage(
                            StorageError::ScopeDenied,
                        ));
                    }
                }
                Err(EngineTrainingDatasetError::Dataset(err))
            }
        }
    }

    /// Load and verify a persisted immutable training dataset manifest, enforcing project scope
    /// for `project` AND every case and exclusion `project_id` present in the manifest.
    pub async fn load_training_dataset_manifest(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        dataset_id: Id,
    ) -> Result<Option<TrainingDatasetManifest>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &project)?;
            super::runs::optimization::training::authorize_read(
                snapshot,
                &ctx,
                &project,
                &dataset_id,
            )?;
            let Some(manifest) =
                training_dataset::load_manifest(snapshot.evals(), &project, &dataset_id)?
            else {
                return Ok(None);
            };
            for case in manifest
                .splits
                .training
                .cases
                .iter()
                .chain(&manifest.splits.development.cases)
                .chain(&manifest.splits.sealed_final.cases)
            {
                scope::project(snapshot, &ctx, &case.lineage.project_id)?;
            }
            for exclusion in &manifest.exclusions {
                scope::project(snapshot, &ctx, &exclusion.project_id)?;
            }
            Ok(Some(manifest))
        })
        .await
    }

    /// Load and verify a persisted sanitized quarantine audit record attached to a frozen dataset,
    /// enforcing project scope for `project` AND every exclusion `project_id`.
    pub async fn load_training_dataset_quarantine(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        dataset_id: Id,
    ) -> Result<Option<QuarantineAuditRecord>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &project)?;
            let Some(audit) =
                training_dataset::load_quarantine_audit(snapshot.evals(), &project, &dataset_id)?
            else {
                return Ok(None);
            };
            for exclusion in &audit.exclusions {
                scope::project(snapshot, &ctx, &exclusion.project_id)?;
            }
            Ok(Some(audit))
        })
        .await
    }

    /// Load and verify a persisted content-addressed refusal audit record by `audit_digest`,
    /// enforcing project scope for `project` AND every exclusion `project_id`.
    pub async fn load_training_dataset_refusal(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        dataset_id: Id,
        audit_digest: Digest,
    ) -> Result<Option<QuarantineAuditRecord>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &project)?;
            let Some(audit) = training_dataset::load_refusal_audit(
                snapshot.evals(),
                &project,
                &dataset_id,
                &audit_digest,
            )?
            else {
                return Ok(None);
            };
            for exclusion in &audit.exclusions {
                scope::project(snapshot, &ctx, &exclusion.project_id)?;
            }
            Ok(Some(audit))
        })
        .await
    }

    /// Load and verify an exportable split bundle (`training` or `development`), enforcing
    /// project scope for `project` AND every case `project_id` present in the split.
    /// Explicitly refuses `DatasetSplit::SealedFinal` with `StorageError::ScopeDenied`.
    pub async fn load_training_dataset_split(
        &self,
        ctx: &InvocationContext,
        project: ProjectId,
        dataset_id: Id,
        split: DatasetSplit,
    ) -> Result<Option<TrainingSplitExport>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &project)?;
            super::runs::optimization::training::authorize_read(
                snapshot,
                &ctx,
                &project,
                &dataset_id,
            )?;
            let Some(export) = training_dataset::load_split_export(
                snapshot.evals(),
                &project,
                &dataset_id,
                split,
            )?
            else {
                return Ok(None);
            };
            for case in &export.cases {
                scope::project(snapshot, &ctx, &case.record.lineage.project_id)?;
            }
            Ok(Some(export))
        })
        .await
    }
}
