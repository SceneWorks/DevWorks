//! Frozen disposable-task contract shared by capture and metadata verification.
use super::*;
use core_llm::{PolicySampleTrace, PolicyTraceContext};
use devworks_core::services::evals::rollout_capture::{
    DataPermissionBinding, RolloutDestination, sha256_digest_ref,
};

pub(super) const PREFIX_BYTES: u64 = 1 << 30;
pub(super) const NEW_TOKENS: u32 = 2048;
const CONTEXT: usize = 8192;
const TRAINING_CONTEXT: usize = 4096;

pub(super) fn request_spec(root: &str, backend: &str, mode: &str) -> Result<core_llm::LoadSpec> {
    match mode {
        "capture" => Ok(load_spec(root, backend, true)),
        "draw" => Ok(load_spec(root, backend, false)),
        "draw-staged-mlx" if backend == "mlx-llama" => Ok(load_spec(root, backend, true)),
        _ => Err("invalid Glimmer bridge load mode or device".into()),
    }
}

pub(super) fn load_spec(root: &str, backend: &str, bounded: bool) -> core_llm::LoadSpec {
    let mut spec = core_llm::LoadSpec::dense(root);
    if bounded {
        spec.prefix_cache_bytes = Some(PREFIX_BYTES);
        if backend == "mlx-llama" {
            spec = spec
                .with_layer_residency(core_llm::LayerResidency::Sequential)
                .with_offload_policy(core_llm::OffloadPolicy::Sequential);
        }
    }
    spec
}

pub(super) fn policy_report(spec: &core_llm::LoadSpec) -> Value {
    json!({
        "layer_residency":if spec.layer_residency.is_sequential() {"sequential"} else {"resident"},
        "offload_policy":if spec.offload_policy.is_sequential() {"sequential"} else {"resident"},
        "prefix_cache_bytes":spec.prefix_cache_bytes.unwrap_or(PREFIX_BYTES),
        "max_context_tokens":CONTEXT, "max_new_tokens":NEW_TOKENS, "training_max_seq_len":TRAINING_CONTEXT,
    })
}

pub(super) fn check_context(prompt: usize, scored: bool) -> Result<()> {
    let limit = if scored { TRAINING_CONTEXT } else { CONTEXT };
    if prompt > limit - NEW_TOKENS as usize {
        return Err("Glimmer capture exceeds planned request geometry".into());
    }
    Ok(())
}

pub(super) fn check_stream(staged: bool, observation: &Value) -> Result<()> {
    if !staged && observation.is_null() {
        return Ok(());
    }
    let passes = observation["passes"]
        .as_u64()
        .ok_or("missing layer stream counters")?;
    let layers = passes.checked_mul(52).ok_or("invalid stream pass count")?;
    if !staged
        || passes == 0
        || observation["layers_per_pass"] != 52
        || observation["layers_materialized"] != layers
        || observation["view_drains"] != layers
        || observation["vision_encoder_loaded"] != false
    {
        return Err("missing or inconsistent staged Glimmer readback".into());
    }
    Ok(())
}

pub(super) struct Contract {
    pub config: PilotRunConfig,
    pub task: native::DevWorksGrpoTaskSpec,
    pub policy: native::PolicyIdentity,
    pub scope: Value,
    pub permissions: DataPermissionBinding,
}

