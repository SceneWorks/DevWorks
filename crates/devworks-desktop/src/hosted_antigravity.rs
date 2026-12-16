//! ACP driver for an Antigravity turn admitted by the desktop host.
mod custody;
mod native;
use custody::{ChatCustody, ChildSession, IdleChat, QueuedSteering};
use devworks_adapters::antigravity::{
    AntigravitySession, DecisionRequest, HumanAnswer, RuntimeFault, SessionAuthority, SessionEvent,
    SessionOpen, SubscriptionAccess, TurnStop,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::process::antigravity::{
    AntigravityPaths, AntigravityProfileStamp, PinnedAntigravity, ScopedAntigravityLaunch,
};
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::InvocationContext;
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{
    ApplicationStore, ReadOptions, StorageError, StoredHostedNativeSession, WriteOptions,
    read_snapshot, run_write,
};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::approvals::hosted_permission;
use devworks_core::services::process::{LaunchPolicy, ProcessSupervisor};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, HostedChatAttachmentCapabilities, require_offer,
};
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedPermissionDecision, HostedSteering, HostedTurn,
    HostedTurnEnd, HostedTurnFuture,
};
pub(crate) use native::scope_tree as scoped_hosted_worktree;
pub use native::{NativeAntigravityHost, NativeAntigravitySettings};
#[cfg(test)]
mod tests;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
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

impl AntigravityLaunch {
    fn paths(&self) -> AntigravityPaths<'_> {
        AntigravityPaths {
            worktree: &self.worktree,
            profile: &self.profile,
            account_home: &self.account_home,
            temp: &self.temp,
        }
    }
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
    custody: Arc<ChatCustody>,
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
            custody: Arc::new(ChatCustody::default()),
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

    fn can_continue(
        &self,
        project: &ProjectId,
        session: &Id,
        retained: &StoredHostedNativeSession,
    ) -> bool {
        self.custody.can_continue(project, session, retained)
    }

    fn chat_attachment_capabilities(
        &self,
        project: &ProjectId,
        selection: &HostedAgentSelection,
        session: &Id,
        retained: Option<&StoredHostedNativeSession>,
    ) -> HostedChatAttachmentCapabilities {
        if let Some(retained) = retained {
            self.custody
                .attachment_capabilities(project, session, retained)
        } else {
            self.policy
                .chat_attachment_capabilities(project, selection, session, None)
        }
    }

    fn chat_commands(&self, project: &ProjectId, selection: &HostedAgentSelection) -> Vec<String> {
        self.policy.chat_commands(project, selection)
    }
}

impl HostedAgentConnector for AntigravityConnector {
    fn can_steer_chat(&self, project: &ProjectId, session: &Id, turn: &Id) -> bool {
        self.custody.can_steer(project, session, turn)
    }

    fn steer_chat(
        &self,
        project: &ProjectId,
        session: &Id,
        turn: &Id,
        message: HostedSteering,
    ) -> Result<(), StorageError> {
        self.custody.steer(project, session, turn, message)
    }

    fn close_idle_chat(&self, session: &Id) {
        self.custody.close_chat(session);
    }

