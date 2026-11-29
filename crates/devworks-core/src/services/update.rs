//! Signed app update discovery, exact human approval, and durable outcome reporting.
use crate::context::InvocationContext;
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::locks::LockExt;
use crate::operations::{OperationInput, workspace::Input};
use crate::ports::storage::{
    ApplicationStore, AttemptBinding, Cancellation, NewOperation, ReadOptions, ReadSnapshot,
    StorageError, WriteOptions, WriteTransaction, read_snapshot, run_write,
};
use crate::ports::update::{
    DownloadedUpdate, InstallApproval, Release, ReleaseError, ReleaseSource, RunningApplication,
    StagedRelease, UpdateState, asset_name,
};
use crate::ports::{
    Clock, CommandHandler, Decided, HandlerFailure, IdKind, QueryAnswer, QueryHandler,
};
use crate::protocol::provider::Digest;
use crate::protocol::records::{UpdateChannel, UpdateRecord};
use crate::protocol::results::{DomainDecision, OperationResult};
use crate::protocol::support::{BoundedList, Page};
use crate::protocol::{
    CorrelationId, DomainErrorCode, DomainFault, Id, OperationState, RetryAdvice,
};
use crate::services::evals::adoption::{self, Reader};
use crate::services::kernel::{Failure, Refusal, decided, label, rev};
use semver::Version;
use serde_json::json;
use std::sync::{Arc, Mutex};

pub const STATUS: &str = "workspace.update_status";
pub const APPROVE: &str = "workspace.approve_install";
const HOUR: i64 = 3_600_000;
const APPROVAL_WINDOW: i64 = 10 * 60_000;

#[derive(Clone, Debug, Default)]
pub enum Progress {
    #[default]
    Idle,
    Checking,
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
}

#[derive(Clone, Debug)]
pub struct UpdateStatus {
    pub channel: UpdateChannel,
    pub checked_at_ms: Option<i64>,
    pub issue: Option<String>,
    pub current: Option<DownloadedUpdate>,
    pub evaluation: Option<serde_json::Value>,
    pub last: Option<UpdateRecord>,
    pub last_detail: Option<String>,
    pub progress: Progress,
    pub can_install: bool,
    pub build: String,
}

/// Scoped native input for a trial of an already verified release.
#[non_exhaustive]
pub struct BuildEvaluationCandidate {
    pub(crate) change: adoption::Change,
    pub(crate) preparation: String,
    pub(crate) baseline_build: String,
    pub(crate) stage: StagedRelease,
}
impl BuildEvaluationCandidate {
    pub fn change(&self) -> &adoption::Change {
        &self.change
    }
    pub fn preparation(&self) -> &str {
        &self.preparation
    }
    pub fn stage(&self) -> &StagedRelease {
        &self.stage
    }
}

#[derive(Default)]
struct ActivePoll {
    cancellation: Option<Cancellation>,
    progress: Progress,
    stopped: bool,
}

pub struct UpdateService {
    store: Arc<dyn ApplicationStore>,
    source: Arc<dyn ReleaseSource>,
    running: RunningApplication,
    clock: Arc<dyn Clock>,
    poll: Mutex<ActivePoll>,
}

