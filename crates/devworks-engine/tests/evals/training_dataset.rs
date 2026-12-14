use super::*;
use devworks_adapters::storage::sqlite::DATABASE_FILE;
use devworks_core::authority::redact::Redactor;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::fingerprint::sha256_hex;
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::{EvalSubjectKind, EvalSubjectRef};
use devworks_core::protocol::support::BoundedText;
use devworks_core::protocol::{ActorId, ProjectId};
use devworks_core::services::evals::comparison::MeasurementRevision;
use devworks_core::services::evals::measurement::ResolvedSuite;
use devworks_core::services::evals::training_dataset::*;
use devworks_engine::evals::training_dataset::{
    EngineTrainingDatasetError, TrialCandidateSpec, candidate_from_frozen_trial,
};
use devworks_engine::trials::{FrozenTrial, Grade, Resource, TrialCase};
use devworks_test_support::seed;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

fn digest(label: &str) -> Digest {
    Digest::try_from(sha256_hex(label.as_bytes())).unwrap()
}

fn seed_projects(store: &dyn ApplicationStore) {
    seed::rows(
        store,
        &[
            seed::ProjectSeed::new("proj-owner")
                .name("Owner")
                .created_at(T0),
            seed::ProjectSeed::new("proj-train")
                .name("Train")
                .created_at(T0),
            seed::ProjectSeed::new("proj-dev")
                .name("Dev")
                .created_at(T0),
            seed::ProjectSeed::new("proj-sealed")
                .name("Sealed")
                .created_at(T0),
        ],
        &[],
    )
    .unwrap();
    // Seed an explicitly archived (denied) project to test real store-enforced project refusal.
    write(store, |tx| {
        tx.projects().insert_project(&StoredProject {
            id: ProjectId(id("proj-denied")),
            name: "Denied Archived Project".into(),
            description: "Archived project excluded from training".into(),
            lifecycle: ARCHIVED.into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: Some(T0),
            deleted_at_ms: None,
            archive_epoch: 1,
            archive_stop_pending: false,
        })
    })
    .unwrap();
}

fn workspace_human(store: &dyn ApplicationStore) -> InvocationContext {
    principal(store, "dataset-curator", PrincipalKind::Human)
}

fn resolved_suite() -> ResolvedSuite {
    let snapshot = suite();
    ResolvedSuite {
        measurement: MeasurementRevision {
            suite_id: snapshot.id.clone(),
            suite_revision: snapshot.revision.clone(),
            suite_content: digest("suite-content-v1"),
            cases: digest("suite-cases-v1"),
            fixtures: digest("suite-fixtures-v1"),
            grader: digest("suite-grader-v1"),
            judge: None,
            accepted_exceptions: digest("suite-exceptions-v1"),
            session_evaluator: digest("suite-session-eval-v1"),
            mcp_evaluator: None,
        },
        snapshot,
        metrics: vec![],
        target_metric: id("check"),
        measures: vec![EvalSubjectRef {
            kind: EvalSubjectKind::Skill,
            name: BoundedText("Coding skill".into()),
        }],
        case_projects: BTreeMap::new(),
        unknown_case_projects: 0,
    }
}

fn frozen_trial_case(name: &str, private_answer: &str) -> FrozenTrial {
    FrozenTrial::freeze(TrialCase {
        source: format!("captured snapshot {name}"),
        captured_at_ms: T0,
        task: format!("Implement deterministic parser fix for {name}"),
        files: BTreeMap::from([(
            "src/parser.rs".into(),
            format!("pub fn parse_{name}() -> i32 {{ 42 }}"),
        )]),
        source_files: BTreeMap::new(),
        new_paths: BTreeSet::new(),
        read_only: false,
        checks_pass: true,
        review_approved: true,
        grade: Grade {
            expected_answer: private_answer.to_owned(),
            accepted_answers: vec![],
            expected_files: BTreeMap::new(),
            require_delivery: false,
            private_resources: BTreeSet::from([Resource::File("private/answer.txt".into())]),
        },
    })
    .expect("valid trial case")
}

fn harness_identity() -> HarnessIdentity {
    HarnessIdentity {
        harness_id: id("devworks-native-harness"),
        harness_version: "2.0.0".into(),
        harness_digest: digest("harness-2.0.0"),
        role_id: id("engineer-role"),
        role_digest: digest("role-engineer-v3"),
        tool_schema_digest: digest("tools-schema-v9"),
        model_identity: Some(id("qwen-coder-32b")),
        environment_digest: Some(digest("env-darwin-arm64")),
    }
}

