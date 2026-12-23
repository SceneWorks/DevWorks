//! The only authorized source is the built-in disposable parser exercise.
//! No external prompts, scores, transcripts, tools or permission records.
use super::*;
use core_llm::{
    Content, FinishReason, ImageRef, LoadSpec, Message, ReasoningEffort, Role, Sampling,
    Speculative, TextLlm, TextLlmOutput, TextLlmRequest, Tokenizer, ToolCallCompletion, ToolSpec,
    VideoRef, glimmer,
};
use devworks_adapters::local_inference::runtime;
use devworks_core::services::evals::rollout_capture::{
    DatasetSplit, RolloutEpisode, RolloutTurn, assert_canonical_redaction_clean,
    seal_rollout_bundle,
};

#[cfg(target_os = "macos")]
pub(super) fn memory(root: &str) -> Result<Value> {
    let spec = evidence::load_spec(root, "mlx-llama", true);
    // The provider reads config and safetensors headers. The controller
    // separately budgets the live request, build processes and host reserve.
    let estimate = runtime::llm::LlamaProvider::load_memory_estimate(&spec)?;
    Ok(json!({
        "schema_version":"devworks.glimmer_bridge_memory.v1","runtime_commit":RUNTIME_COMMIT,
        "backend":"mlx-llama","required_bytes":estimate.required_bytes,
        "working_room_bytes":estimate.working_room_bytes,"load_policy":evidence::policy_report(&spec),
    }))
}

struct Loaded {
    model: Box<dyn TextLlm>,
    stream: Option<(std::sync::Arc<core_llm::StreamObservation>, bool)>,
}

fn load(backend: &str, spec: &LoadSpec) -> Result<Loaded> {
    #[cfg(target_os = "macos")]
    if spec.layer_residency.is_sequential() {
        // The registry boxes this same provider at load_registered. Retain
        // its live layer counters before erasing the concrete type. The
        // normal provider checks adapter qualification and base identity.
        if backend != "mlx-llama" || !spec.offload_policy.is_sequential() {
            return Err("invalid staged MLX request".into());
        }
        let provider = runtime::llm::LlamaProvider::load(spec)?;
        let stream = provider
            .stream_observation()
            .cloned()
            .ok_or("MLX did not stage decoder layers")?;
        let vision_loaded = provider
            .vision_encoder_loaded()
            .ok_or("missing Glimmer vision readback")?;
        if vision_loaded {
            return Err("MLX did not stage Glimmer vision".into());
        }
        return Ok(Loaded {
            model: Box::new(provider),
            stream: Some((stream, vision_loaded)),
        });
    }
    Ok(Loaded {
        model: runtime::catalog()?.text().load_textllm(backend, spec)?,
        stream: None,
    })
}

struct Sampler {
    model: Box<dyn TextLlm>,
    tokenizer: Tokenizer,
    policy: native::PolicyIdentity,
    device: Value,
    observations: std::cell::Cell<usize>,
}

