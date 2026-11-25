use super::*;
use crate::ports::storage::QueueState;
use crate::services::effect::{EffectOutcome, JournaledEffect};
use crate::services::effect_job::{self, JobBinding};
use crate::services::git::github::{
    Fault,
    publication::{Candidate, DeploymentStatus},
};

impl Job {
    fn binding(&self) -> JobBinding<'_> {
        JobBinding {
            store_id: &self.store,
            restore_epoch: self.restore_epoch,
            fences: &self.fences,
            actor: &self.actor,
            actor_kind: &self.actor_kind,
            source_context: &self.source_context,
            control_roots: &self.controls,
            assignment_generation: self.assignment_generation,
        }
    }
    fn candidate(&self) -> Candidate<'_> {
        Candidate {
            tag: &self.target.version,
            sha: &self.target.sha.hex,
            marker: self.id.as_str(),
            artifact_digest: self.target.artifact.sha256.as_str(),
            archive_id: self.target.actions_archive,
        }
    }
}

enum Evidence {
    Tag,
    Draft(u64),
    Asset(u64),
    Published(u64, String),
    Deployment(u64),
    DeploymentFinished(DeploymentStatus),
}

fn conflict(label: &str) -> EffectOutcome {
    EffectOutcome::Failed(label.into())
}
fn uncertain() -> EffectOutcome {
    EffectOutcome::Unknown("GitHub publication outcome is still unverified".into())
}
fn invalid_state() -> StorageError {
    storage_fault("effect state")
}

impl DeliveryService {
    fn job(&self, operation: &OperationRecord) -> Result<Job, StorageError> {
        let job: Job =
            serde_json::from_value(operation.payload.clone()).map_err(|_| storage_fault("job"))?;
        let info = self.store.info();
        if job.store != info.store_id
            || job.restore_epoch != info.restore_epoch
            || operation.capability != job.action.operation()
            || job.action != job.target.action()
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(job)
    }

    fn with_effect(
        &self,
        job: &Job,
        operation: &OperationRecord,
        change: impl FnOnce(&mut dyn WriteTransaction, &mut Publication) -> Result<(), StorageError>
        + Send
        + 'static,
    ) -> Result<Publication, StorageError> {
        let (job, operation) = (job.clone(), operation.clone());
        run_write(self.store.as_ref(), WriteOptions::settlement(), move |tx| {
            effect_job::attempt_holds(tx, &operation, "release effect")?;
            let mut state = load(tx.history(), &job.id)?.ok_or_else(invalid_state)?;
            if state.operation.as_ref() != Some(&operation.id)
                || !state.target.qualified(&job.target)
            {
                return Err(StorageError::ScopeDenied);
            }
            change(tx, &mut state)?;
            save(tx, &job.actor, &mut state, "ReleaseEffectObserved")?;
            Ok(state)
        })
    }

