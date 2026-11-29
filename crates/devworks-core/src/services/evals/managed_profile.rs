//! Identities of a private managed-assignment experiment. None of these references grants
//! authority: the parent trial owner resolves the profile, source and local stage again.
use crate::{
    ports::storage::{ApplicationStore, StorageError},
    protocol::{Counter, Id, OperationId, ProjectId, Revision, StoreId, provider::Digest},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arm {
    Baseline,
    Candidate,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProfileKey {
    pub parent_store: StoreId,
    pub restore_epoch: Counter,
    pub project: ProjectId,
    pub campaign: Id,
    pub proposal: Id,
    pub preparation: Digest,
    pub case_identity: Digest,
    pub snapshot: Digest,
    pub arm: Arm,
    pub repetition: u16,
}

impl ProfileKey {
    /// The filesystem owner uses only this digest as a directory component.
    pub fn digest(&self) -> Result<Digest, StorageError> {
        if !(1..=1000).contains(&self.repetition) {
            return Err(StorageError::InvalidRecord(
                "invalid managed trial repetition".into(),
            ));
        }
        let encoded =
            serde_json::to_value(self).map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
        crate::fingerprint::canonical_digest(&encoded)
            .map(Digest)
            .map_err(|_| StorageError::InvalidRecord("invalid managed profile identity".into()))
    }
}

/// References to durable native stage records. The bridge reconstructs each bounded request
/// in the registered private store; the child never supplies an endpoint or generation body.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    rename_all = "camelCase",
    tag = "kind",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ManagedEffectRef {
    SystemOne {
        local_operation: OperationId,
        candidate_id: Id,
        candidate_revision: Revision,
    },
    Low {
        local_session: Id,
        ordinal: u8,
    },
    Conversation {
        local_session: Id,
        pin_id: Id,
        turn: u16,
    },
}

/// The native host opens a fresh, separate writable application store per key. On recovery it
/// must reject a substituted or missing child rather than creating another profile for it.
pub trait ProfileStores: Send + Sync {
    fn open(
        &self,
        key: &ProfileKey,
        expected: Option<&StoreId>,
    ) -> Result<Arc<dyn ApplicationStore>, StorageError>;
}
