//! Composition of the native Claude Code protocol with the owning DevWorks turn.
//! An installation may advertise a model only through its qualified platform host.
use devworks_adapters::claude_code::{
    ClaudeCodeHost, ClaudeCodeSession, ClaudeError, ClaudeEvent, ClaudeSessionOptions,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::InvocationContext;
use devworks_core::ports::storage::{
    ApplicationStore, ReadOptions, StorageError, WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::approvals::hosted_permission;
use devworks_core::services::process::{LaunchPolicy, ProcessSupervisor, StopOutcome};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, require_offer,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedPermissionDecision, HostedTurn, HostedTurnEnd,
    HostedTurnFuture,
};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Scope resolved from this invocation's current owner and generation by the native installation.
pub struct ClaudeLaunch {
    pub host: Arc<dyn ClaudeCodeHost>,
    pub worktree: PathBuf,
    pub worktree_id: Id,
    pub tools: Vec<String>,
    pub roots: ProtectedRoots,
    pub protected_branches: Vec<String>,
    pub deadline: Instant,
}

/// Installed platform policy, never derived from the prompt, environment, or a tool call.
/// An offer requires verified credentials, funding enforcement and confinement on this host.
/// The child host must continue enforcing those constraints until it verifies quiescence.
pub trait QualifiedClaudeHost: HostedAgentCatalog {
    fn authorize(
        &self,
        context: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<ClaudeLaunch, ClaudeError>;
}

struct Installation {
    store: Arc<dyn ApplicationStore>,
    supervisor: Arc<ProcessSupervisor>,
    policy: Arc<dyn QualifiedClaudeHost>,
}

#[derive(Clone, Default)]
pub struct ClaudeConnector(Option<Arc<Installation>>);

impl fmt::Debug for ClaudeConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClaudeConnector")
            .field("installed", &self.0.is_some())
            .finish()
    }
}

impl ClaudeConnector {
    pub fn unavailable() -> Self {
        Self::default()
    }

    pub fn with_host(
        store: Arc<dyn ApplicationStore>,
        supervisor: Arc<ProcessSupervisor>,
        policy: Arc<dyn QualifiedClaudeHost>,
    ) -> Self {
        Self(Some(Arc::new(Installation {
            store,
            supervisor,
            policy,
        })))
    }
}

impl HostedAgentCatalog for ClaudeConnector {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        self.0
            .as_ref()
            .map_or_else(Vec::new, |i| i.policy.offers(project, purpose))
    }
}

impl HostedAgentConnector for ClaudeConnector {
    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        let installation = self.0.clone();
        Box::pin(async move {
            let Some(installation) = installation else {
                return HostedTurnEnd::Refused(
                    "Claude Code has no qualified host on this installation.".into(),
                );
            };
            // Losing the async owner must also stop the blocking task, which Tokio cannot abort.
            let (_owner, owner_alive) = watch::channel(());
            let runtime = tokio::runtime::Handle::current();
            tokio::task::spawn_blocking(move || {
                let driver = Driver {
                    installation,
                    context,
                    turn,
                    stop,
                    owner_alive,
                    runtime,
                };
                driver.run()
            })
            .await
            .unwrap_or_else(|_| {
                HostedTurnEnd::Unresolved("Claude Code worker ended before settlement.".into())
            })
        })
    }
}

const POLL: Duration = Duration::from_millis(100);

struct Driver {
    installation: Arc<Installation>,
    context: InvocationContext,
    turn: HostedTurn,
    stop: watch::Receiver<bool>,
    owner_alive: watch::Receiver<()>,
    runtime: tokio::runtime::Handle,
}

impl Driver {
    fn stopped(&self) -> bool {
        *self.stop.borrow()
            || self.stop.has_changed().is_err()
            || self.owner_alive.has_changed().is_err()
    }

