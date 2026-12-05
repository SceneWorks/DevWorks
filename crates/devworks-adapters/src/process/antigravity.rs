//! Launch contract for the vendor ACP runtime. Antigravity applies its own
//! terminal sandbox and permission rules to tool actions. Provider sign-in and
//! inference use the runtime's native networking.

use super::stdio::OwnedStdio;
use crate::antigravity::SessionAuthority;
use devworks_core::ports::process::ProcessError;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use devworks_core::ports::process::ProcessSpec;
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Paths captured by the native project owner. Resolve all of them before
/// mounting the workspace or registering a process.
pub struct AntigravityPaths<'a> {
    pub worktree: &'a Path,
    pub profile: &'a Path,
    pub account_home: &'a Path,
    pub temp: &'a Path,
}

/// Build ACP arguments without inheriting credentials, custom tools or proxy
/// settings from the DevWorks process. The starting directory and private
/// profile must remain separate from the CLI's writable temporary directory.
#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn hosted_spec(binary: &Path, paths: &AntigravityPaths<'_>) -> Result<ProcessSpec, ProcessError> {
    let binary = absolute(binary)?;
    canonical_directory(paths.worktree)?;
    let profile_text = canonical_directory(paths.profile)?;
    let home = canonical_directory(paths.account_home)?;
    let temporary = canonical_directory(paths.temp)?;
    let overlaps = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
    if profile_text.contains(['(', ')', '*'])
        || overlaps(paths.profile, paths.worktree)
        || overlaps(paths.profile, paths.temp)
    {
        return Err(ProcessError::EnforcementUnavailable(
            "Antigravity requires a distinct profile outside tool write roots".into(),
        ));
    }
    let settings = json!({
        "agentMode": "",
        "toolPermission": "request-review",
        "allowNonWorkspaceAccess": false,
        "enableTerminalSandbox": true,
        "useG1Credits": false,
        "permissions": {
            "allow": [],
            "ask": ["command(*)", "write_file(*)"],
            "deny": ["unsandboxed(*)", "mcp(*)", "read_url(*)", "execute_url(*)",
                format!("read_file({profile_text})"), format!("write_file({profile_text})")]
        }
    });
    let mut spec = ProcessSpec::new(&[
        binary.into(),
        format!("--settings={settings}"),
        "acp".into(),
        "--sandbox".into(),
        "--include-default-customizations=false".into(),
        "--disable-telemetry".into(),
        format!("--gemini-dir={profile_text}"),
        "--app-data-dir=antigravity-cli".into(),
        format!("--agent={}", profile_agent(profile_text)),
    ])
    .expect("nonempty Antigravity argv");
    // ACP supplies the actual worktree after the native ownership gate.
    spec.cwd = Some(PathBuf::from(temporary));
    spec.clear_env = true;
    spec.env = vec![
        ("HOME".into(), home.into()),
        ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()), // dev-host: allow-path system tool lookup
        ("TMPDIR".into(), temporary.into()),
    ];
    spec.capture_output = true;
    spec.pipe_stdin = true;
    Ok(spec)
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn profile_agent(profile: &str) -> String {
    let digest = devworks_core::fingerprint::sha256_hex(profile.as_bytes());
    format!("devworks-hosted-{}", &digest[..16])
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn private_profile_error(_: std::io::Error) -> ProcessError {
    ProcessError::EnforcementUnavailable(
        "Antigravity could not verify its DevWorks-owned permissions profile".into(),
    )
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn private_agent(profile: &Path) -> Result<(PathBuf, String), ProcessError> {
    let name = profile_agent(absolute(profile)?);
    let definition = format!(
        "---\nname: {name}\ndescription: DevWorks hosted workspace agent\nmainAgent: true\nsubagent: false\ninheritMcp: false\ninheritCustomizations: false\ncommandExecutionPolicy: sandbox\ntools: [read_file, write_file, edit_file, run_command]\n---\n\n# System Prompt\n\nUse the assigned worktree for the task. Ask questions in chat. Use the terminal sandbox for commands and wait for the client’s permission when requested.\n"
    );
    Ok((
        profile
            .join("config")
            .join("agents")
            .join(format!("{name}.md")),
        definition,
    ))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn read_profile_file(file: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, ProcessError> {
    use std::io::{ErrorKind, Read};
    use std::os::unix::fs::OpenOptionsExt;
    let input = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(file)
    {
        Ok(input) => input,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(private_profile_error(error)),
    };
    if !input.metadata().map_err(private_profile_error)?.is_file() {
        return Err(private_profile_error(std::io::Error::other(
            "profile entry is not a file",
        )));
    }
    let mut contents = Vec::new();
    input
        .take(max_bytes + 1)
        .read_to_end(&mut contents)
        .map_err(private_profile_error)?;
    if contents.len() as u64 > max_bytes {
        return Err(private_profile_error(std::io::Error::other(
            "profile entry exceeds the checked size",
        )));
    }
    Ok(Some(contents))
}

/// Read the managed definition without creating or repairing it.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn verify_private_agent(profile: &Path) -> Result<String, ProcessError> {
    let (file, definition) = private_agent(profile)?;
    for directory in [
        profile.join("config"),
        profile.join("config").join("agents"),
    ] {
        canonical_directory(&directory)?;
    }
    let actual = read_profile_file(&file, definition.len() as u64)?;
    if actual.as_deref() != Some(definition.as_bytes()) {
        return Err(private_profile_error(std::io::Error::other(
            "managed agent definition changed or is missing",
        )));
    }
    Ok(devworks_core::fingerprint::sha256_hex(
        definition.as_bytes(),
    ))
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn prepare_private_agent(profile: &Path) -> Result<(), ProcessError> {
    use std::io::{ErrorKind, Write};
    use std::os::unix::fs::DirBuilderExt;

    let config = profile.join("config");
    let agents = config.join("agents");
    for folder in [&config, &agents] {
        match std::fs::DirBuilder::new().mode(0o700).create(folder) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                canonical_directory(folder)?;
            }
            Err(error) => return Err(private_profile_error(error)),
        }
    }
    let (file, definition) = private_agent(profile)?;
    if !file.exists() {
        let mut stage = tempfile::NamedTempFile::new_in(&agents).map_err(private_profile_error)?;
        stage
            .write_all(definition.as_bytes())
            .map_err(private_profile_error)?;
        if let Err(error) = stage.persist_noclobber(&file)
            && error.error.kind() != ErrorKind::AlreadyExists
        {
            return Err(private_profile_error(error.error));
        }
    }
    verify_private_agent(profile).map(|_| ())
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn absolute(path: &Path) -> Result<&str, ProcessError> {
    path.to_str()
        .filter(|s| path.is_absolute() && !s.chars().any(char::is_control))
        .ok_or_else(|| ProcessError::EnforcementUnavailable("invalid Antigravity path".into()))
}

#[cfg(any(test, all(target_os = "macos", target_arch = "aarch64")))]
fn canonical_directory(path: &Path) -> Result<&str, ProcessError> {
    let text = absolute(path)?;
    if !path.is_dir() || !path.canonicalize().is_ok_and(|canonical| canonical == path) {
        return Err(ProcessError::EnforcementUnavailable(
            "Antigravity requires canonical workspace and profile directories".into(),
        ));
    }
    Ok(text)
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub use installation::PinnedAntigravity;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod installation {
    use super::*;
    use sha2::{Digest, Sha256};
    use std::fs::{File, Permissions};
    use std::io::{Read, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use tempfile::TempDir;

    /// Immutable private copy of the exact Google-signed build used during
    /// qualification. Keep it for the lifetime of its hosted processes.
    pub struct PinnedAntigravity {
        _directory: TempDir,
        binary: PathBuf,
    }

    impl PinnedAntigravity {
        pub fn stage(executable: &Path, private_parent: &Path) -> Result<Self, ProcessError> {
            // agy 1.5.22 macOS arm64, Google Developer ID EQHXZ8M8AV.
            const SIZE: u64 = 233_169_680;
            const SHA256: &str = "3c7890dbe3ecd9311ff89a0b68d82acc3438d4cdd1990e5c178b412e5ed0f90d";
            let refuse = |_| {
                ProcessError::EnforcementUnavailable(
                    "Antigravity installation differs from the qualified build".into(),
                )
            };
            absolute(executable)?;
            canonical_directory(private_parent)?;
            // Sandbox behavior is qualified against this exact macOS build.
            let build = Command::new("/usr/bin/sw_vers") // dev-host: allow-path macOS version utility
                .arg("-buildVersion")
                .env_clear()
                .output()
                .map_err(refuse)?;
            let sandbox_supported = Path::new("/usr/bin/sandbox-exec").is_file(); // dev-host: allow-path vendor sandbox primitive availability only
            if !build.status.success() || build.stdout != b"26A434\n" || !sandbox_supported {
                return Err(ProcessError::EnforcementUnavailable(
                    "Antigravity's tool sandbox is unverified on this macOS build".into(),
                ));
            }
            let input = File::open(executable).map_err(refuse)?;
            let attributes = input.metadata().map_err(refuse)?;
            if !attributes.is_file() || attributes.len() != SIZE {
                return Err(refuse(std::io::Error::other(
                    "unexpected installation size",
                )));
            }
            let directory = tempfile::Builder::new()
                .prefix("agy-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in(private_parent)
                .map_err(refuse)?;
            let binary = directory.path().join("agy");
            let mut output = File::create_new(&binary).map_err(refuse)?;
            let mut input = input.take(SIZE + 1);
            let mut digest = Sha256::new();
            let mut chunk = vec![0_u8; 128 * 1024];
            loop {
                let count = input.read(&mut chunk).map_err(refuse)?;
                if count == 0 {
                    break;
                }
                output.write_all(&chunk[..count]).map_err(refuse)?;
                digest.update(&chunk[..count]);
            }
            let actual: String = digest
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            if actual != SHA256 {
                return Err(refuse(std::io::Error::other(
                    "unexpected installation digest",
                )));
            }
            output
                .set_permissions(Permissions::from_mode(0o500))
                .map_err(refuse)?;
            Ok(Self {
                _directory: directory,
                binary,
            })
        }

        pub fn path(&self) -> &Path {
            &self.binary
        }
    }
}

/// Antigravity reads executable project customization before emitting tool
/// permission callbacks. Its CLI flag for default customizations does not
/// disable project hooks. Check each directory Antigravity can discover.
pub(crate) fn workspace_allows_hosted_launch(worktree: &Path) -> bool {
    fn absent(path: &Path) -> bool {
        std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    }

    let repository = worktree
        .ancestors()
        .find(|path| !absent(&path.join(".git")))
        .unwrap_or(worktree);
    worktree
        .ancestors()
        .take_while(|path| path.starts_with(repository))
        .all(|path| {
            [".agents", ".agent", "_agents", "_agent"]
                .into_iter()
                .all(|directory| {
                    let base = path.join(directory);
                    if absent(&base) {
                        return true;
                    }
                    if !std::fs::symlink_metadata(&base).is_ok_and(|attrs| attrs.is_dir()) {
                        return false;
                    }
                    ["hooks.json", "mcp_config.json", "plugins", "plugins.json"]
                        .into_iter()
                        .all(|entry| absent(&base.join(entry)))
                })
        })
}

/// Evidence of the exact settings and paths applied to a supervised native launch.
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[derive(Clone)]
pub struct AntigravityProfileStamp {
    binary: PathBuf,
    worktree: PathBuf,
    profile: PathBuf,
    account_home: PathBuf,
    temp: PathBuf,
    fingerprint: String,
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl AntigravityProfileStamp {
    fn capture(
        binary: &Path,
        paths: &AntigravityPaths<'_>,
        spec: &ProcessSpec,
    ) -> Result<Self, ProcessError> {
        let fingerprint = Self::fingerprint(binary, paths, spec)?;
        Ok(Self {
            binary: binary.to_owned(),
            worktree: paths.worktree.to_owned(),
            profile: paths.profile.to_owned(),
            account_home: paths.account_home.to_owned(),
            temp: paths.temp.to_owned(),
            fingerprint,
        })
    }

    fn fingerprint(
        binary: &Path,
        paths: &AntigravityPaths<'_>,
        spec: &ProcessSpec,
    ) -> Result<String, ProcessError> {
        use std::os::unix::fs::MetadataExt;
        let definition = verify_private_agent(paths.profile)?;
        let executable = binary.symlink_metadata().map_err(private_profile_error)?;
        if !executable.is_file() {
            return Err(private_profile_error(std::io::Error::other(
                "pinned executable changed",
            )));
        }
        let executable = (
            executable.len(),
            executable.mtime(),
            executable.mtime_nsec(),
        );
        let config = paths.profile.join("config");
        let agents = config.join("agents");
        let mut identity = Vec::new();
        for path in [
            binary,
            paths.worktree,
            paths.profile,
            paths.account_home,
            paths.temp,
            &config,
            &agents,
        ] {
            let attributes = path.symlink_metadata().map_err(private_profile_error)?;
            if attributes.file_type().is_symlink()
                || ([paths.profile, paths.temp, &config, &agents].contains(&path)
                    && attributes.mode() & 0o077 != 0)
            {
                return Err(private_profile_error(std::io::Error::other(
                    "profile identity or permissions changed",
                )));
            }
            identity.push((attributes.dev(), attributes.ino(), attributes.mode()));
        }
        let cli = paths.profile.join("antigravity-cli");
        if cli.symlink_metadata().is_ok() {
            canonical_directory(&cli)?;
        }
        let settings = [config.join("settings.json"), cli.join("settings.json")];
        let mut digests = Vec::new();
        for file in settings {
            let bytes = read_profile_file(&file, 32 * 1024)?;
            digests.push(bytes.as_deref().map(devworks_core::fingerprint::sha256_hex));
        }
        Ok(devworks_core::fingerprint::canonical_digest_or_text(
            &json!({
                "program":spec.program, "args":spec.args, "cwd":spec.cwd, "env":spec.env,
                "worktree":paths.worktree, "entryIdentities":identity, "executable":executable,
                "definition":definition,
                "settings":digests
            }),
        ))
    }

    /// Read the live launch's profile. This never prepares or rewrites provider configuration.
    pub fn verify(&self) -> Result<(), crate::antigravity::RuntimeFault> {
        let paths = AntigravityPaths {
            worktree: &self.worktree,
            profile: &self.profile,
            account_home: &self.account_home,
            temp: &self.temp,
        };
        self.verify_paths(&self.binary, &paths)
    }

    /// Reconcile a new desktop grant with the original launch before retaining its process.
    pub fn verify_grant(
        &self,
        pinned: &PinnedAntigravity,
        paths: &AntigravityPaths<'_>,
    ) -> Result<(), crate::antigravity::RuntimeFault> {
        self.verify_paths(pinned.path(), paths)
    }

    fn verify_paths(
        &self,
        binary: &Path,
        paths: &AntigravityPaths<'_>,
    ) -> Result<(), crate::antigravity::RuntimeFault> {
        use crate::antigravity::RuntimeFault;
        if !workspace_allows_hosted_launch(paths.worktree) {
            return Err(RuntimeFault::WorkspaceCustomization);
        }
        let spec = hosted_spec(binary, paths).map_err(|_| RuntimeFault::UnsupportedConfinement)?;
        let fingerprint = Self::fingerprint(binary, paths, &spec)
            .map_err(|_| RuntimeFault::UnsupportedConfinement)?;
        if fingerprint == self.fingerprint {
            Ok(())
        } else {
            Err(RuntimeFault::UnsupportedConfinement)
        }
    }
}

/// The host binds the process and its worktree to the same current authorization
/// after verifying the effective Antigravity sandbox and permission profile.
pub struct ScopedAntigravityLaunch {
    stdio: OwnedStdio,
    worktree: PathBuf,
    authority: Arc<dyn SessionAuthority>,
    live_vendor: bool,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    profile_stamp: Option<AntigravityProfileStamp>,
}

impl ScopedAntigravityLaunch {
    /// Read account evidence using an empty private directory and the same native account
    /// as project sessions. This path never exposes a session that can accept prompts.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub async fn check_account(
        supervisor: Arc<devworks_core::services::process::ProcessSupervisor>,
        context: devworks_core::context::InvocationContext,
        pinned: Arc<PinnedAntigravity>,
        account_home: PathBuf,
        scratch: PathBuf,
        roots: devworks_core::authority::destructive::ProtectedRoots,
        authority: Arc<dyn SessionAuthority>,
    ) -> Result<Option<crate::antigravity::PersonalPlan>, crate::antigravity::RuntimeFault> {
        use crate::antigravity::{AntigravitySession, RuntimeFault, SessionOpen};
        use devworks_core::context::PrincipalKind;
        use devworks_core::services::process::LaunchPolicy;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        if context.principal_kind() != PrincipalKind::Human || context.project_id().is_some() {
            return Err(RuntimeFault::StaleScope);
        }
        let (launch, _directory) =
            tokio::task::spawn_blocking(move || -> Result<_, RuntimeFault> {
                let directory = tempfile::Builder::new()
                    .prefix("account-")
                    .permissions(std::fs::Permissions::from_mode(0o700))
                    .tempdir_in(scratch)
                    .map_err(|_| RuntimeFault::LaunchRefused)?;
                let subdirectory = |name| -> Result<_, RuntimeFault> {
                    let path = directory.path().join(name);
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&path)
                        .map_err(|_| RuntimeFault::LaunchRefused)?;
                    Ok(path)
                };
                let worktree = subdirectory("empty")?;
                let profile = subdirectory("profile")?;
                let temp = subdirectory("tmp")?;
                let paths = AntigravityPaths {
                    worktree: &worktree,
                    profile: &profile,
                    account_home: &account_home,
                    temp: &temp,
                };
                let fs = crate::fs::NativeFilesystem::default();
                let policy = LaunchPolicy {
                    fs: &fs,
                    roots: &roots,
                    protected_branches: &[],
                };
                let launch =
                    Self::start_owned(supervisor, &context, &policy, &pinned, paths, authority)?;
                Ok((launch, directory))
            })
            .await
            .map_err(|_| RuntimeFault::StopUnverified { cause: None })??;
        let (events, mut feed) = tokio::sync::mpsc::channel(16);
        let drain = tokio::spawn(async move { while feed.recv().await.is_some() {} });
        let check = async {
            let session = AntigravitySession::open(launch, SessionOpen::default(), events).await?;
            let plan = session.info().personal_plan;
            session.close().await?;
            Ok(plan)
        };
        let result = check.await;
        drain.abort();
        result
    }

    /// Start the exact staged runtime through the existing native ownership
    /// service. Only its permission interpreter receives project tool grants.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn start(
        supervisor: Arc<devworks_core::services::process::ProcessSupervisor>,
        context: &devworks_core::context::InvocationContext,
        policy: &devworks_core::services::process::LaunchPolicy<'_>,
        pinned: &PinnedAntigravity,
        paths: AntigravityPaths<'_>,
        authority: Arc<dyn SessionAuthority>,
    ) -> Result<Self, crate::antigravity::RuntimeFault> {
        use crate::antigravity::RuntimeFault;

        use devworks_core::context::PrincipalKind;
        let can_discover = matches!(
            context.principal_kind(),
            PrincipalKind::Human | PrincipalKind::Host
        );
        if context.project_id().is_none() || (context.session_id().is_none() && !can_discover) {
            return Err(RuntimeFault::StaleScope);
        }
        Self::start_owned(supervisor, context, policy, pinned, paths, authority)
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    fn start_owned(
        supervisor: Arc<devworks_core::services::process::ProcessSupervisor>,
        context: &devworks_core::context::InvocationContext,
        policy: &devworks_core::services::process::LaunchPolicy<'_>,
        pinned: &PinnedAntigravity,
        paths: AntigravityPaths<'_>,
        authority: Arc<dyn SessionAuthority>,
    ) -> Result<Self, crate::antigravity::RuntimeFault> {
        use crate::antigravity::RuntimeFault;
        use devworks_core::services::process::{LaunchRefusal, LaunchRequest};
        use std::os::unix::fs::PermissionsExt;

        let generation = authority
            .current_generation()
            .ok_or(RuntimeFault::StaleScope)?;
        let spec =
            hosted_spec(pinned.path(), &paths).map_err(|_| RuntimeFault::UnsupportedConfinement)?;
        if !workspace_allows_hosted_launch(paths.worktree) {
            return Err(RuntimeFault::WorkspaceCustomization);
        }
        for private in [paths.profile, paths.temp] {
            let permissions = private
                .metadata()
                .map_err(|_| RuntimeFault::UnsupportedConfinement)?
                .permissions();
            if permissions.mode() & 0o077 != 0 {
                return Err(RuntimeFault::UnsupportedConfinement);
            }
        }
        prepare_private_agent(paths.profile).map_err(|_| RuntimeFault::UnsupportedConfinement)?;
        let stamp = AntigravityProfileStamp::capture(pinned.path(), &paths, &spec)
            .map_err(|_| RuntimeFault::UnsupportedConfinement)?;
        let process = supervisor
            .launch(
                context,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: false,
                },
                policy,
            )
            .map_err(|fault| match fault {
                LaunchRefusal::Spawn(ProcessError::EnforcementUnavailable(_)) => {
                    RuntimeFault::UnsupportedConfinement
                }
                LaunchRefusal::Spawn(ProcessError::Ownership(_))
                | LaunchRefusal::Storage(_)
                | LaunchRefusal::LateStopUnverified(_) => RuntimeFault::StopUnverified {
                    cause: Some(Box::new(RuntimeFault::LaunchRefused)),
                },
                _ => RuntimeFault::LaunchRefused,
            })?;
        let stdio = OwnedStdio::new(supervisor, process);
        if authority.current_generation().as_deref() != Some(&generation) {
            return match stdio.stop() {
                Ok(devworks_core::services::process::StopOutcome::Reaped { .. }) => {
                    Err(RuntimeFault::StaleScope)
                }
                _ => Err(RuntimeFault::StopUnverified {
                    cause: Some(Box::new(RuntimeFault::StaleScope)),
                }),
            };
        }
        Ok(Self {
            stdio,
            worktree: paths.worktree.to_owned(),
            authority,
            live_vendor: true,
            profile_stamp: Some(stamp),
        })
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    pub fn profile_stamp(&self) -> Option<&AntigravityProfileStamp> {
        self.profile_stamp.as_ref()
    }

    pub fn process_id(&self) -> &devworks_core::protocol::Id {
        self.stdio.id()
    }

    /// Fail before dispatch when this host cannot verify the vendor's tool
    /// sandbox, permission profile, and process ownership.
    pub fn native_boundary_unavailable() -> ProcessError {
        ProcessError::EnforcementUnavailable(
            "Antigravity tool sandbox and hosted permissions could not be verified".into(),
        )
    }

    pub(crate) fn into_parts(self) -> (OwnedStdio, PathBuf, Arc<dyn SessionAuthority>, bool) {
        (self.stdio, self.worktree, self.authority, self.live_vendor)
    }

    #[cfg(all(test, unix))]
    pub(crate) fn fixture(
        stdio: OwnedStdio,
        worktree: PathBuf,
        authority: Arc<dyn SessionAuthority>,
    ) -> Self {
        Self {
            stdio,
            worktree,
            authority,
            live_vendor: false,
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            profile_stamp: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn managed_agent_refuses_a_modified_definition() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().canonicalize().unwrap();
        prepare_private_agent(&profile).unwrap();
        prepare_private_agent(&profile).unwrap();
        let agent = profile_agent(profile.to_str().unwrap());
        let definition = profile
            .join("config")
            .join("agents")
            .join(format!("{agent}.md"));
        std::fs::write(definition, "changed").unwrap();
        assert!(prepare_private_agent(&profile).is_err());
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn retained_profile_refuses_drift_without_editing_or_recreating_configuration() {
        use std::os::unix::fs::DirBuilderExt;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let folder = |name| {
            let directory = root.join(name);
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&directory)
                .unwrap();
            directory
        };
        let worktree = folder("checkout");
        let profile = folder("profile");
        let temp = folder("temp");
        let binary = root.join("staged-agy");
        std::fs::write(&binary, "fixture executable").unwrap();
        let paths = AntigravityPaths {
            worktree: &worktree,
            profile: &profile,
            account_home: &root,
            temp: &temp,
        };
        let (definition, managed) = private_agent(&profile).unwrap();
        assert!(verify_private_agent(&profile).is_err());
        assert!(!definition.exists());

        prepare_private_agent(&profile).unwrap();
        let spec = hosted_spec(&binary, &paths).unwrap();
        let seal = AntigravityProfileStamp::capture(&binary, &paths, &spec).unwrap();
        assert!(seal.verify().is_ok());

        let config = profile.join("config").join("settings.json");
        std::fs::write(&config, r#"{"toolPermission":"always-proceed"}"#).unwrap();
        assert!(seal.verify().is_err());
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            r#"{"toolPermission":"always-proceed"}"#
        );
        std::fs::remove_file(&config).unwrap();

        std::fs::write(&definition, "changed").unwrap();
        assert!(seal.verify().is_err());
        assert_eq!(std::fs::read_to_string(&definition).unwrap(), "changed");
        std::fs::write(&definition, managed).unwrap();
        assert!(seal.verify().is_ok());
        std::fs::remove_file(&definition).unwrap();
        assert!(seal.verify().is_err());
        assert!(!definition.exists());
    }

    #[test]
    fn workspace_customizations_are_checked_through_the_repository_root() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join(".git")).unwrap();
        let workspace = root.path().join("nested");
        std::fs::create_dir(&workspace).unwrap();
        let legacy = root.path().join("_agent");
        std::fs::create_dir(&legacy).unwrap();
        std::fs::write(legacy.join("AGENTS.md"), "Project rules").unwrap();
        assert!(workspace_allows_hosted_launch(&workspace));
        std::fs::write(legacy.join("hooks.json"), "{}").unwrap();
        assert!(!workspace_allows_hosted_launch(&workspace));
    }

    #[test]
    fn hosted_spec_passes_only_owned_profile_and_uses_the_native_login() {
        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let folder = |name| {
            let directory = root.join(name);
            std::fs::create_dir(&directory).unwrap();
            directory
        };
        let worktree = folder("worktree");
        let profile = folder("profile");
        let temp = folder("temp");
        let mut paths = AntigravityPaths {
            worktree: &worktree,
            profile: &profile,
            temp: &temp,
            account_home: &root,
        };
        let spec = hosted_spec(&root.join("agy"), &paths).unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(spec.args[0].strip_prefix("--settings=").unwrap()).unwrap();
        assert_eq!(settings["enableTerminalSandbox"], true);
        assert_eq!(settings["useG1Credits"], false);
        assert_eq!(settings["toolPermission"], "request-review");
        assert_eq!(spec.cwd.as_deref(), Some(temp.as_path()));
        assert!(
            spec.args
                .iter()
                .any(|arg| arg == &format!("--agent={}", profile_agent(profile.to_str().unwrap())))
        );
        assert!(spec.clear_env && spec.capture_output && spec.pipe_stdin);
        assert_eq!(
            spec.args[1..5],
            [
                "acp",
                "--sandbox",
                "--include-default-customizations=false",
                "--disable-telemetry"
            ]
        );
        paths.profile = &worktree;
        assert!(hosted_spec(&root.join("agy"), &paths).is_err());
    }
}
