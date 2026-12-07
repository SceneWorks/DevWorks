//! Composition of the native Claude Code protocol with the owning DevWorks turn.
//! An installation may advertise a model only through its qualified platform host.
use devworks_adapters::claude_code::{
    ClaudeCodeHost, ClaudeCodeSession, ClaudeError, ClaudeEvent, ClaudeSdkTool,
    ClaudeSessionOptions,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::fs::hosted_checkout::{CheckoutError, HostedCheckout};
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::authority::reads::ReadRoot;
use devworks_core::context::InvocationContext;
use devworks_core::ports::storage::{
    ApplicationStore, ReadOptions, StorageError, StoredGitWorktree, StoredHostedNativeSession,
    WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::approvals::hosted_permission;
use devworks_core::services::process::{
    LaunchPolicy, ProcessSupervisor, ScopedCheckout, StopOutcome,
};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, require_offer,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedPermissionDecision, HostedTurn, HostedTurnEnd,
    HostedTurnFuture,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) mod native;

/// Scope resolved from this invocation's current owner and generation by the native installation.
pub struct ClaudeLaunch {
    pub host: Arc<dyn ClaudeCodeHost>,
    pub worktree: PathBuf,
    pub worktree_id: Id,
    /// Stable, nonsecret identity of the verified native account and its confined profile.
    /// The host binds the actual child's credentials and history to that profile.
    pub login_binding: Digest,
    pub tools: Vec<String>,
    pub sdk_tools: Vec<ClaudeSdkTool>,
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
    supervisor: Arc<std::sync::OnceLock<Arc<ProcessSupervisor>>>,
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
        Self::from_boot(store, Arc::new(supervisor.into()), policy)
    }

    #[cfg_attr(
        not(all(target_os = "macos", target_arch = "aarch64")),
        allow(dead_code)
    )]
    pub(crate) fn from_boot(
        store: Arc<dyn ApplicationStore>,
        supervisor: Arc<std::sync::OnceLock<Arc<ProcessSupervisor>>>,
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
                || self.context.assignment_id().is_none()
                    && self
                        .turn
                        .selection
                        .chat_checkout()
                        .is_none_or(|(id, revision)| {
                            tree.id != *id
                                || tree.ownership_revision != revision.get()
                                || tree.owner_assignment_id.is_some()
                        })
                || self.context.assignment_id().is_some_and(|id| {
                    self.context.worktree().is_none()
                        || tree.owner_assignment_id.as_ref() != Some(id)
                        || tree.owner_root_id.as_ref() != self.context.root_id()
                        || &tree.owner != self.context.principal()
                })
                || self.context.worktree().is_some_and(|bound| {
                    bound.id() != &tree.id
                        || bound.repository_id() != &tree.repository_id
                        || bound.work_id() != &tree.work_id
                        || bound.ownership_revision() != tree.ownership_revision
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(tree)
        });
        let Ok(tree) = worktree else {
            return refused(ClaudeError::LaunchRefused);
        };
        if let Some(retained) = &self.turn.retained_native_session {
            if retained.session_id != self.turn.native_session_id
                || retained.binding["provider"] != "claude-code"
                || retained.binding["checkout"] != checkout_binding(&tree)
            {
                return refused(ClaudeError::LaunchRefused);
            }
        } else if self.turn.resume {
            return refused(ClaudeError::LaunchRefused);
        }
        let checkout = ScopedCheckout {
            id: tree.id.clone(),
            revision: tree.revision,
        };
        let hosted_checkout = (!grant.sdk_tools.is_empty()).then(|| {
            HostedCheckout::new(ReadRoot {
                location: grant.worktree.clone(),
                identity: tree.location.as_ref().map(|location| location.root),
            })
        });
        if self.stopped() || Instant::now() >= grant.deadline {
            return interrupted();
        }
        let HostedAgentSelection::ClaudeCode { model, .. } = &self.turn.selection else {
            return refused(ClaudeError::Unavailable);
        };
        let options = ClaudeSessionOptions {
            worktree: grant.worktree,
            checkout: Some(checkout),
            model: model.as_str().to_owned(),
            session_id: self.turn.native_session_id.clone(),
            resume: self.turn.resume,
            tools: grant.tools,
            sdk_tools: grant.sdk_tools,
        };
        let fs = NativeFilesystem::default();
        let policy = LaunchPolicy {
            fs: &fs,
            roots: &grant.roots,
            protected_branches: &grant.protected_branches,
        };
        let Some(supervisor) = self.installation.supervisor.get() else {
            return refused(ClaudeError::Unavailable);
        };
        let mut session = match ClaudeCodeSession::start(
            supervisor.clone(),
            &self.context,
            &policy,
            grant.host,
            options,
        ) {
            Ok(child) => child,
            Err(error) => return refused(error),
        };
        let login_binding = session
            .account_binding(grant.login_binding.as_str().as_bytes())
            .and_then(|binding| Digest::try_from(binding).ok())
            .unwrap_or(grant.login_binding);
        let binding = native_binding(&self.turn.native_session_id, &tree, &login_binding);
        if !matches_native_binding(
            &binding,
            self.turn.retained_native_session.as_ref(),
            self.turn.resume,
        ) {
            let process = session.process().id.clone();
            return settle(
                refused(ClaudeError::LaunchRefused),
                session.stop(),
                &process,
            );
        }
        let worktree = hosted_permission::Worktree::from(tree);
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
            disclosure: self.turn.disclosure.as_ref(),
            installation: &self.installation,
            context: &self.context,
            permission_turn: &self.turn.events.permission_turn(),
            native_session: &self.turn.native_session_id,
            native_message: &self.turn.native_message_id,
            worktree: &worktree,
            hosted_checkout: hosted_checkout.as_ref(),
            stopped: &stopped,
            record: &record,
        }
        .dispatch(session, &self.turn.prompt, grant.deadline, || {
            self.runtime
                .block_on(
                    self.turn
                        .events
                        .bind_native_session(&binding.session_id, binding.binding),
                )
                .map_err(|_| ClaudeError::LaunchRefused)
        })
    }
}

