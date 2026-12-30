//! Serving-boundary sampler observation types and TRL-owned vLLM bridge decoder (DW-475).
//!
//! Pure protocol contract (no service/storage/network dependencies): parses exact sampler-side
//! token IDs, processed log-probabilities, sampling support, behavior-policy version, and finish
//! reason from TRL-owned vLLM OpenAI-compatible `/v1/chat/completions` aggregate JSON or SSE
//! chunk streams (`return_token_ids=true`, `logprobs=true`).
//!
//! Fails closed whenever sampler telemetry is partially present, malformed, non-finite, positive,
//! inconsistent across chunks, or associated with a non-completed/truncated attempt.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Sampling distribution support class required for exact importance-sampling / KL / RL loss
/// computation in `devworks.rollout_interchange.v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SamplingSupportKind {
    FullSoftmax,
    TopKTopPFiltered,
    Greedy,
    Constrained,
}

impl SamplingSupportKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FullSoftmax => "full_softmax",
            Self::TopKTopPFiltered => "top_k_top_p_filtered",
            Self::Greedy => "greedy",
            Self::Constrained => "constrained",
        }
    }
}

/// Exact sampler support metadata required by policy-gradient / off-policy losses.
///
/// Field names match `devworks.rollout_interchange.v1` / `core-llm::training::interchange`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplingSupport {
    pub support_kind: SamplingSupportKind,
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: usize,
    pub presence_penalty: f32,
    pub presence_penalty_generated_only: bool,
    pub repetition_penalty: f32,
    pub repetition_context: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub constraint_digest: Option<String>,
}

