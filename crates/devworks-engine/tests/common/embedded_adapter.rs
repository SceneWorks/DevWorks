// Shared by provider lifecycle tests and the four-condition optimization experiment.
use super::*;

pub(super) fn digest_ref(ch: char) -> String {
    format!("sha256:{}", ch.to_string().repeat(64))
}

pub(super) struct DiskAdapterFixture {
    pub(super) base_config_path: PathBuf,
    pub(super) peft_dir: PathBuf,
    pub(super) base_config_sha256: String,
    pub(super) adapter_digest: String,
}

pub(super) fn create_disk_adapter_fixture(
    root: &std::path::Path,
    label: &str,
) -> DiskAdapterFixture {
    // Canonicalize the test temp root so OS-level temp symlinks (e.g. macOS `/var -> /private/var`)
    // do not trip strict ancestor-symlink checks; dedicated symlink tests create symlinks explicitly
    // beneath this canonical root.
    let canonical_root = std::fs::canonicalize(root).unwrap();
    let dir = canonical_root.join(format!("adapter-fixture-{label}"));
    let peft_dir = dir.join("peft");
    std::fs::create_dir_all(&peft_dir).unwrap();

    let base_config_path = dir.join("config.json");
    let base_config_bytes =
        format!(r#"{{"architectures":["Qwen4ForCausalLM"],"fixture":"{label}"}}"#).into_bytes();
    std::fs::write(&base_config_path, &base_config_bytes).unwrap();
    let base_config_sha256 = devworks_core::fingerprint::sha256_hex(&base_config_bytes);

    let peft_cfg_bytes =
        format!(r#"{{"peft_type":"LORA","r":16,"lora_alpha":32,"fixture":"{label}"}}"#)
            .into_bytes();
    let peft_weights_bytes = format!("synthetic-peft-safetensors-{label}").into_bytes();
    std::fs::write(peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME), &peft_cfg_bytes).unwrap();
    std::fs::write(
        peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
        &peft_weights_bytes,
    )
    .unwrap();
    let cfg_sha = devworks_core::fingerprint::sha256_hex(&peft_cfg_bytes);
    let wt_sha = devworks_core::fingerprint::sha256_hex(&peft_weights_bytes);
    let adapter_digest = canonical_adapter_digest(&cfg_sha, &wt_sha);

    DiskAdapterFixture {
        base_config_path,
        peft_dir,
        base_config_sha256,
        adapter_digest,
    }
}

pub(super) fn build_live_build() -> InstalledBuildIdentity {
    InstalledBuildIdentity {
        installed_build_digest: digest_ref('8'),
        platform: "macos-arm64".into(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
    }
}

pub(super) fn qwen4_base_binding(config_sha256: &str) -> BaseModelBinding {
    BaseModelBinding {
        family: BaseModelFamily::Qwen4Moe,
        repo_id: QWEN4_OFFICIAL_BASE_REPO.into(),
        revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
        config_sha256: config_sha256.to_owned(),
    }
}

pub(super) fn build_d5_report(
    base: BaseModelBinding,
    adapter_digest: &str,
    evaluated_tier: BuildQuantizationTier,
    offered_tier: BuildQuantizationTier,
    include_parity: bool,
    qualifying: bool,
) -> SealedComparisonReport {
    let redactor = Redactor::default();
    let eval_build = RuntimeBuildBinding {
        quantization_tier: evaluated_tier,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        externally_merged: false,
    };
    let offered_build = RuntimeBuildBinding {
        quantization_tier: offered_tier,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        externally_merged: false,
    };
    let bindings = SealedComparisonBindings {
        base_model: base.clone(),
        adapter: AdapterBinding {
            adapter_id: match base.family {
                BaseModelFamily::Qwen4Moe => "qwen4-harness-v1".into(),
                BaseModelFamily::Qwen38Dense => "qwen38-harness-v1".into(),
                BaseModelFamily::NemoChonkNano => panic!("unexpected Nano policy in Qwen fixture"),
            },
            adapter_digest: adapter_digest.to_owned(),
            peft_config_digest: Some(digest_ref('3')),
            pilot_provenance_digest: Some(digest_ref('4')),
        },
        evaluated_build: eval_build.clone(),
        offered_build: offered_build.clone(),
        sealed_split_manifest_digest: digest_ref('5'),
        harness_revision: "devworks-harness-v1".into(),
        suite_id: id("sealed-suite"),
        suite_revision: Revision::new(1).unwrap(),
        grader_digest: Digest::try_from("6".repeat(64)).unwrap(),
    };
    let exec = ArmExecutionSpec {
        tools: vec!["code.source".into()],
        max_turns: 8,
        max_output_tokens: 4096,
        wall_time_budget_ms: 60_000,
        thinking_mode: ThinkingMode::Enabled {
            max_thinking_tokens: 1024,
        },
        role_peers: Default::default(),
        max_infra_retries: 1,
        temperature: 0.0,
        top_p: 1.0,
    };
    let base_arm = FrozenArmConfig {
        arm_kind: ComparisonArmKind::Base,
        frozen_checkpoint_digest: digest_ref('a'),
        mutable_weights: false,
        execution: exec.clone(),
    };
    let adapter_arm = FrozenArmConfig {
        arm_kind: ComparisonArmKind::Adapter,
        frozen_checkpoint_digest: adapter_digest.to_owned(),
        mutable_weights: false,
        execution: exec,
    };
    let project = ProjectId(id("proj-eval"));
    let mut planned = Vec::new();
    let mut base_obs = Vec::new();
    let mut adapter_obs = Vec::new();
    for idx in 0..10u32 {
        let cid = id(&format!("case-{idx:02}"));
        let cdigest = Digest::try_from(format!("{idx:064x}")).unwrap();
        let lid = id(&format!("lineage-{idx:02}"));
        planned.push(SealedCaseSpec {
            case_id: cid.clone(),
            case_identity: cdigest.clone(),
            lineage_id: lid.clone(),
            project_id: project.clone(),
            workflow: WorkflowKind::Coding,
            split: DatasetSplit::SealedFinal,
            required_seeds: vec![7],
        });
        let base_ok = idx < 4;
        let adapter_ok = if qualifying { idx < 9 } else { idx < 3 };
        base_obs.push(ArmCaseObservation {
            arm: ComparisonArmKind::Base,
            case_id: cid.clone(),
            case_identity: cdigest.clone(),
            lineage_id: lid.clone(),
            project_id: project.clone(),
            workflow: WorkflowKind::Coding,
            split: DatasetSplit::SealedFinal,
            attempts: vec![SealedAttemptObservation {
                seed: 7,
                outcome: if base_ok {
                    SealedAttemptOutcome::Passed {
                        turns_used: 3,
                        budget_limit: 8,
                    }
                } else {
                    SealedAttemptOutcome::Failed {
                        turns_used: 4,
                        budget_limit: 8,
                        reason: "base_failed".into(),
                    }
                },
                infra_retries_used: 0,
                broker_refusal: false,
                early_completion: false,
                wall_time_ms: 1000,
                total_tokens: 1000,
                turns_used: if base_ok { 3 } else { 4 },
            }],
        });
        adapter_obs.push(ArmCaseObservation {
            arm: ComparisonArmKind::Adapter,
            case_id: cid,
            case_identity: cdigest,
            lineage_id: lid,
            project_id: project.clone(),
            workflow: WorkflowKind::Coding,
            split: DatasetSplit::SealedFinal,
            attempts: vec![SealedAttemptObservation {
                seed: 7,
                outcome: if adapter_ok {
                    SealedAttemptOutcome::Passed {
                        turns_used: 2,
                        budget_limit: 8,
                    }
                } else {
                    SealedAttemptOutcome::Failed {
                        turns_used: 3,
                        budget_limit: 8,
                        reason: "adapter_failed".into(),
                    }
                },
                infra_retries_used: 0,
                broker_refusal: false,
                early_completion: false,
                wall_time_ms: 800,
                total_tokens: 800,
                turns_used: if adapter_ok { 2 } else { 3 },
            }],
        });
    }
    let thresholds = PreregisteredThresholds {
        min_paired_cases: 10,
        min_coverage: 0.9,
        max_unavailable_rate: 0.1,
        confidence_level: 0.95,
        bootstrap_resamples: 200,
        min_correctness_lift: 0.05,
        noninferiority_margin: 0.02,
        max_workflow_regression: 0.05,
        max_broker_refusal_regression: 0.02,
        max_early_completion_regression: 0.02,
    };
    let eff = EfficiencyGateSpec {
        primary_metric: EfficiencyMetricKind::WallTimeMs,
        min_relative_reduction: 0.05,
        max_wall_time_regression: Some(0.1),
        max_token_regression: Some(0.1),
        max_turns_regression: Some(0.1),
    };
    let parity_gate = BuildParityGateSpec {
        min_parity_samples: 8,
        max_pass_rate_delta: 0.02,
        max_output_divergence: 0.05,
        max_logit_delta: Some(0.05),
    };
    let prereg = SealedComparisonPreregistration::build(
        "cmp-dw478",
        bindings,
        base_arm,
        adapter_arm,
        planned,
        thresholds,
        eff,
        parity_gate,
        &redactor,
    )
    .unwrap();
    let parity = include_parity.then(|| BuildParityEvidence {
        offered_build,
        evaluated_build: eval_build,
        base_model: base,
        base_checkpoint_digest: digest_ref('a'),
        adapter_digest: adapter_digest.to_owned(),
        harness_revision: "devworks-harness-v1".into(),
        grader_digest: Digest::try_from("6".repeat(64)).unwrap(),
        sample_count: 10,
        measured_pass_rate_delta: 0.0,
        measured_output_divergence: 0.01,
        measured_max_logit_delta: Some(0.01),
        parity_evidence_digest: digest_ref('7'),
    });
    evaluate_sealed_comparison(
        &prereg,
        &prereg.preregistration_digest,
        &base_obs,
        &adapter_obs,
        parity.as_ref(),
        None,
        &redactor,
    )
    .unwrap()
}

pub(super) fn build_receipt(accepted: bool) -> InstalledBuildQualificationReceipt {
    InstalledBuildQualificationReceipt::build(
        digest_ref('8'),
        "macos-arm64",
        "inference-v0.12.0",
        "mlx",
        accepted,
        T0,
    )
    .unwrap()
}

pub(super) fn build_witnesses(
    base: BaseModelBinding,
    tier: BuildQuantizationTier,
    adapter_digest: &str,
    failed: Option<AdapterCapabilityKind>,
) -> AdapterCapabilityWitnessSet {
    let mk = |cap: AdapterCapabilityKind| {
        if failed == Some(cap) {
            CapabilityWitness::failed(cap, digest_ref('9'), "witness failed").unwrap()
        } else {
            CapabilityWitness::passed(cap, digest_ref('9')).unwrap()
        }
    };
    AdapterCapabilityWitnessSet::build(
        digest_ref('8'),
        "macos-arm64",
        "inference-v0.12.0",
        "mlx",
        tier,
        base,
        adapter_digest,
        mk(AdapterCapabilityKind::Tools),
        mk(AdapterCapabilityKind::Reasoning),
        mk(AdapterCapabilityKind::StructuredOutput),
        mk(AdapterCapabilityKind::Images),
        mk(AdapterCapabilityKind::CleanCancellation),
    )
    .unwrap()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct EmbeddedLoadEvent {
    pub(super) snapshot: String,
    pub(super) adapter: Option<devworks_core::providers::local::AdapterLoadTarget>,
}

#[derive(Clone)]
pub(super) struct ScriptedEmbeddedAdapterRuntime {
    expected_snapshot: String,
    pub(super) loads: Arc<Mutex<Vec<EmbeddedLoadEvent>>>,
    pub(super) reply: Option<Arc<EmbeddedReply>>,
    pub(super) fail_adapted_mismatch: Arc<std::sync::atomic::AtomicBool>,
}

impl ScriptedEmbeddedAdapterRuntime {
    pub(super) fn new(expected_snapshot: impl Into<String>) -> Self {
        Self {
            expected_snapshot: expected_snapshot.into(),
            reply: None,
            loads: Arc::new(Mutex::new(Vec::new())),
            fail_adapted_mismatch: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    pub(super) fn base_load_count(&self) -> usize {
        self.loads
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.adapter.is_none())
            .count()
    }

    pub(super) fn adapted_load_count(&self) -> usize {
        self.loads
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.adapter.is_some())
            .count()
    }
}

pub(super) type EmbeddedReply =
    dyn Fn(&devworks_core::providers::local::Request, bool) -> String + Send + Sync;

struct ScriptedEmbeddedLoaded {
    reply: Option<Arc<EmbeddedReply>>,
    adapted: bool,
    reply_text: String,
    emit_tool: bool,
}

impl devworks_core::providers::local::Loaded for ScriptedEmbeddedLoaded {
    fn generate(
        &self,
        request: &devworks_core::providers::local::Request,
        cancellation: &Cancellation,
        event: &mut dyn FnMut(devworks_core::providers::local::Delta),
    ) -> Result<devworks_core::providers::local::Output, devworks_core::providers::local::Fault>
    {
        use devworks_core::providers::local;
        if cancellation.is_cancelled() {
            return Ok(local::Output {
                finish: local::Finish::Cancelled,
                tools: Vec::new(),
                reasoning: None,
                usage: local::Usage::default(),
            });
        }
        event(local::Delta::Reasoning("local-thought".into()));
        let text = self.reply.as_ref().map_or_else(
            || self.reply_text.clone(),
            |reply| reply(request, self.adapted),
        );
        event(local::Delta::Text(text));
        let usage = local::Usage {
            prompt_tokens: Some(16),
            generated_tokens: Some(5),
            prefix_hit_tokens: Some(0),
        };
        event(local::Delta::Usage(usage));
        let tools = if self.emit_tool && !request.tools.is_empty() {
            vec![local::ToolCall {
                name: request.tools[0].wire_name.clone(),
                arguments: serde_json::from_value(json!({"sessionId": "session"})).unwrap(),
            }]
        } else {
            Vec::new()
        };
        Ok(local::Output {
            finish: local::Finish::Stop,
            tools,
            reasoning: Some("local-thought".into()),
            usage,
        })
    }

    fn synchronize(&self) -> Result<(), devworks_core::providers::local::Fault> {
        Ok(())
    }
}

impl devworks_core::providers::local::Runtime for ScriptedEmbeddedAdapterRuntime {
    fn profile(
        &self,
        model_id: &Id,
    ) -> Result<devworks_core::providers::local::Profile, StorageError> {
        if model_id.as_str() != self.expected_snapshot {
            return Err(StorageError::unavailable(
                devworks_core::ports::storage::Unavailable::UnsupportedRuntime,
                "LocalSnapshotMissing",
            ));
        }
        Ok(devworks_core::providers::local::Profile {
            snapshot: self.expected_snapshot.clone(),
            context_tokens: 10_000,
            efforts: vec!["Low".into(), "High".into(), "XHigh".into()],
            images: true,
            tools: true,
            thinking: true,
            structured_output: true,
        })
    }

    fn publication(&self, snapshot: &str) -> Result<u64, devworks_core::providers::local::Fault> {
        if snapshot != self.expected_snapshot {
            return Err(devworks_core::providers::local::Fault {
                code: "LocalSnapshotMissing",
                detail: "unknown snapshot".into(),
            });
        }
        Ok(0)
    }

    fn load(
        &self,
        snapshot: &str,
        _cancellation: &Cancellation,
    ) -> Result<
        devworks_core::providers::local::LoadedSnapshot,
        devworks_core::providers::local::Fault,
    > {
        self.loads.lock().unwrap().push(EmbeddedLoadEvent {
            snapshot: snapshot.to_owned(),
            adapter: None,
        });
        Ok(devworks_core::providers::local::LoadedSnapshot {
            publication: 0,
            model: Box::new(ScriptedEmbeddedLoaded {
                reply: self.reply.clone(),
                adapted: false,
                reply_text: "base-embedded-reply".into(),
                emit_tool: false,
            }),
        })
    }

    fn load_adapted(
        &self,
        snapshot: &str,
        adapter: &devworks_core::providers::local::AdapterLoadTarget,
        _cancellation: &Cancellation,
    ) -> Result<
        devworks_core::providers::local::LoadedSnapshot,
        devworks_core::providers::local::Fault,
    > {
        self.loads.lock().unwrap().push(EmbeddedLoadEvent {
            snapshot: snapshot.to_owned(),
            adapter: Some(adapter.clone()),
        });
        if self
            .fail_adapted_mismatch
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(devworks_core::providers::local::Fault {
                code: "LocalAdapterMismatch",
                detail: "scripted adapter digest mismatch".into(),
            });
        }
        Ok(devworks_core::providers::local::LoadedSnapshot {
            publication: 0,
            model: Box::new(ScriptedEmbeddedLoaded {
                reply: self.reply.clone(),
                adapted: true,
                reply_text: format!("adapted-embedded-reply:{}", adapter.expected_adapter_digest),
                emit_tool: false,
            }),
        })
    }
}

pub(super) fn admit_embedded_adapter(
    store: &dyn ApplicationStore,
    owner: &InvocationContext,
    model: &Id,
    disk: &DiskAdapterFixture,
) -> QualifiedAdapterRouteRecord {
    let adapter_route_id = qualified_adapter_embedded_route_id(model, &disk.adapter_digest);
    let base = qwen4_base_binding(&disk.base_config_sha256);
    let matrix = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7394-mlx-q4-embedded".into(),
        source: ServingMatrixSource::Qwen4Sw7394,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_model: base.clone(),
        qualified: true,
        published_digest: digest_ref('1'),
    }])
    .unwrap();
    let d5 = build_d5_report(
        base.clone(),
        &disk.adapter_digest,
        BuildQuantizationTier::Q4,
        BuildQuantizationTier::Q4,
        false,
        true,
    );
    let receipt = build_receipt(true);
    let live_build = build_live_build();
    let witnesses = build_witnesses(
        base.clone(),
        BuildQuantizationTier::Q4,
        &disk.adapter_digest,
        None,
    );
    let candidate = QualifiedAdapterRouteCandidate {
        route_model_id: adapter_route_id,
        display_name: "Qwen4 Q4 Embedded Qualified Adapter".into(),
        base_route_model_id: model.clone(),
        connection_id: id("connection"),
        base_model: base,
        adapter_id: "qwen4-harness-v1".into(),
        adapter_digest: disk.adapter_digest.clone(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        installed_build_digest: digest_ref('8'),
        context_tokens: None,
        efforts: Vec::new(),
    };
    let owner = owner.clone();
    write(store, move |tx| {
        let evidence = QualifiedAdapterEvidence {
            serving_matrix: Some(&matrix),
            d5_report: Some(&d5),
            installed_build: Some(&live_build),
            installed_build_receipt: Some(&receipt),
            capability_witnesses: Some(&witnesses),
        };
        let redactor = Redactor::default();
        Ok(
            admit_qualified_adapter_route(tx, &owner, &candidate, &evidence, &redactor)
                .expect("EmbeddedLocal qualified adapter admission must succeed"),
        )
    })
    .unwrap()
}
