use std::fs;
use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;

use devworks_core::context::HostIngress;
use devworks_core::protocol::{ActorId, Counter, Id, Revision};
use devworks_test_support::{T0, TestClock, TestIds};

use super::*;
use crate::local_inference::catalog::{SnapshotFile, snapshot_fixture};
use crate::storage::sqlite::{SqliteConfig, SqliteStore};

const CONFIG: &str = "config.json";
const WEIGHTS: &str = "weights/model.safetensors";

fn fixture(path: &Path) -> (SnapshotManager, InvocationContext) {
    static BOOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ids = Arc::new(TestIds::new());
    ids.set(BOOTS.fetch_add(1, Ordering::Relaxed) * 1_000);
    let store: Arc<dyn ApplicationStore> = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            path.to_owned(),
            Arc::new(TestClock::new(T0)),
            ids,
            ActorId(Id::new("host").unwrap()),
        ))
        .unwrap(),
    );
    let actor = ActorId(Id::new("owner").unwrap());
    let durable_actor = actor.clone();
    run_write(&*store, WriteOptions::recovery(), move |tx| {
        tx.actors()
            .register(&durable_actor, PrincipalKind::Human, "Owner")
    })
    .unwrap();
    let context = HostIngress::new(&*store).context(
        actor,
        PrincipalKind::Human,
        Id::new("invocation").unwrap(),
        Id::new("desktop-ui").unwrap(),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let mut manager = SnapshotManager::new(path, store, Backend::Mlx).unwrap();
    manager.catalog = Box::leak(vec![snapshot_fixture()].into_boxed_slice());
    (manager, context)
}

fn content(path: &str) -> &'static [u8] {
    match path {
        CONFIG => b"{}",
        WEIGHTS => b"fixture",
        _ => panic!("unexpected fixture file"),
    }
}

fn populate(dir: &Path) {
    fs::create_dir_all(dir.join("weights")).unwrap();
    fs::write(dir.join(CONFIG), content(CONFIG)).unwrap();
    fs::write(dir.join(WEIGHTS), content(WEIGHTS)).unwrap();
}

struct FixtureDownload {
    corrupt: bool,
    calls: Arc<AtomicUsize>,
    gate: Option<(mpsc::SyncSender<()>, Mutex<mpsc::Receiver<()>>)>,
}

impl Download for FixtureDownload {
    fn open(
        &self,
        _: &Snapshot,
        file: &SnapshotFile,
        _: &[Cancellation],
    ) -> Result<Box<dyn Read + Send>, SnapshotError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if let Some((notify, resume)) = &self.gate
            && file.install_path == CONFIG
        {
            notify.send(()).unwrap();
            resume.lock().unwrap().recv().unwrap();
        }
        let bytes = if self.corrupt && file.install_path == WEIGHTS {
            &b"fixtur"[..]
        } else {
            content(&file.install_path)
        };
        Ok(Box::new(Cursor::new(bytes)))
    }
}

#[test]
fn partial_failed_then_retry_download_only_publishes_exact_files_once() {
    let root = tempfile::tempdir().unwrap();
    let (mut manager, owner) = fixture(root.path());
    let calls = Arc::new(AtomicUsize::new(0));
    let id = manager.catalog[0].identity.as_str();
    let cancel = Cancellation::new();
    manager.download = Box::new(FixtureDownload {
        corrupt: true,
        calls: calls.clone(),
        gate: None,
    });
    assert!(matches!(
        manager.acquire(&owner, id, Acquisition::Download, &cancel, &mut |_| {}),
        Err(SnapshotError::Invalid(_))
    ));
    assert!(!manager.directory().join(id).exists());
    manager.check(id, &cancel).unwrap();
    assert_eq!(manager.registered().unwrap()[0].status, Status::Missing);
    manager.download = Box::new(FixtureDownload {
        corrupt: false,
        calls: calls.clone(),
        gate: None,
    });
    manager
        .acquire(&owner, id, Acquisition::Download, &cancel, &mut |_| {})
        .unwrap();
    manager
        .acquire(&owner, id, Acquisition::Download, &cancel, &mut |_| {})
        .unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 4);
    assert_eq!(manager.records().unwrap().len(), 1);
    let resolved = manager.resolve(id, &cancel).unwrap();
    assert_eq!(
        fs::read(resolved.path.join(WEIGHTS)).unwrap(),
        content(WEIGHTS)
    );
}

