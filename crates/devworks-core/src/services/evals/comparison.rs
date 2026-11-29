//! Compare immutable recorded evidence. The runtime supplies host-owned trial receipts and
//! production cohort membership. No agent/tool input, inference, or proposal mutation enters
//! this service.
mod paired;
mod recorded;

pub use paired::*;

use super::{coverage, invalid};
use crate::fingerprint::canonical_digest;
use crate::ports::storage::{ReadSnapshot, StorageError};
use crate::protocol::provider::Digest;
use crate::protocol::records::{
    EvalCoverage, EvalOutcome, EvalRevisionSource, EvalSubjectKind, EvalSubjectRef,
};
use crate::protocol::support::{Check, Label, Probability};
use crate::protocol::{Id, ProjectId, Revision};
use recorded::{collect_production, collect_trial};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};

const MAX_RUNS_PER_ARM: usize = 1_000;
const MAX_METRICS: usize = 128;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubjectComparison {
    pub subject: EvalSubjectRef,
    /// Stable ID used for this subject in recorded revision sources.
    pub source_id: Id,
    pub baseline: SubjectRevision,
    pub candidate: SubjectRevision,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubjectRevision {
    pub revision: Revision,
    pub content: Digest,
}

impl SubjectComparison {
    fn check(&self) -> Result<(), StorageError> {
        self.subject.check().map_err(StorageError::InvalidRecord)?;
        if self.baseline == self.candidate {
            return Err(invalid("baseline and candidate identify the same revision"));
        }
        Ok(())
    }

    fn is_recorded_kind(&self, kind: &str) -> bool {
        match self.subject.kind {
            EvalSubjectKind::Skill => matches!(kind, "eval.skill" | "eval.override"),
            EvalSubjectKind::Role => matches!(kind, "eval.role" | "eval.override"),
            EvalSubjectKind::Convention => kind == "eval.convention",
            EvalSubjectKind::LessonRule => kind == "eval.rule",
            EvalSubjectKind::Routing => kind == "eval.routing",
            EvalSubjectKind::Build => kind == "eval.app",
            EvalSubjectKind::PackageContribution => false,
        }
    }
}

/// The immutable suite owner resolves these content digests before evaluation. An empty
/// component set has its own digest. Recorded evaluator digests also attest the evaluator and
/// actual suite snapshot embedded in each stored report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MeasurementRevision {
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub suite_content: Digest,
    pub cases: Digest,
    pub fixtures: Digest,
    pub grader: Digest,
    pub judge: Option<Digest>,
    pub accepted_exceptions: Digest,
    pub session_evaluator: Digest,
    pub mcp_evaluator: Option<Digest>,
}

impl MeasurementRevision {
    pub fn binding(&self) -> Result<Digest, StorageError> {
        digest("eval-measurement-v1", self)
    }
}

