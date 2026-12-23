//! The exact official snapshots DevWorks offers for explicit acquisition.
//! This catalog reads embedded metadata only, including on builds without an accelerator runtime.
//!
//! The two pinned manifests supply the repository, revision and selected inventory. The two
//! BF16 inventories are each shared across backends. Qwen 4 memory facts come from the unadapted
//! base in each measured release matrix row. Qwen 3.8 capability facts come from the pinned
//! parent's frozen config and template plus the MLX and Candle descriptors in the pinned runtime.
//! The Qwen 3.8 MLX probe reports GB to three decimal places; the catalog uses that precision.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::OnceLock;

use devworks_core::fingerprint::{is_lower_hex, is_sha256_hex};
use devworks_core::framing;
use devworks_core::protocol::records::EffortName;
use devworks_core::services::evals::sealed_comparison::{
    BaseModelBinding, BaseModelFamily, BuildQuantizationTier,
};
use devworks_core::services::router::qualified_adapter::InstalledBuildIdentity;
use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const RUNTIME_TAG: &str = "candidate-bc04278b1d3d";
pub const RUNTIME_COMMIT: &str = "bc04278b1d3d720b3d4aa99060ff704a646e08c1";
const MODEL_EVIDENCE_TAG: &str = "runtime-2026.12.0";
const MODEL_EVIDENCE_COMMIT: &str = "d8c63bc1c47a01dd8ca035d9b72250de6ef4b7ba";
const DATA: &str = include_str!("official_snapshots.json");

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    Mlx,
    Candle,
}

