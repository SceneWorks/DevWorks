//! Native workspace chat consumes one saved message at a time, shared by Home and its sidebar.
use crate::background_turn::{
    TurnEnd, TurnSource, dispatching_attempt, invalid, prepared_turn, provider_fault,
    recorded_turn, recover_interruption,
};
use crate::dispatch::{
    Consumer, Delivery, DeliveryHandler, EffectCapacity, EffectExecutor, EffectFuture,
    EffectResult, Outcome, RetryPolicy, ScopedEffectFuture,
};
use crate::providers::sink::ProviderResult;
use crate::turn_engine::TurnEngine;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind, WorkspaceReply};
use devworks_core::ports::storage::{
    Cancellation, EventFilter, OperationRecord, QueueEntry, QueueState, ReadOptions, ReadSnapshot,
    StorageError, StoredSession, WatchEventState, WriteOptions, WriteTransaction, read_snapshot,
};
use devworks_core::protocol::provider::TranscriptBody;
use devworks_core::protocol::{Counter, Id, OperationId, OperationState, Revision};
use devworks_core::services::sessions::workspace_reply::{CAPABILITY, CONSUMER, ReplyIntent};
use devworks_core::services::usage::accounting::AttemptEnd;
use devworks_core::settings::catalog::AgentRole;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock, Weak};

/// The durable reply at the head of one workspace conversation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceReplyStatus {
    Queued,
    Running,
    NeedsReconciliation,
    Unavailable,
    ProviderRejected,
    BillingLimit,
    Cancelled,
}

