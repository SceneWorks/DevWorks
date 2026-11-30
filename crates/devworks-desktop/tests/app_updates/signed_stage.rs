//! Seed a fresh qualification profile. The separately launched installed desktop owns
//! evaluation and review. This process never acts as an installed application.
#[path = "../../../devworks-engine/tests/common/build_suite.rs"]
mod build_suite;
use super::common;

use common::config;
use devworks_core::{
    ports::{
        storage::{ArtifactScope, WriteOptions, run_write},
        update::{DownloadedUpdate, ReleaseSource, StagedRelease},
    },
    protocol::{
        Id, OperationState, Revision,
        records::{EvalSubjectKind, EvalSubjectRef, UpdateChannel, UpdateRecord},
        support::BoundedText,
    },
    services::artifacts::evidence::Evidence,
};
use devworks_desktop::{host::Engine, ops};
use serde_json::json;
use std::fs;

fn seed_suite_and_model(engine: &Engine, endpoint: &str) -> String {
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
    let mut second = case.private_snapshot().clone();
    second.source = "devworks-public-filename-v2".into();
    second.task = "Report the name of the single file in this fixture.".into();
    *second.files.get_mut("example.txt").unwrap() = "A different public fixture.\n".into();
    let second = devworks_engine::trials::FrozenTrial::freeze(second).unwrap();
    build_suite::approved_suite(
        store,
        EvalSubjectRef {
            kind: EvalSubjectKind::Build,
            name: BoundedText("DevWorks".into()),
        },
        &[case, second],
        true,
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
    project.0.as_str().to_owned()
}

#[test]
#[ignore = "used only by the signed desktop qualification driver with its temporary profile"]
fn seed_signed_desktop_stage() {
    let root = std::path::PathBuf::from(std::env::var_os("DEVWORKS_STAGE_SETUP").unwrap());
    let profile = root.join("profile");
    assert!(root.join("fixture-public.key").is_file());
    let stage: StagedRelease =
        serde_json::from_slice(&fs::read(root.join("selection.json")).unwrap()).unwrap();
    let key = ed25519_dalek::VerifyingKey::from_bytes(
        &fs::read(root.join("fixture-public.key"))
            .unwrap()
            .try_into()
            .unwrap(),
    )
    .unwrap();
    devworks_adapters::app_updates::NativeReleaseSource::new(profile.clone(), vec![key])
        .verify(&stage, &Default::default())
        .unwrap();
    let engine = Engine::start(config(&profile)).unwrap();
    let project_file = root.join("project-id");
    if !project_file.exists() {
        let port: u16 = fs::read_to_string(root.join("port"))
            .unwrap()
            .parse()
            .unwrap();
        let id = seed_suite_and_model(&engine, &format!("http://127.0.0.1:{port}/v1"));
        fs::write(project_file, id).unwrap();
    }
    select(&engine, stage);
    assert!(engine.shutdown().is_some());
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
    assert!(!seed_suite_and_model(&engine, "http://127.0.0.1:9/v1").is_empty());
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
