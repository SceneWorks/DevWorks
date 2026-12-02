//! Desktop-owned installation and pre-prompt project model discovery.
use super::*;
use devworks_core::context::PrincipalKind;
use devworks_core::ports::storage::{ACTIVE, ReadSnapshot, StoredGitWorktree};
use devworks_core::services::git::context::{AssignmentCheckout, assignment_worktree};
use std::collections::HashMap;

/// Resolved from native desktop settings and a verified installed executable.
pub struct NativeAntigravitySettings {
    pub pinned: Arc<PinnedAntigravity>,
    pub profile: PathBuf,
    pub account_home: PathBuf,
    pub temp: PathBuf,
    pub roots: ProtectedRoots,
    pub protected_branches: Vec<String>,
    pub turn_limit: Duration,
}

pub struct NativeAntigravityHost {
    store: Arc<dyn ApplicationStore>,
    settings: NativeAntigravitySettings,
    projects: Mutex<HashMap<ProjectId, ProjectOffer>>,
}

#[derive(Clone)]
struct ProjectOffer {
    worktree: StoredGitWorktree,
    models: Vec<HostedAgentSelection>,
}

impl NativeAntigravityHost {
    pub fn new(store: Arc<dyn ApplicationStore>, settings: NativeAntigravitySettings) -> Self {
        Self {
            store,
            settings,
            projects: Mutex::new(HashMap::new()),
        }
    }

    /// Called by the trusted desktop project configuration action. This uses the same isolated
    /// executable, profile, and process owner as hosted turns, through the pre-prompt handshake.
    pub async fn discover_project(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        context: &InvocationContext,
        worktree: &Id,
    ) -> Result<Vec<HostedAgentSelection>, RuntimeFault> {
        if !matches!(
            context.principal_kind(),
            PrincipalKind::Human | PrincipalKind::Host
        ) {
            return Err(RuntimeFault::StaleScope);
        }
        let info = self.store.info();
        if context.store_id() != &info.store_id
            || context.restore_epoch().get() != info.restore_epoch
        {
            return Err(RuntimeFault::StaleScope);
        }
        let project = context.project_id().ok_or(RuntimeFault::StaleScope)?;
        let tree = self.read_tree(project, worktree)?;
        if tree.owner_assignment_id.is_some() {
            return Err(RuntimeFault::StaleScope);
        }
        self.projects.locked().remove(project);
        let deadline = Instant::now() + Duration::from_secs(90);
        let (_stop, stop) = watch::channel(false);
        let owner = Arc::new(Authority {
            generation: context.invocation_id().as_str().to_owned(),
            stop,
            deadline: OnceLock::from(deadline),
            paid_session: OnceLock::new(),
            dispatch: OnceLock::new(),
            receipt: Mutex::new(None),
        });
        let (launch, _pinned) = start_native(
            supervisor,
            context.clone(),
            self.launch(&tree, deadline),
            owner,
        )
        .await?;
        let (send, mut feed) = mpsc::channel(128);
        // The probe consumes capability updates without exposing them to a task or the Chat UI.
        let feed_task = tokio::spawn(async move { while feed.recv().await.is_some() {} });
        let opened = AntigravitySession::open(launch, SessionOpen::default(), send).await;
        let result = match opened {
            Ok(session) => {
                let result = discover_models(&session).await;
                session.close().await.and(result)
            }
            Err(fault) => Err(fault),
        };
        feed_task.abort();
        let models = result?;
        if !same_checkout(&tree, &self.read_tree(project, worktree)?) {
            return Err(RuntimeFault::StaleScope);
        }
        self.projects.locked().insert(
            project.clone(),
            ProjectOffer {
                worktree: tree,
                models: models.clone(),
            },
        );
        Ok(models)
    }

    fn read_tree(
        &self,
        project: &ProjectId,
        worktree: &Id,
    ) -> Result<StoredGitWorktree, RuntimeFault> {
        read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            scope_tree(read, project, worktree)
        })
        .map_err(|_| RuntimeFault::StaleScope)
    }

    fn launch(&self, tree: &StoredGitWorktree, deadline: Instant) -> AntigravityLaunch {
        AntigravityLaunch {
            pinned: self.settings.pinned.clone(),
            worktree: PathBuf::from(&tree.path),
            worktree_id: tree.id.clone(),
            profile: self.settings.profile.clone(),
            account_home: self.settings.account_home.clone(),
            temp: self.settings.temp.clone(),
            roots: self.settings.roots.clone(),
            protected_branches: self.settings.protected_branches.clone(),
            deadline,
        }
    }
}

