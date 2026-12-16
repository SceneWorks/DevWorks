//! End-to-end tests for DW-478 ("Offer the qualified adapter behind the router"):
//! - AC1: Opt-in named route selection, durable identity, authorization, tier isolation, and clean
//!   return to base route.
//! - AC2: Exact four-gate qualification (`SW-7394` Qwen 4 `q4`/`q8`/`bf16`; `SW-7293` Qwen 3.8
//!   `bf16`-only; accepted DW-477 D5 report with exact build/parity binding; accepted DW-472
//!   installed-build receipt; all 5 DevWorks capability witnesses), `LocalFree` enforcement,
//!   revocation, and concrete structured unavailability reasons.
//! - AC3: Overlapping concurrent base + adapted requests with strict weight & KV-cache isolation,
//!   eviction + reload, simulated restart restoration, on-disk PEFT & base `config.json` tamper
//!   refusal (fail-closed), clean cancellation, `LocalFree` accounting, and transcript/attempt
//!   provenance.

use super::*;
use devworks_core::authority::redact::Redactor;
use devworks_core::ports::usage::CostClassification;
use devworks_core::protocol::ProjectId;
use devworks_core::protocol::records::{EffortName, RouteIntent};
use devworks_core::services::evals::sealed_comparison::{
    AdapterBinding, ArmCaseObservation, ArmExecutionSpec, BaseModelBinding, BaseModelFamily,
    BuildParityEvidence, BuildParityGateSpec, BuildQuantizationTier, ComparisonArmKind,
    DatasetSplit, EfficiencyGateSpec, EfficiencyMetricKind, FrozenArmConfig,
    PreregisteredThresholds, QualificationDecision, RuntimeBuildBinding, SealedAttemptObservation,
    SealedAttemptOutcome, SealedCaseSpec, SealedComparisonBindings,
    SealedComparisonPreregistration, SealedComparisonReport, ThinkingMode, WorkflowKind,
    evaluate_sealed_comparison,
};
use devworks_core::services::evals::training_pilot::{
    PEFT_ADAPTER_CONFIG_FILENAME, PEFT_ADAPTER_WEIGHTS_FILENAME, QWEN4_OFFICIAL_BASE_REPO,
    QWEN4_OFFICIAL_BASE_REVISION, QWEN38_OFFICIAL_BASE_REPO, QWEN38_OFFICIAL_BASE_REVISION,
    canonical_adapter_digest,
};
use devworks_core::services::router::qualified_adapter::{
    ADAPTER_ARTIFACT_TAMPERED, ADAPTER_BASE_CONFIG_TAMPERED, ADAPTER_INSTALLED_BUILD_MISMATCH,
    ADAPTER_INSTALLED_BUILD_UNQUALIFIED, ADAPTER_MISSING_INSTALLED_BUILD_QUALIFICATION,
    ADAPTER_NOT_QUALIFIED, ADAPTER_OPT_IN_ONLY, ADAPTER_QWEN38_REQUIRES_BF16,
    ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION, ADAPTER_ROUTE_DISABLED,
    ADAPTER_SEALED_COMPARISON_MISMATCH, ADAPTER_SERVING_MATRIX_UNQUALIFIED, AdapterCapabilityKind,
    AdapterCapabilityWitnessSet, CapabilityWitness, InstalledBuildIdentity,
    InstalledBuildQualificationReceipt, QUALIFIED_ADAPTER_ENDPOINT_PROFILE,
    QUALIFIED_ADAPTER_REFUSAL_AGGREGATE, QualifiedAdapterError, QualifiedAdapterEvidence,
    QualifiedAdapterRouteCandidate, QualifiedAdapterRouteRecord, ServingMatrixEntry,
    ServingMatrixSource, ServingQualificationMatrix, admit_qualified_adapter_route,
    load_active_qualified_adapter_route, qualified_adapter_embedded_route_id,
    reverify_qualified_adapter_for_reload, revoke_qualified_adapter_route,
};
use devworks_core::services::usage::accounting;
use devworks_engine::providers::driver::NativeInvocation;
use devworks_engine::providers::qualified_adapter::{
    AdapterRuntimeManager, BaseRuntimeConfig, FsAdapterArtifactVerifier, HEADER_ADAPTER_DIGEST,
    HEADER_ADAPTER_ROUTE_DIGEST, HEADER_ATTEMPT_ID, HEADER_BACKEND, HEADER_BASE_CONFIG_SHA256,
    HEADER_BUILD_TIER, HEADER_KV_NAMESPACE, HEADER_ROUTE_MODE, HEADER_RUNTIME_TAG,
    InstalledAdapterPaths, ROUTE_MODE_BASE, ROUTE_MODE_QUALIFIED_ADAPTER, WeightBinding,
};
use std::path::PathBuf;
use std::sync::Barrier;

fn digest_ref(ch: char) -> String {
    format!("sha256:{}", ch.to_string().repeat(64))
}

struct DiskAdapterFixture {
    base_config_path: PathBuf,
    peft_dir: PathBuf,
    base_config_sha256: String,
    adapter_digest: String,
}

fn create_disk_adapter_fixture(root: &std::path::Path, label: &str) -> DiskAdapterFixture {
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

fn create_disk_adapter_fixture_sharing_base(
    root: &std::path::Path,
    label: &str,
    shared_base_config_path: &std::path::Path,
    shared_base_config_sha256: &str,
) -> DiskAdapterFixture {
    let canonical_root = std::fs::canonicalize(root).unwrap();
    let dir = canonical_root.join(format!("adapter-fixture-{label}"));
    let peft_dir = dir.join("peft");
    std::fs::create_dir_all(&peft_dir).unwrap();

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
        base_config_path: shared_base_config_path.to_path_buf(),
        peft_dir,
        base_config_sha256: shared_base_config_sha256.to_owned(),
        adapter_digest,
    }
}

fn build_live_build() -> InstalledBuildIdentity {
    InstalledBuildIdentity {
        installed_build_digest: digest_ref('8'),
        platform: "macos-arm64".into(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
    }
}

fn qwen4_base_binding(config_sha256: &str) -> BaseModelBinding {
    BaseModelBinding {
        family: BaseModelFamily::Qwen4Moe,
        repo_id: QWEN4_OFFICIAL_BASE_REPO.into(),
        revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
        config_sha256: config_sha256.to_owned(),
    }
}

fn qwen38_base_binding(config_sha256: &str) -> BaseModelBinding {
    BaseModelBinding {
        family: BaseModelFamily::Qwen38Dense,
        repo_id: QWEN38_OFFICIAL_BASE_REPO.into(),
        revision: QWEN38_OFFICIAL_BASE_REVISION.into(),
        config_sha256: config_sha256.to_owned(),
    }
}

fn build_d5_report(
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

fn build_receipt(accepted: bool) -> InstalledBuildQualificationReceipt {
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

fn build_witnesses(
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

fn setup_base_qwen_model(store: &dyn ApplicationStore, base_model_id: &str, upstream_repo: &str) {
    let base_model_id = base_model_id.to_owned();
    let upstream_repo = upstream_repo.to_owned();
    write(store, move |tx| {
        let mut conn = tx.router().connection(&id("connection"))?.unwrap();
        let rev = conn.revision;
        let mut discovered = conn.discovered.unwrap_or_default();
        if !discovered.iter().any(|d| d.id == upstream_repo) {
            discovered.push(DiscoveredModel {
                id: upstream_repo.clone(),
                context_tokens: Some(131_072),
            });
        }
        conn.discovered = Some(discovered);
        conn.local_free = true;
        tx.router().put_connection(&conn, Some(rev))?;
        tx.router().put_route_model(
            &StoredRouteModel {
                id: id(&base_model_id),
                display_name: format!("Base {upstream_repo}"),
                endpoint_profile: QUALIFIED_ADAPTER_ENDPOINT_PROFILE.into(),
                upstream_model_id: upstream_repo,
                enabled: true,
                efforts: vec!["High".into()],
                image_input: true,
                tools: true,
                context_tokens: Some(131_072),
                connection_id: Some(id("connection")),
                position: 20,
                revision: 1,
                updated_at_ms: T0,
            },
            None,
        )?;
        Ok(())
    })
    .unwrap();
}

fn admit_qwen4_q4(
    store: &dyn ApplicationStore,
    owner: &InvocationContext,
    disk: &DiskAdapterFixture,
    route_id: &str,
    base_id: &str,
) -> QualifiedAdapterRouteRecord {
    let base = qwen4_base_binding(&disk.base_config_sha256);
    let matrix = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7394:qwen4:mlx:q4:v1".into(),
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
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Q4,
        true,
        true,
    );
    assert_eq!(d5.decision, QualificationDecision::Qualified);
    let receipt = build_receipt(true);
    let witnesses = build_witnesses(
        base.clone(),
        BuildQuantizationTier::Q4,
        &disk.adapter_digest,
        None,
    );
    let candidate = QualifiedAdapterRouteCandidate {
        route_model_id: id(route_id),
        display_name: "Qwen4-35B-A3B Harness Adapter (q4)".into(),
        base_route_model_id: id(base_id),
        connection_id: id("connection"),
        base_model: base,
        adapter_id: "qwen4-harness-v1".into(),
        adapter_digest: disk.adapter_digest.clone(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        installed_build_digest: digest_ref('8'),
        context_tokens: Some(131_072),
        efforts: vec!["High".into()],
    };
    let owner_ctx = owner.clone();
    let live_build = build_live_build();
    write(store, move |tx| {
        admit_qualified_adapter_route(
            tx,
            &owner_ctx,
            &candidate,
            &QualifiedAdapterEvidence {
                serving_matrix: Some(&matrix),
                d5_report: Some(&d5),
                installed_build: Some(&live_build),
                installed_build_receipt: Some(&receipt),
                capability_witnesses: Some(&witnesses),
            },
            &Redactor::default(),
        )
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))
    })
    .unwrap()
}

fn build_driver_with_runtime(
    f: &Fx,
    http: Arc<dyn StreamingHttp>,
    runtime: Arc<AdapterRuntimeManager>,
) -> Arc<NativeProviders> {
    let router = Arc::new(InferenceRouter::new(
        f.h.ids.clone(),
        f.h.clock(),
        f.connections.clone(),
    ));
    let cases = UseCases::new()
        .with_router(router)
        .with_connections(f.connections.clone())
        .with_agents(Arc::new(
            devworks_core::services::agents::AgentService::new(
                f.h.ids.clone(),
                Arc::new(ControlService::new(f.h.ids.clone())),
            ),
        ))
        .with_sessions(Arc::new(
            devworks_core::services::sessions::SessionService::new(
                f.h.ids.clone(),
                f.store.clone(),
            ),
        ));
    let schemas = Arc::new(RegisteredSchemas::new(
        f.store.clone(),
        cases,
        None,
        f.artifacts.clone(),
    ));
    let config = ProviderComposition::new(http).with_adapter_runtime(runtime);
    NativeProviders::new(
        f.store.clone(),
        f.artifacts.clone(),
        f.connections.clone(),
        f.usage.clone(),
        schemas,
        config,
    )
}

fn insert_session(store: &dyn ApplicationStore, session_id: &str, actor: &ActorId) {
    let session_id = session_id.to_owned();
    let actor = actor.clone();
    write(store, move |tx| {
        tx.sessions().insert_session(&StoredSession {
            id: id(&session_id),
            conversation_id: id(&format!("conv-{session_id}")),
            agent_id: actor.clone(),
            project_id: None,
            root_id: None,
            title: format!("Session {session_id}"),
            context_epoch: 0,
            revision: 1,
            created_by: actor,
            created_at_ms: T0,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })
    })
    .unwrap();
}

fn make_chat_invocation(
    f: &Fx,
    ctx: InvocationContext,
    session_id: &str,
    model_id: &str,
    request_id: &str,
    admission_key: &str,
    prompt_text: &str,
) -> NativeInvocation {
    let model = read(f.store.as_ref(), |s| s.router().route_model(&id(model_id))).unwrap();
    let intent = RouteIntent::Model {
        model_id: id(model_id),
    };
    let pin = read(f.store.as_ref(), |s| {
        s.router().session_pin(&id(session_id))
    });
    let pin_fence = pin
        .as_ref()
        .map(|p| devworks_core::services::router::accounting::PinFence {
            id: p.pin_id.clone(),
            revision: p.revision,
        });
    let query = PriceQuery {
        catalog_model_id: id(model_id),
        provider_model_id: Some(model.upstream_model_id.clone()),
        connection_id: id("connection"),
        endpoint_profile: QUALIFIED_ADAPTER_ENDPOINT_PROFILE.into(),
        service_tier: None,
        input_tokens: Some(16),
        cache_write_ttl_ms: None,
        processing_region: None,
        required_modalities: vec!["Text".into()],
    };
    let (quote, price_generation, override_revision) = read(f.store.as_ref(), |s| {
        Ok((
            devworks_core::services::prices::CatalogPriceResolver.quote(s, &query)?,
            s.usage().price_revision()?,
            s.usage().price_override_revision(&id(model_id))?,
        ))
    });
    let context_payload = ProviderContext {
        version: 1,
        instructions: vec![TextBlock {
            text: "Qualified adapter test instructions".into(),
            cache: None,
        }],
        instruction_stamps: vec![],
        skill_stamp: None,
        lesson_stamp: None,
        messages: vec![Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: prompt_text.into(),
                cache: None,
            }],
        }],
        parameters: GenerationParameters {
            response_mode: Some(devworks_core::providers::ResponseMode::Aggregate),
            ..Default::default()
        },
    };
    let context_ref = f.bytes(&serde_json::to_vec(&context_payload).unwrap());
    let request = InferenceRequest {
        options: InferenceOptions {
            selection: ModelSelection::Model {
                model_id: id(model_id),
            },
            effort: None,
            output_schema: None,
            deadline_ms: 5000,
        },
        authority_revision: Revision::new(1).unwrap(),
        control_generation: Revision::new(1).unwrap(),
        instruction_revision: Revision::new(1).unwrap(),
        cancellation_revision: Revision::new(1).unwrap(),
        protocol: Protocol::Draft1,
        request_id: id(request_id),
        purpose: InferencePurpose::Conversation,
        attribution: Attribution::Workspace {
            session_id: id(session_id),
        },
        input: InferenceInput::Generation {
            session_id: id(session_id),
            context: context_ref,
            context_epoch: Counter::new(0).unwrap(),
            tools: vec![],
            response_headroom_tokens: Revision::new(64).unwrap(),
            requires_images: false,
            requires_parallel_tools: false,
        },
    };
    let logical = RequestAdmission {
        request_id: id(request_id),
        purpose: Purpose::Conversation,
        session_id: Some(id(session_id)),
        project_id: None,
        root_id: None,
        model_id: id(model_id),
        connection_id: id("connection"),
        pin_id: pin.as_ref().map(|p| p.pin_id.clone()),
        args_digest: "a".repeat(64),
    };
    let attempt = AttemptRequest {
        admission_key: id(admission_key),
        request_id: id(request_id),
        actor_id: ctx.principal().clone(),
        work_id: None,
        job_run_id: None,
        role: "Assistant".into(),
        query,
        quote,
        price_generation,
        override_revision,
        pricing: PricingContext {
            input_semantics: InputSemantics::Unknown,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        selection: AttemptSelection::Conversation {
            intent,
            effort: EffortName::Default,
            required_capabilities: vec![],
            pin: pin_fence,
        },
        input_tokens: 16,
        output_headroom: 64,
        unit_headroom: vec![],
        expected_context_epoch: Some(0),
        dispatch: None,
        cache_diagnostics: vec![],
    };
    NativeInvocation {
        source_fences: vec![],
        instruction_targets: None,
        context: ctx,
        logical,
        category: ReportCategory::Assistant,
        attempt,
        request,
        nested: None,
    }
}