// Read inside the synchronous token callback on the provider execution
// thread. Neither probe changes the stream, creates a context or runs work.
#[cfg(target_os = "macos")]
fn selected_device() -> Result<Value> {
    let ty = mlx_rs::Stream::task_local_or_default()
        .get_device()?
        .get_type()?;
    if !matches!(ty, mlx_rs::DeviceType::Gpu) {
        return Err("Glimmer draw did not run on a Metal stream".into());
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
        return Err("Glimmer draw did not use CUDA device zero".into());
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

impl Sampler {
    fn generate(&self, req: &TextLlmRequest, scored: bool) -> Result<TextLlmOutput> {
        let prompt = glimmer::Chat::for_request(req)?.encode(req, &self.tokenizer)?;
        evidence::check_context(prompt.ids.len(), scored)?;
        self.model.validate(req)?;
        let mut selected = None;
        let strict = self
            .model
            .generate_with_strict_tool_completion(req, &mut |event| {
                if matches!(event, core_llm::StreamEvent::Token { .. }) && selected.is_none() {
                    selected = Some(selected_device());
                }
            })?;
        if selected.ok_or("missing device observation")?? != self.device {
            return Err("draw device differs from approved accelerator".into());
        }
        self.observations.set(self.observations.get() + 1);
        let out = strict.output;
        let trace = out.policy_trace.as_ref().ok_or("missing native draw")?;
        let sampled = &trace.sampled_token_ids;
        if strict.tool_completion != ToolCallCompletion::Complete
            || out.finish_reason != Some(FinishReason::Stop)
            || trace.finish_reason != FinishReason::Stop
            || trace.trace_context != req.policy_trace_context
            || trace.policy_identity.as_ref() != Some(&self.policy)
            || trace.prompt_token_ids != prompt.ids
            || prompt.ids.len() != out.usage.prompt_tokens as usize
            || sampled.len() != out.usage.generated_tokens as usize
            || !sampled
                .last()
                .is_some_and(|id| glimmer::EOS_IDS.contains(id))
            || trace.processed_logprobs.len() != sampled.len()
            || trace
                .processed_logprobs
                .iter()
                .any(|p| !p.is_finite() || *p > 0.)
            || trace.action_mask != native::build_action_mask(prompt.ids.len(), sampled.len())
            || trace.sampling_support != native::SamplingSupport::from_sampling(&req.sampling, None)
        {
            return Err("incomplete, stale or inconsistent Glimmer sampler evidence".into());
        }
        // Decode in sampled order, never tokenize displayed text to construct a trace.
        let mut replay = glimmer::ReplyStream::new(&self.tokenizer, req, None)?;
        for (index, &id) in sampled.iter().enumerate() {
            if replay.push(id, &mut |_| {}) != (index + 1 == sampled.len()) {
                return Err("mismatched native stop".into());
            }
        }
        let decoded = replay.finish(FinishReason::Stop, &mut |_| {})?;
        if decoded.assistant_messages != out.assistant_messages
            || decoded.text != out.text
            || decoded.tool_calls != out.tool_calls
            || decoded.commentary != out.commentary
            || decoded.thinking != out.thinking
        {
            return Err("decoded ATEM continuation differs from native output".into());
        }
        for ids in [&prompt.ids, sampled] {
            assert_canonical_redaction_clean(
                &self.tokenizer.decode(ids, false)?,
                &Redactor::new(),
            )?;
        }
        Ok(out)
    }

    fn request(&self, messages: Vec<Message>, attempt: String, seed: u64) -> TextLlmRequest {
        let mut req = TextLlmRequest::new(messages, evidence::NEW_TOKENS);
        req.sampling = glimmer::capabilities()
            .model_sampling_defaults
            .expect("pinned Glimmer sampling")
            .thinking;
        req.reasoning_effort = Some(ReasoningEffort::Low);
        req.seed = Some(seed);
        req.speculative = Some(Speculative::Off);
        req.capture_policy_trace = true;
        req.policy_trace_context = Some(evidence::trace_context(&self.policy, &attempt, None));
        req
    }

    fn continuations(&self, id: &str) -> Result<Vec<Value>> {
        let mut req = self.request(
            vec![Message::user(
                "Use the lookup tool once to look up record 7.",
            )],
            format!("{id}-tool"),
            1,
        );
        req.sampling = Sampling::greedy();
        req.tools.push(ToolSpec::new(
            "lookup",
            "Look up a code.",
            json!({"type":"object","properties":{"id":{"type":"integer"}},"required":["id"]}),
        ));
        let first = self.generate(&req, false)?;
        let [call] = first.tool_calls.as_slice() else {
            return Err("expected one lookup".into());
        };
        if call.name != "lookup" || call.arguments.get("id") != Some(&json!(7)) {
            return Err("unexpected disposable tool request".into());
        }
        let mut evidence = vec![json!({"kind":"tool","trace":first.policy_trace})];
        // The disposable table contains precisely record 7. Never invoke an
        // arbitrary model-specified command or grant a tool real project access.
        let result = "42";
        req.messages.extend(first.assistant_messages);
        req.messages.push(Message::text(Role::Tool, result));
        req.policy_trace_context = Some(evidence::trace_context(
            &self.policy,
            &format!("{id}-tool-result"),
            Some(id),
        ));
        let after = self.generate(&req, false)?;
        if !after.text.contains(result) || !after.tool_calls.is_empty() {
            return Err("lookup continuation failed".into());
        }
        evidence.push(json!({"kind":"tool_result","trace":after.policy_trace}));
        let frame = ImageRef::new(112, 112, vec![128; 112 * 112 * 3])?;
        for (kind, media) in [
            ("image", Content::Image(frame.clone())),
            (
                "video",
                Content::Video(VideoRef::new(vec![frame.clone(), frame], vec![0., 0.5])?),
            ),
        ] {
            let mut msg = Message::user("Describe this.");
            msg.content.insert(0, media);
            let mut req = self.request(vec![msg], format!("{id}-{kind}"), 1);
            req.sampling = Sampling::greedy();
            let out = self.generate(&req, false)?;
            let trace = out.policy_trace.ok_or("missing media trace")?;
            if out.text.trim().is_empty()
                || trace
                    .to_rollout_turn_from_context(Some(&self.policy))
                    .is_ok()
            {
                return Err("unbound media entered v1 training".into());
            }
            evidence.push(json!({"kind":kind,"trace":trace}));
        }
        Ok(evidence)
    }
}

// Keep the exact config seal consumed by the provider, so a rejected
// capture can report which fields still differ. Never refresh a failed pin.
#[cfg(target_os = "macos")]
mod config_seal {
    use super::*;
    use core_llm::{FileStatFingerprint, PreparedSourcePins, SourceSeal, source::stat_fingerprint};
    use sha2::{Digest, Sha256};
    use std::{
        io::{Read, Write},
        os::unix::fs::MetadataExt,
    };

    fn changes(before: &FileStatFingerprint, after: &FileStatFingerprint) -> Vec<&'static str> {
        [
            ("device", before.device != after.device),
            ("inode", before.inode != after.inode),
            ("size", before.size != after.size),
            ("mtime", before.modified != after.modified),
            (
                "ctime",
                before.changed_seconds != after.changed_seconds
                    || before.changed_nanoseconds != after.changed_nanoseconds,
            ),
            ("symlink", before.is_symlink != after.is_symlink),
            ("link_target", before.symlink_target != after.symlink_target),
        ]
        .into_iter()
        .filter_map(|(field, changed)| changed.then_some(field))
        .collect()
    }

    // Audit only the original resolved file. Never hash a replacement or
    // treat equality of bytes as authority to proceed after a stat change.
    fn content_matches(seal: &SourceSeal) -> Option<bool> {
        let target = seal.target_fingerprint();
        if fs::canonicalize(seal.loader_path()).ok()? != seal.canonical_target_path() {
            return None;
        }
        let file = fs::File::open(seal.canonical_target_path()).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.dev() != target.device || meta.ino() != target.inode {
            return None;
        }
        let mut bytes = Vec::new();
        (&file)
            .take(target.size.checked_add(1)?)
            .read_to_end(&mut bytes)
            .ok()?;
        let stamp = |m: &fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        if stamp(&meta) != stamp(&file.metadata().ok()?) {
            return None;
        }
        Some(<[u8; 32]>::from(Sha256::digest(bytes)) == *seal.content_sha256()?)
    }

    fn report(seal: &SourceSeal) -> Value {
        let path = seal.loader_path();
        let entry = stat_fingerprint(path, false).ok();
        let target = stat_fingerprint(path, true).ok();
        json!({
            "entry":entry.map(|f| changes(seal.entry_fingerprint(), &f)),
            "target":target.map(|f| changes(seal.target_fingerprint(), &f)),
            "content_matches":content_matches(seal),
        })
    }

    fn check_config(path: &Path) -> Result<()> {
        // Match the official BF16 manifest before the first content hash.
        let metadata = fs::metadata(path)?;
        if !metadata.is_file() || metadata.len() != 5179 {
            return Err("wrong Glimmer config entry or size".into());
        }
        Ok(())
    }

    pub(super) fn capture(
        root: &str,
        run: impl FnOnce(PreparedSourcePins) -> Result<Group>,
    ) -> Result<Group> {
        let path = Path::new(root).join("config.json");
        check_config(&path)?;
        let seal = SourceSeal::pin(path)?;
        if seal.require_content_sha256_hex()?
            != native::TrainingBaseSpec::official_glimmer().config_sha256
        {
            return Err("wrong Glimmer config digest".into());
        }
        let mut pins = PreparedSourcePins::prepared();
        let capture = || -> Result<Group> {
            pins.insert(seal.clone())?;
            pins.finalize();
            run(pins)
        };
        capture().inspect_err(|_| {
            let _ = writeln!(
                io::stderr().lock(),
                "capture config readback {}",
                report(&seal)
            );
        })
    }

    #[test]
    fn rejects_invalid_run_before_reading_config() {
        let result = super::draw("not-a-snapshot", "bad/id", "capture", None);
        assert_eq!(result.err().unwrap().to_string(), "invalid run identity");
    }

    #[test]
    fn diagnostic_exposes_only_field_names_and_equality() -> Result<()> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(check_config(dir).is_err());
        let path = dir.join("Cargo.toml");
        assert!(check_config(&path).is_err());
        let seal = SourceSeal::pin(path)?;
        assert_eq!(
            report(&seal),
            json!({"entry":[],"target":[],"content_matches":true})
        );
        let original = seal.entry_fingerprint();
        let mut changed = original.clone();
        changed.changed_nanoseconds ^= 1;
        changed.symlink_target = Some("private".into());
        changed.inode ^= 1;
        assert_eq!(
            changes(original, &changed),
            ["inode", "ctime", "link_target"]
        );
        Ok(())
    }
}

