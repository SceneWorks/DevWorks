//! Local-only signed staging fixture for the native two-executable acceptance job.
//! The production release reader reopens and verifies the signed archive under its
//! private content-addressed directory. No discovery, installation or network is used.
use super::*;
use devworks_core::{
    ports::update::*,
    protocol::{
        OperationState,
        records::{UpdateChannel, UpdateRecord},
        support::BoundedText,
    },
    services::update::{BuildEvaluationCandidate, UpdateService},
};
use ed25519_dalek::{Signer, SigningKey};

pub(super) fn select(
    f: &Fx,
    workspace: &InvocationContext,
    candidate: &[u8],
    pair: &devworks_engine::trials::build::ReleasePair,
    proposal: &Id,
    next_migration: bool,
) -> (UpdateService, BuildEvaluationCandidate) {
    let key = SigningKey::from_bytes(&[23; 32]);
    let target = devworks_adapters::packages::host_target_triple();
    let owner = if cfg!(target_os = "macos") {
        InstallOwner::MacApplication
    } else if cfg!(windows) {
        InstallOwner::WindowsPerUser
    } else {
        InstallOwner::LinuxStandalone
    };
    let digest = FileDigest {
        bytes: candidate.len() as u64,
        sha256: devworks_core::fingerprint::sha256_hex(candidate),
    };
    let migrations = vec![MigrationWitness {
        version: 1,
        checksum: "1".repeat(64),
        minimum_reader: 1,
        minimum_writer: 1,
    }];
    let mut manifest = ReleaseManifest {
        format: 1,
        product: "SceneWorks/DevWorks".into(),
        release_id: 1,
        tag: "v1.0.1".into(),
        build: pair.candidate.source_commit.clone(),
        target: target.clone(),
        owner,
        archive: digest.clone(),
        archive_asset: asset_name(&target, "bundle"),
        help_digest: "1".repeat(64),
        migrations: migrations.clone(),
        files: vec![ReleaseFile {
            path: owner.entrypoint().into(),
            content: digest,
            executable: true,
        }],
        destructive_migration: false,
        human_author: None,
    };
    if next_migration {
        manifest.migrations.push(MigrationWitness {
            version: 2,
            checksum: "2".repeat(64),
            minimum_reader: 1,
            minimum_writer: 2,
        });
    }
    let bytes = serde_json::to_vec(&manifest).unwrap();
    let stage = StagedRelease {
        manifest,
        manifest_digest: devworks_core::fingerprint::sha256_hex(&bytes),
    };
    let directory =
        f.h.root
            .join("app-update-stages")
            .join(&stage.manifest_digest);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("manifest.json"), &bytes).unwrap();
    std::fs::write(directory.join("manifest.sig"), key.sign(&bytes).to_bytes()).unwrap();
    std::fs::write(directory.join("app.bundle"), candidate).unwrap();
    let source = Arc::new(devworks_adapters::app_updates::NativeReleaseSource::new(
        f.h.root.clone(),
        vec![key.verifying_key()],
    ));
    let service = UpdateService::new(
        f.store.clone(),
        source,
        RunningApplication {
            version: "1.0.0".parse().unwrap(),
            build: pair.baseline.source_commit.clone(),
            target,
            migrations,
            installed_binary_digest: Some(pair.baseline.revision.content.as_str().into()),
        },
        f.h.clock(),
    );
    service.bind_profile().unwrap();
    let selected = DownloadedUpdate {
        proposal_id: proposal.clone(),
        stage,
        record: UpdateRecord {
            id: id("update"),
            revision: Revision::new(1).unwrap(),
            version: BoundedText("1.0.1".into()),
            channel: UpdateChannel::Stable,
            digest: pair.candidate.revision.content.clone(),
            signature_verified: true,
            state: OperationState::ObservedComplete,
            migration_required: false,
        },
    };
    write(&*f.store, move |tx| {
        let now = tx.now_ms();
        let repo = tx.updates()?;
        let mut state = repo.update_state()?;
        state.generation += 1;
        state.update = Some(selected);
        state.checked_at_ms = Some(now);
        repo.save_update_state(&state)
    })
    .unwrap();
    let selection = service.evaluation_candidate(workspace, proposal).unwrap();
    (service, selection)
}