#[test]
fn concurrent_canceled_acquisition_never_publishes_ready_and_retry_succeeds() {
    let root = tempfile::tempdir().unwrap();
    let (mut manager, owner) = fixture(root.path());
    let (started, wait) = mpsc::sync_channel(0);
    let (release, gate) = mpsc::sync_channel(0);
    manager.download = Box::new(FixtureDownload {
        corrupt: false,
        calls: Arc::new(AtomicUsize::new(0)),
        gate: Some((started, Mutex::new(gate))),
    });
    let id = manager.catalog[0].identity.as_str();
    let cancellation = Cancellation::new();
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            manager.acquire(
                &owner,
                id,
                Acquisition::Download,
                &cancellation,
                &mut |_| {},
            )
        });
        wait.recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert!(matches!(
            manager.acquire(
                &owner,
                id,
                Acquisition::Download,
                &Cancellation::new(),
                &mut |_| {}
            ),
            Err(SnapshotError::Busy)
        ));
        cancellation.cancel();
        release.send(()).unwrap();
        assert!(matches!(
            task.join().unwrap(),
            Err(SnapshotError::Cancelled)
        ));
    });
    assert!(!manager.directory().join(id).exists());
    let import = tempfile::tempdir().unwrap();
    populate(import.path());
    manager
        .acquire(
            &owner,
            id,
            Acquisition::Import(import.path().to_owned()),
            &Cancellation::new(),
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(manager.registered().unwrap()[0].status, Status::Ready);
}

