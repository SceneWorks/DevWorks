use super::*;
use devworks_core::authority::redact::Redactor;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::fingerprint::sha256_hex;
use devworks_core::protocol::provider::Digest;
use devworks_core::protocol::{ProjectId, Revision};
use devworks_core::services::evals::sealed_comparison::*;
use devworks_core::services::evals::training_pilot::{
    QWEN4_OFFICIAL_BASE_CONFIG_SHA256, QWEN4_OFFICIAL_BASE_REPO, QWEN4_OFFICIAL_BASE_REVISION,
};
use devworks_engine::evals::sealed_comparison::{
    EngineSealedComparisonError, SealedComparisonRequest,
};
use devworks_test_support::seed;
use std::collections::BTreeMap;

fn digest(label: &str) -> Digest {
    Digest::try_from(sha256_hex(label.as_bytes())).unwrap()
}

fn digest_ref(label: &str) -> String {
    sha256_digest_ref(label.as_bytes())
}

fn seed_sealed_projects(store: &dyn ApplicationStore) {
    seed::rows(
        store,
        &[
            seed::ProjectSeed::new("proj-owner")
                .name("Owner")
                .created_at(T0),
            seed::ProjectSeed::new("proj-sealed")
                .name("Sealed Eval")
                .created_at(T0),
        ],
        &[],
    )
    .unwrap();
    write(store, |tx| {
        tx.projects().insert_project(&StoredProject {
            id: ProjectId(id("proj-denied")),
            name: "Denied Archived Project".into(),
            description: "Archived project".into(),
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

fn evaluator_ctx(store: &dyn ApplicationStore) -> InvocationContext {
    principal(store, "sealed-evaluator", PrincipalKind::Human)
}

fn native_build(
    tier: BuildQuantizationTier,
    runtime_tag: &str,
    backend: &str,
) -> RuntimeBuildBinding {
    RuntimeBuildBinding {
        quantization_tier: tier,
        runtime_tag: runtime_tag.into(),
        backend: backend.into(),
        externally_merged: false,
    }
}

fn symmetric_exec() -> ArmExecutionSpec {
    ArmExecutionSpec {
        tools: vec![
            "file.read".into(),
            "file.write".into(),
            "git.diff".into(),
            "shell.run".into(),
        ],
        max_turns: 16,
        max_output_tokens: 4096,
        wall_time_budget_ms: 120_000,
        thinking_mode: ThinkingMode::Enabled {
            max_thinking_tokens: 2048,
        },
        role_peers: BTreeMap::from([
            ("planner".into(), "qwen4-base-frozen@rev1".into()),
            ("reviewer".into(), "qwen4-base-frozen@rev1".into()),
        ]),
        max_infra_retries: 2,
        temperature: 0.2,
        top_p: 0.95,
    }
}

fn build_cases(count: usize, split: DatasetSplit) -> Vec<SealedCaseSpec> {
    let workflows = [
        WorkflowKind::Chat,
        WorkflowKind::Coding,
        WorkflowKind::Review,
        WorkflowKind::ToolUse,
    ];
    (0..count)
        .map(|i| SealedCaseSpec {
            case_id: id(&format!("sealed-case-{i:03}")),
            case_identity: digest(&format!("case-identity-{i:03}")),
            lineage_id: id(&format!("lineage-{i:03}")),
            project_id: ProjectId(id("proj-sealed")),
            workflow: workflows[i % workflows.len()],
            split,
            required_seeds: vec![11, 22],
        })
        .collect()
}

fn build_bindings(
    adapter_label: &str,
    split_label: &str,
    evaluated_build: RuntimeBuildBinding,
    offered_build: RuntimeBuildBinding,
) -> SealedComparisonBindings {
    SealedComparisonBindings {
        base_model: BaseModelBinding {
            family: BaseModelFamily::Qwen4Moe,
            repo_id: QWEN4_OFFICIAL_BASE_REPO.into(),
            revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
            config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.into(),
        },
        adapter: AdapterBinding {
            adapter_id: adapter_label.into(),
            adapter_digest: digest_ref(adapter_label),
            peft_config_digest: Some(digest_ref(&format!("{adapter_label}-peft-cfg"))),
            pilot_provenance_digest: Some(digest_ref(&format!("{adapter_label}-pilot-prov"))),
        },
        evaluated_build,
        offered_build,
        sealed_split_manifest_digest: digest_ref(split_label),
        harness_revision: "devworks-harness-2026-12-14-rev1".into(),
        suite_id: id("devworks-sealed-suite"),
        suite_revision: Revision::new(4).unwrap(),
        grader_digest: digest("devworks-sealed-grader-v4"),
    }
}

fn default_thresholds() -> PreregisteredThresholds {
    PreregisteredThresholds {
        confidence_level: 0.95,
        bootstrap_resamples: 1_000,
        min_paired_cases: 16,
        min_coverage: 0.90,
        max_unavailable_rate: 0.10,
        min_correctness_lift: 0.05,
        noninferiority_margin: 0.02,
        max_workflow_regression: 0.05,
        max_broker_refusal_regression: 0.03,
        max_early_completion_regression: 0.03,
    }
}

fn default_efficiency_gate() -> EfficiencyGateSpec {
    EfficiencyGateSpec {
        primary_metric: EfficiencyMetricKind::WallTimeMs,
        min_relative_reduction: 0.15,
        max_wall_time_regression: Some(0.25),
        max_token_regression: Some(0.25),
        max_turns_regression: Some(0.25),
    }
}

fn default_parity_gate() -> BuildParityGateSpec {
    BuildParityGateSpec {
        min_parity_samples: 24,
        max_pass_rate_delta: 0.02,
        max_output_divergence: 0.05,
        max_logit_delta: Some(0.05),
    }
}

fn build_preregistration(
    comparison_id: &str,
    bindings: SealedComparisonBindings,
    cases: Vec<SealedCaseSpec>,
    thresholds: PreregisteredThresholds,
) -> SealedComparisonPreregistration {
    let exec = symmetric_exec();
    let base_arm = FrozenArmConfig {
        arm_kind: ComparisonArmKind::Base,
        frozen_checkpoint_digest: digest_ref("frozen-qwen4-base"),
        mutable_weights: false,
        execution: exec.clone(),
    };
    let adapter_arm = FrozenArmConfig {
        arm_kind: ComparisonArmKind::Adapter,
        frozen_checkpoint_digest: bindings.adapter.adapter_digest.clone(),
        mutable_weights: false,
        execution: exec,
    };
    SealedComparisonPreregistration::build(
        comparison_id,
        bindings,
        base_arm,
        adapter_arm,
        cases,
        thresholds,
        default_efficiency_gate(),
        default_parity_gate(),
        &Redactor::default(),
    )
    .unwrap()
}

fn attempt(
    seed: u64,
    passed: bool,
    wall_time_ms: u64,
    total_tokens: u64,
    turns_used: u16,
    broker_refusal: bool,
    early_completion: bool,
) -> SealedAttemptObservation {
    SealedAttemptObservation {
        seed,
        outcome: if passed {
            SealedAttemptOutcome::Passed {
                turns_used,
                budget_limit: 16,
            }
        } else {
            SealedAttemptOutcome::Failed {
                turns_used,
                budget_limit: 16,
                reason: "grader_mismatch".into(),
            }
        },
        infra_retries_used: 0,
        broker_refusal,
        early_completion,
        wall_time_ms,
        total_tokens,
        turns_used,
    }
}

fn obs_for_arm(
    arm: ComparisonArmKind,
    cases: &[SealedCaseSpec],
    mut make_attempts: impl FnMut(usize, &SealedCaseSpec) -> Vec<SealedAttemptObservation>,
) -> Vec<ArmCaseObservation> {
    cases
        .iter()
        .enumerate()
        .map(|(i, c)| ArmCaseObservation {
            arm,
            case_id: c.case_id.clone(),
            case_identity: c.case_identity.clone(),
            lineage_id: c.lineage_id.clone(),
            project_id: c.project_id.clone(),
            workflow: c.workflow,
            split: c.split,
            attempts: make_attempts(i, c),
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 1. Happy path Qualified via meaningful correctness lift + full bindings + persistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_qualifies_via_correctness_lift_and_persists_full_bindings() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let cases = build_cases(32, DatasetSplit::SealedFinal);
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");
    let bindings = build_bindings("adapter-qwen4-v1", "sealed-split-001", bf16.clone(), bf16);
    let prereg = build_preregistration(
        "cmp-lift-001",
        bindings.clone(),
        cases.clone(),
        default_thresholds(),
    );

    let owner = ProjectId(id("proj-owner"));
    let run_id = id("run-sealed-lift-001");
    let sources = vec![ProjectId(id("proj-sealed"))];

    // Step 1: Preregister before scoring.
    let registered = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner.clone(),
            run_id.clone(),
            sources.clone(),
            prereg.clone(),
            Redactor::default(),
        )
        .await
        .expect("preregistration succeeds");
    assert_eq!(
        registered.preregistration_digest,
        prereg.preregistration_digest
    );

    // Base: 50% pass; Adapter: 87.5% pass across all 4 workflows.
    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        let pass = i % 2 == 0;
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 1200, 1500, 6, false, false))
            .collect()
    });
    let adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        let pass = i % 8 != 7;
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 1150, 1450, 6, false, false))
            .collect()
    });

    // Step 2: Execute comparison and persist report + spent-split ledger.
    let report = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            run_id.clone(),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_obs,
                adapter_observations: adapter_obs,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .expect("sealed comparison succeeds");

    assert_eq!(report.decision, QualificationDecision::Qualified);
    assert_eq!(
        report.qualification_path,
        Some(QualificationPath::MeaningfulCorrectnessLift)
    );
    assert!(report.failed_gates.is_empty());
    assert_eq!(report.bindings, bindings);
    assert_eq!(report.paired_denominators.planned_cases, 32);
    assert_eq!(report.paired_denominators.paired_evaluable_cases, 32);
    assert_eq!(report.paired_denominators.evaluable_seed_pairs, 64);
    assert_eq!(report.paired_denominators.effective_coverage_rate, 1.0);
    assert_eq!(report.workflows.len(), 4);
    assert!(report.workflows.iter().all(|w| w.regression_band_passed));
    assert!(!report.build_parity.parity_required);
    assert!(report.build_parity.parity_passed);

    // Step 3: Reload preregistration, report, and spent-split ledger from `eval_evidence`.
    let loaded_prereg = supervisor
        .load_sealed_comparison_preregistration(&ctx, owner.clone(), run_id.clone())
        .await
        .unwrap()
        .expect("persisted preregistration");
    assert_eq!(loaded_prereg, prereg);

    let loaded_report = supervisor
        .load_sealed_comparison_report(&ctx, owner.clone(), run_id.clone())
        .await
        .unwrap()
        .expect("persisted report");
    assert_eq!(loaded_report, report);
    loaded_report.verify_digest().unwrap();

    let spent = supervisor
        .load_spent_sealed_split(
            &ctx,
            owner.clone(),
            bindings.sealed_split_manifest_digest.clone(),
        )
        .await
        .unwrap()
        .expect("spent sealed split ledger entry");
    assert_eq!(spent.comparison_id, "cmp-lift-001");
    assert_eq!(spent.preregistration_digest, prereg.preregistration_digest);
    assert_eq!(spent.report_digest, report.report_digest);
    assert_eq!(spent.adapter_digest, bindings.adapter.adapter_digest);
    spent.verify_digest().unwrap();

    // A pre-upgrade admission carries only the D5 digest. Look up the unique
    // stored report and refuse absent or duplicate records.
    write(&*store, move |tx| {
        let found = load_unique_sealed_report(tx.evals(), &report.report_digest)?;
        assert_eq!(found, report);
        assert!(load_unique_sealed_report(tx.evals(), &digest_ref("missing")).is_err());
        let duplicate = id("duplicate-sealed-report");
        let mut body = tx
            .evals()
            .eval_evidence(&owner, &run_id, SEALED_COMPARISON_REPORT_EVIDENCE_KEY)?
            .unwrap();
        body["runId"] = serde_json::json!(duplicate);
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: owner.clone(),
            run_id: duplicate,
            key: SEALED_COMPARISON_REPORT_EVIDENCE_KEY.into(),
            body,
            calibration: None,
        })?;
        assert!(load_unique_sealed_report(tx.evals(), &report.report_digest).is_err());
        Ok(())
    })
    .unwrap();
}

