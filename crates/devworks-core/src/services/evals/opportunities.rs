//! Project-scoped hypotheses from terminal production work. Only the repeated operation
//! gets nominated. A model's entire physical attempt cost is associated burden, never savings.
mod protection;
use super::{attribution, automatic, invalid, stored_report};
use crate::ports::usage::CostClassification;
use crate::{
    context::InvocationContext,
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{Id, ProjectId, provider::*, records::*, results::DomainQueryReply},
    registry::{self, Mode},
    services::{
        artifacts::{self, ArtifactService, Viewer},
        usage::{AttemptEconomics, attempt_economics},
    },
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};

const PAGE: u16 = 64;
const LARGE_RESPONSE: i64 = 64 * 1024;
const EXPENSIVE_ATTEMPT_MICRO_USD: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Pattern {
    UnchangedRead,
    UnchangedGraphQuery,
    RepeatedDecisionOrCheck,
    RepeatedFailure,
    Polling,
    ContextReconstruction,
    OversizedResult,
    DeterministicPaidDecision,
    AdoptionRegression,
}
impl Pattern {
    pub fn label(self) -> &'static str {
        match self {
            Self::AdoptionRegression => "Regression after an approved change",
            Self::UnchangedRead => "Unchanged reads",
            Self::UnchangedGraphQuery => "Unchanged graph queries",
            Self::RepeatedDecisionOrCheck => "Repeated decisions or checks",
            Self::RepeatedFailure => "Repeated failed approaches",
            Self::Polling => "Polling unchanged state",
            Self::ContextReconstruction => "Reconstructing context",
            Self::OversizedResult => "Large tool results",
            Self::DeterministicPaidDecision => "Paid model decisions repeating a fixed query",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Occurrence {
    pub task: Id,
    pub session: Id,
    pub attempt: Id,
    pub call_entry: Id,
    pub sequence: i64,
    pub response_sequence: i64,
    pub previous_call: Option<Id>,
    pub session_revision: i64,
    pub revision: EvalRevisionContext,
    pub arguments_digest: String,
    pub schema_digest: String,
    pub result_digest: String,
    pub result_bytes: i64,
    pub outcome: String,
    pub grades: Vec<(Id, String)>,
    pub model: Option<Id>,
    pub priced_micro_usd: Option<i64>,
    pub cost_basis: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Opportunity {
    pub id: Id,
    pub project: ProjectId,
    pub pattern: Pattern,
    pub capability: String,
    pub distinct_tasks: usize,
    pub eligible_tasks: usize,
    pub observed_window_ms: Option<u64>,
    pub physical_attempts: usize,
    pub priced_attempts: usize,
    pub costs_by_basis: BTreeMap<String, i64>,
    pub observed_result_bytes: i64,
    pub evidence: Vec<Occurrence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub production_feedback: Option<super::production_scope::Feedback>,
}

fn digest(value: &Value) -> Result<String, StorageError> {
    canonical_digest(value).map_err(|_| invalid("opportunity evidence digest"))
}

fn is_command(capability: &str) -> bool {
    capability
        .strip_prefix("devworks-command/")
        .and_then(registry::find)
        .is_some_and(|d| d.modes.iter().any(|m| m.mode == Mode::Command))
}

fn read_only(capability: &str) -> bool {
    let Some((namespace, op)) = capability.split_once('/') else {
        return false;
    };
    let Some(d) = registry::find(op) else {
        return false;
    };
    match namespace {
        "devworks-query" => d.modes.iter().any(|m| m.mode == Mode::Query),
        "devworks" => d.modes.iter().all(|m| m.mode == Mode::Query),
        _ => false,
    }
}

fn read_pattern(capability: &str) -> Option<Pattern> {
    if capability.starts_with("devworks-analysis/") {
        return Some(Pattern::UnchangedGraphQuery);
    }
    let op = capability
        .strip_prefix("devworks-query/")
        .or_else(|| capability.strip_prefix("devworks/"))?;
    if !read_only(capability) {
        return None;
    }
    Some(match op {
        "sessions.briefing" | "sessions.context_sources" | "history.work_lineage" => {
            Pattern::ContextReconstruction
        }
        "approvals.inspect" | "approvals.review_queue" | "reviews.inspect" | "reviews.findings" => {
            Pattern::RepeatedDecisionOrCheck
        }
        // Verification of these gates can be mandatory even with identical output.
        "github.checks" | "reviews.readiness" => return None,
        "code.source" | "code.snippet" => Pattern::UnchangedRead,
        op if op.ends_with("_status") || op.ends_with(".status") => Pattern::Polling,
        op if op.starts_with("code.")
            || op.starts_with("analysis.")
            || matches!(op, "knowledge.subgraph" | "knowledge.entity_graph") =>
        {
            Pattern::UnchangedGraphQuery
        }
        op if op.ends_with(".read") || op.ends_with(".get") || op.ends_with(".search") => {
            Pattern::UnchangedRead
        }
        _ => Pattern::UnchangedRead,
    })
}

#[derive(Default)]
struct Grading {
    required: HashSet<String>,
    results: Vec<(Id, String)>,
}
impl Grading {
    fn load(read: &dyn EvalRead, session: &StoredSession) -> Result<Self, StorageError> {
        let mut output = Self::default();
        let mut after = None;
        loop {
            let rows = read.eval_runs(&session.id, after.as_ref(), PAGE)?;
            let more = rows.len() == usize::from(PAGE);
            after = rows.last().map(|r| r.id.clone());
            for row in rows {
                if row.project_id != session.project_id || row.session_id != session.id {
                    return Err(StorageError::ScopeDenied);
                }
                let report = stored_report(row.report)?;
                output.add_checks(&report.suite.checks.0);
                if report.session_sequence.get() == session.last_durable_sequence() {
                    output
                        .results
                        .push((report.id, super::outcome_name(&report.outcome)));
                }
            }
            if !more {
                return Ok(output);
            }
        }
    }
    fn add_checks(&mut self, checks: &[EvalDeterministicCheck]) {
        for check in checks {
            // ToolSucceeded is a proxy measurement. Removing its observed tool call would
            // change the measured behavior, regardless of whether its outcome passed.
            if let EvalPredicate::ToolSucceeded { operation } = &check.predicate {
                self.required.insert(operation.0.clone());
            }
        }
    }

    fn protects(&self, capability: &str) -> bool {
        self.required.contains("*")
            || self.required.contains(capability)
            || capability
                .split_once('/')
                .is_some_and(|(_, op)| self.required.contains(op))
    }
}

struct Scan<'a> {
    read: &'a dyn ReadSnapshot,
    files: &'a ArtifactService,
    viewer: Viewer<'a>,
    project: &'a ProjectId,
}

impl Scan<'_> {
    fn artifact(
        &self,
        session: &Id,
        reference: &ArtifactRef,
        kind: &str,
    ) -> Result<Option<Value>, StorageError> {
        let Some(row) = self.read.artifacts().artifact(&reference.artifact_id)? else {
            return Ok(None);
        };
        let derived = &row.provenance["derived"];
        if row.state != ArtifactState::Live
            || row.origin_project_id.as_ref() != Some(self.project)
            || !artifacts::visible_in(
                self.read.artifacts(),
                &self.viewer,
                &row,
                Some(self.project),
            )?
            || row.provenance["principalKind"] != "Host"
            || derived["kind"] != kind
            || derived["sessionId"] != json!(session)
        {
            return Ok(None);
        }
        let version = self.read.artifacts().version(&reference.version_id)?;
        Ok(version
            .filter(|v| {
                v.live()
                    && v.artifact_id == row.id
                    && v.byte_count == reference.byte_length.get()
                    && v.blob_digest == reference.sha256.as_str()
                    && v.media_type == reference.media_type
            })
            .map(|_| derived.clone()))
    }

    fn result(
        &self,
        session: &Id,
        call: &CompleteToolCall,
        outcome: &ToolOutcome,
    ) -> Result<Option<(String, i64, bool)>, StorageError> {
        let arguments = self.artifact(session, &call.arguments, "ProviderEvidence")?;
        if arguments
            .as_ref()
            .is_none_or(|p| p["attemptId"] != json!(call.call.attempt_id))
        {
            return Ok(None);
        }
        match outcome {
            ToolOutcome::Failed { code } => {
                Ok(Some((format!("failed-{}", code.as_str()), 0, true)))
            }
            ToolOutcome::Completed { artifacts } if artifacts.len() == 1 => {
                let reference = &artifacts[0];
                let provenance = self.artifact(session, reference, "ToolResult")?;
                if provenance
                    .as_ref()
                    .is_none_or(|p| p["call"] != json!(call.call))
                {
                    return Ok(None);
                }
                Ok(Some((
                    reference.sha256.as_str().into(),
                    reference.byte_length.get(),
                    false,
                )))
            }
            _ => Ok(None),
        }
    }
}

#[derive(Clone)]
struct Observation {
    capability: String,
    arguments: String,
    schema: String,
    result: String,
    artifact: Option<ArtifactRef>,
    bytes: i64,
    failed: bool,
    entry: Id,
    attempt: Id,
    sequence: i64,
    response: i64,
}

// Limit repeat comparisons to resolved, non-overlapping calls in one uninterrupted context.
// A changed result replaces the earlier observation even if a later call returns to that value.
fn classify(
    previous: Option<&Observation>,
    current: &Observation,
    priced: Option<(i64, CostClassification)>,
) -> Vec<(Pattern, Option<Id>)> {
    let Some(pattern) = read_pattern(&current.capability).or_else(|| {
        (current.failed && is_command(&current.capability)).then_some(Pattern::RepeatedFailure)
    }) else {
        return vec![];
    };
    let mut found = Vec::new();
    if current.bytes >= LARGE_RESPONSE {
        found.push((Pattern::OversizedResult, None));
    }
    let Some(old) = previous.filter(|old| {
        old.capability == current.capability
            && old.arguments == current.arguments
            && old.schema == current.schema
            && old.result == current.result
            && old.response < current.sequence
    }) else {
        return found;
    };
    found.push((
        if current.failed {
            Pattern::RepeatedFailure
        } else {
            pattern
        },
        Some(old.entry.clone()),
    ));
    if !current.failed
        && current.attempt != old.attempt
        && priced.is_some_and(|(p, basis)| {
            basis == CostClassification::ReportedCharge && p >= EXPENSIVE_ATTEMPT_MICRO_USD
        })
    {
        found.push((Pattern::DeterministicPaidDecision, Some(old.entry.clone())));
    }
    found
}

type Groups = BTreeMap<(Pattern, String), Vec<Occurrence>>;
impl Scan<'_> {
    fn observation(
        &self,
        session: &StoredSession,
        entry: &StoredEntry,
        tool_call: &CompleteToolCall,
    ) -> Result<Option<Observation>, StorageError> {
        let key = &tool_call.call;
        let capability = tool_call.capability_id.as_str();
        let response = self
            .read
            .sessions()
            .tool_call(&session.id, &key.attempt_id.0, &key.native_call_id)?
            .filter(|row| {
                row.call_sequence == entry.sequence
                    && row.ordinal == key.ordinal.get()
                    && row.capability_id == capability
            })
            .and_then(|row| row.response_sequence);
        let Some(sequence) = response.filter(|s| *s > entry.sequence) else {
            return Ok(None);
        };
        let response = self
            .read
            .sessions()
            .entries(&session.id, sequence - 1, 1)?
            .into_iter()
            .find(|r| r.sequence == sequence && r.context_epoch == entry.context_epoch);
        let Some(TranscriptBody::ToolResponseRecorded { call, outcome }) =
            response.and_then(|r| serde_json::from_value(r.body).ok())
        else {
            return Ok(None);
        };
        if json!(call) != json!(key)
            || (is_command(capability) && !matches!(outcome, ToolOutcome::Failed { .. }))
        {
            return Ok(None);
        }
        let Some((result, bytes, failed)) = self.result(&session.id, tool_call, &outcome)? else {
            return Ok(None);
        };
        Ok(Some(Observation {
            capability: capability.into(),
            arguments: tool_call.arguments.sha256.as_str().into(),
            schema: digest(&json!(tool_call.input_schema))?,
            result,
            artifact: match outcome {
                ToolOutcome::Completed { artifacts } => artifacts.into_iter().next(),
                _ => None,
            },
            bytes,
            failed,
            entry: entry.entry_id.clone(),
            attempt: key.attempt_id.0.clone(),
            sequence: entry.sequence,
            response: sequence,
        }))
    }

