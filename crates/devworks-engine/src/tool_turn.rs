//! Host-owned framing of provider tool arguments. A provider chooses arguments only; the
//! selected operation, mode, request identity and contract envelope come from the host.
mod guards;
use crate::runtime::{ReceiveStart, ReceiveWait};
use crate::turn_error::artifact_read_fault;
use crate::{providers::schemas::RegisteredSchemas, turn_engine::TurnEngine};
use devworks_core::services::approvals::ApprovalService;
use devworks_core::{
    admission::{self, Selection},
    authority::policy::{self, Verdict},
    context::{InvocationContext, PrincipalKind},
    fingerprint::sha256_hex,
    gateway::CommandOutcome,
    operations::{OperationInput, documents},
    ports::{Clock, IdKind, storage::*},
    protocol::{
        ActorId, AttemptId, CommandReply, Counter, Id, OperationId, OperationState, RetryAdvice,
        Revision, StoreId,
        data::Citation,
        provider::{
            ArtifactRef, CompleteToolCall, NativeBinding, ToolCallKey, ToolOutcome, TranscriptBody,
        },
        records::ArtifactReadContent,
        results::{DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult},
        support::{DomainErrorCode, DomainFault},
    },
    providers::context::{ContentBlock, Message, MessageRole, ProviderContext, ResultBlock},
    registry::{Envelope, Mode, OperationDescriptor, SchemaRevision},
    services::{
        artifacts::{ArtifactService, host::HostArtifactPublication, version_ref},
        documents::evidence::{
            CONTEXT_SOURCE_KIND, DocumentEvidence, DocumentSearchWitness, MEDIA_TYPE,
        },
        evals::skill_delivery::{RecordedSkillRead, SKILL_READ_FIELD, opened_skill},
        sessions::{
            transcript::{
                BatchOutcome, ContextSourceInput, SessionBatch, SessionWriter, SourceDisposition,
            },
            turn,
        },
    },
};
use guards::GuardedCall;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

/// One closed call recovered from the transcript. Its result may have completed before a
/// lower-ordinal sibling, but provider continuation must emit it in the recorded call order.
pub struct ResolvedToolCall {
    pub call: CompleteToolCall,
    pub outcome: ToolOutcome,
    pub response_sequence: i64,
}

pub(crate) struct TurnSource<'a> {
    pub session_id: &'a Id,
    pub attempt_id: &'a AttemptId,
    pub after_sequence: i64,
    pub has_tools: bool,
}

pub(crate) struct ContinuationMaterial {
    pub context: ProviderContext,
    pub observed_sequence: i64,
}

#[derive(Clone)]
pub(crate) struct ContextHeadFence {
    pub session_id: Id,
    pub epoch: i64,
    pub sequence: i64,
    pub head: Option<StoredProviderContextHead>,
    /// The cursor of the exact source artifact, when it is still the current head.
    pub input_sequence: Option<i64>,
    workspace_reply: bool,
}

impl ContextHeadFence {
    pub fn check(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        let session = tx
            .sessions()
            .session(&self.session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed()
            || session.context_epoch != self.epoch
            || (session.last_durable_sequence() != self.sequence
                && !(self.workspace_reply
                    && workspace_input_tail(tx.sessions(), &session, self.sequence, true)?))
            || tx.sessions().provider_context_head(&self.session_id)? != self.head
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}

/// Workspace messages queued after a frozen prompt need not be part of that prompt. A tail
/// with provider, tool or epoch changes still invalidates the shared head fence.
pub(crate) fn workspace_input_tail(
    sessions: &dyn devworks_core::ports::storage::SessionRead,
    session: &devworks_core::ports::storage::StoredSession,
    after: i64,
    allow_watchers: bool,
) -> Result<bool, StorageError> {
    if session.project_id.is_some() || session.root_id.is_some() {
        return Ok(false);
    }
    let length = session.last_durable_sequence().saturating_sub(after);
    if !(1..=500).contains(&length) {
        return Ok(false);
    }
    let entries = sessions.entries(&session.id, after, length as u16)?;
    Ok(entries.len() == length as usize
        && entries.iter().zip(after + 1..).all(|(entry, sequence)| {
            entry.sequence == sequence
                && entry.context_epoch == session.context_epoch
                && matches!(entry.kind.as_str(), "UserMessage" | "HostNotice")
                && (allow_watchers
                    || entry.kind != "HostNotice"
                    || !serde_json::from_value::<TranscriptBody>(entry.body.clone())
                        .is_ok_and(|body| crate::watch::is_notice(&body)))
        }))
}

/// The records the session gate reads, from a read snapshot or from a write transaction, so
/// one rule serves both.
trait SessionGate {
    fn session(&mut self, id: &Id) -> Result<Option<StoredSession>, StorageError>;
    fn store_and_epoch(&self) -> (StoreId, i64);
    fn actor_kind(&mut self, actor: &ActorId) -> Result<Option<PrincipalKind>, StorageError>;
    fn binding(&mut self, actor: &ActorId) -> Result<Option<PrincipalBinding>, StorageError>;
}

impl SessionGate for &(dyn ReadSnapshot + '_) {
    fn session(&mut self, id: &Id) -> Result<Option<StoredSession>, StorageError> {
        self.sessions().session(id)
    }
    fn store_and_epoch(&self) -> (StoreId, i64) {
        let stamp = self.stamp();
        (stamp.store_id.clone(), stamp.restore_epoch)
    }
    fn actor_kind(&mut self, actor: &ActorId) -> Result<Option<PrincipalKind>, StorageError> {
        self.actors().actor_kind(actor)
    }
    fn binding(&mut self, actor: &ActorId) -> Result<Option<PrincipalBinding>, StorageError> {
        self.authority().principal(actor)
    }
}

impl SessionGate for &mut (dyn WriteTransaction + '_) {
    fn session(&mut self, id: &Id) -> Result<Option<StoredSession>, StorageError> {
        self.sessions().session(id)
    }
    fn store_and_epoch(&self) -> (StoreId, i64) {
        let store = self.store();
        (store.store_id.clone(), store.restore_epoch)
    }
    fn actor_kind(&mut self, actor: &ActorId) -> Result<Option<PrincipalKind>, StorageError> {
        self.actors().actor_kind(actor)
    }
    fn binding(&mut self, actor: &ActorId) -> Result<Option<PrincipalBinding>, StorageError> {
        self.authority().principal(actor)
    }
}

/// Which principals may pass the session gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SessionActors {
    /// Turn work: only an Agent or Host principal that agrees with the actor registry, and an
    /// agent also needs an active binding scoped to the session's project.
    AgentsAndHosts,
    /// Skill adoption: also a person acting in their own chat session. A Human skips the
    /// registry and binding checks, which describe agents.
    #[cfg(any(test, feature = "test-support"))]
    AnyOwner,
}

/// The one gate for acting on a session. It holds when the session exists and is open, the
/// invocation is bound to it and its owner, and the store and restore epoch match. For
/// `AgentsAndHosts` the principal's kind must also be Agent or Host and agree with the actor
/// registry, and an agent's binding must be present, active and scoped to the session's
/// project. Every refusal is `ScopeDenied`.
fn authorized_session(
    mut gate: impl SessionGate,
    ctx: &InvocationContext,
    session_id: &Id,
    actors: SessionActors,
) -> Result<StoredSession, StorageError> {
    let agentic = matches!(
        ctx.principal_kind(),
        PrincipalKind::Agent | PrincipalKind::Host
    );
    let checks_registry = actors == SessionActors::AgentsAndHosts || agentic;
    let session = gate.session(session_id)?.ok_or(StorageError::ScopeDenied)?;
    let (store_id, restore_epoch) = gate.store_and_epoch();
    if ctx.session_id() != Some(session_id)
        || session.closed()
        || session.agent_id != *ctx.principal()
        || store_id != *ctx.store_id()
        || restore_epoch != ctx.restore_epoch().get()
        || (actors == SessionActors::AgentsAndHosts && !agentic)
        || (checks_registry && gate.actor_kind(ctx.principal())? != Some(ctx.principal_kind()))
    {
        return Err(StorageError::ScopeDenied);
    }
    if ctx.principal_kind() == PrincipalKind::Agent {
        let binding = gate
            .binding(ctx.principal())?
            .ok_or(StorageError::ScopeDenied)?;
        if !binding.active
            || binding
                .project_id
                .as_ref()
                .is_some_and(|project| session.project_id.as_ref() != Some(project))
        {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(session)
}

/// Appends the `SkillRevisionsAdopted` event of a skill-set change to a session's history. This
/// is a host-observed write: the host saw its skill sources change, so no command, operation or
/// receipt exists and the event goes through the history port like the host's other recorded
/// observations (package, notification and provider results). Callers authorize the session
/// first, in the transaction that appends it.
pub(crate) fn append_skill_adoption(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    session: &StoredSession,
    payload: Value,
) -> Result<(), StorageError> {
    let id = devworks_core::protocol::EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id,
        actor: actor.clone(),
        project_id: session.project_id.clone(),
        root_id: session.root_id.clone(),
        operation_id: None,
        aggregate_kind: devworks_core::services::sessions::transcript::SESSION_AGGREGATE.into(),
        aggregate_id: session.id.as_str().to_owned(),
        aggregate_revision: session.revision,
        kind: "SkillRevisionsAdopted".into(),
        payload,
    })?;
    Ok(())
}

/// Records a skill-set change for a session that has no epoch change to carry it, after the
/// same session gate every other turn write passes.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn record_skill_adoption(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    payload: Value,
) -> Result<(), StorageError> {
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    run_write(store, WriteOptions::observed(), move |tx| {
        let session = authorized_session(&mut *tx, &ctx, &session_id, SessionActors::AnyOwner)?;
        append_skill_adoption(tx, ctx.principal(), &session, payload)
    })
}

/// Enumerate unanswered calls only after checking the current session and principal binding.
/// The dispatcher must not expose even call identities from a foreign session.
pub(crate) fn pending_calls(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
) -> Result<Vec<ToolCallKey>, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let pending = read.sessions().pending_calls(session_id, 500)?;
        if pending.len() == 500 {
            return Err(invalid("pending tool calls exceed dispatch scan bound"));
        }
        pending
            .into_iter()
            .map(|row| {
                Ok(ToolCallKey {
                    attempt_id: AttemptId(row.attempt_id),
                    native_call_id: row.native_call_id,
                    ordinal: devworks_core::protocol::Counter::new(row.ordinal).map_err(invalid)?,
                })
            })
            .collect()
    })
}

/// Planned calls from one physical attempt share a worker in prerequisite order.
pub(crate) fn dispatch_groups(
    store: &dyn ApplicationStore,
    calls: &[ToolCallKey],
) -> Result<Vec<Vec<usize>>, StorageError> {
    if calls.len() < 2 {
        return Ok((0..calls.len()).map(|i| vec![i]).collect());
    }
    read_snapshot(store, &ReadOptions::default(), |read| {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        let mut attempts = std::collections::HashMap::new();
        for (i, call) in calls.iter().enumerate() {
            let attempt = call.attempt_id.0.as_str();
            let group = match attempts.get(attempt) {
                Some(group) => *group,
                None => {
                    let event = provider_result(read, attempt)?;
                    let group = event
                        .is_some_and(|e| e.payload.get("guardedPlan").is_some())
                        .then_some(groups.len());
                    if group.is_some() {
                        groups.push(Vec::new());
                    }
                    attempts.insert(attempt, group);
                    group
                }
            };
            if let Some(g) = group {
                groups[g].push(i);
            } else {
                groups.push(vec![i]);
            }
        }
        for group in &mut groups {
            group.sort_by_key(|i| calls[*i].ordinal.get());
        }
        Ok(groups)
    })
}

fn provider_result(
    read: &dyn ReadSnapshot,
    attempt: &str,
) -> Result<Option<EventRecord>, StorageError> {
    Ok(read
        .history()
        .page(
            &EventFilter::Aggregate {
                kind: "provider_result".into(),
                id: attempt.into(),
            },
            0,
            1,
        )?
        .events
        .into_iter()
        .next())
}

/// Publish the first request context before inference. This fixes its exact bytes and provider
/// binding in the session head, so a restarted caller can recover the same prompt and aliases.
/// Only a fresh epoch-zero session may acquire an initial context; retries return its first
/// publication when the bytes and binding match.
pub(crate) fn publish_initial_context(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    binding: &NativeBinding,
    context: &ProviderContext,
) -> Result<ArtifactRef, StorageError> {
    context
        .validate()
        .map_err(|error| invalid(format!("initial provider context: {error:?}")))?;
    if binding.context_epoch.get() != 0
        || context.messages.iter().any(|message| {
            !matches!(message.role, MessageRole::User)
                || message.content.iter().any(|block| {
                    !matches!(
                        block,
                        ContentBlock::Text { .. } | ContentBlock::Image { .. }
                    )
                })
        })
        || ctx.session_id() != Some(session_id)
    {
        return Err(StorageError::ScopeDenied);
    }
    let bytes = serde_json::to_vec(context).map_err(invalid)?;
    let digest = sha256_hex(&bytes);
    let staged = artifacts
        .stage_host_bytes(
            store,
            &bytes,
            json!({"kind":"ProviderInitialContext","sessionId":session_id,
                "binding":binding,"observedSequence":0}),
        )?
        .map_err(invalid)?;
    let staged_for_write = staged.clone();
    let service = artifacts.clone();
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    let binding = binding.clone();
    let lessons = context.lesson_stamp.clone();
    let committed = run_write(store, WriteOptions::observed(), move |tx| {
        let session = tx
            .sessions()
            .session(&session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed()
            || session.context_epoch != 0
            || tx.store().store_id != *ctx.store_id()
            || tx.store().restore_epoch != ctx.restore_epoch().get()
            || tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
            || !matches!(
                ctx.principal_kind(),
                PrincipalKind::Host | PrincipalKind::Agent
            )
        {
            return Err(StorageError::ScopeDenied);
        }
        if ctx.principal_kind() == PrincipalKind::Agent {
            let principal = tx
                .authority()
                .principal(ctx.principal())?
                .ok_or(StorageError::ScopeDenied)?;
            if !principal.active
                || session.agent_id != *ctx.principal()
                || principal
                    .project_id
                    .as_ref()
                    .is_some_and(|project| session.project_id.as_ref() != Some(project))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        if let Some(head) = tx.sessions().provider_context_head(&session_id)? {
            let artifact: ArtifactRef = serde_json::from_value(head.artifact).map_err(invalid)?;
            let version = tx
                .artifacts()
                .version(&artifact.version_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if head.kind == "ProviderInitialContext"
                && head.context_epoch == 0
                && head.observed_sequence == 0
                && head.attempt_id.is_none()
                && head.binding == json!(binding)
                && artifact.sha256.as_str() == digest
                && version.live()
                && version.version_no == 1
                && version.artifact_id == artifact.artifact_id
            {
                return Ok((artifact, false));
            }
            return Err(StorageError::ScopeDenied);
        }
        let scope = session
            .project_id
            .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
        let mut provenance = json!({"kind":"ProviderInitialContext","sessionId":session_id,
            "binding":binding,"observedSequence":0,"epochRoot":null});
        if let Some(reply) = ctx.workspace_reply() {
            provenance["workspaceReply"] = json!(ctx.invocation_id());
            provenance["workspaceUserSequence"] = json!(reply.user_sequence);
        }
        let version = service.commit_host_bytes_in_scope(
            tx,
            &staged_for_write,
            HostArtifactPublication {
                title: "Initial provider context",
                media_type: "application/vnd.devworks.provider-context+json",
                provenance,
                scope,
                owner: ctx.principal().clone(),
            },
        )?;
        let artifact = version_ref(&version);
        crate::context_epoch::record_lesson_delivery(tx, &session_id, lessons.as_ref())?;
        tx.sessions().put_provider_context_head(
            &StoredProviderContextHead {
                session_id,
                context_epoch: 0,
                observed_sequence: 0,
                kind: "ProviderInitialContext".into(),
                attempt_id: None,
                binding: json!(binding),
                artifact: json!(artifact),
                revision: 1,
            },
            None,
        )?;
        Ok((artifact, true))
    });
    artifacts.settle_host_bytes(store, &staged, matches!(&committed, Ok((_, true))));
    committed.map(|(artifact, _)| artifact)
}

/// A fresh native request must consume the current published context. A recorded route request
/// is handled by the provider's replay checks, since its original source may precede a later
/// completed turn that has already advanced the head.
pub(crate) fn require_current_head_for_new_request(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    request_id: &Id,
    source: &ArtifactRef,
) -> Result<ContextHeadFence, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        let session = authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let head = read.sessions().provider_context_head(session_id)?;
        let source_json = json!(source);
        let active_head = head
            .as_ref()
            .filter(|head| head.context_epoch == session.context_epoch);
        let input_sequence = match active_head {
            Some(head) => (head.artifact == source_json).then_some(head.observed_sequence),
            None if session.context_epoch > 0 => read
                .sessions()
                .epoch(session_id, session.context_epoch)?
                .filter(|epoch| epoch.context == source_json)
                .map(|epoch| epoch.sequence),
            None => None,
        };
        if read.router().route_request(request_id)?.is_some() {
            return Ok(ContextHeadFence {
                session_id: session_id.clone(),
                epoch: session.context_epoch,
                sequence: session.last_durable_sequence(),
                head,
                input_sequence,
                workspace_reply: ctx.workspace_reply().is_some(),
            });
        }
        if (active_head.is_some() || session.context_epoch > 0)
            && (input_sequence.is_none()
                || (input_sequence != Some(session.last_durable_sequence())
                    && !(ctx.workspace_reply().is_some()
                        && workspace_input_tail(
                            read.sessions(),
                            &session,
                            input_sequence.unwrap_or_default(),
                            true,
                        )?)))
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(ContextHeadFence {
            session_id: session_id.clone(),
            epoch: session.context_epoch,
            sequence: session.last_durable_sequence(),
            head,
            input_sequence,
            workspace_reply: ctx.workspace_reply().is_some(),
        })
    })
}