// ---------------------------------------------------------------------------
// 2. Happy path Qualified via preregistered noninferiority + efficiency gain
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_qualifies_via_noninferiority_and_efficiency_gain() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    // 200 paired cases with identical 80% correctness (paired Wilson/Tango half-width
    // z^2 / (200 + z^2) = 0.0188 < 0.02 margin) and 30% wall-time/token/turn reduction.
    let cases = build_cases(200, DatasetSplit::SealedFinal);
    let q8 = native_build(BuildQuantizationTier::Q8, "sceneworks-mlx-0.26", "mlx");
    let bindings = build_bindings("adapter-qwen4-fast", "sealed-split-eff-001", q8.clone(), q8);
    let prereg = build_preregistration(
        "cmp-noninf-eff-001",
        bindings,
        cases.clone(),
        default_thresholds(),
    );

    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        let pass = i % 5 != 0;
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 2000, 3000, 10, false, false))
            .collect()
    });
    let adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        let pass = i % 5 != 0;
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 1400, 2100, 7, false, false))
            .collect()
    });

    let report = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-sealed-noninf-eff"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_obs,
                adapter_observations: adapter_obs,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .expect("comparison succeeds");

    assert_eq!(report.decision, QualificationDecision::Qualified);
    assert_eq!(
        report.qualification_path,
        Some(QualificationPath::NoninferiorityWithEfficiencyGain)
    );
    assert!(report.efficiency.meets_gain_threshold);
    assert!(report.efficiency.wall_time_ms.relative_reduction_ci.lower >= 0.15);
    assert!(report.efficiency.total_tokens.relative_reduction > 0.29);
    assert!(report.efficiency.turns_used.relative_reduction > 0.29);
    assert!(report.correctness.delta.abs() < 1e-12);
    assert!(report.correctness.delta_ci.lower >= -0.02);
}