    fn close_idle_chats(&self) {
        self.custody.close();
    }

    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        let store = self.store.clone();
        let supervisor = self.supervisor.clone();
        let policy = self.policy.clone();
        let custody = self.custody.clone();
        Box::pin(async move {
            let Some(supervisor) = supervisor.get().cloned() else {
                return refused(RuntimeFault::UnsupportedConfinement);
            };
            let saved = if context.assignment_id().is_none() {
                context.session_id().and_then(|id| custody.take(id))
            } else {
                None
            };
            let owner = match &saved {
                Some(chat) => chat.owner.clone(),
                None => Arc::new(Authority::new(turn.id.as_str().to_owned())),
            };
            let driver = Driver {
                store,
                context,
                turn,
                owner,
                stop,
            };
            driver.run(supervisor, policy, saved, custody).await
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
    disclosure: Option<devworks_core::services::approvals::disclosure::HostedClearance>,
    store: Arc<dyn ApplicationStore>,
    context: InvocationContext,
    turn: hosted_permission::Turn,
    worktree: hosted_permission::Worktree,
    process: Id,
    path: PathBuf,
    profile: AntigravityProfileStamp,
}

struct TurnControl {
    stop: watch::Receiver<bool>,
    deadline: Instant,
}

struct Authority {
    generation: String,
    control: Mutex<Option<TurnControl>>,
    paid_session: OnceLock<String>,
    dispatch: Mutex<Option<LiveDispatch>>,
    receipt: Mutex<Option<Receipt>>,
}

impl Authority {
    fn new(generation: String) -> Self {
        Self {
            generation,
            control: Mutex::new(None),
            paid_session: OnceLock::new(),
            dispatch: Mutex::new(None),
            receipt: Mutex::new(None),
        }
    }

    fn begin_turn(&self, stop: watch::Receiver<bool>, deadline: Instant) {
        *self.control.locked() = Some(TurnControl { stop, deadline });
    }

    fn idle(&self) {
        self.receipt.locked().take();
        self.dispatch.locked().take();
        self.control.locked().take();
    }

    fn stopped(&self) -> bool {
        self.control.locked().as_ref().is_some_and(|control| {
            *control.stop.borrow()
                || control.stop.has_changed().is_err()
                || Instant::now() >= control.deadline
        })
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
        let Some(dispatch) = self.dispatch.locked().clone() else {
            return false;
        };
        let Some(native_session) = self.paid_session.get() else {
            return false;
        };
        let store = dispatch.store.clone();
        let native_session = native_session.clone();
        generation == self.generation
            && !self.stopped()
            && dispatch.profile.verify().is_ok()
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
                )?;
                devworks_core::services::approvals::disclosure::hosted_prompt(
                    tx,
                    &dispatch.context,
                    dispatch.disclosure.as_ref(),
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
        let Some(dispatch) = self.dispatch.locked().clone() else {
            return false;
        };
        let Some(receipt) = self.take_receipt(proposal, decision, answer) else {
            return false;
        };
        let Some(request) = receipt.request else {
            return false;
        };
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
    stop: watch::Receiver<bool>,
}

impl Driver {
    async fn run(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        policy: Arc<dyn QualifiedAntigravityHost>,
        saved: Option<IdleChat>,
        custody: Arc<ChatCustody>,
    ) -> HostedTurnEnd {
        if self.stop_requested() {
            return self.close_saved(saved, stopped()).await;
        }
        let HostedAgentSelection::Antigravity {
            model, thinking, ..
        } = &self.turn.selection
        else {
            return self
                .close_saved(saved, refused(RuntimeFault::UnsupportedCapability))
                .await;
        };
        if !model.as_str().starts_with("gemini-") {
            return self
                .close_saved(saved, refused(RuntimeFault::UnsupportedCapability))
                .await;
        }
        if saved.is_some() != self.turn.retained_native_session.is_some() {
            return self.close_saved(saved, fresh_chat()).await;
        }

        let grant = match self.authorize(&*policy) {
            Ok(grant) => grant,
            Err(fault) => return self.close_saved(saved, refused(fault)).await,
        };
        let worktree = match self.worktree(&grant) {
            Ok(worktree) => worktree,
            Err(_) => {
                return self
                    .close_saved(saved, refused(RuntimeFault::StaleScope))
                    .await;
            }
        };
        let path = grant.worktree.clone();
        let deadline = grant.deadline;
        let (mut child, content) = match saved {
            Some(mut chat) => {
                if Some(&chat.project) != self.context.project_id()
                    || self.turn.retained_native_session.as_ref() != Some(&chat.binding)
                    || chat.selection != self.turn.selection
                    || chat.worktree != worktree
                    || chat.path != path
                    || !chat.child.session.is_active()
                    || *chat.last_stop.borrow()
                {
                    return self.close_child(chat.child.session, fresh_chat()).await;
                }
                if let Err(fault) = chat
                    .child
                    .profile
                    .verify_grant(&grant.pinned, &grant.paths())
                {
                    return self.close_child(chat.child.session, refused(fault)).await;
                }
                let content = match prompt_content(
                    &self.turn,
                    chat.child.session.attachment_capabilities(),
                ) {
                    Ok(content) => content,
                    Err(reason) => {
                        if self.stop_requested() {
                            return self.close_child(chat.child.session, stopped()).await;
                        }
                        let Some(id) = self.context.session_id() else {
                            return self.close_child(chat.child.session, fresh_chat()).await;
                        };
                        chat.last_stop = self.stop.clone();
                        custody.retain(id.clone(), chat);
                        return HostedTurnEnd::Refused(reason.into());
                    }
                };
                self.owner.begin_turn(self.stop.clone(), deadline);
                // Drain updates received while no durable turn owned the session. The ACP
                // runner rejects callbacks while it has no active native prompt.
                let mut child = chat.child;
                for _ in 0..child.feed.len() {
                    if child.feed.try_recv().is_err() {
                        break;
                    }
                }
                let record = self
                    .record(HostedEvent::ProcessStarted {
                        process: child.process.clone(),
                    })
                    .await;
                if let Err(end) = record {
                    return self.close_child(child.session, end).await;
                }
                (child, content)
            }
            None => {
                self.owner.begin_turn(self.stop.clone(), deadline);
                let child = match self.open_child(supervisor, grant).await {
                    Ok(child) => child,
                    Err(end) => return end,
                };
                let content =
                    match prompt_content(&self.turn, child.session.attachment_capabilities()) {
                        Ok(content) => content,
                        Err(reason) => {
                            return self
                                .close_child(child.session, HostedTurnEnd::Refused(reason.into()))
                                .await;
                        }
                    };
                (child, content)
            }
        };
        let active = ActiveTurn {
            driver: self,
            worktree,
            path,
            process: child.process.clone(),
            profile: child.profile.clone(),
            deadline,
            permission_turn: self.turn.events.permission_turn(),
        };
        let binding = match active
            .prepare(&child.session, model, thinking.as_ref())
            .await
        {
            Ok(binding) => binding,
            Err(end) => return self.close_child(child.session, end).await,
        };
        let mut pending = BTreeMap::new();
        let end = active
            .dispatch(
                &child.session,
                content,
                &mut child.feed,
                &mut pending,
                &custody,
            )
            .await;
        if let HostedTurnEnd::Completed(answer) = &end
            && !answer.trim().is_empty()
            && answer.len() <= 65536
            && pending.is_empty()
            && child.session.is_active()
            && !self.owner.stopped()
            && self.context.assignment_id().is_none()
            && let (Some(project), Some(id)) =
                (self.context.project_id(), self.context.session_id())
        {
            // No permission or prompt can be authorized between durable turns. The next turn
            // must pass ordinary project admission and the exact stop/approval fences again.
            self.owner.idle();
            custody.retain(
                id.clone(),
                IdleChat {
                    child,
                    owner: self.owner.clone(),
                    project: project.clone(),
                    selection: self.turn.selection.clone(),
                    worktree: active.worktree,
                    path: active.path,
                    binding,
                    last_stop: self.stop.clone(),
                },
            );
            return end;
        }

        let end = self.close_child(child.session, end).await;
        let mut unsettled = false;
        for request in pending.values() {
            if active.withdraw(request).await.is_err() {
                unsettled = true;
            }
        }
        self.owner.receipt.locked().take();
        if unsettled {
            HostedTurnEnd::Unresolved(
                "Antigravity tool approvals still require reconciliation.".into(),
            )
        } else {
            end
        }
    }

    fn stop_requested(&self) -> bool {
        *self.stop.borrow() || self.stop.has_changed().is_err()
    }

    async fn close_saved(&self, saved: Option<IdleChat>, end: HostedTurnEnd) -> HostedTurnEnd {
        match saved {
            Some(chat) => self.close_child(chat.child.session, end).await,
            None => end,
        }
    }

    async fn close_child(&self, child: AntigravitySession, end: HostedTurnEnd) -> HostedTurnEnd {
        match child.close().await {
            Ok(()) => end,
            Err(fault)
                if (self.stop_requested() || self.owner.stopped())
                    && !matches!(fault, RuntimeFault::StopUnverified { .. }) =>
            {
                stopped()
            }
            Err(fault) => ambiguous(fault),
        }
    }

    async fn open_child(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        grant: AntigravityLaunch,
    ) -> Result<ChildSession, HostedTurnEnd> {
        let (launch, _pinned) =
            match start_native(supervisor, self.context.clone(), grant, self.owner.clone()).await {
                Ok(launch) => launch,
                Err(RuntimeFault::StaleScope) if self.owner.stopped() => return Err(stopped()),
                Err(fault) if startup_uncertain(&fault) => return Err(ambiguous(fault)),
                Err(fault) => return Err(refused(fault)),
            };
        let process = launch.process_id().clone();
        let profile = launch.profile_stamp().cloned().ok_or_else(|| {
            ambiguous(RuntimeFault::StopUnverified {
                cause: Some(Box::new(RuntimeFault::UnsupportedConfinement)),
            })
        })?;
        let (send, feed) = mpsc::channel(128);
        let opening = AntigravitySession::open(launch, SessionOpen::default(), send);
        let recorded = self
            .record(HostedEvent::ProcessStarted {
                process: process.clone(),
            })
            .await;
        let session = match opening.await {
            Ok(session) => session,
            Err(fault) if startup_uncertain(&fault) => return Err(ambiguous(fault)),
            Err(RuntimeFault::StaleScope) if self.owner.stopped() => return Err(stopped()),
            Err(fault) => return Err(recorded.err().unwrap_or_else(|| refused(fault))),
        };
        if let Err(end) = recorded {
            return Err(self.close_child(session, end).await);
        }
        Ok(ChildSession {
            session,
            feed,
            process,
            profile,
        })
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
            let root = tree
                .location
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?
                .root;
            let actual = std::fs::symlink_metadata(&grant.worktree)
                .map_err(|_| StorageError::ScopeDenied)?;
            if tree.removed
                || !actual.is_dir()
                || actual.dev() != root.volume
                || actual.ino() != root.file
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
            grant.paths(),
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
    profile: AntigravityProfileStamp,
    deadline: Instant,
    permission_turn: hosted_permission::Turn,
}

impl ActiveTurn<'_> {
    async fn prepare(
        &self,
        session: &AntigravitySession,
        model: &Id,
        thinking: Option<&Id>,
    ) -> Result<StoredHostedNativeSession, HostedTurnEnd> {
        let info = session.info();
        let Some(plan) = info.personal_plan else {
            return Err(refused(RuntimeFault::SubscriptionUnverified));
        };
        if self
            .driver
            .owner
            .paid_session
            .get()
            .is_some_and(|id| id != &info.id)
        {
            return Err(fresh_chat());
        }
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
        // The plan label does not identify the account. The durable handle supports fencing,
        // while the already authenticated process is the only owner allowed to continue it.
        let native = StoredHostedNativeSession {
            session_id: info.id,
            binding: json!({
                "provider": "antigravity", "version": info.runtime_version,
                "personalPlan": format!("{plan:?}"), "processId": self.process, "reattach": false,
            }),
        };
        if self
            .driver
            .turn
            .retained_native_session
            .as_ref()
            .is_some_and(|prior| prior != &native)
        {
            return Err(fresh_chat());
        }
        self.driver
            .turn
            .events
            .bind_native_session(&native.session_id, native.binding.clone())
            .await
            .map_err(|_| unsettled())?;
        self.profile.verify().map_err(refused)?;
        *self.driver.owner.dispatch.locked() = Some(LiveDispatch {
            disclosure: self.driver.turn.disclosure.clone(),
            store: self.driver.store.clone(),
            context: self.driver.context.clone(),
            turn: self.permission_turn.clone(),
            worktree: self.worktree.clone(),
            process: self.process.clone(),
            path: self.path.clone(),
            profile: self.profile.clone(),
        });
        Ok(native)
    }

    async fn dispatch(
        &self,
        session: &AntigravitySession,
        content: Vec<Value>,
        feed: &mut mpsc::Receiver<SessionEvent>,
        pending: &mut BTreeMap<String, Pending>,
        custody: &Arc<ChatCustody>,
    ) -> HostedTurnEnd {
        if self.driver.owner.stopped() {
            return stopped();
        }
        let mut stop = self.driver.stop.clone();
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut ordinal = 0_u64;
        let mut human_denied = false;
        let mut response = String::new();
        use devworks_core::services::sessions::hosted::chat_slash_command;
        match chat_slash_command(&self.driver.turn.prompt) {
            Ok(Some(command)) => {
                if self.driver.context.assignment_id().is_some()
                    || !native::hosted_session_commands(session)
                        .await
                        .iter()
                        .any(|offered| offered == command)
                {
                    return refused(RuntimeFault::CommandUnavailable);
                }
            }
            Err(reason) => return HostedTurnEnd::Refused(reason.into()),
            Ok(None) => {}
        }
        let purpose = if self.driver.context.assignment_id().is_some() {
            HostedAgentPurpose::Delegation
        } else {
            HostedAgentPurpose::Chat
        };
        let mut steering_slot = if self.driver.context.assignment_id().is_none()
            && let (Some(project), Some(id)) = (
                self.driver.context.project_id(),
                self.driver.context.session_id(),
            ) {
            custody.activate_steering(
                project.clone(),
                id.clone(),
                self.driver.turn.id.clone(),
                self.driver.stop.clone(),
            )
        } else {
            None
        };
        type Steering<'a> = Pin<Box<dyn Future<Output = Result<bool, HostedTurnEnd>> + Send + 'a>>;
        let mut steering: Option<Steering<'_>> = None;
        let mut results = PromptResults::default();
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
                    if let Some(slot) = &steering_slot
                        && matches!(&event, SessionEvent::Decision(_))
                    {
                        slot.set_waiting_for_review(true);
                    }
                    if let Err(end) = self.event(session, event, &mut response, &mut ordinal, pending).await {
                        return end;
                    }
                }
                result = &mut prompt, if results.original.is_none() => {
                    if let Some(mut queued) = steering_slot.take().and_then(|slot| slot.finish()) {
                        if let Err(end) = self.save_steering(&mut queued).await {
                            return end;
                        }
                        if let Err(end) = self.steering_status("not_applied").await {
                            return end;
                        }
                    }
                    // Google can apply the instruction to an active turn or answer it as a
                    // follow-up. Keep collecting text and decisions until both RPCs settle.
                    results.original = Some(result.map(|outcome| outcome.stop));
                },
                queued = async { steering_slot.as_mut().expect("steering slot").receive.recv().await },
                    if steering_slot.is_some() && steering.is_none() =>
                {
                    match queued {
                        Some(mut queued) => {
                            let Some(message) = queued.message.as_ref() else { return unsettled(); };
                            let content = vec![json!({"type":"text","text":message.text()})];
                            if let Err(end) = self.save_steering(&mut queued).await {
                                return end;
                            }
                            steering = Some(Box::pin(self.steer(session, content, queued)));
                        }
                        None => { steering_slot.take(); },
                    }
                }
                result = async { steering.as_mut().expect("steering request").await }, if steering.is_some() => {
                    steering.take();
                    match result {
                        Ok(applied) => results.steering_completed |= applied,
                        Err(end) => return end,
                    }
                }
                _ = interval.tick(), if !pending.is_empty() => {
                    match self.poll_decisions(session, pending).await {
                        Ok(denied) => human_denied |= denied,
                        Err(end) => return end,
                    }
                }
            }
            if let Some(slot) = &steering_slot {
                slot.set_waiting_for_review(!pending.is_empty());
            }
            if let Some(result) = results.take_finished(steering.is_some()) {
                if self.driver.owner.stopped() {
                    return stopped();
                }
                return match result {
                    Ok(stop) => turn_end(stop, response, purpose, human_denied),
                    Err(fault) => {
                        if purpose == HostedAgentPurpose::Chat
                            && quota_fault(&fault)
                            && let Err(end) = self
                                .driver
                                .record(HostedEvent::RateLimit {
                                    status: Some("quota_limited".into()),
                                    overage_status: None,
                                    overage: None,
                                })
                                .await
                        {
                            return end;
                        }
                        ambiguous(fault)
                    }
                };
            }
        }
    }