/// A concurrent transcript fact or context publication can make a planned native request stale
/// between context refresh and admission. Only that race is safe to replay with a refreshed head.
pub(crate) fn native_head_became_stale(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    source: &ArtifactRef,
) -> Result<bool, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        let session = authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let head = read.sessions().provider_context_head(session_id)?;
        Ok(head.as_ref().is_none_or(|head| {
            head.artifact != json!(source)
                || head.context_epoch != session.context_epoch
                || head.observed_sequence != session.last_durable_sequence()
        }))
    })
}

/// Recover the last published immutable native context after a host restart. A new epoch uses
/// its durable root until a turn publishes a continuation in that epoch.
pub(crate) fn recover_context_head(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
) -> Result<Option<(ArtifactRef, NativeBinding, i64)>, StorageError> {
    let source = read_snapshot(store, &ReadOptions::default(), |read| {
        let session = authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let head = read.sessions().provider_context_head(session_id)?;
        if let Some(head) = head
            && head.context_epoch == session.context_epoch
        {
            if head.observed_sequence > session.last_durable_sequence() {
                return Err(StorageError::ScopeDenied);
            }
            return Ok(Some((
                head.artifact,
                Some(head.binding),
                head.observed_sequence,
                head.kind,
                head.attempt_id,
                session.context_epoch,
                Some(crate::context_epoch::epoch_root(
                    read.sessions(),
                    session_id,
                    session.context_epoch,
                )?),
            )));
        }
        if session.context_epoch == 0 {
            return Ok(None);
        }
        let epoch = read
            .sessions()
            .epoch(session_id, session.context_epoch)?
            .ok_or(StorageError::ScopeDenied)?;
        Ok(Some((
            epoch.context,
            None,
            epoch.sequence,
            "ProviderContextEpoch".to_owned(),
            None,
            session.context_epoch,
            None,
        )))
    })?;
    let Some((
        artifact_json,
        stored_binding,
        observed_sequence,
        kind,
        attempt_id,
        epoch,
        head_root,
    )) = source
    else {
        return Ok(None);
    };
    let artifact: ArtifactRef = serde_json::from_value(artifact_json).map_err(invalid)?;
    let (bytes, provenance) = artifacts
        .read_exact(store, ctx, &artifact, 8 * 1024 * 1024)
        .map_err(artifact_read_fault)?;
    let context: ProviderContext = serde_json::from_slice(&bytes).map_err(invalid)?;
    context
        .validate()
        .map_err(|error| invalid(format!("{error:?}")))?;
    let derived = &provenance["derived"];
    let binding: NativeBinding =
        serde_json::from_value(derived["binding"].clone()).map_err(invalid)?;
    if provenance["principalKind"] != "Host"
        || provenance["producedBy"] != store.info().host_actor.0.as_str()
        || derived["kind"] != kind
        || derived["sessionId"] != session_id.as_str()
        || !matches!(
            (kind.as_str(), attempt_id.as_ref()),
            ("ProviderTurnContinuation", Some(_))
                | (
                    "ProviderInitialContext"
                        | "ProviderOperationUpdateContext"
                        | "ProviderContextEpoch",
                    None
                )
        )
        || (kind == "ProviderInitialContext" && (epoch != 0 || observed_sequence != 0))
        || head_root
            .as_ref()
            .is_some_and(|root| derived.get("epochRoot") != Some(root))
        || attempt_id
            .as_ref()
            .is_some_and(|id| derived["attemptId"] != id.as_str())
        || stored_binding.is_some_and(|value| value != json!(binding))
        || binding.context_epoch.get() != epoch
        || derived["binding"] != json!(binding)
        || derived["observedSequence"] != observed_sequence
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some((artifact, binding, observed_sequence)))
}

/// Linked operations reconcile independently of unanswered sibling calls. Only the authorized
/// session's operation identities can be returned.
pub(crate) fn linked_operations(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
) -> Result<Vec<StoredToolCall>, StorageError> {
    read_snapshot(store, &ReadOptions::default(), |read| {
        authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let linked = read.sessions().linked_operations(session_id, 500)?;
        if linked.len() == 500 {
            return Err(invalid("linked tool operations exceed scan bound"));
        }
        Ok(linked)
    })
}

/// Reconstruct a provider turn from durable entries, never from worker completion order. A
/// pending response leaves the entire turn unassembled while already completed siblings remain
/// durable and eligible for recovery. `after_sequence` is the host's position before dispatch.
pub(crate) fn resolved_turn(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    attempt_id: &AttemptId,
    after_sequence: i64,
) -> Result<Vec<ResolvedToolCall>, StorageError> {
    if after_sequence < 0 || ctx.session_id() != Some(session_id) {
        return Err(StorageError::ScopeDenied);
    }
    read_snapshot(store, &ReadOptions::default(), |read| {
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed()
            || read.stamp().store_id != *ctx.store_id()
            || read.stamp().restore_epoch != ctx.restore_epoch().get()
            || !matches!(
                ctx.principal_kind(),
                PrincipalKind::Agent | PrincipalKind::Host
            )
            || (ctx.principal_kind() == PrincipalKind::Agent
                && session.agent_id != *ctx.principal())
            || read.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
            || after_sequence >= session.next_sequence
        {
            return Err(StorageError::ScopeDenied);
        }
        if ctx.principal_kind() == PrincipalKind::Agent {
            let binding = read
                .authority()
                .principal(ctx.principal())?
                .ok_or(StorageError::ScopeDenied)?;
            if !binding.active
                || binding
                    .project_id
                    .as_ref()
                    .is_some_and(|project| session.project_id.as_ref() != Some(project))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        let mut position = after_sequence;
        let mut calls = Vec::new();
        // A turn larger than this is a visible recovery hold, never a silently truncated result.
        while position < session.last_durable_sequence() {
            if position - after_sequence >= 10_000 {
                return Err(invalid("tool turn exceeds transcript scan bound"));
            }
            let page = read.sessions().entries(session_id, position, 500)?;
            if page.is_empty() {
                return Err(invalid("tool turn transcript gap"));
            }
            for entry in &page {
                if entry.sequence != position + 1 {
                    return Err(invalid("tool turn transcript gap"));
                }
                position = entry.sequence;
                if entry.kind != "ToolCallRecorded" {
                    continue;
                }
                let TranscriptBody::ToolCallRecorded { tool_call } =
                    serde_json::from_value(entry.body.clone()).map_err(invalid)?
                else {
                    return Err(invalid("tool call entry kind mismatch"));
                };
                if &tool_call.call.attempt_id == attempt_id {
                    calls.push(tool_call);
                }
            }
        }
        if calls.is_empty() {
            return Err(StorageError::ScopeDenied);
        }
        calls.sort_by_key(|call| call.call.ordinal.get());
        if calls
            .windows(2)
            .any(|pair| pair[0].call.ordinal == pair[1].call.ordinal)
        {
            return Err(invalid("duplicate tool call ordinal"));
        }
        calls
            .into_iter()
            .map(|call| {
                let row = read
                    .sessions()
                    .tool_call(
                        session_id,
                        &call.call.attempt_id.0,
                        &call.call.native_call_id,
                    )?
                    .ok_or(StorageError::ScopeDenied)?;
                let sequence = row.response_sequence.ok_or_else(|| {
                    StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "tool turn has unanswered calls",
                    )
                })?;
                if row.ordinal != call.call.ordinal.get() || sequence <= row.call_sequence {
                    return Err(invalid("tool response position mismatch"));
                }
                let entry = read
                    .sessions()
                    .entries(session_id, sequence - 1, 1)?
                    .into_iter()
                    .next()
                    .filter(|entry| entry.sequence == sequence)
                    .ok_or_else(|| invalid("tool response entry missing"))?;
                let TranscriptBody::ToolResponseRecorded {
                    call: response_key,
                    outcome,
                } = serde_json::from_value(entry.body).map_err(invalid)?
                else {
                    return Err(invalid("tool response entry kind mismatch"));
                };
                if response_key.attempt_id != call.call.attempt_id
                    || response_key.native_call_id != call.call.native_call_id
                    || response_key.ordinal != call.call.ordinal
                {
                    return Err(invalid("tool response identity mismatch"));
                }
                Ok(ResolvedToolCall {
                    call,
                    outcome,
                    response_sequence: sequence,
                })
            })
            .collect()
    })
}

fn native_wire_name(native: &Value) -> Result<&str, StorageError> {
    native
        .get("name")
        .or_else(|| {
            native
                .get("function")
                .and_then(|function| function.get("name"))
        })
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty() && name.len() <= 128)
        .ok_or_else(|| invalid("recorded native tool alias missing"))
}

/// Append one settled provider exchange to the exact immutable request context that produced it.
/// The assistant's text, opaque native items and calls retain their transcript order, while
/// results use call ordinal. Encoders then preserve each endpoint's required native structure.
pub(crate) fn continuation_context(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    source: TurnSource<'_>,
    binding: &NativeBinding,
    previous: &devworks_core::protocol::provider::ArtifactRef,
) -> Result<ContinuationMaterial, StorageError> {
    continuation_context_at_epoch(
        store, artifacts, ctx, source, binding, previous, false, None,
    )
}

/// A membership transfer has already incremented the session epoch; assemble the settled
/// previous-epoch turn before publishing the destination epoch root.
pub(crate) fn handoff_continuation_context(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    source: TurnSource<'_>,
    binding: &NativeBinding,
    previous: &devworks_core::protocol::provider::ArtifactRef,
) -> Result<ContinuationMaterial, StorageError> {
    continuation_context_at_epoch(store, artifacts, ctx, source, binding, previous, true, None)
}

struct ManagedAttempt {
    session: Id,
    attempt: AttemptId,
    binding: NativeBinding,
}
fn verify_turn_attempt(
    usage: &dyn UsageRead,
    managed: Option<&ManagedAttempt>,
    session: &Id,
    id: &AttemptId,
    binding: &NativeBinding,
) -> Result<(), StorageError> {
    let valid = if let Some(m) = managed {
        &m.session == session && &m.attempt == id && &m.binding == binding
    } else {
        usage.inference_attempt(&id.0)?.is_some_and(|a| {
            a.session_id.as_ref() == Some(session)
                && a.connection_id == binding.connection_id
                && a.catalog_model_id == binding.model_id
                && a.endpoint_profile == format!("{:?}", binding.endpoint_profile)
        })
    };
    if valid {
        Ok(())
    } else {
        Err(StorageError::ScopeDenied)
    }
}

