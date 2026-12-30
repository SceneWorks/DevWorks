//! The only admitted task is the fixed, disposable parsing exercise.
use super::*;
use core_llm::{
    LlmAdapterSpec, LoadSpec, Message, PolicyTraceContext, ReasoningEffort, Speculative,
    StreamEvent, TextLlm, TextLlmRequest, ToolCallCompletion, nemochonk,
};
use devworks_adapters::local_inference::runtime;
use devworks_engine::evals::rollout_capture::nano::verify_draw;

// Read inside the synchronous token callback on the provider execution
// thread. Neither probe changes the stream, creates a context or runs work.
#[cfg(target_os = "macos")]
fn selected_device() -> Result<Value> {
    let ty = mlx_rs::Stream::task_local_or_default()
        .get_device()?
        .get_type()?;
    if !matches!(ty, mlx_rs::DeviceType::Gpu) {
        return Err("Nano draw did not run on a Metal stream".into());
    }
    Ok(
        json!({"source":"mlx-selected-stream","backend":"mlx","device":"metal","compute_capability":null}),
    )
}

#[cfg(target_os = "windows")]
fn selected_device() -> Result<Value> {
    use cudarc::driver::{
        result::device,
        sys::{self, CUdevice_attribute as Attr},
    };
    let mut ordinal = -1;
    // SAFETY: a valid output pointer is supplied. Failure (including no
    // current CUDA context) propagates before the handle is inspected.
    unsafe { sys::cuCtxGetDevice(&mut ordinal).result()? };
    let dev = device::get(0)?;
    if ordinal != dev {
        return Err("Nano draw did not use CUDA device zero".into());
    }
    // SAFETY: dev is the live handle from device::get above.
    let capability = unsafe {
        [
            device::get_attribute(dev, Attr::CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR)?,
            device::get_attribute(dev, Attr::CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR)?,
        ]
    };
    Ok(
        json!({"source":"cuda-current-context","backend":"candle-cuda","device":"cuda:0","compute_capability":capability}),
    )
}

fn prepare_policy(
    spec: LoadSpec,
    contract: &mut Contract,
    group: &str,
    args: &[String],
) -> Result<LoadSpec> {
    match args {
        [base] if base == "base" => Ok(spec),
        [mode, peft, pin] if mode == "reference" => {
            Ok(spec.with_adapter_spec(contract.bind_reference(peft, pin)?))
        }
        [version, peft, resume, checkpoint, adapter] => {
            let job = serde_json::from_value(serde_json::to_value(
                contract.config.to_native_training_job_spec()?,
            )?)?;
            let saved = native::read_and_validate_resume_with_pins(
                Path::new(resume),
                &job,
                Some(checkpoint),
                Some(adapter),
            )?;
            native::validate_grpo_resume_invariants(
                &saved,
                &job,
                &contract.config.initial_policy_version,
            )?;
            native::verify_resume_peft_binding(Path::new(peft), &saved)?;
            if saved.state.policy_version != *version
                || saved.state.adapter_digest != *adapter
                || saved.state.optimizer_step == 0
                || saved.state.step != saved.state.optimizer_step
                || version == "base"
                || saved
                    .policy_state
                    .last_committed_group_ids
                    .contains(&group.to_owned())
            {
                return Err("stale adapter or previously committed group".into());
            }
            let policy = &mut contract.policy;
            policy.policy_version.clone_from(version);
            policy.adapter_digest = Some(adapter.clone());
            Ok(spec.with_adapter_spec(
                LlmAdapterSpec::from_source(peft)
                    .with_expected_digest(adapter)
                    .with_expected_base_model(&policy.base_model_repo)
                    .with_expected_base_config_sha256(&policy.base_config_sha256),
            ))
        }
        _ => Err("expected base, reference PEFT DIGEST or VERSION PEFT RESUME CHECKPOINT_DIGEST ADAPTER_DIGEST".into()),
    }
}

fn dispatched_request(
    contract: &Contract,
    group: &str,
    index: usize,
) -> Result<(TextLlmRequest, native::PolicyIdentity, u64)> {
    let policy: native::PolicyIdentity = serde_json::from_value(json!(contract.policy))?;
    policy.validate()?;
    let attempt = format!("{group}-draw-{index}");
    let challenge = format!(
        "{}/{}/{attempt}",
        contract.config.job_id, contract.policy.policy_version
    );
    let seed = u64::from_str_radix(
        &devworks_core::fingerprint::sha256_hex(challenge.as_bytes())[..16],
        16,
    )?;
    let mut request = TextLlmRequest::new(
        vec![
            Message::system(&contract.task.system_prompt),
            Message::user(&contract.task.user_prompt),
        ],
        2048,
    );
    request.sampling = nemochonk::capabilities()
        .model_sampling_defaults
        .ok_or("missing Nano sampler")?
        .thinking;
    request.reasoning_effort = Some(ReasoningEffort::Low);
    request.speculative = Some(Speculative::Off);
    request.seed = Some(seed);
    request.capture_policy_trace = true;
    request.policy_trace_context = Some(PolicyTraceContext {
        policy_version: Some(policy.policy_version.clone()),
        attempt_id: Some(attempt),
        template: Some(policy.template.clone()),
        ..Default::default()
    });
    Ok((request, policy, seed))
}

