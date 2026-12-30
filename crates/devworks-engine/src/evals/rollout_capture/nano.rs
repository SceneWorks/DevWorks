//! Candidate-only native sampler evidence. The caller decodes the sampled continuation for scoring.
use super::EngineRolloutCaptureError;
use core_llm::nemochonk::{self, Tekken, chat::Prompt, vision};
use core_llm::{
    FinishReason, Message, PolicyTraceContext, Role, TextLlmOutput, TextLlmRequest, ToolCall,
    training as native,
};
use devworks_core::services::evals::rollout_capture::{self, PolicyIdentity, RolloutTurn};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Check the provider's live trace before constructing any training rows.
/// Replay from the original messages, tools and reasoning controls.
pub fn verify_draw(
    req: &TextLlmRequest,
    out: &TextLlmOutput,
    policy: &native::PolicyIdentity,
    tokenizer: &Tekken,
    history: Option<&ToolHistory<'_>>,
) -> Result<(), EngineRolloutCaptureError> {
    let prompt = replay_prompt(req, tokenizer, history)?;
    if !prompt.images.is_empty() {
        return Err(refuse());
    }
    let identity = verify_trace(req, out, policy, &prompt.ids)?;
    verify_reply(req, out, tokenizer)?;
    let trace = out
        .policy_trace
        .as_ref()
        .ok_or(EngineRolloutCaptureError::MissingSamplerObservation)?;
    let turn = trace
        .to_rollout_turn_from_context(Some(policy))
        .map_err(|_| refuse())?;
    let wire: RolloutTurn =
        serde_json::from_value(serde_json::json!(turn)).map_err(|_| refuse())?;
    rollout_capture::nano::verify_turn(&identity, &wire)?;
    Ok(())
}

fn refuse() -> EngineRolloutCaptureError {
    EngineRolloutCaptureError::SamplerCaptureRejected(
        "incomplete or mismatched Nano policy observation".into(),
    )
}

/// Independent broker evidence for the current attempt, supplied before
/// dispatch. The declarations and receipts use call order. Results retain
/// their actual arrival order, including each result's original content.
pub struct ToolHistory<'a> {
    pub context: &'a PolicyTraceContext,
    pub calls: &'a [(&'a str, &'a ToolCall)],
    pub results: &'a [(&'a str, &'a Message)],
}

fn replay_prompt(
    req: &TextLlmRequest,
    tokenizer: &Tekken,
    history: Option<&ToolHistory<'_>>,
) -> Result<Prompt, EngineRolloutCaptureError> {
    let context = req.policy_trace_context.as_ref().ok_or_else(refuse)?;
    let calls = req.messages.iter().flat_map(|msg| &msg.tool_calls);
    let results = req.messages.iter().filter(|msg| msg.role == Role::Tool);
    let capabilities = nemochonk::capabilities();
    let Some(history) = history else {
        if !context.tool_receipts.is_empty() || calls.count() != 0 || results.count() != 0 {
            return Err(refuse());
        }
        return nemochonk::prepare(tokenizer, req, &capabilities).map_err(|_| refuse());
    };
    if context != history.context
        || history.calls.len() != context.tool_receipts.len()
        || !calls.eq(history.calls.iter().map(|(_, call)| *call))
        || !results.eq(history.results.iter().map(|(_, msg)| *msg))
    {
        return Err(refuse());
    }
    let mut seen = std::collections::BTreeSet::new();
    for ((id, call), receipt) in history.calls.iter().zip(&context.tool_receipts) {
        if receipt.validate().is_err()
            || receipt.call_id != *id
            || receipt.tool_name != call.name
            || !seen.insert(*id)
        {
            return Err(refuse());
        }
    }
    let calls: Vec<_> = history.calls.iter().map(|(id, _)| *id).collect();
    let results: Vec<_> = history.results.iter().map(|(id, _)| *id).collect();
    nemochonk::prepare_with_call_ids(tokenizer, req, &capabilities, Some((&calls, &results)))
        .map_err(|_| refuse())
}

/// Decode the observed continuation in original token order. Text, reasoning
/// and parsed tools must all belong to the draw that the grader receives.
fn verify_reply(
    req: &TextLlmRequest,
    out: &TextLlmOutput,
    tokenizer: &Tekken,
) -> Result<(), EngineRolloutCaptureError> {
    let trace = out
        .policy_trace
        .as_ref()
        .ok_or(EngineRolloutCaptureError::MissingSamplerObservation)?;
    let decoded = nemochonk::reply::parse(tokenizer, &trace.sampled_token_ids, &req.tools)
        .map_err(|_| refuse())?;
    if out.text != decoded.text
        || out.thinking != decoded.thinking
        || out.tool_calls != decoded.tool_calls
        || out.commentary.is_some()
    {
        return Err(refuse());
    }
    Ok(())
}

