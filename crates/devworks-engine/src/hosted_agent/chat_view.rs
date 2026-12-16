//! Native-only readback and exact cancellation for human-owned hosted project Chat.
use crate::providers::live::{LiveTurn, PreviewOutcome, PreviewRead};
use crate::runtime::Runtime;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::storage::{
    ACTIVE, HostedTurnState, QueueEntry, QueueState, ReadSnapshot, SessionPosition, SessionScope,
    StorageError, StoreInfo, StoredSession, WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::records::{HostedAgentSelection, SessionRecord};
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::sessions::{
    hosted::{HostedAgentPurpose, HostedChatAttachmentCapabilities, require_offer},
    session_record,
    workspace_reply::CONSUMER,
};

pub struct ChatPage {
    pub sessions: Vec<SessionRecord>,
    pub next: Option<SessionPosition>,
}

pub struct ChatState {
    pub selection: HostedAgentSelection,
    pub available: bool,
    pub fresh_session_required: bool,
    pub activity: Vec<serde_json::Value>,
    pub attachment_capabilities: HostedChatAttachmentCapabilities,
    pub commands: Vec<String>,
    pub status: Option<crate::WorkspaceReplyStatus>,
    pub outcome_detail: Option<String>,
    pub stop_requested: bool,
    pub stop: Option<ChatStop>,
    pub steer: Option<ChatStop>,
}

/// Identifies the exact outstanding reply. A late click cannot cancel a later message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChatStop {
    session: Id,
    delivery: Id,
}
impl ChatStop {
    pub fn session(&self) -> &Id {
        &self.session
    }
}

fn human(info: &StoreInfo, ctx: &InvocationContext) -> Result<(), StorageError> {
    if ctx.store_id() != &info.store_id
        || ctx.restore_epoch().get() != info.restore_epoch
        || ctx.principal_kind() != PrincipalKind::Human
        || ctx.root_id().is_some()
        || ctx.assignment_id().is_some()
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

fn owner(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    id: &Id,
) -> Result<Option<(StoredSession, HostedAgentSelection)>, StorageError> {
    let session = read
        .sessions()
        .session(id)?
        .ok_or(StorageError::ScopeDenied)?;
    if session.root_id.is_some() || session.project_id.is_none() {
        return Ok(None);
    }
    let Some(selection) = read.sessions().hosted_agent(id)? else {
        return Ok(None);
    };
    if ctx.principal() != &session.created_by
        || ctx
            .project_id()
            .is_some_and(|p| Some(p) != session.project_id.as_ref())
        || ctx.session_id().is_some_and(|s| s != id)
        || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Some((session, selection)))
}

fn reply_outstanding(entry: &QueueEntry) -> bool {
    matches!(entry.state, QueueState::Ready | QueueState::Claimed)
}

impl Runtime {
    pub fn hosted_chat_history(
        &self,
        ctx: &InvocationContext,
        project: &ProjectId,
        after: Option<&SessionPosition>,
    ) -> Result<ChatPage, StorageError> {
        const PAGE: u16 = 25;
        let store = &**self.store();
        human(&store.info(), ctx)?;
        if ctx.session_id().is_some() || ctx.project_id().is_some_and(|p| p != project) {
            return Err(StorageError::ScopeDenied);
        }
        read_snapshot(store, &Default::default(), |read| {
            if read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                || !read
                    .projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
            {
                return Err(StorageError::ScopeDenied);
            }
            let sessions = read.sessions();
            let scope = SessionScope::HostedChat(project.clone(), ctx.principal().clone());
            let mut rows = sessions.sessions(&scope, None, after, PAGE + 1)?;
            let next = if rows.len() > usize::from(PAGE) {
                rows.pop();
                rows.last().map(|session| SessionPosition {
                    created_at_ms: session.created_at_ms,
                    id: session.id.clone(),
                })
            } else {
                None
            };
            let sessions = rows
                .into_iter()
                .map(|session| {
                    Ok(session_record(
                        &session,
                        sessions.last_entry_at_ms(&session.id)?,
                    ))
                })
                .collect::<Result<_, StorageError>>()?;
            Ok(ChatPage { sessions, next })
        })
    }

