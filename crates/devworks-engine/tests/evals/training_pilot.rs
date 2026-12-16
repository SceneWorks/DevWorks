use super::*;
use devworks_core::{
    authority::redact::Redactor,
    context::PrincipalKind,
    fingerprint::sha256_hex,
    protocol::ProjectId,
    services::evals::training_pilot::{
        BaseModelFamily, BaselineGroupClass, CheckpointStatus, DataPermissionBinding, DatasetSplit,
        DevCandidateEvaluation, EpisodeOutcomeKind, PEFT_ADAPTER_CONFIG_FILENAME,
        PEFT_ADAPTER_WEIGHTS_FILENAME, PilotRefusalAudit, PilotRunConfig, PilotRunStatus,
        PolicyIdentity, QWEN4_OFFICIAL_BASE_CONFIG_SHA256, QWEN4_OFFICIAL_BASE_REPO,
        QWEN4_OFFICIAL_BASE_REVISION, QWEN38_OFFICIAL_BASE_CONFIG_SHA256,
        QWEN38_OFFICIAL_BASE_REPO, QWEN38_OFFICIAL_BASE_REVISION, RESUME_COMPLETE_FILENAME,
        RESUME_OPTIMIZER_FILENAME, RESUME_STATE_FILENAME, ROLLOUT_INTERCHANGE_SCHEMA_VERSION,
        RewardRecord, RolloutDestination, RolloutEpisode, RolloutFinishReason,
        RolloutInterchangeBundle, RolloutTurn, SamplingSupport, SamplingSupportKind, TaskIdentity,
        TemplateIdentity, TrainingBaseSpec, TrainingPilotError, verify_peft_checkpoint_dir,
    },
};
use devworks_engine::evals::training_pilot::{
    BoundedPilotRequest, DeterministicPilotBackend, DevEvaluationRequest, EngineTrainingPilotError,
    GroupedStepOutput, GroupedStepRequest, NativeInferenceProcessBackend, ResumeArtifactPaths,
    TrainingPilotBackend,
};
use devworks_test_support::seed;
use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn hex(seed: &str) -> String {
    sha256_hex(seed.as_bytes())
}

fn dref(seed: &str) -> String {
    format!("sha256:{}", hex(seed))
}

fn seed_pilot_projects(store: &dyn ApplicationStore) {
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
        ],
        &[],
    )
    .unwrap();
    write(store, |tx| {
        tx.projects().insert_project(&StoredProject {
            id: ProjectId(id("proj-denied")),
            name: "Denied Archived Project".into(),
            description: "Archived project excluded from training pilots".into(),
            lifecycle: ARCHIVED.into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: Some(T0),
            archive_epoch: 1,
            archive_stop_pending: false,
            deleted_at_ms: None,
        })
    })
    .unwrap();
}

fn qwen4_template() -> TemplateIdentity {
    TemplateIdentity {
        tokenizer_sha256: hex("dw476-qwen4-tokenizer"),
        chat_template_sha256: hex("dw476-qwen4-chat-template"),
        renderer_id: "core-llm::qwen4::Qwen4ChatTemplate".into(),
        renderer_revision: "runtime-2026.12.1".into(),
    }
}

fn qwen4_policy(version: &str) -> PolicyIdentity {
    PolicyIdentity {
        policy_version: version.into(),
        base_family: BaseModelFamily::Qwen4Moe,
        base_model_repo: QWEN4_OFFICIAL_BASE_REPO.into(),
        base_model_revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
        base_config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.into(),
        adapter_digest: None,
        template: qwen4_template(),
    }
}

fn qwen4_config(pilot_id: &str) -> PilotRunConfig {
    PilotRunConfig::default_qwen4(
        pilot_id,
        format!("job-{pilot_id}"),
        "devworks-dw476-rev1",
        qwen4_template(),
        dref("dw476-train-ds"),
        dref("dw476-dev-ds"),
        "qwen4-35b-a3b-pol-v1",
    )
}

fn make_episode(
    group_id: &str,
    retry: u32,
    task_id: &str,
    policy: &PolicyIdentity,
    score: f64,
    outcome: EpisodeOutcomeKind,
    reproducible: bool,
) -> RolloutEpisode {
    let grader = dref(&format!("grader-{task_id}"));
    RolloutEpisode {
        episode_id: format!("ep-{group_id}-r{retry}"),
        attempt_id: format!("att-ep-{group_id}-r{retry}"),
        group_id: group_id.into(),
        retry_index: retry,
        task: TaskIdentity {
            task_id: task_id.into(),
            case_identity: format!("case-{task_id}"),
            lineage_id: format!("lineage-{task_id}"),
            suite_id: "suite-devworks-coding-v1".into(),
            suite_revision: "1".into(),
            grader_digest: grader.clone(),
            fixture_digest: dref(&format!("fixture-{task_id}")),
            repo_state_digest: dref(&format!("repo-{task_id}")),
            harness_revision: "devworks-harness-2026.12".into(),
            role_digest: dref("role-v1"),
            tool_schema_digest: dref("tools-v1"),
        },
        policy: policy.clone(),
        turns: vec![RolloutTurn {
            turn_index: 0,
            context_epoch: 0,
            attempt_id: format!("att-{group_id}-r{retry}-t0"),
            policy_version: policy.policy_version.clone(),
            prompt_token_ids: vec![101, 102, 103, 104, 105],
            sampled_token_ids: vec![201, 202, 203, 204],
            processed_logprobs: vec![-0.25, -0.5, -0.125, -0.375],
            sampling_support: SamplingSupport {
                support_kind: SamplingSupportKind::TopKTopPFiltered,
                temperature: 0.75,
                top_p: 0.9375,
                top_k: 40,
                presence_penalty: 0.0,
                presence_penalty_generated_only: true,
                repetition_penalty: 1.0,
                repetition_context: 64,
                constraint_digest: None,
            },
            action_mask: vec![0, 0, 0, 0, 0, 1, 1, 1, 1],
            tool_receipts: vec![],
            finish_reason: RolloutFinishReason::Stop,
        }],
        reward: RewardRecord {
            score,
            passed: score >= 1.0,
            grader_digest: grader,
            evidence_digest: dref(&format!("ev-{group_id}-r{retry}-{score}")),
            reproducible,
            outcome_kind: outcome,
        },
    }
}

fn seal_bundle(
    split: DatasetSplit,
    dataset_manifest_digest: String,
    episodes: Vec<RolloutEpisode>,
) -> RolloutInterchangeBundle {
    let mut bundle = RolloutInterchangeBundle {
        schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
        producer_repo: "DevWorks".into(),
        producer_revision: "devworks-dw476-rev1".into(),
        dataset_manifest_digest,
        fixture_digest: String::new(),
        split,
        permissions: DataPermissionBinding {
            training_authorized: true,
            derived_data_authorized: true,
            destination: RolloutDestination::LocalNativeTraining,
            external_use_approved: false,
            permission_digest: dref("perm-local-native"),
            denied_or_quarantined: false,
        },
        episodes,
    };
    bundle.fixture_digest = bundle.compute_fixture_digest().unwrap();
    bundle
}

fn dev_bundle_for(policy: &PolicyIdentity) -> RolloutInterchangeBundle {
    let episodes = vec![
        make_episode(
            "grp-dev-01",
            0,
            "task-dev-holdout-01",
            policy,
            0.5,
            EpisodeOutcomeKind::Completed,
            true,
        ),
        make_episode(
            "grp-dev-01",
            1,
            "task-dev-holdout-01",
            policy,
            1.0,
            EpisodeOutcomeKind::Completed,
            true,
        ),
    ];
    seal_bundle(DatasetSplit::Development, dref("dw476-dev-ds"), episodes)
}

#[test]
fn dw476_ac1_baseline_probe_classifies_usable_flat_invalid_unavailable_and_persists() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let config = qwen4_config("pilot-ac1-probe");
        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let other_policy = qwen4_policy("qwen4-35b-a3b-pol-STALE");

        let mut episodes = Vec::new();
        // 1. Usable: 4 attempts with contrast (0, 1, 0, 1).
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-01-usable",
                r,
                "task-usable-1",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // 2. Flat: 4 attempts all pass (1, 1, 1, 1).
        for r in 0..4 {
            episodes.push(make_episode(
                "grp-02-flat",
                r,
                "task-flat-1",
                &policy,
                1.0,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // 3. Invalid (mixed policy identity inside group).
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-03-invalid-policy",
                r,
                "task-inv-pol",
                if r == 3 { &other_policy } else { &policy },
                s,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // 4. Invalid (contaminated episode).
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-04-invalid-contam",
                r,
                "task-inv-contam",
                &policy,
                s,
                if r == 2 {
                    EpisodeOutcomeKind::Contaminated
                } else {
                    EpisodeOutcomeKind::Completed
                },
                true,
            ));
        }
        // 5. Unavailable (infrastructure failure).
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-05-unavail-infra",
                r,
                "task-unavail-infra",
                &policy,
                s,
                if r == 1 {
                    EpisodeOutcomeKind::InfrastructureFailure
                } else {
                    EpisodeOutcomeKind::Completed
                },
                true,
            ));
        }
        // 6. Unavailable (insufficient attempts: only 2 < min_group_size 4).
        for (r, s) in [(0, 0.0), (1, 1.0)] {
            episodes.push(make_episode(
                "grp-06-unavail-small",
                r,
                "task-unavail-small",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }

        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), episodes);
        let run_id = id("pilot-probe-run-1");
        let res = evals
            .probe_training_pilot_baseline(
                &human,
                owner.clone(),
                run_id.clone(),
                vec![train_proj],
                config,
                policy,
                vec![train_bundle],
                Redactor::new(),
            )
            .await
            .unwrap();

        assert_eq!(res.probe.counts.total, 6);
        assert_eq!(res.probe.counts.usable, 1);
        assert_eq!(res.probe.counts.flat, 1);
        assert_eq!(res.probe.counts.invalid, 2);
        assert_eq!(res.probe.counts.unavailable, 2);
        assert_eq!(res.batch.total_groups, 1);
        assert_eq!(res.batch.groups[0].group_id, "grp-01-usable");
        assert!(res.probe.missing_acceptance_evidence.is_empty());

        // Verify per-group class and reason codes.
        let by_id: std::collections::BTreeMap<_, _> = res
            .probe
            .groups
            .iter()
            .map(|g| (g.group_id.as_str(), g))
            .collect();
        assert_eq!(
            by_id["grp-01-usable"].classification,
            BaselineGroupClass::Usable
        );
        assert!(by_id["grp-01-usable"].sampling_evidence_digest.is_some());
        assert_eq!(by_id["grp-01-usable"].reward_evidence_digests.len(), 4);
        assert_eq!(
            by_id["grp-02-flat"].classification,
            BaselineGroupClass::Flat
        );
        assert_eq!(by_id["grp-02-flat"].reason_code, "flat_reward_variance");
        assert_eq!(
            by_id["grp-03-invalid-policy"].classification,
            BaselineGroupClass::Invalid
        );
        assert_eq!(
            by_id["grp-03-invalid-policy"].reason_code,
            "policy_identity_mismatch"
        );
        assert_eq!(
            by_id["grp-04-invalid-contam"].classification,
            BaselineGroupClass::Invalid
        );
        assert_eq!(
            by_id["grp-04-invalid-contam"].reason_code,
            "contaminated_episode"
        );
        assert_eq!(
            by_id["grp-05-unavail-infra"].classification,
            BaselineGroupClass::Unavailable
        );
        assert_eq!(
            by_id["grp-05-unavail-infra"].reason_code,
            "infrastructure_failure"
        );
        assert_eq!(
            by_id["grp-06-unavail-small"].classification,
            BaselineGroupClass::Unavailable
        );
        assert_eq!(
            by_id["grp-06-unavail-small"].reason_code,
            "insufficient_group_size"
        );

        // Verify durable reload from `eval_evidence`.
        let loaded = evals
            .load_training_pilot_probe(&human, owner, run_id)
            .await
            .unwrap()
            .expect("probe report persisted in eval_evidence");
        assert_eq!(loaded, res.probe);
    });
}

