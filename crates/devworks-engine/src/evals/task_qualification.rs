//! Engine orchestration for qualifying replayable frozen tasks and publishing immutable,
//! training-only reward witnesses (`devworks.qualified_task_reward_witness.v1`, DW-474).
//!
//! Responsibilities:
//! - Bridge frozen trials (`FrozenTrial`), frozen training dataset manifests
//!   (`TrainingDatasetManifest`, DW-473), and clean-reset control runs (`TaskQualificationRun`)
//!   into verified `TaskQualificationInput` records with automatic forbidden-plaintext leak guards.
//! - Enforce caller, owner project, and case project scope against the coherent `ApplicationStore`
//!   on read snapshots AND inside write transactions (closing TOCTOU windows before commit).
//! - Persist immutable training-only reward witnesses under
//!   `training_qualification/witness/<case_identity>`, strictly refusing `SealedFinal` and
//!   `Development` cases, secret/expected-answer/grader leaks, and non-reproducible controls.
//! - Enforce per-project scope and cross-component manifest/digest verification on every load.

use super::{EvalSupervisor, scope};
use crate::{
    store,
    trials::{FrozenTrial, qualification::TaskQualificationRun},
};
use devworks_core::{
    authority::redact::Redactor,
    context::InvocationContext,
    ports::storage::{StorageError, WriteOptions},
    protocol::{Id, ProjectId, provider::Digest},
    services::evals::{
        task_qualification::{
            self, QualifiedTaskRewardWitness, TaskQualificationError, TaskQualificationInput,
        },
        training_dataset::{self, TrainingDatasetManifest},
    },
};
use std::fmt;

/// Error returned by the engine task qualification witness publication pipeline.
#[derive(Clone, Debug)]
pub enum EngineTaskQualificationError {
    Storage(StorageError),
    Qualification(TaskQualificationError),
}

impl From<StorageError> for EngineTaskQualificationError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}

impl From<TaskQualificationError> for EngineTaskQualificationError {
    fn from(value: TaskQualificationError) -> Self {
        Self::Qualification(value)
    }
}

