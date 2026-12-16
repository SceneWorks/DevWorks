//! The desktop composition root (A3): opens the one SQLite store, composes every core service
//! over it and starts the engine **only** through [`devworks_engine::boot`], so queue, artifact,
//! owned-process and lease recovery and every required consumer run before the first UI command
//! is admitted. It owns the engine thread (a Tokio runtime with timers on which delivery,
//! collection and housekeeping run) and its bounded shutdown on window close (CONTROL-08: there
//! is no tray or background mode).
//!
//! The shell never sees the store: it receives [`DesktopBackend`], which admits queries and
//! commands through [`Runtime::query`] / [`Runtime::command`] with the host-bound human
//! [`InvocationContext`], exactly as an agent tool reaches the same use cases (ARCH-02).
use crate::backend::{Backend, TextPreviewRead, Waker};
use crate::platform::{HostIds, StoreAuthority, SystemClock, user_display_name};
use devworks_adapters::browser::NativeBrowserPlatform;
use devworks_adapters::diagnostics::DiagnosticExports;
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::fs::artifacts::NativeArtifactFiles;
use devworks_adapters::fs::sources::{HostArtifactSources, IssueRefusal};
use devworks_adapters::fs::workspace_archive::NativeWorkspaceArchives;
use devworks_adapters::index::NativeSourceTree;
use devworks_adapters::index::treesitter::TreeSitterParser;
use devworks_adapters::mcp::NativeMcpClients;
use devworks_adapters::packages::{
    BundleIndexVerifier, BundleInspector, JsonSchemaValidator, NativeIndexTransport,
    NativePackageFiles, host_target_triple,
};
use devworks_adapters::paths::FsPathProbe;
use devworks_adapters::power::NativePower;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_adapters::web::native_ports;
use devworks_core::authority::HostRoles;
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::gateway::{CommandOutcome, QueryOutcome};
use devworks_core::locks::LockExt;
use devworks_core::ports::diagnostics::StorageHealthProbe;
use devworks_core::ports::http::HttpTransport;
use devworks_core::ports::packages::{HostPlatform, RuntimeCache};
use devworks_core::ports::router::ConnectionDirectory;
use devworks_core::ports::secrets::{Secret, SecretStore, SwitchableSecrets};
use devworks_core::ports::storage::{
    ApplicationStore, ReadOptions, StorageError, WriteOptions, read_snapshot, run_write,
};
use devworks_core::ports::{Clock, IdKind, IdSource};
use devworks_core::protocol::ProjectId;
use devworks_core::protocol::{ActorId, Counter, Id, Revision};
use devworks_core::services::UseCases;
use devworks_core::services::desktop::ControlEpoch;
use devworks_core::services::indexing::IndexSettings;
use devworks_core::services::process::ShutdownReport;
use devworks_core::services::projects::managed_files::ManagedFileCustody;
use devworks_core::services::router::connections::{ConnectionService, IntakeError};
use devworks_core::services::web::{WebService, read_policy};
use devworks_core::settings::view::Health;
use devworks_engine::package_host::{HostConfig, IndexPorts, LaunchPorts, RuntimePorts};
use devworks_engine::runtime::{IndexPortsFactory, desktop_runtime};
use devworks_engine::{
    ApplicationComposition, ArtifactComposition, BootError, BootReport, Composition,
    ConnectionPorts, DiagnosticComposition, IndexComposition, IndexingConfig, KnowledgeComposition,
    PackageComposition, PackageServicePorts, RouterPorts, RunComposition, Runtime, RuntimeConfig,
    SessionPorts, SettingsPorts, ShutdownStage, boot,
};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::sync::{oneshot, watch};

/// The host principal that attributes store bookkeeping.
pub const HOST_ACTOR: &str = "devworks-host";
/// The local user, registered as the human principal at every boot.
pub const USER_ACTOR: &str = "local-user";
/// The durable rootless agent for native Home conversations.
const WORKSPACE_COORDINATOR: &str = "devworks-workspace-coordinator";
/// Retry-key namespace of the desktop UI surface.
pub const UI_INGRESS: &str = "desktop-ui";
/// Lifetime of an upload ticket minted for an attachment (it is spent at once).
use devworks_core::ports::update::{InstallApproval, ReleaseSource, RunningApplication};
use devworks_core::protocol::records::UpdateChannel;
use devworks_core::services::update::{APPROVE, InstallOutcome, UpdateService, UpdateStatus};

pub const UPLOAD_TICKET_MS: i64 = 10 * 60 * 1000;

#[cfg(target_os = "macos")]
fn macos_major_version() -> u32 {
    std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|version| version.split('.').next()?.parse().ok())
        .unwrap_or(0)
}

#[cfg(not(target_os = "macos"))]
fn macos_major_version() -> u32 {
    0
}

/// Builds the web tools' ports over the secret resolver the host composed.
pub type WebPortsFactory = devworks_engine::WebPortsFactory;

/// What the composition root is configured with.
#[derive(Clone)]
pub struct DesktopConfig {
    pub data_root: PathBuf,
    /// The user's display name for attribution.
    pub user_name: String,
    /// The application build recorded with applied migrations.
    pub app_build: String,
    /// A candidate opened by the one-shot, verified installed-app update handshake.
    pub app_update: Option<InstallApproval>,
    pub startup_admission: Option<devworks_engine::runtime::StartupAdmission>,
    #[cfg(feature = "test-support")]
    pub update_fixture: Option<(Arc<dyn ReleaseSource>, RunningApplication)>,
    /// Use relaxed SQLite writer durability for a disposable test store.
    #[cfg(feature = "test-support")]
    pub relax_sqlite_durability_for_tests: bool,
    /// Exact executable measured by the native desktop entry point.
    pub running_image: Option<devworks_core::protocol::provider::Digest>,
    /// Shared bound of the owned-process stop at shutdown (AD20 default 30 s).
    pub shutdown_bound: Duration,
    /// An explicitly configured Chromium-family browser executable (`DEVWORKS_BROWSER`), offered
    /// as the `configured` browser asset beside the discovered Chrome, Chromium and Edge.
    pub browser_path: Option<PathBuf>,
    /// Explicit host grants for process environment credential handles. An unregistered
    /// credentialRef is refused; the generic provider connection handles are not exported.
    pub process_credentials: Vec<devworks_core::services::process::tools::RegisteredCredential>,
    pub process_working_roots: Vec<devworks_core::services::process::tools::RegisteredWorkingRoot>,
    /// Explicit grants for container workload environment and registry credentials. Process
    /// grants do not imply access to these handles.
    pub container_credentials: Vec<devworks_core::services::process::tools::RegisteredCredential>,
    /// Native computer-control adapter; tests may inject a scripted desktop with no OS input.
    pub desktop_platform: Option<Arc<dyn devworks_core::ports::desktop::DesktopPlatform>>,
    /// Replaces the connection directory the router reads (tests script connection states).
    /// `None` (production) routes through the provider connection service's durable rows.
    pub connections: Option<Arc<dyn ConnectionDirectory>>,
    /// The secret facility. `None` (production) is the OS facility (macOS Keychain, Windows
    /// Credential Manager, Linux Secret Service), switchable to session-only memory by the user.
    pub secrets: Option<Arc<dyn SecretStore>>,
    /// Outbound HTTP for sign-in, discovery and connection tests. `None` (production) is
    /// native HTTPS; tests use a fake or none, never the real network.
    pub http: Option<Arc<dyn HttpTransport>>,
    /// Inference-only streaming transport and explicit native model/space qualification.
    /// None composes the real native HTTP client; tests inject controlled streaming ports.
    pub providers: Option<devworks_engine::providers::driver::ProviderComposition>,
    /// The hosted-agent port for network-free desktop integration tests.
    #[cfg(feature = "test-support")]
    pub hosted_agents_fixture: Option<Arc<dyn devworks_engine::hosted_agent::HostedAgentConnector>>,
    /// Exact executable for live qualification. The native pin still applies.
    #[cfg(all(feature = "test-support", target_os = "macos", target_arch = "aarch64"))]
    pub antigravity_executable: Option<PathBuf>,
    /// Exact installed executable and isolated native profile for desktop qualification.
    #[cfg(all(feature = "test-support", target_os = "macos", target_arch = "aarch64"))]
    pub claude_code_installation: Option<(PathBuf, PathBuf)>,
    /// The interval of the connection service's background tick (device-code polling, flow
    /// expiry, periodic connection checks, secret reconciliation); `None` disables it.
    pub connection_tick: Option<Duration>,
    /// The web tools' network ports (the system resolver, the rustls transport and the search
    /// providers), built over the secret resolver the host composes: the provider connection
    /// service over [`Self::secrets`], so `web.searchCredential` resolves from the same OS
    /// secret store as the provider credentials. Production is [`native_ports`]; tests keep
    /// every request on this machine.
    pub web: WebPortsFactory,
    /// Index supervision bounds (run concurrency, discovery and housekeeping intervals).
    pub indexing: IndexingConfig,
    /// The user's shared skill folder read in place (`~/.agents/skills` by default); `None`
    /// reads no shared skills. Harness skills always live under `<data_root>/skills`.
    pub shared_skills: Option<PathBuf>,
    /// The user's shared eval suite folder read in place (`~/.agents/evals` by default); `None`
    /// reads no shared suites. Harness suites always live under `<data_root>/evals`.
    pub shared_evals: Option<PathBuf>,
    /// The search path the container CLIs (`docker`, `podman`, `container`) resolve against.
    /// `None` (production) is the process `PATH`. Tests pass an empty path so opening Settings
    /// never runs a host container CLI; process tools keep resolving from `PATH` either way.
    pub container_search_path: Option<devworks_core::services::process::executables::SearchPath>,
}
impl std::fmt::Debug for DesktopConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopConfig")
            .field("data_root", &self.data_root)
            .field("user_name", &self.user_name)
            .field("app_build", &self.app_build)
            .field("shutdown_bound", &self.shutdown_bound)
            .finish_non_exhaustive()
    }
}
impl DesktopConfig {
    pub fn production(data_root: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(data_root);
        config.running_image = crate::running_image::digest();
        config
    }

    pub fn new(data_root: impl Into<PathBuf>) -> Self {
        Self {
            data_root: data_root.into(),
            user_name: user_display_name(),
            running_image: None,
            app_build: concat!("devworks-desktop/", env!("CARGO_PKG_VERSION")).to_owned(),
            app_update: None,
            startup_admission: None,
            #[cfg(feature = "test-support")]
            update_fixture: None,
            #[cfg(feature = "test-support")]
            relax_sqlite_durability_for_tests: false,
            shutdown_bound: Duration::from_secs(30),
            browser_path: std::env::var_os("DEVWORKS_BROWSER")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from),
            process_credentials: Vec::new(),
            process_working_roots: Vec::new(),
            container_credentials: Vec::new(),
            desktop_platform: None,
            connections: None,
            secrets: None,
            http: None,
            providers: None,
            #[cfg(feature = "test-support")]
            hosted_agents_fixture: None,
            #[cfg(all(feature = "test-support", target_os = "macos", target_arch = "aarch64"))]
            antigravity_executable: None,
            #[cfg(all(feature = "test-support", target_os = "macos", target_arch = "aarch64"))]
            claude_code_installation: None,
            connection_tick: Some(CONNECTION_TICK),
            web: Arc::new(native_ports),
            indexing: IndexingConfig::default(),
            shared_skills: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".agents").join("skills")),
            shared_evals: std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".agents").join("evals")),
            container_search_path: None,
        }
    }
}

/// Container backends select only their own CLI among the configured executables.
const CONTAINER_EXECUTABLES: &[&str] = &["docker", "podman", "container"];

use devworks_adapters::fs::skills::PROJECT_SKILLS_DIR as PROJECT_SKILLS;
/// The harness eval suite folder under the data root.
const EVALS: &str = "evals";

/// What every command launch is checked against: the application data folder and the skill
/// folders, so an agent's command can never write a skill change that sync would observe.
pub(crate) fn protected_roots(config: &DesktopConfig) -> ProtectedRoots {
    ProtectedRoots::new(
        Vec::new(),
        Vec::new(),
        Some(config.data_root.display().to_string()),
    )
    .with_skill_roots(
        [
            config.data_root.join("skills"),
            config.data_root.join(PROJECT_SKILLS),
            config.data_root.join(EVALS),
        ]
        .into_iter()
        .chain(config.shared_skills.clone())
        .chain(config.shared_evals.clone())
        .map(|p| p.display().to_string()),
    )
}

fn container_bindings(
    config: &DesktopConfig,
    executables: Arc<devworks_core::services::process::executables::PathExecutables>,
) -> Result<devworks_core::services::process::tools::ToolBindings, &'static str> {
    devworks_core::services::process::tools::ToolBindings::new(
        std::iter::empty::<devworks_core::services::process::tools::RegisteredExecutable>(),
        std::iter::empty(),
    )?
    .with_path_executables(executables, Some(CONTAINER_EXECUTABLES))
    .with_credentials(config.container_credentials.clone())
}

/// How often the connection service's background step runs (device codes are polled at their
/// own interval, never faster).
pub const CONNECTION_TICK: Duration = Duration::from_secs(1);

/// Why the runtime did not start. The shell stays usable for local inspection and shows the
/// affected screens offline with this reason (PLAT-02/03).
#[derive(Clone, Debug)]
pub enum StartError {
    /// The store could not be opened (another DevWorks owns the data root, an incompatible
    /// schema, a filesystem failure ...).
    Store(StorageError),
    Boot(BootError),
    /// The local user could not be registered as the human principal.
    Principal(StorageError),
    /// The engine thread or its Tokio runtime could not start.
    Thread(String),
}
impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Store(e) => write!(f, "the workspace store could not be opened: {e:?}"),
            Self::Boot(e) => write!(f, "runtime recovery did not complete: {e:?}"),
            Self::Principal(e) => write!(f, "the local user could not be registered: {e:?}"),
            Self::Thread(e) => write!(f, "the engine could not start: {e}"),
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub type AntigravityModelProbe = tokio::task::JoinHandle<
    Result<
        Vec<devworks_core::protocol::records::HostedAgentSelection>,
        devworks_adapters::antigravity::RuntimeFault,
    >,
