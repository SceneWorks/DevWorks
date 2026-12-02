//! The qualification runner builds this same test driver against both source commits.
//! Each native process boots the desktop composition and submits the normal session
//! command against the same disposable profile. No model or external connection is configured.
mod common;
#[path = "../src/running_image.rs"]
mod running_image;

use devworks_core::{
    ports::storage::{ReadOptions, read_snapshot},
    protocol::Id,
    services::evals::attribution,
};
use devworks_desktop::{VERSION, host::Engine, ops};
use std::path::PathBuf;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[test]
fn unsupported_kernel_image_is_explicitly_unknown() {
    assert!(running_image::open_image().is_none());
    assert!(running_image::digest().is_none());
}

#[test]
#[ignore = "requires the disposable two-build qualification profile"]
fn ordinary_session_records_the_effective_process_on_resume() {
    let root = PathBuf::from(std::env::var_os("DEVWORKS_TRIAL_SESSION_QUALIFICATION").unwrap());
    let marker = root.join("session.json");
    let prior: Option<serde_json::Value> = std::fs::read(&marker)
        .ok()
        .map(|b| serde_json::from_slice(&b).unwrap());
    let current = running_image::digest().expect("kernel-measured running executable");
    assert_eq!(
        current.as_str(),
        std::env::var("DEVWORKS_TRIAL_TEST_IMAGE_SHA256").unwrap()
    );
    let mut config = common::config(&root.join("profile"));
    config.running_image = Some(current.clone());
    let engine = Engine::start(config).unwrap();
    let backend = engine.backend();
    let store = engine.host().runtime().store();
    let (id, revision) = if let Some(old) = &prior {
        assert_eq!(old["version"], VERSION);
        assert_ne!(old["image"], current.as_str());
        let id = Id::new(old["session"].as_str().unwrap()).unwrap();
        let revision = read_snapshot(store.as_ref(), &ReadOptions::default(), |s| {
            Ok(s.sessions().session(&id)?.unwrap().revision)
        })
        .unwrap();
        (id, revision)
    } else {
        let session = ops::started(backend.command(
            "sessions.start",
            &ops::session_start(&*backend, "Disposable upgrade session"),
        ))
        .unwrap();
        (session.id, session.revision.get())
    };
    let text = if prior.is_some() {
        "After the upgrade"
    } else {
        "Before the upgrade"
    };
    ops::appended(backend.command(
        "sessions.append_message",
        &ops::append_message(&*backend, id.as_str(), revision, text, &[]),
    ))
    .unwrap();
    let images = read_snapshot(store.as_ref(), &ReadOptions::default(), |s| {
        s.sessions()
            .entries(&id, 0, 32)?
            .into_iter()
            .filter(|entry| entry.kind == "UserMessage")
            .map(|entry| attribution::running_image(s, &entry))
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap();
    let expected = prior
        .as_ref()
        .map(|old| old["image"].as_str().unwrap())
        .into_iter()
        .chain([current.as_str()])
        .collect::<Vec<_>>();
    assert_eq!(
        images
            .iter()
            .map(|d| d.as_ref().map(|d| d.as_str()))
            .collect::<Vec<_>>(),
        expected.iter().copied().map(Some).collect::<Vec<_>>()
    );
    drop(backend);
    engine.shutdown();
    if prior.is_none() {
        std::fs::write(
            marker,
            serde_json::to_vec(
                &serde_json::json!({"version":VERSION,"session":id,"image":current}),
            )
            .unwrap(),
        )
        .unwrap();
    }
    println!(
        "desktop {} ordinary session {} recorded {:?}",
        VERSION,
        id.as_str(),
        expected
    );
}