    fn semantic_result(&self, row: &Observation) -> Result<Option<String>, StorageError> {
        let Some(reference) = row
            .artifact
            .as_ref()
            .filter(|r| r.media_type == "application/json")
        else {
            return Ok(None);
        };
        let Some(bytes) =
            self.files
                .read_recorded_evidence(self.read, reference, 8 * 1024 * 1024)?
        else {
            return Ok(None);
        };
        let Some((_, operation)) = row.capability.split_once('/') else {
            return Ok(None);
        };
        let (stamp, result) = if operation == "sessions.transcript" {
            let Ok(page) = serde_json::from_slice::<TranscriptPage>(&bytes) else {
                return Ok(None);
            };
            if page.validate().is_err() {
                return Ok(None);
            }
            (
                page.stamp,
                json!([
                    page.session_id,
                    page.entries,
                    page.has_more,
                    page.has_more.then_some(page.next_cursor)
                ]),
            )
        } else {
            let Ok(DomainQueryReply::Result { stamp, result, .. }) = serde_json::from_slice(&bytes)
            else {
                return Ok(None);
            };
            if result.operation() != operation {
                return Ok(None);
            }
            (stamp, json!(result))
        };
        digest(&json!([
            stamp.store_id,
            stamp.restore_epoch,
            stamp.policy_revision,
            stamp.scope_revision,
            result
        ]))
        .map(Some)
    }

