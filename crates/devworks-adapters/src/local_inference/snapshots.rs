//! Managed local model files and their durable registration in the application's store.
//!
//! The writable store owns the application profile lock. One manager owns all snapshot work
//! in that profile. It stages on the destination volume and first records a durable intent.
//! Reconciliation can authenticate a directory published before its Ready commit arrived.

mod download;
mod files;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};

use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::storage::{
    AccessMode, ApplicationStore, Cancellation, LocalSnapshotState, ReadOptions, StorageError,
    StoredLocalSnapshot, WriteOptions, read_snapshot, run_write,
};
use serde_json::json;

use super::catalog::{Backend, Snapshot, official_snapshots};
use download::{Download, HubDownload};

#[derive(Debug)]
pub enum SnapshotError {
    Owner,
    Unknown,
    Unavailable,
    Busy,
    Cancelled,
    Space { required: u64, available: u64 },
    SpaceUnknown,
    Missing(String),
    Invalid(String),
    Storage(StorageError),
    Io(std::io::Error),
    Download(String),
    Catalog(super::catalog::CatalogError),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owner => f.write_str("Local snapshots require direct desktop owner access."),
            Self::Unknown => {
                f.write_str("The selected snapshot is unavailable in the qualified catalog.")
            }
            Self::Unavailable => f.write_str("The selected snapshot is not installed and enabled."),
            Self::Busy => f.write_str("Another local snapshot operation is in progress."),
            Self::Cancelled => f.write_str("The local snapshot operation was canceled."),
            Self::Space {
                required,
                available,
            } => write!(
                f,
                "The selected snapshot needs {required} available bytes on the destination volume, which has {available}."
            ),
            Self::SpaceUnknown => {
                f.write_str("The destination volume did not report its available space.")
            }
            Self::Missing(path) => write!(f, "Snapshot file {path} is missing."),
            Self::Invalid(path) => write!(f, "Snapshot file {path} did not verify."),
            Self::Storage(error) => write!(f, "Local snapshot storage failed: {error}"),
            Self::Io(error) => write!(f, "Local snapshot files could not be accessed: {error}"),
            Self::Download(error) => write!(f, "The snapshot download failed: {error}"),
            Self::Catalog(error) => write!(f, "The official catalog could not be read: {error}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl From<std::io::Error> for SnapshotError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<StorageError> for SnapshotError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<super::catalog::CatalogError> for SnapshotError {
    fn from(error: super::catalog::CatalogError) -> Self {
        Self::Catalog(error)
    }
}

#[derive(Clone, Debug)]
pub enum Acquisition {
    Download,
    Import(PathBuf),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    NotInstalled,
    Missing,
    Invalid,
    Ready,
    Disabled,
}

#[derive(Clone, Debug)]
pub struct SnapshotRow {
    pub snapshot: &'static Snapshot,
    pub status: Status,
    pub enabled: Option<bool>,
    pub observed: Option<LocalSnapshotState>,
}

#[derive(Debug)]
pub struct ResolvedSnapshot {
    /// The exact admission manifest for the embedded runtime.
    pub snapshot: &'static Snapshot,
    /// The verified runtime root (its config and shards are directly below it).
    pub path: PathBuf,
    pub publication: u64,
}

pub struct SnapshotManager {
    store: Arc<dyn ApplicationStore>,
    root: PathBuf,
    backend: Backend,
    work: Mutex<()>,
    stopping: Cancellation,
    download: Box<dyn Download>,
    catalog: &'static [Snapshot],
}

impl SnapshotManager {
    /// A manager is created by the installed host only, together with its writable store.
    pub fn new(
        data_root: &Path,
        store: Arc<dyn ApplicationStore>,
        backend: Backend,
    ) -> Result<Self, SnapshotError> {
        Ok(Self {
            store,
            root: data_root.canonicalize()?.join("model-snapshots"),
            backend,
            work: Mutex::new(()),
            stopping: Cancellation::new(),
            download: Box::new(HubDownload::default()),
            catalog: official_snapshots(backend)?,
        })
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn directory(&self) -> &Path {
        &self.root
    }

    /// Registers a prepared snapshot for an isolated live test after checking the same
    /// inventory and bytes as a normal load. Only the fixture's store is written.
    #[cfg(feature = "test-support")]
    pub fn register_prepared_test_snapshot(
        &self,
        identity: &str,
        cancellation: &Cancellation,
    ) -> Result<(), SnapshotError> {
        let _job = self.lock()?;
        let snapshot = self.find(identity)?;
        let cancel = [cancellation.clone(), self.stopping.clone()];
        files::verify(&self.root.join(identity), snapshot, &cancel)?;
        self.save(
            StoredLocalSnapshot {
                identity: identity.to_owned(),
                enabled: true,
                state: LocalSnapshotState::Ready,
                publication: 1,
                pin: pin(snapshot),
                capabilities: capabilities(snapshot),
            },
            None,
        )
    }

    pub fn shutdown(&self) {
        self.stopping.cancel();
    }

    /// Checks one installed registration, including recovery after interrupted publication.
    /// Like resolution, this reads model bytes only on a blocking worker.
    pub fn check(&self, identity: &str, cancellation: &Cancellation) -> Result<(), SnapshotError> {
        let _job = self.lock()?;
        let snapshot = self.find(identity)?;
        let record = self.record(identity)?.ok_or(SnapshotError::Unavailable)?;
        let cancel = [cancellation.clone(), self.stopping.clone()];
        check_cancel(&cancel)?;
        self.cleanup()?;
        self.reconcile(snapshot, record, &cancel)?;
        Ok(())
    }

    /// Last committed status. Listing registrations does not read model files. An explicit check
    /// or a cold resolution updates this status from exact local bytes.
    pub fn registered(&self) -> Result<Vec<SnapshotRow>, SnapshotError> {
        Ok(self.rows(&self.records()?))
    }

    fn rows(&self, records: &[StoredLocalSnapshot]) -> Vec<SnapshotRow> {
        self.catalog
            .iter()
            .map(|snapshot| {
                let record = records
                    .iter()
                    .find(|r| r.identity == snapshot.identity.as_str());
                let status = match record {
                    None => Status::NotInstalled,
                    Some(record) if !record.enabled => Status::Disabled,
                    Some(record) => match record.state {
                        LocalSnapshotState::Missing => Status::Missing,
                        LocalSnapshotState::Invalid => Status::Invalid,
                        LocalSnapshotState::Ready => Status::Ready,
                    },
                };
                SnapshotRow {
                    snapshot,
                    status,
                    enabled: record.map(|r| r.enabled),
                    observed: record.map(|r| r.state),
                }
            })
            .collect()
    }

    /// Revalidates the exact registration and bytes before returning a local runtime path.
    /// Call from the runtime's blocking load owner. This operation never uses the network.
    pub fn resolve(
        &self,
        identity: &str,
        cancellation: &Cancellation,
    ) -> Result<ResolvedSnapshot, SnapshotError> {
        let _job = self.lock()?;
        let snapshot = self.find(identity)?;
        let record = self.record(identity)?.ok_or(SnapshotError::Unavailable)?;
        if !record.enabled {
            return Err(SnapshotError::Unavailable);
        }
        let cancel = [cancellation.clone(), self.stopping.clone()];
        let record = self.reconcile(snapshot, record, &cancel)?;
        if record.state != LocalSnapshotState::Ready {
            return Err(SnapshotError::Unavailable);
        }
        let publication = self.ready_publication(identity)?;
        if record.publication != publication {
            return Err(SnapshotError::Unavailable);
        }
        Ok(ResolvedSnapshot {
            snapshot,
            path: self.root.join(identity),
            publication,
        })
    }

    /// Admission of an already loaded model only reads its exact durable registration.
    pub(super) fn ready_publication(&self, identity: &str) -> Result<u64, SnapshotError> {
        let snapshot = self.find(identity)?;
        let record = self.record(identity)?.ok_or(SnapshotError::Unavailable)?;
        if !record.enabled || record.state != LocalSnapshotState::Ready {
            return Err(SnapshotError::Unavailable);
        }
        if record.pin != pin(snapshot) {
            return Err(SnapshotError::Invalid("registration pin".into()));
        }
        Ok(record.publication)
    }

    /// Native execution already observed an unreadable file. Keep enablement and the
    /// manifest pin, and fence observations referring to a publication that was repaired.
    #[cfg(any(
        test,
        all(
            feature = "local-inference",
            any(
                all(target_os = "macos", target_arch = "aarch64"),
                all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"),
            )
        )
    ))]
    pub(super) fn mark_unreadable(
        &self,
        identity: &str,
        publication: u64,
    ) -> Result<(), SnapshotError> {
        let expected_pin = pin(self.find(identity)?);
        let identity = identity.to_owned();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            if let Some(mut record) = tx.router().local_snapshots()?.into_iter().find(|record| {
                record.identity == identity
                    && record.pin == expected_pin
                    && record.publication == publication
                    && record.state == LocalSnapshotState::Ready
            }) {
                record.state = LocalSnapshotState::Missing;
                tx.router().put_local_snapshot(&record)?;
            }
            Ok(())
        })?;
        Ok(())
    }

    pub fn set_enabled(
        &self,
        owner: &InvocationContext,
        identity: &str,
        enabled: bool,
    ) -> Result<(), SnapshotError> {
        let _job = self.lock()?;
        self.check_owner(owner)?;
        let snapshot = self.find(identity)?;
        let identity = identity.to_owned();
        let owner = owner.clone();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            if !owner_matches(&owner, tx.store())
                || tx.actors().actor_kind(owner.principal())? != Some(PrincipalKind::Human)
            {
                return Err(StorageError::ScopeDenied);
            }
            let Some(mut record) = tx
                .router()
                .local_snapshots()?
                .into_iter()
                .find(|record| record.identity == identity)
            else {
                return Ok(Err(SnapshotError::Unavailable));
            };
            if record.pin != pin(snapshot) {
                return Ok(Err(SnapshotError::Invalid("registration pin".into())));
            }
            record.enabled = enabled;
            record.capabilities = capabilities(snapshot);
            tx.router().put_local_snapshot(&record)?;
            Ok(Ok(()))
        })?
    }

    /// Starts exactly one explicit download or import. No provider loading occurs here.
    pub fn acquire(
        &self,
        owner: &InvocationContext,
        identity: &str,
        origin: Acquisition,
        cancellation: &Cancellation,
        progress: &mut dyn FnMut(u64),
    ) -> Result<(), SnapshotError> {
        let _job = self.lock()?;
        self.check_owner(owner)?;
        let snapshot = self.find(identity)?;
        let cancel = [cancellation.clone(), self.stopping.clone()];
        check_cancel(&cancel)?;
        self.cleanup()?;
        let mut record = match self.record(identity)? {
            Some(record) => self.reconcile(snapshot, record, &cancel)?,
            None => StoredLocalSnapshot {
                identity: identity.to_owned(),
                enabled: true,
                state: LocalSnapshotState::Missing,
                publication: 0,
                pin: pin(snapshot),
                capabilities: capabilities(snapshot),
            },
        };
        if record.state == LocalSnapshotState::Ready {
            return Ok(());
        }

        let input = match &origin {
            Acquisition::Import(path) => Some(files::Import::new(path, snapshot)?),
            Acquisition::Download => None,
        };
        files::ensure_root(&self.root)?;
        files::check_disk(&self.root, snapshot)?;
        self.save(record.clone(), Some(owner))?;
        let stage = tempfile::Builder::new()
            .prefix(".incoming-")
            .tempdir_in(&self.root)?;
        let mut received = 0u64;
        for file in &snapshot.files {
            check_cancel(&cancel)?;
            let input = match &input {
                Some(input) => input.open(file)?,
                None => self.download.open(snapshot, file, &cancel)?,
            };
            files::stage_file(stage.path(), file, input, &cancel, &mut |bytes| {
                received += bytes;
                progress(received);
            })?;
        }
        files::verify(stage.path(), snapshot, &cancel)?;
        self.check_owner(owner)?;
        check_cancel(&cancel)?;

        // This is the publication boundary. Once it starts, finish recording the outcome even
        // if cancellation arrives. Restart verifies the exact directory if the commit fails.
        // Fence observers of the previous filesystem contents before replacing them.
        record.publication = next_publication(record.publication)?;
        record.state = LocalSnapshotState::Missing;
        self.save(record.clone(), Some(owner))?;
        files::publish(&self.root, stage.path(), identity)?;
        record.state = LocalSnapshotState::Ready;
        self.save(record, Some(owner))
    }

    fn cleanup(&self) -> Result<(), SnapshotError> {
        if self.store.info().access == AccessMode::ReadWrite {
            files::cleanup(&self.root)?;
        }
        Ok(())
    }

    fn reconcile(
        &self,
        snapshot: &'static Snapshot,
        mut record: StoredLocalSnapshot,
        cancel: &[Cancellation],
    ) -> Result<StoredLocalSnapshot, SnapshotError> {
        if record.pin != pin(snapshot) {
            return Err(SnapshotError::Invalid("registration pin".into()));
        }
        let state = match files::verify(&self.root.join(&record.identity), snapshot, cancel) {
            Ok(()) => LocalSnapshotState::Ready,
            Err(SnapshotError::Missing(_)) => LocalSnapshotState::Missing,
            Err(SnapshotError::Invalid(_)) => LocalSnapshotState::Invalid,
            Err(SnapshotError::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                LocalSnapshotState::Missing
            }
            Err(SnapshotError::Io(_)) => LocalSnapshotState::Invalid,
            Err(error) => return Err(error),
        };
        let capabilities = capabilities(snapshot);
        if record.state != state || record.capabilities != capabilities {
            let before = record.clone();
            if record.state != LocalSnapshotState::Ready && state == LocalSnapshotState::Ready {
                record.publication = next_publication(record.publication)?;
            }
            record.state = state;
            record.capabilities = capabilities;
            if self.store.info().access == AccessMode::ReadWrite {
                let updated = record.clone();
                record = run_write(&*self.store, WriteOptions::host_state(), move |tx| {
                    let current = tx
                        .router()
                        .local_snapshots()?
                        .into_iter()
                        .find(|row| row.identity == before.identity)
                        .ok_or(StorageError::ScopeDenied)?;
                    if current != before {
                        return Ok(current);
                    }
                    tx.router().put_local_snapshot(&updated)?;
                    Ok(updated)
                })?;
            }
        }
        Ok(record)
    }

    fn find(&self, identity: &str) -> Result<&'static Snapshot, SnapshotError> {
        self.catalog
            .iter()
            .find(|s| s.identity.as_str() == identity)
            .ok_or(SnapshotError::Unknown)
    }

    fn lock(&self) -> Result<MutexGuard<'_, ()>, SnapshotError> {
        match self.work.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::WouldBlock) => Err(SnapshotError::Busy),
            Err(TryLockError::Poisoned(_)) => Err(SnapshotError::Unavailable),
        }
    }

    fn check_owner(&self, owner: &InvocationContext) -> Result<(), SnapshotError> {
        let info = self.store.info();
        if info.access != AccessMode::ReadWrite || !owner_matches(owner, &info) {
            return Err(SnapshotError::Owner);
        }
        let registered = read_snapshot(&*self.store, &ReadOptions::default(), |r| {
            r.actors().actor_kind(owner.principal())
        })?;
        if registered != Some(PrincipalKind::Human) {
            return Err(SnapshotError::Owner);
        }
        Ok(())
    }

    fn records(&self) -> Result<Vec<StoredLocalSnapshot>, SnapshotError> {
        Ok(read_snapshot(&*self.store, &ReadOptions::default(), |r| {
            r.router().local_snapshots()
        })?)
    }

    fn record(&self, identity: &str) -> Result<Option<StoredLocalSnapshot>, SnapshotError> {
        Ok(self
            .records()?
            .into_iter()
            .find(|record| record.identity == identity))
    }

    fn save(
        &self,
        record: StoredLocalSnapshot,
        owner: Option<&InvocationContext>,
    ) -> Result<(), SnapshotError> {
        let owner = owner.cloned();
        Ok(run_write(
            &*self.store,
            WriteOptions::host_state(),
            move |tx| {
                if let Some(owner) = owner.as_ref()
                    && (!owner_matches(owner, tx.store())
                        || tx.actors().actor_kind(owner.principal())? != Some(PrincipalKind::Human))
                {
                    return Err(StorageError::ScopeDenied);
                }
                tx.router().put_local_snapshot(&record)
            },
        )?)
    }
}