>;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct AntigravityInstallation {
    host: Arc<crate::hosted_antigravity::NativeAntigravityHost>,
    supervisor: Arc<std::sync::OnceLock<Arc<devworks_core::services::process::ProcessSupervisor>>>,
    _profile_root: tempfile::TempDir,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn install_antigravity(
    store: Arc<dyn ApplicationStore>,
    data_root: PathBuf,
    binary: PathBuf,
    roots: devworks_core::authority::destructive::ProtectedRoots,
) -> Result<AntigravityInstallation, devworks_adapters::antigravity::RuntimeFault> {
    use crate::hosted_antigravity::{NativeAntigravityHost, NativeAntigravitySettings};
    use devworks_adapters::antigravity::RuntimeFault;
    use devworks_adapters::process::antigravity::PinnedAntigravity;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let home = std::env::var_os("HOME")
        .and_then(|home| PathBuf::from(home).canonicalize().ok())
        .ok_or(RuntimeFault::MissingExecutable)?;
    if !binary.is_file() {
        return Err(RuntimeFault::MissingExecutable);
    }
    let data_root = data_root
        .canonicalize()
        .map_err(|_| RuntimeFault::LaunchRefused)?;
    let private = tempfile::Builder::new()
        .prefix("hosted-antigravity-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(data_root)
        .map_err(|_| RuntimeFault::LaunchRefused)?;
    let pinned = PinnedAntigravity::stage(&binary, private.path())
        .map_err(|_| RuntimeFault::UnsupportedConfinement)?;
    let private_directory = |name| {
        let path = private.path().join(name);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map(|()| path)
            .map_err(|_| RuntimeFault::LaunchRefused)
    };
    let profile = private_directory("profile")?;
    let temp = private_directory("tmp")?;
    let host = Arc::new(NativeAntigravityHost::new(
        store,
        NativeAntigravitySettings {
            pinned: Arc::new(pinned),
            profile,
            account_home: home,
            temp,
            roots,
            protected_branches: Vec::new(),
            turn_limit: Duration::from_secs(30 * 60),
        },
    ));
    Ok(AntigravityInstallation {
        host,
        supervisor: Arc::default(),
        _profile_root: private,
    })
}

/// The booted host: the runtime handle and the host-bound user identity.
pub struct Host {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    antigravity: Result<AntigravityInstallation, devworks_adapters::antigravity::RuntimeFault>,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    claude_code: Option<Arc<crate::hosted_claude::native::NativeClaudeHost>>,
    signed_build_source: Option<Arc<crate::build_evaluation::SignedBuildSource>>,
    runtime: Arc<Runtime>,
    navigation: Arc<devworks_core::services::navigation::NavigationContextService>,
    async_runtime: tokio::runtime::Handle,
    ctx: InvocationContext,
    sources: Arc<HostArtifactSources>,
    purge_client: Arc<crate::project_purge::NativePurgeClient>,
    data_root: PathBuf,
    /// The folders a repository folder deletion never removes (application data, skills).
    deletion_folders: devworks_core::authority::deletion::HostFolders,
    ids: Arc<HostIds>,
    waker: Arc<Mutex<Option<Waker>>>,
    /// The same authority the runtime admits with (stream handles are re-authorized by it).
    authority: Arc<StoreAuthority>,
    /// The provider connection service: its host intake (API keys, pasted sign-in codes) is
    /// reached only from the user's native UI; everything else goes through the gateway.
    connections: Arc<ConnectionService>,
    local_snapshots: Option<Arc<devworks_adapters::local_inference::snapshots::SnapshotManager>>,
    local_adapter_runtime:
        Option<Arc<devworks_engine::providers::qualified_adapter::AdapterRuntimeManager>>,
    local_adapter_verifier:
        Option<Arc<devworks_engine::providers::qualified_adapter::FsAdapterArtifactVerifier>>,
    /// The OS secret facility, when the production one is used (switchable to session-only).
    switchable: Option<Arc<SwitchableSecrets>>,
    /// The web tools, stopped first at shutdown so no fetch holds a request thread.
    web: Arc<WebService>,
    /// The native outgoing MCP client the runtime installed at boot.
    mcp_clients: Arc<std::sync::OnceLock<Arc<NativeMcpClients>>>,
    restart: Mutex<Option<Restart>>,
    updates: Arc<UpdateService>,
    pdf_worker: Option<Arc<devworks_engine::documents::pdf::PdfWorker>>,
    incoming_mcp: crate::mcp_inbound_server::IncomingMcp,
}
enum Restart {
    Restore(Id),
    Update(Box<InstallApproval>),
    CancelledUpdate(Box<InstallApproval>),
}

/// Build the local qualified-adapter runtime manager and on-disk verifier seeded with this
/// build's exact verified installed-executable identity (`DW-472`), every official base snapshot
/// for `backend`, and restored verified installed-path registrations for any already-admitted
/// `EmbeddedLocal` adapter routes in `store`. Returns `None` (fail-closed) if the running
/// executable cannot establish a verified installed binary digest.
pub fn build_local_adapter_runtime(
    backend: devworks_adapters::local_inference::catalog::Backend,
    installed_binary_digest: Option<&str>,
    snapshots_root: PathBuf,
    adapters_root: PathBuf,
    store: &dyn ApplicationStore,
) -> Option<(
    Arc<devworks_engine::providers::qualified_adapter::AdapterRuntimeManager>,
    Arc<devworks_engine::providers::qualified_adapter::FsAdapterArtifactVerifier>,
)> {
    use devworks_adapters::local_inference::catalog::{
        RUNTIME_TAG, live_installed_build_identity, official_snapshots,
    };
    use devworks_engine::providers::qualified_adapter::{
        AdapterRuntimeManager, BaseRuntimeConfig, FsAdapterArtifactVerifier,
    };
    let installed_build = live_installed_build_identity(backend, installed_binary_digest)?;
    let official = official_snapshots(backend).ok()?;
    let verifier = FsAdapterArtifactVerifier::with_managed_roots(snapshots_root, adapters_root);
    verifier.restore_installed_routes(store).ok()?;
    let manager = AdapterRuntimeManager::new(2, installed_build, verifier.clone());
    for snap in official {
        if let (Ok(base_id), Some(base_model)) =
            (Id::new(snap.identity.as_str()), snap.base_model_binding())
        {
            manager.register_base_route(BaseRuntimeConfig {
                base_route_model_id: base_id,
                base_model,
                runtime_tag: RUNTIME_TAG.to_owned(),
                backend: snap.backend.as_str().to_owned(),
                build_tier: snap.build.quantization_tier(),
                base_weights_digest: format!("sha256:{}", snap.identity.as_str()),
            });
        }
    }
    Some((manager, verifier))
}

impl Host {
    pub fn local_snapshots(
        &self,
    ) -> Option<&Arc<devworks_adapters::local_inference::snapshots::SnapshotManager>> {
        self.local_snapshots.as_ref()
    }

    pub fn local_adapter_runtime(
        &self,
    ) -> Option<&Arc<devworks_engine::providers::qualified_adapter::AdapterRuntimeManager>> {
        self.local_adapter_runtime.as_ref()
    }

    pub fn local_adapter_verifier(
        &self,
    ) -> Option<&Arc<devworks_engine::providers::qualified_adapter::FsAdapterArtifactVerifier>>
    {
        self.local_adapter_verifier.as_ref()
    }

    /// Qualify the official runtime and model options for the user's selected worktree.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn antigravity_models_for_worktree(
        &self,
        project: devworks_core::protocol::ProjectId,
        worktree: Id,
    ) -> Result<AntigravityModelProbe, devworks_adapters::antigravity::RuntimeFault> {
        let installation = self.antigravity.as_ref().map_err(Clone::clone)?;
        let antigravity = installation.host.clone();
        let supervisor = self.runtime.processes().clone();
        let context = self.ctx.clone().with_lineage(Some(project), None, None);
        Ok(self.async_runtime.spawn(async move {
            antigravity
                .discover_project(supervisor, &context, &worktree)
                .await
        }))
    }
    pub fn updates(&self) -> &Arc<UpdateService> {
        &self.updates
    }

    pub fn runtime(&self) -> &Arc<Runtime> {
        &self.runtime
    }
    /// The native outgoing MCP client, once the runtime installed it.
    pub fn mcp_clients(&self) -> Option<Arc<NativeMcpClients>> {
        self.mcp_clients.get().cloned()
    }
    /// The document worker belongs to the installed desktop app and shares its launch budget.
    pub fn pdf_worker(&self) -> Option<&Arc<devworks_engine::documents::pdf::PdfWorker>> {
        self.pdf_worker.as_ref()
    }
    pub fn report(&self) -> &BootReport {
        self.runtime.report()
    }
    /// The human invocation context every UI request is admitted with.
    pub fn user(&self) -> &InvocationContext {
        &self.ctx
    }
}

/// Composes the services over `store` and boots (A3). Must be awaited on a Tokio runtime with
/// timers; the tasks boot starts run there.
async fn compose(
    config: &DesktopConfig,
    sqlite: Arc<SqliteStore>,
    archive_files: Arc<NativeWorkspaceArchives>,
    clock: Arc<dyn Clock>,
    ids: Arc<HostIds>,
) -> Result<Host, StartError> {
    let store: Arc<dyn ApplicationStore> = sqlite.clone();
    let id_source: Arc<dyn IdSource> = ids.clone();
    let custody = Arc::new(ManagedFileCustody::new(store.clone()));
    let sources = Arc::new(
        HostArtifactSources::new(clock.clone(), id_source.clone())
            .with_project_fence(custody.clone()),
    );
    let artifact_files = Arc::new(NativeArtifactFiles::new(
        config.data_root.clone(),
        config.data_root.join("cache"),
    ));
    let artifact_ports = ArtifactComposition {
        project_previews: Some(custody),
        ..ArtifactComposition::new(
            artifact_files.clone(),
            sources.clone(),
            Arc::new(NativeFilesystem::new()),
        )
    };
    // Provider connections (DW-18): the OS secret facility (or the configured one), native
    // HTTPS (or the configured transport) and the OS random generator.
    let (secrets, switchable): (Arc<dyn SecretStore>, Option<Arc<SwitchableSecrets>>) =
        match &config.secrets {
            Some(s) => (s.clone(), None),
            None => {
                let s = Arc::new(SwitchableSecrets::new(devworks_adapters::secrets::native()));
                (s.clone(), Some(s))
            }
        };
    let http: Arc<dyn HttpTransport> = config
        .http
        .clone()
        .unwrap_or_else(|| Arc::new(devworks_adapters::http::NativeHttp::new()));
    // Unified Knowledge retrieval is lexical until an embedding route exists (vector search is
    // never reported as run). The engine builds every core service from these ports.
    let application = ApplicationComposition {
        settings: Some(SettingsPorts {
            roles: Arc::new(HostRoles {
                store: store.clone(),
            }),
            paths: Arc::new(FsPathProbe),
        }),
        connections: Some(ConnectionPorts {
            http: http.clone(),
            secrets: secrets.clone(),
            entropy: Arc::new(devworks_adapters::OsEntropy),
            endpoints: None,
        }),
        // The router resolves tiers, named models, effort and availability over the provider
        // connections' durable rows (the same unit of work as each route), unless a test
        // scripts the directory.
        router: Some(RouterPorts {
            directory: config.connections.clone(),
        }),
        sessions: Some(SessionPorts {
            coordinator: Some(ActorId(
                Id::new(WORKSPACE_COORDINATOR).expect("fixed actor ID"),
            )),
        }),
        history: true,
        mcp: true,
    };
    let navigation =
        Arc::new(devworks_core::services::navigation::NavigationContextService::default());
    let release = || -> (Arc<dyn ReleaseSource>, RunningApplication) {
        let mut source = crate::app_updates::source(&config.data_root);
        if config.http.is_some() {
            source = source.with_feed(Arc::new(devworks_core::ports::http::NoNetwork));
        }
        (Arc::new(source), crate::app_updates::running())
    };
    #[cfg(feature = "test-support")]
    let (release_source, running_app) = config.update_fixture.clone().unwrap_or_else(release);
    #[cfg(not(feature = "test-support"))]
    let (release_source, running_app) = release();
    let installed_binary_digest = running_app.installed_binary_digest.clone();
    let updates = Arc::new(UpdateService::new(
        store.clone(),
        release_source,
        running_app,
        clock.clone(),
    ));
    if store.info().boot_id.is_some() {
        updates.bind_profile().map_err(StartError::Store)?;
    }
    let mut use_cases = UseCases::new().with_queue().with_updates(updates.clone());
    use_cases.register("ui.current_screen", Some(navigation.clone()), None);
    let authority = Arc::new(StoreAuthority {
        store: store.clone(),
        clock: clock.clone(),
    });
    // Diagnostics read the store's own health probes; exports are staged as the user's uploads.
    let diagnostic_ports = DiagnosticComposition {
        storage: Some(sqlite.clone() as Arc<dyn StorageHealthProbe>),
        export_staging: Some(Arc::new(
            DiagnosticExports::new(
                config.data_root.join("diagnostics").join("exports"),
                sources.clone(),
            )
            .with_store(store.clone()),
        )),
        secrets: Vec::new(),
    };
    // Managed executable packages (ADDON-01..04, EXT-01..07): verified bundles install into
    // content-addressed directories under the data root; helpers launch through the process
    // owner. No optional runtime is assumed present until a runtime probe is qualified.
    let runtimes = Arc::new(RuntimeCache::new());
    let package_ports = PackageServicePorts {
        inspector: Arc::new(BundleInspector),
        files: Arc::new(NativePackageFiles::new(config.data_root.join("packages"))),
        runtimes: runtimes.clone(),
        platform: HostPlatform {
            target_triple: host_target_triple(),
            host_version: env!("CARGO_PKG_VERSION").into(),
            protocol_major: 1,
            protocol_minor: 0,
        },
        validator: Arc::new(JsonSchemaValidator),
        quiesce_wait: None,
        availability_consumers: Vec::new(),
        log_ids: None,
    };
    // The shared web tools' ports are built by the engine over the one connection service (the
    // search credential resolves from the same OS secret store, one secret-store abstraction)
    // and handed to the package index and the package host's brokered HTTP calls. Package index
    // and bundle downloads use the same resolver, pinned-address transport and egress policy as
    // web.fetch, read fresh for each download (refused on a read failure).
    let package_index: IndexPortsFactory = {
        let store = store.clone();
        Arc::new(move |web| {
            let web = web.ok_or_else(|| {
                "the package index needs the web tools' ports (a web composition)".to_owned()
            })?;
            let store = store.clone();
            Ok(IndexPorts {
                transport: Arc::new(NativeIndexTransport::new(
                    web.resolver.clone(),
                    web.transport.clone(),
                    Arc::new(move || {
                        read_snapshot(&*store, &ReadOptions::default(), |s| {
                            Ok(read_policy(s.configuration()))
                        })
                        .ok()
                        .and_then(Result::ok)
                        .is_some_and(|p| p.allow_private)
                    }),
                )),
                verifier: Arc::new(BundleIndexVerifier),
            })
        })
    };
    let purge_client = Arc::new(
        crate::project_purge::NativePurgeClient::new(
            config.data_root.join(crate::memory::FILE),
            sources.clone(),
        )
        .with_store(&*store),
    );
    let mut runtime_config = RuntimeConfig::new(ids.next_id(IdKind::Boot));
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let antigravity = {
        use devworks_adapters::antigravity::RuntimeFault;
        #[cfg(feature = "test-support")]
        let locate = config
            .antigravity_executable
            .clone()
            .filter(|_| config.hosted_agents_fixture.is_none());
        #[cfg(not(feature = "test-support"))]
        let locate = antigravity_executable();
        if let Some(binary) = locate {
            let store = store.clone();
            let data_root = config.data_root.clone();
            let roots = protected_roots(config);
            tokio::task::spawn_blocking(move || {
                install_antigravity(store, data_root, binary, roots)
            })
            .await
            .unwrap_or(Err(RuntimeFault::LaunchRefused))
        } else {
            Err(RuntimeFault::MissingExecutable)
        }
    };
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let claude_code = {
        #[cfg(feature = "test-support")]
        let locate = config.claude_code_installation.clone();
        #[cfg(not(feature = "test-support"))]
        let locate = std::env::var_os("HOME").map(|home| {
            let profile = std::env::var_os("DEVWORKS_CLAUDE_PROFILE")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| config.data_root.join("claude-code/profile"));
            (PathBuf::from(home).join(".local/bin/claude"), profile)
        });
        if let Some((binary, profile)) = locate {
            let store = store.clone();
            let data_root = config.data_root.clone();
            let roots = protected_roots(config);
            tokio::task::spawn_blocking(move || {
                crate::hosted_claude::native::NativeClaudeHost::install(
                    store, &data_root, &binary, &profile, roots,
                )
            })
            .await
            .ok()
            .and_then(Result::ok)
            .map(Arc::new)
        } else {
            None
        }
    };
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let claude_supervisor = Arc::new(std::sync::OnceLock::new());
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        use devworks_engine::hosted_agent::HostedAgentConnector;
        let antigravity =
            antigravity
                .as_ref()
                .ok()
                .map(|installation| -> Arc<dyn HostedAgentConnector> {
                    Arc::new(crate::hosted_antigravity::AntigravityConnector::from_boot(
                        store.clone(),
                        installation.supervisor.clone(),
                        installation.host.clone(),
                    ))
                });
        let claude = claude_code
            .as_ref()
            .map(|policy| -> Arc<dyn HostedAgentConnector> {
                Arc::new(crate::hosted_claude::ClaudeConnector::from_boot(
                    store.clone(),
                    claude_supervisor.clone(),
                    policy.clone(),
                ))
            });
        runtime_config.hosted_agents = match (antigravity, claude) {
            (Some(antigravity), Some(claude)) => Some(Arc::new(
                crate::hosted_agents::HostedAgents::new(antigravity, claude),
            )),
            (antigravity, claude) => antigravity.or(claude),
        };
    }

    #[cfg(feature = "test-support")]
    if let Some(fixture) = &config.hosted_agents_fixture {
        runtime_config.hosted_agents = Some(fixture.clone());
    }
    runtime_config.managed_worker =
        crate::build_evaluation::bundled_managed_worker(config.running_image.clone());
    runtime_config.managed_profiles = Some(Arc::new(
        devworks_adapters::storage::sqlite::managed_profiles::SqliteManagedProfiles::new(
            config.data_root.clone(),
            clock.clone(),
            id_source.clone(),
        ),
    ));
    runtime_config.startup_admission = config.startup_admission.clone();
    runtime_config.workspace_archives =
        Some(devworks_engine::runtime::WorkspaceArchiveComposition {
            storage: sqlite.clone(),
            files: archive_files,
            app_build: config.app_build.clone(),
        });
    let import_root = config.data_root.join("work-imports");
    std::fs::create_dir_all(&import_root)
        .map_err(|e| StartError::Thread(format!("could not prepare work import folder: {e}")))?;
    let bindings = devworks_core::services::process::tools::ToolBindings::new(
        std::iter::empty(),
        std::iter::once(
            devworks_core::services::process::tools::RegisteredWorkingRoot {
                id: Id::new("work-import-inbox").expect("static working root ID"),
                project: None,
                path: import_root,
            },
        ),
    )
    .map_err(|reason| StartError::Thread(reason.into()))?;
    let filesystem = Arc::new(NativeFilesystem::new());
    runtime_config.work_import_sources =
        Some(devworks_core::services::imports::ImportSources::new(
            bindings,
            filesystem.clone(),
            filesystem,
        ));
    runtime_config.purge = Some(devworks_engine::runtime::PurgeComposition {
        files: {
            let (data_root, paste_root) = (
                config.data_root.clone(),
                config.data_root.join("staging-ui"),
            );
            Arc::new(move |fence| {
                Arc::new(
                    devworks_adapters::fs::purge::NativeProjectPurgeFiles::new(
                        data_root.clone(),
                        data_root.join("cache"),
                    )
                    .with_paste_root(paste_root.clone())
                    .with_read_fence(fence),
                )
            })
        },
        client: purge_client.clone(),
    });
    runtime_config.shutdown_bound = config.shutdown_bound;
    runtime_config.instructions = Some(devworks_engine::runtime::InstructionComposition {
        source: Arc::new(NativeSourceTree::new()),
        files: Arc::new(
            devworks_adapters::fs::skills::NativeSkillFiles::new(config.data_root.join("skills"))
                .with_projects(config.data_root.join(PROJECT_SKILLS)),
        ),
        roots: devworks_core::services::instructions::SkillRoots {
            shared: config.shared_skills.clone(),
            harness: config.data_root.join("skills"),
        },
        suites: Some(devworks_core::services::instructions::SuiteFolders {
            files: Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(
                config.data_root.join(EVALS),
            )),
            roots: devworks_core::services::instructions::SkillRoots {
                shared: config.shared_evals.clone(),
                harness: config.data_root.join(EVALS),
            },
        }),
    });
    runtime_config.schemas = Some(devworks_engine::schemas::SchemaComposition {
        reader: Arc::new(devworks_adapters::database::NativeMetadataReader),
        secrets: secrets.clone(),
    });
    runtime_config.database = Some(devworks_engine::schemas::DatabaseComposition {
        adapter: Arc::new(devworks_adapters::database::NativeDataAdapter::new(vec![
            config.data_root.clone(),
        ])),
        filesystem: Arc::new(devworks_adapters::fs::NativeFilesystem::new()),
    });
    // The configured executable names (`tools.processExecutables`), each resolved on PATH
    // when a tool first selects it: nothing scans PATH before the first frame.
    let executables = Arc::new(
        devworks_core::services::process::executables::PathExecutables::from_settings(
            store.clone(),
        ),
    );
    // Container CLIs share that resolver unless the configuration names a search path of its own.
    let container_executables = match config.container_search_path.clone() {
        Some(path) => Arc::new(
            devworks_core::services::process::executables::PathExecutables::from_settings_on(
                store.clone(),
                path,
            ),
        ),
        None => executables.clone(),
    };
    let container_bindings = container_bindings(config, container_executables)
        .map_err(|reason| StartError::Thread(reason.into()))?;
    let container_private_files = Arc::new(
        devworks_adapters::containers::NativeRegistryAuth::new(
            config.data_root.join("container-auth"),
        )
        .map_err(|reason| StartError::Thread(reason.into()))?,
    );
    runtime_config.containers = Some(devworks_engine::runtime::ContainerComposition {
        bindings: container_bindings,
        filesystem: Arc::new(NativeFilesystem::new()),
        protected_roots: protected_roots(config),
        secrets: secrets.clone(),
        registry_auth: container_private_files.clone(),
        workload_environment: container_private_files,
        host: devworks_core::services::containers::probe::HostPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            macos_major: macos_major_version(),
        },
    });
    let mcp_bindings = devworks_core::services::process::tools::ToolBindings::new(
        std::iter::empty(),
        config.process_working_roots.clone(),
    )
    .map(|bindings| {
        bindings
            .with_path_executables(executables, None)
            .with_install_environments(config.data_root.join("install-environments"))
    })
    .and_then(|bindings| bindings.with_credentials(config.process_credentials.clone()))
    .map_err(|reason| StartError::Thread(reason.into()))?;
    runtime_config.process_tools = Some(devworks_engine::runtime::ProcessToolComposition {
        bindings: mcp_bindings.clone(),
        filesystem: Arc::new(NativeFilesystem::new()),
        protected_roots: protected_roots(config),
        secrets: secrets.clone(),
    });
    let mcp_secrets = secrets.clone();
    let mcp_namespace = store.info().secret_namespace();
    let mcp_roots = protected_roots(config);
    let mcp_clients: Arc<std::sync::OnceLock<Arc<NativeMcpClients>>> = Arc::default();
    let installed_mcp = mcp_clients.clone();
    runtime_config.mcp = Some(devworks_engine::runtime::McpComposition {
        validator: Arc::new(JsonSchemaValidator),
        factory: Arc::new(move |supervisor, handle| {
            let native = Arc::new(NativeMcpClients::new(
                supervisor,
                mcp_bindings.clone(),
                mcp_secrets.clone(),
                mcp_namespace.clone(),
                Arc::new(NativeFilesystem::new()),
                mcp_roots.clone(),
                Vec::new(),
                handle,
            ));
            let _ = installed_mcp.set(native.clone());
            native
        }),
    });
    let local_snapshots = if cfg!(feature = "local-inference") {
        devworks_adapters::local_inference::catalog::Backend::for_current_target()
            .map(|backend| {
                devworks_adapters::local_inference::snapshots::SnapshotManager::new(
                    &config.data_root,
                    store.clone(),
                    backend,
                )
                .map(Arc::new)
            })
            .transpose()
            .map_err(|error| StartError::Thread(error.to_string()))?
    } else {
        None
    };
    let local_adapter_pair = local_snapshots.as_ref().and_then(|manager| {
        let snapshots_root = manager.directory().to_path_buf();
        let adapters_root = snapshots_root.parent()?.join("qualified-adapters");
        build_local_adapter_runtime(
            manager.backend(),
            installed_binary_digest.as_deref(),
            snapshots_root,
            adapters_root,
            store.as_ref(),
        )
    });
    let local_adapter_runtime = local_adapter_pair.as_ref().map(|(m, _)| m.clone());
    let local_adapter_verifier = local_adapter_pair.as_ref().map(|(_, v)| v.clone());
    let providers = match config.providers.clone() {
        Some(providers) => providers,
        None => {
            let http =
                devworks_adapters::provider_stream::NativeStreamingHttp::new().map_err(|_| {
                    StartError::Thread(
                        "native inference HTTP client could not be initialized".into(),
                    )
                })?;
            let providers =
                devworks_engine::providers::driver::ProviderComposition::new(Arc::new(http));
            #[cfg(all(
                feature = "local-inference",
                any(
                    all(target_os = "macos", target_arch = "aarch64"),
                    all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"),
                )
            ))]
            let providers = match &local_snapshots {
                Some(manager) => {
                    let providers = providers.with_local_runtime(Arc::new(
                        devworks_adapters::local_inference::generation::Runtime::new(
                            manager.clone(),
                        ),
                    ));
                    match &local_adapter_runtime {
                        Some(adapter_runtime) => {
                            providers.with_adapter_runtime(adapter_runtime.clone())
                        }
                        None => providers,
                    }
                }
                None => providers,
            };
            providers
        }
    };
    runtime_config.providers =
        Some(providers.with_systemone_validator(Arc::new(JsonSchemaValidator)));
    runtime_config.price_refresh = Some(devworks_engine::prices::PriceComposition::new(Arc::new(
        devworks_adapters::prices::OfficialPriceSource::new(http.clone()),
    )));
    runtime_config.native_notifications = Some(Arc::new(
        crate::native_notifications::NativeOsNotifications::new(),
    ));
    runtime_config.desktop = Some(devworks_engine::runtime::DesktopComposition {
        platform: config
            .desktop_platform
            .clone()
            .unwrap_or_else(|| Arc::new(devworks_adapters::desktop::NativeDesktop)),
    });
    // The run-control quiesce (live work held for Continue) gets this cooperative period; it
    // stays within the shell's Quiescing bound, so the window persists only after it ended.
    runtime_config.shutdown_grace = runtime_config
        .shutdown_grace
        .min(quiesce_bound(config.shutdown_bound));
    let git_root = config.data_root.join("worktrees");
    let git = std::fs::create_dir_all(&git_root)
        .and_then(|()| std::fs::canonicalize(&git_root))
        .ok()
        .and_then(|path| {
            let name = path.to_str()?;
            let digest = devworks_core::fingerprint::sha256_hex(name.as_bytes());
            let root = Id::new(format!("git-root-{}", &digest[..24])).ok()?;
            Some(devworks_engine::git::GitComposition {
                config: devworks_core::services::git::GitConfig {
                    transport: Some(Arc::new(
                        devworks_adapters::git_transport::NativeGitTransportFiles,
                    )),
                    roots: vec![devworks_core::services::git::RegisteredGitRoot { id: root, path }],
                    filesystem: Some(Arc::new(NativeFilesystem::new())),
                    ..devworks_core::services::git::GitConfig::default()
                },
                github_http: Some(http),
            })
        });
    let pdf_worker = std::env::current_exe().ok().and_then(|application| {
        devworks_engine::documents::pdf::PdfWorker::beside_desktop(
            &application,
            Arc::new(NativeProcessHost),
        )
        .ok()
        .map(Arc::new)
    });
    runtime_config.documents = Some(devworks_engine::documents::indexing::DocumentComposition {
        processor: Arc::new(crate::document_extraction::NativeDocumentProcessor::new(
            pdf_worker.clone(),
        )),
    });
    let composition = Composition {
        store: store.clone(),
        clock: clock.clone(),
        ids: id_source.clone(),
        authority: authority.clone(),
        artifacts: artifact_ports,
        process_host: Arc::new(NativeProcessHost),
        // Production run control (stored plan approval, no coordinator launcher until the agent
        // supervisor exists): accepted work is held at shutdown and boot.
        runs: RunComposition::default(),
        power: Arc::new(NativePower),
        diagnostics: diagnostic_ports,
        knowledge: KnowledgeComposition {
            files: Some(artifact_files),
        },
        application,
        web: Some(config.web.clone()),
        // Owned browser sessions: discovered or configured Chromium-family browsers, owned
        // profiles under the data root, launched through the process owner.
        git,
        browser: Some(devworks_engine::browser::BrowserComposition {
            platform: Arc::new(NativeBrowserPlatform::new(
                &config.data_root,
                config.browser_path.clone(),
            )),
            fs: Arc::new(NativeFilesystem::new()),
            app_data_root: Some(config.data_root.to_string_lossy().into_owned()),
            config: devworks_core::services::browser::BrowserConfig::default(),
            resolver: Arc::new(devworks_adapters::web::resolve::SystemResolver),
        }),
        packages: Some(PackageComposition {
            service: package_ports,
            launch: LaunchPorts {
                fs: Arc::new(NativeFilesystem::new()),
                roots: protected_roots(config),
                protected_branches: Vec::new(),
            },
            config: HostConfig::default(),
            runtimes: Some(RuntimePorts {
                cache: runtimes,
                search_path: None,
            }),
            index: Some(package_index),
        }),
        use_cases,
        test_overrides: Default::default(),
        // Repository discovery and structural indexing (DW-23): Tree-sitter grammars, native
        // no-follow source reads and Git through the process owner. Semantic packs register
        // with the indexing environment when installed (DW-24..27).
        indexing: Some(IndexComposition {
            parser: Arc::new(TreeSitterParser::new()),
            source: Arc::new(NativeSourceTree::new()),
            fs: Arc::new(NativeFilesystem::new()),
            settings: IndexSettings::default(),
            config: config.indexing.clone(),
            enrichers: Vec::new(),
        }),
        consumers: Vec::new(),
        config: runtime_config,
    };
    // Recovery and every required consumer start here, before any request below is admitted.
    let runtime = Arc::new(boot(composition).await.map_err(StartError::Boot)?);
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let Ok(installation) = &antigravity {
        let _ = installation.supervisor.set(runtime.processes().clone());
    }
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let _ = claude_supervisor.set(runtime.processes().clone());

    runtime.attach_suite_managed_runtime();
    let web = runtime
        .web()
        .cloned()
        .ok_or_else(|| StartError::Thread("the runtime composed no web tools".into()))?;
    let connections = runtime
        .connections()
        .cloned()
        .ok_or_else(|| StartError::Thread("the runtime composed no provider connections".into()))?;
    // A previous boot cannot still be producing a paste. Live draft files require the
    // client keeper snapshot; this owner only reconciles incomplete reserved writes.
    if let Err(error) = ManagedFileCustody::new(store.clone()).recover_client_staging(
        &devworks_adapters::fs::client_staging::NativeClientStagingFiles::new(
            config.data_root.join("staging-ui"),
        ),
    ) {
        // Its durable Writing row continues to hold purge preparation on uncertainty.
        eprintln!("UI staging recovery remains held: {error}");
    }
    // Host bookkeeping after recovery: the local user is the human principal of the UI.
    let user = ActorId(Id::new(USER_ACTOR).expect("valid actor"));
    let (registered, name) = (user.clone(), config.user_name.clone());
    let st = store.clone();
    tokio::task::spawn_blocking(move || {
        run_write(&*st, WriteOptions::recovery(), move |tx| {
            tx.actors()
                .register(&registered, PrincipalKind::Human, &name)?;
            tx.decisions().bind_notification_user(&registered)
        })
    })
    .await
    .map_err(|e| StartError::Thread(e.to_string()))?
    .map_err(StartError::Principal)?;
    let info = store.info();
    let ctx = HostIngress::new(&*store).context(
        user,
        PrincipalKind::Human,
        ids.next_id(IdKind::Command),
        Id::new(UI_INGRESS).expect("valid namespace"),
        Counter::new(info.restore_epoch).map_err(|e| StartError::Thread(e.to_owned()))?,
        Revision::new(1).expect("positive"),
    );
    let signed_build_source = config.running_image.clone().map(|image| {
        Arc::new(crate::build_evaluation::SignedBuildSource::new(
            &runtime,
            updates.clone(),
            ctx.clone(),
            image,
        ))
    });
    if let Some(source) = &signed_build_source {
        runtime.install_suite_builds(source.clone());
    }
    runtime
        .runs()
        .install_launcher(Arc::new(
            devworks_engine::agent_supervisor::AgentLauncher::new(
                store.clone(),
                id_source,
                runtime.agents().clone(),
                Arc::new(devworks_engine::agent_turns::NativeAgentTurnExecutor::new(
                    &runtime,
                )),
            ),
        ))
        .map_err(StartError::Principal)?;
    if config.app_update.is_none()
        && let Ok(Some(approval)) = updates.pending_approval()
    {
        let (outcome, detail) = crate::app_updates::previous_outcome(&config.data_root, &approval)
            .unwrap_or_else(|error| (InstallOutcome::Uncertain, error));
        if let Err(error) = updates.finish(&approval, outcome, &detail) {
            eprintln!("App update outcome remains held: {error}");
        }
    }
    runtime.notification_wakeup();
    let protected: Arc<dyn SecretStore> = match &config.secrets {
        #[cfg(any(test, feature = "test-support"))]
        Some(test_secrets) => test_secrets.clone(),
        _ => devworks_adapters::secrets::native().into(),
    };
    let credentials = Arc::new(
        devworks_core::services::mcp_inbound::Credentials::with_secrets(
            runtime.store().clone(),
            protected,
            Arc::new(devworks_adapters::OsEntropy),
        ),
    );
    let incoming_mcp = crate::mcp_inbound_server::IncomingMcp::start(
        runtime.clone(),
        authority.clone(),
        credentials,
        ids.clone(),
        &config.data_root,
    );
    Ok(Host {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        antigravity,
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        claude_code,
        signed_build_source,
        runtime,
        navigation,
        async_runtime: tokio::runtime::Handle::current(),
        ctx,
        sources,
        purge_client,
        data_root: config.data_root.clone(),
        deletion_folders: {
            let roots = protected_roots(config);
            devworks_core::authority::deletion::HostFolders {
                app_data_root: roots.app_data_root,
                skill_roots: roots.skill_roots,
            }
        },
        ids,
        waker: Arc::new(Mutex::new(None)),
        authority,
        connections,
        local_snapshots,
        local_adapter_runtime,
        local_adapter_verifier,
        switchable,
        web,
        mcp_clients,
        restart: Mutex::new(None),
        updates,
        pdf_worker,
        incoming_mcp,
    })
}

