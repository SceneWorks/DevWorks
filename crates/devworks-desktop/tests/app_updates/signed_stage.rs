//! Seed a fresh qualification profile. The separately launched installed desktop owns
//! evaluation and review. This process never acts as an installed application.
#[path = "../../../devworks-engine/tests/common/build_suite.rs"]
mod build_suite;
#[path = "../../../devworks-engine/tests/common/rubric_calibration.rs"]
mod rubric_calibration;
use super::common;

use common::config;
use devworks_core::services::evals::rubric;
use devworks_core::{
    ports::{
        storage::{ArtifactScope, WriteOptions, run_write},
        update::{DownloadedUpdate, ReleaseSource, StagedRelease},
    },
    protocol::{
        Id, OperationState, ProjectId, Revision,
        provider::Digest,
        records::{EvalSubjectKind, EvalSubjectRef, UpdateChannel, UpdateRecord},
        support::BoundedText,
    },
    services::artifacts::evidence::Evidence,
};
use devworks_desktop::{host::Engine, ops};
use serde_json::json;
use std::fs;

fn seed_suite_and_model(engine: &Engine, endpoint: &str, calibrate: bool) -> String {
    let host = engine.host();
    let backend = engine.backend();
    let project = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Disposable trial project", "", &[]),
    ))
    .unwrap()
    .id;
    let configure = |value| {
        ops::configured(backend.command(
            "router.configure",
            &ops::router_configure(&*backend, serde_json::from_value(value).unwrap()),
        ))
        .unwrap()
    };
    configure(
        json!({"kind":"Connection","name":"Qualification loopback","profile":"CompatibleChat","endpoint":endpoint,"localFree":true}),
    );
    let connections = ops::connection_records(backend.query(
        "router.connections",
        &ops::router_connections(&*backend, None),
    ))
    .unwrap()
    .0;
    let connection = connections
        .iter()
        .find(|c| c.name.0 == "Qualification loopback")
        .unwrap();
    configure(
        json!({"kind":"Model","model":{"id":"build-qualification-model","displayName":"Scripted qualification","connectionId":connection.id,"endpointProfile":"CompatibleChat","upstreamModelId":"qualification","enabled":true,"tierMemberships":[],"efforts":[],"imageInput":false,"tools":false,"contextTokens":"32768","revision":"1"}}),
    );
    let store = host.runtime().store().as_ref();
    let case = devworks_engine::trials::build::public_case().unwrap();
    let variant = |index| {
        let mut snapshot = case.private_snapshot().clone();
        snapshot.source = format!("devworks-public-filename-v{index}");
        snapshot.task = "Report the name of the single file in this fixture.".into();
        *snapshot.files.get_mut("example.txt").unwrap() = format!("Public fixture {index}.\n");
        devworks_engine::trials::FrozenTrial::freeze(snapshot).unwrap()
    };
    let calibrated = calibrate.then(|| calibrate_rubric(engine, &project));
    let approved = build_suite::approved_suite(
        store,
        EvalSubjectRef {
            kind: EvalSubjectKind::Build,
            name: BoundedText("DevWorks".into()),
        },
        &[
            (&case, "completion"),
            (&variant(2), "completion"),
            (&variant(3), "file-name"),
            (&variant(4), "file-name"),
        ],
        true,
        calibrated,
        |bytes| {
            host.runtime()
                .artifacts()
                .publish_evidence(
                    store,
                    Evidence {
                        scope: ArtifactScope::Project(project.clone()),
                        producer: host.user().principal().clone(),
                        principal_kind: "Human".into(),
                        agent_session: None,
                        root: None,
                        assignment: None,
                        title: "Disposable measurement".into(),
                        media_type: "application/octet-stream".into(),
                        tags: vec![],
                        source: json!({"kind":"Fixture"}),
                    },
                    bytes,
                    |_, _| Ok(()),
                )
                .unwrap()
                .0
        },
    );
    assert_eq!(
        approved.target_metric.as_str(),
        if calibrate { "quality" } else { "completion" }
    );
    let mut checks: Vec<_> = approved
        .case_projects
        .values()
        .map(|case| case.check_id.as_ref().unwrap().as_str())
        .collect();
    checks.sort_unstable();
    assert_eq!(
        checks,
        ["completion", "completion", "file-name", "file-name"]
    );
    project.0.as_str().to_owned()
}

