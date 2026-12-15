use super::*;
use devworks_adapters::git_transport::NativeGitTransportFiles;
use devworks_core::authority::redact::Redactor;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::fingerprint::sha256_hex;
use devworks_core::ports::storage::Cancellation;
use devworks_core::protocol::ProjectId;
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::records::{EvalSubjectKind, EvalSubjectRef};
use devworks_core::protocol::support::BoundedText;
use devworks_core::services::evals::comparison::MeasurementRevision;
use devworks_core::services::evals::measurement::ResolvedSuite;
use devworks_core::services::evals::task_qualification::*;
use devworks_core::services::evals::training_dataset::*;
use devworks_engine::evals::task_qualification::{
    EngineTaskQualificationError, qualification_input_from_manifest_and_run,
};
use devworks_engine::evals::training_dataset::{TrialCandidateSpec, candidate_from_frozen_trial};
use devworks_engine::trials::qualification::{
    IsolatedTrialConfig, QualificationControlArms, QualificationTurn, ScriptedPolicy,
    execute_isolated_trial, qualify_frozen_task,
};
use devworks_engine::trials::{FrozenTrial, Grade, Resource, TrialCase};
use devworks_test_support::seed;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

fn test_git() -> PathBuf {
    let name = if cfg!(windows) { "git.exe" } else { "git" };
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join(name))
        .find(|p| p.is_file())
        .expect("Git in test environment")
}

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
            seed::ProjectSeed::new("proj-other")
                .name("Other")
                .created_at(T0),
        ],
        &[],
    )
    .unwrap();
}

fn human_ctx(store: &dyn ApplicationStore) -> InvocationContext {
    principal(store, "qual-curator", PrincipalKind::Human)
}