/// Hash the complete resolved settings in each category, excluding only the specifically named
/// subject, whose exact revision is recorded separately. For a model assignment, for example,
/// the models digest still covers every other model assignment. The judge stays in measurement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialSettings {
    pub models: Digest,
    pub tools: Digest,
    pub budgets: Digest,
    pub environment: Digest,
    pub other: Digest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaseOrigin {
    Motivating,
    Independent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenCase {
    pub id: Id,
    pub snapshot: Digest,
    pub fixture: Digest,
    pub origin: CaseOrigin,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ComparisonDesign {
    MatchedTrials {
        settings: TrialSettings,
        cases: Vec<FrozenCase>,
    },
    Production,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricDirection {
    HigherIsBetter,
    LowerIsBetter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricMethod {
    /// Each run has equal weight. A run with graded instances contributes its pass fraction.
    DifferenceInMeanRunPassRates,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncertaintyMethod {
    /// Distribution-free interval for independent bounded observations. In matched trials a
    /// baseline/candidate pair supplies one observation. In production the two samples are
    /// independent, and the interval combines their squared observation ranges.
    Hoeffding,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetricDefinition {
    /// ID of the metric's recorded check in the immutable suite.
    pub check_id: Id,
    pub direction: MetricDirection,
    pub method: MetricMethod,
    pub uncertainty: UncertaintyMethod,
    pub confidence: Probability,
    pub minimum_effect: Probability,
    pub minimum_sample: u32,
    pub minimum_coverage: Probability,
    pub provisional: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ComparisonDefinition {
    pub subject: SubjectComparison,
    pub measurement: MeasurementRevision,
    pub target_metric: Id,
    /// All metrics declared by the suite, including the target.
    pub metrics: Vec<MetricDefinition>,
    pub design: ComparisonDesign,
}

impl ComparisonDefinition {
    pub fn binding(&self) -> Result<Digest, StorageError> {
        self.subject.check()?;
        if self.metrics.is_empty()
            || self.metrics.len() > MAX_METRICS
            || !distinct(self.metrics.iter().map(|metric| &metric.check_id))
            || !self
                .metrics
                .iter()
                .any(|metric| metric.check_id == self.target_metric)
        {
            return Err(invalid(
                "comparison must declare a unique target and suite metrics",
            ));
        }
        for metric in &self.metrics {
            metric
                .minimum_effect
                .check()
                .map_err(StorageError::InvalidRecord)?;
            metric
                .minimum_coverage
                .check()
                .map_err(StorageError::InvalidRecord)?;
            metric
                .confidence
                .check()
                .map_err(StorageError::InvalidRecord)?;
            if !(0.0..1.0).contains(&metric.confidence.get())
                || metric.confidence.get() == 0.0
                || metric.minimum_sample == 0
            {
                return Err(invalid("invalid metric confidence or minimum sample"));
            }
        }
        if let ComparisonDesign::MatchedTrials { cases, .. } = &self.design {
            let snapshots: HashSet<_> = cases
                .iter()
                .map(|case| (case.snapshot.as_str(), case.fixture.as_str()))
                .collect();
            if cases.is_empty()
                || cases.len() > MAX_RUNS_PER_ARM
                || !distinct(cases.iter().map(|case| &case.id))
                || snapshots.len() != cases.len()
            {
                return Err(invalid("comparison requires distinct frozen trial cases"));
            }
        }
        digest("eval-comparison-v1", self)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum WorkSource {
    Session {
        session_id: Id,
    },
    McpCommand {
        project_id: ProjectId,
        command_id: Id,
    },
}

/// The grading owner records the measurement binding when producing this immutable report.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedGrade {
    pub report_id: Id,
    pub measurement_binding: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialPair {
    pub case_id: Id,
    pub baseline: TrialRun,
    pub candidate: TrialRun,
    pub baseline_report: Option<RecordedGrade>,
    pub candidate_report: Option<RecordedGrade>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CohortStratum {
    pub task_kind: Label,
    pub task_size: Label,
    pub model: Label,
    pub routing: Label,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductionRun {
    pub source: WorkSource,
    pub stratum: CohortStratum,
    pub report: Option<RecordedGrade>,
    /// Original grade when retained evidence was regraded under the common revision.
    pub prior_report: Option<RecordedGrade>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProductionCohort {
    pub from_ms: crate::protocol::Counter,
    pub until_ms: crate::protocol::Counter,
    pub runs: Vec<ProductionRun>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ComparisonCohorts {
    MatchedTrials {
        pairs: Vec<TrialPair>,
    },
    Production {
        baseline: ProductionCohort,
        candidate: ProductionCohort,
        /// Overlapping changes that can affect the measured behavior, from the production
        /// monitor. Recorded changes to other effective revision sources are also disclosed.
        overlapping_changes: Vec<Label>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceLabel {
    Improved,
    Regressed,
    Inconclusive,
    Unvalidated,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonLimitation {
    TrialSetupMismatch,
    NonComparableMeasurement,
    Confounded,
    InsufficientCoverageOrSample,
    ProvisionalMetric,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RevisionGroup {
    /// None means measurement evidence is missing.
    pub measurement: Option<Digest>,
    pub sources: Vec<EvalRevisionSource>,
    pub mixed: bool,
    pub runs: usize,
    pub coverage: EvalCoverage,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArmMetric {
    pub runs: usize,
    pub usable_runs: usize,
    pub coverage: EvalCoverage,
    pub revision_groups: Vec<RevisionGroup>,
    pub mean_run_pass_rate: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Estimate {
    /// Candidate minus baseline in the units of the metric.
    pub difference: f64,
    pub lower: f64,
    pub upper: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetricComparison {
    pub definition: MetricDefinition,
    pub baseline: ArmMetric,
    pub candidate: ArmMetric,
    pub complete_pairs: Option<usize>,
    pub measured_cases: Option<usize>,
    pub planned_cases: Option<usize>,
    pub estimate: Option<Estimate>,
    pub label: EvidenceLabel,
    pub limitations: Vec<ComparisonLimitation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CohortStratumCount {
    pub project: Option<ProjectId>,
    pub stratum: CohortStratum,
    pub runs: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportProvenance {
    pub source: WorkSource,
    pub report: Option<Id>,
    pub evidence: Option<Digest>,
    pub measurement: Option<Digest>,
    pub measurement_binding: Option<Digest>,
    pub prior_report: Option<Id>,
    pub prior_measurement: Option<Digest>,
    pub prior_measurement_binding: Option<Digest>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CohortEvidence {
    pub reports: Vec<ReportProvenance>,
    pub strata: Vec<CohortStratumCount>,
    pub period: Option<(crate::protocol::Counter, crate::protocol::Counter)>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedRevisionChange {
    pub kind: Label,
    pub source_id: Id,
    pub baseline: Vec<Revision>,
    pub candidate: Vec<Revision>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComparisonEvidence {
    binding: Digest,
    evidence_digest: Digest,
    definition: ComparisonDefinition,
    baseline: CohortEvidence,
    candidate: CohortEvidence,
    metrics: Vec<MetricComparison>,
    overlapping_changes: Vec<Label>,
    recorded_revision_changes: Vec<RecordedRevisionChange>,
    label: EvidenceLabel,
}

impl ComparisonEvidence {
    pub fn label_for(&self, current: &ComparisonDefinition) -> Result<EvidenceLabel, StorageError> {
        Ok(if self.binding == current.binding()? {
            self.label
        } else {
            EvidenceLabel::Unvalidated
        })
    }

    pub fn evidence_digest(&self) -> &Digest {
        &self.evidence_digest
    }

    pub fn metrics(&self) -> &[MetricComparison] {
        &self.metrics
    }

    pub fn baseline(&self) -> &CohortEvidence {
        &self.baseline
    }

    pub fn candidate(&self) -> &CohortEvidence {
        &self.candidate
    }

    pub fn overlapping_changes(&self) -> &[Label] {
        &self.overlapping_changes
    }

    pub fn recorded_revision_changes(&self) -> &[RecordedRevisionChange] {
        &self.recorded_revision_changes
    }
}

fn distinct<'a>(keys: impl IntoIterator<Item = &'a Id>) -> bool {
    let mut seen = HashSet::new();
    keys.into_iter().all(|key| seen.insert(key))
}

fn digest(kind: &str, data: &impl Serialize) -> Result<Digest, StorageError> {
    let data = serde_json::to_value(data).map_err(|_| invalid("invalid eval evidence"))?;
    Digest::try_from(
        canonical_digest(&serde_json::json!({ "kind": kind, "data": data }))
            .map_err(|_| invalid("eval evidence cannot be canonicalized"))?,
    )
    .map_err(invalid)
}

/// Host-only query. The input supplies cohort selection and trial attestations. It never
/// supplies counts or verdicts: the query loads the immutable reports in one read snapshot.
pub fn compare_recorded(
    snapshot: &dyn ReadSnapshot,
    definition: ComparisonDefinition,
    cohorts: &ComparisonCohorts,
) -> Result<ComparisonEvidence, StorageError> {
    let binding = definition.binding()?;
    let measurement = definition.measurement.binding()?;
    let (baseline, candidate, case_ids, overlapping_changes, mut limitations) =
        match (&definition.design, cohorts) {
            (
                ComparisonDesign::MatchedTrials { settings, cases },
                ComparisonCohorts::MatchedTrials { pairs },
            ) => {
                let trials =
                    collect_trial(snapshot, &definition, &measurement, settings, cases, pairs)?;
                let limitations = if trials.mismatch {
                    vec![ComparisonLimitation::TrialSetupMismatch]
                } else {
                    vec![]
                };
                (
                    trials.baseline,
                    trials.candidate,
                    Some(trials.case_ids),
                    vec![],
                    limitations,
                )
            }
            (
                ComparisonDesign::Production,
                ComparisonCohorts::Production {
                    baseline,
                    candidate,
                    overlapping_changes,
                },
            ) => {
                if overlapping_changes.len() > MAX_RUNS_PER_ARM {
                    return Err(invalid("too many overlapping production changes"));
                }
                for change in overlapping_changes {
                    change.check().map_err(StorageError::InvalidRecord)?;
                }
                let mut seen = HashSet::new();
                let baseline = collect_production(
                    snapshot,
                    &definition,
                    &measurement,
                    baseline,
                    false,
                    &mut seen,
                )?;
                let candidate = collect_production(
                    snapshot,
                    &definition,
                    &measurement,
                    candidate,
                    true,
                    &mut seen,
                )?;
                (
                    baseline,
                    candidate,
                    None,
                    overlapping_changes.clone(),
                    vec![],
                )
            }
            _ => return Err(invalid("comparison design does not match its cohorts")),
        };
    let recorded_revision_changes = if case_ids.is_none() {
        recorded::revision_changes(&definition.subject, &baseline, &candidate)
    } else {
        vec![]
    };
    if baseline.non_comparable || candidate.non_comparable {
        limitations.push(ComparisonLimitation::NonComparableMeasurement);
    }
    if !overlapping_changes.is_empty() || !recorded_revision_changes.is_empty() {
        limitations.push(ComparisonLimitation::Confounded);
    }

    let trial_cases = match (&definition.design, case_ids.as_deref()) {
        (ComparisonDesign::MatchedTrials { cases, .. }, Some(run_cases)) => {
            Some((run_cases, cases.len()))
        }
        _ => None,
    };
    let metrics = definition
        .metrics
        .iter()
        .map(|metric| {
            let baseline = &baseline.metrics[&metric.check_id];
            let candidate = &candidate.metrics[&metric.check_id];
            compare_metric(metric, baseline, candidate, trial_cases, &limitations)
        })
        .collect::<Vec<_>>();
    let target = metrics
        .iter()
        .find(|metric| metric.definition.check_id == definition.target_metric)
        .expect("binding validates the target metric");
    let label = [EvidenceLabel::Regressed, EvidenceLabel::Unvalidated]
        .into_iter()
        .find(|label| metrics.iter().any(|metric| metric.label == *label))
        .unwrap_or(target.label);
    let evidence_digest = digest(
        "eval-recorded-comparison-v1",
        &(
            &binding,
            cohorts,
            &baseline.evidence,
            &candidate.evidence,
            &metrics,
        ),
    )?;
    Ok(ComparisonEvidence {
        binding,
        evidence_digest,
        definition,
        baseline: baseline.evidence,
        candidate: candidate.evidence,
        metrics,
        overlapping_changes,
        recorded_revision_changes,
        label,
    })
}

fn compare_metric(
    definition: &MetricDefinition,
    left: &recorded::MetricArm,
    right: &recorded::MetricArm,
    cases: Option<(&[Id], usize)>,
    limitations: &[ComparisonLimitation],
) -> MetricComparison {
    let baseline = left.summary();
    let candidate = right.summary();
    let mut limitations = limitations.to_vec();
    let minimum_sample = (definition.minimum_sample as usize).max(2);
    let enough_coverage = [&baseline, &candidate].into_iter().all(|arm| {
        let eligible = arm.coverage.eligible.get();
        arm.usable_runs >= minimum_sample
            && eligible > 0
            && arm.coverage.graded.get() as f64 / eligible as f64
                >= definition.minimum_coverage.get()
    });

    let (estimate, complete_pairs, measured_cases, enough_pairs) = match cases {
        Some((cases, planned)) => {
            let mut case_differences = BTreeMap::<&str, (f64, usize)>::new();
            let mut complete = 0;
            for (case, (baseline, candidate)) in
                cases.iter().zip(left.scores.iter().zip(&right.scores))
            {
                if let (Some(baseline), Some(candidate)) = (baseline, candidate) {
                    let (sum, runs) = case_differences.entry(case.as_str()).or_default();
                    *sum += candidate - baseline;
                    *runs += 1;
                    complete += 1;
                }
            }
            let n = case_differences.len();
            let estimate = (n > 0).then(|| {
                let difference = case_differences
                    .values()
                    .map(|(sum, runs)| sum / *runs as f64)
                    .sum::<f64>()
                    / n as f64;
                // Runs on the same frozen case are repeated measures. Average them first;
                // only a distinct case contributes an independent observation in [-1, 1].
                interval(definition, difference, 4.0 / n as f64)
            });
            let coverage = if cases.is_empty() {
                0.0
            } else {
                complete as f64 / cases.len() as f64
            };
            (
                estimate,
                Some(complete),
                Some(n),
                n >= minimum_sample
                    && coverage >= definition.minimum_coverage.get()
                    && n as f64 / planned as f64 >= definition.minimum_coverage.get(),
            )
        }
        None => {
            let estimate = baseline
                .mean_run_pass_rate
                .zip(candidate.mean_run_pass_rate)
                .map(|(base, candidate_mean)| {
                    interval(
                        definition,
                        candidate_mean - base,
                        1.0 / baseline.usable_runs as f64 + 1.0 / candidate.usable_runs as f64,
                    )
                });
            (estimate, None, None, true)
        }
    };
    if !(enough_coverage && enough_pairs && estimate.is_some()) {
        limitations.push(ComparisonLimitation::InsufficientCoverageOrSample);
    }
    if definition.provisional {
        limitations.push(ComparisonLimitation::ProvisionalMetric);
    }
    let comparable = !limitations.iter().any(|limitation| {
        matches!(
            limitation,
            ComparisonLimitation::TrialSetupMismatch
                | ComparisonLimitation::NonComparableMeasurement
        )
    });
    let estimate = estimate.filter(|_| comparable);
    let label = match (&estimate, limitations.is_empty()) {
        (Some(estimate), true) => classify(definition, estimate),
        _ => EvidenceLabel::Unvalidated,
    };
    MetricComparison {
        definition: definition.clone(),
        baseline,
        candidate,
        complete_pairs,
        measured_cases,
        planned_cases: cases.map(|(_, planned)| planned),
        estimate,
        label,
        limitations,
    }
}

fn interval(definition: &MetricDefinition, difference: f64, squared_ranges: f64) -> Estimate {
    let half_width = match (&definition.method, &definition.uncertainty) {
        (MetricMethod::DifferenceInMeanRunPassRates, UncertaintyMethod::Hoeffding) => {
            ((2.0 / (1.0 - definition.confidence.get())).ln() * squared_ranges / 2.0).sqrt()
        }
    };
    Estimate {
        difference,
        lower: (difference - half_width).max(-1.0),
        upper: (difference + half_width).min(1.0),
    }
}

fn classify(definition: &MetricDefinition, estimate: &Estimate) -> EvidenceLabel {
    if (estimate.lower <= 0.0 && estimate.upper >= 0.0)
        || estimate.difference.abs() < definition.minimum_effect.get()
    {
        return EvidenceLabel::Inconclusive;
    }
    match (definition.direction, estimate.difference > 0.0) {
        (MetricDirection::HigherIsBetter, true) | (MetricDirection::LowerIsBetter, false) => {
            EvidenceLabel::Improved
        }
        _ => EvidenceLabel::Regressed,
    }
}

#[derive(Clone, Debug, Default)]
struct Counts {
    passed: i64,
    failed: i64,
    ungraded: BTreeMap<String, (EvalOutcome, i64)>,
}

impl Counts {
    fn single(outcome: EvalOutcome, count: i64) -> Self {
        let mut counts = Self::default();
        counts.add_outcome(outcome, count);
        counts
    }

    fn add_outcome(&mut self, outcome: EvalOutcome, count: i64) {
        match outcome {
            EvalOutcome::Passed => self.passed += count,
            EvalOutcome::Failed => self.failed += count,
            _ => {
                let key = super::outcome_name(&outcome);
                self.ungraded.entry(key).or_insert((outcome, 0)).1 += count;
            }
        }
    }

    fn add(&mut self, other: &Self) {
        self.passed += other.passed;
        self.failed += other.failed;
        for (outcome, count) in other.ungraded.values() {
            self.add_outcome(outcome.clone(), *count);
        }
    }

    fn from_coverage(coverage: &EvalCoverage) -> Self {
        let mut counts = Self {
            passed: coverage.passed.get(),
            failed: coverage.failed.get(),
            ..Self::default()
        };
        for reason in &coverage.ungraded_reasons.0 {
            counts.add_outcome(reason.outcome.clone(), reason.count.get());
        }
        counts
    }

    fn total(&self) -> i64 {
        self.passed + self.failed + self.ungraded.values().map(|(_, count)| count).sum::<i64>()
    }

    fn score(&self) -> Option<f64> {
        let graded = self.passed + self.failed;
        if graded > 0 {
            Some(self.passed as f64 / graded as f64)
        } else {
            None
        }
    }

    fn coverage(&self) -> EvalCoverage {
        coverage(
            [
                (EvalOutcome::Passed, self.passed),
                (EvalOutcome::Failed, self.failed),
            ]
            .into_iter()
            .chain(self.ungraded.values().cloned())
            .filter(|(_, n)| *n > 0),
        )
    }
}
