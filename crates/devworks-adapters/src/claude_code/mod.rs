//! The published Claude Code streaming-JSON interface, over a supervisor-owned child.
//! Blocking calls belong on the engine's blocking worker. Only the native host may decide
//! which exact executable, worktree, credential sources and egress a child can use.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod binary;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use binary::PinnedClaudeBinary;
mod protocol;
mod transport;
pub use protocol::{ClaudeEvent, ClaudePermission, ClaudeRateLimit, ClaudeResult, ClaudeUsage};
use protocol::{Conversation, account_plan};
use transport::Pipes;

use devworks_core::context::InvocationContext;
use devworks_core::ports::process::ProcessSpec;
use devworks_core::services::process::{
    LaunchPolicy, LaunchRefusal, LaunchRequest, OwnedProcess, ProcessScope, ProcessSupervisor,
    ScopedCheckout, StopOutcome,
};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CONTROL_TIMEOUT: Duration = Duration::from_secs(10);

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
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaudeError {
    Unavailable,
    InvalidOptions,
    LaunchRefused,
    Transport,
    Protocol,
    Timeout,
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

// A trusted launcher still cannot accidentally inherit a developer's provider overrides or
// install a proxy, NODE_OPTIONS, login token or dynamic loader using its child environment.
fn clean_environment(spec: &ProcessSpec) -> bool {
    spec.clear_env
        && spec.env.iter().any(|(k, v)| k == "CI" && v == "1")
        && spec.env.iter().all(|(name, value)| match name.as_str() {
            "HOME" | "USER" | "USERPROFILE" | "APPDATA" | "LOCALAPPDATA" | "SystemRoot"
            | "SYSTEMROOT" | "PATH" | "TMP" | "TEMP" | "TMPDIR" | "XDG_CONFIG_HOME"
            | "CLAUDE_CONFIG_DIR" | "LANG" | "LC_ALL" => true,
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
            || self.tools.iter().any(|t| {
                t.is_empty()
                    || t.len() > 128
                    || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        {
            return Err(ClaudeError::InvalidOptions);
        }
        let settings = json!({"permissions": {"ask": self.tools}, "disableAllHooks":true});
        Ok([
            "-p",
            "--safe-mode",
            "--restricted",
            "--no-chrome",
            "--disable-slash-commands",
            "--setting-sources",
            "",
            "--strict-mcp-config",
            "--mcp-config",
            r#"{"mcpServers":{}}"#,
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
        .collect())
    }
}

pub struct ClaudeCodeSession {
    host: Arc<dyn ClaudeCodeHost>,
    options: ClaudeSessionOptions,
    supervisor: Arc<ProcessSupervisor>,
    process: OwnedProcess,
    pipes: Option<Pipes>,
    plan: &'static str,
    conversation: Conversation,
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
                        scoped_host.verify_stop(&scoped_options, process)
                    }),
                },
            )
            .map_err(|error| match error {
                LaunchRefusal::LateStopUnverified(process) => ClaudeError::StartUncertain(process),
                _ => ClaudeError::LaunchRefused,
            })?;
        let mut session = Self {
            host,
            options,
            supervisor,
            process,
            pipes: None,
            plan: "",
            conversation: Conversation::default(),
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
        pipes.write(&json!({"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}))?;
        let deadline = Instant::now() + CONTROL_TIMEOUT;
        loop {
            if Instant::now() >= deadline {
                return Err(ClaudeError::Timeout);
            }
            let frame = pipes.read(deadline)?.ok_or(ClaudeError::Timeout)?;
            if frame["type"] == "system" {
                continue;
            }
            self.plan = account_plan(&frame)?;
            return Ok(());
        }
    }

    pub fn process(&self) -> &OwnedProcess {
        &self.process
    }

    pub fn send_turn(&mut self, text: &str) -> Result<(), ClaudeError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| ClaudeError::Unavailable)?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let hex = format!("{:032x}", u128::from_be_bytes(bytes));
        let id = format!(
            "{}-{}-{}-{}-{}",
            &hex[..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..]
        );
        self.send_turn_with_id(&id, text, || Ok(()))
    }

    /// A durable owner may record its own user-message UUID before dispatch. A terminal message
    /// without attribution to that UUID cannot publish an assignment outcome.
    /// Recheck the owner after the native admission check, immediately before writing.
    pub fn send_turn_with_id(
        &mut self,
        id: &str,
        text: &str,
        authorize: impl FnOnce() -> Result<(), ClaudeError>,
    ) -> Result<(), ClaudeError> {
        let pipes = self.pipes.as_ref().ok_or(ClaudeError::Interrupted)?;
        if self.conversation.active_message.is_some() || self.conversation.interrupt_pending() {
            return Err(ClaudeError::Busy);
        }
        if !valid_uuid(id)
            || text.is_empty()
            || text.len() > devworks_core::framing::MAX_FRAME_BYTES
        {
            return Err(ClaudeError::InvalidOptions);
        }
        if let Err(error) = self
            .host
            .admit_turn(&self.options, &self.process, self.plan)
        {
            return Err(self.fail(error));
        }
        let frame = json!({"type":"user","uuid":id,"session_id":self.options.session_id,"parent_tool_use_id":null,
            "message":{"role":"user","content":text}});
        authorize()?;
        if let Err(error) = pipes.write(&frame) {
            return Err(self.fail(error));
        }
        self.conversation.active_message = Some(id.to_owned());
        Ok(())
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
            match self.conversation.frame(frame, &self.options) {
                Ok(Some(event)) => return Ok(Some(event)),
                Ok(None) if Instant::now() >= deadline => return Ok(None),
                Ok(None) => {}
                Err(e) => return Err(self.fail(e)),
            }
        }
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
