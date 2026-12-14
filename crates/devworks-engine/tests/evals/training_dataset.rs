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
        let refusal_digest = match &fail_err {
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused {
                reasons,
                audit,
            }) => {
                assert!(reasons.contains(&ExclusionReason::DeniedProjectAccess));
                assert!(reasons.contains(&ExclusionReason::SecretDetected));
                audit.audit_digest.clone()
            }
            other => panic!("unexpected refusal error: {other:?}"),
        };

        // Verify NO manifest, split, or attached quarantine row was persisted for the refused dataset;
        // ONLY the content-addressed refusal audit exists.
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
        assert!(
            sup.load_training_dataset_quarantine(
                &ctx,
                owner_project.clone(),
                id("ds-negative-failclosed"),
            )
            .await
            .unwrap()
            .is_none()
        );
        // Active-scope read of a refusal audit referencing an archived project (`proj-denied`) is
        // denied by Finding 1's per-exclusion project scope guard, while direct store verification
        // confirms the sanitized content-addressed refusal audit was stored with zero leaked bytes.
        assert!(matches!(
            sup.load_training_dataset_refusal(
                &ctx,
                owner_project.clone(),
                id("ds-negative-failclosed"),
                refusal_digest.clone(),
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));
        let stored_audit = read(&*store, |s| {
            load_refusal_audit(
                s.evals(),
                &owner_project,
                &id("ds-negative-failclosed"),
                &refusal_digest,
            )
        })
        .expect("refusal audit persisted under content-addressed key");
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
        let overlap_digest = match &err {
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused {
                reasons,
                audit,
            }) => {
                assert!(reasons.contains(&ExclusionReason::CrossSplitLineageOverlap));
                audit.audit_digest.clone()
            }
            other => panic!("unexpected overlap error: {other:?}"),
        };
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
            .load_training_dataset_refusal(
                &ctx,
                owner_project.clone(),
                id("ds-overlap-sqlite"),
                overlap_digest,
            )
            .await
            .unwrap()
            .expect("refusal audit recorded under content-addressed key");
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