    fn state(&self, job: &Job, operation: &OperationRecord) -> Result<Publication, StorageError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            let state = load(snapshot.history(), &job.id)?.ok_or_else(invalid_state)?;
            if state.operation.as_ref() != Some(&operation.id)
                || !state.target.qualified(&job.target)
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(state)
        })
    }

    fn authorize(
        tx: &mut dyn WriteTransaction,
        job: &Job,
        operation: &OperationRecord,
    ) -> Result<InvocationContext, StorageError> {
        effect_job::attempt_holds(tx, operation, "release effect")?;
        effect_job::delivery_holds(tx, &job.queue, EFFECT_CONSUMER, &operation.id)?;
        let (_, ctx) = effect_job::restore(tx, &job.binding(), &operation.id)?;
        let policy = current_local(tx, &job.target).map_err(Failure::into_storage)?;
        if policy_witness(&policy)? != job.policy
            || matches!(policy_value(&policy)?, ReleasePolicy::Disabled)
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(ctx)
    }

    fn authorize_read(
        &self,
        job: &Job,
        operation: &OperationRecord,
    ) -> Result<InvocationContext, StorageError> {
        let (job, operation) = (job.clone(), operation.clone());
        run_write(self.store.as_ref(), WriteOptions::settlement(), move |tx| {
            Self::authorize(tx, &job, &operation)
        })
    }

    fn write_lease(
        tx: &mut dyn WriteTransaction,
        job: &Job,
        held: &OperationRecord,
    ) -> Result<(), StorageError> {
        let lease_lost = || StorageError::LeaseLost {
            kind: "release delivery",
            id: job.queue.as_str().into(),
        };
        let actual = tx
            .operations()
            .operation(&held.id)?
            .ok_or_else(lease_lost)?;
        let attempt = actual.latest_attempt().ok_or_else(lease_lost)?;
        let entry = tx.queue().entry(&job.queue)?.ok_or_else(lease_lost)?;
        if actual.state != OperationState::Dispatching
            || entry.state != QueueState::Claimed
            || entry.owner.is_none()
            || entry.claim_boot_id.as_ref() != tx.store().boot_id.as_ref()
            || entry
                .lease_until_ms
                .is_none_or(|until| until <= tx.now_ms())
            || attempt.binding.owner_generation != Some(entry.generation)
        {
            return Err(lease_lost());
        }
        Ok(())
    }

    fn authorize_write(&self, job: &Job, operation: &OperationRecord) -> Result<(), StorageError> {
        let (job, operation) = (job.clone(), operation.clone());
        run_write(self.store.as_ref(), WriteOptions::settlement(), move |tx| {
            Self::authorize(tx, &job, &operation)?;
            Self::write_lease(tx, &job, &operation)
        })
    }

    fn observe_scope(&self, job: &Job) -> bool {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            let Some(repo) = snapshot.projects().repository(&job.target.repository)? else {
                return Ok(false);
            };
            if !snapshot
                .projects()
                .members(&job.target.project)?
                .contains(&repo.id)
            {
                return Ok(false);
            }
            let saved = &job.target.provider;
            Ok(
                observe_local_binding(snapshot.github(), snapshot.configuration(), &repo)?
                    .is_some_and(|current| {
                        current.account == saved.account
                            && current.remote_user == saved.remote_user
                            && current.provider_id == saved.provider_id
                            && current.repository == saved.repository
                    }),
            )
        })
        .unwrap_or(false)
    }

    fn settle(
        &self,
        job: &Job,
        operation: &OperationRecord,
        evidence: Evidence,
    ) -> Result<Publication, StorageError> {
        self.with_effect(job, operation, move |_, state| {
            match evidence {
                Evidence::Tag if state.started == Some(Step::Tag) => {}
                Evidence::Draft(id) if state.started == Some(Step::Draft) => {
                    state.remote_release = Some(id);
                }
                Evidence::Asset(id) if state.started == Some(Step::Asset) => {
                    state.remote_asset = Some(id);
                }
                Evidence::Published(id, url)
                    if state.remote_release == Some(id)
                        && state.remote_asset.is_some()
                        && matches!(state.started, Some(Step::Publish) | None) =>
                {
                    state.release_url = Some(url);
                    state.state = OperationState::ObservedComplete;
                }
                Evidence::Deployment(id) if state.started == Some(Step::Deploy) => {
                    state.remote_deployment = Some(id);
                }
                Evidence::DeploymentFinished(status) if state.remote_deployment.is_some() => {
                    state.state = match status {
                        DeploymentStatus::Pending => return Err(invalid_state()),
                        DeploymentStatus::Succeeded => OperationState::ObservedComplete,
                        DeploymentStatus::Failed => OperationState::Failed,
                    };
                }
                _ => return Err(invalid_state()),
            }
            state.started = None;
            Ok(())
        })
    }

    fn evidence(&self, job: &Job, state: &Publication) -> Result<Option<Evidence>, Fault> {
        let target = &job.target;
        let repo = &target.provider.repository;
        let store = self.store.as_ref();
        let candidate = job.candidate();
        let release = || {
            self.github
                .find_publication_release(store, repo, &candidate)
        };
        let tag = || self.github.publication_tag(store, repo, candidate.tag);
        let asset = |release| {
            self.github.publication_asset(
                store,
                repo,
                release,
                &target.asset_name,
                &target.artifact,
            )
        };
        Ok(match state.started {
            Some(Step::Tag) => match tag()? {
                Some(sha) if sha == candidate.sha => Some(Evidence::Tag),
                Some(_) => return Err(Fault::Ambiguous),
                None => None,
            },
            Some(Step::Draft) if tag()?.as_deref() == Some(candidate.sha) => release()?
                .filter(|release| release.draft)
                .map(|release| Evidence::Draft(release.id)),
            Some(Step::Asset) if tag()?.as_deref() == Some(candidate.sha) => {
                let saved = state.remote_release.ok_or(Fault::InvalidResponse)?;
                match release()? {
                    Some(row) if row.id == saved && row.draft => {
                        asset(row.id)?.map(Evidence::Asset)
                    }
                    _ => return Err(Fault::Ambiguous),
                }
            }
            Some(Step::Publish) if tag()?.as_deref() == Some(candidate.sha) => match release()? {
                Some(row)
                    if Some(row.id) == state.remote_release
                        && !row.draft
                        && asset(row.id)? == state.remote_asset =>
                {
                    Some(Evidence::Published(row.id, row.url))
                }
                _ => None,
            },
            Some(Step::Deploy) => {
                let Destination::Environment(env) = &target.destination else {
                    return Err(Fault::InvalidResponse);
                };
                if self
                    .github
                    .publication_environment(store, repo, &env.name)?
                    != *env
                {
                    return Err(Fault::Ambiguous);
                }
                self.github
                    .publication_deployment(store, repo, env, &candidate)?
                    .map(Evidence::Deployment)
            }
            None if state.remote_deployment.is_some() => {
                let Destination::Environment(env) = &target.destination else {
                    return Err(Fault::InvalidResponse);
                };
                if self
                    .github
                    .publication_environment(store, repo, &env.name)?
                    != *env
                {
                    return Err(Fault::Ambiguous);
                }
                let deployment = state.remote_deployment.ok_or(Fault::InvalidResponse)?;
                if self
                    .github
                    .publication_deployment(store, repo, env, &candidate)?
                    != Some(deployment)
                {
                    return Err(Fault::Ambiguous);
                }
                match self.github.publication_status(
                    store,
                    repo,
                    deployment,
                    env,
                    candidate.artifact_digest,
                )? {
                    DeploymentStatus::Pending => None,
                    status => Some(Evidence::DeploymentFinished(status)),
                }
            }
            _ => None,
        })
    }

    fn next_step(&self, job: &Job, state: &Publication) -> Result<Step, EffectOutcome> {
        let store = self.store.as_ref();
        let target = &job.target;
        let repo = &target.provider.repository;
        let candidate = job.candidate();
        if job.action == Action::Deploy {
            let Destination::Environment(env) = &target.destination else {
                return Err(conflict("deployment destination changed"));
            };
            return match self
                .github
                .publication_deployment(store, repo, env, &candidate)
            {
                Ok(None) => Ok(Step::Deploy),
                _ => Err(uncertain()),
            };
        }
        match self.github.publication_tag(store, repo, candidate.tag) {
            Ok(Some(sha)) if sha == candidate.sha => {}
            Ok(None) if state.remote_release.is_none() => return Ok(Step::Tag),
            _ => {
                return Err(conflict(
                    "the GitHub release tag does not name the prepared revision",
                ));
            }
        };
        let release = self
            .github
            .find_publication_release(store, repo, &candidate)
            .map_err(|_| {
                conflict("the published version already has a different release or is unavailable")
            })?;
        match (state.remote_release, release) {
            (None, None) => Ok(Step::Draft),
            (Some(expected), Some(row)) if row.id == expected && row.draft => {
                let actual = self
                    .github
                    .publication_asset(store, repo, row.id, &target.asset_name, &target.artifact)
                    .map_err(|_| conflict("the release asset name or digest cannot be verified"))?;
                match (state.remote_asset, actual) {
                    (None, None) => Ok(Step::Asset),
                    (Some(expected), Some(actual)) if expected == actual => Ok(Step::Publish),
                    _ => Err(conflict(
                        "the existing release asset differs from the prepared artifact",
                    )),
                }
            }
            _ => Err(conflict("GitHub returned a different release")),
        }
    }

    fn publication_credential(
        &self,
        target: &Target,
    ) -> Result<crate::ports::secrets::Secret, Fault> {
        let account = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
            Ok(snapshot.github().github_account()?.filter(|account| {
                account.id == target.provider.account
                    && account.remote_user_id.as_ref() == Some(&target.provider.remote_user)
                    && account.permission_revision == target.provider.permissions
                    && account.credential_revision == target.provider.credential_revision
            }))
        })
        .map_err(|_| Fault::Unavailable)?
        .ok_or(Fault::CredentialsRequired)?;
        self.github.token_for_account(self.store.as_ref(), &account)
    }

    fn provider_write(
        &self,
        token: crate::ports::secrets::Secret,
        job: &Job,
        step: Step,
        state: &Publication,
        bytes: Option<Vec<u8>>,
    ) -> Result<(), Fault> {
        let target = &job.target;
        let repo = &target.provider.repository;
        let candidate = job.candidate();
        match step {
            Step::Tag => self.github.create_publication_tag(token, repo, &candidate),
            Step::Draft => self
                .github
                .create_publication_draft(token, repo, &candidate)
                .map(drop),
            Step::Asset => {
                let release = state.remote_release.ok_or(Fault::InvalidResponse)?;
                let bytes = bytes.ok_or(Fault::InvalidResponse)?;
                self.github
                    .upload_publication_asset(
                        token,
                        repo,
                        release,
                        &target.asset_name,
                        &target.artifact,
                        bytes,
                    )
                    .map(drop)
            }
            Step::Publish => self
                .github
                .publish_release(
                    token,
                    repo,
                    state.remote_release.ok_or(Fault::InvalidResponse)?,
                    &candidate,
                )
                .map(drop),
            Step::Deploy => {
                let Destination::Environment(environment) = &target.destination else {
                    return Err(Fault::InvalidResponse);
                };
                self.github
                    .create_publication_deployment(token, repo, environment, &candidate)
                    .map(drop)
            }
        }
    }

    fn outcome(job: &Job, state: &Publication) -> Option<EffectOutcome> {
        match state.state {
            OperationState::ObservedComplete => Some(EffectOutcome::Completed(
                json!({"result":job.action.result(state.record())}),
            )),
            OperationState::Failed => Some(conflict("GitHub publication or deployment failed")),
            _ => None,
        }
    }

    fn reconcile(
        &self,
        job: &Job,
        operation: &OperationRecord,
        state: Publication,
    ) -> Result<Publication, EffectOutcome> {
        let mut state = state;
        // Once a native write may have happened, require the exact provider identity and only
        // observe. Cancellation and policy changes suppress later effects, not these reads.
        for _ in 0..2 {
            if Self::outcome(job, &state).is_some()
                || (state.started.is_none() && state.remote_deployment.is_none())
            {
                return Ok(state);
            }
            if !self.observe_scope(job) {
                return Err(uncertain());
            }
            let evidence = self
                .evidence(job, &state)
                .map_err(|_| uncertain())?
                .ok_or_else(uncertain)?;
            state = self
                .settle(job, operation, evidence)
                .map_err(|_| uncertain())?;
        }
        Ok(state)
    }
}

