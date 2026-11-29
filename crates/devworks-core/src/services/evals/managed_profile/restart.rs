//! Exact parent authorization for a restarted, private native run. Only the parent retains
//! the person's identity; the child spends a one-use grant attributed to its own host.
use super::{ProfileKey, assignment::LocalWork};
use crate::{
    context::{InvocationContext, PrincipalKind},
    ports::{
        GrantUse,
        storage::{
            ActivationOutcome, ActivationPhase, BlockerFilter, ConfigScope, EvalEvidence,
            HoldCause, StorageError, WriteTransaction,
        },
    },
    protocol::{HoldId, HoldRef, Id, Revision, RootId, StoreId, provider::Digest},
    services::runs::{ControlService, active_blockers, control_of, recovery::NoLifecycleHooks},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RestartRequest {
    pub profile: Digest,
    pub child: StoreId,
    pub epoch: i64,
    pub boot: Id,
    pub root: RootId,
    pub previous_activation: Id,
    pub previous_owner_epoch: i64,
    pub control_revision: i64,
    pub hold: HoldRef,
}

pub struct AuthorizedRestart {
    target: RestartRequest,
    decision: Digest,
    expires: i64,
}
impl AuthorizedRestart {
    pub(crate) fn target(&self) -> &RestartRequest {
        &self.target
    }
    pub fn digest(&self) -> &Digest {
        &self.decision
    }
    pub(crate) fn expires_at_ms(&self) -> i64 {
        self.expires
    }

    pub fn record(
        tx: &mut dyn WriteTransaction,
        person: &InvocationContext,
        key: &ProfileKey,
        request: &RestartRequest,
        journal: &Digest,
    ) -> Result<Self, StorageError> {
        if person.principal_kind() != PrincipalKind::Human
            || person.store_id() != &key.parent_store
            || person.project_id() != Some(&key.project)
            || person.restore_epoch() != &key.restore_epoch
            || tx.store().store_id != key.parent_store
            || tx.store().restore_epoch != key.restore_epoch.get()
            || tx.actors().actor_kind(person.principal())? != Some(PrincipalKind::Human)
            || request.profile != key.digest()?
            || request.child == key.parent_store
            || tx.evals().eval_evidence(
                &key.project,
                &key.campaign,
                &format!("managed/profile/{}", request.profile.as_str()),
            )? != Some(json!(request.child))
        {
            return Err(StorageError::ScopeDenied);
        }
        let body = json!({"profile":key,"person":person.principal(),"invocation":person.invocation_id(),"request":request,"journal":journal});
        let decision = Digest(
            crate::fingerprint::canonical_digest(&body).map_err(|_| StorageError::ScopeDenied)?,
        );
        let tag = format!("managed/restart/{}", decision.as_str());
        let expires = if let Some(prior) =
            tx.evals()
                .eval_evidence(&key.project, &key.campaign, &tag)?
        {
            if prior["authorization"] != body {
                return Err(StorageError::ScopeDenied);
            }
            prior["expiresAtMs"]
                .as_i64()
                .ok_or(StorageError::ScopeDenied)?
        } else {
            let expires = tx.now_ms().saturating_add(60_000);
            tx.evals().insert_eval_evidence(&EvalEvidence {
                project_id: key.project.clone(),
                run_id: key.campaign.clone(),
                key: tag,
                body: json!({"authorization":body,"expiresAtMs":expires}),
                calibration: None,
            })?;
            expires
        };
        if expires <= tx.now_ms() {
            return Err(StorageError::ScopeDenied);
        }
        Ok(Self {
            target: request.clone(),
            decision,
            expires,
        })
    }

    pub fn continue_root(
        &self,
        tx: &mut dyn WriteTransaction,
        host: &InvocationContext,
        key: &ProfileKey,
        local: &LocalWork,
        control: &ControlService,
    ) -> Result<crate::ports::storage::StoredActivation, StorageError> {
        let request = inspect(tx, key, local, control)?;
        if json!(request) != json!(self.target) {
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
