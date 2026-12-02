//! A delegated runtime receives the native child assignment and reports through its parent inbox.
use super::*;
use crate::runs::LaunchEnd;
use devworks_core::operations::agents::MessagesInput;
use devworks_core::ports::storage::{
    ActivationOutcome, ActivationPhase, ActivationPurpose, AssignmentPurpose, AssignmentState,
    DesiredExecution,
};
use devworks_core::protocol::records::{AgentRecord, MessageClass};
use devworks_core::protocol::support::{BoundedList, BoundedText};
use devworks_core::providers::context::ContentBlock;
use devworks_core::services::runs::{
    Target,
    substrate::{ActivationFailure, DispatchRequest},
};

pub(super) fn current(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    admission: &Admission,
) -> Result<(), StorageError> {
    let (activation_id, epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let root = ctx.root_id().ok_or(StorageError::ScopeDenied)?;
    let assignment = tx
        .runs()
        .assignment(ctx.assignment_id().ok_or(StorageError::ScopeDenied)?)?
        .ok_or(StorageError::ScopeDenied)?;
    let active = tx
        .runs()
        .activation(activation_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let control = devworks_core::services::runs::control_of(tx.runs(), root)?;
    if active.phase != ActivationPhase::Running
        || active.owner_epoch != epoch
        || active.root_id != *root
        || tx.store().boot_id.as_ref() != Some(&active.boot_id)
        || active
            .lease_until_ms
            .is_none_or(|until| until <= tx.now_ms())
        || control.desired != DesiredExecution::Enabled
        || control.generation != admission.generation
        || control.stop_epoch != admission.stop_epoch
        || control.instruction_revision != admission.instruction_revision
        || assignment.purpose != AssignmentPurpose::Child
        || assignment.parent_id.is_none()
        || assignment.root_id != *root
        || assignment.state != AssignmentState::Active
        || Some(assignment.generation) != admission.assignment_generation
        || ctx.session_id() != Some(&assignment.session_id)
        || assignment.execution_id.as_ref() != Some(activation_id)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

pub(super) fn report(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    text: &str,
) -> Result<(), StorageError> {
    let parent = tx
        .runs()
        .assignment(ctx.assignment_id().ok_or(StorageError::ScopeDenied)?)?
        .and_then(|a| a.parent_id)
        .ok_or(StorageError::ScopeDenied)?;
    devworks_core::services::agents::post_assignment(
        tx,
        ctx,
        &MessagesInput {
            recipient_assignment_id: parent,
            message_class: MessageClass::Evidence,
            content: BoundedText(text.into()),
            attachments: BoundedList(Vec::new()),
        },
    )
    .map_err(|e| e.into_storage())?;
    Ok(())
}

pub(crate) async fn child(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    agent: &AgentRecord,
    stop: watch::Receiver<bool>,
) -> Result<Option<LaunchEnd>, StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?.clone();
    if !store::read(engine.store(), move |read| {
        Ok(read.sessions().hosted_agent(&session)?.is_some())
    })
    .await?
    {
        return Ok(None);
    }
    let Some(connector) = engine.hosted_agents.clone() else {
        return Ok(Some(LaunchEnd::Failed(ActivationFailure::Deterministic(
            "Hosted agent is unavailable for this assignment.".into(),
        ))));
    };
    let prompt = {
        let app = engine.store().clone();
        let (ctx, agent) = (ctx.clone(), agent.clone());
        store::blocking(move || {
            let input = crate::agent_turns::initial_context(&*app, &ctx, &agent)?;
            let mut text = input
                .instructions
                .into_iter()
                .map(|i| i.text)
                .collect::<Vec<_>>();
            for message in input.messages {
                for content in message.content {
                    let ContentBlock::Text { text: value, .. } = content else {
                        return Err(invalid(
                            "Hosted assignment cannot send this attachment type.",
                        ));
                    };
                    text.push(value);
                }
            }
            Ok::<_, StorageError>(text.join("\n\n"))
        })
        .await?
    };
    let (execution, owner_epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let request = DispatchRequest {
        root: agent.root_id.clone(),
        execution_id: execution.clone(),
        owner_epoch,
        target: Target::Assignment(agent.assignment_id.clone()),
        purpose: ActivationPurpose::Implementation,
    };
    let controls = engine.runs().service().clone();
    let context = ctx.clone();
    let (owner, prepared) = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        let admission = controls
            .begin_dispatch(tx, &request)?
            .map_err(|f| invalid(&format!("Hosted assignment dispatch fenced: {f:?}")))?;
        // A replacement activation cannot repeat an earlier effect under a fresh logical key.
        let turn = context
            .assignment_id()
            .ok_or(StorageError::ScopeDenied)?
            .0
            .clone();
        let owner = Owner {
            ctx: context,
            turn,
            admission: Some(admission),
        };
        let prepared = begin(
            tx,
            &owner,
            connector.as_ref(),
            HostedAgentPurpose::Delegation,
        )?;
        Ok((owner, prepared))
    })
    .await?;
    let end = drive(engine, owner, prepared, prompt, stop).await;
    Ok(Some(match end {
        HostedTurnEnd::Completed(_) => LaunchEnd::Finished {
            outcome: ActivationOutcome::Completed,
            detail: None,
        },
        HostedTurnEnd::Interrupted(detail) => LaunchEnd::Finished {
            outcome: ActivationOutcome::Interrupted,
            detail: Some(detail),
        },
        HostedTurnEnd::Unresolved(detail) | HostedTurnEnd::Refused(detail) => {
            LaunchEnd::Failed(ActivationFailure::Deterministic(detail))
        }
    }))
}
