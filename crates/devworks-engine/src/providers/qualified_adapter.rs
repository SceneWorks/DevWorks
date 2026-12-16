//! Local runtime isolation, KV-cache separation, eviction/reload, and tamper-evident artifact
//! re-verification for qualified opt-in Qwen adapters (DW-478 / DW-F23 AC3).
//!
//! Guarantees:
//! - **Weight isolation**: base requests always acquire a `WeightBinding::BaseOnly` lease with
//!   zero adapter deltas; adapted requests acquire a `WeightBinding::Adapted` lease bound to one
//!   exact verified adapter slot. Base weights are never mutated in place, and concurrent or
//!   interleaved base and adapted requests never observe each other's weights.
//! - **KV-cache isolation**: every KV-cache entry is keyed by a canonical RFC 8785 (JCS) SHA-256
//!   namespace digest covering `(route_kind, adapter_digest, route_digest, session_key,
//!   context_epoch, base_config_sha256, runtime_tag, backend, build_tier)` and validated against
//!   the caller's exact `WeightBinding`. Base requests can never read adapted KV cache, and
//!   adapted requests can never read base KV cache or another adapter's KV cache.
//! - **Eviction reload & restart restoration (fail-closed)**: evicting an adapter flushes its
//!   adapter KV cache and unloads its weights (deferring active-slot teardown until in-flight
//!   leases finish). Reloading after eviction or restoring on a fresh manager after restart
//!   re-verifies durable qualification admission, `LocalFree` connection policy, live base
//!   `config.json` SHA-256, and live PEFT adapter digest — refusing dispatch fail-closed if any
//!   artifact was tampered with or qualification was revoked.

use devworks_core::fingerprint::{canonical_digest, is_sha256_hex, sha256_hex};
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{ApplicationStore, ReadOptions, StorageError, read_snapshot};
use devworks_core::protocol::{AttemptId, Id};
use devworks_core::services::evals::sealed_comparison::{BaseModelBinding, BuildQuantizationTier};
use devworks_core::services::evals::training_pilot::{
    PEFT_ADAPTER_CONFIG_FILENAME, PEFT_ADAPTER_WEIGHTS_FILENAME, canonical_adapter_digest,
};
use devworks_core::services::router::qualified_adapter::{
    ADAPTER_INSTALLED_BUILD_MISMATCH, AdapterUnavailabilityReason, InstalledBuildIdentity,
    QUALIFIED_ADAPTER_EMBEDDED_PROFILE, QualifiedAdapterError, QualifiedAdapterRouteRecord,
    is_qualified_adapter_upstream, load_qualified_adapter_state,
    reverify_qualified_adapter_for_reload, verify_catalog_adapter_eligibility,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Maximum permitted size for local JSON metadata files (`config.json` / `adapter_config.json`).
const MAX_CONFIG_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// Streaming read chunk size when hashing `adapter_model.safetensors` without loading it into RAM.
const STREAM_HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Non-secret wire headers carrying exact per-request weight and KV-cache isolation identity
/// to the local serving runtime.
pub const HEADER_ROUTE_MODE: &str = "x-devworks-route-mode";
pub const HEADER_KV_NAMESPACE: &str = "x-devworks-kv-namespace";
pub const HEADER_ATTEMPT_ID: &str = "x-devworks-attempt-id";
pub const HEADER_ADAPTER_DIGEST: &str = "x-devworks-adapter-digest";
pub const HEADER_ADAPTER_ROUTE_DIGEST: &str = "x-devworks-adapter-route-digest";
pub const HEADER_BASE_CONFIG_SHA256: &str = "x-devworks-base-config-sha256";
pub const HEADER_BUILD_TIER: &str = "x-devworks-build-tier";
pub const HEADER_RUNTIME_TAG: &str = "x-devworks-runtime-tag";
pub const HEADER_BACKEND: &str = "x-devworks-backend";

pub const ROUTE_MODE_BASE: &str = "base";
pub const ROUTE_MODE_QUALIFIED_ADAPTER: &str = "qualified-adapter";

// ---------------------------------------------------------------------------
// On-disk artifact verification (reused on eviction reload and restart)
// ---------------------------------------------------------------------------

/// Live observed digests measured from the locally installed base snapshot and PEFT adapter dir.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedAdapterArtifacts {
    pub adapter_digest: String,
    pub base_config_sha256: String,
}

/// Host artifact verifier invoked on cold mount, reload after eviction, and restart restoration.
pub trait AdapterArtifactVerifier: Send + Sync {
    fn verify_artifacts(
        &self,
        record: &QualifiedAdapterRouteRecord,
    ) -> Result<ObservedAdapterArtifacts, QualifiedAdapterError>;

    /// Return the on-disk [`devworks_core::providers::local::AdapterLoadTarget`] needed by an
    /// embedded local runtime (`EndpointProfile::EmbeddedLocal`) to mount this exact adapter.
    fn adapter_load_target(
        &self,
        _record: &QualifiedAdapterRouteRecord,
    ) -> Option<devworks_core::providers::local::AdapterLoadTarget> {
        None
    }
}

/// Filesystem paths for one installed qualified adapter and its pinned base snapshot `config.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledAdapterPaths {
    pub base_config_path: PathBuf,
    pub peft_dir: PathBuf,
}

/// Managed profile directories where DevWorks stores verified local base snapshots
/// (`<snapshots_root>/<base_snapshot_id>/config.json`) and installed PEFT adapters
/// (`<adapters_root>/<route_model_id>/`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedLocalArtifactRoots {
    pub snapshots_root: PathBuf,
    pub adapters_root: PathBuf,
}

impl ManagedLocalArtifactRoots {
    /// Derive the exact managed paths for an admitted `EmbeddedLocal` qualified adapter route.
    /// Requires both `base_route_model_id` and `route_model_id` to be 64-character lowercase hex
    /// SHA-256 digests so path traversal outside the managed roots is structurally impossible.
    pub fn paths_for_record(
        &self,
        record: &QualifiedAdapterRouteRecord,
    ) -> Option<InstalledAdapterPaths> {
        if !is_sha256_hex(record.base_route_model_id.as_str())
            || !is_sha256_hex(record.route_model_id.as_str())
        {
            return None;
        }
        Some(InstalledAdapterPaths {
            base_config_path: self
                .snapshots_root
                .join(record.base_route_model_id.as_str())
                .join("config.json"),
            peft_dir: self.adapters_root.join(record.route_model_id.as_str()),
        })
    }
}