    async fn steer(
        &self,
        session: &AntigravitySession,
        content: Vec<Value>,
        _pending: QueuedSteering,
    ) -> Result<bool, HostedTurnEnd> {
        if self.driver.owner.stopped() {
            return Err(stopped());
        }
        match session.steer(content).await {
            Ok(result) if result.stop == TurnStop::EndTurn => {
                self.steering_status("applied").await?;
                Ok(true)
            }
            Err(RuntimeFault::SteeringNeedsDecision) => {
                self.steering_status("review_pending").await?;
                Ok(false)
            }
            Ok(_) | Err(RuntimeFault::InvalidInput | RuntimeFault::CommandUnavailable) => {
                self.steering_status("not_applied").await?;
                Ok(false)
            }
            Err(RuntimeFault::StaleScope) if self.driver.owner.stopped() => Err(stopped()),
            Err(fault) => Err(ambiguous(fault)),
        }
    }

    async fn save_steering(&self, queued: &mut QueuedSteering) -> Result<(), HostedTurnEnd> {
        let message = queued.message.take().ok_or_else(unsettled)?;
        self.driver
            .turn
            .events
            .append_steering(message)
            .await
            .map_err(|_| {
                if self.driver.owner.stopped() {
                    stopped()
                } else {
                    unsettled()
                }
            })?;
        queued.acknowledge_saved();
        Ok(())
    }