#[allow(clippy::too_many_arguments)]
fn trial_candidate(
    suite: &ResolvedSuite,
    split: DatasetSplit,
    case_name: &str,
    project_name: &str,
    lineage_name: &str,
    genealogy_name: &str,
    check_name: &str,
    private_answer: &str,
) -> DatasetCaseCandidate {
    let frozen = frozen_trial_case(case_name, private_answer);
    candidate_from_frozen_trial(
        suite,
        &frozen,
        None,
        TrialCandidateSpec {
            split,
            case_id: id(case_name),
            check_id: id(check_name),
            lineage: TaskLineage {
                project_id: ProjectId(id(project_name)),
                lineage_id: id(lineage_name),
                task_id: id(&format!("task-{case_name}")),
                root_task_id: id(&format!("root-{genealogy_name}")),
                parent_task_id: None,
                genealogy_group: id(genealogy_name),
                project_lineage_group: Some(id(&format!("plg-{genealogy_name}"))),
            },
            repository_id: id("repo-primary"),
            base_commit: "abcdef0123456789abcdef0123456789abcdef01".into(),
            work_state_digest: digest(&format!("work-state-{case_name}")),
            work_root_id: Some(id(&format!("root-work-{case_name}"))),
            harness: harness_identity(),
            permissions: DataPermissions::approved_local_training(),
            resolved_prompts: Some(json!({
                "system": "Follow repository conventions.",
                "user": format!("Complete task {case_name}")
            })),
            broker_output: Some(json!({"tool": "git.inspect", "clean": true})),
            sampled_tokens: Some(json!({"tokenIds": [10, 20, 30], "finishReason": "stop"})),
            rewards: Some(json!({"passed": true, "score": 1.0})),
            derived_artifacts: Some(json!({"summary": format!("clean patch for {case_name}")})),
        },
    )
    .expect("candidate projection")
}

fn read_all_sqlite_bytes(root: &std::path::Path) -> Vec<u8> {
    let mut bytes = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let path = root.join(format!("{DATABASE_FILE}{suffix}"));
        if let Ok(mut file_bytes) = std::fs::read(&path) {
            bytes.append(&mut file_bytes);
        }
    }
    bytes
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn dw473_ac1_end_to_end_deterministic_freeze_persistence_and_sealed_final_isolation() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));
        let sealed_private_answer = "SEALED_PRIVATE_ANSWER_CANARY_NEVER_EXPORT";

        let c_train = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "train_case_1",
            "proj-train",
            "lin-train-1",
            "gen-train",
            "check-train",
            "TRAIN_PRIVATE_ANSWER_ONLY_IN_GRADER_DIGEST",
        );
        let c_dev = trial_candidate(
            &suite,
            DatasetSplit::Development,
            "dev_case_1",
            "proj-dev",
            "lin-dev-1",
            "gen-dev",
            "check-dev",
            "DEV_PRIVATE_ANSWER_ONLY_IN_GRADER_DIGEST",
        );
        let c_sealed = trial_candidate(
            &suite,
            DatasetSplit::SealedFinal,
            "sealed_case_1",
            "proj-sealed",
            "lin-sealed-1",
            "gen-sealed",
            "check-sealed",
            sealed_private_answer,
        );

        let req_first = DatasetFreezeRequest {
            dataset_id: id("dw473-dataset-1"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: true,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: vec![c_train.clone(), c_dev.clone(), c_sealed.clone()],
        };
        let req_reordered = DatasetFreezeRequest {
            candidates: vec![c_sealed, c_dev, c_train],
            ..req_first.clone()
        };

        let frozen_1 = sup
            .freeze_training_dataset(&ctx, owner_project.clone(), req_first, Redactor::new())
            .await
            .expect("initial freeze succeeds");
        // Re-freezing identical approved cases in a different order is byte-identical & idempotent.
        let frozen_2 = sup
            .freeze_training_dataset(&ctx, owner_project.clone(), req_reordered, Redactor::new())
            .await
            .expect("idempotent deterministic rebuild succeeds");

        assert_eq!(frozen_1.manifest, frozen_2.manifest);
        assert_eq!(
            frozen_1.manifest.manifest_digest,
            frozen_2.manifest.manifest_digest
        );
        assert_eq!(
            frozen_1.manifest.canonical_json().unwrap(),
            frozen_2.manifest.canonical_json().unwrap()
        );

        // Reload persisted manifest and exportable splits from real SQLite store.
        let loaded_manifest = sup
            .load_training_dataset_manifest(&ctx, owner_project.clone(), id("dw473-dataset-1"))
            .await
            .expect("load manifest")
            .expect("manifest stored");
        assert_eq!(loaded_manifest, frozen_1.manifest);
        assert_eq!(loaded_manifest.splits.training.cases.len(), 1);
        assert_eq!(loaded_manifest.splits.development.cases.len(), 1);
        assert_eq!(loaded_manifest.splits.sealed_final.cases.len(), 1);
        assert!(loaded_manifest.splits.sealed_final.sealed);

        let loaded_train = sup
            .load_training_dataset_split(
                &ctx,
                owner_project.clone(),
                id("dw473-dataset-1"),
                DatasetSplit::Training,
            )
            .await
            .expect("load train split")
            .expect("train split stored");
        assert_eq!(loaded_train, frozen_1.training_export);

        let loaded_dev = sup
            .load_training_dataset_split(
                &ctx,
                owner_project.clone(),
                id("dw473-dataset-1"),
                DatasetSplit::Development,
            )
            .await
            .expect("load dev split")
            .expect("dev split stored");
        assert_eq!(loaded_dev, frozen_1.development_export);

        // Loading SealedFinal split export MUST be refused with ScopeDenied.
        let sealed_err = sup
            .load_training_dataset_split(
                &ctx,
                owner_project.clone(),
                id("dw473-dataset-1"),
                DatasetSplit::SealedFinal,
            )
            .await
            .expect_err("sealed_final split export must be denied");
        assert!(matches!(sealed_err, StorageError::ScopeDenied));

        // Private trial grade answers & sealed_final payloads NEVER enter SQLite storage or training exports.
        let raw_db = read_all_sqlite_bytes(&h.root);
        assert!(!contains_subslice(
            &raw_db,
            sealed_private_answer.as_bytes()
        ));
        assert!(!contains_subslice(
            &raw_db,
            b"TRAIN_PRIVATE_ANSWER_ONLY_IN_GRADER_DIGEST"
        ));
        assert!(!contains_subslice(
            &raw_db,
            b"Implement deterministic parser fix for sealed_case_1"
        ));
    });
}