/// Real filesystem verifier that hashes the installed base `config.json` and pure PEFT 0.22
/// directory (`adapter_config.json` + `adapter_model.safetensors` ONLY), rejecting symlinks,
/// parent traversal (`..`), and stray files.
#[derive(Default)]
pub struct FsAdapterArtifactVerifier {
    routes: Mutex<BTreeMap<String, InstalledAdapterPaths>>,
    managed_roots: Option<ManagedLocalArtifactRoots>,
}

impl FsAdapterArtifactVerifier {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Construct a verifier backed by DevWorks' managed snapshot and adapter directories so
    /// already-admitted `EmbeddedLocal` adapter routes can be restored across process restarts.
    pub fn with_managed_roots(snapshots_root: PathBuf, adapters_root: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            routes: Mutex::new(BTreeMap::new()),
            managed_roots: Some(ManagedLocalArtifactRoots {
                snapshots_root,
                adapters_root,
            }),
        })
    }

    pub fn register(&self, route_model_id: &Id, paths: InstalledAdapterPaths) {
        self.routes
            .locked()
            .insert(route_model_id.as_str().to_owned(), paths);
    }

    pub fn unregister(&self, route_model_id: &Id) {
        self.routes.locked().remove(route_model_id.as_str());
    }

    pub fn is_registered(&self, route_model_id: &Id) -> bool {
        self.routes.locked().contains_key(route_model_id.as_str())
    }

    /// Restore verified installed-path registrations for every enabled, durably admitted
    /// `EmbeddedLocal` qualified adapter route currently persisted in `store`.
    ///
    /// Only routes whose on-disk base `config.json` and pure PEFT directory pass full symlink,
    /// layout, and SHA-256 verification against the durable `QualifiedAdapterRouteRecord` are
    /// registered; missing or tampered routes are left unregistered (fail-closed).
    pub fn restore_installed_routes(
        &self,
        store: &dyn ApplicationStore,
    ) -> Result<usize, StorageError> {
        let Some(roots) = &self.managed_roots else {
            return Ok(0);
        };
        let candidates = read_snapshot(store, &ReadOptions::default(), |read| {
            let mut out = Vec::new();
            let mut after: Option<(i64, String)> = None;
            loop {
                let cursor = after.as_ref().map(|(pos, id)| (*pos, id.as_str()));
                let page = read.router().route_models(cursor, 500)?;
                let full = page.len() == 500;
                if let Some(last) = page.last() {
                    after = Some((last.position, last.id.as_str().to_owned()));
                }
                for row in page {
                    if !row.enabled
                        || row.endpoint_profile != QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                        || !is_qualified_adapter_upstream(&row.upstream_model_id)
                    {
                        continue;
                    }
                    let conn = row
                        .connection_id
                        .as_ref()
                        .map(|id| read.router().connection(id))
                        .transpose()?
                        .flatten();
                    if let Ok(Some(record)) =
                        verify_catalog_adapter_eligibility(&row, conn.as_ref(), read.history())
                    {
                        out.push(record);
                    }
                }
                if !full {
                    break;
                }
            }
            Ok(out)
        })?;

        let mut restored = 0;
        for record in candidates {
            let Some(paths) = roots.paths_for_record(&record) else {
                continue;
            };
            if let Ok(observed) = Self::measure_paths(&paths)
                && observed.adapter_digest == record.adapter_digest
                && observed.base_config_sha256 == record.base_model.config_sha256
            {
                self.register(&record.route_model_id, paths);
                restored += 1;
            }
        }
        Ok(restored)
    }

    fn resolve_paths(&self, record: &QualifiedAdapterRouteRecord) -> Option<InstalledAdapterPaths> {
        if let Some(paths) = self
            .routes
            .locked()
            .get(record.route_model_id.as_str())
            .cloned()
        {
            return Some(paths);
        }
        self.managed_roots
            .as_ref()
            .and_then(|roots| roots.paths_for_record(record))
    }

    /// Measure `(adapter_digest, base_config_sha256)` directly from disk without trusting any
    /// cached metadata. Rejects `..`, leaf and ancestor symlinks, special files, oversized JSON
    /// configs, and stray files in the PEFT directory, and streams `adapter_model.safetensors` in
    /// bounded 64 KiB chunks.
    pub fn measure_paths(
        paths: &InstalledAdapterPaths,
    ) -> Result<ObservedAdapterArtifacts, QualifiedAdapterError> {
        let base_config_bytes = read_bounded_regular_no_symlink(
            &paths.base_config_path,
            "base_config_path",
            MAX_CONFIG_JSON_BYTES,
        )?;
        let base_config_sha256 = sha256_hex(&base_config_bytes);

        reject_unsafe_path_and_ancestor_symlinks(&paths.peft_dir, "peft_dir")?;
        let peft_meta = fs::symlink_metadata(&paths.peft_dir).map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot stat PEFT adapter directory `{}`: {e}",
                paths.peft_dir.display()
            ))
        })?;
        if peft_meta.file_type().is_symlink() || !peft_meta.file_type().is_dir() {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "PEFT adapter path `{}` must be a regular directory (symlinks forbidden)",
                paths.peft_dir.display()
            )));
        }

        let mut seen = BTreeSet::new();
        for entry in fs::read_dir(&paths.peft_dir).map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot read PEFT adapter directory `{}`: {e}",
                paths.peft_dir.display()
            ))
        })? {
            let entry = entry.map_err(|e| {
                QualifiedAdapterError::IntegrityViolation(format!(
                    "cannot iterate PEFT adapter directory `{}`: {e}",
                    paths.peft_dir.display()
                ))
            })?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                QualifiedAdapterError::IntegrityViolation(format!(
                    "cannot stat PEFT entry `{}`: {e}",
                    path.display()
                ))
            })?;
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(QualifiedAdapterError::IntegrityViolation(format!(
                    "PEFT entry `{}` must be a regular non-symlink file",
                    path.display()
                )));
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name != PEFT_ADAPTER_CONFIG_FILENAME && name != PEFT_ADAPTER_WEIGHTS_FILENAME {
                return Err(QualifiedAdapterError::IntegrityViolation(format!(
                    "unexpected file `{name}` in pure PEFT adapter directory"
                )));
            }
            seen.insert(name);
        }
        if !seen.contains(PEFT_ADAPTER_CONFIG_FILENAME)
            || !seen.contains(PEFT_ADAPTER_WEIGHTS_FILENAME)
        {
            return Err(QualifiedAdapterError::IntegrityViolation(
                "PEFT adapter directory is missing adapter_config.json or adapter_model.safetensors"
                    .into(),
            ));
        }

        let config_bytes = read_bounded_regular_no_symlink(
            &paths.peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME),
            PEFT_ADAPTER_CONFIG_FILENAME,
            MAX_CONFIG_JSON_BYTES,
        )?;
        let config_sha256 = sha256_hex(&config_bytes);
        let weights_sha256 = stream_sha256_regular_no_symlink(
            &paths.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            PEFT_ADAPTER_WEIGHTS_FILENAME,
        )?;
        let adapter_digest = canonical_adapter_digest(&config_sha256, &weights_sha256);

        Ok(ObservedAdapterArtifacts {
            adapter_digest,
            base_config_sha256,
        })
    }
}