/// Consume the exact settled parent result without inserting a second usage attempt in the child.
pub(crate) async fn publish_managed_turn(
    trials: &crate::trials::native::NativeTrials,
    profile: std::sync::Arc<crate::trials::native::managed_assignment::ManagedProfile>,
    reference: crate::trials::native::managed_effect::ManagedResult,
    has_tools: bool,
) -> Result<(), StorageError> {
    use crate::trials::native::managed_effect::ManagedResponse;
    let row = trials
        .settled_managed_turn(profile.clone(), &reference)
        .await?;
    let t = row.transcript.ok_or(StorageError::ScopeDenied)?;
    let binding = t.binding;
    let session = row.session;
    let attempt_id = AttemptId(row.attempt);
    let (head, prior, seq) = recover_context_head(
        profile.store().as_ref(),
        profile.artifacts(),
        profile.actor(),
        &session,
    )?
    .ok_or(StorageError::ScopeDenied)?;
    if prior != binding || seq < t.after_sequence {
        return Err(StorageError::ScopeDenied);
    }
    if seq > t.after_sequence {
        let matching = read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |s| {
            Ok(s.sessions()
                .provider_context_head(&session)?
                .is_some_and(|h| h.attempt_id.as_ref() == Some(&attempt_id.0)))
        })?;
        return if matching {
            Ok(())
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    if !matches!(
        row.response,
        ManagedResponse::Text { .. } | ManagedResponse::Turn { .. }
    ) {
        return Err(StorageError::ScopeDenied);
    }
    let verified = ManagedAttempt {
        session: session.clone(),
        attempt: attempt_id.clone(),
        binding: binding.clone(),
    };
    let material = continuation_context_at_epoch(
        profile.store().as_ref(),
        profile.artifacts(),
        profile.actor(),
        TurnSource {
            session_id: &session,
            attempt_id: &attempt_id,
            after_sequence: seq,
            has_tools,
        },
        &binding,
        &head,
        false,
        Some(&verified),
    )?;
    publish_turn(
        profile.store().as_ref(),
        profile.artifacts(),
        profile.actor(),
        &session,
        &attempt_id,
        &binding,
        material,
        Some(verified),
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn continuation_context_at_epoch(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    source: TurnSource<'_>,
    binding: &NativeBinding,
    previous: &devworks_core::protocol::provider::ArtifactRef,
    handoff: bool,
    managed: Option<&ManagedAttempt>,
) -> Result<ContinuationMaterial, StorageError> {
    let TurnSource {
        session_id,
        attempt_id,
        after_sequence,
        has_tools,
    } = source;
    let resolved = if has_tools {
        resolved_turn(store, ctx, session_id, attempt_id, after_sequence)?
    } else {
        Vec::new()
    };
    let base = artifacts
        .read_exact(store, ctx, previous, 8 * 1024 * 1024)
        .map_err(artifact_read_fault)?
        .0;
    let mut context: ProviderContext = serde_json::from_slice(&base).map_err(invalid)?;
    context.validate().map_err(|e| invalid(format!("{e:?}")))?;
    if context
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .any(|block| {
            matches!(block,
        ContentBlock::Native { binding: prior, .. } if prior != binding)
        })
    {
        return Err(invalid("foreign native state requires a new context epoch"));
    }
    let (entries, updates, after_turn, observed_sequence) =
        read_snapshot(store, &ReadOptions::default(), |read| {
            let session = read
                .sessions()
                .session(session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            verify_turn_attempt(read.usage(), managed, session_id, attempt_id, binding)?;
            if session.closed()
                || (session.context_epoch != binding.context_epoch.get()
                    && !(handoff && session.context_epoch == binding.context_epoch.get() + 1))
            {
                return Err(StorageError::ScopeDenied);
            }
            let mut position = after_sequence;
            let mut selected = Vec::new();
            let mut updates = Vec::new();
            let mut after_turn = Vec::new();
            while position < session.last_durable_sequence() {
                if position - after_sequence >= 10_000 {
                    return Err(invalid("tool turn exceeds transcript scan bound"));
                }
                let page = read.sessions().entries(session_id, position, 500)?;
                if page.is_empty() {
                    return Err(invalid("tool turn transcript gap"));
                }
                for entry in page {
                    if entry.sequence != position + 1 {
                        return Err(invalid("tool turn transcript gap"));
                    }
                    position = entry.sequence;
                    let body: TranscriptBody =
                        serde_json::from_value(entry.body).map_err(invalid)?;
                    let belongs = match &body {
                        TranscriptBody::AssistantAttempt { attempt_id: id, .. } => id == attempt_id,
                        TranscriptBody::ToolCallRecorded { tool_call } => {
                            &tool_call.call.attempt_id == attempt_id
                        }
                        TranscriptBody::ToolDispatchStarted { call }
                        | TranscriptBody::ToolResponseRecorded { call, .. } => {
                            &call.attempt_id == attempt_id
                        }
                        TranscriptBody::OperationUpdate { .. } => true,
                        TranscriptBody::UserMessage { .. } => true,
                        TranscriptBody::HostNotice { .. } => true,
                        TranscriptBody::NativeItem { artifact, .. } => {
                            let row = read
                                .artifacts()
                                .artifact(&artifact.artifact_id)?
                                .ok_or(StorageError::ScopeDenied)?;
                            row.provenance["derived"]["attemptId"] == attempt_id.0.as_str()
                        }
                        _ => false,
                    };
                    if !belongs {
                        return Err(StorageError::unavailable(
                            Unavailable::UnsupportedRuntime,
                            "tool continuation is stale after another provider turn",
                        ));
                    }
                    if matches!(
                        &body,
                        TranscriptBody::AssistantAttempt { .. }
                            | TranscriptBody::ToolCallRecorded { .. }
                            | TranscriptBody::NativeItem { .. }
                    ) {
                        selected.push(body);
                    } else if matches!(
                        &body,
                        TranscriptBody::UserMessage { .. } | TranscriptBody::HostNotice { .. }
                    ) {
                        if ctx
                            .workspace_reply()
                            .is_none_or(|scope| position <= scope.user_sequence)
                            || crate::watch::is_notice(&body)
                        {
                            after_turn.push(body);
                        }
                    } else if let TranscriptBody::OperationUpdate {
                        operation_id,
                        revision,
                        artifact,
                    } = body
                    {
                        updates.push((operation_id, revision, artifact));
                        if updates.len() > 128 {
                            return Err(invalid("too many operation updates in turn continuation"));
                        }
                    }
                }
            }
            Ok((
                selected,
                updates,
                after_turn,
                session.last_durable_sequence(),
            ))
        })?;
    let mut assistant = Vec::new();
    for entry in entries {
        match entry {
            TranscriptBody::AssistantAttempt {
                visible_text,
                interrupted,
                ..
            } => {
                if interrupted {
                    return Err(invalid("interrupted assistant tool turn"));
                }
                if !visible_text.is_empty() {
                    assistant.push(ContentBlock::Text {
                        text: visible_text,
                        cache: None,
                    });
                }
            }
            TranscriptBody::NativeItem {
                binding: native_binding,
                artifact,
            } => {
                if &native_binding != binding {
                    return Err(invalid("foreign native item in tool turn"));
                }
                assistant.push(ContentBlock::Native {
                    binding: native_binding,
                    artifact,
                });
            }
            TranscriptBody::ToolCallRecorded { tool_call } => {
                let bytes = artifacts
                    .read_exact(store, ctx, &tool_call.native_item, 1024 * 1024)
                    .map_err(artifact_read_fault)?
                    .0;
                let native: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
                let wire_name = native_wire_name(&native)?;
                assistant.push(ContentBlock::ToolCall {
                    call_id: tool_call.call.native_call_id,
                    wire_name: wire_name.into(),
                    arguments: tool_call.arguments,
                });
            }
            _ => return Err(invalid("unexpected selected tool turn entry")),
        }
    }
    if assistant.is_empty() && has_tools {
        return Err(invalid("empty assistant tool turn"));
    }
    let mut results = Vec::new();
    for item in resolved {
        let operation_id = match &item.outcome {
            ToolOutcome::OperationAccepted { operation_id, .. }
            | ToolOutcome::ApprovalRequired { operation_id, .. }
            | ToolOutcome::OutcomeUnknown { operation_id, .. } => Some(operation_id.clone()),
            _ => None,
        };
        let (content, is_error) = match item.outcome {
            ToolOutcome::Completed { artifacts: refs }
            | ToolOutcome::OperationAccepted {
                artifacts: refs, ..
            } => {
                let document =
                    crate::providers::schemas::builtin_operation(item.call.capability_id.as_str())
                        .is_some_and(|(operation, _)| {
                            matches!(operation, "documents.search" | "documents.resolve_citation")
                        });
                let mut blocks = Vec::with_capacity(refs.len());
                for reference in refs {
                    if reference.media_type == MEDIA_TYPE
                        || (document && reference.media_type == "application/json")
                    {
                        blocks.push(ResultBlock::DocumentEvidence {
                            artifact: reference,
                        });
                    } else if reference.media_type.starts_with("image/") {
                        blocks.push(ResultBlock::Image {
                            artifact: reference,
                            detail: None,
                        });
                    } else if reference.media_type.starts_with("text/")
                        || reference.media_type == "application/json"
                    {
                        let (bytes, provenance) = artifacts
                            .read_exact(store, ctx, &reference, 8 * 1024 * 1024)
                            .map_err(artifact_read_fault)?;
                        let text = String::from_utf8(bytes).map_err(invalid)?;
                        let text = if ctx.workspace_reply().is_some() {
                            coordinator_tool_result(
                                text,
                                &provenance,
                                session_id,
                                item.call.capability_id.as_str(),
                                &item.call.call,
                                item.response_sequence,
                                &reference,
                            )?
                        } else {
                            text
                        };
                        blocks.push(ResultBlock::Text {
                            text: devworks_core::services::instructions::scoped::history_text(
                                text,
                            )?,
                        });
                    } else {
                        return Err(invalid("unsupported tool result artifact media type"));
                    }
                }
                (blocks, false)
            }
            other => (
                vec![ResultBlock::Text {
                    text: serde_json::to_string(&other).map_err(invalid)?,
                }],
                true,
            ),
        };
        results.push(ContentBlock::ToolResult {
            call_id: item.call.call.native_call_id,
            operation_id,
            content,
            is_error,
            cache: None,
        });
    }
    if !assistant.is_empty() {
        context.messages.push(Message {
            role: MessageRole::Assistant,
            content: assistant,
        });
    }
    if !results.is_empty() {
        context.messages.push(Message {
            role: MessageRole::User,
            content: results,
        });
    }
    let linked = linked_operations(store, ctx, session_id)?;
    for (operation_id, revision, artifact) in updates {
        let text = operation_update_text(
            store,
            artifacts,
            ctx,
            session_id,
            &operation_id,
            &revision,
            &artifact,
        )?;
        append_operation_result(&mut context, &linked, &operation_id, text)?;
    }
    for entry in after_turn {
        append_context_fact(&mut context, store, artifacts, ctx, session_id, entry)?;
    }
    context.validate().map_err(|e| invalid(format!("{e:?}")))?;
    Ok(ContinuationMaterial {
        context,
        observed_sequence,
    })
}

/// Publish the settled exchange as the next immutable request context. A replay may publish the
/// same bytes again, but it cannot repeat a tool effect or rewrite the original transcript.
pub(crate) fn publish_continuation(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    attempt_id: &AttemptId,
    binding: &NativeBinding,
    material: ContinuationMaterial,
) -> Result<devworks_core::protocol::provider::ArtifactRef, StorageError> {
    publish_turn(
        store, artifacts, ctx, session_id, attempt_id, binding, material, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn publish_turn(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    attempt_id: &AttemptId,
    binding: &NativeBinding,
    material: ContinuationMaterial,
    managed: Option<ManagedAttempt>,
) -> Result<devworks_core::protocol::provider::ArtifactRef, StorageError> {
    let ContinuationMaterial {
        context,
        observed_sequence,
    } = material;
    context
        .validate()
        .map_err(|error| invalid(format!("tool continuation: {error:?}")))?;
    let bytes = serde_json::to_vec(&context).map_err(invalid)?;
    let staged = artifacts
        .stage_host_bytes(
            store,
            &bytes,
            json!({"kind":"ProviderTurnContinuation","sessionId":session_id,
                "attemptId":attempt_id,"binding":binding,"observedSequence":observed_sequence}),
        )?
        .map_err(invalid)?;
    let staged_for_write = staged.clone();
    let service = artifacts.clone();
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    let attempt_id = attempt_id.clone();
    let binding = binding.clone();
    let committed = run_write(store, WriteOptions::observed(), move |tx| {
        let session = tx
            .sessions()
            .session(&session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        verify_turn_attempt(
            tx.usage(),
            managed.as_ref(),
            &session_id,
            &attempt_id,
            &binding,
        )?;
        if session.closed()
            || session.context_epoch != binding.context_epoch.get()
            || (session.last_durable_sequence() != observed_sequence
                && !(ctx.workspace_reply().is_some()
                    && workspace_input_tail(tx.sessions(), &session, observed_sequence, true)?))
            || ctx.session_id() != Some(&session_id)
            || tx.store().store_id != *ctx.store_id()
            || tx.store().restore_epoch != ctx.restore_epoch().get()
            || tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
            || !matches!(
                ctx.principal_kind(),
                PrincipalKind::Host | PrincipalKind::Agent
            )
        {
            return Err(StorageError::ScopeDenied);
        }
        if ctx.principal_kind() == PrincipalKind::Agent {
            let principal = tx
                .authority()
                .principal(ctx.principal())?
                .ok_or(StorageError::ScopeDenied)?;
            if !principal.active
                || session.agent_id != *ctx.principal()
                || principal
                    .project_id
                    .as_ref()
                    .is_some_and(|project| session.project_id.as_ref() != Some(project))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        let previous_head = tx.sessions().provider_context_head(&session_id)?;
        if let Some(head) = &previous_head {
            if head.context_epoch > binding.context_epoch.get()
                || (head.context_epoch == binding.context_epoch.get()
                    && head.observed_sequence > observed_sequence)
            {
                return Err(StorageError::ScopeDenied);
            }
            if head.kind == "ProviderTurnContinuation"
                && head.context_epoch == binding.context_epoch.get()
                && head.observed_sequence == observed_sequence
                && head.attempt_id.as_ref() == Some(&attempt_id.0)
                && head.binding == json!(binding)
            {
                let artifact = serde_json::from_value(head.artifact.clone()).map_err(invalid)?;
                return Ok((artifact, false));
            }
        }
        let scope = session
            .project_id
            .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
        let root = crate::context_epoch::epoch_root(
            tx.sessions(),
            &session_id,
            binding.context_epoch.get(),
        )?;
        let mut provenance = json!({"kind":"ProviderTurnContinuation","sessionId":session_id,
            "attemptId":attempt_id,"binding":binding,"observedSequence":observed_sequence,
            "epochRoot":root});
        if let Some(reply) = ctx.workspace_reply() {
            provenance["workspaceReply"] = json!(ctx.invocation_id());
            provenance["workspaceUserSequence"] = json!(reply.user_sequence);
        }
        let version = service.commit_host_bytes_in_scope(
            tx,
            &staged_for_write,
            HostArtifactPublication {
                title: "Provider turn continuation",
                media_type: "application/vnd.devworks.provider-context+json",
                provenance,
                scope,
                owner: ctx.principal().clone(),
            },
        )?;
        let artifact = version_ref(&version);
        let revision = previous_head
            .as_ref()
            .map_or(Some(1), |head| head.revision.checked_add(1))
            .ok_or_else(|| invalid("provider context head revision exhausted"))?;
        tx.sessions().put_provider_context_head(
            &StoredProviderContextHead {
                session_id: session_id.clone(),
                context_epoch: binding.context_epoch.get(),
                observed_sequence,
                kind: "ProviderTurnContinuation".into(),
                attempt_id: Some(attempt_id.0.clone()),
                binding: json!(binding),
                artifact: json!(artifact),
                revision,
            },
            previous_head.as_ref().map(|head| head.revision),
        )?;
        Ok((artifact, true))
    });
    artifacts.settle_host_bytes(store, &staged, matches!(&committed, Ok((_, true))));
    committed.map(|(artifact, _)| artifact)
}

fn operation_update_text(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    operation_id: &OperationId,
    revision: &Revision,
    artifact: &ArtifactRef,
) -> Result<String, StorageError> {
    let version = read_snapshot(store, &ReadOptions::default(), |read| {
        read.artifacts()
            .version(&artifact.version_id)?
            .ok_or(StorageError::ScopeDenied)
    })?;
    if !version.live()
        || version.id != artifact.version_id
        || version.artifact_id != artifact.artifact_id
        || version.blob_digest != artifact.sha256.as_str()
        || version.byte_count != artifact.byte_length.get()
        || version.media_type != artifact.media_type
        || version.source["principalKind"] != "Host"
        || version.source["producedBy"] != store.info().host_actor.0.as_str()
        || version.source["source"]["kind"] != "ToolOperationUpdate"
        || version.source["source"]["sessionId"] != session_id.as_str()
        || version.source["source"]["operationId"] != operation_id.0.as_str()
        || version.source["source"]["revision"] != revision.get()
    {
        return Err(StorageError::ScopeDenied);
    }
    if artifact.byte_length.get() > 1024 * 1024 {
        // The update artifact holds the complete result. Keep the provider continuation bounded
        // and give the agent its exact reference instead of failing a 1 MiB context read.
        return Ok(format!(
            "Tool operation update: full result in artifact {}",
            serde_json::to_string(artifact).map_err(invalid)?
        ));
    }
    let (bytes, provenance) = artifacts
        .read_exact(store, ctx, artifact, 1024 * 1024)
        .map_err(artifact_read_fault)?;
    if provenance["principalKind"] != "Host"
        || provenance["derived"]["kind"] != "ToolOperationUpdate"
        || provenance["derived"]["sessionId"] != session_id.as_str()
        || provenance["derived"]["operationId"] != operation_id.0.as_str()
        || provenance["derived"]["revision"] != revision.get()
    {
        return Err(StorageError::ScopeDenied);
    }
    let payload: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    if payload["operationId"] != operation_id.0.as_str() || payload["revision"] != revision.get() {
        return Err(StorageError::ScopeDenied);
    }
    operation_update_rendered(&bytes)
}

fn operation_update_rendered(bytes: &[u8]) -> Result<String, StorageError> {
    Ok(format!(
        "Tool operation update: {}",
        std::str::from_utf8(bytes).map_err(invalid)?
    ))
}

fn append_operation_result(
    context: &mut ProviderContext,
    linked: &[StoredToolCall],
    operation_id: &OperationId,
    text: String,
) -> Result<(), StorageError> {
    let call_id = &linked
        .iter()
        .find(|call| call.operation_id.as_ref() == Some(operation_id))
        .ok_or(StorageError::ScopeDenied)?
        .native_call_id;
    let tagged = context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(block, ContentBlock::ToolResult { call_id: id, operation_id: Some(op), .. }
            if id == call_id && op == operation_id)
        })
        .count();
    let legacy = context
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|block| {
            matches!(block, ContentBlock::ToolResult { call_id: id, operation_id: None, .. }
            if id == call_id)
        })
        .count();
    if tagged != 1 && (tagged != 0 || legacy != 1) {
        return Err(StorageError::ScopeDenied);
    }
    let result = context
        .messages
        .iter_mut()
        .flat_map(|message| message.content.iter_mut())
        .find(|block| match block {
            ContentBlock::ToolResult {
                call_id: id,
                operation_id: op,
                ..
            } if id == call_id => {
                op.as_ref() == Some(operation_id) || (tagged == 0 && op.is_none())
            }
            _ => false,
        })
        .ok_or(StorageError::ScopeDenied)?;
    if let ContentBlock::ToolResult { content, .. } = result {
        content.push(ResultBlock::Text { text });
    }
    Ok(())
}

pub(crate) fn append_context_fact(
    context: &mut ProviderContext,
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    body: TranscriptBody,
) -> Result<(), StorageError> {
    if let TranscriptBody::OperationUpdate {
        operation_id,
        revision,
        artifact,
    } = body
    {
        let text = operation_update_text(
            store,
            artifacts,
            ctx,
            session_id,
            &operation_id,
            &revision,
            &artifact,
        )?;
        return append_operation_result(
            context,
            &linked_operations(store, ctx, session_id)?,
            &operation_id,
            text,
        );
    }
    let content = match body {
        TranscriptBody::UserMessage { content } => content
            .into_iter()
            .map(|item| match item {
                devworks_core::protocol::provider::UserContent::Text { text } => {
                    ContentBlock::Text { text, cache: None }
                }
                devworks_core::protocol::provider::UserContent::Attachment { artifact }
                    if artifact.media_type.starts_with("image/") =>
                {
                    ContentBlock::Image {
                        artifact,
                        detail: None,
                        cache: None,
                    }
                }
                devworks_core::protocol::provider::UserContent::Attachment { artifact } => {
                    ContentBlock::Text {
                        text: format!(
                            "User attachment: {} (version {}, {})",
                            artifact.artifact_id.as_str(),
                            artifact.version_id.as_str(),
                            artifact.media_type
                        ),
                        cache: None,
                    }
                }
            })
            .collect(),
        TranscriptBody::HostNotice { artifact, .. } => vec![ContentBlock::Text {
            text: String::from_utf8(
                artifacts
                    .read_exact(
                        store,
                        ctx,
                        &artifact,
                        devworks_core::services::sessions::MAX_HOST_NOTICE_BYTES,
                    )
                    .map_err(artifact_read_fault)?
                    .0,
            )
            .map_err(invalid)?,
            cache: None,
        }],
        _ => return Err(invalid("not a provider context fact")),
    };
    context.messages.push(Message {
        role: MessageRole::User,
        content,
    });
    Ok(())
}

/// Reconcile later operation facts into a provider context. Server-authored updates stay inside
/// the original tool result so every provider encodes them as untrusted tool output.
pub(crate) fn append_operation_updates(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    source: &ArtifactRef,
) -> Result<ArtifactRef, StorageError> {
    let (bytes, provenance) = artifacts
        .read_exact(store, ctx, source, 8 * 1024 * 1024)
        .map_err(artifact_read_fault)?;
    let derived = &provenance["derived"];
    if provenance["principalKind"] != "Host"
        || provenance["producedBy"] != store.info().host_actor.0.as_str()
        || derived["sessionId"] != session_id.as_str()
        || !matches!(
            derived["kind"].as_str(),
            Some(
                "ProviderInitialContext"
                    | "ProviderTurnContinuation"
                    | "ProviderToolContinuation"
                    | "ProviderOperationUpdateContext"
                    | "ProviderContextEpoch"
            )
        )
    {
        return Err(StorageError::ScopeDenied);
    }
    let binding: NativeBinding =
        serde_json::from_value(derived["binding"].clone()).map_err(invalid)?;
    let after = derived["observedSequence"]
        .as_i64()
        .ok_or_else(|| invalid("context source lacks transcript cursor"))?;
    let workspace_user_after = derived["workspaceUserSequence"].as_i64().unwrap_or(after);
    let mut context: ProviderContext = serde_json::from_slice(&bytes).map_err(invalid)?;
    context
        .validate()
        .map_err(|error| invalid(format!("{error:?}")))?;
    let (updates, observed) = read_snapshot(store, &ReadOptions::default(), |read| {
        let session = authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let version = read
            .artifacts()
            .version(&source.version_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if binding.context_epoch.get() > 0 {
            let root: ArtifactRef = serde_json::from_value(
                read.sessions()
                    .epoch(session_id, binding.context_epoch.get())?
                    .ok_or(StorageError::ScopeDenied)?
                    .context,
            )
            .map_err(|_| StorageError::ScopeDenied)?;
            let is_root = source.artifact_id == root.artifact_id
                && source.version_id == root.version_id
                && source.sha256 == root.sha256
                && source.byte_length == root.byte_length
                && source.media_type == root.media_type;
            if (derived["kind"] == "ProviderContextEpoch" && !is_root)
                || (derived["kind"] != "ProviderContextEpoch"
                    && derived["epochRoot"] != json!(root))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        if session.context_epoch != binding.context_epoch.get()
            || after < 0
            || after > session.last_durable_sequence()
            || !version.live()
            || version.version_no != 1
            || version.artifact_id != source.artifact_id
            || version.source["principalKind"] != "Host"
            || version.source["producedBy"] != store.info().host_actor.0.as_str()
        {
            return Err(StorageError::ScopeDenied);
        }
        let scan_after = if ctx.workspace_reply().is_some() {
            workspace_user_after.min(after)
        } else {
            after
        };
        let mut position = scan_after;
        let mut updates = Vec::new();
        let mut ordinary_updates = 0;
        while position < session.last_durable_sequence() {
            if position - scan_after >= 10_000 {
                return Err(invalid(
                    "operation update context exceeds transcript scan bound",
                ));
            }
            let page = read.sessions().entries(session_id, position, 500)?;
            if page.is_empty() {
                return Err(invalid("operation update transcript gap"));
            }
            for entry in page {
                if entry.sequence != position + 1 {
                    return Err(invalid("operation update transcript gap"));
                }
                position = entry.sequence;
                let body: TranscriptBody = serde_json::from_value(entry.body).map_err(invalid)?;
                // A scheduled run's initial context already holds its prompt notice, the
                // session's first entry.
                if derived["kind"] == "ProviderInitialContext"
                    && position == 1
                    && ctx.job_run_id().is_some_and(|run| {
                        matches!(&body, TranscriptBody::HostNotice { source, .. } if source == run)
                    })
                {
                    continue;
                }
                if let Some(reply) = ctx.workspace_reply() {
                    let watcher_notice = crate::watch::is_notice(&body);
                    let user_input = !watcher_notice
                        && matches!(
                            &body,
                            TranscriptBody::UserMessage { .. } | TranscriptBody::HostNotice { .. }
                        );
                    if (watcher_notice
                        && derived["kind"] == "ProviderInitialContext"
                        && position <= workspace_user_after)
                        || (user_input
                            && (position <= workspace_user_after || position > reply.user_sequence))
                        || (!user_input && position <= after)
                    {
                        continue;
                    }
                }
                if !matches!(
                    body,
                    TranscriptBody::OperationUpdate { .. }
                        | TranscriptBody::UserMessage { .. }
                        | TranscriptBody::HostNotice { .. }
                ) {
                    return Err(StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "tool context needs a settled transcript turn",
                    ));
                }
                if !crate::watch::is_notice(&body) {
                    ordinary_updates += 1;
                    if ordinary_updates > 128 {
                        return Err(invalid(
                            "too many operation updates for one context revision",
                        ));
                    }
                }
                updates.push(body);
            }
        }
        Ok((updates, position))
    })?;
    // Skipped inputs (a workspace reply's, a scheduled run's preloaded prompt) still move the
    // cursor; an ordinary scan with nothing to add has not moved it.
    if updates.is_empty() && observed == after {
        return Ok(source.clone());
    }
    let linked = linked_operations(store, ctx, session_id)?;
    for update in updates {
        match update {
            TranscriptBody::OperationUpdate {
                operation_id,
                revision,
                artifact,
            } => {
                let text = operation_update_text(
                    store,
                    artifacts,
                    ctx,
                    session_id,
                    &operation_id,
                    &revision,
                    &artifact,
                )?;
                append_operation_result(&mut context, &linked, &operation_id, text)?;
            }
            input => append_context_fact(&mut context, store, artifacts, ctx, session_id, input)?,
        }
    }
    context
        .validate()
        .map_err(|error| invalid(format!("{error:?}")))?;
    let bytes = serde_json::to_vec(&context).map_err(invalid)?;
    let staged = artifacts
        .stage_host_bytes(
            store,
            &bytes,
            json!({"kind":"ProviderOperationUpdateContext",
        "sessionId":session_id,"binding":binding,"observedSequence":observed}),
        )?
        .map_err(invalid)?;
    let staged_for_write = staged.clone();
    let artifacts_for_write = artifacts.clone();
    let ctx_for_write = ctx.clone();
    let session_for_write = session_id.clone();
    let binding_for_write = binding.clone();
    let source_for_write = source.clone();
    let committed = run_write(store, WriteOptions::observed(), move |tx| {
        let session = tx
            .sessions()
            .session(&session_for_write)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.context_epoch != binding_for_write.context_epoch.get()
            || (session.last_durable_sequence() != observed
                && !(ctx_for_write.workspace_reply().is_some()
                    && workspace_input_tail(tx.sessions(), &session, observed, true)?))
            || ctx_for_write.session_id() != Some(&session_for_write)
            || tx.store().store_id != *ctx_for_write.store_id()
            || tx.store().restore_epoch != ctx_for_write.restore_epoch().get()
            || tx.actors().actor_kind(ctx_for_write.principal())?
                != Some(ctx_for_write.principal_kind())
            || !matches!(
                ctx_for_write.principal_kind(),
                PrincipalKind::Host | PrincipalKind::Agent
            )
            || session.closed()
        {
            return Err(StorageError::ScopeDenied);
        }
        if ctx_for_write.principal_kind() == PrincipalKind::Agent {
            let principal = tx
                .authority()
                .principal(ctx_for_write.principal())?
                .ok_or(StorageError::ScopeDenied)?;
            if !principal.active
                || session.agent_id != *ctx_for_write.principal()
                || principal
                    .project_id
                    .as_ref()
                    .is_some_and(|project| session.project_id.as_ref() != Some(project))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        let previous_head = tx.sessions().provider_context_head(&session_for_write)?;
        if let Some(head) = &previous_head {
            if head.context_epoch > binding_for_write.context_epoch.get() {
                return Err(StorageError::ScopeDenied);
            }
            if head.context_epoch == binding_for_write.context_epoch.get() {
                if head.observed_sequence == observed
                    && head.kind == "ProviderOperationUpdateContext"
                    && head.binding == json!(binding_for_write)
                {
                    let artifact: ArtifactRef =
                        serde_json::from_value(head.artifact.clone()).map_err(invalid)?;
                    if ctx_for_write.workspace_reply().is_none()
                        || tx
                            .artifacts()
                            .version(&artifact.version_id)?
                            .is_some_and(|version| {
                                version.source["derived"]["workspaceReply"]
                                    == json!(ctx_for_write.invocation_id())
                            })
                    {
                        return Ok((artifact, false));
                    }
                }
                if head.observed_sequence != after || head.artifact != json!(source_for_write) {
                    return Err(StorageError::ScopeDenied);
                }
            }
        }
        let scope = session
            .project_id
            .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
        let root = crate::context_epoch::epoch_root(
            tx.sessions(),
            &session_for_write,
            binding_for_write.context_epoch.get(),
        )?;
        let mut provenance = json!({"kind":"ProviderOperationUpdateContext","sessionId":session_for_write,
            "binding":binding_for_write,"observedSequence":observed,"epochRoot":root});
        if let Some(reply) = ctx_for_write.workspace_reply() {
            provenance["workspaceReply"] = json!(ctx_for_write.invocation_id());
            provenance["workspaceUserSequence"] = json!(reply.user_sequence);
        }
        let version = artifacts_for_write.commit_host_bytes_in_scope(
            tx,
            &staged_for_write,
            HostArtifactPublication {
                title: "Provider operation update context",
                media_type: "application/vnd.devworks.provider-context+json",
                provenance,
                scope,
                owner: ctx_for_write.principal().clone(),
            },
        )?;
        let artifact = version_ref(&version);
        let revision = previous_head
            .as_ref()
            .map_or(Some(1), |head| head.revision.checked_add(1))
            .ok_or_else(|| invalid("provider context head revision exhausted"))?;
        tx.sessions().put_provider_context_head(
            &StoredProviderContextHead {
                session_id: session_for_write.clone(),
                context_epoch: binding_for_write.context_epoch.get(),
                observed_sequence: observed,
                kind: "ProviderOperationUpdateContext".into(),
                attempt_id: None,
                binding: json!(binding_for_write),
                artifact: json!(artifact),
                revision,
            },
            previous_head.as_ref().map(|head| head.revision),
        )?;
        Ok((artifact, true))
    });
    artifacts.settle_host_bytes(store, &staged, matches!(&committed, Ok((_, true))));
    committed.map(|(artifact, _)| artifact)
}

/// Build the exact frame sent to the application gateway for a recorded native call. The
/// stable key makes a retried command find its original receipt after a crash or lost reply.
pub(crate) fn frame(
    session: &Id,
    call: &ToolCallKey,
    descriptor: &'static OperationDescriptor,
    mode: Mode,
    revision: SchemaRevision,
    arguments: Value,
) -> Result<Vec<u8>, &'static str> {
    call.validate()?;
    let identity = format!(
        "tool-{}",
        sha256_hex(
            format!(
                "{}\0{}\0{}\0{}",
                session.as_str(),
                call.attempt_id.0.as_str(),
                call.native_call_id,
                call.ordinal.as_str()
            )
            .as_bytes()
        )
    );
    frame_as(identity, descriptor, mode, revision, arguments)
}

pub(crate) use devworks_core::admission::frame_tool as frame_as;

/// Where a dispatch stands after its synchronous part.
pub(crate) enum DispatchStep {
    Answered(BatchOutcome),
    /// An `agents.receive` with nothing to read yet: it holds no thread while it waits.
    Parked(Box<ParkedReceive>),
}

/// A dispatched `agents.receive` waiting for a message, with what the call needs to record its
/// response once the wait ends.
pub(crate) struct ParkedReceive {
    pub(crate) wait: Box<ReceiveWait>,
    guard: Option<GuardedCall>,
    _guard_owner: Option<guards::DispatchOwner>,
    descriptor: &'static OperationDescriptor,
    raw: Vec<u8>,
    ctx: InvocationContext,
    session_id: Id,
    pub(crate) key: ToolCallKey,
}
impl ParkedReceive {
    /// Waits without holding a thread, then records the call's response. Store reads, the
    /// decision and the recording run on blocking threads; only the wake is awaited here.
    pub(crate) async fn finish(self, engine: &TurnEngine) -> Result<BatchOutcome, StorageError> {
        let Self {
            wait,
            guard,
            _guard_owner,
            descriptor,
            raw,
            ctx,
            session_id,
            key,
        } = self;
        let reply = engine.finish_receive(wait).await;
        let coordinator =
            CoordinatorObservation::new(&ctx, descriptor, Mode::Command, engine.clock.as_ref());
        let (store, artifacts, approvals) = (
            engine.store().clone(),
            engine.artifacts().clone(),
            engine.approvals().clone(),
        );
        match tokio::task::spawn_blocking(move || {
            let (outcome, bytes) =
                command_response(&approvals, store.as_ref(), &ctx, descriptor, &raw, reply)?;
            record_response(
                store.as_ref(),
                &artifacts,
                &ctx,
                &session_id,
                &key,
                outcome,
                ResponsePayload {
                    guard,
                    bytes,
                    document: None,
                    skill_read: None,
                    coordinator,
                },
            )
        })
        .await
        {
            Ok(result) => result,
            Err(error) => std::panic::resume_unwind(error.into_panic()),
        }
    }
}

/// Execute one durable, unanswered provider call through the same gateway used by UI and agent
/// tools. The call's recorded schema chooses the operation; provider arguments never choose it.
/// Command retries reuse the host key, so a lost reply cannot repeat the effect.
/// With `defer_receive`, a waiting `agents.receive` comes back parked instead of blocking the
/// calling thread.
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_step(
    engine: &TurnEngine,
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    schemas: &RegisteredSchemas,
    ctx: &InvocationContext,
    session_id: &Id,
    key: &ToolCallKey,
    cancellation: Option<&Cancellation>,
    defer_receive: bool,
) -> Result<DispatchStep, StorageError> {
    let (call, started, call_sequence, context_epoch, receipt) =
        read_snapshot(store, &ReadOptions::default(), |read| {
            let session = authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
            let row = read
                .sessions()
                .tool_call(session_id, &key.attempt_id.0, &key.native_call_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if row.ordinal != key.ordinal.get() || row.response_sequence.is_some() {
                return Err(StorageError::ScopeDenied);
            }
            let entry = read
                .sessions()
                .entries(session_id, row.call_sequence - 1, 1)?
                .into_iter()
                .next()
                .filter(|e| e.sequence == row.call_sequence)
                .ok_or(StorageError::ScopeDenied)?;
            let TranscriptBody::ToolCallRecorded { tool_call } =
                serde_json::from_value(entry.body).map_err(|_| StorageError::ScopeDenied)?
            else {
                return Err(StorageError::ScopeDenied);
            };
            if tool_call.call.attempt_id != key.attempt_id
                || tool_call.call.native_call_id != key.native_call_id
                || tool_call.call.ordinal != key.ordinal
                || tool_call.capability_id.as_str() != row.capability_id
            {
                return Err(StorageError::ScopeDenied);
            }
            let started = devworks_core::services::sessions::transcript::tool_dispatch_started(
                read.sessions(),
                session_id,
                key,
                row.call_sequence,
                session.last_durable_sequence(),
            )?;
            let receipt = provider_result(read, key.attempt_id.0.as_str())?;
            Ok((
                tool_call,
                started,
                row.call_sequence,
                session.context_epoch,
                receipt,
            ))
        })?;

    let plan = receipt.as_ref().and_then(|event| {
        event.payload.get("guardedPlan").map(|value| {
            serde_json::from_value(value.clone())
                .ok()
                .and_then(|p| GuardedCall::from_event(p, event, &call))
        })
    });
    let mut instructions_current = true;
    if !started || plan.is_some() {
        let (source, targets) = read_snapshot(store, &ReadOptions::default(), |read| {
            let attempt = read
                .usage()
                .inference_attempt(&key.attempt_id.0)?
                .ok_or(StorageError::ScopeDenied)?;
            if attempt.session_id.as_ref() != Some(session_id)
                || attempt.state != devworks_core::ports::storage::AttemptState::Settled
            {
                return Err(StorageError::ScopeDenied);
            }
            let event = receipt.as_ref().ok_or_else(|| {
                StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "tool dispatch waits for settled provider provenance",
                )
            })?;
            if event.kind != "ProviderResultRecorded"
                || event.payload["attemptId"] != json!(key.attempt_id)
                || event.payload["outcome"] != "ToolCallsReady"
                || event.payload["turnStartSequence"]
                    .as_i64()
                    .is_none_or(|start| start < 0 || start >= call_sequence)
            {
                return Err(StorageError::ScopeDenied);
            }
            let binding: NativeBinding = serde_json::from_value(event.payload["binding"].clone())
                .map_err(|_| StorageError::ScopeDenied)?;
            if binding.connection_id != attempt.connection_id
                || binding.model_id != attempt.catalog_model_id
                || format!("{:?}", binding.endpoint_profile) != attempt.endpoint_profile
                || (!started && binding.context_epoch.get() != context_epoch)
            {
                return Err(StorageError::ScopeDenied);
            }
            let source: ArtifactRef =
                serde_json::from_value(event.payload["sourceContext"].clone()).map_err(|_| {
                    StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "tool dispatch needs recorded instruction context",
                    )
                })?;
            let targets: Option<Vec<(Id, Vec<String>)>> =
                serde_json::from_value(event.payload["instructionTargets"].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
            Ok((source, targets))
        })?;
        let providers = engine.providers().ok_or_else(|| {
            StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "native provider unavailable",
            )
        })?;
        use crate::instruction_guard::InstructionMaterialError;
        match providers.verify_instruction_material(ctx, &source, targets.as_deref()) {
            Ok(_) => {}
            Err(
                InstructionMaterialError::SkillsChanged
                | InstructionMaterialError::GuidanceChanged
                | InstructionMaterialError::Storage(
                    StorageError::ScopeDenied | StorageError::ViewUnavailable,
                ),
            ) if started => instructions_current = false,
            Err(error) => return Err(error.into()),
        }
    }

    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(StorageError::Cancelled);
    }
    // Concurrent resumes share a dispatch marker. A local owner still submitting the
    // call must finish before recovery interprets an absent receipt as an uncertain effect.
    let mut guard_owner = plan
        .as_ref()
        .map(|_| guards::DispatchOwner::claim(ctx.store_id(), session_id, key))
        .transpose()?;
    let guard = match plan {
        None => None,
        Some(guard) => {
            let decision = if !instructions_current {
                guards::Decision::Refuse("guarded_context_changed")
            } else if let Some(bound) = &guard {
                let (ctx, session_id, key, bound) =
                    (ctx.clone(), session_id.clone(), key.clone(), bound.clone());
                run_write(store, WriteOptions::settlement(), move |tx| {
                    let session = authorized_session(
                        &mut *tx,
                        &ctx,
                        &session_id,
                        SessionActors::AgentsAndHosts,
                    )?;
                    bound.check(tx, &ctx, &session, &key)
                })?
            } else {
                guards::Decision::Refuse("invalid_guarded_plan")
            };
            match decision {
                guards::Decision::Allow => guard,
                _ if started => {
                    let Some(mut guard) = guard else {
                        return Err(guards::hold_unknown(store, ctx, session_id, key)?);
                    };
                    let Some(outcome) =
                        guards::settled_outcome(store, artifacts, schemas, ctx, session_id, &call)?
                    else {
                        return Err(guards::hold_unknown(store, ctx, session_id, key)?);
                    };
                    guard.recovered_after_stop = true;
                    return record_response(
                        store,
                        artifacts,
                        ctx,
                        session_id,
                        key,
                        outcome,
                        ResponsePayload {
                            guard: Some(guard),
                            bytes: None,
                            document: None,
                            skill_read: None,
                            coordinator: None,
                        },
                    )
                    .map(DispatchStep::Answered);
                }
                guards::Decision::Wait => {
                    return Err(StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "guarded call awaits its prerequisite",
                    ));
                }
                guards::Decision::Refuse(code) => {
                    return record_response(
                        store,
                        artifacts,
                        ctx,
                        session_id,
                        key,
                        failed(code).0,
                        ResponsePayload {
                            guard,
                            bytes: None,
                            document: None,
                            skill_read: None,
                            coordinator: None,
                        },
                    )
                    .map(DispatchStep::Answered);
                }
            }
        }
    };
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(StorageError::Cancelled);
    }
    let mut document = None;
    let mut coordinator = None;
    let mut skill_read = None;
    let (outcome, bytes) = if call.capability_id.as_str().starts_with("mcp/") {
        let alias = schemas
            .selected_mcp_tools(ctx)?
            .into_iter()
            .find(|alias| {
                alias.capability_id == call.capability_id
                    && alias.input_schema.schema_id == call.input_schema.schema_id
                    && alias.input_schema.revision == call.input_schema.revision
                    && alias.input_schema.sha256 == call.input_schema.sha256
            })
            .ok_or_else(|| {
                StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "recorded MCP tool binding is no longer selected",
                )
            })?;
        let raw = artifacts
            .read_exact(store, ctx, &call.arguments, 8 * 1024 * 1024)
            .map_err(artifact_read_fault)?
            .0;
        let arguments = devworks_core::framing::parse(&raw)
            .map_err(|_| invalid("recorded MCP tool arguments are invalid"))?;
        let guarded_recovery =
            mark_dispatch_started(store, ctx, session_id, key, cancellation, guard.as_ref())?;
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(StorageError::Cancelled);
        }
        let service = engine.mcp_service().ok_or_else(|| {
            StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "native MCP client unavailable",
            )
        })?;
        if guarded_recovery {
            let id = devworks_core::services::mcp::tool_operation_id(session_id, key);
            guards::require_operation(store, ctx, session_id, key, &id)?;
        }
        match service.queue_selected_tool(ctx, key, &alias, arguments) {
            Ok(operation_id) => accepted(
                serde_json::to_vec(&json!({"operationId": operation_id})).map_err(invalid)?,
                operation_id,
            ),
            Err(StorageError::InvalidRecord(_)) => failed("tool_invalid_arguments"),
            Err(error) => return Err(error),
        }
    } else if let Some(alias) =
        crate::native_aliases::Alias::from_capability(call.capability_id.as_str())
    {
        let raw = artifacts
            .read_exact(store, ctx, &call.arguments, 8 * 1024 * 1024)
            .map_err(artifact_read_fault)?
            .0;
        let args = devworks_core::framing::parse(&raw)
            .map_err(|_| invalid("recorded analysis tool arguments are invalid"))?;
        let recovering =
            mark_dispatch_started(store, ctx, session_id, key, cancellation, guard.as_ref())?;
        // Composite aliases that require a command can have partial writes without
        // a single command receipt for the outer call.
        if recovering && !alias.selected(|_, mode| mode == Mode::Query) {
            return Err(guards::hold_unknown(store, ctx, session_id, key)?);
        }
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(StorageError::Cancelled);
        }
        match schemas.dispatch_native_alias(
            engine,
            ctx,
            &call.capability_id,
            &call.input_schema,
            &ReadOptions {
                cancellation: cancellation.cloned(),
                deadline_ms: None,
            },
            &args,
        ) {
            Ok(value) => completed(serde_json::to_vec(&value).map_err(invalid)?),
            Err(StorageError::InvalidRecord(reason)) => failed(&reason),
            Err(error) => return Err(error),
        }
    } else if engine.packages().is_some()
        && crate::package_tools::is_package_tool(store, call.capability_id.as_str())
    {
        // A package tool runs as its own durable operation; the response records it accepted.
        // The dispatch marker commits first: once the operation is runnable, a cancellation can
        // no longer record the call cancelled before dispatch.
        let guarded_recovery =
            mark_dispatch_started(store, ctx, session_id, key, cancellation, guard.as_ref())?;
        let bytes = artifacts
            .read_exact(store, ctx, &call.native_item, 1024 * 1024)
            .map_err(artifact_read_fault)?
            .0;
        let native: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
        let wire_name = native_wire_name(&native)?;
        if guarded_recovery {
            let id = devworks_core::services::packages::invoke::tool_operation_id(session_id, key);
            guards::require_operation(store, ctx, session_id, key, &id)?;
        }
        match crate::package_tools::queue_bound(store, schemas, ctx, session_id, &call, wire_name) {
            Ok(operation_id) => accepted(
                serde_json::to_vec(&json!({"operationId": operation_id})).map_err(invalid)?,
                operation_id,
            ),
            // Not a selected, verified tool of the active version: nothing was queued.
            Err(StorageError::ScopeDenied) => failed("package_tool_unavailable"),
            // Recovery queues the same call again under its stable operation identity.
            Err(error) => return Err(error),
        }
    } else {
        let result = match selected_builtin(schemas, &call) {
            Ok((descriptor, mode, revision)) => {
                // Missing or unreadable input material is a recovery hold. It must not become a
                // permanent Failed response just because the local artifact read is unavailable.
                let bytes = artifacts
                    .read_exact(store, ctx, &call.arguments, 8 * 1024 * 1024)
                    .map_err(artifact_read_fault)?
                    .0;
                match devworks_core::framing::parse(&bytes) {
                    Ok(args) => frame(session_id, key, descriptor, mode, revision, args)
                        .map(|raw| (descriptor, mode, raw)),
                    Err(_) => Err("invalid tool arguments"),
                }
            }
            // A recorded alias whose implementation is not composed here (for example a package
            // tool) is not a provider argument error. Leave it unanswered for a qualified dispatcher
            // rather than permanently closing the call with a false failure.
            Err(_) => {
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "recorded tool binding unavailable",
                ));
            }
        };
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(StorageError::Cancelled);
        }
        let guarded_recovery = if result.is_ok() {
            let replay =
                mark_dispatch_started(store, ctx, session_id, key, cancellation, guard.as_ref())?;
            if cancellation.is_some_and(Cancellation::is_cancelled) {
                return Err(StorageError::Cancelled);
            }
            replay
        } else {
            false
        };
        match result {
            Ok((descriptor, Mode::Query, raw)) => {
                let search = capture_document_search(store, ctx, descriptor, &raw)?;
                match engine.query_with(
                    ctx,
                    descriptor.name,
                    &raw,
                    &ReadOptions {
                        cancellation: cancellation.cloned(),
                        deadline_ms: None,
                    },
                ) {
                    Ok(reply @ DomainQueryReply::Result { .. }) => {
                        skill_read = opened_skill(&reply);
                        document = DocumentToolOutput::from_query(descriptor, search, &reply)?;
                        if document.is_none() {
                            coordinator = CoordinatorObservation::new(
                                ctx,
                                descriptor,
                                Mode::Query,
                                engine.clock.as_ref(),
                            );
                        }
                        completed(serde_json::to_vec(&reply).map_err(invalid)?)
                    }
                    Ok(DomainQueryReply::Rejected { fault, .. }) => {
                        if fault.code == DomainErrorCode::Cancelled
                            && cancellation.is_some_and(Cancellation::is_cancelled)
                        {
                            // The marker was already durable. Keep this call available for recovery;
                            // a cancellation cannot retroactively prove no query effect occurred.
                            return Err(StorageError::Cancelled);
                        }
                        if fault.code == DomainErrorCode::ApprovalRequired {
                            // A saved-operation approval carries and replays commands only, so no
                            // approval can be staged for a query. Answer the call at once: the query
                            // did not run and only a person can run it.
                            failed(QUERY_APPROVAL_REQUIRED)
                        } else if let Some(blocked) = blocked_outcome(&fault)? {
                            (blocked, None)
                        } else if needs_recovery(fault.retry) {
                            return Err(StorageError::unavailable(
                                Unavailable::UnsupportedRuntime,
                                "tool query requires retry or reconciliation",
                            ));
                        } else {
                            failed(&format!("domain_{:?}", fault.code))
                        }
                    }
                    Err(_) => {
                        return Err(StorageError::unavailable(
                            Unavailable::UnsupportedRuntime,
                            "tool query gateway failed before a durable response",
                        ));
                    }
                }
            }
            Ok((descriptor, Mode::Command, raw)) => {
                if guarded_recovery {
                    let request = admission::decode(
                        Selection {
                            operation: descriptor.name,
                            mode: Mode::Command,
                        },
                        &raw,
                    )
                    .map_err(|_| StorageError::ScopeDenied)?;
                    if !read_snapshot(store, &ReadOptions::default(), |s| {
                        Ok(request.matching_receipt(s.receipts(), ctx)?.is_some())
                    })? {
                        return Err(guards::hold_unknown(store, ctx, session_id, key)?);
                    }
                }
                let reply = if defer_receive && descriptor.name == "agents.receive" {
                    match engine.begin_receive(
                        ctx,
                        &raw,
                        WriteOptions {
                            cancellation: cancellation.cloned(),
                            ..WriteOptions::command()
                        },
                    ) {
                        ReceiveStart::Answered(reply) => reply,
                        ReceiveStart::Waiting(wait) => {
                            return Ok(DispatchStep::Parked(Box::new(ParkedReceive {
                                wait,
                                guard,
                                _guard_owner: guard_owner.take(),
                                descriptor,
                                raw,
                                ctx: ctx.clone(),
                                session_id: session_id.clone(),
                                key: key.clone(),
                            })));
                        }
                    }
                } else {
                    engine.admitter.command_with(
                        ctx,
                        descriptor.name,
                        &raw,
                        WriteOptions {
                            cancellation: cancellation.cloned(),
                            ..WriteOptions::command()
                        },
                    )
                };
                coordinator = CoordinatorObservation::new(
                    ctx,
                    descriptor,
                    Mode::Command,
                    engine.clock.as_ref(),
                );
                command_response(engine.approvals(), store, ctx, descriptor, &raw, reply)?
            }
            Err(_) => failed("tool_invalid_arguments"),
        }
    };
    if guard.is_some() && matches!(outcome, ToolOutcome::OutcomeUnknown { .. }) {
        return Err(guards::hold_unknown(store, ctx, session_id, key)?);
    }
    if guard.is_some()
        && let ToolOutcome::OperationAccepted { operation_id, .. } = &outcome
    {
        let state = read_snapshot(store, &ReadOptions::default(), |s| {
            Ok(s.operations().operation(operation_id)?.map(|op| op.state))
        })?;
        match state {
            Some(
                OperationState::ObservedComplete
                | OperationState::Failed
                | OperationState::CancelledBeforeDispatch,
            ) => {}
            None | Some(OperationState::OutcomeUnknown | OperationState::NeedsInput) => {
                return Err(guards::hold_unknown(store, ctx, session_id, key)?);
            }
            _ => {
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "guarded call awaits its journaled operation",
                ));
            }
        }
    }
    record_response(
        store,
        artifacts,
        ctx,
        session_id,
        key,
        outcome,
        ResponsePayload {
            guard,
            bytes,
            document,
            skill_read,
            coordinator,
        },
    )
    .map(DispatchStep::Answered)
}

