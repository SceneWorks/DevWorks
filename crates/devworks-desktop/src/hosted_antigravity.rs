//! ACP driver for an Antigravity turn admitted by the desktop host.
mod native;
use devworks_adapters::antigravity::{
    AntigravitySession, DecisionRequest, HumanAnswer, RuntimeFault, SessionAuthority, SessionEvent,
    SessionOpen, SubscriptionAccess, TurnStop,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::process::antigravity::{
    AntigravityPaths, PinnedAntigravity, ScopedAntigravityLaunch,
};
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::InvocationContext;
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{
    ApplicationStore, ReadOptions, StorageError, WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::approvals::hosted_permission;
use devworks_core::services::process::{LaunchPolicy, ProcessSupervisor};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, require_offer,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedPermissionDecision, HostedTurn, HostedTurnEnd,
    HostedTurnFuture,
};
pub use native::{NativeAntigravityHost, NativeAntigravitySettings};
#[cfg(test)]
mod tests;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

/// Exact scopes and isolated profile authorized by the desktop installation.
pub struct AntigravityLaunch {
    pub pinned: Arc<PinnedAntigravity>,
    pub worktree: PathBuf,
    pub worktree_id: Id,
    pub profile: PathBuf,
    pub account_home: PathBuf,
    pub temp: PathBuf,
    pub roots: ProtectedRoots,
    pub protected_branches: Vec<String>,
    pub deadline: Instant,
}

pub trait QualifiedAntigravityHost: HostedAgentCatalog {
    fn authorize(
        &self,
        context: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<AntigravityLaunch, RuntimeFault>;
}

pub struct AntigravityConnector {
    store: Arc<dyn ApplicationStore>,
    supervisor: Arc<OnceLock<Arc<ProcessSupervisor>>>,
    policy: Arc<dyn QualifiedAntigravityHost>,
}

impl AntigravityConnector {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        supervisor: Arc<ProcessSupervisor>,
        policy: Arc<dyn QualifiedAntigravityHost>,
    ) -> Self {
        Self::from_boot(store, Arc::new(OnceLock::from(supervisor)), policy)
    }

    /// Share the one native supervisor created during runtime boot.
    pub fn from_boot(
        store: Arc<dyn ApplicationStore>,
        supervisor: Arc<OnceLock<Arc<ProcessSupervisor>>>,
        policy: Arc<dyn QualifiedAntigravityHost>,
    ) -> Self {
        Self {
            store,
            supervisor,
            policy,
        }
    }
}

impl fmt::Debug for AntigravityConnector {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.write_str("AntigravityConnector")
    }
}

impl HostedAgentCatalog for AntigravityConnector {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        if self.supervisor.get().is_none() {
            return Vec::new();
        }
        self.policy
            .offers(project, purpose)
            .into_iter()
            .filter(|offer| matches!(offer, HostedAgentSelection::Antigravity { model, .. } if model.as_str().starts_with("gemini-")))
            .collect()
    }
}

impl HostedAgentConnector for AntigravityConnector {
    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        let store = self.store.clone();
        let supervisor = self.supervisor.clone();
        let policy = self.policy.clone();
        Box::pin(async move {
            let Some(supervisor) = supervisor.get().cloned() else {
                return refused(RuntimeFault::UnsupportedConfinement);
            };
            let owner = Arc::new(Authority {
                generation: turn.id.as_str().to_owned(),
                stop,
                deadline: OnceLock::new(),
                paid_session: OnceLock::new(),
                dispatch: OnceLock::new(),
                receipt: Mutex::new(None),
            });
            let driver = Driver {
                store,
                context,
                turn,
                owner,
            };
            driver.run(supervisor, policy).await
        })
    }
}

struct Receipt {
    proposal: Id,
    decision: DecisionRequest,
    option: String,
    request: Option<hosted_permission::Request>,
}

#[derive(Clone)]
struct LiveDispatch {
    store: Arc<dyn ApplicationStore>,
    context: InvocationContext,
    turn: hosted_permission::Turn,
    worktree: hosted_permission::Worktree,
    process: Id,
    path: PathBuf,
}

