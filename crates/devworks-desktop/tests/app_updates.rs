//! Update controls and receipts through the native desktop composition and SQLite owner.
mod common;
#[path = "app_updates/signed_stage.rs"]
mod signed_stage;
use common::*;
use devworks_adapters::app_updates::NativeReleaseSource;
use devworks_core::ports::storage::{Cancellation, FileDigest};
use devworks_core::ports::update::{
    InstallOwner, Release, ReleaseAsset, ReleaseError, ReleaseFile, ReleaseManifest, ReleasePage,
    ReleaseSource, StagedRelease, asset_name,
};
use devworks_core::protocol::CommandReply;
use devworks_core::protocol::results::{DomainDecision, DomainQueryReply, OperationResult};
use devworks_core::services::update::{APPROVE, STATUS};
use devworks_desktop::{app_updates, backend::Backend, frame::fixture, host::Engine};
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::Queryable;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Feed {
    checks: AtomicUsize,
    downloads: AtomicUsize,
    asset_offline: AtomicBool,
    rollback_source: Option<NativeReleaseSource>,
    manifest: ReleaseManifest,
    release: Release,
}

impl Feed {
    fn new() -> (Arc<Feed>, devworks_core::ports::update::RunningApplication) {
        let digest = FileDigest {
            bytes: 2,
            sha256: "b".repeat(64),
        };
        let mut running = app_updates::running();
        running.installed_binary_digest = Some("a".repeat(64));
        let owner = if cfg!(target_os = "macos") {
            InstallOwner::MacApplication
        } else if cfg!(windows) {
            InstallOwner::WindowsPerUser
        } else {
            InstallOwner::LinuxStandalone
        };
        let target = running.target.clone();
        let files = ["manifest.json", "manifest.sig", "bundle"];
        let release = Release {
            id: 9,
            tag: "v1.2.0".into(),
            prerelease: false,
            assets: files
                .into_iter()
                .enumerate()
                .map(|(at, suffix)| ReleaseAsset {
                    id: at as u64 + 100,
                    name: asset_name(&target, suffix),
                    size: 2,
                })
                .collect(),
        };
        let manifest = ReleaseManifest {
            format: 1,
            product: "SceneWorks/DevWorks".into(),
            release_id: release.id,
            tag: release.tag.clone(),
            build: "c".repeat(40),
            target: target.clone(),
            owner,
            archive: digest.clone(),
            archive_asset: asset_name(&target, "bundle"),
            help_digest: app_updates::bundled_help_digest(),
            migrations: running.migrations.clone(),
            files: vec![ReleaseFile {
                path: owner.entrypoint().into(),
                content: digest,
                executable: true,
            }],
            destructive_migration: false,
            human_author: None,
        };
        manifest.check(&release, &target).unwrap();
        (
            Arc::new(Self {
                checks: AtomicUsize::default(),
                downloads: AtomicUsize::default(),
                asset_offline: AtomicBool::default(),
                rollback_source: None,
                manifest,
                release,
            }),
            running,
        )
    }
}

impl ReleaseSource for Feed {
    fn discover(
        &self,
        _: &[ReleasePage],
        _: &Cancellation,
    ) -> Result<Vec<ReleasePage>, ReleaseError> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        Ok(vec![ReleasePage {
            number: 1,
            etag: Some("native".into()),
            next: None,
            releases: vec![self.release.clone()],
        }])
    }
    fn stage(
        &self,
        release: &Release,
        target: &str,
        _: &Cancellation,
        progress: &(dyn Fn(u64, u64) + Sync),
    ) -> Result<StagedRelease, ReleaseError> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        if self.asset_offline.load(Ordering::SeqCst) {
            return Err(ReleaseError::rejected("The fixture archive is offline."));
        }
        self.manifest.check(release, target)?;
        progress(1, 2);
        progress(2, 2);
        Ok(StagedRelease {
            manifest: self.manifest.clone(),
            manifest_digest: "d".repeat(64),
        })
    }
    fn retain(&self, stages: &[&str]) {
        if let Some(source) = &self.rollback_source {
            source.retain(stages);
        }
    }
    fn verify(&self, stage: &StagedRelease, cancel: &Cancellation) -> Result<(), ReleaseError> {
        self.rollback_source
            .as_ref()
            .map_or(Ok(()), |source| source.verify(stage, cancel))
    }
}

