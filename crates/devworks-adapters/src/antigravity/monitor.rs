//! One worker owns and settles the native tree. A protocol future or a session
//! can be dropped on an async executor without waiting for the stop bound.
use super::{RuntimeFault, StopOutcome};
use crate::process::stdio::OwnedStdio;
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

struct ObservedStop {
    crashed: bool,
    verified: bool,
}

pub(super) struct Monitor {
    observations: mpsc::Sender<oneshot::Sender<()>>,
    exit: watch::Receiver<bool>,
    worker: JoinHandle<ObservedStop>,
}

impl Monitor {
    pub(super) fn start(owner: OwnedStdio) -> Self {
        let (observations, requests) = mpsc::channel::<oneshot::Sender<()>>();
        let (observed, exit) = watch::channel(false);
        let worker = tokio::task::spawn_blocking(move || {
            let crashed = loop {
                let witness = match requests.recv_timeout(Duration::from_millis(100)) {
                    Ok(witness) => Some(witness),
                    Err(mpsc::RecvTimeoutError::Timeout) => None,
                    Err(mpsc::RecvTimeoutError::Disconnected) => break false,
                };
                if owner.root_exited() {
                    observed.send_replace(true);
                    break true;
                }
                if let Some(witness) = witness {
                    let _ = witness.send(());
                }
            };
            let verified = matches!(owner.stop(), Ok(StopOutcome::Reaped { .. }));
            ObservedStop { crashed, verified }
        });
        Self {
            observations,
            exit,
            worker,
        }
    }

    pub(super) async fn exited(&mut self) {
        let _ = self.exit.wait_for(|exited| *exited).await;
    }

    pub(super) async fn while_running<T>(
        &mut self,
        operation: impl Future<Output = Result<T, RuntimeFault>>,
        interrupted: RuntimeFault,
    ) -> Result<T, RuntimeFault> {
        let result = tokio::select! {
            biased;
            () = self.exited() => return Err(interrupted),
            result = operation => result?,
        };
        // The reply may have been buffered before a supervisor shutdown or
        // root crash. Re-observe native ownership before accepting it.
        let (witness, current) = oneshot::channel();
        if self.observations.send(witness).is_err() || current.await.is_err() {
            return Err(interrupted);
        }
        Ok(result)
    }

    pub(super) fn finish(
        self,
        cause: Option<RuntimeFault>,
    ) -> impl Future<Output = Result<(), RuntimeFault>> {
        self.finish_close(cause, false)
    }

    pub(super) fn finish_close(
        self,
        cause: Option<RuntimeFault>,
        acknowledged: bool,
    ) -> impl Future<Output = Result<(), RuntimeFault>> {
        // Request a stop before the caller closes its pipes. EOF in response to
        // a close is expected and must not turn that close into a crash.
        drop(self.observations);
        async move {
            let outcome = self.worker.await.unwrap_or(ObservedStop {
                crashed: true,
                verified: false,
            });
            let cause = cause.or_else(|| {
                (outcome.crashed && !acknowledged).then_some(RuntimeFault::Disconnected)
            });
            Self::settlement(cause, outcome.verified)
        }
    }

    pub(super) fn settlement(
        cause: Option<RuntimeFault>,
        verified: bool,
    ) -> Result<(), RuntimeFault> {
        if !verified {
            return Err(RuntimeFault::StopUnverified {
                cause: cause.map(Box::new),
            });
        }
        match cause {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}