struct Authority {
    generation: String,
    stop: watch::Receiver<bool>,
    deadline: OnceLock<Instant>,
    paid_session: OnceLock<String>,
    dispatch: OnceLock<LiveDispatch>,
    receipt: Mutex<Option<Receipt>>,
}

impl Authority {
    fn stopped(&self) -> bool {
        *self.stop.borrow()
            || self.stop.has_changed().is_err()
            || self
                .deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= *deadline)
    }
}

impl SessionAuthority for Authority {
    fn current_generation(&self) -> Option<String> {
        (!self.stopped()).then(|| self.generation.clone())
    }

    fn resume_binding(&self) -> Option<String> {
        // A plan label does not distinguish two accounts with the same plan.
        None
    }

    fn subscription_access(&self, generation: &str, session: &str) -> SubscriptionAccess {
        if !self.stopped()
            && generation == self.generation
            && self.paid_session.get().is_some_and(|paid| paid == session)
        {
            SubscriptionAccess::VerifiedPaidPlan
        } else {
            SubscriptionAccess::Unverified
        }
    }

    fn authorize_prompt(&self, generation: &str) -> bool {
        let (Some(dispatch), Some(native_session)) = (self.dispatch.get(), self.paid_session.get())
        else {
            return false;
        };
        let dispatch = dispatch.clone();
        let store = dispatch.store.clone();
        let native_session = native_session.clone();
        generation == self.generation
            && !self.stopped()
            && run_write(&*store, WriteOptions::observed(), move |tx| {
                hosted_permission::authorize_dispatch(
                    tx,
                    &dispatch.context,
                    &dispatch.turn,
                    hosted_permission::DispatchTarget {
                        process: &dispatch.process,
                        worktree: &dispatch.worktree,
                        native_session: &native_session,
                    },
                )
            })
            .is_ok()
    }

    fn consume_human_decision(
        &self,
        proposal: &Id,
        decision: &DecisionRequest,
        answer: &HumanAnswer,
    ) -> bool {
        let Some(dispatch) = self.dispatch.get() else {
            return false;
        };
        let Some(receipt) = self.take_receipt(proposal, decision, answer) else {
            return false;
        };
        let Some(request) = receipt.request else {
            return false;
        };
        let dispatch = dispatch.clone();
        let store = dispatch.store.clone();
        approved_option(decision, &dispatch.path).as_deref() == Some(&receipt.option)
            && run_write(&*store, WriteOptions::host_state(), move |tx| {
                hosted_permission::consume(tx, &dispatch.context, &dispatch.turn, &request)
            })
            .unwrap_or(false)
            && !self.stopped()
    }
}

impl Authority {
    fn take_receipt(
        &self,
        proposal: &Id,
        decision: &DecisionRequest,
        answer: &HumanAnswer,
    ) -> Option<Receipt> {
        if self.stopped() {
            return None;
        }
        let mut receipt = self.receipt.locked();
        let matches = receipt.as_ref().is_some_and(|candidate| {
            let approved = &candidate.decision;
            &candidate.proposal == proposal
                && approved.ticket == decision.ticket
                && approved.generation == decision.generation
                && approved.session_id == decision.session_id
                && approved.turn_id == decision.turn_id
                && approved.method == decision.method
                && approved.params == decision.params
                && matches!(answer, HumanAnswer::Permission { option_id } if *option_id == candidate.option)
        });
        matches.then(|| receipt.take()).flatten()
    }
}

struct Driver {
    store: Arc<dyn ApplicationStore>,
    context: InvocationContext,
    turn: HostedTurn,
    owner: Arc<Authority>,
}