struct ResponsePayload {
    guard: Option<GuardedCall>,
    bytes: Option<Vec<u8>>,
    document: Option<DocumentToolOutput>,
    skill_read: Option<RecordedSkillRead>,
    coordinator: Option<CoordinatorObservation>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
enum CoordinatorOutcomeKind {
    ObservedResult,
    ToolAttempt,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CoordinatorObservation {
    operation: String,
    outcome_kind: CoordinatorOutcomeKind,
    observed_at_ms: Counter,
}

impl CoordinatorObservation {
    fn new(
        ctx: &InvocationContext,
        descriptor: &OperationDescriptor,
        mode: Mode,
        clock: &dyn Clock,
    ) -> Option<Self> {
        ctx.workspace_reply().map(|_| Self {
            operation: descriptor.name.into(),
            outcome_kind: match mode {
                Mode::Query => CoordinatorOutcomeKind::ObservedResult,
                Mode::Command => CoordinatorOutcomeKind::ToolAttempt,
            },
            observed_at_ms: clock.now_ms(),
        })
    }
}

/// Supply host evidence alongside the provider-facing result. The result artifact remains the
/// canonical gateway reply, and replay never invents a new observation time for saved bytes.
fn coordinator_tool_result(
    text: String,
    provenance: &Value,
    session: &Id,
    capability: &str,
    call: &ToolCallKey,
    response_sequence: i64,
    artifact: &ArtifactRef,
) -> Result<String, StorageError> {
    let derived = &provenance["derived"];
    if provenance["principalKind"] != "Host"
        || derived["kind"] != "ToolResult"
        || derived["sessionId"] != session.as_str()
        || artifact.media_type != "application/json"
    {
        return Ok(text);
    }
    let Ok(observation) =
        serde_json::from_value::<CoordinatorObservation>(derived["coordinatorObservation"].clone())
    else {
        return Ok(text);
    };
    let Some((operation, selected_mode)) = crate::providers::schemas::builtin_operation(capability)
    else {
        return Ok(text);
    };
    if observation.operation != operation
        || derived["call"] != serde_json::to_value(call).map_err(invalid)?
    {
        return Ok(text);
    }
    let Ok(mut reply) = serde_json::from_str::<Value>(&text) else {
        return Ok(text);
    };
    let confirmed = match observation.outcome_kind {
        CoordinatorOutcomeKind::ObservedResult => {
            selected_mode != Some(Mode::Command)
                && reply["kind"] == "Result"
                && reply["result"]["kind"] == operation
        }
        CoordinatorOutcomeKind::ToolAttempt => {
            selected_mode != Some(Mode::Query)
                && reply["kind"] == "Recorded"
                && matches!(
                    reply["receipt"]["decision"]["kind"].as_str(),
                    Some("Applied" | "NoChange" | "Accepted")
                )
        }
    };
    if !confirmed {
        return Ok(text);
    }
    reply["coordinatorEvidence"] = json!({
        "observation": observation,
        "sessionId": session,
        "transcriptSequence": response_sequence.to_string(),
        "resultArtifact": artifact,
    });
    serde_json::to_string(&reply).map_err(invalid)
}

fn capture_document_search(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    descriptor: &'static OperationDescriptor,
    raw: &[u8],
) -> Result<Option<DocumentSearchWitness>, StorageError> {
    if descriptor.name != "documents.search" {
        return Ok(None);
    }
    let decoded = admission::decode(
        Selection {
            operation: descriptor.name,
            mode: Mode::Query,
        },
        raw,
    )
    .map_err(|_| invalid("selected document query lost its scope"))?;
    let OperationInput::Documents(documents::Input::Search(request)) = decoded.input else {
        return Err(invalid("document result does not match the selected query"));
    };
    read_snapshot(store, &ReadOptions::default(), |read| {
        DocumentSearchWitness::capture(read, ctx, &request.scope, &request.versions)
    })
}

/// Only typed responses from the selected document gateway can become document evidence.
enum DocumentToolOutput {
    Retrieval {
        descriptor: &'static OperationDescriptor,
        search: Option<DocumentSearchWitness>,
        citations: Vec<Citation>,
    },
    ArtifactText {
        descriptor: &'static OperationDescriptor,
        reference: ArtifactRef,
    },
}

impl DocumentToolOutput {
    fn from_query(
        descriptor: &'static OperationDescriptor,
        search: Option<DocumentSearchWitness>,
        reply: &DomainQueryReply,
    ) -> Result<Option<Self>, StorageError> {
        let DomainQueryReply::Result { result, .. } = reply else {
            return Ok(None);
        };
        let citations = match result {
            OperationResult::DocumentsSearch { value } => value
                .passages
                .iter()
                .map(|passage| passage.citation.clone())
                .collect(),
            OperationResult::DocumentsResolveCitation { value } => vec![value.citation.clone()],
            OperationResult::ArtifactsRead {
                value: ArtifactReadContent::Text { artifact, .. },
            } => {
                return Ok(Some(Self::ArtifactText {
                    descriptor,
                    reference: artifact.clone(),
                }));
            }
            _ => return Ok(None),
        };
        Ok(Some(Self::Retrieval {
            descriptor,
            search,
            citations,
        }))
    }

