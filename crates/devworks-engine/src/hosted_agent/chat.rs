//! The ordered chat reply consumer drives project sessions with an explicit hosted binding.
use super::*;
use crate::dispatch::EffectResult;
use devworks_core::context::HostIngress;
use devworks_core::ports::storage::{
    Cancellation, NewPrincipalBinding, OperationRecord, QueueRead, QueueState, Wake,
};
use devworks_core::protocol::provider::{TranscriptBody, UserContent};
use devworks_core::protocol::{Counter, OperationId, Revision};
use devworks_core::services::sessions::workspace_reply::ReplyIntent;
use devworks_core::settings::catalog::AgentRole;

pub(crate) async fn recover_chat(
    engine: &TurnEngine,
    intent: &ReplyIntent,
    operation: &OperationId,
) -> Result<EffectResult, StorageError> {
    let id = operation.0.clone();
    let session = intent.session_id.clone();
    let state = store::read(engine.store(), move |read| {
        read.sessions().hosted_turn_state(&session, &id)
    })
    .await?;
    Ok(match state {
        None => EffectResult::NotApplied("No hosted prompt was admitted.".into()),
        Some(HostedTurnState::Completed) => EffectResult::Completed(completed(intent)),
        Some(HostedTurnState::Refused) => EffectResult::Completed(unavailable(
            "The hosted turn ended without a completed reply.",
        )),
        Some(HostedTurnState::Interrupted) => EffectResult::Completed(cancelled()),
        Some(HostedTurnState::Started | HostedTurnState::Unresolved) => EffectResult::Unknown(
            "The hosted turn needs reconciliation before another prompt.".into(),
        ),
    })
}
fn completed(intent: &ReplyIntent) -> serde_json::Value {
    serde_json::json!({"kind":"WorkspaceReplyCompleted","sessionId":intent.session_id,"entryId":intent.user_entry_id})
}
fn unavailable(detail: &str) -> serde_json::Value {
    serde_json::json!({"kind":"WorkspaceReplyUnavailable","detail":detail})
}
fn cancelled() -> serde_json::Value {
    serde_json::json!({"kind":"WorkspaceReplyCancelled"})
}

pub(crate) fn stop_requested(
    queue: &dyn QueueRead,
    session: &Id,
    turn: &Id,
) -> Result<bool, StorageError> {
    use devworks_core::services::sessions::workspace_reply::CONSUMER;
    Ok(queue
        .partition_head(CONSUMER, session.as_str())?
        .is_some_and(|entry| {
            entry.operation_id.as_ref().is_some_and(|op| &op.0 == turn) && entry.cancel_requested
        }))
}

pub(super) fn live_reply_current(
    queue: &dyn QueueRead,
    session: &Id,
    turn: &Id,
) -> Result<bool, StorageError> {
    use devworks_core::services::sessions::workspace_reply::CONSUMER;
    Ok(queue
        .partition_head(CONSUMER, session.as_str())?
        .is_some_and(|entry| {
            entry.state == QueueState::Claimed
                && !entry.cancel_requested
                && entry.operation_id.as_ref().is_some_and(|op| &op.0 == turn)
        }))
}