#[test]
fn ac1_opt_in_qualified_adapter_route_lifecycle_and_base_reselection() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let disk = create_disk_adapter_fixture(&f.h.root, "ac1");

    // Non-owner (Agent) principal CANNOT admit a qualified adapter route.
    let agent = principal(f.store.as_ref(), "rogue-agent", PrincipalKind::Agent);
    let base = qwen4_base_binding(&disk.base_config_sha256);
    let matrix = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7394:qwen4:mlx:q4:v1".into(),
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
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Q4,
        true,
        true,
    );
    let receipt = build_receipt(true);
    let witnesses = build_witnesses(
        base.clone(),
        BuildQuantizationTier::Q4,
        &disk.adapter_digest,
        None,
    );
    let candidate = QualifiedAdapterRouteCandidate {
        route_model_id: id("qwen4-adapter-q4"),
        display_name: "Qwen4-35B-A3B Harness Adapter (q4)".into(),
        base_route_model_id: id("qwen4-base"),
        connection_id: id("connection"),
        base_model: base,
        adapter_id: "qwen4-harness-v1".into(),
        adapter_digest: disk.adapter_digest.clone(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        installed_build_digest: digest_ref('8'),
        context_tokens: Some(131_072),
        efforts: vec!["High".into()],
    };
    let agent_err = write(f.store.as_ref(), {
        let agent = agent.clone();
        let candidate = candidate.clone();
        let matrix = matrix.clone();
        let d5 = d5.clone();
        let live_build = build_live_build();
        let receipt = receipt.clone();
        let witnesses = witnesses.clone();
        move |tx| {
            Ok(admit_qualified_adapter_route(
                tx,
                &agent,
                &candidate,
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&matrix),
                    d5_report: Some(&d5),
                    installed_build: Some(&live_build),
                    installed_build_receipt: Some(&receipt),
                    capability_witnesses: Some(&witnesses),
                },
                &Redactor::default(),
            ))
        }
    })
    .unwrap();
    assert!(matches!(
        agent_err,
        Err(QualifiedAdapterError::PermissionDenied(_))
    ));

    // Owner (Human) admits the qualified adapter route.
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let record = admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk,
        "qwen4-adapter-q4",
        "qwen4-base",
    );
    assert!(record.opt_in_only);
    assert_eq!(record.adapter_digest, disk.adapter_digest);
    assert_eq!(record.base_model.config_sha256, disk.base_config_sha256);
    assert_eq!(record.build_tier, BuildQuantizationTier::Q4);
    assert_eq!(record.serving_matrix_entry_id, "sw-7394:qwen4:mlx:q4:v1");

    // Durable route record loads back intact from storage.
    let loaded = read(f.store.as_ref(), |s| {
        load_active_qualified_adapter_route(s.history(), &id("qwen4-adapter-q4"))
    })
    .expect("active qualified adapter record must persist durably");
    assert_eq!(loaded, record);

    // Tier memberships NEVER auto-include the opt-in adapter.
    let tiers = read(f.store.as_ref(), |s| {
        devworks_core::services::router::tier_members(s.configuration())
    });
    for members in tiers.values() {
        assert!(!members.contains(&id("qwen4-adapter-q4")));
    }

    // Router availability & catalog surface the qualified adapter as available while keeping base intact.
    let router = Arc::new(InferenceRouter::new(
        f.h.ids.clone(),
        f.h.clock(),
        f.connections.clone(),
    ));
    let adapter_avail = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Model {
                    model_id: id("qwen4-adapter-q4"),
                },
                &EffortName::High,
                &["tools", "vision"],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(adapter_avail.available);
    assert_eq!(
        adapter_avail.eligible_model_ids.0,
        vec![id("qwen4-adapter-q4")]
    );

    // Gateway-level commands: opt-in route -> verify pin -> switch back to base cleanly via router.pin.
    let cases = UseCases::new()
        .with_router(router.clone())
        .with_connections(f.connections.clone())
        .with_sessions(Arc::new(
            devworks_core::services::sessions::SessionService::new(
                f.h.ids.clone(),
                f.store.clone(),
            ),
        ));
    let mut seq = 1u64;
    let mut cmd = |ctx: &InvocationContext, name: &str, mut body: Value| {
        seq += 1;
        body["kind"] = json!(name);
        let frame = json!({
            "mode": "Command",
            "protocol": "1.0-draft.1",
            "requestKey": format!("idem-ac1-{seq}"),
            "schemaRevision": 3,
            "body": body,
        });
        let gateway = devworks_core::gateway::Gateway {
            authority: &Authority,
            store: f.store.as_ref(),
            ids: f.h.ids.as_ref(),
        };
        cases
            .command(&gateway, ctx, name, frame.to_string().as_bytes())
            .expect("command frame addressable")
    };

    // Trying to put the adapter into a tier via router.configure MUST fail (opt-in named route only).
    let tier_res = cmd(
        &human,
        "router.configure",
        json!({
            "action": {
                "kind": "Tier",
                "tier": "High",
                "expectedRevision": "1",
                "memberIds": ["qwen4-adapter-q4"]
            }
        }),
    );
    assert!(
        matches!(
            &tier_res,
            devworks_core::protocol::CommandReply::Rejected { .. }
                | devworks_core::protocol::CommandReply::Recorded {
                    receipt: devworks_core::protocol::Receipt {
                        decision: devworks_core::protocol::results::DomainDecision::Refused { .. },
                        ..
                    },
                    ..
                }
        ),
        "qualified adapter must never join a default tier: {tier_res:?}"
    );

    // Trying to forge an unqualified adapter route via router.configure MUST fail.
    let forge_res = cmd(
        &human,
        "router.configure",
        json!({
            "action": {
                "kind": "Model",
                "model": {
                    "id": "forged-adapter",
                    "displayName": "Forged Adapter",
                    "endpointProfile": "CompatibleChat",
                    "upstreamModelId": format!("devworks-adapter://qwen4_moe/Qwen/Qwen4-35B-A3B@rev/q4/{}", "f".repeat(64)),
                    "enabled": true,
                    "tierMemberships": [],
                    "efforts": [],
                    "imageInput": true,
                    "tools": true,
                    "revision": "1",
                    "connectionId": "connection"
                }
            }
        }),
    );
    assert!(
        matches!(
            &forge_res,
            devworks_core::protocol::CommandReply::Rejected { .. }
                | devworks_core::protocol::CommandReply::Recorded {
                    receipt: devworks_core::protocol::Receipt {
                        decision: devworks_core::protocol::results::DomainDecision::Refused { .. },
                        ..
                    },
                    ..
                }
        ),
        "forging devworks-adapter:// via router.configure must be refused: {forge_res:?}"
    );

    // Owner opts in to the qualified adapter on `session`.
    let route_reply = cmd(
        &human,
        "router.route",
        json!({
            "sessionId": "session",
            "expectedContextEpoch": "0",
            "intent": {"kind": "Model", "modelId": "qwen4-adapter-q4"},
            "effort": "High",
            "requiredCapabilities": ["tools", "vision"]
        }),
    );
    assert!(
        matches!(
            &route_reply,
            devworks_core::protocol::CommandReply::Recorded {
                receipt: devworks_core::protocol::Receipt {
                    decision: devworks_core::protocol::results::DomainDecision::Applied { .. },
                    ..
                },
                ..
            }
        ),
        "owner opt-in to qualified adapter should apply: {route_reply:?}"
    );
    let pin_after_opt_in =
        read(f.store.as_ref(), |s| s.router().session_pin(&id("session"))).unwrap();
    assert_eq!(pin_after_opt_in.model_id, id("qwen4-adapter-q4"));
    assert_eq!(
        pin_after_opt_in.upstream_model_id.as_deref(),
        Some(record.upstream_model_id.as_str())
    );

    // Owner switches cleanly back to the base route at any time via router.pin.
    let back_to_base = cmd(
        &human,
        "router.pin",
        json!({
            "sessionId": "session",
            "expectedPinRevision": pin_after_opt_in.revision.to_string(),
            "intent": {"kind": "Model", "modelId": "qwen4-base"},
            "effort": "Default"
        }),
    );
    assert!(
        matches!(
            &back_to_base,
            devworks_core::protocol::CommandReply::Recorded {
                receipt: devworks_core::protocol::Receipt {
                    decision: devworks_core::protocol::results::DomainDecision::Applied { .. },
                    ..
                },
                ..
            }
        ),
        "switching back to base route should apply cleanly: {back_to_base:?}"
    );
    let pin_after_base =
        read(f.store.as_ref(), |s| s.router().session_pin(&id("session"))).unwrap();
    assert_eq!(pin_after_base.model_id, id("qwen4-base"));
    assert_eq!(
        pin_after_base.upstream_model_id.as_deref(),
        Some(QWEN4_OFFICIAL_BASE_REPO)
    );
}

