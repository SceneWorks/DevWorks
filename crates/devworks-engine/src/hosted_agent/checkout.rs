//! Prepare a hosted child checkout through the ordinary Git operation owner.
use crate::{store, turn_engine::TurnEngine};
use devworks_core::context::InvocationContext;
use devworks_core::ports::storage::StorageError;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::results::DomainDecision;
use devworks_core::protocol::{CommandReply, OperationId, OperationState};
use devworks_core::services::git::{GitService, HostedCheckout};
use devworks_core::services::kernel::Failure;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

pub(super) enum CheckoutFailure {
    Refused(String),
    Stopped,
    Unresolved(String),
}

impl From<StorageError> for CheckoutFailure {
    fn from(_: StorageError) -> Self {
        uncertain(None)
    }
}

pub(super) async fn provision(
    engine: &TurnEngine,
    ctx: &InvocationContext,
    selection: &HostedAgentSelection,
    mut stop: watch::Receiver<bool>,
) -> Result<InvocationContext, CheckoutFailure> {
    let git = engine.git.as_ref().ok_or_else(|| {
        CheckoutFailure::Refused("The Git owner is unavailable for this hosted child.".into())
    })?;
    let operation = match prepare(git, ctx, &stop).await? {
        HostedCheckout::Owned(bound) => return Ok(*bound),
        HostedCheckout::Pending(operation) => operation,
        HostedCheckout::Create(input) => {
            let assignment = ctx.assignment_id().ok_or_else(|| {
                CheckoutFailure::Refused(
                    "The request has no current hosted child assignment.".into(),
                )
            })?;
            // The logical checkout request survives an activation replacement. Replaying a
            // lost acknowledgement cannot allocate a second worktree under a new epoch.
            let key = devworks_core::fingerprint::sha256_hex(assignment.0.as_str().as_bytes());
            let provider = match selection {
                HostedAgentSelection::Antigravity { .. } => "antigravity",
                HostedAgentSelection::ClaudeCode { .. } => "claude-code",
            };
            let mut body = serde_json::to_value(input).map_err(|_| {
                CheckoutFailure::Refused("The scoped checkout request could not be encoded.".into())
            })?;
            body["kind"] = json!("git.worktree");
            let frame = json!({
                "mode":"Command", "protocol":"1.0-draft.1",
                "requestKey":format!("{provider}-checkout-{key}"), "body":body
            })
            .to_string();
            let (engine, context, stopping) = (engine.clone(), ctx.clone(), stop.clone());
            store::blocking(move || {
                if *stopping.borrow() {
                    return Err(CheckoutFailure::Stopped);
                }
                match engine.command(&context, "git.worktree", frame.as_bytes()) {
                    Ok(CommandReply::Recorded { receipt, .. }) => match receipt.decision {
                        DomainDecision::Accepted { operation_id } => Ok(operation_id),
                        DomainDecision::Refused { fault } => Err(CheckoutFailure::Refused(
                            format!("Git refused the hosted checkout ({:?}).", fault.code),
                        )),
                        _ => Err(uncertain(None)),
                    },
                    _ => Err(uncertain(None)),
                }
            })
            .await?
        }
    };
    let mut commits = engine.commit_changes();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    loop {
        let wanted = operation.clone();
        let state = store::read(engine.store(), move |read| {
            Ok(read.operations().operation(&wanted)?.map(|row| row.state))
        })
        .await
        .map_err(|_| uncertain(Some(&operation)))?;
        match state {
            Some(OperationState::ObservedComplete) => {
                return match prepare(git, ctx, &stop).await {
                    Ok(HostedCheckout::Owned(bound)) => Ok(*bound),
                    Err(CheckoutFailure::Refused(reason)) => Err(CheckoutFailure::Refused(reason)),
                    Err(CheckoutFailure::Stopped) => Err(CheckoutFailure::Stopped),
                    _ => Err(uncertain(Some(&operation))),
                };
            }
            Some(OperationState::Failed | OperationState::CancelledBeforeDispatch) => {
                if *stop.borrow() {
                    return Err(CheckoutFailure::Stopped);
                }
                return Err(CheckoutFailure::Refused(format!(
                    "Git could not create checkout for this hosted child (operation {}).",
                    operation.0.as_str()
                )));
            }
            Some(
                OperationState::IntentRecorded
                | OperationState::Preflighted
                | OperationState::Dispatching
                | OperationState::RetryPending,
            ) => {}
            _ => return Err(uncertain(Some(&operation))),
        }
        if *stop.borrow() || stop.has_changed().is_err() || tokio::time::Instant::now() >= deadline
        {
            return Err(uncertain(Some(&operation)));
        }
        tokio::select! {
            _ = stop.changed() => {},
            _ = commits.changed() => {},
            _ = tokio::time::sleep(Duration::from_millis(250)) => {},
        };
    }
}

async fn prepare(
    git: &Arc<GitService>,
    ctx: &InvocationContext,
    stop: &watch::Receiver<bool>,
) -> Result<HostedCheckout, CheckoutFailure> {
    let (git, context, stop) = (git.clone(), ctx.clone(), stop.clone());
    store::blocking(move || {
        if *stop.borrow() {
            return Err(CheckoutFailure::Stopped);
        }
        git.prepare_hosted_checkout(&context, &|| *stop.borrow())
            .map_err(|error| match error {
                Failure::Storage(StorageError::Cancelled) if *stop.borrow() => {
                    CheckoutFailure::Stopped
                }
                Failure::Storage(error) => CheckoutFailure::Refused(format!(
                    "The hosted checkout scope is unavailable ({error})."
                )),
                Failure::Refused(reason) => CheckoutFailure::Refused(format!(
                    "The hosted checkout scope was refused ({:?}, {}).",
                    reason.code, reason.target_kind
                )),
            })
    })
    .await
}

fn uncertain(operation: Option<&OperationId>) -> CheckoutFailure {
    let detail = match operation {
        Some(operation) => format!(
            "Reconcile Git checkout operation {} before retrying this hosted child.",
            operation.0.as_str()
        ),
        None => {
            "Reconcile the scoped Git checkout request before retrying this hosted child.".into()
        }
    };
    CheckoutFailure::Unresolved(detail)
}
