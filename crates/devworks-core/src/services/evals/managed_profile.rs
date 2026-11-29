//! Identities of a private managed-assignment experiment. None of these references grants
//! authority: the parent trial owner resolves the profile, source and local stage again.
use crate::locks::LockExt;
pub mod assignment;
pub(crate) mod evidence;
pub mod restart;
use crate::{
    ports::{
        IdKind, IdSource,
        storage::{ApplicationStore, StorageError},
    },
    protocol::{Counter, Id, OperationId, ProjectId, Revision, StoreId, provider::Digest},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arm {
    Baseline,
    Candidate,
}

pub(crate) fn measures_managed_auto(subject: &crate::protocol::records::EvalSubjectRef) -> bool {
    matches!(
        subject.kind,
        crate::protocol::records::EvalSubjectKind::Routing
    ) && subject.name.0 == crate::settings::catalog::MANAGED_AUTO_KEY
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
        candidate_id: Id,
        candidate_revision: Revision,
        ordinal: u8,
    },
    Conversation {
        local_session: Id,
        pin_id: Id,
        turn: u16,
    },
}

/// Use the same logical work and assignment IDs in otherwise independent child stores.
pub struct ProfileIds {
    host: Arc<dyn IdSource>,
    local: Mutex<Option<(String, HashMap<IdKind, u64>)>>,
}
impl ProfileIds {
    pub fn new(host: Arc<dyn IdSource>) -> Self {
        Self {
            host,
            local: Mutex::new(None),
        }
    }
    /// Used only while initializing a previously empty profile from one frozen case.
    /// A retry of the atomic initialization transaction gets the same logical IDs.
    pub fn provision<T>(
        &self,
        case: &Digest,
        run: impl FnOnce() -> Result<T, StorageError>,
    ) -> Result<T, StorageError> {
        {
            let mut local = self.local.locked();
            if local.is_some() {
                return Err(StorageError::Busy);
            }
            *local = Some((case.as_str().to_owned(), HashMap::new()));
        }
        struct Clear<'a>(&'a ProfileIds);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.local.locked().take();
            }
        }
        let _guard = Clear(self);
        run()
    }
}
impl IdSource for ProfileIds {
    fn next_id(&self, kind: IdKind) -> Id {
        // These IDs appear in the native prompt (including the assigned task and its
        // coordinator). Store, boot, credential, grant and process identities remain unique.
        if matches!(
            kind,
            IdKind::Link
                | IdKind::Project
                | IdKind::Session
                | IdKind::Conversation
                | IdKind::Artifact
                | IdKind::ArtifactVersion
                | IdKind::Resource
        ) && let Some((seed, counters)) = self.local.locked().as_mut()
        {
            let next = counters.entry(kind).or_default();
            *next += 1;
            let digest =
                crate::fingerprint::sha256_hex(format!("{seed}/{kind:?}/{next}").as_bytes());
            return Id::new(format!("trial-{digest}")).expect("bounded SHA-256 ID");
        }
        self.host.next_id(kind)
    }
}

#[derive(Clone)]
pub struct OpenedProfile {
    pub store: Arc<dyn ApplicationStore>,
    pub ids: Arc<ProfileIds>,
    pub artifacts: Arc<crate::services::artifacts::ArtifactService>,
}

/// The native host opens a fresh, separate writable application store per key. On recovery it
/// must reject a substituted or missing child rather than creating another profile for it.
pub trait ProfileStores: Send + Sync {
    fn open(
        &self,
        key: &ProfileKey,
        expected: Option<&StoreId>,
    ) -> Result<OpenedProfile, StorageError>;
}

impl std::fmt::Debug for dyn ProfileStores {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProfileStores(..)")
    }
}