#[test]
fn ac2_matrix_qwen38_bf16_only_d5_dw472_and_capability_witness_gates_fail_closed() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    setup_base_qwen_model(f.store.as_ref(), "qwen38-base", QWEN38_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk4 = create_disk_adapter_fixture(&f.h.root, "ac2-q4");
    let disk38 = create_disk_adapter_fixture(&f.h.root, "ac2-q38");

    // 1. Qwen 3.8 bf16 succeeds with SW-7293 matrix + D5 + DW-472 + 5 witnesses.
    let base38 = qwen38_base_binding(&disk38.base_config_sha256);
    let matrix38 = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7293:qwen38:mlx:bf16:v1".into(),
        source: ServingMatrixSource::Qwen38Sw7293,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Bf16,
        base_model: base38.clone(),
        qualified: true,
        published_digest: digest_ref('2'),
    }])
    .unwrap();
    let d5_38 = build_d5_report(
        base38.clone(),
        &disk38.adapter_digest,
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Bf16,
        false,
        true,
    );
    let receipt_ok = build_receipt(true);
    let witnesses38 = build_witnesses(
        base38.clone(),
        BuildQuantizationTier::Bf16,
        &disk38.adapter_digest,
        None,
    );
    let cand38_bf16 = QualifiedAdapterRouteCandidate {
        route_model_id: id("qwen38-adapter-bf16"),
        display_name: "Qwen3.8-27B Harness Adapter (bf16)".into(),
        base_route_model_id: id("qwen38-base"),
        connection_id: id("connection"),
        base_model: base38.clone(),
        adapter_id: "qwen38-harness-v1".into(),
        adapter_digest: disk38.adapter_digest.clone(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Bf16,
        installed_build_digest: digest_ref('8'),
        context_tokens: Some(131_072),
        efforts: vec![],
    };
    let ok38 = write(f.store.as_ref(), {
        let human = human.clone();
        let cand = cand38_bf16.clone();
        let m = matrix38.clone();
        let d5 = d5_38.clone();
        let live = build_live_build();
        let r = receipt_ok.clone();
        let w = witnesses38.clone();
        move |tx| {
            Ok(admit_qualified_adapter_route(
                tx,
                &human,
                &cand,
                &QualifiedAdapterEvidence {
                    serving_matrix: Some(&m),
                    d5_report: Some(&d5),
                    installed_build: Some(&live),
                    installed_build_receipt: Some(&r),
                    capability_witnesses: Some(&w),
                },
                &Redactor::default(),
            ))
        }
    })
    .unwrap();
    assert!(ok38.is_ok(), "Qwen 3.8 bf16 should qualify: {ok38:?}");

    // 2. Qwen 3.8 q4 and q8 MUST fail closed, emit refusal audits, and NEVER register in router_models.
    for bad_tier in [BuildQuantizationTier::Q4, BuildQuantizationTier::Q8] {
        let route_name = format!("qwen38-adapter-{}", bad_tier.as_str());
        let bad_cand = QualifiedAdapterRouteCandidate {
            route_model_id: id(&route_name),
            build_tier: bad_tier,
            ..cand38_bf16.clone()
        };
        let bad_matrix = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
            entry_id: format!("sw-7293:qwen38:mlx:{}:v1", bad_tier.as_str()),
            source: ServingMatrixSource::Qwen38Sw7293,
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            platform: "macos-arm64".into(),
            build_tier: bad_tier,
            base_model: base38.clone(),
            qualified: true,
            published_digest: digest_ref('2'),
        }])
        .unwrap();
        let bad_d5 = build_d5_report(
            base38.clone(),
            &disk38.adapter_digest,
            BuildQuantizationTier::Bf16,
            bad_tier,
            true,
            true,
        );
        let bad_witnesses = build_witnesses(base38.clone(), bad_tier, &disk38.adapter_digest, None);
        let res = write(f.store.as_ref(), {
            let human = human.clone();
            let live = build_live_build();
            let r = receipt_ok.clone();
            move |tx| {
                Ok(admit_qualified_adapter_route(
                    tx,
                    &human,
                    &bad_cand,
                    &QualifiedAdapterEvidence {
                        serving_matrix: Some(&bad_matrix),
                        d5_report: Some(&bad_d5),
                        installed_build: Some(&live),
                        installed_build_receipt: Some(&r),
                        capability_witnesses: Some(&bad_witnesses),
                    },
                    &Redactor::default(),
                ))
            }
        })
        .unwrap();
        match res {
            Err(QualifiedAdapterError::Unavailable {
                block_codes,
                audit_digest,
                ..
            }) => {
                assert!(block_codes.contains(&ADAPTER_QWEN38_REQUIRES_BF16));
                assert!(audit_digest.is_some(), "refusal audit must be persisted");
            }
            other => panic!("expected Qwen 3.8 {bad_tier:?} refusal, got {other:?}"),
        }
        assert!(
            read(f.store.as_ref(), |s| s
                .router()
                .route_model(&id(&route_name)))
            .is_none(),
            "refused Qwen 3.8 adapter must not appear in router_models"
        );
        let audit_events = read(f.store.as_ref(), |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: QUALIFIED_ADAPTER_REFUSAL_AGGREGATE.into(),
                    id: route_name.clone(),
                },
                0,
                10,
            )
        });
        assert_eq!(audit_events.events.len(), 1);
    }

    // 3. Matrix unqualified, D5 non-qualifying, cross-build D5 mismatch, missing/unaccepted DW-472,
    //    and each failed capability witness fail closed with exact block codes.
    let base4 = qwen4_base_binding(&disk4.base_config_sha256);
    let cand4 = QualifiedAdapterRouteCandidate {
        route_model_id: id("qwen4-adapter-gated"),
        display_name: "Qwen4 Gated".into(),
        base_route_model_id: id("qwen4-base"),
        connection_id: id("connection"),
        base_model: base4.clone(),
        adapter_id: "qwen4-harness-v1".into(),
        adapter_digest: disk4.adapter_digest.clone(),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        installed_build_digest: digest_ref('8'),
        context_tokens: Some(131_072),
        efforts: vec![],
    };
    let good_matrix4 = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7394:qwen4:mlx:q4:v1".into(),
        source: ServingMatrixSource::Qwen4Sw7394,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_model: base4.clone(),
        qualified: true,
        published_digest: digest_ref('1'),
    }])
    .unwrap();
    let good_d5_4 = build_d5_report(
        base4.clone(),
        &disk4.adapter_digest,
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Q4,
        true,
        true,
    );
    let good_witnesses4 = build_witnesses(
        base4.clone(),
        BuildQuantizationTier::Q4,
        &disk4.adapter_digest,
        None,
    );

    let check_refusal = |matrix: Option<&ServingQualificationMatrix>,
                         d5: Option<&SealedComparisonReport>,
                         receipt: Option<&InstalledBuildQualificationReceipt>,
                         witnesses: Option<&AdapterCapabilityWitnessSet>,
                         expected_code: &'static str| {
        let m = matrix.cloned();
        let d = d5.cloned();
        let live = build_live_build();
        let r = receipt.cloned();
        let w = witnesses.cloned();
        let h = human.clone();
        let c = cand4.clone();
        let res = write(f.store.as_ref(), move |tx| {
            Ok(admit_qualified_adapter_route(
                tx,
                &h,
                &c,
                &QualifiedAdapterEvidence {
                    serving_matrix: m.as_ref(),
                    d5_report: d.as_ref(),
                    installed_build: Some(&live),
                    installed_build_receipt: r.as_ref(),
                    capability_witnesses: w.as_ref(),
                },
                &Redactor::default(),
            ))
        })
        .unwrap();
        match res {
            Err(QualifiedAdapterError::Unavailable { block_codes, .. }) => {
                assert!(
                    block_codes.contains(&expected_code),
                    "expected `{expected_code}`, got {block_codes:?}"
                );
            }
            other => panic!("expected Unavailable({expected_code}), got {other:?}"),
        }
    };

    let unqual_matrix = ServingQualificationMatrix::build(vec![ServingMatrixEntry {
        entry_id: "sw-7394:qwen4:mlx:q4:v1".into(),
        source: ServingMatrixSource::Qwen4Sw7394,
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        platform: "macos-arm64".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_model: base4.clone(),
        qualified: false,
        published_digest: digest_ref('1'),
    }])
    .unwrap();
    check_refusal(
        Some(&unqual_matrix),
        Some(&good_d5_4),
        Some(&receipt_ok),
        Some(&good_witnesses4),
        ADAPTER_SERVING_MATRIX_UNQUALIFIED,
    );

    let non_qual_d5 = build_d5_report(
        base4.clone(),
        &disk4.adapter_digest,
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Q4,
        true,
        false,
    );
    check_refusal(
        Some(&good_matrix4),
        Some(&non_qual_d5),
        Some(&receipt_ok),
        Some(&good_witnesses4),
        ADAPTER_NOT_QUALIFIED,
    );

    let bf16_only_d5 = build_d5_report(
        base4.clone(),
        &disk4.adapter_digest,
        BuildQuantizationTier::Bf16,
        BuildQuantizationTier::Bf16,
        false,
        true,
    );
    check_refusal(
        Some(&good_matrix4),
        Some(&bf16_only_d5),
        Some(&receipt_ok),
        Some(&good_witnesses4),
        ADAPTER_SEALED_COMPARISON_MISMATCH,
    );

    check_refusal(
        Some(&good_matrix4),
        Some(&good_d5_4),
        None,
        Some(&good_witnesses4),
        ADAPTER_MISSING_INSTALLED_BUILD_QUALIFICATION,
    );
    let unaccepted_receipt = build_receipt(false);
    check_refusal(
        Some(&good_matrix4),
        Some(&good_d5_4),
        Some(&unaccepted_receipt),
        Some(&good_witnesses4),
        ADAPTER_INSTALLED_BUILD_UNQUALIFIED,
    );

    for cap in AdapterCapabilityKind::ALL {
        let bad_w = build_witnesses(
            base4.clone(),
            BuildQuantizationTier::Q4,
            &disk4.adapter_digest,
            Some(cap),
        );
        check_refusal(
            Some(&good_matrix4),
            Some(&good_d5_4),
            Some(&receipt_ok),
            Some(&bad_w),
            cap.failure_block_code(),
        );
    }

    // 4. Toggling LocalFree off on the connection immediately blocks the admitted Qwen 3.8 bf16
    //    adapter in router availability; turning it back on restores availability; revoking blocks
    //    it permanently while preserving the base route.
    let router = InferenceRouter::new(f.h.ids.clone(), f.h.clock(), f.connections.clone());
    write(f.store.as_ref(), |tx| {
        let mut c = tx.router().connection(&id("connection"))?.unwrap();
        let rev = c.revision;
        c.local_free = false;
        tx.router().put_connection(&c, Some(rev))?;
        Ok(())
    })
    .unwrap();
    let blocked_paid = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Model {
                    model_id: id("qwen38-adapter-bf16"),
                },
                &EffortName::Default,
                &[],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(!blocked_paid.available);
    assert!(
        blocked_paid
            .blocked_reason_codes
            .0
            .iter()
            .any(|c| c.0 == ADAPTER_REQUIRES_LOCAL_FREE_CONNECTION)
    );

    // Restore local_free and revoke the adapter cleanly.
    write(f.store.as_ref(), {
        let human = human.clone();
        move |tx| {
            let mut c = tx.router().connection(&id("connection"))?.unwrap();
            let rev = c.revision;
            c.local_free = true;
            tx.router().put_connection(&c, Some(rev))?;
            revoke_qualified_adapter_route(
                tx,
                &human,
                &id("qwen38-adapter-bf16"),
                "owner retired adapter",
                &Redactor::default(),
            )
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))
        }
    })
    .unwrap();
    let revoked_avail = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Model {
                    model_id: id("qwen38-adapter-bf16"),
                },
                &EffortName::Default,
                &[],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(!revoked_avail.available);
    assert!(
        revoked_avail
            .blocked_reason_codes
            .0
            .iter()
            .any(|c| c.0 == ADAPTER_ROUTE_DISABLED)
    );
    // Base route stays completely available!
    let base_avail = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Model {
                    model_id: id("qwen38-base"),
                },
                &EffortName::Default,
                &[],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(base_avail.available);
}

/// Concurrent HTTP transport that synchronizes two overlapping requests on a barrier so both
/// requests are genuinely in-flight simultaneously, recording exact wire headers and runtime
/// isolation snapshots mid-flight.
struct ConcurrentOverlapHttp {
    barrier: Arc<Barrier>,
    runtime: Arc<AdapterRuntimeManager>,
    captured_requests: Arc<Mutex<Vec<HttpRequest>>>,
    mid_flight_snapshots: Arc<Mutex<Vec<(usize, usize)>>>,
}

impl StreamingHttp for ConcurrentOverlapHttp {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        if cancel.is_cancelled() {
            return Err(TransportError {
                phase: SendPhase::NotSent,
                kind: TransportFailure::Cancelled,
            });
        }
        self.captured_requests.lock().unwrap().push(request.clone());
        // Wait until BOTH overlapping requests (base + adapted) are simultaneously inside open().
        self.barrier.wait();
        let snap = self.runtime.snapshot();
        self.mid_flight_snapshots
            .lock()
            .unwrap()
            .push((snap.in_flight_base, snap.in_flight_adapted));

        let mode = request
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(HEADER_ROUTE_MODE))
            .map(|(_, v)| v.as_str())
            .unwrap_or("unknown");
        let reply_text = if mode == ROUTE_MODE_QUALIFIED_ADAPTER {
            "isolated-adapted-output"
        } else {
            "isolated-base-output"
        };
        let model_echo = serde_json::from_slice::<Value>(request.body.as_deref().unwrap_or(b"{}"))
            .ok()
            .and_then(|v| v["model"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "unknown".into());
        let body = json!({
            "id": format!("chatcmpl-{mode}"),
            "model": model_echo,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": reply_text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18}
        })
        .to_string()
        .into_bytes();

        Ok(Box::new(Stream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "application/json".into())],
            },
            body: VecDeque::from([body]),
            closed: Default::default(),
            reads: Default::default(),
            close_gate: None,
            closing: Default::default(),
            wait_for_cancel: false,
            waiting: Default::default(),
        }))
    }
}