#[test]
fn dw476_ac1_qwen4_and_qwen38_config_parity_and_qwen38_dry_run_batch_from_recorded_fixture() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        // Load the real recorded DW-475 fixture (`devworks.rollout_interchange.v1`).
        let fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/dw475_rollout_interchange_v1.json");
        let fixture_text = fs::read_to_string(&fixture_path).unwrap();
        let mut fixture_bundle: RolloutInterchangeBundle =
            serde_json::from_str(&fixture_text).unwrap();

        // Extract the recorded Qwen 3.8 episodes (preserving exact recorded tokens/logprobs/masks/rewards)
        // and bind to the pinned official Qwen3.8-27B base spec.
        let mut qwen38_episodes: Vec<RolloutEpisode> = fixture_bundle
            .episodes
            .into_iter()
            .filter(|e| e.policy.base_family == BaseModelFamily::Qwen38Dense)
            .collect();
        assert_eq!(qwen38_episodes.len(), 2);
        for ep in &mut qwen38_episodes {
            ep.policy.base_model_repo = QWEN38_OFFICIAL_BASE_REPO.into();
            ep.policy.base_model_revision = QWEN38_OFFICIAL_BASE_REVISION.into();
            ep.policy.base_config_sha256 = QWEN38_OFFICIAL_BASE_CONFIG_SHA256.into();
        }
        let q38_policy = qwen38_episodes[0].policy.clone();
        fixture_bundle.episodes = qwen38_episodes;
        fixture_bundle.fixture_digest = fixture_bundle.compute_fixture_digest().unwrap();

        // Start from the exact default Qwen4 run config and swap ONLY the base model input to Qwen 3.8.
        let mut q4_cfg = qwen4_config("pilot-qwen-parity");
        q4_cfg.train_dataset_manifest_digest = fixture_bundle.dataset_manifest_digest.clone();
        q4_cfg.grouping.min_group_size = 2;
        q4_cfg.grpo.group_size = 2;
        q4_cfg.validate(&Redactor::new()).unwrap();

        let q38_cfg = q4_cfg.with_base_model(
            TrainingBaseSpec::official_qwen38(),
            q38_policy.template.clone(),
            q38_policy.policy_version.clone(),
        );
        q38_cfg.validate(&Redactor::new()).unwrap();
        assert_eq!(q38_cfg.base.repo_id, QWEN38_OFFICIAL_BASE_REPO);
        assert_eq!(q38_cfg.caps, q4_cfg.caps);
        assert_eq!(q38_cfg.optimizer, q4_cfg.optimizer);

        // Build the Qwen 3.8 dry-run GRPO batch twice -> MUST be byte-identical & deterministic
        // without launching any training run!
        let batch_a = evals
            .build_training_pilot_dry_run_batch(
                &human,
                owner.clone(),
                vec![train_proj.clone()],
                q38_cfg.clone(),
                q38_policy.clone(),
                vec![fixture_bundle.clone()],
                Redactor::new(),
            )
            .await
            .unwrap();
        let batch_b = evals
            .build_training_pilot_dry_run_batch(
                &human,
                owner,
                vec![train_proj],
                q38_cfg,
                q38_policy,
                vec![fixture_bundle],
                Redactor::new(),
            )
            .await
            .unwrap();

        assert_eq!(batch_a, batch_b);
        assert_eq!(batch_a.batch_digest, batch_b.batch_digest);
        assert_eq!(
            batch_a.canonical_json().unwrap(),
            batch_b.canonical_json().unwrap()
        );
        assert_eq!(batch_a.base.family, BaseModelFamily::Qwen38Dense);
        assert_eq!(batch_a.total_groups, 1);
        assert_eq!(batch_a.total_episodes, 2);
        assert_eq!(batch_a.groups[0].group_id, "grp-qwen38-parser-01");
        assert!(batch_a.total_trainable_tokens > 0);
    });
}

#[test]
fn dw476_ac1_refuses_sealed_final_split_caps_contamination_and_persists_refusal_audits() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let usable_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-usable",
                    r,
                    "task-train-1",
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let train_bundle = seal_bundle(
            DatasetSplit::Training,
            dref("dw476-train-ds"),
            usable_eps.clone(),
        );
        let dev_bundle = dev_bundle_for(&policy);
        let backend: Arc<dyn TrainingPilotBackend> =
            Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe));

        // 1. SealedFinal in dev_bundle MUST be refused AND persist a sanitized refusal audit.
        let mut sealed_dev = dev_bundle.clone();
        sealed_dev.split = DatasetSplit::SealedFinal;
        sealed_dev.fixture_digest = sealed_dev.compute_fixture_digest().unwrap();
        let run_sealed = id("run-sealed-dev");
        let cfg = qwen4_config("pilot-sealed-dev");
        let err = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: run_sealed.clone(),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: sealed_dev,
                    artifact_root: h.root.join("sealed-dev-out"),
                    resume_from: None,
                },
                Arc::clone(&backend),
                Redactor::new(),
            )
            .await
            .expect_err("SealedFinal dev split MUST fail closed");
        assert!(matches!(
            err,
            EngineTrainingPilotError::Pilot(TrainingPilotError::SealedFinalSplitForbidden)
        ));
        assert!(
            evals
                .load_training_pilot_receipt(&human, owner.clone(), run_sealed.clone())
                .await
                .unwrap()
                .is_none()
        );
        let expected_audit = PilotRefusalAudit::build(
            run_sealed.clone(),
            &cfg.pilot_id,
            vec![train_proj.clone()],
            "sealed_final_split_forbidden",
            TrainingPilotError::SealedFinalSplitForbidden.to_string(),
            &Redactor::new(),
        )
        .unwrap();
        let loaded_audit = evals
            .load_training_pilot_refusal(
                &human,
                owner.clone(),
                run_sealed,
                expected_audit.audit_digest,
            )
            .await
            .unwrap()
            .expect("refusal audit persisted in eval_evidence");
        assert_eq!(loaded_audit.reason_code, "sealed_final_split_forbidden");

        // 2. Train/dev split contamination (shared case_identity) MUST be refused.
        let mut contaminated_dev = seal_bundle(
            DatasetSplit::Development,
            dref("dw476-dev-ds"),
            vec![make_episode(
                "grp-dev-overlap",
                0,
                "task-train-1", // same case_identity & lineage_id as train_bundle!
                &policy,
                1.0,
                EpisodeOutcomeKind::Completed,
                true,
            )],
        );
        contaminated_dev.fixture_digest = contaminated_dev.compute_fixture_digest().unwrap();
        let err_contam = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-split-contam"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: contaminated_dev,
                    artifact_root: h.root.join("contam-out"),
                    resume_from: None,
                },
                Arc::clone(&backend),
                Redactor::new(),
            )
            .await
            .expect_err("train/dev split overlap MUST fail closed");
        assert!(matches!(
            err_contam,
            EngineTrainingPilotError::Pilot(TrainingPilotError::SplitContamination(_))
        ));

        // 3. Pre-dispatch spend cap exceeded MUST fail closed before dispatch.
        let mut tight_spend_cfg = qwen4_config("pilot-tight-spend");
        tight_spend_cfg.caps.max_spend_usd = 0.05; // 120s @ $4.5/hr = $0.15 > $0.05
        let err_cap = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-cap-exceeded"),
                    source_projects: vec![train_proj.clone()],
                    config: tight_spend_cfg,
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("cap-exceeded-out"),
                    resume_from: None,
                },
                Arc::clone(&backend),
                Redactor::new(),
            )
            .await
            .expect_err("exceeded pre-dispatch spend cap MUST fail closed");
        assert!(matches!(
            err_cap,
            EngineTrainingPilotError::Pilot(TrainingPilotError::PreDispatchCapExceeded { .. })
        ));

        // 4. Mid-run GPU cap stops cleanly after step 1 without exceeding max_gpu_seconds.
        let mut mid_cap_cfg = qwen4_config("pilot-mid-cap");
        mid_cap_cfg.caps.max_steps = 4;
        mid_cap_cfg.caps.estimated_gpu_seconds_per_step = 100;
        mid_cap_cfg.caps.max_gpu_seconds = 150; // allows step 1 (100s), blocks step 2 (200s > 150s)
        let mut two_group_eps = usable_eps;
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            two_group_eps.push(make_episode(
                "grp-usable-2",
                r,
                "task-train-2",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        let two_group_bundle = seal_bundle(
            DatasetSplit::Training,
            dref("dw476-train-ds"),
            two_group_eps,
        );
        let mid_backend = Arc::new(
            DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe).with_step_gpu_seconds(100),
        );
        let mid_exec = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-mid-cap"),
                    source_projects: vec![train_proj],
                    config: mid_cap_cfg,
                    expected_policy: policy,
                    train_bundles: vec![two_group_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("mid-cap-out"),
                    resume_from: None,
                },
                mid_backend,
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(mid_exec.receipt.steps_completed, 1);
        assert_eq!(mid_exec.receipt.consumed_gpu_seconds, 100);
        assert!(matches!(
            mid_exec.receipt.status,
            PilotRunStatus::StoppedCapExhausted { ref cap, .. } if cap == "max_gpu_seconds"
        ));
    });
}