pub(super) fn contract(job_id: &str) -> Result<Contract> {
    let mut config: PilotRunConfig = serde_json::from_str(CONFIG)?;
    if config.toolchain.backend_revision != RUNTIME_COMMIT {
        return Err("candidate revision mismatch".into());
    }
    let task = native::DevWorksGrpoTaskSpec::qwen4_json_patch_task();
    let template = native::TemplateIdentity::official_glimmer(config.template.glimmer_date()?)?;
    let base = native::TrainingBaseSpec::official_glimmer();
    let policy = native::PolicyIdentity {
        policy_version: "base".into(),
        base_family: base.family,
        base_model_repo: base.repo_id,
        base_model_revision: base.revision,
        base_config_sha256: base.config_sha256,
        adapter_digest: None,
        template,
    };
    policy.validate()?;
    let scope = json!({
        "task":task.to_task_identity(),"split":"training","destination":"local_native_training",
        "rights":["resolved_prompts","sampled_tokens","tool_results","rewards","derived_artifacts"],
        "inference_only":["lookup:7=42","gray_image_112","gray_video_112x2"],
        "sampler":config.sampler,"effort":"low","template":policy.template,"runtime":RUNTIME_COMMIT,
    });
    let manifest = sha256_digest_ref(&serde_json::to_vec(&scope)?);
    let permissions = DataPermissionBinding {
        training_authorized: true,
        derived_data_authorized: true,
        destination: RolloutDestination::LocalNativeTraining,
        external_use_approved: false,
        denied_or_quarantined: false,
        permission_digest: sha256_digest_ref(format!("dw-688/disposable/v1/{manifest}").as_bytes()),
    };
    config.job_id = format!("glimmer-{job_id}");
    config.initial_policy_version = policy.policy_version.clone();
    config.train_dataset_manifest_digest = manifest.clone();
    config.producer_revision = sha256_digest_ref(include_bytes!("capture.rs"));
    config.max_seq_len = TRAINING_CONTEXT;
    config.validate(&Redactor::new())?;
    Ok(Contract {
        config,
        task,
        policy,
        scope,
        permissions,
    })
}

pub(super) fn seed(attempt: &str) -> Result<u64> {
    Ok(u64::from_str_radix(
        &devworks_core::fingerprint::sha256_hex(attempt.as_bytes())[..16],
        16,
    )?)
}

pub(super) fn approval(
    config: &PilotRunConfig,
    bundle: &RolloutInterchangeBundle,
    policy: native::PolicyIdentity,
    permissions: &DataPermissionBinding,
) -> Result<Approval> {
    Ok(Approval {
        manifest: config.train_dataset_manifest_digest.clone(),
        policy,
        permissions: serde_json::from_value(serde_json::to_value(permissions)?)?,
        bundle_digest: serde_json::from_value::<native::RolloutInterchangeBundle>(
            serde_json::to_value(bundle)?,
        )?
        .canonical_digest()?,
        job_digest: config.job_identity_digest()?,
    })
}

