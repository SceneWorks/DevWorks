//! `ConversationService`: sessions, transcripts, briefings and context sources behind
//! `sessions.list`, `.get`, `.transcript`, `.briefing`, `.append_message`, `.context_sources`,
//! `.start`, `.end` and `.append_screen_context` (the host's screen-context notice, [`notice`]),
//! registered through [`crate::services::UseCases::with_sessions`]. The
//! native UI and agent tools reach the same use cases through the gateway; the host runtime
//! appends assistant turns, tool calls/results, notices, epochs and checkpoints through the same
//! session writer ([`transcript::SessionWriter`], [`transcript::append_session_batch`]).
//!
//! # Scope (HISTORY-01, access)
//!
//! Current authority (role, selected tools, reviewer read-only, project confinement) is the
//! gateway's authority port. On top of it every use case checks the session's scope: an
//! invocation bound to a project sees only that project's sessions; a workspace invocation sees
//! every session. Anything else is `NotFound`, so existence is not disclosed. A work session
//! belongs to its root's project.
//!
//! # Lifecycle
//!
//! `sessions.start` creates the conversation and session (revision 1, epoch 0) with its work
//! lineage and a `session` link on the root; a retried start replays its receipt, so there is
//! never a duplicate Home session. `sessions.end` closes it under its expected revision (ending
//! a closed session is `NoChange`); later appends are refused, while the transcript, its calls
//! and checkpoints stay readable. `sessions.append_message` appends exactly one user message
//! (text and attachments that resolve to visible artifact versions) at the session's next
//! sequence and current epoch; a public message cannot write a host notice, a tool result, an
//! actor or an epoch. Only the user (a human principal) or the session's own agent or creator
//! may message or end a session, and an agent only from an invocation bound to that session.
//! A human's Home session is bound to the configured workspace coordinator agent, so the
//! runtime writes its turns. Workspace scope lists Home sessions only; Home and the sidebar
//! resolve the same open Home session by that scope.
//!
//! # Native material
//!
//! Provider-native continuation items are restricted transport material: `sessions.transcript`
//! returns their references only to the session's creator, its agent or the host, omits them for
//! everyone else, and records an attributed `NativeMaterialViewed` event (its own unit of work)
//! before serving them; a view that cannot be recorded is not served. The transcript page always
//! carries a continuation, including at its tail, so a view polls for new entries (the live
//! wake-up hint is the shell's event channel, not this query).
//!
//! # Retained CodeGraph behavior
//!
//! `WorkController.StartSession`/`EndSession`/`Briefing` and the `start_session`, `end_session`
//! and `get_briefing` work tools map to `sessions.start`, `.end` and `.briefing`; `AskController`
//! chats and run transcripts and `WorkViewsController.Sessions` map to `sessions.list`,
//! `.transcript` and `.append_message`. Run control (`AskController.CancelRun`, `runs.stop`)
//! belongs to the run-control item; this service provides the transcript and session data it
//! reads.
pub mod hosted;
pub mod notice;
pub mod transcript;
pub mod turn;
pub mod workspace_reply;

/// The session revision exposing and enforcing conversational input availability.
pub const INTERACTIVE_SESSION_REVISION: u32 = 33;

use crate::context::{InvocationContext, PrincipalKind};
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::operations::{OperationInput, sessions as ops};
use crate::ports::storage::{
    ApplicationStore, NewEvent, ReadSnapshot, SessionPosition, SessionRead, SessionScope,
    StorageError, StoredLink, StoredSession, WriteOptions, WriteTransaction, run_write,
};
use crate::ports::{
    CommandHandler, Decided, HandlerFailure, IdKind, IdSource, QueryAnswer, QueryHandler,
};
use crate::protocol::data::DataScope;
use crate::protocol::provider::{
    ArtifactRef, SessionCommandRequest, SessionQueryRequest, TranscriptBody, TranscriptEntry,
    TranscriptPage,
};
use crate::protocol::records::{ContextSource, HostedAgentSelection, SessionRecord};
use crate::protocol::results::{DomainDecision, OperationResult};
use crate::protocol::support::{BoundedList, BoundedText, Page};
use crate::protocol::{
    ActorId, CorrelationId, Counter, DomainErrorCode, DomainFault, EventId, Id, Protocol,
    RetryAdvice, RevisionDimension,
};
use crate::services::cursor::{self, CursorBinding};
use crate::services::knowledge::{applies_to_repositories, rules_for};
use serde_json::json;
use std::sync::Arc;
use transcript::{AppendPath, BatchOutcome, BatchRefusal, SESSION_AGGREGATE, SessionBatch};

/// The operations [`SessionService`] is registered for.
pub const OPERATIONS: [&str; 9] = [
    "sessions.list",
    "sessions.get",
    "sessions.transcript",
    "sessions.briefing",
    "sessions.append_message",
    "sessions.context_sources",
    "sessions.start",
    "sessions.end",
    "sessions.append_screen_context",
];
/// Most context sources a briefing composes; the rest page through `sessions.context_sources`.
pub const BRIEFING_LIMIT: usize = 32;
/// Most pending calls and waiting operations a briefing names.
pub const BRIEFING_OPEN_ITEMS: u16 = 8;
/// Fault target kind of an append to an ended session.
pub const SESSION_CLOSED: &str = "SessionClosed";
/// The most bytes any host notice artifact holds, and so the limit every reader of one uses: a
/// watcher reminder carries an output tail of up to 64 KiB
/// ([`crate::ports::storage::MAX_WATCH_TAIL_BYTES`]) plus its framing, and a screen-context
/// notice up to [`notice::MAX_NOTICE_BYTES`].
pub const MAX_HOST_NOTICE_BYTES: u64 = 96_000;
const _: () = assert!(
    notice::MAX_NOTICE_BYTES <= MAX_HOST_NOTICE_BYTES
        && crate::ports::storage::MAX_WATCH_TAIL_BYTES as u64 <= MAX_HOST_NOTICE_BYTES
);
/// Fault target kind of a briefing or source listing for a superseded context epoch.
pub const EPOCH_CHANGED: &str = "context_epoch";

// ---------------------------------------------------------------------------------------------
// Refusals and helpers shared with the history service

use super::kernel::{
    Failure, Refusal, bound_agent_session, counter, decided, label, not_found, project_session,
    query_fault, require_project, rev, visible_root, visible_session,
};
/// Tokens of `bytes` by the conservative attributed estimate (4 bytes per token, rounded up).
/// Bytes on purpose; `knowledge.search` budgets count characters instead (owner-approved).
pub fn token_estimate(bytes: i64) -> i64 {
    (bytes.max(0) + 3) / 4
}