impl UpdateService {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        source: Arc<dyn ReleaseSource>,
        running: RunningApplication,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            source,
            running,
            clock,
            poll: Mutex::default(),
        }
    }

    fn state(&self) -> Result<UpdateState, StorageError> {
        read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            read.updates()?.update_state()
        })
    }

    /// A workspace restore advances the profile epoch. A restored historical update
    /// approval cannot authorize activation, and its stage files do not come from the backup.
    pub fn bind_profile(&self) -> Result<(), StorageError> {
        let info = self.store.info();
        let profile = (info.store_id, info.restore_epoch);
        if self.state()?.profile.as_ref() == Some(&profile) {
            return Ok(());
        }
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            let repo = tx.updates()?;
            let previous = repo.update_state()?;
            if previous.profile.as_ref() != Some(&profile) {
                repo.save_update_state(&UpdateState {
                    generation: previous.generation.saturating_add(1),
                    profile: Some(profile),
                    channel: previous.channel,
                    ..UpdateState::default()
                })?;
            }
            Ok(())
        })
    }

    pub fn status(&self, ctx: &InvocationContext) -> Result<UpdateStatus, StorageError> {
        self.read_status(ctx, None)
    }

    /// Resolve the selected offer and its comparison together when a human opens the review.
    pub fn review(
        &self,
        ctx: &InvocationContext,
        proposal: &Id,
    ) -> Result<UpdateStatus, StorageError> {
        self.read_status(ctx, Some(proposal))
    }

    fn read_status(
        &self,
        ctx: &InvocationContext,
        proposal: Option<&Id>,
    ) -> Result<UpdateStatus, StorageError> {
        let (state, evaluation) = read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            update_reader(read, ctx)?;
            let state = read.updates()?.update_state()?;
            let evaluation = if let Some(proposal) = proposal {
                let current = state
                    .update
                    .as_ref()
                    .filter(|update| &update.proposal_id == proposal)
                    .ok_or(StorageError::ViewUnavailable)?;
                let old = self
                    .running
                    .installed_binary_digest
                    .as_ref()
                    .ok_or(StorageError::ViewUnavailable)?;
                if !self.qualifies(&state, read.stamp().now_ms) {
                    return Err(StorageError::ViewUnavailable);
                }
                Some(build_review(
                    &mut Reader::Snapshot(read),
                    &read.stamp().store_id,
                    ctx.principal(),
                    old,
                    &current.stage,
                )?)
            } else {
                None
            };
            Ok((state, evaluation))
        })?;
        let can_install = self.qualifies(&state, self.clock.now_ms().get());
        Ok(UpdateStatus {
            channel: state.channel,
            checked_at_ms: state.checked_at_ms,
            issue: state.issue,
            current: state.update,
            evaluation,
            last: state.last,
            last_detail: state.last_detail,
            progress: self.poll.locked().progress.clone(),
            can_install,
            build: self.running.build.clone(),
        })
    }

    pub fn evaluation_candidate(
        &self,
        ctx: &InvocationContext,
        proposal: &Id,
    ) -> Result<BuildEvaluationCandidate, StorageError> {
        let selected = |read: &dyn ReadSnapshot| {
            update_reader(read, ctx)?;
            let state = read.updates()?.update_state()?;
            if !self.qualifies(&state, read.stamp().now_ms) {
                return Err(StorageError::ViewUnavailable);
            }
            state
                .update
                .filter(|u| &u.proposal_id == proposal)
                .map(|u| u.stage)
                .ok_or(StorageError::ScopeDenied)
        };
        let stage = read_snapshot(&*self.store, &ReadOptions::default(), selected)?;
        self.source
            .verify(&stage, &Cancellation::default())
            .map_err(|_| StorageError::ViewUnavailable)?;
        read_snapshot(&*self.store, &ReadOptions::default(), |read| {
            if selected(read)? != stage {
                return Err(StorageError::ViewUnavailable);
            }
            let old = self
                .running
                .installed_binary_digest
                .as_ref()
                .ok_or(StorageError::ViewUnavailable)?;
            let change = build_change(old, &stage)?;
            let preparation = adoption::preparation(
                read,
                &crate::ports::storage::ConfigScope::Workspace,
                &change,
            )?;
            Ok(BuildEvaluationCandidate {
                change,
                preparation,
                baseline_build: self.running.build.clone(),
                stage: stage.clone(),
            })
        })
    }

    /// Reopen only the entrypoint of the exact signed stage selected by the update owner.
    pub fn trial_entrypoint(
        &self,
        selected: &BuildEvaluationCandidate,
    ) -> Result<Box<dyn std::io::Read + Send>, StorageError> {
        self.source
            .trial_entrypoint(&selected.stage)
            .map_err(|_| StorageError::ViewUnavailable)
    }

    fn qualifies(&self, state: &UpdateState, now: i64) -> bool {
        self.running.installed_binary_digest.is_some()
            && self.poll.locked().cancellation.is_none()
            && state.approval.is_none()
            && state.issue.is_none()
            && state
                .checked_at_ms
                .is_some_and(|last| last <= now && now < last.saturating_add(HOUR))
            && state.update.as_ref().is_some_and(|current| {
                self.eligible_stage(&current.stage) || self.eligible_rollback(state, &current.stage)
            })
    }

    fn eligible_stage(&self, stage: &StagedRelease) -> bool {
        let plan = &stage.manifest.migrations;
        stage.manifest.target == self.running.target
            && self
                .running
                .installed_binary_digest
                .as_ref()
                .is_none_or(|old| old != &stage.manifest.entrypoint().content.sha256)
            && !stage.manifest.destructive_migration
            && plan.starts_with(&self.running.migrations)
            && Version::parse(stage.manifest.tag.trim_start_matches('v'))
                .is_ok_and(|version| version.cmp_precedence(&self.running.version).is_gt())
    }

    fn eligible_rollback(&self, state: &UpdateState, stage: &StagedRelease) -> bool {
        let Some(installed) = &state.installed_stage else {
            return false;
        };
        state.previous_stage.as_ref() == Some(stage)
            && installed.manifest.build == self.running.build
            && installed.manifest.target == self.running.target
            && self.running.installed_binary_digest.as_deref()
                == Some(&installed.manifest.entrypoint().content.sha256)
            && installed.manifest.tag.trim_start_matches('v') == self.running.version.to_string()
            && stage.manifest.target == self.running.target
            && !stage.manifest.destructive_migration
            && stage.manifest.entrypoint().content.sha256
                != installed.manifest.entrypoint().content.sha256
    }

    pub fn set_channel(
        &self,
        ctx: &InvocationContext,
        channel: UpdateChannel,
    ) -> Result<(), StorageError> {
        let ctx = ctx.clone();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            super::workspace_archive::authority_in(tx, &ctx)?;
            let repo = tx.updates()?;
            let mut state = repo.update_state()?;
            if state.approval.is_some() {
                return Err(StorageError::ScopeDenied);
            }
            if std::mem::discriminant(&state.channel) != std::mem::discriminant(&channel) {
                state.channel = channel;
                state.generation += 1;
                state.checked_at_ms = None;
                state.retry_at_ms = 0;
                state.failures = 0;
                state.issue = None;
                state.update = None;
                repo.save_update_state(&state)?;
            }
            Ok(())
        })?;
        self.cancel_poll();
        Ok(())
    }

    pub fn cancel_poll(&self) {
        if let Some(cancellation) = &self.poll.locked().cancellation {
            cancellation.cancel();
        }
    }

    pub fn stop_polls(&self) {
        let mut poll = self.poll.locked();
        poll.stopped = true;
        if let Some(cancellation) = &poll.cancellation {
            cancellation.cancel();
        }
    }

    /// Called by one native worker after the first frame, then while the desktop is open.
    /// A manual request bypasses freshness, but still honors backoff and single flight.
    pub fn poll(&self, manual: bool) -> Result<(), StorageError> {
        let state = self.state()?;
        let now = self.clock.now_ms().get();
        if !poll_due(&state, now, manual) {
            return Ok(());
        }
        let cancel = {
            let mut poll = self.poll.locked();
            if poll.stopped || poll.cancellation.is_some() {
                return Ok(());
            }
            let cancellation = Cancellation::default();
            poll.cancellation = Some(cancellation.clone());
            poll.progress = Progress::Checking;
            cancellation
        };
        let result = self.refresh(&state, &cancel);
        let committed = self.commit_poll(state.generation, result, &cancel);
        if committed.is_ok()
            && let Ok(state) = self.state()
        {
            let keep = state
                .update
                .as_ref()
                .map(|update| update.stage.manifest_digest.as_str());
            let approval = state
                .approval
                .as_ref()
                .map(|approval| approval.stage.manifest_digest.as_str());
            let retained: Vec<_> = keep
                .into_iter()
                .chain(approval)
                .chain(
                    state
                        .installed_stage
                        .as_ref()
                        .map(|s| s.manifest_digest.as_str()),
                )
                .chain(
                    state
                        .previous_stage
                        .as_ref()
                        .map(|s| s.manifest_digest.as_str()),
                )
                .collect();
            self.source.retain(&retained);
        }
        let mut poll = self.poll.locked();
        poll.progress = Progress::Idle;
        poll.cancellation = None;
        committed
    }

    fn refresh(
        &self,
        state: &UpdateState,
        cancel: &Cancellation,
    ) -> Result<PollResult, ReleaseError> {
        let pages = self.source.discover(&state.pages, cancel)?;
        let selected = select(&pages, &self.running, &state.channel);
        let mut issue = None;
        let stage = match selected {
            Selection::None => None,
            Selection::Rejected(reason) => {
                issue = Some(ReleaseError::rejected(reason));
                None
            }
            Selection::Target(release, version) => {
                self.poll.locked().progress = Progress::Downloading {
                    version: version.to_string(),
                    received: 0,
                    total: 0,
                };
                let progress = |received, total| {
                    self.poll.locked().progress = Progress::Downloading {
                        version: version.to_string(),
                        received,
                        total,
                    };
                };
                let stage = self
                    .source
                    .stage(release, &self.running.target, cancel, &progress)?;
                if !self.eligible_stage(&stage) || self.running.installed_binary_digest.is_none() {
                    issue = Some(ReleaseError::rejected(
                        "This release is staged. The installed owner or its storage migration is unqualified.",
                    ));
                }
                Some(stage)
            }
        };
        Ok(PollResult {
            pages,
            stage,
            issue,
        })
    }

    fn commit_poll(
        &self,
        generation: i64,
        result: Result<PollResult, ReleaseError>,
        cancel: &Cancellation,
    ) -> Result<(), StorageError> {
        let cancelled = cancel.is_cancelled();
        let version = self.running.version.clone();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            let now = tx.now_ms();
            let mut state = tx.updates()?.update_state()?;
            if state.generation != generation || state.approval.is_some() {
                return Ok(());
            }
            match result {
                _ if cancelled => {
                    update_failure(&mut state, ReleaseError::cancelled(), now);
                }
                Ok(PollResult {
                    pages,
                    stage,
                    mut issue,
                }) => {
                    let profile = tx.updates()?.update_profile()?;
                    if let Some(selected) = &stage
                        && profile
                            .reviewed_prefix(&selected.manifest.migrations)
                            .is_none()
                    {
                        issue = Some(ReleaseError::rejected(
                            "The signed migration plan is incompatible with the current workspace.",
                        ));
                    }
                    let had_stage = state.update.is_some();
                    state.checked_at_ms = Some(now);
                    state.pages = pages;
                    state.retry_at_ms = 0;
                    let unchanged = state
                        .update
                        .as_ref()
                        .zip(stage.as_ref())
                        .is_some_and(|(old, new)| &old.stage == new);
                    if !unchanged {
                        state.update = stage.map(|stage| {
                            let id = tx.new_id(IdKind::Operation);
                            let proposal_id = tx.new_id(IdKind::Operation);
                            let tag = stage.manifest.tag.trim_start_matches('v');
                            let migration_required =
                                stage.manifest.migrations.len() as i64 > profile.schema;
                            let record = UpdateRecord {
                                id,
                                revision: rev(1),
                                version: label(tag, "DevWorks"),
                                channel: if Version::parse(tag)
                                    .is_ok_and(|version| !version.pre.is_empty())
                                {
                                    UpdateChannel::Prerelease
                                } else {
                                    UpdateChannel::Stable
                                },
                                digest: Digest(stage.manifest.entrypoint().content.sha256.clone()),
                                signature_verified: true,
                                state: OperationState::NeedsInput,
                                migration_required,
                            };
                            DownloadedUpdate {
                                record,
                                stage,
                                proposal_id,
                            }
                        });
                    }
                    state.failures = 0;
                    state.issue = issue.map(|issue| issue.message).or_else(|| {
                        (had_stage && state.update.is_none()).then(|| {
                            format!("The previously staged update is no longer offered for DevWorks {version}.")
                        })
                    });
                }
                Err(error) => update_failure(&mut state, error, now),
            }
            tx.updates()?.save_update_state(&state)
        })
    }

    pub fn approval(&self, proposal: &Id) -> Result<InstallApproval, StorageError> {
        self.state()?
            .approval
            .filter(|approval| {
                &approval.proposal == proposal
                    && self.clock.now_ms().get() < approval.expires_at_ms
                    && self.running.build == approval.old_build
                    && self.running.installed_binary_digest.as_ref()
                        == Some(&approval.old_binary_digest)
                    && self.running.version.to_string() == approval.old_version
                    && self.store.info().boot_id.as_ref() == Some(&approval.approved_boot)
            })
            .ok_or(StorageError::ScopeDenied)
    }

    pub fn pending_approval(&self) -> Result<Option<InstallApproval>, StorageError> {
        Ok(self.state()?.approval)
    }

    /// Arm only the exact approval selected by the native close flow, after runtime quiescence.
    pub fn begin_install(&self, approval: &InstallApproval) -> Result<(), StorageError> {
        let approval = approval.clone();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            let mut state = tx.updates()?.update_state()?;
            if state.approval.as_ref() != Some(&approval)
                || tx.now_ms() >= approval.expires_at_ms
                || tx.store().boot_id.as_ref() != Some(&approval.approved_boot)
                || tx.actors().actor_kind(&approval.actor)?
                    != Some(crate::context::PrincipalKind::Human)
            {
                return Err(StorageError::ScopeDenied);
            }
            let op = tx
                .operations()
                .operation(&approval.operation)?
                .ok_or(StorageError::ViewUnavailable)?;
            let evaluation = build_review(
                &mut Reader::Write(tx),
                &approval.store,
                &approval.actor,
                &approval.old_binary_digest,
                &approval.stage,
            )?;
            if evaluation["ownBuild"] != true
                && (op.payload["evaluation"] != evaluation
                    || !op.payload["evaluationReason"]
                        .as_str()
                        .is_some_and(|r| adoption::accepts(&evaluation, r)))
            {
                return Err(StorageError::ScopeDenied);
            }
            let attempt =
                tx.operations()
                    .begin_attempt(&op.id, op.revision, AttemptBinding::default())?;
            tx.operations().transition(
                &op.id,
                op.revision + 1,
                Some(&attempt.fence()),
                OperationState::Dispatching,
                Some(json!({"kind":"VerifiedUpdateShutdown"})),
            )?;
            let current = state.update.as_mut().ok_or(StorageError::ViewUnavailable)?;
            current.record.state = OperationState::Dispatching;
            current.record.revision = rev(current.record.revision.get() + 1);
            tx.updates()?.save_update_state(&state)
        })
    }

    /// The next boot reconciles native effect facts. A missing or uncertain effect never creates
    /// a replacement attempt. The caller provides evidence from the installation journal.
    pub fn finish(
        &self,
        approval: &InstallApproval,
        outcome: InstallOutcome,
        detail: &str,
    ) -> Result<(), StorageError> {
        let approval = approval.clone();
        let detail: String = detail.chars().take(1024).collect();
        run_write(&*self.store, WriteOptions::host_state(), move |tx| {
            let mut state = tx.updates()?.update_state()?;
            if state.approval.as_ref() != Some(&approval) {
                return Ok(());
            }
            if tx.store().store_id != approval.store || tx.store().restore_epoch != approval.epoch {
                return Err(StorageError::ScopeDenied);
            }
            let op = tx
                .operations()
                .operation(&approval.operation)?
                .ok_or(StorageError::ViewUnavailable)?;
            let mut record = state
                .update
                .as_ref()
                .ok_or(StorageError::ViewUnavailable)?
                .record
                .clone();
            let no_attempt = op.latest_attempt().is_none();
            let terminal = match outcome {
                InstallOutcome::Installed => OperationState::ObservedComplete,
                InstallOutcome::NotStarted => OperationState::Failed,
                InstallOutcome::Cancelled => OperationState::CancelledBeforeDispatch,
                InstallOutcome::Failed => OperationState::Failed,
                InstallOutcome::Uncertain if no_attempt => OperationState::Failed,
                InstallOutcome::Uncertain => OperationState::OutcomeUnknown,
            };
            record.revision = rev(record.revision.get() + 1);
            record.state = terminal;
            if terminal != op.state {
                let observation = if matches!(outcome, InstallOutcome::Installed) {
                    json!({"result":OperationResult::WorkspaceApproveInstall{value:record.clone()}, "detail":detail})
                } else {
                    json!({"detail":detail})
                };
                tx.operations().transition(
                    &op.id,
                    op.revision,
                    op.latest_attempt().map(|attempt| attempt.fence()).as_ref(),
                    terminal,
                    (!no_attempt).then_some(observation),
                )?;
            }
            if matches!(outcome, InstallOutcome::Installed) && terminal != op.state {
                let change = build_change(&approval.old_binary_digest, &approval.stage)?;
                let scope = crate::ports::storage::ConfigScope::Workspace;
                let evidence = adoption::evaluate(&mut Reader::Write(tx), &scope, &change)?;
                adoption::adopted(tx, &approval.actor, &scope, &change, evidence, APPROVE)?;
                state.previous_stage = state.installed_stage.take().filter(|old| {
                    old.manifest.build == approval.old_build
                        && old.manifest.tag.trim_start_matches('v') == approval.old_version
                        && old.manifest.entrypoint().content.sha256 == approval.old_binary_digest
                });
                state.installed_stage = Some(approval.stage.clone());
            }
            state.last_detail = Some(detail);
            if terminal == OperationState::OutcomeUnknown {
                if let Some(active) = &mut state.update {
                    active.record = record;
                }
            } else {
                state.last = Some(record);
                state.approval = None;
                state.update = None;
                state.checked_at_ms = None;
                state.retry_at_ms = 0;
                state.issue = None;
            }
            tx.updates()?.save_update_state(&state)
        })
    }

    fn approve(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, Failure> {
        let OperationInput::Workspace(Input::ApproveInstall(input)) = command.input() else {
            return Err(StorageError::ScopeDenied.into());
        };
        super::workspace_archive::authority_in(tx, ctx)?;
        if !ctx.workspace_maintenance_matches(command.input()) {
            return Err(Refusal::new(
                DomainErrorCode::PermissionDenied,
                "desktop-update-confirmation",
                None,
            )
            .into());
        }
        let mut state = tx.updates()?.update_state()?;
        if !self.qualifies(&state, tx.now_ms()) {
            return Err(Refusal::new(
                DomainErrorCode::SourceChanged,
                "staged-update",
                Some(input.update_id.clone()),
            )
            .into());
        }
        let profile = tx.updates()?.update_profile()?;
        let current = state.update.as_mut().ok_or(StorageError::ViewUnavailable)?;
        if current.record.id != input.update_id
            || current.record.revision != input.expected_revision
            || current.record.digest != input.binary_digest
            || current.proposal_id != input.proposal_id
        {
            return Err(Refusal::new(
                DomainErrorCode::SourceChanged,
                "staged-update",
                Some(input.update_id.clone()),
            )
            .into());
        }
        let approved_boot = tx
            .store()
            .boot_id
            .clone()
            .ok_or(StorageError::ScopeDenied)?;
        let source_migrations = profile
            .reviewed_prefix(&current.stage.manifest.migrations)
            .ok_or_else(|| {
                Refusal::new(
                    DomainErrorCode::SourceChanged,
                    "workspace-migration-plan",
                    Some(input.update_id.clone()),
                )
            })?;
        let approval = InstallApproval {
            operation: crate::protocol::OperationId(tx.new_id(IdKind::Operation)),
            proposal: input.proposal_id.clone(),
            update: input.update_id.clone(),
            revision: input.expected_revision.get(),
            store: tx.store().store_id.clone(),
            epoch: tx.store().restore_epoch,
            actor: ctx.principal().clone(),
            approved_boot,
            request_sha256: command.fingerprint().as_str().into(),
            expires_at_ms: tx
                .now_ms()
                .saturating_add(APPROVAL_WINDOW)
                .min(state.checked_at_ms.unwrap_or_default().saturating_add(HOUR)),
            old_build: self.running.build.clone(),
            old_binary_digest: self
                .running
                .installed_binary_digest
                .clone()
                .ok_or(StorageError::ScopeDenied)?,
            old_version: self.running.version.to_string(),
            old_schema_capability: self
                .running
                .migrations
                .last()
                .ok_or(StorageError::ViewUnavailable)?
                .version,
            profile_schema: profile.schema,
            profile_migrations: source_migrations.to_vec(),
            stage: current.stage.clone(),
        };
        let evaluation = build_review(
            &mut Reader::Write(tx),
            &approval.store,
            &approval.actor,
            &approval.old_binary_digest,
            &approval.stage,
        )?;
        let reason = input.evaluation_reason.as_ref().map(|r| r.0.as_str());
        if evaluation["ownBuild"] != true
            && !reason.is_some_and(|r| adoption::accepts(&evaluation, r))
        {
            return Err(Refusal::new(
                DomainErrorCode::PermissionDenied,
                "review_exact_eval_comparison",
                Some(input.update_id.clone()),
            )
            .into());
        }
        tx.operations().record_intent(NewOperation {
            id: approval.operation.clone(),
            root_id: None,
            assignment_id: None,
            capability: APPROVE.to_owned(),
            schema_version: command.schema_revision().0 as i64,
            args_digest: approval.request_sha256.clone(),
            payload: json!({"approval":approval, "evaluation":evaluation, "evaluationReason":reason}),
        })?;
        current.record.state = OperationState::IntentRecorded;
        current.record.revision = rev(current.record.revision.get() + 1);
        state.approval = Some(approval.clone());
        tx.updates()?.save_update_state(&state)?;
        Ok(Decided {
            decision: DomainDecision::Accepted {
                operation_id: approval.operation.clone(),
            },
            operation_id: Some(approval.operation),
        })
    }
}

