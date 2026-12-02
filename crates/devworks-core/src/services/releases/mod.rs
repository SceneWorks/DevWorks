//! Revision-bound release preparation, publication and deployment through one native owner.
mod build;
mod effect;

pub use build::BuildArtifactRequest;

use super::approvals::{OwnerPreview, SavedOperationOwners, owner_preview};
use super::artifacts::ArtifactService;
use super::git::github::{GitHubClient, Repository, publication::Environment};
use super::kernel::{Failure, Refusal, decided, label, query_fault, rev};
use crate::admission::DecodedRequest;
use crate::context::{InvocationContext, PrincipalKind};
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::operations::{OperationInput, releases::Input};
use crate::ports::storage::*;
use crate::ports::{
    AuthorityFence, CommandHandler, Decided, HandlerFailure, IdKind, IdSource, Preparation,
    Prepared, QueryAnswer, QueryHandler,
};
use crate::protocol::data::{GitOid, ReleaseCommandRequest};
use crate::protocol::provider::ArtifactRef;
use crate::protocol::records::{ReleasePolicy, ReleaseRecord, SettingEntry};
use crate::protocol::results::{DomainDecision, OperationResult};
use crate::protocol::support::{BoundedList, Url};
use crate::protocol::{
    ActorId, CorrelationId, DomainErrorCode, DomainFault, EventId, Id, OperationId, OperationState,
    ProjectId, RootId, StoreId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::sync::Arc;

pub const EFFECT_CONSUMER: &str = "release_effects";
const AGGREGATE: &str = "release";

pub struct DeliveryService {
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    github: Arc<GitHubClient>,
    ids: Arc<dyn IdSource>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    repository: Repository,
    provider_id: u64,
    registration_revision: i64,
    binding_revision: i64,
    account: Id,
    remote_user: String,
    permissions: i64,
    credential_revision: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Destination {
    Release,
    Environment(Environment),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Action {
    Publish,
    Deploy,
}

impl Action {
    fn operation(self) -> &'static str {
        match self {
            Self::Publish => "releases.publish",
            Self::Deploy => "releases.deploy",
        }
    }

    fn result(self, value: ReleaseRecord) -> OperationResult {
        match self {
            Self::Publish => OperationResult::ReleasesPublish { value },
            Self::Deploy => OperationResult::ReleasesDeploy { value },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Target {
    id: Id,
    project: ProjectId,
    archive_epoch: i64,
    root: RootId,
    repository: Id,
    version: String,
    sha: GitOid,
    artifact: ArtifactRef,
    artifact_witness: String,
    asset_name: String,
    actions_archive: Option<u64>,
    destination_id: Id,
    destination: Destination,
    provider: Binding,
}

impl Target {
    fn action(&self) -> Action {
        match self.destination {
            Destination::Release => Action::Publish,
            Destination::Environment(_) => Action::Deploy,
        }
    }

    fn qualified(&self, pending: &Target) -> bool {
        self.id == pending.id
            && self.archive_epoch == pending.archive_epoch
            && self.destination == pending.destination
            && self.provider == pending.provider
            && self.artifact_witness == pending.artifact_witness
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Step {
    Tag,
    Draft,
    Asset,
    Publish,
    Deploy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Publication {
    target: Target,
    revision: i64,
    operation: Option<OperationId>,
    state: OperationState,
    started: Option<Step>,
    remote_release: Option<u64>,
    remote_asset: Option<u64>,
    remote_deployment: Option<u64>,
    release_url: Option<String>,
}

impl Publication {
    fn prepared(target: Target) -> Self {
        Self {
            target,
            revision: 0,
            operation: None,
            state: OperationState::IntentRecorded,
            started: None,
            remote_release: None,
            remote_asset: None,
            remote_deployment: None,
            release_url: None,
        }
    }

    fn record(&self) -> ReleaseRecord {
        let deploy = self.target.action() == Action::Deploy;
        ReleaseRecord {
            id: self.target.id.clone(),
            revision: rev(self.revision),
            root_id: self.target.root.clone(),
            state: if deploy {
                OperationState::IntentRecorded
            } else {
                self.state
            },
            version: label(&self.target.version, "Release"),
            artifact_ids: BoundedList(vec![self.target.artifact.artifact_id.clone()]),
            release_url: self.release_url.clone().map(Url),
            deployment_state: if deploy {
                self.state
            } else {
                OperationState::IntentRecorded
            },
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Job {
    queue: Id,
    id: Id,
    action: Action,
    actor: ActorId,
    actor_kind: String,
    store: StoreId,
    restore_epoch: i64,
    source_context: Value,
    controls: Vec<(RootId, i64)>,
    assignment_generation: Option<i64>,
    fences: Vec<AuthorityFence>,
    target: Target,
    policy: Value,
}

fn storage_fault(name: &str) -> StorageError {
    StorageError::InvalidRecord(format!("invalid release {name}"))
}

fn refuse(code: DomainErrorCode, kind: &'static str, id: &Id) -> Failure {
    Refusal::new(code, kind, Some(id.clone())).into()
}

fn provider_refusal(id: &Id) -> Failure {
    refuse(DomainErrorCode::ExternalFailure, "github_publication", id)
}

fn input(input: &OperationInput) -> Option<(&ReleaseCommandRequest, Option<Action>)> {
    match input {
        OperationInput::Releases(Input::Prepare(request)) => Some((request, None)),
        OperationInput::Releases(Input::Publish(request)) => Some((request, Some(Action::Publish))),
        OperationInput::Releases(Input::Deploy(request)) => Some((request, Some(Action::Deploy))),
        _ => None,
    }
}

fn observe_local_binding(
    github: &dyn GithubRead,
    settings: &dyn ConfigurationRead,
    registration: &StoredRepository,
) -> Result<Option<Binding>, StorageError> {
    let binding = github.github_repository_binding(&registration.id)?;
    let account = github.github_account()?;
    let (Some(binding), Some(account)) = (binding, account) else {
        return Ok(None);
    };
    let Some(repository) = github.github_discovered_repository(&binding.github_repository_id)?
    else {
        return Ok(None);
    };
    let remote = registration
        .remote_url
        .as_deref()
        .and_then(Repository::from_remote);
    let parsed = Repository {
        owner: repository.owner.clone(),
        name: repository.name.clone(),
    };
    if binding.state != "Active"
        || registration.lifecycle != "Active"
        || registration.revision != binding.repository_revision
        || registration.remote_url.as_deref() != Some(binding.registered_remote.as_str())
        || remote != Some(parsed.clone())
        || repository.account_id != account.id
        || repository.permission_revision != account.permission_revision
        || !super::github::credentials::account_is_current(settings, &account)?
    {
        return Ok(None);
    }
    let provider_id = repository
        .remote_repository_id
        .parse()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| storage_fault("repository identity"))?;
    Ok(Some(Binding {
        repository: parsed,
        provider_id,
        registration_revision: registration.revision,
        binding_revision: binding.revision,
        account: account.id,
        remote_user: account
            .remote_user_id
            .ok_or_else(|| storage_fault("account identity"))?,
        permissions: account.permission_revision,
        credential_revision: account.credential_revision,
    }))
}

fn load(history: &dyn HistoryRead, id: &Id) -> Result<Option<Publication>, StorageError> {
    let filter = EventFilter::Aggregate {
        kind: AGGREGATE.into(),
        id: id.as_str().to_owned(),
    };
    let mut after = 0;
    let mut latest = None;
    loop {
        let page = history.page(&filter, after, MAX_PAGE)?;
        if let Some(event) = page.events.into_iter().last() {
            latest = Some(event);
        }
        if !page.has_more {
            break;
        }
        after = page.next_after;
    }
    latest
        .map(|event| {
            let state: Publication =
                serde_json::from_value(event.payload).map_err(|_| storage_fault("record"))?;
            if state.target.id != *id || state.revision != event.aggregate_revision {
                return Err(storage_fault("record identity"));
            }
            Ok(state)
        })
        .transpose()
}

fn save(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    state: &mut Publication,
    kind: &str,
) -> Result<EventId, StorageError> {
    state.revision = state
        .revision
        .checked_add(1)
        .ok_or_else(|| storage_fault("revision"))?;
    let id = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: id.clone(),
        actor: actor.clone(),
        project_id: Some(state.target.project.clone()),
        root_id: Some(state.target.root.clone()),
        operation_id: state.operation.clone(),
        aggregate_kind: AGGREGATE.into(),
        aggregate_id: state.target.id.as_str().to_owned(),
        aggregate_revision: state.revision,
        kind: kind.into(),
        payload: serde_json::to_value(state).map_err(|_| storage_fault("event"))?,
    })?;
    Ok(id)
}

fn policy_value(entry: &SettingEntry) -> Result<ReleasePolicy, StorageError> {
    serde_json::from_value(entry.value.value.0.clone()).map_err(|_| storage_fault("policy"))
}

fn policy_entry(read: &dyn ConfigurationRead, target: &Target) -> Result<SettingEntry, Failure> {
    crate::services::settings::publication_setting(
        read,
        &target.project,
        &target.repository,
        target.action() == Action::Deploy,
    )
}

fn policy_witness(entry: &SettingEntry) -> Result<Value, StorageError> {
    serde_json::to_value(entry).map_err(|_| storage_fault("policy witness"))
}

fn asset_name(source: &Value, artifact: &ArtifactRef) -> String {
    let original = source["originalName"].as_str().unwrap_or_default();
    let safe = original.len() <= 180
        && original
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && !original.ends_with('.')
        && original
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    if safe {
        original.into()
    } else {
        format!("artifact-{}.bin", &artifact.sha256.as_str()[..16])
    }
}

fn artifact_witness_digest(witness: &Value) -> Result<String, StorageError> {
    crate::fingerprint::canonical_digest(witness).map_err(|_| storage_fault("artifact witness"))
}

fn artifact_witness(
    artifacts: &dyn ArtifactRead,
    request: &ReleaseCommandRequest,
    project: &ProjectId,
) -> Result<(String, RootId, String, Option<u64>), Failure> {
    let unavailable = || {
        refuse(
            DomainErrorCode::SourceChanged,
            "release_artifact",
            &request.artifact.version_id,
        )
    };
    let witness = owner_preview::artifact_binding(artifacts, &request.artifact)?;
    let artifact = artifacts
        .artifact(&request.artifact.artifact_id)?
        .ok_or_else(unavailable)?;
    let root = artifact.origin_work_id.ok_or_else(unavailable)?;
    let source = &witness["source"];
    if artifact.origin_project_id.as_ref() != Some(project)
        || artifact.scope.project() != Some(project)
        || source["repositoryId"] != request.repository_id.as_str()
        || source["repositoryRevision"] != request.expected_revision.hex
    {
        return Err(unavailable());
    }
    let name = asset_name(source, &request.artifact);
    let archive = &source["source"];
    let actions_archive = (source["principalKind"] == "Host"
        && archive["kind"] == "GitHubActionsBuild"
        && archive["digest"] == request.artifact.sha256.as_str())
    .then(|| archive["artifactId"].as_u64())
    .flatten();
    Ok((
        artifact_witness_digest(&witness)?,
        root,
        name,
        actions_archive,
    ))
}

impl DeliveryService {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        github: Arc<GitHubClient>,
        ids: Arc<dyn IdSource>,
    ) -> Self {
        Self {
            store,
            artifacts,
            github,
            ids,
        }
    }

    fn capture(
        &self,
        ctx: &InvocationContext,
        request: &ReleaseCommandRequest,
        action: Option<Action>,
        env: &Preparation<'_>,
    ) -> Result<Target, Failure> {
        let invalid = || {
            refuse(
                DomainErrorCode::PermissionDenied,
                "release_repository",
                &request.repository_id,
            )
        };
        let (project, archive_epoch, provider, witness, root, name, actions_archive) =
            env.read(|snapshot| {
                Ok((|| -> Result<_, Failure> {
                    let project = snapshot
                        .artifacts()
                        .artifact(&request.artifact.artifact_id)?
                        .and_then(|artifact| artifact.origin_project_id)
                        .filter(|project| super::kernel::project_visible(ctx, Some(project)))
                        .ok_or_else(invalid)?;
                    let archive_epoch = snapshot
                        .projects()
                        .project(&project)?
                        .filter(|record| record.lifecycle == "Active")
                        .ok_or_else(invalid)?
                        .archive_epoch;
                    if !snapshot
                        .projects()
                        .members(&project)?
                        .contains(&request.repository_id)
                    {
                        return Err(invalid());
                    }
                    let repo = snapshot
                        .projects()
                        .repository(&request.repository_id)?
                        .ok_or_else(invalid)?;
                    let provider =
                        observe_local_binding(snapshot.github(), snapshot.configuration(), &repo)?
                            .ok_or_else(invalid)?;
                    let (witness, origin, name, actions_archive) =
                        artifact_witness(snapshot.artifacts(), request, &project)?;
                    let work = snapshot.work().work(&origin.0)?.ok_or_else(invalid)?;
                    if work.project_id != project {
                        return Err(invalid());
                    }
                    let root = RootId(work.parent_feature_id.unwrap_or(work.id));
                    if !super::git::verified_release_revision(
                        snapshot,
                        &root,
                        &request.repository_id,
                        &request.expected_revision,
                    )? {
                        return Err(refuse(
                            DomainErrorCode::SourceChanged,
                            "verified_delivery_revision",
                            &root.0,
                        ));
                    }
                    Ok((
                        project,
                        archive_epoch,
                        provider,
                        witness,
                        root,
                        name,
                        actions_archive,
                    ))
                })())
            })??;
        // Opening the exact immutable version checks the ordinary artifact visibility and its
        // current physical identity without buffering the bytes at admission.
        self.artifacts
            .open_exact_version(self.store.as_ref(), ctx, &request.artifact)?;
        let destination = if request.destination_id == request.repository_id {
            Destination::Release
        } else {
            if actions_archive.is_none() {
                return Err(provider_refusal(&request.destination_id));
            }
            Destination::Environment(
                self.github
                    .publication_environment(
                        self.store.as_ref(),
                        &provider.repository,
                        request.destination_id.as_str(),
                    )
                    .map_err(|_| provider_refusal(&request.destination_id))?,
            )
        };
        let identity = crate::fingerprint::canonical_digest(&json!({
            "project":project,"root":root,"repo":provider.provider_id,"target":destination,
            "version":request.version,"sha":request.expected_revision,"artifact":request.artifact
        }))
        .map_err(|_| storage_fault("identity"))?;
        let target = Target {
            id: Id::new(format!("release-{identity}")).map_err(|_| storage_fault("identifier"))?,
            project: project.clone(),
            archive_epoch,
            root,
            repository: request.repository_id.clone(),
            version: request.version.clone(),
            sha: request.expected_revision.clone(),
            artifact: request.artifact.clone(),
            artifact_witness: witness,
            asset_name: name,
            actions_archive,
            destination_id: request.destination_id.clone(),
            destination,
            provider,
        };
        if action.is_some_and(|action| target.action() != action) {
            return Err(refuse(
                DomainErrorCode::InvalidArgument,
                "release_destination",
                &request.destination_id,
            ));
        }
        self.provider_current(&target)?;
        Ok(target)
    }

    fn provider_current(&self, target: &Target) -> Result<(), Failure> {
        let invalid = || provider_refusal(&target.repository);
        let repository = &target.provider.repository;
        if self.github.publication_repository(
            self.store.as_ref(),
            repository,
            target.provider.provider_id,
        ) != Ok(true)
        {
            return Err(invalid());
        }
        let main = self
            .github
            .branch_head(self.store.as_ref(), repository, "main")
            .map_err(|_| invalid())?;
        if self
            .github
            .commit_reaches_main(self.store.as_ref(), repository, &target.sha.hex, &main)
            != Ok(true)
        {
            return Err(refuse(
                DomainErrorCode::SourceChanged,
                "release_main_revision",
                &target.repository,
            ));
        }
        if let Destination::Environment(environment) = &target.destination
            && self
                .github
                .publication_environment(self.store.as_ref(), repository, &environment.name)
                .as_ref()
                != Ok(environment)
        {
            return Err(refuse(
                DomainErrorCode::SourceChanged,
                "deployment_environment",
                &target.destination_id,
            ));
        }
        Ok(())
    }
}

fn current_local(tx: &mut dyn WriteTransaction, target: &Target) -> Result<SettingEntry, Failure> {
    let invalid = || refuse(DomainErrorCode::SourceChanged, "release_target", &target.id);
    if !tx
        .projects()
        .project(&target.project)?
        .is_some_and(|record| {
            record.lifecycle == "Active" && record.archive_epoch == target.archive_epoch
        })
        || !tx
            .projects()
            .members(&target.project)?
            .contains(&target.repository)
    {
        return Err(invalid());
    }
    let repo = tx
        .projects()
        .repository(&target.repository)?
        .ok_or_else(invalid)?;
    let provider = {
        // Write transactions expose their stores separately and briefly. Read the configuration
        // once, then revalidate the same repository and account records before recording intent.
        let account = tx.github().github_account()?.ok_or_else(invalid)?;
        if !super::github::credentials::account_is_current(tx.configuration(), &account)? {
            return Err(invalid());
        }
        let binding = tx
            .github()
            .github_repository_binding(&target.repository)?
            .ok_or_else(invalid)?;
        let github = tx
            .github()
            .github_discovered_repository(&binding.github_repository_id)?
            .ok_or_else(invalid)?;
        let provider_id = github.remote_repository_id.parse::<u64>().ok();
        if repo.lifecycle != "Active"
            || repo.revision != target.provider.registration_revision
            || repo.remote_url.as_deref() != Some(binding.registered_remote.as_str())
            || binding.state != "Active"
            || binding.revision != target.provider.binding_revision
            || binding.repository_revision != repo.revision
            || provider_id != Some(target.provider.provider_id)
            || github.owner != target.provider.repository.owner
            || github.name != target.provider.repository.name
            || github.account_id != account.id
            || github.permission_revision != account.permission_revision
        {
            return Err(invalid());
        }
        (
            account.id,
            account.remote_user_id,
            account.permission_revision,
            account.credential_revision,
        )
    };
    if provider
        != (
            target.provider.account.clone(),
            Some(target.provider.remote_user.clone()),
            target.provider.permissions,
            target.provider.credential_revision,
        )
        || artifact_witness_digest(&owner_preview::artifact_binding(
            tx.artifacts(),
            &target.artifact,
        )?)? != target.artifact_witness
    {
        return Err(invalid());
    }
    let work = tx.work().work(&target.root.0)?.ok_or_else(invalid)?;
    if work.project_id != target.project || work.completion.as_deref() != Some("Verified") {
        return Err(invalid());
    }
    let journal = super::git::release_revision_recorded(
        tx.history(),
        &target.root,
        &target.repository,
        &target.sha,
    )?;
    if !journal {
        return Err(invalid());
    }
    policy_entry(tx.configuration(), target)
}

fn approval_value(state: &Publication, policy: &SettingEntry) -> Result<Value, StorageError> {
    Ok(json!({
        "release":state.target.id, "revision":state.revision,
        "target":&state.target, "policy":policy_witness(policy)?,
    }))
}

fn decision_target(
    state: &Publication,
    actor: &InvocationContext,
    action: Action,
) -> Result<(), Failure> {
    if state.target.action() != action
        || !super::kernel::project_visible(actor, Some(&state.target.project))
        || !matches!(
            actor.principal_kind(),
            PrincipalKind::Human | PrincipalKind::Agent
        )
    {
        return Err(refuse(
            DomainErrorCode::PermissionDenied,
            "release",
            &state.target.id,
        ));
    }
    Ok(())
}

fn observed_state(
    state: &mut Publication,
    operations: &dyn OperationRead,
) -> Result<(), StorageError> {
    if let Some(id) = &state.operation
        && let Some(op) = operations.operation(id)?
        && !matches!(
            state.state,
            OperationState::ObservedComplete | OperationState::Failed
        )
    {
        state.state = op.state;
    }
    Ok(())
}

impl DeliveryService {
    fn decide_inner(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, Failure> {
        let (request, action) = input(command.input()).ok_or_else(|| {
            refuse(
                DomainErrorCode::UnsupportedCapability,
                "release",
                &Id::new("releases").expect("constant"),
            )
        })?;
        let target = command
            .prepared::<Result<Target, Failure>>()
            .ok_or_else(|| provider_refusal(&request.repository_id))?
            .as_ref()
            .map_err(|failure| failure.clone())?;
        let policy = current_local(tx, target)?;
        if request.expected_policy_revision != policy.revision {
            return Err(refuse(
                DomainErrorCode::SourceChanged,
                "release_policy",
                &target.id,
            ));
        }
        let state = load(tx.history(), &target.id)?;
        let Some(action) = action else {
            let state = match state {
                Some(mut saved) => {
                    observed_state(&mut saved, tx.operations())?;
                    if !saved.target.qualified(target)
                        && !matches!(
                            saved.state,
                            OperationState::IntentRecorded
                                | OperationState::Failed
                                | OperationState::CancelledBeforeDispatch
                        )
                    {
                        return Err(refuse(
                            DomainErrorCode::Conflict,
                            "prepared_release",
                            &target.id,
                        ));
                    }
                    if !saved.target.qualified(target) {
                        if saved.started.is_some() {
                            return Err(refuse(
                                DomainErrorCode::Conflict,
                                "prepared_release",
                                &target.id,
                            ));
                        }
                        saved.target = target.clone();
                        save(
                            tx,
                            ctx.principal(),
                            &mut saved,
                            "ReleasePreparationRefreshed",
                        )?;
                    }
                    saved
                }
                None => {
                    let mut state = Publication::prepared(target.clone());
                    save(tx, ctx.principal(), &mut state, "ReleasePrepared")?;
                    state
                }
            };
            return Ok(Decided {
                decision: DomainDecision::Applied {
                    result: OperationResult::ReleasesPrepare {
                        value: state.record(),
                    },
                },
                operation_id: None,
            });
        };
        let mut state = state
            .filter(|state| state.target.qualified(target))
            .ok_or_else(|| refuse(DomainErrorCode::NotFound, "prepared_release", &target.id))?;
        decision_target(&state, ctx, action)?;
        match (policy_value(&policy)?, ctx.principal_kind()) {
            (ReleasePolicy::Disabled, _) => {
                return Err(refuse(
                    DomainErrorCode::PermissionDenied,
                    "release_policy",
                    &target.id,
                ));
            }
            (ReleasePolicy::AskMe, PrincipalKind::Agent) => {
                let expected = approval_value(&state, &policy)?;
                if owner_preview::approved_binding(tx, ctx, command)?.as_ref() != Some(&expected) {
                    return Err(refuse(
                        DomainErrorCode::ApprovalRequired,
                        "prepared_release",
                        &target.id,
                    ));
                }
            }
            (_, PrincipalKind::Human) if !ctx.human_release_matches(request) => {
                return Err(refuse(
                    DomainErrorCode::ApprovalRequired,
                    "prepared_release",
                    &target.id,
                ));
            }
            _ => {}
        }
        observed_state(&mut state, tx.operations())?;
        if let Some(id) = &state.operation
            && !(matches!(
                state.state,
                OperationState::Failed | OperationState::CancelledBeforeDispatch
            ) && state.started.is_none()
                && !action_has_terminal_effect(&state))
        {
            return Ok(Decided {
                decision: DomainDecision::Accepted {
                    operation_id: id.clone(),
                },
                operation_id: Some(id.clone()),
            });
        }
        let controls = super::conventions::control::capture(tx, ctx)?;
        let operation = OperationId(tx.new_id(IdKind::Operation));
        let queue = tx.new_id(IdKind::QueueEntry);
        let job = Job {
            queue: queue.clone(),
            id: target.id.clone(),
            action,
            actor: ctx.principal().clone(),
            actor_kind: ctx.principal_kind().as_str().into(),
            store: tx.store().store_id.clone(),
            restore_epoch: tx.store().restore_epoch,
            source_context: super::approvals::save_source_context(ctx),
            controls: controls.roots,
            assignment_generation: controls.assignment_generation,
            fences: command.authorization().fences().to_vec(),
            target: target.clone(),
            policy: policy_witness(&policy)?,
        };
        let body = serde_json::to_value(job).map_err(|_| storage_fault("job"))?;
        tx.operations().record_intent(NewOperation {
            id: operation.clone(),
            root_id: ctx.root_id().cloned(),
            assignment_id: ctx.assignment_id().cloned(),
            capability: action.operation().into(),
            schema_version: 1,
            args_digest: command.fingerprint().as_str().to_owned(),
            payload: body,
        })?;
        state.operation = Some(operation.clone());
        state.state = OperationState::IntentRecorded;
        let event = save(tx, ctx.principal(), &mut state, "ReleaseOperationReserved")?;
        let now = tx.now_ms();
        tx.queue().enqueue(NewQueueEntry {
            id: queue,
            consumer: EFFECT_CONSUMER.into(),
            event_id: event,
            root_id: ctx.root_id().cloned(),
            operation_id: Some(operation.clone()),
            partition: Some(match action {
                Action::Publish => {
                    format!("release/{}/{}", target.provider.provider_id, target.version)
                }
                Action::Deploy => target.id.as_str().to_owned(),
            }),
            priority: 0,
            ready_at_ms: now,
            payload: json!({}),
        })?;
        Ok(Decided {
            decision: DomainDecision::Accepted {
                operation_id: operation.clone(),
            },
            operation_id: Some(operation),
        })
    }
}

fn action_has_terminal_effect(state: &Publication) -> bool {
    state.remote_deployment.is_some() || state.release_url.is_some()
}

impl CommandHandler for DeliveryService {
    fn prepare(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        env: &Preparation<'_>,
    ) -> Result<Option<Prepared>, StorageError> {
        let Some((request, action)) = input(command.input()) else {
            return Ok(None);
        };
        Ok(Some(Prepared::new(self.capture(ctx, request, action, env))))
    }

    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        match self.decide_inner(ctx, command, tx) {
            Ok(value) => Ok(value),
            Err(error) => decided(tx, Err(error)),
        }
    }
}

impl QueryHandler for DeliveryService {
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        snapshot: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let result = (|| -> Result<_, Failure> {
            let OperationInput::Releases(Input::Inspect(request)) = query.input() else {
                return Err(StorageError::ScopeDenied.into());
            };
            let mut state = load(snapshot.history(), &request.release_id)?
                .filter(|state| super::kernel::project_visible(ctx, Some(&state.target.project)))
                .ok_or_else(|| refuse(DomainErrorCode::NotFound, "release", &request.release_id))?;
            observed_state(&mut state, snapshot.operations())?;
            Ok(QueryAnswer {
                stamp: snapshot
                    .stamp()
                    .read_stamp(ctx.policy_revision().clone(), rev(1)),
                result: OperationResult::ReleasesInspect {
                    value: state.record(),
                },
            })
        })();
        result.map_err(|error| {
            query_fault(
                error,
                "release",
                CorrelationId(self.ids.next_id(IdKind::Correlation)),
            )
        })
    }
}

impl SavedOperationOwners for DeliveryService {
    fn supports(&self, operation: &str) -> bool {
        matches!(operation, "releases.publish" | "releases.deploy")
    }

    fn prepare(
        &self,
        ctx: &InvocationContext,
        request: &DecodedRequest,
        env: &Preparation<'_>,
    ) -> Result<OwnerPreview, Failure> {
        let Some((input, Some(action))) = input(&request.input) else {
            return Err(StorageError::ScopeDenied.into());
        };
        let target = self.capture(ctx, input, Some(action), env)?;
        env.read(|snapshot| {
            Ok((|| -> Result<_,Failure> {
                let state = load(snapshot.history(),&target.id)?
                    .filter(|saved| saved.target.qualified(&target))
                    .ok_or_else(|| refuse(DomainErrorCode::NotFound,"prepared_release",&target.id))?;
                decision_target(&state,ctx,action)?;
                let policy = policy_entry(snapshot.configuration(),&target)?;
                if matches!(policy_value(&policy)?,ReleasePolicy::Disabled)
                    || input.expected_policy_revision != policy.revision
                    || ctx.principal_kind() != PrincipalKind::Agent
                {
                    return Err(refuse(DomainErrorCode::PermissionDenied,"release_policy",&target.id));
                }
                Ok(OwnerPreview {
                    scope:ConfigScope::Project(target.project.clone()),
                    target_id:target.id.clone(),target_revision:state.revision,
                    summary:match action {
                        Action::Publish => format!("Publish release {} to {}/{}",target.version,
                            target.provider.repository.owner,target.provider.repository.name),
                        Action::Deploy => format!("Deploy {} to {}",target.version,target.destination_id.as_str()),
                    },
                    reviewed:json!({"revision":target.sha,"version":target.version,"artifact":target.artifact,
                        "repositoryId":target.repository,"destinationId":target.destination_id}),
                    binding:approval_value(&state,&policy)?,
                })
            })())
        })?
    }

    fn validate(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        request: &DecodedRequest,
        preview: &OwnerPreview,
    ) -> Result<(), Failure> {
        let Some((request, Some(action))) = input(&request.input) else {
            return Err(StorageError::ScopeDenied.into());
        };
        let invalid = || {
            refuse(
                DomainErrorCode::SourceChanged,
                "prepared_release",
                &preview.target_id,
            )
        };
        let state = load(tx.history(), &preview.target_id)?.ok_or_else(invalid)?;
        decision_target(&state, ctx, action)?;
        let target = &state.target;
        let exact = target.repository == request.repository_id
            && target.version == request.version
            && target.destination_id == request.destination_id
            && target.sha == request.expected_revision
            && serde_json::to_value(&target.artifact).ok()
                == serde_json::to_value(&request.artifact).ok();
        let policy = current_local(tx, target)?;
        if !exact
            || matches!(policy_value(&policy)?, ReleasePolicy::Disabled)
            || request.expected_policy_revision != policy.revision
            || approval_value(&state, &policy)? != preview.binding
        {
            return Err(invalid());
        }
        Ok(())
    }
}
