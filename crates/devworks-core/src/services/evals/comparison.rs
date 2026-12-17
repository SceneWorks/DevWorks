//! Compare immutable recorded evidence. The runtime supplies host-owned trial receipts and
//! production cohort membership. No agent/tool input, inference, or proposal mutation enters
//! this service.
pub mod factorial;
mod judged;
mod native;
mod paired;
mod recorded;
pub mod rsi;

pub use judged::{JudgeObservation, RubricSelection, recorded_selections};
pub use native::{
    NativeTrialPair, NativeTrialRunRef, NativeTrialStepRef, NativeTrialSummary,
    paired_trial_contrast,
};
pub use paired::*;

use super::{coverage, invalid};
use crate::fingerprint::canonical_digest;
use crate::ports::storage::{ReadSnapshot, StorageError};
use crate::protocol::provider::Digest;
use crate::protocol::records::{
    EvalCoverage, EvalOutcome, EvalRevisionSource, EvalSubjectKind, EvalSubjectRef,
    EvalSuiteSnapshot,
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

pub use super::trial::{SubjectRevision, TrialSettings};

impl SubjectComparison {
    fn check(&self) -> Result<(), StorageError> {
        self.subject.check().map_err(StorageError::InvalidRecord)?;
        if self.baseline == self.candidate {
            return Err(invalid("baseline and candidate identify the same revision"));
        }
        Ok(())
    }

    pub(super) fn category(&self) -> &'static str {
        match self.subject.kind {
            EvalSubjectKind::Skill => "eval.skill",
            EvalSubjectKind::Role => "eval.role",
            EvalSubjectKind::Convention => "eval.convention",
            EvalSubjectKind::LessonRule => "eval.rule",
            EvalSubjectKind::Routing => "eval.routing",
            EvalSubjectKind::Build => "eval.app",
            EvalSubjectKind::PackageContribution => "eval.package",
        }
    }

    pub(super) fn is_recorded_kind(&self, kind: &str) -> bool {
        kind == self.category()
            || (kind == "eval.override"
                && matches!(
                    self.subject.kind,
                    EvalSubjectKind::Skill | EvalSubjectKind::Role
                ))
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

    pub(super) fn validate_recorded(
        &self,
        suite: &EvalSuiteSnapshot,
        digest: &str,
        mcp: bool,
    ) -> Result<Digest, StorageError> {
        let expected = if mcp {
            self.mcp_evaluator.as_ref()
        } else {
            Some(&self.session_evaluator)
        };
        if self.suite_id != suite.id
            || self.suite_revision != suite.revision
            || expected.is_none_or(|expected| expected.as_str() != digest)
        {
            return Err(invalid(
                "grade requires the selected immutable suite and evaluator",
            ));
        }
        self.binding()
    }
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
    /// Exact outcome grader digest recorded by the native trial runner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial_measurement: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_identity: Option<Digest>,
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

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MetricSource {
    #[default]
    RecordedCheck,
    CalibratedRubric {
        configuration: Digest,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MetricDefinition {
    /// ID of the check or rubric declared in the immutable suite.
    pub check_id: Id,
    #[serde(default)]
    pub source: MetricSource,
    pub direction: MetricDirection,
    pub method: MetricMethod,
    pub uncertainty: UncertaintyMethod,
    pub confidence: Probability,
    pub minimum_effect: Probability,
    pub minimum_sample: u32,
    pub minimum_coverage: Probability,
    pub provisional: bool,
    /// The suite can require held-out evidence even when none is available.
    #[serde(default)]
    pub require_held_out_cases: bool,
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

pub(super) fn validate_metrics(
    metrics: &[MetricDefinition],
    target_metric: &Id,
    has_judge: bool,
) -> Result<(), StorageError> {
    if metrics.is_empty()
        || metrics.len() > MAX_METRICS
        || !distinct(metrics.iter().map(|metric| &metric.check_id))
        || !metrics
            .iter()
            .any(|metric| &metric.check_id == target_metric)
    {
        return Err(invalid(
            "comparison must declare a unique target and suite metrics",
        ));
    }
    for metric in metrics {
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
            || matches!(metric.source, MetricSource::CalibratedRubric { .. }) && !has_judge
        {
            return Err(invalid("invalid metric confidence or minimum sample"));
        }
    }
    Ok(())
}

impl ComparisonDefinition {
    pub fn binding(&self) -> Result<Digest, StorageError> {
        self.subject.check()?;
        validate_metrics(
            &self.metrics,
            &self.target_metric,
            self.measurement.judge.is_some(),
        )?;
        if let ComparisonDesign::MatchedTrials { cases, .. } = &self.design {
            let snapshots: HashSet<_> = cases
                .iter()
                .map(|case| (case.snapshot.as_str(), case.fixture.as_str()))
                .collect();
            let mut origins = std::collections::HashMap::new();
            let conflicting_origins = cases.iter().any(|case| {
                origins
                    .insert(case_key(case), case.origin)
                    .is_some_and(|previous| previous != case.origin)
            });
            if cases.is_empty()
                || cases.len() > MAX_RUNS_PER_ARM
                || !distinct(cases.iter().map(|case| &case.id))
                || snapshots.len() != cases.len()
                || conflicting_origins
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
    NativeTrial {
        project_id: ProjectId,
        run_id: Id,
    },
}

/// Select an immutable report. Its grading receipt supplies the measurement identity.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedGrade {
    pub report_id: Id,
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
    NativeTrials {
        project_id: ProjectId,
        pairs: Vec<NativeTrialPair>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub validation_origin: Option<CaseOrigin>,
    pub trial_cohorts: Vec<TrialCohortResult>,
    pub estimate: Option<Estimate>,
    pub label: EvidenceLabel,
    pub limitations: Vec<ComparisonLimitation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialCohortResult {
    pub origin: CaseOrigin,
    pub planned_cases: Vec<Id>,
    pub run_cases: Vec<Id>,
    pub measured_cases: usize,
    pub unique_planned_cases: usize,
    pub complete_pairs: usize,
    pub baseline: TrialArmCoverage,
    pub candidate: TrialArmCoverage,
    pub estimate: Option<Estimate>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrialArmCoverage {
    pub eligible: i64,
    pub graded: i64,
    pub usable_runs: usize,
}

impl TrialArmCoverage {
    fn add(&mut self, counts: (i64, i64), score: Option<f64>) {
        self.eligible += counts.0;
        self.graded += counts.1;
        self.usable_runs += usize::from(score.is_some());
    }

    fn satisfies(&self, minimum: usize, coverage: f64) -> bool {
        self.usable_runs >= minimum
            && self.eligible > 0
            && self.graded as f64 / self.eligible as f64 >= coverage
    }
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
    pub prior_evidence: Option<Digest>,
    pub prior_measurement: Option<Digest>,
    pub prior_measurement_binding: Option<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_trial: Option<NativeTrialSummary>,
    /// Actual image of the process that recorded each observed step of a production build
    /// comparison. Null marks pre-attribution or unsupported hosts.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub running_images: BTreeMap<i64, Option<Digest>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transcript: Option<TranscriptBoundary>,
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
    judges: Vec<JudgeObservation>,
}

impl ComparisonEvidence {
    pub fn definition(&self) -> &ComparisonDefinition {
        &self.definition
    }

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

    pub fn judges(&self) -> &[JudgeObservation] {
        &self.judges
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
    compare_with_rubrics(snapshot, definition, cohorts, &[])
}

/// Host-only comparison with additional immutable model-graded verdicts. Each selected
/// output is verified against its producer before it can enter the metric.
pub fn compare_with_rubrics(
    snapshot: &dyn ReadSnapshot,
    definition: ComparisonDefinition,
    cohorts: &ComparisonCohorts,
    rubrics: &[RubricSelection],
) -> Result<ComparisonEvidence, StorageError> {
    compare_owned(snapshot, definition, cohorts, rubrics, None)
}

/// Only the native adoption event supplies evidence of a treatment's derived route effects.
pub fn compare_adopted(
    snapshot: &dyn ReadSnapshot,
    adoption: &crate::protocol::EventId,
    definition: ComparisonDefinition,
    cohorts: &ComparisonCohorts,
    rubrics: &[RubricSelection],
) -> Result<ComparisonEvidence, StorageError> {
    let event = snapshot
        .history()
        .event(adoption)?
        .ok_or(StorageError::ScopeDenied)?;
    let change = super::monitor::Adoption::from_event(event)?.ok_or(StorageError::ScopeDenied)?;
    if serde_json::json!(change.subject) != serde_json::json!(definition.subject) {
        return Err(StorageError::ScopeDenied);
    }
    compare_owned(snapshot, definition, cohorts, rubrics, Some(&change))
}
fn compare_owned(
    snapshot: &dyn ReadSnapshot,
    definition: ComparisonDefinition,
    cohorts: &ComparisonCohorts,
    rubrics: &[RubricSelection],
    adoption: Option<&super::monitor::Adoption>,
) -> Result<ComparisonEvidence, StorageError> {
    let binding = definition.binding()?;
    let measurement = definition.measurement.binding()?;
    let (mut baseline, mut candidate, case_ids, overlapping_changes, mut limitations) =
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
                ComparisonDesign::MatchedTrials { settings, cases },
                ComparisonCohorts::NativeTrials { project_id, pairs },
            ) => {
                let trials = native::collect_trial(
                    snapshot,
                    &definition,
                    &measurement,
                    settings,
                    cases,
                    project_id,
                    pairs,
                )?;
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
    let judges = judged::apply(
        snapshot,
        &definition,
        &mut baseline,
        &mut candidate,
        rubrics,
    )?;
    let recorded_revision_changes = if case_ids.is_none() {
        let mut changes = recorded::revision_changes(&definition.subject, &baseline, &candidate);
        if let Some(adopted) = adoption {
            let key = super::treatment::key(
                &adopted.subject.source_id,
                &adopted.subject.baseline,
                &adopted.subject.candidate,
            );
            let proof = if let Some(v) = adopted.event.payload["evidence"].get("derivedRoutes") {
                Some(v.clone())
            } else if matches!(adopted.subject.subject.kind, EvalSubjectKind::Routing) {
                snapshot.history().event(&key)?.and_then(|r| {
                    r.payload
                        .get("derivedRoutes")
                        .filter(|v| !v.is_null())
                        .cloned()
                })
            } else {
                None
            };
            let routes = proof
                .map(serde_json::from_value::<super::treatment::Routes>)
                .transpose()
                .map_err(|_| invalid("owner treatment routes"))?;
            let empty = format!("none-{}", adopted.subject.category().replace('.', "-"));
            changes.retain(|c| {
                !(routes.as_ref().is_some_and(|r| r.explains(c))
                    || (c.source_id.as_str() == empty && c.kind.0 == adopted.subject.category()))
            });
        }
        changes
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
            Some((run_cases, cases.as_slice()))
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
            &judges,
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
        judges,
    })
}

fn compare_metric(
    definition: &MetricDefinition,
    left: &recorded::MetricArm,
    right: &recorded::MetricArm,
    cases: Option<(&[Id], &[FrozenCase])>,
    limitations: &[ComparisonLimitation],
) -> MetricComparison {
    let baseline = left.summary();
    let candidate = right.summary();
    let mut limitations = limitations.to_vec();
    if left.incompatible_measurement || right.incompatible_measurement {
        limitations.push(ComparisonLimitation::NonComparableMeasurement);
    }
    let minimum_sample = (definition.minimum_sample as usize).max(2);
    let enough_coverage = [&baseline, &candidate].into_iter().all(|arm| {
        let eligible = arm.coverage.eligible.get();
        arm.usable_runs >= minimum_sample
            && eligible > 0
            && arm.coverage.graded.get() as f64 / eligible as f64
                >= definition.minimum_coverage.get()
    });

    let mut trial_cohorts = cases.map_or_else(Vec::new, |(runs, cases)| {
        trial_summaries(definition, left, right, runs, cases)
    });
    let selected = trial_cohorts.first().filter(|group| {
        group.origin == CaseOrigin::Independent || !definition.require_held_out_cases
    });
    let (estimate, complete_pairs, measured_cases, planned_cases, enough_pairs) =
        match (cases, selected) {
            (Some(_), Some(group)) => {
                let coverage = definition.minimum_coverage.get();
                let sufficient = group.baseline.satisfies(minimum_sample, coverage)
                    && group.candidate.satisfies(minimum_sample, coverage)
                    && group.measured_cases >= minimum_sample
                    && group.complete_pairs as f64 / group.run_cases.len() as f64 >= coverage
                    && group.measured_cases as f64 / group.unique_planned_cases as f64 >= coverage;
                (
                    group.estimate.clone(),
                    Some(group.complete_pairs),
                    Some(group.measured_cases),
                    Some(group.unique_planned_cases),
                    sufficient,
                )
            }
            (Some(_), None) => (None, Some(0), Some(0), Some(0), false),
            (None, _) => {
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
                (estimate, None, None, None, enough_coverage)
            }
        };
    if !(enough_pairs && estimate.is_some()) {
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
    let validation_origin = selected.map(|group| group.origin);
    if !comparable {
        for group in &mut trial_cohorts {
            group.estimate = None;
        }
    }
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
        planned_cases,
        validation_origin,
        trial_cohorts,

        estimate,
        label,
        limitations,
    }
}

fn case_key(case: &FrozenCase) -> (&str, Option<&str>) {
    case.case_identity.as_ref().map_or_else(
        || (case.snapshot.as_str(), Some(case.fixture.as_str())),
        |identity| (identity.as_str(), None),
    )
}

fn trial_summaries(
    metric: &MetricDefinition,
    left: &recorded::MetricArm,
    right: &recorded::MetricArm,
    runs: &[Id],
    cases: &[FrozenCase],
) -> Vec<TrialCohortResult> {
    let index: std::collections::HashMap<_, _> =
        cases.iter().map(|case| (&case.id, case)).collect();
    [CaseOrigin::Independent, CaseOrigin::Motivating]
        .into_iter()
        .filter_map(|origin| {
            let planned: Vec<_> = cases.iter().filter(|case| case.origin == origin).collect();
            if planned.is_empty() {
                return None;
            }
            let unique_planned_cases = planned
                .iter()
                .map(|case| case_key(case))
                .collect::<HashSet<_>>()
                .len();
            let mut cohort = TrialCohortResult {
                origin,
                planned_cases: planned.iter().map(|case| case.id.clone()).collect(),
                run_cases: vec![],
                measured_cases: 0,
                unique_planned_cases,
                complete_pairs: 0,
                baseline: TrialArmCoverage::default(),
                candidate: TrialArmCoverage::default(),
                estimate: None,
            };
            let mut differences = BTreeMap::<_, (f64, usize)>::new();
            for (i, id) in runs.iter().enumerate() {
                let case = index[id];
                if case.origin != origin {
                    continue;
                }
                cohort.run_cases.push(id.clone());
                cohort.baseline.add(left.run_coverage[i], left.scores[i]);
                cohort.candidate.add(right.run_coverage[i], right.scores[i]);
                if let (Some(baseline), Some(candidate)) = (left.scores[i], right.scores[i]) {
                    let (sum, count) = differences.entry(case_key(case)).or_default();
                    *sum += candidate - baseline;
                    *count += 1;
                    cohort.complete_pairs += 1;
                }
            }
            let n = differences.len();
            cohort.measured_cases = n;
            cohort.estimate = (n > 0).then(|| {
                // Average repeated measures before treating distinct case lineages as independent.
                let mean = differences
                    .values()
                    .map(|(sum, count)| sum / *count as f64)
                    .sum::<f64>()
                    / n as f64;
                interval(metric, mean, 4.0 / n as f64)
            });
            Some(cohort)
        })
        .collect()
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