fn next_publication(publication: u64) -> Result<u64, SnapshotError> {
    publication
        .checked_add(1)
        .filter(|value| *value <= i64::MAX as u64)
        .ok_or_else(|| SnapshotError::Invalid("snapshot publication exhausted".into()))
}

fn owner_matches(
    owner: &InvocationContext,
    info: &devworks_core::ports::storage::StoreInfo,
) -> bool {
    owner.principal_kind() == PrincipalKind::Human
        && owner.store_id() == &info.store_id
        && owner.restore_epoch().get() == info.restore_epoch
        && owner.ingress_namespace().as_str() == "desktop-ui"
}

fn pin(snapshot: &Snapshot) -> serde_json::Value {
    // The row key already binds the sorted exact file paths, lengths and SHA-256 digests.
    json!({
        "manifestSha256": snapshot.model.manifest().sha256,
        "backend": snapshot.backend.as_str(),
        "model": snapshot.model.as_str(),
        "build": snapshot.build.as_str(),
        "artifactRepository": snapshot.artifact.repository,
        "artifactRevision": snapshot.artifact.revision,
        "subfolder": snapshot.subfolder,
        "publisherRepository": snapshot.publisher_source.repository,
        "publisherRevision": snapshot.publisher_source.revision,
        "license": snapshot.license,
    })
}

