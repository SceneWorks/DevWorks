//! The only authorized source is the built-in disposable parser exercise.
//! No external prompts, scores, transcripts, tools or permission records.
use super::*;
use core_llm::{
    Content, FinishReason, ImageRef, LoadSpec, Message, PolicyTraceContext, ReasoningEffort, Role,
    Sampling, Speculative, TextLlm, TextLlmOutput, TextLlmRequest, Tokenizer, ToolCallCompletion,
    ToolSpec, VideoRef, glimmer,
};
use devworks_adapters::local_inference::runtime;
use devworks_core::services::evals::rollout_capture::{
    DataPermissionBinding, DatasetSplit, RolloutDestination, RolloutEpisode, RolloutTurn,
    assert_canonical_redaction_clean, seal_rollout_bundle, sha256_digest_ref,
};

struct Sampler {
    model: Box<dyn TextLlm>,
    tokenizer: Tokenizer,
    policy: native::PolicyIdentity,
}

impl Sampler {
    fn generate(&self, req: &TextLlmRequest) -> Result<TextLlmOutput> {
        let prompt = glimmer::Chat::for_request(req)?.encode(req, &self.tokenizer)?;
        self.model.validate(req)?;
        let strict = self
            .model
            .generate_with_strict_tool_completion(req, &mut |_| {})?;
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
        let mut req = TextLlmRequest::new(messages, 2048);
        req.sampling = glimmer::capabilities()
            .model_sampling_defaults
            .expect("pinned Glimmer sampling")
            .thinking;
        req.reasoning_effort = Some(ReasoningEffort::Low);
        req.seed = Some(seed);
        req.speculative = Some(Speculative::Off);
        req.capture_policy_trace = true;
        req.policy_trace_context = Some(PolicyTraceContext {
            attempt_id: Some(attempt),
            policy_version: Some(self.policy.policy_version.clone()),
            template: Some(self.policy.template.clone()),
            ..Default::default()
        });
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
        let first = self.generate(&req)?;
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
        let ctx = req
            .policy_trace_context
            .as_mut()
            .ok_or("missing tool context")?;
        ctx.attempt_id = Some(format!("{id}-tool-result"));
        ctx.turn_index = 1;
        ctx.tool_receipts.push(native::ToolReceiptRef {
            call_id: format!("{id}-lookup-7"),
            tool_name: call.name.clone(),
            receipt_digest: sha256_digest_ref(b"lookup:7=42"),
            outcome: "completed".into(),
        });
        let after = self.generate(&req)?;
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
            let out = self.generate(&req)?;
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

pub(super) fn draw(root: &str, job_id: &str, training: Option<(&str, &[String])>) -> Result<Group> {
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
    let mut config: PilotRunConfig = serde_json::from_str(CONFIG)?;
    if config.toolchain.backend_revision != RUNTIME_COMMIT {
        return Err("candidate revision mismatch".into());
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
    let task = native::DevWorksGrpoTaskSpec::qwen4_json_patch_task();
    let template = native::TemplateIdentity::official_glimmer(config.template.glimmer_date()?)?;
    let base = native::TrainingBaseSpec::official_glimmer();
    let mut policy = native::PolicyIdentity {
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
    config.max_seq_len = 4096;
    config.validate(&Redactor::new())?;
    let mut spec = LoadSpec::dense(root);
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
                if saved.state.policy_version != *pv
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
    let model = runtime::catalog()?.text().load_textllm(backend, &spec)?;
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
        tokenizer: glimmer::load_tokenizer(Path::new(root))?,
        policy,
    };
    let mut episodes = Vec::new();
    let mut rewards = Vec::new();
    let mut samplers = Vec::new();
    for retry_index in 0..config.grpo.group_size {
        let attempt = format!("{id}-draw-{retry_index}");
        let seed = u64::from_str_radix(
            &devworks_core::fingerprint::sha256_hex(attempt.as_bytes())[..16],
            16,
        )?;
        let req = sampler.request(
            vec![
                Message::system(&task.system_prompt),
                Message::user(&task.user_prompt),
            ],
            attempt,
            seed,
        );
        let output = sampler.generate(&req)?;
        let report = output.decode.ok_or("missing native decode report")?;
        let trace = output.policy_trace.ok_or("missing native trace")?;
        samplers
            .push(json!({"path":report.path,"sampler":report.sampler,"seed":seed,"trace":trace}));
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
    let approval = Approval {
        manifest,
        policy: sampler.policy,
        permissions: serde_json::from_value(serde_json::to_value(permissions)?)?,
        bundle_digest: serde_json::from_value::<native::RolloutInterchangeBundle>(
            serde_json::to_value(&bundle)?,
        )?
        .canonical_digest()?,
        job_digest: config.job_identity_digest()?,
    };
    Ok(Group {
        config,
        bundle,
        approval,
        backend,
        device: json!({"backend":hardware.backend,"device":hardware.device,"compute_capability":hardware.compute_capability}),
        witnesses: Some(
            json!({"scope":scope,"task":task,"rewards":rewards,"samplers":samplers,"continuations":continuations}),
        ),
    })
}
