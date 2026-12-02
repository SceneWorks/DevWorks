//! Composition of the native Claude Code protocol with the owning DevWorks turn.
//! An installation may advertise a model only through its qualified platform host.
use devworks_adapters::claude_code::{
    ClaudeCodeHost, ClaudeCodeSession, ClaudeError, ClaudeEvent, ClaudePermission,
    ClaudeSessionOptions,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::InvocationContext;
use devworks_core::fingerprint::canonical_digest_or_text;
use devworks_core::ports::storage::{
    ApplicationStore, ApprovalSource, ConfigScope, ReadOptions, StorageError, read_snapshot,
};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::process::{
    LaunchPolicy, OwnedProcess, ProcessSupervisor, StopOutcome,
};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, require_offer,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedPermissionDecision, HostedTurn, HostedTurnEnd,
    HostedTurnFuture,
};
use serde_json::{Value, json};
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

    /// Stage an exact native human decision. The returned handle only identifies a proposal.
    /// Absence of support immediately denies this tool request.
    fn stage_permission(
        &self,
        _context: &InvocationContext,
        _binding: &Value,
    ) -> Result<Option<Id>, StorageError> {
        Ok(None)
    }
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
pub const PERMISSION_OPERATION: &str = "hosted.claude_tool_permission";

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
            id: &self.turn.id,
            native_session: &self.turn.native_session_id,
            native_message: &self.turn.native_message_id,
            stopped: &stopped,
            record: &record,
        }
        .dispatch(session, &self.turn.prompt, grant.deadline)
    }
}