/// Verify persisted candidate evidence without loading a device, producing a
/// grant, or trusting a job, task, reward or policy supplied by the files.
pub(super) fn verify(out: &Path, id: &str) -> Result<Value> {
    let Contract {
        config,
        task,
        policy,
        scope,
        permissions,
    } = contract(id)?;
    let job = config.to_native_training_job_spec()?;
    if fs::read(out.join("job.json"))? != serde_json::to_vec(&job)? {
        return Err("persisted job differs from frozen capture settings".into());
    }
    let bytes = fs::read(out.join("witnesses.json"))?;
    let witnesses: Value = serde_json::from_slice(&bytes)?;
    let bundle: RolloutInterchangeBundle =
        serde_json::from_slice(&fs::read(out.join("rollout.json"))?)?;
    let receipt_bytes = fs::read(out.join("receipt.json"))?;
    let receipt: Value = serde_json::from_slice(&receipt_bytes)?;
    let size = config.grpo.group_size;
    if witnesses["scope"] != scope
        || witnesses["task"] != json!(task)
        || sha256_digest_ref(&serde_json::to_vec(&witnesses["scope"])?)
            != config.train_dataset_manifest_digest
        || bundle.dataset_manifest_digest != config.train_dataset_manifest_digest
        || bundle.producer_repo != "SceneWorks/DevWorks"
        || bundle.producer_revision != config.producer_revision
        || bundle.permissions != permissions
        || bundle.episodes.len() != size
        || witnesses["rewards"].as_array().map(Vec::len) != Some(size)
        || witnesses["samplers"].as_array().map(Vec::len) != Some(size)
        || witnesses["continuations"].as_array().map(Vec::len) != Some(4)
    {
        return Err("capture scope, permissions or sample count mismatch".into());
    }
    for (i, ep) in bundle.episodes.iter().enumerate() {
        let sampler = &witnesses["samplers"][i];
        let answer = sampler["answer"]
            .as_str()
            .ok_or("missing graded response")?;
        devworks_core::services::evals::rollout_capture::assert_canonical_redaction_clean(
            answer,
            &Redactor::new(),
        )?;
        let attempt = format!("{id}-draw-{i}");
        let trace = check_trace(sampler, &policy, &attempt, None)?;
        check_context(trace.prompt_token_ids.len(), true)?;
        let turn = trace.to_rollout_turn_from_context(Some(&policy))?;
        let witness = native::grade_devworks_episode_in_throwaway_workspace(
            &task,
            answer,
            &trace.sampled_token_ids,
        )?;
        if !matches!(sampler["path"].as_str(), Some("reference" | "step_model"))
            || !sampler["sampler"]
                .as_str()
                .is_some_and(|s| s == "device" || s.starts_with("host:"))
            || sampler["seed"] != seed(&attempt)?
            || ep.episode_id != format!("{id}-episode-{i}")
            || ep.attempt_id != format!("{id}-attempt-{i}")
            || ep.group_id != id
            || ep.retry_index as usize != i
            || json!(ep.task) != json!(task.to_task_identity())
            || json!(ep.policy) != json!(policy)
            || ep.turns.len() != 1
            || ep.turns[0].sampling_support != config.sampler.support
            || json!(ep.turns[0]) != json!(turn)
            || witnesses["rewards"][i] != json!(witness)
            || json!(ep.reward) != json!(witness.to_reward_record())
        {
            return Err("unbound episode, draw or grader evidence".into());
        }
    }
    for (i, kind) in ["tool", "tool_result", "image", "video"]
        .into_iter()
        .enumerate()
    {
        let row = &witnesses["continuations"][i];
        let attempt = format!("{id}-{}", kind.replace('_', "-"));
        let trace = check_trace(row, &policy, &attempt, (i == 1).then_some(id))?;
        check_context(trace.prompt_token_ids.len(), false)?;
        if row["kind"] != kind
            || trace.sampling_support
                != native::SamplingSupport::from_sampling(&core_llm::Sampling::greedy(), None)
            || trace.to_rollout_turn_from_context(Some(&policy)).is_ok() != (i < 2)
        {
            return Err("unexpected continuation evidence".into());
        }
    }
    let grant = approval(&config, &bundle, policy, &permissions)?;
    let mut expected = grant.validate(&job, &bundle)?;
    let device = &receipt["device"];
    let backend = match device["source"].as_str() {
        Some("mlx-selected-stream")
            if device["backend"] == "mlx"
                && device["device"] == "metal"
                && device["compute_capability"].is_null() =>
        {
            "mlx-llama"
        }
        Some("cuda-current-context")
            if device["backend"] == "candle-cuda"
                && device["device"] == "cuda:0"
                && device["compute_capability"].as_array().is_some_and(|a| {
                    a.len() == 2 && a[0].as_u64().is_some_and(|v| v > 0) && a[1].is_u64()
                }) =>
        {
            "candle-llama"
        }
        _ => return Err("invalid draw device".into()),
    };
    if device != &witnesses["device"]
        || device["observations"] != size + 4
        || device.as_object().map(|d| d.len()) != Some(5)
    {
        return Err("missing device observations".into());
    }
    let spec = request_spec("", backend, "capture")?;
    if witnesses["load_policy"] != policy_report(&spec)
        || !witnesses["settled_prefix_cache_bytes"]
            .as_u64()
            .is_some_and(|n| n <= PREFIX_BYTES)
        || witnesses.get("stream_observation").is_none()
    {
        return Err("load mode or settled prefix exceeds the capture plan".into());
    }
    check_stream(
        spec.layer_residency.is_sequential(),
        &witnesses["stream_observation"],
    )?;
    copy_load_evidence(&mut expected, &witnesses);
    expected["schema_version"] = json!("devworks.glimmer_bridge.v1");
    expected["mode"] = json!("capture");
    expected["backend"] = json!(backend);
    expected["device"] = device.clone();
    expected["runtime_commit"] = json!(RUNTIME_COMMIT);
    expected["run_id"] = json!(id);
    expected["witness_digest"] = json!(sha256_digest_ref(&bytes));
    if receipt != expected {
        return Err("persisted receipt differs from checked evidence".into());
    }
    Ok(json!({
        "schema_version":"devworks.glimmer_bridge_verify.v1", "accepted":true,
        "run_id":id, "runtime_commit":RUNTIME_COMMIT, "receipt_digest":sha256_digest_ref(&receipt_bytes),
        "job_digest":grant.job_digest, "bundle_digest":grant.bundle_digest,
        "dataset_manifest_digest":grant.manifest, "permission_digest":permissions.permission_digest,
        "witness_digest":expected["witness_digest"]
    }))
}