#[test]
fn dw473_review_f1_load_paths_enforce_per_case_and_per_exclusion_project_scope() {
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ws_ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));

        // Freeze a dataset owned by `proj-owner` containing an active `proj-train` case and a
        // quarantined active `proj-dev` exclusion (so workspace human can load all three).
        let clean_train = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "scope_train_case",
            "proj-train",
            "lin-scope-1",
            "gen-scope-train",
            "check-scope-train",
            "ok",
        );
        let mut unapproved_dev = trial_candidate(
            &suite,
            DatasetSplit::Development,
            "scope_dev_excl",
            "proj-dev",
            "lin-scope-2",
            "gen-scope-dev",
            "check-scope-dev",
            "ok",
        );
        unapproved_dev.permissions.derived_artifacts.training = false;

        let frozen = sup
            .freeze_training_dataset(
                &ws_ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-scope-guard"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::QuarantineIneligible,
                    candidates: vec![clean_train, unapproved_dev],
                },
                Redactor::new(),
            )
            .await
            .expect("workspace freeze with quarantined dev case succeeds");
        assert_eq!(frozen.manifest.exclusions.len(), 1);

        // Workspace human can load manifest, split, and quarantine audit.
        assert!(
            sup.load_training_dataset_manifest(
                &ws_ctx,
                owner_project.clone(),
                id("ds-scope-guard")
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            sup.load_training_dataset_split(
                &ws_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
                DatasetSplit::Training,
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            sup.load_training_dataset_quarantine(
                &ws_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
            )
            .await
            .unwrap()
            .is_some()
        );

        // A human scoped ONLY to `proj-owner` MUST be denied reading manifest, split, and
        // quarantine audit because they contain cases/exclusions from `proj-train` / `proj-dev`.
        let owner_scoped_ctx = principal(&*store, "owner-only", PrincipalKind::Human).with_lineage(
            Some(owner_project.clone()),
            None,
            None,
        );
        assert!(matches!(
            sup.load_training_dataset_manifest(
                &owner_scoped_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));
        assert!(matches!(
            sup.load_training_dataset_split(
                &owner_scoped_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
                DatasetSplit::Training,
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));
        assert!(matches!(
            sup.load_training_dataset_quarantine(
                &owner_scoped_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));

        // Archiving `proj-train` after freeze also denies workspace reads of manifest & training split.
        write(&*store, |tx| {
            let mut row = tx
                .projects()
                .project(&ProjectId(id("proj-train")))?
                .expect("proj-train exists");
            let expected_rev = row.revision;
            row.lifecycle = ARCHIVED.into();
            row.revision += 1;
            row.archived_at_ms = Some(T0 + 1);
            tx.projects().update_project(&row, expected_rev)
        })
        .unwrap();
        assert!(matches!(
            sup.load_training_dataset_manifest(
                &ws_ctx,
                owner_project.clone(),
                id("ds-scope-guard"),
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));
        assert!(matches!(
            sup.load_training_dataset_split(
                &ws_ctx,
                owner_project,
                id("ds-scope-guard"),
                DatasetSplit::Training,
            )
            .await,
            Err(StorageError::ScopeDenied)
        ));
    });
}

#[test]
fn dw473_review_f2_closes_toctou_between_read_authorization_and_write_commit() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct ToctouStore {
        inner: Arc<dyn ApplicationStore>,
        triggered: AtomicBool,
        archive_project: ProjectId,
    }
    impl ApplicationStore for ToctouStore {
        fn info(&self) -> StoreInfo {
            self.inner.info()
        }
        fn commit_signal(&self) -> Option<CommitSignal> {
            self.inner.commit_signal()
        }
        fn submit_write(
            &self,
            options: WriteOptions,
            job: Box<dyn WriteJob>,
        ) -> Result<(), StorageError> {
            // Right after freeze's read-snapshot check succeeds and right before the freeze write
            // executes, archive `proj-train` synchronously in the underlying SQLite store.
            if !self.triggered.swap(true, Ordering::SeqCst) {
                let target = self.archive_project.clone();
                write(&*self.inner, move |tx| {
                    let mut row = tx.projects().project(&target)?.expect("target project");
                    let expected_rev = row.revision;
                    row.lifecycle = ARCHIVED.into();
                    row.revision += 1;
                    row.archived_at_ms = Some(T0 + 10);
                    tx.projects().update_project(&row, expected_rev)
                })
                .expect("archive target project in TOCTOU window");
            }
            self.inner.submit_write(options, job)
        }
        fn read(
            &self,
            options: &ReadOptions,
            work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
        ) -> Result<(), StorageError> {
            self.inner.read(options, work)
        }
    }

    let h = Harness::new();
    runtime().block_on(async {
        let real_store = h.open();
        seed_projects(&*real_store);
        let ctx = workspace_human(&*real_store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));

        let wrapped: Arc<dyn ApplicationStore> = Arc::new(ToctouStore {
            inner: real_store.clone(),
            triggered: AtomicBool::new(false),
            archive_project: ProjectId(id("proj-train")),
        });
        let sup = supervisor(&h, wrapped);

        let train_case = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "toctou_case_1",
            "proj-train",
            "lin-toctou-1",
            "gen-toctou",
            "check-toctou",
            "ok",
        );

        let err = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: id("ds-toctou"),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![train_case],
                },
                Redactor::new(),
            )
            .await
            .expect_err("TOCTOU archival before write commit must be rejected");
        assert!(matches!(
            err,
            EngineTrainingDatasetError::Storage(StorageError::ScopeDenied)
        ));

        // Verify nothing was written to SQLite for `ds-toctou`.
        assert!(
            read(&*real_store, |s| load_manifest(
                s.evals(),
                &owner_project,
                &id("ds-toctou")
            ))
            .is_none()
        );
        assert!(
            read(&*real_store, |s| load_split_export(
                s.evals(),
                &owner_project,
                &id("ds-toctou"),
                DatasetSplit::Training
            ))
            .is_none()
        );
    });
}