impl SamplingSupport {
    /// The native provider derives the support kind from the actual filters.
    /// Reject inconsistent labels even when the individual numbers are valid.
    pub fn validate_native(&self) -> Result<(), SamplerDecodeError> {
        self.validate()?;
        let expected = if self.constraint_digest.is_some() {
            SamplingSupportKind::Constrained
        } else if self.temperature == 0.0 {
            SamplingSupportKind::Greedy
        } else if self.top_k > 0 || self.top_p < 1.0 {
            SamplingSupportKind::TopKTopPFiltered
        } else {
            SamplingSupportKind::FullSoftmax
        };
        if self.support_kind != expected {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "native support differs from applied filters".into(),
            ));
        }
        Ok(())
    }

    /// Validate numerical domains and constraint binding invariants.
    pub fn validate(&self) -> Result<(), SamplerDecodeError> {
        if !self.temperature.is_finite() || self.temperature < 0.0 {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "temperature must be finite and >= 0.0".into(),
            ));
        }
        if self.support_kind == SamplingSupportKind::Greedy && self.temperature != 0.0 {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "greedy sampling support requires temperature == 0.0".into(),
            ));
        }
        if matches!(
            self.support_kind,
            SamplingSupportKind::FullSoftmax | SamplingSupportKind::TopKTopPFiltered
        ) && self.temperature <= 0.0
        {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "stochastic sampling support requires temperature > 0.0".into(),
            ));
        }
        if !self.top_p.is_finite() || self.top_p <= 0.0 || self.top_p > 1.0 {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "top_p must be finite and in (0.0, 1.0]".into(),
            ));
        }
        if !self.presence_penalty.is_finite() {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "presence_penalty must be finite".into(),
            ));
        }
        if !self.repetition_penalty.is_finite() || self.repetition_penalty <= 0.0 {
            return Err(SamplerDecodeError::InvalidSamplingSupport(
                "repetition_penalty must be finite and > 0.0".into(),
            ));
        }
        match (&self.support_kind, &self.constraint_digest) {
            (SamplingSupportKind::Constrained, None) => {
                return Err(SamplerDecodeError::InvalidSamplingSupport(
                    "constrained sampling support requires constraint_digest".into(),
                ));
            }
            (_, Some(digest)) if !is_valid_digest_ref(digest) => {
                return Err(SamplerDecodeError::InvalidSamplingSupport(
                    "constraint_digest must be a 64-char lowercase sha256 hex or sha256:<hex>"
                        .into(),
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Normalized turn finish reason in `devworks.rollout_interchange.v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RolloutFinishReason {
    Stop,
    Length,
    Cancelled,
    ContentFilter,
}

impl RolloutFinishReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::Cancelled => "cancelled",
            Self::ContentFilter => "content_filter",
        }
    }
}

/// Pure attempt terminal classification passed from the serving transport to the sampler decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SamplerAttemptOutcome {
    Completed,
    ToolCallsReady,
    Incomplete,
    Cancelled,
    Failed,
    UnknownTail,
}

/// Validated sampler-side turn observation captured at the serving boundary.
#[derive(Clone, Debug, PartialEq)]
pub struct SamplerTurnObservation {
    /// Optional digest of the complete immutable policy identity attested by the serving backend.
    pub policy_identity_sha256: Option<String>,
    pub policy_version: String,
    pub prompt_token_ids: Vec<u32>,
    pub sampled_token_ids: Vec<u32>,
    pub processed_logprobs: Vec<f32>,
    pub sampling_support: SamplingSupport,
    pub finish_reason: RolloutFinishReason,
    pub raw_finish_reason: String,
}

/// Frame payload flowing from `OwnedInferenceSource` through `AttemptHost` to `OwnedInferenceSink`.
#[derive(Clone, Debug, PartialEq)]
pub enum SamplerTurnCapture {
    Complete(SamplerTurnObservation),
    Rejected { reason: String },
}

/// Failure modes for TRL/vLLM sampler bridge decoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SamplerDecodeError {
    MissingPromptTokenIds,
    EmptyPromptTokenIds,
    ConflictingPromptTokenIds,
    MissingSampledTokenIds,
    EmptySampledTokenIds,
    MissingProcessedLogprobs,
    LogprobLengthMismatch {
        sampled_len: usize,
        logprobs_len: usize,
    },
    TokenIdMismatch {
        index: usize,
        sampled_id: u32,
        logprob_token_id: u32,
    },
    InvalidLogprob {
        index: usize,
        reason: String,
    },
    MissingPolicyVersion,
    ConflictingPolicyVersion,
    MissingSamplingSupport,
    ConflictingSamplingSupport,
    InvalidSamplingSupport(String),
    MissingFinishReason,
    UnsupportedFinishReason(String),
    NonTerminalAttempt(String),
    MalformedField(String),
}

impl fmt::Display for SamplerDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPromptTokenIds => write!(f, "sampler response missing prompt_token_ids"),
            Self::EmptyPromptTokenIds => write!(f, "sampler response prompt_token_ids is empty"),
            Self::ConflictingPromptTokenIds => {
                write!(f, "sampler response prompt_token_ids changed across chunks")
            }
            Self::MissingSampledTokenIds => write!(f, "sampler response missing sampled token_ids"),
            Self::EmptySampledTokenIds => write!(f, "sampler response sampled token_ids is empty"),
            Self::MissingProcessedLogprobs => {
                write!(f, "sampler response missing processed_logprobs")
            }
            Self::LogprobLengthMismatch {
                sampled_len,
                logprobs_len,
            } => write!(
                f,
                "sampled_token_ids length ({sampled_len}) != processed_logprobs length ({logprobs_len})"
            ),
            Self::TokenIdMismatch {
                index,
                sampled_id,
                logprob_token_id,
            } => write!(
                f,
                "logprob token_id ({logprob_token_id}) != sampled_token_ids[{index}] ({sampled_id})"
            ),
            Self::InvalidLogprob { index, reason } => {
                write!(f, "invalid processed_logprobs[{index}]: {reason}")
            }
            Self::MissingPolicyVersion => write!(f, "sampler response missing policy_version"),
            Self::ConflictingPolicyVersion => {
                write!(f, "sampler response policy_version changed mid-turn")
            }
            Self::MissingSamplingSupport => {
                write!(f, "sampler response missing sampling_support")
            }
            Self::ConflictingSamplingSupport => {
                write!(f, "sampler response sampling_support changed mid-turn")
            }
            Self::InvalidSamplingSupport(msg) => write!(f, "invalid sampling_support: {msg}"),
            Self::MissingFinishReason => write!(f, "sampler response missing finish_reason"),
            Self::UnsupportedFinishReason(r) => {
                write!(f, "unsupported or non-trainable sampler finish_reason: {r}")
            }
            Self::NonTerminalAttempt(msg) => write!(f, "partial or non-completed attempt: {msg}"),
            Self::MalformedField(msg) => write!(f, "malformed sampler field: {msg}"),
        }
    }
}

impl std::error::Error for SamplerDecodeError {}

/// Check whether a string is 64 lowercase ASCII hex characters.
pub fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Check whether a string is either `<64-lowercase-hex>` or `sha256:<64-lowercase-hex>`.
pub fn is_valid_digest_ref(s: &str) -> bool {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    is_valid_sha256_hex(hex)
}

/// Stateful decoder for TRL-owned vLLM OpenAI-compatible `/v1/chat/completions` responses
/// (both aggregate JSON bodies and streaming SSE chunk sequences).
///
/// Ordinary non-sampler providers that omit sampler telemetry fields leave `observed_any() == false`
/// and emit `None` on finish, preserving zero overhead and complete backwards compatibility.
#[derive(Clone, Debug, Default)]
pub struct SamplerBridgeDecoder {
    observed_any: bool,
    prompt_token_ids: Option<Vec<u32>>,
    sampled_token_ids: Vec<u32>,
    saw_sampled_tokens: bool,
    processed_logprobs: Vec<f32>,
    saw_logprobs: bool,
    policy_version: Option<String>,
    policy_identity_sha256: Option<String>,
    sampling_support: Option<SamplingSupport>,
    finish_reason: Option<(RolloutFinishReason, String)>,
    error: Option<SamplerDecodeError>,
}

impl SamplerBridgeDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// True if any TRL/vLLM sampler telemetry field has been observed on this attempt.
    pub fn observed_any(&self) -> bool {
        self.observed_any
    }

    /// Observe one decoded `chat_completion` JSON object (either a full aggregate body or one
    /// streaming SSE chunk).
    pub fn observe_chat_completion(&mut self, value: &Value) {
        if self.error.is_some() {
            return;
        }
        let sampler_obj = value.get("vllm_sampler").filter(|v| !v.is_null());
        let choice0 = value
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| {
                choices
                    .iter()
                    .find(|c| c.get("index").and_then(Value::as_u64) == Some(0))
            });

        let has_prompt_ids = value.get("prompt_token_ids").is_some_and(|v| !v.is_null())
            || sampler_obj
                .and_then(|o| o.get("prompt_token_ids"))
                .is_some_and(|v| !v.is_null());
        let has_support = value.get("sampling_support").is_some_and(|v| !v.is_null())
            || sampler_obj
                .and_then(|o| o.get("sampling_support"))
                .is_some_and(|v| !v.is_null());
        let has_policy = value.get("policy_version").is_some_and(|v| !v.is_null())
            || sampler_obj
                .and_then(|o| o.get("policy_version"))
                .is_some_and(|v| !v.is_null());
        let has_choice_tokens = choice0
            .and_then(|c| c.get("token_ids"))
            .is_some_and(|v| !v.is_null());
        let has_choice_proc_lp = choice0
            .and_then(|c| c.get("processed_logprobs"))
            .is_some_and(|v| !v.is_null());
        let has_choice_logprobs = choice0
            .and_then(|c| c.get("logprobs"))
            .and_then(|lp| lp.get("content"))
            .is_some_and(|v| !v.is_null());

        let has_sampler_fields = has_prompt_ids
            || has_support
            || has_policy
            || has_choice_tokens
            || has_choice_proc_lp
            || has_choice_logprobs
            || sampler_obj.is_some();

        if !self.observed_any && !has_sampler_fields {
            return;
        }
        if has_sampler_fields {
            self.observed_any = true;
        }

        // 1. prompt_token_ids (top-level vLLM return_token_ids=true, or inside vllm_sampler)
        if let Some(raw_prompt_ids) = value
            .get("prompt_token_ids")
            .filter(|v| !v.is_null())
            .or_else(|| {
                sampler_obj
                    .and_then(|o| o.get("prompt_token_ids"))
                    .filter(|v| !v.is_null())
            })
        {
            match parse_u32_array(raw_prompt_ids, "prompt_token_ids") {
                Ok(ids) => {
                    if ids.is_empty() {
                        self.error = Some(SamplerDecodeError::EmptyPromptTokenIds);
                        return;
                    }
                    if let Some(existing) = &self.prompt_token_ids {
                        if existing != &ids {
                            self.error = Some(SamplerDecodeError::ConflictingPromptTokenIds);
                            return;
                        }
                    } else {
                        self.prompt_token_ids = Some(ids);
                    }
                }
                Err(err) => {
                    self.error = Some(err);
                    return;
                }
            }
        }

        // 2. policy_version (explicit field, vllm_sampler.policy_version, or fallback to model)
        if let Some(raw_policy) = sampler_obj
            .and_then(|o| o.get("policy_version"))
            .filter(|v| !v.is_null())
            .or_else(|| value.get("policy_version").filter(|v| !v.is_null()))
        {
            match raw_policy.as_str().map(str::trim) {
                Some(policy) if !policy.is_empty() => {
                    if let Some(existing) = &self.policy_version {
                        if existing != policy {
                            self.error = Some(SamplerDecodeError::ConflictingPolicyVersion);
                            return;
                        }
                    } else {
                        self.policy_version = Some(policy.to_owned());
                    }
                }
                _ => {
                    self.error = Some(SamplerDecodeError::MalformedField(
                        "policy_version must be a non-empty string".into(),
                    ));
                    return;
                }
            }
        }

        if let Some(value) = sampler_obj.and_then(|o| o.get("policy_identity_sha256")) {
            let Some(digest) = value.as_str().filter(|s| {
                s.strip_prefix("sha256:").is_some_and(|hex| {
                    hex.len() == 64
                        && hex
                            .bytes()
                            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
                })
            }) else {
                self.error = Some(SamplerDecodeError::MalformedField(
                    "invalid policy_identity_sha256".into(),
                ));
                return;
            };
            if self
                .policy_identity_sha256
                .as_deref()
                .is_some_and(|prior| prior != digest)
            {
                self.error = Some(SamplerDecodeError::ConflictingPolicyVersion);
                return;
            }
            self.policy_identity_sha256 = Some(digest.into());
        }

        // 3. sampling_support
        if let Some(raw_support) = sampler_obj
            .and_then(|o| o.get("sampling_support"))
            .filter(|v| !v.is_null())
            .or_else(|| value.get("sampling_support").filter(|v| !v.is_null()))
        {
            match serde_json::from_value::<SamplingSupport>(raw_support.clone()) {
                Ok(support) => {
                    if let Err(err) = support.validate() {
                        self.error = Some(err);
                        return;
                    }
                    if let Some(existing) = &self.sampling_support {
                        if existing != &support {
                            self.error = Some(SamplerDecodeError::ConflictingSamplingSupport);
                            return;
                        }
                    } else {
                        self.sampling_support = Some(support);
                    }
                }
                Err(err) => {
                    self.error = Some(SamplerDecodeError::InvalidSamplingSupport(err.to_string()));
                    return;
                }
            }
        }

        // 4. Choice[0] sampled token_ids, processed_logprobs (or logprobs.content), finish_reason
        if let Some(choice) = choice0 {
            let mut chunk_token_ids: Option<Vec<u32>> = None;

            if let Some(raw_tokens) = choice.get("token_ids").filter(|v| !v.is_null()) {
                match parse_u32_array(raw_tokens, "choices[0].token_ids") {
                    Ok(ids) => {
                        self.saw_sampled_tokens = true;
                        self.sampled_token_ids.extend_from_slice(&ids);
                        chunk_token_ids = Some(ids);
                    }
                    Err(err) => {
                        self.error = Some(err);
                        return;
                    }
                }
            }

            if let Some(raw_proc_lp) = choice.get("processed_logprobs").filter(|v| !v.is_null()) {
                match parse_logprob_array(raw_proc_lp, self.processed_logprobs.len()) {
                    Ok(lps) => {
                        if let Some(ids) = &chunk_token_ids
                            && lps.len() != ids.len()
                        {
                            self.error = Some(SamplerDecodeError::LogprobLengthMismatch {
                                sampled_len: ids.len(),
                                logprobs_len: lps.len(),
                            });
                            return;
                        }
                        self.saw_logprobs = true;
                        self.processed_logprobs.extend_from_slice(&lps);
                    }
                    Err(err) => {
                        self.error = Some(err);
                        return;
                    }
                }
            } else if let Some(content) = choice
                .get("logprobs")
                .and_then(|lp| lp.get("content"))
                .filter(|v| !v.is_null())
            {
                let Some(items) = content.as_array() else {
                    self.error = Some(SamplerDecodeError::MalformedField(
                        "choices[0].logprobs.content must be an array".into(),
                    ));
                    return;
                };
                if let Some(ids) = &chunk_token_ids
                    && items.len() != ids.len()
                {
                    self.error = Some(SamplerDecodeError::LogprobLengthMismatch {
                        sampled_len: ids.len(),
                        logprobs_len: items.len(),
                    });
                    return;
                }
                self.saw_logprobs = true;
                for item in items {
                    let lp_index = self.processed_logprobs.len();
                    let Some(raw_lp) = item.get("logprob") else {
                        self.error = Some(SamplerDecodeError::InvalidLogprob {
                            index: lp_index,
                            reason: "missing logprob field".into(),
                        });
                        return;
                    };
                    let lp = match parse_single_logprob(raw_lp, lp_index) {
                        Ok(lp) => lp,
                        Err(err) => {
                            self.error = Some(err);
                            return;
                        }
                    };
                    if let Some(raw_tid) = item.get("token_id").filter(|v| !v.is_null()) {
                        let Some(tid_u64) = raw_tid.as_u64() else {
                            self.error = Some(SamplerDecodeError::MalformedField(
                                "logprobs.content[].token_id must be u32".into(),
                            ));
                            return;
                        };
                        let Ok(tid) = u32::try_from(tid_u64) else {
                            self.error = Some(SamplerDecodeError::MalformedField(
                                "logprobs.content[].token_id overflows u32".into(),
                            ));
                            return;
                        };
                        match self.sampled_token_ids.get(lp_index) {
                            Some(&sampled_id) => {
                                if sampled_id != tid {
                                    self.error = Some(SamplerDecodeError::TokenIdMismatch {
                                        index: lp_index,
                                        sampled_id,
                                        logprob_token_id: tid,
                                    });
                                    return;
                                }
                            }
                            None if chunk_token_ids.is_some() => {
                                self.error = Some(SamplerDecodeError::LogprobLengthMismatch {
                                    sampled_len: self.sampled_token_ids.len(),
                                    logprobs_len: lp_index + 1,
                                });
                                return;
                            }
                            None => {
                                self.saw_sampled_tokens = true;
                                self.sampled_token_ids.push(tid);
                            }
                        }
                    }
                    self.processed_logprobs.push(lp);
                }
            }

            if let Some(raw_reason) = choice.get("finish_reason").and_then(Value::as_str) {
                if let Some((_, existing_raw)) = &self.finish_reason
                    && existing_raw != raw_reason
                {
                    self.error = Some(SamplerDecodeError::MalformedField(format!(
                        "conflicting finish_reason across chunks: {existing_raw} vs {raw_reason}"
                    )));
                    return;
                }
                let normalized = match raw_reason {
                    "stop" | "tool_calls" => RolloutFinishReason::Stop,
                    "length" => RolloutFinishReason::Length,
                    "cancelled" => RolloutFinishReason::Cancelled,
                    "content_filter" => RolloutFinishReason::ContentFilter,
                    other => {
                        self.error = Some(SamplerDecodeError::UnsupportedFinishReason(
                            other.to_owned(),
                        ));
                        return;
                    }
                };
                self.finish_reason = Some((normalized, raw_reason.to_owned()));
            }
        }
    }

    /// Finalize sampler capture for this attempt, returning `None` when no sampler telemetry was
    /// present (ordinary non-sampler provider) or `Some(SamplerTurnCapture)` with fail-closed
    /// validation when sampler telemetry was observed.
    pub fn finish(&mut self, attempt_outcome: SamplerAttemptOutcome) -> Option<SamplerTurnCapture> {
        if !self.observed_any {
            return None;
        }
        match self.validate_complete(attempt_outcome) {
            Ok(obs) => Some(SamplerTurnCapture::Complete(obs)),
            Err(err) => Some(SamplerTurnCapture::Rejected {
                reason: err.to_string(),
            }),
        }
    }

    fn validate_complete(
        &self,
        attempt_outcome: SamplerAttemptOutcome,
    ) -> Result<SamplerTurnObservation, SamplerDecodeError> {
        if let Some(err) = &self.error {
            return Err(err.clone());
        }
        if !matches!(
            attempt_outcome,
            SamplerAttemptOutcome::Completed | SamplerAttemptOutcome::ToolCallsReady
        ) {
            return Err(SamplerDecodeError::NonTerminalAttempt(format!(
                "{attempt_outcome:?}"
            )));
        }
        let policy_version = self
            .policy_version
            .clone()
            .ok_or(SamplerDecodeError::MissingPolicyVersion)?;
        let prompt_token_ids = self
            .prompt_token_ids
            .clone()
            .ok_or(SamplerDecodeError::MissingPromptTokenIds)?;
        if prompt_token_ids.is_empty() {
            return Err(SamplerDecodeError::EmptyPromptTokenIds);
        }
        if !self.saw_sampled_tokens {
            return Err(SamplerDecodeError::MissingSampledTokenIds);
        }
        if self.sampled_token_ids.is_empty() {
            return Err(SamplerDecodeError::EmptySampledTokenIds);
        }
        if !self.saw_logprobs {
            return Err(SamplerDecodeError::MissingProcessedLogprobs);
        }
        if self.sampled_token_ids.len() != self.processed_logprobs.len() {
            return Err(SamplerDecodeError::LogprobLengthMismatch {
                sampled_len: self.sampled_token_ids.len(),
                logprobs_len: self.processed_logprobs.len(),
            });
        }
        for (index, &lp) in self.processed_logprobs.iter().enumerate() {
            if !lp.is_finite() || lp > 0.0 {
                return Err(SamplerDecodeError::InvalidLogprob {
                    index,
                    reason: format!("logprob {lp} must be finite and <= 0.0"),
                });
            }
        }
        let sampling_support = self
            .sampling_support
            .clone()
            .ok_or(SamplerDecodeError::MissingSamplingSupport)?;
        sampling_support.validate()?;

        let (finish_reason, raw_finish_reason) = self
            .finish_reason
            .clone()
            .ok_or(SamplerDecodeError::MissingFinishReason)?;
        if finish_reason != RolloutFinishReason::Stop {
            return Err(SamplerDecodeError::UnsupportedFinishReason(
                raw_finish_reason,
            ));
        }
        if attempt_outcome == SamplerAttemptOutcome::ToolCallsReady
            && raw_finish_reason != "tool_calls"
        {
            return Err(SamplerDecodeError::UnsupportedFinishReason(format!(
                "tool calls ready requires raw finish_reason=tool_calls, got {raw_finish_reason}"
            )));
        }

        Ok(SamplerTurnObservation {
            policy_identity_sha256: self.policy_identity_sha256.clone(),
            policy_version,
            prompt_token_ids,
            sampled_token_ids: self.sampled_token_ids.clone(),
            processed_logprobs: self.processed_logprobs.clone(),
            sampling_support,
            finish_reason,
            raw_finish_reason,
        })
    }
}

fn parse_u32_array(value: &Value, field: &str) -> Result<Vec<u32>, SamplerDecodeError> {
    let Some(items) = value.as_array() else {
        return Err(SamplerDecodeError::MalformedField(format!(
            "{field} must be an array"
        )));
    };
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(n) = item.as_u64() else {
            return Err(SamplerDecodeError::MalformedField(format!(
                "{field}[{idx}] must be an unsigned integer"
            )));
        };
        let id = u32::try_from(n).map_err(|_| {
            SamplerDecodeError::MalformedField(format!("{field}[{idx}] overflows u32"))
        })?;
        out.push(id);
    }
    Ok(out)
}

fn parse_logprob_array(value: &Value, start_index: usize) -> Result<Vec<f32>, SamplerDecodeError> {
    let Some(items) = value.as_array() else {
        return Err(SamplerDecodeError::MalformedField(
            "processed_logprobs must be an array".into(),
        ));
    };
    let mut out = Vec::with_capacity(items.len());
    for (offset, item) in items.iter().enumerate() {
        out.push(parse_single_logprob(item, start_index + offset)?);
    }
    Ok(out)
}

fn parse_single_logprob(value: &Value, index: usize) -> Result<f32, SamplerDecodeError> {
    let Some(v) = value.as_f64() else {
        return Err(SamplerDecodeError::InvalidLogprob {
            index,
            reason: "logprob must be a finite JSON number".into(),
        });
    };
    let lp = v as f32;
    if !lp.is_finite() || lp > 0.0 {
        return Err(SamplerDecodeError::InvalidLogprob {
            index,
            reason: format!("logprob {v} must be finite and <= 0.0"),
        });
    }
    Ok(lp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_support() -> SamplingSupport {
        SamplingSupport {
            support_kind: SamplingSupportKind::TopKTopPFiltered,
            temperature: 0.7,
            top_p: 0.95,
            top_k: 40,
            presence_penalty: 0.0,
            presence_penalty_generated_only: true,
            repetition_penalty: 1.0,
            repetition_context: 64,
            constraint_digest: None,
        }
    }

    #[test]
    fn native_support_must_reflect_the_observed_filters() {
        let mut observed = sample_support();
        observed.validate_native().unwrap();
        observed.support_kind = SamplingSupportKind::FullSoftmax;
        assert!(observed.validate_native().is_err());
        observed.top_p = 1.;
        observed.top_k = 0;
        observed.validate_native().unwrap();
        observed.constraint_digest = Some(format!("sha256:{}", "a".repeat(64)));
        assert!(observed.validate_native().is_err());
    }

    #[test]
    fn non_sampler_chat_completion_emits_none() {
        let mut decoder = SamplerBridgeDecoder::new();
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-1",
            "model": "ordinary-model",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello"},
                "finish_reason": "stop"
            }]
        }));
        assert!(!decoder.observed_any());
        assert_eq!(decoder.finish(SamplerAttemptOutcome::Completed), None);
    }

    #[test]
    fn optimized_training_sampler_refuses_changes_to_served_policy_identity() {
        let mut decoder = SamplerBridgeDecoder::new();
        decoder.observe_chat_completion(&json!({"vllm_sampler":{"policy_identity_sha256":format!("sha256:{}", "a".repeat(64))}}));
        decoder.observe_chat_completion(&json!({"vllm_sampler":{"policy_identity_sha256":format!("sha256:{}", "b".repeat(64))}}));
        assert!(matches!(
            decoder.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));
    }

    #[test]
    fn aggregate_trl_vllm_response_decodes_exact_ids_and_processed_logprobs() {
        let mut decoder = SamplerBridgeDecoder::new();
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-trl-1",
            "model": "Qwen/Qwen4-35B-A3B",
            "policy_version": "qwen4-policy-v1",
            "prompt_token_ids": [1, 2, 3, 4],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "done"},
                "token_ids": [10, 11],
                "processed_logprobs": [-0.25, -0.5],
                "finish_reason": "stop"
            }]
        }));
        let capture = decoder
            .finish(SamplerAttemptOutcome::Completed)
            .expect("sampler observation");
        let SamplerTurnCapture::Complete(obs) = capture else {
            panic!("expected complete observation, got {capture:?}");
        };
        assert_eq!(obs.policy_version, "qwen4-policy-v1");
        assert_eq!(obs.prompt_token_ids, vec![1, 2, 3, 4]);
        assert_eq!(obs.sampled_token_ids, vec![10, 11]);
        assert_eq!(obs.processed_logprobs, vec![-0.25, -0.5]);
        assert_eq!(obs.finish_reason, RolloutFinishReason::Stop);
        assert_eq!(obs.raw_finish_reason, "stop");
    }

    #[test]
    fn streaming_trl_vllm_chunks_accumulate_and_reject_corrupt_logprobs() {
        let mut decoder = SamplerBridgeDecoder::new();
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-stream-1",
            "vllm_sampler": {
                "policy_version": "qwen38-policy-v1",
                "sampling_support": sample_support()
            },
            "prompt_token_ids": [100, 101],
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "a"},
                "token_ids": [201],
                "logprobs": {"content": [{"token": "a", "token_id": 201, "logprob": -0.125}]}
            }]
        }));
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-stream-1",
            "choices": [{
                "index": 0,
                "delta": {"content": "b"},
                "token_ids": [202],
                "logprobs": {"content": [{"token": "b", "token_id": 202, "logprob": -0.375}]},
                "finish_reason": "stop"
            }]
        }));
        let SamplerTurnCapture::Complete(obs) = decoder
            .finish(SamplerAttemptOutcome::Completed)
            .expect("capture")
        else {
            panic!("expected complete streaming observation");
        };
        assert_eq!(obs.sampled_token_ids, vec![201, 202]);
        assert_eq!(obs.processed_logprobs, vec![-0.125, -0.375]);

        // Positive logprob must fail closed.
        let mut bad = SamplerBridgeDecoder::new();
        bad.observe_chat_completion(&json!({
            "policy_version": "qwen38-policy-v1",
            "prompt_token_ids": [1, 2],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "x"},
                "token_ids": [3],
                "processed_logprobs": [0.05],
                "finish_reason": "stop"
            }]
        }));
        assert!(matches!(
            bad.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));
    }

    #[test]
    fn truncated_or_cancelled_or_missing_logprobs_are_rejected() {
        for (reason, outcome) in [
            ("length", SamplerAttemptOutcome::Incomplete),
            ("cancelled", SamplerAttemptOutcome::Cancelled),
            ("content_filter", SamplerAttemptOutcome::Failed),
            ("length", SamplerAttemptOutcome::Completed),
        ] {
            let mut decoder = SamplerBridgeDecoder::new();
            decoder.observe_chat_completion(&json!({
                "policy_version": "qwen4-policy-v1",
                "prompt_token_ids": [1, 2],
                "sampling_support": sample_support(),
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "partial"},
                    "token_ids": [3],
                    "processed_logprobs": [-0.5],
                    "finish_reason": reason
                }]
            }));
            assert!(
                matches!(
                    decoder.finish(outcome),
                    Some(SamplerTurnCapture::Rejected { .. })
                ),
                "must reject reason={reason} outcome={outcome:?}"
            );
        }

        // Missing logprobs must fail closed.
        let mut missing_lp = SamplerBridgeDecoder::new();
        missing_lp.observe_chat_completion(&json!({
            "policy_version": "qwen4-policy-v1",
            "prompt_token_ids": [1, 2],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "x"},
                "token_ids": [3],
                "finish_reason": "stop"
            }]
        }));
        assert!(matches!(
            missing_lp.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));
    }

    #[test]
    fn streaming_separate_terminal_finish_reason_chunk_and_conflicting_finish_reason() {
        let mut decoder = SamplerBridgeDecoder::new();
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-sep-term",
            "vllm_sampler": {
                "policy_version": "qwen38-policy-v1",
                "sampling_support": sample_support()
            },
            "prompt_token_ids": [10, 11],
            "choices": [{
                "index": 0,
                "delta": {"role": "assistant", "content": "ok"},
                "token_ids": [20, 21],
                "logprobs": {"content": [
                    {"token": "o", "token_id": 20, "logprob": -0.25},
                    {"token": "k", "token_id": 21, "logprob": -0.5}
                ]},
                "finish_reason": null
            }]
        }));
        // Separate terminal SSE chunk carrying ONLY finish_reason (no token/logprob arrays).
        decoder.observe_chat_completion(&json!({
            "id": "chatcmpl-sep-term",
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "stop"
            }]
        }));
        let SamplerTurnCapture::Complete(obs) = decoder
            .finish(SamplerAttemptOutcome::Completed)
            .expect("capture")
        else {
            panic!("expected complete capture after separate finish_reason-only chunk");
        };
        assert_eq!(obs.sampled_token_ids, vec![20, 21]);
        assert_eq!(obs.processed_logprobs, vec![-0.25, -0.5]);
        assert_eq!(obs.finish_reason, RolloutFinishReason::Stop);

        // Conflicting trailing finish_reason-only chunk MUST fail closed.
        let mut conflicting = SamplerBridgeDecoder::new();
        conflicting.observe_chat_completion(&json!({
            "policy_version": "qwen38-policy-v1",
            "prompt_token_ids": [10, 11],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "delta": {"content": "ok"},
                "token_ids": [20],
                "processed_logprobs": [-0.25],
                "finish_reason": "stop"
            }]
        }));
        conflicting.observe_chat_completion(&json!({
            "choices": [{
                "index": 0,
                "delta": {},
                "finish_reason": "length"
            }]
        }));
        assert!(matches!(
            conflicting.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));
    }

    #[test]
    fn stochastic_sampling_support_rejects_zero_temperature() {
        for kind in [
            SamplingSupportKind::FullSoftmax,
            SamplingSupportKind::TopKTopPFiltered,
        ] {
            let mut support = sample_support();
            support.support_kind = kind;
            support.temperature = 0.0;
            assert!(
                matches!(
                    support.validate(),
                    Err(SamplerDecodeError::InvalidSamplingSupport(_))
                ),
                "expected InvalidSamplingSupport for {kind:?} at temperature=0.0"
            );
        }

        // Greedy at temperature == 0.0 remains valid.
        let mut greedy = sample_support();
        greedy.support_kind = SamplingSupportKind::Greedy;
        greedy.temperature = 0.0;
        assert!(greedy.validate().is_ok());
    }

    #[test]
    fn rejects_mismatched_chunk_lengths_and_shifted_corrupted_token_ids() {
        // 1. Single chunk with mismatched token_ids vs logprobs.content lengths.
        let mut mismatched = SamplerBridgeDecoder::new();
        mismatched.observe_chat_completion(&json!({
            "policy_version": "qwen4-policy-v1",
            "prompt_token_ids": [1, 2],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "delta": {"content": "ab"},
                "token_ids": [10, 11],
                "logprobs": {"content": [{"token": "a", "token_id": 10, "logprob": -0.25}]},
                "finish_reason": "stop"
            }]
        }));
        assert!(matches!(
            mismatched.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));

        // 2. Shifted / corrupted token_id alignment across chunks: chunk 1 sends token_ids
        // without logprobs, chunk 2 sends token_ids + logprobs.content aligned only to chunk 2.
        let mut shifted = SamplerBridgeDecoder::new();
        shifted.observe_chat_completion(&json!({
            "policy_version": "qwen4-policy-v1",
            "prompt_token_ids": [1, 2],
            "sampling_support": sample_support(),
            "choices": [{
                "index": 0,
                "delta": {"content": "a"},
                "token_ids": [10]
            }]
        }));
        shifted.observe_chat_completion(&json!({
            "choices": [{
                "index": 0,
                "delta": {"content": "b"},
                "token_ids": [11],
                "logprobs": {"content": [{"token": "b", "token_id": 11, "logprob": -0.25}]},
                "finish_reason": "stop"
            }]
        }));
        assert!(matches!(
            shifted.finish(SamplerAttemptOutcome::Completed),
            Some(SamplerTurnCapture::Rejected { .. })
        ));
    }
}