pub(super) fn copy_load_evidence(receipt: &mut Value, witnesses: &Value) {
    for field in [
        "load_policy",
        "settled_prefix_cache_bytes",
        "stream_observation",
    ] {
        receipt[field] = witnesses[field].clone();
    }
}

fn check_trace(
    row: &Value,
    policy: &native::PolicyIdentity,
    attempt: &str,
    lookup: Option<&str>,
) -> Result<PolicySampleTrace> {
    let trace: PolicySampleTrace = serde_json::from_value(row["trace"].clone())?;
    let context = trace_context(policy, attempt, lookup);
    let n = trace.sampled_token_ids.len();

    if n > NEW_TOKENS as usize
        || trace.trace_context != Some(context)
        || trace.policy_identity.as_ref() != Some(policy)
        || trace.finish_reason != core_llm::FinishReason::Stop
        || !trace
            .sampled_token_ids
            .last()
            .is_some_and(|id| core_llm::glimmer::EOS_IDS.contains(id))
        || trace.processed_logprobs.len() != n
        || trace
            .processed_logprobs
            .iter()
            .any(|p| !p.is_finite() || *p > 0.)
        || trace.action_mask != native::build_action_mask(trace.prompt_token_ids.len(), n)
    {
        return Err("trace context or sampling evidence mismatch".into());
    }
    Ok(trace)
}

pub(super) fn trace_context(
    policy: &native::PolicyIdentity,
    attempt: &str,
    lookup: Option<&str>,
) -> PolicyTraceContext {
    let mut context = PolicyTraceContext {
        policy_version: Some(policy.policy_version.clone()),
        attempt_id: Some(attempt.into()),
        template: Some(policy.template.clone()),
        ..Default::default()
    };
    if let Some(id) = lookup {
        context.turn_index = 1;
        context.tool_receipts.push(native::ToolReceiptRef {
            call_id: format!("{id}-lookup-7"),
            tool_name: "lookup".into(),
            receipt_digest: sha256_digest_ref(b"lookup:7=42"),
            outcome: "completed".into(),
        });
    }
    context
}

