//! Read comparison criteria and component identities from the suite revision that owns them.
use super::{EvalService, comparison::*, invalid, session_measurement};
use crate::{
    fingerprint::canonical_digest,
    ports::storage::{
        InstructionKind, InstructionRevisionState, StorageError, StoredInstructionItem,
        StoredInstructionRevision,
    },
    protocol::{
        Id, ProjectId,
        provider::Digest,
        records::{EvalDeterministicCheck, EvalSubjectRef, EvalSuiteSnapshot},
        support::{BoundedList, BoundedText},
    },
    services::instructions::suite,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SuiteCriteria {
    pub target_metric: Id,
    pub metrics: Vec<MetricDefinition>,
    /// Case resources with known originating projects and frozen native case identities.
    #[serde(default)]
    pub case_projects: BTreeMap<String, SuiteCaseProject>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SuiteCaseProject {
    /// The approved suite explicitly releases this exact case's public task and
    /// disposable fixture to untrusted development-build workers. Historical cases are private.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub share_with_build_workers: bool,
    pub project: ProjectId,
    pub case_identity: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixture: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scorer_digest: Option<Digest>,
}

pub(crate) fn parse(
    files: &[(&str, &[u8])],
    checks: &[EvalDeterministicCheck],
) -> Result<Option<SuiteCriteria>, String> {
    let Some((_, bytes)) = files.iter().find(|(path, _)| *path == "comparison.json") else {
        return Ok(None);
    };
    if bytes.len() > suite::MAX_DEFINITION_BYTES {
        return Err("comparison.json exceeds suite definition size".into());
    }
    let criteria: SuiteCriteria =
        serde_json::from_slice(bytes).map_err(|e| format!("comparison.json: {e}"))?;
    super::comparison::validate_metrics(
        &criteria.metrics,
        &criteria.target_metric,
        files.iter().any(|(path, _)| path.starts_with("rubrics/")),
    )
    .map_err(|e| e.to_string())?;
    let case_ids: BTreeSet<_> = criteria
        .case_projects
        .values()
        .map(|case| case.case_identity.as_str())
        .collect();
    if case_ids.len() != criteria.case_projects.len()
        || criteria
            .case_projects
            .keys()
            .any(|path| !path.starts_with("cases/") || !files.iter().any(|(file, _)| file == path))
    {
        return Err(
            "comparison.json must name distinct case identities backed by suite case files".into(),
        );
    }
    for case in criteria.case_projects.values() {
        match (&case.check_id, &case.scorer_digest) {
            (None, None) if !case.share_with_build_workers => {} // Historical suites remain readable.
            (Some(check), Some(_)) if case.snapshot.is_some() && case.fixture.is_some()
                && checks.iter().any(|defined| &defined.id == check) => {}
            _ => return Err("each native case must bind its snapshot, fixture, defined check and scorer together".into()),
        }
    }
    if checks.iter().any(|check| {
        !criteria.metrics.iter().any(|metric| {
            metric.check_id == check.id && matches!(metric.source, MetricSource::RecordedCheck)
        })
    }) {
        return Err("comparison.json must cover every recorded check".into());
    }
    if criteria.metrics.iter().any(|metric| {
        matches!(metric.source, MetricSource::RecordedCheck)
            && !checks.iter().any(|check| check.id == metric.check_id)
    }) {
        return Err("comparison.json names an undefined recorded check".into());
    }
    Ok(Some(criteria))
}

pub struct ResolvedSuite {
    pub snapshot: EvalSuiteSnapshot,
    pub measurement: MeasurementRevision,
    pub metrics: Vec<MetricDefinition>,
    pub target_metric: Id,
    pub measures: Vec<EvalSubjectRef>,
    pub case_projects: BTreeMap<String, SuiteCaseProject>,
    pub unknown_case_projects: usize,
}

impl SuiteCaseProject {
    pub fn permits(&self, check: &Id, scorer: &Digest) -> bool {
        self.check_id.as_ref() == Some(check) && self.scorer_digest.as_ref() == Some(scorer)
    }
}

fn digest(value: &Value) -> Result<Digest, StorageError> {
    canonical_digest(value)
        .map(Digest)
        .map_err(|_| invalid("invalid suite component"))
}

/// The caller resolves visibility and effective precedence. A legacy suite can still grade
/// recorded work. Without approved criteria it cannot qualify a change or issue a notice.
pub fn resolve(
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
) -> Result<Option<ResolvedSuite>, StorageError> {
    if item.kind != InstructionKind::Suite
        || !item.enabled
        || !item.present
        || item.confined_project.is_some()
        || item.active_revision != Some(revision.revision)
        || revision.instruction_id != item.id
        || revision.state != InstructionRevisionState::Approved
    {
        return Ok(None);
    }
    let parsed = suite::parsed_of(revision)?;
    let Some(criteria) = parsed.comparison else {
        return Ok(None);
    };
    let snapshot = EvalSuiteSnapshot {
        id: item.id.clone(),
        revision: crate::protocol::Revision::new(revision.revision).map_err(|e| invalid(&e))?,
        name: BoundedText(item.name.clone()),
        checks: BoundedList(parsed.checks),
    };
    let mut files = BTreeMap::new();
    for resource in revision
        .resources
        .as_array()
        .ok_or_else(|| invalid("invalid suite resources"))?
    {
        let path = resource["path"]
            .as_str()
            .ok_or_else(|| invalid("invalid suite resource path"))?;
        let hash = resource["sha256"]
            .as_str()
            .ok_or_else(|| invalid("invalid suite resource digest"))?;
        files.insert(
            path,
            Digest::try_from(hash.to_owned()).map_err(|e| invalid(&e))?,
        );
    }
    let group = |prefix: &str| {
        files
            .iter()
            .filter(|(path, _)| path.starts_with(prefix))
            .collect::<BTreeMap<_, _>>()
    };
    let cases = group("cases/");
    let unknown_case_projects = cases
        .keys()
        .filter(|path| !criteria.case_projects.contains_key(***path))
        .count();
    let rubrics = group("rubrics/");
    let measurement = MeasurementRevision {
        suite_id: item.id.clone(),
        suite_revision: snapshot.revision.clone(),
        suite_content: Digest::try_from(revision.content_digest.clone())
            .map_err(|e| invalid(&e))?,
        cases: digest(&serde_json::json!(cases))?,
        fixtures: digest(&serde_json::json!(group("fixtures/")))?,
        grader: digest(
            &serde_json::json!({"checks":snapshot.checks, "resources":group("graders/")}),
        )?,
        judge: if rubrics.is_empty() {
            None
        } else {
            Some(digest(&serde_json::json!(rubrics))?)
        },
        accepted_exceptions: digest(&serde_json::json!(parsed.exceptions))?,
        session_evaluator: Digest(session_measurement(&snapshot)?),
        mcp_evaluator: Some(Digest(EvalService::mcp_measurement_digest(&snapshot)?)),
    };
    Ok(Some(ResolvedSuite {
        snapshot,
        measurement,
        metrics: criteria.metrics,
        target_metric: criteria.target_metric,
        measures: parsed.measures,
        case_projects: criteria.case_projects,
        unknown_case_projects,
    }))
}
