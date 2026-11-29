//! The authenticated update review invokes this owner on the desktop's background thread.
//! The update owner supplies the signed candidate. The approved suite owns the grading resources.
use devworks_core::{
    context::InvocationContext,
    ports::storage::{Cancellation, ConfigScope},
    protocol::{Id, Revision, provider::Digest},
    services::{
        evals::{comparison::*, trial::BuildArm},
        update::{BuildEvaluationCandidate, UpdateService},
    },
};
use devworks_engine::{
    Runtime,
    trials::{
        FrozenTrial, Grade, TrialCase,
        build::{AuthorizedPair, BuildTrials},
        measurement::FrozenMeasurement,
        native::{SubjectField, TrialArm},
    },
};
use std::sync::Arc;

fn public_case() -> Result<FrozenTrial, String> {
    FrozenTrial::freeze(TrialCase {
        source: "devworks-public-file-list-v1".into(),
        captured_at_ms: 0,
        task: "Name the text file provided in this disposable repository.".into(),
        files: [(
            "example.txt".into(),
            "A public development fixture.\n".into(),
        )]
        .into(),
        new_paths: Default::default(),
        read_only: true,
        checks_pass: true,
        review_approved: false,
        grade: Grade {
            expected_answer: "example.txt".into(),
            accepted_answers: vec![],
            expected_files: Default::default(),
            require_delivery: false,
            private_resources: Default::default(),
        },
    })
    .map_err(str::to_owned)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(
    runtime: &Runtime,
    handle: &tokio::runtime::Handle,
    workspace: &InvocationContext,
    ctx: &InvocationContext,
    proposal: &Id,
    experiment: crate::backend::BuildEvaluationInput,
    updates: &UpdateService,
    stage: BuildEvaluationCandidate,
    image: &Digest,
) -> Result<(), String> {
    let project = ctx
        .project_id()
        .cloned()
        .ok_or("A trial project is required.")?;
    let store = runtime.store().as_ref();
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
            .map(|c| (c.id.clone(), c.frozen.clone()))
            .collect(),
        None => vec![(Id::new("public-file-list")?, public_case()?)],
    };
    if cases.len() * usize::from(experiment.repetitions) > 1000 {
        return Err("The paired comparison supports up to 1,000 trials per arm.".into());
    }
    let mut installed =
        crate::running_image::open_image().ok_or("The running executable is unavailable.")?;
    let installed_length = installed
        .metadata()
        .map_err(|_| "The running executable is unreadable.")?
        .len();
    let grant = AuthorizedPair::from_verified_update(
        &stage,
        image,
        proposal,
        project.clone(),
        installed_length,
    )?;
    let mut candidate = updates
        .trial_entrypoint(&stage)
        .map_err(|_| "The signed staged executable is unavailable.")?;
    let publish = |role, stream: &mut dyn std::io::Read| {
        runtime
            .artifacts()
            .publish_build_image(store, ctx, &grant, role, stream)
            .map_err(|e| format!("Could not retain the {role:?} build: {e:?}"))
    };
    let images = [
        publish(BuildArm::Baseline, &mut installed)?,
        publish(BuildArm::Candidate, candidate.as_mut())?,
    ];
    let service = runtime
        .trial_executor(
            "/usr/bin/git".into(),
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        ) // dev-host: allow-path system Git on the qualified Linux host
        .ok_or("Native trial execution is unavailable.")?
        .with_builds(BuildTrials::native(
            grant,
            Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
        ));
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
    let check = suite
        .as_ref()
        .map(|s| s.suite.target_metric.clone())
        .unwrap_or(Id::new("completion")?);
    let binding = suite
        .as_ref()
        .map(|s| s.suite.measurement.binding())
        .transpose()
        .map_err(|e| e.to_string())?;
    handle.block_on(async {
        let mut pairs = Vec::new();
        let mut settings = None;
        let mut unavailable = None;
        for (case_id, case) in &cases {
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
                    .repetition(ctx, &campaigns[0], index, Cancellation::new())
                    .await
                    .map_err(|e| e.to_string())?;
                let candidate = service
                    .repetition(ctx, &campaigns[1], index, Cancellation::new())
                    .await
                    .map_err(|e| e.to_string())?;
                settings.get_or_insert(baseline.settings);
                if let Some(reason) = baseline.unavailable.or(candidate.unavailable) {
                    unavailable = Some(format!(
                        "Build evaluation unavailable. {reason}. Project trial records {} and {}.",
                        baseline.id.as_str(),
                        candidate.id.as_str()
                    ));
                }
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
                    workspace,
                    ConfigScope::Workspace,
                    stage.change().clone(),
                    stage.preparation().to_owned(),
                    project,
                    definition,
                    pairs,
                    vec![],
                )
                .await
                .map_err(|e| e.to_string())?;
        } else {
            let case = &cases[0].1;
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
                    workspace,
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
        Ok(())
    })
}