/// Synthetic metadata only, in a temporary test directory. No model or grant
/// is exposed by the verifier, and this fixture cannot be selected by the CLI.
#[test]
fn persisted_evidence_is_bound_to_the_capture_job_and_scope() -> Result<()> {
    use devworks_core::services::evals::rollout_capture::seal_rollout_bundle;
    let temp = devworks_test_support::TempRoot::new("dw-688-verifier").created();
    let out = temp.path();
    let id = "test";
    let Contract {
        config,
        task,
        policy,
        scope,
        permissions,
    } = contract(id)?;
    let mut bundle = reference()?.bundle;
    bundle.producer_revision = config.producer_revision.clone();
    bundle.permissions = permissions.clone();
    bundle.dataset_manifest_digest = config.train_dataset_manifest_digest.clone();
    let mut samplers = Vec::new();
    let mut rewards = Vec::new();
    for (i, ep) in bundle.episodes.iter_mut().enumerate() {
        let attempt = format!("{id}-draw-{i}");
        ep.episode_id = format!("{id}-episode-{i}");
        ep.attempt_id = format!("{id}-attempt-{i}");
        ep.group_id = id.into();
        ep.task = serde_json::from_value(json!(task.to_task_identity()))?;
        ep.policy = serde_json::from_value(json!(policy))?;
        let turn = &mut ep.turns[0];
        turn.policy_version = policy.policy_version.clone();
        turn.attempt_id = attempt.clone();
        let trace = PolicySampleTrace {
            policy_identity: Some(policy.clone()),
            trace_context: Some(trace_context(&policy, &attempt, None)),
            finish_reason: core_llm::FinishReason::Stop,
            prompt_token_ids: turn.prompt_token_ids.clone(),
            sampled_token_ids: turn.sampled_token_ids.clone(),
            processed_logprobs: turn.processed_logprobs.clone(),
            action_mask: turn.action_mask.clone(),
            sampling_support: serde_json::from_value(json!(turn.sampling_support))?,
        };
        let witness = native::grade_devworks_episode_in_throwaway_workspace(
            &task,
            "{}",
            &trace.sampled_token_ids,
        )?;
        ep.reward = serde_json::from_value(json!(witness.to_reward_record()))?;
        samplers.push(json!({"path":"reference","sampler":"device","answer":"{}","seed":seed(&attempt)?,"trace":trace}));
        rewards.push(witness);
    }
    let mut continuations = Vec::new();
    for (i, kind) in ["tool", "tool_result", "image", "video"]
        .into_iter()
        .enumerate()
    {
        let mut trace: PolicySampleTrace = serde_json::from_value(samplers[0]["trace"].clone())?;
        let attempt = format!("{id}-{}", kind.replace('_', "-"));
        trace.trace_context = Some(trace_context(&policy, &attempt, (i == 1).then_some(id)));
        trace.sampling_support =
            native::SamplingSupport::from_sampling(&core_llm::Sampling::greedy(), None);
        if i >= 2 {
            trace.prompt_token_ids[0] = if i == 2 {
                core_llm::glimmer::IMAGE_TOKEN_ID
            } else {
                core_llm::glimmer::VIDEO_TOKEN_ID
            };
        }
        continuations.push(json!({"kind":kind,"trace":trace}));
    }
    let device = json!({"backend":"mlx","device":"metal","source":"mlx-selected-stream","observations":6,"compute_capability":null});
    let observations = json!({"passes":6,"layers_per_pass":52,"layers_materialized":312,"view_drains":312,"vision_encoder_loaded":false});
    let witnesses = serde_json::to_vec(
        &json!({"load_policy":policy_report(&load_spec("", "mlx-llama", true)), "settled_prefix_cache_bytes":PREFIX_BYTES,"stream_observation":observations,"device":device,"scope":scope,"task":task,"rewards":rewards,"samplers":samplers,"continuations":continuations}),
    )?;
    let bundle = seal_rollout_bundle(bundle, &Redactor::new())?;
    let job = config.to_native_training_job_spec()?;
    let mut report = approval(&config, &bundle, policy, &permissions)?.validate(&job, &bundle)?;
    copy_load_evidence(&mut report, &serde_json::from_slice(&witnesses)?);
    report["schema_version"] = json!("devworks.glimmer_bridge.v1");
    report["backend"] = json!("mlx-llama");
    report["device"] = device;
    report["mode"] = json!("capture");
    report["run_id"] = json!(id);
    report["runtime_commit"] = json!(RUNTIME_COMMIT);
    report["witness_digest"] = json!(sha256_digest_ref(&witnesses));
    fs::write(out.join("job.json"), serde_json::to_vec(&job)?)?;
    fs::write(
        out.join("rollout.json"),
        serde_json::to_vec(&json!(bundle))?,
    )?;
    fs::write(out.join("receipt.json"), serde_json::to_vec(&report)?)?;
    fs::write(out.join("witnesses.json"), witnesses)?;
    assert_eq!(verify(out, id)?["accepted"], true);
    assert!(verify(out, "different-id").is_err());
    for (file, path) in [
        ("job", "/seed"),
        ("receipt", "/job_digest"),
        ("receipt", "/bundle_digest"),
        ("receipt", "/device/source"),
        ("receipt", "/load_policy/layer_residency"),
        ("witnesses", "/stream_observation/view_drains"),
        ("witnesses", "/settled_prefix_cache_bytes"),
        ("rollout", "/episodes/0/attempt_id"),
        ("witnesses", "/scope/effort"),
        ("witnesses", "/samplers/0/answer"),
        ("witnesses", "/samplers/0/trace/processed_logprobs/0"),
    ] {
        let file = out.join(format!("{file}.json"));
        let original = fs::read(&file)?;
        let mut tampered: Value = serde_json::from_slice(&original)?;
        *tampered.pointer_mut(path).unwrap() = json!("changed");
        fs::write(&file, serde_json::to_vec(&tampered)?)?;
        assert!(verify(out, id).is_err(), "{path}");
        fs::write(file, original)?;
    }
    Ok(())
}

