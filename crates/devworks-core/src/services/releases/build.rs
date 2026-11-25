//! Capture an immutable GitHub Actions archive for the exact feature delivery it was built from.
use super::*;
use crate::ports::files::SourceOrigin;
use crate::services::artifacts::host::HostArtifactPublication;
use crate::services::artifacts::{StagedFile, check_quota, version_ref};
use crate::settings::catalog::ARTIFACT_MAX_FILE_KEY;

const CAPTURE: &str = "release_build_archive";

pub struct BuildArtifactRequest {
    pub project: ProjectId,
    pub work: RootId,
    pub repository: Id,
    pub expected_revision: GitOid,
    pub artifact_id: u64,
}

pub struct PreparedBuildArchive {
    request: BuildArtifactRequest,
    actor: ActorId,
    epoch: i64,
    provider: Binding,
    identity: String,
    name: String,
    staged: StagedFile,
}

fn bounds(
    projects: &dyn ProjectRead,
    request: &BuildArtifactRequest,
) -> Result<(i64, StoredRepository), StorageError> {
    let project = projects
        .project(&request.project)?
        .filter(|project| project.lifecycle == "Active")
        .ok_or(StorageError::ScopeDenied)?;
    let repository = projects
        .repository(&request.repository)?
        .filter(|repository| repository.lifecycle == "Active")
        .ok_or(StorageError::ScopeDenied)?;
    if !projects.members(&request.project)?.contains(&repository.id) {
        return Err(StorageError::ScopeDenied);
    }
    Ok((project.archive_epoch, repository))
}