fn verify_trace(
    req: &TextLlmRequest,
    out: &TextLlmOutput,
    policy: &native::PolicyIdentity,
    rendered_ids: &[u32],
) -> Result<PolicyIdentity, EngineRolloutCaptureError> {
    let identity: PolicyIdentity =
        serde_json::from_value(serde_json::json!(policy)).map_err(|_| refuse())?;
    rollout_capture::nano::validate_policy(&identity)?;
    let context = req.policy_trace_context.as_ref().ok_or_else(refuse)?;
    let trace = out
        .policy_trace
        .as_ref()
        .ok_or(EngineRolloutCaptureError::MissingSamplerObservation)?;
    if !req.capture_policy_trace
        || req.seed.is_none()
        || req.has_audio()
        || req.has_video()
        || req.constraint.is_some()
        || !matches!(
            req.requested_speculative(),
            Some(core_llm::Speculative::Off)
        )
        || policy.validate().is_err()
        || context
            .attempt_id
            .as_ref()
            .is_none_or(|id| id.trim().is_empty())
        || !req.stop.is_empty()
        || context.policy_version.as_ref() != Some(&policy.policy_version)
        || context.template.as_ref() != Some(&policy.template)
        || trace.trace_context.as_ref() != Some(context)
        || trace.policy_identity.as_ref() != Some(policy)
        || out.mtp.is_some()
    {
        return Err(refuse());
    }
    verify_sample(req, out, trace, rendered_ids)?;
    Ok(identity)
}

/// Validate the traced sample independently of its policy label. Every ID,
/// including the terminating EOS, needs a distribution and a trainable bit.
fn verify_sample(
    req: &TextLlmRequest,
    out: &TextLlmOutput,
    trace: &core_llm::PolicySampleTrace,
    rendered_ids: &[u32],
) -> Result<(), EngineRolloutCaptureError> {
    let n = trace.sampled_token_ids.len();
    if n == 0
        || trace.sampled_token_ids.last() != Some(&2)
        || trace.sampled_token_ids[..n - 1].contains(&2)
        || trace.processed_logprobs.len() != n
        || trace
            .processed_logprobs
            .iter()
            .any(|lp| !lp.is_finite() || *lp > 0.)
        || trace.prompt_token_ids != rendered_ids
        || trace.sampling_support != native::SamplingSupport::from_sampling(&req.sampling, None)
        || trace.sampling_support.validate(0).is_err()
        || trace.finish_reason != FinishReason::Stop
        || out.finish_reason != Some(trace.finish_reason)
        || out.usage.prompt_tokens as usize != rendered_ids.len()
        || out.usage.generated_tokens as usize != n
        || n > req.max_new_tokens as usize
        || trace.action_mask != native::build_action_mask(rendered_ids.len(), n)
    {
        return Err(refuse());
    }
    Ok(())
}

/// A per-image witness collected on the provider's prefill path. Source pixels
/// and normalized tensors are private, so only their fingerprints leave that path.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImageWitness {
    source_index: usize,
    start: usize,
    end: usize,
    width: u32,
    height: u32,
    rgb_sha256: String,
    prepared_width: usize,
    prepared_height: usize,
    chw_sha256: String,
}

impl ImageWitness {
    pub fn observe(
        source_index: usize,
        input: &nemochonk::ImageInput<'_>,
        prepared: &vision::PreparedImage,
    ) -> Result<Self, EngineRolloutCaptureError> {
        let image = input.image;
        let geometry = input.geometry;
        if geometry != prepared.geometry
            || prepared.pixels_chw.len() != 3 * geometry.width * geometry.height
        {
            return Err(refuse());
        }
        let mut hash = Sha256::new();
        for value in &prepared.pixels_chw {
            if !value.is_finite() {
                return Err(refuse());
            }
            hash.update(value.to_le_bytes());
        }
        Ok(Self {
            source_index,
            start: input.span.start,
            end: input.span.end,
            width: image.width,
            height: image.height,
            rgb_sha256: devworks_core::fingerprint::sha256_hex(&image.pixels),
            prepared_width: geometry.width,
            prepared_height: geometry.height,
            chw_sha256: hash.finalize().iter().map(|b| format!("{b:02x}")).collect(),
        })
    }
}

/// Compare a second render and preprocessing of the granted RGB request with
/// the prefill witness. This path can verify serving even when interchange v1
/// cannot train the image turn.
pub fn verify_media_draw(
    req: &TextLlmRequest,
    out: &TextLlmOutput,
    policy: &native::PolicyIdentity,
    tokenizer: &Tekken,
    history: Option<&ToolHistory<'_>>,
    observed: &[ImageWitness],
) -> Result<(), EngineRolloutCaptureError> {
    let prompt = replay_prompt(req, tokenizer, history)?;
    verify_trace(req, out, policy, &prompt.ids)?;
    verify_reply(req, out, tokenizer)?;
    verify_media(req, &prompt, observed)
}

