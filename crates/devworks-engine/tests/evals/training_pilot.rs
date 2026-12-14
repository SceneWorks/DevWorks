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
    GroupedStepOutput, GroupedStepRequest, ResumeArtifactPaths, TrainingPilotBackend,
};
use devworks_test_support::seed;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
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
        let backend = DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe);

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
                &backend,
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
                &backend,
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
                &backend,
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
        let mid_backend =
            DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe).with_step_gpu_seconds(100);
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
                &mid_backend,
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
        let backend1 = DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe);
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
                &backend1,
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
        let backend2 = DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe);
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
                &backend2,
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
                &DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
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
                &DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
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
                &DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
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
                &DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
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

        let backend = DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe)
            .with_dev_score_override(1, 0.92, 0.90)
            .with_dev_score_override(2, 0.70, 0.60);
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
                &backend,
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
                &DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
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
        let b1 = TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: true,
            report_forbidden_tensor: false,
            leak_optimizer_into_peft: false,
        };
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
                &b1,
                Redactor::new(),
            )
            .await
            .expect_err("mutated frozen base MUST fail closed");
        assert!(matches!(
            err1,
            EngineTrainingPilotError::Pilot(TrainingPilotError::FrozenBaseMutated { .. })
        ));

        // 2. Routed expert tensor mutated -> UnsupportedOrFrozenTarget.
        let b2 = TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: false,
            report_forbidden_tensor: true,
            leak_optimizer_into_peft: false,
        };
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
                &b2,
                Redactor::new(),
            )
            .await
            .expect_err("routed expert mutation MUST fail closed");
        assert!(matches!(
            err2,
            EngineTrainingPilotError::Pilot(TrainingPilotError::UnsupportedOrFrozenTarget { .. })
        ));

        // 3. Optimizer file leaked into PEFT directory -> PeftVerificationFailed.
        let b3 = TamperingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            mutate_frozen_base: false,
            report_forbidden_tensor: false,
            leak_optimizer_into_peft: true,
        };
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
                &b3,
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
        let backend = CountingBackend {
            inner: DeterministicPilotBackend::new(BaseModelFamily::Qwen4Moe),
            step_calls: AtomicUsize::new(0),
        };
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
                &backend,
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
    assert!(q4_job.identity_digest().unwrap().starts_with("sha256:"));
    assert!(q38_job.identity_digest().unwrap().starts_with("sha256:"));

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