fn frame(backend: &dyn Backend) -> (Vec<u8>, devworks_core::protocol::Id) {
    let status = backend.update_status().unwrap();
    let selected = status.current.unwrap();
    let status = backend.review_app_update(&selected.proposal_id).unwrap();
    frame_for(backend, status)
}

fn frame_for(
    backend: &dyn Backend,
    status: devworks_core::services::update::UpdateStatus,
) -> (Vec<u8>, devworks_core::protocol::Id) {
    let selected = status.current.unwrap();
    let evaluation = status.evaluation.unwrap();
    let reason = devworks_core::services::evals::adoption::decision_reason(
        &evaluation,
        "Reviewed the signed test build",
        evaluation["overrideRequired"] == true,
    )
    .unwrap();
    let frame = fixture::command(
        backend,
        APPROVE,
        json!({
            "updateId":selected.record.id,
            "expectedRevision":selected.record.revision,
            "binaryDigest":selected.record.digest,
            "proposalId":selected.proposal_id, "evaluationReason":reason,
        }),
    );
    let mut frame: serde_json::Value = serde_json::from_slice(&frame).unwrap();
    frame["schemaRevision"] = json!(40);
    (serde_json::to_vec(&frame).unwrap(), selected.proposal_id)
}

#[test]
fn first_desktop_frame_stages_automatically_and_declining_keeps_native_work_open() {
    let _case = native_runtime_case();
    let root = Root::new("app-update-ui");
    let (feed, running) = Feed::new();
    let mut config = config(&root.0);
    config.update_fixture = Some((feed.clone(), running));
    let engine = Engine::start(config).unwrap();
    assert_eq!(feed.checks.load(Ordering::SeqCst), 0);
    let backend = engine.backend();
    let mut app = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut app);
    assert_eq!(feed.checks.load(Ordering::SeqCst), 1);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), 1);
    backend.poll_updates(false).unwrap();
    assert_eq!(
        feed.checks.load(Ordering::SeqCst),
        1,
        "a due launch check runs once"
    );
    app.get_by_label("DevWorks 0.1.0-test");
    click(&mut app, Role::Button, "DevWorks 1.2.0 available");
    click(&mut app, Role::Button, "Review update");
    click(&mut app, Role::Button, "Keep current version");
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    app.get_by_label("DevWorks 0.1.0-test");
    click_nav(&mut app, "All projects");
    assert!(app.state().client().is_some());
    assert!(engine.shutdown().is_some());
}

