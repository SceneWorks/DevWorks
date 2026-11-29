//! Authentication and bounded projection of a native local review into a private managed profile.
use super::{FrozenLocalReview, ReviewDiffArtifact, ReviewStateRecord, ReviewTarget, local};
use crate::context::{InvocationContext, PrincipalKind};
use crate::ports::IdKind;
use crate::ports::storage::{
    ArtifactRead, ArtifactState, GitRead, GithubRead, IndexRead, NewOperation, OperationRead,
    ProjectRead, StorageError, StoredCodeReview, WriteTransaction,
};
use crate::protocol::provider::Digest;
use crate::protocol::records::{
    AgentRecord, LocalReviewEvidence, ReviewObservationState, ReviewRecord, ReviewSourceKind,
    ReviewState,
};
use crate::protocol::support::BoundedList;
use crate::protocol::{ActorId, Id, OperationId, ProjectId};
use crate::services::agents::AgentService;
use crate::services::kernel::{Failure, counter, rev};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(super) struct ReviewArtifactWitness {
    source: ReviewDiffArtifact,
    artifact_revision: i64,
    scope_revision: i64,
    reference_revision: i64,
    blob_generation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    origin: Option<ReviewPatchOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
struct ReviewPatchOrigin {
    worktree: Id,
    work: Id,
    head: crate::protocol::data::GitOid,
}

fn exact_patch(
    read: &dyn ArtifactRead,
    source: &ReviewDiffArtifact,
    project: &ProjectId,
    requester: &ActorId,
    review: &Id,
    diff: &str,
) -> Result<(ReviewArtifactWitness, Value), StorageError> {
    let r = &source.reference;
    let artifact = read
        .artifact(&r.artifact_id)?
        .filter(|artifact| {
            artifact.state == ArtifactState::Live
                && artifact.scope.project() == Some(project)
                && artifact.origin_project_id.as_ref() == Some(project)
                && artifact.owner.as_ref() == Some(requester)
                && artifact.current_version_id.as_ref() == Some(&r.version_id)
        })
        .ok_or(StorageError::ScopeDenied)?;
    let version = read
        .version(&r.version_id)?
        .filter(|version| {
            version.live()
                && version.artifact_id == r.artifact_id
                && version.blob_digest == r.sha256.as_str()
                && version.byte_count == r.byte_length.get()
                && version.media_type == r.media_type
                && r.media_type == "text/x-diff"
        })
        .ok_or(StorageError::ScopeDenied)?;
    let derived = &artifact.provenance["derived"];
    if derived["kind"] != "CodeReviewDiff"
        || derived["reviewId"].as_str() != Some(review.as_str())
        || derived["repositoryId"].as_str() != Some(source.repository_id.as_str())
        || derived
            .get("diffDigest")
            .is_some_and(|digest| digest.as_str() != Some(diff))
        || version.byte_count <= 0
    {
        return Err(StorageError::ScopeDenied);
    }
    // These exact public identities are the entire derived projection. The artifact's
    // requester, staging operation and all other provenance remain in the parent.
    let provenance = json!({
        "kind": "CodeReviewDiff",
        "reviewId": review,
        "repositoryId": source.repository_id,
        "diffDigest": diff,
    });
    Ok((
        ReviewArtifactWitness {
            source: source.clone(),
            artifact_revision: artifact.revision,
            scope_revision: artifact.scope_revision,
            reference_revision: artifact.reference_revision,
            blob_generation: version.blob_generation,
            origin: None,
        },
        provenance,
    ))
}

impl FrozenLocalReview {
    pub fn authenticate_operation(
        &self,
        operations: &dyn OperationRead,
    ) -> Result<(), StorageError> {
        let row = operations
            .operation(&self.operation)?
            .ok_or(StorageError::ScopeDenied)?;
        if row.capability != "reviews.request"
            || row.root_id.as_ref() != Some(&self.root)
            || crate::ports::storage::is_terminal(row.state)
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    /// Bind the native selected source to current immutable artifact, repository and view
    /// witnesses. The parent uses these typed captures in preparation and in transaction.
    pub fn authenticate_artifacts(
        &mut self,
        artifacts: &dyn ArtifactRead,
    ) -> Result<(), StorageError> {
        self.validate_original_target()?;
        self.source_witnesses = self
            .input
            .source_artifacts
            .iter()
            .map(|source| {
                let (mut witness, _) = self.exact_patch(artifacts, source)?;
                let version = artifacts
                    .version(&source.reference.version_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                let binding = &version.source["source"]["binding"];
                let diff: crate::protocol::records::LocalReviewDiff =
                    serde_json::from_value(binding["source"].clone())
                        .map_err(|_| StorageError::ScopeDenied)?;
                let work: Id = serde_json::from_value(binding["workId"].clone())
                    .map_err(|_| StorageError::ScopeDenied)?;
                let original = match &self.target {
                    ReviewTarget::Local { target } => {
                        target.task_id == work
                            && target.diffs.0.iter().any(|entry| {
                                entry.repository_id == diff.repository_id
                                    && entry.worktree_id == diff.worktree_id
                                    && entry.base == diff.base
                                    && entry.head == diff.head
                            })
                    }
                    ReviewTarget::PullRequests { barrier } => {
                        barrier.repositories.iter().any(|repo| {
                            repo.repository_id == diff.repository_id
                                && repo.observed_base == diff.base
                                && repo.expected_head == diff.head
                        })
                    }
                };
                if !original
                    || diff.repository_id != source.repository_id
                    || binding["sha256"].as_str() != Some(source.reference.sha256.as_str())
                {
                    return Err(StorageError::ScopeDenied);
                }
                witness.origin = Some(ReviewPatchOrigin {
                    worktree: diff.worktree_id,
                    work,
                    head: diff.head,
                });
                Ok(witness)
            })
            .collect::<Result<_, StorageError>>()?;
        Ok(())
    }

    /// The parent review remains attributable to the exact current Git targets that produced
    /// its saved patch versions. No live Git transport or working tree is opened here.
    pub fn authenticate_git_targets(&mut self, git: &dyn GitRead) -> Result<(), StorageError> {
        if self.source_witnesses.len() != self.input.source_artifacts.len() {
            return Err(StorageError::ScopeDenied);
        }
        self.git_witnesses = self
            .source_witnesses
            .iter()
            .zip(&self.input.source_artifacts)
            .map(|(witness, source)| {
                let origin = witness.origin.as_ref().ok_or(StorageError::ScopeDenied)?;
                let tree = git
                    .git_worktree(&origin.worktree)?
                    .filter(|tree| {
                        !tree.removed
                            && tree.pending_operation_id.is_none()
                            && tree.work_id == origin.work
                            && tree.repository_id == source.repository_id
                            && tree.head == origin.head
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                Ok((tree.id, tree.revision, tree.ownership_revision))
            })
            .collect::<Result<_, StorageError>>()?;
        Ok(())
    }

    pub fn authenticate_repositories(
        &mut self,
        projects: &dyn ProjectRead,
    ) -> Result<(), StorageError> {
        self.repository_witnesses = self
            .input
            .source_artifacts
            .iter()
            .map(|source| {
                let id = &source.repository_id;
                if !projects.repository_projects(id)?.contains(&self.project) {
                    return Err(StorageError::ScopeDenied);
                }
                let row = projects
                    .repository(id)?
                    .filter(|repo| repo.lifecycle == "Active")
                    .ok_or(StorageError::ScopeDenied)?;
                Ok((id.clone(), row.revision))
            })
            .collect::<Result<_, StorageError>>()?;
        Ok(())
    }

    /// A pull-request fallback remains eligible only while the exact source observed by
    /// production readiness still matches its open pull request and base.
    pub fn authenticate_pull_targets(&self, github: &dyn GithubRead) -> Result<(), StorageError> {
        if let ReviewTarget::PullRequests { barrier } = &self.target {
            for round in &self.rounds {
                let repo = barrier
                    .repositories
                    .iter()
                    .find(|entry| {
                        entry.repository_id == round.repository_id
                            && entry.pull_request_id == round.pull_id
                    })
                    .ok_or(StorageError::ScopeDenied)?;
                if !super::readiness::observed_pull_target(
                    github,
                    &self.project,
                    &repo.repository_id,
                    round.pull_number,
                    &repo.expected_head.hex,
                    &repo.observed_base.hex,
                )? {
                    return Err(StorageError::ScopeDenied);
                }
            }
        }
        Ok(())
    }

    pub fn authenticate_views(&mut self, indexing: &dyn IndexRead) -> Result<(), StorageError> {
        self.view_witnesses = self
            .input
            .source_artifacts
            .iter()
            .map(|source| {
                let id = &source.repository_id;
                let view = indexing
                    .published(id)?
                    .map(|head| {
                        let view = indexing
                            .view(&head.view_id)?
                            .filter(|v| &v.repository_id == id)
                            .ok_or(StorageError::ScopeDenied)?;
                        Ok::<_, StorageError>((head.view_id, head.revision, view.view_digest))
                    })
                    .transpose()?;
                Ok((id.clone(), view))
            })
            .collect::<Result<_, StorageError>>()?;
        Ok(())
    }

    fn validate_original_target(&self) -> Result<(), StorageError> {
        let target = match &self.target {
            ReviewTarget::Local { target } => {
                let witnesses = self.input.source_artifacts.iter().map(|source| {
                    let diff = target.diffs.0.iter().find(|d| d.repository_id == source.repository_id)
                        .ok_or(StorageError::ScopeDenied)?;
                    Ok(json!({"source":diff, "workId":target.task_id, "sha256":source.reference.sha256}))
                }).collect::<Result<Vec<_>, StorageError>>()?;
                if target.diffs.0.len() != witnesses.len() {
                    return Err(StorageError::ScopeDenied);
                }
                json!(witnesses)
            }
            ReviewTarget::PullRequests { barrier } => {
                if self.fallback.len() != self.input.source_artifacts.len()
                    || self.rounds.len() != self.input.source_artifacts.len()
                    || self.rounds.iter().any(|round| !round.fallback_requested)
                    || self.input.source_artifacts.iter().any(|source| {
                        !barrier
                            .repositories
                            .iter()
                            .any(|repo| repo.repository_id == source.repository_id)
                    })
                {
                    return Err(StorageError::ScopeDenied);
                }
                json!(barrier)
            }
        };
        if crate::fingerprint::canonical_digest(&target)
            .ok()
            .as_deref()
            != Some(self.input.diff_digest.as_str())
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    fn exact_patch(
        &self,
        read: &dyn ArtifactRead,
        source: &ReviewDiffArtifact,
    ) -> Result<(ReviewArtifactWitness, Value), StorageError> {
        exact_patch(
            read,
            source,
            &self.project,
            &self.requester,
            &self.input.review_id,
            &self.input.diff_digest,
        )
    }

    /// Check the actual bound requester's source version and return only its public
    /// review-diff provenance for a managed copy or native prompt.
    pub fn patch_provenance(
        &self,
        read: &dyn ArtifactRead,
        index: usize,
    ) -> Result<Value, StorageError> {
        let source = self
            .input
            .source_artifacts
            .get(index)
            .ok_or(StorageError::ScopeDenied)?;
        let (current, provenance) = self.exact_patch(read, source)?;
        if self.source_witnesses.get(index).is_some_and(|frozen| {
            frozen.source != current.source
                || frozen.artifact_revision != current.artifact_revision
                || frozen.scope_revision != current.scope_revision
                || frozen.reference_revision != current.reference_revision
                || frozen.blob_generation != current.blob_generation
        }) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(provenance)
    }

    /// Validate the provenance returned with the bytes from the custody read.
    pub fn matches_read(&self, index: usize, provenance: &Value) -> bool {
        self.input
            .source_artifacts
            .get(index)
            .is_some_and(|source| {
                let derived = &provenance["derived"];
                derived["kind"] == "CodeReviewDiff"
                    && derived["reviewId"].as_str() == Some(self.input.review_id.as_str())
                    && derived["repositoryId"].as_str() == Some(source.repository_id.as_str())
                    && derived.get("diffDigest").is_none_or(|digest| {
                        digest.as_str() == Some(self.input.diff_digest.as_str())
                    })
            })
    }
}

/// Register exactly one frozen review in the disposable child and use the ordinary
/// native local-review scheduler to bind its independent delegated assignment.
pub fn start_frozen_local_review(
    tx: &mut dyn WriteTransaction,
    frozen: &FrozenLocalReview,
    coordinator: &InvocationContext,
    agents: &AgentService,
    local_tasks: &[Id],
) -> Result<AgentRecord, StorageError> {
    let store = tx.store();
    let host = store.host_actor.clone();
    if !host.0.as_str().starts_with("trial-host-")
        || coordinator.store_id() != &store.store_id
        || coordinator.principal_kind() != PrincipalKind::Agent
        || coordinator.restore_epoch().get() != store.restore_epoch
        || frozen.source_witnesses.len() != frozen.input.source_artifacts.len()
        || frozen.repository_witnesses.len() != frozen.input.source_artifacts.len()
        || frozen.git_witnesses.len() != frozen.input.source_artifacts.len()
        || frozen.view_witnesses.len() != frozen.input.source_artifacts.len()
    {
        return Err(StorageError::ScopeDenied);
    }
    let epoch = store.restore_epoch;
    let root = coordinator
        .root_id()
        .ok_or(StorageError::ScopeDenied)?
        .clone();
    let project = coordinator
        .project_id()
        .ok_or(StorageError::ScopeDenied)?
        .clone();
    let id = frozen.input.review_id.clone();
    if tx.git().code_review(&id)?.is_some() {
        return Err(StorageError::ScopeDenied);
    }
    frozen.validate_original_target()?;
    for (source, witness) in frozen
        .input
        .source_artifacts
        .iter()
        .zip(&frozen.source_witnesses)
    {
        if source != &witness.source {
            return Err(StorageError::ScopeDenied);
        }
        exact_patch(
            tx.artifacts(),
            source,
            &project,
            &host,
            &id,
            &frozen.input.diff_digest,
        )?;
    }
    let digest = Digest::try_from(frozen.input.diff_digest.clone())
        .map_err(|_| StorageError::ScopeDenied)?;
    let mut fallback = Vec::new();
    let mut rounds = Vec::new();
    let (target, local_review) = match &frozen.target {
        ReviewTarget::Local { target } => {
            let [task] = local_tasks else {
                return Err(StorageError::ScopeDenied);
            };
            let work = tx.work().work(task)?.ok_or(StorageError::ScopeDenied)?;
            if work.parent_feature_id.as_ref() != Some(&root.0) || work.project_id != project {
                return Err(StorageError::ScopeDenied);
            }
            let mut target = target.clone();
            target.task_id = task.clone();
            for diff in &mut target.diffs.0 {
                diff.worktree_id = tx.new_id(IdKind::Link);
            }
            (
                ReviewTarget::Local {
                    target: target.clone(),
                },
                Some(LocalReviewEvidence {
                    target,
                    diff_digest: digest.clone(),
                    state: ReviewObservationState::Requested,
                    reviewer_actor_id: None,
                    reviewer_session_id: None,
                    completed_at: None,
                    finding_count: counter(0),
                    report: None,
                }),
            )
        }
        ReviewTarget::PullRequests { barrier } => {
            if !local_tasks.is_empty() {
                return Err(StorageError::ScopeDenied);
            }
            let mut barrier = barrier.clone();
            barrier.root_id = root.clone();
            barrier.repositories.retain(|repo| {
                frozen
                    .input
                    .source_artifacts
                    .iter()
                    .any(|source| source.repository_id == repo.repository_id)
            });
            barrier.dependencies.clear();
            for repo in &mut barrier.repositories {
                let source = frozen
                    .input
                    .source_artifacts
                    .iter()
                    .find(|source| source.repository_id == repo.repository_id)
                    .ok_or(StorageError::ScopeDenied)?;
                repo.evidence = source.reference.clone();
                repo.policy_revision = coordinator.policy_revision().clone();
            }
            for source in &frozen.fallback {
                let mut source = source.clone();
                source.source_id = Id::new("independent-reviewer").expect("static ID");
                if matches!(source.source_kind, ReviewSourceKind::InAppFallback) {
                    // The native scheduler recreates the local fallback attribution.
                    source.source_kind = ReviewSourceKind::GitHubAutomation;
                }
                source.run_id = None;
                source.state = ReviewObservationState::Requested;
                source.completed_at = None;
                source.evidence = BoundedList(Vec::new());
                source.finding_count = counter(0);
                source.zero_findings_confirmed = false;
                source.policy_revision = coordinator.policy_revision().clone();
                fallback.push(source);
            }
            for round in &frozen.rounds {
                let mut round = round.clone();
                round.bot_id = None;
                round.observed_ids.clear();
                round.delivery_rules = None;
                rounds.push(round);
            }
            (ReviewTarget::PullRequests { barrier }, None)
        }
    };
    let operation = OperationId(tx.new_id(IdKind::Operation));
    tx.operations().record_intent(NewOperation {
        id: operation.clone(),
        root_id: Some(root.clone()),
        assignment_id: coordinator.assignment_id().cloned(),
        capability: "reviews.request".into(),
        schema_version: 1,
        args_digest: frozen.state_digest.clone(),
        payload: json!({"reviewId":id}),
    })?;
    let state = ReviewStateRecord {
        value: ReviewRecord {
            id: id.clone(),
            revision: rev(1),
            root_id: root.clone(),
            state: ReviewState::Pending,
            barrier: None,
            finding_ids: BoundedList(Vec::new()),
            head_digest: digest,
            sources: BoundedList(fallback),
            local_review,
            candidate_repair: None,
        },
        target,
        requested_by: host,
        revision_of_policy: coordinator.policy_revision().get(),
        source_artifacts: frozen.input.source_artifacts.clone(),
        local_binding: None,
        operation,
        restore_epoch: epoch,
        failure: None,
        final_rounds: rounds,
        verified_candidates: Vec::new(),
    };
    tx.git().put_code_review(
        &StoredCodeReview {
            id,
            project_id: project,
            root_id: root,
            revision: 1,
            state: "Pending".into(),
            body: serde_json::to_value(&state).map_err(|_| StorageError::ScopeDenied)?,
        },
        None,
    )?;
    local::schedule_local(tx, agents, coordinator)
        .map_err(Failure::into_storage)?
        .ok_or(StorageError::ScopeDenied)
}
