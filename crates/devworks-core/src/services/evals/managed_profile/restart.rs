//! Exact parent authorization for a restarted, private native run. Only the parent retains
//! the person's identity; the child spends a one-use grant attributed to its own host.
use super::{ProfileKey, assignment::LocalWork};
use crate::{
    context::InvocationContext,
    ports::{
        GrantUse,
        storage::{
            ActivationOutcome, ActivationPhase, BlockerFilter, ConfigScope, HoldCause,
            StorageError, WriteTransaction,
        },
    },
    protocol::{HoldId, HoldRef, Revision},
    services::runs::{ControlService, active_blockers, control_of, recovery::NoLifecycleHooks},
};
use serde_json::json;

pub use crate::authority::managed_restart::{AuthorizedRestart, RestartRequest};

impl AuthorizedRestart {
    pub fn continue_root(
        &self,
        tx: &mut dyn WriteTransaction,
        host: &InvocationContext,
        key: &ProfileKey,
        local: &LocalWork,
        control: &ControlService,
    ) -> Result<crate::ports::storage::StoredActivation, StorageError> {
        let request = inspect(tx, key, local, control)?;
        if json!(request) != json!(self.target()) {
            return Err(StorageError::ScopeDenied);
        }
        let grant = crate::authority::service::project_restart_grant(tx, host, self)
            .map_err(|_| StorageError::ScopeDenied)?;
        let usage = GrantUse {
            grant_id: grant.id,
            expected_revision: grant.revision,
        };
        control
            .continue_(
                tx,
                host,
                std::slice::from_ref(&usage),
                &request.root,
                request.control_revision,
                std::slice::from_ref(&request.hold),
            )
            .map_err(|e| match e {
                crate::services::runs::Fail::Storage(e) => e,
                _ => StorageError::ScopeDenied,
            })?;
        crate::authority::consume_resume_grant(tx, &usage, host.principal())?;
        let owner = tx.new_id(crate::ports::IdKind::Boot);
        control
            .claim_and_start_activation(tx, &owner)?
            .filter(|a| {
                a.root_id == request.root
                    && a.id != request.previous_activation
                    && a.boot_id == request.boot
            })
            .ok_or(StorageError::ScopeDenied)
    }
}

pub fn inspect(
    tx: &mut dyn WriteTransaction,
    key: &ProfileKey,
    local: &LocalWork,
    control: &ControlService,
) -> Result<RestartRequest, StorageError> {
    let profile = key.digest()?;
    let row = tx
        .configuration()
        .current(&ConfigScope::Workspace, "eval.managed.profile")?
        .ok_or(StorageError::ScopeDenied)?;
    if row.body["identity"][0] != json!(key)
        || row.body["local"] != json!(local)
        || tx.store().store_id == key.parent_store
    {
        return Err(StorageError::ScopeDenied);
    }
    let boot = tx
        .store()
        .boot_id
        .clone()
        .ok_or(StorageError::ScopeDenied)?;
    let old = tx
        .runs()
        .activation(&local.activation)?
        .ok_or(StorageError::ScopeDenied)?;
    if old.boot_id == boot || old.root_id != local.root || old.owner_epoch != local.epoch {
        return Err(StorageError::ScopeDenied);
    }
    control.recover_boot(tx, &NoLifecycleHooks)?;
    let prior = tx
        .runs()
        .activation(&local.activation)?
        .ok_or(StorageError::ScopeDenied)?;
    if prior.phase != ActivationPhase::Stopped
        || prior.outcome != Some(ActivationOutcome::Interrupted)
    {
        return Err(StorageError::ScopeDenied);
    }
    let state = control_of(tx.runs(), &local.root)?;
    let holds = active_blockers(tx.runs(), &BlockerFilter::RootLevel(local.root.clone()))?;
    let [hold] = holds.as_slice() else {
        return Err(StorageError::ScopeDenied);
    };
    if hold.cause != HoldCause::RestartContinue
        || state.desired != crate::ports::storage::DesiredExecution::Paused
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(RestartRequest {
        profile,
        child: tx.store().store_id.clone(),
        epoch: tx.store().restore_epoch,
        boot,
        root: local.root.clone(),
        previous_activation: local.activation.clone(),
        previous_owner_epoch: local.epoch,
        control_revision: state.revision,
        hold: HoldRef {
            hold_id: HoldId(hold.id.clone()),
            revision: Revision::new(hold.revision).map_err(|_| StorageError::ScopeDenied)?,
        },
    })
}