// ---------------------------------------------------------------------------
// 3. NonQualifying via per-workflow, broker-refusal, or early-completion regression
//    even when overall correctness rises
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_nonqualifying_on_workflow_broker_and_early_completion_regressions() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let cases = build_cases(32, DatasetSplit::SealedFinal);
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");

    // (a) Per-workflow regression: Chat/Coding/ToolUse jump +0.50 (overall +0.30!), but Review
    // drops by -0.25 (> max_workflow_regression 0.05) -> MUST be NonQualifying.
    let bindings_wf = build_bindings(
        "adapter-wf-reg",
        "sealed-split-wf-reg",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_wf = build_preregistration(
        "cmp-wf-reg",
        bindings_wf,
        cases.clone(),
        default_thresholds(),
    );
    let base_wf = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        let pass = if c.workflow == WorkflowKind::Review {
            true
        } else {
            i % 2 == 0
        };
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_wf = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        let pass = if c.workflow == WorkflowKind::Review {
            (i / 4) % 4 != 0 // 75% vs 100% -> delta = -0.25!
        } else {
            true
        };
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, pass, 1000, 1200, 6, false, false))
            .collect()
    });
    let report_wf = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-wf-reg"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_wf.clone(),
                expected_preregistration_digest: prereg_wf.preregistration_digest.clone(),
                base_observations: base_wf,
                adapter_observations: adapter_wf,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert!(report_wf.correctness.delta_ci.lower >= 0.05);
    assert_eq!(report_wf.decision, QualificationDecision::NonQualifying);
    assert!(report_wf.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::WorkflowRegression {
            workflow: WorkflowKind::Review,
            ..
        }
    )));

    // (b) Broker refusal regression even when overall correctness lifts strongly.
    let bindings_br = build_bindings(
        "adapter-br-reg",
        "sealed-split-br-reg",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_br = build_preregistration(
        "cmp-br-reg",
        bindings_br,
        cases.clone(),
        default_thresholds(),
    );
    let base_br = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_br = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        let broker_refusal = i % 5 == 0; // 20% refusal vs 0% (> 0.03 max)
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, broker_refusal, false))
            .collect()
    });
    let report_br = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-br-reg"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_br.clone(),
                expected_preregistration_digest: prereg_br.preregistration_digest.clone(),
                base_observations: base_br,
                adapter_observations: adapter_br,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_br.decision, QualificationDecision::NonQualifying);
    assert!(
        report_br
            .failed_gates
            .iter()
            .any(|g| matches!(g, QualificationGateFailure::BrokerRefusalRegression { .. }))
    );

    // (c) Early completion regression even when overall correctness lifts strongly.
    let bindings_ec = build_bindings("adapter-ec-reg", "sealed-split-ec-reg", bf16.clone(), bf16);
    let prereg_ec = build_preregistration(
        "cmp-ec-reg",
        bindings_ec,
        cases.clone(),
        default_thresholds(),
    );
    let base_ec = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_ec = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        let early = i % 4 == 0; // 25% early completion vs 0% (> 0.03 max)
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, early))
            .collect()
    });
    let report_ec = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-ec-reg"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_ec.clone(),
                expected_preregistration_digest: prereg_ec.preregistration_digest.clone(),
                base_observations: base_ec,
                adapter_observations: adapter_ec,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_ec.decision, QualificationDecision::NonQualifying);
    assert!(report_ec.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::EarlyCompletionRegression { .. }
    )));
}