    fn record(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        session: &StoredSession,
    ) -> Result<Option<DocumentEvidence>, StorageError> {
        let descriptor = match self {
            Self::Retrieval { descriptor, .. } | Self::ArtifactText { descriptor, .. } => {
                descriptor
            }
        };
        let policy = policy::resolve_policy(tx.configuration(), ctx.project_id())?;
        let principal = tx.authority().principal(ctx.principal())?;
        let binding = descriptor
            .binding(Mode::Query)
            .ok_or_else(|| invalid("missing evidence query binding"))?;
        if !matches!(
            policy::registered_tool_visibility(
                ctx,
                principal.as_ref(),
                &policy,
                descriptor,
                binding,
                binding.effect,
            ),
            Verdict::Allow
        ) {
            return Err(StorageError::ScopeDenied);
        }
        match self {
            Self::Retrieval {
                search, citations, ..
            } => {
                if descriptor.name == "documents.search" {
                    let Some(search) = search else {
                        return Err(StorageError::ScopeDenied);
                    };
                    if !search.holds(tx, ctx)? {
                        return Err(StorageError::ScopeDenied);
                    }
                }
                let scope = search.as_ref().map(|search| search.scope().clone());
                DocumentEvidence::record(tx, ctx, session, scope, citations)?
                    .map(Some)
                    .ok_or(StorageError::ScopeDenied)
            }
            Self::ArtifactText { reference, .. } => {
                DocumentEvidence::inherit_from(tx, ctx, session, reference)
            }
        }
    }
}

/// Records the one response of a dispatched call (staging its result bytes as an artifact).
#[allow(
    clippy::too_many_arguments,
    reason = "A response belongs to the exact call, activation and tool owner"
)]
fn record_response(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    key: &ToolCallKey,
    outcome: ToolOutcome,
    payload: ResponsePayload,
) -> Result<BatchOutcome, StorageError> {
    let staged =
        if let Some(bytes) = &payload.bytes {
            Some(artifacts.stage_host_bytes(store, bytes,
            json!({"kind":"ToolResult","sessionId":session_id,"attemptId":key.attempt_id,
                "nativeCallId":key.native_call_id}))?
            .map_err(invalid)?)
        } else {
            None
        };
    let staged_for_write = staged.clone();
    let artifacts_for_write = artifacts.clone();
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    let key = key.clone();
    let committed = run_write(store, WriteOptions::settlement(), move |tx| {
        let mut outcome = outcome.clone();
        let session =
            authorized_session(&mut *tx, &ctx, &session_id, SessionActors::AgentsAndHosts)?;
        let recheck = payload
            .document
            .as_ref()
            .map_or(Ok(None), |document| document.record(tx, &ctx, &session));
        let mut provenance = json!({"kind":"ToolResult","sessionId":session_id,"call":key, (SKILL_READ_FIELD): payload.skill_read});
        let mut document_source = None;
        let document_result = matches!(&recheck, Ok(Some(_)));
        let can_publish = match recheck {
            Ok(None) => true,
            Ok(Some(evidence)) => {
                provenance["documentEvidence"] = serde_json::to_value(evidence).map_err(invalid)?;
                true
            }
            Err(StorageError::ScopeDenied) => {
                outcome = failed("document_evidence_unavailable").0;
                false
            }
            Err(error) => return Err(error),
        };
        let published = can_publish && staged_for_write.is_some();
        if let Some(staged) = staged_for_write.as_ref().filter(|_| can_publish) {
            if let Some(observation) = &payload.coordinator {
                provenance["coordinatorObservation"] =
                    serde_json::to_value(observation).map_err(invalid)?;
            }
            let scope = session
                .project_id
                .clone()
                .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
            let version = artifacts_for_write.commit_host_bytes_in_scope(
                tx,
                staged,
                HostArtifactPublication {
                    title: "Tool result",
                    media_type: if document_result {
                        MEDIA_TYPE
                    } else {
                        "application/json"
                    },
                    provenance,
                    scope,
                    owner: ctx.principal().clone(),
                },
            )?;
            let reference = version_ref(&version);
            if document_result {
                document_source = Some(ContextSourceInput {
                    source_id: version.artifact_id,
                    kind: CONTEXT_SOURCE_KIND.into(),
                    source_revision: version.version_no,
                    artifact: Some(reference.clone()),
                    token_estimate: reference.byte_length.get().div_euclid(4),
                    disposition: SourceDisposition::Included,
                });
            }
            match &mut outcome {
                ToolOutcome::Completed { artifacts }
                | ToolOutcome::OperationAccepted { artifacts, .. } => {
                    *artifacts = vec![reference];
                }
                _ => return Err(invalid("tool result artifact without successful outcome")),
            }
        }
        let recorded_bytes = payload.bytes.as_deref().filter(|_| published);
        devworks_core::services::evals::production_tools::record_for(
            tx,
            Some(&ctx),
            &session_id,
            &key,
            &outcome,
            recorded_bytes,
        )?;
        let session = tx
            .sessions()
            .session(&session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if let Some(guard) = &payload.guard {
            let call = tx
                .sessions()
                .tool_call(&session_id, &key.attempt_id.0, &key.native_call_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let dispatched = devworks_core::services::sessions::transcript::tool_dispatch_started(
                tx.sessions(),
                &session_id,
                &key,
                call.call_sequence,
                session.last_durable_sequence(),
            )?;
            guard.record(tx, &ctx, &session, &key, &outcome, dispatched)?;
        }
        let batch = turn::batch_of(
            &session_id,
            tx.new_id(IdKind::TranscriptBatch),
            session.context_epoch,
            session.next_sequence,
            vec![TranscriptBody::ToolResponseRecorded {
                call: key.clone(),
                outcome,
            }],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        let mut batch = SessionBatch::entries(batch);
        batch.context_sources.extend(document_source);
        match SessionWriter::append_in(tx, &ctx, &batch)? {
            accepted @ (BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_)) => {
                Ok((accepted, published))
            }
            BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
        }
    });
    if let Some(staged) = &staged {
        artifacts.settle_host_bytes(store, staged, matches!(&committed, Ok((_, true))));
    }
    committed.map(|(outcome, _)| outcome)
}

fn mark_dispatch_started(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    key: &ToolCallKey,
    cancellation: Option<&Cancellation>,
    guard: Option<&GuardedCall>,
) -> Result<bool, StorageError> {
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    let key = key.clone();
    let cancellation = cancellation.cloned();
    let guard = guard.cloned();
    run_write(store, WriteOptions::settlement(), move |tx| {
        mark_started_in(
            tx,
            &ctx,
            &session_id,
            &key,
            cancellation.as_ref(),
            guard.as_ref(),
        )
    })
}

fn mark_started_in(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    session_id: &Id,
    key: &ToolCallKey,
    cancellation: Option<&Cancellation>,
    guard: Option<&GuardedCall>,
) -> Result<bool, StorageError> {
    if cancellation.is_some_and(Cancellation::is_cancelled) {
        return Err(StorageError::Cancelled);
    }
    let session = authorized_session(&mut *tx, ctx, session_id, SessionActors::AgentsAndHosts)?;
    if let Some(g) = guard
        && !matches!(g.check(tx, ctx, &session, key)?, guards::Decision::Allow)
    {
        return Err(StorageError::Busy);
    }
    let row = tx
        .sessions()
        .tool_call(session_id, &key.attempt_id.0, &key.native_call_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if row.ordinal != key.ordinal.get() || row.response_sequence.is_some() {
        return Err(StorageError::ScopeDenied);
    }
    if devworks_core::services::sessions::transcript::tool_dispatch_started(
        &*tx.sessions(),
        session_id,
        key,
        row.call_sequence,
        session.last_durable_sequence(),
    )? {
        return Ok(guard.is_some());
    }
    let batch = turn::batch_of(
        session_id,
        tx.new_id(IdKind::TranscriptBatch),
        session.context_epoch,
        session.next_sequence,
        vec![TranscriptBody::ToolDispatchStarted { call: key.clone() }],
        || tx.new_id(IdKind::TranscriptEntry),
    );
    match SessionWriter::append_in(tx, ctx, &SessionBatch::entries(batch))? {
        BatchOutcome::Accepted(_) => Ok(false),
        BatchOutcome::Replayed(_) => Err(invalid("tool dispatch marker unexpectedly replayed")),
        BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
    }
}

/// A cancellation is final only when its response commits before the dispatch marker. Once
/// started, a same-key recovery or explicit effect reconciliation must settle the call.
pub(crate) fn cancel_before_dispatch(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
    key: &ToolCallKey,
) -> Result<BatchOutcome, StorageError> {
    let ctx = ctx.clone();
    let session_id = session_id.clone();
    let key = key.clone();
    run_write(store, WriteOptions::settlement(), move |tx| {
        let session =
            authorized_session(&mut *tx, &ctx, &session_id, SessionActors::AgentsAndHosts)?;
        let batch = turn::batch_of(
            &session_id,
            tx.new_id(IdKind::TranscriptBatch),
            session.context_epoch,
            session.next_sequence,
            vec![TranscriptBody::ToolResponseRecorded {
                call: key,
                outcome: ToolOutcome::CancelledBeforeDispatch,
            }],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        match SessionWriter::append_in(tx, &ctx, &SessionBatch::entries(batch))? {
            accepted @ BatchOutcome::Accepted(_) => Ok(accepted),
            BatchOutcome::Refused(
                devworks_core::services::sessions::transcript::BatchRefusal::DispatchStarted,
            ) => Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "tool dispatch already started; reconcile effect before cancellation",
            )),
            BatchOutcome::Replayed(_) | BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
        }
    })
}

const OPERATION_MOVED: &str = "tool operation changed during update publication";

/// Appends the decision on an approval staged for an agent's refused call, or the outcome of its
/// readmitted command, to that agent's session as an update of the call's operation. A failure
/// here loses nothing: the operation journal holds the state, and the agent's next wake
/// reconciles every linked operation into its context.
pub(crate) fn publish_held_update(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    approval: &Id,
) {
    if let Ok(Some((ctx, session, operation, state))) =
        devworks_core::services::approvals::held::held_target(store, approval)
        && state != OperationState::IntentRecorded
    {
        let _ = record_operation_update(store, artifacts, &ctx, &session, &operation);
    }
}

/// Append a later operation state as a separate fact. The accepted tool receipt and its first
/// response stay immutable; repeated recovery of the same journal revision is a no-op. An
/// operation that advances between the read and the write is observed again, a bounded number
/// of times, rather than failing the caller's turn.
pub(crate) fn record_operation_update(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    operation_id: &OperationId,
) -> Result<Option<devworks_core::protocol::provider::ArtifactRef>, StorageError> {
    let mut remaining = 8;
    loop {
        match record_observed_operation_update(store, artifacts, ctx, session_id, operation_id) {
            Err(StorageError::StorageUnavailable { diagnostic, .. })
                if diagnostic == OPERATION_MOVED && remaining > 1 =>
            {
                remaining -= 1;
            }
            outcome => return outcome,
        }
    }
}

fn record_observed_operation_update(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    ctx: &InvocationContext,
    session_id: &Id,
    operation_id: &OperationId,
) -> Result<Option<devworks_core::protocol::provider::ArtifactRef>, StorageError> {
    if ctx.session_id() != Some(session_id) {
        return Err(StorageError::ScopeDenied);
    }
    // Apply the same current session gate even when the requested revision was already
    // published and this call will return without appending a batch.
    let observed = read_snapshot(store, &ReadOptions::default(), |read| {
        authorized_session(read, ctx, session_id, SessionActors::AgentsAndHosts)?;
        let linked = read.sessions().linked_operations(session_id, 500)?;
        if linked.len() == 500 {
            return Err(invalid("linked tool operations exceed scan bound"));
        }
        if !linked
            .iter()
            .any(|call| call.operation_id.as_ref() == Some(operation_id))
        {
            return Err(StorageError::ScopeDenied);
        }
        let operation = read
            .operations()
            .operation(operation_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let remote_content = (matches!(
            operation.capability.as_str(),
            "mcp.tool"
                | crate::package_tools::CAPABILITY
                | devworks_core::services::router::decisions::OPERATION
        ) && operation.state == OperationState::ObservedComplete)
            .then(|| {
                operation
                    .latest_attempt()?
                    .observations
                    .iter()
                    .rev()
                    .filter_map(|observation| {
                        observation
                            .get("effect")
                            .or_else(|| observation.get("reconciliation"))
                    })
                    .find(|effect| effect["outcome"] == "completed")
                    .and_then(|effect| effect.get("evidence").cloned())
            })
            .flatten();
        // A staged approval's decision and, once approved, the readmitted command's reply.
        let approval = (operation.capability
            == devworks_core::services::approvals::held::HELD_CAPABILITY)
            .then(|| operation.latest_attempt()?.observations.last().cloned())
            .flatten();
        Ok((
            operation.state,
            operation.revision,
            remote_content,
            approval,
        ))
    })?;
    let mut update = json!({
        "operationId": operation_id,
        "revision": observed.1,
        "state": observed.0,
        "untrustedRemoteContent": observed.2,
    });
    if let Some(approval) = observed.3 {
        update["approval"] = approval;
    }
    if observed.0 == OperationState::OutcomeUnknown {
        update["note"] = json!(
            "The outcome is unknown: the call may or may not have taken effect. It is held for \
             a person to reconcile and will not be retried automatically."
        );
    }
    let bytes = serde_json::to_vec(&update).map_err(invalid)?;
    let staged = artifacts
        .stage_host_bytes(
            store,
            &bytes,
            json!({"kind":"ToolOperationUpdate","sessionId":session_id,
                "operationId":operation_id,"revision":observed.1}),
        )?
        .map_err(invalid)?;
    let staged_for_write = staged.clone();
    let artifacts_for_write = artifacts.clone();
    let ctx_for_write = ctx.clone();
    let session_for_write = session_id.clone();
    let operation_for_write = operation_id.clone();
    let committed = run_write(store, WriteOptions::observed(), move |tx| {
        let session = tx
            .sessions()
            .session(&session_for_write)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed() {
            return Err(StorageError::ScopeDenied);
        }
        if tx.store().store_id != *ctx_for_write.store_id()
            || tx.store().restore_epoch != ctx_for_write.restore_epoch().get()
            || tx.actors().actor_kind(ctx_for_write.principal())?
                != Some(ctx_for_write.principal_kind())
            || !matches!(
                ctx_for_write.principal_kind(),
                PrincipalKind::Host | PrincipalKind::Agent
            )
        {
            return Err(StorageError::ScopeDenied);
        }
        if ctx_for_write.principal_kind() == PrincipalKind::Agent {
            let binding = tx
                .authority()
                .principal(ctx_for_write.principal())?
                .ok_or(StorageError::ScopeDenied)?;
            if !binding.active
                || session.agent_id != *ctx_for_write.principal()
                || binding
                    .project_id
                    .as_ref()
                    .is_some_and(|project| session.project_id.as_ref() != Some(project))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        let linked = tx.sessions().linked_operations(&session_for_write, 500)?;
        if linked.len() == 500 {
            return Err(invalid("linked tool operations exceed scan bound"));
        }
        let first_response = linked
            .iter()
            .filter(|call| call.operation_id.as_ref() == Some(&operation_for_write))
            .filter_map(|call| call.response_sequence)
            .min()
            .ok_or(StorageError::ScopeDenied)?;
        let operation = tx
            .operations()
            .operation(&operation_for_write)?
            .ok_or(StorageError::ScopeDenied)?;
        if (operation.state, operation.revision) != (observed.0, observed.1) {
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                OPERATION_MOVED,
            ));
        }
        let mut position = first_response;
        while position < session.last_durable_sequence() {
            if position - first_response >= 10_000 {
                return Err(invalid("operation update transcript exceeds scan bound"));
            }
            let page = tx.sessions().entries(&session_for_write, position, 500)?;
            if page.is_empty() {
                return Err(invalid("operation update transcript gap"));
            }
            for entry in page {
                if entry.sequence != position + 1 {
                    return Err(invalid("operation update transcript gap"));
                }
                position = entry.sequence;
                if entry.kind != "OperationUpdate" {
                    continue;
                }
                let TranscriptBody::OperationUpdate {
                    operation_id,
                    revision,
                    ..
                } = serde_json::from_value(entry.body).map_err(invalid)?
                else {
                    return Err(invalid("operation update kind mismatch"));
                };
                if operation_id == operation_for_write && revision.get() >= observed.1 {
                    return if revision.get() == observed.1 {
                        Ok(None)
                    } else {
                        Err(invalid("operation update revision regressed"))
                    };
                }
            }
        }
        let scope = session
            .project_id
            .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
        let version = artifacts_for_write.commit_host_bytes_in_scope(
            tx,
            &staged_for_write,
            HostArtifactPublication {
                title: "Tool operation update",
                media_type: "application/json",
                provenance: json!({"kind":"ToolOperationUpdate","sessionId":session_for_write,
                    "operationId":operation_for_write,"revision":observed.1}),
                scope,
                owner: ctx_for_write.principal().clone(),
            },
        )?;
        let reference = version_ref(&version);
        if update["untrustedRemoteContent"].is_null() && update.get("approval").is_none() {
            let mut owners = linked
                .iter()
                .filter(|call| call.operation_id.as_ref() == Some(&operation_for_write));
            if let Some(call) = owners.next()
                && owners.next().is_none()
            {
                devworks_core::services::evals::production_tools::record_operation_status(
                    tx,
                    &session_for_write,
                    call,
                    &operation,
                    &operation_update_rendered(&bytes)?,
                )?;
            }
        }
        let batch = turn::batch_of(
            &session_for_write,
            tx.new_id(IdKind::TranscriptBatch),
            session.context_epoch,
            session.next_sequence,
            vec![TranscriptBody::OperationUpdate {
                operation_id: operation_for_write.clone(),
                revision: devworks_core::protocol::Revision::new(observed.1).map_err(invalid)?,
                artifact: reference.clone(),
            }],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        match SessionWriter::append_in(tx, &ctx_for_write, &SessionBatch::entries(batch))? {
            BatchOutcome::Accepted(_) => Ok(Some(reference)),
            BatchOutcome::Replayed(_) => Err(invalid("operation update unexpectedly replayed")),
            BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
        }
    });
    artifacts.settle_host_bytes(store, &staged, matches!(&committed, Ok(Some(_))));
    committed
}

fn completed(bytes: Vec<u8>) -> (ToolOutcome, Option<Vec<u8>>) {
    (ToolOutcome::Completed { artifacts: vec![] }, Some(bytes))
}

fn accepted(bytes: Vec<u8>, operation_id: OperationId) -> (ToolOutcome, Option<Vec<u8>>) {
    (
        ToolOutcome::OperationAccepted {
            operation_id,
            artifacts: vec![],
        },
        Some(bytes),
    )
}

fn recorded_command(
    reply: &DomainCommandReply,
) -> Result<(ToolOutcome, Option<Vec<u8>>), StorageError> {
    let CommandReply::Recorded { receipt, .. } = reply else {
        return Err(invalid("expected recorded tool command"));
    };
    Ok(match &receipt.decision {
        DomainDecision::Refused { fault } if fault.code == DomainErrorCode::OutcomeUnknown => {
            let operation_id = receipt
                .operation_id
                .clone()
                .ok_or_else(|| invalid("unknown tool effect lacks operation identity"))?;
            (ToolOutcome::OutcomeUnknown { operation_id }, None)
        }
        DomainDecision::Refused { fault } => {
            if fault.code == DomainErrorCode::ApprovalRequired {
                // The provider transcript requires both the actual approval and waiting
                // operation IDs. A domain fault alone proves neither; keep this call pending
                // until the approval path can supply those identities.
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "tool command approval lacks a durable approval and operation identity",
                ));
            }
            match blocked_outcome(fault)? {
                Some(blocked) => (blocked, None),
                None if needs_recovery(fault.retry) => {
                    return Err(StorageError::unavailable(
                        Unavailable::UnsupportedRuntime,
                        "tool command refusal requires retry or reconciliation",
                    ));
                }
                None => failed(&format!("domain_{:?}", fault.code)),
            }
        }
        DomainDecision::Accepted { operation_id } => accepted(
            serde_json::to_vec(reply).map_err(invalid)?,
            operation_id.clone(),
        ),
        DomainDecision::Applied { .. } | DomainDecision::NoChange { .. } => {
            completed(serde_json::to_vec(reply).map_err(invalid)?)
        }
    })
}

/// Turns a command's gateway outcome into the response a tool call records. An outcome that
/// leaves the call unanswered is an error: the same host key is retried on recovery.
fn command_response(
    approvals: &Arc<ApprovalService>,
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    descriptor: &'static OperationDescriptor,
    raw: &[u8],
    reply: CommandOutcome,
) -> Result<(ToolOutcome, Option<Vec<u8>>), StorageError> {
    Ok(match reply {
        Ok(CommandReply::CommandStatusUnknown { .. }) => {
            // Same host key is retried on recovery until the gateway returns its receipt.
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "tool command status unknown",
            ));
        }
        Ok(CommandReply::ReceiptPurged { .. }) => {
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "tool command receipt purged before outcome reconciliation",
            ));
        }
        Ok(reply @ CommandReply::Recorded { .. }) if approval_refusal(&reply) => {
            held_approval(approvals, store, ctx, descriptor, raw)?
        }
        Ok(reply @ CommandReply::Recorded { .. }) => recorded_command(&reply)?,
        Ok(CommandReply::Rejected { code, retry, .. }) => {
            if needs_recovery(retry) {
                return Err(StorageError::unavailable(
                    Unavailable::UnsupportedRuntime,
                    "tool command rejection requires reconciliation",
                ));
            }
            failed(&format!("command_{code:?}"))
        }
        Err(_) => {
            return Err(StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                "tool command gateway failed before receipt reconciliation",
            ));
        }
    })
}

