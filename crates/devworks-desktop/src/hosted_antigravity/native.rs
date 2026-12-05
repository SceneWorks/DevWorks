//! Desktop-owned installation and pre-prompt project model discovery.
use super::*;
use devworks_core::context::PrincipalKind;
use devworks_core::ports::storage::{ACTIVE, ReadSnapshot, StoredGitWorktree};
use devworks_core::protocol::Revision;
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
    projects: Mutex<HashMap<(ProjectId, Id), ProjectOffer>>,
}

struct ProjectOffer {
    worktree: StoredGitWorktree,
    models: Vec<HostedAgentSelection>,
    commands: Vec<String>,
    attachment_capabilities: HostedChatAttachmentCapabilities,
}

impl NativeAntigravityHost {
    pub fn new(store: Arc<dyn ApplicationStore>, settings: NativeAntigravitySettings) -> Self {
        Self {
            store,
            settings,
            projects: Mutex::new(HashMap::new()),
        }
    }

    pub async fn check_account(
        &self,
        supervisor: Arc<ProcessSupervisor>,
        context: InvocationContext,
    ) -> Result<Option<devworks_adapters::antigravity::PersonalPlan>, RuntimeFault> {
        let (_stop, stop) = watch::channel(false);
        let owner = Arc::new(Authority::new(context.invocation_id().as_str().to_owned()));
        owner.begin_turn(stop, Instant::now() + Duration::from_secs(30));
        ScopedAntigravityLaunch::check_account(
            supervisor,
            context,
            self.settings.pinned.clone(),
            self.settings.account_home.clone(),
            self.settings.temp.clone(),
            self.settings.roots.clone(),
            owner,
        )
        .await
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
        let key = (project.clone(), worktree.clone());
        self.projects.locked().remove(&key);
        let deadline = Instant::now() + Duration::from_secs(90);
        let (_stop, stop) = watch::channel(false);
        let owner = Arc::new(Authority::new(context.invocation_id().as_str().to_owned()));
        owner.begin_turn(stop, deadline);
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
                let result = discover_models(&session, &tree).await;
                let commands = hosted_session_commands(&session).await;
                let attachment_capabilities = session.attachment_capabilities();
                session
                    .close()
                    .await
                    .and(result)
                    .map(|models| (models, commands, attachment_capabilities))
            }
            Err(fault) => Err(fault),
        };
        feed_task.abort();
        let (models, commands, attachment_capabilities) = result?;
        if !same_checkout(&tree, &self.read_tree(project, worktree)?) {
            return Err(RuntimeFault::StaleScope);
        }
        self.projects.locked().insert(
            key,
            ProjectOffer {
                worktree: tree,
                models: models.clone(),
                commands,
                attachment_capabilities,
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
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        project_offers(&self.projects.locked(), project, purpose)
    }

    fn chat_attachment_capabilities(
        &self,
        project: &ProjectId,
        selection: &HostedAgentSelection,
        _session: &Id,
        _retained: Option<&StoredHostedNativeSession>,
    ) -> HostedChatAttachmentCapabilities {
        chat_offer(&self.projects.locked(), project, selection)
            .map(|offer| offer.attachment_capabilities)
            .unwrap_or_default()
    }

    fn chat_commands(&self, project: &ProjectId, selection: &HostedAgentSelection) -> Vec<String> {
        chat_offer(&self.projects.locked(), project, selection)
            .map(|offer| offer.commands.clone())
            .unwrap_or_default()
    }
}

fn project_offers(
    projects: &HashMap<(ProjectId, Id), ProjectOffer>,
    project: &ProjectId,
    purpose: HostedAgentPurpose,
) -> Vec<HostedAgentSelection> {
    let mut scoped = projects
        .iter()
        .filter(|((owner, _), _)| owner == project)
        .map(|((_, tree), offer)| (tree, offer))
        .collect::<Vec<_>>();
    scoped.sort_by(|(left, _), (right, _)| left.as_str().cmp(right.as_str()));

    let mut selections = Vec::new();
    for (_, offer) in scoped {
        for candidate in &offer.models {
            match purpose {
                HostedAgentPurpose::Chat => selections.push(candidate.clone()),
                HostedAgentPurpose::Delegation => {
                    let selection = HostedAgentSelection::Antigravity {
                        model: candidate.model().clone(),
                        thinking: candidate.thinking().cloned(),
                        worktree: None,
                        worktree_revision: None,
                    };
                    if !selections.contains(&selection) {
                        selections.push(selection);
                    }
                }
            }
        }
    }
    selections
}

fn chat_offer<'a>(
    projects: &'a HashMap<(ProjectId, Id), ProjectOffer>,
    project: &ProjectId,
    selection: &HostedAgentSelection,
) -> Option<&'a ProjectOffer> {
    let (id, revision) = selection.chat_checkout()?;
    projects
        .get(&(project.clone(), id.clone()))
        .filter(|offer| {
            offer.worktree.ownership_revision == revision.get() && offer.models.contains(selection)
        })
}