// ---------------------------------------------------------------------------
// 4. Inconclusive (insufficient coverage / infra loss / wide CI) vs
//    ModelBudgetExhausted counted as real model failure
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_distinguishes_infra_loss_inconclusive_from_budget_exhaustion_failure() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let cases = build_cases(20, DatasetSplit::SealedFinal);
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");

    // (a) 25% InfrastructureUnavailable -> coverage drops to 0.75 (< 0.90) & unavailable 0.25 (> 0.10)
    // -> honest Inconclusive.
    let bindings_infra = build_bindings(
        "adapter-infra",
        "sealed-split-infra",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_infra = build_preregistration(
        "cmp-infra",
        bindings_infra,
        cases.clone(),
        default_thresholds(),
    );
    let base_infra = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_infra = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        if i < 5 {
            c.required_seeds
                .iter()
                .map(|&s| SealedAttemptObservation {
                    seed: s,
                    outcome: SealedAttemptOutcome::InfrastructureUnavailable {
                        infra_error_class: InfraErrorClass::InferenceTransport,
                        infra_retries_used: 2,
                        detail: "worker_transport_timeout".into(),
                    },
                    infra_retries_used: 2,
                    broker_refusal: false,
                    early_completion: false,
                    wall_time_ms: 0,
                    total_tokens: 0,
                    turns_used: 0,
                })
                .collect()
        } else {
            c.required_seeds
                .iter()
                .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
                .collect()
        }
    });
    let report_infra = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-infra-inc"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_infra.clone(),
                expected_preregistration_digest: prereg_infra.preregistration_digest.clone(),
                base_observations: base_infra,
                adapter_observations: adapter_infra,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_infra.decision, QualificationDecision::Inconclusive);
    assert_eq!(report_infra.adapter_denominators.unavailable_attempts, 10);
    assert_eq!(
        report_infra
            .adapter_denominators
            .model_budget_exhausted_attempts,
        0
    );
    assert_eq!(
        report_infra.adapter_denominators.total_infra_retries_used,
        20
    );
    assert!(
        report_infra
            .failed_gates
            .iter()
            .any(|g| matches!(g, QualificationGateFailure::InsufficientCoverage { .. }))
    );
    assert!(report_infra.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::ExcessiveInfrastructureLoss { .. }
    )));

    // (b) Exact same 5 cases fail via ModelBudgetExhausted instead of InfrastructureUnavailable:
    // coverage stays 100% (evaluable!), failed_attempts = 10, model_budget_exhausted_attempts = 10.
    // Let all 20 adapter attempts hit ModelBudgetExhausted -> NonQualifying (NOT Inconclusive!).
    let bindings_budget = build_bindings(
        "adapter-budget",
        "sealed-split-budget",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_budget = build_preregistration(
        "cmp-budget",
        bindings_budget,
        cases.clone(),
        default_thresholds(),
    );
    let base_budget = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_budget = obs_for_arm(ComparisonArmKind::Adapter, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| SealedAttemptObservation {
                seed: s,
                outcome: SealedAttemptOutcome::ModelBudgetExhausted {
                    turns_used: 16,
                    budget_limit: 16,
                    tokens_used: 4096,
                    wall_time_ms: 120_000,
                },
                infra_retries_used: 0,
                broker_refusal: false,
                early_completion: false,
                wall_time_ms: 120_000,
                total_tokens: 4096,
                turns_used: 16,
            })
            .collect()
    });
    let report_budget = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-budget-fail"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_budget.clone(),
                expected_preregistration_digest: prereg_budget.preregistration_digest.clone(),
                base_observations: base_budget,
                adapter_observations: adapter_budget,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_budget.decision, QualificationDecision::NonQualifying);
    assert_eq!(report_budget.adapter_denominators.unavailable_attempts, 0);
    assert_eq!(report_budget.adapter_denominators.failed_attempts, 40);
    assert_eq!(
        report_budget
            .adapter_denominators
            .model_budget_exhausted_attempts,
        40
    );
    assert_eq!(
        report_budget.paired_denominators.effective_coverage_rate,
        1.0
    );

    // (c) Wide CI straddling min_correctness_lift (e.g., +0.05 point estimate on 20 cases where
    // lower CI < 0.05 and upper CI >= 0.05, no efficiency gain) -> honest Inconclusive.
    let bindings_wide = build_bindings("adapter-wide", "sealed-split-wide", bf16.clone(), bf16);
    let prereg_wide = build_preregistration(
        "cmp-wide",
        bindings_wide,
        cases.clone(),
        default_thresholds(),
    );
    let base_wide = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i < 10, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_wide = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        // 12/20 pass vs 10/20 pass -> delta = +0.10, but 95% CI includes 0.0..+0.25 -> straddles 0.05!
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i < 12, 1000, 1200, 6, false, false))
            .collect()
    });
    let report_wide = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-wide-ci"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_wide.clone(),
                expected_preregistration_digest: prereg_wide.preregistration_digest.clone(),
                base_observations: base_wide,
                adapter_observations: adapter_wide,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_wide.decision, QualificationDecision::Inconclusive);
    assert!(report_wide.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::ConfidenceIntervalStraddlesBand { .. }
    )));
}