impl AdapterArtifactVerifier for FsAdapterArtifactVerifier {
    fn verify_artifacts(
        &self,
        record: &QualifiedAdapterRouteRecord,
    ) -> Result<ObservedAdapterArtifacts, QualifiedAdapterError> {
        let paths = self.resolve_paths(record).ok_or_else(|| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "no local adapter artifacts registered for route `{}`",
                record.route_model_id.as_str()
            ))
        })?;
        Self::measure_paths(&paths)
    }

    fn adapter_load_target(
        &self,
        record: &QualifiedAdapterRouteRecord,
    ) -> Option<devworks_core::providers::local::AdapterLoadTarget> {
        let paths = self.resolve_paths(record)?;
        Some(devworks_core::providers::local::AdapterLoadTarget {
            peft_dir: paths.peft_dir,
            expected_adapter_digest: record.adapter_digest.clone(),
            expected_base_model: record.base_model.repo_id.clone(),
            expected_base_config_sha256: record.base_model.config_sha256.clone(),
        })
    }
}

fn reject_unsafe_path_and_ancestor_symlinks(
    path: &Path,
    label: &str,
) -> Result<(), QualifiedAdapterError> {
    if path.as_os_str().is_empty() {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "{label} cannot be empty"
        )));
    }
    if path.components().any(|c| {
        matches!(c, Component::ParentDir) || matches!(c, Component::Normal(p) if p == "..")
    }) {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "{label} cannot contain parent-directory traversal (`..`)"
        )));
    }

    let mut cur = PathBuf::new();
    if !path.is_absolute() {
        let cwd = std::env::current_dir().map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot resolve current directory for {label}: {e}"
            ))
        })?;
        for component in cwd.components() {
            match component {
                Component::Prefix(p) => cur.push(p.as_os_str()),
                Component::RootDir => cur.push(Component::RootDir.as_os_str()),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(QualifiedAdapterError::IntegrityViolation(format!(
                        "{label} current directory contains parent traversal"
                    )));
                }
                Component::Normal(part) => {
                    cur.push(part);
                    let meta = fs::symlink_metadata(&cur).map_err(|e| {
                        QualifiedAdapterError::IntegrityViolation(format!(
                            "cannot stat ancestor `{}` for {label}: {e}",
                            cur.display()
                        ))
                    })?;
                    if meta.file_type().is_symlink() {
                        return Err(QualifiedAdapterError::IntegrityViolation(format!(
                            "{label} cannot traverse ancestor symlink `{}`",
                            cur.display()
                        )));
                    }
                }
            }
        }
    }

    for component in path.components() {
        match component {
            Component::Prefix(p) => cur.push(p.as_os_str()),
            Component::RootDir => cur.push(Component::RootDir.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(QualifiedAdapterError::IntegrityViolation(format!(
                    "{label} cannot contain parent-directory traversal (`..`)"
                )));
            }
            Component::Normal(part) => {
                cur.push(part);
                let meta = fs::symlink_metadata(&cur).map_err(|e| {
                    QualifiedAdapterError::IntegrityViolation(format!(
                        "cannot stat `{}` for {label}: {e}",
                        cur.display()
                    ))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(QualifiedAdapterError::IntegrityViolation(format!(
                        "{label} cannot traverse or reference symlink `{}`",
                        cur.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn open_regular_no_symlink(path: &Path, label: &str) -> Result<fs::File, QualifiedAdapterError> {
    reject_unsafe_path_and_ancestor_symlinks(path, label)?;
    let meta = fs::symlink_metadata(path).map_err(|e| {
        QualifiedAdapterError::IntegrityViolation(format!("cannot stat `{}`: {e}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "`{}` must be a regular file (symlinks forbidden)",
            path.display()
        )));
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open a link itself, never its target.
        options.custom_flags(0x0020_0000);
    }
    let file = options.open(path).map_err(|e| {
        QualifiedAdapterError::IntegrityViolation(format!("cannot open `{}`: {e}", path.display()))
    })?;
    // Verify via fstat on the opened file handle that the descriptor is a regular file.
    let opened_meta = file.metadata().map_err(|e| {
        QualifiedAdapterError::IntegrityViolation(format!(
            "cannot fstat opened file `{}`: {e}",
            path.display()
        ))
    })?;
    if !opened_meta.file_type().is_file() {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "opened descriptor for `{}` is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn read_bounded_regular_no_symlink(
    path: &Path,
    label: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, QualifiedAdapterError> {
    let file = open_regular_no_symlink(path, label)?;
    let len = file
        .metadata()
        .map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot fstat `{}`: {e}",
                path.display()
            ))
        })?
        .len();
    if len > max_bytes {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "`{}` exceeds maximum size of {max_bytes} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot read `{}`: {e}",
                path.display()
            ))
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(QualifiedAdapterError::IntegrityViolation(format!(
            "`{}` grew past maximum size of {max_bytes} bytes while reading",
            path.display()
        )));
    }
    Ok(bytes)
}

fn stream_sha256_regular_no_symlink(
    path: &Path,
    label: &str,
) -> Result<String, QualifiedAdapterError> {
    let mut file = open_regular_no_symlink(path, label)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_HASH_CHUNK_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            QualifiedAdapterError::IntegrityViolation(format!(
                "cannot stream `{}`: {e}",
                path.display()
            ))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
}

// ---------------------------------------------------------------------------
// Weight isolation & KV-cache namespace contracts
// ---------------------------------------------------------------------------

/// Configuration of one local base model route tracked by the runtime isolation manager.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BaseRuntimeConfig {
    pub base_route_model_id: Id,
    pub base_model: BaseModelBinding,
    pub runtime_tag: String,
    pub backend: String,
    pub build_tier: BuildQuantizationTier,
    /// Immutable digest identifying the frozen base model weights loaded in memory.
    pub base_weights_digest: String,
}

/// Strict immutable weight binding for one in-flight inference attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "mode",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum WeightBinding {
    BaseOnly {
        base_route_model_id: Id,
        base_model: BaseModelBinding,
        runtime_tag: String,
        backend: String,
        build_tier: BuildQuantizationTier,
        base_weights_digest: String,
    },
    Adapted {
        base_route_model_id: Id,
        base_model: BaseModelBinding,
        runtime_tag: String,
        backend: String,
        build_tier: BuildQuantizationTier,
        base_weights_digest: String,
        route_model_id: Id,
        route_digest: String,
        adapter_id: String,
        adapter_digest: String,
        slot_generation: u64,
    },
}

impl WeightBinding {
    pub fn is_adapted(&self) -> bool {
        matches!(self, Self::Adapted { .. })
    }

    pub fn adapter_digest(&self) -> Option<&str> {
        match self {
            Self::BaseOnly { .. } => None,
            Self::Adapted { adapter_digest, .. } => Some(adapter_digest.as_str()),
        }
    }
}

/// Discriminator inside [`KvCacheKey`] guaranteeing base and adapted KV caches are disjoint.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum KvRouteKind {
    Base,
    Adapter {
        adapter_digest: String,
        route_digest: String,
    },
}

/// Exact KV-cache isolation key for one inference attempt.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KvCacheKey {
    pub session_key: String,
    pub context_epoch: i64,
    pub route_kind: KvRouteKind,
    pub base_config_sha256: String,
    pub runtime_tag: String,
    pub backend: String,
    pub build_tier: BuildQuantizationTier,
}