pub(super) fn draw(
    root: &str,
    job_id: &str,
    mode: &str,
    training: Option<(&str, &[String])>,
) -> Result<Group> {
    let id = training.map_or(job_id, |(group, _)| group);
    if [job_id, id].iter().any(|id| {
        id.is_empty()
            || id.len() > 96
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }) {
        return Err("invalid run identity".into());
    }
    let hardware = runtime::text_backend_capabilities();
    let backend = match (hardware.backend.as_str(), hardware.device.as_str()) {
        ("mlx", "metal") => "mlx-llama",
        ("candle-cuda", d)
            if d.starts_with("cuda:")
                && hardware.compute_capability.is_some()
                && env::var_os("CANDLE_LLM_DEVICE")
                    .is_none_or(|v| v.eq_ignore_ascii_case("auto")) =>
        {
            "candle-llama"
        }
        _ => return Err("approved native accelerator unavailable".into()),
    };
    let contract = evidence::contract(job_id)?;
    let spec = evidence::request_spec(root, backend, mode)?;
    let device = json!({"backend":hardware.backend,"device":hardware.device,"compute_capability":hardware.compute_capability,
            "source":if backend == "mlx-llama" { "mlx-selected-stream" } else { "cuda-current-context" }});
    let run = |spec| draw_from_spec(id, mode, training, backend, spec, contract, device);
    #[cfg(target_os = "macos")]
    if mode == "capture" {
        return config_seal::capture(root, |pins| run(spec.with_prepared_pins(pins)));
    }
    run(spec)
}