struct ActiveTurn<'a> {
    installation: &'a Installation,
    context: &'a InvocationContext,
    id: &'a Id,
    native_session: &'a str,
    native_message: &'a str,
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
        let end = if let Err(end) = (self.record)(HostedEvent::ProcessStarted {
            process: process.clone(),
        }) {
            end
        } else if (self.stopped)() || Instant::now() >= deadline {
            interrupted()
        } else {
            match session.send_turn_with_id(self.native_message, prompt) {
                Ok(()) => self
                    .consume(&mut session, deadline)
                    .unwrap_or_else(|end| end),
                // A pipe write may have reached the child even when it failed locally.
                Err(ClaudeError::Transport | ClaudeError::Timeout | ClaudeError::UncertainStop) => {
                    ambiguous()
                }
                Err(error) => refused(error),
            }
        };
        settle(end, session.stop(), &process)
    }

    fn consume(
        &self,
        session: &mut ClaudeCodeSession,
        deadline: Instant,
    ) -> Result<HostedTurnEnd, HostedTurnEnd> {
        let mut pending = BTreeMap::new();
        let mut poll_decisions_at = Instant::now();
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
                    self.permission_event(&request, HostedPermissionDecision::Requested)?;
                    if (self.stopped)() || Instant::now() >= deadline {
                        continue;
                    }
                    let binding = self.permission_binding(session.process(), &request);
                    let proposal = self
                        .installation
                        .policy
                        .stage_permission(self.context, &binding)
                        .map_err(|_| ambiguous())?;
                    if let Some(proposal) = proposal {
                        pending.insert(
                            request.id,
                            Pending {
                                request,
                                digest: canonical_digest_or_text(&binding),
                                proposal,
                            },
                        );
                    } else {
                        self.permission_event(&request, HostedPermissionDecision::Denied)?;
                        session
                            .reply_permission(request.id, false)
                            .map_err(|_| ambiguous())?;
                    }
                }
                Some(ClaudeEvent::PermissionCancelled(id)) => {
                    if let Some(p) = pending.remove(&id) {
                        self.permission_event(&p.request, HostedPermissionDecision::Cancelled)?;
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
                    for p in pending.values() {
                        self.permission_event(&p.request, HostedPermissionDecision::Cancelled)?;
                    }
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
            if !pending.is_empty() && Instant::now() >= poll_decisions_at {
                poll_decisions_at = Instant::now() + POLL;
                let decided = self
                    .decisions(session.process(), &pending)
                    .map_err(|_| ambiguous())?;
                for (id, allow) in decided {
                    if (self.stopped)() || Instant::now() >= deadline {
                        break;
                    }
                    if let Some(p) = pending.remove(&id) {
                        self.permission_event(
                            &p.request,
                            if allow {
                                HostedPermissionDecision::Granted
                            } else {
                                HostedPermissionDecision::Denied
                            },
                        )?;
                        if (self.stopped)() || Instant::now() >= deadline {
                            break;
                        }
                        session
                            .reply_permission(id, allow)
                            .map_err(|_| ambiguous())?;
                    }
                }
            }
        }
    }

    fn permission_event(
        &self,
        request: &ClaudePermission,
        decision: HostedPermissionDecision,
    ) -> Result<(), HostedTurnEnd> {
        (self.record)(HostedEvent::Permission {
            id: request.id,
            tool: request.tool.clone(),
            decision,
        })
    }

    fn permission_binding(&self, process: &OwnedProcess, p: &ClaudePermission) -> Value {
        let c = self.context;
        json!({
            "store": c.store_id(), "restoreEpoch": c.restore_epoch(), "project": c.project_id(),
            "principal": c.principal(), "principalKind": c.principal_kind().as_str(), "invocation": c.invocation_id(),
            "policyRevision": c.policy_revision(), "authority": c.authority_sources(), "activation": c.activation(),
            "root": c.root_id(), "assignment": c.assignment_id(), "session": c.session_id(),
            "worktree": c.worktree().map(|w| (w.id(),w.repository_id(),w.work_id(),w.ownership_revision())),
            "turn": self.id, "nativeSession":self.native_session, "message":self.native_message,
            "process":process.id, "request": p.id.to_string(), "toolUse": p.tool_use_id, "tool":p.tool, "input":p.input,
        })
    }

    fn decisions(
        &self,
        process: &OwnedProcess,
        pending: &BTreeMap<u64, Pending>,
    ) -> Result<Vec<(u64, bool)>, StorageError> {
        let Some(project) = self.context.project_id() else {
            return Err(StorageError::InvalidRecord(
                "Claude Code permission project".into(),
            ));
        };
        read_snapshot(&*self.installation.store, &ReadOptions::default(), |s| {
            let mut ready = Vec::new();
            for (id, p) in pending {
                let row = s.decisions().approval(&p.proposal)?;
                let exact = row.filter(|r| {
                    r.operation_kind == PERMISSION_OPERATION
                        && r.scope == ConfigScope::Project(project.clone())
                        && r.target_id == process.id
                        && r.restore_epoch == self.context.restore_epoch().get()
                        && r.author == *self.context.principal()
                        && r.author_kind == self.context.principal_kind()
                        && r.content_digest == p.digest
                        && canonical_digest_or_text(&r.payload["reviewed"]) == p.digest
                });
                let Some(row) = exact else {
                    ready.push((*id, false));
                    continue;
                };
                if row.state == "Pending" {
                    continue;
                }
                let audit = s
                    .decisions()
                    .human_decision(ApprovalSource::Generic, &p.proposal)?;
                let allow = row.state == "Approved"
                    && audit.is_some_and(|a| {
                        a.decision == "Approved"
                            && a.content_digest == p.digest
                            && a.scope_digest == row.scope_digest
                            && row.decided_by.as_ref() == Some(&a.actor)
                            && a.reviewed_proposal_revision.checked_add(1) == Some(row.revision)
                    });
                ready.push((*id, allow));
            }
            Ok(ready)
        })
    }
}

struct Pending {
    request: ClaudePermission,
    digest: String,
    proposal: Id,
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
            let detail = match end {
                HostedTurnEnd::Completed(answer) => format!("Claude Code returned: {answer}"),
                HostedTurnEnd::Refused(detail)
                | HostedTurnEnd::Unresolved(detail)
                | HostedTurnEnd::Interrupted(detail) => detail,
            };
            HostedTurnEnd::Unresolved(format!(
                "Could not verify that Claude Code process {} and its descendants stopped. {detail}",
                process.as_str()
            ))
        }
    }
}

#[cfg(all(test, unix))]
mod tests;