/// Whether a domain command refused the call because a person must approve it.
fn approval_refusal(reply: &DomainCommandReply) -> bool {
    matches!(reply, CommandReply::Recorded { receipt, .. }
        if matches!(&receipt.decision, DomainDecision::Refused { fault }
            if fault.code == DomainErrorCode::ApprovalRequired))
}

/// Stages the approval a person needs for this exact refused request and answers the call with
/// it, so the turn goes on; the decision reaches the agent later as an update of the operation.
/// A request no approval can carry is answered as failed rather than held.
fn held_approval(
    approvals: &Arc<ApprovalService>,
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    descriptor: &'static OperationDescriptor,
    raw: &[u8],
) -> Result<(ToolOutcome, Option<Vec<u8>>), StorageError> {
    let decoded = admission::decode(
        Selection {
            operation: descriptor.name,
            mode: Mode::Command,
        },
        raw,
    )
    .map_err(|_| invalid("refused tool frame"))?;
    let mut frame: Value = serde_json::from_slice(raw).map_err(invalid)?;
    // The saved input is the frame without its envelope; the approval re-frames it and binds the
    // refused request's digest, so the person reviews exactly what was refused.
    let input = match descriptor.envelope {
        Envelope::Domain => {
            let mut body = frame["body"].take();
            body.as_object_mut()
                .ok_or_else(|| invalid("refused tool body"))?
                .remove("kind");
            body
        }
        Envelope::Specialized { .. } => {
            let fields = frame
                .as_object_mut()
                .ok_or_else(|| invalid("refused tool frame"))?;
            for field in ["protocol", Mode::Command.key_member(), "schemaRevision"] {
                fields.remove(field);
            }
            frame
        }
    };
    match approvals.stage_held(
        store,
        ctx,
        descriptor.name,
        decoded.revision.0,
        &input,
        decoded.fingerprint.as_str(),
    ) {
        Ok(held) => Ok((
            ToolOutcome::ApprovalRequired {
                approval_id: held.approval_id,
                operation_id: held.operation_id,
            },
            None,
        )),
        Err(devworks_core::services::kernel::Failure::Refused(_)) => {
            Ok(failed("domain_ApprovalRequired"))
        }
        Err(devworks_core::services::kernel::Failure::Storage(error)) => Err(error),
    }
}