#[test]
fn dw476_ac1_committed_only_resume_and_refusal_of_uncommitted_corrupt_mismatched_state() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy_v1 = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let mut cfg = qwen4_config("pilot-resume");
        cfg.caps.max_steps = 2;

        // Run step 1 to produce a genuine committed resume bundle + paired PEFT checkpoint.
        let g1_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-step1",
                    r,
                    "task-resume-1",
                    &policy_v1,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g1_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g1_eps);
        let dev_bundle = dev_bundle_for(&policy_v1);
        let backend1 = Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe));
        let step1_root = h.root.join("resume-step1");
        let exec1 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-step1"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![g1_bundle],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: step1_root.clone(),
                    resume_from: None,
                },
                backend1,
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(exec1.receipt.steps_completed, 1);
        let step1_peft = PathBuf::from(
            &exec1.provenance.training.step_ledger[0]
                .peft_receipt
                .peft_dir,
        );
        let step1_resume = PathBuf::from(
            &exec1.provenance.training.step_ledger[0]
                .resume_receipt
                .resume_dir,
        );
        let step1_cd = exec1.provenance.training.step_ledger[0]
            .resume_receipt
            .checkpoint_digest
            .clone();
        let post_step1_pv = exec1.provenance.training.step_ledger[0]
            .post_step_policy_version
            .clone();

        // Build step 2 bundle sampled under post_step1_pv.
        let policy_v2 = qwen4_policy(&post_step1_pv);
        let g2_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-step2",
                    r,
                    "task-resume-2",
                    &policy_v2,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g2_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g2_eps);

        // Positive: resume cleanly from committed step-1 state -> advances to step 2.
        let backend2 = Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe));
        let exec2 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-step2"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v2.clone(),
                    train_bundles: vec![g2_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("resume-step2"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft.clone(),
                        resume_dir: step1_resume.clone(),
                        expected_checkpoint_digest: Some(step1_cd.clone()),
                        expected_policy_version: Some(post_step1_pv.clone()),
                    }),
                },
                backend2,
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(exec2.receipt.steps_completed, 2);
        assert_eq!(
            exec2
                .provenance
                .training
                .resumed_from_checkpoint_digest
                .as_deref(),
            Some(step1_cd.as_str())
        );

        // Negative 1: Missing `complete.json` (partial uncommitted crash) MUST fail closed.
        let partial_dir = h.root.join("resume-partial-missing-complete");
        fs::create_dir_all(&partial_dir).unwrap();
        for fname in [
            RESUME_STATE_FILENAME,
            RESUME_OPTIMIZER_FILENAME,
            "policy_state.json",
        ] {
            fs::copy(step1_resume.join(fname), partial_dir.join(fname)).unwrap();
        }
        let err_partial = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-fail-partial"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v2.clone(),
                    train_bundles: vec![g2_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-fail-partial"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft.clone(),
                        resume_dir: partial_dir,
                        expected_checkpoint_digest: None,
                        expected_policy_version: None,
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("uncommitted resume without complete.json MUST fail closed");
        assert!(matches!(
            err_partial,
            EngineTrainingPilotError::Pilot(TrainingPilotError::IncompleteResumeState { .. })
        ));

        // Negative 2: Non-committed status (`partial`) even with valid complete.json MUST fail closed.
        let status_partial_dir = h.root.join("resume-status-partial");
        fs::create_dir_all(&status_partial_dir).unwrap();
        for fname in [
            RESUME_STATE_FILENAME,
            RESUME_OPTIMIZER_FILENAME,
            "policy_state.json",
            RESUME_COMPLETE_FILENAME,
        ] {
            fs::copy(step1_resume.join(fname), status_partial_dir.join(fname)).unwrap();
        }
        let mut st_val: serde_json::Value = serde_json::from_slice(
            &fs::read(status_partial_dir.join(RESUME_STATE_FILENAME)).unwrap(),
        )
        .unwrap();
        st_val["status"] = serde_json::json!("partial");
        let new_st_bytes = serde_json::to_vec(&st_val).unwrap();
        fs::write(
            status_partial_dir.join(RESUME_STATE_FILENAME),
            &new_st_bytes,
        )
        .unwrap();
        // Re-sign complete.json so SHA-256 checks pass and the status check specifically fires!
        let mut mf: devworks_core::services::evals::training_pilot::ResumeManifest =
            serde_json::from_slice(
                &fs::read(status_partial_dir.join(RESUME_COMPLETE_FILENAME)).unwrap(),
            )
            .unwrap();
        mf.files.get_mut(RESUME_STATE_FILENAME).unwrap().size_bytes = new_st_bytes.len() as u64;
        mf.files.get_mut(RESUME_STATE_FILENAME).unwrap().sha256 = sha256_hex(&new_st_bytes);
        mf.checkpoint_digest =
            devworks_core::services::evals::training_pilot::compute_checkpoint_digest(
                &mf.schema_version,
                &mf.files,
            )
            .unwrap();
        fs::write(
            status_partial_dir.join(RESUME_COMPLETE_FILENAME),
            serde_json::to_vec(&mf).unwrap(),
        )
        .unwrap();
        let err_status = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-fail-status"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v2.clone(),
                    train_bundles: vec![g2_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-fail-status"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft.clone(),
                        resume_dir: status_partial_dir,
                        expected_checkpoint_digest: None,
                        expected_policy_version: None,
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("Partial status checkpoint MUST fail closed");
        assert!(matches!(
            err_status,
            EngineTrainingPilotError::Pilot(TrainingPilotError::NonCommittedResumeStatus {
                status: CheckpointStatus::Partial,
                ..
            })
        ));

        // Negative 3: Tampered optimizer_state.safetensors byte MUST fail closed.
        let tampered_opt_dir = h.root.join("resume-tampered-opt");
        fs::create_dir_all(&tampered_opt_dir).unwrap();
        for fname in [
            RESUME_STATE_FILENAME,
            RESUME_OPTIMIZER_FILENAME,
            "policy_state.json",
            RESUME_COMPLETE_FILENAME,
        ] {
            fs::copy(step1_resume.join(fname), tampered_opt_dir.join(fname)).unwrap();
        }
        let mut opt_bytes = fs::read(tampered_opt_dir.join(RESUME_OPTIMIZER_FILENAME)).unwrap();
        let last = opt_bytes.len() - 1;
        opt_bytes[last] ^= 0xFF;
        fs::write(tampered_opt_dir.join(RESUME_OPTIMIZER_FILENAME), &opt_bytes).unwrap();
        let err_tampered = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-fail-tampered"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v2.clone(),
                    train_bundles: vec![g2_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-fail-tampered"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft.clone(),
                        resume_dir: tampered_opt_dir,
                        expected_checkpoint_digest: None,
                        expected_policy_version: None,
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("tampered optimizer_state MUST fail closed");
        assert!(matches!(
            err_tampered,
            EngineTrainingPilotError::Pilot(TrainingPilotError::CorruptResumeState { .. })
        ));

        // Negative 4: Mismatched expected policy version MUST fail closed.
        let err_pol = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-resume-fail-policy"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy_v2,
                    train_bundles: vec![g2_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("out-fail-policy"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft,
                        resume_dir: step1_resume,
                        expected_checkpoint_digest: Some(step1_cd),
                        expected_policy_version: Some("wrong-policy-v999".into()),
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("mismatched policy version on resume MUST fail closed");
        assert!(matches!(
            err_pol,
            EngineTrainingPilotError::Pilot(TrainingPilotError::ResumeIdentityConflict { .. })
        ));
    });
}

#[test]
fn dw476_ac2_fresh_grouped_update_mutates_only_target_adapters_selects_dev_checkpoint_and_writes_full_provenance()
 {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));
        let denied_proj = ProjectId(id("proj-denied"));

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-ac2-full");

        // 2 usable groups -> 2 candidate steps. Configure dev evaluation so step 1 beats step 2
        // (0.92 vs 0.70) to prove dev-split selection picks the best candidate, not just the last.
        let mut train_eps = Vec::new();
        for (gid, task_id) in [("grp-a", "task-a"), ("grp-b", "task-b")] {
            for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
                train_eps.push(make_episode(
                    gid,
                    r,
                    task_id,
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                ));
            }
        }
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), train_eps);
        let dev_bundle = dev_bundle_for(&policy);

        let backend = Arc::new(
            DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)
                .with_dev_score_override(1, 0.92, 0.90)
                .with_dev_score_override(2, 0.70, 0.60),
        );
        let run_id = id("run-ac2-full");
        let exec = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: run_id.clone(),
                    source_projects: vec![train_proj],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("ac2-full-out"),
                    resume_from: None,
                },
                backend,
                Redactor::new(),
            )
            .await
            .unwrap();

        assert_eq!(exec.receipt.status, PilotRunStatus::CompletedWithCheckpoint);
        assert_eq!(exec.receipt.steps_completed, 2);
        assert!(exec.receipt.adapter_mutated);
        assert!(exec.receipt.frozen_base_unchanged);
        assert_eq!(
            exec.provenance.model.frozen_base_digest_before,
            exec.provenance.model.frozen_base_digest_after
        );
        // Step 1 won on the development split!
        assert_eq!(exec.provenance.training.selected_candidate_step, Some(1));
        assert_eq!(
            exec.receipt
                .selected_peft_receipt
                .as_ref()
                .unwrap()
                .adapter_digest,
            exec.provenance.training.step_ledger[0]
                .peft_receipt
                .adapter_digest
        );

        // Verify selected PEFT directory contains ONLY `adapter_config.json` and
        // `adapter_model.safetensors` (strictly zero optimizer or resume files).
        let selected_dir = exec.selected_peft_dir.as_ref().unwrap();
        let mut peft_files: Vec<String> = fs::read_dir(selected_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        peft_files.sort();
        assert_eq!(
            peft_files,
            vec![
                PEFT_ADAPTER_CONFIG_FILENAME.to_owned(),
                PEFT_ADAPTER_WEIGHTS_FILENAME.to_owned(),
            ]
        );
        verify_peft_checkpoint_dir(
            selected_dir,
            &cfg.base,
            &cfg.lora,
            exec.receipt.selected_peft_receipt.as_ref(),
        )
        .unwrap();

        // Verify every mutated tensor key belongs strictly to attention, Gated DeltaNet, or shared expert.
        for step in &exec.provenance.training.step_ledger {
            assert_eq!(step.mutated_tensor_keys.len(), 24); // 12 target modules * (lora_A, lora_B)
            for key in &step.mutated_tensor_keys {
                assert!(!key.contains("mlp.experts"));
                assert!(!key.contains("mlp.gate"));
                assert!(!key.contains("indexer"));
                assert!(!key.contains("hyper_connection"));
                assert!(!key.contains("ngram_embedding"));
                assert!(!key.contains("mtp."));
                assert!(!key.contains("visual"));
            }
        }

        // Verify complete provenance manifest fields (model, tokenizer, task, data, training, rights).
        assert!(exec.provenance_manifest_path.is_file());
        assert_eq!(exec.provenance.tokenizer, cfg.template);
        assert_eq!(
            exec.provenance.data.splits_used,
            vec![DatasetSplit::Training, DatasetSplit::Development]
        );
        assert!(exec.provenance.data.sealed_final_excluded);
        assert!(!exec.provenance.task.task_ids.is_empty());
        assert!(!exec.provenance.task.grader_digests.is_empty());
        assert!(exec.provenance.rights.training_authorized);
        assert!(exec.provenance.rights.derived_data_authorized);
        assert!(exec.provenance.rights.redaction_verified);
        assert!(!exec.provenance.rights.denied_or_quarantined);

        // Verify durable reload of probe, receipt, and provenance from `eval_evidence`.
        let loaded_probe = evals
            .load_training_pilot_probe(&human, owner.clone(), run_id.clone())
            .await
            .unwrap()
            .expect("probe persisted");
        let loaded_receipt = evals
            .load_training_pilot_receipt(&human, owner.clone(), run_id.clone())
            .await
            .unwrap()
            .expect("receipt persisted");
        let loaded_prov = evals
            .load_training_pilot_provenance(&human, owner.clone(), run_id)
            .await
            .unwrap()
            .expect("provenance persisted");
        assert_eq!(loaded_probe, exec.probe);
        assert_eq!(loaded_receipt, exec.receipt);
        assert_eq!(loaded_prov, exec.provenance);

        // Verify archived/denied source project fails closed with ScopeDenied.
        let err_denied = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-denied-proj"),
                    source_projects: vec![denied_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("denied-out"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("denied/archived source project MUST fail closed");
        assert!(matches!(
            err_denied,
            EngineTrainingPilotError::Storage(StorageError::ScopeDenied)
        ));
    });
}

struct TamperingBackend {
    inner: DeterministicPilotBackend,
    mutate_frozen_base: bool,
    report_forbidden_tensor: bool,
    leak_optimizer_into_peft: bool,
}

impl TrainingPilotBackend for TamperingBackend {
    fn backend_id(&self) -> &str {
        "tampering-test-backend"
    }

    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
        self.inner.frozen_base_digest()
    }

    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError> {
        let mut out = self.inner.execute_grouped_step(request)?;
        if self.mutate_frozen_base {
            out.frozen_base_digest_after = dref("mutated-frozen-base");
        }
        if self.report_forbidden_tensor {
            out.mutated_tensor_keys.push(
                "base_model.model.model.language_model.layers.0.mlp.experts.down_proj.lora_A.weight"
                    .into(),
            );
        }
        if self.leak_optimizer_into_peft {
            fs::write(
                request.peft_output_dir.join(RESUME_OPTIMIZER_FILENAME),
                b"leaked",
            )
            .unwrap();
        }
        Ok(out)
    }

    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
        self.inner.evaluate_dev_candidate(request)
    }
}

#[test]
fn dw476_ac2_backend_tamper_guards_fail_closed_on_frozen_base_or_unexpected_tensor_or_peft_leak() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));
        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-tamper");
        let eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-t",
                    r,
                    "task-t",
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), eps);
        let dev_bundle = dev_bundle_for(&policy);

        // 1. Frozen base mutated -> FrozenBaseMutated.
        let b1 = Arc::new(TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: true,
            report_forbidden_tensor: false,
            leak_optimizer_into_peft: false,
        });
        let err1 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-tamper-frozen"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("tamper-1"),
                    resume_from: None,
                },
                b1,
                Redactor::new(),
            )
            .await
            .expect_err("mutated frozen base MUST fail closed");
        assert!(matches!(
            err1,
            EngineTrainingPilotError::Pilot(TrainingPilotError::FrozenBaseMutated { .. })
        ));

        // 2. Routed expert tensor mutated -> UnsupportedOrFrozenTarget.
        let b2 = Arc::new(TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: false,
            report_forbidden_tensor: true,
            leak_optimizer_into_peft: false,
        });
        let err2 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-tamper-tensor"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("tamper-2"),
                    resume_from: None,
                },
                b2,
                Redactor::new(),
            )
            .await
            .expect_err("routed expert mutation MUST fail closed");
        assert!(matches!(
            err2,
            EngineTrainingPilotError::Pilot(TrainingPilotError::UnsupportedOrFrozenTarget { .. })
        ));

        // 3. Optimizer file leaked into PEFT directory -> PeftVerificationFailed.
        let b3 = Arc::new(TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: false,
            report_forbidden_tensor: false,
            leak_optimizer_into_peft: true,
        });
        let err3 = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-tamper-leak"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("tamper-3"),
                    resume_from: None,
                },
                b3,
                Redactor::new(),
            )
            .await
            .expect_err("optimizer state leaked into PEFT dir MUST fail closed");
        assert!(matches!(
            err3,
            EngineTrainingPilotError::Pilot(TrainingPilotError::PeftVerificationFailed(_))
        ));
    });
}

struct CountingBackend {
    inner: DeterministicPilotBackend,
    step_calls: AtomicUsize,
}

impl TrainingPilotBackend for CountingBackend {
    fn backend_id(&self) -> &str {
        self.inner.backend_id()
    }

    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
        self.inner.frozen_base_digest()
    }

    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError> {
        self.step_calls.fetch_add(1, Ordering::SeqCst);
        self.inner.execute_grouped_step(request)
    }

    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
        self.inner.evaluate_dev_candidate(request)
    }
}

