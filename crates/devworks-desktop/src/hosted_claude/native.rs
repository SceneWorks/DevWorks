use super::{ClaudeLaunch, QualifiedClaudeHost};
use crate::backend::HostedProviderAccount;
use crate::hosted_antigravity::scoped_hosted_worktree;
use devworks_adapters::claude_code::{
    ClaudeCodeSession, ClaudeError, ClaudeSdkTool, ClaudeSessionOptions, MacClaudeProcessHost,
    PinnedClaudeBinary, new_session_id,
};
use devworks_adapters::fs::NativeFilesystem;
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{ApplicationStore, StoredGitWorktree, read_snapshot};
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId, Revision};
use devworks_core::services::process::{
    LaunchPolicy, ProcessSupervisor, ScopedCheckout, StopOutcome,
};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, require_delegation_enabled,
};
use devworks_engine::hosted_agent::HostedTurn;
use std::collections::HashMap;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) struct NativeClaudeHost {
    store: Arc<dyn ApplicationStore>,
    source: PathBuf,
    cache: PathBuf,
    binary: Mutex<Option<Arc<PinnedClaudeBinary>>>,
    profile: PathBuf,
    stage: tempfile::TempDir,
    roots: ProtectedRoots,
    offers: Mutex<HashMap<(ProjectId, Id), Vec<HostedAgentSelection>>>,
}

