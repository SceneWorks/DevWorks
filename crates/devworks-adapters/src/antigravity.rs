//! Bootstrap Google's unmodified ACP v1 agent using the native process owner.
//! This adapter has no inference or Google credential client. Its production
//! launcher refuses platforms that lack a qualified direct-effects boundary.
//! No target currently qualifies. This adapter is unwired from the desktop and agent tools.
mod monitor;
use self::monitor::Monitor;
use crate::process::stdio::OwnedStdio;
use devworks_core::context::InvocationContext;
use devworks_core::framing::{MAX_FRAME_BYTES, parse};
use devworks_core::ports::process::ProcessSpec;
use devworks_core::services::process::tools::{BindingRefusal, ToolBindings};
use devworks_core::services::process::{
    LaunchPolicy, LaunchRequest, ProcessSupervisor, StopOutcome,
};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuntimeFault {
    MissingExecutable,
    ChangedExecutable,
    UnsupportedConfinement,
    LaunchRefused,
    IncompatibleRuntime,
    PersonalLoginUnavailable,
    SignedOut,
    ProviderError(i64),
    InvalidFrame,
    Disconnected,
    Deadline,
    SessionCreationUnresolved,
    StopUnverified { cause: Option<Box<RuntimeFault>> },
    RequestIdUnavailable,
}

impl RuntimeFault {
    /// Provider-controlled messages and error data can contain credentials or
    /// account details. Only the numeric provider code can leave this adapter.
    pub fn guidance(&self) -> &'static str {
        match self {
            Self::MissingExecutable => {
                "Install Google's Antigravity CLI and register its agy executable in DevWorks."
            }
            Self::ChangedExecutable => {
                "Verify the installed Google Antigravity binary and its executable registration."
            }
            Self::UnsupportedConfinement => {
                "DevWorks cannot enforce the Antigravity filesystem, network and process policy on this host."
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
            Self::SignedOut => "Sign in with a personal Google account through Antigravity.",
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
            Self::SessionCreationUnresolved => {
                "DevWorks could not determine whether Antigravity created the session. Check existing sessions before retrying."
            }
            Self::RequestIdUnavailable => "The host could not create a secure ACP request ID.",
            Self::StopUnverified { cause: Some(cause) }
                if matches!(cause.as_ref(), Self::SessionCreationUnresolved) =>
            {
                "DevWorks could verify neither session creation nor process cleanup. Inspect the Antigravity sessions and DevWorks process record before retrying."
            }
            Self::StopUnverified { .. } => {
                "DevWorks could not confirm that the Antigravity process and its descendants stopped. Inspect the process record."
            }
        }
    }
}

/// Resolve the configured executable at dispatch. This is the inner vendor
/// command. Only a platform boundary can supply its identity, working directory,
/// runtime-owned account storage, provider egress and descendant policy.
fn registered_command(bindings: &ToolBindings) -> Result<ProcessSpec, RuntimeFault> {
    let (program, arg0) = bindings
        .resolve_launch("agy")
        .map_err(|error| match error {
            BindingRefusal::UnknownExecutable => RuntimeFault::MissingExecutable,
            _ => RuntimeFault::ChangedExecutable,
        })?;
    let mut command = ProcessSpec::new(&[program, "acp".to_owned()]).expect("fixed agy acp argv");
    command.arg0 = Some(arg0);
    command.clear_env = true;
    command.capture_output = true;
    command.pipe_stdin = true;
    Ok(command)
}

fn confine_for_project(
    _command: ProcessSpec,
    _context: &InvocationContext,
) -> Result<ProcessSpec, RuntimeFault> {
    // The Linux build-trial namespace cannot perform provider authentication.
    // Native process groups and jobs cannot confine filesystem and network access.
    // A supported implementation must return the actual wrapped launch, never
    // this ambient command or a caller's indication that it is confined.
    Err(RuntimeFault::UnsupportedConfinement)
}

/// A connection initialized as DevWorks with Google's personal login method.
/// This exchange establishes neither a paid entitlement nor an overage setting.
pub struct AntigravitySession {
    monitor: Monitor,
    wire: Wire<DuplexStream, DuplexStream>,
    version: String,
    session_id: String,
}

impl AntigravitySession {
    /// Request Google's documented personal browser sign-in explicitly, even
    /// if the runtime has cached another method. Never select a fallback.
    pub async fn connect_personal(
        supervisor: Arc<ProcessSupervisor>,
        bindings: &ToolBindings,
        context: &InvocationContext,
        policy: &LaunchPolicy<'_>,
    ) -> Result<Self, RuntimeFault> {
        let spec = confine_for_project(registered_command(bindings)?, context)?;
        let worktree = spec
            .cwd
            .as_deref()
            .filter(|dir| dir.is_absolute())
            .and_then(|dir| dir.to_str())
            .ok_or(RuntimeFault::UnsupportedConfinement)?
            .to_owned();
        let process = supervisor
            .launch(
                context,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: false,
                },
                policy,
            )
            .map_err(|_| RuntimeFault::LaunchRefused)?;
        Self::from_owned(OwnedStdio::new(supervisor, process), &worktree).await
    }

    fn from_owned(
        owner: OwnedStdio,
        worktree: &str,
    ) -> impl Future<Output = Result<Self, RuntimeFault>> + '_ {
        // Transfer ownership before returning a future. Even an unpolled or
        // aborted handshake closes only a channel on its caller's thread.
        let pipes = owner.pipes();
        let mut monitor = Monitor::start(owner);
        async move {
            let attempt = async {
                let (read, write) = pipes.ok_or(RuntimeFault::Disconnected)?;
                let mut wire = Wire::new(read, write);
                let version = monitor
                    .while_running(wire.negotiate_personal(), RuntimeFault::Disconnected)
                    .await?;
                let session_id = monitor
                    .while_running(
                        wire.new_session(worktree),
                        RuntimeFault::SessionCreationUnresolved,
                    )
                    .await?;
                Ok((wire, version, session_id))
            }
            .await;
            match attempt {
                Ok((wire, version, session_id)) => Ok(Self {
                    monitor,
                    wire,
                    version,
                    session_id,
                }),
                Err(error) => {
                    let fault = monitor
                        .finish(Some(error))
                        .await
                        .expect_err("startup failed");
                    Err(fault)
                }
            }
        }
    }

    /// Resolves on loss of the runtime root, including while a descendant has
    /// kept stdout open. The monitor independently settles the owned tree.
    pub async fn interrupted(&mut self) {
        self.monitor.exited().await;
    }

    /// As reported by the negotiated server. Executable provenance belongs to
    /// the launch boundary and must be established before running the program.
    pub fn reported_version(&self) -> &str {
        &self.version
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub async fn close(self) -> Result<(), RuntimeFault> {
        let Self { monitor, wire, .. } = self;
        let settlement = monitor.finish(None);
        drop(wire);
        settlement.await
    }
}