pub(crate) fn status(
    store: &dyn devworks_core::ports::storage::ApplicationStore,
    ctx: &InvocationContext,
    session_id: &Id,
) -> Result<Option<WorkspaceReplyStatus>, StorageError> {
    let info = store.info();
    if ctx.store_id() != &info.store_id || ctx.restore_epoch().get() != info.restore_epoch {
        return Err(StorageError::ScopeDenied);
    }
    read_snapshot(store, &ReadOptions::default(), |read| {
        let session = read
            .sessions()
            .session(session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if ctx.principal_kind() != PrincipalKind::Human
            || ctx
                .project_id()
                .is_some_and(|p| session.project_id.as_ref() != Some(p))
            || ctx.root_id().is_some()
            || ctx.session_id().is_some_and(|id| id != session_id)
            || ctx.principal() != &session.created_by
            || session.root_id.is_some()
            || session.project_id.is_some() && read.sessions().hosted_agent(session_id)?.is_none()
        {
            return Err(StorageError::ScopeDenied);
        }
        let head = read.queue().partition_head(CONSUMER, session_id.as_str())?;
        status_in(read, &session, head.as_ref())
    })
}

pub(crate) fn status_in(
    read: &dyn ReadSnapshot,
    session: &StoredSession,
    head: Option<&QueueEntry>,
) -> Result<Option<WorkspaceReplyStatus>, StorageError> {
    Ok(status_detail_in(read, session, head)?.0)
}

/// Latest owner-checked presentation status and actionable connector refusal, when recorded.
pub(crate) fn status_detail_in(
    read: &dyn ReadSnapshot,
    session: &StoredSession,
    head: Option<&QueueEntry>,
) -> Result<(Option<WorkspaceReplyStatus>, Option<String>), StorageError> {
    use WorkspaceReplyStatus::*;
    let session_id = &session.id;
    if session.project_id.is_some()
        && read.sessions().latest_hosted_turn(session_id)?
            == Some(devworks_core::ports::storage::HostedTurnState::Unresolved)
    {
        return Ok((Some(NeedsReconciliation), None));
    }
    let partition = session_id.as_str();
    if let Some(entry) = head {
        return Ok((
            match entry.state {
                QueueState::Ready => Some(Queued),
                QueueState::Claimed => Some(Running),
                QueueState::Reconciling => Some(NeedsReconciliation),
                QueueState::Failed => Some(Unavailable),
                _ => None,
            },
            None,
        ));
    }
    let checkpoint = read.queue().checkpoint(CONSUMER, Some(partition))?;
    if checkpoint == 0 {
        return Ok((None, None));
    }
    let event = read
        .history()
        .page(
            &EventFilter::Aggregate {
                kind: devworks_core::services::sessions::transcript::SESSION_AGGREGATE.into(),
                id: partition.into(),
            },
            checkpoint - 1,
            1,
        )?
        .events
        .into_iter()
        .next();
    let Some(event) = event
        .filter(|event| event.sequence == checkpoint && event.kind == "WorkspaceReplyRequested")
    else {
        return Ok((None, None));
    };
    let Some(entry) = read.queue().delivery(CONSUMER, &event.id)? else {
        return Ok((None, None));
    };
    if entry.state == QueueState::Cancelled {
        return Ok((Some(Cancelled), None));
    }
    let Some(operation) = entry.operation_id else {
        return Ok((None, None));
    };
    let ended = read
        .operations()
        .operation(&operation)?
        .filter(|op| op.capability == CAPABILITY)
        .and_then(|op| op.attempts.into_iter().last());
    Ok(ended
        .and_then(|attempt| {
            attempt.observations.iter().rev().find_map(|value| {
                [
                    &value["replySettlement"],
                    &value["reconciliation"]["evidence"],
                ]
                .into_iter()
                .find(|settlement| {
                    matches!(
                        settlement["kind"].as_str(),
                        Some("WorkspaceReplyUnavailable" | "WorkspaceReplyCancelled")
                    )
                })
                .map(|settlement| {
                    let status = if settlement["kind"] == "WorkspaceReplyCancelled" {
                        Cancelled
                    } else if settlement["detail"]
                        .as_str()
                        .is_some_and(|detail| detail.starts_with("Billing:"))
                    {
                        BillingLimit
                    } else if settlement["detail"] == "Provider:http_400" {
                        ProviderRejected
                    } else {
                        Unavailable
                    };
                    let detail = session.project_id.as_ref().and_then(|_| {
                        settlement["detail"]
                            .as_str()
                            .map(|text| text.chars().take(512).collect())
                    });
                    (Some(status), detail)
                })
            })
        })
        .unwrap_or_default())
}

#[derive(Default)]
pub(crate) struct WorkspaceReplies {
    engine: OnceLock<Weak<TurnEngine>>,
    stopping: Cancellation,
}

impl WorkspaceReplies {
    pub(crate) fn bind(&self, engine: &Arc<TurnEngine>) {
        // The turn engine's command ingress already holds this dispatcher.
        let _ = self.engine.set(Arc::downgrade(engine));
    }

    pub(crate) fn stop(&self) {
        self.stopping.cancel();
    }

    pub(crate) fn consumer(self: &Arc<Self>) -> Consumer {
        Consumer {
            name: CONSUMER.into(),
            handler: self.clone(),
            effect: Some(Arc::new(ReplyEffects(self.clone()))),
            async_handler: None,
            eligibility: None,
            stop_grace_ms: 5_000,
            retry: RetryPolicy::default(),
            max_in_flight: Some(2),
        }
    }
}

impl DeliveryHandler for WorkspaceReplies {
    fn apply(
        &self,
        _: &mut dyn WriteTransaction,
        delivery: &Delivery,
    ) -> Result<Outcome, StorageError> {
        if delivery.entry.operation_id.is_none() {
            return Err(StorageError::ScopeDenied);
        }
        Ok(Outcome::Completed)
    }
}

struct ReplyEffects(Arc<WorkspaceReplies>);

impl ReplyEffects {
    fn run<'a>(
        &self,
        operation: OperationRecord,
        capacity: Option<EffectCapacity<'a>>,
    ) -> ScopedEffectFuture<'a> {
        let worker = self.0.clone();
        Box::pin(async move {
            match worker.engine.get().and_then(Weak::upgrade) {
                Some(engine) => run(&engine, operation, &worker.stopping, capacity).await,
                None => EffectResult::NotApplied("Workspace reply engine is opening.".into()),
            }
        })
    }
}

