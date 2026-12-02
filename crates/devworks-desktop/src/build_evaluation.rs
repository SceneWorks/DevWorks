//! The authenticated update review invokes this owner on the desktop's background thread.
//! The update owner supplies the signed candidate. The approved suite owns the grading resources.
use devworks_core::{
    context::InvocationContext,
    ports::storage::{ApplicationStore, Cancellation, ConfigScope, StorageError, Unavailable},
    protocol::{
        Id, Revision,
        provider::{ArtifactRef, Digest},
    },
    services::{
        artifacts::{ArtifactService, evidence::EvidenceFailure},
        evals::{comparison::*, trial::BuildArm},
        update::{BuildEvaluationCandidate, UpdateService},
    },
};
use devworks_engine::{
    Runtime,
    evals::{
        rubric::{DirectEvaluation, DirectJudgingAdmission, DirectTrialRequest},
        runs::SuiteBuildSource,
    },
    trials::{
        build::{AuthorizedPair, BuildTrials, BundledManagedWorker, public_case},
        measurement::FrozenMeasurement,
        native::{SubjectField, TrialArm},
    },
};
use std::sync::Arc;

#[cfg(devworks_bundled_managed_worker)]
pub(super) fn bundled_managed_worker(image: Option<Digest>) -> Option<Arc<BundledManagedWorker>> {
    let image = image?;
    let commit = option_env!("DEVWORKS_RELEASE_BUILD")
        .filter(|source| devworks_core::fingerprint::is_lower_hex(source, 40))?;
    Some(Arc::new(BundledManagedWorker::new(
        image,
        commit,
        std::borrow::Cow::Borrowed(include_bytes!(env!("DEVWORKS_BUNDLED_MANAGED_WORKER"))),
        Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
    )))
}

#[cfg(not(devworks_bundled_managed_worker))]
pub(super) fn bundled_managed_worker(_: Option<Digest>) -> Option<Arc<BundledManagedWorker>> {
    None
}

pub(super) struct SignedBuildSource {
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    updates: Arc<UpdateService>,
    workspace: InvocationContext,
    image: Digest,
}

impl SignedBuildSource {
    pub(super) fn new(
        runtime: &Runtime,
        updates: Arc<UpdateService>,
        workspace: InvocationContext,
        image: Digest,
    ) -> Self {
        Self {
            store: runtime.store().clone(),
            artifacts: runtime.artifacts().clone(),
            updates,
            workspace,
            image,
        }
    }

    fn selection(&self, proposal: &Id) -> Result<BuildEvaluationCandidate, StorageError> {
        self.updates.evaluation_candidate(&self.workspace, proposal)
    }

    fn prepare_verified(
        &self,
        trial: &InvocationContext,
        proposal: &Id,
        stage: &BuildEvaluationCandidate,
    ) -> Result<(BuildTrials, [ArtifactRef; 2]), StorageError> {
        let project = trial
            .project_id()
            .cloned()
            .ok_or(StorageError::ScopeDenied)?;
        let mut installed = crate::running_image::open_image().ok_or_else(|| {
            StorageError::unavailable(Unavailable::Io, "The running executable is unavailable.")
        })?;
        let installed_length = installed
            .metadata()
            .map_err(|_| {
                StorageError::unavailable(Unavailable::Io, "The running executable is unreadable.")
            })?
            .len();
        let grant = AuthorizedPair::from_verified_update(
            stage,
            &self.image,
            proposal,
            project,
            installed_length,
        )
        .map_err(|error| StorageError::InvalidRecord(error.into()))?;
        let mut candidate = self.updates.trial_entrypoint(stage)?;
        let publish = |role, stream: &mut dyn std::io::Read| {
            self.artifacts
                .publish_build_image(self.store.as_ref(), trial, &grant, role, stream)
                .map_err(|error| match error {
                    EvidenceFailure::Storage(error) => error,
                    EvidenceFailure::Refused(reason) => StorageError::InvalidRecord(format!(
                        "Could not retain the {role:?} build: {reason:?}"
                    )),
                })
        };
        let images = [
            publish(BuildArm::Baseline, &mut installed)?,
            publish(BuildArm::Candidate, candidate.as_mut())?,
        ];
        let trials = BuildTrials::native(
            grant,
            Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
        );
        Ok((trials, images))
    }
}

impl SuiteBuildSource for SignedBuildSource {
    fn prepare(
        &self,
        trial: &InvocationContext,
        proposal: &Id,
    ) -> Result<(BuildTrials, [ArtifactRef; 2]), StorageError> {
        if !devworks_adapters::build_trial::NativeBuildTrialBoundary::supports_host() {
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "Native Linux build confinement is unavailable on this host.",
            ));
        }
        let stage = self.selection(proposal)?;
        self.prepare_verified(trial, proposal, &stage)
    }
}