#[test]
fn dw473_ac2_ac3_negative_fixture_denied_project_and_seeded_secret_never_enter_storage_or_export() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));

        let denied_project_output = "DENIED_PROJECT_PRIVATE_OUTPUT_MARKER_XYZ_473";
        let seeded_secret = "DW_SEEDED_SECRET_CANARY_473_987654";
        let credential_token = "sk-proj-seeded473secretvalue1234567890";

        let mut redactor = Redactor::new();
        redactor.register(seeded_secret);

        let clean_train = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "clean_train_1",
            "proj-train",
            "lin-clean-1",
            "gen-clean-train",
            "check-clean-train",
            "ok",
        );

        // Candidate from real archived/denied project (`proj-denied`), even with caller setting
        // `project_approved = true` — engine store-scope check MUST force refusal/quarantine.
        let mut denied_proj_candidate = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "denied_proj_case",
            "proj-denied",
            "lin-denied-1",
            "gen-denied",
            "check-denied",
            "ok",
        );
        denied_proj_candidate.surfaces.broker_output = Some(json!({
            "response": denied_project_output
        }));

        // Candidate carrying both a custom seeded secret and a credential-shaped token.
        let mut secret_candidate = trial_candidate(
            &suite,
            DatasetSplit::Development,
            "secret_case",
            "proj-dev",
            "lin-secret-1",
            "gen-secret",
            "check-secret",
            "ok",
        );
        secret_candidate.surfaces.resolved_prompts = Some(json!({
            "prompt": format!("connect using {seeded_secret}")
        }));
        secret_candidate.surfaces.derived_artifacts = Some(json!({
            "log": format!("token={credential_token}")
        }));

        // 1. FailClosed mode refuses dataset freeze, stores NO manifest/splits, stores ONLY sanitized quarantine audit.
        let fail_err = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-negative-failclosed"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![
                        clean_train.clone(),
                        denied_proj_candidate.clone(),
                        secret_candidate.clone(),
                    ],
                },
                redactor.clone(),
            )
            .await
            .expect_err("fail-closed must refuse denied project + secret cases");
        assert!(matches!(
            fail_err,
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused { ref reasons, .. })
            if reasons.contains(&ExclusionReason::DeniedProjectAccess)
                && reasons.contains(&ExclusionReason::SecretDetected)
        ));

        // Verify NO manifest or split was persisted for the refused dataset, ONLY quarantine audit.
        assert!(
            sup.load_training_dataset_manifest(
                &ctx,
                owner_project.clone(),
                id("ds-negative-failclosed")
            )
            .await
            .unwrap()
            .is_none()
        );
        assert!(
            sup.load_training_dataset_split(
                &ctx,
                owner_project.clone(),
                id("ds-negative-failclosed"),
                DatasetSplit::Training
            )
            .await
            .unwrap()
            .is_none()
        );
        let stored_audit = sup
            .load_training_dataset_quarantine(
                &ctx,
                owner_project.clone(),
                id("ds-negative-failclosed"),
            )
            .await
            .unwrap()
            .expect("quarantine audit persisted on refusal");
        assert!(stored_audit.refused);
        assert!(stored_audit.exclusions.iter().any(|e| {
            e.case_id == id("denied_proj_case")
                && e.reason == ExclusionReason::DeniedProjectAccess
                && e.rejected_content_digest.is_some()
        }));
        assert!(stored_audit.exclusions.iter().any(|e| {
            e.case_id == id("secret_case")
                && e.reason == ExclusionReason::SecretDetected
                && e.rejected_content_digest.is_some()
        }));

        // 2. QuarantineIneligible mode freezes ONLY clean approved cases and records quarantine reasons in manifest.
        let quarantined_freeze = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-negative-quarantine"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::QuarantineIneligible,
                    candidates: vec![clean_train, denied_proj_candidate, secret_candidate],
                },
                redactor,
            )
            .await
            .expect("quarantine mode succeeds with clean subset");

        assert_eq!(quarantined_freeze.manifest.splits.training.cases.len(), 1);
        assert_eq!(
            quarantined_freeze.manifest.splits.development.cases.len(),
            0
        );
        assert!(!quarantined_freeze.manifest.exclusions.is_empty());

        // 3. Ironclad zero-leakage assertion across raw SQLite storage bytes AND all exported JSON!
        let raw_db = read_all_sqlite_bytes(&h.root);
        for forbidden in [denied_project_output, seeded_secret, credential_token] {
            assert!(
                !contains_subslice(&raw_db, forbidden.as_bytes()),
                "forbidden material leaked into raw SQLite storage: {forbidden}"
            );
            for exported in [
                quarantined_freeze.manifest.canonical_json().unwrap(),
                quarantined_freeze.training_export.canonical_json().unwrap(),
                quarantined_freeze
                    .development_export
                    .canonical_json()
                    .unwrap(),
                quarantined_freeze
                    .quarantine_audit
                    .canonical_json()
                    .unwrap(),
            ] {
                assert!(
                    !exported.contains(forbidden),
                    "forbidden material leaked into export: {forbidden}"
                );
            }
        }
    });
}