fn verify_media(
    req: &TextLlmRequest,
    prompt: &Prompt,
    observed: &[ImageWitness],
) -> Result<(), EngineRolloutCaptureError> {
    let inputs = nemochonk::image_inputs(prompt, &req.messages).map_err(|_| refuse())?;
    if inputs.is_empty() || inputs.len() != observed.len() {
        return Err(refuse());
    }
    for ((input, span), witness) in inputs.iter().zip(&prompt.images).zip(observed) {
        let replay = input.prepare().map_err(|_| refuse())?;
        if ImageWitness::observe(span.source_index, input, &replay)? != *witness {
            return Err(refuse());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_llm::{Content, ImageRef, nemochonk::chat::ImageSpan};

    #[test]
    fn sampler_requires_the_exact_applied_distribution_and_complete_stop() {
        let mut req = TextLlmRequest::new(vec![Message::user("answer")], 3);
        req.sampling.temperature = 0.7;
        req.sampling.top_k = 32;
        let ids = [1, 3, 1200, 4];
        let trace = core_llm::PolicySampleTrace {
            prompt_token_ids: ids.to_vec(),
            sampled_token_ids: vec![1320, 1490, 2],
            processed_logprobs: vec![-0.7, -0.4, -0.3],
            sampling_support: native::SamplingSupport::from_sampling(&req.sampling, None),
            action_mask: native::build_action_mask(ids.len(), 3),
            policy_identity: None,
            trace_context: None,
            finish_reason: FinishReason::Stop,
        };
        let mut output = TextLlmOutput::default();
        output.finish_reason = Some(FinishReason::Stop);
        output.usage.prompt_tokens = ids.len() as u32;
        output.usage.generated_tokens = 3;
        verify_sample(&req, &output, &trace, &ids).unwrap();
        assert!(verify_sample(&req, &output, &trace, &[1, 3, 1201, 4]).is_err());
        let reject = |trace| assert!(verify_sample(&req, &output, &trace, &ids).is_err());
        let mut truncated = trace.clone();
        truncated.sampled_token_ids[2] = 2000;
        reject(truncated);
        let mut early_stop = trace.clone();
        early_stop.sampled_token_ids[0] = 2;
        reject(early_stop);
        let mut partial = trace.clone();
        partial.processed_logprobs.pop();
        reject(partial);
        let mut nonfinite = trace.clone();
        nonfinite.processed_logprobs[1] = f32::NAN;
        reject(nonfinite);
        let mut stale_support = trace.clone();
        stale_support.sampling_support.top_k = 16;
        reject(stale_support);
        let mut shifted = trace.clone();
        shifted.action_mask[3] = 1;
        reject(shifted);
        output.usage.generated_tokens -= 1;
        assert!(verify_sample(&req, &output, &trace, &ids).is_err());
    }

    #[test]
    #[ignore = "requires the publisher-pinned Tekken file via DW_NANO_TEKKEN"]
    fn broker_binds_parallel_same_name_calls_and_results_to_source_images() {
        let path = std::env::var_os("DW_NANO_TEKKEN").unwrap();
        let tokenizer = Tekken::from_file(std::path::Path::new(&path)).unwrap();
        let lookup = |value| {
            ToolCall::new(
                "lookup",
                serde_json::Map::from_iter([("id".into(), serde_json::json!(value))]),
            )
        };
        let (first, second) = (lookup(1), lookup(2));
        let calls = [("first", &first), ("second", &second)];
        let result = |text: &str, value| {
            let mut msg = Message::text(Role::Tool, text);
            msg.content
                .push(Content::Image(ImageRef::new(1, 1, vec![value; 3]).unwrap()));
            msg
        };
        let (one, two) = (result("alpha", 7), result("beta", 21));
        let results = [("second", &two), ("first", &one)];
        let receipt = |id: &str| native::ToolReceiptRef {
            call_id: id.into(),
            tool_name: "lookup".into(),
            outcome: "returned".into(),
            receipt_digest: rollout_capture::sha256_digest_ref(id.as_bytes()),
        };
        let context = PolicyTraceContext {
            attempt_id: Some("sample-42".into()),
            tool_receipts: vec![receipt("first"), receipt("second")],
            ..Default::default()
        };
        let history = ToolHistory {
            context: &context,
            calls: &calls,
            results: &results,
        };
        let mut req = TextLlmRequest::new(
            vec![
                Message::user("look up both"),
                Message::assistant("").with_tool_calls(vec![first.clone(), second.clone()]),
                two.clone(),
                one.clone(),
            ],
            32,
        );
        req.policy_trace_context = Some(context.clone());
        let rendered = replay_prompt(&req, &tokenizer, Some(&history)).unwrap();
        assert_eq!(
            rendered
                .images
                .iter()
                .map(|s| s.source_index)
                .collect::<Vec<_>>(),
            [1, 0]
        );
        let expected = nemochonk::chat::render_with_call_ids(
            &tokenizer,
            &req,
            &["first", "second"],
            &["second", "first"],
        )
        .unwrap();
        assert_eq!(rendered.ids, expected.ids);
        let evidence = nemochonk::image_inputs(&rendered, &req.messages)
            .unwrap()
            .iter()
            .zip(&rendered.images)
            .map(|(input, span)| {
                ImageWitness::observe(span.source_index, input, &input.prepare().unwrap()).unwrap()
            })
            .collect::<Vec<_>>();
        verify_media(&req, &rendered, &evidence).unwrap();
        assert_eq!(
            evidence[0].rgb_sha256,
            devworks_core::fingerprint::sha256_hex(&[7; 3])
        );
        let mut wrong_index = evidence.clone();
        wrong_index[0].source_index = 0;
        assert!(verify_media(&req, &rendered, &wrong_index).is_err());
        let reject = |request: &TextLlmRequest| {
            assert!(replay_prompt(request, &tokenizer, Some(&history)).is_err())
        };
        assert!(replay_prompt(&req, &tokenizer, None).is_err());
        let mut swapped = req.clone();
        swapped.messages[1].tool_calls.swap(0, 1);
        reject(&swapped);
        let mut forged = req.clone();
        forged.messages.swap(2, 3);
        reject(&forged);
        let mut changed = req.clone();
        changed.messages[2].content[0] = Content::text("replaced");
        reject(&changed);
        let mut stale = req.clone();
        stale.policy_trace_context.as_mut().unwrap().attempt_id = Some("sample-41".into());
        reject(&stale);
        let mut stale = req.clone();
        stale
            .policy_trace_context
            .as_mut()
            .unwrap()
            .tool_receipts
            .swap(0, 1);
        reject(&stale);
        let mut stale = req.clone();
        stale.policy_trace_context.as_mut().unwrap().tool_receipts[0] = receipt("earlier");
        reject(&stale);
        let mut stale = req.clone();
        stale.policy_trace_context.as_mut().unwrap().tool_receipts[0].receipt_digest =
            receipt("stale").receipt_digest;
        reject(&stale);
        let forged = [("second", &first), ("first", &second)];
        assert!(
            replay_prompt(
                &req,
                &tokenizer,
                Some(&ToolHistory {
                    calls: &forged,
                    ..history
                })
            )
            .is_err()
        );
    }

    #[test]
    fn ordered_rgb_witness_binds_source_span_and_native_processing() {
        let first = ImageRef::new(31, 15, (0..31 * 15 * 3).map(|i| i as u8).collect()).unwrap();
        let second = ImageRef::new(31, 15, vec![0; 31 * 15 * 3]).unwrap();
        let mut msg = Message::user("compare");
        let mut prompt = Prompt {
            ids: vec![1, 3],
            images: vec![],
        };
        for (index, image) in [first, second].into_iter().enumerate() {
            let prepared = vision::prepare_image(&image.pixels, 31, 15).unwrap();
            let start = prompt.ids.len();
            prompt.ids.extend(prepared.geometry.token_ids());
            let span = ImageSpan {
                start,
                end: prompt.ids.len(),
                source_index: index,
            };
            prompt.images.push(span);
            msg.content.push(Content::Image(image));
        }
        prompt.ids.push(4);
        let mut req = TextLlmRequest::new(vec![msg], 32);
        let mut evidence = nemochonk::image_inputs(&prompt, &req.messages)
            .unwrap()
            .iter()
            .zip(&prompt.images)
            .map(|(input, span)| {
                ImageWitness::observe(span.source_index, input, &input.prepare().unwrap()).unwrap()
            })
            .collect::<Vec<_>>();
        // Mistral Common / OpenCV fixture for the 31x15 RGB ramp.
        assert_eq!(
            evidence[0].chw_sha256,
            "9785d2c0d2b4074876f73d5c778875b179395529bb57985fa09c1dc83239ac67"
        );
        verify_media(&req, &prompt, &evidence).unwrap();
        assert!(verify_media(&req, &prompt, &evidence[..1]).is_err());
        evidence.reverse();
        assert!(verify_media(&req, &prompt, &evidence).is_err());
        evidence.reverse();
        req.messages[0].content.swap(1, 2);
        assert!(verify_media(&req, &prompt, &evidence).is_err());
        req.messages[0].content.swap(1, 2);
        prompt.ids[2] = 12;
        assert!(verify_media(&req, &prompt, &evidence).is_err());
        prompt.ids[2] = 10;
        evidence[0].chw_sha256 = evidence[1].chw_sha256.clone();
        assert!(verify_media(&req, &prompt, &evidence).is_err());
    }
}
