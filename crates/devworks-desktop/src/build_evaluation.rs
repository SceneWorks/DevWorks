//! The authenticated update review invokes this owner on the desktop's background thread.
//! The immutable experiment selects managed images and model controls. The update owner
//! authorizes image identities, and the approved suite owns all case and grading resources.
use devworks_core::{
    context::InvocationContext,
    ports::storage::{Cancellation, ConfigScope, ReadOptions, read_snapshot},
    protocol::{
        Id, Revision,
        provider::{ArtifactRef, Digest},
    },
    services::{artifacts::version_ref, evals::comparison::*, update::BuildEvaluationCandidate},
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
use serde::Deserialize;
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Experiment {
    baseline: ArtifactRef,
    candidate: ArtifactRef,
    model: Id,
    suite: Option<Id>,
    repetitions: u16,
    max_output_tokens: u32,
}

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
    version: &Id,
    stage: BuildEvaluationCandidate,
    image: &Digest,
) -> Result<(), String> {
    let project = ctx
        .project_id()
        .cloned()
        .ok_or("A trial project is required.")?;
    let store = runtime.store().as_ref();
    let reference = read_snapshot(store, &ReadOptions::default(), |s| {
        let Some(record) = s.artifacts().version(version)? else {
            return Ok(None);
        };
        if !s
            .artifacts()
            .artifact(&record.artifact_id)?
            .is_some_and(|a| {
                a.scope == devworks_core::ports::storage::ArtifactScope::Project(project.clone())
            })
        {
            return Ok(None);
        }
        Ok(Some(version_ref(&record)))
    })
    .map_err(|e| e.to_string())?
    .ok_or("The selected project experiment is unavailable.")?;
    let read = |reference: &ArtifactRef, limit| {
        runtime
            .artifacts()
            .read_exact(store, ctx, reference, limit)
            .map(|(data, _)| data)
            .map_err(|_| "The immutable project resource is unavailable.".to_owned())
    };
    let experiment:Experiment=serde_json::from_slice(&read(&reference,64*1024)?)
        .map_err(|_|"The artifact must specify baseline, candidate, model, optional suite, repetitions, and maxOutputTokens.")?;
    if !(1..=1000).contains(&experiment.repetitions)
        || !(1..=4096).contains(&experiment.max_output_tokens)
    {
        return Err("Experiment repetitions or output tokens exceed trial limits.".into());
    }
    let images = [experiment.baseline, experiment.candidate];
    let grant =
        AuthorizedPair::from_verified_update(&stage, image, proposal, project.clone(), &images)?;
    let suite = FrozenMeasurement::load(
        runtime,
        &ConfigScope::Workspace,
        &stage.change,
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
        subject: stage.change.subject.clone(),
        source_id: stage.change.source_id.clone(),
        baseline: stage
            .change
            .baseline
            .clone()
            .ok_or("Installed baseline unavailable.")?,
        candidate: stage.change.candidate.clone(),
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
                reference,
                stage.preparation,
                case.identity()
            ]))
            .map_err(|_| "Invalid experiment identity.")?;
            let arm = TrialArm {
                id: Id::new(format!("experiment-{identity}"))?,
                subject: stage.change.source_id.clone(),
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
        let settings = settings.ok_or("No native trials were selected.")?;
        if let Some(suite) = suite {
            let definition = suite.definition(&stage.change, settings)?;
            runtime
                .evals()
                .record_proposal_comparison(
                    workspace,
                    ConfigScope::Workspace,
                    stage.change,
                    stage.preparation,
                    project,
                    definition,
                    pairs,
                    vec![],
                )
                .await
                .map_err(|e| e.to_string())?;
        } else if unavailable.is_none() {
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
                    stage.change,
                    stage.preparation,
                    project,
                    definition,
                    baseline,
                    candidate,
                    vec![],
                )
                .await
                .map_err(|e| e.to_string())?;
        }
        unavailable.map_or(Ok(()), Err)
    })
}
