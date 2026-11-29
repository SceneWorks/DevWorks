//! Revision-bound code review and evidence used by Git delivery.
mod candidate;
mod commands;
mod effect;
pub(crate) mod escalation;
mod final_review;
mod findings;
mod local;
mod local_fix;
mod managed_profile;
pub(crate) use local::frozen_local_review;
pub use local::{
    CodeReviewReport, FrozenLocalReview, LocalReviewInput, bound_local_review, schedule_local,
};
pub use managed_profile::start_frozen_local_review;
pub mod policy;
mod queries;
mod readiness;
mod remote;

use crate::context::InvocationContext;
use crate::ports::storage::{ApplicationStore, ReadSnapshot, StorageError, StoredCodeReview};
use crate::ports::{Clock, IdSource};
use crate::protocol::data::DeliveryBarrier;
use crate::protocol::provider::ArtifactRef;
use crate::protocol::records::{LocalReviewTarget, ReviewRecord};
use crate::protocol::{ActorId, DomainErrorCode, Id, RootId};
use crate::services::kernel::{Failure, Refusal, not_found};
use crate::services::{artifacts::ArtifactService, git::GitService};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::sync::Arc;

pub const REVISION: u32 = 15;
pub const EFFECT_CONSUMER: &str = "code-review";

pub struct ReviewService {
    ids: Arc<dyn IdSource>,
    store: Arc<dyn ApplicationStore>,
    git: Arc<GitService>,
    artifacts: Arc<ArtifactService>,
    clock: Arc<dyn Clock>,
    github: Option<Arc<crate::services::github::GitHubService>>,
}

/// Reuse the same local finding and exact-candidate rules before the Git owner admits
/// publication. Review attribution remains attached to the task's original diff.
pub(crate) fn integration_review(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    feature: &RootId,
    repository: &Id,
    proof: &crate::protocol::data::FeatureTaskIntegration,
) -> Result<i64, Failure> {
    let (row, state) = visible_review(snapshot, ctx, &proof.review_id)?;
    let ReviewTarget::Local { target } = &state.target else {
        return Err(StorageError::ScopeDenied.into());
    };
    if &row.root_id != feature
        || target.task_id != proof.task_id
        || state.revision_of_policy != ctx.policy_revision().get()
        || !matches!(
            state.value.state,
            crate::protocol::records::ReviewState::Ready
        )
        || !target.diffs.0.iter().any(|diff| {
            &diff.repository_id == repository
                && diff.worktree_id == proof.task_worktree_id
                && diff.base == proof.reviewed_base
                && diff.head == proof.reviewed_head
        })
    {
        return Err(StorageError::ScopeDenied.into());
    }
    let mut candidate = target.clone();
    for diff in &mut candidate.diffs.0 {
        let tree = snapshot
            .git()
            .git_worktree(&diff.worktree_id)?
            .filter(|tree| {
                tree.work_id == proof.task_id
                    && tree.repository_id == diff.repository_id
                    && !tree.removed
                    && tree.pending_operation_id.is_none()
            })
            .ok_or(StorageError::ScopeDenied)?;
        diff.head = tree.head;
        if &diff.repository_id == repository && diff.head != proof.task_head {
            return Err(StorageError::ScopeDenied.into());
        }
    }
    let mut blockers = Vec::new();
    readiness::collect_local_blockers(snapshot, &state, target, &candidate, &mut blockers)?;
    if !blockers.is_empty() {
        return Err(StorageError::ScopeDenied.into());
    }
    Ok(row.revision)
}

pub(crate) fn recorded_no_changes(
    tx: &mut dyn crate::ports::storage::WriteTransaction,
    root: &RootId,
    task: &Id,
    review: &Id,
    repository: &Id,
) -> Result<bool, StorageError> {
    let Some(row) = tx.git().code_review(review)? else {
        return Ok(false);
    };
    let saved: ReviewStateRecord = decode(&row.body).map_err(Failure::into_storage)?;
    let ReviewTarget::Local { target } = saved.target else {
        return Ok(false);
    };
    if &row.root_id != root
        || &target.task_id != task
        || !matches!(
            saved.value.state,
            crate::protocol::records::ReviewState::Ready
        )
    {
        return Ok(false);
    }
    let Some(diff) = target
        .diffs
        .0
        .iter()
        .find(|diff| &diff.repository_id == repository && diff.base == diff.head)
    else {
        return Ok(false);
    };
    Ok(tx
        .git()
        .git_worktree(&diff.worktree_id)?
        .is_some_and(|tree| {
            !tree.removed
                && tree.pending_operation_id.is_none()
                && tree.work_id == *task
                && tree.repository_id == *repository
                && tree.head == diff.head
        }))
}

impl ReviewService {
    pub fn new(
        ids: Arc<dyn IdSource>,
        store: Arc<dyn ApplicationStore>,
        git: Arc<GitService>,
        artifacts: Arc<ArtifactService>,
        clock: Arc<dyn Clock>,
        github: Option<Arc<crate::services::github::GitHubService>>,
    ) -> Self {
        Self {
            ids,
            store,
            git,
            artifacts,
            clock,
            github,
        }
    }
}

/// A review's attribution remains on the original request if a later candidate is qualified.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewStateRecord {
    value: ReviewRecord,
    target: ReviewTarget,
    requested_by: ActorId,
    revision_of_policy: i64,
    source_artifacts: Vec<ReviewDiffArtifact>,
    local_binding: Option<local::LocalBinding>,
    operation: crate::protocol::OperationId,
    restore_epoch: i64,
    failure: Option<String>,
    #[serde(default)]
    final_rounds: Vec<final_review::FinalRound>,
    #[serde(default)]
    verified_candidates: Vec<crate::protocol::records::ReviewCandidateRepair>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewDiffArtifact {
    pub repository_id: Id,
    pub reference: ArtifactRef,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", deny_unknown_fields)]
enum ReviewTarget {
    Local { target: LocalReviewTarget },
    PullRequests { barrier: DeliveryBarrier },
}

fn decode<T: DeserializeOwned>(value: &serde_json::Value) -> Result<T, Failure> {
    serde_json::from_value(value.clone()).map_err(|_| {
        StorageError::InvalidRecord("stored code review state is invalid".into()).into()
    })
}

fn not_implemented() -> Failure {
    Refusal::new(DomainErrorCode::UnsupportedCapability, "review", None).into()
}

fn visible_review(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    id: &Id,
) -> Result<(StoredCodeReview, ReviewStateRecord), Failure> {
    let missing = || not_found("review", id);
    let row = snapshot.git().code_review(id)?.ok_or_else(missing)?;
    let root = crate::services::work::visible_work(snapshot.work(), ctx, &row.root_id.0)
        .map_err(|_| missing())?;
    if root.project_id != row.project_id {
        return Err(missing().into());
    }
    let review: ReviewStateRecord = decode(&row.body)?;
    Ok((row, review))
}