impl fmt::Display for EngineTaskQualificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Qualification(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for EngineTaskQualificationError {}

/// Construct a [`TaskQualificationInput`] from an immutable [`TrainingDatasetManifest`], the
/// corresponding [`FrozenTrial`], and its clean-reset [`TaskQualificationRun`].
///
/// Verifies that the frozen trial's `case_identity`, `fixture_digest`, and `grader_digest` match
/// the frozen manifest record, that `run` was executed against `snapshot` (matching its
/// `case_identity`, `fixture_digest`, `snapshot_identity`, and per-verdict initial state digests),
/// and populates `forbidden_plaintext_fragments` from the trial's private grading material so
/// witness publication refuses any accidental leakage.
///
/// Preserves the manifest case's exact `split` so downstream witness publication enforces the
/// training-only gate (`SealedFinal` and `Development` are refused).
pub fn qualification_input_from_manifest_and_run(
    manifest: &TrainingDatasetManifest,
    snapshot: &FrozenTrial,
    run: &TaskQualificationRun,
    producer_revision: String,
    harness_digest: Option<Digest>,
) -> Result<TaskQualificationInput, TaskQualificationError> {
    manifest
        .verify_digest()
        .map_err(TaskQualificationError::ManifestIntegrity)?;

    let case_identity = snapshot.case_identity();
    let case = manifest
        .splits
        .training
        .cases
        .iter()
        .chain(&manifest.splits.development.cases)
        .chain(&manifest.splits.sealed_final.cases)
        .find(|c| c.identities.case_identity == case_identity)
        .ok_or(TaskQualificationError::ManifestCaseNotFound)?;

    let fixture_digest = snapshot.fixture_digest();
    let grader_digest = snapshot.measurement_digest(&case.identities.grader_id);
    if case.identities.fixture_digest != fixture_digest
        || case.identities.grader_digest != grader_digest
    {
        return Err(TaskQualificationError::ManifestBindingMismatch(
            "frozen trial fixture_digest or grader_digest does not match dataset manifest".into(),
        ));
    }

    run.verify_bound_to(snapshot)
        .map_err(TaskQualificationError::ManifestBindingMismatch)?;

    Ok(TaskQualificationInput {
        dataset_id: manifest.dataset_id.clone(),
        dataset_manifest_digest: manifest.manifest_digest.clone(),
        split: case.split,
        project_id: case.lineage.project_id.clone(),
        case_id: case.identities.case_id.clone(),
        case_identity,
        task_id: case.lineage.task_id.clone(),
        lineage_id: case.lineage.lineage_id.clone(),
        suite_id: case.identities.suite_id.clone(),
        suite_revision: case.identities.suite_revision.clone(),
        fixture_digest,
        grader_id: case.identities.grader_id.clone(),
        grader_digest,
        producer_revision,
        harness_digest,
        control_verdicts: run.verdicts.clone(),
        forbidden_plaintext_fragments: TaskQualificationRun::forbidden_plaintext_fragments(
            snapshot,
        ),
    })
}

impl EvalSupervisor {
    /// Authorize caller, owner project, and case project scope against the store, verify the
    /// qualification control verdicts against the persisted immutable `TrainingDatasetManifest`
    /// (`DatasetSplit::Training` ONLY), re-verify scope and manifest inside the write transaction
    /// to close TOCTOU windows, and persist the immutable training-only reward witness under
    /// `training_qualification/witness/<case_identity>`.
    pub async fn publish_qualified_task_witness(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        input: TaskQualificationInput,
        redactor: Redactor,
    ) -> Result<QualifiedTaskRewardWitness, EngineTaskQualificationError> {
        let read_ctx = ctx.clone();
        let read_owner = owner_project.clone();
        let read_case_project = input.project_id.clone();
        let read_dataset_id = input.dataset_id.clone();

        let manifest = store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &read_ctx)?;
            scope::project(snapshot, &read_ctx, &read_owner)?;
            scope::project(snapshot, &read_ctx, &read_case_project)?;
            training_dataset::load_manifest(snapshot.evals(), &read_owner, &read_dataset_id)
        })
        .await?
        .ok_or_else(|| {
            EngineTaskQualificationError::Qualification(
                TaskQualificationError::ManifestBindingMismatch(
                    "persisted training dataset manifest not found".into(),
                ),
            )
        })?;

        let witness =
            task_qualification::build_qualified_task_reward_witness(&input, &manifest, &redactor)?;

        let write_ctx = ctx.clone();
        let to_persist = witness.clone();
        let persist_redactor = redactor.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            // Close TOCTOU window: re-verify caller, owner_project, case project, and the
            // persisted immutable manifest inside the write transaction before committing.
            scope::authorize_tx(tx, &write_ctx)?;
            scope::project_tx(tx, &write_ctx, &owner_project)?;
            scope::project_tx(tx, &write_ctx, &to_persist.project_id)?;
            let tx_manifest = training_dataset::load_manifest(
                tx.evals(),
                &owner_project,
                &to_persist.dataset_id,
            )?
            .ok_or_else(|| {
                StorageError::InvalidRecord(
                    "persisted training dataset manifest missing during witness commit".into(),
                )
            })?;
            task_qualification::persist_qualified_witness(
                tx,
                &owner_project,
                &to_persist,
                &tx_manifest,
                &persist_redactor,
            )
        })
        .await?;

        Ok(witness)
    }

    /// Load and verify a persisted training-only [`QualifiedTaskRewardWitness`], enforcing caller
    /// scope for `owner_project` AND `witness.project_id` and cross-verifying the witness against
    /// its persisted immutable `TrainingDatasetManifest`.
    pub async fn load_qualified_task_witness(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        dataset_id: Id,
        case_identity: Digest,
    ) -> Result<Option<QualifiedTaskRewardWitness>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            super::runs::optimization::training::authorize_read(
                snapshot,
                &ctx,
                &owner_project,
                &dataset_id,
            )?;
            let Some(witness) = task_qualification::load_qualified_witness(
                snapshot.evals(),
                &owner_project,
                &dataset_id,
                &case_identity,
            )?
            else {
                return Ok(None);
            };
            scope::project(snapshot, &ctx, &witness.project_id)?;
            let manifest =
                training_dataset::load_manifest(snapshot.evals(), &owner_project, &dataset_id)?
                    .ok_or_else(|| {
                        StorageError::InvalidRecord(
                            "persisted training dataset manifest missing for reward witness".into(),
                        )
                    })?;
            task_qualification::verify_witness_against_manifest(&witness, &manifest)
                .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
            Ok(Some(witness))
        })
        .await
    }
}