#[test]
fn bounded_staging_requires_explicit_mlx_mode() -> Result<()> {
    assert!(request_spec("snapshot", "candle-llama", "draw-staged-mlx").is_err());
    assert!(request_spec("snapshot", "mlx-llama", "unknown").is_err());
    for (backend, mode, staged) in [
        ("mlx-llama", "capture", true),
        ("mlx-llama", "draw-staged-mlx", true),
        ("mlx-llama", "draw", false),
        ("candle-llama", "capture", false),
        ("candle-llama", "draw", false),
    ] {
        let spec = request_spec("snapshot", backend, mode)?;
        assert_eq!(spec.layer_residency.is_sequential(), staged);
        assert_eq!(spec.offload_policy.is_sequential(), staged);
        assert_eq!(
            spec.prefix_cache_bytes,
            (mode != "draw").then_some(PREFIX_BYTES)
        );
    }
    let resumed = request_spec("snapshot", "mlx-llama", "draw-staged-mlx")?
        .with_adapter_spec(core_llm::LlmAdapterSpec::from_source("committed-peft"));
    assert!(resumed.adapter.is_some());
    assert!(resumed.layer_residency.is_sequential() && resumed.offload_policy.is_sequential());
    assert_eq!(resumed.prefix_cache_bytes, Some(PREFIX_BYTES));
    for (prompt, scored) in [(2048, true), (6144, false)] {
        check_context(prompt, scored)?;
        assert!(check_context(prompt + 1, scored).is_err());
    }
    check_stream(false, &Value::Null)?;
    assert!(check_stream(true, &Value::Null).is_err());
    let stream = json!({"passes":2,"layers_per_pass":52,"layers_materialized":104,"view_drains":104,"vision_encoder_loaded":false});
    check_stream(true, &stream)?;
    assert!(check_stream(false, &stream).is_err());
    for key in [
        "passes",
        "layers_per_pass",
        "layers_materialized",
        "view_drains",
        "vision_encoder_loaded",
    ] {
        let mut invalid = stream.clone();
        invalid[key] = json!(0);
        assert!(check_stream(true, &invalid).is_err());
    }
    Ok(())
}