impl Driver {
    async fn run(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        policy: Arc<dyn QualifiedAntigravityHost>,
    ) -> HostedTurnEnd {
        if self.owner.stopped() {
            return stopped();
        }
        let HostedAgentSelection::Antigravity {
            model, thinking, ..
        } = &self.turn.selection
        else {
            return refused(RuntimeFault::UnsupportedCapability);
        };
        if !model.as_str().starts_with("gemini-") {
            return refused(RuntimeFault::UnsupportedCapability);
        }
        if self.turn.retained_native_session.is_some() {
            return HostedTurnEnd::Refused(
                "Antigravity cannot verify this saved session's account. Start a new project chat."
                    .into(),
            );
        }
        let grant = match self.authorize(&*policy) {
            Ok(grant) => grant,
            Err(fault) => return refused(fault),
        };
        let worktree = match self.worktree(&grant) {
            Ok(worktree) => worktree,
            Err(_) => return refused(RuntimeFault::StaleScope),
        };
        let path = grant.worktree.clone();
        let deadline = grant.deadline;
        let _ = self.owner.deadline.set(deadline);
        let (launch, _pinned) =
            match start_native(supervisor, self.context.clone(), grant, self.owner.clone()).await {
                Ok(launch) => launch,
                Err(RuntimeFault::StaleScope) if self.owner.stopped() => return stopped(),
                Err(fault) if startup_uncertain(&fault) => return ambiguous(fault),
                Err(fault) => return refused(fault),
            };
        let process = launch.process_id().clone();
        let (send, mut feed) = mpsc::channel(128);
        let opening = AntigravitySession::open(launch, SessionOpen::default(), send);
        let recorded = self
            .record(HostedEvent::ProcessStarted {
                process: process.clone(),
            })
            .await;
        let session = match opening.await {
            Ok(session) => session,
            Err(fault) if startup_uncertain(&fault) => return ambiguous(fault),
            Err(RuntimeFault::StaleScope) if self.owner.stopped() => return stopped(),
            Err(fault) => return recorded.err().unwrap_or_else(|| refused(fault)),
        };
        let active = ActiveTurn {
            driver: self,
            worktree,
            path,
            process,
            deadline,
            permission_turn: self.turn.events.permission_turn(),
        };
        let mut pending = BTreeMap::new();
        let end = match recorded {
            Err(end) => end,
            Ok(()) => match active.prepare(&session, model, thinking.as_ref()).await {
                Ok(()) => active.dispatch(&session, &mut feed, &mut pending).await,
                Err(end) => end,
            },
        };
        let close = session.close().await;
        let mut unsettled = false;
        for request in pending.values() {
            if active.withdraw(request).await.is_err() {
                unsettled = true;
            }
        }
        self.owner.receipt.locked().take();
        if unsettled {
            return HostedTurnEnd::Unresolved(
                "Antigravity tool approvals still require reconciliation.".into(),
            );
        }
        match close {
            Ok(()) => end,
            Err(fault)
                if self.owner.stopped()
                    && !matches!(fault, RuntimeFault::StopUnverified { .. }) =>
            {
                stopped()
            }
            Err(fault) => ambiguous(fault),
        }
    }

    fn authorize(
        &self,
        policy: &dyn QualifiedAntigravityHost,
    ) -> Result<AntigravityLaunch, RuntimeFault> {
        let project = self.context.project_id().ok_or(RuntimeFault::StaleScope)?;
        let store = self.store.info();
        if self.context.store_id() != &store.store_id
            || self.context.restore_epoch().get() != store.restore_epoch
        {
            return Err(RuntimeFault::StaleScope);
        }
        let purpose = if self.context.assignment_id().is_some() {
            HostedAgentPurpose::Delegation
        } else {
            HostedAgentPurpose::Chat
        };
        require_offer(Some(policy), project, purpose, &self.turn.selection)
            .map_err(|_| RuntimeFault::UnsupportedCapability)?;
        policy.authorize(&self.context, &self.turn)
    }