// ---------------------------------------------------------------------------
// 5. Cross-build & externally-merged parity gate (AC3)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_enforces_cross_build_and_externally_merged_parity_gate() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let cases = build_cases(32, DatasetSplit::SealedFinal);
    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 8 != 7, 1000, 1200, 6, false, false))
            .collect()
    });

    let eval_bf16 = native_build(
        BuildQuantizationTier::Bf16,
        "sceneworks-cuda-12.4",
        "candle",
    );
    let offered_q4 = native_build(BuildQuantizationTier::Q4, "sceneworks-mlx-0.26", "mlx");

    // (a) Cross-build WITHOUT parity evidence -> NonQualifying with MissingOrFailedBuildParity.
    let bindings_missing = build_bindings(
        "adapter-cross-1",
        "sealed-split-cross-missing",
        eval_bf16.clone(),
        offered_q4.clone(),
    );
    let prereg_missing = build_preregistration(
        "cmp-cross-missing",
        bindings_missing,
        cases.clone(),
        default_thresholds(),
    );
    let report_missing = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-cross-missing"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_missing.clone(),
                expected_preregistration_digest: prereg_missing.preregistration_digest.clone(),
                base_observations: base_obs.clone(),
                adapter_observations: adapter_obs.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        report_missing.decision,
        QualificationDecision::NonQualifying
    );
    assert!(report_missing.build_parity.parity_required);
    assert!(!report_missing.build_parity.parity_passed);
    assert!(report_missing.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::MissingOrFailedBuildParity { .. }
    )));

    // (b) Externally merged checkpoint WITH out-of-band parity delta -> NonQualifying.
    let eval_merged = RuntimeBuildBinding {
        quantization_tier: BuildQuantizationTier::Q4,
        runtime_tag: "sceneworks-mlx-0.26".into(),
        backend: "mlx".into(),
        externally_merged: true,
    };
    let bindings_merged_bad = build_bindings(
        "adapter-merged-bad",
        "sealed-split-merged-bad",
        eval_merged.clone(),
        offered_q4.clone(),
    );
    let prereg_merged_bad = build_preregistration(
        "cmp-merged-bad",
        bindings_merged_bad.clone(),
        cases.clone(),
        default_thresholds(),
    );
    let bad_parity = BuildParityEvidence {
        offered_build: offered_q4.clone(),
        evaluated_build: eval_merged.clone(),
        base_model: bindings_merged_bad.base_model.clone(),
        base_checkpoint_digest: prereg_merged_bad.base_arm.frozen_checkpoint_digest.clone(),
        adapter_digest: bindings_merged_bad.adapter.adapter_digest.clone(),
        harness_revision: bindings_merged_bad.harness_revision.clone(),
        grader_digest: bindings_merged_bad.grader_digest.clone(),
        sample_count: 32,
        measured_pass_rate_delta: 0.08, // exceeds 0.02 limit!
        measured_output_divergence: 0.02,
        measured_max_logit_delta: Some(0.01),
        parity_evidence_digest: digest_ref("parity-bad-v1"),
    };
    let report_merged_bad = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-merged-bad"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_merged_bad.clone(),
                expected_preregistration_digest: prereg_merged_bad.preregistration_digest.clone(),
                base_observations: base_obs.clone(),
                adapter_observations: adapter_obs.clone(),
                parity_evidence: Some(bad_parity),
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(
        report_merged_bad.decision,
        QualificationDecision::NonQualifying
    );
    assert!(report_merged_bad.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::MissingOrFailedBuildParity { .. }
    )));

    // (c) Cross-build (bf16 -> q4) WITH valid within-limit parity evidence -> Qualified!
    let bindings_ok = build_bindings(
        "adapter-cross-ok",
        "sealed-split-cross-ok",
        eval_bf16.clone(),
        offered_q4.clone(),
    );
    let prereg_ok = build_preregistration(
        "cmp-cross-ok",
        bindings_ok.clone(),
        cases,
        default_thresholds(),
    );
    let good_parity = BuildParityEvidence {
        offered_build: offered_q4,
        evaluated_build: eval_bf16,
        base_model: bindings_ok.base_model.clone(),
        base_checkpoint_digest: prereg_ok.base_arm.frozen_checkpoint_digest.clone(),
        adapter_digest: bindings_ok.adapter.adapter_digest.clone(),
        harness_revision: bindings_ok.harness_revision.clone(),
        grader_digest: bindings_ok.grader_digest.clone(),
        sample_count: 32,
        measured_pass_rate_delta: 0.01,
        measured_output_divergence: 0.02,
        measured_max_logit_delta: Some(0.03),
        parity_evidence_digest: digest_ref("parity-good-v1"),
    };
    let report_ok = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-cross-ok"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg_ok.clone(),
                expected_preregistration_digest: prereg_ok.preregistration_digest.clone(),
                base_observations: base_obs,
                adapter_observations: adapter_obs,
                parity_evidence: Some(good_parity),
            },
            Redactor::default(),
        )
        .await
        .unwrap();
    assert_eq!(report_ok.decision, QualificationDecision::Qualified);
    assert!(report_ok.build_parity.parity_required);
    assert!(report_ok.build_parity.parity_present);
    assert!(report_ok.build_parity.parity_passed);
    assert!(report_ok.failed_gates.is_empty());
}

// ---------------------------------------------------------------------------
// 6. Refusal gates: non-sealed split, arm asymmetry, unpaired lineage/seeds,
//    retry cap exceeded, contaminated trial, secret redaction, spent-split reuse
//    vs fresh split, preregistration tampering, and project scope denial
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_refuses_non_sealed_split_asymmetry_lineage_mismatch_and_spent_split_reuse()
 {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let owner = ProjectId(id("proj-owner"));
    let sources = vec![ProjectId(id("proj-sealed"))];
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");

    // (a) Non-sealed split (`Training`) in observation refused & audited in `eval_evidence`.
    let cases = build_cases(16, DatasetSplit::SealedFinal);
    let bindings = build_bindings(
        "adapter-refuse",
        "sealed-split-refuse-1",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg = build_preregistration(
        "cmp-refuse-split",
        bindings.clone(),
        cases.clone(),
        default_thresholds(),
    );

    let mut base_bad_split = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    base_bad_split[0].split = DatasetSplit::Training;
    let adapter_ok = obs_for_arm(ComparisonArmKind::Adapter, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });

    let err_split = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-refuse-split"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_bad_split,
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_split.comparison_error(),
        Some(SealedComparisonError::NonSealedSplitForbidden {
            split: DatasetSplit::Training,
            ..
        })
    ));
    let audit_digest = err_split
        .audit_digest()
        .cloned()
        .expect("audit digest persisted");
    let loaded_audit = supervisor
        .load_sealed_comparison_refusal(&ctx, owner.clone(), id("run-refuse-split"), audit_digest)
        .await
        .unwrap()
        .expect("refusal audit stored");
    assert_eq!(loaded_audit.reason_code, "non_sealed_split_forbidden");
    // Crucially: refused run MUST NOT have spent the sealed split!
    assert!(
        supervisor
            .load_spent_sealed_split(
                &ctx,
                owner.clone(),
                bindings.sealed_split_manifest_digest.clone()
            )
            .await
            .unwrap()
            .is_none()
    );

    // (b) Arm asymmetry rejected during preregistration & audited.
    let mut asym_prereg = prereg.clone();
    asym_prereg
        .adapter_arm
        .execution
        .tools
        .push("extra.secret_tool".into());
    let err_asym = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-refuse-asym"),
            sources.clone(),
            asym_prereg,
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_asym.comparison_error(),
        Some(SealedComparisonError::ArmAsymmetry { .. })
    ));

    // (c) Mismatched task lineage rejected & audited.
    let mut base_bad_lineage = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    base_bad_lineage[0].lineage_id = id("lineage-tampered-999");
    let err_lineage = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-refuse-lineage"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_bad_lineage,
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_lineage.comparison_error(),
        Some(SealedComparisonError::UnpairedOrMismatchedLineage { .. })
    ));

    // (d) Mismatched seed set rejected & audited.
    let mut base_bad_seed = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    base_bad_seed[0].attempts[1].seed = 9999;
    let err_seed = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-refuse-seed"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_bad_seed,
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_seed.comparison_error(),
        Some(SealedComparisonError::SeedOrAttemptMismatch { .. })
    ));

    // (e) Exceeding symmetric max_infra_retries rejected & audited.
    let mut base_over_retry = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    base_over_retry[0].attempts[0].infra_retries_used = 3; // cap is 2
    let err_retry = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-refuse-retry"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_over_retry,
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_retry.comparison_error(),
        Some(SealedComparisonError::RetryCapExceeded { .. })
    ));

    // (f) Contaminated TrialOutcome rejected by bridge helper.
    let contam = SealedAttemptOutcome::from_trial_outcome(
        ComparisonArmKind::Adapter,
        &cases[0].case_id,
        11,
        &TrialOutcome::Contaminated {
            contaminated_resources: vec![],
            turn: 2,
        },
        None,
        None,
        0,
        0,
        0,
    )
    .unwrap_err();
    assert!(matches!(
        contam,
        SealedComparisonError::ContaminatedTrialDetected { .. }
    ));

    // (g) Run valid comparison #1 on split S1 -> succeeds and permanently spends S1.
    let base_valid = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let report1 = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-spend-s1"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_valid.clone(),
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .expect("first evaluation on S1 succeeds");
    assert_eq!(report1.decision, QualificationDecision::Qualified);

    // (h) Retuned candidate (adapter v2) tries to REUSE spent sealed split S1 -> REFUSED & audited!
    let bindings_retuned_same_split = build_bindings(
        "adapter-retuned-v2",
        "sealed-split-refuse-1", // SAME already-spent split!
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_retuned_same = build_preregistration(
        "cmp-retuned-same-split",
        bindings_retuned_same_split,
        cases.clone(),
        default_thresholds(),
    );
    let err_spent_prereg = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-retuned-same-prereg"),
            sources.clone(),
            prereg_retuned_same.clone(),
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_spent_prereg.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent { .. })
    ));

    let err_spent_run = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-retuned-same-exec"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg_retuned_same.clone(),
                expected_preregistration_digest: prereg_retuned_same.preregistration_digest.clone(),
                base_observations: base_valid.clone(),
                adapter_observations: adapter_ok.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_spent_run.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent { .. })
    ));
    let spent_audit_digest = err_spent_run.audit_digest().cloned().unwrap();
    let spent_audit = supervisor
        .load_sealed_comparison_refusal(
            &ctx,
            owner.clone(),
            id("run-retuned-same-exec"),
            spent_audit_digest,
        )
        .await
        .unwrap()
        .expect("spent-split refusal audited");
    assert_eq!(spent_audit.reason_code, "sealed_split_already_spent");

    // (i) Retuned candidate (adapter v2) evaluates on a FRESH sealed split S2 -> SUCCEEDS!
    let bindings_fresh_split = build_bindings(
        "adapter-retuned-v2",
        "sealed-split-fresh-2", // NEW sealed split digest!
        bf16.clone(),
        bf16,
    );
    let prereg_fresh = build_preregistration(
        "cmp-retuned-fresh-split",
        bindings_fresh_split,
        cases.clone(),
        default_thresholds(),
    );
    let report_fresh = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-retuned-fresh-s2"),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: prereg_fresh.clone(),
                expected_preregistration_digest: prereg_fresh.preregistration_digest.clone(),
                base_observations: base_valid,
                adapter_observations: adapter_ok,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .expect("retuned candidate succeeds on fresh sealed split S2");
    assert_eq!(report_fresh.decision, QualificationDecision::Qualified);

    // (j) Denied/archived project scope refused with StorageError::ScopeDenied.
    let err_scope = supervisor
        .preregister_sealed_comparison(
            &ctx,
            ProjectId(id("proj-denied")),
            id("run-scope-denied"),
            sources,
            prereg_fresh,
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_scope,
        EngineSealedComparisonError::Storage(StorageError::ScopeDenied)
    ));
}

