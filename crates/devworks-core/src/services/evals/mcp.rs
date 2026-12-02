//! Grades the existing incoming MCP command ledger. A host-owned command provides an
//! attribution boundary and may reference an effect. An external conversation is never
//! represented as a DevWorks session.
use super::{EvalService, REPORT_BYTES, aggregate, coverage, invalid, records, text};
use crate::context::InvocationContext;
use crate::fingerprint::canonical_digest;
use crate::operations::evals::{GradeMcpCommandInput, McpResultsInput};
use crate::ports::storage::{
    ApplicationStore, EvalRead, EventFilter, EventRecord, HistoryRead, IndexRead, OperationRead,
    ReadSnapshot, RevisionConflict, SessionRead, StorageError, StoredMcpEvalRun, WriteOptions,
    WriteTransaction, is_terminal, read_snapshot, run_write,
};
use crate::protocol::provider::Digest;
use crate::protocol::records::*;
use crate::protocol::results::OperationResult;
use crate::protocol::support::{BoundedList, Check, DynamicJson, Limit};
use crate::protocol::{Id, OperationState, ProjectId, Revision, RevisionDimension};
use crate::services::cursor::{self, CursorBinding};
use crate::services::kernel::{Failure, counter, label, not_found, project_visible, rev};
use serde_json::{Value, json};

const EVALUATOR: &str = "recorded-mcp-eval-v1";

/// Host-owned source and the exact bounded projection a check is allowed to observe.
struct Evidence {
    source: EvalMcpCommandSource,
    digest: Digest,
    projection: Option<Value>,
    revisions: EvalRevisionContext,
    outcome: EvalOutcome,
    detail: &'static str,
    live: bool,
    source_final: bool,
}

fn revision(value: &Value) -> Option<Revision> {
    let value = value.as_str()?.parse::<i64>().ok()?;
    Revision::new(value).ok()
}

enum EvidenceRead<'a> {
    Snapshot(&'a dyn ReadSnapshot),
    Transaction(&'a mut dyn WriteTransaction),
}
impl EvidenceRead<'_> {
    fn history(&mut self) -> &dyn HistoryRead {
        match self {
            Self::Snapshot(read) => read.history(),
            Self::Transaction(write) => write.history(),
        }
    }
    fn operations(&mut self) -> &dyn OperationRead {
        match self {
            Self::Snapshot(read) => read.operations(),
            Self::Transaction(write) => write.operations(),
        }
    }
    fn sessions(&mut self) -> &dyn SessionRead {
        match self {
            Self::Snapshot(read) => read.sessions(),
            Self::Transaction(write) => write.sessions(),
        }
    }
    fn evals(&mut self) -> &dyn EvalRead {
        match self {
            Self::Snapshot(read) => read.evals(),
            Self::Transaction(write) => write.evals(),
        }
    }
    fn indexing(&mut self) -> &dyn IndexRead {
        match self {
            Self::Snapshot(read) => read.indexing(),
            Self::Transaction(write) => write.indexing(),
        }
    }
}

fn source_binding<'a>(
    event: &'a EventRecord,
    project: &ProjectId,
    operation: &str,
) -> Option<&'a Value> {
    let proof = event.payload.get("incomingMcpAccess")?;
    (proof["client"].as_str() == Some(event.actor.0.as_str())
        && proof["project"].as_str() == Some(project.0.as_str())
        && proof["operation"].as_str() == Some(operation)
        && proof["command"].as_bool() == Some(true))
    .then_some(proof)
}