fn update_reader(read: &dyn ReadSnapshot, ctx: &InvocationContext) -> Result<(), StorageError> {
    super::workspace_archive::human(ctx)?;
    if read.stamp().store_id != *ctx.store_id()
        || read.stamp().restore_epoch != ctx.restore_epoch().get()
        || read.actors().actor_kind(ctx.principal())? != Some(crate::context::PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

/// Each executable has an immutable content identity. The release service has no
/// shared monotone version counter across platforms or rollback installations.
fn build_change(old_binary: &str, stage: &StagedRelease) -> Result<adoption::Change, StorageError> {
    Ok(adoption::Change {
        subject: crate::protocol::records::EvalSubjectRef {
            kind: crate::protocol::records::EvalSubjectKind::Build,
            name: crate::protocol::support::BoundedText("DevWorks".into()),
        },
        source_id: Id::new("devworks-app").expect("built-in application ID"),
        baseline: Some(adoption::revision(1, old_binary)?),
        candidate: adoption::revision(1, &stage.manifest.entrypoint().content.sha256)?,
    })
}

fn build_review(
    read: &mut Reader<'_>,
    store: &crate::protocol::StoreId,
    actor: &crate::protocol::ActorId,
    old_binary: &str,
    stage: &StagedRelease,
) -> Result<serde_json::Value, StorageError> {
    let scope = crate::ports::storage::ConfigScope::Workspace;
    let mut evidence = adoption::evaluate(read, &scope, &build_change(old_binary, stage)?)?;
    let own = stage
        .manifest
        .human_author
        .as_ref()
        .is_some_and(|witness| &witness.store == store && &witness.actor == actor);
    evidence["release"] = json!({"build":stage.manifest.build,"target":stage.manifest.target,"manifestDigest":stage.manifest_digest,"humanAuthor":stage.manifest.human_author});
    let mut evaluation =
        adoption::review(vec![evidence], !own).ok_or(StorageError::ViewUnavailable)?;
    evaluation["ownBuild"] = json!(own);
    Ok(evaluation)
}

#[derive(Clone, Copy, Debug)]
pub enum InstallOutcome {
    Installed,
    NotStarted,
    Cancelled,
    Failed,
    Uncertain,
}

impl CommandHandler for UpdateService {
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        match self.approve(ctx, command, tx) {
            Ok(reply) => Ok(reply),
            Err(error) => decided(tx, Err(error)),
        }
    }
}

impl QueryHandler for UpdateService {
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        snapshot: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let correlation = CorrelationId(ctx.invocation_id().clone());
        if !matches!(
            query.input(),
            OperationInput::Workspace(Input::UpdateStatus(_))
        ) {
            return Err(super::fault(
                DomainErrorCode::InvalidArgument,
                RetryAdvice::Never,
                &correlation,
            ));
        }
        let state = snapshot
            .updates()
            .and_then(|view| view.update_state())
            .map_err(|error| {
                let (code, retry) = crate::services::failure::storage_fault(&error);
                super::fault(code, retry, &correlation)
            })?;
        let items = BoundedList(
            state
                .update
                .into_iter()
                .map(|current| current.record)
                .chain(state.last)
                .collect(),
        );
        Ok(QueryAnswer {
            stamp: snapshot
                .stamp()
                .read_stamp(ctx.policy_revision().clone(), rev(1)),
            result: OperationResult::WorkspaceUpdateStatus {
                value: Page {
                    items,
                    next_cursor: None,
                    has_more: false,
                },
            },
        })
    }
}

