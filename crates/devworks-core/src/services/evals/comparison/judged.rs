//! Apply calibrated model verdicts only after proving their recorded output and measurement.
use super::paired::transcript_step;
use super::recorded::{Arm, MetricArm};
use super::*;
use crate::protocol::provider::TranscriptBody;
use crate::protocol::records::EvalRevisionContext;
use crate::protocol::support::BoundedText;
use crate::services::evals::{
    attribution, automatic,
    rubric::{self, Calibration, Output, OutputSource, Verdict, VoteSplit},
    trial::load_step,
};
use std::collections::HashMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RubricSelection {
    pub source: WorkSource,
    pub metric_id: Id,
    pub project_id: ProjectId,
    pub rubric_run: Id,
    pub sample_index: usize,
    pub output_id: Id,
}

impl RubricSelection {
    fn same_blind_instance(&self, other: &Self) -> bool {
        self.project_id == other.project_id
            && self.rubric_run == other.rubric_run
            && self.sample_index == other.sample_index
            && self.output_id != other.output_id
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JudgeObservation {
    pub selection: RubricSelection,
    pub instance: Id,
    pub population: String,
    pub population_size: u32,
    pub sample_size: usize,
    pub configuration: Option<Digest>,
    pub split: VoteSplit,
    pub calibration: Calibration,
    pub blind: bool,
    pub verdict: Option<Verdict>,
    pub source_verified: bool,
    pub eligible: bool,
}

/// Resolve durable judge runs from the owning project and configuration. Multiple eligible
/// outputs for the same metric and source are ambiguous and remain ungraded.
pub fn recorded_selections(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    cohorts: &ComparisonCohorts,
) -> Result<Vec<RubricSelection>, StorageError> {
    let metrics: Vec<_> = definition
        .metrics
        .iter()
        .filter_map(|m| match &m.source {
            MetricSource::CalibratedRubric { configuration } => Some((&m.check_id, configuration)),
            _ => None,
        })
        .collect();
    let ComparisonCohorts::Production {
        baseline,
        candidate,
        ..
    } = cohorts
    else {
        return Err(invalid("production rubric cohorts"));
    };
    if metrics.is_empty() {
        return Ok(Vec::new());
    }
    let mut projects = BTreeMap::<String, HashMap<Id, &SubjectRevision>>::new();
    for (arm, revision) in [
        (baseline, &definition.subject.baseline),
        (candidate, &definition.subject.candidate),
    ] {
        for run in &arm.runs {
            let WorkSource::Session { session_id } = &run.source else {
                continue;
            };
            if let Some(project) = read
                .sessions()
                .session(session_id)?
                .and_then(|s| s.project_id)
            {
                projects
                    .entry(project.0.as_str().to_owned())
                    .or_default()
                    .insert(session_id.clone(), revision);
            }
        }
    }
    let mut out = Vec::new();
    for (project, sessions) in projects {
        let project = ProjectId(Id::new(project).map_err(invalid)?);
        for (metric, configuration) in &metrics {
            let mut matches = BTreeMap::<String, Option<RubricSelection>>::new();
            let mut after = None;
            loop {
                let page = read
                    .evals()
                    .rubric_runs(&project, metric, after.as_ref(), 32)?;
                for id in &page {
                    let manifest = rubric::manifest(read.evals(), &project, id)?;
                    if manifest.run.project != project
                        || manifest.run.id != *id
                        || manifest.run.rubric.id != **metric
                    {
                        return Err(invalid("rubric owner mismatch"));
                    }
                    for (index, sample) in manifest.run.sample.iter().enumerate() {
                        for output in &sample.outputs {
                            let Some(OutputSource::Session { step }) = &output.source else {
                                continue;
                            };
                            let Some(revision) = sessions.get(&step.session_id) else {
                                continue;
                            };
                            if output.subject_digest.as_ref() != Some(&revision.content)
                                || output.revision.as_deref()
                                    != Some(&revision.revision.get().to_string())
                            {
                                continue;
                            }
                            let verdict = rubric::report_with_agreement(
                                read.evals(),
                                &manifest,
                                index,
                                |p, c| read.evals().rubric_agreement(p, c),
                            )?;
                            if verdict.configuration.as_deref() != Some(configuration.as_str()) {
                                continue;
                            }
                            matches
                                .entry(step.session_id.as_str().into())
                                .and_modify(|v| *v = None)
                                .or_insert_with(|| {
                                    Some(RubricSelection {
                                        source: WorkSource::Session {
                                            session_id: step.session_id.clone(),
                                        },
                                        metric_id: (*metric).clone(),
                                        project_id: project.clone(),
                                        rubric_run: id.clone(),
                                        sample_index: index,
                                        output_id: output.id.clone(),
                                    })
                                });
                        }
                    }
                }
                if page.len() < 32 {
                    break;
                }
                after = page.last().cloned();
            }
            out.extend(matches.into_values().flatten());
        }
    }
    Ok(out)
}

pub(super) fn apply(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    baseline: &mut Arm,
    candidate: &mut Arm,
    selections: &[RubricSelection],
) -> Result<Vec<JudgeObservation>, StorageError> {
    let metrics = definition
        .metrics
        .iter()
        .filter_map(|metric| match &metric.source {
            MetricSource::RecordedCheck => None,
            MetricSource::CalibratedRubric { configuration } => {
                Some((&metric.check_id, configuration))
            }
        })
        .collect::<HashMap<_, _>>();
    let mut grades = HashMap::new();
    let mut runs = HashMap::<_, BTreeMap<_, Vec<_>>>::new();
    let sources = [&baseline.evidence, &candidate.evidence]
        .iter()
        .flat_map(|arm| arm.reports.iter().map(|report| &report.source))
        .collect::<HashSet<_>>();
    if selections.len() > sources.len() * metrics.len() {
        return Err(invalid(
            "rubric outputs exceed the selected runs and declared metrics",
        ));
    }
    for selection in selections {
        if !sources.contains(&selection.source)
            || !metrics.contains_key(&selection.metric_id)
            || grades
                .insert((&selection.source, &selection.metric_id), selection)
                .is_some()
        {
            return Err(invalid(
                "rubric output does not identify one selected run and declared judged metric",
            ));
        }
        runs.entry((&selection.project_id, &selection.rubric_run))
            .or_default()
            .entry(selection.sample_index)
            .or_default()
            .push(selection);
    }

    // Keep one manifest and one instance's ballots in memory. Each output only retains the
    // report projection it uses, with shared calibration read once per configuration.
    let mut calibration = HashMap::new();
    let mut measured = HashMap::new();
    let source_data: HashMap<_, _> = [(false, &baseline.evidence), (true, &candidate.evidence)]
        .into_iter()
        .flat_map(|(candidate, arm)| {
            arm.reports
                .iter()
                .map(move |report| (&report.source, (candidate, report)))
        })
        .collect();
    let production = matches!(definition.design, ComparisonDesign::Production);
    for ((project, run), instances) in runs {
        let manifest = rubric::manifest(read.evals(), project, run)?;
        for (sample_index, selections) in instances {
            let report = rubric::report_with_agreement(
                read.evals(),
                &manifest,
                sample_index,
                |project, config| {
                    let key = (project.clone(), config.to_owned());
                    if let Some(value) = calibration.get(&key) {
                        return Ok(*value);
                    }
                    let value = read.evals().rubric_agreement(project, config)?;
                    calibration.insert(key, value);
                    Ok(value)
                },
            )?;
            for selection in selections {
                let (candidate, provenance) = source_data[&selection.source];
                measured.insert(
                    (selection.source.clone(), selection.metric_id.clone()),
                    inspect(
                        read,
                        definition,
                        provenance,
                        candidate,
                        production,
                        metrics[&selection.metric_id],
                        selection,
                        &manifest,
                        &report,
                    )?,
                );
            }
        }
    }

    let production = matches!(definition.design, ComparisonDesign::Production);
    let mut observations = Vec::new();
    for metric in &definition.metrics {
        let MetricSource::CalibratedRubric { configuration } = &metric.source else {
            continue;
        };
        let mut mismatched_pair = false;
        if !production {
            for (base, cand) in baseline
                .evidence
                .reports
                .iter()
                .zip(&candidate.evidence.reports)
            {
                if let (Some(base), Some(cand)) = (
                    grades.get(&(&base.source, &metric.check_id)),
                    grades.get(&(&cand.source, &metric.check_id)),
                ) {
                    mismatched_pair |= !base.same_blind_instance(cand);
                }
            }
        }
        for arm in [&mut *baseline, &mut *candidate] {
            let mut scores = MetricArm::default();
            scores.incompatible_measurement = mismatched_pair;
            for provenance in &arm.evidence.reports {
                let Some((observation, revisions, outcome)) =
                    measured.remove(&(provenance.source.clone(), metric.check_id.clone()))
                else {
                    scores.observe(
                        &Counts::single(EvalOutcome::EvidenceUnavailable, 1),
                        None,
                        &[],
                        false,
                    );
                    continue;
                };
                scores.incompatible_measurement |= observation
                    .configuration
                    .as_ref()
                    .is_some_and(|actual| actual != configuration);
                scores.observe(
                    &Counts::single(outcome, 1),
                    observation.configuration.as_ref(),
                    &revisions,
                    observation.eligible && !mismatched_pair,
                );
                if production && observation.source_verified {
                    super::recorded::record_revisions(&mut arm.revisions, &revisions);
                }
                observations.push(observation);
            }
            arm.metrics.insert(metric.check_id.clone(), scores);
        }
    }
    Ok(observations)
}

#[allow(
    clippy::too_many_arguments,
    reason = "Keep the exact output, producer and report bindings explicit"
)]
fn inspect(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    provenance: &ReportProvenance,
    candidate: bool,
    production: bool,
    configuration: &Digest,
    selection: &RubricSelection,
    manifest: &rubric::Manifest,
    report: &rubric::InstanceReport,
) -> Result<(JudgeObservation, Vec<EvalRevisionSource>, EvalOutcome), StorageError> {
    if manifest.run.project != selection.project_id
        || manifest.run.id != selection.rubric_run
        || manifest.run.rubric.id != selection.metric_id
    {
        return Err(invalid(
            "rubric report does not attest the selected project, run and metric",
        ));
    }
    let specimen = manifest.instance(selection.sample_index)?;
    let index = specimen
        .outputs
        .iter()
        .position(|output| output.id == selection.output_id)
        .ok_or_else(|| invalid("unknown output in the selected rubric instance"))?;
    let output = &specimen.outputs[index];
    let revision = if candidate {
        &definition.subject.candidate
    } else {
        &definition.subject.baseline
    };
    let correct_arm = production
        || output.arm.as_deref() == Some(if candidate { "candidate" } else { "baseline" });
    let revisions = if correct_arm
        && output.subject_digest.as_ref() == Some(&revision.content)
        && output.revision.as_deref() == Some(revision.revision.get().to_string().as_str())
    {
        verify_output(
            read,
            &definition.subject,
            revision,
            provenance,
            &selection.project_id,
            output,
            production,
        )?
    } else {
        None
    };
    let source_verified = revisions.is_some();
    let split = report
        .splits
        .get(index)
        .cloned()
        .ok_or_else(|| invalid("missing rubric vote split"))?;
    let verdict = split.majority(report.rubric.judge.votes);
    let actual_configuration = report
        .configuration
        .clone()
        .map(Digest::try_from)
        .transpose()
        .map_err(invalid)?;
    let eligible = source_verified
        && report.gate_eligible
        && actual_configuration.as_ref() == Some(configuration);
    let outcome = if !source_verified {
        EvalOutcome::EvidenceUnavailable
    } else if report.votes.iter().any(|vote| vote.grader_error.is_some()) {
        EvalOutcome::GraderError
    } else {
        match verdict {
            Some(Verdict::Pass) => EvalOutcome::Passed,
            Some(Verdict::Fail) => EvalOutcome::Failed,
            _ => EvalOutcome::Unclear,
        }
    };
    Ok((
        JudgeObservation {
            selection: selection.clone(),
            instance: report.instance.clone(),
            population: report.population.clone(),
            population_size: report.population_size,
            sample_size: report.sample_size,
            configuration: actual_configuration,
            split,
            calibration: report.calibration.clone(),
            blind: report.blind,
            verdict,
            source_verified,
            eligible,
        },
        revisions.unwrap_or_default(),
        outcome,
    ))
}

