//! Prepare the ordinary Git worktree request for an explicitly selected Antigravity child.
use super::*;
use crate::protocol::records::HostedAgentSelection;
use crate::services::runs::control_of;
use crate::services::sessions::hosted::require_delegation_enabled;

pub enum HostedCheckout {
    Owned(Box<InvocationContext>),
    Pending(OperationId),
    Create(ops::WorktreeInput),
}

impl GitService {
    /// Resolve only a child-owned checkout or the exact source for an ordinary journaled
    /// git.worktree Create. There is no checkout effect in this call.
    pub fn prepare_hosted_checkout(
        &self,
        ctx: &InvocationContext,
        stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<HostedCheckout, Failure> {
        let started = self.clock.monotonic_now();
        let stopped = || {
            self.is_stopped() || stop() || self.clock.elapsed_since(started) >= self.config.deadline
        };
        let (work, repository, feature_base) =
            match read_snapshot(&*self.store, &ReadOptions::default(), |read| {
                self.hosted_checkout_source(read, ctx)
            })?? {
                CheckoutSource::Owned(context) => return Ok(HostedCheckout::Owned(context)),
                CheckoutSource::Pending(operation) => {
                    return Ok(HostedCheckout::Pending(operation));
                }
                CheckoutSource::New(work, repository, base) => (work, repository, base),
            };
        let [root] = self.config.roots.as_slice() else {
            return Err(refuse(
                DomainErrorCode::UnsupportedTarget,
                "hosted_worktree_root",
                &work.id,
            ));
        };
        self.root_path(&root.id)?;
        let repository_id = repository.id.clone();
        let base = if let Some(base) = feature_base {
            base
        } else {
            let target = Target {
                repository: repository.clone(),
                worktree: None,
            };
            let git = Git {
                runner: &*self.helpers,
                ctx,
                program: &self.config.program,
                deadline: self.config.deadline,
                stop: &stopped,
            };
            self.verify_target(&git, &target)
                .map_err(|error| read_failure(error, &repository_id))?;
            let observation = git
                .revision_observation(target.path())
                .map_err(|error| read_failure(error, &repository_id))?;
            GitOid {
                format: if observation.head.len() == 64 {
                    ObjectFormat::Sha256
                } else {
                    ObjectFormat::Sha1
                },
                hex: observation.head,
            }
        };
        if stopped() {
            return Err(StorageError::Cancelled.into());
        }
        let current = read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            Ok(eligible_repository(read, &work))
        })??;
        if current != repository {
            return Err(refuse(
                DomainErrorCode::SourceChanged,
                "hosted_worktree_source",
                &work.id,
            ));
        }
        Ok(HostedCheckout::Create(ops::WorktreeInput {
            repository_id,
            work_id: work.id,
            expected_revision: rev(work.revision),
            action: GitActionKind::Create,
            base,
            registered_root_id: root.id.clone(),
            worktree_id: None,
        }))
    }

    fn hosted_checkout_source(
        &self,
        read: &dyn ReadSnapshot,
        ctx: &InvocationContext,
    ) -> Result<Result<CheckoutSource, Failure>, StorageError> {
        Ok((|| {
            if &read.stamp().store_id != ctx.store_id()
                || read.stamp().restore_epoch != ctx.restore_epoch().get()
            {
                return Err(StorageError::ScopeDenied.into());
            }
            let (selection, session) =
                hosted_session(read.sessions(), ctx)?.ok_or(StorageError::ScopeDenied)?;
            let work = current_hosted_work(read.runs(), &session, ctx, self.clock.now_ms().get())?;
            require_delegation_enabled(
                read.configuration(),
                &session.project_id.ok_or(StorageError::ScopeDenied)?,
                &selection,
            )?;
            let work = read.work().work(&work)?.ok_or(StorageError::ScopeDenied)?;
            let mut after = None;
            let mut owned = None;
            loop {
                let page = read
                    .git()
                    .git_worktrees(&work.id, after.as_ref(), MAX_PAGE)?;
                for tree in &page {
                    if !tree.removed
                        && &tree.owner == ctx.principal()
                        && tree.owner_assignment_id.as_ref() == ctx.assignment_id()
                        && tree.owner_root_id.as_ref() == ctx.root_id()
                    {
                        if owned.is_some() {
                            return Err(refuse(
                                DomainErrorCode::Conflict,
                                "hosted_worktree_custody",
                                &work.id,
                            ));
                        }
                        owned = Some(tree.clone());
                    }
                }
                if page.len() < usize::from(MAX_PAGE) {
                    break;
                }
                after = page.last().map(|tree| tree.id.clone());
            }
            if let Some(tree) = owned {
                let repositories = read.work().work_repositories(&work.id)?;
                if !repositories.contains(&tree.repository_id) {
                    return Err(StorageError::ScopeDenied.into());
                }
                work_repository(read, &work, &tree.repository_id)?;
                if let Some(operation) = tree.pending_operation_id {
                    return Ok(CheckoutSource::Pending(operation));
                }
                if tree.location.is_none() {
                    return Err(refuse(
                        DomainErrorCode::Conflict,
                        "hosted_worktree_unverified",
                        &tree.id,
                    ));
                }
                let bound = crate::kernel::checkout::assignment_worktree(
                    read,
                    ctx,
                    crate::kernel::checkout::AssignmentCheckout {
                        repository: Some(&tree.repository_id),
                        worktree: Some(&tree.id),
                        any_for_visibility: false,
                    },
                )?
                .ok_or(StorageError::ScopeDenied)?;
                return Ok(CheckoutSource::Owned(Box::new(bound)));
            }
            let repository = eligible_repository(read, &work)?;
            let feature_base = if let Some(feature) = &work.parent_feature_id {
                Some(feature_base(read.git(), feature, &repository.id)?)
            } else {
                None
            };
            Ok(CheckoutSource::New(work, repository, feature_base))
        })())
    }
}