#[test]
fn dw473_ac3_external_and_public_approvals_and_unauthorized_caller_refusal() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));

        let mut train_case = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "train_ext_1",
            "proj-train",
            "lin-ext-1",
            "gen-ext-train",
            "check-ext-train",
            "ok",
        );

        // Unauthorized agent principal is rejected with StorageError::ScopeDenied before any freeze/write.
        let agent_ctx = principal(&*store, "untrusted-agent", PrincipalKind::Agent);
        let unauth = sup
            .freeze_training_dataset(
                &agent_ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-unauth"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case.clone()],
                },
                Redactor::new(),
            )
            .await
            .expect_err("agent principal must be refused");
        assert!(matches!(
            unauth,
            EngineTrainingDatasetError::Storage(StorageError::ScopeDenied)
        ));

        // LocalTraining permission cannot be reused for ExternalTraining.
        let ext_denied = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-ext-denied"),
                    destination: DatasetDestination::ExternalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case.clone()],
                },
                Redactor::new(),
            )
            .await
            .expect_err("external destination without explicit approval must be refused");
        assert!(matches!(
            ext_denied,
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::ExternalUseUnapproved { .. })
        ));

        // Explicit ExternalTraining approval allows ExternalTraining, but NOT PublicDistribution.
        let ext_approval = ExplicitDestinationApproval {
            approval_id: id("ext-approval-473"),
            approver: ActorId(id("security-lead")),
            destination: DatasetDestination::ExternalTraining,
            target_identifier: "external-trainer://cluster-a".into(),
            policy_digest: digest("external-policy-v1"),
        };
        train_case
            .permissions
            .allowed_destinations
            .insert(DatasetDestination::ExternalTraining);
        train_case.permissions.external_training_approval = Some(ext_approval.clone());

        let ext_ok = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-ext-ok"),
                    destination: DatasetDestination::ExternalTraining,
                    external_training_approval: Some(ext_approval.clone()),
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case.clone()],
                },
                Redactor::new(),
            )
            .await
            .expect("explicit external approval succeeds");
        assert_eq!(
            ext_ok.manifest.destination,
            DatasetDestination::ExternalTraining
        );

        let pub_denied = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-pub-denied"),
                    destination: DatasetDestination::PublicDistribution,
                    external_training_approval: Some(ext_approval),
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case.clone()],
                },
                Redactor::new(),
            )
            .await
            .expect_err("public distribution must require separate explicit approval");
        assert!(matches!(
            pub_denied,
            EngineTrainingDatasetError::Dataset(
                TrainingDatasetError::PublicDistributionUnapproved { .. }
            )
        ));

        // Explicit PublicDistribution approval succeeds and persists.
        let pub_approval = ExplicitDestinationApproval {
            approval_id: id("pub-approval-473"),
            approver: ActorId(id("release-board")),
            destination: DatasetDestination::PublicDistribution,
            target_identifier: "public-release://devworks-bench-v1".into(),
            policy_digest: digest("public-policy-v1"),
        };
        train_case
            .permissions
            .allowed_destinations
            .insert(DatasetDestination::PublicDistribution);
        train_case.permissions.public_distribution_approval = Some(pub_approval.clone());

        let pub_ok = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-pub-ok"),
                    destination: DatasetDestination::PublicDistribution,
                    external_training_approval: None,
                    public_distribution_approval: Some(pub_approval),
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case],
                },
                Redactor::new(),
            )
            .await
            .expect("explicit public approval succeeds");
        let reloaded = sup
            .load_training_dataset_manifest(&ctx, owner_project, id("ds-pub-ok"))
            .await
            .unwrap()
            .expect("persisted public manifest");
        assert_eq!(reloaded, pub_ok.manifest);
        assert_eq!(reloaded.destination, DatasetDestination::PublicDistribution);
    });
}