#[test]
fn dw473_review_f5_repeat_refusals_do_not_collide_or_mask_and_refusal_never_poisons_frozen_dataset()
{
    let h = Harness::new();
    runtime().block_on(async {
        let store = h.open();
        let sup = supervisor(&h, store.clone());
        seed_projects(&*store);
        let ctx = workspace_human(&*store);
        let suite = resolved_suite();
        let owner_project = ProjectId(id("proj-owner"));
        let dataset_id = id("ds-repeat-refusal-f5");

        // 1. First refusal (unapproved derived artifacts).
        let mut bad_a = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "bad_a",
            "proj-train",
            "lin-bad-a",
            "gen-bad-a",
            "check-bad-a",
            "ok",
        );
        bad_a.permissions.derived_artifacts.training = false;
        let err_a = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: dataset_id.clone(),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![bad_a],
                },
                Redactor::new(),
            )
            .await
            .expect_err("first refusal fails");
        let digest_a = match err_a {
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused {
                reasons,
                audit,
            }) => {
                assert!(reasons.contains(&ExclusionReason::UnapprovedDerivedData));
                audit.audit_digest
            }
            other => panic!("unexpected error a: {other:?}"),
        };

        // 2. Second refusal on the SAME dataset_id with DIFFERENT exclusions must NOT collide or
        //    mask TrainingDatasetError::Refused with StorageError::ScopeDenied!
        let mut bad_b = trial_candidate(
            &suite,
            DatasetSplit::Development,
            "bad_b",
            "proj-dev",
            "lin-bad-b",
            "gen-bad-b",
            "check-bad-b",
            "ok",
        );
        bad_b.permissions.resolved_prompts.collection = false;
        let err_b = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: dataset_id.clone(),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![bad_b.clone()],
                },
                Redactor::new(),
            )
            .await
            .expect_err("second refusal fails with primary Refused error");
        let digest_b = match err_b {
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused {
                reasons,
                audit,
            }) => {
                assert!(reasons.contains(&ExclusionReason::UnapprovedSourceData));
                audit.audit_digest
            }
            other => panic!("unexpected error b (must not mask refusal): {other:?}"),
        };
        assert_ne!(digest_a, digest_b);

        // Both distinct refusal audits are independently readable.
        assert!(
            sup.load_training_dataset_refusal(
                &ctx,
                owner_project.clone(),
                dataset_id.clone(),
                digest_a
            )
            .await
            .unwrap()
            .is_some()
        );
        assert!(
            sup.load_training_dataset_refusal(
                &ctx,
                owner_project.clone(),
                dataset_id.clone(),
                digest_b
            )
            .await
            .unwrap()
            .is_some()
        );

        // 3. Freezing the dataset cleanly after prior refusals succeeds with zero exclusions.
        let clean_case = trial_candidate(
            &suite,
            DatasetSplit::Training,
            "clean_after_refusal",
            "proj-train",
            "lin-clean-f5",
            "gen-clean-f5",
            "check-clean-f5",
            "ok",
        );
        let frozen = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: dataset_id.clone(),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![clean_case],
                },
                Redactor::new(),
            )
            .await
            .expect("clean freeze after earlier refusals succeeds");

        // 4. A subsequent refused request on the ALREADY FROZEN dataset_id must NOT poison the
        //    manifest, splits, or attached quarantine audit!
        let err_after = sup
            .freeze_training_dataset(
                &ctx,
                owner_project.clone(),
                DatasetFreezeRequest {
                    dataset_id: dataset_id.clone(),
                    destination: DatasetDestination::LocalTraining,
                    external_training_approval: None,
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: vec![bad_b],
                },
                Redactor::new(),
            )
            .await
            .expect_err("refusal after freeze still returns primary Refused error");
        assert!(matches!(
            err_after,
            EngineTrainingDatasetError::Dataset(TrainingDatasetError::Refused { .. })
        ));

        let reloaded_manifest = sup
            .load_training_dataset_manifest(&ctx, owner_project.clone(), dataset_id.clone())
            .await
            .unwrap()
            .expect("frozen manifest remains intact");
        assert_eq!(reloaded_manifest, frozen.manifest);
        assert!(
            sup.load_training_dataset_quarantine(&ctx, owner_project, dataset_id)
                .await
                .unwrap()
                .is_none(),
            "clean frozen dataset must not be poisoned by later refusal audit"
        );
    });
}