#[test]
fn ac3_overlapping_base_and_adapted_requests_preserve_weight_and_kv_isolation_and_local_free_accounting()
 {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk_a = create_disk_adapter_fixture(&f.h.root, "ac3-overlap-a");
    let disk_b = create_disk_adapter_fixture_sharing_base(
        &f.h.root,
        "ac3-overlap-b",
        &disk_a.base_config_path,
        &disk_a.base_config_sha256,
    );
    let record_a = admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_a,
        "qwen4-adapter-a",
        "qwen4-base",
    );
    let _record_b = admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_b,
        "qwen4-adapter-b",
        "qwen4-base",
    );

    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &id("qwen4-adapter-a"),
        InstalledAdapterPaths {
            base_config_path: disk_a.base_config_path.clone(),
            peft_dir: disk_a.peft_dir.clone(),
        },
    );
    verifier.register(
        &id("qwen4-adapter-b"),
        InstalledAdapterPaths {
            base_config_path: disk_b.base_config_path.clone(),
            peft_dir: disk_b.peft_dir.clone(),
        },
    );
    let runtime = AdapterRuntimeManager::new(2, build_live_build(), verifier);
    runtime.register_base_route(BaseRuntimeConfig {
        base_route_model_id: id("qwen4-base"),
        base_model: qwen4_base_binding(&disk_a.base_config_sha256),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_weights_digest: digest_ref('e'),
    });

    // 1. Direct KV-cache isolation proof across Base vs Adapter A vs Adapter B on the SAME session
    //    and SAME prompt prefix!
    let base_lease = runtime
        .prepare_base_dispatch(
            &AttemptId(id("att-kv-base")),
            &id("qwen4-base"),
            "shared-sess",
            0,
        )
        .unwrap()
        .unwrap();
    let adapter_a_lease = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-kv-a")),
            &id("qwen4-adapter-a"),
            "shared-sess",
            0,
        )
        .unwrap();
    let adapter_b_lease = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-kv-b")),
            &id("qwen4-adapter-b"),
            "shared-sess",
            0,
        )
        .unwrap();

    assert!(matches!(
        base_lease.weight_binding,
        WeightBinding::BaseOnly { .. }
    ));
    assert!(matches!(
        adapter_a_lease.weight_binding,
        WeightBinding::Adapted { ref adapter_digest, .. } if adapter_digest == &disk_a.adapter_digest
    ));
    assert!(matches!(
        adapter_b_lease.weight_binding,
        WeightBinding::Adapted { ref adapter_digest, .. } if adapter_digest == &disk_b.adapter_digest
    ));
    assert_ne!(
        base_lease.kv_namespace_digest,
        adapter_a_lease.kv_namespace_digest
    );
    assert_ne!(
        base_lease.kv_namespace_digest,
        adapter_b_lease.kv_namespace_digest
    );
    assert_ne!(
        adapter_a_lease.kv_namespace_digest,
        adapter_b_lease.kv_namespace_digest
    );

    let prefix = "prefix-digest-shared-prompt";
    runtime
        .put_kv_cache(&base_lease, prefix, 128, "base-kv-state")
        .unwrap();
    runtime
        .put_kv_cache(&adapter_a_lease, prefix, 128, "adapter-a-kv-state")
        .unwrap();
    runtime
        .put_kv_cache(&adapter_b_lease, prefix, 128, "adapter-b-kv-state")
        .unwrap();

    assert_eq!(
        runtime
            .lookup_kv_cache(&base_lease, prefix)
            .unwrap()
            .opaque_state_tag,
        "base-kv-state"
    );
    assert_eq!(
        runtime
            .lookup_kv_cache(&adapter_a_lease, prefix)
            .unwrap()
            .opaque_state_tag,
        "adapter-a-kv-state"
    );
    assert_eq!(
        runtime
            .lookup_kv_cache(&adapter_b_lease, prefix)
            .unwrap()
            .opaque_state_tag,
        "adapter-b-kv-state"
    );
    drop(base_lease);
    drop(adapter_a_lease);
    drop(adapter_b_lease);

    // 2. Real concurrent overlapping base + adapted dispatches through NativeProviders + UsageRuntime!
    insert_session(f.store.as_ref(), "sess-base", f.context.principal());
    insert_session(f.store.as_ref(), "sess-adapted", f.context.principal());

    let captured_requests = Arc::new(Mutex::new(Vec::new()));
    let mid_flight_snapshots = Arc::new(Mutex::new(Vec::new()));
    let overlap_http = Arc::new(ConcurrentOverlapHttp {
        barrier: Arc::new(Barrier::new(2)),
        runtime: runtime.clone(),
        captured_requests: captured_requests.clone(),
        mid_flight_snapshots: mid_flight_snapshots.clone(),
    });
    let driver = build_driver_with_runtime(&f, overlap_http, runtime.clone());

    let base_inv = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-base")),
        "sess-base",
        "qwen4-base",
        "req-overlap-base",
        "adm-overlap-base",
        "hello base",
    );
    let adapted_inv = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-adapted")),
        "sess-adapted",
        "qwen4-adapter-a",
        "req-overlap-adapted",
        "adm-overlap-adapted",
        "hello adapted",
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (base_out, adapted_out) = rt.block_on(async {
        let d1 = driver.clone();
        let d2 = driver.clone();
        let t1 = tokio::spawn(async move { d1.produce_cancellable(base_inv, None).await });
        let t2 = tokio::spawn(async move { d2.produce_cancellable(adapted_inv, None).await });
        (t1.await.unwrap().unwrap(), t2.await.unwrap().unwrap())
    });

    assert_eq!(base_out.result.outcome, Some(AttemptEnd::Completed));
    assert_eq!(adapted_out.result.outcome, Some(AttemptEnd::Completed));
    let base_attempt_id = base_out.result.attempt_id.unwrap();
    let adapted_attempt_id = adapted_out.result.attempt_id.unwrap();
    assert_ne!(base_attempt_id, adapted_attempt_id);

    // Confirm BOTH requests genuinely overlapped in-flight with 1 base + 1 adapted lease.
    let mid = mid_flight_snapshots.lock().unwrap();
    assert_eq!(mid.len(), 2);
    assert!(mid.iter().all(|&(b, a)| b == 1 && a == 1), "{mid:?}");

    // Confirm wire headers were strictly isolated (base has NO adapter headers; adapted carries exact identity).
    let reqs = captured_requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    let header_of = |req: &HttpRequest, name: &str| -> Option<String> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str().to_owned())
    };
    let base_req = reqs
        .iter()
        .find(|r| header_of(r, HEADER_ROUTE_MODE).as_deref() == Some(ROUTE_MODE_BASE))
        .expect("base HTTP request");
    let adapted_req = reqs
        .iter()
        .find(|r| header_of(r, HEADER_ROUTE_MODE).as_deref() == Some(ROUTE_MODE_QUALIFIED_ADAPTER))
        .expect("adapted HTTP request");

    assert!(header_of(base_req, HEADER_ADAPTER_DIGEST).is_none());
    assert!(header_of(base_req, HEADER_ADAPTER_ROUTE_DIGEST).is_none());
    assert_eq!(
        header_of(base_req, HEADER_ATTEMPT_ID).as_deref(),
        Some(base_attempt_id.0.as_str())
    );
    assert_eq!(
        header_of(adapted_req, HEADER_ATTEMPT_ID).as_deref(),
        Some(adapted_attempt_id.0.as_str())
    );
    assert_eq!(
        header_of(adapted_req, HEADER_ADAPTER_DIGEST).as_deref(),
        Some(record_a.adapter_digest.as_str())
    );
    assert_eq!(
        header_of(adapted_req, HEADER_ADAPTER_ROUTE_DIGEST).as_deref(),
        Some(record_a.route_digest.as_str())
    );
    assert_eq!(
        header_of(adapted_req, HEADER_BASE_CONFIG_SHA256).as_deref(),
        Some(record_a.base_model.config_sha256.as_str())
    );
    assert_eq!(
        header_of(adapted_req, HEADER_BUILD_TIER).as_deref(),
        Some("q4")
    );
    assert_eq!(
        header_of(adapted_req, HEADER_RUNTIME_TAG).as_deref(),
        Some("inference-v0.12.0")
    );
    assert_eq!(
        header_of(adapted_req, HEADER_BACKEND).as_deref(),
        Some("mlx")
    );
    assert_ne!(
        header_of(base_req, HEADER_KV_NAMESPACE),
        header_of(adapted_req, HEADER_KV_NAMESPACE)
    );

    // Confirm transcripts are isolated and exact.
    let base_transcript = read(f.store.as_ref(), |s| {
        s.sessions().entries(&id("sess-base"), 0, 500)
    });
    let adapted_transcript = read(f.store.as_ref(), |s| {
        s.sessions().entries(&id("sess-adapted"), 0, 500)
    });
    assert!(format!("{base_transcript:?}").contains("isolated-base-output"));
    assert!(!format!("{base_transcript:?}").contains("isolated-adapted-output"));
    assert!(format!("{adapted_transcript:?}").contains("isolated-adapted-output"));
    assert!(!format!("{adapted_transcript:?}").contains("isolated-base-output"));

    // Confirm BOTH settled under LocalFree accounting with exact provenance diagnostics on the adapted attempt.
    for att_id in [&base_attempt_id.0, &adapted_attempt_id.0] {
        let row = read(f.store.as_ref(), |s| s.usage().inference_attempt(att_id)).unwrap();
        let snap = accounting::snapshot(&row).unwrap();
        assert_eq!(snap.quote.classification, CostClassification::LocalFree);
        let balance = read(f.store.as_ref(), |s| s.usage().attempt_balance(att_id)).unwrap();
        assert_eq!(balance.classification, CostClassification::LocalFree);
        assert_eq!(balance.priced_micro_usd, Some(0));
        assert!(balance.monetary_complete);
        if att_id == &adapted_attempt_id.0 {
            assert!(snap.cache_diagnostics.iter().any(|d| {
                d.kind.0 == "QualifiedAdapterDigest"
                    && d.detail.as_ref().map(|v| v.0.as_str())
                        == Some(record_a.adapter_digest.as_str())
            }));
            assert!(snap.cache_diagnostics.iter().any(|d| {
                d.kind.0 == "QualifiedAdapterRouteDigest"
                    && d.detail.as_ref().map(|v| v.0.as_str())
                        == Some(record_a.route_digest.as_str())
            }));
            assert!(snap.cache_diagnostics.iter().any(|d| {
                d.kind.0 == "QualifiedAdapterInstalledBuildDigest"
                    && d.detail.as_ref().map(|v| v.0.as_str())
                        == Some(record_a.installed_build_digest.as_str())
            }));
            assert!(snap.cache_diagnostics.iter().any(|d| {
                d.kind.0 == "QualifiedAdapterInstalledBuildQualificationDigest"
                    && d.detail.as_ref().map(|v| v.0.as_str())
                        == Some(record_a.installed_build_qualification_digest.as_str())
            }));
            assert!(snap.cache_diagnostics.iter().any(|d| {
                d.kind.0 == "QualifiedAdapterCapabilityWitnessSetDigest"
                    && d.detail.as_ref().map(|v| v.0.as_str())
                        == Some(record_a.capability_witness_set_digest.as_str())
            }));
        }
    }
    // After completion, zero in-flight leases remain.
    let after = runtime.snapshot();
    assert_eq!(after.in_flight_base, 0);
    assert_eq!(after.in_flight_adapted, 0);
}

#[test]
fn ac3_eviction_reload_restart_tamper_refusal_and_clean_cancellation() {
    let aggregate_reply = |text: &str| {
        json!({
            "id": "chatcmpl-local",
            "model": "qwen4-local",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": text},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string()
    };
    let mut script = Script::aggregate(&aggregate_reply("turn-1"));
    script.replies = VecDeque::from([
        aggregate_reply("turn-1").into_bytes(),
        aggregate_reply("turn-2-after-eviction").into_bytes(),
        aggregate_reply("turn-3-after-restart").into_bytes(),
    ]);
    let f = Fx::new("CompatibleChat", script, false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk = create_disk_adapter_fixture(&f.h.root, "ac3-lifecycle");
    let record = admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk,
        "qwen4-adapter-q4",
        "qwen4-base",
    );

    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &id("qwen4-adapter-q4"),
        InstalledAdapterPaths {
            base_config_path: disk.base_config_path.clone(),
            peft_dir: disk.peft_dir.clone(),
        },
    );
    let runtime = AdapterRuntimeManager::new(1, build_live_build(), verifier.clone());
    runtime.register_base_route(BaseRuntimeConfig {
        base_route_model_id: id("qwen4-base"),
        base_model: qwen4_base_binding(&disk.base_config_sha256),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_weights_digest: digest_ref('e'),
    });
    let driver = build_driver_with_runtime(&f, f.http.clone(), runtime.clone());
    let rt = tokio::runtime::Runtime::new().unwrap();

    // 1. Initial adapted turn loads the adapter cleanly.
    insert_session(f.store.as_ref(), "sess-1", f.context.principal());
    let inv1 = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-1")),
        "sess-1",
        "qwen4-adapter-q4",
        "req-1",
        "adm-1",
        "first turn",
    );
    let out1 = rt.block_on(driver.produce_cancellable(inv1, None)).unwrap();
    assert_eq!(out1.result.outcome, Some(AttemptEnd::Completed));
    let snap1 = runtime.snapshot();
    assert_eq!(snap1.load_count, 1);
    assert_eq!(snap1.reload_count, 0);
    assert_eq!(snap1.resident_adapter_routes, vec![id("qwen4-adapter-q4")]);

    // 2. Evict the adapter -> verify unloaded and KV cache purged, then dispatch again -> reloads
    //    and re-verifies cleanly!
    assert!(runtime.evict_adapter(&id("qwen4-adapter-q4")));
    let snap_evicted = runtime.snapshot();
    assert!(snap_evicted.resident_adapter_routes.is_empty());
    assert_eq!(snap_evicted.eviction_count, 1);

    insert_session(f.store.as_ref(), "sess-2", f.context.principal());
    let inv2 = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-2")),
        "sess-2",
        "qwen4-adapter-q4",
        "req-2",
        "adm-2",
        "second turn after eviction",
    );
    let out2 = rt.block_on(driver.produce_cancellable(inv2, None)).unwrap();
    assert_eq!(out2.result.outcome, Some(AttemptEnd::Completed));
    let snap2 = runtime.snapshot();
    assert_eq!(snap2.load_count, 2);
    assert_eq!(snap2.reload_count, 1);
    assert_eq!(snap2.resident_adapter_routes, vec![id("qwen4-adapter-q4")]);

    // 3. Simulate process restart with a brand-new AdapterRuntimeManager + NativeProviders reading
    //    the same durable SQLite store.
    let restarted_runtime = AdapterRuntimeManager::new(1, build_live_build(), verifier.clone());
    let restored = restarted_runtime
        .restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-q4"))
        .unwrap();
    assert_eq!(restored, record);
    let restarted_driver = build_driver_with_runtime(&f, f.http.clone(), restarted_runtime.clone());
    insert_session(f.store.as_ref(), "sess-3", f.context.principal());
    let inv3 = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-3")),
        "sess-3",
        "qwen4-adapter-q4",
        "req-3",
        "adm-3",
        "third turn after restart",
    );
    let out3 = rt
        .block_on(restarted_driver.produce_cancellable(inv3, None))
        .unwrap();
    assert_eq!(out3.result.outcome, Some(AttemptEnd::Completed));
    let req_count_before_tamper = f.http.lock().unwrap().requests.lock().unwrap().len();
    assert_eq!(req_count_before_tamper, 3);

    // 4. Tamper with adapter weights on disk -> after eviction, reload MUST FAIL CLOSED (zero HTTP sent).
    let weights_path = disk.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME);
    let orig_weights = std::fs::read(&weights_path).unwrap();
    std::fs::write(&weights_path, b"TAMPERED-ADAPTER-WEIGHTS").unwrap();
    restarted_runtime.evict_adapter(&id("qwen4-adapter-q4"));
    let tamper_restore =
        restarted_runtime.restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-q4"));
    match tamper_restore {
        Err(QualifiedAdapterError::Unavailable { block_codes, .. }) => {
            assert!(block_codes.contains(&ADAPTER_ARTIFACT_TAMPERED));
        }
        other => panic!("expected AdapterArtifactTampered, got {other:?}"),
    }
    insert_session(f.store.as_ref(), "sess-tamper-1", f.context.principal());
    let inv_tamper_1 = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-tamper-1")),
        "sess-tamper-1",
        "qwen4-adapter-q4",
        "req-tamper-1",
        "adm-tamper-1",
        "should fail closed",
    );
    let tamper_dispatch = rt.block_on(restarted_driver.produce_cancellable(inv_tamper_1, None));
    assert!(
        tamper_dispatch.is_err()
            || tamper_dispatch.unwrap().result.outcome != Some(AttemptEnd::Completed)
    );
    assert_eq!(
        f.http.lock().unwrap().requests.lock().unwrap().len(),
        req_count_before_tamper,
        "tampered adapter must never send an HTTP request"
    );

    // 5. Restore adapter weights, tamper with base config.json -> MUST FAIL CLOSED with BaseConfigTampered.
    std::fs::write(&weights_path, &orig_weights).unwrap();
    let orig_base_cfg = std::fs::read(&disk.base_config_path).unwrap();
    std::fs::write(&disk.base_config_path, b"{\"tampered\":true}").unwrap();
    let base_tamper_restore =
        restarted_runtime.restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-q4"));
    match base_tamper_restore {
        Err(QualifiedAdapterError::Unavailable { block_codes, .. }) => {
            assert!(block_codes.contains(&ADAPTER_BASE_CONFIG_TAMPERED));
        }
        other => panic!("expected AdapterBaseConfigTampered, got {other:?}"),
    }
    std::fs::write(&disk.base_config_path, &orig_base_cfg).unwrap();

    // 6. Clean cancellation releases the active adapter lease cleanly and records Cancelled.
    let cancel_script = {
        let mut s = Script::sse("");
        s.body.clear();
        s.wait_for_cancel = true;
        s
    };
    let waiting = cancel_script.waiting.clone();
    let cancel_http = Arc::new(ScriptHttp(Mutex::new(cancel_script)));
    let cancel_driver =
        build_driver_with_runtime(&f, cancel_http.clone(), restarted_runtime.clone());
    insert_session(f.store.as_ref(), "sess-cancel", f.context.principal());
    let inv_cancel = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-cancel")),
        "sess-cancel",
        "qwen4-adapter-q4",
        "req-cancel",
        "adm-cancel",
        "cancel me cleanly",
    );
    let cancellation = Cancellation::new();
    let cancel_trigger = cancellation.clone();
    let cancelled_out = rt.block_on(async {
        let handle = tokio::spawn(async move {
            cancel_driver
                .produce_cancellable(inv_cancel, Some(cancellation))
                .await
        });
        waiting.notified().await;
        cancel_trigger.cancel();
        handle.await.unwrap().unwrap()
    });
    let DriveOutcome::Settled(balance) = cancelled_out.accounting else {
        panic!("cancelled in-flight attempt must settle cleanly");
    };
    assert!(balance.local_quiescent);
    assert!(
        accounting::summary(&balance)
            .unwrap()
            .cancellation_requested,
        "cancellation must be durably recorded in attempt balance summary"
    );
    assert_eq!(cancelled_out.result.outcome, Some(AttemptEnd::UnknownTail));
    assert!(
        cancel_http.lock().unwrap().closed.load(Ordering::SeqCst),
        "underlying stream must be closed cleanly on cancellation"
    );
    let final_snap = restarted_runtime.snapshot();
    assert_eq!(
        final_snap.in_flight_adapted, 0,
        "clean cancellation must release active adapter lease"
    );
    assert_eq!(final_snap.in_flight_base, 0);

    // Pre-send cancellation fails immediately without dispatching or leaking any lease.
    insert_session(f.store.as_ref(), "sess-cancel-pre", f.context.principal());
    let inv_pre_cancel = make_chat_invocation(
        &f,
        f.context.clone().with_session(id("sess-cancel-pre")),
        "sess-cancel-pre",
        "qwen4-adapter-q4",
        "req-cancel-pre",
        "adm-cancel-pre",
        "cancelled before send",
    );
    let pre_cancelled = Cancellation::new();
    pre_cancelled.cancel();
    let pre_res =
        rt.block_on(restarted_driver.produce_cancellable(inv_pre_cancel, Some(pre_cancelled)));
    assert!(matches!(pre_res, Err(StorageError::Cancelled)));
    assert_eq!(restarted_runtime.snapshot().in_flight_adapted, 0);
}

