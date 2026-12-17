use super::*;
use devworks_adapters::local_inference::{
    catalog::{Backend, Build, Model, RUNTIME_COMMIT, RUNTIME_TAG, official_snapshots},
    generation::Runtime,
    snapshots::{SnapshotManager, memory_capacity},
};
use devworks_core::providers::local;
use std::path::PathBuf;

pub(super) async fn install(f: &Fx) -> (Id, Arc<dyn local::Runtime>, Value) {
    let build = match std::env::var("DEVWORKS_DW669_BUILD") {
        Ok(value) if value == "bf16" => Build::Bf16,
        Ok(value) if value == "q8" => Build::Q8,
        Err(std::env::VarError::NotPresent) => Build::Bf16,
        value => panic!("DEVWORKS_DW669_BUILD must be bf16 or q8, got {value:?}"),
    };
    let backend = Backend::Mlx;
    let snapshot = official_snapshots(backend)
        .expect("official snapshot catalog")
        .iter()
        .find(|snapshot| snapshot.model == Model::Qwen4 && snapshot.build == build)
        .expect("official Qwen 4 snapshot");
    let supplied_path = PathBuf::from(
        std::env::var_os("DEVWORKS_DW669_SNAPSHOT").expect("set DEVWORKS_DW669_SNAPSHOT"),
    );
    assert!(
        supplied_path.is_absolute(),
        "DEVWORKS_DW669_SNAPSHOT must be an absolute path"
    );
    let path = supplied_path
        .canonicalize()
        .expect("prepared snapshot must exist");
    let data_root = path
        .parent()
        .and_then(|root| root.parent())
        .expect("snapshot must be below a model-snapshots directory");
    let manager = Arc::new(
        SnapshotManager::new(data_root, f.store.clone(), backend).expect("snapshot manager"),
    );
    let identity = snapshot.identity.as_str();
    assert_eq!(
        path,
        manager.directory().join(identity),
        "DEVWORKS_DW669_SNAPSHOT must name model-snapshots/{identity}"
    );

    let verification = manager.clone();
    let memory = tokio::task::spawn_blocking(move || {
        eprintln!(
            "Verifying {} files ({} bytes) for the official {} snapshot {identity}",
            snapshot.files.len(),
            snapshot.installed_bytes(),
            snapshot.build.as_str(),
        );
        verification
            .register_prepared_test_snapshot(identity, &Cancellation::new())
            .expect("prepared snapshot must match every official file length and SHA-256");
        memory_capacity()
    })
    .await
    .expect("snapshot verifier finished");

    let model = id(identity);
    let model_id = model.clone();
    f.tx(move |_, tx| {
        if let Some(mut fixture) = tx.router().connection(&id("watch-connection"))? {
            let revision = fixture.revision;
            fixture.revision += 1;
            fixture.enabled = false;
            tx.router().put_connection(&fixture, Some(revision))?;
        }
        let route = tx
            .router()
            .route_model(&model_id)?
            .expect("SQLite projected the verified snapshot into the router");
        assert!(route.enabled, "the verified snapshot is routable");
        assert_eq!(route.endpoint_profile, "EmbeddedLocal");
        assert_eq!(route.upstream_model_id, identity);
        Ok(())
    });
    let evidence = json!({
        "model": snapshot.publisher_source.repository,
        "publisherRevision": snapshot.publisher_source.revision,
        "artifactRepository": snapshot.artifact.repository,
        "artifactRevision": snapshot.artifact.revision,
        "snapshotIdentity": identity,
        "modelManifestSha256": snapshot.model.manifest().sha256,
        "snapshotFileCount": snapshot.files.len(),
        "snapshotBytesVerified": snapshot.installed_bytes(),
        "endpointProfile": "EmbeddedLocal",
        "backend": backend.as_str(),
        "build": build.as_str(),
        "runtimeTag": RUNTIME_TAG,
        "runtimeCommit": RUNTIME_COMMIT,
        "availableHostBytesAtRegistration": memory.host_bytes,
        "qualifiedLoadFloorHostBytes": snapshot.estimated_load_floor.host_bytes,
    });
    (model, Arc::new(Runtime::new(manager)), evidence)
}