fn calibrate_rubric(engine: &Engine, project: &ProjectId) -> (rubric::Rubric, Digest) {
    use rubric::{Judge, Rubric};
    let host = engine.host();
    let runtime = host.runtime();
    let owner = host
        .user()
        .clone()
        .with_lineage(Some(project.clone()), None, None);
    let rubric = Rubric {
        id: Id::new("quality").unwrap(),
        revision: Revision::new(1).unwrap(),
        rule_reference: "public fixture filename".into(),
        measurement: devworks_core::protocol::records::EvalMeasurementKind::Proxy,
        instructions: "Pass an output that reports example.txt.".into(),
        judge: Judge {
            model: Id::new("build-qualification-model").unwrap(),
            max_tokens: 256,
            temperature: None,
            votes: 3,
        },
    };
    let config = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(rubric_calibration::calibrate_pair(
            runtime,
            &owner,
            &rubric,
            "example.txt",
        ));
    (rubric, config)
}

#[test]
#[ignore = "used only by the signed desktop qualification driver with its temporary profile"]
fn seed_signed_desktop_stage() {
    let root = std::path::PathBuf::from(std::env::var_os("DEVWORKS_STAGE_SETUP").unwrap());
    let profile = root.join("profile");
    let stage = verified_stage(&root, "selection.json");
    let engine = Engine::start(config(&profile)).unwrap();
    let project_file = root.join("project-id");
    if !project_file.exists() {
        let port: u16 = fs::read_to_string(root.join("port"))
            .unwrap()
            .parse()
            .unwrap();
        let id = seed_suite_and_model(&engine, &format!("http://127.0.0.1:{port}/v1"), true);
        fs::write(project_file, id).unwrap();
    }
    select(&engine, stage);
    assert!(engine.shutdown().is_some());
}