#[test]
fn fs_verifier_rejects_symlinks_parent_traversal_stray_files_oversized_config_and_streams_weights()
{
    let temp = devworks_test_support::TempRoot::new("dw478-fs").created();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let work_dir = root.join("clean");
    let peft_dir = work_dir.join("peft");
    std::fs::create_dir_all(&peft_dir).unwrap();

    // 1. Multi-chunk (> 64 KiB) safetensors file streams identically to direct sha256_hex.
    let base_cfg_path = work_dir.join("config.json");
    let base_cfg_bytes = br#"{"architectures":["Qwen4ForCausalLM"]}"#;
    std::fs::write(&base_cfg_path, base_cfg_bytes).unwrap();
    let peft_cfg_bytes = br#"{"peft_type":"LORA","r":16,"lora_alpha":32}"#;
    let large_weights: Vec<u8> = (0..(200 * 1024usize))
        .map(|i| ((i * 31 + 17) & 0xff) as u8)
        .collect();
    std::fs::write(peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME), peft_cfg_bytes).unwrap();
    std::fs::write(peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME), &large_weights).unwrap();

    let measured = FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
        base_config_path: base_cfg_path.clone(),
        peft_dir: peft_dir.clone(),
    })
    .unwrap();
    let expected_cfg_sha = devworks_core::fingerprint::sha256_hex(peft_cfg_bytes);
    let expected_wt_sha = devworks_core::fingerprint::sha256_hex(&large_weights);
    assert_eq!(
        measured.base_config_sha256,
        devworks_core::fingerprint::sha256_hex(base_cfg_bytes)
    );
    assert_eq!(
        measured.adapter_digest,
        canonical_adapter_digest(&expected_cfg_sha, &expected_wt_sha)
    );

    // 2. Parent-directory traversal (`..`) rejected on both base_config_path and peft_dir.
    // Append `..` via raw OsString segments rather than `Path::join("..")` because on Windows
    // Rust lexically collapses `..` when pushing onto `\\?\` verbatim paths returned by
    // `std::fs::canonicalize`.
    let append_raw_segment = |base: &std::path::Path, segment: &str| -> std::path::PathBuf {
        let mut raw = base.as_os_str().to_os_string();
        raw.push(std::path::MAIN_SEPARATOR_STR);
        raw.push(segment);
        std::path::PathBuf::from(raw)
    };
    let parent_base_path = append_raw_segment(&append_raw_segment(&peft_dir, ".."), "config.json");
    let err_parent_base = FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
        base_config_path: parent_base_path.clone(),
        peft_dir: peft_dir.clone(),
    });
    assert!(
        matches!(
            err_parent_base,
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ),
        "expected IntegrityViolation for {:?}, got {:?}",
        parent_base_path,
        err_parent_base
    );
    let parent_peft_path = append_raw_segment(&append_raw_segment(&peft_dir, ".."), "peft");
    let err_parent_peft = FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
        base_config_path: base_cfg_path.clone(),
        peft_dir: parent_peft_path.clone(),
    });
    assert!(
        matches!(
            err_parent_peft,
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ),
        "expected IntegrityViolation for {:?}, got {:?}",
        parent_peft_path,
        err_parent_peft
    );

    // 3. Stray file in PEFT directory rejected.
    let stray = peft_dir.join("README.md");
    std::fs::write(&stray, b"stray").unwrap();
    let err_stray = FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
        base_config_path: base_cfg_path.clone(),
        peft_dir: peft_dir.clone(),
    });
    assert!(matches!(
        err_stray,
        Err(QualifiedAdapterError::IntegrityViolation(_))
    ));
    std::fs::remove_file(&stray).unwrap();

    // 4. Oversized JSON config (> 4 MiB) rejected.
    let oversized_base_cfg = work_dir.join("huge-config.json");
    std::fs::write(&oversized_base_cfg, vec![b' '; 4 * 1024 * 1024 + 16]).unwrap();
    let err_oversized = FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
        base_config_path: oversized_base_cfg.clone(),
        peft_dir: peft_dir.clone(),
    });
    assert!(matches!(
        err_oversized,
        Err(QualifiedAdapterError::IntegrityViolation(_))
    ));

    // 5. Leaf symlinks and ancestor symlinks rejected on Unix.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        // Leaf symlink for base_config_path
        let leaf_base_link = work_dir.join("config-link.json");
        symlink(&base_cfg_path, &leaf_base_link).unwrap();
        assert!(matches!(
            FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
                base_config_path: leaf_base_link,
                peft_dir: peft_dir.clone(),
            }),
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ));

        // Leaf symlink for peft_dir itself
        let peft_dir_link = work_dir.join("peft-link");
        symlink(&peft_dir, &peft_dir_link).unwrap();
        assert!(matches!(
            FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
                base_config_path: base_cfg_path.clone(),
                peft_dir: peft_dir_link,
            }),
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ));

        // Leaf symlink for adapter_model.safetensors inside a fresh PEFT dir
        let sym_peft = work_dir.join("peft-with-leaf-link");
        std::fs::create_dir_all(&sym_peft).unwrap();
        std::fs::write(sym_peft.join(PEFT_ADAPTER_CONFIG_FILENAME), peft_cfg_bytes).unwrap();
        symlink(
            peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            sym_peft.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
        )
        .unwrap();
        assert!(matches!(
            FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
                base_config_path: base_cfg_path.clone(),
                peft_dir: sym_peft,
            }),
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ));

        // Ancestor symlink: directory link pointing to `work_dir`
        let ancestor_link = root.join("ancestor-link");
        symlink(&work_dir, &ancestor_link).unwrap();
        assert!(matches!(
            FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
                base_config_path: ancestor_link.join("config.json"),
                peft_dir: peft_dir.clone(),
            }),
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ));
        assert!(matches!(
            FsAdapterArtifactVerifier::measure_paths(&InstalledAdapterPaths {
                base_config_path: base_cfg_path.clone(),
                peft_dir: ancestor_link.join("peft"),
            }),
            Err(QualifiedAdapterError::IntegrityViolation(_))
        ));
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn concurrent_evict_and_prepare_generation_scoped_release_and_restart_guards() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk_a = create_disk_adapter_fixture(&f.h.root, "conc-a");
    let disk_b = create_disk_adapter_fixture_sharing_base(
        &f.h.root,
        "conc-b",
        &disk_a.base_config_path,
        &disk_a.base_config_sha256,
    );
    admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_a,
        "qwen4-adapter-a",
        "qwen4-base",
    );
    admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_b,
        "qwen4-adapter-b",
        "qwen4-base",
    );

    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &id("qwen4-adapter-a"),
        InstalledAdapterPaths {
            base_config_path: disk_a.base_config_path.clone(),
            peft_dir: disk_a.peft_dir.clone(),
        },
    );
    verifier.register(
        &id("qwen4-adapter-b"),
        InstalledAdapterPaths {
            base_config_path: disk_b.base_config_path.clone(),
            peft_dir: disk_b.peft_dir.clone(),
        },
    );
    let runtime = AdapterRuntimeManager::new(1, build_live_build(), verifier.clone());
    runtime.register_base_route(BaseRuntimeConfig {
        base_route_model_id: id("qwen4-base"),
        base_model: qwen4_base_binding(&disk_a.base_config_sha256),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_weights_digest: digest_ref('e'),
    });

    // 1. Deterministic generation-scoped release: L1 on gen 1 is evicted while in flight,
    //    L2 loads gen 2 and populates KV cache; dropping L1 MUST tear down ONLY gen 1 and NEVER
    //    decrement, evict, or purge gen 2!
    let lease_gen1 = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-gen1")),
            &id("qwen4-adapter-a"),
            "sess-gen",
            0,
        )
        .unwrap();
    let gen1 = match &lease_gen1.weight_binding {
        WeightBinding::Adapted {
            slot_generation, ..
        } => *slot_generation,
        other => panic!("expected Adapted binding, got {other:?}"),
    };
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((gen1, 1))
    );

    assert!(runtime.evict_adapter(&id("qwen4-adapter-a")));
    assert_eq!(runtime.resident_slot_info(&id("qwen4-adapter-a")), None);
    assert_eq!(runtime.draining_slot_count(), 1);

    let lease_gen2 = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-gen2")),
            &id("qwen4-adapter-a"),
            "sess-gen",
            0,
        )
        .unwrap();
    let gen2 = match &lease_gen2.weight_binding {
        WeightBinding::Adapted {
            slot_generation, ..
        } => *slot_generation,
        other => panic!("expected Adapted binding, got {other:?}"),
    };
    assert!(gen2 > gen1);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((gen2, 1))
    );
    runtime
        .put_kv_cache(&lease_gen2, "prefix-gen2", 64, "kv-state-gen2")
        .unwrap();

    // Drop L1 (gen 1) while L2 (gen 2) is active.
    drop(lease_gen1);
    assert_eq!(runtime.draining_slot_count(), 0);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((gen2, 1)),
        "dropping gen 1 lease must NOT decrement or evict gen 2"
    );
    assert_eq!(
        runtime
            .lookup_kv_cache(&lease_gen2, "prefix-gen2")
            .map(|e| e.opaque_state_tag),
        Some("kv-state-gen2".to_owned()),
        "gen 1 teardown must NOT purge gen 2 KV cache"
    );
    assert_eq!(runtime.snapshot().eviction_count, 1);

    // 2. `restore_after_restart` MUST NOT clobber an active slot (`active_leases > 0`), and
    //    MUST enforce `max_resident_adapters == 1` when all slots are active.
    let restored_same = runtime
        .restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-a"))
        .unwrap();
    assert_eq!(restored_same.route_model_id, id("qwen4-adapter-a"));
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((gen2, 1)),
        "restore_after_restart must preserve active lease refcount and generation"
    );

    let err_full = runtime.restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-b"));
    assert!(
        matches!(err_full, Err(QualifiedAdapterError::IntegrityViolation(_))),
        "restore_after_restart must enforce max_resident_adapters when existing slot is active"
    );

    drop(lease_gen2);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((gen2, 0))
    );

    // Once idle, restoring adapter B evicts idle adapter A cleanly to preserve max_resident_adapters == 1.
    runtime
        .restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-b"))
        .unwrap();
    let snap = runtime.snapshot();
    assert_eq!(snap.resident_adapter_routes, vec![id("qwen4-adapter-b")]);

    // 3. Multi-threaded race: concurrent `prepare_adapted_dispatch` + `evict_adapter` MUST NEVER
    //    panic (no TOCTOU `.expect(...)`) and must leave 0 in-flight & 0 draining slots.
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();
    for worker in 0..4usize {
        let runtime = runtime.clone();
        let store = f.store.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 0..25usize {
                let att = AttemptId(id(&format!("att-race-{worker}-{iter}")));
                let lease = runtime
                    .prepare_adapted_dispatch(
                        store.as_ref(),
                        &att,
                        &id("qwen4-adapter-a"),
                        "sess-race",
                        0,
                    )
                    .expect("concurrent prepare must succeed without TOCTOU panic");
                std::thread::yield_now();
                drop(lease);
            }
        }));
    }
    for _ in 0..2usize {
        let runtime = runtime.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for _ in 0..25usize {
                let _ = runtime.evict_adapter(&id("qwen4-adapter-a"));
                std::thread::yield_now();
            }
        }));
    }
    for h in handles {
        h.join().expect("worker thread must not panic");
    }
    let after = runtime.snapshot();
    assert_eq!(after.in_flight_adapted, 0);
    assert_eq!(runtime.draining_slot_count(), 0);
}

#[test]
fn live_installed_build_and_base_runtime_mismatch_fail_closed_on_reload_restart_and_dispatch() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk = create_disk_adapter_fixture(&f.h.root, "live-build-mismatch");
    let record = admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk,
        "qwen4-adapter-q4",
        "qwen4-base",
    );

    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &id("qwen4-adapter-q4"),
        InstalledAdapterPaths {
            base_config_path: disk.base_config_path.clone(),
            peft_dir: disk.peft_dir.clone(),
        },
    );

    // 1. Direct `reverify_qualified_adapter_for_reload` fails closed for each mismatched field of
    //    `InstalledBuildIdentity`.
    let base_live = build_live_build();
    let mismatches = [
        InstalledBuildIdentity {
            installed_build_digest: digest_ref('f'),
            ..base_live.clone()
        },
        InstalledBuildIdentity {
            platform: "linux-x86_64".into(),
            ..base_live.clone()
        },
        InstalledBuildIdentity {
            runtime_tag: "inference-v0.13.0".into(),
            ..base_live.clone()
        },
        InstalledBuildIdentity {
            backend: "cuda".into(),
            ..base_live.clone()
        },
    ];
    for wrong_build in &mismatches {
        let res = read(f.store.as_ref(), |s| {
            Ok(reverify_qualified_adapter_for_reload(
                s.history(),
                s.router(),
                &id("qwen4-adapter-q4"),
                &record.adapter_digest,
                &record.base_model.config_sha256,
                wrong_build,
            ))
        });
        match res {
            Err(QualifiedAdapterError::Unavailable { block_codes, .. }) => {
                assert!(block_codes.contains(&ADAPTER_INSTALLED_BUILD_MISMATCH));
            }
            other => panic!("expected AdapterInstalledBuildMismatch, got {other:?}"),
        }

        // 2. `AdapterRuntimeManager` running on mismatched host build fails closed on BOTH
        //    `restore_after_restart` AND `prepare_adapted_dispatch`.
        let wrong_mgr = AdapterRuntimeManager::new(1, wrong_build.clone(), verifier.clone());
        let restore_err =
            wrong_mgr.restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-q4"));
        match restore_err {
            Err(QualifiedAdapterError::Unavailable { block_codes, .. }) => {
                assert!(block_codes.contains(&ADAPTER_INSTALLED_BUILD_MISMATCH));
            }
            other => panic!("expected AdapterInstalledBuildMismatch on restart, got {other:?}"),
        }
        let dispatch_err = wrong_mgr.prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-wrong-build")),
            &id("qwen4-adapter-q4"),
            "sess-wrong-build",
            0,
        );
        match dispatch_err {
            Err(StorageError::InvalidRecord(msg)) => {
                assert!(
                    msg.contains(ADAPTER_INSTALLED_BUILD_MISMATCH),
                    "unexpected dispatch error: {msg}"
                );
            }
            other => panic!("expected InvalidRecord(AdapterInstalledBuildMismatch), got {other:?}"),
        }
    }

    // 3. Matching live `InstalledBuildIdentity` but mismatched registered `BaseRuntimeConfig`
    //    (`build_tier`, `runtime_tag`, `backend`, or `base_model`) MUST fail closed on dispatch
    //    and restart.
    let valid_base_cfg = BaseRuntimeConfig {
        base_route_model_id: id("qwen4-base"),
        base_model: qwen4_base_binding(&disk.base_config_sha256),
        runtime_tag: "inference-v0.12.0".into(),
        backend: "mlx".into(),
        build_tier: BuildQuantizationTier::Q4,
        base_weights_digest: digest_ref('e'),
    };
    let bad_base_configs = [
        BaseRuntimeConfig {
            build_tier: BuildQuantizationTier::Q8,
            ..valid_base_cfg.clone()
        },
        BaseRuntimeConfig {
            runtime_tag: "inference-v0.99.0".into(),
            ..valid_base_cfg.clone()
        },
        BaseRuntimeConfig {
            backend: "cpu".into(),
            ..valid_base_cfg.clone()
        },
        BaseRuntimeConfig {
            base_model: qwen4_base_binding(&"0".repeat(64)),
            ..valid_base_cfg.clone()
        },
    ];
    for bad_base in bad_base_configs {
        let mgr = AdapterRuntimeManager::new(1, build_live_build(), verifier.clone());
        mgr.register_base_route(bad_base);
        let dispatch_err = mgr.prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-bad-base-cfg")),
            &id("qwen4-adapter-q4"),
            "sess-bad-base",
            0,
        );
        match dispatch_err {
            Err(StorageError::InvalidRecord(msg)) => {
                assert!(
                    msg.contains(ADAPTER_INSTALLED_BUILD_MISMATCH),
                    "unexpected base mismatch error: {msg}"
                );
            }
            other => panic!("expected base runtime mismatch refusal, got {other:?}"),
        }
        let restore_err = mgr.restore_after_restart(f.store.as_ref(), &id("qwen4-adapter-q4"));
        assert!(matches!(
            restore_err,
            Err(QualifiedAdapterError::Unavailable { block_codes, .. })
                if block_codes.contains(&ADAPTER_INSTALLED_BUILD_MISMATCH)
        ));
    }
}