/// Whether two repository-relative paths are the same or one lies beneath the other, compared
/// by whole segments (`/` and `\` both separate, as in [`RelativePath`]).
///
/// [`RelativePath`]: crate::protocol::support::RelativePath
fn related_paths(a: &str, b: &str) -> bool {
    a.split(['/', '\\'])
        .zip(b.split(['/', '\\']))
        .all(|(x, y)| x == y)
}

/// The wire record of a session.
/// The public record of a session. From schema revision 2 it carries its start time and its
/// last activity: the latest of the start, the newest transcript entry (`last_entry_ms`, from
/// [`SessionRead::last_entry_at_ms`]) and the end (UI-03 date grouping).
pub fn session_record(s: &StoredSession, last_entry_ms: Option<i64>) -> SessionRecord {
    let last = [Some(s.created_at_ms), last_entry_ms, s.closed_at_ms]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(s.created_at_ms);
    SessionRecord {
        id: s.id.clone(),
        revision: rev(s.revision),
        title: label(&s.title, "session"),
        root_id: s.root_id.clone(),
        context_epoch: counter(s.context_epoch),
        closed: s.closed(),
        created_at_ms: Some(counter(s.created_at_ms)),
        last_activity_ms: Some(counter(last)),
        project_id: s.project_id.clone(),
        accepts_input: None,
    }
}

/// [`session_record`] with the last entry time read from `read`.
fn assignment_accepts_input(
    read: &dyn crate::ports::storage::RunRead,
    session: &StoredSession,
) -> Result<bool, StorageError> {
    match &session.root_id {
        Some(root) => Ok(read
            .session_assignment_live(root, &session.id)?
            .unwrap_or(true)),
        None => Ok(true),
    }
}

fn record_from(read: &dyn SessionRead, s: &StoredSession) -> Result<SessionRecord, StorageError> {
    Ok(session_record(s, read.last_entry_at_ms(&s.id)?))
}

fn session_event(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    s: &StoredSession,
    kind: &str,
    payload: serde_json::Value,
) -> Result<(EventId, i64), StorageError> {
    let id = EventId(tx.new_id(IdKind::Event));
    let mut payload = payload;
    if let Some(map) = payload.as_object_mut() {
        map.insert(
            "principalKind".into(),
            json!(ctx.principal_kind().as_str().to_string()),
        );
        map.insert("invocationId".into(), json!(ctx.invocation_id().as_str()));
    }
    let seq = tx.history().append(NewEvent {
        id: id.clone(),
        actor: ctx.principal().clone(),
        project_id: s.project_id.clone(),
        root_id: s.root_id.clone(),
        operation_id: None,
        aggregate_kind: SESSION_AGGREGATE.into(),
        aggregate_id: s.id.as_str().to_owned(),
        aggregate_revision: s.revision,
        kind: kind.into(),
        payload,
    })?;
    Ok((id, seq))
}

/// Appends a lineage link of a session fact on its work root (no root: no link).
fn session_link(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    s: &StoredSession,
    kind: &str,
    parent: Option<Id>,
    event: (EventId, i64),
    summary: String,
) -> Result<(), StorageError> {
    let (Some(root), Some(project)) = (&s.root_id, &s.project_id) else {
        return Ok(());
    };
    let link = StoredLink {
        id: tx.new_id(IdKind::Link),
        project_id: project.clone(),
        root_id: root.clone(),
        kind: kind.into(),
        target_kind: "session".into(),
        target_id: s.id.as_str().to_owned(),
        parent_id: parent,
        supersedes_id: None,
        actor: ctx.principal().clone(),
        event_id: event.0.0,
        sequence: event.1,
        repository_id: None,
        revision: None,
        summary,
        body: json!({"sessionId": s.id.as_str(), "revision": s.revision}),
        created_at_ms: tx.now_ms(),
    };
    tx.sessions().insert_link(&link)
}

/// The fault of a refused transcript append.
pub fn append_refusal(r: &BatchRefusal) -> Refusal {
    use DomainErrorCode::*;
    match r {
        BatchRefusal::SessionNotFound => Refusal::new(NotFound, "session", None),
        BatchRefusal::SessionClosed => Refusal::new(Conflict, SESSION_CLOSED, None),
        BatchRefusal::UnknownReference(what) => Refusal::new(NotFound, what, None),
        BatchRefusal::UnknownOperation(op) => {
            Refusal::new(NotFound, "operation", Some(op.0.clone()))
        }
        BatchRefusal::StaleSequence { .. } | BatchRefusal::SequenceGap { .. } => {
            Refusal::new(Conflict, "transcript_sequence", None)
                .retry(RetryAdvice::RefreshAndNewRequest)
        }
        BatchRefusal::Unauthorized(_) => Refusal::new(PermissionDenied, "session_writer", None),
        // The same batch identity with another payload: the contract's conflict, like a reused
        // request key with a different intent.
        BatchRefusal::PayloadChanged => Refusal::new(Conflict, "transcript_batch", None)
            .retry(RetryAdvice::RefreshAndNewRequest),
        BatchRefusal::UnresolvedToolCalls => Refusal::new(Conflict, "unresolved_tool_calls", None)
            .retry(RetryAdvice::AfterBlockerClears),
        BatchRefusal::UnresolvedToolOperations => {
            Refusal::new(Conflict, "unresolved_tool_operations", None)
                .retry(RetryAdvice::AfterBlockerClears)
        }
        _ => Refusal::new(InvalidArgument, "transcript_batch", None),
    }
}

// ---------------------------------------------------------------------------------------------
// The service

pub struct SessionService {
    ids: Arc<dyn IdSource>,
    /// Records the view audit of served native material (its own small unit of work).
    audit: Arc<dyn ApplicationStore>,
    /// The workspace coordinator agent a human's Home session is bound to, when configured.
    coordinator: Option<ActorId>,
    hosted: Option<Arc<dyn hosted::HostedAgentCatalog>>,
    /// Publishes host notice texts (`sessions.append_screen_context`), when composed.
    artifacts: Option<Arc<crate::services::artifacts::ArtifactService>>,
}

/// History kind of a transcript read that served restricted native material.
pub const NATIVE_VIEWED: &str = "NativeMaterialViewed";
/// Fault target kind of a session command from a principal that may not act on the session.
pub const SESSION_PRINCIPAL: &str = "session_principal";