    fn worktree(
        &self,
        grant: &AntigravityLaunch,
    ) -> Result<hosted_permission::Worktree, StorageError> {
        let ctx = &self.context;
        let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?;
        read_snapshot(&*self.store, &ReadOptions::default(), |snapshot| {
            let tree = snapshot
                .git()
                .git_worktree(&grant.worktree_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let work = snapshot
                .work()
                .work(&tree.work_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if tree.removed
                || tree.location.is_none()
                || &work.project_id != project
                || !snapshot
                    .projects()
                    .members(project)?
                    .contains(&tree.repository_id)
                || grant.worktree.as_path() != Path::new(&tree.path)
                || self
                    .turn
                    .selection
                    .chat_checkout()
                    .is_some_and(|(id, revision)| {
                        &tree.id != id || tree.ownership_revision != revision.get()
                    })
                || ctx.assignment_id().is_some_and(|assignment| {
                    tree.owner_assignment_id.as_ref() != Some(assignment)
                        || tree.owner_root_id.as_ref() != ctx.root_id()
                        || &tree.owner != ctx.principal()
                })
                || ctx.worktree().is_some_and(|bound| {
                    bound.id() != &tree.id
                        || bound.repository_id() != &tree.repository_id
                        || bound.work_id() != &tree.work_id
                        || bound.ownership_revision() != tree.ownership_revision
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(hosted_permission::Worktree::from(tree))
        })
    }

    async fn record(&self, event: HostedEvent) -> Result<(), HostedTurnEnd> {
        self.turn
            .events
            .record(event)
            .await
            .map_err(|_| unsettled())
    }
}

async fn start_native(
    supervisor: Arc<ProcessSupervisor>,
    context: InvocationContext,
    grant: AntigravityLaunch,
    authority: Arc<Authority>,
) -> Result<(ScopedAntigravityLaunch, Arc<PinnedAntigravity>), RuntimeFault> {
    tokio::task::spawn_blocking(move || {
        if authority.stopped() {
            return Err(RuntimeFault::StaleScope);
        }
        let fs = NativeFilesystem::default();
        let policy = LaunchPolicy {
            fs: &fs,
            roots: &grant.roots,
            protected_branches: &grant.protected_branches,
        };
        ScopedAntigravityLaunch::start(
            supervisor,
            &context,
            &policy,
            &grant.pinned,
            AntigravityPaths {
                worktree: &grant.worktree,
                profile: &grant.profile,
                account_home: &grant.account_home,
                temp: &grant.temp,
            },
            authority,
        )
        .map(|launch| (launch, grant.pinned))
    })
    .await
    .map_err(|_| RuntimeFault::StopUnverified { cause: None })?
}

struct ActiveTurn<'a> {
    driver: &'a Driver,
    worktree: hosted_permission::Worktree,
    path: PathBuf,
    process: Id,
    deadline: Instant,
    permission_turn: hosted_permission::Turn,
}

impl ActiveTurn<'_> {
    async fn prepare(
        &self,
        session: &AntigravitySession,
        model: &Id,
        thinking: Option<&Id>,
    ) -> Result<(), HostedTurnEnd> {
        let info = session.info();
        let Some(plan) = info.personal_plan else {
            return Err(refused(RuntimeFault::SubscriptionUnverified));
        };
        let _ = self.driver.owner.paid_session.set(info.id.clone());
        if self.driver.owner.stopped() {
            return Err(stopped());
        }
        select_option(session, "model", model)
            .await
            .map_err(refused)?;
        if let Some(thinking) = thinking {
            select_option(session, "thought_level", thinking)
                .await
                .map_err(refused)?;
        }
        // The runtime does not provide a stable account identity. Persist the native handle for
        // this turn's permission fence, while marking the binding as unavailable for reattach.
        self.driver
            .turn
            .events
            .bind_native_session(
                &info.id,
                json!({
                    "provider": "antigravity", "version": info.runtime_version,
                    "personalPlan": format!("{plan:?}"), "reattach": false,
                }),
            )
            .await
            .map_err(|_| unsettled())?;
        self.driver
            .owner
            .dispatch
            .set(LiveDispatch {
                store: self.driver.store.clone(),
                context: self.driver.context.clone(),
                turn: self.permission_turn.clone(),
                worktree: self.worktree.clone(),
                process: self.process.clone(),
                path: self.path.clone(),
            })
            .map_err(|_| unsettled())
    }

    async fn dispatch(
        &self,
        session: &AntigravitySession,
        feed: &mut mpsc::Receiver<SessionEvent>,
        pending: &mut BTreeMap<String, Pending>,
    ) -> HostedTurnEnd {
        if self.driver.owner.stopped() {
            return stopped();
        }
        let mut stop = self.driver.owner.stop.clone();
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ordinal = 0_u64;
        let mut human_denied = false;
        let mut response = String::new();
        let content = match prompt_content(&self.driver.turn, &session.info().capabilities) {
            Ok(content) => content,
            Err(reason) => return HostedTurnEnd::Refused(reason.into()),
        };
        let prompt = session.prompt(content);
        tokio::pin!(prompt);
        loop {
            tokio::select! {
                biased;
                () = async { let _ = stop.wait_for(|requested| *requested).await; } => return stopped(),
                _ = tokio::time::sleep_until(self.deadline.into()) => return stopped(),
                event = feed.recv() => {
                    let event = match event {
                        Some(event) => event,
                        None => return ambiguous(RuntimeFault::Disconnected),
                    };
                    if let Err(end) = self.event(session, event, &mut response, &mut ordinal, pending).await {
                        return end;
                    }
                }
                result = &mut prompt => return match result {
                    Ok(result) => turn_end(result.stop, response, human_denied && self.driver.context.assignment_id().is_some()),
                    Err(RuntimeFault::StaleScope) if self.driver.owner.stopped() => stopped(),
                    Err(fault) => ambiguous(fault),
                },
                _ = interval.tick(), if !pending.is_empty() => {
                    match self.poll_decisions(session, pending).await {
                        Ok(denied) => human_denied |= denied,
                        Err(end) => return end,
                    }
                }
            }
        }
    }

    async fn event(
        &self,
        session: &AntigravitySession,
        event: SessionEvent,
        response: &mut String,
        ordinal: &mut u64,
        pending: &mut BTreeMap<String, Pending>,
    ) -> Result<(), HostedTurnEnd> {
        let record = |event| self.driver.record(event);
        match event {
            SessionEvent::Update(update) => {
                if update["sessionUpdate"] == "agent_message_chunk"
                    && update["content"]["type"] == "text"
                    && let Some(text) = update["content"]["text"].as_str()
                {
                    response.push_str(text);
                    record(HostedEvent::TextDelta(text.to_owned())).await?;
                } else if let Some(update) = view_update(&update, &self.path) {
                    record(HostedEvent::SessionUpdate(update)).await?;
                }
            }
            SessionEvent::Decision(decision) => {
                *ordinal = ordinal.checked_add(1).ok_or_else(unsettled)?;
                let tool = &decision.params["toolCall"];
                let tool_name = tool["name"].as_str().unwrap_or("unavailable");
                let option = approved_option(&decision, &self.path);
                let Some(option) = option.filter(|_| !self.driver.owner.stopped()) else {
                    session.dismiss(decision.ticket).await.map_err(ambiguous)?;
                    record(HostedEvent::Permission {
                        id: *ordinal,
                        tool: tool_name.to_owned(),
                        decision: HostedPermissionDecision::Denied,
                    })
                    .await?;
                    return Ok(());
                };
                let request = hosted_permission::Request {
                    process: self.process.clone(),
                    worktree: self.worktree.clone(),
                    native_session: decision.session_id.clone(),
                    message: decision.turn_id.clone(),
                    ordinal: *ordinal,
                    tool_use: tool["toolCallId"].as_str().ok_or_else(unsettled)?.into(),
                    tool: tool_name.into(),
                    input: decision.params.clone(),
                };
                let ticket = decision.ticket.clone();
                if pending
                    .insert(
                        ticket,
                        Pending {
                            decision,
                            option,
                            request: request.clone(),
                        },
                    )
                    .is_some()
                {
                    return Err(unsettled());
                }
                record(HostedEvent::Permission {
                    id: *ordinal,
                    tool: request.tool.clone(),
                    decision: HostedPermissionDecision::Requested,
                })
                .await?;
                self.write(
                    WriteOptions::host_state(),
                    request,
                    hosted_permission::stage,
                )
                .await?;
            }
            SessionEvent::DecisionCancelled(ticket) => {
                if let Some(request) = pending.get(&ticket) {
                    self.withdraw(request).await?;
                    pending.remove(&ticket);
                }
            }
        }
        Ok(())
    }

    async fn poll_decisions(
        &self,
        session: &AntigravitySession,
        pending: &mut BTreeMap<String, Pending>,
    ) -> Result<bool, HostedTurnEnd> {
        let ids: Vec<_> = pending
            .values()
            .map(|pending| {
                (
                    pending.decision.ticket.clone(),
                    pending.request.proposal_id(),
                )
            })
            .collect();
        let store = self.driver.store.clone();
        let ready = tokio::task::spawn_blocking(move || {
            read_snapshot(&*store, &ReadOptions::default(), |snapshot| {
                let mut ready = Vec::new();
                for (ticket, proposal) in ids {
                    let row = snapshot.decisions().approval(&proposal)?;
                    let state = row.map(|row| row.state);
                    if state.as_deref() != Some("Pending") {
                        ready.push((ticket, state));
                    }
                }
                Ok(ready)
            })
        })
        .await
        .map_err(|_| unsettled())?
        .map_err(|_| unsettled())?;
        let mut human_denied = false;
        for (ticket, state) in ready {
            if self.driver.owner.stopped() {
                return Err(stopped());
            }
            let request = &pending[&ticket];
            human_denied |= state.as_deref() == Some("Rejected");
            let allowed = state.as_deref() == Some("Approved")
                && approved_option(&request.decision, &self.path).as_deref()
                    == Some(&request.option);
            if self.driver.owner.stopped() {
                return Err(stopped());
            }
            if allowed {
                let proposal = request.request.proposal_id();
                self.driver.owner.receipt.locked().replace(Receipt {
                    proposal: proposal.clone(),
                    decision: request.decision.clone(),
                    option: request.option.clone(),
                    request: Some(request.request.clone()),
                });
                let result = session
                    .decide(
                        ticket.clone(),
                        proposal,
                        HumanAnswer::Permission {
                            option_id: request.option.clone(),
                        },
                    )
                    .await;
                self.driver.owner.receipt.locked().take();
                result.map_err(ambiguous)?;
            } else {
                session.reject(ticket.clone()).await.map_err(ambiguous)?;
                self.write(
                    WriteOptions::settlement(),
                    request.request.clone(),
                    hosted_permission::withdraw,
                )
                .await?;
            }
            self.driver
                .record(HostedEvent::Permission {
                    id: request.request.ordinal,
                    tool: request.request.tool.clone(),
                    decision: if allowed {
                        HostedPermissionDecision::Granted
                    } else {
                        HostedPermissionDecision::Denied
                    },
                })
                .await?;
            pending.remove(&ticket);
        }
        Ok(human_denied)
    }

    async fn withdraw(&self, pending: &Pending) -> Result<(), HostedTurnEnd> {
        self.write(
            WriteOptions::settlement(),
            pending.request.clone(),
            hosted_permission::withdraw,
        )
        .await?;
        self.driver
            .record(HostedEvent::Permission {
                id: pending.request.ordinal,
                tool: pending.request.tool.clone(),
                decision: HostedPermissionDecision::Cancelled,
            })
            .await
    }

    async fn write<T: Send + 'static>(
        &self,
        options: WriteOptions,
        request: hosted_permission::Request,
        operation: fn(
            &mut dyn devworks_core::ports::storage::WriteTransaction,
            &InvocationContext,
            &hosted_permission::Turn,
            &hosted_permission::Request,
        ) -> Result<T, StorageError>,
    ) -> Result<T, HostedTurnEnd> {
        let (store, context, turn) = (
            self.driver.store.clone(),
            self.driver.context.clone(),
            self.permission_turn.clone(),
        );
        tokio::task::spawn_blocking(move || {
            run_write(&*store, options, move |tx| {
                operation(tx, &context, &turn, &request)
            })
        })
        .await
        .map_err(|_| unsettled())?
        .map_err(|_| unsettled())
    }
}

struct Pending {
    decision: DecisionRequest,
    option: String,
    request: hosted_permission::Request,
}

fn approved_option(decision: &DecisionRequest, worktree: &Path) -> Option<String> {
    if decision.method != "session/request_permission"
        || worktree.canonicalize().ok().as_deref() != Some(worktree)
    {
        return None;
    }
    let tool = &decision.params["toolCall"];
    let args = tool.get("args")?.as_object()?;
    if tool["args"] != tool["rawInput"] {
        return None;
    }
    match (tool["name"].as_str()?, tool["kind"].as_str()?) {
        ("run_command", "execute")
            if args
                .get("BypassSandbox")
                .is_none_or(|bit| bit.as_bool() == Some(false)) =>
        {
            args.get("CommandLine")?
                .as_str()
                .filter(|command| !command.trim().is_empty())?;
        }
        ("write_file", "edit") => {
            let path = edit_path(worktree, args.get("Path")?.as_str()?)?;
            args.get("Content")?.as_str()?;
            if args
                .get("Overwrite")
                .is_some_and(|value| !value.is_boolean())
            {
                return None;
            }
            // ACP location metadata may be omitted for a pending edit. The exact Path and
            // Content in both input copies remain required. Any rendered location must agree.
            if let Some(locations) = tool.get("locations") {
                for location in locations.as_array()? {
                    if edit_path(worktree, location["path"].as_str()?)? != path {
                        return None;
                    }
                }
            }
        }
        _ => return None,
    }
    let mut options = decision.params["options"]
        .as_array()?
        .iter()
        .filter(|option| option["kind"] == "allow_once");
    let option = options.next()?["optionId"].as_str()?.to_owned();
    options.next().is_none().then_some(option)
}

/// Check existing ancestors as well as the target. A missing target may be created in an
/// existing directory. A loose symlink, git metadata, and discovered tool configuration
/// cannot be edited through the hosted file grant.
fn edit_path(worktree: &Path, requested: &str) -> Option<PathBuf> {
    let requested = Path::new(requested);
    let relative = if requested.is_absolute() {
        requested.strip_prefix(worktree).ok()?
    } else {
        requested
    };
    let mut components = relative
        .components()
        .filter(|component| *component != Component::CurDir)
        .peekable();
    components.peek()?;
    let mut path = worktree.to_path_buf();
    while let Some(component) = components.next() {
        let Component::Normal(name) = component else {
            return None;
        };
        if [".git", ".agents", ".agent", "_agents", "_agent", ".gemini"]
            .iter()
            .any(|blocked| name.eq_ignore_ascii_case(blocked))
        {
            return None;
        }
        path.push(name);
        let leaf = components.peek().is_none();
        match path.symlink_metadata() {
            Ok(metadata)
                if !metadata.is_symlink()
                    && if leaf {
                        metadata.is_file() && metadata.nlink() == 1
                    } else {
                        metadata.is_dir()
                    } => {}
            Err(error) if leaf && error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return None,
        }
    }
    Some(path)
}

fn view_update(update: &Value, worktree: &Path) -> Option<Value> {
    let kind = update["sessionUpdate"].as_str()?;
    match kind {
        "tool_call" | "tool_call_update" => {
            let mut display = json!({"sessionUpdate":kind, "toolCallId":update["toolCallId"],
                "kind":update["kind"], "status":update["status"], "title":update["title"]});
            if let Some(contents) = update["content"].as_array() {
                let diffs: Vec<_> = contents.iter().filter(|content| {
                    content["type"] == "diff" && content["path"].as_str().is_some_and(|path| edit_path(worktree, path).is_some())
                }).map(|diff| json!({"type":"diff", "path":diff["path"], "oldText":diff["oldText"], "newText":diff["newText"]})).collect();
                display["content"] = json!(diffs);
            }
            Some(display)
        }
        _ => None,
    }.filter(|view| view.to_string().len() <= 60 * 1024)
}

fn prompt_content(turn: &HostedTurn, caps: &Value) -> Result<Vec<Value>, &'static str> {
    use base64::Engine as _;
    use devworks_core::services::sessions::hosted::{
        HostedAttachmentFormat, chat_attachment_format,
    };
    let mut content = Vec::with_capacity(turn.attachments.len() + 1);
    if !turn.prompt.trim().is_empty() {
        content.push(json!({"type":"text","text":turn.prompt}));
    }
    for attachment in &turn.attachments {
        let mime = &attachment.reference.media_type;
        let chunk = match chat_attachment_format(mime) {
            Some(HostedAttachmentFormat::Image) if caps["promptCapabilities"]["image"] == true => {
                let bytes = base64::engine::general_purpose::STANDARD.encode(&attachment.bytes);
                json!({"type":"image","mimeType":mime,"data":bytes})
            }
            Some(HostedAttachmentFormat::EmbeddedText)
                if caps["promptCapabilities"]["embeddedContext"] == true =>
            {
                let text = std::str::from_utf8(&attachment.bytes)
                    .map_err(|_| "An attached text file is not UTF-8.")?;
                let uri = format!(
                    "devworks-artifact:///{}",
                    attachment.reference.artifact_id.as_str()
                );
                json!({"type":"resource","resource":{"uri":uri,"mimeType":mime,"text":text}})
            }
            _ => return Err("Antigravity did not advertise support for this attachment type."),
        };
        content.push(chunk);
    }
    Ok(content)
}