#[test]
fn dw476_ac3_zero_eligible_groups_stops_cleanly_with_rejection_counts_and_missing_acceptance_evidence()
 {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-ac3-zero-usable");

        let mut episodes = Vec::new();
        // Flat group (all 0.0)
        for r in 0..4 {
            episodes.push(make_episode(
                "grp-flat",
                r,
                "task-flat",
                &policy,
                0.0,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // Invalid group (unreproducible reward)
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-invalid",
                r,
                "task-invalid",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                r != 1,
            ));
        }
        // Unavailable group (budget exhausted)
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(make_episode(
                "grp-unavail",
                r,
                "task-unavail",
                &policy,
                s,
                if r == 0 {
                    EpisodeOutcomeKind::BudgetExhausted
                } else {
                    EpisodeOutcomeKind::Completed
                },
                true,
            ));
        }

        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), episodes);
        let dev_bundle = dev_bundle_for(&policy);
        let backend = Arc::new(CountingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            step_calls: AtomicUsize::new(0),
        });
        let run_id = id("run-ac3-zero-usable");
        let exec = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: run_id.clone(),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("ac3-zero-out"),
                    resume_from: None,
                },
                Arc::clone(&backend) as Arc<dyn TrainingPilotBackend>,
                Redactor::new(),
            )
            .await
            .unwrap();

        assert_eq!(exec.receipt.status, PilotRunStatus::StoppedNoEligibleGroups);
        assert_eq!(backend.step_calls.load(Ordering::SeqCst), 0);
        assert!(!exec.receipt.adapter_mutated);
        assert!(exec.receipt.frozen_base_unchanged);
        assert_eq!(exec.receipt.steps_completed, 0);
        assert_eq!(exec.receipt.consumed_gpu_seconds, 0);
        assert_eq!(exec.receipt.consumed_spend_usd, 0.0);
        assert!(exec.selected_peft_dir.is_none());
        assert!(exec.receipt.selected_peft_receipt.is_none());
        assert!(!h.root.join("ac3-zero-out").join("selected_peft").exists());

        // Exact rejection counts and concrete reason codes.
        assert_eq!(exec.receipt.baseline_counts.total, 3);
        assert_eq!(exec.receipt.baseline_counts.usable, 0);
        assert_eq!(exec.receipt.baseline_counts.flat, 1);
        assert_eq!(exec.receipt.baseline_counts.invalid, 1);
        assert_eq!(exec.receipt.baseline_counts.unavailable, 1);
        assert_eq!(
            exec.receipt.rejection_breakdown.get("flat_reward_variance"),
            Some(&1)
        );
        assert_eq!(
            exec.receipt
                .rejection_breakdown
                .get("unreproducible_reward"),
            Some(&1)
        );
        assert_eq!(
            exec.receipt.rejection_breakdown.get("budget_exhausted"),
            Some(&1)
        );
        assert!(
            exec.receipt.missing_acceptance_evidence.len() >= 3,
            "missing_acceptance_evidence must explicitly identify all missing items: {:?}",
            exec.receipt.missing_acceptance_evidence
        );

        // Verify persisted receipt reloads cleanly from `eval_evidence`.
        let loaded = evals
            .load_training_pilot_receipt(&human, owner, run_id)
            .await
            .unwrap()
            .expect("zero-eligible stop receipt persisted");
        assert_eq!(loaded, exec.receipt);
    });
}

#[test]
fn dw476_tools_configs_parse_into_rust_schema_and_secret_and_overlap_refusals_hold() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let q4_text =
        fs::read_to_string(repo_root.join("tools/training-pilot/configs/qwen4-35b-a3b-pilot.json"))
            .unwrap();
    let q38_text =
        fs::read_to_string(repo_root.join("tools/training-pilot/configs/qwen38-27b-dry-run.json"))
            .unwrap();

    let q4_cfg: PilotRunConfig = serde_json::from_str(&q4_text).unwrap();
    let q38_cfg: PilotRunConfig = serde_json::from_str(&q38_text).unwrap();
    let redactor = Redactor::new();
    q4_cfg.validate(&redactor).unwrap();
    q38_cfg.validate(&redactor).unwrap();

    let q4_job = q4_cfg.to_native_training_job_spec().unwrap();
    let q38_job = q38_cfg.to_native_training_job_spec().unwrap();
    assert_eq!(q4_job.base.repo_id, QWEN4_OFFICIAL_BASE_REPO);
    assert_eq!(q38_job.base.repo_id, QWEN38_OFFICIAL_BASE_REPO);
    let q4_rust_digest = q4_job.identity_digest().unwrap();
    let q38_rust_digest = q38_job.identity_digest().unwrap();
    assert!(q4_rust_digest.starts_with("sha256:"));
    assert!(q38_rust_digest.starts_with("sha256:"));

    // Exact bit-for-bit Rust <-> Python `job_identity_digest` parity on both pinned configs.
    let pilot_py = repo_root.join("tools/training-pilot/pilot.py");
    for (cfg_rel, rust_digest) in [
        (
            "tools/training-pilot/configs/qwen4-35b-a3b-pilot.json",
            q4_rust_digest,
        ),
        (
            "tools/training-pilot/configs/qwen38-27b-dry-run.json",
            q38_rust_digest,
        ),
    ] {
        let out = Command::new("python3")
            .arg(&pilot_py)
            .arg("validate-config")
            .arg("--config")
            .arg(repo_root.join(cfg_rel))
            .output()
            .expect("python3 pilot.py validate-config");
        assert!(
            out.status.success(),
            "pilot.py failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(
            parsed["job_identity_digest"].as_str(),
            Some(rust_digest.as_str()),
            "Rust and Python job_identity_digest must match bit-for-bit for {cfg_rel}"
        );
    }

    // Overlapping artifact directories fail closed.
    let err_overlap =
        devworks_core::services::evals::training_pilot::ensure_disjoint_artifact_dirs(
            std::path::Path::new("artifacts/out"),
            std::path::Path::new("artifacts/out/resume"),
        )
        .expect_err("nested resume_dir inside peft_dir MUST fail closed");
    assert_eq!(
        err_overlap.reason_code(),
        "overlapping_artifact_directories"
    );

    // Seeded secret inside config fails closed and refusal audit contains zero secret bytes.
    let secret = "sk-live-supersecret-dw476-token-999999999999";
    let mut secret_redactor = Redactor::new();
    secret_redactor.register(secret);
    let mut bad_secret_cfg = q4_cfg;
    bad_secret_cfg.pilot_id = format!("pilot-{secret}");
    let err_secret = bad_secret_cfg
        .validate(&secret_redactor)
        .expect_err("secret-bearing config MUST fail closed");
    assert_eq!(err_secret, TrainingPilotError::SecretDetected);
    let audit = PilotRefusalAudit::build(
        id("run-secret"),
        &bad_secret_cfg.pilot_id,
        vec![ProjectId(id("proj-owner"))],
        err_secret.reason_code(),
        err_secret.to_string(),
        &secret_redactor,
    )
    .unwrap();
    assert!(!audit.canonical_json().unwrap().contains(secret));
}

#[test]
fn dw476_resume_and_peft_path_traversal_symlink_and_dangling_symlink_guards() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy_v1 = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-path-guards");
        let g1_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-pg-1",
                    r,
                    "task-pg-1",
                    &policy_v1,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g1_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g1_eps);
        let dev_bundle = dev_bundle_for(&policy_v1);
        let exec1 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-pg-step1"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![g1_bundle],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("pg-step1"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .unwrap();
        let step1_peft = PathBuf::from(
            &exec1.provenance.training.step_ledger[0]
                .peft_receipt
                .peft_dir,
        );
        let step1_resume = PathBuf::from(
            &exec1.provenance.training.step_ledger[0]
                .resume_receipt
                .resume_dir,
        );
        let post_pv = exec1.provenance.training.step_ledger[0]
            .post_step_policy_version
            .clone();
        let policy_v2 = qwen4_policy(&post_pv);
        let g2_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-pg-2",
                    r,
                    "task-pg-2",
                    &policy_v2,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g2_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g2_eps);

        // 1. Parent-dir traversal (`..`) in resume_dir and peft_dir MUST fail closed.
        for (tag, peft_path, resume_path) in [
            (
                "trav-resume",
                step1_peft.clone(),
                step1_resume.join("..").join("step-0001"),
            ),
            (
                "trav-peft",
                step1_peft.join("..").join("peft"),
                step1_resume.clone(),
            ),
        ] {
            let err = evals
                .run_bounded_training_pilot(
                    &human,
                    owner.clone(),
                    BoundedPilotRequest {
                        run_id: id(&format!("run-{tag}")),
                        source_projects: vec![train_proj.clone()],
                        config: cfg.clone(),
                        expected_policy: policy_v2.clone(),
                        train_bundles: vec![g2_bundle.clone()],
                        dev_bundle: dev_bundle.clone(),
                        artifact_root: h.root.join(format!("out-{tag}")),
                        resume_from: Some(ResumeArtifactPaths {
                            peft_dir: peft_path,
                            resume_dir: resume_path,
                            expected_checkpoint_digest: None,
                            expected_policy_version: None,
                        }),
                    },
                    Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                    Redactor::new(),
                )
                .await
                .expect_err("path traversal MUST fail closed");
            assert!(
                matches!(
                    err,
                    EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
                ),
                "expected InvalidField for {tag}, got {err:?}"
            );
        }

        // 2. Symlinked dirs, symlinked files, and dangling symlinks MUST fail closed with SymlinkNotAllowed.
        #[cfg(unix)]
        {
            let link_resume = h.root.join("symlink-resume-dir");
            std::os::unix::fs::symlink(&step1_resume, &link_resume).unwrap();
            let link_peft = h.root.join("symlink-peft-dir");
            std::os::unix::fs::symlink(&step1_peft, &link_peft).unwrap();
            let dangling_resume = h.root.join("dangling-resume-dir");
            std::os::unix::fs::symlink(h.root.join("nonexistent-target-1"), &dangling_resume)
                .unwrap();
            let dangling_peft = h.root.join("dangling-peft-dir");
            std::os::unix::fs::symlink(h.root.join("nonexistent-target-2"), &dangling_peft)
                .unwrap();

            // Resume dir with a symlinked child file (`complete.json` -> real file).
            let child_link_resume = h.root.join("child-link-resume");
            fs::create_dir_all(&child_link_resume).unwrap();
            for fname in [
                RESUME_STATE_FILENAME,
                RESUME_OPTIMIZER_FILENAME,
                "policy_state.json",
            ] {
                fs::copy(step1_resume.join(fname), child_link_resume.join(fname)).unwrap();
            }
            std::os::unix::fs::symlink(
                step1_resume.join(RESUME_COMPLETE_FILENAME),
                child_link_resume.join(RESUME_COMPLETE_FILENAME),
            )
            .unwrap();

            // PEFT dir with a symlinked child file (`adapter_config.json` -> real file).
            let child_link_peft = h.root.join("child-link-peft");
            fs::create_dir_all(&child_link_peft).unwrap();
            fs::copy(
                step1_peft.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
                child_link_peft.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                step1_peft.join(PEFT_ADAPTER_CONFIG_FILENAME),
                child_link_peft.join(PEFT_ADAPTER_CONFIG_FILENAME),
            )
            .unwrap();

            for (tag, peft_path, resume_path) in [
                ("link-resume", step1_peft.clone(), link_resume),
                ("link-peft", link_peft, step1_resume.clone()),
                ("dangling-resume", step1_peft.clone(), dangling_resume),
                ("dangling-peft", dangling_peft, step1_resume.clone()),
                ("child-link-resume", step1_peft.clone(), child_link_resume),
                ("child-link-peft", child_link_peft, step1_resume.clone()),
            ] {
                let err = evals
                    .run_bounded_training_pilot(
                        &human,
                        owner.clone(),
                        BoundedPilotRequest {
                            run_id: id(&format!("run-{tag}")),
                            source_projects: vec![train_proj.clone()],
                            config: cfg.clone(),
                            expected_policy: policy_v2.clone(),
                            train_bundles: vec![g2_bundle.clone()],
                            dev_bundle: dev_bundle.clone(),
                            artifact_root: h.root.join(format!("out-{tag}")),
                            resume_from: Some(ResumeArtifactPaths {
                                peft_dir: peft_path,
                                resume_dir: resume_path,
                                expected_checkpoint_digest: None,
                                expected_policy_version: None,
                            }),
                        },
                        Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                        Redactor::new(),
                    )
                    .await
                    .expect_err("symlink MUST fail closed");
                assert!(
                    matches!(
                        err,
                        EngineTrainingPilotError::Pilot(TrainingPilotError::SymlinkNotAllowed(_))
                    ),
                    "expected SymlinkNotAllowed for {tag}, got {err:?}"
                );
            }
        }
    });
}