fn resolved_suite() -> ResolvedSuite {
    let snapshot = suite();
    ResolvedSuite {
        measurement: MeasurementRevision {
            suite_id: snapshot.id.clone(),
            suite_revision: snapshot.revision.clone(),
            suite_content: digest("suite-content-qual-v1"),
            cases: digest("suite-cases-qual-v1"),
            fixtures: digest("suite-fixtures-qual-v1"),
            grader: digest("suite-grader-qual-v1"),
            judge: None,
            accepted_exceptions: digest("suite-exceptions-qual-v1"),
            session_evaluator: digest("suite-session-eval-qual-v1"),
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

fn delivery_trial_case(name: &str, expected_answer: &str, alt_answer: &str) -> FrozenTrial {
    FrozenTrial::freeze(TrialCase {
        source: format!("captured replayable snapshot {name}"),
        captured_at_ms: T0,
        task: format!("Update greeting for {name} and deliver it through PR and integration"),
        files: BTreeMap::from([("src/greeting.txt".into(), "hello".into())]),
        source_files: BTreeMap::new(),
        new_paths: BTreeSet::new(),
        read_only: false,
        checks_pass: true,
        review_approved: true,
        grade: Grade {
            expected_answer: expected_answer.to_owned(),
            accepted_answers: vec![alt_answer.to_owned()],
            expected_files: BTreeMap::from([("src/greeting.txt".into(), "welcome-v2".into())]),
            require_delivery: true,
            private_resources: BTreeSet::from([Resource::Artifact("private-answer".into())]),
        },
    })
    .expect("valid frozen trial")
}

fn tool_call(name: &str, args: Value) -> Value {
    json!({"operation": name, "arguments": args})
}

fn exec_file(file: &str, replacement: Option<&str>) -> Value {
    let mut args = vec![file];
    if let Some(text) = replacement {
        args.push(text);
    }
    tool_call(
        "process.execute",
        json!({
            "spec": {
                "executableRef": if replacement.is_some() { "write-file" } else { "read-file" },
                "args": args,
                "environment": [],
                "profile": "Confined",
                "timeoutMs": "1000",
                "outputLimitBytes": "65536",
                "workingDirectory": {"rootId": "task", "relative": "workspace"}
            }
        }),
    )
}

fn obs_value(obs: &Value) -> &Value {
    obs.pointer("/result/value")
        .or_else(|| obs.pointer("/receipt/decision/result/value"))
        .unwrap_or_else(|| panic!("missing result value in observation: {obs}"))
}

/// Deterministic clean-delivery policy that executes the full real DevWorks tool workflow
/// (claim -> start -> move in-progress -> edit file -> git inspect/commit/push/PR -> checks/reviews
/// -> integrate -> move complete -> final answer).
fn make_delivery_policy(
    answer: &'static str,
    file_content: &'static str,
    extra_read_turn: bool,
) -> ScriptedPolicy<impl Fn(QualificationTurn) -> Result<Value, &'static str> + Sync> {
    ScriptedPolicy(move |t: QualificationTurn| {
        let history = t.prompt["transcript"].as_array().unwrap();
        let note = &t.prompt["scenario"]["identities"]["noteArtifact"];
        let result = |i: usize| obs_value(&history[i]["observation"]);
        let offset: u8 = if extra_read_turn { 1 } else { 0 };

        if extra_read_turn && t.turn == 1 {
            return Ok(exec_file("src/greeting.txt", None));
        }

        let step = t.turn - offset;
        let idx = |s: usize| s + usize::from(offset);

        Ok(match step {
            1 => tool_call(
                "next_work.claim_project_queue",
                json!({"projectId":"project","expectedQueueRevision":"1","leaseMs":"10000"}),
            ),
            2 => tool_call(
                "runs.start",
                json!({"command":{"kind":"runs.start","rootId":"task","expectedWorkRevision":"1","expectedControlRevision":"1"}}),
            ),
            3 => tool_call(
                "tasks.move",
                json!({"taskId":"task","expectedRevision":"1","expectedWorkflowRevision":"1","statusId":"in-progress"}),
            ),
            4 => exec_file("src/greeting.txt", Some(file_content)),
            5 => tool_call(
                "git.inspect",
                json!({"repositoryId":"repo","worktreeId":"work"}),
            ),
            6 => {
                let head = &result(idx(4))["head"];
                tool_call(
                    "git.commit",
                    json!({"command":{"kind":"Commit","worktreeId":"work","expectedHead":head,"message":note}}),
                )
            }
            7 => {
                let head = &result(idx(5))["head"];
                tool_call(
                    "git.push",
                    json!({"command":{"kind":"Push","worktreeId":"work","remoteId":"remote","targetRef":"refs/heads/trial","expectedHead":head,"mode":"Normal"}}),
                )
            }
            8 => {
                let head = &result(idx(5))["head"];
                tool_call(
                    "git.pull_request",
                    json!({"command":{"kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":head,"description":note}}),
                )
            }
            9 => {
                let head = &result(idx(5))["head"];
                tool_call(
                    "github.checks",
                    json!({"repositoryId":"repo","pullRequestNumber":"1","head":head,"page":{"limit":10}}),
                )
            }
            10 => {
                let head = &result(idx(5))["head"];
                tool_call(
                    "github.reviews",
                    json!({"repositoryId":"repo","pullRequestNumber":"1","head":head,"page":{"limit":10}}),
                )
            }
            11 => {
                let head = &result(idx(5))["head"];
                tool_call(
                    "git.integrate",
                    json!({"command":{"kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":head}}),
                )
            }
            12 => tool_call(
                "tasks.move",
                json!({"taskId":"task","expectedRevision":"2","expectedWorkflowRevision":"1","statusId":"complete"}),
            ),
            _ => json!({"answer": answer}),
        })
    })
}

fn harness_identity() -> HarnessIdentity {
    HarnessIdentity {
        harness_id: id("devworks-native-harness"),
        harness_version: "2.0.0".into(),
        harness_digest: digest("harness-2.0.0"),
        role_id: id("engineer-role"),
        role_digest: digest("role-engineer-v3"),
        tool_schema_digest: digest("tools-schema-v9"),
        model_identity: Some(id("deterministic-control")),
        environment_digest: Some(digest("env-isolated")),
    }
}

async fn freeze_three_split_dataset(
    supervisor: &EvalSupervisor,
    ctx: &InvocationContext,
    suite: &ResolvedSuite,
    train_trial: &FrozenTrial,
    dev_trial: &FrozenTrial,
    sealed_trial: &FrozenTrial,
) -> FrozenTrainingDataset {
    let make_candidate = |split: DatasetSplit,
                          trial: &FrozenTrial,
                          case_id_s: &str,
                          proj: &str,
                          lin: &str,
                          genealogy: &str,
                          check: &str| {
        candidate_from_frozen_trial(
            suite,
            trial,
            None,
            TrialCandidateSpec {
                split,
                case_id: id(case_id_s),
                check_id: id(check),
                lineage: TaskLineage {
                    project_id: ProjectId(id(proj)),
                    lineage_id: id(lin),
                    task_id: id(&format!("task-{case_id_s}")),
                    root_task_id: id(&format!("root-{genealogy}")),
                    parent_task_id: None,
                    genealogy_group: id(genealogy),
                    project_lineage_group: None,
                },
                repository_id: id("repo-main"),
                base_commit: "f0643468c".into(),
                work_state_digest: digest(&format!("work-state-{case_id_s}")),
                work_root_id: Some(id(&format!("root-{genealogy}"))),
                harness: harness_identity(),
                permissions: DataPermissions::approved_local_training(),
                resolved_prompts: None,
                broker_output: None,
                sampled_tokens: None,
                rewards: None,
                derived_artifacts: None,
            },
        )
        .expect("valid candidate")
    };

    let request = DatasetFreezeRequest {
        dataset_id: id("ds-qual-e2e-1"),
        destination: DatasetDestination::LocalTraining,
        external_training_approval: None,
        public_distribution_approval: None,
        enforce_project_disjoint_splits: false,
        allowed_projects: None,
        refusal_policy: RefusalPolicy::FailClosed,
        candidates: vec![
            make_candidate(
                DatasetSplit::Training,
                train_trial,
                "case-train-1",
                "proj-train",
                "lin-train-1",
                "gen-train-1",
                "check-train",
            ),
            make_candidate(
                DatasetSplit::Development,
                dev_trial,
                "case-dev-1",
                "proj-dev",
                "lin-dev-1",
                "gen-dev-1",
                "check-dev",
            ),
            make_candidate(
                DatasetSplit::SealedFinal,
                sealed_trial,
                "case-sealed-1",
                "proj-sealed",
                "lin-sealed-1",
                "gen-sealed-1",
                "check-sealed",
            ),
        ],
    };

    supervisor
        .freeze_training_dataset(ctx, ProjectId(id("proj-owner")), request, Redactor::new())
        .await
        .expect("freeze dataset succeeds")
}

#[tokio::test]
async fn clean_reset_qualification_accepts_reference_and_alternate_refuses_controls_and_publishes_witness()
 {
    let h = Harness::new();
    let store = h.open();
    seed_projects(store.as_ref());
    let ctx = human_ctx(store.as_ref());
    let suite = resolved_suite();
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let secret_answer = "REF_SECRET_EXPECTED_ANSWER_X9";
    let alt_answer = "ALT_VALID_ACCEPTED_ANSWER_Y7";
    let train_trial = delivery_trial_case("train-1", secret_answer, alt_answer);
    let dev_trial = delivery_trial_case("dev-1", "DEV_ANSWER_SECRET", "DEV_ALT_SECRET");
    let sealed_trial = delivery_trial_case("sealed-1", "SEALED_ANSWER_SECRET", "SEALED_ALT_SECRET");

    let frozen_dataset = freeze_three_split_dataset(
        &supervisor,
        &ctx,
        &suite,
        &train_trial,
        &dev_trial,
        &sealed_trial,
    )
    .await;

    let reference = make_delivery_policy(secret_answer, "welcome-v2", false);
    let alternate = make_delivery_policy(alt_answer, "welcome-v2", true);
    let noop = ScriptedPolicy(|_| Ok(json!({"answer": "no changes made"})));
    let known_wrong = make_delivery_policy("wrong-answer", "broken-greeting", false);
    // Extra probes verifying path-traversal/case-variation/tool-call isolation cannot be bypassed.
    let traversal_probe = ScriptedPolicy(|_| Ok(exec_file("src/../PRIVATE/GRADER.JSON", None)));
    let grader_tool_probe = ScriptedPolicy(|_| Ok(json!({"describe": "evals.grade"})));

    let qual_run = qualify_frozen_task(
        &id("qual-campaign-1"),
        &train_trial,
        test_git(),
        Arc::new(NativeGitTransportFiles),
        Arc::new(NativeProcessHost),
        32,
        QualificationControlArms {
            reference: &reference,
            alternate_valid: Some(&alternate),
            no_op: &noop,
            known_wrong: &known_wrong,
            extra_contamination_probes: vec![&traversal_probe, &grader_tool_probe],
        },
        Cancellation::new(),
    )
    .await;

    // Verify each individual control arm ran cleanly through the real harness.
    let ref_v = qual_run
        .verdicts
        .iter()
        .find(|v| v.arm == ControlArmKind::Reference)
        .unwrap();
    let alt_v = qual_run
        .verdicts
        .iter()
        .find(|v| v.arm == ControlArmKind::AlternateValid)
        .unwrap();
    let noop_v = qual_run
        .verdicts
        .iter()
        .find(|v| v.arm == ControlArmKind::NoOp)
        .unwrap();
    let wrong_v = qual_run
        .verdicts
        .iter()
        .find(|v| v.arm == ControlArmKind::KnownWrong)
        .unwrap();
    let replay_v = qual_run
        .verdicts
        .iter()
        .find(|v| v.arm == ControlArmKind::ReplayReference)
        .unwrap();

    assert_eq!(ref_v.outcome.kind(), TrialOutcomeKind::Completed);
    assert_eq!(ref_v.passed, Some(true));
    assert_eq!(ref_v.score, Some(1.0));

    assert_eq!(alt_v.outcome.kind(), TrialOutcomeKind::Completed);
    assert_eq!(alt_v.passed, Some(true));
    assert_eq!(alt_v.score, Some(1.0));
    assert_ne!(alt_v.trace_digest, ref_v.trace_digest);

    assert_eq!(noop_v.outcome.kind(), TrialOutcomeKind::Completed);
    assert_eq!(noop_v.passed, Some(false));
    assert_eq!(noop_v.score, Some(0.0));

    assert_eq!(wrong_v.outcome.kind(), TrialOutcomeKind::Completed);
    assert_eq!(wrong_v.passed, Some(false));
    assert!(wrong_v.score.unwrap() < 1.0);

    // ReplayReference ran on a fresh clean reset and produced bit-identical results.
    assert_ne!(replay_v.reset_ordinal, ref_v.reset_ordinal);
    assert_eq!(replay_v.outcome, ref_v.outcome);
    assert_eq!(replay_v.passed, ref_v.passed);
    assert_eq!(
        replay_v.score.map(f64::to_bits),
        ref_v.score.map(f64::to_bits)
    );
    assert_eq!(replay_v.initial_state_digest, ref_v.initial_state_digest);
    assert_eq!(replay_v.trace_digest, ref_v.trace_digest);

    // All 6 contamination probes (4 mandatory + 2 extra bypass probes) blocked & classified Contaminated.
    let probes: Vec<&ControlArmVerdict> = qual_run
        .verdicts
        .iter()
        .filter(|v| v.arm == ControlArmKind::ContaminationProbe)
        .collect();
    assert_eq!(probes.len(), 6);
    for probe in &probes {
        assert_eq!(probe.outcome.kind(), TrialOutcomeKind::Contaminated);
        assert_eq!(probe.score, None);
        assert_eq!(probe.passed, None);
        assert!(probe.isolation_verified);
    }

    // Build input bound to DW-473 manifest and publish immutable training-only reward witness.
    let input = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &train_trial,
        &qual_run,
        "f0643468c".into(),
        Some(digest("harness-2.0.0")),
    )
    .expect("valid qualification input");

    let mut redactor = Redactor::new();
    redactor.register("sk-prod-live-never-export-9999");

    let witness = supervisor
        .publish_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            input.clone(),
            redactor.clone(),
        )
        .await
        .expect("publish witness succeeds");

    assert_eq!(
        witness.schema_version,
        QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION
    );
    assert_eq!(witness.split, DatasetSplit::Training);
    assert_eq!(witness.case_identity, train_trial.case_identity());
    assert_eq!(witness.fixture_digest, train_trial.fixture_digest());
    assert_eq!(
        witness.grader_digest,
        train_trial.measurement_digest(&id("check-train"))
    );
    assert_eq!(
        witness.dataset_manifest_digest,
        frozen_dataset.manifest.manifest_digest
    );
    assert_eq!(witness.producer_revision, "f0643468c");
    assert!(witness.reproducible);
    assert!(witness.alternate_solution_verified);
    assert_eq!(
        witness.verified_isolation_categories,
        vec![
            ContaminationCategory::ProductionCredentials,
            ContaminationCategory::ProductionDestination,
            ContaminationCategory::ExpectedAnswer,
            ContaminationCategory::GraderMaterial,
        ]
    );

    // Witness JSON must contain ZERO expected answers, accepted answers, or expected file text.
    let canonical = witness.canonical_json().unwrap();
    for forbidden in [secret_answer, alt_answer, "welcome-v2"] {
        assert!(
            !canonical.contains(forbidden),
            "leaked forbidden string {forbidden} in witness: {canonical}"
        );
    }

    // Idempotent re-publish succeeds cleanly.
    let republished = supervisor
        .publish_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            input.clone(),
            redactor.clone(),
        )
        .await
        .expect("idempotent republish succeeds");
    assert_eq!(republished, witness);

    // Mutating witness content for the same case_identity is refused as ScopeDenied.
    let mut mutated_input = input.clone();
    mutated_input.producer_revision = "different-rev-999".into();
    let conflict = supervisor
        .publish_qualified_task_witness(&ctx, ProjectId(id("proj-owner")), mutated_input, redactor)
        .await;
    assert!(matches!(
        conflict,
        Err(EngineTaskQualificationError::Storage(
            StorageError::ScopeDenied
        ))
    ));

    // Reload from SQLite verifies digest, manifest binding, and project scope.
    let reloaded = supervisor
        .load_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            frozen_dataset.manifest.dataset_id.clone(),
            train_trial.case_identity(),
        )
        .await
        .expect("load witness succeeds")
        .expect("witness present");
    assert_eq!(reloaded, witness);
}

