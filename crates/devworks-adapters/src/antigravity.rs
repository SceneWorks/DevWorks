//! ACP v1 for the unmodified, scoped Google Antigravity runtime.
mod driver;
mod monitor;
mod session;
mod wire;
use self::driver::{Command, Driver};
use self::monitor::Monitor;
use self::wire::{Wire, response};
use crate::process::antigravity::ScopedAntigravityLaunch;
use devworks_core::protocol::Id;
use devworks_core::services::process::StopOutcome;
use serde_json::{Value, json};
pub use session::*;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, watch};
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeFault {
    MissingExecutable,
    ChangedExecutable,
    UnsupportedConfinement,
    WorkspaceCustomization,
    LaunchRefused,
    IncompatibleRuntime,
    PersonalLoginUnavailable,
    SignedOut,
    PersonalAccountUnverified,
    SubscriptionUnverified,
    ModelsUnavailable,
    QuotaLimited,
    ResourceUnavailable,
    ProviderError(i64),
    InvalidFrame,
    Disconnected,
    Deadline,
    SessionCreationUnresolved,
    SessionCreationUnresolvedStaleScope,
    StopUnverified { cause: Option<Box<RuntimeFault>> },
    RequestIdUnavailable,
    StaleScope,
    InvalidInput,
    Busy,
    UnsupportedCapability,
    CommandUnavailable,
    TurnUnresolved,
    TurnInterrupted { cause: Box<RuntimeFault> },
    CancellationUnconfirmed,
    SessionClosureUnresolved,
    EventDeliveryFailed,
}

