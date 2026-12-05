//! The app-wide intake gate. Recording an issue observation never spends an admission.
use super::GitHubService;
use super::credentials;
use crate::fingerprint::sha256_hex;
use crate::ports::IdKind;
use crate::ports::storage::{
    Cancellation, ConfigScope, GithubAdmission, GithubIssueKey, GithubRead, GithubScope, NewEvent,
    NewOperation, NewQueueEntry, OperationRead, ProjectRead, ReadOptions, ReadSnapshot,
    RepositoryFilter, StorageError, StoredGithubIssueIntake, WriteOptions, WriteTransaction,
    is_terminal, read_snapshot, run_write,
};
use crate::protocol::{ActorId, EventId, Id, OperationId};
use crate::services::runs::ControlService;
use crate::settings::{
    catalog::descriptor,
    model::{chain, current_layer},
};
use serde_json::json;
use std::sync::Arc;

pub const CONSUMER: &str = "github-triage";
pub(super) const CAPABILITY: &str = "github.triage";
const INTERVAL: &str = "github.issueTriageIntervalSeconds";
const PAGE: u16 = 100;
const ISSUE_PAGE: u16 = 500;

#[derive(Clone, Copy, PartialEq, Eq)]
struct AdmissionGate {
    credential_revision: i64,
    permission_revision: i64,
    clock_revision: i64,
}

type IssueRevision = (GithubIssueKey, i64);

#[derive(Default)]
struct Selection {
    candidate: Option<IssueRevision>,
    recoveries: Vec<IssueRevision>,
}

impl GitHubService {
    /// Atomically admit one real observation and enqueue a recoverable triage delivery.
    /// The runtime calls this only when it has a triage executor.
    pub fn admit_triage(
        &self,
        control: Arc<ControlService>,
    ) -> Result<Option<GithubAdmission>, StorageError> {
        self.admit_triage_cancellable(control, &Cancellation::new())
    }

    pub fn admit_triage_cancellable(
        &self,
        control: Arc<ControlService>,
        cancellation: &Cancellation,
    ) -> Result<Option<GithubAdmission>, StorageError> {
        let write = WriteOptions {
            cancellation: Some(cancellation.clone()),
            ..WriteOptions::host_state()
        };
        let Some(gate) = run_write(&*self.store, write.clone(), admission_gate)? else {
            return Ok(None);
        };

        // Rank candidates against a coherent read snapshot. The database writer remains
        // available while this scan checks the backlog and the linked work's eligibility.
        let read = ReadOptions {
            cancellation: Some(cancellation.clone()),
            ..ReadOptions::default()
        };
        let selection = read_snapshot(&*self.store, &read, |snapshot| {
            select(snapshot, gate, &control, cancellation)
        })?;
        for page in selection.recoveries.chunks(usize::from(PAGE)) {
            let page = page.to_vec();
            run_write(&*self.store, write.clone(), move |tx| {
                if admission_gate(tx)? == Some(gate) {
                    let scope = current_scope(tx, gate)?;
                    for (key, revision) in page {
                        if let Some(issue) = current_issue(tx, &scope, &key, revision)?
                            && needs_recovery(tx.operations(), &issue)? == Some(true)
                        {
                            requeue(tx, issue)?;
                        }
                    }
                }
                Ok(())
            })?;
        }
        let Some((key, revision)) = selection.candidate else {
            return Ok(None);
        };
        let actor = self.store.info().host_actor;
        run_write(&*self.store, write, move |tx| {
            if admission_gate(tx)? != Some(gate) {
                return Ok(None);
            }
            let scope = current_scope(tx, gate)?;
            let Some(issue) = current_issue(tx, &scope, &key, revision)? else {
                return Ok(None);
            };
            let Some(recover) = needs_recovery(tx.operations(), &issue)? else {
                return Ok(None);
            };
            if let Some(root) = &issue.work_id
                && !control.root_permits_dispatch(tx, root)?
            {
                return Ok(None);
            }
            if eligible_observation(tx.github(), &scope, &issue)?.is_none() {
                return Ok(None);
            }
            let issue = if recover { requeue(tx, issue)? } else { issue };
            admit(tx, &actor, gate, issue)
        })
    }
}