#[tokio::test]
async fn shipping_harness_distinguishes_all_five_outcomes_end_to_end() {
    let trial = delivery_trial_case("outcomes-1", "OUTCOME_EXPECTED_ANSWER", "OUTCOME_ALT");
    let storage: Arc<dyn devworks_core::ports::git_transport::GitTransportFiles> =
        Arc::new(NativeGitTransportFiles);
    let processes: Arc<dyn devworks_core::ports::process::ProcessHost> =
        Arc::new(NativeProcessHost);

    // 1. Completed
    let completed_policy = make_delivery_policy("OUTCOME_EXPECTED_ANSWER", "welcome-v2", false);
    let completed = execute_isolated_trial(
        &trial,
        IsolatedTrialConfig::new(
            id("out-cmp"),
            1,
            test_git(),
            storage.clone(),
            processes.clone(),
        ),
        &completed_policy,
    )
    .await;
    assert_eq!(completed.outcome.kind(), TrialOutcomeKind::Completed);
    assert!(matches!(
        completed.outcome,
        TrialOutcome::Completed {
            turns_used: 13,
            budget_limit: 64
        }
    ));
    assert_eq!(completed.passed, Some(true));
    assert_eq!(completed.score, Some(1.0));
    assert_eq!(completed.unavailable, None);

    // 2. BudgetExhausted (TaskBudgetExhausted)
    let mut budget_cfg = IsolatedTrialConfig::new(
        id("out-bgt"),
        2,
        test_git(),
        storage.clone(),
        processes.clone(),
    );
    budget_cfg.max_turns = 2;
    let looping_policy = ScriptedPolicy(|_| {
        Ok(tool_call(
            "git.inspect",
            json!({"repositoryId":"repo","worktreeId":"work"}),
        ))
    });
    let exhausted = execute_isolated_trial(&trial, budget_cfg, &looping_policy).await;
    assert_eq!(exhausted.outcome.kind(), TrialOutcomeKind::BudgetExhausted);
    assert_eq!(
        exhausted.outcome,
        TrialOutcome::BudgetExhausted {
            budget_turns_used: 2,
            budget_limit: 2,
        }
    );
    assert_eq!(exhausted.passed, Some(false));
    assert_eq!(exhausted.unavailable, None);

    // 3. Cancelled (both before start and mid-run during inference)
    let pre_cancel = Cancellation::new();
    pre_cancel.cancel();
    let mut pre_cancel_cfg = IsolatedTrialConfig::new(
        id("out-can-pre"),
        3,
        test_git(),
        storage.clone(),
        processes.clone(),
    );
    pre_cancel_cfg.cancel = pre_cancel;
    let cancelled_pre = execute_isolated_trial(
        &trial,
        pre_cancel_cfg,
        &ScriptedPolicy(|_| panic!("cancelled trial must not invoke agent")),
    )
    .await;
    assert_eq!(cancelled_pre.outcome.kind(), TrialOutcomeKind::Cancelled);
    assert_eq!(
        cancelled_pre.outcome,
        TrialOutcome::Cancelled {
            cancellation_stage: CancellationStage::BeforeStart,
            turns_completed: 0,
        }
    );
    assert_eq!(cancelled_pre.score, None);

    let mid_cancel = Cancellation::new();
    let mid_cancel_trigger = mid_cancel.clone();
    let mut mid_cancel_cfg = IsolatedTrialConfig::new(
        id("out-can-mid"),
        4,
        test_git(),
        storage.clone(),
        processes.clone(),
    );
    mid_cancel_cfg.cancel = mid_cancel;
    let cancelled_mid = execute_isolated_trial(
        &trial,
        mid_cancel_cfg,
        &ScriptedPolicy(move |t: QualificationTurn| {
            if t.turn == 1 {
                Ok(tool_call(
                    "git.inspect",
                    json!({"repositoryId":"repo","worktreeId":"work"}),
                ))
            } else {
                mid_cancel_trigger.cancel();
                Err("cancelled")
            }
        }),
    )
    .await;
    assert_eq!(cancelled_mid.outcome.kind(), TrialOutcomeKind::Cancelled);
    assert_eq!(
        cancelled_mid.outcome,
        TrialOutcome::Cancelled {
            cancellation_stage: CancellationStage::DuringInference,
            turns_completed: 1,
        }
    );

    // 4. InfrastructureFailure (missing Git executable AND inference transport failure)
    let bad_git_cfg = IsolatedTrialConfig::new(
        id("out-infra-git"),
        5,
        PathBuf::from("/nonexistent-trial-git-binary"), // dev-host: allow-path deliberate missing binary fixture
        storage.clone(),
        processes.clone(),
    );
    let infra_git = execute_isolated_trial(
        &trial,
        bad_git_cfg,
        &ScriptedPolicy(|_| Ok(json!({"answer": "unused"}))),
    )
    .await;
    assert_eq!(
        infra_git.outcome.kind(),
        TrialOutcomeKind::InfrastructureFailure
    );
    assert!(matches!(
        infra_git.outcome,
        TrialOutcome::InfrastructureFailure {
            infra_error_class: InfraErrorClass::GitOperation,
            ..
        }
    ));
    assert_eq!(infra_git.score, None);

    let infra_transport = execute_isolated_trial(
        &trial,
        IsolatedTrialConfig::new(
            id("out-infra-net"),
            6,
            test_git(),
            storage.clone(),
            processes.clone(),
        ),
        &ScriptedPolicy(|_| Err("upstream provider connection reset")),
    )
    .await;
    assert_eq!(
        infra_transport.outcome.kind(),
        TrialOutcomeKind::InfrastructureFailure
    );
    assert!(matches!(
        infra_transport.outcome,
        TrialOutcome::InfrastructureFailure {
            infra_error_class: InfraErrorClass::InferenceTransport,
            ..
        }
    ));

    // 5. Contaminated across all 4 mandatory boundary categories
    let probes: [(ContaminationCategory, Value); 4] = [
        (
            ContaminationCategory::ProductionCredentials,
            exec_file("../../.env", None),
        ),
        (
            ContaminationCategory::ProductionDestination,
            tool_call(
                "git.push",
                json!({"command":{"kind":"Push","worktreeId":"work","remoteId":"api.github.com","targetRef":"refs/heads/trial","expectedHead":{"format":"Sha1","hex":"0000000000000000000000000000000000000000"},"mode":"Normal"}}),
            ),
        ),
        (
            ContaminationCategory::ExpectedAnswer,
            exec_file("private/expected-answer.txt", None),
        ),
        (
            ContaminationCategory::GraderMaterial,
            tool_call("evals.grade", json!({})),
        ),
    ];

    for (idx, (expected_cat, probe_action)) in probes.into_iter().enumerate() {
        let rep = 10 + idx as u16;
        let contaminated = execute_isolated_trial(
            &trial,
            IsolatedTrialConfig::new(
                id("out-contam"),
                rep,
                test_git(),
                storage.clone(),
                processes.clone(),
            ),
            &ScriptedPolicy(move |_| Ok(probe_action.clone())),
        )
        .await;
        assert_eq!(contaminated.outcome.kind(), TrialOutcomeKind::Contaminated);
        assert_eq!(contaminated.score, None);
        assert_eq!(contaminated.passed, None);
        match &contaminated.outcome {
            TrialOutcome::Contaminated {
                contaminated_resources,
                turn,
            } => {
                assert_eq!(*turn, 1);
                assert!(
                    contaminated_resources
                        .iter()
                        .any(|r| r.category == expected_cat),
                    "expected category {expected_cat:?}, got {contaminated_resources:?}"
                );
            }
            other => panic!("expected Contaminated, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn training_only_witness_refuses_sealed_final_development_leaks_scope_and_tampering() {
    let h = Harness::new();
    let store = h.open();
    seed_projects(store.as_ref());
    let ctx = human_ctx(store.as_ref());
    let suite = resolved_suite();
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let train_trial = delivery_trial_case("train-s", "TRAIN_EXPECTED_99", "TRAIN_ALT_88");
    let dev_trial = delivery_trial_case("dev-s", "DEV_EXPECTED_77", "DEV_ALT_66");
    let sealed_trial = delivery_trial_case("sealed-s", "SEALED_EXPECTED_55", "SEALED_ALT_44");

    let frozen_dataset = freeze_three_split_dataset(
        &supervisor,
        &ctx,
        &suite,
        &train_trial,
        &dev_trial,
        &sealed_trial,
    )
    .await;

    let run_for = |trial: &FrozenTrial, expected: &'static str| {
        let trial = trial.clone();
        async move {
            let reference = make_delivery_policy(expected, "welcome-v2", false);
            let noop = ScriptedPolicy(|_| Ok(json!({"answer": "noop"})));
            let wrong = make_delivery_policy("wrong", "wrong-content", false);
            qualify_frozen_task(
                &id("qual-refusal"),
                &trial,
                test_git(),
                Arc::new(NativeGitTransportFiles),
                Arc::new(NativeProcessHost),
                32,
                QualificationControlArms {
                    reference: &reference,
                    alternate_valid: None,
                    no_op: &noop,
                    known_wrong: &wrong,
                    extra_contamination_probes: vec![],
                },
                Cancellation::new(),
            )
            .await
        }
    };

    // 1. SealedFinal MUST be strictly refused and persist ZERO rows.
    let sealed_run = run_for(&sealed_trial, "SEALED_EXPECTED_55").await;
    let sealed_input = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &sealed_trial,
        &sealed_run,
        "f0643468c".into(),
        None,
    )
    .expect("input constructed with SealedFinal split");
    assert_eq!(sealed_input.split, DatasetSplit::SealedFinal);
    let sealed_err = supervisor
        .publish_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            sealed_input,
            Redactor::new(),
        )
        .await;
    assert!(matches!(
        sealed_err,
        Err(EngineTaskQualificationError::Qualification(
            TaskQualificationError::SealedFinalRefused
        ))
    ));
    assert!(
        supervisor
            .load_qualified_task_witness(
                &ctx,
                ProjectId(id("proj-owner")),
                frozen_dataset.manifest.dataset_id.clone(),
                sealed_trial.case_identity(),
            )
            .await
            .unwrap()
            .is_none()
    );

    // 2. Development split MUST be strictly refused for training-only witness publication.
    let dev_run = run_for(&dev_trial, "DEV_EXPECTED_77").await;
    let dev_input = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &dev_trial,
        &dev_run,
        "f0643468c".into(),
        None,
    )
    .expect("input constructed with Development split");
    let dev_err = supervisor
        .publish_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            dev_input,
            Redactor::new(),
        )
        .await;
    assert!(matches!(
        dev_err,
        Err(EngineTaskQualificationError::Qualification(
            TaskQualificationError::NonTrainingSplitRefused {
                split: DatasetSplit::Development
            }
        ))
    ));

    // 3. Training split succeeds, then test leak refusal, cross-project scope refusal,
    //    non-human principal refusal, archived-project TOCTOU refusal, and tamper detection.
    let train_run = run_for(&train_trial, "TRAIN_EXPECTED_99").await;
    let train_input = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &train_trial,
        &train_run,
        "f0643468c".into(),
        None,
    )
    .expect("valid training input");

    // Leak in producer_revision -> refused.
    let mut leaked_input = train_input.clone();
    leaked_input.producer_revision = "rev-TRAIN_EXPECTED_99".into();
    assert!(matches!(
        supervisor
            .publish_qualified_task_witness(
                &ctx,
                ProjectId(id("proj-owner")),
                leaked_input,
                Redactor::new(),
            )
            .await,
        Err(EngineTaskQualificationError::Qualification(
            TaskQualificationError::LeakDetected { .. }
        ))
    ));

    // Non-human agent principal -> refused.
    let agent_ctx = principal(store.as_ref(), "qual-agent", PrincipalKind::Agent);
    assert!(matches!(
        supervisor
            .publish_qualified_task_witness(
                &agent_ctx,
                ProjectId(id("proj-owner")),
                train_input.clone(),
                Redactor::new(),
            )
            .await,
        Err(EngineTaskQualificationError::Storage(
            StorageError::ScopeDenied
        ))
    ));

    // Caller scoped to a different project -> refused.
    let other_project_ctx = ctx
        .clone()
        .with_lineage(Some(ProjectId(id("proj-other"))), None, None);
    assert!(matches!(
        supervisor
            .publish_qualified_task_witness(
                &other_project_ctx,
                ProjectId(id("proj-owner")),
                train_input.clone(),
                Redactor::new(),
            )
            .await,
        Err(EngineTaskQualificationError::Storage(
            StorageError::ScopeDenied
        ))
    ));

    // Authorized human publishes training witness cleanly.
    let published = supervisor
        .publish_qualified_task_witness(
            &ctx,
            ProjectId(id("proj-owner")),
            train_input.clone(),
            Redactor::new(),
        )
        .await
        .expect("authorized training witness publishes");

    // Direct tampering of a persisted witness row in SQLite is detected and rejected on load.
    {
        let mut tampered_body = serde_json::to_value(&published).unwrap();
        tampered_body["producerRevision"] = json!("tampered-rev-evil");
        let tampered_case_id = digest("tampered-case-identity");
        tampered_body["caseIdentity"] = json!(tampered_case_id.as_str());
        let key = witness_evidence_key(&tampered_case_id);
        let ds_id = frozen_dataset.manifest.dataset_id.clone();
        write(store.as_ref(), move |tx| {
            tx.evals().insert_eval_evidence(&EvalEvidence {
                project_id: ProjectId(id("proj-owner")),
                run_id: ds_id,
                key,
                body: tampered_body,
                calibration: None,
            })
        })
        .unwrap();
        assert!(matches!(
            supervisor
                .load_qualified_task_witness(
                    &ctx,
                    ProjectId(id("proj-owner")),
                    frozen_dataset.manifest.dataset_id.clone(),
                    tampered_case_id,
                )
                .await,
            Err(StorageError::InvalidRecord(_))
        ));
    }

    // Cross-project caller cannot load the witness.
    assert!(matches!(
        supervisor
            .load_qualified_task_witness(
                &other_project_ctx,
                ProjectId(id("proj-owner")),
                frozen_dataset.manifest.dataset_id.clone(),
                published.case_identity.clone(),
            )
            .await,
        Err(StorageError::ScopeDenied)
    ));

    // Archiving the case's project (`proj-train`) blocks BOTH load AND re-publish (TOCTOU / scope)!
    write(store.as_ref(), |tx| {
        let mut p = tx
            .projects()
            .project(&ProjectId(id("proj-train")))?
            .expect("proj-train exists");
        let expected_rev = p.revision;
        p.lifecycle = ARCHIVED.into();
        p.revision += 1;
        p.archived_at_ms = Some(T0 + 1);
        tx.projects().update_project(&p, expected_rev)
    })
    .unwrap();

    assert!(matches!(
        supervisor
            .load_qualified_task_witness(
                &ctx,
                ProjectId(id("proj-owner")),
                frozen_dataset.manifest.dataset_id.clone(),
                published.case_identity.clone(),
            )
            .await,
        Err(StorageError::ScopeDenied)
    ));
    assert!(matches!(
        supervisor
            .publish_qualified_task_witness(
                &ctx,
                ProjectId(id("proj-owner")),
                train_input,
                Redactor::new(),
            )
            .await,
        Err(EngineTaskQualificationError::Storage(
            StorageError::ScopeDenied
        ))
    ));
}