impl SessionService {
    pub fn new(ids: Arc<dyn IdSource>, audit: Arc<dyn ApplicationStore>) -> Self {
        Self {
            ids,
            audit,
            coordinator: None,
            hosted: None,
            artifacts: None,
        }
    }
    /// Publishes host notice texts through `artifacts` (`sessions.append_screen_context`).
    pub fn with_artifacts(
        mut self,
        artifacts: Arc<crate::services::artifacts::ArtifactService>,
    ) -> Self {
        self.artifacts = Some(artifacts);
        self
    }
    /// Binds every Home (workspace, no work root) session a human starts to `coordinator`, the
    /// agent that conducts it, so the host runtime may append its turns.
    pub fn with_coordinator(mut self, coordinator: ActorId) -> Self {
        self.coordinator = Some(coordinator);
        self
    }
    pub fn with_hosted_agents(
        mut self,
        catalog: Option<Arc<dyn hosted::HostedAgentCatalog>>,
    ) -> Self {
        self.hosted = catalog;
        self
    }
    fn correlation(&self) -> CorrelationId {
        CorrelationId(self.ids.next_id(IdKind::Correlation))
    }

    /// Who may message or end a session: the user (a human principal, by human ingress), or its
    /// own agent or creator — and an agent only from an invocation bound to that session. A
    /// public message never changes its actor or role; it is attributed to its principal.
    fn may_act(
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        session: &StoredSession,
    ) -> Result<(), Failure> {
        let denied = || {
            Failure::from(Refusal::new(
                DomainErrorCode::PermissionDenied,
                SESSION_PRINCIPAL,
                Some(session.id.clone()),
            ))
        };
        let principal = ctx.principal();
        let registered = tx.actors().actor_kind(principal)?;
        if registered != Some(ctx.principal_kind()) {
            return Err(denied());
        }
        if ctx.principal_kind() == PrincipalKind::Human {
            return Ok(());
        }
        if principal != &session.agent_id && principal != &session.created_by {
            return Err(denied());
        }
        if ctx.principal_kind() == PrincipalKind::Agent && ctx.session_id() != Some(&session.id) {
            return Err(denied());
        }
        Ok(())
    }

    /// Records one attributed `NativeMaterialViewed` event for a transcript page that serves
    /// native items, in its own unit of work (a read never writes through its snapshot).
    fn audit_native_view(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        session: &StoredSession,
        sequences: Vec<i64>,
    ) -> Result<(), Failure> {
        let (ctx, s) = (ctx.clone(), session.clone());
        let query_id = query.query_id().0.as_str().to_owned();
        run_write(&*self.audit, WriteOptions::observed(), move |tx| {
            if &tx.store().store_id != ctx.store_id() {
                return Err(StorageError::ScopeDenied);
            }
            session_event(
                tx,
                &ctx,
                &s,
                NATIVE_VIEWED,
                json!({"sequences": sequences, "queryId": query_id}),
            )
            .map(|_| ())
        })?;
        Ok(())
    }

    /// Whether the invocation may receive the session's restricted native material: its creator,
    /// its agent or the host.
    fn native_owner(ctx: &InvocationContext, session: &StoredSession) -> bool {
        ctx.principal_kind() == PrincipalKind::Host
            || ctx.principal() == &session.created_by
            || ctx.principal() == &session.agent_id
    }

    fn start(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        input: &ops::StartInput,
    ) -> Result<DomainDecision, Failure> {
        let project = match &input.scope {
            DataScope::Workspace => None,
            DataScope::Project { project_id } => {
                require_project(ctx, project_id)?;
                if !tx.artifacts().project_exists(project_id)? {
                    return Err(not_found("project", &project_id.0).into());
                }
                Some(project_id.clone())
            }
        };
        if project.is_none() && ctx.project_id().is_some() {
            // A project-bound invocation cannot open a workspace (Home) session.
            return Err(Refusal::new(DomainErrorCode::PermissionDenied, "scope", None).into());
        }
        if let Some(root) = &input.root_id {
            let Some(project) = &project else {
                // A work session belongs to its root's project; name that project's scope.
                return Err(Refusal::new(DomainErrorCode::InvalidArgument, "scope", None).into());
            };
            match tx.sessions().work_root(root)? {
                Some(w) if &w.project_id == project => {}
                _ => return Err(not_found("root", &root.0).into()),
            }
        }
        // A human's Home session is conducted by the workspace coordinator; any other session by
        // the principal that started it (assignment sessions are bound by their own item).
        let agent_id = if let Some(selection) = &input.hosted_agent {
            let project = project
                .as_ref()
                .filter(|_| input.root_id.is_none() && ctx.principal_kind() == PrincipalKind::Human)
                .ok_or_else(|| {
                    Refusal::new(DomainErrorCode::PermissionDenied, "hosted_chat_scope", None)
                })?;
            if !tx
                .projects()
                .project(project)?
                .is_some_and(|p| p.lifecycle == crate::ports::storage::ACTIVE)
            {
                return Err(Refusal::new(
                    DomainErrorCode::PermissionDenied,
                    "hosted_chat_project",
                    None,
                )
                .into());
            }
            hosted::require_offer(
                self.hosted.as_deref(),
                project,
                hosted::HostedAgentPurpose::Chat,
                selection,
            )?;
            let actor = ActorId(tx.new_id(IdKind::Link));
            tx.actors()
                .register(&actor, PrincipalKind::Agent, "hosted project chat")?;
            actor
        } else {
            match &self.coordinator {
                Some(c)
                    if ctx.principal_kind() == PrincipalKind::Human
                        && input.root_id.is_none()
                        && project.is_none() =>
                {
                    if tx.actors().actor_kind(c)? != Some(PrincipalKind::Agent) {
                        return Err(not_found("coordinator", &c.0).into());
                    }
                    c.clone()
                }
                _ => ctx.principal().clone(),
            }
        };
        let now = tx.now_ms();
        let session = StoredSession {
            id: tx.new_id(IdKind::Session),
            conversation_id: tx.new_id(IdKind::Conversation),
            agent_id,
            project_id: project,
            root_id: input.root_id.clone(),
            title: input.title.0.clone(),
            context_epoch: 0,
            revision: 1,
            created_by: ctx.principal().clone(),
            created_at_ms: now,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        };
        tx.sessions().insert_session(&session)?;
        if let Some(selection) = &input.hosted_agent {
            tx.sessions().bind_hosted_agent(&session.id, selection)?;
        }
        if session.project_id.is_some() {
            crate::services::agents::retained::handover_direct(tx, &session.id)?;
        }
        let event = session_event(
            tx,
            ctx,
            &session,
            "SessionStarted",
            json!({"title": session.title, "conversationId": session.conversation_id.as_str(),
                "agentId": session.agent_id.0.as_str()}),
        )?;
        session_link(
            tx,
            ctx,
            &session,
            "session",
            None,
            event,
            format!("Session \"{}\" started", session.title),
        )?;
        Ok(DomainDecision::Applied {
            result: OperationResult::SessionsStart {
                value: session_record(&session, None),
            },
        })
    }