#[test]
fn dw476_native_inference_process_backend_end_to_end_handoff_and_dev_eval() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_path_buf();
        let pilot_dir = repo_root.join("tools/training-pilot");
        let calls_log = h.root.join("mock_native_calls.jsonl");
        let mock_script = h.root.join("mock_native_trainer.py");
        let frozen_digest = dref("native-mock-frozen-base");

        // Write a self-contained mock native trainer script exercising both step & dev-eval.
        let script_src = format!(
            r#"#!/usr/bin/env python3
import argparse, hashlib, json, struct, sys
from pathlib import Path

sys.path.insert(0, {pilot_dir:?})
import pilot

LOG_PATH = Path({calls_log:?})
FROZEN_DIGEST = {frozen_digest:?}

def append_log(entry):
    with LOG_PATH.open("a", encoding="utf-8") as f:
        f.write(json.dumps(entry) + "\n")

def sha256_hex(b):
    return hashlib.sha256(b).hexdigest()

def handle_dev_eval(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--job-spec", required=True)
    p.add_argument("--peft-dir", required=True)
    p.add_argument("--dev-bundle", required=True)
    p.add_argument("--step", type=int, required=True)
    p.add_argument("--output-json", required=True)
    args = p.parse_args(argv)
    append_log({{"mode": "dev-eval", "argv": argv, "step": args.step}})

    peft_dir = Path(args.peft_dir)
    cfg_sha = sha256_hex((peft_dir / "adapter_config.json").read_bytes())
    w_sha = sha256_hex((peft_dir / "adapter_model.safetensors").read_bytes())
    adapter_digest = "sha256:" + sha256_hex(f"config_sha256={{cfg_sha}}\nweights_sha256={{w_sha}}\n".encode())
    dev_bundle = json.loads(Path(args.dev_bundle).read_text(encoding="utf-8"))
    mean_score = 0.91 if args.step == 1 else 0.72
    pass_rate = 0.85 if args.step == 1 else 0.50
    evaluated = len(dev_bundle["episodes"])
    payload = {{
        "step": args.step,
        "split": "development",
        "dev_dataset_manifest_digest": dev_bundle["dataset_manifest_digest"],
        "dev_bundle_fixture_digest": dev_bundle["fixture_digest"],
        "adapter_digest": adapter_digest,
        "mean_dev_score": mean_score,
        "pass_rate": pass_rate,
        "evaluated_episodes": evaluated,
    }}
    eval_digest = "sha256:" + sha256_hex(pilot.jcs_canonicalize(payload).encode("utf-8"))
    resp = dict(payload, evaluation_digest=eval_digest)
    Path(args.output_json).write_text(json.dumps(resp), encoding="utf-8")

def handle_step(argv):
    p = argparse.ArgumentParser()
    p.add_argument("--job-spec", required=True)
    p.add_argument("--group-input", required=True)
    p.add_argument("--peft-output-dir", required=True)
    p.add_argument("--resume-output-dir", required=True)
    p.add_argument("--response-out", required=True)
    p.add_argument("--step", type=int, required=True)
    p.add_argument("--optimizer-step", type=int, required=True)
    p.add_argument("--behavior-policy-version", required=True)
    p.add_argument("--post-step-policy-version", required=True)
    p.add_argument("--rng-draw-counter", type=int, required=True)
    p.add_argument("--accepted-groups-so-far", type=int, required=True)
    p.add_argument("--rejected-groups-so-far", type=int, required=True)
    p.add_argument("--flat-reward-groups-so-far", type=int, required=True)
    p.add_argument("--consumed-gpu-seconds-so-far", type=int, required=True)
    p.add_argument("--consumed-spend-usd-so-far", type=float, required=True)
    p.add_argument("--max-gpu-seconds", type=int, required=True)
    p.add_argument("--max-spend-usd", type=float, required=True)
    p.add_argument("--resume-peft-dir")
    p.add_argument("--resume-state-dir")
    args = p.parse_args(argv)
    append_log({{
        "mode": "step",
        "step": args.step,
        "optimizer_step": args.optimizer_step,
        "behavior_policy_version": args.behavior_policy_version,
        "post_step_policy_version": args.post_step_policy_version,
        "rng_draw_counter": args.rng_draw_counter,
        "accepted_groups_so_far": args.accepted_groups_so_far,
        "rejected_groups_so_far": args.rejected_groups_so_far,
        "flat_reward_groups_so_far": args.flat_reward_groups_so_far,
        "consumed_gpu_seconds_so_far": args.consumed_gpu_seconds_so_far,
        "consumed_spend_usd_so_far": args.consumed_spend_usd_so_far,
        "max_gpu_seconds": args.max_gpu_seconds,
        "max_spend_usd": args.max_spend_usd,
        "has_resume": bool(args.resume_peft_dir and args.resume_state_dir),
    }})

    # Verify stale response file was removed before spawn.
    assert not Path(args.response_out).exists(), "stale response-out must be removed before spawn"

    job = json.loads(Path(args.job_spec).read_text(encoding="utf-8"))
    group = json.loads(Path(args.group_input).read_text(encoding="utf-8"))
    peft_dir = Path(args.peft_output_dir)
    resume_dir = Path(args.resume_output_dir)
    peft_dir.mkdir(parents=True, exist_ok=True)
    resume_dir.mkdir(parents=True, exist_ok=True)

    # Write clean PEFT 0.22 output.
    acfg = {{
        "peft_type": "LORA",
        "task_type": "CAUSAL_LM",
        "base_model_name_or_path": job["base"]["repo_id"],
        "revision": job["base"]["revision"],
        "r": job["lora"]["rank"],
        "lora_alpha": job["lora"]["alpha"],
        "use_rslora": job["lora"]["use_rslora"],
        "bias": "none",
        "target_modules": job["lora"]["target_modules"],
        "target_parameters": [],
    }}
    acfg_bytes = pilot.jcs_canonicalize(acfg).encode("utf-8")
    tensors = {{}}
    mutated = []
    for idx, mod in enumerate(job["lora"]["target_modules"]):
        stem = f"base_model.model.model.language_model.layers.0.{{mod}}"
        ka = f"{{stem}}.lora_A.weight"
        kb = f"{{stem}}.lora_B.weight"
        tensors[ka] = [0.01 * (idx + 1) * args.step] * 8
        tensors[kb] = [0.002 * (idx + 1) * args.step] * 8
        mutated.extend([ka, kb])
    w_bytes = pilot.encode_f32_safetensors(tensors)
    (peft_dir / "adapter_config.json").write_bytes(acfg_bytes)
    (peft_dir / "adapter_model.safetensors").write_bytes(w_bytes)
    cfg_sha = sha256_hex(acfg_bytes)
    w_sha = sha256_hex(w_bytes)
    adapter_digest = "sha256:" + sha256_hex(f"config_sha256={{cfg_sha}}\nweights_sha256={{w_sha}}\n".encode())

    # Compute exact SW-F383 job_identity_digest directly from job spec.
    lora = job["lora"]
    opt = job["optimizer"]
    grpo = job["grpo"]
    tpl = job["template"]
    canon_job = {{
        "schema_version": job["schema_version"],
        "job_id": job["job_id"],
        "objective": job["objective"],
        "base": {{
            "family": job["base"]["family"],
            "repo_id": job["base"]["repo_id"],
            "revision": job["base"]["revision"],
            "config_sha256": job["base"]["config_sha256"],
            "build_dtype": job["base"]["build_dtype"],
            "proof_base": bool(job["base"].get("proof_base", False)),
        }},
        "lora": {{
            "rank": lora["rank"],
            "alpha_bits": pilot.canonical_f64_bits(lora["alpha"]),
            "use_rslora": lora["use_rslora"],
            "target_modules": lora["target_modules"],
            "target_parameters": lora.get("target_parameters", []),
            "rank_pattern": {{k: lora["rank_pattern"][k] for k in sorted(lora.get("rank_pattern", {{}}))}},
            "alpha_pattern_bits": {{k: pilot.canonical_f64_bits(lora["alpha_pattern"][k]) for k in sorted(lora.get("alpha_pattern", {{}}))}},
            "init_seed": lora["init_seed"],
        }},
        "template": {{
            "tokenizer_sha256": tpl["tokenizer_sha256"],
            "chat_template_sha256": tpl["chat_template_sha256"],
            "renderer_id": tpl["renderer_id"],
            "renderer_revision": tpl["renderer_revision"],
        }},
        "dataset_digest": job["dataset_digest"],
        "interchange_schema_version": job["interchange_schema_version"],
        "producer_revision": job["producer_revision"],
        "optimizer": {{
            "lr_bits": pilot.canonical_f64_bits(opt["lr"]),
            "beta1_bits": pilot.canonical_f64_bits(opt["beta1"]),
            "beta2_bits": pilot.canonical_f64_bits(opt["beta2"]),
            "eps_bits": pilot.canonical_f64_bits(opt["eps"]),
            "weight_decay_bits": pilot.canonical_f64_bits(opt["weight_decay"]),
            "max_grad_norm_bits": pilot.canonical_f64_bits(opt["max_grad_norm"]),
            "grad_accum_steps": opt["grad_accum_steps"],
        }},
        "grpo": {{
            "group_size": grpo["group_size"],
            "clip_eps_low_bits": pilot.canonical_f64_bits(grpo["clip_eps_low"]),
            "clip_eps_high_bits": pilot.canonical_f64_bits(grpo["clip_eps_high"]),
            "kl_beta_bits": pilot.canonical_f64_bits(grpo["kl_beta"]),
            "reward_std_eps_bits": pilot.canonical_f64_bits(grpo["reward_std_eps"]),
            "allow_budget_exhausted": bool(grpo.get("allow_budget_exhausted", False)),
        }},
        "seed": job["seed"],
        "max_steps": job["max_steps"],
        "max_seq_len": job["max_seq_len"],
        "memory_budget_bytes": job["memory_budget_bytes"],
    }}
    job_digest = "sha256:" + sha256_hex(b"sceneworks.llm_lora_job.v1.identity\n" + json.dumps(canon_job, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))

    trainable_tokens = sum(t["trainable_token_count"] for ep in group["episodes"] for t in ep["turns"])
    rng_after = args.rng_draw_counter + trainable_tokens
    resume_state = {{
        "schema_version": "sceneworks.llm_lora_resume.v1",
        "status": "committed",
        "job_identity_digest": job_digest,
        "base": job["base"],
        "template": job["template"],
        "dataset_digest": job["dataset_digest"],
        "step": args.step,
        "optimizer_step": args.optimizer_step,
        "policy_version": args.post_step_policy_version,
        "adapter_digest": adapter_digest,
        "peft_weights_sha256": w_sha,
        "peft_config_sha256": cfg_sha,
        "consumed_gpu_seconds": args.consumed_gpu_seconds_so_far + 120,
        "consumed_spend_usd": args.consumed_spend_usd_so_far + 0.15,
        "rng_state": {{"seed": job["seed"], "step_cursor": args.step, "draw_counter": rng_after, "stream_version": "sw-rng-v1"}},
        "metrics": {{"loss": 0.25, "mean_reward": group["mean_reward"], "kl_divergence": 0.01, "grad_norm": 0.5, "tokens_processed": trainable_tokens}},
    }}
    policy_state = {{
        "policy_version": args.post_step_policy_version,
        "accepted_groups": args.accepted_groups_so_far + 1,
        "rejected_groups": args.rejected_groups_so_far,
        "flat_reward_groups": args.flat_reward_groups_so_far,
        "last_committed_group_ids": [group["group_id"]],
        "last_committed_episode_ids": [ep["episode_id"] for ep in group["episodes"]],
    }}
    opt_bytes = pilot.encode_f32_safetensors({{"m.step": [0.1] * 8}})
    rs_bytes = pilot.jcs_canonicalize(resume_state).encode("utf-8")
    ps_bytes = pilot.jcs_canonicalize(policy_state).encode("utf-8")
    files = {{
        "optimizer_state.safetensors": {{"size_bytes": len(opt_bytes), "sha256": sha256_hex(opt_bytes)}},
        "policy_state.json": {{"size_bytes": len(ps_bytes), "sha256": sha256_hex(ps_bytes)}},
        "resume_state.json": {{"size_bytes": len(rs_bytes), "sha256": sha256_hex(rs_bytes)}},
    }}
    ch = hashlib.sha256()
    ch.update(b"schema_version=sceneworks.llm_lora_resume.v1\n")
    for k in sorted(files):
        ch.update(f"{{k}} {{files[k]['size_bytes']}} {{files[k]['sha256']}}\n".encode("utf-8"))
    cd = "sha256:" + ch.hexdigest()
    complete = {{"schema_version": "sceneworks.llm_lora_resume.v1", "checkpoint_digest": cd, "files": files}}
    (resume_dir / "resume_state.json").write_bytes(rs_bytes)
    (resume_dir / "policy_state.json").write_bytes(ps_bytes)
    (resume_dir / "optimizer_state.safetensors").write_bytes(opt_bytes)
    (resume_dir / "complete.json").write_bytes(pilot.jcs_canonicalize(complete).encode("utf-8"))

    resp = {{
        "policy_loss": 0.24,
        "kl_penalty": 0.01,
        "total_loss": 0.25,
        "grad_norm": 0.5,
        "trainable_tokens": trainable_tokens,
        "mutated_tensor_keys": mutated,
        "frozen_base_digest_before": FROZEN_DIGEST,
        "frozen_base_digest_after": FROZEN_DIGEST,
        "step_gpu_seconds": 120,
        "step_spend_usd": 0.15,
        "peft_receipt": {{
            "peft_dir": str(peft_dir),
            "config_sha256": cfg_sha,
            "weights_sha256": w_sha,
            "adapter_digest": adapter_digest,
            "tensor_count": len(tensors),
        }},
        "resume_receipt": {{
            "resume_dir": str(resume_dir),
            "checkpoint_digest": cd,
            "job_identity_digest": job_digest,
            "adapter_digest": adapter_digest,
            "step": args.step,
            "optimizer_step": args.optimizer_step,
        }},
        "rng_draw_counter_after": rng_after,
    }}
    Path(args.response_out).write_text(json.dumps(resp), encoding="utf-8")

if __name__ == "__main__":
    if len(sys.argv) > 1 and sys.argv[1] == "dev-eval":
        handle_dev_eval(sys.argv[2:])
    else:
        handle_step(sys.argv[1:])
"#,
            pilot_dir = pilot_dir.display().to_string(),
            calls_log = calls_log.display().to_string(),
            frozen_digest = frozen_digest,
        );
        fs::write(&mock_script, script_src).unwrap();

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-native-process");
        let mut train_eps = Vec::new();
        for (gid, task_id) in [("grp-np-1", "task-np-1"), ("grp-np-2", "task-np-2")] {
            for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
                train_eps.push(make_episode(
                    gid,
                    r,
                    task_id,
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                ));
            }
        }
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), train_eps);
        let dev_bundle = dev_bundle_for(&policy);
        let artifact_root = h.root.join("native-process-out");

        // Pre-seed stale response files to prove NativeInferenceProcessBackend deletes them before spawn.
        let stale_resume_parent = artifact_root.join("resume");
        fs::create_dir_all(&stale_resume_parent).unwrap();
        fs::write(stale_resume_parent.join("step-1-response.json"), b"STALE").unwrap();

        let backend = Arc::new(NativeInferenceProcessBackend::new(
            "native-mock-backend",
            PathBuf::from("python3"),
            vec![mock_script.display().to_string()],
            frozen_digest,
        ));
        let exec = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-native-proc"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root,
                    resume_from: None,
                },
                backend,
                Redactor::new(),
            )
            .await
            .unwrap();

        assert_eq!(exec.receipt.status, PilotRunStatus::CompletedWithCheckpoint);
        assert_eq!(exec.receipt.steps_completed, 2);
        // Mock dev-eval returned 0.91 for step 1 and 0.72 for step 2 -> step 1 selected!
        assert_eq!(exec.provenance.training.selected_candidate_step, Some(1));
        assert_eq!(exec.provenance.training.dev_evaluations.len(), 2);
        assert!((exec.provenance.training.dev_evaluations[0].mean_dev_score - 0.91).abs() < 1e-9);
        assert!((exec.provenance.training.dev_evaluations[1].mean_dev_score - 0.72).abs() < 1e-9);

        // Verify mock received every handoff argument across both steps and both dev-eval calls.
        let log_lines: Vec<serde_json::Value> = fs::read_to_string(&calls_log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(log_lines.len(), 4);
        assert_eq!(log_lines[0]["mode"], "step");
        assert_eq!(log_lines[0]["step"], 1);
        assert_eq!(log_lines[0]["optimizer_step"], 1);
        assert_eq!(log_lines[0]["behavior_policy_version"], "qwen4-35b-a3b-pol-v1");
        assert_eq!(log_lines[0]["post_step_policy_version"], "qwen4-35b-a3b-pol-v1-step-1");
        assert_eq!(log_lines[0]["max_gpu_seconds"], 1800);
        assert_eq!(log_lines[0]["has_resume"], false);

        assert_eq!(log_lines[1]["mode"], "dev-eval");
        assert_eq!(log_lines[1]["step"], 1);

        assert_eq!(log_lines[2]["mode"], "step");
        assert_eq!(log_lines[2]["step"], 2);
        assert_eq!(log_lines[2]["optimizer_step"], 2);
        assert_eq!(log_lines[2]["behavior_policy_version"], "qwen4-35b-a3b-pol-v1");
        assert_eq!(log_lines[2]["post_step_policy_version"], "qwen4-35b-a3b-pol-v1-step-2");
        assert_eq!(log_lines[2]["accepted_groups_so_far"], 1);
        assert_eq!(log_lines[2]["max_gpu_seconds"], 1680);
        assert_eq!(log_lines[2]["has_resume"], true);

        assert_eq!(log_lines[3]["mode"], "dev-eval");
        assert_eq!(log_lines[3]["step"], 2);
    });
}