/// Stage the retained signed predecessor for native SELF-03 review. Only the original
/// update owner can authorize installation. The requested direction is bound to its
/// receipt of two successive successful installations in this exact store epoch.
pub(crate) fn propose_eval_rollback(
    tx: &mut dyn WriteTransaction,
    old: &Digest,
    current: &Digest,
) -> Result<crate::services::evals::monitor::RollbackProposal, StorageError> {
    use crate::services::evals::monitor::RollbackProposal;
    let unavailable = |reason: &str| RollbackProposal::NotRollbackCapable {
        reason: reason.into(),
    };
    let mut state = tx.updates()?.update_state()?;
    if state.profile.as_ref() != Some(&(tx.store().store_id.clone(), tx.store().restore_epoch)) {
        return Ok(unavailable(
            "The installer has no installation receipt for this profile epoch",
        ));
    }
    let Some(installed) = &state.installed_stage else {
        return Ok(unavailable(
            "The installer has no verified signed installation receipt",
        ));
    };
    let Some(previous) = state
        .previous_stage
        .as_ref()
        .filter(|s| s.manifest.entrypoint().content.sha256 == old.as_str())
    else {
        return Ok(unavailable(
            "The installer did not retain the exact signed prior build",
        ));
    };
    if installed.manifest.entrypoint().content.sha256 != current.as_str()
        || installed.manifest.target != previous.manifest.target
        || installed.manifest.owner != previous.manifest.owner
    {
        return Ok(RollbackProposal::Conflict {
            reason: "The installed owner or binary changed after adoption".into(),
        });
    }
    let profile = tx.updates()?.update_profile()?;
    if previous.manifest.destructive_migration
        || profile
            .reviewed_prefix(&previous.manifest.migrations)
            .is_none()
    {
        return Ok(unavailable(
            "The signed prior build cannot read and write the current stored data and migration history",
        ));
    }
    if state.approval.is_some() || state.update.as_ref().is_some_and(|s| &s.stage != previous) {
        return Ok(RollbackProposal::Conflict {
            reason: "Another installer proposal or approval is active".into(),
        });
    }
    let review = |update: &DownloadedUpdate| RollbackProposal::Review {
        operation: APPROVE.into(),
        arguments: json!({"updateId":update.record.id,"expectedRevision":update.record.revision,"binaryDigest":update.record.digest,"proposalId":update.proposal_id}),
    };
    if let Some(update) = &state.update {
        return Ok(review(update));
    }
    let update = DownloadedUpdate {
        record: UpdateRecord {
            id: tx.new_id(IdKind::Operation),
            revision: rev(1),
            version: label(previous.manifest.tag.trim_start_matches('v'), "DevWorks"),
            channel: if previous.manifest.tag.contains('-') {
                UpdateChannel::Prerelease
            } else {
                UpdateChannel::Stable
            },
            digest: old.clone(),
            signature_verified: true,
            state: OperationState::NeedsInput,
            migration_required: previous.manifest.migrations.len() as i64 > profile.schema,
        },
        stage: previous.clone(),
        proposal_id: tx.new_id(IdKind::Operation),
    };
    let proposal = review(&update);
    state.update = Some(update);
    state.checked_at_ms = Some(tx.now_ms());
    state.issue = None;
    state.generation = state.generation.saturating_add(1);
    tx.updates()?.save_update_state(&state)?;
    Ok(proposal)
}