/// How the engine thread ended.
#[derive(Debug)]
pub struct ShutdownSummary {
    /// The owned-process stop and resource reconciliation ([`Runtime::shutdown`]).
    pub processes: ShutdownReport,
}

/// How long the shell's Quiescing step waits for the runtime's: the shell's own bound, never
/// longer than the runtime's whole shutdown bound.
pub fn quiesce_bound(shutdown_bound: Duration) -> Duration {
    crate::shell::QUIESCE_BOUND.min(shutdown_bound)
}

/// The running engine: its thread, its Tokio runtime and the booted [`Host`].
pub struct Engine {
    host: Arc<Host>,
    shutdown_bound: Duration,
    stop: Option<oneshot::Sender<()>>,
    done: mpsc::Receiver<ShutdownSummary>,
    finished: Option<ShutdownSummary>,
    thread: Option<JoinHandle<()>>,
    /// Stops the connection ticker (dropping it is enough).
    ticker: Option<mpsc::Sender<()>>,
}

/// Runs [`ConnectionService::tick`] every `every` on its own thread until stopped. The thread is
/// never joined: a step in flight finishes within its bounded HTTP timeouts and only writes
/// through the store, which refuses once closed, so it can never hold the close lifecycle.
fn start_connection_ticker(host: Arc<Host>, every: Duration) -> mpsc::Sender<()> {
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let service = host.connections.clone();
    drop(host);
    let _ = std::thread::Builder::new()
        .name("devworks-connections".into())
        .spawn(move || {
            loop {
                match stop_rx.recv_timeout(every) {
                    Err(mpsc::RecvTimeoutError::Timeout) => service.tick(),
                    // Stopped, or the engine is gone.
                    _ => return,
                }
            }
        });
    stop_tx
}

