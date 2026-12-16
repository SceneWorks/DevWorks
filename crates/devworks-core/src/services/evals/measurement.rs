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
    /// disposable fixture to an isolated worker process. Historical cases are private.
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
    if !item.enabled || !item.present || item.active_revision != Some(revision.revision) {
        return Ok(None);
    }
    resolve_pinned(item, revision)
}

/// Reconstruct an approved historical measurement for reading its frozen inputs.
pub fn resolve_pinned(
    item: &StoredInstructionItem,
    revision: &StoredInstructionRevision,
) -> Result<Option<ResolvedSuite>, StorageError> {
    if item.kind != InstructionKind::Suite
        || item.confined_project.is_some()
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
        revision: crate::protocol::Revision::new(revision.revision).map_err(invalid)?,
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
        files.insert(path, Digest::try_from(hash.to_owned()).map_err(invalid)?);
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
        suite_content: Digest::try_from(revision.content_digest.clone()).map_err(invalid)?,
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
        accepted_exceptions: digest(&serde_json::json!([
            "accepted-recorded-instance-v1",
            parsed.exceptions
        ]))?,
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

/// Match a suite explicitly selected for automatic grading to the active native revision
/// at the source. Host-configured snapshots without that owner still grade normally.
pub(super) fn automatic_binding(
    mut read: super::adoption::Reader<'_>,
    project: Option<&ProjectId>,
    session: Option<&Id>,
    selected: &EvalSuiteSnapshot,
) -> Result<Option<Digest>, StorageError> {
    use crate::ports::storage::{ConfigScope, InstructionOrigin};
    let Some(item) = read.instructions().instruction_item(&selected.id)? else {
        return Ok(None);
    };
    if item
        .scope
        .project_id()
        .is_some_and(|owner| Some(owner) != project)
    {
        return Ok(None);
    }
    if let Some(repo) = item.scope.repository_id() {
        let Some(session) = session else {
            return Ok(None);
        };
        let repos = match &mut read {
            super::adoption::Reader::Snapshot(s) => {
                s.sessions().session_repository_scope(session)?
            }
            super::adoption::Reader::Write(tx) => {
                tx.sessions().session_repository_scope(session)?
            }
        };
        if !repos.contains(repo) {
            return Ok(None);
        }
    }
    let Some(revision) = read
        .instructions()
        .instruction_revision(&item.id, selected.revision.get())?
    else {
        return Ok(None);
    };
    let scope = project
        .cloned()
        .map_or(ConfigScope::Workspace, ConfigScope::Project);
    if revision.confined_project.is_some()
        || (item.origin == InstructionOrigin::Package
            && !crate::services::instructions::package_suites::active_for_scope(
                read.packages(),
                &scope,
                &revision,
            )?)
    {
        return Ok(None);
    }
    let Some(suite) = resolve(&item, &revision)? else {
        return Ok(None);
    };
    if serde_json::json!(suite.snapshot) != serde_json::json!(selected) {
        return Ok(None);
    }
    suite.measurement.binding().map(Some)
}

/// A final, older unbound report must not hide newly approved measurement work. Package
/// exclusions keep their ordinary grades and stay outside the active suite's intake.
pub fn mcp_catchup(
    read: &dyn crate::ports::storage::ReadSnapshot,
    suite: &EvalSuiteSnapshot,
) -> Result<(Option<Digest>, Vec<String>), StorageError> {
    let binding = automatic_binding(super::adoption::Reader::Snapshot(read), None, None, suite)?;
    let mut excluded = Vec::new();
    if binding.is_some()
        && let Some(item) = read.instructions().instruction_item(&suite.id)?
        && item.origin == crate::ports::storage::InstructionOrigin::Package
        && let Some(rev) = read
            .instructions()
            .instruction_revision(&item.id, suite.revision.get())?
    {
        let owner = crate::services::instructions::package_suites::origin(&rev)?;
        if let Some(package) = read.packages().package(owner.package_id.as_str())? {
            excluded.extend(
                crate::services::packages::policy::disabled_projects(&package).map(str::to_owned),
            );
        }
    }
    Ok((binding, excluded))
}
