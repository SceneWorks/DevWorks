//! Native GitHub facts and paced intake. Remote payloads are evidence, never authority.
//! External effect truth remains in OperationJournal; this facet stores exact source bindings.
use super::{OperationRecord, StorageError};
use crate::protocol::{ActorId, Id, OperationId, OperationState, ProjectId, RootId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
/// `repository_id` is the canonical observed GitHub entity, independent of native checkouts.
pub struct GithubIssueKey {
    pub repository_id: Id,
    pub number: i64,
}

impl GithubIssueKey {
    pub fn comment_cursor_endpoint(&self) -> String {
        format!("issue-comments:{}", self.number)
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubAccount {
    pub id: Id,
    pub revision: i64,
    pub state: String,
    pub remote_user_id: Option<String>,
    pub login: Option<String>,
    pub credential_revision: i64,
    pub permission_revision: i64,
    pub granted_scopes: Vec<String>,
    #[serde(default)]
    pub granted_scopes_reported: bool,
    pub observed_at_ms: i64,
    pub last_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubRepository {
    pub id: Id,
    pub account_id: Id,
    pub revision: i64,
    pub remote_repository_id: String,
    pub owner: String,
    pub name: String,
    pub owner_kind: String,
    pub url: String,
    pub default_branch: Option<String>,
    pub permissions: Value,
    pub permission_revision: i64,
    pub observed_at_ms: i64,
}
/// One current native checkout association with an actual immutable server-identity observation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubRepositoryBinding {
    pub repository_id: Id,
    pub github_repository_id: Id,
    pub revision: i64,
    pub repository_revision: i64,
    /// Exact native registration remote captured at qualification; changed remotes revoke reads.
    pub registered_remote: String,
    pub observation_id: Id,
    /// Active or Detached. This association is data, never a grant.
    pub state: String,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubObservation {
    pub id: Id,
    pub repository_id: Id,
    pub kind: String,
    pub subject_id: String,
    pub remote_revision: String,
    pub url: String,
    pub head: Option<String>,
    pub payload: Value,
    pub source_updated_at_ms: Option<i64>,
    pub observed_at_ms: i64,
}
/// The caller supplies actual authorized repositories. A project restriction also filters
/// registered membership before paging. Project-owned work links have a separate restriction.
#[derive(Clone, Debug, Default)]
pub struct GithubScope {
    /// Authorized REAL native registration IDs; canonical remote identities are resolved through current bindings.
    pub repositories: Vec<Id>,
    pub project_id: Option<ProjectId>,
}
#[derive(Clone, Debug, Default)]
pub struct GithubObservationFilter {
    pub scope: GithubScope,
    pub kinds: Vec<String>,
    pub subject_id: Option<String>,
    pub head: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubPollCursor {
    pub repository_id: Id,
    pub endpoint: String,
    pub revision: i64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub next_page: Option<String>,
    pub watermark: Option<Value>,
    pub bootstrap_complete: bool,
    pub next_poll_at_ms: i64,
    pub last_polled_at_ms: Option<i64>,
    pub failure_count: i64,
    pub last_error: Option<String>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubIssueIntake {
    pub key: GithubIssueKey,
    pub revision: i64,
    pub state: String,
    pub observation_id: Id,
    /// Exact immutable observation ID, never a substituted/missing ETag.
    pub remote_revision: String,
    pub project_id: Option<ProjectId>,
    pub work_id: Option<RootId>,
    pub operation_id: Option<OperationId>,
    pub last_triaged_revision: Option<String>,
}
/// A queued or triaging issue with its current observation's rank, if eligible for admission.
pub struct GithubTriageIssue {
    pub issue: StoredGithubIssueIntake,
    pub eligible_observed_at_ms: Option<i64>,
}
#[derive(Clone, Debug, Default)]
pub struct GithubIntakeFilter {
    pub scope: GithubScope,
    pub states: Vec<String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubIntakeClock {
    pub revision: i64,
    pub interval_seconds: i64,
    pub last_admitted_at_ms: Option<i64>,
    pub next_admission_at_ms: i64,
}
#[derive(Clone, Debug)]
pub struct GithubAdmission {
    pub issue: StoredGithubIssueIntake,
    pub clock: GithubIntakeClock,
    pub operation: OperationRecord,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubWorkLink {
    pub work_id: RootId,
    pub project_id: ProjectId,
}
/// Accepted-completion proof. Draft/Sealed describe snapshot completeness only; the operation
/// references point to the current attempt and earlier operations remain in the journal.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubResolution {
    pub id: Id,
    pub key: GithubIssueKey,
    pub state: String,
    pub completion_digest: String,
    pub source_revision: String,
    pub obligation_revision: i64,
    pub summary_digest: String,
    pub comment_operation_id: OperationId,
    pub close_operation_id: OperationId,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GithubResolutionRetry {
    CommentAndClose,
    Close,
}

impl GithubResolutionRetry {
    pub fn after(comment: OperationState, close: OperationState) -> Option<Self> {
        use OperationState::{CancelledBeforeDispatch, Failed, ObservedComplete};
        match (comment, close) {
            (Failed | CancelledBeforeDispatch, Failed | CancelledBeforeDispatch) => {
                Some(Self::CommentAndClose)
            }
            (ObservedComplete, Failed | CancelledBeforeDispatch) => Some(Self::Close),
            _ => None,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubResolutionWitness {
    pub resolution_id: Id,
    pub work_id: RootId,
    pub project_id: ProjectId,
    pub work_revision: i64,
    pub evidence: Value,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum GithubObligationRetirementReason {
    UnstartedUnreproducible,
    Misrouted,
}
/// An actual service adjudication, not permission to adjudicate. The core rechecks work,
/// controls, verification and authority in the same UoW before calling the repository.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubObligationRetirement {
    pub id: Id,
    pub key: GithubIssueKey,
    pub work_id: RootId,
    pub project_id: ProjectId,
    pub work_revision: i64,
    pub obligation_revision: i64,
    pub reason: GithubObligationRetirementReason,
    pub operation_id: OperationId,
    pub actor_id: ActorId,
    pub observation_id: Id,
    pub adjudication_ref: Value,
    pub created_at_ms: i64,
}
/// A project-owned investigation of one inbound issue, retained across source updates.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubTriageCase {
    pub id: Id,
    pub revision: i64,
    pub key: GithubIssueKey,
    pub project_id: ProjectId,
    pub work_id: RootId,
    pub source_revision: String,
    pub triage_operation_id: OperationId,
    pub state: String,
    pub evidence: Option<Value>,
}

/// Source requested by a committed GitHub ref event for one native indexing run.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredGithubIndexTarget {
    pub run_id: Id,
    pub repository_id: Id,
    pub github_repository_id: Id,
    pub repository_revision: i64,
    pub registered_remote: String,
    pub reference: String,
    pub head: String,
    pub source_event: crate::protocol::EventId,
}

pub trait GithubRead {
    fn github_triage_case(
        &self,
        key: &GithubIssueKey,
        project: &ProjectId,
    ) -> Result<Option<StoredGithubTriageCase>, StorageError>;

    fn github_index_target(
        &self,
        run: &Id,
    ) -> Result<Option<StoredGithubIndexTarget>, StorageError>;

    /// Actual retained source association for the core artifact lifecycle guard, never a grant.
    fn github_adjudication_owner(
        &self,
        artifact: &Id,
        version: Option<&Id>,
    ) -> Result<Option<StoredGithubObligationRetirement>, StorageError>;
    fn github_related_work(
        &self,
        key: &GithubIssueKey,
        project: Option<&ProjectId>,
        after: Option<&RootId>,
        limit: u16,
    ) -> Result<Vec<GithubWorkLink>, StorageError>;
    fn github_obligation_retirements(
        &self,
        key: &GithubIssueKey,
        project: Option<&ProjectId>,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredGithubObligationRetirement>, StorageError>;
    fn github_repository_by_remote_id(
        &self,
        remote_id: &str,
    ) -> Result<Option<StoredGithubRepository>, StorageError>;
    /// Active is projected Stale when its native registration is missing, deleted or changed.
    /// The immutable binding-history snapshots retain their original recorded state.
    fn github_repository_binding(
        &self,
        repository: &Id,
    ) -> Result<Option<StoredGithubRepositoryBinding>, StorageError>;
    /// Active native registrations bound to one canonical repository at their current remote.
    fn github_bound_registrations(
        &self,
        canonical: &Id,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<Id>, StorageError>;
    fn github_repository_binding_history(
        &self,
        repository: &Id,
        after_revision: Option<i64>,
        limit: u16,
    ) -> Result<Vec<StoredGithubRepositoryBinding>, StorageError>;
    fn github_discovered_repository(
        &self,
        id: &Id,
    ) -> Result<Option<StoredGithubRepository>, StorageError>;
    /// Trusted account discovery view; public callers still require actual account/scope authority.
    fn github_account_repositories(
        &self,
        account: &Id,
        owner: Option<&str>,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredGithubRepository>, StorageError>;
    fn github_account(&self) -> Result<Option<StoredGithubAccount>, StorageError>;
    fn github_repository(
        &self,
        repository: &Id,
    ) -> Result<Option<StoredGithubRepository>, StorageError>;
    fn github_repositories(
        &self,
        scope: &GithubScope,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredGithubRepository>, StorageError>;
    fn github_observation(
        &self,
        id: &Id,
        scope: &GithubScope,
    ) -> Result<Option<StoredGithubObservation>, StorageError>;
    fn github_observations(
        &self,
        filter: &GithubObservationFilter,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredGithubObservation>, StorageError>;
    /// Latest open pull requests of an already-authorized canonical repository, by number.
    fn github_open_pulls(
        &self,
        repository: &Id,
        after: i64,
        limit: u16,
    ) -> Result<Vec<StoredGithubObservation>, StorageError>;
    fn github_poll_cursor(
        &self,
        repository: &Id,
        endpoint: &str,
    ) -> Result<Option<StoredGithubPollCursor>, StorageError>;
    fn github_issue(
        &self,
        key: &GithubIssueKey,
        scope: &GithubScope,
    ) -> Result<Option<StoredGithubIssueIntake>, StorageError>;
    fn github_issues(
        &self,
        filter: &GithubIntakeFilter,
        after: Option<&GithubIssueKey>,
        limit: u16,
    ) -> Result<Vec<StoredGithubIssueIntake>, StorageError>;
    /// Scan queued and triaging issues. Pass the last returned key to continue.
    /// Keep ineligible observations in the page so recovery can settle older admissions.
    fn github_triage_issues(
        &self,
        scope: &GithubScope,
        after: Option<&GithubIssueKey>,
        limit: u16,
    ) -> Result<Vec<GithubTriageIssue>, StorageError> {
        self.github_issues(
            &GithubIntakeFilter {
                scope: scope.clone(),
                states: vec!["Queued".into(), "Triaging".into()],
            },
            after,
            limit,
        )?
        .into_iter()
        .map(|issue| {
            let eligible_observed_at_ms = self
                .github_observation(&issue.observation_id, scope)?
                .filter(|observation| {
                    issue.work_id.is_some() || observation.payload["state"] == "open"
                })
                .map(|observation| observation.observed_at_ms);
            Ok(GithubTriageIssue {
                issue,
                eligible_observed_at_ms,
            })
        })
        .collect()
    }
    /// Implicit initial revision one, interval1800, no accumulated credits.
    fn github_intake_clock(&self) -> Result<GithubIntakeClock, StorageError>;
    /// Current issues linked to one work item in the already-authorized canonical repository.
    fn github_issues_for_work(
        &self,
        work: &RootId,
        repository: &Id,
        limit: u16,
    ) -> Result<Vec<StoredGithubIssueIntake>, StorageError>;
    fn github_obligation_revision(&self, key: &GithubIssueKey) -> Result<i64, StorageError>;
    fn github_work_links(
        &self,
        key: &GithubIssueKey,
        project: Option<&ProjectId>,
        after: Option<&RootId>,
        limit: u16,
    ) -> Result<Vec<GithubWorkLink>, StorageError>;
    fn github_resolution(&self, id: &Id) -> Result<Option<StoredGithubResolution>, StorageError>;
    fn github_resolutions(
        &self,
        key: &GithubIssueKey,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredGithubResolution>, StorageError>;
    fn github_resolution_witnesses(
        &self,
        resolution: &Id,
        project: Option<&ProjectId>,
        after: Option<&RootId>,
        limit: u16,
    ) -> Result<Vec<StoredGithubResolutionWitness>, StorageError>;
}
pub trait GithubRepository: GithubRead {
    fn put_github_triage_case(
        &mut self,
        case: &StoredGithubTriageCase,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;

    fn put_github_index_target(
        &mut self,
        target: &StoredGithubIndexTarget,
    ) -> Result<(), StorageError>;

    fn retire_github_work_link(
        &mut self,
        witness: &StoredGithubObligationRetirement,
    ) -> Result<(), StorageError>;
    fn put_github_repository_binding(
        &mut self,
        row: &StoredGithubRepositoryBinding,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;
    fn put_github_account(
        &mut self,
        row: &StoredGithubAccount,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;
    fn put_github_repository(
        &mut self,
        row: &StoredGithubRepository,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;
    /// Idempotent immutable source facts; duplicate polls return the original winning observation.
    fn append_github_observation(
        &mut self,
        row: &StoredGithubObservation,
    ) -> Result<StoredGithubObservation, StorageError>;
    fn put_github_poll_cursor(
        &mut self,
        row: &StoredGithubPollCursor,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;
    fn put_github_issue(
        &mut self,
        row: &StoredGithubIssueIntake,
        expected: Option<i64>,
    ) -> Result<(), StorageError>;
    fn set_github_intake_interval(
        &mut self,
        expected: i64,
        seconds: i64,
    ) -> Result<GithubIntakeClock, StorageError>;
    /// Atomically binds one real github.triage intent (payload repositoryId/issueNumber/sourceRevision)
    /// and advances the global clock from NOW. Lost-ack replay of that same operation spends no slot.
    fn admit_github_issue(
        &mut self,
        key: &GithubIssueKey,
        expected_issue: i64,
        expected_clock: i64,
        operation: &OperationId,
    ) -> Result<Option<GithubAdmission>, StorageError>;
    fn link_github_work(
        &mut self,
        key: &GithubIssueKey,
        work: &RootId,
        expected_work_revision: i64,
    ) -> Result<(), StorageError>;
    fn insert_github_resolution(
        &mut self,
        row: &StoredGithubResolution,
    ) -> Result<StoredGithubResolution, StorageError>;
    fn retry_github_resolution(
        &mut self,
        previous: &StoredGithubResolution,
        comment: &OperationId,
        close: &OperationId,
    ) -> Result<(), StorageError>;
    fn insert_github_resolution_witness(
        &mut self,
        row: &StoredGithubResolutionWitness,
    ) -> Result<(), StorageError>;
    fn seal_github_resolution(
        &mut self,
        id: &Id,
        expected_witness_count: i64,
    ) -> Result<StoredGithubResolution, StorageError>;
}