impl QualifiedAntigravityHost for NativeAntigravityHost {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        turn: &HostedTurn,
    ) -> Result<AntigravityLaunch, RuntimeFault> {
        let project = ctx.project_id().ok_or(RuntimeFault::StaleScope)?;
        let purpose = if ctx.assignment_id().is_some() {
            HostedAgentPurpose::Delegation
        } else {
            HostedAgentPurpose::Chat
        };
        if !matches!(turn.selection, HostedAgentSelection::Antigravity { .. })
            || !turn.selection.allows_purpose(purpose)
        {
            return Err(RuntimeFault::UnsupportedCapability);
        }
        let discovered_chat = match purpose {
            HostedAgentPurpose::Chat => {
                let discovered = chat_offer(&self.projects.locked(), project, &turn.selection)
                    .map(|offer| offer.worktree.clone())
                    .ok_or(RuntimeFault::UnsupportedCapability)?;
                Some(discovered)
            }
            HostedAgentPurpose::Delegation => {
                if !self.offers(project, purpose).contains(&turn.selection) {
                    return Err(RuntimeFault::UnsupportedCapability);
                }
                None
            }
        };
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
                let discovered = discovered_chat.as_ref().ok_or(StorageError::ScopeDenied)?;
                let tree = scope_tree(read, project, &discovered.id)?;
                if tree.owner_assignment_id.is_some() || !same_checkout(&tree, discovered) {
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
        && first.registered_root_id == second.registered_root_id
        && first.owner == second.owner
        && first.owner_root_id == second.owner_root_id
        && first.owner_assignment_id == second.owner_assignment_id
        && first.location == second.location
        && first.ownership_revision == second.ownership_revision
}

pub(crate) fn scope_tree(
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

pub(super) async fn hosted_session_commands(session: &AntigravitySession) -> Vec<String> {
    let mut info = session.info_changes();
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        info.wait_for(|state| state.hosted_commands.is_some()),
    )
    .await;
    info.borrow().hosted_commands.clone().unwrap_or_default()
}

async fn discover_models(
    session: &AntigravitySession,
    tree: &StoredGitWorktree,
) -> Result<Vec<HostedAgentSelection>, RuntimeFault> {
    let revision = Revision::new(tree.ownership_revision).map_err(|_| RuntimeFault::StaleScope)?;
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
            worktree: Some(tree.id.clone()),
            worktree_revision: Some(revision.clone()),
        });
        for thinking in options(&session.info().config_options, "thought_level") {
            models.push(HostedAgentSelection::Antigravity {
                model: model.clone(),
                thinking: Some(thinking),
                worktree: Some(tree.id.clone()),
                worktree_revision: Some(revision.clone()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::protocol::ActorId;
    use devworks_core::protocol::data::{GitOid, ObjectFormat};

    fn probe_offer(checkout: &str, ownership_revision: i64) -> ProjectOffer {
        let id = Id::new(checkout).unwrap();
        let worktree = StoredGitWorktree {
            id: id.clone(),
            repository_id: Id::new("repo").unwrap(),
            work_id: Id::new("work").unwrap(),
            owner: ActorId(Id::new("owner").unwrap()),
            ownership_revision,
            owner_root_id: None,
            owner_assignment_id: None,
            registered_root_id: Id::new("root").unwrap(),
            path: checkout.to_owned(),
            branch: format!("refs/heads/{checkout}"),
            head: GitOid {
                format: ObjectFormat::Sha1,
                hex: "0".repeat(40),
            },
            revision: ownership_revision,
            removed: false,
            location: None,
            pending_operation_id: None,
            last_operation_id: None,
            last_result: None,
        };
        let models = vec![HostedAgentSelection::Antigravity {
            model: Id::new("gemini-fixture").unwrap(),
            thinking: None,
            worktree: Some(id),
            worktree_revision: Some(Revision::new(ownership_revision).unwrap()),
        }];
        ProjectOffer {
            worktree,
            models,
            commands: Vec::new(),
            attachment_capabilities: HostedChatAttachmentCapabilities::default(),
        }
    }

    #[test]
    fn antigravity_chat_scope_survives_a_second_probe_and_rejects_revision_drift() {
        let project = ProjectId(Id::new("project").unwrap());
        let other_project = ProjectId(Id::new("other-project").unwrap());
        let first = probe_offer("checkout-a", 1);
        let selected = first.models[0].clone();
        let first_key = (project.clone(), first.worktree.id.clone());
        let mut offers = HashMap::from([(first_key.clone(), first)]);
        let second = probe_offer("checkout-b", 1);
        offers.insert((project.clone(), second.worktree.id.clone()), second);

        assert_eq!(
            chat_offer(&offers, &project, &selected)
                .unwrap()
                .worktree
                .path,
            "checkout-a"
        );
        assert!(chat_offer(&offers, &other_project, &selected).is_none());
        assert_eq!(
            project_offers(&offers, &project, HostedAgentPurpose::Chat).len(),
            2
        );
        let delegation = project_offers(&offers, &project, HostedAgentPurpose::Delegation);
        assert_eq!(delegation.len(), 1);
        assert!(delegation[0].allows_purpose(HostedAgentPurpose::Delegation));
        assert!(!delegation[0].allows_purpose(HostedAgentPurpose::Chat));

        offers.insert(first_key, probe_offer("checkout-a", 2));
        assert!(chat_offer(&offers, &project, &selected).is_none());
    }
}
