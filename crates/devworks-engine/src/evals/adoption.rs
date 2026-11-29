//! Publish only the results of native paired executions through the ordinary evaluation owner.
use super::*;
use devworks_core::ports::storage::{ConfigScope, WriteOptions};
use devworks_core::services::evals::adoption::{self, Change};
use devworks_core::services::evals::comparison::NativeTrialPair;

impl EvalSupervisor {
    /// Capture current effective measurement inputs before submitting either arm.
    pub async fn proposal_preparation(
        &self,
        ctx: &InvocationContext,
        scope: ConfigScope,
        change: Change,
    ) -> Result<String, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            if ctx.root_id().is_some()
                || ctx
                    .project_id()
                    .is_some_and(|p| Some(p) != scope.project_id())
            {
                return Err(StorageError::ScopeDenied);
            }
            if let Some(p) = scope.project_id() {
                scope::project(snapshot, &ctx, p)?;
            }
            adoption::preparation(snapshot, &scope, &change)
        })
        .await
    }

    /// Rehydrate native receipts and calibrated rubric selections before storing the
    /// comparison. The pre-run preparation must still describe the active proposal inputs.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_proposal_comparison(
        &self,
        ctx: &InvocationContext,
        scope: ConfigScope,
        change: Change,
        prepared: String,
        project: ProjectId,
        definition: ComparisonDefinition,
        pairs: Vec<NativeTrialPair>,
        rubrics: Vec<RubricSelection>,
    ) -> Result<(), StorageError> {
        self.record_checked_proposal_comparison(
            ctx,
            scope,
            change,
            prepared,
            project,
            definition,
            pairs,
            rubrics,
            |_, _, _| Ok(()),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn record_checked_proposal_comparison(
        &self,
        ctx: &InvocationContext,
        scope: ConfigScope,
        change: Change,
        prepared: String,
        project: ProjectId,
        definition: ComparisonDefinition,
        pairs: Vec<NativeTrialPair>,
        rubrics: Vec<RubricSelection>,
        check: impl FnOnce(
            &mut dyn devworks_core::ports::storage::WriteTransaction,
            &Change,
            &ComparisonEvidence,
        ) -> Result<(), StorageError>
        + Send
        + 'static,
    ) -> Result<(), StorageError> {
        let cohorts = ComparisonCohorts::NativeTrials {
            project_id: project.clone(),
            pairs,
        };
        let evidence = self
            .compare_with_rubrics(ctx, definition, cohorts, rubrics)
            .await?;
        let owner = ctx.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            check(tx, &change, &evidence)?;
            adoption::attach_comparison(tx, &owner, &scope, &change, &prepared, &project, &evidence)
        })
        .await
    }

    /// Run references and transcript links remain confined to their originating project.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_proposal_contrast(
        &self,
        ctx: &InvocationContext,
        scope: ConfigScope,
        change: Change,
        prepared: String,
        project: ProjectId,
        definition: PairedContrastDefinition,
        baseline: Vec<Id>,
        candidate: Vec<Id>,
        claims: Vec<ContrastClaim<NativeTrialStepRef>>,
    ) -> Result<(), StorageError> {
        if scope.project_id().is_some_and(|bound| bound != &project) {
            return Err(StorageError::ScopeDenied);
        }
        let contrast = self
            .paired_trial_contrast(ctx, project, definition, baseline, candidate, claims)
            .await?;
        let owner = ctx.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            adoption::attach_contrast(tx, &owner, &scope, &change, &prepared, &contrast)
        })
        .await
    }
}