impl JournaledEffect for DeliveryService {
    fn resumes_after_observation(&self, _operation: &OperationRecord) -> bool {
        true
    }

    fn observe(&self, operation: &OperationRecord) -> EffectOutcome {
        let Ok(job) = self.job(operation) else {
            return uncertain();
        };
        let Ok(state) = self.state(&job, operation) else {
            return uncertain();
        };
        let state = match self.reconcile(&job, operation, state) {
            Ok(state) => state,
            Err(outcome) => return outcome,
        };
        Self::outcome(&job, &state).unwrap_or_else(|| {
            if self.authorize_read(&job, operation).is_err() {
                conflict("release cancelled or authority changed before its next provider action")
            } else {
                EffectOutcome::NotApplied("the remaining provider action was not submitted".into())
            }
        })
    }

    fn execute(&self, operation: &OperationRecord) -> EffectOutcome {
        let Ok(job) = self.job(operation) else {
            return uncertain();
        };
        let Ok(mut state) = self.state(&job, operation) else {
            return uncertain();
        };
        for _ in 0..5 {
            state = match self.reconcile(&job, operation, state) {
                Ok(state) => state,
                Err(outcome) => return outcome,
            };
            if let Some(outcome) = Self::outcome(&job, &state) {
                return outcome;
            }
            let Ok(ctx) = self.authorize_read(&job, operation) else {
                return conflict("release cancelled or authority changed before provider dispatch");
            };
            if self.provider_current(&job.target).is_err() {
                return conflict("the prepared repository, main revision or destination changed");
            }
            let step = match self.next_step(&job, &state) {
                Ok(step) => step,
                Err(outcome) => return outcome,
            };
            let bytes = if step == Step::Asset {
                let maximum =
                    read_snapshot(self.store.as_ref(), &ReadOptions::default(), |snapshot| {
                        super::super::artifacts::setting_i64(
                            snapshot.configuration(),
                            None,
                            crate::settings::catalog::ARTIFACT_MAX_FILE_KEY,
                        )
                        .map_err(Failure::into_storage)
                    })
                    .unwrap_or(0) as u64;
                match self.artifacts.read_exact(
                    self.store.as_ref(),
                    &ctx,
                    &job.target.artifact,
                    maximum,
                ) {
                    Ok((bytes, _)) => Some(bytes),
                    Err(_) => {
                        return conflict("the exact prepared release artifact became unavailable");
                    }
                }
            } else {
                None
            };
            let token = match self.publication_credential(&job.target) {
                Ok(token) => token,
                Err(Fault::CredentialsRequired) => {
                    return conflict("the selected GitHub credential changed before dispatch");
                }
                Err(_) => {
                    return EffectOutcome::NotApplied(
                        "GitHub credentials were unavailable before dispatch".into(),
                    );
                }
            };
            let (saved_job, saved_operation) = (job.clone(), operation.clone());
            state = match self.with_effect(&job, operation, move |tx, state| {
                Self::authorize(tx, &saved_job, &saved_operation)?;
                Self::write_lease(tx, &saved_job, &saved_operation)?;
                if state.started.is_some() {
                    return Err(invalid_state());
                }
                state.state = OperationState::Dispatching;
                state.started = Some(step);
                Ok(())
            }) {
                Ok(state) => state,
                Err(_) => return uncertain(),
            };
            if let Err(error) = self.authorize_write(&job, operation) {
                let expired = matches!(error, StorageError::LeaseLost { .. });
                let cleared = self.with_effect(&job, operation, move |_, state| {
                    state.started = None;
                    if !expired {
                        state.state = OperationState::Failed;
                    }
                    Ok(())
                });
                return if cleared.is_ok() && expired {
                    EffectOutcome::NotApplied("release dispatch lease ended before send".into())
                } else if cleared.is_ok() {
                    conflict("release stopped before submitting the provider action")
                } else {
                    uncertain()
                };
            }
            if let Err(Fault::CredentialsRequired | Fault::Rejected(400 | 401 | 403 | 405 | 422)) =
                self.provider_write(token, &job, step, &state, bytes)
            {
                let refused = self.with_effect(&job, operation, |_, state| {
                    state.started = None;
                    state.state = OperationState::Failed;
                    Ok(())
                });
                return if refused.is_ok() {
                    conflict("GitHub refused the prepared publication action")
                } else {
                    uncertain()
                };
            }
            // Read the exact provider facts even on a success response; the stage already
            // crossed the write boundary and cannot authorize another invocation of that write.
        }
        uncertain()
    }
}