    fn end(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        input: &ops::EndInput,
    ) -> Result<DomainDecision, Failure> {
        let mut session = project_session(tx.sessions(), ctx, &input.session_id)?;
        Self::may_act(tx, ctx, &session)?;
        if input.expected_revision.get() != session.revision {
            return Err(StorageError::conflict(
                RevisionDimension::Work,
                "session",
                session.id.clone(),
                input.expected_revision.clone(),
                rev(session.revision),
            )
            .into());
        }
        if session.closed() {
            return Ok(DomainDecision::NoChange {
                result: OperationResult::SessionsEnd {
                    value: record_from(tx.sessions(), &session)?,
                },
            });
        }
        // A provider call may already be executing an external effect. Keep the session open
        // until its one initial response is durable, so the result writer cannot lose custody
        // to a concurrent close after the effect commits.
        if !tx.sessions().pending_calls(&session.id, 1)?.is_empty() {
            return Err(append_refusal(&BatchRefusal::UnresolvedToolCalls).into());
        }
        // A linked operation can settle after its initial provider response. Keep the writer
        // open until the terminal journal revision is a separate durable transcript fact.
        let linked = tx.sessions().linked_operations(&session.id, 500)?;
        if linked.len() == 500 {
            return Err(StorageError::InvalidRecord(
                "linked tool operations exceed session close scan bound".into(),
            )
            .into());
        }
        let mut expected = std::collections::HashMap::new();
        let mut first_response = session.next_sequence;
        for call in linked {
            let Some(operation_id) = call.operation_id else {
                continue;
            };
            first_response = first_response.min(call.response_sequence.ok_or_else(|| {
                StorageError::InvalidRecord("linked operation lacks initial response".into())
            })?);
            let operation = tx
                .operations()
                .operation(&operation_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if !crate::ports::storage::is_terminal(operation.state) {
                return Err(append_refusal(&BatchRefusal::UnresolvedToolOperations).into());
            }
            expected.insert(operation_id, operation.revision);
        }
        if !expected.is_empty() {
            let mut observed = std::collections::HashMap::new();
            let mut position = first_response;
            while position < session.last_durable_sequence() {
                let page = tx.sessions().entries(&session.id, position, 500)?;
                if page.is_empty() {
                    return Err(StorageError::InvalidRecord("session transcript gap".into()).into());
                }
                for entry in page {
                    if entry.sequence != position + 1 {
                        return Err(
                            StorageError::InvalidRecord("session transcript gap".into()).into()
                        );
                    }
                    position = entry.sequence;
                    if entry.kind != "OperationUpdate" {
                        continue;
                    }
                    let TranscriptBody::OperationUpdate {
                        operation_id,
                        revision,
                        ..
                    } = serde_json::from_value(entry.body)
                        .map_err(|error| StorageError::InvalidRecord(error.to_string()))?
                    else {
                        return Err(StorageError::InvalidRecord(
                            "operation update entry kind mismatch".into(),
                        )
                        .into());
                    };
                    observed.insert(operation_id, revision.get());
                }
            }
            if expected
                .iter()
                .any(|(operation_id, revision)| observed.get(operation_id) != Some(revision))
            {
                return Err(append_refusal(&BatchRefusal::UnresolvedToolOperations).into());
            }
        }
        let pending = 0;
        session.closed_at_ms = Some(tx.now_ms());
        session.closed_by = Some(ctx.principal().clone());
        session.revision += 1;
        tx.sessions().update_session(&session)?;
        // Ending a session frees its resource leases (CodeGraph `end_session` releases holds).
        crate::services::resources::end_session_leases(tx, ctx.principal(), &session.id)?;
        let event = session_event(
            tx,
            ctx,
            &session,
            "SessionEnded",
            json!({"lastSequence": session.last_durable_sequence(), "pendingCalls": pending}),
        )?;
        let parent = transcript::session_link(tx, &session.id)?;
        session_link(
            tx,
            ctx,
            &session,
            "session_end",
            parent,
            event,
            format!(
                "Session \"{}\" ended at transcript {} ({pending} calls without a response)",
                session.title,
                session.last_durable_sequence()
            ),
        )?;
        Ok(DomainDecision::Applied {
            result: OperationResult::SessionsEnd {
                value: record_from(tx.sessions(), &session)?,
            },
        })
    }

    fn append_message(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        input: &SessionCommandRequest,
        command: &AdmittedCommand,
    ) -> Result<(DomainDecision, Option<crate::protocol::OperationId>), Failure> {
        let revision = command.schema_revision().0;
        let session = project_session(tx.sessions(), ctx, &input.session_id)?;
        Self::may_act(tx, ctx, &session)?;
        let reply_options =
            input.reply_output_schema.is_some() || input.reply_thinking_off_model.is_some();
        if reply_options {
            let received = ctx
                .home_reply_options_epoch(command.identity().request_key(), command.fingerprint())
                .ok_or(StorageError::ScopeDenied)?;
            if !received.quiet_through(&crate::services::desktop::ControlEpoch::read(
                tx.resources(),
            )?) || ctx.principal_kind() != PrincipalKind::Human
                || ctx.ingress_namespace().as_str() != "desktop-ui"
                || ctx.principal() != &session.created_by
                || session.project_id.is_some()
                || session.root_id.is_some()
                || tx.sessions().hosted_agent(&session.id)?.is_some()
            {
                return Err(StorageError::ScopeDenied.into());
            }
            if input
                .reply_output_schema
                .as_ref()
                .is_some_and(|schema| schema != &crate::providers::chat_reply::reference())
            {
                return Err(Refusal::new(
                    DomainErrorCode::InvalidArgument,
                    "workspace_reply_schema",
                    Some(session.id),
                )
                .into());
            }
            if let Some(model) = &input.reply_thinking_off_model
                && !input.reply_route.as_ref().is_some_and(|route| {
                    matches!(&route.intent, crate::protocol::records::RouteIntent::Model { model_id } if model_id == model)
                })
            {
                return Err(Refusal::new(
                    DomainErrorCode::InvalidArgument,
                    "workspace_reply_thinking_model",
                    Some(session.id),
                ).into());
            }
        }
        if input.reply_route.is_some()
            && (ctx.principal_kind() != PrincipalKind::Human
                || ctx.principal() != &session.created_by
                || session.project_id.is_some()
                || session.root_id.is_some())
        {
            return Err(Refusal::new(
                DomainErrorCode::PermissionDenied,
                "workspace_reply_route",
                Some(session.id),
            )
            .into());
        }
        if session.closed() {
            return Err(Refusal::new(
                DomainErrorCode::Conflict,
                SESSION_CLOSED,
                Some(session.id.clone()),
            )
            .into());
        }
        if revision >= INTERACTIVE_SESSION_REVISION
            && ctx.principal_kind() == PrincipalKind::Human
            && !assignment_accepts_input(tx.runs(), &session)?
        {
            return Err(Refusal::new(
                DomainErrorCode::Conflict,
                "assignment_retired",
                Some(session.id.clone()),
            )
            .into());
        }
        if input.expected_session_revision.get() != session.revision {
            return Err(StorageError::conflict(
                RevisionDimension::Work,
                "session",
                session.id.clone(),
                input.expected_session_revision.clone(),
                rev(session.revision),
            )
            .into());
        }
        let hosted_chat = if let Some(project) = &session.project_id
            && session.root_id.is_none()
            && let Some(selection) = tx.sessions().hosted_agent(&session.id)?
        {
            if ctx.principal_kind() != PrincipalKind::Human
                || ctx.principal() != &session.created_by
            {
                return Err(Refusal::new(
                    DomainErrorCode::PermissionDenied,
                    "hosted_chat_owner",
                    None,
                )
                .into());
            }
            if matches!(selection, HostedAgentSelection::Antigravity { .. })
                && let Some(text) = input.content.iter().find_map(|part| match part {
                    crate::protocol::provider::UserContent::Text { text } => Some(text),
                    _ => None,
                })
                && match hosted::chat_slash_command(text) {
                    Ok(None) => false,
                    Ok(Some(command)) => !self.hosted.as_deref().is_some_and(|catalog| {
                        catalog
                            .chat_commands(project, &selection)
                            .iter()
                            .any(|name| name == command)
                    }),
                    Err(_) => true,
                }
            {
                return Err(Refusal::new(
                    DomainErrorCode::UnsupportedCapability,
                    "antigravity_slash_command",
                    None,
                )
                .into());
            }
            let attachments = input.content.iter().filter_map(|part| match part {
                crate::protocol::provider::UserContent::Attachment { artifact } => Some(artifact),
                _ => None,
            });
            let retained = tx.sessions().hosted_native_session(&session.id)?;
            let attachment_capabilities =
                self.hosted
                    .as_deref()
                    .map_or_else(Default::default, |catalog| {
                        catalog.chat_attachment_capabilities(
                            project,
                            &selection,
                            &session.id,
                            retained.as_ref(),
                        )
                    });
            if !hosted::accepts_chat_attachments(
                &selection,
                attachment_capabilities,
                attachments.clone(),
            ) {
                return Err(Refusal::new(
                    DomainErrorCode::UnsupportedCapability,
                    "hosted_chat_attachment",
                    None,
                )
                .into());
            }
            for reference in attachments {
                if !tx
                    .artifacts()
                    .artifact(&reference.artifact_id)?
                    .is_some_and(|artifact| artifact.scope.project() == Some(project))
                {
                    return Err(Refusal::new(
                        DomainErrorCode::PermissionDenied,
                        "hosted_chat_attachment_scope",
                        None,
                    )
                    .into());
                }
            }
            if tx.sessions().latest_hosted_turn(&session.id)?
                == Some(crate::ports::storage::HostedTurnState::Unresolved)
            {
                return Err(Refusal::new(
                    DomainErrorCode::Conflict,
                    "hosted_turn_unresolved",
                    Some(session.id.clone()),
                )
                .into());
            }
            if matches!(selection, HostedAgentSelection::Antigravity { .. })
                && let Some(retained) = retained
                && !self
                    .hosted
                    .as_deref()
                    .is_some_and(|catalog| catalog.can_continue(project, &session.id, &retained))
            {
                return Err(Refusal::new(
                    DomainErrorCode::UnsupportedCapability,
                    "antigravity_fresh_session_required",
                    Some(session.id.clone()),
                )
                .into());
            }
            hosted::require_offer(
                self.hosted.as_deref(),
                project,
                hosted::HostedAgentPurpose::Chat,
                &selection,
            )?;
            true
        } else {
            false
        };
        let sequence = session.next_sequence;
        let batch_id = tx.new_id(IdKind::TranscriptBatch);
        let entry_id = tx.new_id(IdKind::TranscriptEntry);
        let batch = turn::batch_of(
            &session.id,
            batch_id,
            session.context_epoch,
            session.next_sequence,
            vec![TranscriptBody::UserMessage {
                content: input.content.clone(),
            }],
            || entry_id.clone(),
        );
        let actor = ctx.principal().clone();
        match transcript::append_session_batch(
            tx,
            ctx,
            &actor,
            &SessionBatch::entries(batch),
            AppendPath::UserMessage,
        )? {
            BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_) => {}
            BatchOutcome::Refused(r) => return Err(append_refusal(&r).into()),
        }
        let mut session = tx
            .sessions()
            .session(&session.id)?
            .ok_or_else(|| StorageError::InvalidRecord("session vanished".into()))?;
        let operation_id = if hosted_chat {
            Some(workspace_reply::record(
                tx,
                ctx,
                &session,
                entry_id,
                sequence,
                None,
                (None, None),
            )?)
        } else if let Some(coordinator) = self.coordinator.as_ref()
            && workspace_reply::prepare(tx, ctx, &session, coordinator)?
        {
            session.agent_id = coordinator.clone();
            Some(workspace_reply::record(
                tx,
                ctx,
                &session,
                entry_id,
                sequence,
                input.reply_route.clone(),
                (
                    input.reply_output_schema.clone(),
                    input.reply_thinking_off_model.clone(),
                ),
            )?)
        } else if reply_options {
            // The message and its requested reply are one durable operation.
            return Err(StorageError::ScopeDenied.into());
        } else {
            None
        };
        Ok((
            DomainDecision::Applied {
                result: OperationResult::SessionsAppendMessage {
                    value: record_from(tx.sessions(), &session)?,
                },
            },
            operation_id,
        ))
    }