struct MetricTamperBackend {
    inner: DeterministicPilotBackend,
    bad_spend_usd: Option<f64>,
    spoof_resume_receipt_step: Option<u32>,
    bad_dev_eval_split: Option<DatasetSplit>,
    bad_dev_eval_pass_rate: Option<f64>,
}

impl TrainingPilotBackend for MetricTamperBackend {
    fn backend_id(&self) -> &str {
        "metric-tamper-backend"
    }

    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
        self.inner.frozen_base_digest()
    }

    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError> {
        let mut out = self.inner.execute_grouped_step(request)?;
        if let Some(s) = self.bad_spend_usd {
            out.step_spend_usd = s;
        }
        if let Some(fake_step) = self.spoof_resume_receipt_step {
            out.resume_receipt.step = fake_step;
        }
        Ok(out)
    }

    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
        let mut eval = self.inner.evaluate_dev_candidate(request)?;
        if let Some(sp) = self.bad_dev_eval_split {
            eval.split = sp;
        }
        if let Some(pr) = self.bad_dev_eval_pass_rate {
            eval.pass_rate = pr;
        }
        Ok(eval)
    }
}

#[test]
fn dw476_policy_version_drift_post_step_cap_breach_and_unvalidated_backend_output_guards() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy_v1 = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-drift-caps");
        let eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-dc-1",
                    r,
                    "task-dc-1",
                    &policy_v1,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), eps);
        let dev_bundle = dev_bundle_for(&policy_v1);

        // 1. Fresh run with expected_policy.policy_version != config.initial_policy_version fails closed.
        let wrong_fresh_policy = qwen4_policy("qwen4-35b-a3b-pol-WRONG");
        let err_fresh = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-fresh-pv-drift"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: wrong_fresh_policy,
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-fresh-pv-drift"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("fresh run policy_version drift MUST fail closed");
        assert!(matches!(
            err_fresh,
            EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
        ));

        // 2. Non-finite reward inside dev_bundle fails closed.
        let mut nan_dev = dev_bundle.clone();
        nan_dev.episodes[0].reward.score = f64::NAN;
        let err_nan_dev = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-nan-dev"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: nan_dev,
                    artifact_root: h.root.join("out-nan-dev"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("NaN dev_bundle reward MUST fail closed");
        assert!(matches!(
            err_nan_dev,
            EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
        ));

        // 3. Post-step GPU cap breach on the final (only) group reports StoppedCapExhausted.
        let mut post_cap_cfg = cfg.clone();
        post_cap_cfg.caps.estimated_gpu_seconds_per_step = 100;
        post_cap_cfg.caps.max_gpu_seconds = 150;
        let post_cap_exec = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-post-step-cap"),
                    source_projects: vec![train_proj.clone()],
                    config: post_cap_cfg,
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-post-step-cap"),
                    resume_from: None,
                },
                Arc::new(
                    DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)
                        .with_step_gpu_seconds(200),
                ),
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(post_cap_exec.receipt.steps_completed, 1);
        assert_eq!(post_cap_exec.receipt.consumed_gpu_seconds, 200);
        assert!(matches!(
            post_cap_exec.receipt.status,
            PilotRunStatus::StoppedCapExhausted { ref cap, .. } if cap == "max_gpu_seconds"
        ));

        // 4. Resume with expected_policy_version: None defaults to request.expected_policy.policy_version
        //    and fails closed when it disagrees with the committed resume bundle.
        let step1_peft = PathBuf::from(
            &post_cap_exec.provenance.training.step_ledger[0]
                .peft_receipt
                .peft_dir,
        );
        let step1_resume = PathBuf::from(
            &post_cap_exec.provenance.training.step_ledger[0]
                .resume_receipt
                .resume_dir,
        );
        let err_resume_drift = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-resume-default-pv-drift"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(), // still v1, while resume committed v1-step-1!
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-resume-default-pv-drift"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft,
                        resume_dir: step1_resume,
                        expected_checkpoint_digest: None,
                        expected_policy_version: None,
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err(
                "resume policy_version drift with expected_policy_version=None MUST fail closed",
            );
        assert!(matches!(
            err_resume_drift,
            EngineTrainingPilotError::Pilot(TrainingPilotError::ResumeIdentityConflict { .. })
        ));

        // 5. Negative step_spend_usd from backend fails closed with IntegrityViolation.
        let err_neg_spend = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-neg-spend"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-neg-spend"),
                    resume_from: None,
                },
                Arc::new(MetricTamperBackend {
                    inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
                    bad_spend_usd: Some(-0.5),
                    spoof_resume_receipt_step: None,
                    bad_dev_eval_split: None,
                    bad_dev_eval_pass_rate: None,
                }),
                Redactor::new(),
            )
            .await
            .expect_err("negative step_spend_usd MUST fail closed");
        assert!(matches!(
            err_neg_spend,
            EngineTrainingPilotError::Pilot(TrainingPilotError::IntegrityViolation(_))
        ));

        // 6. Spoofed SealedFinal in DevCandidateEvaluation fails closed with SealedFinalSplitForbidden.
        let err_sealed_eval = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-sealed-eval"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-sealed-eval"),
                    resume_from: None,
                },
                Arc::new(MetricTamperBackend {
                    inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
                    bad_spend_usd: None,
                    spoof_resume_receipt_step: None,
                    bad_dev_eval_split: Some(DatasetSplit::SealedFinal),
                    bad_dev_eval_pass_rate: None,
                }),
                Redactor::new(),
            )
            .await
            .expect_err("SealedFinal dev eval MUST fail closed");
        assert!(matches!(
            err_sealed_eval,
            EngineTrainingPilotError::Pilot(TrainingPilotError::SealedFinalSplitForbidden)
        ));

        // 7. Out-of-bounds pass_rate in DevCandidateEvaluation fails closed with IntegrityViolation.
        let err_bad_pr = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-bad-pass-rate"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-bad-pass-rate"),
                    resume_from: None,
                },
                Arc::new(MetricTamperBackend {
                    inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
                    bad_spend_usd: None,
                    spoof_resume_receipt_step: None,
                    bad_dev_eval_split: None,
                    bad_dev_eval_pass_rate: Some(1.5),
                }),
                Redactor::new(),
            )
            .await
            .expect_err("out-of-bounds pass_rate MUST fail closed");
        assert!(matches!(
            err_bad_pr,
            EngineTrainingPilotError::Pilot(TrainingPilotError::IntegrityViolation(_))
        ));

        // 8. Spoofed backend resume_receipt.step is ignored: persisted receipt is derived strictly
        //    from verified on-disk resume state (step == 1, NOT 999).
        let exec_spoof = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-verified-receipt-derivation"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy_v1,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("out-verified-receipt"),
                    resume_from: None,
                },
                Arc::new(MetricTamperBackend {
                    inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
                    bad_spend_usd: None,
                    spoof_resume_receipt_step: Some(999),
                    bad_dev_eval_split: None,
                    bad_dev_eval_pass_rate: None,
                }),
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            exec_spoof.provenance.training.step_ledger[0]
                .resume_receipt
                .step,
            1
        );
        assert_eq!(
            exec_spoof
                .receipt
                .final_resume_receipt
                .as_ref()
                .unwrap()
                .step,
            1
        );
    });
}