#[tokio::test]
async fn sealed_comparison_refuses_preregistration_tampering_and_redacts_secrets_in_refusal_audits()
{
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let owner = ProjectId(id("proj-owner"));
    let sources = vec![ProjectId(id("proj-sealed"))];
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");
    let cases = build_cases(16, DatasetSplit::SealedFinal);
    let bindings = build_bindings("adapter-tamper", "sealed-split-tamper", bf16.clone(), bf16);
    let prereg = build_preregistration(
        "cmp-tamper",
        bindings.clone(),
        cases.clone(),
        default_thresholds(),
    );

    // Preregister under run_id.
    let run_id = id("run-prereg-tamper");
    supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner.clone(),
            run_id.clone(),
            sources.clone(),
            prereg.clone(),
            Redactor::default(),
        )
        .await
        .unwrap();

    // Try to run with relaxed thresholds (different preregistration digest) on the SAME run_id.
    let mut relaxed_thresholds = default_thresholds();
    relaxed_thresholds.min_correctness_lift = 0.01;
    let tampered = build_preregistration("cmp-tamper", bindings, cases.clone(), relaxed_thresholds);
    assert_ne!(
        tampered.preregistration_digest,
        prereg.preregistration_digest
    );

    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });

    let err = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            run_id.clone(),
            sources.clone(),
            SealedComparisonRequest {
                preregistration: tampered.clone(),
                expected_preregistration_digest: tampered.preregistration_digest.clone(),
                base_observations: base_obs.clone(),
                adapter_observations: adapter_obs.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err.comparison_error(),
        Some(SealedComparisonError::PreregistrationDigestMismatch { .. })
    ));

    // Secret in comparison_id is rejected and redacted in the persisted refusal audit.
    let secret_token = "ghp_1234567890abcdef1234567890abcdef1234";
    let mut secret_prereg = prereg.clone();
    secret_prereg.comparison_id = format!("cmp {secret_token}");
    let err_secret = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-secret-redacted"),
            sources,
            secret_prereg,
            Redactor::new(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_secret.comparison_error(),
        Some(SealedComparisonError::SecretDetected)
    ));
    let audit_digest = err_secret.audit_digest().cloned().unwrap();
    let audit = supervisor
        .load_sealed_comparison_refusal(&ctx, owner, id("run-secret-redacted"), audit_digest)
        .await
        .unwrap()
        .expect("sanitized refusal audit persisted");
    let serialized = serde_json::to_string(&audit).unwrap();
    assert!(!serialized.contains(secret_token));
}