fn sample(
    model: &dyn TextLlm,
    tokenizer: &nemochonk::Tekken,
    contract: &Contract,
    group: &str,
    index: usize,
    device: &Value,
) -> Result<(RolloutEpisode, Value)> {
    let (request, policy, seed) = dispatched_request(contract, group, index)?;
    let rendered = nemochonk::prepare(tokenizer, &request, &model.descriptor().capabilities)?;
    if !rendered.images.is_empty()
        || rendered
            .ids
            .len()
            .saturating_add(request.max_new_tokens as usize)
            > contract.config.max_seq_len
    {
        return Err("unbound media or over-budget request".into());
    }
    model.validate(&request)?;
    let mut observed = None;
    let mut tokens = Vec::new();
    let mut finished = None;
    let mut invalid_stream = false;
    let strict =
        model.generate_with_strict_tool_completion(&request, &mut |event| match event {
            StreamEvent::Token { id, index, .. } => {
                if observed.is_none() {
                    observed = Some(selected_device());
                }
                invalid_stream |= finished.is_some() || index != tokens.len();
                tokens.push(id);
            }
            StreamEvent::Done {
                finish_reason,
                usage,
            } => {
                invalid_stream |= finished.replace((finish_reason, usage)).is_some();
            }
        })?;
    let selected = observed.ok_or("no active token callback")??;
    if selected != *device || strict.tool_completion != ToolCallCompletion::Complete {
        return Err("inconsistent draw placement or incomplete tools".into());
    }
    let out = strict.output;
    verify_draw(&request, &out, &policy, tokenizer, None)?;
    let trace = out
        .policy_trace
        .as_ref()
        .ok_or("absent provider observation")?;
    let report = out.decode.ok_or("missing provider decode report")?;
    // Some decoders consume EOS without forwarding its delta. The complete
    // trace and stop event must still count that final draw.
    let bound = &trace.sampled_token_ids;
    if invalid_stream
        || finished != out.finish_reason.map(|reason| (reason, out.usage))
        || (tokens != *bound && bound.strip_suffix(&[2]) != Some(tokens.as_slice()))
        || report.path.trim().is_empty()
        || !(report.sampler == "device" || report.sampler.starts_with("host:"))
    {
        return Err("stream and provider observations disagree".into());
    }
    if !out.tool_calls.is_empty() {
        return Err("unapproved tool request".into());
    }
    if let Some(reasoning) = &out.thinking {
        devworks_core::services::evals::rollout_capture::assert_canonical_redaction_clean(
            reasoning,
            &Redactor::new(),
        )?;
    }
    let turn = serde_json::from_value(serde_json::to_value(
        trace.to_rollout_turn_from_context(Some(&policy))?,
    )?)?;
    let episode = contract.score(group, index, turn, &out.text)?;
    Ok((
        episode,
        json!({
            "device":selected,"seed":seed,"path":report.path,"sampler":report.sampler,
            "trace":trace,"answer":out.text, "streamed_tokens":tokens.len(),
        }),
    ))
}

