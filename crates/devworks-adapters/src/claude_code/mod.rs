//! The published Claude Code streaming-JSON interface, over a supervisor-owned child.
//! Blocking calls belong on the engine's blocking worker. Only the native host may decide
//! which exact executable, worktree, credential sources and egress a child can use.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod binary;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod macos;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use binary::PinnedClaudeBinary;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use macos::{ClaudeAccountStatus, MacClaudeProcessHost};
mod protocol;
mod sdk_tools;
mod transport;
pub use protocol::{ClaudeEvent, ClaudePermission, ClaudeRateLimit, ClaudeResult, ClaudeUsage};
use protocol::{Conversation, account_plan, included_usage};
pub use sdk_tools::ClaudeSdkTool;
use transport::Pipes;

use devworks_core::context::InvocationContext;
use devworks_core::ports::process::ProcessSpec;
use devworks_core::services::process::{
    LaunchPolicy, LaunchRefusal, LaunchRequest, OwnedProcess, ProcessScope, ProcessSupervisor,
    ScopedCheckout, StopOutcome,
};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

const SEALED_EFFECTS: u8 = 1;
const ACTIVE_EFFECT: u8 = 2;

#[derive(Default)]
struct EffectGate(AtomicU8);

impl EffectGate {
    fn begin(self: &Arc<Self>) -> Result<SdkEffect, ClaudeError> {
        self.0
            .compare_exchange(0, ACTIVE_EFFECT, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| ClaudeError::Interrupted)?;
        Ok(SdkEffect { gate: self.clone() })
    }

    fn seal(&self) -> bool {
        self.0.fetch_or(SEALED_EFFECTS, Ordering::AcqRel) & ACTIVE_EFFECT == 0
    }
}

/// Keeps a brokered SDK tool effect in the process supervisor's containment scope.
pub struct SdkEffect {
    gate: Arc<EffectGate>,
}

impl SdkEffect {
    pub fn still_admitted(&self) -> bool {
        self.gate.0.load(Ordering::Acquire) & SEALED_EFFECTS == 0
    }
}

impl Drop for SdkEffect {
    fn drop(&mut self) {
        self.gate.0.fetch_and(!ACTIVE_EFFECT, Ordering::AcqRel);
    }
}

#[derive(Clone, Debug)]
pub struct ClaudeSessionOptions {
    pub worktree: PathBuf,
    pub checkout: Option<ScopedCheckout>,
    pub model: String,
    /// UUID bound to this DevWorks conversation or assignment attempt by its owner.
    pub session_id: String,
    pub resume: bool,
    /// Built-in tool names the trusted host can confine and DevWorks can approve.
    pub tools: Vec<String>,
    /// Tools executed by the DevWorks owner, never by a process launched by Claude Code.
    pub sdk_tools: Vec<ClaudeSdkTool>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaudeError {
    Unavailable,
    InvalidOptions,
    LaunchRefused,
    CheckoutNeedsReconciliation,
    Transport,
    Protocol,
    Timeout,
    SignInRequired,
    UsageCreditsEnabled,
    UnverifiedFunding,
    Busy,
    StalePermission,
    Interrupted,
    UncertainStop,
    /// Startup failed after spawning; retain this process identity for reconciliation.
    StartUncertain(devworks_core::protocol::Id),
}
impl std::fmt::Display for ClaudeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Claude Code session: {self:?}")
    }
}
impl std::error::Error for ClaudeError {}

/// The product's native enforcement boundary. The caller supplies its installed trusted host,
/// never an authority or an executable selected by a chat message, a tool or the CLI itself.
pub trait ClaudeCodeHost: Send + Sync {
    /// Supply a launch for the pinned, unmodified binary with these exact runtime arguments.
    /// Bind it to the approved working root and confine file, network and descendant effects
    /// before even initialization. Refuse if the platform only offers ambient Full execution.
    fn prepare(
        &self,
        options: &ClaudeSessionOptions,
        runtime_args: &[String],
    ) -> Result<ProcessSpec, ClaudeError>;