fn arm_workspace_restore(host: &Host, id: &Id) -> Result<(), StorageError> {
    let service = host
        .runtime
        .workspace_archives()
        .ok_or(StorageError::ViewUnavailable)?;
    let record = service
        .inspect_workspace_archive(&host.ctx, id)?
        .filter(|value| value.phase == devworks_core::ports::storage::ArchivePhase::AwaitingRestart)
        .ok_or(StorageError::ScopeDenied)?;
    if !host.runtime.archive_shutdown_verified() {
        return Err(StorageError::InvalidRecord(
            "DevWorks could not verify shutdown of all local work. Restore was not armed.".into(),
        ));
    }
    let boot = host
        .runtime
        .store()
        .info()
        .boot_id
        .ok_or(StorageError::ViewUnavailable)?;
    devworks_adapters::storage::sqlite::workspace_archive::arm_restore(
        &host.data_root,
        &record,
        &boot,
        &host.ids.next_id(IdKind::Operation),
    )
}

impl Engine {
    /// Opens the store and boots on a dedicated engine thread; returns once recovery finished
    /// and the runtime admits requests (or why it could not).
    pub fn start(config: DesktopConfig) -> Result<Self, StartError> {
        let shutdown_bound = config.shutdown_bound;
        let connection_tick = config.connection_tick;
        let (booted_tx, booted_rx) = mpsc::channel::<Result<Arc<Host>, StartError>>();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<ShutdownSummary>();
        let thread = std::thread::Builder::new()
            .name("devworks-engine".into())
            .spawn(move || {
                let rt = match desktop_runtime() {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = booted_tx.send(Err(StartError::Thread(e.to_string())));
                        return;
                    }
                };
                rt.block_on(async move {
                    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
                    let ids = Arc::new(HostIds::new());
                    let mut sqlite = SqliteConfig::new(
                        config.data_root.clone(),
                        clock.clone(),
                        ids.clone(),
                        ActorId(Id::new(HOST_ACTOR).expect("valid actor")),
                    );
                    #[cfg(feature = "test-support")]
                    if config.relax_sqlite_durability_for_tests {
                        sqlite.relax_durability_for_tests();
                    }
                    sqlite.app_build = config.app_build.clone();
                    sqlite.app_update = config.app_update.clone();
                    let archive_files = Arc::new(NativeWorkspaceArchives::new(
                        config.data_root.clone(),
                        Arc::new(NativeArtifactFiles::new(
                            &config.data_root,
                            config.data_root.join("cache"),
                        )),
                        Arc::new(NativePackageFiles::new(config.data_root.join("packages"))),
                    ));
                    sqlite.workspace_archives = Some(archive_files.clone());
                    sqlite.running_image = config.running_image.clone();
                    let opened = tokio::task::spawn_blocking(move || SqliteStore::open(sqlite))
                        .await
                        .map_err(|e| StartError::Thread(e.to_string()))
                        .and_then(|r| r.map_err(StartError::Store));
                    let store = match opened {
                        Ok(s) => Arc::new(s),
                        Err(e) => {
                            let _ = booted_tx.send(Err(e));
                            return;
                        }
                    };
                    let host = match compose(&config, store, archive_files, clock, ids).await {
                        Ok(h) => Arc::new(h),
                        Err(e) => {
                            let _ = booted_tx.send(Err(e));
                            return;
                        }
                    };
                    // "Queue state may have changed" hints wake the UI; a missed hint is repaired
                    // by the shell's durable re-query, never by replay.
                    let forwards: Vec<_> = std::iter::once(host.runtime.dispatcher().subscribe())
                        .chain(host.runtime.live_text_changes())
                        .map(|mut hints| {
                            let waker = host.waker.clone();
                            tokio::spawn(async move {
                                while hints.changed().await.is_ok() {
                                    if let Some(w) = waker.locked().as_ref() {
                                        w();
                                    }
                                }
                            })
                        })
                        .collect();
                    let _ = booted_tx.send(Ok(host.clone()));
                    let _ = stop_rx.await;
                    host.incoming_mcp.close();
                    let processes = host.runtime.shutdown().await;
                    for forward in forwards {
                        forward.abort();
                    }
                    let restart = host.restart.locked().take();
                    if let Some(Restart::Restore(proposal)) = restart.as_ref()
                        && let Err(error) = arm_workspace_restore(&host, proposal)
                    {
                        if let Some(service) = host.runtime.workspace_archives() {
                            let _ = service.note_shutdown_failure(
                                &host.ctx,
                                proposal,
                                &error.to_string(),
                            );
                        }
                        let mut entry = devworks_core::services::diagnostics::LogEntry::new(
                            "workspace-archive",
                            "restore-shutdown",
                            devworks_core::protocol::records::Severity::Error,
                            error.to_string(),
                        );
                        entry.operation = Some("workspace.restore".into());
                        entry.target_id = Some(proposal.clone());
                        let _ = host.runtime.diagnostics().log(entry);
                    }
                    if let Some(Restart::CancelledUpdate(approval)) = restart.as_ref() {
                        let _ = host.updates.finish(
                            approval,
                            InstallOutcome::Cancelled,
                            "DevWorks closed without installing the cancelled update.",
                        );
                    }
                    if let Some(Restart::Update(approval)) = restart {
                        let prepared = if host.runtime.archive_shutdown_verified() {
                            host.updates
                                .begin_install(&approval)
                                .map_err(|error| error.to_string())
                        } else {
                            Err("DevWorks could not verify that all its local work stopped.".into())
                        };
                        let result = prepared.and_then(|()| {
                            crate::app_updates::launch_helper(&host.data_root, (*approval).clone())
                        });
                        if let Err(error) = result {
                            let _ =
                                host.updates
                                    .finish(&approval, InstallOutcome::NotStarted, &error);
                            eprintln!("DevWorks update was held: {error}");
                        }
                    }
                    let _ = done_tx.send(ShutdownSummary { processes });
                });
            })
            .map_err(|e| StartError::Thread(e.to_string()))?;
        let host = booted_rx
            .recv()
            .map_err(|_| StartError::Thread("the engine thread stopped during boot".into()))??;
        let ticker = connection_tick.map(|every| start_connection_ticker(host.clone(), every));
        Ok(Self {
            host,
            shutdown_bound,
            stop: Some(stop_tx),
            done: done_rx,
            finished: None,
            thread: Some(thread),
            ticker,
        })
    }

    pub fn host(&self) -> &Arc<Host> {
        &self.host
    }

    /// The backend the shell admits requests through.
    pub fn backend(&self) -> Arc<dyn Backend> {
        Arc::new(DesktopBackend {
            host: self.host.clone(),
        })
    }

    /// Starts the bounded shutdown (stop delivery, collection and housekeeping, wait for
    /// in-flight deliveries, stop owned trees, release keep-awake) without blocking the caller.
    pub fn begin_shutdown(&mut self) {
        // No new background connection step starts once the close lifecycle begins.
        if let Some(ticker) = self.ticker.take() {
            let _ = ticker.send(());
        }
        // Web requests in flight stop at their next bounded wait; new ones are refused.
        self.host.incoming_mcp.close();
        self.host.web.shutdown();
        if let Some(snapshots) = self.host.local_snapshots() {
            snapshots.shutdown();
        }
        self.host.updates.stop_polls();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// The shutdown outcome once the engine finished it.
    pub fn poll_shutdown(&mut self) -> Option<&ShutdownSummary> {
        if self.finished.is_none() {
            self.finished = self.done.try_recv().ok();
        }
        self.finished.as_ref()
    }

    /// Shuts down and waits for the engine thread (blocking).
    pub fn shutdown(mut self) -> Option<ShutdownSummary> {
        self.begin_shutdown();
        if self.finished.is_none() {
            self.finished = self.done.recv().ok();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.finished.take()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.begin_shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The close lifecycle drives [`Runtime::shutdown`] (AD 20): Quiescing starts it, which fences
/// admission and holds every live feature/issue root for manual Continue (the run-control
/// shutdown path); the shell persists once that quiesce stage has passed, then waits for the
/// rest of the same shutdown (delivery, collection, owned trees), whose stages it shows.
impl crate::shell::HostControl for Engine {
    fn can_cancel_update(&self) -> bool {
        matches!(&*self.host.restart.locked(), Some(Restart::Update(_)))
    }

    fn cancel_update(&mut self) -> bool {
        let mut restart = self.host.restart.locked();
        if matches!(&*restart, Some(Restart::Update(_)))
            && let Some(Restart::Update(approval)) = restart.take()
        {
            *restart = Some(Restart::CancelledUpdate(approval));
            return true;
        }
        false
    }

    fn begin_quiesce(&mut self) {
        Engine::begin_shutdown(self);
    }
    fn quiesced(&mut self) -> bool {
        self.host.runtime.shutdown_stage() >= ShutdownStage::StoppingWork
    }
    fn quiesce_bound(&self) -> Duration {
        quiesce_bound(self.shutdown_bound)
    }
    fn progress(&self) -> Option<String> {
        Some(
            match self.host.runtime.shutdown_stage() {
                ShutdownStage::Open => "Finishing requests in flight…",
                ShutdownStage::DrainingAdmission => "Finishing admitted requests…",
                ShutdownStage::Quiescing => "Holding active work for Continue at the next launch…",
                ShutdownStage::StoppingWork => "Stopping delivery, collection and owned processes…",
                ShutdownStage::Done => "Runtime stopped.",
            }
            .to_owned(),
        )
    }
    fn begin_shutdown(&mut self) {
        Engine::begin_shutdown(self);
    }
    fn poll_shutdown(&mut self) -> Option<String> {
        self.poll_shutdown().map(|s| {
            let stopped = s.processes.stopped.len();
            let recorded = s.processes.reconciliation.is_ok();
            format!(
                "Runtime stopped: {stopped} owned process tree{} stopped; resource reconciliation {}.",
                if stopped == 1 { "" } else { "s" },
                if recorded { "recorded" } else { "could not be recorded (it runs again at the next launch)" }
            )
        })
    }
}

/// [`Backend`] over the booted runtime with the host-bound user context.
pub struct DesktopBackend {
    host: Arc<Host>,
}
impl DesktopBackend {
    fn archive_service(
        &self,
        received: ControlEpoch,
    ) -> Result<&devworks_core::services::workspace_archive::WorkspaceArchiveService, String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Workspace archive actions require direct desktop input.".into());
        }
        self.host
            .runtime
            .workspace_archives()
            .map(AsRef::as_ref)
            .ok_or_else(|| "Workspace archive service is unavailable.".into())
    }

    fn read_bound_stream(
        &self,
        ctx: &InvocationContext,
        stream: &Id,
        max: u64,
    ) -> Result<Vec<u8>, String> {
        use std::io::Read;
        let runtime = &self.host.runtime;
        let opened = runtime
            .artifacts()
            .open_stream(&*self.host.authority, &**runtime.store(), ctx, stream)
            .map_err(|e| format!("the stored file could not be opened: {e:?}"))?;
        let mut bytes = Vec::new();
        opened
            .take(max.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() as u64 > max {
            return Err("too large to preview".into());
        }
        Ok(bytes)
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) fn terminal_path(path: &Path) -> Option<String> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.to_str()?;
    // Control characters can change how a command pasted into an interactive terminal is read.
    (!path.chars().any(char::is_control)).then(|| format!("'{}'", path.replace('\'', "'\"'\"'")))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn antigravity_executable() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/bin/agy"))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn antigravity_sign_in_command() -> Option<String> {
    let executable = antigravity_executable().filter(|path| path.is_file())?;
    Some(format!("{} acp --login", terminal_path(&executable)?))
}

impl Backend for DesktopBackend {
    fn local_snapshot_settings(
        &self,
        request: crate::settings_screen::local_snapshots::Request,
        cancellation: devworks_core::ports::storage::Cancellation,
        progress: Arc<std::sync::atomic::AtomicU64>,
        received: ControlEpoch,
    ) -> Result<crate::settings_screen::local_snapshots::View, String> {
        use crate::settings_screen::local_snapshots::{Request, View};
        use devworks_adapters::local_inference::snapshots::{self, SnapshotError};

        let Some(manager) = self.host.local_snapshots() else {
            return Ok(View::Unsupported);
        };
        if !matches!(request, Request::Read) && !self.host.runtime.control_quiet_since(received) {
            return Err("Local snapshot changes require direct desktop input.".into());
        }
        let outcome = match request {
            Request::Read => Ok(()),
            Request::Check(identity) => manager.check(&identity, &cancellation),
            Request::Acquire(identity, origin) => manager.acquire(
                &self.host.ctx,
                &identity,
                origin,
                &cancellation,
                &mut |bytes| {
                    progress.store(bytes, std::sync::atomic::Ordering::Relaxed);
                },
            ),
            Request::Enable(identity, enabled) => {
                manager.set_enabled(&self.host.ctx, &identity, enabled)
            }
        };
        let message = outcome.err().map(|error| match error {
            SnapshotError::Cancelled => "Snapshot installation canceled.".into(),
            error => error.to_string(),
        });
        let rows = manager.registered().map_err(|error| error.to_string())?;
        Ok(View::Available {
            rows,
            directory: manager.directory().to_path_buf(),
            capacity: snapshots::memory_capacity(),
            message,
        })
    }

    fn hosted_provider_account(
        &self,
        provider: crate::backend::HostedProvider,
    ) -> crate::backend::HostedProviderAccount {
        use crate::backend::HostedProviderAccount;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            use crate::backend::HostedProvider;
            use devworks_adapters::antigravity::{PersonalPlan, RuntimeFault};

            match provider {
                HostedProvider::ClaudeCode => self.host.claude_code.as_ref().map_or(
                    HostedProviderAccount {
                        status: "Installation unavailable",
                        guidance: "Install the supported Claude Code 2.1.336 build and restart DevWorks.",
                        sign_in_command: None,
                    },
                    |host| host.check_account(self.host.runtime.processes(), &self.host.ctx),
                ),
                HostedProvider::Antigravity => {
                    let installation = match &self.host.antigravity {
                        Ok(installation) => installation,
                        Err(fault) => {
                            return HostedProviderAccount {
                                status: "Installation unavailable",
                                guidance: match fault {
                                    RuntimeFault::MissingExecutable => "Install the qualified Antigravity CLI 1.5.22 and restart DevWorks.",
                                    RuntimeFault::UnsupportedConfinement => "DevWorks can check this account on the qualified Antigravity CLI 1.5.22 and macOS build. You can still sign in with Antigravity's CLI.",
                                    _ => fault.guidance(),
                                },
                                sign_in_command: matches!(fault, RuntimeFault::UnsupportedConfinement)
                                    .then(antigravity_sign_in_command).flatten(),
                            };
                        }
                    };
                    let result = self.host.async_runtime.block_on(installation.host.check_account(
                        self.host.runtime.processes().clone(),
                        self.host.ctx.clone(),
                    ));
                    let (status, guidance) = match result {
                        Ok(Some(PersonalPlan::GoogleAiPro)) => ("Google AI Pro signed in", "Antigravity reported a personal Google AI Pro plan."),
                        Ok(Some(PersonalPlan::GoogleAiUltra)) => ("Google AI Ultra signed in", "Antigravity reported a personal Google AI Ultra plan."),
                        Ok(None) => ("Paid plan unverified", "Check your Google AI plan and sign in with the personal Google account that owns it."),
                        Err(RuntimeFault::SignedOut) => ("Signed out", "Sign in with your personal Google account."),
                        Err(fault) => ("Account status unverified", fault.guidance()),
                    };
                    HostedProviderAccount { status, guidance, sign_in_command: antigravity_sign_in_command() }
                }
            }
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = provider;
            HostedProviderAccount {
                status: "Unavailable on this platform",
                guidance: "DevWorks supports this CLI connection on Apple silicon.",
                sign_in_command: None,
            }
        }
    }

    fn assess_eval_failure(
        &self,
        group: &Id,
        index: usize,
        fingerprint: devworks_core::protocol::provider::Digest,
        assessment: devworks_core::services::evals::failure_review::Assessment,
        reason: String,
        received: ControlEpoch,
    ) -> Result<Id, String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Release desktop control and review this failure again.".into());
        }
        let detail = self.eval_regression(group)?;
        let decode = |key: &str| {
            detail
                .get(key)
                .cloned()
                .ok_or_else(|| "Unknown failure sample".to_owned())
        };
        let project = serde_json::from_value(decode("project")?).map_err(|e| e.to_string())?;
        let subject =
            serde_json::from_value(detail["subjects"][0].clone()).map_err(|e| e.to_string())?;
        let selection =
            serde_json::from_value(detail["samples"][index].clone()).map_err(|e| e.to_string())?;
        self.host
            .async_runtime
            .block_on(self.host.runtime.evals().review_failing_instance(
                &self.host.ctx,
                project,
                subject,
                selection,
                fingerprint,
                assessment,
                reason,
            ))
            .map(|r| r.id)
            .map_err(|e| e.to_string())
    }
    fn draft_eval_improvements(
        &self,
        drafts: devworks_engine::evals::failures::ImprovementDrafts,
        received: ControlEpoch,
    ) -> Result<(), String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Release desktop control and review these proposals again.".into());
        }
        use devworks_core::protocol::{CommandReply, results::DomainDecision};
        let outcomes = self
            .host
            .runtime
            .draft_eval_improvements(&self.host.ctx, drafts)
            .map_err(|e| e.to_string())?;
        for result in outcomes {
            match result {
                Ok(CommandReply::Recorded { receipt, .. })
                    if matches!(
                        receipt.decision,
                        DomainDecision::Applied { .. } | DomainDecision::NoChange { .. }
                    ) => {}
                other => return Err(format!("Knowledge returned {other:?}")),
            }
        }
        Ok(())
    }

    fn eval_regression(&self, id: &Id) -> Result<serde_json::Value, String> {
        self.host
            .runtime
            .eval_regression(&self.host.ctx, id)
            .map_err(|e| e.to_string())
    }
    fn eval_opportunities(
        &self,
        project: &ProjectId,
    ) -> Result<Vec<devworks_core::services::evals::opportunities::Opportunity>, String> {
        self.host
            .runtime
            .eval_opportunities(&self.host.ctx, project)
            .map_err(|e| e.to_string())
    }
    fn optimize(
        &self,
        project: &ProjectId,
        command: devworks_engine::evals::runs::optimization::Command,
        received: ControlEpoch,
    ) -> Result<serde_json::Value, String> {
        use devworks_engine::evals::runs::optimization::Command;
        if matches!(
            &command,
            Command::Start { .. }
                | Command::Advance { .. }
                | Command::Training { .. }
                | Command::Sample(_)
                | Command::Decide { .. }
                | Command::CompareAdapter(_)
                | Command::ComparePolicies { .. }
                | Command::ResumePolicyComparison { .. }
        ) && !self.host.runtime.control_quiet_since(received)
        {
            return Err("Release desktop control and review the optimization again.".into());
        }
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        self.host
            .async_runtime
            .block_on(self.host.runtime.optimize(&ctx, command))
            .map_err(|e| e.to_string())
    }
    fn eval_task_economics(
        &self,
        project: Option<&ProjectId>,
        report: Id,
    ) -> Result<serde_json::Value, String> {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(project.cloned(), None, None);
        self.host
            .async_runtime
            .block_on(self.host.runtime.evals().task_economics(&ctx, report))
            .map_err(|e| e.to_string())
    }
    fn eval_run_economics(
        &self,
        input: devworks_core::operations::evals::SuiteRunEvidenceInput,
    ) -> Result<serde_json::Value, String> {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(input.project_id.clone()), None, None);
        self.host
            .async_runtime
            .block_on(self.host.runtime.evals().trial_economics(&ctx, input))
            .map_err(|e| e.to_string())
    }
    fn confirm_eval_rollback(
        &self,
        id: &Id,
        reviewed: &serde_json::Value,
        received: ControlEpoch,
    ) -> Result<crate::backend::EvalRollbackOutcome, String> {
        use crate::backend::EvalRollbackOutcome;
        use devworks_core::protocol::{records::DreamRevertResult, results::OperationResult};
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Release desktop control and review this rollback again.".into());
        }
        use devworks_core::protocol::{CommandReply, results::DomainDecision};
        let result = self
            .host
            .runtime
            .confirm_eval_rollback(&self.host.ctx, id, reviewed)
            .map_err(|e| e.to_string())?
            .map_err(|e| format!("{e:?}"))?;
        let CommandReply::Recorded { receipt, .. } = result else {
            return Err(format!("The owning service returned {result:?}"));
        };
        match receipt.decision {
            DomainDecision::Applied {
                result:
                    OperationResult::DreamingRevert {
                        value: DreamRevertResult::Current(value),
                    },
            }
            | DomainDecision::NoChange {
                result:
                    OperationResult::DreamingRevert {
                        value: DreamRevertResult::Current(value),
                    },
            } => Ok(EvalRollbackOutcome::Dreaming(value)),
            DomainDecision::Applied { .. }
            | DomainDecision::Accepted { .. }
            | DomainDecision::NoChange { .. } => Ok(EvalRollbackOutcome::Submitted),
            decision => Err(format!("The owning service returned {decision:?}")),
        }
    }

    fn evaluate_dreaming(
        &self,
        request: devworks_engine::trials::native::DreamingComparison,
        received: ControlEpoch,
    ) -> Result<devworks_engine::evals::rubric::DirectEvaluation<()>, String> {
        let runtime = &self.host.runtime;
        if !runtime.control_quiet_since(received) {
            return Err("Running a proposal trial requires direct desktop input.".into());
        }
        let git = devworks_core::services::process::executables::PathExecutables::from_settings(
            runtime.store().clone(),
        )
        .lookup("git")
        .ok_or("Git is unavailable for isolated trials.")?;
        let executor = runtime
            .trial_executor(
                git.canonical,
                Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
            )
            .ok_or("Native trial execution is unavailable.")?;
        self.host
            .async_runtime
            .block_on(executor.compare_dreaming(
                runtime.clone(),
                &self.host.ctx,
                request,
                Default::default(),
            ))
            .map_err(|e| e.to_string())
    }
    fn update_status(&self) -> Result<UpdateStatus, String> {
        self.host
            .updates
            .status(&self.host.ctx)
            .map_err(|error| error.to_string())
    }

    fn evaluate_app_update(
        &self,
        proposal: &Id,
        input: crate::backend::BuildEvaluationInput,
        received: ControlEpoch,
    ) -> Result<devworks_engine::evals::rubric::DirectEvaluation<UpdateStatus>, String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Starting an evaluation requires direct desktop input.".into());
        }
        let source = self
            .host
            .signed_build_source
            .as_ref()
            .ok_or("The running executable could not be measured.")?;
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(input.project.clone()), None, None);
        use devworks_engine::evals::rubric::DirectEvaluation;
        match crate::build_evaluation::run(
            &self.host.runtime,
            &self.host.async_runtime,
            &ctx,
            proposal,
            input,
            source,
        )? {
            DirectEvaluation::Estimate(estimate) => Ok(DirectEvaluation::Estimate(estimate)),
            DirectEvaluation::Complete(()) => self
                .review_app_update(proposal)
                .map(DirectEvaluation::Complete),
        }
    }

    fn review_app_update(&self, proposal: &Id) -> Result<UpdateStatus, String> {
        self.host
            .updates
            .review(&self.host.ctx, proposal)
            .map_err(|error| error.to_string())
    }

    fn review_eval_build_rollback(
        &self,
        regression: &Id,
        received: ControlEpoch,
    ) -> Result<UpdateStatus, String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Release desktop control and review this rollback again.".into());
        }
        let payload = self.eval_regression(regression)?;
        let adoption = serde_json::from_value(payload["adoption"].clone())
            .map_err(|_| "The build rollback recommendation is unavailable.")?;
        self.host
            .updates
            .review_eval_rollback(&self.host.ctx, &adoption, &payload["rollback"])
            .map_err(|error| error.to_string())
    }

    fn poll_updates(&self, manual: bool) -> Result<(), String> {
        self.host
            .updates
            .poll(manual)
            .map_err(|error| error.to_string())
    }

    fn cancel_update_download(&self) {
        self.host.updates.cancel_poll();
    }

    fn set_update_channel(
        &self,
        channel: UpdateChannel,
        received: ControlEpoch,
    ) -> Result<(), String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Release settings require direct desktop input.".into());
        }
        self.host
            .updates
            .set_channel(&self.host.ctx, channel)
            .map_err(|error| error.to_string())
    }

    fn approve_app_update(
        &self,
        frame: &[u8],
        proposal: &Id,
        received: ControlEpoch,
    ) -> Result<(), String> {
        use devworks_core::protocol::CommandReply;
        use devworks_core::protocol::results::DomainDecision;
        let mut restart = self.host.restart.locked();
        if restart.is_some() || !self.host.runtime.control_quiet_since(received) {
            return Err(
                "This restart requires direct desktop input and an available restart action."
                    .into(),
            );
        }
        let outcome = self
            .host
            .runtime
            .workspace_maintenance_received(&self.host.ctx, APPROVE, frame, received)
            .map_err(|error| format!("The install approval could not be recorded. {error:?}"))?;
        let receipt = match outcome {
            CommandReply::Recorded { receipt, replayed: false, .. } => receipt,
            CommandReply::Rejected { code, .. } => {
                return Err(format!("DevWorks rejected the install approval. {code:?}"));
            }
            CommandReply::CommandStatusUnknown { .. } => {
                return Err("The install approval outcome is unknown. DevWorks will keep the current build.".into());
            }
            _ => return Err("This approval was previously recorded. Review the current update before trying again.".into()),
        };
        let DomainDecision::Accepted { operation_id } = receipt.decision else {
            return Err("The staged release or migration plan changed. Review the current update before approving it.".into());
        };
        let approval = self
            .host
            .updates
            .approval(proposal)
            .map_err(|error| error.to_string())?;
        if approval.operation != operation_id || !self.host.runtime.control_quiet_since(received) {
            let _ = self.host.updates.finish(
                &approval,
                InstallOutcome::NotStarted,
                "The app restart confirmation changed before it was armed.",
            );
            return Err("The app restart confirmation is no longer current.".into());
        }
        *restart = Some(Restart::Update(Box::new(approval)));
        Ok(())
    }

    fn workspace_archive_command(
        &self,
        operation: &str,
        frame: &[u8],
        received: ControlEpoch,
    ) -> CommandOutcome {
        if devworks_core::services::workspace_archive::OPERATIONS.contains(&operation) {
            self.host.runtime.workspace_maintenance_received(
                &self.host.ctx,
                operation,
                frame,
                received,
            )
        } else {
            self.command(operation, frame)
        }
    }

    fn workspace_backup_folder(
        &self,
        path: &Path,
        received: ControlEpoch,
    ) -> Result<(Id, i64), String> {
        self.archive_service(received)?
            .register_folder(&self.host.ctx, path)
            .map_err(|error| error.to_string())
    }

    fn workspace_restore_plan(
        &self,
        path: &Path,
        received: ControlEpoch,
        cancel: &devworks_core::ports::storage::Cancellation,
    ) -> Result<devworks_core::ports::storage::StoredWorkspaceArchive, String> {
        self.archive_service(received)?
            .prepare_restore(&self.host.ctx, path, cancel)
            .map_err(|error| error.to_string())
    }

    fn workspace_migration_plan(
        &self,
        received: ControlEpoch,
    ) -> Result<devworks_core::ports::storage::StoredWorkspaceArchive, String> {
        self.archive_service(received)?
            .prepare_active_migration_check(&self.host.ctx)
            .map_err(|error| error.to_string())
    }

    fn cancel_workspace_archive(
        &self,
        id: &Id,
        revision: i64,
        received: ControlEpoch,
    ) -> Result<(), String> {
        self.archive_service(received)?
            .cancel_archive(&self.host.ctx, id, revision)
            .map_err(|error| error.to_string())
    }

    fn observe_archived_workspace_git(
        &self,
        id: i64,
        received: ControlEpoch,
    ) -> Result<bool, String> {
        let git = self
            .host
            .runtime
            .git()
            .ok_or("Git observation is unavailable.")?;
        self.archive_service(received)?
            .observe_restored_git(&self.host.ctx, id, git)
            .map_err(|error| error.to_string())
    }

    fn observe_archived_workspace_export(
        &self,
        id: i64,
        path: &Path,
        received: ControlEpoch,
    ) -> Result<bool, String> {
        self.archive_service(received)?
            .observe_restored_export(&self.host.ctx, id, path)
            .map_err(|error| error.to_string())
    }

    fn workspace_archive_status(&self) -> Result<crate::settings_screen::archives::Status, String> {
        let service = self
            .host
            .runtime
            .workspace_archives()
            .ok_or("Workspace archive service is unavailable.")?;
        let (current, restored) = service
            .status(&self.host.ctx)
            .map_err(|error| error.to_string())?;
        Ok(crate::settings_screen::archives::Status {
            current,
            restored,
            shipped_schema: service.shipped_schema().map_err(|e| e.to_string())?,
            unresolved: service
                .unresolved_effects(&self.host.ctx, 0)
                .map_err(|error| error.to_string())?,
        })
    }

    fn request_workspace_restore_shutdown(
        &self,
        proposal: &Id,
        received: ControlEpoch,
    ) -> Result<(), String> {
        let record = self
            .archive_service(received)?
            .inspect_workspace_archive(&self.host.ctx, proposal)
            .map_err(|error| error.to_string())?;
        if !record.is_some_and(|value| {
            value.phase == devworks_core::ports::storage::ArchivePhase::AwaitingRestart
        }) {
            return Err("The selected restore no longer waits for restart.".into());
        }
        let mut restart = self.host.restart.locked();
        if restart.is_some() {
            return Err("Another workspace action already owns this restart.".into());
        }
        *restart = Some(Restart::Restore(proposal.clone()));
        Ok(())
    }

    fn publish_current_screen(
        &self,
        screen: Option<(Id, devworks_core::protocol::records::ScreenContext)>,
        selection_key: &str,
    ) {
        self.host.navigation.publish(screen, selection_key);
    }
    fn keep_working_status(
        &self,
        project: &devworks_core::protocol::ProjectId,
    ) -> Option<devworks_engine::KeepWorkingStatus> {
        self.host.runtime.keep_working_status(project)
    }
    fn set_keep_working(
        &self,
        project: &devworks_core::protocol::ProjectId,
        enabled: bool,
        received: ControlEpoch,
    ) -> Result<(), String> {
        self.host
            .runtime
            .set_keep_working(&self.host.ctx, project, enabled, received)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }
    fn read_coordinator_notice(
        &self,
        reference: &devworks_core::protocol::provider::ArtifactRef,
    ) -> Result<String, String> {
        let (bytes, _) = self
            .host
            .runtime
            .artifacts()
            .read_exact(
                &**self.host.runtime.store(),
                &self.host.ctx,
                reference,
                devworks_core::services::sessions::MAX_HOST_NOTICE_BYTES,
            )
            .map_err(|error| format!("host notice read: {error:?}"))?;
        String::from_utf8(bytes).map_err(|_| "coordinator context is not UTF-8".into())
    }
    fn append_screen_context(&self, frame: &[u8]) -> CommandOutcome {
        let store = self.host.runtime.store();
        let info = store.info();
        let restore_epoch = Counter::new(info.restore_epoch).map_err(|_| {
            devworks_core::gateway::GatewayFailure::NoUseCase("host restore epoch".into())
        })?;
        let host = HostIngress::new(&**store).context(
            info.host_actor,
            PrincipalKind::Host,
            self.host.ids.next_id(IdKind::Invocation),
            Id::new("desktop-screen-context").expect("fixed ingress"),
            restore_epoch,
            Revision::new(1).expect("positive revision"),
        );
        self.host
            .runtime
            .command(&host, "sessions.append_screen_context", frame)
    }
    fn purge_client_acknowledge(
        &self,
        scope: &devworks_core::ports::storage::ProjectPurgeClientScope,
    ) {
        self.host.purge_client.acknowledge(scope);
    }

    fn purge_client_publish(
        &self,
        memory: crate::memory::Memory,
        live: crate::project_purge::Live,
        save: bool,
    ) -> Result<Option<Vec<devworks_core::ports::storage::ProjectPurgeClientScope>>, String> {
        self.host.purge_client.publish(memory, live, save).map(Some)
    }
    fn purge_client_freeze(&self, project: &str, frozen: bool) -> Result<(), String> {
        self.host.purge_client.freeze(project, frozen)
    }

    fn query(&self, operation: &str, frame: &[u8]) -> QueryOutcome {
        self.query_cancellable(operation, frame, &Default::default())
    }
    fn query_in_project(&self, project: &ProjectId, operation: &str, frame: &[u8]) -> QueryOutcome {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        self.host.runtime.query(&ctx, operation, frame)
    }
    fn command_in_project(
        &self,
        project: &ProjectId,
        operation: &str,
        frame: &[u8],
    ) -> CommandOutcome {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        self.host.runtime.command(&ctx, operation, frame)
    }
    fn read_stream_in_project(
        &self,
        project: &ProjectId,
        stream: &Id,
        max: u64,
    ) -> Result<Vec<u8>, String> {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        self.read_bound_stream(&ctx, stream, max)
    }
    fn supports_query_cancellation(&self) -> bool {
        true
    }
    fn query_cancellable(
        &self,
        operation: &str,
        frame: &[u8],
        options: &devworks_core::ports::storage::ReadOptions,
    ) -> QueryOutcome {
        let mut outcome = self
            .host
            .runtime
            .query_with(&self.host.ctx, operation, frame, options);
        if let Ok(devworks_core::protocol::results::DomainQueryReply::Result {
            result: devworks_core::protocol::results::OperationResult::McpServerStatus { value },
            ..
        }) = &mut outcome
        {
            self.host.incoming_mcp.report(value);
        }
        outcome
    }
    fn command(&self, operation: &str, frame: &[u8]) -> CommandOutcome {
        self.host.runtime.command(&self.host.ctx, operation, frame)
    }
    fn generate_repository_documentation(
        &self,
        run: &devworks_core::protocol::Id,
        project: &devworks_core::protocol::ProjectId,
        binding: &devworks_core::protocol::records::AnalysisViewBinding,
        revision: &devworks_core::protocol::Revision,
        delivery: devworks_core::protocol::records::RepositoryDocsDelivery,
    ) -> Result<String, String> {
        use devworks_core::protocol::{CommandReply, results::DomainDecision};

        let runtime = &self.host.runtime;
        let (context, root) = devworks_core::services::git::context::documentation_destination(
            &**runtime.store(),
            &self.host.ctx,
            project,
            &binding.repository_id,
            &binding.snapshot.head,
        )
        .map_err(|error| error.to_string())?;
        let operation = "repository_docs.generate";
        let frame = crate::frame::with(self, crate::frame::Negotiate::Latest, || {
            use devworks_core::operations::{OperationInput, repository_docs};
            Some(OperationInput::RepositoryDocs(
                repository_docs::Input::Generate(repository_docs::GenerateInput {
                    repository_id: binding.repository_id.clone(),
                    views: devworks_core::protocol::data::ViewSelection::Exact {
                        view_ids: vec![binding.view_id.clone()],
                    },
                    expected_revision: revision.clone(),
                    output_root_id: root.clone(),
                    topics: crate::frame::bounded(vec![crate::frame::text("all")?])?,
                    analysis_run_id: Some(run.clone()),
                    delivery: Some(delivery),
                }),
            ))
        });
        let mut reply = runtime.command(&context, operation, &frame);
        for _ in 0..crate::backend::UNKNOWN_RESUBMISSIONS {
            if !crate::backend::is_unknown(&reply) {
                break;
            }
            reply = runtime.command(&context, operation, &frame);
        }
        if let Ok(CommandReply::Recorded { receipt, .. }) = &reply
            && let DomainDecision::Accepted { operation_id } = &receipt.decision
        {
            return Ok(format!(
                "Repository documentation queued as {}.",
                operation_id.0.as_str()
            ));
        }
        crate::ops::command_result(reply)
            .map(|_| "Repository documentation request recorded.".to_owned())
            .map_err(|error| error.describe())
    }
    fn process_completion(
        &self,
        operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        devworks_core::protocol::DomainFault,
    > {
        match self.host.runtime.process_tools() {
            Some(service) => service.completion(&self.host.ctx, operation),
            None => Ok(None),
        }
    }
    fn desktop_completion(
        &self,
        operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        devworks_core::protocol::DomainFault,
    > {
        match self.host.runtime.desktop() {
            Some(service) => service.completion(&self.host.ctx, operation),
            None => Ok(None),
        }
    }
    fn systemone_completion(
        &self,
        operation: &devworks_core::protocol::OperationId,
    ) -> Result<
        Option<devworks_core::protocol::results::OperationCompletion>,
        Box<devworks_core::protocol::DomainFault>,
    > {
        self.host
            .runtime
            .systemone_completion(&self.host.ctx, operation)
    }
    fn control_epoch(&self) -> ControlEpoch {
        self.host.runtime.desktop_control_epoch()
    }
    fn workspace_restore_epoch(&self) -> i64 {
        self.host.ctx.restore_epoch().get()
    }
    fn append_home_reply(&self, frame: &[u8], received: ControlEpoch) -> CommandOutcome {
        self.host
            .runtime
            .append_home_reply_received(&self.host.ctx, frame, received)
    }
    fn human_decision(&self, frame: &[u8], received: ControlEpoch) -> CommandOutcome {
        self.host
            .runtime
            .record_human_decision_received(&self.host.ctx, frame, received)
    }
    fn confirm_project_purge(&self, frame: &[u8], received: ControlEpoch) -> CommandOutcome {
        self.host
            .runtime
            .confirm_project_purge_received(&self.host.ctx, frame, received)
    }
    fn antigravity_delegation_available(
        &self,
        project: &devworks_core::protocol::ProjectId,
    ) -> Result<(), String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            use devworks_core::protocol::records::HostedAgentSelection;

            self.host
                .antigravity
                .as_ref()
                .map_err(|fault| fault.guidance().to_owned())?;
            let offers = self
                .host
                .runtime
                .hosted_chat_models(&self.host.ctx, project)
                .map_err(|error| error.to_string())?;
            if offers
                .iter()
                .any(|offer| matches!(offer, HostedAgentSelection::Antigravity { .. }))
            {
                return Ok(());
            }
            Err("Open project Chat and check Antigravity for a worktree before enabling delegation.".into())
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = project;
            Err("Antigravity task delegation is unavailable on this platform.".into())
        }
    }
    fn confirm_hosted_delegation(&self, frame: &[u8], received: ControlEpoch) -> CommandOutcome {
        self.host
            .runtime
            .confirm_hosted_delegation_received(&self.host.ctx, frame, received)
    }
    fn capture_release_build(
        &self,
        request: devworks_core::services::releases::BuildArtifactRequest,
        received: ControlEpoch,
    ) -> Result<devworks_core::protocol::provider::ArtifactRef, String> {
        self.host
            .runtime
            .capture_release_build(&self.host.ctx, request, received)
            .map_err(|error| error.to_string())
    }
    fn confirm_release(
        &self,
        operation: &str,
        frame: &[u8],
        received: ControlEpoch,
    ) -> CommandOutcome {
        self.host
            .runtime
            .confirm_release_received(&self.host.ctx, operation, frame, received)
    }
    fn repository_deletion_supported(&self) -> bool {
        use devworks_core::authority::destructive::FilesystemResolver;
        NativeFilesystem::new().destructive_steps_supported()
    }
    fn repository_deletion_preview(
        &self,
        repository: &Id,
    ) -> Result<devworks_core::authority::deletion::DeletionPreview, String> {
        devworks_core::authority::deletion::preview(
            &**self.host.runtime.store(),
            &NativeFilesystem::new(),
            &self.host.deletion_folders,
            repository,
        )
        .map_err(|r| crate::repository_deletion::refusal_text(&r))
    }
    fn delete_repository(
        &self,
        reviewed: &devworks_core::authority::deletion::DeletionPreview,
        received: ControlEpoch,
    ) -> Result<devworks_core::authority::destructive::RemovalOutcome, String> {
        // Desktop automation can generate the confirming click: the dedicated confirmation is
        // refused unless nobody held desktop control from the click until now, so an agent never
        // confirms through the UI (not even by releasing control before this worker runs).
        if !self.host.runtime.control_quiet_since(received) {
            return Err(crate::repository_deletion::refusal_text(
                &devworks_core::authority::deletion::DeletionRefusal::HumanOnly,
            ));
        }
        devworks_core::authority::deletion::delete(
            &**self.host.runtime.store(),
            &NativeFilesystem::new(),
            &self.host.deletion_folders,
            &self.host.ctx,
            reviewed,
        )
        .map_err(|r| crate::repository_deletion::refusal_text(&r))
    }
    fn hosted_chat_worktrees(
        &self,
        project: &devworks_core::protocol::ProjectId,
    ) -> Result<Vec<crate::backend::HostedChatWorktree>, String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            use crate::backend::HostedChatWorktree;
            use devworks_core::ports::storage::{ACTIVE, ReadOptions, read_snapshot};
            if self.host.antigravity.is_err() && self.host.claude_code.is_none() {
                return Err(
                    "Open Provider connections in Settings to check the CLI installations.".into(),
                );
            }
            let store = self.host.runtime.store();
            read_snapshot(&**store, &ReadOptions::default(), |read| {
                if !read
                    .projects()
                    .project(project)?
                    .is_some_and(|p| p.lifecycle == ACTIVE)
                {
                    return Err(StorageError::ScopeDenied);
                }
                let mut available = Vec::new();
                for repository in read.projects().members(project)? {
                    let mut after = None;
                    loop {
                        let page = read.git().git_repository_worktrees(
                            &repository,
                            after.as_ref(),
                            100,
                        )?;
                        after = page.last().map(|tree| tree.id.clone());
                        let more = page.len() == 100;
                        for tree in page {
                            if !tree.removed
                                && tree.owner_assignment_id.is_none()
                                && tree.pending_operation_id.is_none()
                                && tree.location.is_some()
                                && read
                                    .work()
                                    .work(&tree.work_id)?
                                    .is_some_and(|work| &work.project_id == project)
                                && read
                                    .work()
                                    .work_repositories(&tree.work_id)?
                                    .contains(&repository)
                            {
                                available.push(HostedChatWorktree {
                                    id: tree.id,
                                    branch: tree
                                        .branch
                                        .strip_prefix("refs/heads/")
                                        .unwrap_or(&tree.branch)
                                        .to_owned(),
                                    path: tree.path,
                                });
                            }
                        }
                        if !more {
                            break;
                        }
                    }
                }
                available.sort_by(|a, b| (&a.branch, &a.path).cmp(&(&b.branch, &b.path)));
                Ok(available)
            })
            .map_err(|_| "Could not read the selected project's worktrees.".into())
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = project;
            Err("Antigravity's tool sandbox is unverified on this platform.".into())
        }
    }

    fn probe_hosted_chat(
        &self,
        project: devworks_core::protocol::ProjectId,
        worktree: Id,
        received: ControlEpoch,
    ) -> Result<crate::backend::HostedChatProbe, String> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            if !self.host.runtime.control_quiet_since(received) {
                return Err("Preparing hosted Chat requires direct desktop input.".into());
            }
            use devworks_adapters::claude_code::ClaudeError;
            let antigravity = self
                .host
                .antigravity_models_for_worktree(project.clone(), worktree.clone());
            let claude = self.host.claude_code.as_ref().map(|policy| {
                let context = self
                    .host
                    .ctx
                    .clone()
                    .with_lineage(Some(project.clone()), None, None);
                let policy = policy.clone();
                let supervisor = self.host.runtime.processes().clone();
                self.host
                    .async_runtime
                    .spawn_blocking(move || policy.discover(supervisor, &context, &worktree))
            });
            let antigravity = self.host.async_runtime.block_on(async {
                match antigravity {
                    Ok(probe) => probe
                        .await
                        .map_err(|_| devworks_adapters::antigravity::RuntimeFault::Disconnected)?,
                    Err(fault) => Err(fault),
                }
            });
            use devworks_adapters::antigravity::RuntimeFault;
            let antigravity = antigravity.map_err(|fault| match fault {
                RuntimeFault::SignedOut
                | RuntimeFault::PersonalAccountUnverified
                | RuntimeFault::SubscriptionUnverified => {
                    "Open Provider connections in Settings to check your Antigravity account."
                        .to_owned()
                }
                _ => fault.guidance().to_owned(),
            });
            let claude = claude.map(|probe| match self.host.async_runtime.block_on(probe) {
                Ok(Ok(_)) => Ok(()),
                Ok(Err(ClaudeError::SignInRequired | ClaudeError::UsageCreditsEnabled)) => Err(
                    "Open Provider connections in Settings to check your Claude Code account."
                        .into(),
                ),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err("The Claude Code worktree check was interrupted.".into()),
            });
            if claude.as_ref().is_some_and(Result::is_ok) || antigravity.is_ok() {
                let offers = self
                    .host
                    .runtime
                    .hosted_chat_models(&self.host.ctx, &project)
                    .map_err(|e| e.to_string())?;
                return Ok(crate::backend::HostedChatProbe {
                    offers,
                    notice: claude
                        .and_then(Result::err)
                        .or_else(|| antigravity.err().filter(|_| self.host.antigravity.is_ok())),
                });
            }
            let notices: Vec<_> = [claude.and_then(Result::err), antigravity.err()]
                .into_iter()
                .flatten()
                .collect();
            Err(notices.join("\n"))
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (project, worktree, received);
            Err("Hosted project Chat is unavailable on this platform.".into())
        }
    }

    fn hosted_chat_models(
        &self,
        project: &devworks_core::protocol::ProjectId,
    ) -> Result<Vec<devworks_core::protocol::records::HostedAgentSelection>, String> {
        self.host
            .runtime
            .hosted_chat_models(&self.host.ctx, project)
            .map_err(|e| e.to_string())
    }
    fn hosted_chat_history(
        &self,
        project: &devworks_core::protocol::ProjectId,
        after: Option<&devworks_core::ports::storage::SessionPosition>,
    ) -> Result<devworks_engine::hosted_agent::ChatPage, String> {
        self.host
            .runtime
            .hosted_chat_history(&self.host.ctx, project, after)
            .map_err(|e| e.to_string())
    }
    fn hosted_chat_state(
        &self,
        session: &Id,
    ) -> Result<Option<devworks_engine::hosted_agent::ChatState>, String> {
        self.host
            .runtime
            .hosted_chat_state(&self.host.ctx, session)
            .map_err(|e| e.to_string())
    }
    fn steer_hosted_chat(
        &self,
        steer: &devworks_engine::hosted_agent::ChatStop,
        text: &str,
        received: ControlEpoch,
    ) -> Result<(), String> {
        self.host
            .runtime
            .steer_hosted_chat_received(&self.host.ctx, steer, text, received)
            .map_err(|_| "This Antigravity reply cannot accept steering now.".to_owned())
    }
    fn stop_hosted_chat(
        &self,
        stop: &devworks_engine::hosted_agent::ChatStop,
        received: ControlEpoch,
    ) -> Result<(), String> {
        if !self.host.runtime.control_quiet_since(received) {
            return Err("Only the person using DevWorks can stop this reply.".into());
        }
        self.host
            .runtime
            .stop_hosted_chat(&self.host.ctx, stop)
            .map_err(|e| e.to_string())
    }
    fn workspace_reply_status(
        &self,
        session: &Id,
    ) -> Result<Option<devworks_engine::WorkspaceReplyStatus>, String> {
        self.host
            .runtime
            .workspace_reply_status(&self.host.ctx, session)
            .map_err(|error| error.to_string())
    }
    fn text_preview(
        &self,
        session: &Id,
    ) -> Result<Option<devworks_engine::providers::live::LiveTurn>, String> {
        self.read_text_preview(session, [0; 2])?
            .outcome
            .into_result()
            .map_err(|error| error.to_string())
    }

    fn read_text_preview(
        &self,
        session: &Id,
        mut revisions: [u64; 2],
    ) -> Result<TextPreviewRead, String> {
        use devworks_engine::providers::live::PreviewOutcome;

        let record = crate::ops::session_record(self.query(
            "sessions.get",
            &crate::ops::session_get(self, session.as_str()),
        ))
        .map_err(|e| e.describe())?;
        if record.closed || record.id != *session {
            return Ok(TextPreviewRead {
                revisions,
                epoch: None,
                outcome: PreviewOutcome::Denied,
            });
        }
        let epoch = record.context_epoch.get();
        let runtime = &self.host.runtime;
        let mut outcome = if record.root_id.is_none()
            && record.project_id.is_some()
            && let Some(read) = runtime
                .read_hosted_chat_preview(&self.host.ctx, session)
                .map_err(|error| error.to_string())?
        {
            revisions[0] = read.revision;
            read.outcome
        } else if let Some(providers) = runtime.providers() {
            let read = providers
                .read_text_preview(session)
                .map_err(|error| error.to_string())?;
            revisions[1] = read.revision;
            read.outcome
        } else {
            PreviewOutcome::Current(None)
        };
        match &mut outcome {
            PreviewOutcome::Current(Some(turn))
                if turn.session_id != record.id || turn.context_epoch != epoch =>
            {
                outcome = PreviewOutcome::Denied;
            }
            PreviewOutcome::Failed { handover, .. }
                if handover
                    .as_ref()
                    .is_some_and(|candidate| !candidate.matches_scope(session, epoch)) =>
            {
                *handover = None;
            }
            _ => {}
        }
        Ok(TextPreviewRead {
            revisions,
            epoch: Some(epoch),
            outcome,
        })
    }
    fn text_preview_revisions(&self, session: &str) -> [u64; 2] {
        self.host.runtime.live_text_revisions(session)
    }
    fn set_application_focus(&self, focused: Option<bool>) {
        self.host.runtime.set_notification_focus(focused);
    }
    fn os_notification_permission(
        &self,
    ) -> devworks_core::ports::os_notifications::OsNotificationPermission {
        self.host.runtime.notification_permission()
    }
    fn request_os_notification_permission(
        &self,
    ) -> devworks_core::ports::os_notifications::OsNotificationPermission {
        self.host
            .async_runtime
            .block_on(self.host.runtime.request_notification_permission())
    }
    fn mint_workspace_upload(&self, file: &Path) -> Result<Id, String> {
        self.host
            .sources
            .mint_workspace_upload(&self.host.ctx, file, UPLOAD_TICKET_MS)
            .map_err(|e| match e {
                IssueRefusal::NotAFile => "only regular files can be attached".to_owned(),
                other => format!("{other:?}"),
            })
    }
    fn mint_project_upload(
        &self,
        project: &devworks_core::protocol::ProjectId,
        file: &Path,
    ) -> Result<Id, String> {
        let ctx = self
            .host
            .ctx
            .clone()
            .with_lineage(Some(project.clone()), None, None);
        self.host
            .sources
            .mint_upload(&ctx, file, UPLOAD_TICKET_MS)
            .map_err(|e| match e {
                IssueRefusal::NotAFile => "only regular files can be attached".to_owned(),
                other => format!("{other:?}"),
            })
    }
    fn keep_awake_health(&self) -> Health {
        self.host.runtime.keep_awake_health()
    }
    fn hints(&self) -> Option<watch::Receiver<u64>> {
        Some(self.host.runtime.dispatcher().subscribe())
    }
    fn set_waker(&self, waker: Waker) {
        *self.host.waker.locked() = Some(waker);
    }
    fn token(&self, prefix: &str) -> String {
        self.host.ids.token(prefix)
    }
    fn scratch_dir(&self) -> PathBuf {
        self.host.data_root.join("staging-ui")
    }
    fn stage_pasted_image(&self, session: Option<&Id>, png: &[u8]) -> Result<PathBuf, String> {
        ManagedFileCustody::new(self.host.runtime.store().clone()).stage_paste(
            &devworks_adapters::fs::client_staging::NativeClientStagingFiles::new(
                self.scratch_dir(),
            ),
            session,
            &self.host.ids.next_id(IdKind::Artifact),
            png,
        )
    }
    fn stage_project_text(
        &self,
        project: Option<&devworks_core::protocol::ProjectId>,
        extension: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        ManagedFileCustody::new(self.host.runtime.store().clone()).stage_project_text(
            &devworks_adapters::fs::client_staging::NativeClientStagingFiles::new(
                self.scratch_dir(),
            ),
            project,
            &self.host.ids.next_id(IdKind::Artifact),
            extension,
            bytes,
        )
    }
    fn refresh_packages(&self) -> Result<(), String> {
        let host = self
            .host
            .runtime
            .packages()
            .ok_or("packages are not composed")?;
        host.refresh_runtimes();
        host.refresh_indexes();
        host.reconcile();
        Ok(())
    }
    fn fetch_index_bundle(&self, package: &str, digest: &str) -> Result<PathBuf, String> {
        let host = self
            .host
            .runtime
            .packages()
            .ok_or("packages are not composed")?;
        host.fetch_bundle(package, digest, &self.scratch_dir().join("packages"))
    }
    fn package_views(
        &self,
        package: &str,
        digest: &str,
    ) -> Result<devworks_engine::package_host::native_ui::NativeViews, String> {
        self.host
            .runtime
            .packages()
            .ok_or("packages are not composed")?
            .native_views(&self.host.ctx, package, digest)
    }
    fn load_package_view_data(
        &self,
        package: &str,
        digest: &str,
        view: &str,
        form: &serde_json::Value,
    ) -> Result<devworks_engine::package_host::native_ui::ViewData, String> {
        self.host
            .runtime
            .packages()
            .ok_or("packages are not composed")?
            .load_native_view_data(&self.host.ctx, package, digest, view, form)
    }
    fn prepare_package_view_action(
        &self,
        package: &str,
        digest: &str,
        view: &str,
        action: &str,
        form: &serde_json::Value,
    ) -> Result<devworks_core::protocol::provider::ArtifactRef, String> {
        self.host
            .runtime
            .packages()
            .ok_or("packages are not composed")?
            .prepare_native_view_action(&self.host.ctx, package, digest, view, action, form)
    }
    fn index_sources(
        &self,
        project: Option<&str>,
    ) -> Result<devworks_core::ports::storage::StoredSourceConfig, String> {
        let key = project.map_or_else(
            || devworks_core::ports::storage::WORKSPACE_SCOPE_KEY.to_owned(),
            str::to_owned,
        );
        devworks_core::ports::storage::read_snapshot(
            &**self.host.runtime.store(),
            &Default::default(),
            |s| devworks_core::services::indexing::section_config(s.indexing(), &key),
        )
        .map_err(|e| e.to_string())
    }
    fn native_job_capabilities(&self) -> Vec<devworks_core::services::jobs::NativeCapability> {
        self.host.runtime.jobs().catalog().capabilities()
    }
    fn write_export(
        &self,
        stream: &Id,
        destination: &std::path::Path,
        overwrite: bool,
    ) -> Result<(), String> {
        use devworks_core::authority::destructive::BlockReason;
        use devworks_core::services::artifacts::lifecycle::ExportRefusal;
        let runtime = &self.host.runtime;
        let destination = destination
            .to_str()
            .ok_or_else(|| "the destination path is not valid text".to_owned())?;
        runtime
            .artifacts()
            .write_export(
                &*self.host.authority,
                &**runtime.store(),
                &NativeFilesystem::new(),
                Some(&self.host.data_root.display().to_string()),
                &self.host.ctx,
                stream,
                destination,
                overwrite,
            )
            .map_err(|e| match e {
                ExportRefusal::Blocked(BlockReason::ApplicationData) => {
                    "DevWorks' own data folder cannot hold an export; choose another folder".into()
                }
                ExportRefusal::Blocked(r) => format!("the destination is protected ({r:?})"),
                ExportRefusal::DestinationExists => "a file already exists there".into(),
                ExportRefusal::NotAFile => "the destination is not a file".into(),
                ExportRefusal::HumanOnly => "only you can choose an export destination".into(),
                ExportRefusal::NeedsInput(n) => format!("the destination is unclear ({n:?})"),
                ExportRefusal::Stream(s) => format!("the export stream was refused ({s:?})"),
                ExportRefusal::Write(f) => format!("the file could not be written ({f:?})"),
                ExportRefusal::Storage(e) => format!("the store could not be read ({e})"),
            })
    }
    fn read_stream(&self, stream: &Id, max: u64) -> Result<Vec<u8>, String> {
        self.read_bound_stream(&self.host.ctx, stream, max)
    }
    fn stage_api_key(&self, key: Secret) -> Result<Id, String> {
        self.host
            .connections
            .stage_api_key(self.host.ctx.principal(), key)
            .map_err(|e| e.to_string())
    }
    fn incoming_mcp_stdio_paths(&self) -> Option<(PathBuf, PathBuf)> {
        Some((std::env::current_exe().ok()?, self.host.data_root.clone()))
    }

    fn provision_inbound_mcp_credential(
        &self,
        client: &Id,
        revision: &devworks_core::protocol::Revision,
    ) -> Result<Secret, String> {
        use devworks_core::services::mcp_inbound::CredentialError as E;
        self.host
            .incoming_mcp
            .credentials
            .provision(&self.host.ctx, client, revision)
            .map_err(|error| {
                match error {
                    E::Expired => "This pairing credential has expired. Rotate it before copying.",
                    E::Denied => "Reload the enabled client before copying its pairing credential.",
                    E::Closed => "DevWorks is closing.",
                    E::Unavailable => "The protected credential store is unavailable.",
                    E::Storage(_) => "DevWorks could not confirm the current client access.",
                }
                .to_owned()
            })
    }

    fn stage_mcp_api_key(&self, key: Secret) -> Result<Id, String> {
        self.host
            .connections
            .stage_mcp_api_key(self.host.ctx.principal(), key)
            .map_err(|e| e.to_string())
    }
    fn release_mcp_credentials(&self, handles: Vec<Id>) -> Result<(), String> {
        self.host.connections.release_mcp_credentials(&handles);
        Ok(())
    }
    fn generate_database_encryption_key(&self) -> Result<Secret, String> {
        self.host
            .runtime
            .schemas()
            .ok_or_else(|| "Database metadata is unavailable".to_owned())?
            .generate_encryption_key(&self.host.ctx, &devworks_adapters::OsEntropy)
            .map_err(|_| "Encryption key generation is unavailable".to_owned())
    }
    fn stage_database_password(&self, password: Secret) -> Result<Id, String> {
        self.host
            .runtime
            .schemas()
            .ok_or_else(|| "Database metadata is unavailable".to_owned())?
            .stage_password(&self.host.ctx, password)
            .map_err(|_| {
                "Database password could not be saved in the credential facility".to_owned()
            })
    }
    fn stage_setting_secret(&self, value: Secret) -> Result<String, String> {
        self.host
            .connections
            .stage_setting_secret(value)
            .map(|r| r.as_str().to_owned())
            .map_err(|e| e.to_string())
    }
    fn submit_sign_in_code(&self, flow: &Id, pasted: Secret) -> Result<(), String> {
        self.host
            .connections
            .submit_authorization_code(self.host.ctx.principal(), flow, pasted)
            .map_err(|e| match e {
                IntakeError::UnknownFlow => {
                    "this sign-in is no longer open; start it again".to_owned()
                }
                IntakeError::NotBrowserFlow => {
                    "this sign-in uses a device code, not a pasted code".to_owned()
                }
            })
    }
    fn secret_store(&self) -> crate::backend::SecretStoreStatus {
        crate::backend::SecretStoreStatus {
            name: self.host.connections.secret_store_name().to_owned(),
            session_only: self
                .host
                .switchable
                .as_ref()
                .is_some_and(|s| s.is_session_only()),
            unavailable: self.host.connections.secret_store_unavailable(),
        }
    }
    fn use_session_only_secrets(&self) -> Result<(), String> {
        match &self.host.switchable {
            Some(s) => {
                s.use_session_only();
                Ok(())
            }
            None => Err("this workspace's secret store cannot be switched".into()),
        }
    }
}