struct PollResult {
    pages: Vec<crate::ports::update::ReleasePage>,
    stage: Option<StagedRelease>,
    issue: Option<ReleaseError>,
}

enum Selection<'a> {
    None,
    Target(&'a Release, Version),
    Rejected(&'static str),
}

fn select<'a>(
    pages: &'a [crate::ports::update::ReleasePage],
    running: &RunningApplication,
    channel: &UpdateChannel,
) -> Selection<'a> {
    let names = ["manifest.json", "manifest.sig", "bundle"]
        .map(|suffix| asset_name(&running.target, suffix));
    let mut selected: Option<(&Release, Version)> = None;
    let mut missing = false;
    let mut invalid = false;
    for release in pages.iter().flat_map(|page| &page.releases) {
        if release.prerelease && matches!(channel, UpdateChannel::Stable) {
            continue;
        }
        let Some(version) = release.version() else {
            invalid = true;
            continue;
        };
        if version.cmp_precedence(&running.version).is_le() {
            continue;
        }
        if names.iter().any(|name| release.asset(name).is_none()) {
            missing = true;
            continue;
        }
        if let Some((existing, best)) = &selected {
            match version.cmp_precedence(best) {
                std::cmp::Ordering::Less => continue,
                std::cmp::Ordering::Equal if existing != &release => {
                    return Selection::Rejected(
                        "The feed returned ambiguous assets for one application version.",
                    );
                }
                std::cmp::Ordering::Equal => continue,
                std::cmp::Ordering::Greater => {}
            }
        }
        selected = Some((release, version));
    }
    if let Some((release, version)) = selected {
        Selection::Target(release, version)
    } else if missing {
        Selection::Rejected("No newer release has a complete signed asset for this OS and CPU.")
    } else if invalid {
        Selection::Rejected("The release feed returned an invalid DevWorks version.")
    } else {
        Selection::None
    }
}