impl NativeClaudeHost {
    pub(crate) fn install(
        store: Arc<dyn ApplicationStore>,
        data_root: &Path,
        binary: &Path,
        profile: &Path,
        roots: ProtectedRoots,
    ) -> Result<Self, ClaudeError> {
        let data_root = data_root
            .canonicalize()
            .map_err(|_| ClaudeError::Unavailable)?;
        let stage = tempfile::Builder::new()
            .prefix("hosted-claude-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&data_root)
            .map_err(|_| ClaudeError::Unavailable)?;
        if !binary.is_file() {
            return Err(ClaudeError::Unavailable);
        }
        if !profile.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(profile)
                .map_err(|_| ClaudeError::Unavailable)?;
        }
        let profile = profile
            .canonicalize()
            .map_err(|_| ClaudeError::Unavailable)?;
        Ok(Self {
            store,
            source: binary.to_path_buf(),
            cache: data_root.join("claude-code/runtime"),
            binary: Mutex::new(None),
            profile,
            stage,
            roots,
            offers: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn check_account(&self, runtime: &tokio::runtime::Handle) -> HostedProviderAccount {
        use crate::host::terminal_path;
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;

        let Ok(binary) = self.binary() else {
            return HostedProviderAccount {
                status: "Installation unavailable",
                guidance: "Install the supported Claude Code 2.1.336 build and restart DevWorks.",
                sign_in_command: None,
            };
        };
        let sign_in_command = terminal_path(&self.profile)
            .zip(terminal_path(binary.path()))
            .map(|(profile, program)| {
                format!("CLAUDE_CONFIG_DIR={profile} {program} auth login --claudeai")
            });
        let auth = runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let mut command = tokio::process::Command::new(binary.path());
                command
                    .args(["--setting-sources", "", "auth", "status", "--json"])
                    .current_dir(self.stage.path())
                    .env_clear()
                    .env("CLAUDE_CONFIG_DIR", &self.profile)
                    .env("PATH", "/usr/bin:/bin") // dev-host: allow-path system tool lookup
                    .env("CI", "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                for name in ["HOME", "USER"] {
                    command.env(name, std::env::var_os(name)?);
                }
                let mut child = command.spawn().ok()?;
                let mut bytes = Vec::new();
                child
                    .stdout
                    .take()?
                    .take(16 * 1024 + 1)
                    .read_to_end(&mut bytes)
                    .await
                    .ok()?;
                if bytes.len() > 16 * 1024 {
                    return None;
                }
                let code = child.wait().await.ok()?.code()?;
                claude_account_status(code, &bytes, &self.profile)
            })
            .await
            .ok()
            .flatten()
        });
        let (status, guidance) = auth.unwrap_or((
            "Account status unverified",
            "Check Claude Code sign-in for the DevWorks profile, then check the account again.",
        ));
        HostedProviderAccount {
            status,
            guidance,
            sign_in_command,
        }
    }

    fn binary(&self) -> Result<Arc<PinnedClaudeBinary>, ClaudeError> {
        let mut binary = self.binary.locked();
        if let Some(pinned) = &*binary {
            return Ok(pinned.clone());
        }
        let pinned = Arc::new(PinnedClaudeBinary::cached(&self.source, &self.cache)?);
        *binary = Some(pinned.clone());
        Ok(pinned)
    }

    fn read_tree(&self, project: &ProjectId, id: &Id) -> Result<StoredGitWorktree, ClaudeError> {
        read_snapshot(&*self.store, &Default::default(), |read| {
            scoped_hosted_worktree(read, project, id)
        })
        .map_err(|_| ClaudeError::LaunchRefused)
    }

    fn profile_binding(&self) -> Result<Digest, ClaudeError> {
        // A directory replacement invalidates previously retained sessions.
        profile_binding(&self.profile, &*self.store)
    }

    pub(crate) fn discover(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        context: &InvocationContext,
        id: &Id,
    ) -> Result<Vec<HostedAgentSelection>, ClaudeError> {
        if !matches!(
            context.principal_kind(),
            PrincipalKind::Human | PrincipalKind::Host
        ) {
            return Err(ClaudeError::LaunchRefused);
        }
        let info = self.store.info();
        if context.store_id() != &info.store_id
            || context.restore_epoch().get() != info.restore_epoch
        {
            return Err(ClaudeError::LaunchRefused);
        }
        let project = context.project_id().ok_or(ClaudeError::LaunchRefused)?;
        let key = (project.clone(), id.clone());
        self.offers.locked().remove(&key);
        let tree = self.read_tree(project, id)?;
        if tree.owner_assignment_id.is_some() {
            return Err(ClaudeError::LaunchRefused);
        }
        let revision = Revision::try_from(tree.ownership_revision.to_string())
            .map_err(|_| ClaudeError::LaunchRefused)?;
        let binding = self.profile_binding()?;
        let host = self.process_host(project, None, binding)?;
        let options = ClaudeSessionOptions {
            worktree: PathBuf::from(&tree.path),
            checkout: Some(ScopedCheckout {
                id: id.clone(),
                revision: tree.revision,
            }),
            model: "default".into(),
            session_id: new_session_id()?,
            resume: false,
            tools: Vec::new(),
            sdk_tools: sdk_tools(),
        };
        let fs = NativeFilesystem::default();
        let policy = LaunchPolicy {
            fs: &fs,
            roots: &self.roots,
            protected_branches: &[],
        };
        let mut child = ClaudeCodeSession::start(supervisor, context, &policy, host, options)?;
        let result = child.subscription_models().map(|models| {
            models
                .iter()
                .filter_map(|model| Id::try_from(model.clone()).ok())
                .map(|model| HostedAgentSelection::ClaudeCode {
                    model,
                    worktree: Some(id.clone()),
                    worktree_revision: Some(revision.clone()),
                })
                .collect::<Vec<_>>()
        });
        if !matches!(child.stop(), StopOutcome::Reaped { .. }) {
            return Err(ClaudeError::UncertainStop);
        }
        let offers = result?;
        let current = self.read_tree(project, id)?;
        if current.revision != tree.revision || current.location != tree.location {
            return Err(ClaudeError::LaunchRefused);
        }
        self.offers.locked().insert(key, offers.clone());
        Ok(offers)
    }

    fn process_host(
        &self,
        project: &ProjectId,
        delegate: Option<HostedAgentSelection>,
        binding: Digest,
    ) -> Result<Arc<MacClaudeProcessHost>, ClaudeError> {
        let store = self.store.clone();
        let profile = self.profile.clone();
        let project = project.clone();
        MacClaudeProcessHost::new(
            self.binary()?,
            &self.profile,
            self.stage.path(),
            move |_, _, _| {
                if profile_binding(&profile, &*store)? != binding {
                    return Err(ClaudeError::LaunchRefused);
                }
                if let Some(selection) = &delegate {
                    let enabled = read_snapshot(&*store, &Default::default(), |read| {
                        Ok(
                            require_delegation_enabled(read.configuration(), &project, selection)
                                .is_ok(),
                        )
                    })
                    .map_err(|_| ClaudeError::LaunchRefused)?;
                    if !enabled {
                        return Err(ClaudeError::LaunchRefused);
                    }
                }
                Ok(())
            },
        )
        .map(Arc::new)
    }
}