pub(super) fn run(
    cmd: &str,
    root: &str,
    out: &Path,
    job: &str,
    group: &str,
    args: &[String],
) -> Result<()> {
    check_id(group)?;
    let mut contract = Contract::new(job, candidate_revision()?)?;
    // A verifier must start with the producer's private dispatch challenge.
    // Never load a permission grant or evidence pins from the campaign.
    let challenge: Option<LiveGrant> = if cmd == "verify" {
        use std::io::IsTerminal;
        if io::stdin().is_terminal() {
            return Err("missing private verification pipe".into());
        }
        Some(serde_json::from_reader(io::stdin().lock())?)
    } else {
        None
    };
    // Resolve both job implementations before querying a device or opening
    // any weights. Rendering support alone does not admit a scored group.
    let spec = contract.config.to_native_training_job_spec()?;
    let native_job: native::NativeTrainingJobSpec =
        serde_json::from_value(serde_json::to_value(&spec)?)?;
    native::validate_grpo_job_spec(&native_job)?;
    if native_job.identity_digest()? != spec.identity_digest()? {
        return Err("native trainer resolved a different job".into());
    }
    let mut spec = prepare_policy(LoadSpec::dense(root), &mut contract, group, args)?;
    spec.prefix_cache_bytes = Some(1 << 30);
    if let Some(challenge) = challenge {
        return verify(&spec, out, group, &contract, challenge);
    }
    let hardware = runtime::text_backend_capabilities();
    let backend = match (hardware.backend.as_str(), hardware.device.as_str()) {
        ("mlx", "metal") => "mlx-llama",
        ("candle-cuda", "cuda:0")
            if hardware.compute_capability.is_some()
                && env::var_os("CANDLE_LLM_DEVICE")
                    .is_none_or(|v| v.eq_ignore_ascii_case("auto")) =>
        {
            "candle-llama"
        }
        _ => return Err("missing authorized accelerator".into()),
    };
    let mut device = json!({
        "backend":hardware.backend, "device":hardware.device,
        "compute_capability":hardware.compute_capability,
        "source":if backend == "mlx-llama" {"mlx-selected-stream"} else {"cuda-current-context"},
    });

    // Reserve before the first dispatch. Every retry, including after a failed
    // draw or flat group, must use a fresh challenge under this job directory.
    create_private(out)?;
    let nonce = sha256_digest_ref(format!("{job}/{group}").as_bytes());
    fs::File::create_new(out.with_file_name(format!(".nano-{}", &nonce[7..])))?;
    let seal = nemochonk::snapshot::verify(&spec)?;
    let tokenizer = nemochonk::Tekken::from_file(&spec.source_path().join("tekken.json"))?;
    let manifest = nemochonk::snapshot::manifest();
    if manifest.repository != contract.policy.base_model_repo
        || manifest.revision != contract.policy.base_model_revision
        || nemochonk::PARAMS_SHA256 != contract.policy.base_config_sha256
        || nemochonk::TEKKEN_SHA256 != contract.policy.template.tokenizer_sha256
        || nemochonk::RENDERER_ID != contract.policy.template.renderer_id
    {
        return Err("pinned provider and model snapshot disagree".into());
    }
    let model = runtime::catalog()?.text().load_textllm(backend, &spec)?;
    if model.descriptor().id != backend
        || !model.descriptor().capabilities.always_on_reasoning
        || model.adapter_identity().map(|a| a.adapter_digest.as_str())
            != contract.policy.adapter_digest.as_deref()
        || model
            .load_report()
            .and_then(|r| r.prefix_cache_bytes)
            .is_none_or(|v| v > 1 << 30)
    {
        return Err("loaded model or adapter differs from active policy".into());
    }
    let mut episodes = Vec::new();
    let mut draws = Vec::new();
    for index in 0..contract.config.grpo.group_size {
        let (row, witness) = sample(model.as_ref(), &tokenizer, &contract, group, index, &device)?;
        episodes.push(row);
        draws.push(witness);
    }
    model.synchronize_before_release()?;
    seal.ensure_unchanged()?;
    device["observations"] = json!(draws.len());
    let (bundle, approval) = contract.authorize(group, episodes)?;
    let pins = transport(
        out,
        &contract.config,
        &bundle,
        &approval,
        backend,
        Some(json!({
            "pid":std::process::id(),"device":device,"task":contract.task,"samplers":draws,
            "snapshot_revision":manifest.revision,"shards":manifest.shards.len(),
        })),
    )?;
    let (receipt_digest, witness_digest) = pins.ok_or("draw lacks evidence")?;
    serde_json::to_writer(
        io::stdout().lock(),
        &LiveGrant {
            approval,
            receipt_digest,
            witness_digest,
        },
    )?;
    Ok(())
}

