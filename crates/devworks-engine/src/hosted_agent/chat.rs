//! The ordered chat reply consumer drives project sessions with an explicit hosted binding.
use super::*;
use crate::dispatch::EffectResult;
use devworks_core::context::HostIngress;
use devworks_core::ports::storage::{Cancellation, NewPrincipalBinding, OperationRecord, Wake};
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
        Some(HostedTurnState::Refused | HostedTurnState::Interrupted) => EffectResult::Completed(
            unavailable("The hosted turn ended without a completed reply."),
        ),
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
    let ctx = context(intent.agent_id.clone(), PrincipalKind::Agent)
        .with_lineage(Some(project.clone()), None, None)
        .with_session(intent.session_id.clone());
    let owner = Owner {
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
    let (prepared, prompt) = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        crate::background_turn::dispatching_attempt(
            tx,
            &OperationId(live.turn.clone()),
            attempt,
            "workspace_reply",
        )?;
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
        let mut prompt = Vec::new();
        for entry in content {
            match entry {
                UserContent::Text { text } => prompt.push(text),
                UserContent::Attachment { .. } => {
                    return Err(invalid("Hosted chat cannot send this attachment type."));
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
        Ok((prepared, prompt.join("\n")))
    })
    .await?;
    let (tx, rx) = watch::channel(stopping.is_cancelled());
    let wake = Wake::new();
    stopping.wake_on_cancel(&wake);
    let seen = wake.generation();
    if stopping.is_cancelled() {
        tx.send_replace(true);
    }
    let mut changes = engine.commit_changes();
    let mut turn = Box::pin(drive(engine, owner, prepared, prompt, rx));
    let end = loop {
        tokio::select! {
            end = &mut turn => break end,
            _ = wake.changed_after(seen), if !*tx.borrow() => {
                tx.send_replace(true);
            }
            change = changes.changed(), if !*tx.borrow() => {
                let id = intent.session_id.clone();
                let closed = change.is_err() || store::read(engine.store(), move |read| {
                    Ok(read.sessions().session(&id)?.is_none_or(|session| session.closed()))
                }).await.unwrap_or(true);
                if closed {
                    tx.send_replace(true);
                }
            }
        }
    };
    Ok(match end {
        HostedTurnEnd::Completed(_) => EffectResult::Completed(completed(intent)),
        HostedTurnEnd::Refused(detail) | HostedTurnEnd::Interrupted(detail) => {
            EffectResult::Completed(unavailable(&detail))
        }
        HostedTurnEnd::Unresolved(detail) => EffectResult::Unknown(detail),
    })
}