fn native_binding(
    session_id: &str,
    tree: &StoredGitWorktree,
    login_binding: &Digest,
) -> StoredHostedNativeSession {
    StoredHostedNativeSession {
        session_id: session_id.into(),
        binding: json!({
            "provider": "claude-code",
            "checkout": checkout_binding(tree),
            "loginBinding": login_binding,
        }),
    }
}

fn checkout_binding(tree: &StoredGitWorktree) -> String {
    let checkout = json!([tree.id, tree.ownership_revision, tree.path, tree.location]);
    devworks_core::fingerprint::sha256_hex(checkout.to_string().as_bytes())
}

fn matches_native_binding(
    proposed: &StoredHostedNativeSession,
    retained: Option<&StoredHostedNativeSession>,
    resume: bool,
) -> bool {
    match retained {
        Some(retained) => retained == proposed,
        None => !resume,
    }
}

struct ActiveTurn<'a> {
    disclosure: Option<&'a devworks_core::services::approvals::disclosure::HostedClearance>,
    installation: &'a Installation,
    context: &'a InvocationContext,
    permission_turn: &'a hosted_permission::Turn,
    native_session: &'a str,
    native_message: &'a str,
    worktree: &'a hosted_permission::Worktree,
    hosted_checkout: Option<&'a HostedCheckout>,
    stopped: &'a dyn Fn() -> bool,
    record: &'a dyn Fn(HostedEvent) -> Result<(), HostedTurnEnd>,
}