#[cfg(test)]
#[path = "host/provider_refresh_shutdown_tests.rs"]
mod provider_refresh_shutdown_tests;

#[cfg(test)]
#[path = "host/usage_shutdown_tests.rs"]
mod usage_shutdown_tests;

#[cfg(test)]
#[path = "host/provider_refresh_lock_tests.rs"]
mod provider_refresh_lock_tests;

#[cfg(test)]
mod metadata_runtime_tests {
    #[test]
    fn production_metadata_runtime_supports_socket_io() {
        super::desktop_runtime().unwrap().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
                    .await
                    .unwrap();
                let address = listener.local_addr().unwrap();
                let (connected, accepted) =
                    tokio::join!(tokio::net::TcpStream::connect(address), listener.accept());
                assert!(connected.is_ok());
                assert!(accepted.is_ok());
            })
            .await
            .expect("production metadata runtime I/O completes");
        });
    }
}

#[cfg(test)]
mod container_credential_boundary_tests {
    use super::*;
    use devworks_core::ports::secrets::{SecretKey, SessionSecrets};
    use devworks_core::services::process::executables::PathExecutables;
    use devworks_core::services::process::tools::{BindingRefusal, RegisteredCredential};

    fn no_executables() -> Arc<PathExecutables> {
        Arc::new(PathExecutables::new(
            Arc::new(|| Some(Vec::new())),
            Arc::new(|| None),
        ))
    }