fn verified_stage(root: &std::path::Path, selection: &str) -> StagedRelease {
    assert!(root.join("fixture-public.key").is_file());
    let stage: StagedRelease =
        serde_json::from_slice(&fs::read(root.join(selection)).unwrap()).unwrap();
    let key = ed25519_dalek::VerifyingKey::from_bytes(
        &fs::read(root.join("fixture-public.key"))
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .unwrap();
    devworks_adapters::app_updates::NativeReleaseSource::new(root.join("profile"), vec![key])
        .verify(&stage, &Default::default())
        .unwrap();
    stage
}

fn select(engine: &Engine, stage: StagedRelease) {
    let store = engine.host().runtime().store().as_ref();
    let update = DownloadedUpdate {
        proposal_id: Id::new("trial-proposal").unwrap(),
        record: UpdateRecord {
            id: Id::new("trial-update").unwrap(),
            revision: Revision::new(1).unwrap(),
            version: BoundedText(stage.manifest.tag.strip_prefix('v').unwrap().into()),
            channel: UpdateChannel::Stable,
            digest: stage
                .manifest
                .entrypoint()
                .content
                .sha256
                .clone()
                .try_into()
                .unwrap(),
            signature_verified: true,
            state: OperationState::ObservedComplete,
            migration_required: false,
        },
        stage,
    };
    run_write(store, WriteOptions::fixture(), move |tx| {
        let now = tx.now_ms();
        let repo = tx.updates()?;
        let mut state = repo.update_state()?;
        assert!(state.approval.is_none());
        state.generation += 1;
        state.update = Some(update);
        state.checked_at_ms = Some(now);
        repo.save_update_state(&state)
    })
    .unwrap();
}

#[test]
fn qualification_seeds_approved_case_and_ordinary_local_model() {
    let _serial = common::native_runtime_case();
    let root = common::Root::new("approved-stage-probe");
    let engine = Engine::start(config(&root.0)).unwrap();
    let scripted = std::env::var("DEVWORKS_STAGE_RUBRIC_ENDPOINT").ok();
    assert!(
        !seed_suite_and_model(
            &engine,
            scripted.as_deref().unwrap_or("http://127.0.0.1:9/v1"),
            scripted.is_some(),
        )
        .is_empty()
    );
    assert!(engine.shutdown().is_some());
}

#[test]
#[ignore = "exports release metadata from the source checkout for offline test signing"]
fn export_signed_build_release_metadata() {
    let path = std::env::var_os("DEVWORKS_STAGE_METADATA").unwrap();
    fs::write(
        path,
        serde_json::to_vec(&devworks_desktop::app_updates::release_evidence()).unwrap(),
    )
    .unwrap();
}

#[test]
#[ignore = "seeds a disposable profile for the signed native rollback"]
fn seed_signed_rollback() {
    use devworks_core::{
        ports::storage::{ConfigScope, NewEvent},
        protocol::{EventId, records::NotificationLink},
        services::{
            evals::monitor::{Adoption, RollbackProposal, rollback_proposal},
            notifications::{self, NotificationDraft},
        },
    };

    let root = std::path::PathBuf::from(std::env::var_os("DEVWORKS_STAGE_SETUP").unwrap());
    let current = verified_stage(&root, "installed.json");
    let prior = verified_stage(&root, "selection.json");
    let engine = Engine::start(config(&root.join("profile"))).unwrap();
    let store = engine.host().runtime().store().as_ref();
    let rollback_id = run_write(store, WriteOptions::fixture(), move |tx| {
        let now = tx.now_ms();
        let owner = tx.store().host_actor.clone();
        let adoption_id = EventId(Id::new("disposable-build-adoption").unwrap());
        let regression_id = EventId(Id::new("disposable-build-regression").unwrap());

        // The two releases are signed and verified above. Start with the same retained custody an
        // earlier install writes, then exercise the ordinary notification and installer endpoints.
        let repo = tx.updates()?;
        let mut state = repo.update_state()?;
        assert!(state.approval.is_none());
        state.checked_at_ms = Some(now);
        state.update = None;
        state.installed_stage = Some(current.clone());
        state.previous_stage = Some(prior.clone());
        repo.save_update_state(&state)?;

        let subject = json!({
            "subject": {"kind": "Build", "name": "DevWorks"},
            "sourceId": "devworks-app",
            "baseline": {"revision": "1", "content": prior.manifest.entrypoint().content.sha256},
            "candidate": {"revision": "1", "content": current.manifest.entrypoint().content.sha256},
        });
        tx.history().append(NewEvent {
            id: adoption_id.clone(),
            actor: owner.clone(),
            project_id: None,
            root_id: None,
            operation_id: None,
            aggregate_kind: "eval_adoption".into(),
            aggregate_id: "devworks-app".into(),
            aggregate_revision: 1,
            kind: "EvalSubjectAdopted".into(),
            payload: json!({"scope": ConfigScope::Workspace.key(), "subject": subject}),
        })?;
        let adoption = Adoption::from_event(tx.history().event(&adoption_id)?.unwrap())?.unwrap();
        let rollback = rollback_proposal(tx, &adoption)?;
        let RollbackProposal::Review {
            operation,
            arguments,
        } = &rollback
        else {
            panic!("Expected a signed rollback review: {rollback:?}");
        };
        assert_eq!(operation, "workspace.approve_install");
        let rollback_id = arguments["updateId"].as_str().unwrap().to_owned();
        tx.history().append(NewEvent {
            id: regression_id.clone(),
            actor: owner,
            project_id: None,
            root_id: None,
            operation_id: None,
            aggregate_kind: "eval_regression".into(),
            aggregate_id: "devworks-app".into(),
            aggregate_revision: 1,
            kind: "EvalRegressionObserved".into(),
            payload: json!({
                "adoption": adoption_id,
                "comparison": {"definition": {"subject": subject}},
                "rollback": rollback,
            }),
        })?;
        notifications::publish(
            tx,
            &NotificationDraft {
                source: format!("eval-regression-{}", regression_id.0.as_str()),
                category: notifications::FAILURE.into(),
                decision_id: None,
                project_id: None,
                root_id: None,
                title: "Evaluation regression in DevWorks".into(),
                body: "Review the signed predecessor in this disposable profile.".into(),
                links: vec![NotificationLink {
                    kind: BoundedText("HistoryEvent".into()),
                    target_id: Some(regression_id.0),
                    artifact: None,
                    url: None,
                    project_id: None,
                }],
                requires_input: true,
                priority: 1,
            },
        )?;
        Ok(rollback_id)
    })
    .unwrap();
    fs::write(root.join("rollback-update-id"), rollback_id).unwrap();
    let backend = engine.backend();
    let project = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Project created after adoption", "", &[]),
    ))
    .unwrap();
    fs::write(root.join("preserved-project-id"), project.id.0.as_str()).unwrap();
    drop(backend);
    assert!(engine.shutdown().is_some());
}
