//! Read-only measurement of skill delivery and always-on context from durable sessions.
use super::{EvalService, attribution, invalid};
use crate::ports::storage::{
    ApplicationStore, EventFilter, MAX_PAGE, ReadOptions, ReadSnapshot, SessionPosition,
    SessionRead, SessionScope, StorageError, StoredContextSource, StoredEntry, StoredSession,
    read_snapshot,
};
use crate::protocol::provider::{ArtifactRef, TranscriptBody};
use crate::protocol::{Id, ProjectId, Revision};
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
    pub role_revision: String,
    pub context_revision: String,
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
        use sha2::{Digest as _, Sha256};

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
        let digest = |blocks: &[crate::providers::context::TextBlock], role_only| {
            let mut hash = Sha256::new();
            for block in blocks {
                if role_only && block.text == crate::providers::instructions::TOOL_WINDOW_NOTICE {
                    continue;
                }
                hash.update((block.text.len() as u64).to_be_bytes());
                hash.update(block.text.as_bytes());
            }
            hash.finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>()
        };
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
            role_revision: digest(&context.instructions[..prefix_count], true),
            context_revision: digest(&context.instructions, false),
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
    delivered: BTreeSet<SkillRevision>,
    opened: BTreeSet<SkillRevision>,
    unknown_opening: HashSet<Id>,
    unknown_opening_target: bool,
    delivery_complete: bool,
    observed_omissions: Option<BTreeSet<SkillRevision>>,
    context_complete: bool,
    opening_complete: bool,
    role: Option<Id>,
    role_revisions: BTreeSet<String>,
    context_revisions: BTreeSet<String>,
    peak_tokens: u64,
}

