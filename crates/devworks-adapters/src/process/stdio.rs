//! Async stdio for a tree already owned by the native process supervisor.
use devworks_core::services::process::{OwnedProcess, ProcessSupervisor, StopFailure, StopOutcome};
use std::io::{Read, Write};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

use std::sync::Arc;
use std::time::Duration;

/// Retains native ownership while a protocol client holds the pipes.
pub(crate) struct OwnedStdio {
    supervisor: Arc<ProcessSupervisor>,
    process: Option<OwnedProcess>,
}

impl OwnedStdio {
    pub(crate) fn new(supervisor: Arc<ProcessSupervisor>, process: OwnedProcess) -> Self {
        Self {
            supervisor,
            process: Some(process),
        }
    }

    pub(crate) fn id(&self) -> &devworks_core::protocol::Id {
        &self.process.as_ref().expect("owned process").id
    }

    pub(crate) fn stop(mut self) -> Result<StopOutcome, StopFailure> {
        let process = self.process.take().expect("owned process");
        self.cancel(&process)
    }

    fn cancel(&self, process: &OwnedProcess) -> Result<StopOutcome, StopFailure> {
        self.supervisor
            .cancel(process, Duration::from_secs(1), Duration::from_secs(5))
    }

    pub(crate) fn root_exited(&self) -> bool {
        self.process
            .as_ref()
            .is_none_or(|p| self.supervisor.root_exited(p))
    }

    pub(crate) fn pipes(&self) -> Option<(DuplexStream, DuplexStream)> {
        let process = self.process.as_ref()?;
        let stdin = self.supervisor.take_input(process)?;
        let (stdout, stderr) = self.supervisor.take_output(process)?;
        let (reader, mut stdout_tx) = tokio::io::duplex(64 * 1024);
        let (mut stdin_rx, writer) = tokio::io::duplex(64 * 1024);
        let runtime = tokio::runtime::Handle::current();
        let read_runtime = runtime.clone();
        tokio::task::spawn_blocking(move || {
            let mut stdout = stdout;
            let mut buffer = [0; 16 * 1024];
            while let Ok(count) = stdout.read(&mut buffer) {
                if count == 0
                    || read_runtime
                        .block_on(stdout_tx.write_all(&buffer[..count]))
                        .is_err()
                {
                    break;
                }
            }
        });
        tokio::task::spawn_blocking(move || {
            let mut stdin = stdin;
            let mut buffer = [0; 16 * 1024];
            while let Ok(count) = runtime.block_on(stdin_rx.read(&mut buffer)) {
                if count == 0 || stdin.write_all(&buffer[..count]).is_err() {
                    break;
                }
            }
        });
        // Stderr cannot share stdout: the JSON-RPC stream must stay parseable. Drain it so a
        // verbose server cannot block on a full pipe; diagnostics are owned by the caller.
        tokio::task::spawn_blocking(move || {
            let mut stderr = stderr;
            let mut buffer = [0; 4096];
            while matches!(stderr.read(&mut buffer), Ok(n) if n > 0) {}
        });
        Some((reader, writer))
    }
}
impl Drop for OwnedStdio {
    fn drop(&mut self) {
        if let Some(process) = self.process.take() {
            // A dropped connection or failed handshake still leaves a durable stop outcome.
            let _ = self.cancel(&process);
        }
    }
}