    fn session(
        &self,
        session: &StoredSession,
        terminal: &automatic::TerminalWork,
        groups: &mut Groups,
        suites: &[protection::ProtectedSuite],
    ) -> Result<(), StorageError> {
        let grading = Grading::load(self.read.evals(), session)?;

        let mut previous = HashMap::<(String, String, String), Observation>::new();
        let mut after = 0;
        let mut usage = HashMap::<Id, Option<AttemptEconomics>>::new();
        loop {
            let page = self.read.sessions().entries(&session.id, after, PAGE)?;
            let more = page.len() == usize::from(PAGE);
            for entry in page {
                after = entry.sequence;
                if matches!(
                    entry.kind.as_str(),
                    "UserMessage" | "OperationUpdate" | "HostNotice" | "ContextEpochChanged"
                ) {
                    previous.clear();
                }
                if entry.kind != "ToolCallRecorded" {
                    continue;
                }
                let TranscriptBody::ToolCallRecorded { tool_call } =
                    serde_json::from_value(entry.body.clone())
                        .map_err(|_| invalid("invalid tool call in history"))?
                else {
                    return Err(invalid("incorrect tool entry kind"));
                };
                let capability = tool_call.capability_id.as_str();
                if grading.protects(capability)
                    || matches!(
                        capability.split_once('/').map(|(_, op)| op),
                        Some("github.checks" | "reviews.readiness")
                    )
                {
                    if read_only(capability) {
                        continue;
                    }
                    previous.clear();
                    continue;
                }
                if read_pattern(capability).is_none() && !is_command(capability) {
                    previous.clear();
                    continue;
                }
                let key = &tool_call.call;
                let Some(mut current) = self.observation(session, &entry, &tool_call)? else {
                    if read_only(capability) || capability.starts_with("devworks-analysis/") {
                        previous.remove(&(
                            capability.into(),
                            tool_call.arguments.sha256.as_str().into(),
                            digest(&json!(tool_call.input_schema))?,
                        ));
                    } else {
                        previous.clear();
                    }
                    continue;
                };
                if is_command(capability) {
                    previous.retain(|(name, _, _), old| name == capability && old.failed);
                }
                let identity = (
                    current.capability.clone(),
                    current.arguments.clone(),
                    current.schema.clone(),
                );
                let mut old = previous.insert(identity.clone(), current.clone());
                if old.is_none() && current.bytes < LARGE_RESPONSE {
                    continue;
                }
                let revision =
                    attribution::revision_context(self.read.sessions(), session, &entry)?;
                let mut protected = false;
                for suite in suites {
                    if suite.protects(self.read, self.project, capability, &revision)? {
                        protected = true;
                        break;
                    }
                }
                if protected {
                    previous.remove(&identity);
                    continue;
                }
                if let Some(prior) = old.as_ref() {
                    let source = self
                        .read
                        .sessions()
                        .entries(&session.id, prior.sequence - 1, 1)?
                        .into_iter()
                        .find(|row| row.entry_id == prior.entry)
                        .map(|row| {
                            attribution::revision_context(self.read.sessions(), session, &row)
                        })
                        .transpose()?;
                    if !matches!(
                        (&source, &revision),
                        (
                            Some(EvalRevisionContext::Exact { .. }),
                            EvalRevisionContext::Exact { .. }
                        )
                    ) || source.as_ref().is_none_or(|s| json!(s) != json!(revision))
                    {
                        old = None;
                    }
                }
                if old.is_none() && current.bytes < LARGE_RESPONSE {
                    continue;
                }
                // Only a viable second native query requires opening envelopes. Aliases
                // already store result bytes directly. Identical blobs need no disk read.
                if let Some(prior) = old.as_mut().filter(|p| {
                    p.response < current.sequence
                        && p.result != current.result
                        && !p.failed
                        && !current.failed
                }) && read_only(capability)
                {
                    if let Some(semantic) = self.semantic_result(prior)? {
                        prior.result = semantic;
                    }
                    if let Some(semantic) = self.semantic_result(&current)? {
                        current.result = semantic;
                    }
                }
                let attempt = match usage.entry(key.attempt_id.0.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let a = self.read.usage().inference_attempt(&key.attempt_id.0)?;
                        if a.as_ref().is_some_and(|a| {
                            a.project_id.as_ref() != Some(self.project)
                                || a.session_id.as_ref() != Some(&session.id)
                                || a.execution_root_id
                                    .as_ref()
                                    .is_some_and(|root| Some(root) != session.root_id.as_ref())
                        }) {
                            return Err(StorageError::ScopeDenied);
                        }
                        e.insert(a.map(|a| attempt_economics(self.read, a)).transpose()?)
                    }
                }
                .as_ref();
                let price = attempt
                    .filter(|a| a.monetary_complete && !a.unknown_tail)
                    .and_then(|a| a.priced_micro_usd);
                let classified = price.zip(attempt.and_then(|a| a.cost_classification));
                let patterns = classify(old.as_ref(), &current, classified);
                if patterns.is_empty() {
                    continue;
                }
                for (pattern, previous_call) in patterns {
                    let evidence = Occurrence {
                        task: session
                            .root_id
                            .as_ref()
                            .map_or(&session.id, |r| &r.0)
                            .clone(),
                        session: session.id.clone(),
                        attempt: current.attempt.clone(),
                        call_entry: entry.entry_id.clone(),
                        sequence: entry.sequence,
                        response_sequence: current.response,
                        previous_call,
                        session_revision: session.revision,
                        revision: revision.clone(),
                        arguments_digest: current.arguments.clone(),
                        schema_digest: current.schema.clone(),
                        result_digest: current.result.clone(),
                        result_bytes: current.bytes,
                        outcome: terminal.outcome.into(),
                        grades: grading.results.clone(),
                        model: attempt.map(|a| a.model_id.clone()),
                        priced_micro_usd: price,
                        cost_basis: attempt
                            .and_then(|a| a.cost_classification)
                            .map(|c| c.as_str().into()),
                    };
                    groups
                        .entry((pattern, capability.into()))
                        .or_default()
                        .push(evidence);
                }
            }
            if !more {
                return Ok(());
            }
        }
    }
}

