//! Freeze approved public suite case resources for a prospective project trial.
use super::{FrozenTrial, TrialCase};
use crate::Runtime;
use devworks_core::{
    context::InvocationContext,
    ports::storage::{ConfigScope, ReadOptions, read_snapshot},
    protocol::{
        Id,
        provider::{ArtifactRef, Digest},
    },
    services::evals::{
        adoption::{self, Change},
        comparison::*,
        measurement::{self, ResolvedSuite},
        rubric::Rubric,
        runs::load_rubrics,
    },
};

pub struct MeasurementCase {
    pub path: String,
    pub id: Id,
    pub origin: CaseOrigin,
    pub check: Id,
    pub frozen: FrozenTrial,
}

pub struct FrozenMeasurement {
    pub suite: ResolvedSuite,
    pub cases: Vec<MeasurementCase>,
    pub(crate) rubrics: Vec<Rubric>,
}
impl FrozenMeasurement {
    pub fn load(
        runtime: &Runtime,
        scope: &ConfigScope,
        change: &Change,
        ctx: &InvocationContext,
        selected: Option<&Id>,
    ) -> Result<Option<Self>, String> {
        let project = ctx.project_id().ok_or("A trial project is required.")?;
        let store = runtime.store().as_ref();
        let revisions = read_snapshot(store, &ReadOptions::default(), |s| {
            adoption::applicable_suites(s, scope, &change.subject)
        })
        .map_err(|e| e.to_string())?;
        if revisions.is_empty() && selected.is_none() {
            return Ok(None);
        }
        let (item, revision) = match selected {
            Some(id) => revisions.iter().find(|(i, _)| &i.id == id),
            None if revisions.len() == 1 => revisions.first(),
            None => None,
        }
        .ok_or("Select an applicable approved evaluation suite.")?;
        let suite = measurement::resolve(item, revision)
            .map_err(|e| e.to_string())?
            .ok_or("The selected suite has no approved measurement.")?;
        let resources = revision
            .resources
            .as_array()
            .ok_or("The suite resources are unavailable.")?;
        if suite.unknown_case_projects != 0
            || suite.case_projects.is_empty()
            || suite.case_projects.len() > 1000
        {
            return Err("The approved suite must declare 1 to 1,000 frozen cases.".into());
        }
        let mut cases = Vec::new();
        for (path, expected) in &suite.case_projects {
            if matches!(
                change.subject.kind,
                devworks_core::protocol::records::EvalSubjectKind::Build
            ) && !expected.share_with_build_workers
            {
                return Err(
                    "The approved suite keeps this case private. A public build fixture requires shareWithBuildWorkers in the approved comparison.json."
                        .into(),
                );
            }
            let resource = resources
                .iter()
                .find(|r| r["path"] == path.as_str())
                .ok_or("An approved suite case is unavailable.")?;
            let reference: ArtifactRef = serde_json::from_value(resource["artifact"].clone())
                .map_err(|_| "Invalid suite case artifact.")?;
            if resource["sha256"] != reference.sha256.as_str() {
                return Err("The suite case digest changed.".into());
            }
            let (bytes, _) = runtime
                .artifacts()
                .read_exact(store, ctx, &reference, 4 * 1024 * 1024)
                .map_err(|_| "The approved case resource is unavailable.")?;
            let case: TrialCase = serde_json::from_slice(&bytes)
                .map_err(|_| "The suite case lacks a frozen native trial fixture.")?;
            let frozen = FrozenTrial::freeze(case)?;
            let check = expected
                .check_id
                .as_ref()
                .ok_or("The approved suite case lacks an individual check.")?;
            if expected.case_identity != frozen.case_identity()
                || expected.snapshot.as_ref().map(Digest::as_str) != Some(frozen.identity())
                || expected.fixture.as_ref() != Some(&frozen.fixture_digest())
                || !expected.permits(check, &frozen.measurement_digest(check))
            {
                return Err("The suite case differs from its approved snapshot.".into());
            }
            let origin = if &expected.project == project {
                CaseOrigin::Motivating
            } else {
                CaseOrigin::Independent
            };
            cases.push(MeasurementCase {
                path: path.clone(),
                id: Id::new(format!("case-{}", frozen.case_identity().as_str()))?,
                origin,
                check: check.clone(),
                frozen,
            });
        }
        let rubric_metrics: Vec<_> = suite
            .metrics
            .iter()
            .filter(|metric| matches!(metric.source, MetricSource::CalibratedRubric { .. }))
            .map(|metric| &metric.check_id)
            .collect();
        let mut rubrics = Vec::new();
        if !rubric_metrics.is_empty() {
            rubrics = load_rubrics(store, runtime.artifacts(), ctx, revision)
                .map_err(|error| error.to_string())?;
            rubrics.retain(|rubric| rubric_metrics.contains(&&rubric.id));
            if let Some(metric) = rubric_metrics
                .into_iter()
                .find(|metric| !rubrics.iter().any(|rubric| &rubric.id == *metric))
            {
                return Err(format!(
                    "The approved suite has no executable rubric for check {}.",
                    metric.as_str()
                ));
            }
        }
        Ok(Some(Self {
            suite,
            cases,
            rubrics,
        }))
    }
    pub fn definition(
        &self,
        change: &Change,
        settings: TrialSettings,
    ) -> Result<ComparisonDefinition, String> {
        let cases = self
            .cases
            .iter()
            .map(|case| {
                Ok(FrozenCase {
                    id: case.id.clone(),
                    origin: case.origin,
                    snapshot: Digest::try_from(case.frozen.identity().to_owned())?,
                    fixture: case.frozen.fixture_digest(),
                    case_identity: Some(case.frozen.case_identity()),
                    trial_measurement: Some(case.frozen.measurement_digest(&case.check)),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        Ok(ComparisonDefinition {
            subject: SubjectComparison {
                subject: change.subject.clone(),
                source_id: change.source_id.clone(),
                baseline: change
                    .baseline
                    .clone()
                    .ok_or("The proposal has no baseline.")?,
                candidate: change.candidate.clone(),
            },
            measurement: self.suite.measurement.clone(),
            target_metric: self.suite.target_metric.clone(),
            metrics: self.suite.metrics.clone(),
            design: ComparisonDesign::MatchedTrials { settings, cases },
        })
    }
}