    pub fn hosted_chat_state(
        &self,
        ctx: &InvocationContext,
        id: &Id,
    ) -> Result<Option<ChatState>, StorageError> {
        let store = &**self.store();
        human(&store.info(), ctx)?;
        read_snapshot(store, &Default::default(), |read| {
            let Some((session, selection)) = owner(read, ctx, id)? else {
                return Ok(None);
            };
            let project = session
                .project_id
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?;
            let active = read
                .projects()
                .project(project)?
                .is_some_and(|p| p.lifecycle == ACTIVE);
            let head = read.queue().partition_head(CONSUMER, id.as_str())?;
            let catalog = self.turn_engine().hosted_agents.as_deref();
            let retained = read.sessions().hosted_native_session(&session.id)?;
            let attachment_capabilities = catalog.map_or_else(Default::default, |connector| {
                connector.chat_attachment_capabilities(
                    project,
                    &selection,
                    &session.id,
                    retained.as_ref(),
                )
            });
            let fresh_session_required = !head.as_ref().is_some_and(reply_outstanding)
                && matches!(selection, HostedAgentSelection::Antigravity { .. })
                && retained.as_ref().is_some_and(|retained| {
                    !catalog.is_some_and(|connector| {
                        connector.can_continue(project, &session.id, retained)
                    })
                });
            let available = active
                && !session.closed()
                && !fresh_session_required
                && require_offer(
                    catalog.map(|connector| connector as _),
                    project,
                    HostedAgentPurpose::Chat,
                    &selection,
                )
                .is_ok();
            let stop_requested = head
                .as_ref()
                .is_some_and(|entry| entry.cancel_requested && reply_outstanding(entry));
            let (status, mut outcome_detail) =
                crate::workspace_reply::status_detail_in(read, &session, head.as_ref())?;
            let activity = read.sessions().recent_hosted_activity(&session.id)?;
            if matches!(
                status,
                Some(crate::WorkspaceReplyStatus::NeedsReconciliation)
            ) && matches!(selection, HostedAgentSelection::Antigravity { .. })
                && activity
                    .iter()
                    .any(|event| event["RateLimit"]["status"] == "quota_limited")
            {
                outcome_detail = Some("Antigravity reported a Google AI quota limit. Check your quota and wait for it to reset. The reply stays on hold until its effects are reconciled.".into());
            }
            let stop = match head.as_ref() {
                Some(entry)
                    if active
                        && !session.closed()
                        && reply_outstanding(entry)
                        && !entry.cancel_requested
                        && cancellable(read.sessions(), entry, id)? =>
                {
                    Some(ChatStop {
                        session: session.id.clone(),
                        delivery: entry.id.clone(),
                    })
                }
                _ => None,
            };
            let steer = if active
                && !session.closed()
                && matches!(selection, HostedAgentSelection::Antigravity { .. })
                && let Some(entry) = head
                    .as_ref()
                    .filter(|entry| entry.state == QueueState::Claimed && !entry.cancel_requested)
                && let Some(turn) = &entry.operation_id
                && self
                    .turn_engine()
                    .hosted_agents
                    .as_ref()
                    .is_some_and(|host| host.can_steer_chat(project, id, &turn.0))
                && read.sessions().hosted_turn_state(id, &turn.0)? == Some(HostedTurnState::Started)
            {
                Some(ChatStop {
                    session: id.clone(),
                    delivery: entry.id.clone(),
                })
            } else {
                None
            };
            let commands = self
                .turn_engine()
                .hosted_agents
                .as_ref()
                .map(|catalog| catalog.chat_commands(project, &selection))
                .unwrap_or_default();
            Ok(Some(ChatState {
                selection,
                available,
                fresh_session_required,
                activity,
                attachment_capabilities,
                commands,
                status,
                outcome_detail,
                stop_requested,
                stop,
                steer,
            }))
        })
    }

    /// The outer option identifies hosted sessions, including those without a current preview.
    pub fn hosted_chat_preview(
        &self,
        ctx: &InvocationContext,
        id: &Id,
    ) -> Result<Option<Option<LiveTurn>>, StorageError> {
        self.read_hosted_chat_preview(ctx, id)?
            .map(|read| read.outcome.into_result())
            .transpose()
    }

    pub fn read_hosted_chat_preview(
        &self,
        ctx: &InvocationContext,
        id: &Id,
    ) -> Result<Option<PreviewRead>, StorageError> {
        let store = &**self.store();
        human(&store.info(), ctx)?;
        let (revision, candidate) = self.turn_engine().hosted_chat_text.capture(id);
        let checked = read_snapshot(store, &Default::default(), |read| {
            let Some((session, _)) = owner(read, ctx, id)? else {
                return Ok(None);
            };
            let project = session
                .project_id
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?;
            if session.closed()
                || !read
                    .projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
            {
                return Ok(Some(PreviewOutcome::Denied));
            }
            if let Some(turn) = &candidate
                && (turn.context_epoch != session.context_epoch
                    || (turn.finalized_through.is_none()
                        && !super::chat::live_reply_current(read.queue(), id, &turn.attempt_id.0)?))
            {
                return Ok(Some(PreviewOutcome::Denied));
            }
            Ok(Some(PreviewOutcome::Current(candidate)))
        });
        match checked {
            Ok(outcome) => Ok(outcome.map(|outcome| PreviewRead { revision, outcome })),
            Err(error) => Ok(Some(PreviewRead {
                revision,
                outcome: PreviewOutcome::Failed {
                    error,
                    handover: None,
                },
            })),
        }
    }