#[test]
fn generic_and_stale_approval_fail_exact_native_approval_replays_without_a_second_install() {
    let _case = native_runtime_case();
    let root = Root::new("app-update-receipt");
    let (feed, running) = Feed::new();
    let mut config = config(&root.0);
    config.update_fixture = Some((feed, running));
    let engine = Engine::start(config.clone()).unwrap();
    let backend = engine.backend();
    backend.poll_updates(false).unwrap();
    let result = backend
        .query(STATUS, &fixture::query(&*backend, STATUS, json!({})))
        .unwrap();
    assert!(matches!(result,
        DomainQueryReply::Result {result:OperationResult::WorkspaceUpdateStatus{value},..}
            if value.items.0.len()==1 && value.items.0[0].signature_verified
    ));
    let (unbound, proposal) = frame(&*backend);
    let mut unbound: serde_json::Value = serde_json::from_slice(&unbound).unwrap();
    unbound["body"]["evaluationReason"] = json!("An ordinary release approval");
    assert!(
        backend
            .approve_app_update(
                &serde_json::to_vec(&unbound).unwrap(),
                &proposal,
                backend.control_epoch()
            )
            .is_err()
    );
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    let (generic, proposal) = frame(&*backend);
    assert!(matches!(
        backend.command(APPROVE, &generic).unwrap(),
        CommandReply::Recorded {receipt, ..} if !matches!(receipt.decision, DomainDecision::Accepted{..})
    ));
    assert!(
        backend
            .approve_app_update(
                &generic,
                &proposal,
                devworks_core::services::desktop::ControlEpoch::UNKNOWN
            )
            .is_err()
    );
    let (stale, stale_id) = frame(&*backend);
    backend
        .set_update_channel(
            devworks_core::protocol::records::UpdateChannel::Prerelease,
            backend.control_epoch(),
        )
        .unwrap();
    backend.poll_updates(false).unwrap();
    assert!(
        backend
            .approve_app_update(&stale, &stale_id, backend.control_epoch())
            .is_err()
    );
    let (approval, proposal) = frame(&*backend);
    backend
        .approve_app_update(&approval, &proposal, backend.control_epoch())
        .unwrap();
    let operation = engine
        .host()
        .updates()
        .pending_approval()
        .unwrap()
        .unwrap()
        .operation;
    assert!(matches!(
        backend.command(APPROVE, &approval).unwrap(),
        CommandReply::Recorded {receipt, replayed:true, ..}
            if matches!(&receipt.decision, DomainDecision::Accepted {operation_id} if operation_id == &operation)
    ));
    let mut edited: serde_json::Value = serde_json::from_slice(&approval).unwrap();
    edited["body"]["binaryDigest"] = json!("e".repeat(64));
    assert!(!matches!(
        backend.command(APPROVE, &serde_json::to_vec(&edited).unwrap()).unwrap(),
        CommandReply::Recorded {receipt, ..} if matches!(receipt.decision, DomainDecision::Accepted{..})
    ));
    assert!(
        backend
            .approve_app_update(&approval, &proposal, backend.control_epoch())
            .is_err()
    );
    drop(backend);
    assert!(engine.shutdown().is_some());
    let reopened = Engine::start(config).unwrap();
    let status = reopened.backend().update_status().unwrap();
    assert!(status.last_detail.is_some());
    assert!(
        reopened
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    assert!(reopened.shutdown().is_some());
}

#[test]
fn asset_failure_keeps_the_verified_stage_and_cancellation_settles_before_dispatch() {
    use devworks_core::protocol::OperationState;
    use devworks_desktop::shell::HostControl;
    let _case = native_runtime_case();
    let root = Root::new("app-update-cancellation");
    let (feed, running) = Feed::new();
    let mut settings = config(&root.0);
    settings.update_fixture = Some((feed.clone(), running));
    let mut engine = Engine::start(settings.clone()).unwrap();
    let backend = engine.backend();
    backend.poll_updates(false).unwrap();
    let installed = backend.update_status().unwrap();
    feed.asset_offline.store(true, Ordering::SeqCst);
    backend.poll_updates(true).unwrap();
    let offline = backend.update_status().unwrap();
    assert_eq!(offline.checked_at_ms, installed.checked_at_ms);
    assert_eq!(
        offline.current.as_ref().unwrap().record.id,
        installed.current.as_ref().unwrap().record.id
    );
    assert!(offline.issue.is_some() && !offline.can_install);
    // An explicit channel change clears the failed fetch backoff and the old proposal.
    feed.asset_offline.store(false, Ordering::SeqCst);
    backend
        .set_update_channel(
            devworks_core::protocol::records::UpdateChannel::Prerelease,
            backend.control_epoch(),
        )
        .unwrap();
    backend.poll_updates(false).unwrap();
    let (request, proposal) = frame(&*backend);
    backend
        .approve_app_update(&request, &proposal, backend.control_epoch())
        .unwrap();
    assert!(engine.can_cancel_update());
    assert!(engine.cancel_update());
    drop(backend);
    assert!(engine.shutdown().is_some());
    let reopened = Engine::start(settings).unwrap();
    assert!(
        reopened
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    assert_eq!(
        reopened
            .backend()
            .update_status()
            .unwrap()
            .last
            .unwrap()
            .state,
        OperationState::CancelledBeforeDispatch
    );
    assert!(reopened.shutdown().is_some());
}

#[test]
fn eval_regression_stages_only_compatible_retained_signed_predecessor_for_human_review() {
    use devworks_core::{
        fingerprint::sha256_hex,
        ports::storage::{ConfigScope, NewEvent, WriteOptions, run_write},
        protocol::{EventId, Id},
        services::{
            evals::monitor::{Adoption, RollbackProposal, rollback_proposal},
            notifications::{self, NotificationDraft},
        },
    };
    use ed25519_dalek::{Signer, SigningKey};
    let _case = native_runtime_case();
    let root = Root::new("eval-rollback-owner");
    let (mut feed, mut running) = Feed::new();
    let mut installed = StagedRelease {
        manifest: feed.manifest.clone(),
        manifest_digest: "e".repeat(64),
    };
    installed.manifest.tag = "v1.1.0".into();
    installed.manifest.build = "e".repeat(40);
    installed.manifest.files[0].content.sha256 = "c".repeat(64);
    running.build = installed.manifest.build.clone();
    running.version = "1.1.0".parse().unwrap();
    running.installed_binary_digest = Some(installed.manifest.entrypoint().content.sha256.clone());

    let key = SigningKey::from_bytes(&[31; 32]);
    Arc::get_mut(&mut feed).unwrap().rollback_source = Some(NativeReleaseSource::new(
        root.0.clone(),
        vec![key.verifying_key()],
    ));
    let mut manifest = installed.manifest.clone();
    manifest.tag = "v1.0.0".into();
    manifest.build = "f".repeat(40);
    let payload = b"fixture signed predecessor";
    let digest = FileDigest {
        bytes: payload.len().try_into().unwrap(),
        sha256: sha256_hex(payload),
    };
    manifest.archive = digest.clone();
    manifest.files[0].content = digest;
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();
    let signature = key.sign(&manifest_bytes);
    let previous = StagedRelease {
        manifest,
        manifest_digest: sha256_hex(&manifest_bytes),
    };
    let stage = root
        .0
        .join("app-update-stages")
        .join(&previous.manifest_digest);
    let mut dirs = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
    dirs.recursive(true).create(&stage).unwrap();
    std::fs::write(stage.join("manifest.json"), manifest_bytes).unwrap();
    std::fs::write(stage.join("manifest.sig"), signature.to_bytes()).unwrap();
    std::fs::write(stage.join("app.bundle"), payload).unwrap();

    let mut settings = config(&root.0);
    settings.update_fixture = Some((feed.clone(), running));
    let engine = Engine::start(settings.clone()).unwrap();
    let regression = Id::new("app-regression").unwrap();
    let recorded_regression = regression.clone();
    let retained = previous.clone();
    let proposal = run_write(
        engine.host().runtime().store().as_ref(),
        WriteOptions::observed(),
        move |tx| {
            let id = EventId(Id::new("app-adoption").unwrap());
            let actor = tx.store().host_actor.clone();
            tx.history().append(NewEvent {
                id: id.clone(),
                actor: actor.clone(),
                project_id: None,
                root_id: None,
                operation_id: None,
                aggregate_kind: "eval_adoption".into(),
                aggregate_id: "devworks-app".into(),
                aggregate_revision: 1,
                kind: "EvalSubjectAdopted".into(),
                payload: json!({
                    "scope": ConfigScope::Workspace.key(),
                    "subject": {
                        "subject": {"kind": "Build", "name": "DevWorks"},
                        "sourceId": "devworks-app",
                        "baseline": {"revision": "1", "content": retained.manifest.entrypoint().content.sha256},
                        "candidate": {"revision": "1", "content": installed.manifest.entrypoint().content.sha256},
                    }
                }),
            })?;
            let adoption = Adoption::from_event(tx.history().event(&id)?.unwrap())?.unwrap();
            assert!(matches!(
                rollback_proposal(tx, &adoption)?,
                RollbackProposal::NotRollbackCapable { .. }
            ));
            let mut state = tx.updates()?.update_state()?;
            state.installed_stage = Some(installed.clone());
            let mut incompatible = retained.clone();
            incompatible.manifest.migrations.pop();
            state.previous_stage = Some(incompatible);
            tx.updates()?.save_update_state(&state)?;
            assert!(matches!(
                rollback_proposal(tx, &adoption)?,
                RollbackProposal::NotRollbackCapable { .. }
            ));
            state.previous_stage = Some(retained);
            tx.updates()?.save_update_state(&state)?;
            let proposal = rollback_proposal(tx, &adoption)?;
            tx.history().append(NewEvent {
                id: EventId(recorded_regression.clone()),
                actor,
                project_id: None,
                root_id: None,
                operation_id: None,
                aggregate_kind: "eval_regression".into(),
                aggregate_id: "devworks-app".into(),
                aggregate_revision: 1,
                kind: "EvalRegressionObserved".into(),
                payload: json!({"adoption": id, "rollback": proposal}),
            })?;
            notifications::publish(tx, &NotificationDraft {
                source: format!("eval-regression-{}", recorded_regression.as_str()),
                category: "Failure".into(),
                decision_id: None,
                project_id: None,
                root_id: None,
                title: "Build regression".into(),
                body: "Review the predecessor.".into(),
                links: vec![],
                requires_input: true,
                priority: 1,
            })?;
            Ok(proposal)
        },
    )
    .unwrap();
    let RollbackProposal::Review {
        operation,
        arguments,
    } = proposal
    else {
        panic!("Expected a reviewable signed predecessor: {proposal:?}");
    };
    assert_eq!(operation, APPROVE);
    let backend = engine.backend();
    assert!(backend.update_status().unwrap().current.is_none());
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    backend.poll_updates(true).unwrap();
    assert_eq!(feed.checks.load(Ordering::SeqCst), 1);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend
            .update_status()
            .unwrap()
            .current
            .unwrap()
            .stage
            .manifest,
        feed.manifest,
    );
    drop(backend);
    assert!(engine.shutdown().is_some());

    let engine = Engine::start(settings).unwrap();
    let backend = engine.backend();
    let review = || backend.review_eval_build_rollback(&regression, backend.control_epoch());
    let check_profile = |previous: StagedRelease| {
        run_write(
            engine.host().runtime().store().as_ref(),
            WriteOptions::observed(),
            |tx| {
                let mut state = tx.updates()?.update_state()?;
                state.previous_stage = Some(previous);
                tx.updates()?.save_update_state(&state)
            },
        )
        .unwrap();
    };
    let mut changed = previous.clone();
    changed.manifest_digest = "0".repeat(64);
    check_profile(changed);
    assert!(
        review().is_err(),
        "a different predecessor manifest is refused"
    );
    let mut incompatible = previous.clone();
    incompatible.manifest.migrations.pop();
    check_profile(incompatible);
    assert!(
        review().is_err(),
        "a predecessor missing migrations is refused"
    );
    check_profile(previous.clone());
    std::fs::write(stage.join("app.bundle"), b"changed bundle").unwrap();
    assert!(
        review().is_err(),
        "changed retained bytes are refused by native verification"
    );
    std::fs::write(stage.join("app.bundle"), payload).unwrap();

    let reviewed = review().unwrap();
    let offer = reviewed.current.as_ref().unwrap();
    assert_eq!(offer.stage, previous);
    assert_eq!(json!(offer.proposal_id), arguments["proposalId"]);
    assert_eq!(json!(offer.record.id), arguments["updateId"]);
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    run_write(
        engine.host().runtime().store().as_ref(),
        WriteOptions::observed(),
        |tx| {
            let mut state = tx.updates()?.update_state()?;
            state.checked_at_ms = Some(0);
            tx.updates()?.save_update_state(&state)
        },
    )
    .unwrap();
    backend.poll_updates(false).unwrap();
    assert_eq!(feed.checks.load(Ordering::SeqCst), 2);
    assert_eq!(feed.downloads.load(Ordering::SeqCst), 2);
    assert_eq!(
        backend
            .update_status()
            .unwrap()
            .current
            .unwrap()
            .stage
            .manifest,
        feed.manifest,
    );
    let (generic, _) = frame_for(&*backend, reviewed.clone());
    assert!(
        !matches!(backend.command(APPROVE,&generic).unwrap(),CommandReply::Recorded{receipt,..} if matches!(receipt.decision,DomainDecision::Accepted{..}))
    );
    let (approved, selected) = frame_for(&*backend, reviewed);
    backend
        .approve_app_update(&approved, &selected, backend.control_epoch())
        .unwrap();
    let approval = engine.host().updates().pending_approval().unwrap().unwrap();
    assert_eq!(approval.stage, previous);
    let owner = engine.host().updates();
    let replace_manifest = |digest: String| {
        run_write(
            engine.host().runtime().store().as_ref(),
            WriteOptions::observed(),
            |tx| {
                let mut state = tx.updates()?.update_state()?;
                state.update.as_mut().unwrap().stage.manifest_digest = digest;
                tx.updates()?.save_update_state(&state)
            },
        )
        .unwrap();
    };
    replace_manifest("0".repeat(64));
    assert!(owner.begin_install(&approval).is_err());
    replace_manifest(previous.manifest_digest);
    owner.begin_install(&approval).unwrap();
    owner
        .finish(
            &approval,
            devworks_core::services::update::InstallOutcome::NotStarted,
            "Fixture stopped before replacing the application.",
        )
        .unwrap();
    drop(backend);
    assert!(engine.shutdown().is_some());
}

#[test]
fn changed_eval_dependencies_retire_the_install_grant_before_dispatch() {
    use devworks_core::ports::storage::{ConfigScope, WriteOptions, run_write};
    let _case = native_runtime_case();
    let root = Root::new("app-update-eval-recheck");
    let (feed, running) = Feed::new();
    let mut settings = config(&root.0);
    settings.update_fixture = Some((feed, running));
    let engine = Engine::start(settings).unwrap();
    let backend = engine.backend();
    backend.poll_updates(false).unwrap();
    let (request, id) = frame(&*backend);
    let candidate = engine
        .host()
        .updates()
        .evaluation_candidate(engine.host().user(), &id)
        .unwrap();
    assert_eq!(candidate.change().source_id.as_str(), "devworks-app");
    assert_eq!(
        candidate.change().candidate.content.as_str(),
        "b".repeat(64)
    );
    assert_eq!(
        candidate
            .change()
            .baseline
            .as_ref()
            .unwrap()
            .content
            .as_str(),
        "a".repeat(64)
    );
    assert_eq!(
        candidate.preparation(),
        backend.review_app_update(&id).unwrap().evaluation.unwrap()["subjects"][0]["preparation"]
    );
    backend
        .approve_app_update(&request, &id, backend.control_epoch())
        .unwrap();
    let approval = engine.host().updates().pending_approval().unwrap().unwrap();
    run_write(
        engine.host().runtime().store().as_ref(),
        WriteOptions::observed(),
        |tx| {
            tx.configuration().append_revision(
                &ConfigScope::Workspace,
                "eval.routing.inputs",
                1,
                1,
                json!({"changed":true}),
            )?;
            Ok(())
        },
    )
    .unwrap();
    assert!(engine.host().updates().begin_install(&approval).is_err());
    drop(backend);
    engine.shutdown();
}

#[test]
fn signer_attributed_own_build_keeps_ordinary_approval_and_records_adoption_after_install() {
    use devworks_core::ports::{
        storage::{EventFilter, ReadOptions, read_snapshot},
        update::SignedHumanAuthor,
    };
    use devworks_core::services::update::InstallOutcome;
    let _case = native_runtime_case();
    let root = Root::new("app-update-own-build");
    let settings = config(&root.0);
    let first = Engine::start(settings.clone()).unwrap();
    let witness = SignedHumanAuthor {
        store: first.host().user().store_id().clone(),
        actor: first.host().user().principal().clone(),
    };
    first.shutdown();
    let (mut feed, running) = Feed::new();
    let manifest = &mut Arc::get_mut(&mut feed).unwrap().manifest;
    manifest.format = 2;
    manifest.human_author = Some(witness);
    let mut settings = settings;
    settings.update_fixture = Some((feed, running));
    let engine = Engine::start(settings).unwrap();
    let backend = engine.backend();
    backend.poll_updates(false).unwrap();
    let status = backend.update_status().unwrap();
    let update = status.current.unwrap();
    let evaluation = backend
        .review_app_update(&update.proposal_id)
        .unwrap()
        .evaluation
        .unwrap();
    assert_eq!(evaluation["subjects"][0]["label"], "unvalidated");
    assert_eq!(evaluation["overrideRequired"], false);
    let request = fixture::command(
        &*backend,
        APPROVE,
        json!({"updateId":update.record.id,"expectedRevision":update.record.revision,
        "binaryDigest":update.record.digest,"proposalId":update.proposal_id}),
    );
    backend
        .approve_app_update(&request, &update.proposal_id, backend.control_epoch())
        .unwrap();
    let owner = engine.host().updates();
    let approval = owner.pending_approval().unwrap().unwrap();
    owner.begin_install(&approval).unwrap();
    owner
        .finish(
            &approval,
            InstallOutcome::Installed,
            "Fixture observed the installed image",
        )
        .unwrap();
    owner
        .finish(&approval, InstallOutcome::Installed, "Repeated observation")
        .unwrap();
    let events = read_snapshot(
        engine.host().runtime().store().as_ref(),
        &ReadOptions::default(),
        |r| {
            r.history().page(
                &EventFilter::Aggregate {
                    kind: "eval_adoption".into(),
                    id: "devworks-app".into(),
                },
                0,
                20,
            )
        },
    )
    .unwrap()
    .events;
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].payload["subject"]["candidate"]["content"],
        approval.stage.manifest.entrypoint().content.sha256
    );
    drop(backend);
    engine.shutdown();
}