impl DeliveryService {
    pub fn prepare_build_archive(
        &self,
        ctx: &InvocationContext,
        request: BuildArtifactRequest,
    ) -> Result<PreparedBuildArchive, StorageError> {
        let info = self.store.info();
        if ctx.principal_kind() != PrincipalKind::Human
            || ctx.store_id() != &info.store_id
            || ctx.restore_epoch().get() != info.restore_epoch
            || request.artifact_id == 0
            || crate::protocol::Check::check(&request.expected_revision).is_err()
            || !super::super::kernel::project_visible(ctx, Some(&request.project))
        {
            return Err(StorageError::ScopeDenied);
        }
        let (epoch, provider, account, maximum) =
            read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                let (epoch, repo) = bounds(s.projects(), &request)?;
                let root = s
                    .work()
                    .work(&request.work.0)?
                    .ok_or(StorageError::ScopeDenied)?;
                if root.project_id != request.project
                    || s.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                    || !super::super::git::verified_release_revision(
                        s,
                        &request.work,
                        &request.repository,
                        &request.expected_revision,
                    )?
                {
                    return Err(StorageError::ScopeDenied);
                }
                let provider = observe_local_binding(s.github(), s.configuration(), &repo)?
                    .ok_or(StorageError::ScopeDenied)?;
                let account = s
                    .github()
                    .github_account()?
                    .ok_or(StorageError::ScopeDenied)?;
                let limit = super::super::artifacts::setting_i64(
                    s.configuration(),
                    None,
                    ARTIFACT_MAX_FILE_KEY,
                )
                .map_err(Failure::into_storage)?;
                let maximum =
                    usize::try_from(limit).map_err(|_| storage_fault("build size limit"))?;
                Ok((epoch, provider, account, maximum))
            })?;
        let token = self
            .github
            .token_for_account(self.store.as_ref(), &account)
            .map_err(|_| StorageError::ScopeDenied)?;
        let (name, bytes) = self
            .github
            .actions_build_archive(
                token,
                &provider.repository,
                provider.provider_id,
                &request.expected_revision.hex,
                request.artifact_id,
                maximum,
            )
            .map_err(|_| storage_fault("could not verify the GitHub Actions archive"))?;
        let name = if name.len() <= 120
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            format!("{name}.zip")
        } else {
            format!("actions-artifact-{}.zip", request.artifact_id)
        };
        let source = json!({"kind":"GitHubActionsBuild", "work":request.work,
            "repository":provider.provider_id,"revision":request.expected_revision,
            "artifactId":request.artifact_id, "digest":crate::fingerprint::sha256_hex(&bytes)});
        let identity = crate::fingerprint::canonical_digest(
            &json!({"project":request.project,"source":source}),
        )
        .map_err(|_| storage_fault("build identity"))?;
        let mut staged = self
            .artifacts
            .stage_host_bytes(self.store.as_ref(), &bytes, source)?
            .map_err(|_| storage_fault("could not stage the GitHub Actions archive"))?;
        staged.origin = SourceOrigin {
            repository_id: Some(request.repository.clone()),
            repository_revision: Some(request.expected_revision.hex.clone()),
            original_name: Some(name.clone()),
        };
        Ok(PreparedBuildArchive {
            request,
            actor: ctx.principal().clone(),
            epoch,
            provider,
            identity,
            name,
            staged,
        })
    }

    pub fn finish_build_archive(
        &self,
        prepared: PreparedBuildArchive,
        allowed: bool,
    ) -> Result<ArtifactRef, StorageError> {
        let cleanup = prepared.staged.clone();
        let artifacts = self.artifacts.clone();
        let result = if allowed {
            run_write(self.store.as_ref(), WriteOptions::command(), move |tx| {
                let PreparedBuildArchive {
                    request,
                    actor,
                    epoch,
                    provider,
                    identity,
                    name,
                    staged,
                } = prepared;
                let (current_epoch, repo) = bounds(tx.projects(), &request)?;
                let account = tx
                    .github()
                    .github_account()?
                    .ok_or(StorageError::ScopeDenied)?;
                let binding = tx
                    .github()
                    .github_repository_binding(&request.repository)?
                    .ok_or(StorageError::ScopeDenied)?;
                let work = tx
                    .work()
                    .work(&request.work.0)?
                    .ok_or(StorageError::ScopeDenied)?;
                let limit = super::super::artifacts::setting_i64(
                    tx.configuration(),
                    None,
                    ARTIFACT_MAX_FILE_KEY,
                )
                .map_err(Failure::into_storage)?;
                if current_epoch != epoch
                    || repo.revision != provider.registration_revision
                    || binding.revision != provider.binding_revision
                    || account.id != provider.account
                    || account.permission_revision != provider.permissions
                    || account.credential_revision != provider.credential_revision
                    || !super::super::github::credentials::account_is_current(
                        tx.configuration(),
                        &account,
                    )?
                    || work.project_id != request.project
                    || work.completion.as_deref() != Some("Verified")
                    || !super::super::git::release_revision_recorded(
                        tx.history(),
                        &request.work,
                        &request.repository,
                        &request.expected_revision,
                    )?
                    || tx.actors().actor_kind(&actor)? != Some(PrincipalKind::Human)
                    || staged.byte_count > limit
                {
                    return Err(StorageError::ScopeDenied);
                }
                let filter = EventFilter::Aggregate {
                    kind: CAPTURE.into(),
                    id: identity.clone(),
                };
                let previous = tx.history().page(&filter, 0, 1)?.events.into_iter().next();
                if let Some(previous) = previous {
                    let existing = serde_json::from_value(previous.payload)
                        .map_err(|_| storage_fault("captured build"))?;
                    owner_preview::artifact_binding(tx.artifacts(), &existing)
                        .map_err(Failure::into_storage)?;
                    return Ok((existing, false));
                }
                let scope = ArtifactScope::Project(request.project.clone());
                let version = artifacts.commit_host_bytes_at_work(
                    tx,
                    &staged,
                    HostArtifactPublication {
                        title: &name,
                        media_type: "application/zip",
                        provenance: staged.source.clone(),
                        scope: scope.clone(),
                        owner: actor.clone(),
                    },
                    Some(&request.work),
                )?;
                check_quota(tx, &scope).map_err(Failure::into_storage)?;
                let reference = version_ref(&version);
                let event = EventId(tx.new_id(IdKind::Event));
                tx.history().append(NewEvent {
                    id: event,
                    actor,
                    project_id: Some(request.project),
                    root_id: Some(request.work),
                    operation_id: Some(staged.operation_id),
                    aggregate_kind: CAPTURE.into(),
                    aggregate_id: identity,
                    aggregate_revision: 1,
                    kind: "ReleaseBuildCaptured".into(),
                    payload: serde_json::to_value(&reference)
                        .map_err(|_| storage_fault("captured reference"))?,
                })?;
                Ok((reference, true))
            })
        } else {
            Err(StorageError::Cancelled)
        };
        self.artifacts.settle_host_bytes(
            self.store.as_ref(),
            &cleanup,
            matches!(&result, Ok((_, true))),
        );
        result.map(|(reference, _)| reference)
    }
}