fn operation_name(event: &EventRecord) -> Option<&str> {
    let name = event.payload["operation"].as_str()?;
    (!name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._".contains(&b)))
    .then_some(name)
}

fn subject(event: &EventRecord) -> Option<Value> {
    let value = &event.payload["subject"];
    let kind = value["kind"].as_str()?;
    let id = Id::new(value["id"].as_str()?.to_owned()).ok()?;
    let dimension = value["dimension"].as_str()?;
    let bound = match (kind, dimension) {
        ("root", "Work") => event.root_id.as_ref().is_some_and(|root| root.0 == id),
        ("operation", "Operation") => event.operation_id.as_ref().is_some_and(|op| op.0 == id),
        _ => false,
    };
    if !bound {
        return None;
    }
    let number = value["revision"]
        .as_i64()
        .or_else(|| revision(&value["revision"]).map(|r| r.get()))?;
    Some(json!({"kind":kind,"id":id,"dimension":dimension,"revision":number}))
}

fn from_effect(state: OperationState) -> (EvalOutcome, &'static str, bool) {
    match state {
        OperationState::ObservedComplete => {
            (EvalOutcome::Passed, "Recorded MCP effect completed", false)
        }
        OperationState::Failed => (EvalOutcome::Failed, "Recorded MCP effect failed", false),
        OperationState::CancelledBeforeDispatch => (
            EvalOutcome::Cancelled,
            "Recorded MCP effect was cancelled before dispatch",
            false,
        ),
        OperationState::OutcomeUnknown | OperationState::NeedsInput => (
            EvalOutcome::Unclear,
            "Recorded MCP effect is unresolved",
            false,
        ),
        _ => (
            EvalOutcome::EvidenceUnavailable,
            "Recorded MCP effect is still active",
            true,
        ),
    }
}

/// DW-F10 appends the execution admission witness immediately after this command in the same
/// writer transaction. Neither a same-project journal row nor a similar grant proves linkage.
fn bound_effect(
    event: &EventRecord,
    proof: &Value,
    project: &ProjectId,
    read: &mut EvidenceRead<'_>,
) -> Result<Option<(OperationState, i64)>, StorageError> {
    let Some(operation) = &event.operation_id else {
        return Ok(None);
    };
    let witness = read.history().page(
        &EventFilter::Aggregate {
            kind: "incoming_mcp_operation".into(),
            id: operation.0.as_str().to_owned(),
        },
        event.sequence,
        1,
    )?;
    let bound = witness.events.first().is_some_and(|w| {
        w.sequence == event.sequence.saturating_add(1)
            && w.kind == "McpOperationAdmitted"
            && w.operation_id.as_ref() == Some(operation)
            && w.project_id.as_ref() == Some(project)
            && w.actor == event.actor
            && &w.payload["incomingMcpAccess"] == proof
    });
    if !bound {
        return Ok(None);
    }
    let Some(row) = read.operations().operation(operation)? else {
        return Ok(None);
    };
    if let Some(root) = &row.root_id
        && !read
            .sessions()
            .work_root(root)?
            .is_some_and(|record| &record.project_id == project)
    {
        return Ok(None);
    }
    Ok(Some((row.state, row.revision)))
}

fn bound_index_effect(
    event: &EventRecord,
    project: &ProjectId,
    read: &mut EvidenceRead<'_>,
) -> Result<Option<(OperationState, Value)>, StorageError> {
    let Some(receipt) = read.evals().mcp_index_receipt(event)? else {
        return Ok(None);
    };
    let mut expected = receipt.repository_ids.0;
    let mut runs = if expected.len() == 1 {
        read.indexing().run(&receipt.id)?.into_iter().collect()
    } else {
        read.indexing().batch_runs(&receipt.id)?
    };
    if runs.is_empty()
        || runs
            .iter()
            .any(|run| run.project_id.as_ref() != Some(project) || run.requested_by != event.actor)
    {
        return Ok(None);
    }
    // A mixed batch may reuse runs whose IDs aren't in the typed receipt. Grade
    // only when its repository set resolves completely to runs owned by this client.
    let mut actual: Vec<_> = runs.iter().map(|run| run.repository_id.clone()).collect();
    actual.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    expected.sort_unstable_by(|a, b| a.as_str().cmp(b.as_str()));
    if actual != expected {
        return Ok(None);
    }
    runs.sort_unstable_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    let states: Vec<_> = runs
        .iter()
        .map(crate::services::indexing::status::run_state)
        .collect();
    let state = states
        .iter()
        .copied()
        .find(|state| !is_terminal(*state))
        .or_else(|| {
            states
                .contains(&OperationState::Failed)
                .then_some(OperationState::Failed)
        })
        .or_else(|| {
            states
                .contains(&OperationState::CancelledBeforeDispatch)
                .then_some(OperationState::CancelledBeforeDispatch)
        })
        .unwrap_or(OperationState::ObservedComplete);
    let proof: Vec<_> = runs
        .iter()
        .zip(states)
        .map(|(run, state)| json!({"id":run.id,"revision":run.revision,"state":state}))
        .collect();
    Ok(Some((state, json!({"indexRuns":proof}))))
}

fn evidence(event: &EventRecord, mut read: EvidenceRead<'_>) -> Result<Evidence, StorageError> {
    let project = event
        .project_id
        .clone()
        .ok_or_else(|| invalid("MCP project"))?;
    let command = Id::new(event.aggregate_id.clone()).map_err(|_| invalid("MCP command ID"))?;
    let binding = operation_name(event).and_then(|operation| {
        source_binding(event, &project, operation).map(|proof| (operation, proof))
    });
    let mut source = EvalMcpCommandSource {
        project_id: project.clone(),
        client_id: event.actor.clone(),
        command_id: command,
        event_id: event.id.0.clone(),
        sequence: counter(event.sequence),
        operation: None,
    };
    let mut revisions = Vec::new();
    let mut effect = None;
    let mut projection = None;
    let mut outcome = EvalOutcome::EvidenceUnavailable;
    let mut detail = "The attributed MCP command lacks a verified decision";
    let mut live = false;
    let mut source_final = true;
    if let Some((operation, proof)) = binding {
        source.operation = Some(label(operation, "operation"));
        for (field, kind) in [
            ("client_revision", "McpClientGrant"),
            ("settings_revision", "McpServerSettings"),
        ] {
            if let Some(revision) = revision(&proof[field]) {
                revisions.push(EvalRevisionSource {
                    source_id: event.actor.0.clone(),
                    kind: label(kind, "McpClient"),
                    revision,
                    disposition: label("Recorded", "Recorded"),
                });
            }
        }
        if let Some(decision) = event.payload["decision"].as_str()
            && matches!(decision, "Applied" | "NoChange" | "Accepted" | "Refused")
        {
            let schema = event.payload["schemaRevision"]
                .as_u64()
                .filter(|r| (1..=65535).contains(r));
            projection = Some(json!({
                "id":event.id,"sequence":event.sequence,"actor":event.actor,
                "projectId":project,"kind":"CommandDecided",
                "payload":{"operation":operation,"decision":decision,"schemaRevision":schema,
                    "subject":subject(event)},
            }));
            if decision == "Refused" {
                (outcome, detail) = (EvalOutcome::Failed, "The recorded MCP command was refused");
            } else if event.operation_id.is_some() || decision == "Accepted" {
                detail = "The MCP effect has no exact journal evidence";
                if let Some((state, revision)) = bound_effect(event, proof, &project, &mut read)? {
                    (outcome, detail, live) = from_effect(state);
                    source_final = is_terminal(state);
                    effect = Some(json!({"state":state,"revision":revision}));
                }
            } else if matches!(
                operation,
                "indexing.index" | "indexing.reindex" | "indexing.refresh_overlay"
            ) {
                detail = "The MCP indexing effect has no exact receipt and run evidence";
                if let Some((state, proof)) = bound_index_effect(event, &project, &mut read)? {
                    (outcome, detail, live) = from_effect(state);
                    source_final = is_terminal(state);
                    effect = Some(proof);
                }
            } else {
                (outcome, detail) = (EvalOutcome::Passed, "The recorded MCP command completed");
            }
        }
    }
    let revisions = EvalRevisionContext::Mixed {
        context_epoch: counter(0),
        sources: BoundedList(revisions),
        reason: text("The external client has no recorded DevWorks session revision manifest"),
    };
    let digest = canonical_digest(&json!({
        "source":source,"projection":projection,"historicalRevisions":revisions,
        "operation":event.operation_id,"effect":effect,
    }))
    .map_err(|_| invalid("MCP grading evidence digest"))?;
    Ok(Evidence {
        source,
        digest: Digest(digest),
        projection,
        revisions,
        outcome,
        detail,
        live,
        source_final,
    })
}

fn check_instance(evidence: &Evidence, check: &EvalDeterministicCheck) -> EvalInstanceResult {
    let (outcome, detail, observed_value) = match &evidence.projection {
        None => (EvalOutcome::EvidenceUnavailable, evidence.detail, None),
        Some(body) => match &check.predicate {
            EvalPredicate::ToolSucceeded { operation } => {
                if operation.0 == "*"
                    || evidence
                        .source
                        .operation
                        .as_ref()
                        .is_some_and(|name| name.0 == operation.0)
                {
                    (evidence.outcome.clone(), evidence.detail, None)
                } else {
                    (
                        EvalOutcome::NotApplicable,
                        "A different operation was recorded",
                        None,
                    )
                }
            }
            EvalPredicate::RecordFieldEquals {
                source: EvalRecordSource::HistoryEvent,
                pointer,
                expected,
            } => {
                let (outcome, detail) = records::field_outcome(body, &pointer.0, &expected.0);
                let observed = body.pointer(&pointer.0).map(|value| EvalObservedValue {
                    value: DynamicJson(value.clone()),
                });
                (outcome, detail, observed)
            }
            _ => (
                EvalOutcome::EvidenceUnavailable,
                "The attributed command has no evidence of the selected source",
                None,
            ),
        },
    };
    EvalInstanceResult {
        check_id: check.id.clone(),
        source: None,
        revision: evidence.revisions.clone(),
        coverage: coverage([(outcome.clone(), 1)]),
        outcome,
        detail: text(detail),
        observed_value,
    }
}

fn measurement_digest(suite: &EvalSuiteSnapshot) -> Result<String, StorageError> {
    if serde_json::to_vec(suite)
        .map_err(|_| invalid("MCP measurement"))?
        .len()
        > 64 * 1024
    {
        return Err(invalid("MCP measurement exceeds the recorded eval bound"));
    }
    canonical_digest(&json!({"evaluator":EVALUATOR,"suite":suite}))
        .map_err(|_| invalid("MCP measurement digest"))
}

fn report(
    evidence: Evidence,
    suite: &EvalSuiteSnapshot,
    now: i64,
    binding: Option<&Digest>,
) -> Result<EvalMcpCommandReport, StorageError> {
    let measurement = measurement_digest(suite)?;
    let mut identity =
        json!({"evaluator":EVALUATOR,"measurement":measurement,"evidence":evidence.digest});
    if let Some(binding) = binding {
        identity["gradingBinding"] = json!(binding);
    }
    let id = canonical_digest(&identity).map_err(|_| invalid("MCP evaluation identity"))?;
    let instances: Vec<_> = suite
        .checks
        .0
        .iter()
        .map(|check| check_instance(&evidence, check))
        .collect();
    let outcomes: Vec<_> = instances.iter().map(|row| row.outcome.clone()).collect();
    let result = aggregate(&outcomes);
    let counts = coverage(outcomes.into_iter().map(|outcome| (outcome, 1)));
    let report = EvalMcpCommandReport {
        id: Id::new(format!("mcp-eval-{id}")).map_err(|_| invalid("MCP evaluation identity"))?,
        source: evidence.source,
        suite: suite.clone(),
        created_at_ms: counter(now),
        measurement_digest: Digest(measurement),
        evidence_digest: evidence.digest,
        outcome: result.clone(),
        coverage: counts.clone(),
        run: EvalMcpCommandRun {
            outcome: result,
            coverage: counts,
            instances: BoundedList(instances),
        },
    };
    report.check().map_err(StorageError::InvalidRecord)?;
    if serde_json::to_vec(&report)
        .map_err(|_| invalid("MCP eval report"))?
        .len()
        > REPORT_BYTES
    {
        return Err(invalid("MCP eval report exceeds budget"));
    }
    Ok(report)
}

pub(super) fn sample_projection(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    command: &Id,
    expected: &Digest,
) -> Result<Value, StorageError> {
    let event = read
        .evals()
        .mcp_command_event(project, command)?
        .ok_or(StorageError::ScopeDenied)?;
    let actual = evidence(&event, EvidenceRead::Snapshot(read))?;
    if !actual.source_final || &actual.digest != expected {
        return Err(invalid("MCP source changed since grading"));
    }
    actual
        .projection
        .ok_or_else(|| invalid("MCP record unavailable"))
}

pub(super) fn stored(mut row: StoredMcpEvalRun) -> Result<EvalMcpCommandReport, StorageError> {
    super::take_grading_receipt(&mut row.report)?;
    let report: EvalMcpCommandReport =
        serde_json::from_value(row.report).map_err(|_| invalid("stored MCP eval report"))?;
    report.check().map_err(StorageError::InvalidRecord)?;
    if report.id != row.id
        || report.source.project_id != row.project_id
        || report.source.command_id != row.command_id
        || report.source.sequence.get() != row.source_sequence
        || report.measurement_digest.as_str() != row.measurement_digest
        || report.evidence_digest.as_str() != row.evidence_digest
    {
        return Err(invalid("stored MCP eval report identity"));
    }
    Ok(report)
}

pub(super) fn visible(
    event: Option<EventRecord>,
    sessions: &dyn SessionRead,
    ctx: &InvocationContext,
    project: &ProjectId,
    command: &Id,
) -> Result<EventRecord, Failure> {
    let event = event.ok_or_else(|| not_found("mcp_command", command))?;
    let owner = crate::services::kernel::bound_agent_session(sessions, ctx)?;
    if !project_visible(ctx, Some(project))
        || event.project_id.as_ref() != Some(project)
        || sessions.project_scope_revision(project)?.is_none()
        || ctx
            .root_id()
            .is_some_and(|root| event.root_id.as_ref() != Some(root))
        || owner.is_some_and(|session| {
            session.project_id.as_ref() != Some(project)
                || session.root_id.is_none()
                || session.root_id != event.root_id
        })
    {
        return Err(not_found("mcp_command", command).into());
    }
    Ok(event)
}

pub(super) fn prepare(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &GradeMcpCommandInput,
    now: i64,
) -> Result<EvalMcpCommandReport, Failure> {
    let event = visible(
        snapshot
            .evals()
            .mcp_command_event(&input.project_id, &input.command_id)?,
        snapshot.sessions(),
        ctx,
        &input.project_id,
        &input.command_id,
    )?;
    let evidence = evidence(&event, EvidenceRead::Snapshot(snapshot))?;
    Ok(report(evidence, &input.suite, now, None)?)
}

pub(super) fn persist(
    tx: &mut dyn WriteTransaction,
    report: &EvalMcpCommandReport,
    event: &EventRecord,
    automatic: bool,
    binding: Option<&Digest>,
) -> Result<EvalMcpCommandReport, StorageError> {
    let current = evidence(event, EvidenceRead::Transaction(tx))?;
    if current.digest.as_str() != report.evidence_digest.as_str() || (automatic && current.live) {
        return Err(StorageError::RevisionConflict(Box::new(RevisionConflict {
            dimension: RevisionDimension::Source,
            target_kind: "mcp_command_evidence",
            target_id: report.source.command_id.clone(),
            expected: rev(report.source.sequence.get()),
            current: rev(tx.committed_sequence()?),
        })));
    }
    if let Some(existing) = tx.evals().mcp_eval_run(&report.id)? {
        return stored(existing);
    }
    tx.evals().insert_mcp_eval_run(&StoredMcpEvalRun {
        id: report.id.clone(),
        project_id: report.source.project_id.clone(),
        command_id: report.source.command_id.clone(),
        source_sequence: report.source.sequence.get(),
        measurement_digest: report.measurement_digest.as_str().to_owned(),
        evidence_digest: report.evidence_digest.as_str().to_owned(),
        source_final: current.source_final,
        report: super::encode_report(report, binding)?,
    })?;
    if let Some(binding) = binding.filter(|_| current.source_final) {
        let project = &report.source.project_id;
        let source = super::comparison::WorkSource::McpCommand {
            project_id: project.clone(),
            command_id: report.source.command_id.clone(),
        };
        super::failure_review::nominate(
            tx,
            project,
            &report.suite,
            binding,
            report
                .run
                .instances
                .0
                .iter()
                .filter(|i| matches!(i.outcome, EvalOutcome::Failed))
                .map(|i| super::failure_review::FailureSelection {
                    source: source.clone(),
                    report: report.id.clone(),
                    check: i.check_id.clone(),
                    step: None,
                }),
        )?;
    }
    Ok(report.clone())
}

pub(super) fn results(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &McpResultsInput,
) -> Result<(OperationResult, i64), Failure> {
    visible(
        snapshot
            .evals()
            .mcp_command_event(&input.project_id, &input.command_id)?,
        snapshot.sessions(),
        ctx,
        &input.project_id,
        &input.command_id,
    )?;
    let scope = snapshot
        .sessions()
        .project_scope_revision(&input.project_id)?
        .unwrap_or(1);
    let binding = CursorBinding::new(
        ctx,
        "evals.mcp_results",
        &[input.project_id.0.as_str(), input.command_id.as_str()],
        scope,
    );
    let mut request = input.page.clone();
    request.limit = Limit::new(request.limit.get().min(super::REPORT_PAGE)).expect("report page");
    let page = cursor::page(
        &binding,
        &request,
        |after, n| {
            let after = after
                .map(|id| Id::new(id).map_err(|_| StorageError::CursorExpired))
                .transpose()?;
            snapshot
                .evals()
                .mcp_eval_runs(&input.project_id, &input.command_id, after.as_ref(), n)
        },
        |r| r.id.as_str().to_owned(),
    )?
    .try_into_page(stored)?;
    Ok((
        OperationResult::EvalsMcpResults {
            value: EvalMcpCommandPage {
                items: page.items,
                next_cursor: page.next_cursor,
                has_more: page.has_more,
            },
        },
        scope,
    ))
}

impl EvalService {
    pub fn mcp_measurement_digest(suite: &EvalSuiteSnapshot) -> Result<String, StorageError> {
        measurement_digest(suite)
    }

    /// Host-authorized regrading of one finalized external command under an exact measurement.
    #[allow(
        clippy::too_many_arguments,
        reason = "Regrading binds the current run, suite and exact measurement"
    )]
    pub fn regrade_mcp_for_comparison(
        &self,
        store: &dyn ApplicationStore,
        project: &ProjectId,
        command: &Id,
        suite: &EvalSuiteSnapshot,
        measurement: &super::comparison::MeasurementRevision,
        prior: &Id,
        owner: &InvocationContext,
    ) -> Result<Option<EvalMcpCommandReport>, StorageError> {
        suite.check().map_err(StorageError::InvalidRecord)?;
        let binding = measurement.validate_recorded(suite, &measurement_digest(suite)?, true)?;
        let prepared = read_snapshot(store, &Default::default(), |snapshot| {
            let prior = snapshot
                .evals()
                .mcp_eval_run(prior)?
                .ok_or_else(|| invalid("unknown prior MCP eval report"))?;
            if &prior.project_id != project || &prior.command_id != command {
                return Err(StorageError::ScopeDenied);
            }
            let event = snapshot
                .evals()
                .mcp_command_event(project, command)?
                .ok_or_else(|| invalid("unknown MCP command"))?;
            let captured = evidence(&event, EvidenceRead::Snapshot(snapshot))?;
            if captured.live
                || !captured.source_final
                || captured.digest.as_str() != prior.evidence_digest
                || event.sequence != prior.source_sequence
            {
                return Ok(None);
            }
            let report = report(captured, suite, self.clock.now_ms().get(), Some(&binding))?;
            Ok(Some((event, report)))
        })?;
        let Some((event, report)) = prepared else {
            return Ok(None);
        };
        let owner = owner.clone();
        match run_write(store, WriteOptions::observed(), move |tx| {
            super::authorize_regrade(tx, &owner, Some(&report.source.project_id))?;
            persist(tx, &report, &event, true, Some(&binding)).map(Some)
        }) {
            Err(StorageError::RevisionConflict(_)) => Ok(None),
            result => result,
        }
    }

    /// Grade one durable candidate found by the supervisor. A live effect is revisited on
    /// a later sweep. Stop and evidence fences match those for native recorded sessions.
    pub fn grade_mcp_automatically(
        &self,
        store: &dyn ApplicationStore,
        project: &ProjectId,
        command: &Id,
        suite: &EvalSuiteSnapshot,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, StorageError> {
        if stopped() {
            return Ok(false);
        }
        let prepared = read_snapshot(store, &Default::default(), |snapshot| {
            let Some(event) = snapshot.evals().mcp_command_event(project, command)? else {
                return Ok(None);
            };
            let evidence = evidence(&event, EvidenceRead::Snapshot(snapshot))?;
            if evidence.live {
                return Ok(None);
            }
            let binding = super::measurement::automatic_binding(
                super::adoption::Reader::Snapshot(snapshot),
                Some(project),
                None,
                suite,
            )?;
            let report = report(evidence, suite, self.clock.now_ms().get(), binding.as_ref())?;
            Ok(snapshot
                .evals()
                .mcp_eval_run(&report.id)?
                .is_none()
                .then_some((report, binding)))
        })?;
        let Some((report, binding)) = prepared.filter(|_| !stopped()) else {
            return Ok(false);
        };
        run_write(store, WriteOptions::observed(), move |tx| {
            let Some(event) = tx
                .evals()
                .mcp_command_event(&report.source.project_id, &report.source.command_id)?
            else {
                return Ok(false);
            };
            if tx.evals().mcp_eval_run(&report.id)?.is_some() {
                return Ok(false);
            }
            if super::measurement::automatic_binding(
                super::adoption::Reader::Write(tx),
                Some(&report.source.project_id),
                None,
                &report.suite,
            )? != binding
            {
                return Err(StorageError::Busy);
            }
            persist(tx, &report, &event, true, binding.as_ref())?;
            Ok(true)
        })
    }
}