    fn list(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        input: &ops::ListInput,
    ) -> Result<OperationResult, Failure> {
        let read = snapshot.sessions();
        let scope = match &input.scope {
            DataScope::Project { project_id } => {
                require_project(ctx, project_id)?;
                if !snapshot.artifacts().project_exists(project_id)? {
                    return Err(not_found("project", &project_id.0).into());
                }
                SessionScope::Project(project_id.clone())
            }
            // Workspace scope is the Home sessions; a project-bound invocation has none.
            DataScope::Workspace => match ctx.project_id() {
                Some(_) => {
                    return Err(
                        Refusal::new(DomainErrorCode::PermissionDenied, "scope", None).into(),
                    );
                }
                None => SessionScope::Workspace,
            },
        };
        let scope = match bound_agent_session(read, ctx)? {
            Some(own) => match (&scope, &own.project_id) {
                (SessionScope::Project(requested), Some(project)) if requested == project => {
                    match own.root_id {
                        Some(root) => SessionScope::Root(project.clone(), root),
                        None => SessionScope::One(own.id),
                    }
                }
                (SessionScope::Workspace, None) => SessionScope::One(own.id),
                _ => {
                    return Err(
                        Refusal::new(DomainErrorCode::PermissionDenied, "scope", None).into(),
                    );
                }
            },
            None => scope,
        };
        let scope_part = match &scope {
            SessionScope::All => "all".to_owned(),
            SessionScope::Project(p) => format!("project:{}", p.0.as_str()),
            SessionScope::Workspace => "workspace".to_owned(),
            SessionScope::Root(p, r) => format!("project:{}:root:{}", p.0.as_str(), r.0.as_str()),
            SessionScope::One(id) => format!("session:{}", id.as_str()),
            SessionScope::HostedChat(..) => unreachable!("hosted chat is a host-only scope"),
        };
        let closed_part = format!("{:?}", input.closed);
        let binding = CursorBinding::new(ctx, "sessions.list", &[&scope_part, &closed_part], 1);
        let rows = cursor::page(
            &binding,
            &input.page,
            |after, n| {
                let after = after
                    .map(|position| {
                        let (t, id) = position
                            .split_once(':')
                            .ok_or(StorageError::CursorExpired)?;
                        Ok::<_, StorageError>(SessionPosition {
                            created_at_ms: t.parse().map_err(|_| StorageError::CursorExpired)?,
                            id: Id::new(id).map_err(|_| StorageError::CursorExpired)?,
                        })
                    })
                    .transpose()?;
                read.sessions(&scope, input.closed, after.as_ref(), n)
            },
            |s| format!("{}:{}", s.created_at_ms, s.id.as_str()),
        )?;
        Ok(OperationResult::SessionsList {
            value: rows.try_into_page(|s| record_from(read, &s))?,
        })
    }