    pub fn steer_hosted_chat_received(
        &self,
        ctx: &InvocationContext,
        target: &ChatStop,
        text: &str,
        received: devworks_core::services::desktop::ControlEpoch,
    ) -> Result<(), StorageError> {
        let store = &**self.store();
        human(&store.info(), ctx)?;
        if !self.control_quiet_since(received) || !super::steering_text(text) {
            return Err(StorageError::ScopeDenied);
        }
        let (project, turn) = read_snapshot(store, &Default::default(), |read| {
            let (session, selection) =
                owner(read, ctx, &target.session)?.ok_or(StorageError::ScopeDenied)?;
            let project = session
                .project_id
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?;
            if session.closed()
                || !matches!(selection, HostedAgentSelection::Antigravity { .. })
                || !read
                    .projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
                || ctx.worktree().is_some_and(|worktree| {
                    selection.chat_checkout().is_none_or(|(id, revision)| {
                        worktree.id() != id || worktree.ownership_revision() != revision.get()
                    })
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            let entry = read
                .queue()
                .partition_head(CONSUMER, session.id.as_str())?
                .filter(|entry| {
                    entry.id == target.delivery
                        && entry.state == QueueState::Claimed
                        && !entry.cancel_requested
                })
                .ok_or(StorageError::ScopeDenied)?;
            let turn = entry.operation_id.ok_or(StorageError::ScopeDenied)?.0;
            if read.sessions().hosted_turn_state(&session.id, &turn)?
                != Some(HostedTurnState::Started)
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok((project.clone(), turn))
        })?;
        if !self.control_quiet_since(received) {
            return Err(StorageError::ScopeDenied);
        }
        self.turn_engine()
            .hosted_agents
            .as_ref()
            .ok_or(StorageError::ScopeDenied)?
            .steer_chat(
                &project,
                &target.session,
                &turn,
                super::HostedSteering {
                    human: ctx.clone(),
                    text: text.to_owned(),
                },
            )
    }

    pub fn stop_hosted_chat(
        &self,
        ctx: &InvocationContext,
        stop: &ChatStop,
    ) -> Result<(), StorageError> {
        let store = &**self.store();
        human(&store.info(), ctx)?;
        let id = stop.session.clone();
        let (ctx, stop) = (ctx.clone(), stop.clone());
        run_write(store, WriteOptions::host_state(), move |tx| {
            human(tx.store(), &ctx)?;
            let session = tx
                .sessions()
                .session(&stop.session)?
                .ok_or(StorageError::ScopeDenied)?;
            let project = session
                .project_id
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?;
            if session.closed()
                || session.root_id.is_some()
                || session.created_by != *ctx.principal()
                || ctx.project_id().is_some_and(|p| p != project)
                || ctx.session_id().is_some_and(|s| s != &session.id)
                || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                || tx.sessions().hosted_agent(&session.id)?.is_none()
                || !tx
                    .projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
            {
                return Err(StorageError::ScopeDenied);
            }
            let entry = tx
                .queue()
                .partition_head(CONSUMER, session.id.as_str())?
                .filter(|entry| entry.id == stop.delivery && reply_outstanding(entry))
                .ok_or(StorageError::ScopeDenied)?;
            if !cancellable(tx.sessions(), &entry, &session.id)? {
                return Err(StorageError::ScopeDenied);
            }
            tx.queue().cancel(&entry.id)?;
            Ok(())
        })?;
        if let Some(agent) = &self.turn_engine().hosted_agents {
            agent.close_idle_chat(&id);
        }
        Ok(())
    }
}

fn cancellable(
    sessions: &dyn devworks_core::ports::storage::SessionRead,
    entry: &QueueEntry,
    id: &Id,
) -> Result<bool, StorageError> {
    let operation = entry
        .operation_id
        .as_ref()
        .ok_or(StorageError::ScopeDenied)?;
    Ok(matches!(
        sessions.hosted_turn_state(id, &operation.0)?,
        None | Some(HostedTurnState::Started)
    ))
}
