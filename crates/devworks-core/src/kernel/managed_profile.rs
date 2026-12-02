//! Immutable identity of a private managed-assignment trial profile.
use crate::ports::storage::StorageError;
use crate::protocol::{Counter, Id, ProjectId, StoreId, provider::Digest};
use serde::{Deserialize, Serialize};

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