#[test]
fn dw476_single_frozen_dataset_shared_manifest_disjoint_train_dev_partitions_and_overlap_refusal() {
    use devworks_core::{
        protocol::{Revision, provider::Digest},
        services::evals::training_dataset::{
            CaseDataSurfaces, DataPermissions, DatasetCaseCandidate, DatasetDestination,
            DatasetFreezeRequest, FrozenEvalIdentities, HarnessIdentity, RefusalPolicy,
            RepositoryWorkState, TaskLineage, freeze_training_dataset,
            verify_frozen_dataset_consistency,
        },
    };

    fn ds_digest(seed: &str) -> Digest {
        Digest::try_from(hex(seed)).unwrap()
    }

    fn freeze_candidate(
        case_name: &str,
        split: DatasetSplit,
        project: &str,
        lineage: &str,
        genealogy: &str,
        grader: &str,
    ) -> DatasetCaseCandidate {
        DatasetCaseCandidate {
            split,
            lineage: TaskLineage {
                project_id: ProjectId(id(project)),
                lineage_id: id(lineage),
                task_id: id(&format!("task-{case_name}")),
                root_task_id: id(&format!("root-{genealogy}")),
                parent_task_id: None,
                genealogy_group: id(genealogy),
                project_lineage_group: Some(id(&format!("plg-{genealogy}"))),
            },
            identities: FrozenEvalIdentities {
                suite_id: id("suite-dw476-shared"),
                suite_revision: Revision::new(1).unwrap(),
                suite_content_digest: ds_digest("suite-dw476-shared-v1"),
                case_id: id(case_name),
                case_identity: ds_digest(&format!("case-id-{case_name}")),
                case_snapshot_digest: ds_digest(&format!("case-snap-{case_name}")),
                grader_id: id(grader),
                grader_digest: ds_digest(&format!("grader-{grader}")),
                fixture_digest: ds_digest(&format!("fixture-{case_name}")),
                fixture_provenance_digest: ds_digest(&format!("prov-{case_name}")),
                run_id: Some(id(&format!("run-{case_name}"))),
                run_digest: Some(ds_digest(&format!("run-digest-{case_name}"))),
                measurement_binding: Some(ds_digest(&format!("binding-{grader}"))),
            },
            repository_work_state: RepositoryWorkState {
                repository_id: id("repo-main"),
                base_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                repository_state_digest: ds_digest(&format!("repo-state-{case_name}")),
                work_state_digest: ds_digest(&format!("work-state-{case_name}")),
                work_root_id: Some(id(&format!("work-{case_name}"))),
            },
            harness: HarnessIdentity {
                harness_id: id("devworks-native-trial"),
                harness_version: "2.0.0".to_owned(),
                harness_digest: ds_digest("harness-2.0.0"),
                role_id: id("coder-role"),
                role_digest: ds_digest("role-coder-v1"),
                tool_schema_digest: ds_digest("tools-schema-v1"),
                model_identity: Some(id("qwen4-35b-a3b")),
                environment_digest: Some(ds_digest("env-darwin-arm64")),
            },
            permissions: DataPermissions::approved_local_training(),
            surfaces: CaseDataSurfaces {
                source_payload: serde_json::json!({
                    "task": format!("Implement fix for {case_name}"),
                    "files": {"src/lib.rs": "pub fn ok() -> bool { true }"}
                }),
                fixture_provenance: serde_json::json!({
                    "origin": "eval-suite-snapshot",
                    "capturedCommit": "0123456789abcdef0123456789abcdef01234567"
                }),
                resolved_prompts: Some(serde_json::json!({
                    "system": "Follow repository conventions.",
                    "user": format!("Solve {case_name}")
                })),
                broker_output: Some(serde_json::json!({"tool": "git.inspect", "status": "ok"})),
                sampled_tokens: Some(
                    serde_json::json!({"tokenIds": [10, 20], "logprobs": [-0.2, -0.3]}),
                ),
                rewards: Some(serde_json::json!({"passed": true, "score": 1.0})),
                derived_artifacts: Some(serde_json::json!({"patchSummary": "fixed"})),
            },
        }
    }

    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        // Freeze one single dataset covering Training, Development, and SealedFinal partitions.
        let freeze_req = DatasetFreezeRequest {
            dataset_id: id("dw476-single-frozen-dataset"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: true,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: vec![
                freeze_candidate(
                    "case-train-shared-1",
                    DatasetSplit::Training,
                    "proj-train",
                    "lin-train-shared-1",
                    "gen-train-shared",
                    "grader-train-shared",
                ),
                freeze_candidate(
                    "case-dev-shared-1",
                    DatasetSplit::Development,
                    "proj-dev",
                    "lin-dev-shared-1",
                    "gen-dev-shared",
                    "grader-dev-shared",
                ),
                freeze_candidate(
                    "case-sealed-shared-1",
                    DatasetSplit::SealedFinal,
                    "proj-owner",
                    "lin-sealed-shared-1",
                    "gen-sealed-shared",
                    "grader-sealed-shared",
                ),
            ],
        };
        let frozen = freeze_training_dataset(&freeze_req, &Redactor::new())
            .expect("single frozen dataset with disjoint splits must succeed");
        verify_frozen_dataset_consistency(&frozen)
            .expect("frozen dataset consistency check must pass");
        assert_eq!(
            frozen.training_export.manifest_digest,
            frozen.manifest.manifest_digest
        );
        assert_eq!(
            frozen.development_export.manifest_digest,
            frozen.manifest.manifest_digest
        );
        let shared_manifest_ref = format!("sha256:{}", frozen.manifest.manifest_digest.as_str());

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let train_case = &frozen.training_export.cases[0];
        let dev_case = &frozen.development_export.cases[0];

        let train_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(retry, score)| {
                let mut ep = make_episode(
                    "grp-frozen-train-1",
                    retry,
                    train_case.record.lineage.task_id.as_str(),
                    &policy,
                    score,
                    EpisodeOutcomeKind::Completed,
                    true,
                );
                ep.task.case_identity = train_case.record.identities.case_identity.as_str().into();
                ep.task.lineage_id = train_case.record.lineage.lineage_id.as_str().into();
                ep.task.grader_digest = format!(
                    "sha256:{}",
                    train_case.record.identities.grader_digest.as_str()
                );
                ep.reward.grader_digest = ep.task.grader_digest.clone();
                ep.task.fixture_digest = format!(
                    "sha256:{}",
                    train_case.record.identities.fixture_digest.as_str()
                );
                ep
            })
            .collect();
        let train_bundle = seal_bundle(
            DatasetSplit::Training,
            shared_manifest_ref.clone(),
            train_eps,
        );

        let mut dev_ep = make_episode(
            "grp-frozen-dev-1",
            0,
            dev_case.record.lineage.task_id.as_str(),
            &policy,
            0.5,
            EpisodeOutcomeKind::Completed,
            true,
        );
        dev_ep.task.case_identity = dev_case.record.identities.case_identity.as_str().into();
        dev_ep.task.lineage_id = dev_case.record.lineage.lineage_id.as_str().into();
        dev_ep.task.grader_digest = format!(
            "sha256:{}",
            dev_case.record.identities.grader_digest.as_str()
        );
        dev_ep.reward.grader_digest = dev_ep.task.grader_digest.clone();
        dev_ep.task.fixture_digest = format!(
            "sha256:{}",
            dev_case.record.identities.fixture_digest.as_str()
        );
        let dev_bundle = seal_bundle(
            DatasetSplit::Development,
            shared_manifest_ref.clone(),
            vec![dev_ep.clone()],
        );

        let mut cfg = qwen4_config("pilot-shared-frozen-manifest");
        cfg.train_dataset_manifest_digest = shared_manifest_ref.clone();
        cfg.dev_dataset_manifest_digest = shared_manifest_ref.clone();

        // 1. Disjoint Training & Development exports from the SAME frozen manifest MUST succeed.
        let exec = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-shared-frozen-ok"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-shared-frozen-ok"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect("disjoint partitions of a single frozen dataset MUST succeed");
        assert_eq!(exec.receipt.status, PilotRunStatus::CompletedWithCheckpoint);
        assert_eq!(exec.receipt.steps_completed, 1);
        assert_eq!(
            exec.provenance.data.train_dataset_manifest_digest,
            shared_manifest_ref
        );
        assert_eq!(
            exec.provenance.data.dev_dataset_manifest_digest,
            shared_manifest_ref
        );
        assert!(exec.provenance.data.sealed_final_excluded);

        // 2. Overlapping case_identity under the shared manifest MUST still fail with SplitContamination.
        let mut overlap_case_ep = dev_ep.clone();
        overlap_case_ep.task.case_identity =
            train_case.record.identities.case_identity.as_str().into();
        let overlap_case_dev = seal_bundle(
            DatasetSplit::Development,
            shared_manifest_ref.clone(),
            vec![overlap_case_ep],
        );
        let err_case = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-shared-overlap-case"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: overlap_case_dev,
                    artifact_root: h.root.join("out-shared-overlap-case"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("overlapping case_identity under shared manifest MUST fail closed");
        assert!(matches!(
            err_case,
            EngineTrainingPilotError::Pilot(TrainingPilotError::SplitContamination(_))
        ));

        // 3. Overlapping lineage_id (even with distinct case_identity) MUST still fail with SplitContamination.
        let mut overlap_lineage_ep = dev_ep;
        overlap_lineage_ep.task.lineage_id = train_case.record.lineage.lineage_id.as_str().into();
        let overlap_lineage_dev = seal_bundle(
            DatasetSplit::Development,
            shared_manifest_ref,
            vec![overlap_lineage_ep],
        );
        let err_lineage = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-shared-overlap-lineage"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle: overlap_lineage_dev,
                    artifact_root: h.root.join("out-shared-overlap-lineage"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("overlapping lineage_id under shared manifest MUST fail closed");
        assert!(matches!(
            err_lineage,
            EngineTrainingPilotError::Pilot(TrainingPilotError::SplitContamination(_))
        ));
    });
}

#[test]
fn dw476_resume_restores_cumulative_resource_usage_and_refuses_insufficient_budget() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy_v1 = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let dev_bundle = dev_bundle_for(&policy_v1);

        // Case 1: 180s GPU cap with 120s step estimate -> step 1 consumes 120s, leaving 60s < 120s.
        // Resuming MUST fail closed BEFORE dispatch with PreDispatchCapExceeded.
        let mut cfg_180 = qwen4_config("pilot-resume-cap-180");
        cfg_180.caps.max_gpu_seconds = 180;
        cfg_180.caps.estimated_gpu_seconds_per_step = 120;
        cfg_180.caps.max_steps = 4;

        let g1_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-rcap-1",
                    r,
                    "task-rcap-1",
                    &policy_v1,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g1_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g1_eps);

        let exec1 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-rcap-step1"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg_180.clone(),
                    expected_policy: policy_v1.clone(),
                    train_bundles: vec![g1_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("rcap-180-step1"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(exec1.receipt.steps_completed, 1);
        assert_eq!(exec1.receipt.consumed_gpu_seconds, 120);
        let step1_rec = &exec1.provenance.training.step_ledger[0];
        let step1_peft = PathBuf::from(&step1_rec.peft_receipt.peft_dir);
        let step1_resume = PathBuf::from(&step1_rec.resume_receipt.resume_dir);
        let post_step1_pv = step1_rec.post_step_policy_version.clone();
        let policy_v2 = qwen4_policy(&post_step1_pv);

        let g2_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-rcap-2",
                    r,
                    "task-rcap-2",
                    &policy_v2,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let g2_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), g2_eps);

        let err_cap = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-rcap-step2-refused"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg_180,
                    expected_policy: policy_v2.clone(),
                    train_bundles: vec![g2_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("rcap-180-step2"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: step1_peft,
                        resume_dir: step1_resume,
                        expected_checkpoint_digest: Some(
                            step1_rec.resume_receipt.checkpoint_digest.clone(),
                        ),
                        expected_policy_version: Some(post_step1_pv.clone()),
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("resuming with 120s already consumed out of 180s cap MUST fail closed");
        assert!(matches!(
            err_cap,
            EngineTrainingPilotError::Pilot(TrainingPilotError::PreDispatchCapExceeded { ref cap, .. })
                if cap == "max_gpu_seconds"
        ));

        // Case 2: 300s GPU cap with 120s step estimate -> step 1 consumes 120s, resumed run with
        // 2 usable groups dispatches step 2 (cumulative 240s) and stops before group 2 with
        // StoppedCapExhausted, preserving cumulative GPU seconds and spend in provenance + receipt.
        let mut cfg_300 = qwen4_config("pilot-resume-cap-300");
        cfg_300.caps.max_gpu_seconds = 300;
        cfg_300.caps.estimated_gpu_seconds_per_step = 120;
        cfg_300.caps.max_steps = 4;

        let exec300_1 = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-rcap300-step1"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg_300.clone(),
                    expected_policy: policy_v1,
                    train_bundles: vec![g1_bundle],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("rcap-300-step1"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .unwrap();
        let rec300_1 = &exec300_1.provenance.training.step_ledger[0];
        let mut two_group_eps = Vec::new();
        for (gid, task_id) in [("grp-rcap300-2", "task-rcap300-2"), ("grp-rcap300-3", "task-rcap300-3")] {
            for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
                two_group_eps.push(make_episode(
                    gid,
                    r,
                    task_id,
                    &policy_v2,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                ));
            }
        }
        let two_group_bundle =
            seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), two_group_eps);

        let exec300_2 = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-rcap300-step2"),
                    source_projects: vec![train_proj],
                    config: cfg_300.clone(),
                    expected_policy: policy_v2,
                    train_bundles: vec![two_group_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("rcap-300-step2"),
                    resume_from: Some(ResumeArtifactPaths {
                        peft_dir: PathBuf::from(&rec300_1.peft_receipt.peft_dir),
                        resume_dir: PathBuf::from(&rec300_1.resume_receipt.resume_dir),
                        expected_checkpoint_digest: Some(
                            rec300_1.resume_receipt.checkpoint_digest.clone(),
                        ),
                        expected_policy_version: Some(post_step1_pv),
                    }),
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .unwrap();
        assert!(matches!(
            exec300_2.receipt.status,
            PilotRunStatus::StoppedCapExhausted { ref cap, .. } if cap == "max_gpu_seconds"
        ));
        assert_eq!(exec300_2.receipt.steps_completed, 2);
        assert_eq!(exec300_2.receipt.consumed_gpu_seconds, 240);
        assert_eq!(exec300_2.provenance.training.consumed_gpu_seconds, 240);
        let expected_spend = cfg_300.caps.estimated_spend_for_gpu_seconds(240);
        assert!((exec300_2.receipt.consumed_spend_usd - expected_spend).abs() < 1e-9);
        assert!((exec300_2.provenance.training.consumed_spend_usd - expected_spend).abs() < 1e-9);
    });
}