impl RuntimeFault {
    /// Provider-controlled messages and error data can contain credentials or
    /// account details. Only the numeric provider code can leave this adapter.
    pub fn guidance(&self) -> &'static str {
        match self {
            Self::StaleScope => {
                "The session's project, worktree, account or activation binding is no longer current."
            }
            Self::InvalidInput => "The selected operation is invalid for this Antigravity session.",
            Self::Busy => "Wait for the current Antigravity operation to settle.",
            Self::UnsupportedCapability => {
                "This Antigravity runtime did not negotiate the requested capability."
            }
            Self::CommandUnavailable => {
                "The active Antigravity session did not offer this slash command."
            }
            Self::TurnUnresolved | Self::TurnInterrupted { .. } => {
                "Antigravity may have acted before the turn ended. Inspect the worktree and session before retrying."
            }
            Self::CancellationUnconfirmed => {
                "The provider did not report cancellation for the active turn."
            }
            Self::SessionClosureUnresolved => {
                "The runtime did not confirm closure of its saved session."
            }
            Self::EventDeliveryFailed => {
                "The session's event consumer could not accept runtime activity."
            }
            Self::MissingExecutable => {
                "Install Google's Antigravity CLI and register its agy executable in DevWorks."
            }
            Self::ChangedExecutable => {
                "Verify the installed Google Antigravity binary and its executable registration."
            }
            Self::UnsupportedConfinement => {
                "DevWorks could not verify Antigravity’s tool sandbox and hosted permissions on this host."
            }
            Self::WorkspaceCustomization => {
                "This worktree has Antigravity hooks, MCP servers, or plugins that run outside DevWorks approvals."
            }
            Self::LaunchRefused => {
                "Check DevWorks process admission and the current project's authority."
            }
            Self::IncompatibleRuntime => {
                "Use an official Antigravity CLI release that supports ACP v1."
            }
            Self::PersonalLoginUnavailable => {
                "Use an Antigravity CLI release that offers personal Google sign-in."
            }
            Self::PersonalAccountUnverified => {
                "The native cache did not establish a personal Google account. Use Antigravity personal sign-in to enable prompts."
            }
            Self::SubscriptionUnverified => {
                "Check paid-plan access in Antigravity. This session has no verified subscription funding."
            }
            Self::ModelsUnavailable => {
                "Antigravity did not report any available models. Check its connection and account quota."
            }
            Self::SignedOut => "Sign in with a personal Google account through Antigravity.",
            Self::QuotaLimited => {
                "Antigravity reported a quota violation. Check the account's quota and overage settings before retrying."
            }
            Self::ResourceUnavailable => {
                "The saved Antigravity session or referenced resource is unavailable. Check its current status."
            }
            Self::ProviderError(_) => {
                "Check account status, quota and credit settings in Antigravity. DevWorks could not verify the provider's reason."
            }
            Self::InvalidFrame => {
                "Antigravity sent an invalid ACP response. Check the installed CLI version."
            }
            Self::Disconnected => {
                "Antigravity disconnected. Check its status before starting another session."
            }
            Self::Deadline => {
                "Antigravity did not respond in time. Check its status before retrying."
            }
            Self::SessionCreationUnresolvedStaleScope => {
                "The new Antigravity session could not be confirmed under the original authority. Reconcile its account and worktree before retrying."
            }
            Self::SessionCreationUnresolved => {
                "DevWorks could not determine whether Antigravity created the session. Check existing sessions before retrying."
            }
            Self::RequestIdUnavailable => "The host could not create a secure ACP request ID.",
            Self::StopUnverified { cause: Some(cause) }
                if matches!(
                    cause.as_ref(),
                    Self::SessionCreationUnresolved | Self::SessionCreationUnresolvedStaleScope
                ) =>
            {
                "DevWorks could verify neither session creation nor process cleanup. Inspect the Antigravity sessions and DevWorks process record before retrying."
            }
            Self::StopUnverified { .. } => {
                "DevWorks could not confirm that the Antigravity process and its descendants stopped. Inspect the process record."
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TurnResult {
    pub stop: TurnStop,
    /// Unreported usage is unknown. Counts are never converted into charges here.
    pub usage: Option<Value>,
}

pub struct AntigravitySession {
    commands: mpsc::Sender<Command>,
    shutdown: watch::Sender<bool>,
    state: watch::Receiver<SessionInfo>,
    completion: watch::Receiver<Option<Result<(), RuntimeFault>>>,
    retained: Option<RetainedSession>,
    exact_steering: bool,
}

impl AntigravitySession {
    /// The native execution boundary binds the worktree and session authority
    /// to the same supervised process before handing it to the ACP session.
    pub fn open(
        launch: ScopedAntigravityLaunch,
        open: SessionOpen,
        events: mpsc::Sender<SessionEvent>,
    ) -> impl Future<Output = Result<Self, RuntimeFault>> {
        let (owner, worktree, authority, live_vendor) = launch.into_parts();
        // Transfer ownership synchronously: dropping an unpolled startup future
        // requests cleanup without running the native stop bound on its caller.
        let pipes = owner.pipes();
        let mut monitor = Monitor::start(owner);
        async move {
            let attempt = async {
                let cwd = worktree
                    .to_str()
                    .filter(|_| worktree.is_absolute())
                    .ok_or(RuntimeFault::StaleScope)?;
                let generation = authority
                    .current_generation()
                    .filter(|v| !v.is_empty())
                    .ok_or(RuntimeFault::StaleScope)?;
                let restoring = !matches!(open.target, SessionTarget::New);
                let needs_personal_cache =
                    restoring && matches!(open.authentication, Authentication::Cached);
                let mut creating_session = false;
                let mutating = async {
                    let (read, write) = pipes.ok_or(RuntimeFault::Disconnected)?;
                    let mut wire = Wire::new(read, write);
                    let personal = match &open.authentication {
                        Authentication::Cached => false,
                        Authentication::PersonalBrowser { receipt } => {
                            if !authority.consume_personal_sign_in(receipt, &generation) {
                                return Err(RuntimeFault::StaleScope);
                            }
                            true
                        }
                    };
                    let (version, caps) = monitor
                        .while_running(
                            wire.initialize_with_forms(personal, false),
                            RuntimeFault::Disconnected,
                        )
                        .await?;
                    if authority.current_generation().as_deref() != Some(&generation) {
                        return Err(RuntimeFault::StaleScope);
                    }
                    if needs_personal_cache && !authority.has_verified_personal_cache(&generation) {
                        return Err(RuntimeFault::PersonalAccountUnverified);
                    }
                    let binding = authority.resume_binding().filter(|b| !b.is_empty());
                    if let SessionTarget::Load(saved) | SessionTarget::Resume(saved) = &open.target
                        && !authority.owns_retained(saved)
                    {
                        return Err(RuntimeFault::StaleScope);
                    }
                    let (mut info, updates) = monitor
                        .while_running(
                            async {
                                // Once the write can begin, revocation can race an accepted
                                // new session even if its acknowledgement has not been read.
                                creating_session = matches!(open.target, SessionTarget::New);
                                wire.open_session(
                                    &open.target,
                                    cwd,
                                    version,
                                    caps,
                                    binding.as_deref(),
                                )
                                .await
                            },
                            RuntimeFault::SessionCreationUnresolved,
                        )
                        .await?;
                    if authority.current_generation().as_deref() != Some(&generation)
                        || binding != authority.resume_binding().filter(|b| !b.is_empty())
                    {
                        return Err(RuntimeFault::StaleScope);
                    }
                    if !info.hosted_mode_is_safe()
                        || (live_vendor && !info.reports_sandbox_availability())
                    {
                        return Err(RuntimeFault::UnsupportedConfinement);
                    }
                    info.personal_access = if personal {
                        PersonalAccess::ExplicitPersonalSignIn
                    } else if authority.has_verified_personal_cache(&generation) {
                        PersonalAccess::VerifiedPersonalCache
                    } else if info.personal_plan.is_some() {
                        PersonalAccess::ProviderReportedPaidPlan
                    } else {
                        PersonalAccess::UnreportedCache
                    };
                    if restoring && info.personal_access == PersonalAccess::UnreportedCache {
                        return Err(RuntimeFault::PersonalAccountUnverified);
                    }
                    Ok((wire, info, binding, updates))
                };
                let revoked = async {
                    loop {
                        if authority.current_generation().as_deref() != Some(&generation) {
                            return RuntimeFault::StaleScope;
                        }
                        if needs_personal_cache
                            && !authority.has_verified_personal_cache(&generation)
                        {
                            return RuntimeFault::PersonalAccountUnverified;
                        }
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                };
                let opened = tokio::select! {
                    biased;
                    fault = revoked => Err(fault),
                    parts = mutating => parts,
                };
                let (wire, info, binding, updates) = opened.map_err(|fault| {
                    if creating_session && fault == RuntimeFault::StaleScope {
                        RuntimeFault::SessionCreationUnresolvedStaleScope
                    } else {
                        fault
                    }
                })?;
                let retained = binding
                    .filter(|_| {
                        matches!(
                            info.personal_access,
                            PersonalAccess::VerifiedPersonalCache
                                | PersonalAccess::ExplicitPersonalSignIn
                        )
                    })
                    .map(|b| info.retained(cwd, b));
                Ok((wire, info, generation, retained, updates))
            }
            .await;
            let (wire, info, generation, retained, updates) = match attempt {
                Ok(parts) => parts,
                Err(cause) => {
                    return Err(monitor
                        .finish(Some(cause))
                        .await
                        .expect_err("startup failed"));
                }
            };
            let (info, state) = watch::channel(info);
            let (commands, requests) = mpsc::channel(32);
            let (shutdown, stopping) = watch::channel(false);
            let (finished, completion) = watch::channel(None);
            let driver = Driver::new(wire, info, events, authority, generation, Some(worktree));
            tokio::spawn(async move {
                finished.send_replace(Some(driver.run(monitor, requests, stopping, updates).await));
            });
            Ok(Self {
                commands,
                shutdown,
                state,
                completion,
                retained,
                // The qualified Google ACP build's overlapping prompt has no expected turn
                // identifier. It can become a new paid turn. Only our controlled protocol
                // fixture has established exact semantics for this command.
                exact_steering: !live_vendor,
            })
        }
    }

    pub fn info(&self) -> SessionInfo {
        self.state.borrow().clone()
    }
    pub fn attachment_capabilities(
        &self,
    ) -> devworks_core::services::sessions::hosted::HostedChatAttachmentCapabilities {
        use devworks_core::services::sessions::hosted::HostedChatAttachmentCapabilities;
        let state = self.state.borrow();
        let prompt = &state.capabilities["promptCapabilities"];
        HostedChatAttachmentCapabilities {
            image: prompt["image"] == true,
            embedded_context: prompt["embeddedContext"] == true,
        }
    }
    pub fn retained(&self) -> Option<&RetainedSession> {
        self.retained.as_ref()
    }
    pub fn info_changes(&self) -> watch::Receiver<SessionInfo> {
        self.state.clone()
    }
    pub fn session_id(&self) -> String {
        self.state.borrow().id.clone()
    }
    pub fn reported_version(&self) -> String {
        self.state.borrow().runtime_version.clone()
    }

    async fn command<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<Result<T, RuntimeFault>>) -> Command,
    ) -> Result<T, RuntimeFault> {
        let (reply, outcome) = oneshot::channel();
        if self.commands.send(make(reply)).await.is_ok()
            && let Ok(result) = outcome.await
        {
            return result;
        }
        Err(self
            .interrupted()
            .await
            .err()
            .unwrap_or(RuntimeFault::Disconnected))
    }

    pub async fn prompt(&self, blocks: Vec<Value>) -> Result<TurnResult, RuntimeFault> {
        self.command(|r| Command::Prompt(blocks, false, r)).await
    }
    pub fn supports_turn_bound_steering(&self) -> bool {
        self.exact_steering
    }

    pub async fn steer(&self, blocks: Vec<Value>) -> Result<TurnResult, RuntimeFault> {
        if !self.supports_turn_bound_steering() {
            return Err(RuntimeFault::UnsupportedCapability);
        }
        self.command(|r| Command::Prompt(blocks, true, r)).await
    }
    pub async fn set_option(&self, id: String, value: Value) -> Result<(), RuntimeFault> {
        self.command(|r| Command::Configure(id, value, r)).await
    }
    pub async fn set_mode(&self, id: String) -> Result<(), RuntimeFault> {
        self.command(|r| Command::Mode(id, r)).await
    }
    pub async fn cancel(&self) -> Result<(), RuntimeFault> {
        self.command(Command::Cancel).await
    }
    pub async fn decide(
        &self,
        ticket: String,
        receipt: Id,
        answer: HumanAnswer,
    ) -> Result<(), RuntimeFault> {
        self.command(|r| Command::Decide(ticket, Some((receipt, answer)), false, r))
            .await
    }
    pub async fn dismiss(&self, ticket: String) -> Result<(), RuntimeFault> {
        self.command(|r| Command::Decide(ticket, None, false, r))
            .await
    }
    /// Send the provider's explicit one-time denial rather than cancelling the turn.
    pub async fn reject(&self, ticket: String) -> Result<(), RuntimeFault> {
        self.command(|r| Command::Decide(ticket, None, true, r))
            .await
    }

    /// Whether the owned ACP process has not yet published its terminal result.
    pub fn is_active(&self) -> bool {
        self.completion.borrow().is_none() && self.completion.has_changed().is_ok()
    }

    pub async fn interrupted(&self) -> Result<(), RuntimeFault> {
        let mut completion = self.completion.clone();
        let terminal = completion
            .wait_for(Option::is_some)
            .await
            .map_err(|_| RuntimeFault::Disconnected)?;
        terminal.as_ref().expect("terminal result").clone()
    }
    pub async fn close(self) -> Result<(), RuntimeFault> {
        self.shutdown.send_replace(true);
        self.interrupted().await
    }
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Wire<R, W> {
    #[cfg(test)]
    async fn initialize(
        &mut self,
        personal_sign_in: bool,
    ) -> Result<(String, Value), RuntimeFault> {
        self.initialize_with_forms(personal_sign_in, true).await
    }

    async fn initialize_with_forms(
        &mut self,
        personal_sign_in: bool,
        forms: bool,
    ) -> Result<(String, Value), RuntimeFault> {
        let mut caps = json!({"session":{"configOptions":{"boolean":{}}}});
        if forms {
            caps["elicitation"] = json!({"form":{}});
        }
        let init = self
            .call(
                "initialize",
                json!({"protocolVersion":1, "clientCapabilities":caps,
            "clientInfo":{"name":"DevWorks","version":env!("CARGO_PKG_VERSION")}}),
                Duration::from_secs(20),
            )
            .await?;
        let agent = &init["agentInfo"];
        if init["protocolVersion"].as_u64() != Some(1)
            || agent["name"] != "Antigravity ACP Server"
            || !init["agentCapabilities"].is_object()
        {
            return Err(RuntimeFault::IncompatibleRuntime);
        }
        let version = agent["version"]
            .as_str()
            .filter(|v| v.len() <= 128 && identifier(v))
            .ok_or(RuntimeFault::IncompatibleRuntime)?
            .to_owned();
        if personal_sign_in {
            let personal = init["authMethods"].as_array().is_some_and(|methods| {
                let mut matches = methods.iter().filter(|m| m["id"] == "oauth-personal");
                matches
                    .next()
                    .is_some_and(|m| m.get("type").is_none() || m["type"] == "agent")
                    && matches.next().is_none()
            });
            if !personal {
                return Err(RuntimeFault::PersonalLoginUnavailable);
            }
            let result = self
                .call(
                    "authenticate",
                    json!({"methodId":"oauth-personal"}),
                    Duration::from_secs(300),
                )
                .await?;
            if !result.is_object() {
                return Err(RuntimeFault::InvalidFrame);
            }
        }
        Ok((version, init["agentCapabilities"].clone()))
    }

    async fn open_session(
        &mut self,
        target: &SessionTarget,
        cwd: &str,
        version: String,
        caps: Value,
        binding: Option<&str>,
    ) -> Result<(SessionInfo, Vec<Value>), RuntimeFault> {
        let (method, known) = match target {
            SessionTarget::New => ("session/new", None),
            SessionTarget::Load(s) if caps["loadSession"] == true => {
                ("session/load", Some(s.checked_id(&version, cwd, binding)?))
            }
            SessionTarget::Resume(s) if caps["sessionCapabilities"]["resume"].is_object() => (
                "session/resume",
                Some(s.checked_id(&version, cwd, binding)?),
            ),
            _ => return Err(RuntimeFault::UnsupportedCapability),
        };
        let mut params = json!({"cwd":cwd,"mcpServers":[]});
        if let Some(id) = known {
            params["sessionId"] = json!(id);
        }
        let mut updates = Vec::new();
        let mut bytes = 0usize;
        let exchange = async {
            let id = self.request(method, params).await?;
            loop {
                let frame = self.read().await?;
                if frame.get("method").is_none() {
                    return response(frame, &id);
                }
                if frame.get("result").is_some() || frame.get("error").is_some() {
                    return Err(RuntimeFault::InvalidFrame);
                }
                if let Some(call) = frame.get("id") {
                    self.reject(call, -32601).await?;
                    continue;
                }
                if frame["method"] != "session/update" {
                    continue;
                }
                let params = &frame["params"];
                let sid = params["sessionId"]
                    .as_str()
                    .filter(|s| identifier(s))
                    .ok_or(RuntimeFault::InvalidFrame)?;
                if known.is_some_and(|expected| expected != sid) {
                    return Err(RuntimeFault::StaleScope);
                }
                // Deliver replay only after the matching open/load is acknowledged.
                bytes = bytes.saturating_add(
                    serde_json::to_vec(params)
                        .map_err(|_| RuntimeFault::InvalidFrame)?
                        .len(),
                );
                if bytes > 16 * 1024 * 1024 || updates.len() >= 4096 {
                    return Err(RuntimeFault::EventDeliveryFailed);
                }
                updates.push((sid.to_owned(), params["update"].clone()));
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(30), exchange)
            .await
            .unwrap_or(Err(RuntimeFault::Deadline))
            .map_err(|fault| match fault {
                RuntimeFault::Deadline
                | RuntimeFault::Disconnected
                | RuntimeFault::InvalidFrame => RuntimeFault::SessionCreationUnresolved,
                fault => fault,
            })?;
        if !result.is_object() {
            return Err(RuntimeFault::SessionCreationUnresolved);
        }
        let id = known
            .or_else(|| result["sessionId"].as_str())
            .filter(|id| identifier(id))
            .ok_or(RuntimeFault::SessionCreationUnresolved)?;
        if result
            .get("sessionId")
            .is_some_and(|v| v.as_str() != Some(id))
            || updates.iter().any(|(sid, _)| sid != id)
        {
            return Err(RuntimeFault::StaleScope);
        }
        let mut info = SessionInfo::new(id.to_owned(), version, caps, &result)?;
        let mut replay = Vec::new();
        for (_, update) in updates {
            info.apply_update(&update)?;
            replay.push(update);
        }
        Ok((info, replay))
    }
}
#[cfg(test)]
mod tests;