impl EffectExecutor for ReplyEffects {
    fn execute(&self, operation: OperationRecord) -> EffectFuture {
        self.run(operation, None)
    }

    fn execute_with_capacity<'a>(
        &self,
        operation: OperationRecord,
        _: Cancellation,
        capacity: EffectCapacity<'a>,
    ) -> ScopedEffectFuture<'a> {
        self.run(operation, Some(capacity))
    }

    fn resumes_after_observation(&self, _operation: &OperationRecord) -> bool {
        true
    }

    fn observe(&self, operation: OperationRecord) -> EffectFuture {
        let worker = self.0.clone();
        Box::pin(async move {
            let Some(engine) = worker.engine.get().and_then(Weak::upgrade) else {
                return EffectResult::Unknown("Workspace reply engine is opening.".into());
            };
            match settle_from_evidence(&engine, &operation).await {
                Ok(outcome) => outcome,
                Err(error) => EffectResult::Unknown(error.to_string()),
            }
        })
    }
}

fn completed(intent: &ReplyIntent, result: &ProviderResult) -> Value {
    json!({
        "kind":"WorkspaceReplyCompleted", "sessionId":intent.session_id,
        "entryId":intent.user_entry_id, "attemptId":result.attempt_id,
    })
}

/// A workspace reply's durable operation is the turn identity used by its provider send fence.
pub(crate) fn watcher_turn(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    session: &Id,
) -> Result<Option<Id>, StorageError> {
    let id = OperationId(ctx.invocation_id().clone());
    let operation = tx
        .operations()
        .operation(&id)?
        .filter(|operation| {
            operation.capability == CAPABILITY && operation.state == OperationState::Dispatching
        })
        .ok_or(StorageError::ScopeDenied)?;
    let intent: ReplyIntent = serde_json::from_value(operation.payload).map_err(invalid)?;
    if intent.session_id != *session
        || intent.agent_id != *ctx.principal()
        || ctx
            .workspace_reply()
            .is_none_or(|reply| reply.user_sequence != intent.user_sequence)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some(id.0))
}

fn release_carry(
    tx: &mut dyn WriteTransaction,
    operation: &OperationRecord,
    completed: bool,
) -> Result<(), StorageError> {
    let session = operation.payload["sessionId"]
        .as_str()
        .and_then(|id| Id::new(id).ok())
        .ok_or(StorageError::ScopeDenied)?;
    let now = tx.now_ms();
    tx.watchers()
        .release_watch_events(&session, &operation.id.0, completed, now)?;
    Ok(())
}

fn settlement_outcome(watcher: bool, value: Value) -> EffectResult {
    if watcher && value["kind"] == "WorkspaceReplyUnavailable" {
        return EffectResult::NotApplied(
            value["detail"]
                .as_str()
                .unwrap_or("The watcher reply did not finish")
                .to_owned(),
        );
    }
    EffectResult::Completed(value)
}

async fn recover_settlement(
    engine: &TurnEngine,
    id: &OperationId,
    attempt_no: i64,
    value: Value,
) -> Result<EffectResult, StorageError> {
    let id = id.clone();
    let completed = value["kind"] == "WorkspaceReplyCompleted";
    let recovered = value.clone();
    let watcher = crate::store::write(engine.store(), WriteOptions::observed(), move |tx| {
        let operation = tx
            .operations()
            .operation(&id)?
            .filter(|operation| {
                operation.capability == CAPABILITY
                    && operation
                        .latest_attempt()
                        .is_some_and(|attempt| attempt.attempt_no == attempt_no)
            })
            .ok_or(StorageError::ScopeDenied)?;
        release_carry(tx, &operation, completed)?;
        let watcher = operation.payload["watcherSource"].is_string();
        if watcher && !completed {
            tx.operations()
                .observe(&id, attempt_no, json!({"replySettlement":recovered}))?;
        }
        Ok(watcher)
    })
    .await?;
    Ok(settlement_outcome(watcher, value))
}

