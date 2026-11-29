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

/// Persist a fully parsed, versioned suite and its exact resources as the test's
/// already-approved measurement. The trial cannot select alternative subjects or cases.
pub(super) fn approved_suite(
    f: &Fx,
    subject: devworks_core::protocol::records::EvalSubjectRef,
    case: &devworks_engine::trials::FrozenTrial,
    share_with_build_workers: bool,
    publish: impl Fn(&[u8]) -> ArtifactRef,
) -> devworks_core::services::evals::measurement::ResolvedSuite {
    use devworks_core::protocol::support::Probability;
    use devworks_core::services::{
        evals::{comparison::*, measurement},
        instructions::suite,
    };
    let c = id("completion");
    let definition=suite::Definition{measures:vec![subject],checks:vec![serde_json::from_value(json!({"id":"completion","ruleRef":"development fixture","measurement":"Proxy","predicate":{"kind":"TranscriptContains","entryKind":"UserMessage","text":"public"}})).unwrap()]};
    let path = "cases/disposable.json";
    let criteria = measurement::SuiteCriteria {
        target_metric: c.clone(),
        metrics: vec![MetricDefinition {
            check_id: c,
            source: MetricSource::RecordedCheck,
            direction: MetricDirection::HigherIsBetter,
            method: MetricMethod::DifferenceInMeanRunPassRates,
            uncertainty: UncertaintyMethod::Hoeffding,
            confidence: Probability::new(0.95).unwrap(),
            minimum_effect: Probability::new(0.1).unwrap(),
            minimum_sample: 2,
            minimum_coverage: Probability::new(1.).unwrap(),
            provisional: false,
            require_held_out_cases: false,
        }],
        case_projects: [(
            path.into(),
            measurement::SuiteCaseProject {
                share_with_build_workers,
                project: devworks_core::protocol::ProjectId(id("held-out-origin")),
                case_identity: case.case_identity(),
                snapshot: Some(case.identity().to_owned().try_into().unwrap()),
                fixture: Some(case.fixture_digest()),
                check_id: Some(id("completion")),
                scorer_digest: Some(case.measurement_digest(&id("completion"))),
            },
        )]
        .into(),
    };
    let docs = "# Build evaluation\n## What it measures\nA disposable task.\n## Graders\n### completion\nChecks: final response.\nCannot check: broader performance.\n## How to run\nRun both arms.\n## Reading results\nCompare the receipts.\n";
    let files = [
        ("suite.json", suite::definition_bytes(&definition)),
        ("comparison.json", serde_json::to_vec(&criteria).unwrap()),
        (path, serde_json::to_vec(case.private_snapshot()).unwrap()),
    ];
    let borrowed: Vec<_> = files
        .iter()
        .map(|(name, data)| (*name, data.as_slice()))
        .collect();
    let parsed = suite::parse(docs, &borrowed).unwrap();
    let source = publish(docs.as_bytes());
    let mut resources = vec![];
    let mut digests = vec![];
    for (path, data) in files {
        let reference = publish(&data);
        digests.push((path.into(), reference.sha256.as_str().into(), false));
        resources.push(json!({"path":path,"artifact":reference,"sha256":reference.sha256,"byteCount":data.len(),"executable":false}));
    }
    let digest = suite::revision_digest(docs.as_bytes(), &digests);
    let (item, revision) = write(&*f.store, move |tx| {
        let mut item = StoredInstructionItem {
            id: id("development-suite"),
            kind: InstructionKind::Suite,
            name: "Development evaluation".into(),
            scope: ConfigScope::Workspace,
            origin: InstructionOrigin::Harness,
            root_path: Some("evals".into()),
            source_path: Some("evals/development".into()),
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: true,
            version: 1,
            created_at_ms: 0,
            updated_at_ms: 0,
            confined_project: None,
        };
        tx.instructions().insert_instruction_item(&item)?;
        let revision = StoredInstructionRevision {
            instruction_id: item.id.clone(),
            revision: 1,
            content: json!(source),
            content_digest: digest,
            state: InstructionRevisionState::Approved,
            author: tx.store().host_actor.clone(),
            origin: json!({"suite":parsed}),
            resources: json!(resources),
            applicability: vec![],
            approval_id: None,
            created_at_ms: 0,
            decided_at_ms: Some(0),
            confined_project: None,
        };
        tx.instructions().insert_instruction_revision(&revision)?;
        item.active_revision = Some(1);
        item.latest_revision = 1;
        item.version = 2;
        tx.instructions().update_instruction_item(&item)?;
        Ok((item, revision))
    })
    .unwrap();
    measurement::resolve(&item, &revision).unwrap().unwrap()
}