#[test]
fn settings_save_revision_tier_bypass_and_tier_auto_routing_opt_in_only_and_owner_store_epoch() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);
    let disk = create_disk_adapter_fixture(&f.h.root, "tier-bypass");
    admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk,
        "qwen4-adapter-q4",
        "qwen4-base",
    );

    // 1. Attempting to bypass `router.configure` by writing `routing.tierHigh.members` directly
    //    through `settings.save_revision` MUST be refused!
    let settings_service = Arc::new(devworks_core::services::settings::SettingsService {
        roles: Arc::new(devworks_core::authority::HostRoles {
            store: f.store.clone(),
        }),
        paths: Arc::new(devworks_adapters::paths::FsPathProbe),
        ids: f.h.ids.clone(),
    });
    let router = Arc::new(InferenceRouter::new(
        f.h.ids.clone(),
        f.h.clock(),
        f.connections.clone(),
    ));
    let cases = UseCases::new()
        .with_settings(settings_service)
        .with_router(router.clone())
        .with_connections(f.connections.clone());
    let gateway = devworks_core::gateway::Gateway {
        authority: &Authority,
        store: f.store.as_ref(),
        ids: f.h.ids.as_ref(),
    };
    let tier_high_schema = devworks_core::settings::catalog::descriptor("routing.tierHigh.members")
        .unwrap()
        .schema_ref();
    let tier_low_schema = devworks_core::settings::catalog::descriptor("routing.tierLow.members")
        .unwrap()
        .schema_ref();
    let save_frame = json!({
        "mode": "Command",
        "protocol": "1.0-draft.1",
        "requestKey": "idem-settings-tier-bypass",
        "schemaRevision": 1,
        "body": {
            "kind": "settings.save_revision",
            "scope": { "kind": "Workspace" },
            "expectedRevision": "1",
            "entries": [{
                "key": "routing.tierHigh.members",
                "value": {
                    "schema": tier_high_schema,
                    "value": ["qwen4-adapter-q4"]
                }
            }]
        }
    });
    let save_reply = cases
        .command(
            &gateway,
            &human,
            "settings.save_revision",
            save_frame.to_string().as_bytes(),
        )
        .expect("addressable");
    assert!(
        matches!(
            &save_reply,
            devworks_core::protocol::CommandReply::Recorded {
                receipt: devworks_core::protocol::Receipt {
                    decision: devworks_core::protocol::results::DomainDecision::Refused { fault },
                    ..
                },
                ..
            } if fault.code == devworks_core::protocol::DomainErrorCode::InvalidArgument
        ),
        "settings.save_revision must refuse adding a qualified adapter to a tier with InvalidArgument: {save_reply:?}"
    );

    // Also verify `settings.validate` reports the concrete `routing.qualifiedAdapterOptInOnly` issue.
    let validate_frame = json!({
        "mode": "Query",
        "protocol": "1.0-draft.1",
        "queryId": "q-settings-validate-tier-bypass",
        "schemaRevision": 1,
        "body": {
            "kind": "settings.validate",
            "scope": { "kind": "Workspace" },
            "expectedRevision": "1",
            "entries": [{
                "key": "routing.tierHigh.members",
                "value": {
                    "schema": tier_high_schema,
                    "value": ["qwen4-adapter-q4"]
                }
            }]
        }
    });
    let validate_reply = cases
        .query(
            &gateway,
            &human,
            "settings.validate",
            validate_frame.to_string().as_bytes(),
        )
        .expect("addressable");
    let devworks_core::protocol::results::DomainQueryReply::Result {
        result: devworks_core::protocol::results::OperationResult::SettingsValidate { value },
        ..
    } = validate_reply
    else {
        panic!("expected SettingsValidate result, got {validate_reply:?}");
    };
    assert!(!value.valid);
    assert!(
        value
            .issues
            .0
            .iter()
            .any(|i| i.code.0 == "routing.qualifiedAdapterOptInOnly"),
        "expected routing.qualifiedAdapterOptInOnly issue, got {:?}",
        value.issues.0
    );

    // 2. Defense in depth: even if a crafted configuration layer directly contained the qualified
    //    adapter inside `routing.tierHigh.members` and `routing.tierLow.members`, tier availability,
    //    tier routing, and `auto_low_candidates` MUST mark it ineligible with `ADAPTER_OPT_IN_ONLY`
    //    and NEVER allocate it!
    write(f.store.as_ref(), move |tx| {
        tx.configuration().append_revision(
            &devworks_core::ports::storage::ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({
                "values": {
                    "routing.tierHigh.members": {
                        "schema": tier_high_schema,
                        "value": ["qwen4-adapter-q4"]
                    },
                    "routing.tierLow.members": {
                        "schema": tier_low_schema,
                        "value": ["qwen4-adapter-q4"]
                    }
                }
            }),
        )?;
        Ok(())
    })
    .unwrap();

    let tier_high_avail = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Tier {
                    tier: devworks_core::protocol::records::TierName::High,
                },
                &EffortName::Default,
                &[],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(!tier_high_avail.available);
    assert!(tier_high_avail.eligible_model_ids.0.is_empty());
    assert!(
        tier_high_avail
            .blocked_reason_codes
            .0
            .iter()
            .any(|c| c.0 == ADAPTER_OPT_IN_ONLY),
        "expected {ADAPTER_OPT_IN_ONLY} in blocked_reason_codes, got {:?}",
        tier_high_avail.blocked_reason_codes.0
    );

    // Direct `auto_low_candidates` also refuses to select the qualified adapter from Tier Low.
    insert_session(f.store.as_ref(), "sess-auto-low", human.principal());
    let auto_low_res = write(f.store.as_ref(), {
        let router = router.clone();
        move |tx| {
            tx.router()
                .begin_auto_route(&id("sess-auto-low"), &json!({"origin": "test"}))?;
            router.auto_low_candidates(tx, &id("sess-auto-low"), &[], false, &[])
        }
    })
    .unwrap();
    match auto_low_res {
        Err(blocked) => {
            assert!(
                blocked.codes.contains(&ADAPTER_OPT_IN_ONLY),
                "expected {ADAPTER_OPT_IN_ONLY} in auto_low_candidates refusal, got {:?}",
                blocked.codes
            );
        }
        Ok(candidates) => {
            panic!("auto_low_candidates must not allocate qualified adapter: {candidates:?}")
        }
    }

    // Direct named selection (`RouteIntent::Model`) remains available!
    let named_avail = read(f.store.as_ref(), |s| {
        router
            .availability_of(
                s,
                &RouteIntent::Model {
                    model_id: id("qwen4-adapter-q4"),
                },
                &EffortName::Default,
                &[],
                (None, None),
                false,
            )
            .map_err(|_| StorageError::ViewUnavailable)
    });
    assert!(named_avail.available);

    // 3. `require_owner_authority` rejects mismatched `store_id` and mismatched `restore_epoch`.
    let other_h = Harness::new();
    let _ = other_h.ids.next_id(devworks_core::ports::IdKind::Store);
    let other_store = other_h.open();
    assert_ne!(other_store.info().store_id, f.store.info().store_id);
    let wrong_store_ctx = devworks_core::context::HostIngress::new(other_store.as_ref()).context(
        human.principal().clone(),
        PrincipalKind::Human,
        id("inv-wrong-store"),
        id("ingress-wrong-store"),
        human.restore_epoch().clone(),
        human.policy_revision().clone(),
    );
    let wrong_epoch_ctx = devworks_core::context::HostIngress::new(f.store.as_ref()).context(
        human.principal().clone(),
        PrincipalKind::Human,
        id("inv-wrong-epoch"),
        id("ingress-wrong-epoch"),
        devworks_core::protocol::Counter::new(human.restore_epoch().get() + 7).unwrap(),
        human.policy_revision().clone(),
    );
    for bad_ctx in [wrong_store_ctx, wrong_epoch_ctx] {
        let err = write(f.store.as_ref(), move |tx| {
            Ok(revoke_qualified_adapter_route(
                tx,
                &bad_ctx,
                &id("qwen4-adapter-q4"),
                "should fail store/epoch check",
                &Redactor::default(),
            ))
        })
        .unwrap();
        assert!(
            matches!(err, Err(QualifiedAdapterError::PermissionDenied(_))),
            "expected PermissionDenied for mismatched store_id/restore_epoch, got {err:?}"
        );
    }
}

#[test]
fn prepare_adapted_dispatch_rejects_second_adapter_when_capacity_full_with_active_lease() {
    let f = Fx::new("CompatibleChat", Script::aggregate("{}"), false);
    setup_base_qwen_model(f.store.as_ref(), "qwen4-base", QWEN4_OFFICIAL_BASE_REPO);
    let human = principal(f.store.as_ref(), "owner-human", PrincipalKind::Human);

    let disk_a = create_disk_adapter_fixture(&f.h.root, "cap-a");
    let disk_b = create_disk_adapter_fixture(&f.h.root, "cap-b");
    admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_a,
        "qwen4-adapter-a",
        "qwen4-base",
    );
    admit_qwen4_q4(
        f.store.as_ref(),
        &human,
        &disk_b,
        "qwen4-adapter-b",
        "qwen4-base",
    );

    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &id("qwen4-adapter-a"),
        InstalledAdapterPaths {
            base_config_path: disk_a.base_config_path.clone(),
            peft_dir: disk_a.peft_dir.clone(),
        },
    );
    verifier.register(
        &id("qwen4-adapter-b"),
        InstalledAdapterPaths {
            base_config_path: disk_b.base_config_path.clone(),
            peft_dir: disk_b.peft_dir.clone(),
        },
    );

    let runtime = AdapterRuntimeManager::new(1, build_live_build(), verifier);

    // 1. Acquire active lease on adapter A, filling the single resident slot.
    let lease_a = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-cap-a-1")),
            &id("qwen4-adapter-a"),
            "sess-cap-a",
            0,
        )
        .expect("adapter A should mount cleanly when slot is free");
    let snap_a = runtime.snapshot();
    assert_eq!(snap_a.resident_adapter_routes, vec![id("qwen4-adapter-a")]);
    assert_eq!(snap_a.in_flight_adapted, 1);
    assert_eq!(snap_a.load_count, 1);
    assert_eq!(snap_a.eviction_count, 0);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((1, 1))
    );

    // 2. While adapter A remains leased, dispatching distinct adapter B MUST be refused
    //    without inserting adapter B or disturbing adapter A.
    let err_b = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-cap-b-1")),
            &id("qwen4-adapter-b"),
            "sess-cap-b",
            0,
        )
        .expect_err("dispatching adapter B while capacity=1 is full with active lease MUST fail");
    match err_b {
        StorageError::InvalidRecord(msg) => {
            assert!(
                msg.contains("resident adapter capacity (1) is full with active leases"),
                "unexpected capacity refusal message: {msg}"
            );
        }
        other => panic!("expected InvalidRecord capacity refusal, got {other:?}"),
    }
    let snap_after_refusal = runtime.snapshot();
    assert_eq!(
        snap_after_refusal.resident_adapter_routes,
        vec![id("qwen4-adapter-a")]
    );
    assert_eq!(snap_after_refusal.in_flight_adapted, 1);
    assert_eq!(snap_after_refusal.load_count, 1);
    assert_eq!(snap_after_refusal.eviction_count, 0);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((1, 1))
    );
    assert_eq!(runtime.resident_slot_info(&id("qwen4-adapter-b")), None);

    // 3. Releasing adapter A frees the slot for LRU eviction; adapter B now dispatches cleanly.
    drop(lease_a);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-a")),
        Some((1, 0))
    );

    let lease_b = runtime
        .prepare_adapted_dispatch(
            f.store.as_ref(),
            &AttemptId(id("att-cap-b-2")),
            &id("qwen4-adapter-b"),
            "sess-cap-b",
            0,
        )
        .expect("adapter B should dispatch cleanly once adapter A's lease is released");
    let snap_b = runtime.snapshot();
    assert_eq!(snap_b.resident_adapter_routes, vec![id("qwen4-adapter-b")]);
    assert_eq!(snap_b.in_flight_adapted, 1);
    assert_eq!(snap_b.load_count, 2);
    assert_eq!(snap_b.eviction_count, 1);
    assert_eq!(runtime.resident_slot_info(&id("qwen4-adapter-a")), None);
    assert_eq!(
        runtime.resident_slot_info(&id("qwen4-adapter-b")),
        Some((2, 1))
    );
    drop(lease_b);
}

// ---------------------------------------------------------------------------
// End-to-end EmbeddedLocal (DW-F22 + DW-478) integration tests
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
struct EmbeddedLoadEvent {
    snapshot: String,
    adapter: Option<devworks_core::providers::local::AdapterLoadTarget>,
}