    async fn steering_status(&self, status: &str) -> Result<(), HostedTurnEnd> {
        self.driver
            .record(HostedEvent::SessionUpdate(json!({
                "sessionUpdate":"hosted_steering_status",
                "status":status
            })))
            .await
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
                    let outcome = match session.dismiss(decision.ticket).await {
                        Ok(()) => HostedPermissionDecision::Denied,
                        Err(RuntimeFault::DecisionWithdrawn) => HostedPermissionDecision::Cancelled,
                        Err(fault) => return Err(ambiguous(fault)),
                    };
                    record(HostedEvent::Permission {
                        id: *ordinal,
                        tool: tool_name.to_owned(),
                        decision: outcome,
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
            let allowed = state.as_deref() == Some("Approved")
                && approved_option(&request.decision, &self.path).as_deref()
                    == Some(&request.option);
            if self.driver.owner.stopped() {
                return Err(stopped());
            }
            let result = if allowed {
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
                result
            } else {
                session.reject(ticket.clone()).await
            };
            if matches!(result, Err(RuntimeFault::DecisionWithdrawn)) {
                self.withdraw(request).await?;
                pending.remove(&ticket);
                continue;
            }
            result.map_err(ambiguous)?;
            human_denied |= state.as_deref() == Some("Rejected");
            if !allowed {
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

#[derive(Default)]
struct PromptResults {
    original: Option<Result<TurnStop, RuntimeFault>>,
    steering_completed: bool,
}

impl PromptResults {
    fn take_finished(&mut self, steering_pending: bool) -> Option<Result<TurnStop, RuntimeFault>> {
        if steering_pending {
            return None;
        }
        self.original.take().map(|result| {
            result.map(|stop| match stop {
                TurnStop::Cancelled if self.steering_completed => TurnStop::EndTurn,
                _ => stop,
            })
        })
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

fn prompt_content(
    turn: &HostedTurn,
    capabilities: HostedChatAttachmentCapabilities,
) -> Result<Vec<Value>, &'static str> {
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
            Some(HostedAttachmentFormat::Image) if capabilities.image => {
                let bytes = base64::engine::general_purpose::STANDARD.encode(&attachment.bytes);
                json!({"type":"image","mimeType":mime,"data":bytes})
            }
            Some(HostedAttachmentFormat::EmbeddedText) if capabilities.embedded_context => {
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

fn quota_fault(fault: &RuntimeFault) -> bool {
    match fault {
        RuntimeFault::QuotaLimited => true,
        RuntimeFault::TurnInterrupted { cause }
        | RuntimeFault::StopUnverified { cause: Some(cause) } => quota_fault(cause),
        _ => false,
    }
}

fn turn_end(
    reason: TurnStop,
    response: String,
    purpose: HostedAgentPurpose,
    human_denied: bool,
) -> HostedTurnEnd {
    match reason {
        TurnStop::EndTurn if human_denied && purpose == HostedAgentPurpose::Delegation => HostedTurnEnd::Denied(
            "The Antigravity child stopped after a human denied a tool request. Its assigned worktree is available to inspect.".into(),
        ),
        TurnStop::EndTurn if response.len() > 65536 => HostedTurnEnd::Unresolved("The Antigravity reply exceeded the history limit.".into()),
        TurnStop::EndTurn if response.trim().is_empty() => match purpose {
            HostedAgentPurpose::Chat => HostedTurnEnd::Completed("Antigravity completed the turn without a text reply.".into()),
            HostedAgentPurpose::Delegation => HostedTurnEnd::Unresolved("Antigravity reported completion without a task result to verify.".into()),
        },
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

fn fresh_chat() -> HostedTurnEnd {
    HostedTurnEnd::Refused(
        "The authenticated Antigravity session is no longer running. Start a new project chat."
            .into(),
    )
}

fn stopped() -> HostedTurnEnd {
    HostedTurnEnd::Interrupted("Antigravity turn stopped.".into())
}

fn unsettled() -> HostedTurnEnd {
    HostedTurnEnd::Unresolved("Antigravity turn evidence could not be reconciled.".into())
}
