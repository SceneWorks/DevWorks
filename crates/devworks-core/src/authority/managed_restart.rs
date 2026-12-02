//! Parent-recorded authority to resume one hold in an exact private profile.
use crate::context::{InvocationContext, PrincipalKind};
use crate::kernel::managed_profile::ProfileKey;
use crate::ports::storage::{EvalEvidence, StorageError, WriteTransaction};
use crate::protocol::{HoldRef, Id, RootId, StoreId, provider::Digest};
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
}
