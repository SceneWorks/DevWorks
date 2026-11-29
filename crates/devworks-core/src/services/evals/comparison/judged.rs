//! Apply calibrated model verdicts only after proving their recorded output and measurement.
use super::paired::transcript_step;
use super::recorded::{Arm, MetricArm};
use super::*;
use crate::protocol::provider::{TranscriptBody, UserContent};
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

pub(super) fn apply(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    baseline: &mut Arm,
    candidate: &mut Arm,
    selections: &[RubricSelection],
) -> Result<Vec<JudgeObservation>, StorageError> {
    if selections.len() > MAX_RUNS_PER_ARM * 2 {
        return Err(invalid("too many rubric outputs for one comparison"));
    }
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
    let sources = [&baseline.evidence, &candidate.evidence]
        .iter()
        .flat_map(|arm| arm.reports.iter().map(|report| &report.source))
        .collect::<HashSet<_>>();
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
        for (candidate, arm) in [(false, &mut *baseline), (true, &mut *candidate)] {
            let mut scores = MetricArm::default();
            scores.incompatible_measurement = mismatched_pair;
            for provenance in &arm.evidence.reports {
                let Some(selection) = grades.get(&(&provenance.source, &metric.check_id)) else {
                    scores.observe(
                        &Counts::single(EvalOutcome::EvidenceUnavailable, 1),
                        None,
                        &[],
                        false,
                    );
                    continue;
                };
                let (observation, revisions, outcome) = inspect(
                    read,
                    definition,
                    provenance,
                    candidate,
                    production,
                    configuration,
                    selection,
                )?;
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

fn inspect(
    read: &dyn ReadSnapshot,
    definition: &ComparisonDefinition,
    provenance: &ReportProvenance,
    candidate: bool,
    production: bool,
    configuration: &Digest,
    selection: &RubricSelection,
) -> Result<(JudgeObservation, Vec<EvalRevisionSource>, EvalOutcome), StorageError> {
    let manifest = rubric::manifest(read.evals(), &selection.project_id, &selection.rubric_run)?;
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
    let report = rubric::report(
        read.evals(),
        &selection.project_id,
        &selection.rubric_run,
        selection.sample_index,
    )?;
    let split = report
        .splits
        .get(index)
        .cloned()
        .ok_or_else(|| invalid("missing rubric vote split"))?;
    let verdict = split.majority(report.rubric.judge.votes);
    let actual_configuration = report
        .configuration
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
            instance: report.instance,
            population: report.population,
            population_size: report.population_size,
            sample_size: report.sample_size,
            configuration: actual_configuration,
            split,
            calibration: report.calibration,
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
                TranscriptBody::UserMessage { content } => match content.as_slice() {
                    [UserContent::Text { text }] => Some(text.as_str()),
                    _ => None,
                },
                _ => None,
            };
            if visible != Some(output.text.as_str()) {
                return Ok(None);
            }
            let context = attribution::revision_context(read.sessions(), &session, &entry)?;
            let EvalRevisionContext::Exact { sources, .. } = context else {
                return Ok((!production).then(Vec::new));
            };
            let matches = sources.0.iter().any(|source| {
                source.source_id == subject.source_id
                    && subject.is_recorded_kind(&source.kind.0)
                    && source.revision == revision.revision
                    && source.disposition.0 == "Included"
            });
            Ok((matches || !production).then_some(sources.0))
        }
        // External MCP reports do not attest a role/skill context and do not expose a
        // trustworthy output byte projection. Keep their rubric votes as informational.
        _ => Ok(None),
    }
}