impl HostedAgentCatalog for NativeAntigravityHost {
    fn offers(
        &self,
        project: &ProjectId,
        _purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        self.projects
            .locked()
            .get(project)
            .map(|offer| offer.models.clone())
            .unwrap_or_default()
    }
}

impl QualifiedAntigravityHost for NativeAntigravityHost {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<AntigravityLaunch, RuntimeFault> {
        let project = ctx.project_id().ok_or(RuntimeFault::StaleScope)?;
        let offer = self
            .projects
            .locked()
            .get(project)
            .cloned()
            .ok_or(RuntimeFault::UnsupportedCapability)?;
        if !matches!(turn.selection, HostedAgentSelection::Antigravity { .. })
            || !offer.models.iter().any(|candidate| {
                candidate.model() == turn.selection.model()
                    && candidate.thinking() == turn.selection.thinking()
            })
        {
            return Err(RuntimeFault::UnsupportedCapability);
        }
        let tree = read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            if ctx.assignment_id().is_some() {
                let resolved = assignment_worktree(read, ctx, AssignmentCheckout::default())?;
                let bound = ctx
                    .worktree()
                    .or_else(|| resolved.as_ref()?.worktree())
                    .ok_or(StorageError::ScopeDenied)?;
                let tree = scope_tree(read, project, bound.id())?;
                if tree.owner_assignment_id.as_ref() != ctx.assignment_id()
                    || tree.owner_root_id.as_ref() != ctx.root_id()
                    || &tree.owner != ctx.principal()
                    || &tree.repository_id != bound.repository_id()
                    || &tree.work_id != bound.work_id()
                    || tree.ownership_revision != bound.ownership_revision()
                {
                    return Err(StorageError::ScopeDenied);
                }
                Ok(tree)
            } else {
                let tree = scope_tree(read, project, &offer.worktree.id)?;
                if tree.owner_assignment_id.is_some() || !same_checkout(&tree, &offer.worktree) {
                    return Err(StorageError::ScopeDenied);
                }
                Ok(tree)
            }
        })
        .map_err(|_| RuntimeFault::StaleScope)?;
        Ok(self.launch(&tree, Instant::now() + self.settings.turn_limit))
    }
}

fn same_checkout(first: &StoredGitWorktree, second: &StoredGitWorktree) -> bool {
    first.id == second.id
        && first.path == second.path
        && first.repository_id == second.repository_id
        && first.work_id == second.work_id
        && first.location == second.location
        && first.ownership_revision == second.ownership_revision
}

fn scope_tree(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    worktree: &Id,
) -> Result<StoredGitWorktree, StorageError> {
    let tree = read
        .git()
        .git_worktree(worktree)?
        .ok_or(StorageError::ScopeDenied)?;
    let work = read
        .work()
        .work(&tree.work_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if !read
        .projects()
        .project(project)?
        .is_some_and(|project| project.lifecycle == ACTIVE)
        || tree.removed
        || tree.pending_operation_id.is_some()
        || tree.location.is_none()
        || &work.project_id != project
        || !read
            .projects()
            .members(project)?
            .contains(&tree.repository_id)
        || !read
            .work()
            .work_repositories(&tree.work_id)?
            .contains(&tree.repository_id)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(tree)
}

async fn discover_models(
    session: &AntigravitySession,
) -> Result<Vec<HostedAgentSelection>, RuntimeFault> {
    let info = session.info();
    if info.personal_plan.is_none() {
        return Err(RuntimeFault::SubscriptionUnverified);
    }
    let candidates = options(&info.config_options, "model");
    let mut models = Vec::new();
    for model in candidates
        .into_iter()
        .filter(|id| id.as_str().starts_with("gemini-"))
    {
        select_option(session, "model", &model).await?;
        models.push(HostedAgentSelection::Antigravity {
            model: model.clone(),
            thinking: None,
        });
        for thinking in options(&session.info().config_options, "thought_level") {
            models.push(HostedAgentSelection::Antigravity {
                model: model.clone(),
                thinking: Some(thinking),
            });
        }
    }
    if models.is_empty() {
        return Err(RuntimeFault::ModelsUnavailable);
    }
    Ok(models)
}

fn options(configuration: &[Value], id: &str) -> Vec<Id> {
    let mut matching = configuration
        .iter()
        .filter(|entry| entry["id"] == id && entry["type"] == "select");
    let Some(options) = matching
        .next()
        .and_then(|entry| entry["options"].as_array())
    else {
        return Vec::new();
    };
    if matching.next().is_some() {
        return Vec::new();
    }
    let mut ids = Vec::new();
    for entry in options.iter().flat_map(|entry| {
        entry["options"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(std::slice::from_ref(entry))
    }) {
        if let Some(id) = entry["value"].as_str().and_then(|id| Id::new(id).ok())
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    }
    ids
}