enum CheckoutSource {
    Owned(Box<InvocationContext>),
    Pending(OperationId),
    New(StoredWork, StoredRepository, Option<GitOid>),
}

fn eligible_repository(
    read: &dyn ReadSnapshot,
    work: &StoredWork,
) -> Result<StoredRepository, Failure> {
    let members = read.work().work_repositories(&work.id)?;
    let [repository] = members.as_slice() else {
        return Err(refuse(
            DomainErrorCode::UnsupportedTarget,
            "hosted_worktree_repository",
            &work.id,
        ));
    };
    work_repository(read, work, repository)
}

fn work_repository(
    read: &dyn ReadSnapshot,
    work: &StoredWork,
    repository: &Id,
) -> Result<StoredRepository, Failure> {
    if read
        .projects()
        .project(&work.project_id)?
        .is_none_or(|project| project.lifecycle != ACTIVE)
        || !read
            .projects()
            .repository_projects(repository)?
            .contains(&work.project_id)
    {
        return Err(StorageError::ScopeDenied.into());
    }
    read.projects()
        .repository(repository)?
        .filter(|repo| repo.lifecycle == ACTIVE && repo.primary)
        .ok_or_else(|| {
            refuse(
                DomainErrorCode::UnsupportedTarget,
                "hosted_worktree_repository",
                repository,
            )
        })
}

fn feature_base(git: &dyn GitRead, feature: &Id, repository: &Id) -> Result<GitOid, Failure> {
    let mut base = None;
    let mut after = None;
    loop {
        let page = git.git_worktrees(feature, after.as_ref(), MAX_PAGE)?;
        for tree in &page {
            if tree.repository_id == *repository
                && !tree.removed
                && tree.pending_operation_id.is_none()
                && tree.location.is_some()
            {
                if base.as_ref().is_some_and(|prior| prior != &tree.head) {
                    return Err(refuse(
                        DomainErrorCode::Conflict,
                        "published_feature_branch",
                        feature,
                    ));
                }
                base = Some(tree.head.clone());
            }
        }
        if page.len() < usize::from(MAX_PAGE) {
            break;
        }
        after = page.last().map(|tree| tree.id.clone());
    }
    // The ordinary Create decision rechecks this exact head against durable publication.
    base.ok_or_else(|| {
        refuse(
            DomainErrorCode::Conflict,
            "published_feature_branch",
            feature,
        )
    })
}

pub(super) fn hosted_work_in(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
) -> Result<Option<Id>, Failure> {
    let Some((selection, session)) = hosted_session(tx.sessions(), ctx)? else {
        return Ok(None);
    };
    let now = tx.now_ms();
    let work = current_hosted_work(tx.runs(), &session, ctx, now)?;
    require_delegation_enabled(
        tx.configuration(),
        session
            .project_id
            .as_ref()
            .ok_or(StorageError::ScopeDenied)?,
        &selection,
    )?;
    Ok(Some(work))
}

fn hosted_session(
    sessions: &dyn SessionRead,
    ctx: &InvocationContext,
) -> Result<Option<(HostedAgentSelection, StoredSession)>, Failure> {
    let Some(session_id) = ctx.session_id() else {
        return Ok(None);
    };
    let Some(selection @ HostedAgentSelection::Antigravity { .. }) =
        sessions.hosted_agent(session_id)?
    else {
        return Ok(None);
    };
    let session = sessions
        .session(session_id)?
        .ok_or(StorageError::ScopeDenied)?;
    Ok(Some((selection, session)))
}

fn current_hosted_work(
    runs: &dyn RunRead,
    session: &StoredSession,
    ctx: &InvocationContext,
    now: i64,
) -> Result<Id, Failure> {
    let root = ctx.root_id().ok_or(StorageError::ScopeDenied)?;
    let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?;
    let assignment_id = ctx.assignment_id().ok_or(StorageError::ScopeDenied)?;
    let (activation_id, epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
    let assignment = runs
        .assignment(assignment_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let activation = runs
        .activation(activation_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let control = control_of(runs, root)?;
    if ctx.principal_kind() != PrincipalKind::Agent
        || session.closed()
        || &session.agent_id != ctx.principal()
        || session.root_id.as_ref() != Some(root)
        || session.project_id.as_ref() != Some(project)
        || assignment.state != AssignmentState::Active
        || assignment.purpose != AssignmentPurpose::Child
        || assignment.parent_id.is_none()
        || assignment.session_id != session.id
        || &assignment.root_id != root
        || assignment.execution_id.as_ref() != Some(activation_id)
        || &activation.root_id != root
        || activation.phase != ActivationPhase::Running
        || activation.owner_epoch != epoch
        || activation.lease_until_ms.is_none_or(|lease| lease <= now)
        || control.desired != DesiredExecution::Enabled
        || control.generation != activation.generation
    {
        return Err(StorageError::ScopeDenied.into());
    }
    Ok(assignment.work_id.0)
}