#[test]
fn dw476_dev_bundle_rejects_duplicate_episode_and_attempt_ids_via_shared_validator() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let cfg = qwen4_config("pilot-dup-dev-bundle");
        let train_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-dupdev-train",
                    r,
                    "task-dupdev-train",
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), train_eps);
        let valid_dev = dev_bundle_for(&policy);

        // 1. Duplicate episode_id (with recomputed fixture_digest) MUST fail closed.
        let mut dup_ep_eps = valid_dev.episodes.clone();
        dup_ep_eps[1].episode_id = dup_ep_eps[0].episode_id.clone();
        let dup_ep_dev = seal_bundle(DatasetSplit::Development, dref("dw476-dev-ds"), dup_ep_eps);
        let err_ep = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-dup-dev-ep"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dup_ep_dev,
                    artifact_root: h.root.join("out-dup-dev-ep"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("duplicate episode_id in dev bundle MUST be rejected");
        assert!(matches!(
            err_ep,
            EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
        ));

        // 2. Duplicate attempt_id (unique episode_id, recomputed fixture_digest) MUST fail closed.
        let mut dup_att_eps = valid_dev.episodes.clone();
        dup_att_eps[1].attempt_id = dup_att_eps[0].attempt_id.clone();
        let dup_att_dev = seal_bundle(DatasetSplit::Development, dref("dw476-dev-ds"), dup_att_eps);
        let err_att = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-dup-dev-att"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dup_att_dev,
                    artifact_root: h.root.join("out-dup-dev-att"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("duplicate attempt_id in dev bundle MUST be rejected");
        assert!(matches!(
            err_att,
            EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
        ));

        // 3. Duplicate turn attempt_id across dev episodes MUST fail closed.
        let mut dup_turn_eps = valid_dev.episodes;
        dup_turn_eps[1].turns[0].attempt_id = dup_turn_eps[0].turns[0].attempt_id.clone();
        let dup_turn_dev = seal_bundle(
            DatasetSplit::Development,
            dref("dw476-dev-ds"),
            dup_turn_eps,
        );
        let err_turn = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-dup-dev-turn"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle: dup_turn_dev,
                    artifact_root: h.root.join("out-dup-dev-turn"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .expect_err("duplicate turn attempt_id in dev bundle MUST be rejected");
        assert!(matches!(
            err_turn,
            EngineTrainingPilotError::Pilot(TrainingPilotError::InvalidField { .. })
        ));
    });
}

#[test]
fn dw476_layer_qualified_lora_target_rejects_other_layer_backend_mutation() {
    struct WrongLayerMutatingBackend(DeterministicPilotBackend);

    impl TrainingPilotBackend for WrongLayerMutatingBackend {
        fn backend_id(&self) -> &str {
            "wrong-layer-mutating-backend"
        }

        fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
            self.0.frozen_base_digest()
        }

        fn execute_grouped_step(
            &self,
            request: &GroupedStepRequest,
        ) -> Result<GroupedStepOutput, TrainingPilotError> {
            let mut out = self.0.execute_grouped_step(request)?;
            out.mutated_tensor_keys.push(
                "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight"
                    .to_owned(),
            );
            Ok(out)
        }

        fn evaluate_dev_candidate(
            &self,
            request: &DevEvaluationRequest,
        ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
            self.0.evaluate_dev_candidate(request)
        }
    }

    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "pilot-operator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_proj = ProjectId(id("proj-train"));

        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let mut cfg = qwen4_config("pilot-layer0-only");
        cfg.lora.target_modules = vec!["model.language_model.layers.0.self_attn.q_proj".into()];

        let train_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
            .into_iter()
            .map(|(r, s)| {
                make_episode(
                    "grp-layer0-1",
                    r,
                    "task-layer0-1",
                    &policy,
                    s,
                    EpisodeOutcomeKind::Completed,
                    true,
                )
            })
            .collect();
        let train_bundle = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), train_eps);
        let dev_bundle = dev_bundle_for(&policy);

        // Positive: deterministic backend targeting only layer 0 succeeds cleanly.
        let ok = evals
            .run_bounded_training_pilot(
                &human,
                owner.clone(),
                BoundedPilotRequest {
                    run_id: id("run-layer0-ok"),
                    source_projects: vec![train_proj.clone()],
                    config: cfg.clone(),
                    expected_policy: policy.clone(),
                    train_bundles: vec![train_bundle.clone()],
                    dev_bundle: dev_bundle.clone(),
                    artifact_root: h.root.join("out-layer0-ok"),
                    resume_from: None,
                },
                Arc::new(DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)),
                Redactor::new(),
            )
            .await
            .unwrap();
        assert_eq!(ok.receipt.status, PilotRunStatus::CompletedWithCheckpoint);
        assert_eq!(
            ok.provenance.training.step_ledger[0].mutated_tensor_keys,
            vec![
                "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight",
                "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_B.weight",
            ]
        );

        // Negative: backend reporting a mutation in layer 1 under layer-0-only config MUST fail closed.
        let err = evals
            .run_bounded_training_pilot(
                &human,
                owner,
                BoundedPilotRequest {
                    run_id: id("run-layer0-bad-layer1"),
                    source_projects: vec![train_proj],
                    config: cfg,
                    expected_policy: policy,
                    train_bundles: vec![train_bundle],
                    dev_bundle,
                    artifact_root: h.root.join("out-layer0-bad"),
                    resume_from: None,
                },
                Arc::new(WrongLayerMutatingBackend(DeterministicPilotBackend::new(
                    BaseModelFamily::Qwen4Moe,
                ))),
                Redactor::new(),
            )
            .await
            .expect_err("layer-1 mutation under layer-0-only config MUST fail closed");
        assert!(matches!(
            err,
            EngineTrainingPilotError::Pilot(TrainingPilotError::UnexpectedTensorMutation(_))
        ));
    });
}

#[test]
fn dw476_training_probe_rejects_duplicate_episode_and_attempt_ids_across_groups_and_bundles() {
    use devworks_core::services::evals::training_pilot::probe_and_build_grpo_batch;

    let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
    let cfg = qwen4_config("pilot-dup-train-ids");

    let base_eps: Vec<RolloutEpisode> = [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)]
        .into_iter()
        .map(|(r, s)| {
            make_episode(
                "grp-dup-a",
                r,
                "task-dup-1",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                true,
            )
        })
        .collect();

    // 1. Cross-group duplicate episode_id inside a single bundle (cloning episodes and changing
    // only group_id) MUST fail closed instead of admitting both groups.
    let mut cloned_ep_id = base_eps.clone();
    for ep in &mut cloned_ep_id {
        ep.group_id = "grp-dup-b".into();
    }
    let mut cross_group_ep_eps = base_eps.clone();
    cross_group_ep_eps.extend(cloned_ep_id);
    let cross_group_ep_bundle = seal_bundle(
        DatasetSplit::Training,
        dref("dw476-train-ds"),
        cross_group_ep_eps,
    );
    let err_ep =
        probe_and_build_grpo_batch(&cfg, &[cross_group_ep_bundle], &policy, &Redactor::new())
            .expect_err("duplicate episode_id across groups MUST be rejected");
    assert!(matches!(err_ep, TrainingPilotError::IntegrityViolation(_)));

    // 2. Cross-group duplicate episode attempt_id (distinct episode_id, same attempt_id) MUST fail closed.
    let mut cloned_att_id = base_eps.clone();
    for (idx, ep) in cloned_att_id.iter_mut().enumerate() {
        ep.group_id = "grp-dup-b".into();
        ep.episode_id = format!("ep-grp-b-{idx}");
    }
    let mut cross_group_att_eps = base_eps.clone();
    cross_group_att_eps.extend(cloned_att_id);
    let cross_group_att_bundle = seal_bundle(
        DatasetSplit::Training,
        dref("dw476-train-ds"),
        cross_group_att_eps,
    );
    let err_att =
        probe_and_build_grpo_batch(&cfg, &[cross_group_att_bundle], &policy, &Redactor::new())
            .expect_err("duplicate episode attempt_id across groups MUST be rejected");
    assert!(matches!(err_att, TrainingPilotError::IntegrityViolation(_)));

    // 3. Cross-group duplicate turn attempt_id (distinct episode_id and episode attempt_id) MUST fail closed.
    let mut cloned_turn_att = base_eps.clone();
    for (idx, ep) in cloned_turn_att.iter_mut().enumerate() {
        ep.group_id = "grp-dup-b".into();
        ep.episode_id = format!("ep-grp-c-{idx}");
        ep.attempt_id = format!("att-grp-c-{idx}");
    }
    let mut cross_group_turn_eps = base_eps.clone();
    cross_group_turn_eps.extend(cloned_turn_att);
    let cross_group_turn_bundle = seal_bundle(
        DatasetSplit::Training,
        dref("dw476-train-ds"),
        cross_group_turn_eps,
    );
    let err_turn =
        probe_and_build_grpo_batch(&cfg, &[cross_group_turn_bundle], &policy, &Redactor::new())
            .expect_err("duplicate turn attempt_id across groups MUST be rejected");
    assert!(matches!(
        err_turn,
        TrainingPilotError::IntegrityViolation(_)
    ));

    // 4. Cross-bundle duplicate episode_id across two separately sealed training bundles MUST fail closed.
    let bundle_a = seal_bundle(
        DatasetSplit::Training,
        dref("dw476-train-ds"),
        base_eps.clone(),
    );
    let mut bundle_b_eps = base_eps;
    for ep in &mut bundle_b_eps {
        ep.group_id = "grp-dup-bundle-b".into();
    }
    let bundle_b = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), bundle_b_eps);
    let err_cross_bundle =
        probe_and_build_grpo_batch(&cfg, &[bundle_a, bundle_b], &policy, &Redactor::new())
            .expect_err("duplicate episode_id across supplied training bundles MUST be rejected");
    assert!(matches!(
        err_cross_bundle,
        TrainingPilotError::IntegrityViolation(_)
    ));
}

// An independent scope change during the backend call must fence evaluation,
// later updates and the successful pilot receipt.
#[test]
fn optimized_training_pilot_rechecks_permission_after_backend_dispatch() {
    struct RevokingBackend {
        store: Arc<dyn ApplicationStore>,
        steps: AtomicUsize,
    }
    impl TrainingPilotBackend for RevokingBackend {
        fn backend_id(&self) -> &str {
            "scope-change-fixture"
        }
        fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
            Ok(dref("frozen-fixture"))
        }
        fn execute_grouped_step(
            &self,
            _: &GroupedStepRequest,
        ) -> Result<GroupedStepOutput, TrainingPilotError> {
            self.steps.fetch_add(1, Ordering::SeqCst);
            write(&*self.store, |tx| {
                let mut project = tx
                    .projects()
                    .project(&ProjectId(id("proj-train")))?
                    .unwrap();
                let previous = project.revision;
                project.lifecycle = ARCHIVED.into();
                project.archived_at_ms = Some(T0 + 1);
                project.revision += 1;
                tx.projects().update_project(&project, previous)
            })
            .unwrap();
            Err(TrainingPilotError::IntegrityViolation(
                "scripted backend result".into(),
            ))
        }
        fn evaluate_dev_candidate(
            &self,
            _: &DevEvaluationRequest,
        ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
            panic!("dev candidate dispatched after revocation")
        }
    }

    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_pilot_projects(&*store);
        let evals = supervisor(&h, store.clone());
        let ctx = principal(&*store, "pilot-operator", PrincipalKind::Human);
        let policy = qwen4_policy("qwen4-35b-a3b-pol-v1");
        let mut episodes = Vec::new();
        for group in ["group-one", "group-two"] {
            for (retry, reward) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
                episodes.push(make_episode(
                    group,
                    retry,
                    group,
                    &policy,
                    reward,
                    EpisodeOutcomeKind::Completed,
                    true,
                ));
            }
        }
        let train = seal_bundle(DatasetSplit::Training, dref("dw476-train-ds"), episodes);
        let backend = Arc::new(RevokingBackend {
            store: store.clone(),
            steps: AtomicUsize::new(0),
        });
        let output = h.root.join("guarded-outputs");
        let result = evals
            .run_bounded_training_pilot(
                &ctx,
                ProjectId(id("proj-owner")),
                BoundedPilotRequest {
                    run_id: id("revocation-race"),
                    source_projects: vec![ProjectId(id("proj-train"))],
                    config: qwen4_config("scope-race"),
                    dev_bundle: dev_bundle_for(&policy),
                    expected_policy: policy,
                    train_bundles: vec![train],
                    artifact_root: output.clone(),
                    resume_from: None,
                },
                backend.clone(),
                Redactor::new(),
            )
            .await;
        assert!(
            matches!(
                result,
                Err(EngineTrainingPilotError::Pilot(
                    TrainingPilotError::UnauthorizedPermissions(_)
                ))
            ),
            "{result:?}"
        );
        assert_eq!(backend.steps.load(Ordering::SeqCst), 1);
        assert!(!output.join("selected_peft").exists());
        assert!(!output.join("provenance_manifest.json").exists());
        assert!(
            read(&*store, |s| s.evals().eval_evidence(
                &ProjectId(id("proj-owner")),
                &id("revocation-race"),
                "training_pilot/receipt"
            ))
            .is_none()
        );
    });
}