async fn select_option(
    session: &AntigravitySession,
    key: &str,
    id: &Id,
) -> Result<(), RuntimeFault> {
    session.set_option(key.into(), json!(id.as_str())).await?;
    let info = session.info();
    let mut matching = info
        .config_options
        .iter()
        .filter(|entry| entry["id"] == key);
    if matching
        .next()
        .is_some_and(|option| option["currentValue"] == id.as_str())
        && matching.next().is_none()
    {
        Ok(())
    } else {
        Err(RuntimeFault::UnsupportedCapability)
    }
}

fn turn_end(reason: TurnStop, response: String, denied_assignment: bool) -> HostedTurnEnd {
    match reason {
        TurnStop::EndTurn if denied_assignment => HostedTurnEnd::Interrupted(
            "The Antigravity child stopped after a human denied a tool request. Its assigned worktree is available to inspect.".into(),
        ),
        TurnStop::EndTurn => HostedTurnEnd::Completed(response),
        TurnStop::Cancelled => stopped(),
        TurnStop::Refusal => HostedTurnEnd::Unresolved("Antigravity refused the dispatched turn.".into()),
        _ => HostedTurnEnd::Unresolved("Antigravity reached a limit before completing the turn.".into()),
    }
}

fn startup_uncertain(fault: &RuntimeFault) -> bool {
    matches!(
        fault,
        RuntimeFault::StopUnverified { .. }
            | RuntimeFault::SessionCreationUnresolved
            | RuntimeFault::SessionCreationUnresolvedStaleScope
    )
}

fn refused(fault: RuntimeFault) -> HostedTurnEnd {
    HostedTurnEnd::Refused(fault.guidance().into())
}

fn ambiguous(fault: RuntimeFault) -> HostedTurnEnd {
    HostedTurnEnd::Unresolved(fault.guidance().into())
}

fn stopped() -> HostedTurnEnd {
    HostedTurnEnd::Interrupted("Antigravity turn stopped.".into())
}

fn unsettled() -> HostedTurnEnd {
    HostedTurnEnd::Unresolved("Antigravity turn evidence could not be reconciled.".into())
}
