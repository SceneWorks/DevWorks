//! Freeze the actual native work assignment and reconstruct its local project and work.
#[path = "ancestry.rs"]
mod ancestry;
use super::*;
use crate::{
    context::{InvocationContext, PrincipalKind},
    ports::storage::*,
    protocol::{
        AssignmentId, RootId,
        records::AgentRecord,
        results::{DomainDecision, OperationResult},
        support::{BoundedList, BoundedText},
    },
    services::{
        agents,
        kernel::Failure,
        projects::ProjectService,
        runs::ControlService,
        work::{WorkService, items::NewCard, model::WorkBrief},
    },
    settings::catalog::AgentRole,
};
pub use ancestry::{FrozenAncestor, FrozenCheckpoint};
use serde_json::Value;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenWork {
    pub source: Id,
    pub revision: i64,
    pub scope_revision: i64,
    pub title: String,
    pub description: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FrozenRedirect {
    pub id: Id,
    pub revision: i64,
    pub message: String,
    pub attachments: Vec<crate::protocol::provider::ArtifactRef>,
    pub attachment_scopes: Vec<(i64, i64)>,
}
#[derive(Clone, Debug, Serialize)]
pub struct PlanAdoption {
    proposal: Id,
    reviewed_revision: i64,
    actor: crate::protocol::ActorId,
    time_ms: i64,
    content: Digest,
    reviewed_snapshot: Digest,
}
type RepositoryWitness = (Id, i64, Option<(Id, i64, String)>);

#[derive(Clone, Debug, Serialize)]
pub enum IndependentReview {
    Plan {
        revision: i64,
        digest: String,
        draft: crate::protocol::records::PlanDraft,
        pending: bool,
        adoption: Option<PlanAdoption>,
        attempt: crate::kernel::work_plan::PlanReview,
        repositories: Vec<RepositoryWitness>,
    },
    Code(crate::services::reviews::FrozenLocalReview),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FrozenAssignment {
    pub project: ProjectId,
    pub project_name: String,
    pub project_revision: i64,
    pub project_scope_revision: i64,
    pub root: FrozenWork,
    pub feature: bool,
    pub work_revision: i64,
    pub session: Id,
    pub assignment: AssignmentId,
    pub assignment_generation: i64,
    pub assignment_revision: i64,
    pub session_revision: i64,
    pub context_epoch: i64,
    pub session_title: String,
    pub source_redirect: Option<(Id, i64)>,
    pub control_revision: i64,
    pub activation: Id,
    pub activation_epoch: i64,
    pub parent_assignment: Option<AssignmentId>,
    pub ancestors: Vec<FrozenAncestor>,
    pub checkpoint: Option<Id>,
    pub independent_review: Option<IndependentReview>,
    pub reviewer_artifacts: Vec<(Id, i64, i64)>,
    pub principal_revision: i64,
    #[serde(serialize_with = "serialize_role")]
    pub role: AgentRole,
    pub role_instructions: String,
    pub role_revisions: Value,
    pub brief: String,
    pub tasks: Vec<FrozenWork>,
    pub delegated: bool,
    pub redirects: Vec<FrozenRedirect>,
}

fn serialize_role<S: serde::Serializer>(role: &AgentRole, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(role.as_str())
}
fn invalid() -> StorageError {
    StorageError::InvalidRecord("invalid managed assignment source".into())
}
fn mapped(e: Failure) -> StorageError {
    match e {
        Failure::Storage(e) => e,
        Failure::Refused(_) => StorageError::ScopeDenied,
    }
}
fn work(row: &StoredWork) -> Result<FrozenWork, StorageError> {
    Ok(FrozenWork {
        source: row.id.clone(),
        revision: row.revision,
        scope_revision: row.scope_revision,
        title: row.title.clone(),
        description: WorkBrief::of(row)?.description,
    })
}
enum SourceRead<'a> {
    Snapshot(&'a dyn ReadSnapshot),
    Transaction(&'a mut dyn WriteTransaction),
}
impl SourceRead<'_> {
    fn runs(&mut self) -> &dyn RunRead {
        match self {
            Self::Snapshot(s) => s.runs(),
            Self::Transaction(tx) => tx.runs(),
        }
    }
    fn sessions(&mut self) -> &dyn SessionRead {
        match self {
            Self::Snapshot(s) => s.sessions(),
            Self::Transaction(tx) => tx.sessions(),
        }
    }
    fn authority(&mut self) -> &dyn AuthorityRead {
        match self {
            Self::Snapshot(s) => s.authority(),
            Self::Transaction(tx) => tx.authority(),
        }
    }
    fn projects(&mut self) -> &dyn ProjectRead {
        match self {
            Self::Snapshot(s) => s.projects(),
            Self::Transaction(tx) => tx.projects(),
        }
    }
    fn work(&mut self) -> &dyn WorkRead {
        match self {
            Self::Snapshot(s) => s.work(),
            Self::Transaction(tx) => tx.work(),
        }
    }
    fn decisions(&mut self) -> &dyn DecisionRead {
        match self {
            Self::Snapshot(s) => s.decisions(),
            Self::Transaction(tx) => tx.decisions(),
        }
    }
    fn operations(&mut self) -> &dyn OperationRead {
        match self {
            Self::Snapshot(s) => s.operations(),
            Self::Transaction(tx) => tx.operations(),
        }
    }
    fn github(&mut self) -> &dyn GithubRead {
        match self {
            Self::Snapshot(s) => s.github(),
            Self::Transaction(tx) => tx.github(),
        }
    }
    fn git(&mut self) -> &dyn GitRead {
        match self {
            Self::Snapshot(s) => s.git(),
            Self::Transaction(tx) => tx.git(),
        }
    }
    fn indexing(&mut self) -> &dyn IndexRead {
        match self {
            Self::Snapshot(s) => s.indexing(),
            Self::Transaction(tx) => tx.indexing(),
        }
    }
    fn actors(&mut self) -> &dyn ActorRead {
        match self {
            Self::Snapshot(s) => s.actors(),
            Self::Transaction(tx) => tx.actors(),
        }
    }
    fn configuration(&mut self) -> &dyn ConfigurationRead {
        match self {
            Self::Snapshot(s) => s.configuration(),
            Self::Transaction(tx) => tx.configuration(),
        }
    }
    fn artifacts(&mut self) -> &dyn ArtifactRead {
        match self {
            Self::Snapshot(s) => s.artifacts(),
            Self::Transaction(tx) => tx.artifacts(),
        }
    }
    fn store(&self) -> &StoreId {
        match self {
            Self::Snapshot(s) => &s.stamp().store_id,
            Self::Transaction(tx) => &tx.store().store_id,
        }
    }
    fn epoch(&self) -> i64 {
        match self {
            Self::Snapshot(s) => s.stamp().restore_epoch,
            Self::Transaction(tx) => tx.store().restore_epoch,
        }
    }
    fn boot(&self) -> Option<&Id> {
        match self {
            Self::Snapshot(s) => s.stamp().boot_id.as_ref(),
            Self::Transaction(tx) => tx.store().boot_id.as_ref(),
        }
    }
    fn now(&self) -> i64 {
        match self {
            Self::Snapshot(s) => s.stamp().now_ms,
            Self::Transaction(tx) => tx.now_ms(),
        }
    }
}
impl FrozenAssignment {
    pub fn capture(
        s: &dyn ReadSnapshot,
        person: &InvocationContext,
        assignment: &AssignmentId,
    ) -> Result<Self, StorageError> {
        Self::read(&mut SourceRead::Snapshot(s), person, assignment)
    }
    pub fn capture_in(
        tx: &mut dyn WriteTransaction,
        person: &InvocationContext,
        assignment: &AssignmentId,
    ) -> Result<Self, StorageError> {
        Self::read(&mut SourceRead::Transaction(tx), person, assignment)
    }
    fn read(
        s: &mut SourceRead,
        person: &InvocationContext,
        assignment: &AssignmentId,
    ) -> Result<Self, StorageError> {
        let a = s
            .runs()
            .assignment(assignment)?
            .ok_or(StorageError::ScopeDenied)?;
        let source = s
            .runs()
            .agent_assignment_context(assignment)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = s
            .sessions()
            .session(&a.session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let authority = s
            .authority()
            .principal(&session.agent_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let project = s
            .projects()
            .project(&source.project_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let root = s
            .work()
            .work(&a.root_id.0)?
            .ok_or(StorageError::ScopeDenied)?;
        if person.principal_kind() != PrincipalKind::Human
            || s.actors().actor_kind(person.principal())? != Some(PrincipalKind::Human)
            || person.root_id().is_some()
            || person.store_id() != s.store()
            || person.restore_epoch().get() != s.epoch()
            || person.project_id().is_some_and(|p| p != &project.id)
            || project.lifecycle != ACTIVE
            || session.project_id.as_ref() != Some(&project.id)
            || root.project_id != project.id
            || session.root_id.as_ref() != Some(&a.root_id)
            || !authority.active
            || authority.kind != PrincipalKind::Agent
            || authority.project_id.as_ref() != Some(&project.id)
        {
            return Err(StorageError::ScopeDenied);
        }
        let activation = s
            .runs()
            .activation(a.execution_id.as_ref().ok_or(StorageError::ScopeDenied)?)?
            .ok_or(StorageError::ScopeDenied)?;
        let control = crate::services::runs::control_of(s.runs(), &a.root_id)?;
        if a.state != AssignmentState::Active
            || session.closed()
            || activation.phase != ActivationPhase::Running
            || activation.root_id != a.root_id
            || Some(&activation.boot_id) != s.boot()
            || activation.lease_until_ms.is_none_or(|at| at <= s.now())
            || activation.generation != control.generation
            || control.desired != DesiredExecution::Enabled
        {
            return Err(StorageError::ScopeDenied);
        }
        let policy =
            crate::authority::policy::resolve_policy(s.configuration(), Some(&project.id))?;
        if policy.profile.is_none()
            || policy
                .profile_source
                .is_some_and(|v| v.revision > person.policy_revision().get())
        {
            return Err(StorageError::ScopeDenied);
        }
        let role = AgentRole::parse(source.role_id.as_str()).ok_or_else(invalid)?;
        let delegated = a.parent_id.is_some();
        if authority.role != Some(role)
            || (delegated
                && !matches!(
                    role,
                    AgentRole::Worker | AgentRole::CodeReviewer | AgentRole::PlanReviewer
                ))
            || (!delegated
                && role
                    != if root.is_feature() {
                        AgentRole::FeatureCoordinator
                    } else {
                        AgentRole::IssueCoordinator
                    })
        {
            return Err(StorageError::ScopeDenied);
        }
        let independent_review = match role {
            AgentRole::PlanReviewer => {
                let (review, target) =
                    crate::kernel::work_plan::target_for_assignment(s.work(), &root.id, &a.id)?
                        .ok_or(StorageError::ScopeDenied)?;
                if !matches!(
                    review.outcome,
                    crate::kernel::work_plan::ReviewOutcome::Running
                ) || review.session != session.id
                    || review.actor != session.agent_id
                    || review.activation != activation.id
                    || review.owner_epoch != activation.owner_epoch
                {
                    return Err(StorageError::ScopeDenied);
                }
                let members = s.projects().members(&project.id)?;
                let mut repositories = Vec::new();
                for repo in &target.draft.repository_ids.0 {
                    if !members.contains(repo) {
                        return Err(StorageError::ScopeDenied);
                    }
                    let registered = s
                        .projects()
                        .repository(repo)?
                        .ok_or(StorageError::ScopeDenied)?;
                    let published = s
                        .indexing()
                        .published(repo)?
                        .map(|head| {
                            let view = s
                                .indexing()
                                .view(&head.view_id)?
                                .filter(|v| v.repository_id == *repo)
                                .ok_or(StorageError::ScopeDenied)?;
                            Ok::<_, StorageError>((head.view_id, head.revision, view.view_digest))
                        })
                        .transpose()?;
                    repositories.push((repo.clone(), registered.revision, published));
                }
                let mut current_views = repositories
                    .iter()
                    .filter_map(|(_, _, view)| view.as_ref().map(|v| v.0.clone()))
                    .collect::<Vec<_>>();
                current_views.sort_by(|a, b| a.as_str().cmp(b.as_str()));
                if current_views != review.source_views {
                    return Err(StorageError::ScopeDenied);
                }
                let adoption = if target.pending {
                    None
                } else {
                    let slot = s
                        .work()
                        .feature_plan(&root.id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    let active = crate::kernel::work_plan::active_of(slot.approved.as_ref())
                        .ok_or(StorageError::ScopeDenied)?;
                    let proposal = s
                        .work()
                        .proposal(&active.proposal_id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    let decision = s
                        .decisions()
                        .human_decision(ApprovalSource::FeaturePlan, &proposal.id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    if active.digest != target.digest
                        || active.plan_revision != target.revision
                        || proposal.feature_id != root.id
                        || proposal.plan_digest != target.digest
                        || proposal.plan_revision != target.revision
                        || proposal.state != "Approved"
                        || decision.reviewed_proposal_revision + 1 != proposal.revision
                        || decision.decision != "Approved"
                        || decision.content_digest != target.digest
                        || Some(&decision.actor) != proposal.decided_by.as_ref()
                        || proposal.decided_by != slot.approved_by
                        || proposal.decided_at_ms != slot.approved_at_ms
                        || s.actors().actor_kind(&decision.actor)? != Some(PrincipalKind::Human)
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                    Some(PlanAdoption {
                        proposal: proposal.id,
                        reviewed_revision: decision.reviewed_proposal_revision,
                        actor: decision.actor,
                        time_ms: decision.at_ms,
                        content: Digest::try_from(decision.content_digest)
                            .map_err(|_| invalid())?,
                        reviewed_snapshot: Digest(
                            crate::fingerprint::canonical_digest(&decision.reviewed_snapshot)
                                .map_err(|_| invalid())?,
                        ),
                    })
                };
                Some(IndependentReview::Plan {
                    revision: target.revision,
                    digest: target.digest,
                    draft: target.draft,
                    pending: target.pending,
                    adoption,
                    attempt: review,
                    repositories,
                })
            }
            AgentRole::CodeReviewer => crate::services::reviews::frozen_local_review(
                s.git(),
                &a.root_id,
                &a.id,
                &session.id,
                &session.agent_id,
                Some(&project.id),
                person.restore_epoch().get(),
                person.policy_revision().get(),
            )?
            .map(|mut review| {
                review.authenticate_operation(s.operations())?;
                review.authenticate_artifacts(s.artifacts())?;
                review.authenticate_git_targets(s.git())?;
                review.authenticate_repositories(s.projects())?;
                review.authenticate_pull_targets(s.github())?;
                review.authenticate_views(s.indexing())?;
                Ok::<_, StorageError>(IndependentReview::Code(review))
            })
            .transpose()?,
            _ => None,
        };
        let mut source_redirect = None;
        if let Some(IndependentReview::Plan { attempt, .. }) = &independent_review
            && attempt.source_phase
        {
            let expected =
                serde_json::to_value(crate::protocol::provider::TranscriptBody::UserMessage {
                    content: vec![crate::protocol::provider::UserContent::Text {
                        text: crate::services::work::plan_review::source_redirect(
                            &attempt.source_views,
                        ),
                    }],
                })
                .map_err(|_| invalid())?;
            let mut after = 0;
            loop {
                let rows = s.sessions().entries(&session.id, after, 128)?;
                let more = rows.len() == 128;
                for row in rows {
                    after = row.sequence;
                    if row.context_epoch == session.context_epoch
                        && row.kind == "UserMessage"
                        && row.body == expected
                        && s.actors().actor_kind(&row.actor)? == Some(PrincipalKind::Host)
                        && source_redirect
                            .replace((row.entry_id, row.sequence))
                            .is_some()
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                }
                if !more {
                    break;
                }
            }
            if source_redirect.is_none() {
                return Err(StorageError::ScopeDenied);
            }
        }
        let review_refs: Vec<_> = match &independent_review {
            Some(IndependentReview::Plan { draft, .. }) => vec![&draft.content],
            Some(IndependentReview::Code(code)) => code
                .input
                .source_artifacts
                .iter()
                .map(|a| &a.reference)
                .collect(),
            None => vec![],
        };
        let mut reviewer_artifacts = Vec::new();
        for reference in review_refs {
            let row = s
                .artifacts()
                .artifact(&reference.artifact_id)?
                .filter(|r| r.state == ArtifactState::Live)
                .ok_or(StorageError::ScopeDenied)?;
            let version = s
                .artifacts()
                .version(&reference.version_id)?
                .filter(|v| v.live())
                .ok_or(StorageError::ScopeDenied)?;
            if crate::services::artifacts::version_ref(&version) != *reference {
                return Err(StorageError::ScopeDenied);
            }
            reviewer_artifacts.push((row.id, row.scope_revision, row.reference_revision));
        }
        let tasks = serde_json::from_value::<Vec<Id>>(source.task_ids)
            .map_err(|_| invalid())?
            .into_iter()
            .map(|id| {
                let row = s
                    .work()
                    .work(&id)?
                    .filter(|r| {
                        r.project_id == project.id
                            && ((root.is_feature()
                                && r.parent_feature_id.as_ref() == Some(&root.id))
                                || r.id == root.id)
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                work(&row)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut redirects = Vec::new();
        let mut redirect_bytes = 0usize;
        if role != AgentRole::PlanReviewer {
            let mut after = 0;
            loop {
                let page = s.runs().instructions(&a.root_id, after, 500)?;
                let more = page.len() == 500;
                for r in page {
                    after = r.seq;
                    if r.session_id.as_ref() == Some(&session.id) {
                        continue;
                    }
                    let attachments: Vec<crate::protocol::provider::ArtifactRef> =
                        serde_json::from_value(r.attachments).map_err(|_| invalid())?;
                    let attachment_scopes = attachments
                        .iter()
                        .map(|reference| {
                            let row = s
                                .artifacts()
                                .artifact(&reference.artifact_id)?
                                .ok_or(StorageError::ScopeDenied)?;
                            let entitled = s.artifacts().links(&row.id)?.iter().any(|link| {
                                link.version_id == reference.version_id
                                    && link.purpose == LinkPurpose::Reference
                                    && link.subject == SubjectKey::session(&session.id)
                            });
                            if !entitled {
                                return Err(StorageError::ScopeDenied);
                            }
                            Ok((row.scope_revision, row.reference_revision))
                        })
                        .collect::<Result<Vec<_>, StorageError>>()?;
                    redirect_bytes = redirect_bytes.saturating_add(r.message.len());
                    if redirects.len() >= 512 || redirect_bytes > 4 * 1024 * 1024 {
                        return Err(invalid());
                    }
                    redirects.push(FrozenRedirect {
                        id: r.id,
                        revision: r.revision,
                        message: r.message,
                        attachment_scopes,
                        attachments,
                    });
                }
                if !more {
                    break;
                }
            }
        }
        let ancestors = ancestry::capture(
            s,
            &a,
            &project.id,
            &root,
            source.source_checkpoint_id.clone(),
        )?;
        Ok(Self {
            redirects,
            project: project.id,
            project_name: project.name,
            project_revision: project.revision,
            project_scope_revision: project.scope_revision,
            root: work(&root)?,
            feature: root.is_feature(),
            work_revision: root.revision,
            session: a.session_id,
            assignment: a.id,
            assignment_generation: a.generation,
            assignment_revision: a.revision,
            parent_assignment: a.parent_id,
            ancestors,
            checkpoint: source.source_checkpoint_id,
            independent_review,
            reviewer_artifacts,
            session_revision: session.revision,
            context_epoch: session.context_epoch,
            session_title: session.title,
            source_redirect,
            control_revision: control.revision,
            activation: activation.id,
            activation_epoch: activation.owner_epoch,
            principal_revision: authority.revision,
            role,
            role_instructions: source.role_instructions,
            role_revisions: source.role_revisions,
            brief: source.brief,
            tasks,
            delegated,
        })
    }
}

impl FrozenAssignment {
    pub fn digest(&self) -> Result<Digest, StorageError> {
        let value = serde_json::to_value(self).map_err(|_| invalid())?;
        crate::fingerprint::canonical_digest(&value)
            .map(Digest)
            .map_err(|_| invalid())
    }
    /// Only the authenticated host source redirect of the same review may advance a frozen
    /// assignment. Every other owner field, entitlement and generation remains bound.
    pub fn current_for(&self, original: &Self) -> Result<bool, StorageError> {
        let exact = original.digest()?;
        if self.digest()? == exact {
            return Ok(true);
        }
        let Some(IndependentReview::Plan {
            attempt: before, ..
        }) = &original.independent_review
        else {
            return Ok(false);
        };
        let mut current = self.clone();
        let Some(IndependentReview::Plan { attempt: now, .. }) = &mut current.independent_review
        else {
            return Ok(false);
        };
        if before.source_phase
            || !now.source_phase
            || current.source_redirect.is_none()
            || current.session_revision < original.session_revision
            || current.session_revision > original.session_revision + 1
        {
            return Ok(false);
        }
        now.source_phase = false;
        current.session_revision = original.session_revision;
        current.source_redirect = None;
        Ok(current.digest()? == exact)
    }
    pub fn agent(
        &self,
        read: &dyn ReadSnapshot,
    ) -> Result<(AgentRecord, StoredSession, Id, i64), StorageError> {
        let a = read
            .runs()
            .assignment(&self.assignment)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = read
            .sessions()
            .session(&self.session)?
            .ok_or(StorageError::ScopeDenied)?;
        let execution = a.execution_id.as_ref().ok_or(StorageError::ScopeDenied)?;
        let act = read
            .runs()
            .activation(execution)?
            .ok_or(StorageError::ScopeDenied)?;
        if a.session_id != session.id
            || a.state != AssignmentState::Active
            || session.closed()
            || a.generation != self.assignment_generation
            || Some(&act.boot_id) != read.stamp().boot_id.as_ref()
            || act.lease_until_ms.is_none_or(|t| t <= read.stamp().now_ms)
            || act.phase != ActivationPhase::Running
            || act.root_id.0 != self.root.source
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok((
            agents::agent_record(read.runs(), &a)?,
            session,
            act.id,
            act.owner_epoch,
        ))
    }
}

/// Materialized by one atomic provisioning transaction in the child, then restored from
/// the same store. The returned IDs are local to that profile.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LocalWork {
    pub project: ProjectId,
    pub root: RootId,
    pub task_ids: Vec<Id>,
    pub activation: Id,
    pub epoch: i64,
    pub agent: AgentRecord,
}

#[allow(
    clippy::too_many_arguments,
    reason = "The private assignment spans the existing work, run and role owners"
)]
pub fn start_local(
    tx: &mut dyn WriteTransaction,
    host: &InvocationContext,
    parent_store: &StoreId,
    source: &FrozenAssignment,
    ids: Arc<dyn IdSource>,
    runs: Arc<ControlService>,
    agents: &agents::AgentService,
    coordinator_context: impl Fn(StoredSession, &AgentRecord, &StoredActivation) -> InvocationContext,
    attachments: impl FnOnce(
        &mut dyn WriteTransaction,
        &ProjectId,
    )
        -> Result<Vec<Vec<crate::protocol::provider::ArtifactRef>>, StorageError>,
) -> Result<LocalWork, StorageError> {
    if host.principal_kind() != PrincipalKind::Host
        || host.principal() != &tx.store().host_actor
        || host.store_id() != &tx.store().store_id
        || parent_store == &tx.store().store_id
        || host.restore_epoch().get() != tx.store().restore_epoch
    {
        return Err(StorageError::ScopeDenied);
    }
    let projects = ProjectService::new(ids.clone(), runs.clone());
    let created = projects
        .create(
            tx,
            host,
            &crate::operations::projects::CreateInput {
                name: BoundedText(source.project_name.clone()),
                description: BoundedText(String::new()),
                repository_ids: BoundedList(vec![]),
                initial_plan: None,
            },
        )
        .map_err(mapped)?;
    let DomainDecision::Applied {
        result: OperationResult::ProjectsCreate { value },
    } = created
    else {
        return Err(invalid());
    };
    let project = value.id;
    let set_role =
        |tx: &mut dyn WriteTransaction, role: AgentRole, text: &str| -> Result<(), StorageError> {
            if role != AgentRole::PlanReviewer {
                crate::services::settings::mirror_role_instructions(
                tx,
                host,
                &ConfigScope::Project(project.clone()),
                role,
                text,
                serde_json::json!({"kind":"RoleInstruction","source":"FrozenManagedAssignment"}),
            )
            .map_err(|e| match e {
                crate::services::settings::Failure::Storage(e) => e,
                _ => StorageError::ScopeDenied,
            })?;
            }
            Ok(())
        };
    let (primary_role, primary_instructions, primary_brief) = source.ancestors.first().map_or(
        (source.role, &source.role_instructions, &source.brief),
        |p| (p.role, &p.role_instructions, &p.brief),
    );
    set_role(tx, primary_role, primary_instructions)?;
    let owner = WorkService::new(ids, runs.clone());
    let card = |tx: &mut dyn WriteTransaction, base: &FrozenWork, feature: Option<&Id>| {
        owner
            .insert_card(
                tx,
                host,
                NewCard {
                    project: &project,
                    feature,
                    title: &base.title,
                    description: &base.description,
                    repositories: &[],
                    status: None,
                    priority: 0,
                    caller_ref: None,
                    acceptance: vec![],
                    task_type: None,
                    labels: vec![],
                },
            )
            .map_err(mapped)
    };
    let root = if source.feature {
        owner
            .insert_feature(
                tx,
                host,
                &project,
                &source.root.title,
                &source.root.description,
                &[],
                None,
                0,
                None,
                None,
                None,
                None,
                true,
            )
            .map_err(mapped)?
    } else {
        card(tx, &source.root, None)?
    };
    let mut task_map = std::collections::HashMap::new();
    task_map.insert(source.root.source.clone(), root.id.clone());
    for task in source
        .ancestors
        .iter()
        .flat_map(|p| &p.tasks)
        .chain(&source.tasks)
    {
        if !task_map.contains_key(&task.source) {
            task_map.insert(task.source.clone(), card(tx, task, Some(&root.id))?.id);
        }
    }
    let map_tasks = |tasks: &[FrozenWork]| -> Result<Vec<Id>, StorageError> {
        tasks
            .iter()
            .map(|t| {
                task_map
                    .get(&t.source)
                    .cloned()
                    .ok_or(StorageError::ScopeDenied)
            })
            .collect()
    };
    let tasks = map_tasks(&source.tasks)?;
    let root_id = RootId(root.id);
    if !runs.start_verified_issue(tx, host, &root_id, root.revision, 1)? {
        return Err(StorageError::ViewUnavailable);
    }
    let local_attachments = attachments(tx, &project)?;
    if local_attachments.len() != source.redirects.len() {
        return Err(invalid());
    }
    for (redirect, references) in source.redirects.iter().zip(local_attachments) {
        if references.len() != redirect.attachments.len()
            || redirect
                .attachments
                .iter()
                .zip(&references)
                .any(|(parent, local)| {
                    parent.sha256 != local.sha256
                        || parent.byte_length != local.byte_length
                        || parent.media_type != local.media_type
                })
        {
            return Err(StorageError::ScopeDenied);
        }
        let control = crate::services::runs::control_of(tx.runs(), &root_id)?;
        runs.redirect(
            tx,
            host,
            &crate::operations::runs::RedirectInput {
                root_id: root_id.clone(),
                expected_control_revision: Revision::new(control.revision)
                    .map_err(|_| invalid())?,
                message: BoundedText(redirect.message.clone()),
                attachments: BoundedList(references),
            },
        )
        .map_err(|e| match e {
            crate::services::runs::Fail::Storage(e) => e,
            _ => StorageError::ScopeDenied,
        })?;
    }
    let started = runs
        .claim_and_start_activation(tx, &host.principal().0)?
        .filter(|a| a.root_id == root_id)
        .ok_or(StorageError::ScopeDenied)?;
    let coordinator = agents
        .materialize_primary_with_brief(
            tx,
            host,
            &started.id,
            started.owner_epoch,
            Some(primary_brief.as_str()),
        )
        .map_err(mapped)?;
    runs.acknowledge_assignment_instructions(
        tx,
        &coordinator.assignment_id,
        &started.id,
        started.owner_epoch,
    )?
    .map_err(|_| StorageError::ScopeDenied)?;
    let agent = if source.delegated {
        let mut local_parent = coordinator;
        let mut source_checkpoint = None;
        let mut coordinator_ctx = None;
        for (index, line) in source.ancestors.iter().enumerate() {
            if index != 0 {
                set_role(tx, line.role, &line.role_instructions)?;
                let control = crate::services::runs::control_of(tx.runs(), &root_id)?;
                let delegated = agents
                    .delegate(
                        tx,
                        coordinator_ctx.as_ref().ok_or(StorageError::ScopeDenied)?,
                        &crate::operations::agents::DelegateInput {
                            hosted_agent: None,
                            root_id: root_id.clone(),
                            expected_control_revision: Revision::new(control.revision)
                                .map_err(|_| invalid())?,
                            task_ids: BoundedList(map_tasks(&line.tasks)?),
                            role_id: Id::new(line.role.as_str()).map_err(|_| invalid())?,
                            instruction: BoundedText(line.brief.clone()),
                            source_checkpoint_id: source_checkpoint.take(),
                        },
                    )
                    .map_err(mapped)?;
                local_parent = agents
                    .activate_child(
                        tx,
                        host,
                        &delegated.assignment_id,
                        &started.id,
                        started.owner_epoch,
                    )
                    .map_err(mapped)?
                    .map_err(|_| StorageError::ScopeDenied)?;
            }
            let saved = tx
                .runs()
                .assignment(&local_parent.assignment_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let session = tx
                .sessions()
                .session(&saved.session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let ctx = coordinator_context(session, &local_parent, &started);
            source_checkpoint = line
                .checkpoint
                .as_ref()
                .map(|c| ancestry::checkpoint(tx, &ctx, c))
                .transpose()?;
            coordinator_ctx = Some(ctx);
        }
        let coordinator_ctx = coordinator_ctx.ok_or(StorageError::ScopeDenied)?;
        set_role(tx, source.role, &source.role_instructions)?;
        let control = crate::services::runs::control_of(tx.runs(), &root_id)?;
        let child = match &source.independent_review {
            Some(IndependentReview::Plan {
                revision,
                digest,
                draft,
                attempt,
                ..
            }) => {
                // A disposable profile reviews a retained specimen. It never receives an
                // approved plan slot or a Human principal. Visible target identities stay exact.
                let prior = tx
                    .work()
                    .feature_plan(&root_id.0)?
                    .ok_or(StorageError::ScopeDenied)?;
                if prior.approved.is_some() || prior.pending.is_some() {
                    return Err(StorageError::ScopeDenied);
                }
                let mut slot = prior.clone();
                slot.revision += 1;
                slot.pending_revision = Some(*revision);
                slot.pending = Some(
                    serde_json::to_value(crate::kernel::work_plan::PendingPlan {
                        draft: draft.clone(),
                        digest: digest.clone(),
                        review_required: true,
                        budget: None,
                    })
                    .map_err(|_| invalid())?,
                );
                tx.work().put_feature_plan(&slot, Some(prior.revision))?;
                let (target, existing) = crate::services::work::plan_review::next_target(
                    tx,
                    &root_id.0,
                    &started.id,
                    started.owner_epoch,
                )?
                .ok_or(StorageError::ScopeDenied)?;
                if existing.is_some() || target.digest != *digest || target.revision != *revision {
                    return Err(StorageError::ScopeDenied);
                }
                agents
                    .delegate_plan_review_with_views(
                        tx,
                        &coordinator_ctx,
                        &target,
                        Some(&attempt.source_views),
                    )
                    .map_err(mapped)?
            }
            Some(IndependentReview::Code(review)) => {
                crate::services::reviews::start_frozen_local_review(
                    tx,
                    review,
                    &coordinator_ctx,
                    agents,
                    &tasks,
                )?
            }
            None => agents
                .delegate(
                    tx,
                    &coordinator_ctx,
                    &crate::operations::agents::DelegateInput {
                        hosted_agent: None,
                        root_id: root_id.clone(),
                        expected_control_revision: Revision::new(control.revision)
                            .map_err(|_| invalid())?,
                        task_ids: BoundedList(tasks.clone()),
                        role_id: Id::new(source.role.as_str()).map_err(|_| invalid())?,
                        instruction: BoundedText(source.brief.clone()),
                        source_checkpoint_id: source_checkpoint,
                    },
                )
                .map_err(mapped)?,
        };
        agents
            .activate_child(
                tx,
                host,
                &child.assignment_id,
                &started.id,
                started.owner_epoch,
            )
            .map_err(mapped)?
            .map_err(|_| StorageError::ScopeDenied)?
    } else {
        coordinator
    };
    Ok(LocalWork {
        project,
        root: root_id,
        task_ids: tasks,
        activation: started.id,
        epoch: started.owner_epoch,
        agent,
    })
}

/// Materialize the assignment lineage after the supervisor has applied a new Resume
/// activation. The independent plan reviewer is single-launch and receives a new session.
pub fn resume_local(
    tx: &mut dyn WriteTransaction,
    host: &InvocationContext,
    local: &LocalWork,
    source: &FrozenAssignment,
    started: &StoredActivation,
    agents: &agents::AgentService,
    context: impl Fn(StoredSession, &AgentRecord, &StoredActivation) -> InvocationContext,
) -> Result<LocalWork, StorageError> {
    if local.root != started.root_id {
        return Err(StorageError::ScopeDenied);
    }
    let primary = agents
        .materialize_primary(tx, host, &started.id, started.owner_epoch)
        .map_err(mapped)?;
    let mut chain = Vec::new();
    let mut cursor = local.agent.assignment_id.clone();
    while cursor != primary.assignment_id {
        let row = tx
            .runs()
            .assignment(&cursor)?
            .ok_or(StorageError::ScopeDenied)?;
        if row.root_id != local.root
            || row.execution_id.as_ref() != Some(&started.id)
            || chain.len() > source.ancestors.len()
        {
            return Err(StorageError::ScopeDenied);
        }
        chain.push(row.id.clone());
        cursor = row.parent_id.ok_or(StorageError::ScopeDenied)?;
    }
    let mut agent = primary;
    for next in chain.into_iter().rev() {
        let assigned = if next == local.agent.assignment_id
            && let Some(IndependentReview::Plan {
                digest,
                revision,
                attempt,
                ..
            }) = &source.independent_review
        {
            // The old review remains attributed to its original single-launch session.
            // activate_child supersedes it through the ordinary Work ownership check.
            if agents
                .activate_child(tx, host, &next, &started.id, started.owner_epoch)
                .map_err(mapped)?
                .is_ok()
            {
                return Err(StorageError::ScopeDenied);
            }
            let (target, prior) = crate::services::work::plan_review::next_target(
                tx,
                &local.root.0,
                &started.id,
                started.owner_epoch,
            )?
            .ok_or(StorageError::ScopeDenied)?;
            if prior.is_some() || target.digest != *digest || target.revision != *revision {
                return Err(StorageError::ScopeDenied);
            }
            let owner = tx
                .runs()
                .assignment(&agent.assignment_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let session = tx
                .sessions()
                .session(&owner.session_id)?
                .ok_or(StorageError::ScopeDenied)?;
            agents
                .delegate_plan_review_with_views(
                    tx,
                    &context(session, &agent, started),
                    &target,
                    Some(&attempt.source_views),
                )
                .map_err(mapped)?
                .assignment_id
        } else {
            next
        };
        agent = agents
            .activate_child(tx, host, &assigned, &started.id, started.owner_epoch)
            .map_err(mapped)?
            .map_err(|_| StorageError::ScopeDenied)?;
    }
    Ok(LocalWork {
        activation: started.id.clone(),
        epoch: started.owner_epoch,
        agent,
        ..local.clone()
    })
}