#[test]
fn dw473_review_f6_validates_trial_receipt_and_suite_case_projects_bindings() {
    use devworks_core::services::evals::measurement::SuiteCaseProject;
    use devworks_core::services::evals::trial::{
        SubjectRevision, TrialConfiguration, TrialReceipt, TrialSettings, TrialSubjectField,
    };

    let frozen = frozen_trial_case("receipt_case", "expected-answer");
    let check_id = id("check-receipt");
    let grader_digest = frozen.measurement_digest(&check_id);

    let make_suite = || {
        let mut s = resolved_suite();
        s.case_projects.insert(
            "cases/receipt_case.json".into(),
            SuiteCaseProject {
                share_with_build_workers: false,
                project: ProjectId(id("proj-train")),
                case_identity: frozen.case_identity(),
                snapshot: Some(Digest::try_from(frozen.identity().to_owned()).unwrap()),
                fixture: Some(frozen.fixture_digest()),
                check_id: Some(check_id.clone()),
                scorer_digest: Some(grader_digest.clone()),
            },
        );
        s
    };
    let suite = make_suite();

    let make_spec = || TrialCandidateSpec {
        split: DatasetSplit::Training,
        case_id: id("receipt_case"),
        check_id: check_id.clone(),
        lineage: TaskLineage {
            project_id: ProjectId(id("proj-train")),
            lineage_id: id("lin-receipt"),
            task_id: id("task-receipt"),
            root_task_id: id("root-receipt"),
            parent_task_id: None,
            genealogy_group: id("gen-receipt"),
            project_lineage_group: None,
        },
        repository_id: id("repo-primary"),
        base_commit: "abcdef0123456789abcdef0123456789abcdef01".into(),
        work_state_digest: digest("work-state"),
        work_root_id: None,
        harness: harness_identity(),
        permissions: DataPermissions::approved_local_training(),
        resolved_prompts: None,
        broker_output: None,
        sampled_tokens: None,
        rewards: None,
        derived_artifacts: None,
    };

    let valid_receipt = TrialReceipt {
        id: id("trial-run-1"),
        project: ProjectId(id("proj-train")),
        owner: ActorId(id("curator")),
        repetition: 0,
        subject: id("skill-1"),
        subject_field: TrialSubjectField::Instructions,
        verified_subject: None,
        proposal_preparation: None,
        skill_evidence: None,
        subject_revision: SubjectRevision {
            revision: devworks_core::protocol::Revision::new(1).unwrap(),
            content: digest("subject-v1"),
        },
        snapshot: Digest::try_from(frozen.identity().to_owned()).unwrap(),
        fixture: frozen.fixture_digest(),
        settings: TrialSettings {
            models: digest("models"),
            tools: digest("tools"),
            budgets: digest("budgets"),
            environment: digest("env"),
            other: digest("other"),
        },
        configuration: TrialConfiguration {
            requested_model: id("model-1"),
            effective_models: vec![id("model-1")],
            instructions_digest: digest("instr"),
            max_output_tokens: 1024,
            max_turns: 8,
            temperature: Some(0.0),
            read_only: false,
            git_version: None,
            operating_system: "macos".into(),
            architecture: "aarch64".into(),
        },
        isolation_verified: true,
        build: None,
        managed: None,
        check_id: check_id.clone(),
        measurement: grader_digest.clone(),
        measurement_binding: Some(suite.measurement.binding().unwrap()),
        case_identity: Some(frozen.case_identity()),
        score: Some(1.0),
        passed: Some(true),
        unavailable: None,
        outcome: None,
        detection_limit: "recorded only".into(),
        steps: vec![],
    };

    // Valid receipt + valid case_projects succeeds and binds run_id & run_digest.
    let ok_cand = candidate_from_frozen_trial(&suite, &frozen, Some(&valid_receipt), make_spec())
        .expect("valid receipt and case_projects must succeed");
    assert_eq!(ok_cand.identities.run_id, Some(id("trial-run-1")));
    assert!(ok_cand.identities.run_digest.is_some());

    // Every mismatched TrialReceipt field MUST return IntegrityViolation.
    type ReceiptMutation = (&'static str, fn(&mut TrialReceipt));
    let receipt_mutations: &[ReceiptMutation] = &[
        ("project", |r| r.project = ProjectId(id("proj-dev"))),
        ("snapshot", |r| r.snapshot = digest("wrong-snapshot")),
        ("fixture", |r| r.fixture = digest("wrong-fixture")),
        ("case_identity", |r| {
            r.case_identity = Some(digest("wrong-ci"))
        }),
        ("missing_case_identity", |r| r.case_identity = None),
        ("check_id", |r| r.check_id = id("wrong-check")),
        ("measurement", |r| r.measurement = digest("wrong-grader")),
        ("measurement_binding", |r| {
            r.measurement_binding = Some(digest("wrong-binding"))
        }),
        ("isolation_unverified", |r| r.isolation_verified = false),
        ("unavailable", |r| {
            r.unavailable = Some("sandbox failed".into())
        }),
    ];
    for &(label, mutate) in receipt_mutations {
        let mut bad = valid_receipt.clone();
        mutate(&mut bad);
        assert!(
            matches!(
                candidate_from_frozen_trial(&suite, &frozen, Some(&bad), make_spec()),
                Err(TrainingDatasetError::IntegrityViolation(_))
            ),
            "expected IntegrityViolation for receipt mutation {label}"
        );
    }

    // Mismatched suite.case_projects fields MUST return IntegrityViolation.
    let mut bad_proj_suite = make_suite();
    bad_proj_suite
        .case_projects
        .get_mut("cases/receipt_case.json")
        .unwrap()
        .project = ProjectId(id("proj-dev"));
    assert!(matches!(
        candidate_from_frozen_trial(&bad_proj_suite, &frozen, Some(&valid_receipt), make_spec()),
        Err(TrainingDatasetError::IntegrityViolation(_))
    ));

    let mut bad_scorer_suite = make_suite();
    bad_scorer_suite
        .case_projects
        .get_mut("cases/receipt_case.json")
        .unwrap()
        .scorer_digest = Some(digest("wrong-scorer"));
    assert!(matches!(
        candidate_from_frozen_trial(
            &bad_scorer_suite,
            &frozen,
            Some(&valid_receipt),
            make_spec()
        ),
        Err(TrainingDatasetError::IntegrityViolation(_))
    ));

    let mut missing_entry_suite = make_suite();
    missing_entry_suite
        .case_projects
        .get_mut("cases/receipt_case.json")
        .unwrap()
        .case_identity = digest("unrelated-case");
    assert!(matches!(
        candidate_from_frozen_trial(
            &missing_entry_suite,
            &frozen,
            Some(&valid_receipt),
            make_spec()
        ),
        Err(TrainingDatasetError::IntegrityViolation(_))
    ));
}

#[test]
fn dw473_review_f7_persist_frozen_dataset_rejects_mismatched_components_in_sqlite() {
    let h = Harness::new();
    let store = h.open();
    seed_projects(&*store);
    let suite = resolved_suite();
    let owner_project = ProjectId(id("proj-owner"));
    let redactor = Redactor::new();

    let c_train = trial_candidate(
        &suite,
        DatasetSplit::Training,
        "f7_train",
        "proj-train",
        "lin-f7-1",
        "gen-f7-train",
        "check-f7-train",
        "ok",
    );
    let c_dev = trial_candidate(
        &suite,
        DatasetSplit::Development,
        "f7_dev",
        "proj-dev",
        "lin-f7-2",
        "gen-f7-dev",
        "check-f7-dev",
        "ok",
    );

    let frozen_a = freeze_training_dataset(
        &DatasetFreezeRequest {
            dataset_id: id("ds-f7-persist-a"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: false,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: vec![c_train.clone(), c_dev.clone()],
        },
        &redactor,
    )
    .unwrap();
    let frozen_b = freeze_training_dataset(
        &DatasetFreezeRequest {
            dataset_id: id("ds-f7-persist-b"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: false,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: vec![c_train, c_dev],
        },
        &redactor,
    )
    .unwrap();

    // Mix training_export from `frozen_b` into `frozen_a` -> persist_frozen_dataset MUST fail and
    // write zero rows.
    let mut mismatched = frozen_a;
    mismatched.training_export = frozen_b.training_export;
    let owner = owner_project.clone();
    let err = write(&*store, move |tx| {
        persist_frozen_dataset(tx, &owner, &mismatched, &redactor)
    })
    .expect_err("mismatched components must fail persistence");
    assert!(matches!(err, StorageError::InvalidRecord(_)));
    assert!(
        read(&*store, |s| load_manifest(
            s.evals(),
            &owner_project,
            &id("ds-f7-persist-a")
        ))
        .is_none()
    );
}