fn blocked_outcome(fault: &DomainFault) -> Result<Option<ToolOutcome>, StorageError> {
    if fault.code != DomainErrorCode::DependencyBlocked || fault.blocker_ids.0.is_empty() {
        return Ok(None);
    }
    if fault.blocker_ids.0.len() > 100 {
        return Err(StorageError::unavailable(
            Unavailable::UnsupportedRuntime,
            "blocked tool response exceeds transcript bound",
        ));
    }
    Ok(Some(ToolOutcome::DependencyBlocked {
        blocker_ids: fault.blocker_ids.0.clone(),
    }))
}

fn needs_recovery(retry: RetryAdvice) -> bool {
    matches!(
        retry,
        RetryAdvice::SameCommand
            | RetryAdvice::ResolveReceipt
            | RetryAdvice::ReconcileOperation
            | RetryAdvice::AfterBlockerClears
    )
}

/// The failure code an agent's query refused `ApprovalRequired` is answered with: the query was
/// not run, and a person must run it.
const QUERY_APPROVAL_REQUIRED: &str = "domain_ApprovalRequired-query_not_run-a_person_must_run_it";

fn failed(code: &str) -> (ToolOutcome, Option<Vec<u8>>) {
    (
        ToolOutcome::Failed {
            code: static_id(code),
        },
        None,
    )
}

