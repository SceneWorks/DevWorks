//! Optional native Linux build-trial boundary. The packaged host-side helper invokes
//! the distribution's Bubblewrap and libseccomp, qualifies the exact mount set with
//! the trusted compiled canary, then replaces itself with the worker's namespace owner.
//! All setup and protocol bytes use stdio. Neither the child nor caller selects a path.
use devworks_core::{
    fingerprint::sha256_hex,
    framing::MAX_FRAME_BYTES,
    ports::{build_trials::*, storage::Cancellation},
    protocol::provider::Digest,
};
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

const HELPER: &str = include_str!("linux_helper.py");
#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
const CANARY: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/trial-canary"));
#[cfg(not(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu")))]
const CANARY: &[u8] = &[];

pub struct NativeBuildTrialBoundary;
impl NativeBuildTrialBoundary {
    /// The build includes the canary required to prove confinement at each launch.
    pub fn supports_host() -> bool {
        !CANARY.is_empty()
    }
}
impl ExecutionBoundary for NativeBuildTrialBoundary {
    fn policy(&self) -> Digest {
        sha256_hex(HELPER.as_bytes()).try_into().expect("SHA-256")
    }
    fn open(&self, bytes: Box<[u8]>, cancel: Cancellation) -> BoundaryReply<'_, ConfinedImage> {
        Box::pin(async move {
            if !Self::supports_host() {
                return Err("native Linux build confinement unavailable");
            }
            if cancel.is_cancelled() {
                return Err("cancelled");
            }
            let mut child = Command::new("/usr/bin/python3") // dev-host: allow-path trusted Ubuntu system Python
                .args(["-I", "-S", "-B", "-c", HELPER])
                .env_clear()
                .current_dir("/")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .map_err(|_| "native Linux build confinement unavailable")?;
            let mut input = child.stdin.take().ok_or("build worker stdin unavailable")?;
            let mut output = child
                .stdout
                .take()
                .ok_or("build worker stdout unavailable")?;
            for data in [CANARY, bytes.as_ref()] {
                use sha2::{Digest as _, Sha256};
                let hash = Sha256::digest(data);
                input
                    .write_u64(data.len() as u64)
                    .await
                    .map_err(|_| "build isolation input unavailable")?;
                input
                    .write_all(&hash)
                    .await
                    .map_err(|_| "build isolation input unavailable")?;
                input
                    .write_all(data)
                    .await
                    .map_err(|_| "build isolation input unavailable")?;
            }
            input
                .flush()
                .await
                .map_err(|_| "build isolation input unavailable")?;
            let proof = read_frame(&mut output).await?;
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Proof {
                executable: Digest,
                environment: Digest,
            }
            let proof: Proof = serde_json::from_value(
                devworks_core::framing::parse(&proof)
                    .map_err(|_| "invalid native confinement proof")?,
            )
            .map_err(|_| "invalid native confinement proof")?;
            Ok(ConfinedImage {
                executable: proof.executable,
                environment: proof.environment,
                process: Box::new(Process {
                    child,
                    input,
                    output,
                }),
            })
        })
    }
}
async fn read_frame(output: &mut ChildStdout) -> Result<Vec<u8>, &'static str> {
    let length = output
        .read_u32()
        .await
        .map_err(|_| "native confinement or worker unavailable")? as usize;
    if !(1..=MAX_FRAME_BYTES).contains(&length) {
        return Err("invalid native worker frame length");
    }
    let mut bytes = vec![0; length];
    output
        .read_exact(&mut bytes)
        .await
        .map_err(|_| "incomplete native worker frame")?;
    Ok(bytes)
}
struct Process {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
}
impl Process {
    async fn send(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        if !(1..=MAX_FRAME_BYTES).contains(&frame.len()) {
            return Err("native worker input too large");
        }
        self.input
            .write_u32(frame.len() as u32)
            .await
            .map_err(|_| "worker closed")?;
        self.input
            .write_all(frame)
            .await
            .map_err(|_| "worker closed")?;
        self.input.flush().await.map_err(|_| "worker closed")
    }
}
impl ConfinedProcess for Process {
    fn exchange(&mut self, frame: Option<Vec<u8>>) -> BoundaryReply<'_, Vec<u8>> {
        Box::pin(async move {
            if let Some(frame) = frame {
                self.send(&frame).await?;
            }
            read_frame(&mut self.output).await
        })
    }
    fn finish(mut self: Box<Self>, frame: Vec<u8>) -> BoundaryReply<'static, ()> {
        Box::pin(async move {
            self.send(&frame).await?;
            self.input
                .shutdown()
                .await
                .map_err(|_| "worker shutdown failed")?;
            let mut extra = [0u8; 1];
            if self
                .output
                .read(&mut extra)
                .await
                .map_err(|_| "worker shutdown failed")?
                != 0
            {
                return Err("unexpected frame after worker finish");
            }
            if self
                .child
                .wait()
                .await
                .map_err(|_| "worker shutdown failed")?
                .success()
            {
                Ok(())
            } else {
                Err("worker failed during shutdown")
            }
        })
    }
}