impl KvCacheKey {
    /// Deterministic RFC 8785 (JCS) SHA-256 hex digest identifying this isolated KV namespace.
    pub fn namespace_digest(&self) -> String {
        let val = serde_json::to_value(self).expect("KvCacheKey is serializable");
        canonical_digest(&val).expect("KvCacheKey canonical JSON succeeds")
    }
}

/// One isolated KV-cache entry stored for a specific `(namespace_digest, prefix_digest)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KvCacheEntry {
    pub namespace_digest: String,
    pub weight_binding: WeightBinding,
    pub prefix_digest: String,
    pub token_count: u32,
    pub opaque_state_tag: String,
}

/// Diagnostic snapshot of live isolation, resident adapters, and eviction/reload counters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeIsolationSnapshot {
    pub resident_adapter_routes: Vec<Id>,
    pub in_flight_base: usize,
    pub in_flight_adapted: usize,
    pub kv_entry_count: usize,
    pub load_count: u64,
    pub reload_count: u64,
    pub eviction_count: u64,
    pub active_attempt_bindings: BTreeMap<String, WeightBinding>,
}

// ---------------------------------------------------------------------------
// Local runtime adapter manager & RAII dispatch leases
// ---------------------------------------------------------------------------

struct ResidentAdapterSlot {
    record: QualifiedAdapterRouteRecord,
    generation: u64,
    active_leases: usize,
    evict_pending: bool,
    last_used_seq: u64,
}

struct ManagerState {
    max_resident_adapters: usize,
    base_routes: BTreeMap<String, BaseRuntimeConfig>,
    resident_adapters: BTreeMap<String, ResidentAdapterSlot>,
    /// Evicted/superseded slots that still have active in-flight leases, keyed by
    /// `(route_model_id, slot_generation)`. Keeping draining generations separate ensures
    /// deferred teardown of generation N can never decrement or clobber generation N+1.
    draining_adapters: BTreeMap<(String, u64), ResidentAdapterSlot>,
    /// Tracks adapters previously loaded at least once so subsequent loads count as reloads.
    ever_loaded_adapters: BTreeSet<String>,
    /// Active in-flight attempt leases keyed by `attempt_id`.
    in_flight: BTreeMap<String, (WeightBinding, String)>,
    /// Isolated KV cache keyed by `(namespace_digest, prefix_digest)`.
    kv_cache: BTreeMap<(String, String), KvCacheEntry>,
    next_generation: u64,
    next_use_seq: u64,
    load_count: u64,
    reload_count: u64,
    eviction_count: u64,
}

/// RAII lease representing one in-flight base or adapted request executing on the local runtime.
/// Dropping the lease releases the in-flight slot and completes any deferred eviction cleanly.
pub struct ActiveDispatchLease {
    manager: Arc<AdapterRuntimeManager>,
    pub attempt_id: AttemptId,
    pub weight_binding: WeightBinding,
    pub kv_key: KvCacheKey,
    pub kv_namespace_digest: String,
    pub wire_headers: Vec<(String, String)>,
    pub local_adapter_target: Option<devworks_core::providers::local::AdapterLoadTarget>,
    released: bool,
}

impl std::fmt::Debug for ActiveDispatchLease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveDispatchLease")
            .field("attempt_id", &self.attempt_id)
            .field("weight_binding", &self.weight_binding)
            .field("kv_namespace_digest", &self.kv_namespace_digest)
            .finish()
    }
}

impl Drop for ActiveDispatchLease {
    fn drop(&mut self) {
        if !self.released {
            self.released = true;
            self.manager
                .release_lease(&self.attempt_id, &self.weight_binding);
        }
    }
}

/// Local serving runtime adapter manager enforcing weight isolation, KV-cache separation,
/// live installed-build verification (`DW-472`), LRU/explicit eviction, and fail-closed reload
/// & restart re-verification (AC3).
pub struct AdapterRuntimeManager {
    installed_build: InstalledBuildIdentity,
    verifier: Arc<dyn AdapterArtifactVerifier>,
    state: Mutex<ManagerState>,
}