/// A durable provider result can finish local publication during observation. A tool dispatch
/// still belongs to the executor and can resume from the exact recorded request on the next pass.
async fn settle_from_evidence(
    engine: &TurnEngine,
    operation: &OperationRecord,
) -> Result<EffectResult, StorageError> {
    let attempt = operation
        .latest_attempt()
        .ok_or(StorageError::ScopeDenied)?;
    if let Some(saved) = attempt
        .observations
        .iter()
        .rev()
        .find_map(|value| value.get("replySettlement").cloned())
    {
        return Ok(settlement_outcome(
            operation.payload["watcherSource"].is_string(),
            saved,
        ));
    }
    if operation.payload["hostedProject"].is_string() {
        let intent: ReplyIntent =
            serde_json::from_value(operation.payload.clone()).map_err(invalid)?;
        return crate::hosted_agent::recover_chat(engine, &intent, &operation.id).await;
    }
    let Some(prepared) = prepared_turn(attempt)? else {
        return Ok(EffectResult::NotApplied(
            "No provider request was prepared.".into(),
        ));
    };
    let intent: ReplyIntent = serde_json::from_value(operation.payload.clone()).map_err(invalid)?;
    let previous_boot = engine
        .store()
        .info()
        .boot_id
        .as_ref()
        .is_some_and(|boot| boot != &attempt.boot_id);
    let unknown =
        || EffectResult::Unknown("The workspace reply still needs reconciliation.".into());
    let source = TurnSource::Workspace(intent.clone());
    let Some(recorded) = recorded_turn(engine, &operation.id, &source, &prepared).await? else {
        return Ok(if previous_boot {
            EffectResult::NotApplied("The earlier boot did not admit this provider request.".into())
        } else {
            unknown()
        });
    };
    match recorded.provider.outcome {
        Some(AttemptEnd::Completed) if prepared.compaction_source.is_some() => {
            Ok(if recorded.provider.result_artifact.is_some() {
                EffectResult::NotApplied("Resume after the recorded workspace compaction.".into())
            } else {
                unknown()
            })
        }
        Some(AttemptEnd::Completed) => {
            if recorded.published.is_none() {
                let ctx = invocation(engine.store().as_ref(), &intent, &operation.id)?;
                let (_, published) = engine
                    .continue_recorded_turn(
                        &ctx,
                        &intent.session_id,
                        &prepared.head,
                        &recorded.provider,
                        None,
                        false,
                    )
                    .await?;
                if published.is_none() {
                    return Ok(unknown());
                }
            }
            let mut sweep = prepared.sweep;
            if sweep.complete_window() {
                recover_settlement(
                    engine,
                    &operation.id,
                    attempt.attempt_no,
                    completed(&intent, &recorded.provider),
                )
                .await
            } else {
                Ok(EffectResult::NotApplied(
                    "Resume with the next workspace tool window.".into(),
                ))
            }
        }
        Some(AttemptEnd::ToolCallsReady) if previous_boot || recorded.published.is_some() => Ok(
            EffectResult::NotApplied("Resume the recorded workspace tool turn.".into()),
        ),
        Some(AttemptEnd::Cancelled | AttemptEnd::Failed | AttemptEnd::Incomplete) => {
            let ctx = invocation(engine.store().as_ref(), &intent, &operation.id)?;
            recover_interruption(engine, ctx, intent.session_id).await?;
            recover_settlement(
                engine,
                &operation.id,
                attempt.attempt_no,
                unavailable(provider_fault(&recorded.provider)),
            )
            .await
        }
        _ => Ok(unknown()),
    }
}