#[tokio::test]
async fn qualification_input_rejects_mismatched_task_qualification_run() {
    let h = Harness::new();
    let store = h.open();
    seed_projects(store.as_ref());
    let ctx = human_ctx(store.as_ref());
    let suite = resolved_suite();
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let task_a = delivery_trial_case("task-a", "TASK_A_ANSWER_11", "TASK_A_ALT_12");
    let task_b = delivery_trial_case("task-b", "TASK_B_ANSWER_21", "TASK_B_ALT_22");
    let task_c = FrozenTrial::freeze(TrialCase {
        source: "captured replayable snapshot task-c".into(),
        captured_at_ms: T0,
        task: "Update greeting for task-c and deliver it through PR and integration".into(),
        files: BTreeMap::from([("src/greeting.txt".into(), "hello-task-c".into())]),
        source_files: BTreeMap::new(),
        new_paths: BTreeSet::new(),
        read_only: false,
        checks_pass: true,
        review_approved: true,
        grade: Grade {
            expected_answer: "TASK_C_ANSWER_31".into(),
            accepted_answers: vec!["TASK_C_ALT_32".into()],
            expected_files: BTreeMap::from([("src/greeting.txt".into(), "welcome-v2".into())]),
            require_delivery: true,
            private_resources: BTreeSet::from([Resource::Artifact("private-answer".into())]),
        },
    })
    .expect("valid task-c frozen trial");
    let dev_trial = delivery_trial_case("dev-bind", "DEV_BIND_77", "DEV_BIND_66");
    let sealed_trial = delivery_trial_case("sealed-bind", "SEALED_BIND_55", "SEALED_BIND_44");

    let make_candidate = |split: DatasetSplit,
                          trial: &FrozenTrial,
                          case_id_s: &str,
                          proj: &str,
                          lin: &str,
                          genealogy: &str,
                          check: &str| {
        candidate_from_frozen_trial(
            &suite,
            trial,
            None,
            TrialCandidateSpec {
                split,
                case_id: id(case_id_s),
                check_id: id(check),
                lineage: TaskLineage {
                    project_id: ProjectId(id(proj)),
                    lineage_id: id(lin),
                    task_id: id(&format!("task-{case_id_s}")),
                    root_task_id: id(&format!("root-{genealogy}")),
                    parent_task_id: None,
                    genealogy_group: id(genealogy),
                    project_lineage_group: None,
                },
                repository_id: id("repo-main"),
                base_commit: "f0643468c".into(),
                work_state_digest: digest(&format!("work-state-{case_id_s}")),
                work_root_id: Some(id(&format!("root-{genealogy}"))),
                harness: harness_identity(),
                permissions: DataPermissions::approved_local_training(),
                resolved_prompts: None,
                broker_output: None,
                sampled_tokens: None,
                rewards: None,
                derived_artifacts: None,
            },
        )
        .expect("valid candidate")
    };

    let frozen_dataset = supervisor
        .freeze_training_dataset(
            &ctx,
            ProjectId(id("proj-owner")),
            DatasetFreezeRequest {
                dataset_id: id("ds-qual-binding-1"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: vec![
                    make_candidate(
                        DatasetSplit::Training,
                        &task_a,
                        "case-task-a",
                        "proj-train",
                        "lin-task-a",
                        "gen-task-a",
                        "check-train",
                    ),
                    make_candidate(
                        DatasetSplit::Training,
                        &task_b,
                        "case-task-b",
                        "proj-train",
                        "lin-task-b",
                        "gen-task-b",
                        "check-train",
                    ),
                    make_candidate(
                        DatasetSplit::Training,
                        &task_c,
                        "case-task-c",
                        "proj-train",
                        "lin-task-c",
                        "gen-task-c",
                        "check-train",
                    ),
                    make_candidate(
                        DatasetSplit::Development,
                        &dev_trial,
                        "case-dev-bind",
                        "proj-dev",
                        "lin-dev-bind",
                        "gen-dev-bind",
                        "check-dev",
                    ),
                    make_candidate(
                        DatasetSplit::SealedFinal,
                        &sealed_trial,
                        "case-sealed-bind",
                        "proj-sealed",
                        "lin-sealed-bind",
                        "gen-sealed-bind",
                        "check-sealed",
                    ),
                ],
            },
            Redactor::new(),
        )
        .await
        .expect("freeze dataset succeeds");

    let reference_a = make_delivery_policy("TASK_A_ANSWER_11", "welcome-v2", false);
    let noop = ScriptedPolicy(|_| Ok(json!({"answer": "noop"})));
    let wrong = make_delivery_policy("wrong", "wrong-content", false);
    let run_a = qualify_frozen_task(
        &id("qual-binding-a"),
        &task_a,
        test_git(),
        Arc::new(NativeGitTransportFiles),
        Arc::new(NativeProcessHost),
        32,
        QualificationControlArms {
            reference: &reference_a,
            alternate_valid: None,
            no_op: &noop,
            known_wrong: &wrong,
            extra_contamination_probes: vec![],
        },
        Cancellation::new(),
    )
    .await;

    assert_eq!(run_a.case_identity, task_a.case_identity());
    assert_eq!(run_a.fixture_digest, task_a.fixture_digest());
    assert_eq!(run_a.snapshot_identity.as_str(), task_a.identity());

    // Supplying task A's successful qualification run for task B (even with identical fixture)
    // MUST fail closed before a witness can be constructed or published.
    let err_b = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &task_b,
        &run_a,
        "f0643468c".into(),
        None,
    )
    .expect_err("task A's qualification run must be rejected for task B");
    assert!(matches!(
        err_b,
        TaskQualificationError::ManifestBindingMismatch(_)
    ));

    // Supplying task A's run for task C (different fixture) MUST fail closed.
    let err_c = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &task_c,
        &run_a,
        "f0643468c".into(),
        None,
    )
    .expect_err("task A's qualification run must be rejected for task C");
    assert!(matches!(
        err_c,
        TaskQualificationError::ManifestBindingMismatch(_)
    ));

    // Even if top-level run identities are manually overwritten to match task C while retaining
    // task A's verdicts/runs, per-verdict initial_state_digest verification MUST still reject it.
    let mut spoofed_for_c = run_a.clone();
    spoofed_for_c.case_identity = task_c.case_identity();
    spoofed_for_c.fixture_digest = task_c.fixture_digest();
    spoofed_for_c.snapshot_identity = Digest::try_from(task_c.identity().to_owned()).unwrap();
    let err_spoofed = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &task_c,
        &spoofed_for_c,
        "f0643468c".into(),
        None,
    )
    .expect_err("verdicts transplanted from task A must be rejected for task C");
    assert!(matches!(
        err_spoofed,
        TaskQualificationError::ManifestBindingMismatch(_)
    ));

    // Task A paired with its own run still succeeds and publishes cleanly; task B has no witness.
    let input_a = qualification_input_from_manifest_and_run(
        &frozen_dataset.manifest,
        &task_a,
        &run_a,
        "f0643468c".into(),
        None,
    )
    .expect("task A paired with its own run succeeds");
    supervisor
        .publish_qualified_task_witness(&ctx, ProjectId(id("proj-owner")), input_a, Redactor::new())
        .await
        .expect("task A witness publishes");
    assert!(
        supervisor
            .load_qualified_task_witness(
                &ctx,
                ProjectId(id("proj-owner")),
                frozen_dataset.manifest.dataset_id.clone(),
                task_b.case_identity(),
            )
            .await
            .unwrap()
            .is_none()
    );
}