struct Wire<R, W> {
    read: BufReader<R>,
    write: W,
}
impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> Wire<R, W> {
    fn new(read: R, write: W) -> Self {
        Self {
            read: BufReader::new(read),
            write,
        }
    }

    async fn negotiate_personal(&mut self) -> Result<String, RuntimeFault> {
        let init = self
            .call(
                "initialize",
                json!({
                    "protocolVersion": 1, "clientCapabilities": {},
                    "clientInfo": {"name":"DevWorks", "version":env!("CARGO_PKG_VERSION")}
                }),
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
            .filter(|v| !v.is_empty() && v.len() <= 128 && !v.chars().any(char::is_control))
            .ok_or(RuntimeFault::IncompatibleRuntime)?
            .to_owned();
        let personal = init["authMethods"].as_array().is_some_and(|methods| {
            let mut matching = methods
                .iter()
                .filter(|method| method["id"] == "oauth-personal");
            matching
                .next()
                .is_some_and(|method| method.get("type").is_none() || method["type"] == "agent")
                && matching.next().is_none()
        });
        if !personal {
            return Err(RuntimeFault::PersonalLoginUnavailable);
        }
        let outcome = self
            .call(
                "authenticate",
                json!({"methodId":"oauth-personal"}),
                Duration::from_secs(300),
            )
            .await?;
        if !outcome.is_object() {
            return Err(RuntimeFault::InvalidFrame);
        }
        Ok(version)
    }

    async fn new_session(&mut self, worktree: &str) -> Result<String, RuntimeFault> {
        let response = self
            .call(
                "session/new",
                json!({
                    "cwd": worktree, "mcpServers": [],
                }),
                Duration::from_secs(20),
            )
            .await
            .map_err(|fault| match fault {
                RuntimeFault::Deadline
                | RuntimeFault::Disconnected
                | RuntimeFault::InvalidFrame => RuntimeFault::SessionCreationUnresolved,
                other => other,
            })?;
        response["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && s.len() <= 1024 && !s.chars().any(char::is_control))
            .map(str::to_owned)
            .ok_or(RuntimeFault::SessionCreationUnresolved)
    }

    // Before a session exists there are no authorized host methods or
    // approvals. Fail closed on unsolicited requests, notifications and late
    // responses. Never echo raw fields from an agent-controlled frame.
    async fn call(
        &mut self,
        method: &str,
        params: Value,
        budget: Duration,
    ) -> Result<Value, RuntimeFault> {
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce).map_err(|_| RuntimeFault::RequestIdUnavailable)?;
        let id = format!("{:032x}", u128::from_le_bytes(nonce));
        tokio::time::timeout(budget, async {
            let mut request = serde_json::to_vec(&json!({
                "jsonrpc":"2.0", "id":id, "method":method, "params":params,
            }))
            .map_err(|_| RuntimeFault::InvalidFrame)?;
            request.push(b'\n');
            self.write
                .write_all(&request)
                .await
                .map_err(|_| RuntimeFault::Disconnected)?;
            self.write
                .flush()
                .await
                .map_err(|_| RuntimeFault::Disconnected)?;
            let mut bytes = Vec::new();
            (&mut self.read)
                .take((MAX_FRAME_BYTES + 1) as u64)
                .read_until(b'\n', &mut bytes)
                .await
                .map_err(|_| RuntimeFault::Disconnected)?;
            if bytes.is_empty() {
                return Err(RuntimeFault::Disconnected);
            }
            if bytes.pop() != Some(b'\n') {
                return Err(RuntimeFault::InvalidFrame);
            }
            let mut value = parse(&bytes).map_err(|_| RuntimeFault::InvalidFrame)?;
            if value["jsonrpc"] != "2.0"
                || value["id"].as_str() != Some(&id)
                || value.get("method").is_some()
                || value.get("error").is_some() == value.get("result").is_some()
            {
                return Err(RuntimeFault::InvalidFrame);
            }
            if let Some(error) = value.get("error") {
                let code = error["code"]
                    .as_i64()
                    .filter(|_| error["message"].is_string())
                    .ok_or(RuntimeFault::InvalidFrame)?;
                return Err(match code {
                    -32000 => RuntimeFault::SignedOut,
                    -32601 => RuntimeFault::IncompatibleRuntime,
                    _ => RuntimeFault::ProviderError(code),
                });
            }
            Ok(value["result"].take())
        })
        .await
        .map_err(|_| RuntimeFault::Deadline)?
    }
}

#[cfg(test)]
mod tests;