fn verify_output(
    read: &dyn ReadSnapshot,
    subject: &SubjectComparison,
    revision: &SubjectRevision,
    provenance: &ReportProvenance,
    project: &ProjectId,
    output: &Output,
    production: bool,
) -> Result<Option<Vec<EvalRevisionSource>>, StorageError> {
    match (&provenance.source, &output.source) {
        (
            WorkSource::NativeTrial { project_id, run_id },
            Some(OutputSource::Trial { run, step }),
        ) if project_id == project && run_id == run => {
            let receipt = super::native::load(read, project, run_id)?;
            if !receipt.isolation_verified
                || receipt.subject != subject.source_id
                || &receipt.subject_revision != revision
                || !receipt.steps.contains(step)
            {
                return Ok(None);
            }
            let found = load_step(read.evals(), project, run_id, step)?;
            Ok(found
                .filter(|record| {
                    record.run == *run
                        && record.id == *step
                        && record.visible_output() == Some(output.text.as_str())
                })
                .map(|_| {
                    vec![EvalRevisionSource {
                        source_id: receipt.subject,
                        kind: BoundedText(subject.category().to_owned()),
                        revision: receipt.subject_revision.revision,
                        disposition: BoundedText("Included".into()),
                    }]
                }))
        }
        (WorkSource::Session { session_id }, Some(OutputSource::Session { step }))
            if session_id == &step.session_id =>
        {
            let Some(session) = read.sessions().session(session_id)? else {
                return Ok(None);
            };
            if session.project_id.as_ref() != Some(project)
                || provenance
                    .transcript
                    .as_ref()
                    .is_some_and(|boundary| step.sequence.get() > boundary.sequence.get())
                || step.sequence.get() > session.last_durable_sequence()
                || !automatic::automatically_eligible(read.runs(), &session)?
            {
                return Ok(None);
            }
            let Some(entry) = transcript_step(read.sessions(), step)? else {
                return Ok(None);
            };
            let Ok(body) = serde_json::from_value::<TranscriptBody>(entry.body.clone()) else {
                return Ok(None);
            };
            let visible = match &body {
                TranscriptBody::AssistantAttempt {
                    visible_text,
                    interrupted: false,
                    ..
                } => Some(visible_text.as_str()),

                _ => None,
            };
            if visible != Some(output.text.as_str()) {
                return Ok(None);
            }
            let (context, material) =
                attribution::revision_evidence(read.sessions(), &session, &entry)?;
            if production && matches!(subject.subject.kind, EvalSubjectKind::Build) {
                let image = attribution::running_image(read, &entry)?;
                let scopes = match context {
                    EvalRevisionContext::Exact { sources, .. } => sources.0,
                    EvalRevisionContext::Mixed { sources, .. } => sources.0,
                };
                return Ok(super::recorded::matches_running_build(
                    subject,
                    revision,
                    image.as_ref(),
                )
                .then_some(scopes));
            }
            let EvalRevisionContext::Exact { sources, .. } = context else {
                return Ok((!production).then(Vec::new));
            };
            let matches = super::recorded::matches_production_source(
                read, &session, &material, subject, revision,
            )?;
            Ok((matches || !production).then_some(sources.0))
        }
        // External MCP reports do not attest a role/skill context and do not expose a
        // trustworthy output byte projection. Keep their rubric votes as informational.
        _ => Ok(None),
    }
}