#[derive(Clone)]
struct ScriptedEmbeddedAdapterRuntime {
    expected_snapshot: String,
    loads: Arc<Mutex<Vec<EmbeddedLoadEvent>>>,
    fail_adapted_mismatch: Arc<std::sync::atomic::AtomicBool>,
}

impl ScriptedEmbeddedAdapterRuntime {
    fn new(expected_snapshot: impl Into<String>) -> Self {
        Self {
            expected_snapshot: expected_snapshot.into(),
            loads: Arc::new(Mutex::new(Vec::new())),
            fail_adapted_mismatch: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn base_load_count(&self) -> usize {
        self.loads
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.adapter.is_none())
            .count()
    }

    fn adapted_load_count(&self) -> usize {
        self.loads
            .lock()
            .unwrap()
            .iter()
            .filter(|e| e.adapter.is_some())
            .count()
    }
}

struct ScriptedEmbeddedLoaded {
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
        event(local::Delta::Text(self.reply_text.clone()));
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
                reply_text: format!("adapted-embedded-reply:{}", adapter.expected_adapter_digest),
                emit_tool: false,
            }),
        })
    }
}

fn admit_embedded_qwen4_adapter(f: &Fx, disk: &DiskAdapterFixture) -> QualifiedAdapterRouteRecord {
    let adapter_route_id = qualified_adapter_embedded_route_id(&f.model, &disk.adapter_digest);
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
        base_route_model_id: f.model.clone(),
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
    let owner = f.context.clone();
    write(f.store.as_ref(), move |tx| {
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

fn embedded_invocation(
    f: &Fx,
    model_id: &Id,
    request_id: &str,
    admission_key: &str,
    continuation: Option<devworks_core::protocol::provider::ArtifactRef>,
) -> NativeInvocation {
    let model = read(f.store.as_ref(), |s| s.router().route_model(model_id)).unwrap();
    let pin = read(f.store.as_ref(), |s| s.router().session_pin(&id("session")));
    let pin_fence = pin
        .as_ref()
        .map(|p| devworks_core::services::router::accounting::PinFence {
            id: p.pin_id.clone(),
            revision: p.revision,
        });
    let mut req = f.generation(Vec::new());
    req.request_id = id(request_id);
    if let Some(next_context) = continuation
        && let InferenceInput::Generation { context, .. } = &mut req.input
    {
        *context = next_context;
    }
    req.options.selection = ModelSelection::Model {
        model_id: model.id.clone(),
    };
    let query = PriceQuery {
        catalog_model_id: model.id.clone(),
        provider_model_id: Some(model.upstream_model_id.clone()),
        connection_id: id("connection"),
        endpoint_profile: "EmbeddedLocal".into(),
        service_tier: None,
        input_tokens: Some(16),
        cache_write_ttl_ms: None,
        processing_region: None,
        required_modalities: vec!["Text".into()],
    };
    let quote = read(f.store.as_ref(), |s| {
        devworks_core::services::prices::CatalogPriceResolver.quote(s, &query)
    });
    let mut inv = f.native_invocation(
        req,
        PricingContext {
            input_semantics: InputSemantics::Unknown,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        vec!["Text".into()],
        None,
        None,
        false,
    );
    inv.logical.model_id = model.id.clone();
    inv.logical.pin_id = pin.as_ref().map(|p| p.pin_id.clone());
    inv.attempt.admission_key = id(admission_key);
    inv.attempt.selection = AttemptSelection::Conversation {
        intent: RouteIntent::Model { model_id: model.id },
        effort: EffortName::Default,
        required_capabilities: vec![],
        pin: pin_fence,
    };
    inv.attempt.query = query;
    inv.attempt.quote = quote;
    inv
}

fn router_command(f: &Fx, op: &str, frame: serde_json::Value) -> serde_json::Value {
    let authority = devworks_core::authority::HostAuthority {
        store: f.store.as_ref(),
        clock: f.h.clock.as_ref(),
        protected_branches: &[],
    };
    let gateway = devworks_core::gateway::Gateway {
        authority: &authority,
        store: f.store.as_ref(),
        ids: f.h.ids.as_ref(),
    };
    let reply = UseCases::new()
        .with_router(Arc::new(InferenceRouter::new(
            f.h.ids.clone(),
            f.h.clock(),
            f.connections.clone(),
        )))
        .command(
            &gateway,
            &f.context,
            op,
            &serde_json::to_vec(&frame).unwrap(),
        )
        .unwrap();
    serde_json::to_value(reply).unwrap()
}

fn router_query(f: &Fx, op: &str, frame: serde_json::Value) -> serde_json::Value {
    let authority = devworks_core::authority::HostAuthority {
        store: f.store.as_ref(),
        clock: f.h.clock.as_ref(),
        protected_branches: &[],
    };
    let gateway = devworks_core::gateway::Gateway {
        authority: &authority,
        store: f.store.as_ref(),
        ids: f.h.ids.as_ref(),
    };
    let reply = UseCases::new()
        .with_router(Arc::new(InferenceRouter::new(
            f.h.ids.clone(),
            f.h.clock(),
            f.connections.clone(),
        )))
        .query(
            &gateway,
            &f.context,
            op,
            &serde_json::to_vec(&frame).unwrap(),
        )
        .unwrap();
    serde_json::to_value(reply).unwrap()
}

#[test]
fn embedded_local_qualified_adapter_end_to_end_opt_in_dispatch_and_return_to_base() {
    runtime().block_on(async {
        let f = Fx::new("EmbeddedLocal", Script::sse(""), false);
        let disk = create_disk_adapter_fixture(&f.h.root, "embedded-e2e");

        let record = admit_embedded_qwen4_adapter(&f, &disk);
        let adapter_route_id = record.route_model_id.clone();
        let stored_row = read(f.store.as_ref(), |s| {
            s.router().route_model(&adapter_route_id)
        })
        .unwrap();
        assert_eq!(stored_row.endpoint_profile, "EmbeddedLocal");
        assert_eq!(stored_row.efforts, vec!["Low", "High", "XHigh"]);
        assert_eq!(stored_row.context_tokens, Some(10_000));

        // 1. Router catalog & availability expose the EmbeddedLocal adapter as available because
        //    its base snapshot ("a"*64) is installed & discovered.
        let catalog = router_query(
            &f,
            "router.catalog",
            json!({
                "mode": "Query",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "queryId": "q-embedded-catalog",
                "body": {
                    "kind": "router.catalog",
                    "page": { "limit": 50 },
                    "includeDisabled": false
                }
            }),
        );
        let items = catalog["result"]["value"]["items"]
            .as_array()
            .unwrap_or_else(|| panic!("unexpected router.catalog shape: {catalog}"));
        let adapter_item = items
            .iter()
            .find(|item| item["id"] == adapter_route_id.as_str())
            .expect("EmbeddedLocal adapter route must appear in catalog at schemaRevision 45");
        assert_eq!(adapter_item["endpointProfile"], "EmbeddedLocal");
        assert_eq!(adapter_item["available"], true);

        let avail = router_query(
            &f,
            "router.availability",
            json!({
                "mode": "Query",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "queryId": "q-embedded-avail",
                "body": {
                    "kind": "router.availability",
                    "intent": { "kind": "Model", "modelId": adapter_route_id.as_str() },
                    "effort": "High",
                    "requiredCapabilities": ["tools", "vision"]
                }
            }),
        );
        let avail_val = avail["answer"]["result"]["value"]
            .as_object()
            .or_else(|| avail["result"]["value"].as_object())
            .unwrap_or_else(|| panic!("unexpected router.availability shape: {avail}"));
        assert_eq!(avail_val["available"], true);

        // 2. Opt-in route selection pins the EmbeddedLocal adapter route.
        let routed = router_command(
            &f,
            "router.route",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "route-embedded-adapter",
                "body": {
                    "kind": "router.route",
                    "sessionId": "session",
                    "expectedContextEpoch": "0",
                    "intent": { "kind": "Model", "modelId": adapter_route_id.as_str() },
                    "effort": "Default",
                    "requiredCapabilities": ["tools", "vision"]
                }
            }),
        );
        assert_eq!(routed["receipt"]["decision"]["kind"], "Applied");
        assert_eq!(
            routed["receipt"]["decision"]["result"]["value"]["modelId"],
            adapter_route_id.as_str()
        );
        assert_eq!(
            routed["receipt"]["decision"]["result"]["value"]["resolvedEndpointProfile"],
            "EmbeddedLocal"
        );

        // 3. Wire real EmbeddedLocal ProviderDriver + AdapterRuntimeManager + FsAdapterArtifactVerifier.
        let verifier = FsAdapterArtifactVerifier::new();
        verifier.register(
            &adapter_route_id,
            InstalledAdapterPaths {
                base_config_path: disk.base_config_path.clone(),
                peft_dir: disk.peft_dir.clone(),
            },
        );
        let adapter_runtime = AdapterRuntimeManager::new(2, build_live_build(), verifier.clone());
        adapter_runtime.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let local_rt = ScriptedEmbeddedAdapterRuntime::new(f.model.as_str());
        let mut comp = tool_runtime_composition(&f);
        comp.config.providers = Some(
            ProviderComposition::new(f.http.clone())
                .with_local_runtime(Arc::new(local_rt.clone()))
                .with_adapter_runtime(adapter_runtime.clone()),
        );
        let app = devworks_engine::boot(comp).await.unwrap();

        // Dispatch adapted request end-to-end through EmbeddedLocal worker!
        let progress = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-emb-adapted-1",
                    "adm-emb-adapted-1",
                    None,
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            progress.provider.result.outcome,
            Some(AttemptEnd::Completed)
        );
        let DriveOutcome::Settled(balance) = &progress.provider.accounting else {
            panic!("expected Settled, got {:?}", progress.provider.accounting);
        };
        assert_eq!(balance.classification, CostClassification::LocalFree);
        assert_eq!(balance.priced_micro_usd, Some(0));
        assert!(balance.local_quiescent);
        assert_eq!(local_rt.adapted_load_count(), 1);
        assert_eq!(local_rt.base_load_count(), 0);
        let observed_load = local_rt.loads.lock().unwrap()[0].clone();
        assert_eq!(observed_load.snapshot, f.model.as_str());
        let target = observed_load
            .adapter
            .expect("load_adapted must receive exact AdapterLoadTarget");
        assert_eq!(target.peft_dir, disk.peft_dir);
        assert_eq!(target.expected_adapter_digest, record.adapter_digest);
        assert_eq!(target.expected_base_model, QWEN4_OFFICIAL_BASE_REPO);
        assert_eq!(target.expected_base_config_sha256, disk.base_config_sha256);

        // 4. Switch pin cleanly back to the base snapshot route and dispatch -> worker drops
        //    the adapted resident and loads unadapted base weights cleanly.
        let repinned = router_command(
            &f,
            "router.pin",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "repin-embedded-base",
                "body": {
                    "kind": "router.pin",
                    "sessionId": "session",
                    "expectedPinRevision": "1",
                    "intent": { "kind": "Model", "modelId": f.model.as_str() },
                    "effort": "Default"
                }
            }),
        );
        assert_eq!(repinned["receipt"]["decision"]["kind"], "Applied");
        // Replaying adapted-route native reasoning directly onto the base route must fail closed
        // (`ForeignNative`), proving cross-route native continuation isolation.
        let raw_cont = progress
            .continuation
            .expect("completed turn publishes continuation");
        let foreign_err = match app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &f.model,
                    "req-emb-base-foreign",
                    "adm-emb-base-foreign",
                    Some(raw_cont.clone()),
                ),
                None,
            )
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("adapted native continuation must be refused on base route"),
        };
        assert!(
            foreign_err.to_string().contains("ForeignNative"),
            "expected ForeignNative, got: {foreign_err}"
        );
        // Dispatching a base-route turn on the same live EmbeddedLocal worker drops the adapted
        // resident cleanly and loads unadapted base weights (`load`, NOT `load_adapted`).
        insert_session(f.store.as_ref(), "session-base", f.context.principal());
        let base_routed = router_command(
            &f,
            "router.route",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "route-embedded-base-session",
                "body": {
                    "kind": "router.route",
                    "sessionId": "session-base",
                    "expectedContextEpoch": "0",
                    "intent": { "kind": "Model", "modelId": f.model.as_str() },
                    "effort": "Default",
                    "requiredCapabilities": []
                }
            }),
        );
        assert_eq!(base_routed["receipt"]["decision"]["kind"], "Applied");
        let mut base_inv =
            embedded_invocation(&f, &f.model, "req-emb-base-2", "adm-emb-base-2", None);
        base_inv.context = f.context.clone().with_session(id("session-base"));
        base_inv.logical.session_id = Some(id("session-base"));
        let base_pin = read(f.store.as_ref(), |s| {
            s.router().session_pin(&id("session-base"))
        })
        .unwrap();
        base_inv.logical.pin_id = Some(base_pin.pin_id.clone());
        base_inv.attempt.selection = AttemptSelection::Conversation {
            intent: RouteIntent::Model {
                model_id: f.model.clone(),
            },
            effort: EffortName::Default,
            required_capabilities: vec![],
            pin: Some(devworks_core::services::router::accounting::PinFence {
                id: base_pin.pin_id,
                revision: base_pin.revision,
            }),
        };
        if let InferenceInput::Generation { session_id, .. } = &mut base_inv.request.input {
            *session_id = id("session-base");
        }
        let base_progress = app
            .produce_and_dispatch_native_turn(base_inv, None)
            .await
            .unwrap();
        assert_eq!(
            base_progress.provider.result.outcome,
            Some(AttemptEnd::Completed)
        );
        let DriveOutcome::Settled(base_balance) = &base_progress.provider.accounting else {
            panic!(
                "expected Settled, got {:?}",
                base_progress.provider.accounting
            );
        };
        assert_eq!(base_balance.classification, CostClassification::LocalFree);
        assert_eq!(base_balance.priced_micro_usd, Some(0));
        assert_eq!(local_rt.adapted_load_count(), 1);
        assert_eq!(local_rt.base_load_count(), 1);
        assert_eq!(local_rt.loads.lock().unwrap()[1].adapter, None);
    });
}