fn claude_account_status(
    code: i32,
    bytes: &[u8],
    profile: &Path,
) -> Option<(&'static str, &'static str)> {
    let status: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if Path::new(status["configDirectory"].as_str()?) != profile {
        return None;
    }
    match (
        code,
        status["loggedIn"].as_bool()?,
        status["authMethod"].as_str()?,
    ) {
        (0, true, "claude.ai") => Some((
            "Claude account signed in",
            "Turn off Usage credits in Claude to use included plan usage in DevWorks.",
        )),
        (1, false, "none") => Some((
            "Signed out",
            "Sign in to your Claude account for the DevWorks profile.",
        )),
        (0, true, _) => Some((
            "Claude subscription sign-in required",
            "Sign in with your Claude account for subscription access.",
        )),
        _ => None,
    }
}

fn sdk_tools() -> Vec<ClaudeSdkTool> {
    vec![ClaudeSdkTool::ReadFile, ClaudeSdkTool::WriteFile]
}

fn profile_binding(profile: &Path, store: &dyn ApplicationStore) -> Result<Digest, ClaudeError> {
    let metadata = std::fs::symlink_metadata(profile).map_err(|_| ClaudeError::Unavailable)?;
    if !metadata.is_dir() || metadata.mode() & 0o077 != 0 {
        return Err(ClaudeError::LaunchRefused);
    }
    let info = store.info();
    let identity = serde_json::json!([
        info.store_id,
        info.restore_epoch,
        metadata.dev(),
        metadata.ino()
    ]);
    Digest::try_from(devworks_core::fingerprint::sha256_hex(
        identity.to_string().as_bytes(),
    ))
    .map_err(|_| ClaudeError::Unavailable)
}

impl HostedAgentCatalog for NativeClaudeHost {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        let mut options = self
            .offers
            .locked()
            .iter()
            .filter(|((owner, _), _)| owner == project)
            .flat_map(|(_, offers)| offers.iter())
            .map(|offer| match purpose {
                HostedAgentPurpose::Chat => offer.clone(),
                HostedAgentPurpose::Delegation => HostedAgentSelection::ClaudeCode {
                    model: offer.model().clone(),
                    worktree: None,
                    worktree_revision: None,
                },
            })
            .collect::<Vec<_>>();
        options.sort_by(|a, b| {
            (
                a.chat_checkout().map(|(id, _)| id.as_str()),
                a.model().as_str(),
            )
                .cmp(&(
                    b.chat_checkout().map(|(id, _)| id.as_str()),
                    b.model().as_str(),
                ))
        });
        options.dedup();
        options
    }
}

impl QualifiedClaudeHost for NativeClaudeHost {
    fn authorize(
        &self,
        context: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<ClaudeLaunch, ClaudeError> {
        let project = context.project_id().ok_or(ClaudeError::LaunchRefused)?;
        let (tree, delegate) = if let Some(assignment) = context.assignment_id() {
            let bound = context.worktree().ok_or(ClaudeError::LaunchRefused)?;
            let tree = self.read_tree(project, bound.id())?;
            if turn.selection.chat_checkout().is_some()
                || tree.owner_assignment_id.as_ref() != Some(assignment)
                || tree.owner_root_id.as_ref() != context.root_id()
                || &tree.owner != context.principal()
                || &tree.repository_id != bound.repository_id()
                || &tree.work_id != bound.work_id()
                || tree.ownership_revision != bound.ownership_revision()
            {
                return Err(ClaudeError::LaunchRefused);
            }
            (tree, Some(turn.selection.clone()))
        } else {
            let (id, revision) = turn
                .selection
                .chat_checkout()
                .ok_or(ClaudeError::LaunchRefused)?;
            let tree = self.read_tree(project, id)?;
            if tree.owner_assignment_id.is_some() || tree.ownership_revision != revision.get() {
                return Err(ClaudeError::LaunchRefused);
            }
            (tree, None)
        };
        let binding = self.profile_binding()?;
        Ok(ClaudeLaunch {
            host: self.process_host(project, delegate, binding.clone())?,
            worktree: PathBuf::from(tree.path),
            worktree_id: tree.id,
            login_binding: binding,
            tools: Vec::new(),
            sdk_tools: sdk_tools(),
            roots: self.roots.clone(),
            protected_branches: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(30 * 60),
        })
    }
}