impl Backend {
    /// Maps the current compilation target to its qualified backend.
    /// Actual runtime and accelerator availability are checked separately.
    pub const fn for_current_target() -> Option<Self> {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::Mlx)
        } else if cfg!(all(
            target_os = "windows",
            target_arch = "x86_64",
            target_env = "msvc"
        )) {
            Some(Self::Candle)
        } else {
            None
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mlx => "mlx",
            Self::Candle => "candle",
        }
    }

    /// Canonical qualified platform identifier for `DW-472` / `DW-478` installed-build receipts.
    pub const fn platform(self) -> &'static str {
        match self {
            Self::Mlx => "macos-arm64",
            Self::Candle => "windows-x86_64",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum Model {
    Qwen4,
    Qwen38,
}

impl Model {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Qwen4 => "Qwen4-35B-A3B",
            Self::Qwen38 => "Qwen3.8-27B",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Qwen4 => "qwen4",
            Self::Qwen38 => "qwen38",
        }
    }

    pub const fn base_family(self) -> BaseModelFamily {
        match self {
            Self::Qwen4 => BaseModelFamily::Qwen4Moe,
            Self::Qwen38 => BaseModelFamily::Qwen38Dense,
        }
    }

    const fn publisher(self) -> (&'static str, &'static str) {
        match self {
            Self::Qwen4 => (
                "Qwen/Qwen4-35B-A3B",
                "849378c8db0d4537b7c6731738147378729d8920",
            ),
            Self::Qwen38 => (
                "Qwen/Qwen3.8-27B",
                "1d4bf0f2ff6012fd82039f2fa52739d0dd7c60c0",
            ),
        }
    }

    pub const fn manifest(self) -> Evidence {
        match self {
            Self::Qwen4 => Evidence {
                source: EvidenceSource::GitCommit(MODEL_EVIDENCE_COMMIT),
                path: "release/qwen4-official-manifest.json",
                sha256: "0fca49385ed766fdd94bd9931a1bed52c2759439d184b1c6d4048f3ca8eca81b",
            },
            Self::Qwen38 => Evidence {
                source: EvidenceSource::GitCommit(MODEL_EVIDENCE_COMMIT),
                path: "release/qwen38-bonsai-artifacts.json",
                sha256: "bb6f9fad8023775686573a70396480bec0d001e88efa96318f74d8265180dbdb",
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Build {
    Q4,
    Q8,
    Bf16,
}

impl Build {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Q4 => "q4",
            Self::Q8 => "q8",
            Self::Bf16 => "bf16",
        }
    }

    pub const fn quantization_tier(self) -> BuildQuantizationTier {
        match self {
            Self::Q4 => BuildQuantizationTier::Q4,
            Self::Q8 => BuildQuantizationTier::Q8,
            Self::Bf16 => BuildQuantizationTier::Bf16,
        }
    }
}

/// The repository revision or release holding the frozen model evidence.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceSource {
    GitCommit(&'static str),
    ReleaseTag(&'static str),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Evidence {
    pub source: EvidenceSource,
    pub path: &'static str,
    pub sha256: &'static str,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Revision {
    pub repository: String,
    pub revision: String,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Constraint {
    Json,
    JsonSchema,
}

/// Static native model capabilities available before loading this snapshot.
/// DevWorks advertises only inputs qualified through the product. Runtime strategies and
/// adapter combinations have separate qualifications.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capabilities {
    pub context_tokens: u32,
    pub system_prompt: bool,
    pub image_input: bool,
    pub video_input: bool,
    pub audio_input: bool,
    pub tools: bool,
    pub thinking: bool,
    pub thinking_can_be_disabled: bool,
    pub preserve_thinking: bool,
    pub constraints: Vec<Constraint>,
    /// Explicit efforts in ascending order. Default is the model's template choice.
    pub efforts: Vec<EffortName>,
    pub default_effort: EffortName,
}

impl Capabilities {
    fn valid_for(&self, model: Model) -> bool {
        let (context, effort_profile) = match model {
            Model::Qwen4 => (
                1_048_576,
                matches!(
                    (self.efforts.as_slice(), &self.default_effort),
                    (
                        [EffortName::Low, EffortName::High, EffortName::XHigh],
                        EffortName::High
                    )
                ),
            ),
            Model::Qwen38 => (
                262_144,
                matches!(
                    (self.efforts.as_slice(), &self.default_effort),
                    (
                        [EffortName::Low, EffortName::Medium, EffortName::XHigh],
                        EffortName::XHigh
                    )
                ),
            ),
        };
        self.context_tokens == context
            && effort_profile
            && self.system_prompt
            && self.image_input
            && self.video_input
            && !self.audio_input
            && self.tools
            && self.thinking
            && self.thinking_can_be_disabled
            && self.preserve_thinking
            && self.constraints == [Constraint::Json, Constraint::JsonSchema]
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EstimatedLoadFloor {
    /// Available unified memory on MLX or available host staging memory on Candle.
    pub host_bytes: u64,
    /// Available device memory on Candle.
    pub device_bytes: Option<u64>,
    pub source: MemorySource,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    MlxEmulatedHostConversation,
    CudaGuardedFreeVramConversation,
    MlxResidentConversation,
    CudaResidentConversation,
    MlxLoadFootprint,
    CudaLoadDeviceUsage,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum MemorySource {
    Qwen4Matrix,
    Qwen38Mlx,
    Qwen38Cuda,
}

impl MemorySource {
    pub const fn evidence(self) -> Evidence {
        match self {
            Self::Qwen4Matrix => Evidence {
                source: EvidenceSource::ReleaseTag(MODEL_EVIDENCE_TAG),
                path: "qwen4-lora-matrix.json",
                sha256: "4935851dbc4b635e93105e3927aeb0f7ce6d394350a7e18b4284ee29d0b7d002",
            },
            Self::Qwen38Mlx => Evidence {
                source: EvidenceSource::GitCommit(MODEL_EVIDENCE_COMMIT),
                path: "docs/reference/qwen38/native-memory-admission.md",
                sha256: "e98ddee3840684413fc0d69e2678c32614be756c6a6e6fd959d7fd94f21c7d4e",
            },
            Self::Qwen38Cuda => Evidence {
                source: EvidenceSource::GitCommit(MODEL_EVIDENCE_COMMIT),
                path: "docs/migration/evidence/sc-24140/final/admission/load-residency-qwen38-27b-bf16.json",
                sha256: "096a3be6158a00c721a023f7efd8e0b2115d9d90dfbaf594f40152b82fc50166",
            },
        }
    }
}

/// A measured peak under a particular qualified workload and accounting method.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryQualification {
    pub scope: MemoryScope,
    pub peak_bytes: u64,
    /// Emulated total unified memory on MLX or guarded free VRAM on Candle.
    pub qualified_capacity_bytes: Option<u64>,
    /// Initial memory budget reported to the loader under that scope.
    pub available_at_start_bytes: Option<u64>,
    pub source: MemorySource,
    pub run: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct SnapshotFile {
    /// Exact repository-relative path at the artifact revision, including a tier subfolder.
    pub repository_path: String,
    /// Path beneath the installed snapshot root used for runtime loading.
    pub install_path: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Backend, build, publisher, manifest and every exact file determine the identity.
/// Installation location, availability, capabilities and measurements can change independently.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct SnapshotIdentity(String);

impl SnapshotIdentity {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SnapshotIdentity {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(self.as_str())
    }
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub identity: SnapshotIdentity,
    pub backend: Backend,
    pub model: Model,
    pub build: Build,
    pub artifact: Revision,
    pub publisher_source: Revision,
    pub subfolder: String,
    pub license: String,
    pub files: Vec<SnapshotFile>,
    pub capabilities: Capabilities,
    pub estimated_load_floor: EstimatedLoadFloor,
    pub memory_qualifications: Vec<MemoryQualification>,
    total_bytes: u64,
}

impl Snapshot {
    /// Payload bytes fetched if the complete selected snapshot is downloaded.
    pub fn download_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Logical bytes in the installed files. Filesystem allocation and staging overhead are extra.
    pub fn installed_bytes(&self) -> u64 {
        self.total_bytes
    }

    /// Exact SHA-256 hex digest of this snapshot's pinned `config.json`.
    pub fn config_sha256(&self) -> Option<&str> {
        self.files
            .iter()
            .find(|file| file.install_path == "config.json")
            .map(|file| file.sha256.as_str())
    }

    /// Exact pinned base-model binding for `DW-478` qualified adapter admission and runtime checks.
    pub fn base_model_binding(&self) -> Option<BaseModelBinding> {
        Some(BaseModelBinding {
            family: self.model.base_family(),
            repo_id: self.publisher_source.repository.clone(),
            revision: self.publisher_source.revision.clone(),
            config_sha256: self.config_sha256()?.to_owned(),
        })
    }

    pub const fn license_evidence(&self) -> Evidence {
        match self.model {
            Model::Qwen4 => self.model.manifest(),
            Model::Qwen38 => Evidence {
                source: EvidenceSource::GitCommit(MODEL_EVIDENCE_COMMIT),
                path: "release/model-weight-licenses-qwen38-lora.json",
                sha256: "e9b9c5e312498ad7fba6c7f403e40d86ac70d10dec246f7cd3ff8d3bd5fade5f",
            },
        }
    }
}

#[derive(Clone, Debug)]
pub struct CatalogError(String);

impl fmt::Display for CatalogError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str(&self.0)
    }
}

impl std::error::Error for CatalogError {}

/// Lists Qwen 4 Q4, Q8 and BF16, then Qwen 3.8 BF16 for the chosen backend.
pub fn official_snapshots(backend: Backend) -> Result<&'static [Snapshot], CatalogError> {
    static CATALOG: OnceLock<Result<[Snapshot; 8], CatalogError>> = OnceLock::new();
    let catalog = CATALOG
        .get_or_init(|| parse(DATA))
        .as_ref()
        .map_err(Clone::clone)?;
    Ok(match backend {
        Backend::Mlx => &catalog[..4],
        Backend::Candle => &catalog[4..],
    })
}

/// Deterministic content-addressed live identity of this exact installed native DevWorks/runtime
/// build (`DW-472` / `DW-478`), binding the verified installed executable SHA-256 digest,
/// package version, pinned runtime tag/commit, backend, platform, and official snapshot catalog
/// identities.
///
/// Returns `None` (fail-closed) whenever `installed_binary_digest` is missing or not a valid
/// 64-character lowercase SHA-256 hex digest, ensuring unverified or replaced binaries can never
/// reuse an earlier build's qualification receipt or capability witnesses.
pub fn live_installed_build_identity(
    backend: Backend,
    installed_binary_digest: Option<&str>,
) -> Option<InstalledBuildIdentity> {
    let binary_digest = installed_binary_digest.filter(|digest| is_sha256_hex(digest))?;
    let snapshots = official_snapshots(backend).ok()?;
    let mut digest = Sha256::new();
    digest.update(b"DevWorks installed build identity v2\0");
    fn field(digest: &mut Sha256, value: &str) {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value.as_bytes());
    }
    field(&mut digest, binary_digest);
    field(&mut digest, env!("CARGO_PKG_VERSION"));
    field(&mut digest, RUNTIME_TAG);
    field(&mut digest, RUNTIME_COMMIT);
    field(&mut digest, backend.as_str());
    field(&mut digest, backend.platform());
    for snap in snapshots {
        field(&mut digest, snap.identity.as_str());
    }
    let hex: String = digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Some(InstalledBuildIdentity {
        installed_build_digest: format!("sha256:{hex}"),
        platform: backend.platform().to_owned(),
        runtime_tag: RUNTIME_TAG.to_owned(),
        backend: backend.as_str().to_owned(),
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogData {
    capabilities: BTreeMap<Model, Capabilities>,
    artifacts: BTreeMap<String, ArtifactData>,
    snapshots: Vec<SnapshotData>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactData {
    repository: String,
    revision: String,
    subfolder: String,
    publisher_source: Revision,
    license: String,
    manifest_sha256: String,
    total_bytes: u64,
    files: Vec<FileData>,
}

#[derive(Deserialize)]
struct FileData(String, u64, String);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SnapshotData {
    backend: Backend,
    model: Model,
    build: Build,
    artifact: String,
    identity: String,
    estimated_load_floor: EstimatedLoadFloor,
    qualifications: Vec<MemoryQualification>,
}

fn parse(data: &str) -> Result<[Snapshot; 8], CatalogError> {
    let value = framing::parse(data.as_bytes())
        .map_err(|error| CatalogError(format!("Invalid local snapshot metadata: {error}")))?;
    let data: CatalogData = serde_json::from_value(value)
        .map_err(|error| CatalogError(format!("Invalid local snapshot metadata: {error}")))?;
    const ORDER: [(Model, Build); 4] = [
        (Model::Qwen4, Build::Q4),
        (Model::Qwen4, Build::Q8),
        (Model::Qwen4, Build::Bf16),
        (Model::Qwen38, Build::Bf16),
    ];
    let expected = [Backend::Mlx, Backend::Candle]
        .into_iter()
        .flat_map(|backend| {
            ORDER
                .into_iter()
                .map(move |(model, build)| (backend, model, build))
        });
    if data
        .snapshots
        .iter()
        .map(|row| (row.backend, row.model, row.build))
        .ne(expected)
        || data.capabilities.len() != 2
        || data.artifacts.len() != 6
    {
        return Err(CatalogError(
            "Unexpected official snapshot catalog entries".into(),
        ));
    }

    let mut artifacts_used = BTreeSet::new();
    let mut identities = BTreeSet::new();
    let mut snapshots = Vec::with_capacity(data.snapshots.len());
    for row in data.snapshots {
        let artifact = data.artifacts.get(&row.artifact);
        let capabilities = data.capabilities.get(&row.model);
        let Some((artifact, capabilities)) = artifact.zip(capabilities) else {
            return Err(CatalogError(
                "Missing official snapshot artifact or capabilities".into(),
            ));
        };
        artifacts_used.insert(row.artifact.clone());
        if !identities.insert(row.identity.clone()) {
            return Err(CatalogError("Duplicate official snapshot identity".into()));
        }
        snapshots.push(build_snapshot(row, artifact, capabilities)?);
    }
    if artifacts_used.len() != data.artifacts.len() {
        return Err(CatalogError("Unused official snapshot artifact".into()));
    }
    snapshots
        .try_into()
        .map_err(|_| CatalogError("Unexpected official snapshot count".into()))
}

fn build_snapshot(
    row: SnapshotData,
    artifact: &ArtifactData,
    capabilities: &Capabilities,
) -> Result<Snapshot, CatalogError> {
    let error = |reason| {
        CatalogError(format!(
            "Invalid {} {} {} snapshot: {reason}",
            row.backend.as_str(),
            row.model.name(),
            row.build.as_str()
        ))
    };
    if !valid_provenance(&row, artifact) {
        return Err(error("provenance"));
    }
    if !capabilities.valid_for(row.model) {
        return Err(error("capabilities"));
    }
    if !valid_memory(&row) {
        return Err(error("memory evidence"));
    }
    let files = validate_files(artifact).map_err(error)?;
    if snapshot_digest(&row, artifact, &files) != row.identity {
        return Err(error("identity"));
    }
    Ok(Snapshot {
        identity: SnapshotIdentity(row.identity),
        backend: row.backend,
        model: row.model,
        build: row.build,
        artifact: Revision {
            repository: artifact.repository.clone(),
            revision: artifact.revision.clone(),
        },
        publisher_source: artifact.publisher_source.clone(),
        subfolder: artifact.subfolder.clone(),
        license: artifact.license.clone(),
        files,
        capabilities: capabilities.clone(),
        estimated_load_floor: row.estimated_load_floor,
        memory_qualifications: row.qualifications,
        total_bytes: artifact.total_bytes,
    })
}

fn valid_provenance(row: &SnapshotData, artifact: &ArtifactData) -> bool {
    let publisher = row.model.publisher();
    let (repository, revision, subfolder) = match (row.backend, row.build) {
        (_, Build::Bf16) => (publisher.0, publisher.1, ""),
        (Backend::Mlx, build) => (
            "SceneWorks/qwen4-35b-a3b-mlx",
            "9530cfc25e8cfa80771f262bbc91dd48a8e23d4f",
            build.as_str(),
        ),
        (Backend::Candle, build) => (
            "SceneWorks/qwen4-35b-a3b-candle",
            "951fbb7ac3744ecb7edc421227c4320d4157d40f",
            build.as_str(),
        ),
    };
    artifact.repository == repository
        && artifact.revision == revision
        && is_lower_hex(&artifact.revision, 40)
        && artifact.subfolder == subfolder
        && artifact.publisher_source.repository == publisher.0
        && artifact.publisher_source.revision == publisher.1
        && artifact.license == "Apache-2.0"
        && artifact.manifest_sha256 == row.model.manifest().sha256
}

fn valid_memory(row: &SnapshotData) -> bool {
    use MemoryScope::*;
    use MemorySource::*;

    let expected = match (row.model, row.backend) {
        (Model::Qwen4, Backend::Mlx) => &[
            (MlxEmulatedHostConversation, Qwen4Matrix),
            (MlxResidentConversation, Qwen4Matrix),
        ][..],
        (Model::Qwen4, Backend::Candle) => &[
            (CudaGuardedFreeVramConversation, Qwen4Matrix),
            (CudaResidentConversation, Qwen4Matrix),
        ],
        (Model::Qwen38, Backend::Mlx) => &[(MlxLoadFootprint, Qwen38Mlx)],
        (Model::Qwen38, Backend::Candle) => &[(CudaLoadDeviceUsage, Qwen38Cuda)],
    };
    let observations = &row.qualifications;
    observations
        .iter()
        .map(|q| (q.scope, q.source))
        .eq(expected.iter().copied())
        && observations.iter().all(|q| {
            let guarded = matches!(
                q.scope,
                MlxEmulatedHostConversation | CudaGuardedFreeVramConversation
            );
            let capacity_matches = match (q.qualified_capacity_bytes, q.available_at_start_bytes) {
                (Some(total), Some(available)) => {
                    guarded && total >= available && available > 0 && q.peak_bytes <= total
                }
                (None, None) => !guarded,
                _ => false,
            };
            let run_matches = match q.source {
                Qwen4Matrix => q.run.is_some_and(|run| run > 0),
                _ => q.run.is_none(),
            };
            q.peak_bytes > 0 && capacity_matches && run_matches
        })
        && row.estimated_load_floor.source == expected[0].1
        && row.estimated_load_floor.host_bytes > 0
        && match row.backend {
            Backend::Mlx => row.estimated_load_floor.device_bytes.is_none(),
            Backend::Candle => row
                .estimated_load_floor
                .device_bytes
                .is_some_and(|bytes| bytes > 0),
        }
}

fn validate_files(artifact: &ArtifactData) -> Result<Vec<SnapshotFile>, &'static str> {
    let mut total = 0u64;
    let mut entries = BTreeMap::new();
    let mut files = Vec::with_capacity(artifact.files.len());
    for FileData(path, bytes, digest) in &artifact.files {
        if !crate::packages::safe_path(path)
            || !path
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
            || path.split('/').any(crate::fs::windows_unsafe_component)
        {
            return Err("unsafe repository path");
        }
        let install = if artifact.subfolder.is_empty() {
            path.as_str()
        } else {
            path.strip_prefix(&artifact.subfolder)
                .and_then(|path| path.strip_prefix('/'))
                .ok_or("file outside snapshot subfolder")?
        };

        // A case-insensitive destination folds both file names and ancestor directories.
        for dir in install.match_indices('/').map(|(end, _)| &install[..end]) {
            let entry = entries
                .entry(dir.to_ascii_lowercase())
                .or_insert((dir, false));
            if *entry != (dir, false) {
                return Err("file or directory path collision");
            }
        }
        if entries
            .insert(install.to_ascii_lowercase(), (install, true))
            .is_some()
        {
            return Err("file or directory path collision");
        }

        if *bytes == 0 || !is_sha256_hex(digest) {
            return Err("file byte length or SHA-256");
        }
        total = total
            .checked_add(*bytes)
            .ok_or("file byte total overflow")?;
        files.push(SnapshotFile {
            repository_path: path.clone(),
            install_path: install.to_owned(),
            bytes: *bytes,
            sha256: digest.clone(),
        });
    }
    if total == 0 || total != artifact.total_bytes {
        return Err("file byte total mismatch");
    }
    files.sort_unstable_by(|a, b| a.repository_path.cmp(&b.repository_path));
    Ok(files)
}

fn snapshot_digest(row: &SnapshotData, artifact: &ArtifactData, files: &[SnapshotFile]) -> String {
    let mut digest = Sha256::new();
    digest.update(b"DevWorks local snapshot v1\0");
    fn field(digest: &mut Sha256, value: &str) {
        digest.update((value.len() as u64).to_le_bytes());
        digest.update(value.as_bytes());
    }
    for value in [
        row.backend.as_str(),
        row.model.as_str(),
        row.build.as_str(),
        &artifact.repository,
        &artifact.revision,
        &artifact.subfolder,
        &artifact.publisher_source.repository,
        &artifact.publisher_source.revision,
        &artifact.manifest_sha256,
    ] {
        field(&mut digest, value);
    }
    for file in files {
        field(&mut digest, &file.repository_path);
        digest.update(file.bytes.to_le_bytes());
        // The metadata validator has checked exactly 64 lowercase hexadecimal bytes.
        for pair in file.sha256.as_bytes().as_chunks::<2>().0 {
            let nibble = |c| if c <= b'9' { c - b'0' } else { c - b'a' + 10 };
            digest.update([nibble(pair[0]) << 4 | nibble(pair[1])]);
        }
    }
    digest
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) fn snapshot_fixture() -> Snapshot {
    use devworks_core::fingerprint::sha256_hex;
    let mut model = official_snapshots(Backend::Mlx).unwrap()[0].clone();
    model.files = [
        ("config.json", &b"{}"[..]),
        ("weights/model.safetensors", &b"fixture"[..]),
    ]
    .into_iter()
    .map(|(path, content)| SnapshotFile {
        repository_path: format!("q4/{path}"),
        install_path: path.to_owned(),
        bytes: content.len() as u64,
        sha256: sha256_hex(content),
    })
    .collect();
    model.total_bytes = model.files.iter().map(|file| file.bytes).sum();
    model
}