// ---------------------------------------------------------------------------
// 7. Cross-project spent-split ledger enforcement without metadata leakage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_refuses_cross_project_spent_split_reuse_without_leaking_metadata() {
    let h = Harness::new();
    let store = h.open();
    seed::rows(
        &*store,
        &[
            seed::ProjectSeed::new("proj-owner-a")
                .name("Owner A")
                .created_at(T0),
            seed::ProjectSeed::new("proj-sealed-a")
                .name("Sealed A")
                .created_at(T0 + 1),
            seed::ProjectSeed::new("proj-owner-b")
                .name("Owner B")
                .created_at(T0 + 2),
            seed::ProjectSeed::new("proj-sealed-b")
                .name("Sealed B")
                .created_at(T0 + 3),
        ],
        &[],
    )
    .unwrap();
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let owner_a = ProjectId(id("proj-owner-a"));
    let sealed_a = ProjectId(id("proj-sealed-a"));
    let owner_b = ProjectId(id("proj-owner-b"));
    let sealed_b = ProjectId(id("proj-sealed-b"));
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");

    let mut cases_a = build_cases(16, DatasetSplit::SealedFinal);
    for c in &mut cases_a {
        c.project_id = sealed_a.clone();
    }
    let bindings_a = build_bindings(
        "adapter-private-alpha",
        "sealed-split-shared-cross-project",
        bf16.clone(),
        bf16.clone(),
    );
    let prereg_a = build_preregistration(
        "cmp-private-alpha-only",
        bindings_a.clone(),
        cases_a.clone(),
        default_thresholds(),
    );
    let base_a = obs_for_arm(ComparisonArmKind::Base, &cases_a, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_a = obs_for_arm(ComparisonArmKind::Adapter, &cases_a, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });

    // Step 1: Project A spends the sealed split.
    let report_a = supervisor
        .run_sealed_comparison(
            &ctx,
            owner_a.clone(),
            id("run-alpha-spend"),
            vec![sealed_a.clone()],
            SealedComparisonRequest {
                preregistration: prereg_a.clone(),
                expected_preregistration_digest: prereg_a.preregistration_digest.clone(),
                base_observations: base_a,
                adapter_observations: adapter_a,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .expect("project A spends sealed split");
    assert_eq!(report_a.decision, QualificationDecision::Qualified);

    // Step 2: Same-project reuse in Project A populates in-scope prior_* metadata.
    let err_same = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner_a.clone(),
            id("run-alpha-same-reuse"),
            vec![sealed_a.clone()],
            prereg_a.clone(),
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_same.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent {
            prior_comparison_id: Some(cmp_id),
            prior_preregistration_digest: Some(prereg_digest),
            prior_adapter_digest: Some(adapter_digest),
            ..
        }) if cmp_id == "cmp-private-alpha-only"
            && prereg_digest == &prereg_a.preregistration_digest
            && adapter_digest == &bindings_a.adapter.adapter_digest
    ));

    // Step 3: Completely disjoint Project B attempts to reuse the exact same sealed split digest
    // via BOTH preregister_sealed_comparison and run_sealed_comparison -> MUST be refused with
    // SealedSplitAlreadySpent AND MUST NOT leak Project A's private metadata!
    let mut cases_b = build_cases(16, DatasetSplit::SealedFinal);
    for c in &mut cases_b {
        c.project_id = sealed_b.clone();
    }
    let bindings_b = build_bindings(
        "adapter-beta-retuned",
        "sealed-split-shared-cross-project", // SAME spent split digest!
        bf16.clone(),
        bf16,
    );
    let prereg_b = build_preregistration(
        "cmp-beta-reuse-attempt",
        bindings_b,
        cases_b.clone(),
        default_thresholds(),
    );
    let base_b = obs_for_arm(ComparisonArmKind::Base, &cases_b, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_b = obs_for_arm(ComparisonArmKind::Adapter, &cases_b, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });

    let err_b_prereg = supervisor
        .preregister_sealed_comparison(
            &ctx,
            owner_b.clone(),
            id("run-beta-prereg-reuse"),
            vec![sealed_b.clone()],
            prereg_b.clone(),
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_b_prereg.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent {
            prior_comparison_id: None,
            prior_preregistration_digest: None,
            prior_adapter_digest: None,
            ..
        })
    ));
    let err_b_prereg_str = err_b_prereg.to_string();
    assert!(!err_b_prereg_str.contains("cmp-private-alpha-only"));
    assert!(!err_b_prereg_str.contains(&prereg_a.preregistration_digest));
    assert!(!err_b_prereg_str.contains(&bindings_a.adapter.adapter_digest));
    assert!(!err_b_prereg_str.contains("proj-owner-a"));
    assert!(!err_b_prereg_str.contains("proj-sealed-a"));

    let err_b_run = supervisor
        .run_sealed_comparison(
            &ctx,
            owner_b.clone(),
            id("run-beta-exec-reuse"),
            vec![sealed_b.clone()],
            SealedComparisonRequest {
                preregistration: prereg_b.clone(),
                expected_preregistration_digest: prereg_b.preregistration_digest.clone(),
                base_observations: base_b.clone(),
                adapter_observations: adapter_b.clone(),
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_b_run.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent {
            prior_comparison_id: None,
            prior_preregistration_digest: None,
            prior_adapter_digest: None,
            ..
        })
    ));
    let audit_b_digest = err_b_run.audit_digest().cloned().unwrap();
    let audit_b = supervisor
        .load_sealed_comparison_refusal(
            &ctx,
            owner_b.clone(),
            id("run-beta-exec-reuse"),
            audit_b_digest,
        )
        .await
        .unwrap()
        .expect("cross-project refusal audit persisted");
    assert_eq!(audit_b.reason_code, "sealed_split_already_spent");
    let audit_b_json = serde_json::to_string(&audit_b).unwrap();
    assert!(!audit_b_json.contains("cmp-private-alpha-only"));
    assert!(!audit_b_json.contains(&prereg_a.preregistration_digest));
    assert!(!audit_b_json.contains(&bindings_a.adapter.adapter_digest));
    assert!(!audit_b_json.contains("proj-owner-a"));
    assert!(!audit_b_json.contains("proj-sealed-a"));

    // Step 4: Even after Project A is archived, scanning across all lifecycles STILL refuses reuse.
    write(&*store, move |tx| {
        for pid in [&owner_a, &sealed_a] {
            let mut proj = tx.projects().project(pid)?.expect("project exists");
            let prev_rev = proj.revision;
            proj.lifecycle = ARCHIVED.into();
            proj.archived_at_ms = Some(T0 + 100);
            proj.revision += 1;
            tx.projects().update_project(&proj, prev_rev)?;
        }
        Ok(())
    })
    .unwrap();
    let err_b_after_archive = supervisor
        .run_sealed_comparison(
            &ctx,
            owner_b,
            id("run-beta-after-alpha-archived"),
            vec![sealed_b],
            SealedComparisonRequest {
                preregistration: prereg_b.clone(),
                expected_preregistration_digest: prereg_b.preregistration_digest.clone(),
                base_observations: base_b,
                adapter_observations: adapter_b,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err_b_after_archive.comparison_error(),
        Some(SealedComparisonError::SealedSplitAlreadySpent {
            prior_comparison_id: None,
            prior_preregistration_digest: None,
            prior_adapter_digest: None,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// 8. Asymmetric observed budget_limit refused & audited without spending split
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_refuses_and_audits_asymmetric_observed_budget_limit() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let owner = ProjectId(id("proj-owner"));
    let sources = vec![ProjectId(id("proj-sealed"))];
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");
    let cases = build_cases(16, DatasetSplit::SealedFinal);
    let bindings = build_bindings(
        "adapter-budget-asym",
        "sealed-split-budget-asym",
        bf16.clone(),
        bf16,
    );
    let prereg = build_preregistration(
        "cmp-budget-asym",
        bindings.clone(),
        cases.clone(),
        default_thresholds(),
    );

    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    let mut adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |_, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
            .collect()
    });
    // Adapter silently ran with budget_limit=32 while preregistered max_turns=16!
    adapter_obs[0].attempts[0].outcome = SealedAttemptOutcome::Passed {
        turns_used: 6,
        budget_limit: 32,
    };

    let err = supervisor
        .run_sealed_comparison(
            &ctx,
            owner.clone(),
            id("run-budget-asym"),
            sources,
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_obs,
                adapter_observations: adapter_obs,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err.comparison_error(),
        Some(SealedComparisonError::ArmAsymmetry { .. })
    ));
    let audit_digest = err.audit_digest().cloned().expect("refusal audited");
    let audit = supervisor
        .load_sealed_comparison_refusal(&ctx, owner.clone(), id("run-budget-asym"), audit_digest)
        .await
        .unwrap()
        .expect("refusal audit loaded");
    assert_eq!(audit.reason_code, "arm_asymmetry");
    assert!(
        supervisor
            .load_spent_sealed_split(&ctx, owner, bindings.sealed_split_manifest_digest)
            .await
            .unwrap()
            .is_none()
    );
}

