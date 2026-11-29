//! Read-only measurement of skill delivery and always-on context from durable sessions.
use super::{EvalService, attribution, invalid};
use crate::ports::storage::{
    ApplicationStore, EventFilter, MAX_PAGE, ReadOptions, ReadSnapshot, SessionPosition,
    SessionScope, StorageError, StoredContextSource, StoredEntry, StoredSession, read_snapshot,
};
use crate::protocol::provider::{ArtifactRef, TranscriptBody};
use crate::protocol::{EventId, Id, ProjectId, Revision};
use crate::providers::context::ProviderContext;
use crate::services::artifacts::ArtifactService;
use crate::settings::catalog::AgentRole;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::Arc;

pub const PROVIDER_RESULT_AGGREGATE: &str = "provider_result";
pub const PROVIDER_RESULT_KIND: &str = "ProviderResultRecorded";
pub const SKILL_READ_FIELD: &str = "evalSkillRead";
pub const CONTEXT_FIELD: &str = "evalContext";
pub const ELIGIBILITY_FIELD: &str = "evalSkillEligibility";
pub const REVISIONS_FIELD: &str = "evalRevisions";
pub const EVAL_SESSION_AGGREGATE: &str = "eval_session";
pub const NATIVE_CONTEXT_KIND: &str = "EvalNativeContextObserved";
pub const PACKAGE_SKILL_READ_KIND: &str = "EvalPackageSkillReadObserved";

/// The settings source applied to the loaded role, admitted route, and running build.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedNativeRevisions {
    pub role_revision: Option<String>,
    pub routing_revision: String,
    pub app_revision: String,
}
const PROVIDER_CONTEXT_LIMIT: u64 = 8 * 1024 * 1024;
const SKILL_READ_LIMIT: u64 = 64 * 1024;

pub fn provider_role(role: &str) -> Option<Id> {
    AgentRole::ALL
        .into_iter()
        .chain([AgentRole::PlanReviewer])
        .find(|candidate| format!("{candidate:?}") == role)
        .map(|candidate| Id::new(candidate.as_str()).expect("agent role ID"))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillRevision {
    pub instruction_id: Id,
    pub revision: Revision,
}

impl Ord for SkillRevision {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.instruction_id.as_str(), self.revision.get())
            .cmp(&(other.instruction_id.as_str(), other.revision.get()))
    }
}