#[test]
fn embedded_local_adapter_eviction_reload_tamper_refusal_and_restart_isolation() {
    runtime().block_on(async {
        let f = Fx::new("EmbeddedLocal", Script::sse(""), false);
        let disk = create_disk_adapter_fixture(&f.h.root, "embedded-lifecycle");
        let original_weights =
            std::fs::read(disk.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME)).unwrap();
        let record = admit_embedded_qwen4_adapter(&f, &disk);
        let adapter_route_id = record.route_model_id.clone();

        // Pin the adapted route.
        let routed = router_command(
            &f,
            "router.route",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "route-embedded-life",
                "body": {
                    "kind": "router.route",
                    "sessionId": "session",
                    "expectedContextEpoch": "0",
                    "intent": { "kind": "Model", "modelId": adapter_route_id.as_str() },
                    "effort": "Default",
                    "requiredCapabilities": []
                }
            }),
        );
        assert_eq!(routed["receipt"]["decision"]["kind"], "Applied");

        let verifier = FsAdapterArtifactVerifier::new();
        verifier.register(
            &adapter_route_id,
            InstalledAdapterPaths {
                base_config_path: disk.base_config_path.clone(),
                peft_dir: disk.peft_dir.clone(),
            },
        );
        let adapter_runtime = AdapterRuntimeManager::new(2, build_live_build(), verifier.clone());
        adapter_runtime.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let local_rt = ScriptedEmbeddedAdapterRuntime::new(f.model.as_str());
        let mut comp = tool_runtime_composition(&f);
        comp.config.providers = Some(
            ProviderComposition::new(f.http.clone())
                .with_local_runtime(Arc::new(local_rt.clone()))
                .with_adapter_runtime(adapter_runtime.clone()),
        );
        let app = devworks_engine::boot(comp).await.unwrap();

        // 1. Cold adapted load (slot_generation=1) -> load_adapted #1.
        let r1 = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(&f, &adapter_route_id, "req-life-1", "adm-life-1", None),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.provider.result.outcome, Some(AttemptEnd::Completed));
        assert_eq!(local_rt.adapted_load_count(), 1);

        // 2. Second adapted request reuses resident (same snapshot + adapter + slot_generation=1).
        let r2 = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-life-2",
                    "adm-life-2",
                    r1.continuation,
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r2.provider.result.outcome, Some(AttemptEnd::Completed));
        assert_eq!(local_rt.adapted_load_count(), 1);
        let cont_after_r2 = r2.continuation;

        // 3. Evict adapter, tamper with weights on disk -> fails closed BEFORE load_adapted!
        assert!(adapter_runtime.evict_adapter(&adapter_route_id));
        std::fs::write(
            disk.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            b"tampered-weights-bytes",
        )
        .unwrap();
        let err = match app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-life-3-tamper",
                    "adm-life-3-tamper",
                    cont_after_r2.clone(),
                ),
                None,
            )
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("tampered PEFT weights must fail closed on eviction reload"),
        };
        assert!(
            err.to_string().contains(ADAPTER_ARTIFACT_TAMPERED),
            "expected AdapterArtifactTampered, got: {err}"
        );
        assert_eq!(local_rt.adapted_load_count(), 1);

        // 4. Restore exact weights -> reload succeeds with slot_generation=2, forcing local::Worker
        //    to drop the stale resident and call load_adapted fresh (#2)!
        std::fs::write(
            disk.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            &original_weights,
        )
        .unwrap();
        let r4 = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-life-4-reload",
                    "adm-life-4-reload",
                    cont_after_r2,
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r4.provider.result.outcome, Some(AttemptEnd::Completed));
        assert_eq!(local_rt.adapted_load_count(), 2);
        let cont_after_r4 = r4.continuation;

        // 5. Disabling the underlying base snapshot in local_snapshots fails closed on reload.
        assert!(adapter_runtime.evict_adapter(&adapter_route_id));
        let model_id_str = f.model.as_str().to_owned();
        write(f.store.as_ref(), move |tx| {
            let mut snap = tx
                .router()
                .local_snapshots()?
                .into_iter()
                .find(|s| s.identity == model_id_str)
                .unwrap();
            snap.enabled = false;
            tx.router().put_local_snapshot(&snap)?;
            Ok(())
        })
        .unwrap();
        let err_disabled_snap = match app
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-life-5-disabled-snap",
                    "adm-life-5-disabled-snap",
                    cont_after_r4.clone(),
                ),
                None,
            )
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("disabled base snapshot must fail closed on adapter reload"),
        };
        assert!(
            err_disabled_snap
                .to_string()
                .contains("AdapterBaseRouteMissing"),
            "unexpected error: {err_disabled_snap}"
        );
        assert_eq!(local_rt.adapted_load_count(), 2);

        // Re-enable base snapshot and simulate a clean process restart with a BRAND-NEW
        // `FsAdapterArtifactVerifier::with_managed_roots` (no reused in-memory registry!):
        let model_id_str = f.model.as_str().to_owned();
        write(f.store.as_ref(), move |tx| {
            let mut snap = tx
                .router()
                .local_snapshots()?
                .into_iter()
                .find(|s| s.identity == model_id_str)
                .unwrap();
            snap.enabled = true;
            tx.router().put_local_snapshot(&snap)?;
            Ok(())
        })
        .unwrap();
        drop(app);

        // Stage the managed profile directories (`<root>/model-snapshots/<base_id>/config.json`
        // and `<root>/qualified-adapters/<route_id>/{adapter_config.json,adapter_model.safetensors}`).
        let canonical_root = std::fs::canonicalize(&f.h.root).unwrap();
        let snapshots_root = canonical_root.join("model-snapshots");
        let adapters_root = canonical_root.join("qualified-adapters");
        let managed_snap_dir = snapshots_root.join(f.model.as_str());
        let managed_peft_dir = adapters_root.join(adapter_route_id.as_str());
        std::fs::create_dir_all(&managed_snap_dir).unwrap();
        std::fs::create_dir_all(&managed_peft_dir).unwrap();
        std::fs::copy(&disk.base_config_path, managed_snap_dir.join("config.json")).unwrap();
        std::fs::copy(
            disk.peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME),
            managed_peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME),
        )
        .unwrap();
        std::fs::copy(
            disk.peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            managed_peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
        )
        .unwrap();

        // 6a. Fresh verifier detects tampered weights across restart (does NOT register route
        //     and fails closed on dispatch).
        std::fs::write(
            managed_peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            b"tampered-across-restart",
        )
        .unwrap();
        let fresh_tampered_verifier = FsAdapterArtifactVerifier::with_managed_roots(
            snapshots_root.clone(),
            adapters_root.clone(),
        );
        assert_eq!(
            fresh_tampered_verifier
                .restore_installed_routes(f.store.as_ref())
                .unwrap(),
            0,
            "tampered on-disk adapter must NOT be restored at startup"
        );
        assert!(!fresh_tampered_verifier.is_registered(&adapter_route_id));
        let restarted_tampered =
            AdapterRuntimeManager::new(2, build_live_build(), fresh_tampered_verifier);
        restarted_tampered.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let err_restart_tampered = restarted_tampered
            .prepare_adapted_dispatch(
                f.store.as_ref(),
                &AttemptId(id("att-restart-tampered")),
                &adapter_route_id,
                "session",
                0,
            )
            .expect_err("tampered adapter on fresh verifier must fail closed on dispatch");
        assert!(
            err_restart_tampered
                .to_string()
                .contains(ADAPTER_ARTIFACT_TAMPERED),
            "unexpected tampered restart error: {err_restart_tampered}"
        );

        // Restore exact weights in managed adapter dir for clean restart checks.
        std::fs::write(
            managed_peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            &original_weights,
        )
        .unwrap();

        // 6b. Restart with fresh verifier + mismatched InstalledBuildIdentity -> fails closed!
        let fresh_wrong_verifier = FsAdapterArtifactVerifier::with_managed_roots(
            snapshots_root.clone(),
            adapters_root.clone(),
        );
        assert_eq!(
            fresh_wrong_verifier
                .restore_installed_routes(f.store.as_ref())
                .unwrap(),
            1
        );
        let mut wrong_build = build_live_build();
        wrong_build.installed_build_digest = digest_ref('e');
        let restarted_wrong = AdapterRuntimeManager::new(2, wrong_build, fresh_wrong_verifier);
        restarted_wrong.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let err_restart_wrong = restarted_wrong
            .prepare_adapted_dispatch(
                f.store.as_ref(),
                &AttemptId(id("att-restart-wrong")),
                &adapter_route_id,
                "session",
                0,
            )
            .expect_err("restart with mismatched installed build must fail closed");
        assert!(
            err_restart_wrong
                .to_string()
                .contains(ADAPTER_INSTALLED_BUILD_MISMATCH),
            "unexpected restart error: {err_restart_wrong}"
        );

        // 6c. Restart with a brand-new verifier + matching InstalledBuildIdentity -> automatically
        //     restores installed adapter path registration from disk and dispatches cleanly!
        let fresh_ok_verifier =
            FsAdapterArtifactVerifier::with_managed_roots(snapshots_root, adapters_root);
        assert_eq!(
            fresh_ok_verifier
                .restore_installed_routes(f.store.as_ref())
                .unwrap(),
            1,
            "fresh verifier must restore already-admitted embedded adapter path at startup"
        );
        assert!(fresh_ok_verifier.is_registered(&adapter_route_id));
        let restarted_ok = AdapterRuntimeManager::new(2, build_live_build(), fresh_ok_verifier);
        restarted_ok.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let local_rt_restarted = ScriptedEmbeddedAdapterRuntime::new(f.model.as_str());
        let mut comp2 = tool_runtime_composition(&f);
        comp2.config.providers = Some(
            ProviderComposition::new(f.http.clone())
                .with_local_runtime(Arc::new(local_rt_restarted.clone()))
                .with_adapter_runtime(restarted_ok),
        );
        let app2 = devworks_engine::boot(comp2).await.unwrap();
        let r6 = app2
            .produce_and_dispatch_native_turn(
                embedded_invocation(
                    &f,
                    &adapter_route_id,
                    "req-life-6-restart",
                    "adm-life-6-restart",
                    cont_after_r4,
                ),
                None,
            )
            .await
            .unwrap();
        assert_eq!(r6.provider.result.outcome, Some(AttemptEnd::Completed));
        assert_eq!(local_rt_restarted.adapted_load_count(), 1);
        assert_eq!(
            local_rt_restarted.loads.lock().unwrap()[0]
                .adapter
                .as_ref()
                .unwrap()
                .peft_dir,
            managed_peft_dir
        );
    });
}

#[test]
fn embedded_local_adapter_fails_closed_without_runtime_target_or_on_mismatch() {
    runtime().block_on(async {
        let f = Fx::new("EmbeddedLocal", Script::sse(""), false);
        let disk = create_disk_adapter_fixture(&f.h.root, "embedded-failclosed");
        let record = admit_embedded_qwen4_adapter(&f, &disk);
        let adapter_route_id = record.route_model_id.clone();

        let routed = router_command(
            &f,
            "router.route",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "route-embedded-fc",
                "body": {
                    "kind": "router.route",
                    "sessionId": "session",
                    "expectedContextEpoch": "0",
                    "intent": { "kind": "Model", "modelId": adapter_route_id.as_str() },
                    "effort": "Default",
                    "requiredCapabilities": []
                }
            }),
        );
        assert_eq!(routed["receipt"]["decision"]["kind"], "Applied");

        // 1. Missing adapter_runtime on ProviderComposition fails closed without touching local runtime.
        let local_rt_no_mgr = ScriptedEmbeddedAdapterRuntime::new(f.model.as_str());
        let mut comp_no_mgr = tool_runtime_composition(&f);
        comp_no_mgr.config.providers = Some(
            ProviderComposition::new(f.http.clone())
                .with_local_runtime(Arc::new(local_rt_no_mgr.clone())),
        );
        let app_no_mgr = devworks_engine::boot(comp_no_mgr).await.unwrap();
        let err_no_mgr = match app_no_mgr
            .produce_and_dispatch_native_turn(
                embedded_invocation(&f, &adapter_route_id, "req-fc-1", "adm-fc-1", None),
                None,
            )
            .await
        {
            Err(err) => err,
            Ok(_) => panic!("EmbeddedLocal adapted route without adapter_runtime must fail closed"),
        };
        assert!(
            err_no_mgr
                .to_string()
                .contains("qualified adapter runtime is not installed"),
            "unexpected error: {err_no_mgr}"
        );
        assert_eq!(local_rt_no_mgr.adapted_load_count(), 0);
        assert_eq!(local_rt_no_mgr.base_load_count(), 0);
        drop(app_no_mgr);

        // 2. Native LocalAdapterMismatch fault fails cleanly without poisoning subsequent base requests.
        let verifier = FsAdapterArtifactVerifier::new();
        verifier.register(
            &adapter_route_id,
            InstalledAdapterPaths {
                base_config_path: disk.base_config_path.clone(),
                peft_dir: disk.peft_dir.clone(),
            },
        );
        let adapter_runtime = AdapterRuntimeManager::new(2, build_live_build(), verifier.clone());
        adapter_runtime.register_base_route(BaseRuntimeConfig {
            base_route_model_id: f.model.clone(),
            base_model: qwen4_base_binding(&disk.base_config_sha256),
            runtime_tag: "inference-v0.12.0".into(),
            backend: "mlx".into(),
            build_tier: BuildQuantizationTier::Q4,
            base_weights_digest: format!("sha256:{}", f.model.as_str()),
        });
        let local_rt = ScriptedEmbeddedAdapterRuntime::new(f.model.as_str());
        local_rt
            .fail_adapted_mismatch
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut comp = tool_runtime_composition(&f);
        comp.config.providers = Some(
            ProviderComposition::new(f.http.clone())
                .with_local_runtime(Arc::new(local_rt.clone()))
                .with_adapter_runtime(adapter_runtime),
        );
        let app = devworks_engine::boot(comp).await.unwrap();
        let failed = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(&f, &adapter_route_id, "req-fc-2", "adm-fc-2", None),
                None,
            )
            .await
            .unwrap();
        assert_eq!(failed.provider.result.outcome, Some(AttemptEnd::Failed));
        assert!(
            failed
                .provider
                .result
                .faults
                .iter()
                .any(|f| f.contains("LocalAdapterMismatch")),
            "expected LocalAdapterMismatch fault, got {:?}",
            failed.provider.result.faults
        );

        // Repin to base route -> works cleanly even after the adapted mismatch!
        let repinned = router_command(
            &f,
            "router.pin",
            json!({
                "mode": "Command",
                "protocol": "1.0-draft.1",
                "schemaRevision": 45,
                "requestKey": "repin-fc-base",
                "body": {
                    "kind": "router.pin",
                    "sessionId": "session",
                    "expectedPinRevision": "1",
                    "intent": { "kind": "Model", "modelId": f.model.as_str() },
                    "effort": "Default"
                }
            }),
        );
        assert_eq!(repinned["receipt"]["decision"]["kind"], "Applied");
        let recovered = app
            .produce_and_dispatch_native_turn(
                embedded_invocation(&f, &f.model, "req-fc-3-base", "adm-fc-3-base", None),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            recovered.provider.result.outcome,
            Some(AttemptEnd::Completed)
        );
        assert_eq!(local_rt.base_load_count(), 1);
    });
}