impl AdapterRuntimeManager {
    pub fn new(
        max_resident_adapters: usize,
        installed_build: InstalledBuildIdentity,
        verifier: Arc<dyn AdapterArtifactVerifier>,
    ) -> Arc<Self> {
        Arc::new(Self {
            installed_build,
            verifier,
            state: Mutex::new(ManagerState {
                max_resident_adapters: max_resident_adapters.max(1),
                base_routes: BTreeMap::new(),
                resident_adapters: BTreeMap::new(),
                draining_adapters: BTreeMap::new(),
                ever_loaded_adapters: BTreeSet::new(),
                in_flight: BTreeMap::new(),
                kv_cache: BTreeMap::new(),
                next_generation: 1,
                next_use_seq: 1,
                load_count: 0,
                reload_count: 0,
                eviction_count: 0,
            }),
        })
    }

    /// Live installed native host/runtime build identity verified on reload, restart, and dispatch.
    pub fn installed_build(&self) -> &InstalledBuildIdentity {
        &self.installed_build
    }

    /// Register a local base model route served by this runtime instance.
    pub fn register_base_route(&self, config: BaseRuntimeConfig) {
        self.state
            .locked()
            .base_routes
            .insert(config.base_route_model_id.as_str().to_owned(), config);
    }

    /// Number of evicted/superseded adapter generations currently draining in-flight leases.
    pub fn draining_slot_count(&self) -> usize {
        self.state.locked().draining_adapters.len()
    }

    /// Current `(slot_generation, active_leases)` for a resident adapter route, if loaded.
    pub fn resident_slot_info(&self, route_model_id: &Id) -> Option<(u64, usize)> {
        self.state
            .locked()
            .resident_adapters
            .get(route_model_id.as_str())
            .map(|slot| (slot.generation, slot.active_leases))
    }

    /// Acquire a `BaseOnly` execution lease for a base model request. Returns `Ok(None)` when
    /// `base_route_model_id` is not a local base route managed by this runtime.
    pub fn prepare_base_dispatch(
        self: &Arc<Self>,
        attempt_id: &AttemptId,
        base_route_model_id: &Id,
        session_key: &str,
        context_epoch: i64,
    ) -> Result<Option<ActiveDispatchLease>, StorageError> {
        let mut st = self.state.locked();
        let Some(cfg) = st.base_routes.get(base_route_model_id.as_str()).cloned() else {
            return Ok(None);
        };
        let weight_binding = WeightBinding::BaseOnly {
            base_route_model_id: cfg.base_route_model_id.clone(),
            base_model: cfg.base_model.clone(),
            runtime_tag: cfg.runtime_tag.clone(),
            backend: cfg.backend.clone(),
            build_tier: cfg.build_tier,
            base_weights_digest: cfg.base_weights_digest.clone(),
        };
        let kv_key = KvCacheKey {
            session_key: session_key.to_owned(),
            context_epoch,
            route_kind: KvRouteKind::Base,
            base_config_sha256: cfg.base_model.config_sha256.clone(),
            runtime_tag: cfg.runtime_tag.clone(),
            backend: cfg.backend.clone(),
            build_tier: cfg.build_tier,
        };
        let kv_namespace_digest = kv_key.namespace_digest();
        st.in_flight.insert(
            attempt_id.0.as_str().to_owned(),
            (weight_binding.clone(), kv_namespace_digest.clone()),
        );
        // Base requests MUST NEVER carry adapter headers.
        let wire_headers = vec![
            (HEADER_ROUTE_MODE.to_owned(), ROUTE_MODE_BASE.to_owned()),
            (HEADER_KV_NAMESPACE.to_owned(), kv_namespace_digest.clone()),
            (
                HEADER_ATTEMPT_ID.to_owned(),
                attempt_id.0.as_str().to_owned(),
            ),
        ];
        Ok(Some(ActiveDispatchLease {
            manager: self.clone(),
            attempt_id: attempt_id.clone(),
            weight_binding,
            kv_key,
            kv_namespace_digest,
            wire_headers,
            local_adapter_target: None,
            released: false,
        }))
    }