fn poll_due(state: &UpdateState, now: i64, manual: bool) -> bool {
    state.approval.is_none()
        && now >= state.retry_at_ms
        && (manual
            || state.failures > 0
            || state
                .checked_at_ms
                .is_none_or(|last| now < last || now >= last.saturating_add(HOUR)))
}

fn update_failure(state: &mut UpdateState, error: ReleaseError, now: i64) {
    state.failures = (state.failures + 1).min(8);
    let delay = if error.cancelled {
        60_000
    } else {
        (30_000_i64 << state.failures).min(HOUR)
    };
    let jitter = now.rem_euclid(17_005);
    state.retry_at_ms = (now + delay + jitter).max(error.retry_after_ms.unwrap_or_default());
    state.issue = Some(error.message);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_checks_retry_an_offline_attempt_without_replaying_missed_hours() {
        let mut state = UpdateState {
            checked_at_ms: Some(10_000),
            ..UpdateState::default()
        };
        assert!(!poll_due(&state, 20_000, false));
        assert!(poll_due(&state, 20_000, true));
        assert!(poll_due(&state, 10_000 + HOUR, false));
        assert!(poll_due(&state, 10_000 + 8 * HOUR, false));
        update_failure(
            &mut state,
            ReleaseError {
                message: "rate limited".into(),
                retry_after_ms: Some(500_000),
                cancelled: false,
            },
            20_000,
        );
        assert!(!poll_due(&state, 499_999, true));
        assert!(poll_due(&state, 500_000, false));
        assert_eq!(state.checked_at_ms, Some(10_000));
    }
}