async fn run(
    engine: &TurnEngine,
    operation: OperationRecord,
    stopping: &Cancellation,
    capacity: Option<EffectCapacity<'_>>,
) -> EffectResult {
    let (intent, attempt_no) = match (&operation.capability[..], operation.latest_attempt()) {
        (CAPABILITY, Some(attempt)) if operation.state == OperationState::Dispatching => {
            match serde_json::from_value::<ReplyIntent>(operation.payload.clone()) {
                Ok(intent) if intent.user_sequence > 0 => (intent, attempt.attempt_no),
                Ok(_) => {
                    return EffectResult::Failed("Workspace reply has an invalid sequence.".into());
                }
                Err(error) => return EffectResult::Failed(error.to_string()),
            }
        }
        _ => return EffectResult::Failed("Invalid workspace reply operation.".into()),
    };
    if intent.hosted_project.is_some() {
        return match crate::hosted_agent::chat(engine, &intent, &operation, stopping).await {
            Ok(EffectResult::Completed(value)) => {
                settled(engine, &operation.id, attempt_no, value).await
            }
            Ok(result) => result,
            Err(error) => EffectResult::Unknown(error.to_string()),
        };
    }
    let ctx = match invocation(engine.store().as_ref(), &intent, &operation.id) {
        Ok(ctx) => ctx,
        Err(error) => return EffectResult::Failed(error.to_string()),
    };
    if let Some(source) = &intent.watcher_source {
        let consumed = read_snapshot(engine.store().as_ref(), &ReadOptions::default(), |read| {
            Ok(read.watchers().watch_event(source)?.is_some_and(|event| {
                event.session_id == intent.session_id
                    && event.state == WatchEventState::Acknowledged
            }))
        });
        match consumed {
            Ok(true) => {
                return settled(
                    engine,
                    &operation.id,
                    attempt_no,
                    json!({
                        "kind":"WorkspaceReplyCompleted", "sessionId":intent.session_id,
                        "entryId":intent.user_entry_id,
                    }),
                )
                .await;
            }
            Ok(false) => {}
            Err(error) => return EffectResult::Unknown(error.to_string()),
        }
    }
    let source = TurnSource::Workspace(intent.clone());
    let end = crate::background_turn::drive(
        engine, &ctx, &source, &operation, attempt_no, stopping, capacity, None,
    )
    .await;
    match end {
        TurnEnd::Completed(result) => {
            settled(
                engine,
                &operation.id,
                attempt_no,
                completed(&intent, &result),
            )
            .await
        }
        TurnEnd::Unavailable { detail, .. } => {
            settled(engine, &operation.id, attempt_no, unavailable(detail)).await
        }
        TurnEnd::Unknown(detail) => EffectResult::Unknown(detail),
        TurnEnd::Stopped => EffectResult::Unknown("Workspace reply paused for shutdown.".into()),
    }
}

fn unavailable(detail: impl ToString) -> Value {
    json!({"kind":"WorkspaceReplyUnavailable","detail":detail.to_string()})
}

async fn settled(
    engine: &TurnEngine,
    operation: &OperationId,
    attempt: i64,
    value: Value,
) -> EffectResult {
    match observe(engine, operation, attempt, json!({"replySettlement":value})).await {
        Ok(watcher) => settlement_outcome(watcher, value),
        Err(error) => EffectResult::Unknown(error.to_string()),
    }
}

async fn observe(
    engine: &TurnEngine,
    operation: &OperationId,
    attempt: i64,
    value: Value,
) -> Result<bool, StorageError> {
    let operation = operation.clone();
    crate::store::write(engine.store(), WriteOptions::observed(), move |tx| {
        let current = dispatching_attempt(tx, &operation, attempt, "workspace_reply")?;
        if let Some(settlement) = value.get("replySettlement") {
            release_carry(
                tx,
                &current,
                settlement["kind"] == "WorkspaceReplyCompleted",
            )?;
        }
        tx.operations().observe(&operation, attempt, value)?;
        Ok(current.payload["watcherSource"].is_string())
    })
    .await
}