impl SessionEvidence {
    fn add_sources(&mut self, sources: impl IntoIterator<Item = RecordedSkillSource>) {
        for source in sources {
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

    fn add_context(
        &mut self,
        role: Id,
        role_revision: String,
        context_revision: String,
        tokens: u64,
    ) {
        self.role = match self.role.take() {
            Some(previous) if previous != role => {
                self.context_complete = false;
                Some(previous)
            }
            _ => Some(role),
        };
        self.role_revisions.insert(role_revision);
        self.context_revisions.insert(context_revision);
        self.peak_tokens = self.peak_tokens.max(tokens);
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

fn recorded_source_rows(
    read: &dyn SessionRead,
    session: &Id,
    epoch: i64,
) -> Result<Vec<StoredContextSource>, StorageError> {
    let mut after = 0;
    let mut rows = Vec::new();
    loop {
        let page = read.context_sources(session, epoch, after, MAX_PAGE)?;
        let Some(last) = page.last() else {
            return Ok(rows);
        };
        if last.ordinal <= after {
            return Err(invalid("context source cursor did not advance"));
        }
        after = last.ordinal;
        let more = page.len() == usize::from(MAX_PAGE);
        rows.extend(
            page.into_iter().filter(|row| {
                row.kind.starts_with("eval.") || row.kind == attribution::MANIFEST_KIND
            }),
        );
        if !more {
            return Ok(rows);
        }
    }
}

fn provider_context(
    snapshot: &dyn ReadSnapshot,
    session: &StoredSession,
    entry: &StoredEntry,
    attempt: &Id,
    artifacts: Option<&ArtifactService>,
) -> Result<Option<(Option<Id>, RecordedProviderContext)>, StorageError> {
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
            && event.root_id == session.root_id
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
    if event.payload["sessionId"].as_str() == Some(session.id.as_str())
        && let Ok(context) = serde_json::from_value(event.payload[CONTEXT_FIELD].clone())
    {
        let role = event.payload["evalRole"]
            .as_str()
            .and_then(|role| Id::new(role).ok());
        return Ok(Some((role, context)));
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
    Ok(Some((
        provider_role(&bound.role),
        RecordedProviderContext::from_material(&context),
    )))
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
    let read = snapshot.sessions();
    loop {
        let page = read.sessions(&native_scope, None, after.as_ref(), MAX_PAGE)?;
        let more = page.len() == usize::from(MAX_PAGE);
        after = page.last().map(|session| SessionPosition {
            created_at_ms: session.created_at_ms,
            id: session.id.clone(),
        });
        for session in page {
            if session.created_at_ms >= period.end_ms
                || (session.created_at_ms < period.start_ms
                    && read
                        .last_entry_at_ms(&session.id)?
                        .is_none_or(|time| time < period.start_ms))
            {
                continue;
            }
            let Some(evidence) = session_evidence(snapshot, &session, period, artifacts)? else {
                continue;
            };
            result.native_sessions += 1;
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
            if let Some(role) = evidence.role.filter(|_| evidence.context_complete) {
                let revision = if evidence.context_revisions.len() == 1
                    && evidence.role_revisions.len() == 1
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
                groups
                    .entry((role.as_str().to_owned(), revision))
                    .or_default()
                    .push(evidence.peak_tokens);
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
        delivery_complete: true,
        context_complete: true,
        opening_complete: true,
        ..Default::default()
    };
    let mut active = period.contains(session.created_at_ms);
    let mut after = 0;
    let mut saw_turn = false;
    let mut attempts = HashSet::new();
    let mut source_epoch = None;
    let mut source_rows = Vec::new();
    let mut recorded_boundaries = HashSet::new();
    loop {
        let page = read.entries(&session.id, after, MAX_PAGE)?;
        let Some(last) = page.last() else { break };
        if last.sequence <= after {
            return Err(invalid("transcript cursor did not advance"));
        }
        after = last.sequence;
        let more = page.len() == usize::from(MAX_PAGE);
        for entry in page {
            if !period.contains(entry.created_at_ms) {
                continue;
            }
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
                    && let Some((role, context)) =
                        provider_context(snapshot, session, &entry, &attempt, artifacts)?
                {
                    attempts.insert(attempt);
                    evidence.add_sources(context.sources);
                    if let Some(role) = role {
                        evidence.add_context(
                            role,
                            context.role_revision,
                            context.context_revision,
                            context.token_estimate,
                        );
                    } else {
                        evidence.context_complete = false;
                    }
                } else {
                    if source_epoch != Some(entry.context_epoch) {
                        source_rows = recorded_source_rows(read, &session.id, entry.context_epoch)?;
                        source_epoch = Some(entry.context_epoch);
                    }
                    let effective = source_rows
                        .iter()
                        .filter(|row| row.sequence <= entry.sequence)
                        .map(|row| row.sequence)
                        .max();
                    if recorded_boundaries.insert((entry.context_epoch, effective)) {
                        let rows: Vec<_> = source_rows
                            .iter()
                            .filter(|row| Some(row.sequence) == effective)
                            .cloned()
                            .collect();
                        let skill_sources: Vec<_> = rows.iter().filter_map(source_row).collect();
                        let omissions = skill_sources
                            .iter()
                            .filter(|source| {
                                matches!(source.disposition, SkillDisposition::Omitted)
                            })
                            .map(|source| source.skill.clone())
                            .collect();
                        evidence.add_sources(skill_sources);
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
                if let Some(mut observed) = skill_read(snapshot, session, &tool_call, artifacts)? {
                    resolve_opened_revision(
                        snapshot,
                        session,
                        &tool_call,
                        &mut observed,
                        artifacts,
                    )?;
                    if let Some(revision) = observed.revision {
                        evidence.opened.insert(SkillRevision {
                            instruction_id: observed.instruction_id,
                            revision,
                        });
                    } else {
                        evidence.unknown_opening.insert(observed.instruction_id);
                    }
                } else {
                    evidence.unknown_opening_target = true;
                }
            }
        }
        if !more {
            break;
        }
    }
    evidence.delivery_complete &= saw_turn;
    evidence.context_complete &= saw_turn;
    // Without a witnessed native turn, silence in the transcript is not a proven absence.
    evidence.opening_complete &= saw_turn;
    Ok(active.then_some(evidence))
}