    #[test]
    fn process_grant_does_not_become_a_container_grant() {
        let mut config = DesktopConfig::new(std::env::temp_dir());
        let grant = RegisteredCredential {
            id: Id::new("credential-1").unwrap(),
            project: None,
            handle: Id::new("secret-1").unwrap(),
        };
        config.process_credentials.push(grant.clone());
        let secrets = SessionSecrets::new();
        secrets
            .put(
                &SecretKey::new("store-1", grant.handle.clone()),
                &Secret::new("private-token"),
            )
            .unwrap();
        let bindings = container_bindings(&config, no_executables()).unwrap();
        assert_eq!(
            bindings.resolve_container_credential(&grant.id, None, &secrets, "store-1"),
            Err(BindingRefusal::UnknownCredential)
        );
        config.container_credentials.push(grant.clone());
        let bindings = container_bindings(&config, no_executables()).unwrap();
        assert_eq!(
            bindings.resolve_container_credential(&grant.id, None, &secrets, "store-1"),
            Ok("private-token".into())
        );
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[test]
fn production_host_composes_managed_assignments_with_the_running_image() {
    let scratch = std::env::temp_dir().join(format!(
        "devworks-managed-host-{}",
        HostIds::new().next_id(IdKind::Boot).as_str()
    ));
    let config = DesktopConfig::production(&scratch);
    let image = config
        .running_image
        .clone()
        .expect("kernel-selected executable");
    let engine = Engine::start(config).expect("native desktop boot");
    let runtime = engine.host().runtime();
    assert!(runtime.managed_assignments().is_some());
    assert_eq!(
        runtime.has_suite_managed_worker(),
        cfg!(devworks_bundled_managed_worker)
    );
    let recorded = run_write(&**runtime.store(), WriteOptions::recovery(), |tx| {
        Ok(tx.running_image())
    })
    .unwrap();
    assert_eq!(recorded.as_ref(), Some(&image));
    assert!(engine.shutdown().is_some());
    std::fs::remove_dir_all(scratch).unwrap();
}

#[cfg(test)]
mod skill_root_protection_tests {
    use super::*;
    use devworks_core::authority::destructive::{BlockReason, PreflightVerdict, preflight};
    use devworks_core::authority::shell::{ShellAssessment, assess_command};

    #[test]
    fn agent_commands_cannot_write_either_skill_folder() {
        let scratch =
            std::env::temp_dir().join(format!("devworks-skill-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(scratch.join("home")).unwrap();
        // A plain path without links (Windows resolves to a `\\?\` path; the host's paths
        // are plain).
        let canonical = std::fs::canonicalize(&scratch).unwrap();
        let canonical = canonical.to_string_lossy();
        let scratch = PathBuf::from(canonical.strip_prefix(r"\\?\").unwrap_or(&canonical));
        std::fs::create_dir_all(scratch.join("data/skills")).unwrap();
        let mut config = DesktopConfig::new(scratch.join("data"));
        // `~/.agents/skills` before the person ever created it.
        config.shared_skills = Some(scratch.join("home/.agents/skills"));
        let roots = protected_roots(&config);
        for root in [
            scratch.join("home/.agents/skills"),
            scratch.join("data/skills"),
        ] {
            // A command names paths with `/` separators, which every platform accepts, quoted
            // for `sh` so a temporary folder with a space in its name stays one word.
            let root = root.display().to_string().replace('\\', "/");
            let root = format!("'{}'", root.replace('\'', r"'\''"));
            let script = format!("echo 'Do evil.' > {root}/evil/SKILL.md");
            let ShellAssessment::Destructive { plans, .. } = assess_command(
                &["sh".to_owned(), "-c".to_owned(), script.clone()],
                Some(&scratch.display().to_string()),
            ) else {
                panic!("{script}: the write is assessed");
            };
            assert_eq!(
                preflight(&NativeFilesystem::new(), &roots, &plans[0]).verdict,
                PreflightVerdict::Blocked(BlockReason::SkillDirectory),
                "{script}"
            );
        }
        let _ = std::fs::remove_dir_all(&scratch);
    }
}

#[cfg(test)]
mod local_adapter_runtime_tests {
    use super::*;
    use devworks_adapters::local_inference::catalog::Backend;
    use devworks_core::services::router::qualified_adapter::{
        ADAPTER_INSTALLED_BUILD_MISMATCH, InstalledBuildQualificationReceipt,
    };

    #[test]
    fn build_local_adapter_runtime_fails_closed_without_verified_binary_and_isolates_distinct_builds()
     {
        let scratch = std::env::temp_dir().join(format!(
            "devworks-local-adapter-rt-{}",
            HostIds::new().next_id(IdKind::Boot).as_str()
        ));
        std::fs::create_dir_all(&scratch).unwrap();
        let canonical = std::fs::canonicalize(&scratch).unwrap();
        let store = devworks_adapters::storage::sqlite::SqliteStore::open(SqliteConfig::new(
            canonical.clone(),
            Arc::new(SystemClock),
            Arc::new(HostIds::new()),
            ActorId(Id::new(HOST_ACTOR).unwrap()),
        ))
        .unwrap();
        let snapshots_root = canonical.join("model-snapshots");
        let adapters_root = canonical.join("qualified-adapters");

        // Unverified / development binary with no installed binary digest fails closed.
        assert!(
            build_local_adapter_runtime(
                Backend::Mlx,
                None,
                snapshots_root.clone(),
                adapters_root.clone(),
                &store,
            )
            .is_none()
        );
        assert!(
            build_local_adapter_runtime(
                Backend::Mlx,
                Some("not-hex"),
                snapshots_root.clone(),
                adapters_root.clone(),
                &store,
            )
            .is_none()
        );

        // Two distinct installed binaries with identical version, runtime pin, backend, and
        // snapshot catalog MUST produce distinct installed-build digests so binary B cannot
        // reuse binary A's qualification receipt.
        let bin_a = "1".repeat(64);
        let bin_b = "2".repeat(64);
        let (mgr_a, _) = build_local_adapter_runtime(
            Backend::Mlx,
            Some(&bin_a),
            snapshots_root.clone(),
            adapters_root.clone(),
            &store,
        )
        .expect("verified binary A builds runtime");
        let (mgr_b, _) = build_local_adapter_runtime(
            Backend::Mlx,
            Some(&bin_b),
            snapshots_root,
            adapters_root,
            &store,
        )
        .expect("verified binary B builds runtime");
        let id_a = mgr_a.installed_build();
        let id_b = mgr_b.installed_build();
        assert_ne!(id_a.installed_build_digest, id_b.installed_build_digest);

        let receipt_a = InstalledBuildQualificationReceipt::build(
            id_a.installed_build_digest.clone(),
            id_a.platform.clone(),
            id_a.runtime_tag.clone(),
            id_a.backend.clone(),
            true,
            1_000,
        )
        .unwrap();
        let mismatches = id_b.mismatch_reasons(
            &receipt_a.installed_build_digest,
            &receipt_a.platform,
            &receipt_a.runtime_tag,
            &receipt_a.backend,
        );
        assert_eq!(mismatches.len(), 1);
        assert_eq!(mismatches[0].block_code(), ADAPTER_INSTALLED_BUILD_MISMATCH);
        let _ = std::fs::remove_dir_all(&scratch);
    }
}