#[test]
fn import_survives_restart_and_fixed_identity_recovers_rename_before_commit() {
    let root = tempfile::tempdir().unwrap();
    let import = tempfile::tempdir().unwrap();
    populate(import.path());
    let (manager, owner) = fixture(root.path());
    let snapshot = &manager.catalog[0];
    let id = snapshot.identity.as_str();
    let cancel = Cancellation::new();
    manager
        .acquire(
            &owner,
            id,
            Acquisition::Import(import.path().to_owned()),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
    let published = manager.resolve(id, &cancel).unwrap().path;
    let mut intent = manager.record(id).unwrap().unwrap();
    // The directory is durable but SQLite still has the state recorded before publication.
    intent.state = LocalSnapshotState::Missing;
    manager.save(intent, None).unwrap();
    fs::create_dir(manager.directory().join(".incoming-abandoned")).unwrap();
    drop(manager);
    drop(import);

    let (manager, owner) = fixture(root.path());
    assert_eq!(manager.registered().unwrap()[0].status, Status::Missing);
    manager.check(id, &cancel).unwrap();
    assert_eq!(manager.registered().unwrap()[0].status, Status::Ready);
    assert!(!manager.directory().join(".incoming-abandoned").exists());
    assert_eq!(manager.resolve(id, &cancel).unwrap().path, published);

    manager.set_enabled(&owner, id, false).unwrap();
    assert!(matches!(
        manager.resolve(id, &cancel),
        Err(SnapshotError::Unavailable)
    ));
    fs::write(published.join(WEIGHTS), b"invalid").unwrap();
    manager.check(id, &cancel).unwrap();
    let disabled = &manager.registered().unwrap()[0];
    assert_eq!(disabled.status, Status::Disabled);
    assert_eq!(disabled.observed, Some(LocalSnapshotState::Invalid));

    let repair = tempfile::tempdir().unwrap();
    populate(repair.path());
    manager
        .acquire(
            &owner,
            id,
            Acquisition::Import(repair.path().to_owned()),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(manager.registered().unwrap()[0].status, Status::Disabled);
    manager.set_enabled(&owner, id, true).unwrap();
    assert_eq!(
        manager
            .resolve(id, &cancel)
            .unwrap()
            .snapshot
            .identity
            .as_str(),
        id
    );

    fs::remove_file(published.join(WEIGHTS)).unwrap();
    // Opening Settings reads the last committed status without reading these files.
    assert_eq!(manager.registered().unwrap()[0].status, Status::Ready);
    assert!(matches!(
        manager.resolve(id, &cancel),
        Err(SnapshotError::Unavailable)
    ));
    assert_eq!(manager.registered().unwrap()[0].status, Status::Missing);

    let mut substitute = manager.record(id).unwrap().unwrap();
    substitute.pin["manifestSha256"] = json!("f".repeat(64));
    assert!(manager.save(substitute, None).is_err());
}

#[cfg(unix)]
#[test]
fn imports_pinned_cache_symlinks_but_refuses_unconfined_or_plain_folder_links() {
    use std::os::unix::fs::symlink;

    let root = tempfile::tempdir().unwrap();
    let input = tempfile::tempdir().unwrap();
    let (manager, owner) = fixture(root.path());
    let snapshot = &manager.catalog[0];
    let id = snapshot.identity.as_str();
    let cache = input.path().join(format!(
        "models--{}",
        snapshot.artifact.repository.replace('/', "--")
    ));
    let blobs = cache.join("blobs");
    let selected = cache
        .join("snapshots")
        .join(&snapshot.artifact.revision)
        .join("q4");
    fs::create_dir_all(&blobs).unwrap();
    fs::create_dir_all(selected.join("weights")).unwrap();
    fs::write(selected.join(CONFIG), content(CONFIG)).unwrap();
    let name = "a".repeat(64);
    fs::write(blobs.join(&name), content(WEIGHTS)).unwrap();
    let link = selected.join(WEIGHTS);
    symlink(blobs.join(&name), &link).unwrap();
    assert!(
        manager
            .acquire(
                &owner,
                id,
                Acquisition::Import(selected.clone()),
                &Cancellation::new(),
                &mut |_| {}
            )
            .is_err()
    );
    fs::remove_file(&link).unwrap();
    symlink(format!("../../../../blobs/{name}"), &link).unwrap();
    manager
        .acquire(
            &owner,
            id,
            Acquisition::Import(selected),
            &Cancellation::new(),
            &mut |_| {},
        )
        .unwrap();

    let resolved = manager.resolve(id, &Cancellation::new()).unwrap();
    assert!(
        fs::symlink_metadata(resolved.path.join(WEIGHTS))
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(
        fs::read(resolved.path.join(WEIGHTS)).unwrap(),
        content(WEIGHTS)
    );
}

#[test]
fn non_desktop_human_cannot_start_acquisition() {
    let root = tempfile::tempdir().unwrap();
    let (manager, owner) = fixture(root.path());
    let context = HostIngress::new(&*manager.store).context(
        owner.principal().clone(),
        PrincipalKind::Human,
        Id::new("invocation").unwrap(),
        Id::new("extension-host").unwrap(),
        owner.restore_epoch().clone(),
        Revision::new(1).unwrap(),
    );
    assert!(matches!(
        manager.acquire(
            &context,
            manager.catalog[0].identity.as_str(),
            Acquisition::Download,
            &Cancellation::new(),
            &mut |_| {},
        ),
        Err(SnapshotError::Owner)
    ));
    assert!(manager.records().unwrap().is_empty());
    assert!(!manager.directory().exists());
}

#[test]
fn mutable_capability_qualification_refreshes_without_changing_the_exact_pin() {
    let root = tempfile::tempdir().unwrap();
    let origin = tempfile::tempdir().unwrap();
    populate(origin.path());
    let (mut manager, owner) = fixture(root.path());
    let id = manager.catalog[0].identity.as_str();
    let cancel = Cancellation::new();
    let import = Acquisition::Import(origin.path().to_owned());

    manager
        .acquire(&owner, id, import.clone(), &cancel, &mut |_| {})
        .unwrap();
    let stored = manager.record(id).unwrap().unwrap();
    let mut refreshed = manager.catalog[0].clone();
    refreshed.capabilities.thinking_can_be_disabled = false;
    manager.catalog = Box::leak(vec![refreshed.clone()].into_boxed_slice());
    let resolved = manager.resolve(id, &cancel).unwrap();
    assert!(!resolved.snapshot.capabilities.thinking_can_be_disabled);
    assert_eq!(
        manager.record(id).unwrap().unwrap().capabilities["thinkingCanBeDisabled"],
        false
    );

    fs::remove_file(resolved.path.join(WEIGHTS)).unwrap();
    refreshed.capabilities.tools = false;
    manager.catalog = Box::leak(vec![refreshed].into_boxed_slice());
    manager
        .acquire(&owner, id, import, &cancel, &mut |_| {})
        .unwrap();
    let ready = manager.resolve(id, &cancel).unwrap();
    assert_eq!(ready.snapshot.identity.as_str(), id);
    assert!(!ready.snapshot.capabilities.tools);
    assert_eq!(manager.records().unwrap().len(), 1);
    let saved = manager.record(id).unwrap().unwrap();
    assert_eq!(saved.pin, stored.pin);
    assert_eq!(saved.capabilities["tools"], false);
}

#[test]
fn unreadable_observations_mark_only_the_exact_durable_publication_missing() {
    let root = tempfile::tempdir().unwrap();
    let import = tempfile::tempdir().unwrap();
    populate(import.path());
    let (manager, owner) = fixture(root.path());
    let identity = manager.catalog[0].identity.as_str();
    let cancel = Cancellation::new();
    let install = || {
        manager
            .acquire(
                &owner,
                identity,
                Acquisition::Import(import.path().to_owned()),
                &cancel,
                &mut |_| {},
            )
            .unwrap();
    };
    install();
    let original = manager.resolve(identity, &cancel).unwrap();
    fs::remove_file(original.path.join(WEIGHTS)).unwrap();
    manager
        .mark_unreadable(identity, original.publication)
        .unwrap();
    assert_eq!(manager.registered().unwrap()[0].status, Status::Missing);
    assert!(manager.ready_publication(identity).is_err());

    install();
    let repaired = manager.resolve(identity, &cancel).unwrap();
    assert!(repaired.publication > original.publication);
    manager
        .mark_unreadable(identity, original.publication)
        .unwrap();
    let reopened = SnapshotManager {
        store: manager.store.clone(),
        root: manager.root.clone(),
        backend: manager.backend,
        work: Mutex::new(()),
        stopping: Cancellation::new(),
        download: Box::new(HubDownload::default()),
        catalog: manager.catalog,
    };
    assert_eq!(reopened.registered().unwrap()[0].status, Status::Ready);
    assert_eq!(
        reopened.ready_publication(identity).unwrap(),
        repaired.publication
    );
}

#[cfg(all(
    feature = "local-inference",
    any(
        all(target_os = "macos", target_arch = "aarch64"),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc")
    )
))]
#[test]
fn typed_native_unreadable_errors_publish_missing_without_leaking_native_paths() {
    use crate::local_inference::{generation, runtime::core_llm};
    let root = tempfile::tempdir().unwrap();
    let import = tempfile::tempdir().unwrap();
    populate(import.path());
    let (manager, owner) = fixture(root.path());
    let identity = manager.catalog[0].identity.as_str();
    let cancel = Cancellation::new();
    manager
        .acquire(
            &owner,
            identity,
            Acquisition::Import(import.path().to_owned()),
            &cancel,
            &mut |_| {},
        )
        .unwrap();
    let resolved = manager.resolve(identity, &cancel).unwrap();
    let outside = root.path().join("another-file");
    generation::snapshot_runtime_fault(
        &manager,
        identity,
        resolved.publication,
        core_llm::Error::FileUnreadable(core_llm::FileUnreadable::removed(&outside)),
    );
    assert_eq!(manager.registered().unwrap()[0].status, Status::Ready);
    for failed_retirement in [false, true] {
        manager
            .acquire(
                &owner,
                identity,
                Acquisition::Import(import.path().to_owned()),
                &cancel,
                &mut |_| {},
            )
            .unwrap();
        let resolved = manager.resolve(identity, &cancel).unwrap();
        let path = resolved.path.join(WEIGHTS);
        fs::remove_file(&path).unwrap();
        let file = core_llm::Error::FileUnreadable(core_llm::FileUnreadable::removed(&path));
        let error = if failed_retirement {
            core_llm::Error::backend(core_llm::LoadRetirementFailed {
                load: file,
                synchronization: core_llm::Error::Msg("fixture synchronization failed".into()),
            })
        } else {
            file
        };
        let fault =
            generation::snapshot_runtime_fault(&manager, identity, resolved.publication, error);
        if failed_retirement {
            assert_eq!(fault.code, "LocalSynchronizationFailed");
            assert!(fault.detail.contains("LocalSnapshotUnreadable"));
            assert!(fault.detail.contains("fixture synchronization failed"));
        } else {
            assert_eq!(fault.code, "LocalSnapshotUnreadable");
        }
        assert!(
            fault
                .detail
                .contains("A registered snapshot file became unreadable.")
        );
        assert!(!fault.detail.contains(path.to_str().unwrap()));
        assert_eq!(manager.registered().unwrap()[0].status, Status::Missing);
    }
}