/// The normal desktop evaluation control opens a real signed stage and the actual
/// running image. An unsupported host persists two ungraded attempts without spending.
#[cfg(target_os = "macos")]
#[test]
fn desktop_build_evaluation_refuses_unsupported_host_and_keeps_both_receipts() {
    use devworks_core::{
        fingerprint::sha256_hex,
        ports::{
            storage::{ReadOptions, WriteOptions, read_snapshot, run_write},
            update::DownloadedUpdate,
        },
        protocol::{
            Id, OperationState, Revision,
            records::{UpdateChannel, UpdateRecord},
            support::BoundedText,
        },
        services::evals::trial::load_receipt,
    };
    use devworks_desktop::{backend::BuildEvaluationInput, ops, running_image};
    use ed25519_dalek::{Signer, SigningKey};
    let _case = native_runtime_case();
    let root = Root::new("build-evaluation-unavailable");
    let (feed, mut running) = Feed::new();
    let image = running_image::digest().unwrap();
    running.build = "a".repeat(40);
    running.installed_binary_digest = Some(image.as_str().to_owned());
    // These inert bytes never execute on this explicitly unsupported host.
    let candidate = b"development trial entrypoint";
    let mut manifest = feed.manifest.clone();
    let entry = FileDigest {
        bytes: candidate.len() as u64,
        sha256: sha256_hex(candidate),
    };
    manifest.files[0].content = entry.clone();
    manifest.archive = entry.clone();
    let key = SigningKey::from_bytes(&[31; 32]);
    let mut settings = config(&root.0);
    settings.running_image = Some(image);
    settings.update_fixture = Some((
        Arc::new(devworks_adapters::app_updates::NativeReleaseSource::new(
            root.0.clone(),
            vec![key.verifying_key()],
        )),
        running,
    ));
    let engine = Engine::start(settings.clone()).unwrap();
    let backend = engine.backend();
    let project = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Trial project", "", &[]),
    ))
    .unwrap()
    .id;
    let signed = serde_json::to_vec(&manifest).unwrap();
    let stage = StagedRelease {
        manifest,
        manifest_digest: sha256_hex(&signed),
    };
    let directory = root
        .0
        .join("app-update-stages")
        .join(&stage.manifest_digest);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("manifest.json"), &signed).unwrap();
    std::fs::write(directory.join("manifest.sig"), key.sign(&signed).to_bytes()).unwrap();
    std::fs::write(directory.join("app.bundle"), candidate).unwrap();
    let id = |s: &str| Id::new(s).unwrap();
    let proposal = id("trial-proposal");
    let downloaded = DownloadedUpdate {
        proposal_id: proposal.clone(),
        stage,
        record: UpdateRecord {
            id: id("trial-update"),
            revision: Revision::new(1).unwrap(),
            version: BoundedText("1.2.0".into()),
            channel: UpdateChannel::Stable,
            digest: entry.sha256.try_into().unwrap(),
            signature_verified: true,
            state: OperationState::ObservedComplete,
            migration_required: false,
        },
    };
    run_write(
        engine.host().runtime().store().as_ref(),
        WriteOptions::observed(),
        move |tx| {
            let now = tx.now_ms();
            let owner = tx.updates()?;
            let mut state = owner.update_state()?;
            state.generation += 1;
            state.update = Some(downloaded);
            state.checked_at_ms = Some(now);
            owner.save_update_state(&state)
        },
    )
    .unwrap();
    let input = BuildEvaluationInput {
        project: project.clone(),
        model: id("development-model"),
        suite: None,
        repetitions: 1,
        max_output_tokens: 256,
        judge_approval: None,
    };
    let unavailable = backend
        .evaluate_app_update(&proposal, input, backend.control_epoch())
        .unwrap_err();
    assert!(
        unavailable.contains("native Linux build confinement unavailable"),
        "{unavailable}"
    );
    let ids: Vec<_> = unavailable
        .split_whitespace()
        .map(|s| s.trim_end_matches('.'))
        .filter(|s| s.starts_with("trial-run-"))
        .map(id)
        .collect();
    assert_eq!(ids.len(), 2);
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    drop(backend);
    assert!(engine.shutdown().is_some());
    let engine = Engine::start(settings).unwrap();
    read_snapshot(
        engine.host().runtime().store().as_ref(),
        &ReadOptions::default(),
        |read| {
            for id in ids {
                let receipt = load_receipt(read.evals(), &project, &id)?.unwrap();
                assert!(receipt.unavailable.is_some() && receipt.steps.is_empty());
                assert!(
                    receipt.score.is_none()
                        && receipt.passed.is_none()
                        && receipt.verified_subject.is_none()
                );
            }
            Ok(())
        },
    )
    .unwrap();
    assert!(
        engine
            .host()
            .updates()
            .pending_approval()
            .unwrap()
            .is_none()
    );
    assert!(engine.shutdown().is_some());
}
