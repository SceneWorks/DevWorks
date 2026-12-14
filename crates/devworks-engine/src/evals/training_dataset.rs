//! Engine orchestration for freezing approved evaluation cases into immutable, split-isolated
//! training datasets (DW-473).
//!
//! Responsibilities:
//! - Enforce caller and per-candidate project scope against the coherent `ApplicationStore`.
//! - Bridge frozen native trial fixtures (`FrozenTrial`) and approved suite measurements
//!   (`ResolvedSuite`) into `DatasetCaseCandidate` records without exposing private grading material.
//! - Run the deterministic freeze/redaction/permission pipeline in `devworks-core` and persist
//!   only approved manifests, exportable `training`/`development` bundles, and sanitized
//!   quarantine audit records via `EvalRepository::insert_eval_evidence`.
//! - Never persist `sealed_final` payloads, denied project outputs, or secret bytes.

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
    let case_snapshot_digest = Digest::try_from(frozen.identity().to_owned())
        .map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))?;
    let measurement_binding = suite
        .measurement
        .binding()
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
    let (run_id, run_digest) = match receipt {
        Some(r) => {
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
            case_identity: frozen.case_identity(),
            case_snapshot_digest,
            grader_id: spec.check_id.clone(),
            grader_digest: frozen.measurement_digest(&spec.check_id),
            fixture_digest: frozen.fixture_digest(),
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
    /// into a deterministic training dataset, and persist only approved manifest/splits and
    /// sanitized quarantine audit records.
    ///
    /// When a freeze is refused (e.g. cross-split overlap, denied project output, detected secret,
    /// or unapproved source/derived/destination), ONLY the sanitized quarantine audit record is
    /// persisted; no manifest, split bundle, denied project payload, or secret bytes enter storage.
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

        match training_dataset::freeze_training_dataset(&request, &redactor) {
            Ok(frozen) => {
                let to_persist = frozen.clone();
                let persist_redactor = redactor.clone();
                store::write(&self.store, WriteOptions::host_state(), move |tx| {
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
                    store::write(&self.store, WriteOptions::host_state(), move |tx| {
                        training_dataset::persist_quarantine_audit(
                            tx,
                            &owner_project,
                            &audit,
                            &persist_redactor,
                        )
                    })
                    .await?;
                }
                Err(EngineTrainingDatasetError::Dataset(err))
            }
        }
    }

    /// Load and verify a persisted immutable training dataset manifest.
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
            training_dataset::load_manifest(snapshot.evals(), &project, &dataset_id)
        })
        .await
    }

    /// Load and verify a persisted sanitized quarantine audit record.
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
            training_dataset::load_quarantine_audit(snapshot.evals(), &project, &dataset_id)
        })
        .await
    }

    /// Load and verify an exportable split bundle (`training` or `development`).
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
            training_dataset::load_split_export(snapshot.evals(), &project, &dataset_id, split)
        })
        .await
    }
}