    /// Acquire an isolated `Adapted` execution lease for a qualified adapter route, reloading and
    /// re-verifying durable qualification, live installed-build identity (`DW-472`), registered
    /// base runtime compatibility, and on-disk digests after eviction or process restart.
    pub fn prepare_adapted_dispatch(
        self: &Arc<Self>,
        store: &dyn ApplicationStore,
        attempt_id: &AttemptId,
        route_model_id: &Id,
        session_key: &str,
        context_epoch: i64,
    ) -> Result<ActiveDispatchLease, StorageError> {
        // 1. Always verify durable router admission, LocalFree status, and live installed build.
        let record = read_snapshot(store, &ReadOptions::default(), |read| {
            let model = read
                .router()
                .route_model(route_model_id)?
                .ok_or(StorageError::ScopeDenied)?;
            if !model.enabled {
                return Err(StorageError::ScopeDenied);
            }
            let conn = model
                .connection_id
                .as_ref()
                .map(|id| read.router().connection(id))
                .transpose()?
                .flatten();
            match verify_catalog_adapter_eligibility(&model, conn.as_ref(), read.history()) {
                Ok(Some(record)) => Ok(record),
                Ok(None) => Err(StorageError::ScopeDenied),
                Err(code) => Err(StorageError::InvalidRecord(code.into())),
            }
        })?;
        self.installed_build
            .verify_record(&record)
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

        // 2. Fast path: atomically reuse an un-evicted matching resident slot under lock so no
        //    TOCTOU race with concurrent `evict_adapter` is possible.
        let fast_local_target = self.verifier.adapter_load_target(&record);
        {
            let mut st = self.state.locked();
            let resident_matches = st
                .resident_adapters
                .get(route_model_id.as_str())
                .is_some_and(|slot| {
                    !slot.evict_pending
                        && slot.record.route_digest == record.route_digest
                        && slot.record.adapter_digest == record.adapter_digest
                });
            if resident_matches {
                verify_base_runtime_compat(&st.base_routes, &record)
                    .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
                let use_seq = st.next_use_seq;
                st.next_use_seq += 1;
                if let Some(slot) = st.resident_adapters.get_mut(route_model_id.as_str()) {
                    slot.active_leases += 1;
                    slot.last_used_seq = use_seq;
                    let slot_generation = slot.generation;
                    let verified_record = slot.record.clone();
                    return Ok(self.finish_adapted_lease(
                        &mut st,
                        attempt_id,
                        &verified_record,
                        slot_generation,
                        session_key,
                        context_epoch,
                        fast_local_target,
                    ));
                }
            }
        }

        // 3. Slow path (cold start, eviction reload, or restart): re-verify live on-disk artifacts,
        //    live installed-build identity, and durable qualification BEFORE mounting any weights.
        let observed = self
            .verifier
            .verify_artifacts(&record)
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
        let verified_record = read_snapshot(store, &ReadOptions::default(), |read| {
            reverify_qualified_adapter_for_reload(
                read.history(),
                read.router(),
                route_model_id,
                &observed.adapter_digest,
                &observed.base_config_sha256,
                &self.installed_build,
            )
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))
        })?;
        let local_target = self.verifier.adapter_load_target(&verified_record);

        // 4. Mount (or reuse if another thread concurrently loaded the exact same verified route)
        //    under lock, enforcing registered base runtime compatibility and LRU eviction.
        let mut st = self.state.locked();
        verify_base_runtime_compat(&st.base_routes, &verified_record)
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

        let use_seq = st.next_use_seq;
        st.next_use_seq += 1;

        let slot_generation = if let Some(slot) = st
            .resident_adapters
            .get_mut(route_model_id.as_str())
            .filter(|slot| {
                !slot.evict_pending
                    && slot.record.route_digest == verified_record.route_digest
                    && slot.record.adapter_digest == verified_record.adapter_digest
            }) {
            slot.active_leases += 1;
            slot.last_used_seq = use_seq;
            slot.generation
        } else {
            // If an older generation or different digest occupies this key, demote it cleanly
            // without clobbering any active in-flight leases.
            demote_existing_resident_slot(&mut st, route_model_id.as_str());
            if !evict_lru_idle_if_at_capacity(&mut st, route_model_id.as_str()) {
                return Err(StorageError::InvalidRecord(
                    QualifiedAdapterError::IntegrityViolation(format!(
                        "cannot dispatch route `{}`: resident adapter capacity ({}) is full with active leases",
                        route_model_id.as_str(),
                        st.max_resident_adapters
                    ))
                    .to_string(),
                ));
            }

            let generation = st.next_generation;
            st.next_generation += 1;
            let is_reload = !st
                .ever_loaded_adapters
                .insert(route_model_id.as_str().to_owned());
            st.load_count += 1;
            if is_reload {
                st.reload_count += 1;
            }
            st.resident_adapters.insert(
                route_model_id.as_str().to_owned(),
                ResidentAdapterSlot {
                    record: verified_record.clone(),
                    generation,
                    active_leases: 1,
                    evict_pending: false,
                    last_used_seq: use_seq,
                },
            );
            generation
        };

        Ok(self.finish_adapted_lease(
            &mut st,
            attempt_id,
            &verified_record,
            slot_generation,
            session_key,
            context_epoch,
            local_target,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_adapted_lease(
        self: &Arc<Self>,
        st: &mut ManagerState,
        attempt_id: &AttemptId,
        verified_record: &QualifiedAdapterRouteRecord,
        slot_generation: u64,
        session_key: &str,
        context_epoch: i64,
        local_adapter_target: Option<devworks_core::providers::local::AdapterLoadTarget>,
    ) -> ActiveDispatchLease {
        let base_weights_digest = st
            .base_routes
            .get(verified_record.base_route_model_id.as_str())
            .map(|b| b.base_weights_digest.clone())
            .unwrap_or_else(|| format!("sha256:{}", verified_record.base_model.config_sha256));

        let weight_binding = WeightBinding::Adapted {
            base_route_model_id: verified_record.base_route_model_id.clone(),
            base_model: verified_record.base_model.clone(),
            runtime_tag: verified_record.runtime_tag.clone(),
            backend: verified_record.backend.clone(),
            build_tier: verified_record.build_tier,
            base_weights_digest,
            route_model_id: verified_record.route_model_id.clone(),
            route_digest: verified_record.route_digest.clone(),
            adapter_id: verified_record.adapter_id.clone(),
            adapter_digest: verified_record.adapter_digest.clone(),
            slot_generation,
        };
        let kv_key = KvCacheKey {
            session_key: session_key.to_owned(),
            context_epoch,
            route_kind: KvRouteKind::Adapter {
                adapter_digest: verified_record.adapter_digest.clone(),
                route_digest: verified_record.route_digest.clone(),
            },
            base_config_sha256: verified_record.base_model.config_sha256.clone(),
            runtime_tag: verified_record.runtime_tag.clone(),
            backend: verified_record.backend.clone(),
            build_tier: verified_record.build_tier,
        };
        let kv_namespace_digest = kv_key.namespace_digest();
        st.in_flight.insert(
            attempt_id.0.as_str().to_owned(),
            (weight_binding.clone(), kv_namespace_digest.clone()),
        );
        let wire_headers = vec![
            (
                HEADER_ROUTE_MODE.to_owned(),
                ROUTE_MODE_QUALIFIED_ADAPTER.to_owned(),
            ),
            (HEADER_KV_NAMESPACE.to_owned(), kv_namespace_digest.clone()),
            (
                HEADER_ATTEMPT_ID.to_owned(),
                attempt_id.0.as_str().to_owned(),
            ),
            (
                HEADER_ADAPTER_DIGEST.to_owned(),
                verified_record.adapter_digest.clone(),
            ),
            (
                HEADER_ADAPTER_ROUTE_DIGEST.to_owned(),
                verified_record.route_digest.clone(),
            ),
            (
                HEADER_BASE_CONFIG_SHA256.to_owned(),
                verified_record.base_model.config_sha256.clone(),
            ),
            (
                HEADER_BUILD_TIER.to_owned(),
                verified_record.build_tier.as_str().to_owned(),
            ),
            (
                HEADER_RUNTIME_TAG.to_owned(),
                verified_record.runtime_tag.clone(),
            ),
            (HEADER_BACKEND.to_owned(), verified_record.backend.clone()),
        ];

        ActiveDispatchLease {
            manager: self.clone(),
            attempt_id: attempt_id.clone(),
            weight_binding,
            kv_key,
            kv_namespace_digest,
            wire_headers,
            local_adapter_target,
            released: false,
        }
    }

    /// Evict a resident adapter slot and immediately purge its isolated KV cache.
    /// If leases are still active on this slot, it is moved into the generation-scoped draining
    /// table so deferred teardown completes cleanly without interfering with future reloads.
    /// Base weights and base KV cache are never disturbed.
    pub fn evict_adapter(&self, route_model_id: &Id) -> bool {
        let mut st = self.state.locked();
        let Some(mut slot) = st.resident_adapters.remove(route_model_id.as_str()) else {
            return false;
        };
        let adapter_digest = slot.record.adapter_digest.clone();
        let generation = slot.generation;
        purge_adapter_kv_cache_for_generation(&mut st.kv_cache, &adapter_digest, generation);
        if slot.active_leases == 0 {
            st.eviction_count += 1;
        } else {
            slot.evict_pending = true;
            st.draining_adapters
                .insert((route_model_id.as_str().to_owned(), generation), slot);
        }
        true
    }

    /// Evict all resident adapters (e.g., memory pressure or runtime recycle) without affecting
    /// the base model's weights or KV cache.
    pub fn evict_all_adapters(&self) -> usize {
        let keys: Vec<Id> = self
            .state
            .locked()
            .resident_adapters
            .values()
            .map(|slot| slot.record.route_model_id.clone())
            .collect();
        let mut evicted = 0;
        for id in keys {
            if self.evict_adapter(&id) {
                evicted += 1;
            }
        }
        evicted
    }

    /// Insert a KV-cache entry strictly owned by `lease`'s isolated namespace and weight binding.
    pub fn put_kv_cache(
        &self,
        lease: &ActiveDispatchLease,
        prefix_digest: &str,
        token_count: u32,
        opaque_state_tag: &str,
    ) -> Result<(), StorageError> {
        let mut st = self.state.locked();
        if !st.in_flight.contains_key(lease.attempt_id.0.as_str()) {
            return Err(StorageError::ScopeDenied);
        }
        let key = (lease.kv_namespace_digest.clone(), prefix_digest.to_owned());
        st.kv_cache.insert(
            key,
            KvCacheEntry {
                namespace_digest: lease.kv_namespace_digest.clone(),
                weight_binding: lease.weight_binding.clone(),
                prefix_digest: prefix_digest.to_owned(),
                token_count,
                opaque_state_tag: opaque_state_tag.to_owned(),
            },
        );
        Ok(())
    }

    /// Lookup a KV-cache entry strictly inside `lease`'s own namespace and exact weight binding.
    /// Cross-namespace or base<->adapter KV reuse is structurally impossible.
    pub fn lookup_kv_cache(
        &self,
        lease: &ActiveDispatchLease,
        prefix_digest: &str,
    ) -> Option<KvCacheEntry> {
        let st = self.state.locked();
        let key = (lease.kv_namespace_digest.clone(), prefix_digest.to_owned());
        st.kv_cache.get(&key).and_then(|entry| {
            (entry.namespace_digest == lease.kv_namespace_digest
                && entry.weight_binding == lease.weight_binding)
                .then(|| entry.clone())
        })
    }

    /// Explicitly verify on restart that a previously persisted durable adapter route can be
    /// restored cleanly and passes live installed-build (`DW-472`), artifact integrity, base
    /// runtime compatibility, and qualification verification. Never clobbers an active slot
    /// (`active_leases > 0`) and enforces `max_resident_adapters` consistently.
    pub fn restore_after_restart(
        &self,
        store: &dyn ApplicationStore,
        route_model_id: &Id,
    ) -> Result<QualifiedAdapterRouteRecord, QualifiedAdapterError> {
        let record = read_snapshot(store, &ReadOptions::default(), |read| {
            match load_qualified_adapter_state(read.history(), route_model_id)? {
                devworks_core::services::router::qualified_adapter::StoredQualifiedAdapterState::Active { record, .. } => Ok(Some(record)),
                _ => Ok(None),
            }
        })
        .map_err(|e| QualifiedAdapterError::Storage(e.to_string()))?
        .ok_or_else(|| QualifiedAdapterError::Unavailable {
            reasons: vec![AdapterUnavailabilityReason::AdapterRouteDisabledOrRevoked],
            block_codes: vec![
                devworks_core::services::router::qualified_adapter::ADAPTER_ROUTE_DISABLED,
            ],
            audit_digest: None,
        })?;

        self.installed_build.verify_record(&record)?;
        let observed = self.verifier.verify_artifacts(&record)?;
        let verified = read_snapshot(store, &ReadOptions::default(), |read| {
            Ok(reverify_qualified_adapter_for_reload(
                read.history(),
                read.router(),
                route_model_id,
                &observed.adapter_digest,
                &observed.base_config_sha256,
                &self.installed_build,
            ))
        })
        .map_err(|e| QualifiedAdapterError::Storage(e.to_string()))??;

        let mut st = self.state.locked();
        verify_base_runtime_compat(&st.base_routes, &verified)?;

        let use_seq = st.next_use_seq;
        st.next_use_seq += 1;

        if let Some(existing) = st.resident_adapters.get_mut(route_model_id.as_str()) {
            if existing.active_leases > 0 {
                if !existing.evict_pending
                    && existing.record.route_digest == verified.route_digest
                    && existing.record.adapter_digest == verified.adapter_digest
                {
                    existing.last_used_seq = use_seq;
                    return Ok(verified);
                }
                return Err(QualifiedAdapterError::IntegrityViolation(format!(
                    "cannot restore route `{}` while {} active lease(s) remain in flight",
                    route_model_id.as_str(),
                    existing.active_leases
                )));
            }
            if let Some(removed) = st.resident_adapters.remove(route_model_id.as_str()) {
                purge_adapter_kv_cache_for_generation(
                    &mut st.kv_cache,
                    &removed.record.adapter_digest,
                    removed.generation,
                );
            }
        } else if !evict_lru_idle_if_at_capacity(&mut st, route_model_id.as_str()) {
            return Err(QualifiedAdapterError::IntegrityViolation(format!(
                "cannot restore route `{}`: resident adapter capacity ({}) is full with active leases",
                route_model_id.as_str(),
                st.max_resident_adapters
            )));
        }

        let generation = st.next_generation;
        st.next_generation += 1;
        let is_reload = !st
            .ever_loaded_adapters
            .insert(route_model_id.as_str().to_owned());
        st.load_count += 1;
        if is_reload {
            st.reload_count += 1;
        }
        st.resident_adapters.insert(
            route_model_id.as_str().to_owned(),
            ResidentAdapterSlot {
                record: verified.clone(),
                generation,
                active_leases: 0,
                evict_pending: false,
                last_used_seq: use_seq,
            },
        );
        Ok(verified)
    }

    pub fn snapshot(&self) -> RuntimeIsolationSnapshot {
        let st = self.state.locked();
        let mut in_flight_base = 0;
        let mut in_flight_adapted = 0;
        let mut active_attempt_bindings = BTreeMap::new();
        for (attempt, (binding, _)) in &st.in_flight {
            if binding.is_adapted() {
                in_flight_adapted += 1;
            } else {
                in_flight_base += 1;
            }
            active_attempt_bindings.insert(attempt.clone(), binding.clone());
        }
        RuntimeIsolationSnapshot {
            resident_adapter_routes: st
                .resident_adapters
                .values()
                .filter(|slot| !slot.evict_pending)
                .map(|slot| slot.record.route_model_id.clone())
                .collect(),
            in_flight_base,
            in_flight_adapted,
            kv_entry_count: st.kv_cache.len(),
            load_count: st.load_count,
            reload_count: st.reload_count,
            eviction_count: st.eviction_count,
            active_attempt_bindings,
        }
    }

    fn release_lease(&self, attempt_id: &AttemptId, weight_binding: &WeightBinding) {
        let mut st = self.state.locked();
        st.in_flight.remove(attempt_id.0.as_str());
        if let WeightBinding::Adapted {
            route_model_id,
            slot_generation,
            ..
        } = weight_binding
        {
            let draining_key = (route_model_id.as_str().to_owned(), *slot_generation);
            let mut remove_draining = false;
            if let Some(slot) = st.draining_adapters.get_mut(&draining_key) {
                slot.active_leases = slot.active_leases.saturating_sub(1);
                if slot.active_leases == 0 {
                    remove_draining = true;
                }
                if remove_draining && let Some(removed) = st.draining_adapters.remove(&draining_key)
                {
                    st.eviction_count += 1;
                    purge_adapter_kv_cache_for_generation(
                        &mut st.kv_cache,
                        &removed.record.adapter_digest,
                        *slot_generation,
                    );
                }
                return;
            }

            let mut remove_resident = false;
            if let Some(slot) = st.resident_adapters.get_mut(route_model_id.as_str())
                && slot.generation == *slot_generation
            {
                slot.active_leases = slot.active_leases.saturating_sub(1);
                if slot.evict_pending && slot.active_leases == 0 {
                    remove_resident = true;
                }
            }
            if remove_resident
                && let Some(removed) = st.resident_adapters.remove(route_model_id.as_str())
            {
                st.eviction_count += 1;
                purge_adapter_kv_cache_for_generation(
                    &mut st.kv_cache,
                    &removed.record.adapter_digest,
                    *slot_generation,
                );
            }
        }
    }
}

fn verify_base_runtime_compat(
    base_routes: &BTreeMap<String, BaseRuntimeConfig>,
    record: &QualifiedAdapterRouteRecord,
) -> Result<(), QualifiedAdapterError> {
    let Some(base_cfg) = base_routes.get(record.base_route_model_id.as_str()) else {
        return Ok(());
    };
    let mut reasons = Vec::new();
    if base_cfg.base_model != record.base_model {
        reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
            field: "base_runtime.base_model".into(),
        });
    }
    if base_cfg.runtime_tag != record.runtime_tag {
        reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
            field: "base_runtime.runtime_tag".into(),
        });
    }
    if base_cfg.backend != record.backend {
        reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
            field: "base_runtime.backend".into(),
        });
    }
    if base_cfg.build_tier != record.build_tier {
        reasons.push(AdapterUnavailabilityReason::InstalledBuildMismatch {
            field: "base_runtime.build_tier".into(),
        });
    }
    if !reasons.is_empty() {
        return Err(QualifiedAdapterError::Unavailable {
            reasons,
            block_codes: vec![ADAPTER_INSTALLED_BUILD_MISMATCH],
            audit_digest: None,
        });
    }
    Ok(())
}