impl PartialOrd for SkillRevision {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The scope and revisions independently qualified by the native instruction guard.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillEligibility {
    pub project_id: Option<ProjectId>,
    pub revisions: Vec<SkillRevision>,
}

impl SkillEligibility {
    pub fn from_selection(
        project_id: Option<ProjectId>,
        stamp: Option<&crate::providers::instructions::SkillStamp>,
    ) -> Self {
        Self {
            project_id,
            revisions: stamp
                .into_iter()
                .flat_map(|stamp| &stamp.skills)
                .map(|entry| SkillRevision {
                    instruction_id: entry.instruction_id.clone(),
                    revision: Revision::new(entry.revision)
                        .expect("validated selected skill revision"),
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedSkillRead {
    pub instruction_id: Id,
    pub revision: Option<Revision>,
}

pub fn is_skill_read(capability: &str) -> bool {
    matches!(
        capability,
        "devworks-query/skills.read" | "devworks/skills.read"
    )
}

/// Compact evidence derived from the validated material that the encoder submitted. The
/// skill catalog is rendered as a single block, but each entry identifies one included source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedProviderContext {
    pub sources: Vec<RecordedSkillSource>,
    pub token_estimate: u64,
    pub role_instruction_digest: String,
    #[serde(default)]
    pub repository_revisions: Vec<(Id, String)>,
    #[serde(default)]
    pub instruction_sources_complete: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_results: Vec<(String, String)>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RecordedSkillSource {
    pub skill: SkillRevision,
    pub disposition: SkillDisposition,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum SkillDisposition {
    Included,
    Truncated,
    Omitted,
}

impl RecordedProviderContext {
    pub fn from_material(context: &ProviderContext) -> Self {
        let guide_count: usize = context
            .instruction_stamps
            .iter()
            .map(|s| s.sources.len())
            .sum();
        // The encoder has validated the suffix and catalog positions.
        let prefix_count = context
            .instructions
            .len()
            .saturating_sub(guide_count + usize::from(context.skill_stamp.is_some()));
        let prefix: Vec<_> = context.instructions[..prefix_count]
            .iter()
            .filter(|block| block.text != crate::providers::instructions::TOOL_WINDOW_NOTICE)
            .map(|block| block.text.as_str())
            .collect();
        let role_instruction_digest =
            crate::fingerprint::sha256_hex(prefix.join("\n\n").as_bytes());
        use crate::providers::context::{ContentBlock, ResultBlock};
        let mut calls = std::collections::HashMap::new();
        let mut tool_results = Vec::new();
        let mut complete = true;
        for block in context.messages.iter().flat_map(|m| &m.content) {
            match block {
                ContentBlock::Native { .. } => complete = false,
                ContentBlock::ToolCall {
                    call_id, arguments, ..
                } => {
                    if calls.insert(call_id, arguments).is_some() {
                        complete = false;
                    }
                }
                ContentBlock::ToolResult {
                    call_id,
                    operation_id,
                    content,
                    ..
                } => {
                    let Some(args) = calls.remove(call_id) else {
                        complete = false;
                        continue;
                    };
                    let binding = super::production_tools::call_binding(call_id, args);
                    if content.is_empty() {
                        complete = false;
                    }
                    for (index, block) in content.iter().enumerate() {
                        match block {
                            ResultBlock::Text { text }
                                if index == 0
                                    || (operation_id.is_some()
                                        && text.starts_with("Tool operation update: ")) =>
                            {
                                tool_results.push((
                                    binding.clone(),
                                    crate::fingerprint::sha256_hex(text.as_bytes()),
                                ))
                            }
                            _ => complete = false,
                        }
                    }
                }
                _ => {}
            }
        }
        Self {
            sources: context
                .skill_stamp
                .iter()
                .flat_map(|stamp| &stamp.skills)
                .filter_map(|entry| {
                    Some(RecordedSkillSource {
                        skill: SkillRevision {
                            instruction_id: entry.instruction_id.clone(),
                            revision: Revision::new(entry.revision).ok()?,
                        },
                        disposition: SkillDisposition::Included,
                    })
                })
                .collect(),
            token_estimate: context
                .instructions
                .iter()
                .map(|block| (block.text.len() as u64).div_ceil(4))
                .sum(),
            role_instruction_digest,
            instruction_sources_complete: complete,
            tool_results,
            repository_revisions: context
                .instruction_stamps
                .iter()
                .map(|stamp| (stamp.repository_id.clone(), stamp.revision.clone()))
                .collect(),
        }
    }
}

/// A half-open period in Unix milliseconds. A session enters the cohort when it was created
/// or had a transcript entry during the period. Only entries within the period supply delivery
/// and read observations. The snapshot sequence fixes the set of records read for this report.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SkillDeliveryPeriod {
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", content = "projectId", rename_all = "camelCase")]
pub enum SkillDeliveryScope {
    All,
    Workspace,
    Project(ProjectId),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDeliveryReport {
    pub period: SkillDeliveryPeriod,
    pub scope: SkillDeliveryScope,
    pub source_watermark: i64,
    pub native_sessions: u64,
    pub eligibility_evidence_unavailable: u64,
    // An external command is a durable coverage unit. DevWorks has no external session ID.
    pub external_mcp_records_evidence_unavailable: u64,
    pub delivery_evidence_unavailable: u64,
    pub opening_evidence_unavailable: u64,
    pub always_on_evidence_unavailable: u64,
    pub skills: Vec<SkillDelivery>,
    pub always_on: Vec<AlwaysOnContext>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDelivery {
    pub skill: SkillRevision,
    pub eligible_sessions: u64,
    pub delivery_observed_sessions: u64,
    pub delivered_sessions: u64,
    pub opening_observed_sessions: u64,
    pub opened_sessions: u64,
    /// Classification requires usable evidence for every known eligible session.
    pub unreachable: bool,
    pub unused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AlwaysOnRevision {
    Exact { revision: String },
    Mixed,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AlwaysOnContext {
    pub role: Id,
    pub revision: AlwaysOnRevision,
    /// Each session contributes its peak recorded always-on token estimate within the period.
    pub session_count: u64,
    pub median_tokens: f64,
    pub min_tokens: u64,
    pub max_tokens: u64,
}

#[derive(Default)]
struct SessionEvidence {
    eligible: BTreeSet<SkillRevision>,
    eligibility_complete: bool,
    delivered: BTreeSet<SkillRevision>,
    opened: BTreeSet<SkillRevision>,
    unknown_opening: HashSet<Id>,
    unknown_opening_target: bool,
    delivery_complete: bool,
    observed_omissions: Option<BTreeSet<SkillRevision>>,
    context_complete: bool,
    opening_complete: bool,
    role_revisions: BTreeSet<String>,
    context_revisions: BTreeSet<String>,
    peak_tokens_by_role: BTreeMap<String, u64>,
}

impl SessionEvidence {
    fn add_sources(
        &mut self,
        selection: Option<SkillEligibility>,
        sources: impl IntoIterator<Item = RecordedSkillSource>,
    ) {
        self.eligibility_complete &= selection.is_some();
        let eligible =
            selection.map(|selection| selection.revisions.into_iter().collect::<BTreeSet<_>>());
        if let Some(eligible) = &eligible {
            self.eligible.extend(eligible.iter().cloned());
        }
        for source in sources {
            if eligible
                .as_ref()
                .is_some_and(|selected| !selected.contains(&source.skill))
            {
                continue;
            }
            self.eligible.insert(source.skill.clone());
            if matches!(
                source.disposition,
                SkillDisposition::Included | SkillDisposition::Truncated
            ) {
                self.delivered.insert(source.skill);
            }
        }
    }

    fn incomplete_delivery(&mut self, omissions: BTreeSet<SkillRevision>) {
        self.delivery_complete = false;
        match &mut self.observed_omissions {
            Some(previous) => previous.retain(|skill| omissions.contains(skill)),
            None => self.observed_omissions = Some(omissions),
        }
    }

    fn add_native_observation(
        &mut self,
        observation: ProviderObservation,
    ) -> Result<(), StorageError> {
        let Some(delivery) = observation.delivery else {
            self.add_sources(observation.eligibility, []);
            self.incomplete_delivery(BTreeSet::new());
            self.context_complete = false;
            return Ok(());
        };
        let mut skills: Vec<_> = delivery
            .sources
            .iter()
            .map(|source| source.skill.clone())
            .collect();
        skills.sort_unstable();
        self.add_sources(observation.eligibility, delivery.sources);
        if let (Some(role), Some(revisions)) = (observation.role, observation.revisions)
            && let Some(role_revision) = revisions.role_revision
        {
            let identity = crate::fingerprint::canonical_digest(&serde_json::json!({
                "skills": skills, "repositories": delivery.repository_revisions,
                "route": revisions.routing_revision, "app": revisions.app_revision,
            }))
            .map_err(|_| invalid("recorded context revision identity"))?;
            self.add_context(role, role_revision, identity, delivery.token_estimate);
        } else {
            self.context_complete = false;
        }
        Ok(())
    }

    fn add_context(
        &mut self,
        role: Id,
        role_revision: String,
        context_revision: String,
        tokens: u64,
    ) {
        let peak = self
            .peak_tokens_by_role
            .entry(role.as_str().to_owned())
            .or_default();
        *peak = (*peak).max(tokens);
        self.role_revisions.insert(role_revision);
        self.context_revisions.insert(context_revision);
    }
}

fn source_row(source: &StoredContextSource) -> Option<RecordedSkillSource> {
    if source.kind != "eval.skill" || source.source_id.as_str() == "none-eval-skill" {
        return None;
    }
    let disposition = match source.disposition.as_str() {
        "Included" => SkillDisposition::Included,
        "Truncated" => SkillDisposition::Truncated,
        "Omitted" => SkillDisposition::Omitted,
        _ => return None,
    };
    Some(RecordedSkillSource {
        skill: SkillRevision {
            instruction_id: source.source_id.clone(),
            revision: Revision::new(source.source_revision).ok()?,
        },
        disposition,
    })
}

struct ProviderObservation {
    role: Option<Id>,
    eligibility: Option<SkillEligibility>,
    delivery: Option<RecordedProviderContext>,
    revisions: Option<RecordedNativeRevisions>,
}

fn decode_provider_observation(
    event: &crate::ports::storage::EventRecord,
    session: &StoredSession,
) -> Option<ProviderObservation> {
    if event.kind != PROVIDER_RESULT_KIND
        || event.project_id != session.project_id
        || event.payload["sessionId"].as_str() != Some(session.id.as_str())
    {
        return None;
    }
    let role = event.payload["evalRole"]
        .as_str()
        .and_then(|role| Id::new(role).ok());
    let eligibility =
        serde_json::from_value::<SkillEligibility>(event.payload[ELIGIBILITY_FIELD].clone())
            .ok()
            .filter(|selection| selection.project_id == session.project_id);
    let delivery = serde_json::from_value(event.payload[CONTEXT_FIELD].clone()).ok();
    Some(ProviderObservation {
        role,
        eligibility,
        delivery,
        revisions: serde_json::from_value(event.payload[REVISIONS_FIELD].clone()).ok(),
    })
}

fn provider_context(
    snapshot: &dyn ReadSnapshot,
    session: &StoredSession,
    entry: &StoredEntry,
    attempt: &Id,
    artifacts: Option<&ArtifactService>,
) -> Result<Option<ProviderObservation>, StorageError> {
    let page = snapshot.history().page(
        &EventFilter::Aggregate {
            kind: PROVIDER_RESULT_AGGREGATE.into(),
            id: attempt.as_str().into(),
        },
        0,
        1,
    )?;
    let Some(event) = page.events.first().filter(|event| {
        event.kind == PROVIDER_RESULT_KIND
            && event.project_id == session.project_id
            && event.payload["attemptId"].as_str() == Some(attempt.as_str())
            && event.payload["binding"]["contextEpoch"]
                .as_str()
                .and_then(|e| e.parse::<i64>().ok())
                == Some(entry.context_epoch)
            && event.payload["turnStartSequence"]
                .as_i64()
                .is_some_and(|seq| seq < entry.sequence)
    }) else {
        return Ok(None);
    };
    if let Some(observation) = decode_provider_observation(event, session) {
        return Ok(Some(observation));
    }

    // Before compact projections were recorded, the provider result and the admission
    // ledger still linked completed work to its exact input artifact. Unsuccessful legacy
    // results cannot prove that the endpoint received the context.
    if !matches!(
        event.payload["outcome"].as_str(),
        Some("Completed" | "ToolCallsReady" | "Incomplete")
    ) || event.payload.get("sessionId").is_some()
    {
        return Ok(None);
    }
    let Some(bound) = snapshot
        .usage()
        .inference_attempt(attempt)?
        .filter(|bound| {
            bound.session_id.as_ref() == Some(&session.id)
                && bound.actor_id == event.actor
                && bound.project_id == event.project_id
                && event.operation_id.as_ref() == Some(&bound.operation_id)
        })
    else {
        return Ok(None);
    };
    let Ok(source) = serde_json::from_value(event.payload["sourceContext"].clone()) else {
        return Ok(None);
    };
    let Some(bytes) = recorded_bytes(artifacts, snapshot, &source, PROVIDER_CONTEXT_LIMIT)? else {
        return Ok(None);
    };
    let Ok(context) = serde_json::from_slice::<ProviderContext>(&bytes) else {
        return Ok(None);
    };
    if context.validate().is_err() {
        return Ok(None);
    }
    Ok(Some(ProviderObservation {
        role: provider_role(&bound.role),
        eligibility: None,
        delivery: Some(RecordedProviderContext::from_material(&context)),
        revisions: None,
    }))
}

fn recorded_bytes(
    artifacts: Option<&ArtifactService>,
    snapshot: &dyn ReadSnapshot,
    reference: &ArtifactRef,
    limit: u64,
) -> Result<Option<Vec<u8>>, StorageError> {
    match artifacts {
        Some(service) => service.read_recorded_evidence(snapshot, reference, limit),
        None => Ok(None),
    }
}

pub fn decode_skill_read(arguments: &[u8]) -> Option<RecordedSkillRead> {
    let value = crate::framing::parse(arguments).ok()?;
    let input: crate::operations::skills::ReadInput = serde_json::from_value(value).ok()?;
    Some(RecordedSkillRead {
        instruction_id: input.instruction_id,
        revision: input.revision,
    })
}

fn skill_read(
    snapshot: &dyn ReadSnapshot,
    session: &StoredSession,
    call: &crate::protocol::provider::CompleteToolCall,
    artifacts: Option<&ArtifactService>,
) -> Result<Option<RecordedSkillRead>, StorageError> {
    let Some(artifact) = snapshot.artifacts().artifact(&call.arguments.artifact_id)? else {
        return Ok(None);
    };
    let provenance = &artifact.provenance;
    if artifact.origin_project_id != session.project_id
        || provenance["principalKind"] != "Host"
        || provenance["derived"]["kind"] != "ProviderEvidence"
        || provenance["derived"]["sessionId"].as_str() != Some(session.id.as_str())
        || provenance["derived"]["attemptId"].as_str() != Some(call.call.attempt_id.0.as_str())
    {
        return Ok(None);
    }
    if let Ok(observed) = serde_json::from_value(provenance["derived"][SKILL_READ_FIELD].clone()) {
        return Ok(Some(observed));
    }
    Ok(
        recorded_bytes(artifacts, snapshot, &call.arguments, SKILL_READ_LIMIT)?
            .as_deref()
            .and_then(decode_skill_read),
    )
}

pub fn opened_skill(
    reply: &crate::protocol::results::DomainQueryReply,
) -> Option<RecordedSkillRead> {
    use crate::protocol::results::{DomainQueryReply, OperationResult};
    let DomainQueryReply::Result {
        result: OperationResult::SkillsRead { value },
        ..
    } = reply
    else {
        return None;
    };
    Some(RecordedSkillRead {
        instruction_id: value.id.clone(),
        revision: Some(value.revision.clone()),
    })
}

/// Read the response to an unversioned call using durable call identity, which is scoped to
/// the provider attempt. The transcript is the link to the specific result artifact.
fn resolve_opened_revision(
    snapshot: &dyn ReadSnapshot,
    session: &StoredSession,
    call: &crate::protocol::provider::CompleteToolCall,
    observed: &mut RecordedSkillRead,
    artifact_service: Option<&ArtifactService>,
) -> Result<(), StorageError> {
    if observed.revision.is_some() {
        return Ok(());
    }
    let read = snapshot.sessions();
    let Some(response) = read
        .tool_call(
            &session.id,
            &call.call.attempt_id.0,
            &call.call.native_call_id,
        )?
        .and_then(|call| call.response_sequence)
    else {
        return Ok(());
    };
    let Some(entry) = read
        .entries(&session.id, response - 1, 1)?
        .into_iter()
        .find(|entry| entry.sequence == response)
    else {
        return Ok(());
    };
    let Ok(TranscriptBody::ToolResponseRecorded {
        outcome: crate::protocol::provider::ToolOutcome::Completed { artifacts },
        ..
    }) = serde_json::from_value(entry.body)
    else {
        return Ok(());
    };
    for reference in artifacts {
        let Some(artifact) = snapshot.artifacts().artifact(&reference.artifact_id)? else {
            continue;
        };
        let provenance = &artifact.provenance;
        if artifact.origin_project_id != session.project_id
            || provenance["principalKind"] != "Host"
            || provenance["derived"]["kind"] != "ToolResult"
            || provenance["derived"]["sessionId"].as_str() != Some(session.id.as_str())
            || provenance["derived"]["call"] != serde_json::json!(call.call)
        {
            continue;
        }
        let resolved = match serde_json::from_value::<RecordedSkillRead>(
            provenance["derived"][SKILL_READ_FIELD].clone(),
        ) {
            Ok(resolved) => Some(resolved),
            Err(_) => recorded_bytes(artifact_service, snapshot, &reference, SKILL_READ_LIMIT)?
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .as_ref()
                .and_then(opened_skill),
        };
        if let Some(resolved) =
            resolved.filter(|resolved| resolved.instruction_id == observed.instruction_id)
        {
            observed.revision = resolved.revision;
            break;
        }
    }
    Ok(())
}

#[derive(Default)]
struct SkillCounts {
    eligible: u64,
    delivery_observed: u64,
    delivered: u64,
    opening_observed: u64,
    opened: u64,
}

impl SkillDeliveryPeriod {
    fn contains(self, time: i64) -> bool {
        (self.start_ms..self.end_ms).contains(&time)
    }
}

impl EvalService {
    /// Compose the native artifact reader for records that predate compact eval projections.
    pub fn with_recorded_artifacts(mut self, artifacts: Arc<ArtifactService>) -> Self {
        self.recorded_artifacts = Some(artifacts);
        self
    }

    /// Host-only period report for the production grader. All inputs, including coverage, are
    /// read from one committed snapshot. Refreshing runs no tools or inference and writes nothing.
    pub fn skill_delivery_report(
        &self,
        store: &dyn ApplicationStore,
        scope: &SkillDeliveryScope,
        period: SkillDeliveryPeriod,
        options: &ReadOptions,
    ) -> Result<SkillDeliveryReport, StorageError> {
        if period.start_ms < 0 || period.start_ms >= period.end_ms {
            return Err(invalid("skill delivery requires a nonempty period"));
        }
        read_snapshot(store, options, |snapshot| {
            report(snapshot, scope, period, self.recorded_artifacts.as_deref())
        })
    }
}

impl EvalService {
    pub(super) fn skill_delivery_query(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &crate::context::InvocationContext,
        input: &crate::operations::evals::SkillDeliveryReportInput,
    ) -> Result<(crate::protocol::results::OperationResult, i64), crate::services::kernel::Failure>
    {
        use crate::protocol::{
            data::DataScope, records::*, results::OperationResult, support::Limit,
        };
        use crate::services::{
            cursor::{CursorBinding, slice},
            kernel::{counter, label, not_found, project_visible},
        };

        let (scope, scope_key, scope_revision) = match &input.scope {
            DataScope::Workspace if project_visible(ctx, None) => {
                (SkillDeliveryScope::Workspace, "workspace", 1)
            }
            DataScope::Workspace => return Err(StorageError::ScopeDenied.into()),
            DataScope::Project { project_id } => {
                let Some(revision) = snapshot
                    .sessions()
                    .project_scope_revision(project_id)?
                    .filter(|_| project_visible(ctx, Some(project_id)))
                else {
                    return Err(not_found("project", &project_id.0).into());
                };
                (
                    SkillDeliveryScope::Project(project_id.clone()),
                    project_id.0.as_str(),
                    revision,
                )
            }
        };
        let period = SkillDeliveryPeriod {
            start_ms: input.start_ms.get(),
            end_ms: input.end_ms.get(),
        };
        if period.start_ms >= period.end_ms {
            return Err(invalid("skill delivery requires a nonempty period").into());
        }
        let report = report(snapshot, &scope, period, self.recorded_artifacts.as_deref())?;
        let count = |value: u64| counter(value.min(i64::MAX as u64) as i64);
        let coverage = EvalSkillDeliveryCoverage {
            native_sessions: count(report.native_sessions),
            eligibility_evidence_unavailable: count(report.eligibility_evidence_unavailable),
            external_mcp_records_evidence_unavailable: count(
                report.external_mcp_records_evidence_unavailable,
            ),
            delivery_evidence_unavailable: count(report.delivery_evidence_unavailable),
            opening_evidence_unavailable: count(report.opening_evidence_unavailable),
            always_on_evidence_unavailable: count(report.always_on_evidence_unavailable),
        };
        let skills = report
            .skills
            .into_iter()
            .map(|row| EvalSkillDeliveryRow::Skill {
                instruction_id: row.skill.instruction_id,
                revision: row.skill.revision,
                eligible_sessions: count(row.eligible_sessions),
                delivery_observed_sessions: count(row.delivery_observed_sessions),
                delivered_sessions: count(row.delivered_sessions),
                opening_observed_sessions: count(row.opening_observed_sessions),
                opened_sessions: count(row.opened_sessions),
                unreachable: row.unreachable,
                unused: row.unused,
            });
        let roles = report.always_on.into_iter().map(|row| {
            let role_revision = match row.revision {
                AlwaysOnRevision::Exact { revision } => Some(label(&revision, "unknown")),
                AlwaysOnRevision::Mixed => None,
            };
            EvalSkillDeliveryRow::AlwaysOn {
                role: row.role,
                mixed: role_revision.is_none(),
                role_revision,
                session_count: count(row.session_count),
                median_tokens_times_two: count((row.median_tokens * 2.0) as u64),
                min_tokens: count(row.min_tokens),
                max_tokens: count(row.max_tokens),
            }
        });
        let watermark = report.source_watermark.to_string();
        let start = period.start_ms.to_string();
        let end = period.end_ms.to_string();
        let binding = CursorBinding::new(
            ctx,
            "evals.skill_delivery_report",
            &[scope_key, &watermark, &start, &end],
            scope_revision,
        );
        let mut request = input.page.clone();
        request.limit = Limit::new(request.limit.get().min(64)).expect("report page");
        let page = slice(&binding, skills.chain(roles).collect(), &request)?;
        Ok((
            OperationResult::EvalsSkillDeliveryReport {
                value: EvalSkillDeliveryPage {
                    scope: input.scope.clone(),
                    start_ms: input.start_ms.clone(),
                    end_ms: input.end_ms.clone(),
                    source_watermark: counter(report.source_watermark),
                    coverage,
                    items: page.items,
                    next_cursor: page.next_cursor,
                    has_more: page.has_more,
                },
            },
            scope_revision,
        ))
    }
}

fn report(
    snapshot: &dyn ReadSnapshot,
    scope: &SkillDeliveryScope,
    period: SkillDeliveryPeriod,
    artifacts: Option<&ArtifactService>,
) -> Result<SkillDeliveryReport, StorageError> {
    let (native_scope, project, workspace_only) = match scope {
        SkillDeliveryScope::All => (SessionScope::All, None, false),
        SkillDeliveryScope::Workspace => (SessionScope::Workspace, None, true),
        SkillDeliveryScope::Project(project) => {
            (SessionScope::Project(project.clone()), Some(project), false)
        }
    };
    let mut result = SkillDeliveryReport {
        period,
        scope: scope.clone(),
        source_watermark: snapshot.stamp().committed_sequence,
        native_sessions: 0,
        eligibility_evidence_unavailable: 0,
        external_mcp_records_evidence_unavailable: if workspace_only {
            0
        } else {
            snapshot
                .evals()
                .mcp_command_count(project, period.start_ms, period.end_ms)?
        },
        delivery_evidence_unavailable: 0,
        opening_evidence_unavailable: 0,
        always_on_evidence_unavailable: 0,
        skills: Vec::new(),
        always_on: Vec::new(),
    };
    let mut skills = BTreeMap::<SkillRevision, SkillCounts>::new();
    let mut groups = BTreeMap::<(String, AlwaysOnRevision), Vec<u64>>::new();
    let mut after = None;
    let mut legacy_package = BTreeMap::new();
    let read = snapshot.sessions();
    loop {
        let page = read.sessions(&native_scope, None, after.as_ref(), MAX_PAGE)?;
        let more = page.len() == usize::from(MAX_PAGE);
        after = page.last().map(|session| SessionPosition {
            created_at_ms: session.created_at_ms,
            id: session.id.clone(),
        });
        for session in page {
            if session.created_at_ms >= period.end_ms {
                continue;
            }
            let Some(mut evidence) = session_evidence(snapshot, &session, period, artifacts)?
            else {
                continue;
            };
            let project_key = session
                .project_id
                .as_ref()
                .map(|project| project.0.as_str().to_owned());
            let unlinked_packages = match legacy_package.get(&project_key) {
                Some(seen) => *seen,
                None => {
                    let seen = snapshot.evals().unlinked_package_skill_reads(
                        session.project_id.as_ref(),
                        period.start_ms,
                        period.end_ms,
                    )?;
                    legacy_package.insert(project_key, seen);
                    seen
                }
            };
            evidence.unknown_opening_target |= unlinked_packages;
            result.native_sessions += 1;
            result.eligibility_evidence_unavailable += u64::from(!evidence.eligibility_complete);
            result.delivery_evidence_unavailable += u64::from(!evidence.delivery_complete);
            result.opening_evidence_unavailable += u64::from(
                !evidence.opening_complete
                    || evidence.unknown_opening_target
                    || !evidence.unknown_opening.is_empty(),
            );
            for skill in evidence.eligible {
                let counts = skills.entry(skill.clone()).or_default();
                let delivered = evidence.delivered.contains(&skill);
                let opened = evidence.opened.contains(&skill);
                counts.eligible += 1;
                counts.delivered += u64::from(delivered);
                counts.delivery_observed += u64::from(
                    delivered
                        || evidence.delivery_complete
                        || evidence
                            .observed_omissions
                            .as_ref()
                            .is_some_and(|known| known.contains(&skill)),
                );
                counts.opened += u64::from(opened);
                counts.opening_observed += u64::from(
                    opened
                        || (evidence.opening_complete
                            && !evidence.unknown_opening_target
                            && !evidence.unknown_opening.contains(&skill.instruction_id)),
                );
            }
            if evidence.context_complete && !evidence.peak_tokens_by_role.is_empty() {
                let revision = if evidence.context_revisions.len() == 1
                    && evidence.role_revisions.len() == 1
                    && evidence.peak_tokens_by_role.len() == 1
                {
                    AlwaysOnRevision::Exact {
                        revision: evidence
                            .role_revisions
                            .into_iter()
                            .next()
                            .expect("one revision"),
                    }
                } else {
                    AlwaysOnRevision::Mixed
                };
                for (role, tokens) in evidence.peak_tokens_by_role {
                    groups
                        .entry((role, revision.clone()))
                        .or_default()
                        .push(tokens);
                }
            } else {
                result.always_on_evidence_unavailable += 1;
            }
        }
        if !more {
            break;
        }
    }
    result.skills = skills
        .into_iter()
        .map(|(skill, counts)| SkillDelivery {
            skill,
            eligible_sessions: counts.eligible,
            delivery_observed_sessions: counts.delivery_observed,
            delivered_sessions: counts.delivered,
            opening_observed_sessions: counts.opening_observed,
            opened_sessions: counts.opened,
            unreachable: counts.eligible == counts.delivery_observed && counts.delivered == 0,
            unused: counts.eligible == counts.opening_observed && counts.opened == 0,
        })
        .collect();
    result.always_on = groups
        .into_iter()
        .map(|((role, revision), mut tokens)| {
            tokens.sort_unstable();
            let size = tokens.len();
            AlwaysOnContext {
                role: Id::new(role).expect("recorded role ID"),
                revision,
                session_count: size as u64,
                median_tokens: (tokens[(size - 1) / 2] as f64 + tokens[size / 2] as f64) / 2.0,
                min_tokens: tokens[0],
                max_tokens: tokens[size - 1],
            }
        })
        .collect();
    Ok(result)
}

fn session_evidence(
    snapshot: &dyn ReadSnapshot,
    session: &StoredSession,
    period: SkillDeliveryPeriod,
    artifacts: Option<&ArtifactService>,
) -> Result<Option<SessionEvidence>, StorageError> {
    let read = snapshot.sessions();
    let mut evidence = SessionEvidence {
        eligibility_complete: true,
        delivery_complete: true,
        context_complete: true,
        opening_complete: true,
        ..Default::default()
    };
    let mut active = period.contains(session.created_at_ms)
        || read.has_entry_in_period(&session.id, period.start_ms, period.end_ms)?;
    let mut attempts = HashSet::new();
    let mut saw_turn = false;
    let mut after = 0;
    loop {
        let page = snapshot.evals().session_eval_events(
            &session.id,
            period.start_ms,
            period.end_ms,
            after,
            MAX_PAGE,
        )?;
        let more = page.len() == usize::from(MAX_PAGE);
        for event in page {
            if event.sequence <= after {
                return Err(invalid("session evaluation history cursor did not advance"));
            }
            after = event.sequence;
            if event.project_id != session.project_id {
                continue;
            }
            active = true;
            if event.kind == NATIVE_CONTEXT_KIND {
                saw_turn = true;
                let attempt = event.payload["attemptId"]
                    .as_str()
                    .and_then(|id| Id::new(id).ok());
                let result = event.payload["providerResultId"]
                    .as_str()
                    .and_then(|id| Id::new(id).ok());
                if let (Some(attempt), Some(result)) = (attempt, result)
                    && let Some(provider) = snapshot.history().event(&EventId(result))?
                    && provider.operation_id == event.operation_id
                    && provider.actor == event.actor
                    && provider.aggregate_id == attempt.as_str()
                    && let Some(observation) = decode_provider_observation(&provider, session)
                    && attempts.insert(attempt)
                {
                    evidence.add_native_observation(observation)?;
                } else {
                    evidence.eligibility_complete = false;
                    evidence.incomplete_delivery(BTreeSet::new());
                    evidence.context_complete = false;
                }
            } else if event.kind == PACKAGE_SKILL_READ_KIND {
                let mut observed = serde_json::from_value::<RecordedSkillRead>(
                    event.payload[SKILL_READ_FIELD].clone(),
                )
                .ok();
                if let Some(target) = observed.as_mut().filter(|target| target.revision.is_none())
                    && let Some(operation) = event.operation_id
                    && let Some(row) = snapshot.operations().operation(&operation)?
                    && let Some(attempt) = row.latest_attempt()
                {
                    target.revision = attempt
                        .observations
                        .iter()
                        .rev()
                        .find_map(|value| {
                            serde_json::from_value::<RecordedSkillRead>(
                                value[SKILL_READ_FIELD].clone(),
                            )
                            .ok()
                        })
                        .filter(|result| result.instruction_id == target.instruction_id)
                        .and_then(|result| result.revision);
                }
                record_opened(&mut evidence, observed);
            }
        }
        if !more {
            break;
        }
    }
    after = 0;
    let mut recorded_boundaries = HashSet::new();
    loop {
        let page =
            read.eval_entries(&session.id, period.start_ms, period.end_ms, after, MAX_PAGE)?;
        let Some(last) = page.last() else { break };
        if last.sequence <= after {
            return Err(invalid("transcript cursor did not advance"));
        }
        after = last.sequence;
        let more = page.len() == usize::from(MAX_PAGE);
        for entry in page {
            active = true;
            let attempt = match entry.kind.as_str() {
                "AssistantAttempt" => entry.body["attemptId"].as_str(),
                "ToolCallRecorded" => entry.body["toolCall"]["call"]["attemptId"].as_str(),
                _ => None,
            }
            .and_then(|id| Id::new(id).ok());
            if matches!(entry.kind.as_str(), "AssistantAttempt" | "ToolCallRecorded")
                && !attempt.as_ref().is_some_and(|id| attempts.contains(id))
            {
                saw_turn = true;
                if let Some(attempt) = attempt
                    && let Some(observation) =
                        provider_context(snapshot, session, &entry, &attempt, artifacts)?
                {
                    attempts.insert(attempt);
                    evidence.add_native_observation(observation)?;
                } else {
                    // A source boundary is never larger than the host append bound plus
                    // one lookahead. This leaves oversized history explicitly unavailable.
                    let rows = read.eval_context_boundary(
                        &session.id,
                        entry.context_epoch,
                        entry.sequence,
                        129,
                    )?;
                    let effective = rows.first().map(|row| row.sequence);
                    if recorded_boundaries.insert((entry.context_epoch, effective)) {
                        let skill_sources: Vec<_> = rows.iter().filter_map(source_row).collect();
                        let omissions = skill_sources
                            .iter()
                            .filter(|source| {
                                matches!(source.disposition, SkillDisposition::Omitted)
                            })
                            .map(|source| source.skill.clone())
                            .collect();
                        evidence.add_sources(None, skill_sources);
                        use crate::protocol::records::EvalRevisionContext;
                        if let EvalRevisionContext::Exact { sources, .. } =
                            attribution::evaluate(&rows, entry.context_epoch)?
                        {
                            let role = sources.0.iter().find(|source| {
                                source.kind.0 == "eval.role"
                                    && source.source_id.as_str() != "none-eval-role"
                            });
                            if let Some(role) = role {
                                let tokens = rows
                                    .iter()
                                    .filter(|row| {
                                        matches!(
                                            row.kind.as_str(),
                                            "eval.role"
                                                | "eval.override"
                                                | "eval.convention"
                                                | "eval.rule"
                                        )
                                    })
                                    .map(|row| row.token_estimate as u64)
                                    .fold(0, u64::saturating_add);
                                let identity = attribution::identity(&rows)?;
                                evidence.add_context(
                                    role.source_id.clone(),
                                    role.revision.get().to_string(),
                                    identity,
                                    tokens,
                                );
                            } else {
                                evidence.context_complete = false;
                            }
                        } else {
                            evidence.incomplete_delivery(omissions);
                            evidence.context_complete = false;
                            evidence.opening_complete &= !rows.is_empty();
                        }
                    }
                }
            }
            if entry.kind == "ToolCallRecorded" {
                let Ok(TranscriptBody::ToolCallRecorded { tool_call }) =
                    serde_json::from_value(entry.body)
                else {
                    evidence.unknown_opening_target = true;
                    continue;
                };
                if !is_skill_read(tool_call.capability_id.as_str()) {
                    continue;
                }
                let mut observed = skill_read(snapshot, session, &tool_call, artifacts)?;
                if let Some(value) = &mut observed {
                    resolve_opened_revision(snapshot, session, &tool_call, value, artifacts)?;
                }
                record_opened(&mut evidence, observed);
            }
        }
        if !more {
            break;
        }
    }
    evidence.eligibility_complete &= saw_turn;
    evidence.delivery_complete &= saw_turn;
    evidence.context_complete &= saw_turn;
    // Without a witnessed native turn, silence in the transcript is not a proven absence.
    evidence.opening_complete &= saw_turn;
    Ok(active.then_some(evidence))
}

fn record_opened(evidence: &mut SessionEvidence, observed: Option<RecordedSkillRead>) {
    match observed {
        Some(RecordedSkillRead {
            instruction_id,
            revision: Some(revision),
        }) => {
            evidence.opened.insert(SkillRevision {
                instruction_id,
                revision,
            });
        }
        Some(RecordedSkillRead {
            instruction_id,
            revision: None,
        }) => {
            evidence.unknown_opening.insert(instruction_id);
        }
        None => evidence.unknown_opening_target = true,
    }
}