#[test]
fn dw473_ac2_cross_split_lineage_and_project_scoped_isolation_persist_only_quarantine_audit() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));

        // Two cases sharing a genealogy group across Training and SealedFinal must be refused
        // with zero manifest/split rows written and a sanitized CrossSplitLineageOverlap audit.
        let train_case = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "overlap_train",
            "proj-train",
            "lin-overlap-1",
            "shared-genealogy-473",
            "check-overlap-train",
            "ok",
        );
        let sealed_case = trial_candidate(
            &suite,
            DatasetSplit::SealedFinal,
            "overlap_sealed",
            "proj-sealed",
            "lin-overlap-2",
            "shared-genealogy-473",
            "check-overlap-sealed",
            "ok",
        );

        let err = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-overlap-sqlite"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::QuarantineIneligible,
                    candidates: vec![train_case, sealed_case],
                },
                Redactor::new(),
            )
            .await
            .expect_err("cross-split genealogy overlap must be refused");
        assert!(matches!(
            err,
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused { ref reasons, .. })
            if reasons.contains(&ExclusionReason::CrossSplitLineageOverlap)
        ));
        assert!(
            sup.load_training_dataset_manifest(
                &ctx,
                owner_project.clone(),
                id("ds-overlap-sqlite")
            )
            .await
            .unwrap()
            .is_none()
        );
        let audit = sup
            .load_training_dataset_quarantine(&ctx, owner_project.clone(), id("ds-overlap-sqlite"))
            .await
            .unwrap()
            .expect("quarantine audit recorded");
        assert!(audit.refused);
        assert!(
            audit
                .exclusions
                .iter()
                .all(|e| e.reason == ExclusionReason::CrossSplitLineageOverlap)
        );

        // Project-scoped human caller (`proj-train`) attempting to freeze output from another
        // active project (`proj-dev`) must never persist `proj-dev`'s payload.
        let scoped_ctx = principal(&*store, "scoped-curator", PrincipalKind::Human).with_lineage(
            Some(ProjectId(id("proj-train"))),
            None,
            None,
        );
        let other_project_canary = "OTHER_PROJECT_OUT_OF_SCOPE_OUTPUT_CANARY_473";
        let mut out_of_scope = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "out_of_scope_case",
            "proj-dev",
            "lin-oos",
            "gen-oos",
            "check-oos",
            "ok",
        );
        out_of_scope.surfaces.broker_output = Some(json!({"text": other_project_canary}));

        let err = sup
            .freeze_training_dataset(
                &scoped_ctx,
                ProjectId(id("proj-train")),
                DatasetFreezeRequest {
                    dataset_id: id("ds-scoped-refusal"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![out_of_scope],
                },
                Redactor::new(),
            )
            .await
            .expect_err("out-of-scope project candidate must be denied");
        assert!(matches!(
            err,
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused { ref reasons, .. })
            if reasons.contains(&ExclusionReason::DeniedProjectAccess)
        ));
        let raw_db = read_all_sqlite_bytes(&h.root);
        assert!(!contains_subslice(&raw_db, other_project_canary.as_bytes()));
    });
}