pub fn discover(
    read: &dyn ReadSnapshot,
    files: &ArtifactService,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<Vec<Opportunity>, StorageError> {
    if ctx.principal_kind() != crate::context::PrincipalKind::Human
        || ctx.root_id().is_some()
        || ctx.project_id().is_some_and(|p| p != project)
    {
        return Err(StorageError::ScopeDenied);
    }
    let scan = Scan {
        read,
        files,
        viewer: Viewer::resolve(read.authority(), ctx)?,
        project,
    };
    let mut groups = Groups::new();
    let mut suite_cache = HashMap::new();
    let mut tasks = HashMap::<Id, Option<i64>>::new();
    let mut after = None;
    loop {
        let page = read.sessions().sessions(
            &SessionScope::Project(project.clone()),
            None,
            after.as_ref(),
            PAGE,
        )?;
        let more = page.len() == usize::from(PAGE);
        after = page.last().map(|s| SessionPosition {
            created_at_ms: s.created_at_ms,
            id: s.id.clone(),
        });
        for session in page {
            if session.project_id.as_ref() != Some(project) {
                return Err(StorageError::ScopeDenied);
            }
            if read
                .evals()
                .eval_evidence(project, &session.id, "trial/session-attestation")?
                .is_some()
            {
                continue;
            }
            if let Some(terminal) = automatic::terminal_work(read.runs(), &session)? {
                let task = session
                    .root_id
                    .as_ref()
                    .map_or(&session.id, |r| &r.0)
                    .clone();
                tasks
                    .entry(task)
                    .and_modify(|time| *time = (*time).zip(terminal.at_ms).map(|(a, b)| a.max(b)))
                    .or_insert(terminal.at_ms);
                let repos = read.sessions().session_repository_scope(&session.id)?;
                let suites = match suite_cache.entry(repos) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let active = protection::suites(read, project, entry.key())?;
                        entry.insert(active)
                    }
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                };
                scan.session(&session, &terminal, &mut groups, suites)?;
            }
        }
        if !more {
            break;
        }
    }
    let times = tasks.values().copied().collect::<Option<Vec<_>>>();
    let observed_window_ms = times
        .and_then(|t| u64::try_from(t.iter().max()?.checked_sub(*t.iter().min()?)?).ok())
        .filter(|n| *n > 0);
    let mut result = rank(project, groups, tasks.len(), observed_window_ms)?;
    for feedback in super::production_scope::discovery(read.evals(), project)? {
        let observed = feedback
            .baseline_tasks
            .checked_add(feedback.candidate_tasks)
            .ok_or_else(|| invalid("production task count"))?;
        result.push(Opportunity {
            id: Id::new(digest(&json!([
                "adoption-regression-v1",
                project,
                feedback
            ]))?)
            .map_err(invalid)?,
            project: project.clone(),
            pattern: Pattern::AdoptionRegression,
            capability: feedback.capability.clone(),
            distinct_tasks: observed,
            eligible_tasks: observed,
            observed_window_ms: None,
            physical_attempts: 0,
            priced_attempts: 0,
            costs_by_basis: BTreeMap::new(),
            observed_result_bytes: 0,
            evidence: vec![],
            production_feedback: Some(feedback),
        });
    }
    Ok(result)
}