fn capabilities(snapshot: &Snapshot) -> serde_json::Value {
    let caps = &snapshot.capabilities;
    json!({
        "contextTokens": caps.context_tokens,
        "systemPrompt": caps.system_prompt,
        "imageInput": caps.image_input,
        "videoInput": caps.video_input,
        "audioInput": caps.audio_input,
        "tools": caps.tools,
        "thinking": caps.thinking,
        "thinkingCanBeDisabled": caps.thinking_can_be_disabled,
        "preserveThinking": caps.preserve_thinking,
        "constraints": caps.constraints.iter().map(|value| match value {
            super::catalog::Constraint::Json => "json",
            super::catalog::Constraint::JsonSchema => "json_schema",
        }).collect::<Vec<_>>(),
        "efforts": caps.efforts,
        "defaultEffort": caps.default_effort,
    })
}

fn check_cancel(tokens: &[Cancellation]) -> Result<(), SnapshotError> {
    if tokens.iter().any(Cancellation::is_cancelled) {
        Err(SnapshotError::Cancelled)
    } else {
        Ok(())
    }
}

/// Current native load domains, sampled on the background worker for a Settings recommendation.
#[derive(Clone, Copy, Debug, Default)]
pub struct MemoryCapacity {
    pub host_bytes: Option<u64>,
    pub device_bytes: Option<u64>,
}

#[cfg(all(
    feature = "local-inference",
    target_os = "macos",
    target_arch = "aarch64"
))]
pub fn memory_capacity() -> MemoryCapacity {
    MemoryCapacity {
        host_bytes: super::runtime::core_llm::available_host_memory_bytes(),
        device_bytes: None,
    }
}

#[cfg(all(
    feature = "local-inference",
    target_os = "windows",
    target_arch = "x86_64",
    target_env = "msvc"
))]
pub fn memory_capacity() -> MemoryCapacity {
    let device_bytes = (|| {
        let selected = super::runtime::llm::device::select_eager_device().ok()?;
        let device = selected.as_cuda_device().ok()?;
        let stream = device.cuda_stream();
        let context = stream.context();
        context.bind_to_thread().ok()?;
        let (available, _) = context.mem_get_info().ok()?;
        Some(available as u64)
    })();
    MemoryCapacity {
        host_bytes: super::runtime::core_llm::available_host_memory_bytes(),
        device_bytes,
    }
}

#[cfg(not(all(
    feature = "local-inference",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
    )
)))]
pub fn memory_capacity() -> MemoryCapacity {
    MemoryCapacity::default()
}

#[cfg(test)]
mod tests;