pub(crate) async fn chat(
    engine: &TurnEngine,
    intent: &ReplyIntent,
    operation: &OperationRecord,
    stopping: &Cancellation,
) -> Result<EffectResult, StorageError> {
    let Some(connector) = engine.hosted_agents.clone() else {
        return Ok(EffectResult::Completed(unavailable(
            "Hosted agent is unavailable.",
        )));
    };
    let project = intent
        .hosted_project
        .clone()
        .ok_or(StorageError::ScopeDenied)?;
    let ingress = HostIngress::new(&**engine.store());
    let info = engine.store().info();
    let epoch = Counter::new(info.restore_epoch).map_err(|_| StorageError::ScopeDenied)?;
    let context = |actor, kind| {
        ingress.context(
            actor,
            kind,
            operation.id.0.clone(),
            Id::new("hosted-chat").unwrap(),
            epoch.clone(),
            Revision::new(1).unwrap(),
        )
    };
    let host = context(info.host_actor, PrincipalKind::Host);
    let uploader = context(intent.creator_id.clone(), PrincipalKind::Human)
        .with_lineage(Some(project.clone()), None, None)
        .with_session(intent.session_id.clone());
    let ctx = context(intent.agent_id.clone(), PrincipalKind::Agent)
        .with_lineage(Some(project.clone()), None, None)
        .with_session(intent.session_id.clone());
    let owner = Owner {
        publication: None,
        ctx,
        turn: operation.id.0.clone(),
        admission: None,
    };
    let live = owner.clone();
    let input = intent.clone();
    let attempt = operation
        .latest_attempt()
        .ok_or(StorageError::ScopeDenied)?
        .attempt_no;
    let prepared = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        crate::background_turn::dispatching_attempt(
            tx,
            &OperationId(live.turn.clone()),
            attempt,
            "workspace_reply",
        )?;
        if stop_requested(tx.queue(), &input.session_id, &live.turn)? {
            return Ok(None);
        }
        let session = tx
            .sessions()
            .session(&input.session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if session.closed()
            || session.root_id.is_some()
            || session.project_id.as_ref() != Some(&project)
            || session.created_by != input.creator_id
            || session.agent_id != input.agent_id
            || session.context_epoch != input.context_epoch
            || input.watcher_source.is_some()
            || input.route.is_some()
            || input.user_sequence <= 0
            || input.user_sequence > session.last_durable_sequence()
        {
            return Err(StorageError::ScopeDenied);
        }
        let entry = tx
            .sessions()
            .entries(&session.id, input.user_sequence - 1, 1)?
            .pop()
            .ok_or(StorageError::ScopeDenied)?;
        if entry.entry_id != input.user_entry_id
            || entry.actor != input.creator_id
            || entry.sequence != input.user_sequence
            || entry.context_epoch != session.context_epoch
        {
            return Err(StorageError::ScopeDenied);
        }
        let TranscriptBody::UserMessage { content } =
            serde_json::from_value(entry.body).map_err(|_| invalid("hosted chat input"))?
        else {
            return Err(StorageError::ScopeDenied);
        };
        let mut text = Vec::new();
        let mut attachments = Vec::new();
        for entry in content {
            match entry {
                UserContent::Text { text: body } => text.push(body),
                UserContent::Attachment { artifact } => {
                    if !tx
                        .artifacts()
                        .artifact(&artifact.artifact_id)?
                        .is_some_and(|row| row.scope.project() == Some(&project))
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    attachments.push(artifact);
                }
            }
        }
        if tx.authority().principal(&input.agent_id)?.is_none() {
            devworks_core::authority::service::bind_principal(
                tx,
                &host,
                NewPrincipalBinding {
                    actor: input.agent_id.clone(),
                    kind: PrincipalKind::Agent,
                    role: Some(AgentRole::Worker),
                    project_id: Some(project),
                    tool_families: Some(Vec::new()),
                    bound_by: host.principal().clone(),
                },
                None,
            )
            .map_err(|_| StorageError::ScopeDenied)?;
        }
        let prepared = begin(tx, &live, connector.as_ref(), HostedAgentPurpose::Chat)?;
        Ok(Some((
            prepared,
            HostedPrompt {
                text: text.join("\n"),
                attachments,
                uploader: Some(uploader),
            },
        )))
    })
    .await?;
    let Some((prepared, prompt)) = prepared else {
        return Ok(EffectResult::NotApplied(
            "The reply was stopped before admission.".into(),
        ));
    };
    let (tx, rx) = watch::channel(stopping.is_cancelled());
    let wake = Wake::new();
    stopping.wake_on_cancel(&wake);
    let seen = wake.generation();
    if stopping.is_cancelled() {
        tx.send_replace(true);
    }
    let mut changes = engine.commit_changes();
    let operation_id = owner.turn.clone();
    let mut turn = Box::pin(drive(engine, owner, prepared, prompt, rx));
    let end = loop {
        tokio::select! {
            end = &mut turn => break end,
            _ = wake.changed_after(seen), if !*tx.borrow() => {
                tx.send_replace(true);
            }
            change = changes.changed(), if !*tx.borrow() => {
                let id = intent.session_id.clone();
                let operation = operation_id.clone();
                let closed = change.is_err() || store::read(engine.store(), move |read| {
                    Ok(read.sessions().session(&id)?.is_none_or(|session| session.closed())
                        || stop_requested(read.queue(), &id, &operation)?)
                }).await.unwrap_or(true);
                if closed {
                    tx.send_replace(true);
                }
            }
        }
    };
    Ok(match end {
        HostedTurnEnd::Completed(_) => EffectResult::Completed(completed(intent)),
        HostedTurnEnd::Refused(detail) | HostedTurnEnd::Denied(detail) => {
            EffectResult::Completed(unavailable(&detail))
        }
        HostedTurnEnd::Interrupted(_) => EffectResult::Completed(cancelled()),
        HostedTurnEnd::Unresolved(detail) => EffectResult::Unknown(detail),
    })
}