    /// The pinned native launch needs fresh subscription evidence from its own SDK channel.
    /// Protocol fixtures do not have access to a usage endpoint.
    fn requires_live_usage(&self) -> bool {
        false
    }

    /// Verify the continuing funding and effect boundary for this *same* process, including
    /// expiry or revocation throughout the turn. A native plan label alone cannot authorize it.
    fn admit_turn(
        &self,
        options: &ClaudeSessionOptions,
        process: &OwnedProcess,
        reported_plan: &str,
    ) -> Result<(), ClaudeError>;

    /// Confirm settlement under the actual confinement without blocking or calling the supervisor.
    /// Success means that every descendant has stopped and no further effects can be admitted.
    fn verify_stop(&self, options: &ClaudeSessionOptions, process: &OwnedProcess) -> bool;
}

// A trusted launcher cannot accidentally inherit provider overrides, tokens, dynamic loaders
// or an external proxy. A native sandbox can use its own literal loopback proxy.
fn clean_environment(spec: &ProcessSpec) -> bool {
    spec.clear_env
        && spec.env.iter().any(|(k, v)| k == "CI" && v == "1")
        && spec.env.iter().all(|(name, value)| match name.as_str() {
            "HOME" | "USER" | "USERPROFILE" | "APPDATA" | "LOCALAPPDATA" | "SystemRoot"
            | "SYSTEMROOT" | "PATH" | "TMP" | "TEMP" | "TMPDIR" | "XDG_CONFIG_HOME"
            | "CLAUDE_CONFIG_DIR" | "LANG" | "LC_ALL" => true,
            "CLAUDE_CODE_TMPDIR" => std::path::Path::new(value).is_absolute(),
            "HTTPS_PROXY" | "HTTP_PROXY" => value
                .strip_prefix("http://127.0.0.1:")
                .and_then(|port| {
                    port.parse::<u16>()
                        .ok()
                        .filter(|value| *value != 0)
                        .map(|value| (port, value))
                })
                .is_some_and(|(port, parsed)| port == parsed.to_string()),
            "CI"
            | "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"
            | "CLAUDE_CODE_DISABLE_OFFICIAL_MARKETPLACE_AUTOINSTALL"
            | "CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK"
            | "CLAUDE_CODE_DISABLE_BACKGROUND_TASKS"
            | "CLAUDE_CODE_DISABLE_AUTO_MEMORY"
            | "CLAUDE_CODE_DISABLE_CLAUDE_MDS" => value == "1",
            _ => false,
        })
}

fn valid_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

pub fn new_session_id() -> Result<String, ClaudeError> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| ClaudeError::Unavailable)?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