fn admission_gate(tx: &mut dyn WriteTransaction) -> Result<Option<AdmissionGate>, StorageError> {
    let Some(account) = tx.github().github_account()? else {
        return Ok(None);
    };
    if !credentials::account_is_current(tx.configuration(), &account)? {
        return Ok(None);
    }
    let mut clock = tx.github().github_intake_clock()?;
    let interval = interval_seconds(tx)?;
    if clock.interval_seconds != interval {
        clock = tx
            .github()
            .set_github_intake_interval(clock.revision, interval)?;
    }
    let now = tx.now_ms();
    Ok((now >= clock.next_admission_at_ms
        && clock.last_admitted_at_ms.is_none_or(|last| now >= last))
    .then_some(AdmissionGate {
        credential_revision: account.credential_revision,
        permission_revision: account.permission_revision,
        clock_revision: clock.revision,
    }))
}

fn admit(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    gate: AdmissionGate,
    issue: StoredGithubIssueIntake,
) -> Result<Option<GithubAdmission>, StorageError> {
    let now = tx.now_ms();
    let op = OperationId(tx.new_id(IdKind::Operation));
    let payload = json!({
        "repositoryId": issue.key.repository_id,
        "actorId": actor,
        "issueNumber": issue.key.number,
        "sourceRevision": issue.remote_revision,
        "projectId": issue.project_id,
        "workId": issue.work_id,
        "permissionRevision": gate.permission_revision,
    });
    tx.operations().record_intent(NewOperation {
        id: op.clone(),
        root_id: issue.work_id.clone(),
        assignment_id: None,
        capability: CAPABILITY.into(),
        schema_version: 1,
        args_digest: sha256_hex(payload.to_string().as_bytes()),
        payload: payload.clone(),
    })?;
    let admission = tx
        .github()
        .admit_github_issue(&issue.key, issue.revision, gate.clock_revision, &op)?
        .ok_or(StorageError::Busy)?;
    let event = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event.clone(),
        actor: actor.clone(),
        project_id: issue.project_id,
        root_id: issue.work_id.clone(),
        operation_id: Some(op.clone()),
        aggregate_kind: "github_issue_intake".into(),
        aggregate_id: format!("{}-{}", issue.key.repository_id.as_str(), issue.key.number),
        aggregate_revision: admission.issue.revision,
        kind: "GithubTriageAdmitted".into(),
        payload: payload.clone(),
    })?;
    let delivery_id = tx.new_id(IdKind::QueueEntry);
    tx.queue().enqueue(NewQueueEntry {
        id: delivery_id,
        consumer: CONSUMER.into(),
        event_id: event,
        root_id: issue.work_id,
        operation_id: Some(op),
        partition: None,
        priority: 0,
        ready_at_ms: now,
        payload,
    })?;
    Ok(Some(admission))
}

fn interval_seconds(tx: &mut dyn WriteTransaction) -> Result<i64, StorageError> {
    let layer = current_layer(tx.configuration(), &ConfigScope::Workspace)?;
    let descriptor = descriptor(INTERVAL).expect("catalog GitHub triage interval");
    let entries = chain(descriptor, &[layer])
        .map_err(|_| StorageError::InvalidRecord("GitHub triage interval configuration".into()))?;
    entries
        .first()
        .and_then(|entry| entry.value.value.0.as_i64())
        .filter(|seconds| *seconds > 0 && seconds.checked_mul(1000).is_some())
        .ok_or_else(|| StorageError::InvalidRecord("GitHub triage interval is out of range".into()))
}

fn active_repositories(projects: &dyn ProjectRead) -> Result<Vec<Id>, StorageError> {
    let mut repositories = Vec::new();
    let mut after = None;
    loop {
        let page = projects.repositories(&RepositoryFilter::default(), after.as_ref(), PAGE)?;
        repositories.extend(
            page.iter()
                .filter(|repository| repository.lifecycle == "Active")
                .map(|repository| repository.id.clone()),
        );
        if page.len() < usize::from(PAGE) {
            return Ok(repositories);
        }
        after = page.last().map(|repo| repo.id.clone());
    }
}

fn authorized_scope(
    github: &dyn GithubRead,
    repositories: Vec<Id>,
    gate: AdmissionGate,
) -> Result<GithubScope, StorageError> {
    let mut registrations = Vec::new();
    for repository in repositories {
        let Some(binding) = github
            .github_repository_binding(&repository)?
            .filter(|binding| binding.state == "Active")
        else {
            continue;
        };
        if github
            .github_discovered_repository(&binding.github_repository_id)?
            .is_some_and(|remote| remote.permission_revision == gate.permission_revision)
        {
            registrations.push(repository);
        }
    }
    Ok(GithubScope {
        project_id: None,
        repositories: registrations,
    })
}