fn rank(
    project: &ProjectId,
    groups: Groups,
    eligible_tasks: usize,
    observed_window_ms: Option<u64>,
) -> Result<Vec<Opportunity>, StorageError> {
    let mut ranked = Vec::new();
    for ((pattern, capability), evidence) in groups {
        let tasks = evidence.iter().map(|e| &e.task).collect::<HashSet<_>>();
        if tasks.len() < 2 {
            continue;
        }
        let mut attempts = HashSet::new();
        let mut costs_by_basis = BTreeMap::<String, i64>::new();
        let mut priced_attempts = 0;
        for occurrence in &evidence {
            if !attempts.insert(&occurrence.attempt) {
                continue;
            }
            let Some((price, basis)) = occurrence
                .priced_micro_usd
                .zip(occurrence.cost_basis.as_deref())
            else {
                continue;
            };
            if CostClassification::parse(basis)
                .is_none_or(|kind| kind == CostClassification::Untracked)
            {
                continue;
            }
            let total = costs_by_basis.entry(basis.into()).or_default();
            *total = total
                .checked_add(price)
                .ok_or_else(|| invalid("opportunity cost overflow"))?;
            priced_attempts += 1;
        }
        let id = Id::new(digest(&json!([
            "opportunity-v1",
            project,
            pattern,
            capability,
            eligible_tasks,
            observed_window_ms,
            evidence
        ]))?)
        .map_err(invalid)?;
        let observed_result_bytes = evidence
            .iter()
            .try_fold(0i64, |sum, e| sum.checked_add(e.result_bytes))
            .ok_or_else(|| invalid("opportunity response size overflow"))?;
        ranked.push(Opportunity {
            production_feedback: None,
            observed_result_bytes,
            id,
            project: project.clone(),
            pattern,
            capability,
            distinct_tasks: tasks.len(),
            eligible_tasks,
            observed_window_ms,
            physical_attempts: attempts.len(),
            priced_attempts,
            costs_by_basis,
            evidence,
        });
    }
    ranked.sort_by_key(|o| {
        (
            std::cmp::Reverse(o.distinct_tasks),
            std::cmp::Reverse(
                o.costs_by_basis
                    .get("ReportedCharge")
                    .copied()
                    .unwrap_or_default(),
            ),
            std::cmp::Reverse(
                o.costs_by_basis
                    .get("OfficialEstimate")
                    .copied()
                    .unwrap_or_default(),
            ),
            std::cmp::Reverse(
                o.costs_by_basis
                    .get("ConfiguredEstimate")
                    .copied()
                    .unwrap_or_default(),
            ),
            std::cmp::Reverse(o.observed_result_bytes),
            std::cmp::Reverse(o.evidence.len()),
            o.id.as_str().to_owned(),
        )
    });
    Ok(ranked)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Id {
        Id::new(s).unwrap()
    }

    #[test]
    fn dw660_ranks_reported_spend_separately_from_estimates_and_missing_cost() {
        fn occurrence(
            task: &str,
            attempt: &str,
            basis: Option<&str>,
            cost: Option<i64>,
        ) -> Occurrence {
            Occurrence {
                task: id(task),
                session: id(task),
                attempt: id(attempt),
                call_entry: id(attempt),
                sequence: 1,
                response_sequence: 2,
                previous_call: None,
                session_revision: 1,
                revision: super::super::empty_revision(0, "missing"),
                arguments_digest: String::new(),
                schema_digest: String::new(),
                result_digest: String::new(),
                result_bytes: 128,
                outcome: "closed".into(),
                grades: Vec::new(),
                model: None,
                priced_micro_usd: cost,
                cost_basis: basis.map(str::to_owned),
            }
        }
        let mut groups = Groups::new();
        groups.insert(
            (Pattern::OversizedResult, "actual".into()),
            vec![
                occurrence("first", "reported", Some("ReportedCharge"), Some(100)),
                occurrence("first", "reported", Some("ReportedCharge"), Some(100)),
                occurrence(
                    "second",
                    "estimated",
                    Some("ConfiguredEstimate"),
                    Some(5000),
                ),
                occurrence("second", "official", Some("OfficialEstimate"), Some(30)),
                occurrence("second", "unknown", None, None),
            ],
        );
        groups.insert(
            (Pattern::OversizedResult, "subscription".into()),
            vec![
                occurrence(
                    "first",
                    "sub",
                    Some("SubscriptionApiEquivalent"),
                    Some(50000),
                ),
                occurrence("second", "free", Some("LocalFree"), Some(0)),
            ],
        );
        let ranked = rank(&ProjectId(id("p")), groups, 2, Some(500)).unwrap();
        assert_eq!(ranked[0].capability, "actual");
        assert_eq!(
            (ranked[0].physical_attempts, ranked[0].priced_attempts),
            (4, 3)
        );
        assert_eq!(
            ranked[0].costs_by_basis,
            BTreeMap::from([
                ("ReportedCharge".into(), 100),
                ("ConfiguredEstimate".into(), 5000),
                ("OfficialEstimate".into(), 30)
            ])
        );
        assert_eq!(ranked[1].costs_by_basis["SubscriptionApiEquivalent"], 50000);
    }

    #[test]
    fn dw660_classifies_exact_reads_failures_checks_and_expensive_fixed_decisions() {
        for (capability, pattern, failed) in [
            ("devworks-query/code.source", Pattern::UnchangedRead, false),
            (
                "devworks-query/code.search",
                Pattern::UnchangedGraphQuery,
                false,
            ),
            (
                "devworks-query/approvals.inspect",
                Pattern::RepeatedDecisionOrCheck,
                false,
            ),
            (
                "devworks-query/history.operation_status",
                Pattern::Polling,
                false,
            ),
            (
                "devworks-query/sessions.briefing",
                Pattern::ContextReconstruction,
                false,
            ),
            (
                "devworks-command/issues.edit",
                Pattern::RepeatedFailure,
                true,
            ),
        ] {
            let old = Observation {
                capability: capability.into(),
                arguments: "args".into(),
                schema: "schema".into(),
                result: "receipt".into(),
                artifact: None,
                bytes: 0,
                failed,
                entry: id("first"),
                attempt: id("attempt-one"),
                sequence: 1,
                response: 2,
            };
            let next = Observation {
                entry: id("second"),
                attempt: id("attempt-two"),
                sequence: 3,
                response: 4,
                ..old.clone()
            };
            let found = classify(
                Some(&old),
                &next,
                Some((
                    EXPENSIVE_ATTEMPT_MICRO_USD,
                    CostClassification::ReportedCharge,
                )),
            );
            for basis in [
                CostClassification::ConfiguredEstimate,
                CostClassification::OfficialEstimate,
                CostClassification::SubscriptionApiEquivalent,
            ] {
                assert!(
                    !classify(
                        Some(&old),
                        &next,
                        Some((EXPENSIVE_ATTEMPT_MICRO_USD, basis))
                    )
                    .iter()
                    .any(|(p, _)| *p == Pattern::DeterministicPaidDecision)
                );
            }
            assert!(found.contains(&(pattern, Some(old.entry.clone()))));
            assert_eq!(
                found
                    .iter()
                    .any(|(p, _)| *p == Pattern::DeterministicPaidDecision),
                !failed
            );
            assert_eq!(classify(Some(&old), &next, None).len(), 1);
            for changed in [
                Observation {
                    arguments: "changed".into(),
                    ..next.clone()
                },
                Observation {
                    schema: "changed".into(),
                    ..next.clone()
                },
                Observation {
                    result: "changed".into(),
                    ..next.clone()
                },
                Observation {
                    sequence: 2,
                    ..next.clone()
                },
            ] {
                assert!(classify(Some(&old), &changed, None).is_empty());
            }
            let large = Observation {
                bytes: LARGE_RESPONSE,
                ..next
            };
            assert_eq!(
                classify(None, &large, None),
                vec![(Pattern::OversizedResult, None)]
            );
        }
        assert!(read_pattern("devworks-query/github.checks").is_none());
        assert!(read_pattern("devworks-query/reviews.readiness").is_none());
    }
}