    fn transcript(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        input: &SessionQueryRequest,
    ) -> Result<OperationResult, Failure> {
        let read = snapshot.sessions();
        let session = visible_session(read, ctx, &input.session_id)?;
        let binding = CursorBinding::new(ctx, "sessions.transcript", &[session.id.as_str()], 1);
        let after = match &input.after {
            None => 0,
            Some(c) => binding
                .decode(c)?
                .parse::<i64>()
                .map_err(|_| StorageError::CursorExpired)?,
        };
        if after > session.last_durable_sequence() {
            return Err(StorageError::CursorExpired.into());
        }
        let rows = read.entries(&session.id, after, input.limit)?;
        let owner = Self::native_owner(ctx, &session);
        let mut entries = Vec::with_capacity(rows.len());
        let mut native = Vec::new();
        for e in &rows {
            // Provider-native continuation items are restricted transport material: only the
            // session's creator, its agent and the host receive their references. Everyone
            // else gets the transcript without them (a sequence gap, never altered content).
            let native_item = e.kind == "NativeItem";
            if native_item && !owner {
                continue;
            }
            let body: TranscriptBody = serde_json::from_value(e.body.clone())
                .map_err(|_| StorageError::IncompatibleSchema("stored transcript entry".into()))?;
            if !body.supports_endpoint_revision(query.shape_revision().0) {
                continue;
            }
            if native_item {
                native.push(e.sequence);
            }
            entries.push(TranscriptEntry {
                entry_id: e.entry_id.clone(),
                sequence: rev(e.sequence),
                body,
            });
        }
        if !native.is_empty() {
            // Every view of native material is audited before it is served; a view that cannot
            // be recorded is not served.
            self.audit_native_view(ctx, query, &session, native)?;
        }
        let last = rows.last().map_or(after, |e| e.sequence);
        let page = TranscriptPage {
            protocol: Protocol::Draft1,
            query_id: query.query_id().clone(),
            stamp: snapshot
                .stamp()
                .read_stamp(ctx.policy_revision().clone(), rev(1)),
            session_id: session.id.clone(),
            entries,
            // A continuation even at the tail, so a view polls without replaying the transcript.
            next_cursor: binding.encode(&last.to_string()),
            has_more: last < session.last_durable_sequence(),
        };
        Ok(OperationResult::SessionsTranscript { value: page })
    }

    /// Recorded sources of the session's current epoch as wire context sources; omitted and
    /// truncated sources keep that disposition in their kind (`<kind>:omitted`).
    fn recorded_sources(
        read: &dyn crate::ports::storage::SessionRead,
        session: &StoredSession,
        after: i64,
        limit: u16,
    ) -> Result<Vec<(i64, ContextSource)>, Failure> {
        let mut out = Vec::new();
        for s in read.context_sources(&session.id, session.context_epoch, after, limit)? {
            let artifact = s
                .artifact
                .map(serde_json::from_value::<ArtifactRef>)
                .transpose()
                .map_err(|_| StorageError::IncompatibleSchema("stored context source".into()))?;
            let kind = match s.disposition.as_str() {
                "Included" => s.kind.clone(),
                other => format!("{}:{}", s.kind, other.to_ascii_lowercase()),
            };
            out.push((
                s.ordinal,
                ContextSource {
                    id: s.source_id,
                    kind: label(&kind, "source"),
                    source_revision: rev(s.source_revision),
                    artifact,
                    token_estimate: counter(s.token_estimate),
                },
            ));
        }
        Ok(out)
    }

    fn current_epoch(session: &StoredSession, expected: &Counter) -> Result<(), Failure> {
        if expected.get() != session.context_epoch {
            return Err(Refusal::new(
                DomainErrorCode::SourceChanged,
                EPOCH_CHANGED,
                Some(session.id.clone()),
            )
            .retry(RetryAdvice::RefreshAndNewRequest)
            .into());
        }
        Ok(())
    }

    fn sources_binding(ctx: &InvocationContext, session: &StoredSession) -> CursorBinding {
        let epoch = session.context_epoch.to_string();
        CursorBinding::new(
            ctx,
            "sessions.context_sources",
            &[session.id.as_str(), &epoch],
            1,
        )
    }