impl ClaudeSessionOptions {
    fn args(&self) -> Result<Vec<String>, ClaudeError> {
        if !self.worktree.is_absolute()
            || !valid_uuid(&self.session_id)
            || self.model.is_empty()
            || self.model.len() > 256
            || self.model.starts_with('-')
            || !self
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._:".contains(&b))
            || self.tools.len() > 64
            || (!self.sdk_tools.is_empty() && !self.tools.is_empty())
            || self
                .sdk_tools
                .iter()
                .enumerate()
                .any(|(index, tool)| self.sdk_tools[..index].contains(tool))
            || self.tools.iter().any(|t| {
                t.is_empty()
                    || t.len() > 128
                    || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err(ClaudeError::InvalidOptions);
        }
        let (settings, mcp_config, allowed) = if self.sdk_tools.is_empty() {
            (
                json!({"permissions":{"ask":self.tools},"disableAllHooks":true,"disableClaudeAiConnectors":true}),
                json!({"mcpServers":{}}),
                String::new(),
            )
        } else {
            (
                json!({"permissions":{"deny":["ToolSearch"]},"disableAllHooks":true,"disableClaudeAiConnectors":true}),
                json!({"mcpServers":{(sdk_tools::SERVER):{"type":"sdk","name":sdk_tools::SERVER}}}),
                self.sdk_tools
                    .iter()
                    .map(|tool| tool.wire_name())
                    .collect::<Vec<_>>()
                    .join(","),
            )
        };
        let mut args = [
            "-p",
            "--safe-mode",
            "--restricted",
            "--no-chrome",
            "--disable-slash-commands",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            &mcp_config.to_string(),
            "--tools",
            &self.tools.join(","),
            "--settings",
            &settings.to_string(),
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--permission-mode",
            "default",
            "--permission-prompts",
            "host",
            "--permission-prompt-tool",
            "stdio",
            "--model",
            &self.model,
            if self.resume {
                "--resume"
            } else {
                "--session-id"
            },
            &self.session_id,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<Vec<_>>();
        if !allowed.is_empty() {
            args.extend(["--allowedTools".into(), allowed]);
        }
        Ok(args)
    }
}

pub struct ClaudeCodeSession {
    host: Arc<dyn ClaudeCodeHost>,
    options: ClaudeSessionOptions,
    supervisor: Arc<ProcessSupervisor>,
    process: OwnedProcess,
    pipes: Option<Pipes>,
    plan: &'static str,
    account_witness: Option<String>,
    models: Vec<String>,
    conversation: Conversation,
    sdk: sdk_tools::SdkTools,
    effects: Arc<EffectGate>,
    effective_sdk_tools_verified: bool,
    next_usage_check: u64,
    stopped: Option<StopOutcome>,
}

impl ClaudeCodeSession {
    pub fn start(
        supervisor: Arc<ProcessSupervisor>,
        context: &InvocationContext,
        policy: &LaunchPolicy<'_>,
        host: Arc<dyn ClaudeCodeHost>,
        options: ClaudeSessionOptions,
    ) -> Result<Self, ClaudeError> {
        let args = options.args()?;
        let mut spec = host.prepare(&options, &args)?;
        // Host wrappers may prepend their own arguments. The child must receive exactly the
        // protocol flags we selected, start in this worktree and inherit no ambient environment.
        if !spec.args.ends_with(&args)
            || spec.cwd.as_ref() != Some(&options.worktree)
            || !clean_environment(&spec)
        {
            return Err(ClaudeError::Unavailable);
        }
        spec.pipe_stdin = true;
        spec.stdin = None;
        spec.capture_output = true;
        spec.merge_output = false;
        let scoped_host = host.clone();
        let scoped_options = options.clone();
        let effects = Arc::new(EffectGate::default());
        let scoped_effects = effects.clone();
        let process = supervisor
            .launch_scoped(
                context,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: false,
                },
                policy,
                ProcessScope {
                    checkout: options.checkout.clone(),
                    verify_empty: Arc::new(move |process| {
                        let effects_quiet = scoped_effects.seal();
                        scoped_host.verify_stop(&scoped_options, process) && effects_quiet
                    }),
                },
            )
            .map_err(|error| match error {
                LaunchRefusal::LateStopUnverified(process) => ClaudeError::StartUncertain(process),
                LaunchRefusal::CheckoutNeedsReconciliation => {
                    ClaudeError::CheckoutNeedsReconciliation
                }
                _ => ClaudeError::LaunchRefused,
            })?;
        let sdk = sdk_tools::SdkTools::new(options.sdk_tools.clone());
        let mut session = Self {
            host,
            options,
            supervisor,
            process,
            pipes: None,
            plan: "",
            account_witness: None,
            models: Vec::new(),
            conversation: Conversation::default(),
            sdk,
            effects,
            effective_sdk_tools_verified: false,
            next_usage_check: 0,
            stopped: None,
        };
        if let Err(error) = session.initialize() {
            return Err(match session.stop() {
                StopOutcome::Uncertain(_) => {
                    ClaudeError::StartUncertain(session.process.id.clone())
                }
                StopOutcome::Reaped { .. } => error,
            });
        }
        Ok(session)
    }

    fn initialize(&mut self) -> Result<(), ClaudeError> {
        self.pipes = Some(Pipes::attach(&self.supervisor, &self.process)?);
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Transport)?;
        let mut request = json!({"subtype":"initialize"});
        if self.sdk.is_configured() {
            request["sdkMcpServers"] = json!([sdk_tools::SERVER]);
        }
        pipes.write(&json!({"type":"control_request","request_id":"init","request":request}))?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err(ClaudeError::Timeout);
            }
            let frame = pipes.read(deadline)?.ok_or(ClaudeError::Timeout)?;
            if self.sdk_request(&frame) {
                let sdk_tools::Message::Reply(reply) = self.sdk.message(&frame, false)? else {
                    return Err(ClaudeError::Protocol);
                };
                pipes.write(&reply)?;
                continue;
            }
            if frame["type"] == "system" {
                continue;
            }
            self.plan = account_plan(&frame)?;
            if self.host.requires_live_usage() {
                let response = &frame["response"]["response"];
                let account = &response["account"];
                let email = protocol::required_text(account, "email")?;
                let organization = protocol::required_text(account, "organization")?;
                self.account_witness = Some(devworks_core::fingerprint::sha256_hex(
                    json!([email, organization]).to_string().as_bytes(),
                ));
                self.models = response["models"]
                    .as_array()
                    .ok_or(ClaudeError::Unavailable)?
                    .iter()
                    .filter_map(|model| model["value"].as_str())
                    .map(str::to_owned)
                    .collect();
                if !self.models.contains(&self.options.model) {
                    return Err(ClaudeError::Unavailable);
                }
            }
            break;
        }
        if !self.sdk.is_configured() {
            return Ok(());
        }
        let mut next = 0;
        while Instant::now() < deadline {
            let id = format!("sdk-status-{next}");
            next += 1;
            pipes.write(&json!({"type":"control_request","request_id":id,"request":{"subtype":"mcp_status"}}))?;
            loop {
                let frame = pipes.read(deadline)?.ok_or(ClaudeError::Timeout)?;
                if self.sdk_request(&frame) {
                    let sdk_tools::Message::Reply(reply) = self.sdk.message(&frame, false)? else {
                        return Err(ClaudeError::Protocol);
                    };
                    pipes.write(&reply)?;
                } else if frame["type"] != "system" {
                    let response = &frame["response"];
                    if frame["type"] != "control_response"
                        || response["request_id"] != id
                        || response["subtype"] != "success"
                    {
                        return Err(ClaudeError::Protocol);
                    }
                    if self.sdk.verify_inventory(&response["response"])? {
                        return Ok(());
                    }
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(ClaudeError::Timeout)
    }

    fn sdk_request(&self, frame: &Value) -> bool {
        self.sdk.is_configured()
            && frame["type"] == "control_request"
            && frame["request"]["subtype"] == "mcp_message"
    }

    pub fn process(&self) -> &OwnedProcess {
        &self.process
    }

    /// Opaque account identity salted by the app's private profile binding before persistence.
    pub fn account_binding(&self, salt: &[u8]) -> Option<String> {
        let witness = self.account_witness.as_ref()?;
        Some(devworks_core::fingerprint::sha256_hex(
            &[salt, witness.as_bytes()].concat(),
        ))
    }

    /// Model discovery uses only initialize and usage control frames.
    pub fn subscription_models(&mut self) -> Result<&[String], ClaudeError> {
        if !self.host.requires_live_usage() || self.conversation.active_message.is_some() {
            return Err(ClaudeError::UnverifiedFunding);
        }
        self.check_included_usage(|| Ok(()))?;
        self.host
            .admit_turn(&self.options, &self.process, self.plan)?;
        Ok(&self.models)
    }

    pub fn send_turn(&mut self, text: &str) -> Result<(), ClaudeError> {
        let id = new_session_id()?;
        self.send_turn_with_id(&id, text, || Ok(()), || Ok(()))
    }

    /// A durable owner may record its own user-message UUID before dispatch. A terminal message
    /// without attribution to that UUID cannot publish an assignment outcome.
    /// Recheck the owner after the native admission check, immediately before writing.
    pub fn send_turn_with_id(
        &mut self,
        id: &str,
        text: &str,
        ensure_running: impl Fn() -> Result<(), ClaudeError>,
        authorize: impl FnOnce() -> Result<(), ClaudeError>,
    ) -> Result<(), ClaudeError> {
        ensure_running()?;
        if self.pipes.is_none() {
            return Err(ClaudeError::Interrupted);
        }
        if self.conversation.active_message.is_some() || self.conversation.interrupt_pending() {
            return Err(ClaudeError::Busy);
        }
        if !valid_uuid(id)
            || text.is_empty()
            || text.len() > devworks_core::framing::MAX_FRAME_BYTES
        {
            return Err(ClaudeError::InvalidOptions);
        }
        if self.host.requires_live_usage()
            && let Err(error) = self.check_included_usage(&ensure_running)
        {
            return Err(self.fail(error));
        }
        if let Err(error) = self
            .host
            .admit_turn(&self.options, &self.process, self.plan)
        {
            return Err(self.fail(error));
        }
        let frame = json!({"type":"user","uuid":id,"session_id":self.options.session_id,"parent_tool_use_id":null,"client_composed":true,
            "message":{"role":"user","content":text}});
        authorize()?;
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        if let Err(error) = pipes.write(&frame) {
            return Err(self.fail(error));
        }
        self.conversation.active_message = Some(id.to_owned());
        Ok(())
    }

    fn check_included_usage(
        &mut self,
        ensure_running: impl Fn() -> Result<(), ClaudeError>,
    ) -> Result<(), ClaudeError> {
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        let id = format!("usage-{}", self.next_usage_check);
        self.next_usage_check = self
            .next_usage_check
            .checked_add(1)
            .ok_or(ClaudeError::UnverifiedFunding)?;
        pipes
            .write(&json!({"type":"control_request","request_id":id,
                "request":{"subtype":"get_usage","skip_behaviors":true}}))
            .map_err(|_| ClaudeError::UnverifiedFunding)?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            ensure_running()?;
            let now = Instant::now();
            if now >= deadline {
                return Err(ClaudeError::UnverifiedFunding);
            }
            let Some(frame) = pipes
                .read(deadline.min(now + Duration::from_millis(100)))
                .map_err(|_| ClaudeError::UnverifiedFunding)?
            else {
                continue;
            };
            if frame["type"] == "system" {
                continue;
            }
            if self.sdk_request(&frame) {
                let sdk_tools::Message::Reply(reply) = self.sdk.message(&frame, false)? else {
                    return Err(ClaudeError::UnverifiedFunding);
                };
                pipes
                    .write(&reply)
                    .map_err(|_| ClaudeError::UnverifiedFunding)?;
                continue;
            }
            return included_usage(&frame, &id, self.plan);
        }
    }

    /// None means the poll deadline elapsed. EOF, bad frames and ambiguous dispatch are errors;
    /// a caller must reconcile the durable attempt before resubmitting its effects.
    pub fn next_event(&mut self, timeout: Duration) -> Result<Option<ClaudeEvent>, ClaudeError> {
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(ClaudeError::InvalidOptions)?;
        loop {
            let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
            let frame = match pipes.read(deadline) {
                Ok(Some(frame)) => frame,
                Ok(None) => return Ok(None),
                Err(e) => return Err(self.fail(e)),
            };
            if self.sdk.is_configured() {
                if !frame["session_id"].is_null() && frame["session_id"] != self.options.session_id
                {
                    return Err(self.fail(ClaudeError::Protocol));
                }
                if frame["type"] == "system" && frame["subtype"] == "init" {
                    if frame["session_id"] != self.options.session_id
                        || !self.sdk.accepts_effective_tools(&frame)
                    {
                        return Err(self.fail(ClaudeError::Protocol));
                    }
                    self.effective_sdk_tools_verified = true;
                    continue;
                }
                if frame["type"] == "result" && !self.effective_sdk_tools_verified {
                    return Err(self.fail(ClaudeError::Protocol));
                }
                if self.sdk_request(&frame) {
                    let active = self.effective_sdk_tools_verified
                        && self.conversation.active_message.is_some();
                    match self.sdk.message(&frame, active) {
                        Ok(sdk_tools::Message::Call(call)) => {
                            return Ok(Some(ClaudeEvent::SdkTool(call)));
                        }
                        Ok(sdk_tools::Message::Reply(reply)) => {
                            if let Err(error) = pipes.write(&reply) {
                                return Err(self.fail(error));
                            }
                            continue;
                        }
                        Err(error) => return Err(self.fail(error)),
                    }
                }
                if frame["type"] == "control_cancel_request"
                    && let Some(id) = frame["request_id"]
                        .as_str()
                        .and_then(|envelope| self.sdk.cancel(envelope))
                {
                    return Ok(Some(ClaudeEvent::PermissionCancelled(id)));
                }
            }
            match self.conversation.frame(frame, &self.options) {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) if Instant::now() >= deadline => return Ok(None),
                Ok(None) => {}
                Err(e) => return Err(self.fail(e)),
            }
        }
    }

    /// Check funding against the exact process before the desktop owner executes an SDK effect.
    pub fn begin_sdk_effect(&self, id: u64) -> Result<SdkEffect, ClaudeError> {
        if !self.sdk.has_call(id) {
            return Err(ClaudeError::StalePermission);
        }
        self.host
            .admit_turn(&self.options, &self.process, self.plan)?;
        self.effects.begin()
    }

    pub fn reply_sdk_tool(
        &mut self,
        id: u64,
        text: String,
        is_error: bool,
    ) -> Result<(), ClaudeError> {
        let frame = self.sdk.finish(id, text, is_error)?;
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        if let Err(error) = pipes.write(&frame) {
            return Err(self.fail(error));
        }
        Ok(())
    }

    /// The id belongs to one request on this child. Approving reuses the precise input the CLI
    /// supplied; callers cannot substitute arguments or install a standing allow rule here.
    pub fn reply_permission(
        &mut self,
        id: u64,
        approved: bool,
        consume_approval: impl FnOnce() -> Result<bool, ClaudeError>,
    ) -> Result<bool, ClaudeError> {
        if approved
            && let Err(error) = self
                .host
                .admit_turn(&self.options, &self.process, self.plan)
        {
            return Err(self.fail(error));
        }
        let allow = approved && consume_approval()?;
        let frame = self.conversation.permission_reply(id, allow)?;
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        if let Err(error) = pipes.write(&frame) {
            return Err(self.fail(error));
        }
        Ok(allow)
    }

    pub fn interrupt(&mut self) -> Result<(), ClaudeError> {
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        let frame = self.conversation.interrupt()?;
        if let Err(error) = pipes.write(&frame) {
            return Err(self.fail(error));
        }
        Ok(())
    }

    fn fail(&mut self, error: ClaudeError) -> ClaudeError {
        if matches!(self.stop(), StopOutcome::Uncertain(_)) {
            ClaudeError::UncertainStop
        } else {
            error
        }
    }

    pub fn stop(&mut self) -> StopOutcome {
        if let Some(outcome) = &self.stopped {
            return outcome.clone();
        }
        self.pipes.take();
        self.conversation.clear();
        let outcome = match self.supervisor.cancel(
            &self.process,
            Duration::from_millis(300),
            Duration::from_secs(2),
        ) {
            Ok(outcome) => outcome,
            Err(_) => {
                StopOutcome::Uncertain("Claude Code process stop could not be recorded".into())
            }
        };
        self.stopped = Some(outcome.clone());
        outcome
    }
}
impl Drop for ClaudeCodeSession {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests;