fn selected_builtin(
    schemas: &RegisteredSchemas,
    call: &CompleteToolCall,
) -> Result<(&'static OperationDescriptor, Mode, SchemaRevision), StorageError> {
    schemas
        .builtin_binding(&call.capability_id, &call.input_schema)
        .ok_or(StorageError::ScopeDenied)
}
fn static_id(value: &str) -> Id {
    Id::new(value).expect("static tool error code")
}
fn invalid(error: impl ToString) -> StorageError {
    StorageError::InvalidRecord(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::protocol::CONTRACT;
    use devworks_core::protocol::{
        AttemptId, CommandId, CorrelationId, Counter, HoldId, Protocol, Receipt, Revision,
    };

    #[test]
    fn operation_update_uses_durable_identity_when_native_call_ids_repeat() {
        let first = OperationId(Id::new("operation-first").unwrap());
        let second = OperationId(Id::new("operation-second").unwrap());
        let result = |operation_id: Option<OperationId>| ContentBlock::ToolResult {
            call_id: "reused-call-id".into(),
            operation_id,
            content: vec![ResultBlock::Text {
                text: "initial".into(),
            }],
            is_error: false,
            cache: None,
        };
        let context = ProviderContext {
            version: 1,
            instructions: vec![],
            instruction_stamps: vec![],
            skill_stamp: None,
            lesson_stamp: None,
            messages: vec![Message {
                role: MessageRole::User,
                content: vec![result(Some(first.clone())), result(Some(second.clone()))],
            }],
            parameters: Default::default(),
        };
        let mut recovered: ProviderContext =
            serde_json::from_slice(&serde_json::to_vec(&context).unwrap()).unwrap();
        let linked = [StoredToolCall {
            session_id: Id::new("session").unwrap(),
            attempt_id: Id::new("attempt").unwrap(),
            native_call_id: "reused-call-id".into(),
            ordinal: 0,
            capability_id: "mcp.tool".into(),
            call_sequence: 1,
            response_sequence: Some(2),
            outcome: Some("OperationAccepted".into()),
            operation_id: Some(second.clone()),
        }];
        append_operation_result(&mut recovered, &linked, &second, "later update".into()).unwrap();
        let results = &recovered.messages[0].content;
        assert!(
            matches!(&results[0], ContentBlock::ToolResult { content, .. } if content.len() == 1)
        );
        assert!(
            matches!(&results[1], ContentBlock::ToolResult { content, .. } if content.len() == 2)
        );
        recovered.messages[0].content = vec![result(None), result(None)];
        assert!(
            append_operation_result(&mut recovered, &linked, &second, "ambiguous".into()).is_err()
        );
    }

    fn key(native: &str) -> ToolCallKey {
        ToolCallKey {
            attempt_id: AttemptId(Id::new("attempt").unwrap()),
            native_call_id: native.into(),
            ordinal: Counter::new(0).unwrap(),
        }
    }

    #[test]
    fn coordinator_evidence_requires_original_tool_provenance() {
        let session = static_id("test-session");
        let key = key("provider-call");
        let artifact: ArtifactRef = serde_json::from_value(json!({
            "artifactId": "result", "versionId": "version", "sha256": "a".repeat(64),
            "byteLength": "100", "mediaType": "application/json"
        }))
        .unwrap();
        let raw =
            r#"{ "kind": "Result", "result": { "kind": "issues.get", "value": {"id":"issue"} } }"#;
        let original = json!({
            "principalKind":"Host",
            "derived":{
                "kind":"ToolResult", "sessionId":session, "call":key,
                "coordinatorObservation":{
                    "operation":"issues.get", "outcomeKind":"ObservedResult", "observedAtMs":"30"
                }
            }
        });
        let project = |provenance: &Value, capability: &str| {
            coordinator_tool_result(
                raw.into(),
                provenance,
                &session,
                capability,
                &key,
                23,
                &artifact,
            )
            .unwrap()
        };
        let capability = "devworks-query/issues.get";
        let projected: Value = serde_json::from_str(&project(&original, capability)).unwrap();
        assert_eq!(
            projected["coordinatorEvidence"]["observation"]["observedAtMs"],
            "30"
        );
        assert_eq!(projected["coordinatorEvidence"]["transcriptSequence"], "23");
        assert_eq!(
            projected["coordinatorEvidence"]["resultArtifact"],
            json!(artifact)
        );
        for (path, replacement) in [
            ("/principalKind", json!("Agent")),
            ("/derived/coordinatorObservation", Value::Null),
            ("/derived/kind", json!("ProviderTurnContinuation")),
            ("/derived/sessionId", json!("other-session")),
            ("/derived/call/attemptId", json!("other-attempt")),
            ("/derived/call/nativeCallId", json!("other-call")),
            ("/derived/call/ordinal", json!("1")),
            (
                "/derived/coordinatorObservation/operation",
                json!("projects.get"),
            ),
            (
                "/derived/coordinatorObservation/outcomeKind",
                json!("ToolAttempt"),
            ),
        ] {
            let mut provenance = original.clone();
            *provenance.pointer_mut(path).unwrap() = replacement;
            assert_eq!(project(&provenance, capability), raw, "{path}");
        }
        assert_eq!(project(&original, "devworks-command/issues.get"), raw);
        assert_eq!(project(&original, "mcp/issues.get"), raw);
    }

    #[test]
    fn accepted_command_keeps_its_operation_and_receipt_for_later_updates() {
        let operation_id = OperationId(Id::new("operation").unwrap());
        let reply = CommandReply::Recorded {
            protocol: Protocol::Draft1,
            receipt: Receipt {
                command_id: CommandId(Id::new("command").unwrap()),
                committed_sequence: Revision::new(1).unwrap(),
                accepted_at_ms: Counter::new(1).unwrap(),
                request_digest: "a".repeat(64),
                operation_id: Some(operation_id.clone()),
                decision: DomainDecision::Accepted {
                    operation_id: operation_id.clone(),
                },
            },
            replayed: false,
        };
        let (outcome, bytes) = recorded_command(&reply).unwrap();
        assert!(matches!(outcome, ToolOutcome::OperationAccepted {
            operation_id: id, ref artifacts
        } if id == operation_id && artifacts.is_empty()));
        let bytes = bytes.unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["receipt"]["operationId"],
            "operation"
        );
    }

    #[test]
    fn unknown_command_effect_keeps_operation_identity() {
        let operation_id = OperationId(Id::new("operation").unwrap());
        let fault = devworks_core::services::kernel::Refusal::new(
            DomainErrorCode::OutcomeUnknown,
            "operation",
            Some(operation_id.0.clone()),
        )
        .retry(RetryAdvice::ReconcileOperation)
        .fault(CorrelationId(Id::new("correlation").unwrap()));
        let reply = CommandReply::Recorded {
            protocol: Protocol::Draft1,
            receipt: Receipt {
                command_id: CommandId(Id::new("command").unwrap()),
                committed_sequence: Revision::new(1).unwrap(),
                accepted_at_ms: Counter::new(1).unwrap(),
                request_digest: "a".repeat(64),
                operation_id: Some(operation_id.clone()),
                decision: DomainDecision::Refused { fault },
            },
            replayed: false,
        };
        let (outcome, bytes) = recorded_command(&reply).unwrap();
        assert!(matches!(outcome, ToolOutcome::OutcomeUnknown {
            operation_id: id
        } if id == operation_id));
        assert!(bytes.is_none());
    }

    #[test]
    fn blocked_command_keeps_actual_hold_identity() {
        let hold = HoldId(Id::new("blocked-hold").unwrap());
        let mut fault = devworks_core::services::kernel::Refusal::new(
            DomainErrorCode::DependencyBlocked,
            "root",
            None,
        )
        .retry(RetryAdvice::AfterBlockerClears)
        .fault(CorrelationId(Id::new("correlation").unwrap()));
        fault.blocker_ids.0.push(hold.clone());
        let reply = CommandReply::Recorded {
            protocol: Protocol::Draft1,
            receipt: Receipt {
                command_id: CommandId(Id::new("command").unwrap()),
                committed_sequence: Revision::new(1).unwrap(),
                accepted_at_ms: Counter::new(1).unwrap(),
                request_digest: "a".repeat(64),
                operation_id: None,
                decision: DomainDecision::Refused { fault },
            },
            replayed: false,
        };
        let (outcome, bytes) = recorded_command(&reply).unwrap();
        assert!(
            matches!(outcome, ToolOutcome::DependencyBlocked { blocker_ids } if blocker_ids == vec![hold])
        );
        assert!(bytes.is_none());
    }

    #[test]
    fn approval_fault_cannot_be_recorded_as_failed_without_approval_identity() {
        let fault = devworks_core::services::kernel::Refusal::new(
            DomainErrorCode::ApprovalRequired,
            "operation",
            None,
        )
        .fault(CorrelationId(Id::new("correlation").unwrap()));
        let reply = CommandReply::Recorded {
            protocol: Protocol::Draft1,
            receipt: Receipt {
                command_id: CommandId(Id::new("command").unwrap()),
                committed_sequence: Revision::new(1).unwrap(),
                accepted_at_ms: Counter::new(1).unwrap(),
                request_digest: "a".repeat(64),
                operation_id: None,
                decision: DomainDecision::Refused { fault },
            },
            replayed: false,
        };
        assert!(matches!(
            recorded_command(&reply),
            Err(StorageError::StorageUnavailable { .. })
        ));
    }

    #[test]
    fn retryable_recorded_command_does_not_become_final_failed() {
        let fault = devworks_core::services::kernel::Refusal::new(
            DomainErrorCode::StorageUnavailable,
            "operation",
            None,
        )
        .retry(RetryAdvice::SameCommand)
        .fault(CorrelationId(Id::new("correlation").unwrap()));
        let reply = CommandReply::Recorded {
            protocol: Protocol::Draft1,
            receipt: Receipt {
                command_id: CommandId(Id::new("command").unwrap()),
                committed_sequence: Revision::new(1).unwrap(),
                accepted_at_ms: Counter::new(1).unwrap(),
                request_digest: "a".repeat(64),
                operation_id: None,
                decision: DomainDecision::Refused { fault },
            },
            replayed: false,
        };
        assert!(matches!(
            recorded_command(&reply),
            Err(StorageError::StorageUnavailable { .. })
        ));
    }

    #[test]
    fn domain_tool_arguments_cannot_choose_operation_or_replay_identity() {
        let session = Id::new("session").unwrap();
        let descriptor = devworks_core::registry::find("sessions.get").unwrap();
        let one = frame(
            &session,
            &key("call-a"),
            descriptor,
            Mode::Query,
            SchemaRevision(1),
            json!({"sessionId":"session"}),
        )
        .unwrap();
        let replay = frame(
            &session,
            &key("call-a"),
            descriptor,
            Mode::Query,
            SchemaRevision(1),
            json!({"sessionId":"session"}),
        )
        .unwrap();
        let other = frame(
            &session,
            &key("call-b"),
            descriptor,
            Mode::Query,
            SchemaRevision(1),
            json!({"sessionId":"session"}),
        )
        .unwrap();
        assert_eq!(one, replay);
        assert_ne!(one, other);
        let value: Value = serde_json::from_slice(&one).unwrap();
        assert_eq!(value["body"]["kind"], "sessions.get");
        assert_eq!(value["mode"], "Query");
        assert!(
            frame(
                &session,
                &key("call-a"),
                descriptor,
                Mode::Query,
                SchemaRevision(1),
                json!({"kind":"sessions.end","sessionId":"session"})
            )
            .is_err()
        );
    }

    #[test]
    fn specialized_tool_identity_is_replaced_and_selector_still_checked() {
        let session = Id::new("session").unwrap();
        let descriptor = devworks_core::registry::find("runs.inspect").unwrap();
        let valid = json!({"protocol":"other","queryId":"provider-chosen",
            "query":{"kind":"runs.inspect","rootId":"root"}});
        let built = frame(
            &session,
            &key("native"),
            descriptor,
            Mode::Query,
            SchemaRevision(1),
            valid,
        )
        .unwrap();
        let value: Value = serde_json::from_slice(&built).unwrap();
        assert_eq!(value["protocol"], CONTRACT);
        assert_ne!(value["queryId"], "provider-chosen");
        assert!(
            frame(
                &session,
                &key("native"),
                descriptor,
                Mode::Query,
                SchemaRevision(1),
                json!({"query":{"kind":"runs.eligibility","rootId":"root"}})
            )
            .is_err()
        );
    }
}