    fn run(self) -> HostedTurnEnd {
        if self.stopped() {
            return interrupted();
        }
        let Some(project) = self.context.project_id() else {
            return refused(ClaudeError::LaunchRefused);
        };
        let store = self.installation.store.info();
        if self.context.store_id() != &store.store_id
            || self.context.restore_epoch().get() != store.restore_epoch
        {
            return refused(ClaudeError::LaunchRefused);
        }
        let purpose = if self.context.assignment_id().is_some() {
            HostedAgentPurpose::Delegation
        } else {
            HostedAgentPurpose::Chat
        };
        if require_offer(
            Some(&*self.installation.policy),
            project,
            purpose,
            &self.turn.selection,
        )
        .is_err()
        {
            return refused(ClaudeError::Unavailable);
        }
        let grant = match self
            .installation
            .policy
            .authorize(&self.context, &self.turn)
        {
            Ok(grant) => grant,
            Err(error) => return refused(error),
        };
        let worktree = read_snapshot(&*self.installation.store, &ReadOptions::default(), |s| {
            let tree = s
                .git()
                .git_worktree(&grant.worktree_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let work = s
                .work()
                .work(&tree.work_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if tree.removed
                || tree.location.is_none()
                || &work.project_id != project
                || grant.worktree.as_path() != std::path::Path::new(&tree.path)
                || self.context.assignment_id().is_some_and(|id| {
                    tree.owner_assignment_id.as_ref() != Some(id)
                        || tree.owner_root_id.as_ref() != self.context.root_id()
                        || &tree.owner != self.context.principal()
                })
                || self.context.worktree().is_some_and(|bound| {
                    bound.id() != &tree.id || bound.ownership_revision() != tree.ownership_revision
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(hosted_permission::Worktree::from(tree))
        });
        let Ok(worktree) = worktree else {
            return refused(ClaudeError::LaunchRefused);
        };
        if self.stopped() || Instant::now() >= grant.deadline {
            return interrupted();
        }
        let HostedAgentSelection::ClaudeCode { model } = &self.turn.selection;
        let options = ClaudeSessionOptions {
            worktree: grant.worktree,
            model: model.as_str().to_owned(),
            session_id: self.turn.native_session_id.clone(),
            resume: self.turn.resume,
            tools: grant.tools,
        };
        let fs = NativeFilesystem::default();
        let policy = LaunchPolicy {
            fs: &fs,
            roots: &grant.roots,
            protected_branches: &grant.protected_branches,
        };
        let session = match ClaudeCodeSession::start(
            self.installation.supervisor.clone(),
            &self.context,
            &policy,
            grant.host,
            options,
        ) {
            Ok(child) => child,
            Err(error) => return refused(error),
        };
        let stopped = || self.stopped();
        let record = |event| {
            self.runtime
                .block_on(self.turn.events.record(event))
                .map_err(|_| {
                    HostedTurnEnd::Unresolved(
                        "Could not record evidence for the current Claude Code turn.".into(),
                    )
                })
        };
        ActiveTurn {
            installation: &self.installation,
            context: &self.context,
            permission_turn: &self.turn.events.permission_turn(),
            native_session: &self.turn.native_session_id,
            native_message: &self.turn.native_message_id,
            worktree: &worktree,
            stopped: &stopped,
            record: &record,
        }
        .dispatch(session, &self.turn.prompt, grant.deadline)
    }
}

struct ActiveTurn<'a> {
    installation: &'a Installation,
    context: &'a InvocationContext,
    permission_turn: &'a hosted_permission::Turn,
    native_session: &'a str,
    native_message: &'a str,
    worktree: &'a hosted_permission::Worktree,
    stopped: &'a dyn Fn() -> bool,
    record: &'a dyn Fn(HostedEvent) -> Result<(), HostedTurnEnd>,
}

impl ActiveTurn<'_> {
    fn dispatch(
        &self,
        mut session: ClaudeCodeSession,
        prompt: &str,
        deadline: Instant,
    ) -> HostedTurnEnd {
        let process = session.process().id.clone();
        let mut pending = BTreeMap::new();
        let end = if let Err(end) = (self.record)(HostedEvent::ProcessStarted {
            process: process.clone(),
        }) {
            end
        } else if (self.stopped)() || Instant::now() >= deadline {
            interrupted()
        } else {
            match session.send_turn_with_id(self.native_message, prompt) {
                Ok(()) => self
                    .consume(&mut session, deadline, &mut pending)
                    .unwrap_or_else(|end| end),
                // A pipe write may have reached the child even when it failed locally.
                Err(ClaudeError::Transport | ClaudeError::Timeout | ClaudeError::UncertainStop) => {
                    ambiguous()
                }
                Err(error) => refused(error),
            }
        };
        let end = settle(end, session.stop(), &process);
        let mut unresolved = false;
        for (id, request) in pending {
            if self.withdraw(id, &request).is_err() {
                unresolved = true;
            }
        }
        if unresolved {
            return HostedTurnEnd::Unresolved(format!(
                "Claude Code process {} has outstanding permission evidence to reconcile. {}",
                process.as_str(),
                end_detail(end)
            ));
        }
        end
    }

    fn consume(
        &self,
        session: &mut ClaudeCodeSession,
        deadline: Instant,
        pending: &mut BTreeMap<u64, Pending>,
    ) -> Result<HostedTurnEnd, HostedTurnEnd> {
        let mut poll_decisions_at = Instant::now();
        let changes = self.installation.store.commit_signal();
        let mut seen_commit = None;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if (self.stopped)() || remaining.is_zero() {
                // interrupt is advisory. stop() verifies the actual process tree before publication.
                let _ = session.interrupt();
                return Ok(interrupted());
            }
            let event = session
                .next_event(POLL.min(remaining))
                .map_err(|_| ambiguous())?;
            match event {
                Some(ClaudeEvent::TextDelta(text)) => (self.record)(HostedEvent::TextDelta(text))?,
                Some(ClaudeEvent::Permission(request)) => {
                    let id = request.id;
                    let p = pending.entry(id).or_insert_with(|| Pending {
                        request: hosted_permission::Request {
                            process: session.process().id.clone(),
                            worktree: self.worktree.clone(),
                            native_session: self.native_session.into(),
                            message: self.native_message.into(),
                            ordinal: id,
                            tool_use: request.tool_use_id,
                            tool: request.tool,
                            input: request.input,
                        },
                        may_be_staged: false,
                    });
                    self.permission_event(
                        id,
                        &p.request.tool,
                        HostedPermissionDecision::Requested,
                    )?;
                    if (self.stopped)() || Instant::now() >= deadline {
                        continue;
                    }
                    p.may_be_staged = true;
                    let (ctx, turn, request) = (
                        self.context.clone(),
                        self.permission_turn.clone(),
                        p.request.clone(),
                    );
                    run_write(
                        &*self.installation.store,
                        WriteOptions::host_state(),
                        move |tx| hosted_permission::stage(tx, &ctx, &turn, &request),
                    )
                    .map_err(|_| ambiguous())?;
                }
                Some(ClaudeEvent::PermissionCancelled(id)) => {
                    if let Some(p) = pending.get(&id) {
                        self.withdraw(id, p)?;
                        pending.remove(&id);
                    }
                }
                Some(ClaudeEvent::RateLimit(rate)) => {
                    let used_overage = rate.is_using_overage == Some(true);
                    (self.record)(HostedEvent::RateLimit {
                        status: rate.status,
                        overage_status: rate.overage_status,
                        overage: rate.is_using_overage,
                    })?;
                    if used_overage {
                        return Ok(HostedTurnEnd::Unresolved(
                            "Claude Code reported use of outside-plan credit.".into(),
                        ));
                    }
                }
                Some(ClaudeEvent::Result(result)) => {
                    let u = result.usage;
                    (self.record)(HostedEvent::Usage {
                        input_tokens: u.input_tokens,
                        output_tokens: u.output_tokens,
                        cache_creation_input_tokens: u.cache_creation_input_tokens,
                        cache_read_input_tokens: u.cache_read_input_tokens,
                        estimated_conversation_cost_usd: u.estimated_conversation_cost_usd,
                    })?;
                    return Ok(if result.is_error {
                        HostedTurnEnd::Unresolved(if result.text.is_empty() {
                            "Claude Code reported an error after dispatch.".into()
                        } else {
                            result.text
                        })
                    } else {
                        HostedTurnEnd::Completed(result.text)
                    });
                }
                Some(ClaudeEvent::InterruptAcknowledged) | None => {}
            }
            if (self.stopped)() || Instant::now() >= deadline {
                continue;
            }
            let committed = changes.as_ref().map(|signal| signal.generation());
            if !pending.is_empty()
                && Instant::now() >= poll_decisions_at
                && (committed.is_none() || committed != seen_commit)
            {
                seen_commit = committed;
                poll_decisions_at = Instant::now() + POLL;
                let decided = self.decisions(pending).map_err(|_| ambiguous())?;
                for (id, approved) in decided {
                    if (self.stopped)() || Instant::now() >= deadline {
                        break;
                    }
                    let p = &pending[&id];
                    let allow = if approved {
                        let (ctx, turn, request) = (
                            self.context.clone(),
                            self.permission_turn.clone(),
                            p.request.clone(),
                        );
                        run_write(
                            &*self.installation.store,
                            WriteOptions::host_state(),
                            move |tx| hosted_permission::consume(tx, &ctx, &turn, &request),
                        )
                        .map_err(|_| ambiguous())?
                    } else {
                        false
                    };
                    if (self.stopped)() || Instant::now() >= deadline {
                        break;
                    }
                    session
                        .reply_permission(id, allow)
                        .map_err(|_| ambiguous())?;
                    self.permission_event(
                        id,
                        &p.request.tool,
                        if allow {
                            HostedPermissionDecision::Granted
                        } else {
                            HostedPermissionDecision::Denied
                        },
                    )?;
                    pending.remove(&id);
                }
            }
        }
    }

    fn permission_event(
        &self,
        id: u64,
        tool: &str,
        decision: HostedPermissionDecision,
    ) -> Result<(), HostedTurnEnd> {
        (self.record)(HostedEvent::Permission {
            id,
            tool: tool.to_owned(),
            decision,
        })
    }

    fn withdraw(&self, id: u64, p: &Pending) -> Result<(), HostedTurnEnd> {
        let result = if p.may_be_staged {
            let (ctx, turn, request) = (
                self.context.clone(),
                self.permission_turn.clone(),
                p.request.clone(),
            );
            run_write(
                &*self.installation.store,
                WriteOptions::settlement(),
                move |tx| hosted_permission::withdraw(tx, &ctx, &turn, &request),
            )
        } else {
            Ok(())
        };
        // A cancelled native handle can no longer authorize effects. An orphaned human
        // proposal still needs reconciliation even if the evidence append also fails.
        self.permission_event(id, &p.request.tool, HostedPermissionDecision::Cancelled)?;
        result.map_err(|_| {
            HostedTurnEnd::Unresolved(format!(
                "Claude Code permission {id} could not be withdrawn."
            ))
        })
    }

    fn decisions(
        &self,
        pending: &BTreeMap<u64, Pending>,
    ) -> Result<Vec<(u64, bool)>, StorageError> {
        read_snapshot(&*self.installation.store, &ReadOptions::default(), |s| {
            let mut ready = Vec::new();
            for (id, p) in pending {
                if !p.may_be_staged {
                    continue;
                }
                let row = s.decisions().approval(&p.request.proposal_id())?;
                match row.as_ref().map(|row| row.state.as_str()) {
                    Some("Pending") => {}
                    state => ready.push((*id, state == Some("Approved"))),
                }
            }
            Ok(ready)
        })
    }
}

struct Pending {
    request: hosted_permission::Request,
    may_be_staged: bool,
}

fn refused(error: ClaudeError) -> HostedTurnEnd {
    if let ClaudeError::StartUncertain(process) = &error {
        return HostedTurnEnd::Unresolved(format!(
            "Claude Code process {} needs reconciliation after launch.",
            process.as_str()
        ));
    }
    if error == ClaudeError::UncertainStop {
        return ambiguous();
    }
    HostedTurnEnd::Refused(error.to_string())
}
fn interrupted() -> HostedTurnEnd {
    HostedTurnEnd::Interrupted("Claude Code turn stopped.".into())
}
fn ambiguous() -> HostedTurnEnd {
    HostedTurnEnd::Unresolved("Claude Code turn requires reconciliation before retry.".into())
}
fn settle(end: HostedTurnEnd, stop: StopOutcome, process: &Id) -> HostedTurnEnd {
    match stop {
        StopOutcome::Reaped { .. } => end,
        StopOutcome::Uncertain(_) => {
            let detail = end_detail(end);
            HostedTurnEnd::Unresolved(format!(
                "Could not verify that Claude Code process {} and its descendants stopped. {detail}",
                process.as_str()
            ))
        }
    }
}

fn end_detail(end: HostedTurnEnd) -> String {
    match end {
        HostedTurnEnd::Completed(answer) => format!("Claude Code returned this response. {answer}"),
        HostedTurnEnd::Refused(detail)
        | HostedTurnEnd::Unresolved(detail)
        | HostedTurnEnd::Interrupted(detail) => detail,
    }
}

#[cfg(all(test, unix))]
mod tests;