fn current_scope(
    tx: &mut dyn WriteTransaction,
    gate: AdmissionGate,
) -> Result<GithubScope, StorageError> {
    let repositories = active_repositories(tx.projects())?;
    authorized_scope(tx.github(), repositories, gate)
}

fn current_issue(
    tx: &mut dyn WriteTransaction,
    scope: &GithubScope,
    key: &GithubIssueKey,
    revision: i64,
) -> Result<Option<StoredGithubIssueIntake>, StorageError> {
    Ok(tx
        .github()
        .github_issue(key, scope)?
        .filter(|issue| issue.revision == revision))
}

/// None means an ineligible intake state or an earlier operation still in flight.
fn needs_recovery(
    operations: &dyn OperationRead,
    issue: &StoredGithubIssueIntake,
) -> Result<Option<bool>, StorageError> {
    let mut superseded = false;
    if let Some(operation) = &issue.operation_id {
        let Some(operation) = operations
            .operation(operation)?
            .filter(|operation| is_terminal(operation.state))
        else {
            return Ok(None);
        };
        superseded = operation.payload["sourceRevision"]
            .as_str()
            .is_some_and(|source| source != issue.remote_revision);
    }
    Ok(match issue.state.as_str() {
        "Queued" => Some(false),
        "Triaging" if superseded => Some(true),
        _ => None,
    })
}

fn requeue(
    tx: &mut dyn WriteTransaction,
    mut issue: StoredGithubIssueIntake,
) -> Result<StoredGithubIssueIntake, StorageError> {
    // Recover a persisted superseded admission written before polling requeued it.
    let expected = issue.revision;
    issue.revision += 1;
    issue.state = "Queued".into();
    tx.github().put_github_issue(&issue, Some(expected))?;
    Ok(issue)
}

fn eligible_observation(
    github: &dyn GithubRead,
    scope: &GithubScope,
    issue: &StoredGithubIssueIntake,
) -> Result<Option<(i64, Id)>, StorageError> {
    Ok(github
        .github_observation(&issue.observation_id, scope)?
        .filter(|observation| issue.work_id.is_some() || observation.payload["state"] == "open")
        .map(|observation| (observation.observed_at_ms, observation.id)))
}

fn select(
    read: &dyn ReadSnapshot,
    gate: AdmissionGate,
    control: &ControlService,
    cancellation: &Cancellation,
) -> Result<Selection, StorageError> {
    let scope = authorized_scope(read.github(), active_repositories(read.projects())?, gate)?;
    if scope.repositories.is_empty() {
        return Ok(Selection::default());
    }
    let mut after = None;
    let mut earliest = None;
    let mut selection = Selection::default();
    loop {
        let page = read
            .github()
            .github_triage_issues(&scope, after.as_ref(), ISSUE_PAGE)?;
        let more = page.len() == usize::from(ISSUE_PAGE);
        after = page.last().map(|row| row.issue.key.clone());
        for row in page {
            let issue = row.issue;
            if cancellation.is_cancelled() {
                return Err(StorageError::Cancelled);
            }
            let Some(recover) = needs_recovery(read.operations(), &issue)? else {
                continue;
            };
            if recover {
                selection
                    .recoveries
                    .push((issue.key.clone(), issue.revision));
            }
            if let Some(root) = &issue.work_id
                && !control
                    .root_permits_dispatch_for(read.runs(), read.sessions().work_root(root)?)?
            {
                continue;
            }
            let Some(observed_at_ms) = row.eligible_observed_at_ms else {
                continue;
            };
            let sort = (observed_at_ms, issue.observation_id);
            if earliest
                .as_ref()
                .is_none_or(|at: &(i64, Id)| (sort.0, sort.1.as_str()) < (at.0, at.1.as_str()))
            {
                earliest = Some(sort);
                selection.candidate = Some((issue.key, issue.revision));
            }
        }
        if !more {
            selection
                .recoveries
                .retain(|issue| Some(issue) != selection.candidate.as_ref());
            return Ok(selection);
        }
    }
}