pub(super) fn run(
    runtime: &Runtime,
    handle: &tokio::runtime::Handle,
    ctx: &InvocationContext,
    proposal: &Id,
    experiment: crate::backend::BuildEvaluationInput,
    source: &SignedBuildSource,
) -> Result<DirectEvaluation<()>, String> {
    let stage = source
        .selection(proposal)
        .map_err(|error| error.to_string())?;
    let project = ctx
        .project_id()
        .cloned()
        .ok_or("A trial project is required.")?;
    if !(1..=1000).contains(&experiment.repetitions)
        || !(1..=4096).contains(&experiment.max_output_tokens)
    {
        return Err("Experiment repetitions or output tokens exceed trial limits.".into());
    }
    let suite = FrozenMeasurement::load(
        runtime,
        &ConfigScope::Workspace,
        stage.change(),
        ctx,
        experiment.suite.as_ref(),
    )?;
    let cases: Vec<_> = match &suite {
        Some(suite) => suite
            .cases
            .iter()
            .map(|c| (c.id.clone(), c.check.clone(), c.frozen.clone()))
            .collect(),
        None => vec![(
            Id::new("public-file-list")?,
            Id::new("completion")?,
            public_case()?,
        )],
    };
    if cases.len() * usize::from(experiment.repetitions) > 1000 {
        return Err("The paired comparison supports up to 1,000 trials per arm.".into());
    }
    let grading = match handle
        .block_on(runtime.prepare_direct_judging(
            ctx,
            suite.as_ref(),
            DirectTrialRequest {
                proposal,
                preparation: stage.preparation(),
                model: &experiment.model,
                repetitions: experiment.repetitions,
                max_tokens: experiment.max_output_tokens,
                approval: experiment.judge_approval.as_ref(),
            },
        ))
        .map_err(|error| error.to_string())?
    {
        DirectJudgingAdmission::Ready(grading) => grading,
        DirectJudgingAdmission::Estimate(estimate) => {
            return Ok(DirectEvaluation::Estimate(estimate));
        }
    };
    let (builds, images) = source
        .prepare_verified(ctx, proposal, &stage)
        .map_err(|error| error.to_string())?;
    let service = runtime
        .trial_executor(
            "/usr/bin/git".into(),
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        ) // dev-host: allow-path system Git on the qualified Linux host
        .ok_or("Native trial execution is unavailable.")?
        .with_builds(builds);
    let subject = SubjectComparison {
        subject: stage.change().subject.clone(),
        source_id: stage.change().source_id.clone(),
        baseline: stage
            .change()
            .baseline
            .clone()
            .ok_or("Installed baseline unavailable.")?,
        candidate: stage.change().candidate.clone(),
    };
    let binding = suite
        .as_ref()
        .map(|s| s.suite.measurement.binding())
        .transpose()
        .map_err(|e| e.to_string())?;
    handle.block_on(async {
        let mut pairs = Vec::new();
        let mut rubrics = Vec::new();
        let cancel = Cancellation::new();
        let mut settings = None;
        let mut unavailable = None;
        for (case_id, check, case) in &cases {
            let identity = devworks_core::fingerprint::canonical_digest(&serde_json::json!([
                proposal,
                &experiment,
                &images,
                &binding,
                stage.preparation(),
                case.identity()
            ]))
            .map_err(|_| "Invalid experiment identity.")?;
            let arm = TrialArm {
                id: Id::new(format!("experiment-{identity}"))?,
                subject: stage.change().source_id.clone(),
                revision: Revision::new(1)?,
                subject_field: SubjectField::Build,
                instructions: "Use the supplied public fixture and action protocol.".into(),
                model: experiment.model.clone(),
                max_tokens: experiment.max_output_tokens,
                temperature: None,
                check_id: check.clone(),
                measurement_binding: binding.clone(),
            };
            let campaigns = service
                .begin_build_pair(ctx, arm, images.clone(), case, experiment.repetitions)
                .await
                .map_err(|e| e.to_string())?;
            for index in 1..=experiment.repetitions {
                let baseline = service
                    .repetition(ctx, &campaigns[0], index, cancel.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                let candidate = service
                    .repetition(ctx, &campaigns[1], index, cancel.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                if let Some(reason) = baseline
                    .unavailable
                    .as_deref()
                    .or(candidate.unavailable.as_deref())
                {
                    unavailable = Some(format!(
                        "Build evaluation unavailable. {reason}. Project trial records {} and {}.",
                        baseline.id.as_str(),
                        candidate.id.as_str()
                    ));
                } else if let Some(grading) = &grading {
                    rubrics.extend(
                        grading
                            .grade_pair([&baseline, &candidate], &cancel)
                            .await
                            .map_err(|error| error.to_string())?,
                    );
                }
                settings.get_or_insert(baseline.settings);
                pairs.push(NativeTrialPair {
                    case_id: case_id.clone(),
                    baseline_run: baseline.id,
                    candidate_run: candidate.id,
                });
                if unavailable.is_some() {
                    break;
                }
            }
            if unavailable.is_some() {
                break;
            }
        }
        if let Some(reason) = unavailable {
            // Both receipts are already durable. An unexecuted trial cannot become
            // adoption evidence, and the review must retain its exact diagnostic.
            return Err(reason);
        }
        let settings = settings.ok_or("No native trials were selected.")?;
        if let Some(suite) = suite {
            let definition = suite.definition(stage.change(), settings)?;
            runtime
                .evals()
                .record_proposal_comparison(
                    &source.workspace,
                    ConfigScope::Workspace,
                    stage.change().clone(),
                    stage.preparation().to_owned(),
                    project,
                    definition,
                    pairs,
                    rubrics,
                )
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let (_, _, case) = &cases[0];
            let definition = PairedContrastDefinition {
                subject,
                snapshot: case.identity().to_owned().try_into()?,
                fixture: Some(case.fixture_digest()),
                settings,
            };
            let (baseline, candidate) = pairs
                .into_iter()
                .map(|p| (p.baseline_run, p.candidate_run))
                .unzip();
            runtime
                .evals()
                .record_proposal_contrast(
                    &source.workspace,
                    ConfigScope::Workspace,
                    stage.change().clone(),
                    stage.preparation().to_owned(),
                    project,
                    definition,
                    baseline,
                    candidate,
                    vec![],
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(DirectEvaluation::Complete(()))
    })
}