impl ActiveTurn<'_> {
    fn dispatch(
        &self,
        mut session: ClaudeCodeSession,
        prompt: &str,
        deadline: Instant,
        bind_native_session: impl FnOnce() -> Result<(), ClaudeError>,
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
            match session.send_turn_with_id(
                self.native_message,
                prompt,
                || self.ensure_running(deadline),
                || {
                    self.ensure_running(deadline)?;
                    bind_native_session()?;
                    self.authorize_dispatch(&process, true)
                        .map_err(|_| ClaudeError::LaunchRefused)?;
                    self.ensure_running(deadline)
                },
            ) {
                Ok(()) => self
                    .consume(&mut session, deadline, &mut pending)
                    .unwrap_or_else(|end| end),
                Err(ClaudeError::Interrupted) => interrupted(),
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

    fn ensure_running(&self, deadline: Instant) -> Result<(), ClaudeError> {
        if (self.stopped)() || Instant::now() >= deadline {
            return Err(ClaudeError::Interrupted);
        }
        Ok(())
    }

    fn authorize_dispatch(&self, process: &Id, prompt: bool) -> Result<(), StorageError> {
        let disclosure = self.disclosure.cloned();
        let context = self.context.clone();
        let turn = self.permission_turn.clone();
        let process = process.clone();
        let worktree = self.worktree.clone();
        let native_session = self.native_session.to_owned();
        run_write(
            &*self.installation.store,
            WriteOptions::observed(),
            move |tx| {
                hosted_permission::authorize_dispatch(
                    tx,
                    &context,
                    &turn,
                    hosted_permission::DispatchTarget {
                        process: &process,
                        worktree: &worktree,
                        native_session: &native_session,
                    },
                )?;
                if prompt {
                    devworks_core::services::approvals::disclosure::hosted_prompt(
                        tx,
                        &context,
                        disclosure.as_ref(),
                    )?;
                }
                Ok(())
            },
        )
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
        let mut denied = false;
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
                Some(ClaudeEvent::Permission(request) | ClaudeEvent::SdkTool(request)) => {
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
                    if !pending.is_empty() {
                        return Err(ambiguous());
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
                    } else if denied && self.context.assignment_id().is_some() {
                        HostedTurnEnd::Denied("A Claude Code action was denied.".into())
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
                    let result = if let Some(checkout) = self.hosted_checkout {
                        self.reply_sdk_tool(session, checkout, p, approved, deadline)
                    } else {
                        session
                            .reply_permission(id, approved, || self.consume_approval(p, deadline))
                    };
                    let allow = match result {
                        Ok(allow) => allow,
                        Err(ClaudeError::Interrupted) => return Ok(interrupted()),
                        Err(_) => return Err(ambiguous()),
                    };
                    denied |= !allow;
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

    fn consume_approval(&self, pending: &Pending, deadline: Instant) -> Result<bool, ClaudeError> {
        self.ensure_running(deadline)?;
        let (ctx, turn, request) = (
            self.context.clone(),
            self.permission_turn.clone(),
            pending.request.clone(),
        );
        let allow = run_write(
            &*self.installation.store,
            WriteOptions::host_state(),
            move |tx| hosted_permission::consume(tx, &ctx, &turn, &request),
        )
        .map_err(|_| ClaudeError::LaunchRefused)?;
        self.ensure_running(deadline)?;
        Ok(allow)
    }

    fn reply_sdk_tool(
        &self,
        session: &mut ClaudeCodeSession,
        checkout: &HostedCheckout,
        pending: &Pending,
        approved: bool,
        deadline: Instant,
    ) -> Result<bool, ClaudeError> {
        let id = pending.request.ordinal;
        if !approved || !self.consume_approval(pending, deadline)? {
            session.reply_sdk_tool(id, "DevWorks denied this action.".into(), true)?;
            return Ok(false);
        }
        let effect = session.begin_sdk_effect(id)?;
        let process = session.process().id.clone();
        let still_current = || {
            effect.still_admitted()
                && self.ensure_running(deadline).is_ok()
                && self.authorize_dispatch(&process, false).is_ok()
        };
        let result = checkout_effect(
            checkout,
            &pending.request.tool,
            &pending.request.input,
            still_current,
        );
        if matches!(result, Err(CheckoutError::Uncertain)) {
            return Err(ClaudeError::UncertainStop);
        }
        if !still_current() {
            return Err(
                if result.is_ok() && pending.request.tool == ClaudeSdkTool::WriteFile.name() {
                    ClaudeError::UncertainStop
                } else {
                    ClaudeError::Interrupted
                },
            );
        }
        let (text, failed) = match result {
            Ok(text) => (text, false),
            Err(_) => ("DevWorks refused the checkout operation.".into(), true),
        };
        session.reply_sdk_tool(id, text, failed)?;
        Ok(!failed)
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

fn checkout_effect(
    checkout: &HostedCheckout,
    tool: &str,
    input: &serde_json::Value,
    before_publish: impl FnOnce() -> bool,
) -> Result<String, CheckoutError> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Read {
        path: String,
    }
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Write {
        path: String,
        content: String,
    }
    match tool {
        name if name == ClaudeSdkTool::ReadFile.name() => {
            let request: Read =
                serde_json::from_value(input.clone()).map_err(|_| CheckoutError::OutsideScope)?;
            String::from_utf8(checkout.read(&request.path)?)
                .map_err(|_| CheckoutError::OutsideScope)
        }
        name if name == ClaudeSdkTool::WriteFile.name() => {
            let request: Write =
                serde_json::from_value(input.clone()).map_err(|_| CheckoutError::OutsideScope)?;
            checkout.write_checked(&request.path, request.content.as_bytes(), before_publish)?;
            Ok("DevWorks wrote the checkout file.".into())
        }
        _ => Err(CheckoutError::OutsideScope),
    }
}

struct Pending {
    request: hosted_permission::Request,
    may_be_staged: bool,
}

fn refused(error: ClaudeError) -> HostedTurnEnd {
    if error == ClaudeError::SignInRequired {
        return HostedTurnEnd::Refused(
            "Sign in to Claude Code with your Claude account, then retry.".into(),
        );
    }
    if error == ClaudeError::UsageCreditsEnabled {
        return HostedTurnEnd::Refused("Turn off Usage credits in Claude, then retry.".into());
    }
    if error == ClaudeError::CheckoutNeedsReconciliation {
        return HostedTurnEnd::Refused(
            "Resolve the previous process on this worktree before retrying Claude Code.".into(),
        );
    }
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
        | HostedTurnEnd::Denied(detail)
        | HostedTurnEnd::Unresolved(detail)
        | HostedTurnEnd::Interrupted(detail) => detail,
    }
}

#[cfg(all(test, unix))]
#[path = "hosted_claude/fixture_tests.rs"]
mod tests;