/// Reproduce every prompt, answer, grade and turn from the pinned tokenizer,
/// active policy and sampled IDs. This path cannot grant training authority.
fn verify(
    spec: &LoadSpec,
    out: &Path,
    group: &str,
    contract: &Contract,
    grant: LiveGrant,
) -> Result<()> {
    let approval = &grant.approval;
    if approval.job_digest != contract.config.job_identity_digest()?
        || approval.permissions != contract.permissions
        || approval.policy != contract.policy
        || approval.manifest != contract.config.train_dataset_manifest_digest
    {
        return Err("stale or outside the active producer scope".into());
    }
    let read = |file: &str| fs::read(out.join(file));
    let job = contract.config.to_native_training_job_spec()?;
    if read("job.json")? != serde_json::to_vec(&job)? {
        return Err("stale job".into());
    }
    let receipt = read("receipt.json")?;
    let evidence_bytes = read("witnesses.json")?;
    check_bytes(
        &grant.receipt_digest,
        &grant.witness_digest,
        &receipt,
        &evidence_bytes,
    )?;
    let evidence: Value = serde_json::from_slice(&evidence_bytes)?;
    let path = spec.source_path().join("tekken.json");
    let tokenizer = nemochonk::Tekken::from_file(&path)?;
    let samples = evidence["samplers"]
        .as_array()
        .ok_or("missing sampler observations")?;
    let device = &evidence["device"];
    let backend = match (
        device["backend"].as_str(),
        device["device"].as_str(),
        device["source"].as_str(),
    ) {
        (Some("mlx"), Some("metal"), Some("mlx-selected-stream"))
            if device["compute_capability"].is_null() =>
        {
            "mlx-llama"
        }
        (Some("candle-cuda"), Some("cuda:0"), Some("cuda-current-context"))
            if device["compute_capability"]
                .as_array()
                .is_some_and(|a| a.len() == 2 && a.iter().all(Value::is_u64)) =>
        {
            "candle-llama"
        }
        _ => return Err("unknown execution placement".into()),
    };
    let snapshot = nemochonk::snapshot::manifest();
    let count = contract.config.grpo.group_size;
    if evidence["task"] != json!(contract.task)
        || evidence["snapshot_revision"] != snapshot.revision
        || evidence["shards"] != json!(snapshot.shards.len())
        || evidence["pid"].as_u64().is_none_or(|v| v == 0)
        || samples.len() != count
        || device["observations"] != json!(count)
    {
        return Err("missing process, task, snapshot or sampled group".into());
    }

    let mut episodes = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        let (request, policy, seed) = dispatched_request(contract, group, index)?;
        let prompt = nemochonk::prepare(&tokenizer, &request, &nemochonk::capabilities())?;
        let trace: core_llm::PolicySampleTrace = serde_json::from_value(sample["trace"].clone())?;
        let sampled = &trace.sampled_token_ids;
        if sampled.len() > request.max_new_tokens as usize
            || trace.processed_logprobs.len() != sampled.len()
            || trace
                .processed_logprobs
                .iter()
                .any(|p| !p.is_finite() || *p > 0.)
        {
            return Err("missing or invalid post-filter log probabilities".into());
        }
        let reply = nemochonk::reply::parse(&tokenizer, sampled, &request.tools)?;
        let mut observed = sample["device"].clone();
        if observed.get("observations").is_some() {
            return Err("draw has conflicting device observations".into());
        }
        observed["observations"] = json!(count);
        if sample["answer"] != reply.text
            || !reply.tool_calls.is_empty()
            || sample["streamed_tokens"].as_u64().is_none_or(|n| {
                n == 0
                    || !(n == sampled.len() as u64
                        || n.checked_add(1) == Some(sampled.len() as u64))
            })
            || sample["seed"] != json!(seed)
            || sample["path"].as_str().is_none_or(str::is_empty)
            || !sample["sampler"]
                .as_str()
                .is_some_and(|s| s == "device" || s.starts_with("host:"))
            || observed != *device
            || trace.prompt_token_ids != prompt.ids
            || trace.trace_context != request.policy_trace_context
            || trace.policy_identity.as_ref() != Some(&policy)
            || trace.sampling_support
                != native::SamplingSupport::from_sampling(&request.sampling, None)
            || trace.action_mask != native::build_action_mask(prompt.ids.len(), sampled.len())
        {
            return Err("draw, policy, support, seed or device mismatch".into());
        }
        let turn = serde_json::from_value(serde_json::to_value(
            trace.to_rollout_turn_from_context(Some(&policy))?,
        )?)?;
        episodes.push(contract.score(group, index, turn, &reply.text)?);
    }
    let bundle = contract.seal(group, episodes)?;
    let stored: RolloutInterchangeBundle = serde_json::from_slice(&read("rollout.json")?)?;
    if stored != bundle {
        return Err("saved group differs from the replayed draws".into());
    }
    let mut expected = approval.validate(&job, &bundle)?;
    enrich_receipt(&mut expected, &contract.config, backend, Some(&evidence))?;
    if expected != serde_json::from_slice::<Value>(&receipt)?
        || expected["witness_digest"] != sha256_digest_ref(&evidence_bytes)
    {
        return Err("receipt or private observations changed".into());
    }
    serde_json::to_writer(
        io::stdout().lock(),
        &json!({
            "receipt_digest":sha256_digest_ref(&receipt),
            "witness_digest":expected["witness_digest"],
            "group_id":group,"attempts":expected["attempts"],"pid":evidence["pid"],
            "job_digest":expected["job_digest"],"bundle_digest":expected["bundle_digest"],
            "policy":contract.policy,"device":device,
        }),
    )?;
    Ok(())
}