pub(crate) fn session_for_reply(
    snapshot: &dyn ReadSnapshot,
    intent: &ReplyIntent,
) -> Result<StoredSession, StorageError> {
    let session = snapshot
        .sessions()
        .session(&intent.session_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if session.closed()
        || session.agent_id != intent.agent_id
        || session.created_by != intent.creator_id
        || session.root_id.is_some()
        || session.project_id.is_some()
        || session.context_epoch < intent.context_epoch
        || !snapshot
            .authority()
            .principal(&intent.agent_id)?
            .is_some_and(|binding| {
                binding.active
                    && binding.kind == PrincipalKind::Agent
                    && binding.role == Some(AgentRole::WorkspaceCoordinator)
                    && binding.project_id.is_none()
            })
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(session)
}

fn invocation(
    store: &dyn devworks_core::ports::storage::ApplicationStore,
    intent: &ReplyIntent,
    operation_id: &OperationId,
) -> Result<InvocationContext, StorageError> {
    let info = store.info();
    Ok(HostIngress::new(store)
        .context(
            intent.agent_id.clone(),
            PrincipalKind::Agent,
            operation_id.0.clone(),
            Id::new("workspace-replies").expect("fixed ingress"),
            Counter::new(info.restore_epoch).map_err(|_| StorageError::ScopeDenied)?,
            Revision::new(1).expect("positive revision"),
        )
        .with_session(intent.session_id.clone())
        .with_workspace_reply(WorkspaceReply {
            user_sequence: intent.user_sequence,
            output_schema: intent.output_schema.clone(),
            thinking_off_model: intent.thinking_off_model.clone(),
            preference: intent
                .route
                .as_ref()
                .map(serde_json::to_value)
                .transpose()
                .map_err(|error| StorageError::InvalidRecord(error.to_string()))?,
        }))
}

/// Only the ordered human/host inputs through this message can enter its first prompt.
/// Later messages and notices remain available for their own turn.
pub(crate) fn input_prefix(
    snapshot: &dyn ReadSnapshot,
    intent: &ReplyIntent,
    after: i64,
) -> Result<Vec<TranscriptBody>, StorageError> {
    let session = session_for_reply(snapshot, intent)?;
    if after < 0
        || intent.user_sequence <= after
        || intent.user_sequence > session.last_durable_sequence()
    {
        return Err(StorageError::ScopeDenied);
    }
    let mut cursor = after;
    let mut inputs = Vec::new();
    while cursor < intent.user_sequence {
        let remaining = (intent.user_sequence - cursor).min(500) as u16;
        let page = snapshot
            .sessions()
            .entries(&intent.session_id, cursor, remaining)?;
        if page.is_empty() || cursor - after >= 10_000 {
            return Err(StorageError::InvalidRecord(
                "workspace reply transcript prefix".into(),
            ));
        }
        for entry in page {
            if entry.sequence != cursor + 1 {
                return Err(StorageError::InvalidRecord(
                    "workspace reply transcript gap".into(),
                ));
            }
            cursor = entry.sequence;
            let body: TranscriptBody = serde_json::from_value(entry.body)
                .map_err(|error| StorageError::InvalidRecord(error.to_string()))?;
            if cursor == intent.user_sequence {
                let expected = match &intent.watcher_source {
                    Some(source) => {
                        snapshot.actors().actor_kind(&entry.actor)? == Some(PrincipalKind::Host)
                            && crate::watch::is_notice(&body)
                            && matches!(&body, TranscriptBody::HostNotice { source: notice, .. } if notice == source)
                    }
                    None => {
                        entry.actor == intent.creator_id
                            && matches!(&body, TranscriptBody::UserMessage { .. })
                    }
                };
                if entry.entry_id != intent.user_entry_id
                    || entry.context_epoch != intent.context_epoch
                    || !expected
                {
                    return Err(StorageError::ScopeDenied);
                }
            }
            if matches!(
                &body,
                TranscriptBody::UserMessage { .. } | TranscriptBody::HostNotice { .. }
            ) {
                inputs.push(body);
                if inputs.len() > 1_000 {
                    return Err(StorageError::InvalidRecord(
                        "workspace reply input exceeds its bound".into(),
                    ));
                }
            }
        }
    }
    Ok(inputs)
}