fn demote_existing_resident_slot(st: &mut ManagerState, route_key: &str) {
    if let Some(mut old) = st.resident_adapters.remove(route_key) {
        purge_adapter_kv_cache_for_generation(
            &mut st.kv_cache,
            &old.record.adapter_digest,
            old.generation,
        );
        if old.active_leases > 0 {
            old.evict_pending = true;
            st.draining_adapters
                .insert((route_key.to_owned(), old.generation), old);
        } else {
            st.eviction_count += 1;
        }
    }
}

fn evict_lru_idle_if_at_capacity(st: &mut ManagerState, incoming_route_key: &str) -> bool {
    if st.resident_adapters.contains_key(incoming_route_key)
        || st.resident_adapters.len() < st.max_resident_adapters
    {
        return true;
    }
    let victim = st
        .resident_adapters
        .iter()
        .filter(|(_, slot)| slot.active_leases == 0)
        .min_by_key(|(_, slot)| slot.last_used_seq)
        .map(|(k, _)| k.clone());
    if let Some(victim_key) = victim
        && let Some(removed) = st.resident_adapters.remove(&victim_key)
    {
        purge_adapter_kv_cache_for_generation(
            &mut st.kv_cache,
            &removed.record.adapter_digest,
            removed.generation,
        );
        st.eviction_count += 1;
        true
    } else {
        false
    }
}

fn purge_adapter_kv_cache_for_generation(
    kv_cache: &mut BTreeMap<(String, String), KvCacheEntry>,
    adapter_digest: &str,
    slot_generation: u64,
) {
    kv_cache.retain(|_, entry| {
        !matches!(
            &entry.weight_binding,
            WeightBinding::Adapted {
                adapter_digest: d,
                slot_generation: g,
                ..
            } if d == adapter_digest && *g == slot_generation
        )
    });
}