// ---------------------------------------------------------------------------
// 9. Zero-evaluable planned workflow yields Inconclusive with InsufficientWorkflowCoverage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sealed_comparison_inconclusive_when_single_planned_workflow_has_full_infra_loss() {
    let h = Harness::new();
    let store = h.open();
    seed_sealed_projects(&*store);
    let ctx = evaluator_ctx(&*store);
    let supervisor = EvalSupervisor::new(
        store.clone(),
        Arc::new(EvalService::new(h.ids.clone(), h.clock())),
        vec![],
    );

    let workflows = [
        WorkflowKind::Chat,
        WorkflowKind::Coding,
        WorkflowKind::ToolUse,
    ];
    let cases: Vec<SealedCaseSpec> = (0..40)
        .map(|i| SealedCaseSpec {
            case_id: id(&format!("wf-loss-case-{i:03}")),
            case_identity: digest(&format!("wf-loss-ident-{i:03}")),
            lineage_id: id(&format!("wf-loss-lineage-{i:03}")),
            project_id: ProjectId(id("proj-sealed")),
            workflow: if i < 2 {
                WorkflowKind::Review
            } else {
                workflows[i % workflows.len()]
            },
            split: DatasetSplit::SealedFinal,
            required_seeds: vec![11, 22],
        })
        .collect();
    let bf16 = native_build(BuildQuantizationTier::Bf16, "sceneworks-mlx-0.26", "mlx");
    let bindings = build_bindings(
        "adapter-wf-loss",
        "sealed-split-wf-loss",
        bf16.clone(),
        bf16,
    );
    let prereg =
        build_preregistration("cmp-wf-loss", bindings, cases.clone(), default_thresholds());

    let base_obs = obs_for_arm(ComparisonArmKind::Base, &cases, |i, c| {
        c.required_seeds
            .iter()
            .map(|&s| attempt(s, i % 2 == 0, 1000, 1200, 6, false, false))
            .collect()
    });
    let adapter_obs = obs_for_arm(ComparisonArmKind::Adapter, &cases, |_, c| {
        if c.workflow == WorkflowKind::Review {
            c.required_seeds
                .iter()
                .map(|&s| SealedAttemptObservation {
                    seed: s,
                    outcome: SealedAttemptOutcome::InfrastructureUnavailable {
                        infra_error_class: InfraErrorClass::InferenceTransport,
                        infra_retries_used: 2,
                        detail: "worker_unavailable".into(),
                    },
                    infra_retries_used: 2,
                    broker_refusal: false,
                    early_completion: false,
                    wall_time_ms: 0,
                    total_tokens: 0,
                    turns_used: 0,
                })
                .collect()
        } else {
            c.required_seeds
                .iter()
                .map(|&s| attempt(s, true, 1000, 1200, 6, false, false))
                .collect()
        }
    });

    let report = supervisor
        .run_sealed_comparison(
            &ctx,
            ProjectId(id("proj-owner")),
            id("run-wf-zero-loss"),
            vec![ProjectId(id("proj-sealed"))],
            SealedComparisonRequest {
                preregistration: prereg.clone(),
                expected_preregistration_digest: prereg.preregistration_digest.clone(),
                base_observations: base_obs,
                adapter_observations: adapter_obs,
                parity_evidence: None,
            },
            Redactor::default(),
        )
        .await
        .unwrap();

    assert!(report.paired_denominators.effective_coverage_rate >= 0.90);
    assert!(report.adapter_denominators.unavailable_rate <= 0.10);
    assert_eq!(report.decision, QualificationDecision::Inconclusive);
    assert!(report.failed_gates.iter().any(|g| matches!(
        g,
        QualificationGateFailure::InsufficientWorkflowCoverage {
            workflow: WorkflowKind::Review,
            paired_evaluable: 0,
            planned: 2,
        }
    )));
}

pub(super) fn harness_comparison_registration() -> SealedComparisonPreregistration {
    let bf16 = native_build(BuildQuantizationTier::Bf16, "rsi-runtime", "mlx");
    build_preregistration(
        "rsi-reservation",
        build_bindings("adapter", "rsi-reservation", bf16.clone(), bf16),
        build_cases(32, DatasetSplit::SealedFinal),
        default_thresholds(),
    )
}