fn draw_from_spec(
    id: &str,
    mode: &str,
    training: Option<(&str, &[String])>,
    backend: &'static str,
    mut spec: LoadSpec,
    contract: evidence::Contract,
    device: Value,
) -> Result<Group> {
    let evidence::Contract {
        config,
        task,
        mut policy,
        scope,
        permissions,
    } = contract;
    let manifest = config.train_dataset_manifest_digest.clone();
    if let Some((group, arguments)) = training {
        match arguments {
            [pv] if pv == "base" => {}
            [pv, peft, resume, checkpoint, adapter] => {
                let job = serde_json::from_value(serde_json::to_value(
                    config.to_native_training_job_spec()?,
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
                    &config.initial_policy_version,
                )?;
                native::verify_resume_peft_binding(Path::new(peft), &saved)?;
                if (mode == "draw-staged-mlx" && saved.state.step != 1)
                    || saved.state.policy_version != *pv
                    || saved.state.adapter_digest != *adapter
                    || saved
                        .policy_state
                        .last_committed_group_ids
                        .iter()
                        .any(|g| g == group)
                {
                    return Err("stale or already committed group or policy".into());
                }
                policy.policy_version.clone_from(pv);
                policy.adapter_digest = Some(adapter.clone());
                policy.validate()?;
                spec = spec.with_adapter_spec(
                    core_llm::LlmAdapterSpec::from_source(peft)
                        .with_expected_digest(adapter)
                        .with_expected_base_model(&policy.base_model_repo)
                        .with_expected_base_config_sha256(&policy.base_config_sha256),
                );
            }
            _ => {
                return Err(
                    "expected base or VERSION PEFT RESUME CHECKPOINT_DIGEST ADAPTER_DIGEST".into(),
                );
            }
        }
    }
    // The provider itself seals every official BF16 shard before observing
    // the requested chat's policy. Compare it with our independently pinned base.
    let Loaded { model, stream } = load(backend, &spec)?;
    let settled = model
        .load_report()
        .and_then(|r| r.prefix_cache_bytes)
        .filter(|n| *n <= evidence::PREFIX_BYTES)
        .ok_or("missing or oversized prefix cache")?;
    if model.descriptor().id != backend
        || !model.descriptor().capabilities.always_on_reasoning
        || model
            .adapter_identity()
            .map(|adapter| adapter.adapter_digest.as_str())
            != policy.adapter_digest.as_deref()
    {
        return Err("wrong model or unexpected adapter".into());
    }
    let sampler = Sampler {
        model,
        device,
        observations: std::cell::Cell::new(0),
        tokenizer: glimmer::load_tokenizer(spec.source_path())?,
        policy,
    };
    let mut episodes = Vec::new();
    let mut rewards = Vec::new();
    let mut samplers = Vec::new();
    for retry_index in 0..config.grpo.group_size {
        let attempt = format!("{id}-draw-{retry_index}");
        let seed = evidence::seed(&attempt)?;
        let req = sampler.request(
            vec![
                Message::system(&task.system_prompt),
                Message::user(&task.user_prompt),
            ],
            attempt,
            seed,
        );
        let output = sampler.generate(&req, true)?;
        assert_canonical_redaction_clean(&output.text, &Redactor::new())?;
        let report = output.decode.ok_or("missing native decode report")?;
        let trace = output.policy_trace.ok_or("missing native trace")?;
        samplers
            .push(json!({"path":report.path,"sampler":report.sampler,"seed":seed,"trace":trace,"answer":output.text}));
        let turn: RolloutTurn = serde_json::from_value(serde_json::to_value(
            trace.to_rollout_turn_from_context(Some(&sampler.policy))?,
        )?)?;
        if turn.sampling_support != config.sampler.support {
            return Err("support mismatch".into());
        }
        let witness = native::grade_devworks_episode_in_throwaway_workspace(
            &task,
            &output.text,
            &turn.sampled_token_ids,
        )?;
        episodes.push(RolloutEpisode {
            episode_id: format!("{id}-episode-{retry_index}"),
            attempt_id: format!("{id}-attempt-{retry_index}"),
            group_id: id.into(),
            retry_index: retry_index.try_into()?,
            task: serde_json::from_value(serde_json::to_value(task.to_task_identity())?)?,
            policy: serde_json::from_value(serde_json::to_value(&sampler.policy)?)?,
            turns: vec![turn],
            reward: serde_json::from_value(serde_json::to_value(witness.to_reward_record())?)?,
        });
        rewards.push(witness);
    }
    let continuations = if training.is_some() {
        vec![]
    } else {
        sampler.continuations(id)?
    };
    sampler.model.synchronize_before_release()?;
    let observation = stream.map_or(Value::Null, |(stream, vision_loaded)| {
        json!({
            "passes":stream.passes(), "layers_per_pass":stream.layers_in_last_pass(),
            "layers_materialized":stream.layers_materialized(), "view_drains":stream.view_drains(),
            "vision_encoder_loaded":vision_loaded,
        })
    });
    evidence::check_stream(spec.layer_residency.is_sequential(), &observation)?;
    let bundle = seal_rollout_bundle(
        RolloutInterchangeBundle {
            schema_version: native::ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
            producer_repo: "SceneWorks/DevWorks".into(),
            producer_revision: config.producer_revision.clone(),
            dataset_manifest_digest: manifest.clone(),
            fixture_digest: String::new(),
            split: DatasetSplit::Training,
            permissions: permissions.clone(),
            episodes,
        },
        &Redactor::new(),
    )?;
    // Only the freshly observed and graded group can acquire this exact grant.
    let approval = evidence::approval(&config, &bundle, sampler.policy, &permissions)?;
    let mut device = sampler.device;
    device["observations"] = json!(sampler.observations.get());
    Ok(Group {
        config,
        bundle,
        approval,
        backend,
        device: device.clone(),
        witnesses: Some(json!({
            "load_policy":evidence::policy_report(&spec), "settled_prefix_cache_bytes":settled,
            "stream_observation":observation, "device":device,"scope":scope,"task":task,
            "rewards":rewards,"samplers":samplers,"continuations":continuations,
        })),
    })
}