    /// The bounded briefing of the session's next request (CONTEXT-01/02): its work item, the
    /// current epoch's immutable snapshot, the latest checkpoint (handover state), calls still
    /// waiting for a response, operations its responses wait on, the rules of the paths it names,
    /// then the sources recorded for the epoch in recording order — at most [`BRIEFING_LIMIT`]. When recorded sources remain,
    /// the page continues through `sessions.context_sources` with the returned cursor.
    ///
    /// Schema revision 2 (the retained `get_briefing` arguments):
    /// - `item` adds that work item (`focus:<kind>`) right after the session's own work item. It
    ///   must be visible to the invocation and belong to the session's project (any visible
    ///   project for a workspace session); otherwise it is `NotFound`, like any other work item
    ///   outside the scope. Naming the session's own work item adds nothing.
    /// - `paths` (1-128 distinct repository-relative paths) add the path knowledge of the
    ///   briefing: each effective rule (lesson) of the session's project and of the workspace
    ///   whose applicability names a path related to one of them (`rule`), right after the
    ///   operations, newest first. Two paths are related when they are the same or one lies
    ///   beneath the other, compared by whole segments with `/` and `\` both separating (no
    ///   globs: a stored path is literal). A rule naming no path is not path knowledge and is
    ///   never added; without `paths` no rule is added. A rule's estimate covers its text.
    ///   A rule restricted to repositories is added only when one of them is a repository the
    ///   session captured at creation (its work item's); a rule naming no repository applies to
    ///   any. A session with no captured repository gets only the unrestricted rules. The
    ///   briefing knows no activity, tool or harness, so those restrictions are not checked.
    /// - `budgetTokens` caps the briefing's estimated size: the sum of its sources'
    ///   `tokenEstimate`s (the attributed estimate of the material each source names: 4 bytes
    ///   per token, rounded up, over the artifact length or work title; 0 for the references to
    ///   calls and operations, whose material is not inlined). The briefing is the longest prefix
    ///   of the order above whose sum fits; a source that does not fit ends it. When recorded
    ///   sources were left out, the cursor continues them through `sessions.context_sources`
    ///   (from the first one left out); the fixed sources a budget leaves out are re-served by a
    ///   briefing with a larger budget. No inference is involved.
    fn briefing(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        input: &ops::BriefingInput,
    ) -> Result<OperationResult, Failure> {
        let read = snapshot.sessions();
        let session = visible_session(read, ctx, &input.session_id)?;
        Self::current_epoch(&session, &input.expected_context_epoch)?;
        let mut items: Vec<ContextSource> = Vec::new();
        if let Some(root) = &session.root_id
            && let Some(w) = read.work_root(root)?
        {
            items.push(ContextSource {
                id: w.id.0.clone(),
                kind: label(&format!("work:{}", w.kind), "work"),
                source_revision: rev(w.revision),
                artifact: None,
                token_estimate: counter(token_estimate(w.title.len() as i64)),
            });
        }
        if let Some(item) = &input.item
            && session.root_id.as_ref() != Some(item)
        {
            let w = visible_root(read, ctx, item)?;
            if session
                .project_id
                .as_ref()
                .is_some_and(|p| *p != w.project_id)
            {
                return Err(not_found("root", &item.0).into());
            }
            items.push(ContextSource {
                id: w.id.0.clone(),
                kind: label(&format!("focus:{}", w.kind), "focus"),
                source_revision: rev(w.revision),
                artifact: None,
                token_estimate: counter(token_estimate(w.title.len() as i64)),
            });
        }
        let artifact_source =
            |id: String, kind: &str, revision: i64, a: ArtifactRef| ContextSource {
                id: Id::new(id).expect("derived source id"),
                kind: label(kind, "source"),
                source_revision: rev(revision),
                token_estimate: counter(token_estimate(a.byte_length.get())),
                artifact: Some(a),
            };
        if session.context_epoch > 0
            && let Some(e) = read.epoch(&session.id, session.context_epoch)?
        {
            let a: ArtifactRef = serde_json::from_value(e.context)
                .map_err(|_| StorageError::IncompatibleSchema("stored epoch".into()))?;
            items.push(artifact_source(
                format!("context-epoch-{}", e.epoch),
                "context_epoch",
                e.epoch,
                a,
            ));
        }
        if let Some(c) = read.latest_checkpoint(&session.id)? {
            let a: ArtifactRef = serde_json::from_value(c.artifact)
                .map_err(|_| StorageError::IncompatibleSchema("stored checkpoint".into()))?;
            items.push(artifact_source(
                format!("checkpoint-{}", c.sequence),
                "checkpoint",
                c.sequence,
                a,
            ));
        }
        for call in read.pending_calls(&session.id, BRIEFING_OPEN_ITEMS)? {
            items.push(ContextSource {
                id: Id::new(format!("call-{}", call.call_sequence)).expect("derived source id"),
                kind: label(
                    &format!("pending_call:{}", call.capability_id),
                    "pending_call",
                ),
                source_revision: rev(call.call_sequence),
                artifact: None,
                token_estimate: counter(0),
            });
        }
        for call in read.linked_operations(&session.id, BRIEFING_OPEN_ITEMS)? {
            let Some(op) = call.operation_id else {
                continue;
            };
            let Some(record) = snapshot.operations().operation(&op)? else {
                continue;
            };
            // Only operations of the session's own scope (never another project's).
            let in_scope = match &record.root_id {
                Some(r) => read
                    .work_root(r)?
                    .is_some_and(|w| session.project_id.as_ref() == Some(&w.project_id)),
                None => session.project_id.is_none(),
            };
            if !in_scope || crate::ports::storage::is_terminal(record.state) {
                continue;
            }
            items.push(ContextSource {
                id: op.0.clone(),
                kind: label(
                    &format!("operation:{}", call.outcome.as_deref().unwrap_or("Waiting")),
                    "operation",
                ),
                source_revision: rev(record.revision),
                artifact: None,
                token_estimate: counter(0),
            });
        }
        if let Some(paths) = &input.paths {
            // The repositories the session captured at creation (its work's; none without work).
            let repositories = read.session_repository_scope(&session.id)?;
            for rule in rules_for(snapshot, session.project_id.as_ref(), None)? {
                let scoped = rule.lesson.as_ref().is_some_and(|l| {
                    let a = &l.applicability;
                    applies_to_repositories(a, &repositories)
                        && a.paths
                            .0
                            .iter()
                            .any(|scope| paths.0.iter().any(|p| related_paths(&scope.0, &p.0)))
                });
                if !scoped {
                    continue;
                }
                let text = rule.value.as_ref().map_or(0, |v| v.0.len());
                items.push(ContextSource {
                    id: rule.id,
                    kind: label("rule", "rule"),
                    source_revision: rule.revision,
                    artifact: None,
                    token_estimate: counter(token_estimate(text as i64)),
                });
            }
        }
        items.truncate(BRIEFING_LIMIT);
        // The budget keeps the longest prefix whose estimated size fits (revision 2).
        let budget = input.budget_tokens.as_ref().map(|b| i64::from(b.get()));
        let mut spent: i64 = 0;
        let fits = |spent: &mut i64, s: &ContextSource| match budget {
            None => true,
            Some(b) => {
                *spent = spent.saturating_add(s.token_estimate.get());
                *spent <= b
            }
        };
        if let Some(cut) = items.iter().position(|s| !fits(&mut spent, s)) {
            items.truncate(cut);
            let next_cursor = (!Self::recorded_sources(read, &session, 0, 1)?.is_empty())
                .then(|| BoundedText(Self::sources_binding(ctx, &session).encode("0")));
            return Ok(OperationResult::SessionsBriefing {
                value: Page {
                    items: BoundedList(items),
                    has_more: next_cursor.is_some(),
                    next_cursor,
                },
            });
        }
        let room = BRIEFING_LIMIT - items.len();
        let mut next_cursor = None;
        if room > 0 {
            let recorded = Self::recorded_sources(read, &session, 0, room as u16 + 1)?;
            let more = recorded.len() > room;
            let mut taken: Vec<_> = recorded.into_iter().take(room).collect();
            let within = taken
                .iter()
                .position(|(_, s)| !fits(&mut spent, s))
                .unwrap_or(taken.len());
            // Sources the budget leaves out continue after the last one included.
            let cut = within < taken.len();
            taken.truncate(within);
            if more || cut {
                let after = taken.last().map_or(0, |(ordinal, _)| *ordinal);
                next_cursor = Some(BoundedText(
                    Self::sources_binding(ctx, &session).encode(&after.to_string()),
                ));
            }
            items.extend(taken.into_iter().map(|(_, s)| s));
        } else if !Self::recorded_sources(read, &session, 0, 1)?.is_empty() {
            next_cursor = Some(BoundedText(
                Self::sources_binding(ctx, &session).encode("0"),
            ));
        }
        Ok(OperationResult::SessionsBriefing {
            value: Page {
                items: BoundedList(items),
                has_more: next_cursor.is_some(),
                next_cursor,
            },
        })
    }

    fn context_sources(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        input: &ops::ContextSourcesInput,
    ) -> Result<OperationResult, Failure> {
        let read = snapshot.sessions();
        let session = visible_session(read, ctx, &input.session_id)?;
        Self::current_epoch(&session, &input.expected_context_epoch)?;
        let binding = Self::sources_binding(ctx, &session);
        let rows = cursor::page(
            &binding,
            &input.page,
            |after, n| {
                let after = after.map_or(Ok(0), |a| {
                    a.parse::<i64>().map_err(|_| StorageError::CursorExpired)
                })?;
                Self::recorded_sources(read, &session, after, n)
            },
            |(ordinal, _)| ordinal.to_string(),
        )?;
        Ok(OperationResult::SessionsContextSources {
            value: rows.try_into_page(|(_, s)| Ok::<_, StorageError>(s))?,
        })
    }
}

impl QueryHandler for SessionService {
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        snapshot: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let OperationInput::Sessions(input) = query.input() else {
            return Err(
                Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None)
                    .fault(self.correlation()),
            );
        };
        let answered = match input {
            ops::Input::List(i) => self.list(snapshot, ctx, i),
            ops::Input::Get(i) => visible_session(snapshot.sessions(), ctx, &i.session_id)
                .and_then(|s| {
                    let mut value = record_from(snapshot.sessions(), &s)?;
                    if query.schema_revision().0 >= INTERACTIVE_SESSION_REVISION {
                        let workspace_owner = s.project_id.is_some()
                            || ctx.principal_kind() != PrincipalKind::Human
                            || ctx.principal() == &s.created_by;
                        value.accepts_input = Some(
                            !s.closed()
                                && workspace_owner
                                && assignment_accepts_input(snapshot.runs(), &s)?
                                && !transcript::isolated_plan_review(
                                    snapshot.authority(),
                                    &s.agent_id,
                                )?,
                        );
                    }
                    Ok(OperationResult::SessionsGet { value })
                }),
            ops::Input::Transcript(i) => self.transcript(snapshot, ctx, query, i),
            ops::Input::Briefing(i) => self.briefing(snapshot, ctx, i),
            ops::Input::ContextSources(i) => self.context_sources(snapshot, ctx, i),
            _ => {
                Err(Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None).into())
            }
        };
        let result = answered.map_err(|f| query_fault(f, "session", self.correlation()))?;
        Ok(QueryAnswer {
            stamp: snapshot
                .stamp()
                .read_stamp(ctx.policy_revision().clone(), rev(1)),
            result,
        })
    }
}

impl CommandHandler for SessionService {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        _env: &crate::ports::Preparation<'_>,
    ) -> Result<Option<crate::ports::Prepared>, StorageError> {
        match command.input() {
            OperationInput::Sessions(ops::Input::AppendScreenContext(i)) => {
                self.prepare_screen_context(ctx, i)
            }
            _ => Ok(None),
        }
    }
    fn settle(
        &self,
        _ctx: &InvocationContext,
        prepared: Option<&crate::ports::Prepared>,
        _reply: Option<&crate::protocol::results::DomainCommandReply>,
        env: &crate::ports::Preparation<'_>,
    ) {
        if let Some(prepared) = prepared {
            self.settle_screen_context(prepared, env);
        }
    }
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        let outcome = match command.input() {
            OperationInput::Sessions(ops::Input::Start(i)) => self.start(tx, ctx, i),
            OperationInput::Sessions(ops::Input::End(i)) => self.end(tx, ctx, i),
            OperationInput::Sessions(ops::Input::AppendScreenContext(i)) => {
                self.append_screen_context(tx, ctx, command, i)
            }
            OperationInput::Sessions(ops::Input::AppendMessage(i)) => {
                return match self.append_message(tx, ctx, i, command) {
                    Ok((decision, operation_id)) => Ok(Decided {
                        decision,
                        operation_id,
                    }),
                    Err(error) => decided(tx, Err(error)),
                };
            }
            _ => {
                Err(Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None).into())
            }
        };
        decided(tx, outcome)
    }
}
