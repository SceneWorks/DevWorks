//! The native LLM bundle behind the embedded generation port.

use super::{
    catalog::{self, Backend, Constraint, Model, Snapshot},
    runtime,
    snapshots::{SnapshotError, SnapshotManager},
};
use devworks_core::{
    fingerprint::is_sha256_hex,
    ports::storage::{Cancellation, StorageError, Unavailable},
    protocol::{Id, records::EffortName},
    providers::{context::Thinking, effort::NativeEffort, local},
};
use runtime::core_llm as llm;
use std::sync::Arc;

pub struct Runtime {
    snapshots: Arc<SnapshotManager>,
}

impl Runtime {
    pub fn new(snapshots: Arc<SnapshotManager>) -> Self {
        Self { snapshots }
    }

    fn load_with_adapter(
        &self,
        identity: &str,
        adapter: Option<&local::AdapterLoadTarget>,
        cancellation: &Cancellation,
    ) -> Result<local::LoadedSnapshot, local::Fault> {
        let (flag, _registration) = cancellation_flag(cancellation);
        flag.check().map_err(runtime_fault)?;
        let snapshot = snapshot(identity)?;
        let resolved = self
            .snapshots
            .resolve(identity, cancellation)
            .map_err(snapshot_fault)?;
        if resolved.snapshot.identity != snapshot.identity
            || resolved.snapshot.backend != snapshot.backend
        {
            return Err(fault(
                "LocalSnapshotMismatch",
                "Resolved registration differs from the qualified snapshot.",
            ));
        }
        let root_path = resolved.path;
        flag.check().map_err(runtime_fault)?;
        let provider = match snapshot.backend {
            Backend::Mlx => "mlx-llama",
            Backend::Candle => {
                if std::env::var_os("CANDLE_LLM_DEVICE")
                    .is_some_and(|value| !value.eq_ignore_ascii_case("auto"))
                {
                    return Err(fault(
                        "LocalRuntimeUnavailable",
                        "The embedded Candle route requires CUDA.",
                    ));
                }
                "candle-llama"
            }
        };
        let root = root_path
            .to_str()
            .ok_or_else(|| fault("LocalSnapshotMismatch", "Snapshot path is not UTF-8."))?;
        let mut spec = llm::LoadSpec::dense(root).with_cancel(flag);
        if let Some(target) = adapter {
            let expected_config = snapshot.config_sha256().ok_or_else(|| {
                fault(
                    "LocalAdapterMismatch",
                    "Official snapshot catalog entry is missing config.json SHA-256.",
                )
            })?;
            if expected_config != target.expected_base_config_sha256 {
                return Err(fault(
                    "LocalAdapterMismatch",
                    "Qualified adapter base config SHA-256 differs from the official snapshot.",
                ));
            }
            if snapshot.publisher_source.repository != target.expected_base_model {
                return Err(fault(
                    "LocalAdapterMismatch",
                    "Qualified adapter base model repository differs from the official snapshot.",
                ));
            }
            let peft_dir = target.peft_dir.to_str().ok_or_else(|| {
                fault(
                    "LocalAdapterMismatch",
                    "Qualified adapter directory path is not UTF-8.",
                )
            })?;
            spec = spec.with_adapter_spec(
                llm::LlmAdapterSpec::from_source(peft_dir)
                    .with_expected_digest(target.expected_adapter_digest.clone())
                    .with_expected_base_model(target.expected_base_model.clone())
                    .with_expected_base_config_sha256(target.expected_base_config_sha256.clone()),
            );
        }
        let catalog =
            runtime::catalog().map_err(|err| fault("LocalRuntimeUnavailable", err.to_string()))?;
        let model = catalog
            .text()
            .load_textllm(provider, &spec)
            .map_err(|error| {
                snapshot_runtime_fault(&self.snapshots, identity, resolved.publication, error)
            })?;
        let native = model.descriptor();
        let caps = &native.capabilities;
        let expected = &snapshot.capabilities;
        let efforts = expected
            .efforts
            .iter()
            .map(|level| match level {
                EffortName::Low => Ok(llm::ReasoningEffort::Low),
                EffortName::Medium => Ok(llm::ReasoningEffort::Medium),
                EffortName::High => Ok(llm::ReasoningEffort::High),
                EffortName::XHigh => Ok(llm::ReasoningEffort::XHigh),
                _ => Err(fault(
                    "LocalSnapshotMismatch",
                    "Unknown official reasoning effort.",
                )),
            })
            .collect::<Result<Vec<_>, _>>()?;
        let constraints = expected
            .constraints
            .iter()
            .map(|kind| match kind {
                Constraint::Json => llm::ConstraintKind::Json,
                Constraint::JsonSchema => llm::ConstraintKind::JsonSchema,
            })
            .collect::<Vec<_>>();
        let conforms = native.backend == snapshot.backend.as_str()
            && caps.max_context_tokens as u64 == u64::from(expected.context_tokens)
            && caps.supports_system_prompt == expected.system_prompt
            && caps.supports_vision == expected.image_input
            && caps.supports_video == expected.video_input
            && caps.supports_audio == expected.audio_input
            && caps.supports_tools == expected.tools
            && caps.supports_thinking == expected.thinking
            && caps.supports_thinking == expected.thinking_can_be_disabled
            && caps.supports_reasoning_effort == !efforts.is_empty()
            && caps.supports_preserve_thinking == expected.preserve_thinking
            && equal_members(&caps.supported_constraints, &constraints)
            && equal_members(&caps.reasoning_efforts, &efforts)
            && (snapshot.model != Model::Qwen4
                || caps
                    .speculative
                    .iter()
                    .any(|entry| entry.proposer == llm::SpeculativeProposer::Mtp));
        if !conforms {
            if let Err(error) = model.synchronize_before_release() {
                std::mem::forget(model);
                return Err(fault("LocalSynchronizationFailed", error.to_string()));
            }
            return Err(fault(
                "LocalSnapshotMismatch",
                "Loaded capabilities differ from the registered snapshot.",
            ));
        }
        let adapter_matches = match adapter {
            Some(target) => {
                caps.supports_lora_adapter
                    && model
                        .adapter_identity()
                        .map(|loaded| loaded.adapter_digest.as_str())
                        == Some(target.expected_adapter_digest.as_str())
            }
            None => model.adapter_identity().is_none(),
        };
        if !adapter_matches {
            if let Err(error) = model.synchronize_before_release() {
                std::mem::forget(model);
                return Err(fault("LocalSynchronizationFailed", error.to_string()));
            }
            return Err(fault(
                "LocalAdapterMismatch",
                "Loaded adapter identity differs from the qualified adapter route.",
            ));
        }
        Ok(local::LoadedSnapshot {
            publication: resolved.publication,
            model: Box::new(Loaded {
                model,
                family: snapshot.model,
                snapshots: self.snapshots.clone(),
                identity: identity.to_owned(),
                publication: resolved.publication,
            }),
        })
    }
}

fn snapshot(id: &str) -> Result<&'static Snapshot, local::Fault> {
    let backend = Backend::for_current_target().ok_or_else(|| {
        fault(
            "LocalRuntimeUnavailable",
            "This target does not ship an embedded runtime.",
        )
    })?;
    if !is_sha256_hex(id) {
        return Err(fault("LocalSnapshotMismatch", "Invalid snapshot identity."));
    }
    catalog::official_snapshots(backend)
        .map_err(|err| fault("LocalSnapshotMismatch", err.to_string()))?
        .iter()
        .find(|snapshot| snapshot.identity.as_str() == id)
        .ok_or_else(|| {
            fault(
                "LocalSnapshotMissing",
                "No qualified snapshot has this identity.",
            )
        })
}

impl local::Runtime for Runtime {
    fn profile(&self, model_id: &Id) -> Result<local::Profile, StorageError> {
        let snapshot = snapshot(model_id.as_str()).map_err(|fault| {
            StorageError::unavailable(
                Unavailable::UnsupportedRuntime,
                format!("{}: {}", fault.code, fault.detail),
            )
        })?;
        let caps = &snapshot.capabilities;
        Ok(local::Profile {
            snapshot: snapshot.identity.as_str().into(),
            context_tokens: caps.context_tokens,
            efforts: caps
                .efforts
                .iter()
                .map(|effort| format!("{effort:?}"))
                .collect(),
            images: caps.image_input,
            tools: caps.tools,
            thinking: caps.thinking_can_be_disabled,
            structured_output: caps.constraints.contains(&Constraint::JsonSchema),
        })
    }

    fn device_key(&self) -> Option<&'static str> {
        Some(match self.snapshots.backend() {
            Backend::Mlx => "embedded Metal device",
            Backend::Candle => "embedded CUDA device",
        })
    }

    fn publication(&self, identity: &str) -> Result<u64, local::Fault> {
        self.snapshots
            .ready_publication(identity)
            .map_err(snapshot_fault)
    }

    fn load(
        &self,
        identity: &str,
        cancellation: &Cancellation,
    ) -> Result<local::LoadedSnapshot, local::Fault> {
        self.load_with_adapter(identity, None, cancellation)
    }

    fn load_adapted(
        &self,
        identity: &str,
        adapter: &local::AdapterLoadTarget,
        cancellation: &Cancellation,
    ) -> Result<local::LoadedSnapshot, local::Fault> {
        self.load_with_adapter(identity, Some(adapter), cancellation)
    }
}

fn equal_members<T: PartialEq>(left: &[T], right: &[T]) -> bool {
    left.len() == right.len() && right.iter().all(|entry| left.contains(entry))
}

struct Loaded {
    model: Box<dyn llm::TextLlm>,
    family: Model,
    snapshots: Arc<SnapshotManager>,
    identity: String,
    publication: u64,
}

impl local::Loaded for Loaded {
    fn generate(
        &self,
        request: &local::Request,
        cancellation: &Cancellation,
        event: &mut dyn FnMut(local::Delta),
    ) -> Result<local::Output, local::Fault> {
        let (flag, _registration) = cancellation_flag(cancellation);
        flag.check().map_err(runtime_fault)?;
        let mut native = materialize(request, flag)?;
        prepare_family_request(self.family, &mut native)?;
        self.model.validate(&native).map_err(runtime_fault)?;
        let (output, tool_completion) =
            generate_native(&*self.model, &native, &mut |observed| match observed {
                llm::StreamEvent::Token { channel, text, .. } if !text.is_empty() => {
                    event(match channel {
                        llm::Channel::Content => local::Delta::Text(text),
                        llm::Channel::Thinking => local::Delta::Reasoning(text),
                        // The registered Qwen models have no commentary channel.
                        // Keep commentary in the ordered native assistant history.
                        llm::Channel::Commentary => return,
                    })
                }
                llm::StreamEvent::Done { usage, .. } => event(local::Delta::Usage(local::Usage {
                    prompt_tokens: Some(usage.prompt_tokens),
                    generated_tokens: Some(usage.generated_tokens),
                    prefix_hit_tokens: None,
                })),
                _ => {}
            })
            .map_err(|error| {
                snapshot_runtime_fault(&self.snapshots, &self.identity, self.publication, error)
            })?;
        finish_generation(&native, output, tool_completion, event)
    }

    fn synchronize(&self) -> Result<(), local::Fault> {
        self.model
            .synchronize_before_release()
            .map_err(|error| fault("LocalSynchronizationFailed", error.to_string()))
    }
}

fn prepare_family_request(
    family: Model,
    request: &mut llm::TextLlmRequest,
) -> Result<(), local::Fault> {
    match family {
        Model::Qwen4 => request.speculative = Some(llm::Speculative::Auto),
        Model::Qwen38 => {
            // The publisher's template accepts exactly one leading system message.
            let leading = request
                .messages
                .iter()
                .take_while(|message| matches!(message.role, llm::Role::System))
                .count();
            if leading > 1 {
                if request.messages[..leading]
                    .iter()
                    .any(|message| message.thinking.is_some() || !message.tool_calls.is_empty())
                {
                    return Err(fault(
                        "LocalUnsupportedRequest",
                        "System instructions cannot carry reasoning or tool calls.",
                    ));
                }
                let remaining: Vec<_> = request.messages.drain(1..leading).collect();
                let system = &mut request.messages[0].content;
                for message in remaining {
                    system.push(llm::Content::Text("\n\n".into()));
                    system.extend(message.content);
                }
            }
        }
    }
    Ok(())
}

fn generate_native(
    model: &dyn llm::TextLlm,
    request: &llm::TextLlmRequest,
    event: &mut dyn FnMut(llm::StreamEvent),
) -> llm::Result<(llm::TextLlmOutput, Option<llm::ToolCallCompletion>)> {
    if request.tools.is_empty() {
        model.generate(request, event).map(|output| (output, None))
    } else {
        let strict = model.generate_with_strict_tool_completion(request, event)?;
        Ok((strict.output, Some(strict.tool_completion)))
    }
}

fn finish_generation(
    request: &llm::TextLlmRequest,
    output: llm::TextLlmOutput,
    tool_completion: Option<llm::ToolCallCompletion>,
    event: &mut dyn FnMut(local::Delta),
) -> Result<local::Output, local::Fault> {
    let usage = local::Usage {
        prompt_tokens: Some(output.usage.prompt_tokens),
        generated_tokens: Some(output.usage.generated_tokens),
        prefix_hit_tokens: output.decode.map(|decode| decode.prefix_hit_tokens),
    };
    // Rejecting the terminal output does not erase actual backend measurements.
    event(local::Delta::Usage(usage));
    if tool_completion == Some(llm::ToolCallCompletion::Incomplete)
        && output.finish_reason != Some(llm::FinishReason::Cancelled)
    {
        return Err(fault(
            "LocalIncompleteToolCall",
            "The embedded runtime reported an unfinished or malformed tool call.",
        ));
    }
    let finish = match output.finish_reason {
        Some(llm::FinishReason::Stop) => {
            if !output.tool_calls.is_empty()
                && (request.tools.is_empty()
                    || tool_completion != Some(llm::ToolCallCompletion::Complete))
            {
                return Err(fault(
                    "LocalUnverifiedToolCall",
                    "The embedded runtime returned a tool call without strict completion evidence.",
                ));
            }
            if let Some(llm::Constraint::JsonSchema(schema)) = &request.constraint
                && !schema.accepts(&output.text)
            {
                return Err(fault(
                    "LocalConstrainedOutputIncomplete",
                    "The completed answer is not a full document accepted by the output schema.",
                ));
            }
            local::Finish::Stop
        }
        Some(llm::FinishReason::Length) => local::Finish::Length,
        Some(llm::FinishReason::Cancelled) => local::Finish::Cancelled,
        Some(llm::FinishReason::ContentFilter) => local::Finish::Filtered,
        None => {
            return Err(fault(
                "LocalGenerationFailed",
                "The runtime returned no terminal state.",
            ));
        }
    };
    let tools = if matches!(finish, local::Finish::Stop) {
        output
            .tool_calls
            .into_iter()
            .map(|call| local::ToolCall {
                name: call.name,
                arguments: call.arguments,
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(local::Output {
        finish,
        tools,
        reasoning: output.thinking,
        usage,
    })
}

fn cancellation_flag(
    cancellation: &Cancellation,
) -> (
    llm::CancelFlag,
    devworks_core::ports::storage::CancellationRegistration,
) {
    let flag = llm::CancelFlag::new();
    let registration = cancellation.on_cancel({
        let flag = flag.clone();
        move || flag.cancel()
    });
    (flag, registration)
}

fn materialize(
    request: &local::Request,
    cancel: llm::CancelFlag,
) -> Result<llm::TextLlmRequest, local::Fault> {
    if request.schema.is_some()
        && request
            .parameters
            .stop
            .as_ref()
            .is_some_and(|stops| !stops.is_empty())
    {
        return Err(fault(
            "LocalConstrainedStopUnsupported",
            "Custom stop strings can interrupt constrained JSON and are unsupported with an output schema.",
        ));
    }

    let mut image_budget = 64 * 1024 * 1024;
    let mut messages = Vec::with_capacity(request.messages.len());
    for message in &request.messages {
        cancel.check().map_err(runtime_fault)?;
        let role = match message.role {
            local::Role::System => llm::Role::System,
            local::Role::User => llm::Role::User,
            local::Role::Assistant => llm::Role::Assistant,
            local::Role::Tool => llm::Role::Tool,
        };
        let content = message
            .content
            .iter()
            .map(|content| match content {
                local::Content::Text(text) => Ok(llm::Content::Text(text.clone())),
                local::Content::Image { media_type, bytes } => {
                    decode_image(media_type, bytes, &mut image_budget).map(llm::Content::Image)
                }
            })
            .collect::<Result<Vec<_>, _>>()?;
        messages.push(llm::Message {
            role,
            content,
            thinking: message.thinking.clone(),
            tool_calls: message
                .tools
                .iter()
                .map(|call| llm::ToolCall::new(call.name.clone(), call.arguments.clone()))
                .collect(),
        });
    }
    let p = &request.parameters;
    let mut native = llm::TextLlmRequest::new(messages, request.max_new_tokens);
    native.cancel = cancel;
    native.stop = p.stop.clone().unwrap_or_default();
    if let Some(value) = p.temperature {
        native.sampling.temperature = value as f32;
    }
    if let Some(value) = p.top_p {
        native.sampling.top_p = value as f32;
    }
    if let Some(value) = p.top_k {
        native.sampling.top_k = value as usize;
    }
    native.thinking = match (&p.thinking, request.effort) {
        (_, Some(NativeEffort::None)) | (Some(Thinking::Disabled), _) => {
            llm::ThinkingMode::Disabled
        }
        (Some(Thinking::Enabled { .. }), _) => llm::ThinkingMode::Enabled,
        _ => llm::ThinkingMode::Auto,
    };
    native.reasoning_effort = match request.effort {
        None | Some(NativeEffort::None) => None,
        Some(NativeEffort::Low) => Some(llm::ReasoningEffort::Low),
        Some(NativeEffort::Medium) => Some(llm::ReasoningEffort::Medium),
        Some(NativeEffort::High) => Some(llm::ReasoningEffort::High),
        Some(NativeEffort::XHigh) => Some(llm::ReasoningEffort::XHigh),
        _ => {
            return Err(fault(
                "LocalUnsupportedRequest",
                "This local effort is unsupported.",
            ));
        }
    };
    native.constraint = request
        .schema
        .as_ref()
        .map(|schema| {
            llm::JsonSchema::compile(schema)
                .map(llm::Constraint::JsonSchema)
                .map_err(|err| fault("LocalUnsupportedSchema", err.to_string()))
        })
        .transpose()?;
    native.tools = request
        .tools
        .iter()
        .map(|tool| {
            llm::ToolSpec::new(
                tool.wire_name.clone(),
                tool.description.clone().unwrap_or_default(),
                tool.schema.clone(),
            )
        })
        .collect();
    Ok(native)
}

fn decode_image(
    media_type: &str,
    bytes: &[u8],
    budget: &mut u64,
) -> Result<llm::ImageRef, local::Fault> {
    let invalid = || {
        fault(
            "LocalUnsupportedRequest",
            "The local image format, dimensions, or size are unsupported.",
        )
    };
    let format = match media_type {
        "image/png" => image::ImageFormat::Png,
        "image/jpeg" => image::ImageFormat::Jpeg,
        "image/gif" => image::ImageFormat::Gif,
        "image/webp" => image::ImageFormat::WebP,
        _ => return Err(invalid()),
    };
    let reader = || image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let (width, height) = reader().into_dimensions().map_err(|_| invalid())?;
    let size = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|pixels| pixels.checked_mul(3))
        .filter(|size| *size > 0 && *size <= *budget)
        .ok_or_else(invalid)?;
    let mut reader = reader();
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().map_err(|_| invalid())?.into_rgb8();
    *budget -= size;
    llm::ImageRef::new(width, height, image.into_raw()).map_err(|_| invalid())
}

fn fault(code: &'static str, detail: impl Into<String>) -> local::Fault {
    local::Fault {
        code,
        detail: detail.into(),
    }
}

fn snapshot_fault(error: SnapshotError) -> local::Fault {
    let code = match &error {
        SnapshotError::Cancelled => "LocalCancelled",
        SnapshotError::Missing(_) | SnapshotError::Unavailable => "LocalSnapshotMissing",
        SnapshotError::Invalid(_) | SnapshotError::Unknown | SnapshotError::Catalog(_) => {
            "LocalSnapshotMismatch"
        }
        SnapshotError::Busy => "LocalSnapshotBusy",
        _ => "LocalLoadRefused",
    };
    fault(code, error.to_string())
}

pub(super) fn snapshot_runtime_fault(
    manager: &SnapshotManager,
    identity: &str,
    publication: u64,
    error: llm::Error,
) -> local::Fault {
    let primary = error
        .load_retirement_failure()
        .map_or(&error, |failure| &failure.load);
    let status_error = if let llm::Error::FileUnreadable(file) = primary
        && file.path.starts_with(manager.directory().join(identity))
    {
        manager.mark_unreadable(identity, publication).err()
    } else {
        None
    };
    let mut fault = runtime_fault(error);
    if let Some(error) = status_error {
        use std::fmt::Write as _;
        let _ = write!(
            fault.detail,
            " Could not record the unreadable snapshot status: {error}"
        );
    }
    fault
}

fn runtime_fault(error: llm::Error) -> local::Fault {
    // This takes precedence over the primary cause, including normal cancellation and
    // memory admission errors. Only the native runtime can verify its actual load fence.
    if let Some(failure) = error.load_retirement_failure() {
        let load = runtime_cause(&failure.load);
        let synchronization = runtime_cause(&failure.synchronization);
        return fault(
            "LocalSynchronizationFailed",
            format!(
                "Model load failed ({}): {} Device synchronization failed: {}",
                load.code, load.detail, synchronization.detail
            ),
        );
    }
    runtime_cause(&error)
}

fn runtime_cause(error: &llm::Error) -> local::Fault {
    let code = match error {
        llm::Error::Canceled => "LocalCancelled",
        llm::Error::FileUnreadable(_) => {
            // SnapshotManager owns file-level repair; the request reports a named reason.
            return fault(
                "LocalSnapshotUnreadable",
                "A registered snapshot file became unreadable.",
            );
        }
        llm::Error::RequestResourceExhausted(_) => "LocalMemoryUnavailable",
        // The pinned runtime's request memory refusal is typed. Its pre-load admission
        // retains this specific prefix and includes the required and available byte counts.
        llm::Error::InvalidRequest(reason) if reason.starts_with("load admission:") => {
            "LocalMemoryUnavailable"
        }
        llm::Error::Unsupported(_) | llm::Error::InvalidRequest(_) => "LocalUnsupportedRequest",
        llm::Error::Load(_) => "LocalLoadRefused",
        _ => "LocalGenerationFailed",
    };
    fault(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::providers::context::GenerationParameters;

    #[test]
    fn qwen38_combines_leading_system_instructions_only() {
        let message = |role, text: &str| llm::Message {
            role,
            content: vec![llm::Content::Text(text.into())],
            thinking: None,
            tool_calls: Vec::new(),
        };
        let input = || {
            llm::TextLlmRequest::new(
                vec![
                    message(llm::Role::System, "First instruction"),
                    message(llm::Role::System, "Second instruction"),
                    message(llm::Role::User, "Synthetic request"),
                    message(llm::Role::Assistant, "Synthetic reply"),
                    message(llm::Role::Tool, "Synthetic tool result"),
                ],
                20,
            )
        };
        let mut qwen38 = input();
        prepare_family_request(Model::Qwen38, &mut qwen38).unwrap();
        assert_eq!(qwen38.messages.len(), 4);
        assert!(matches!(qwen38.messages[0].role, llm::Role::System));
        assert!(matches!(qwen38.messages[1].role, llm::Role::User));
        assert!(matches!(qwen38.messages[2].role, llm::Role::Assistant));
        assert!(matches!(qwen38.messages[3].role, llm::Role::Tool));
        let [
            llm::Content::Text(first),
            llm::Content::Text(separator),
            llm::Content::Text(second),
        ] = qwen38.messages[0].content.as_slice()
        else {
            panic!("system instructions should remain separated text blocks");
        };
        assert_eq!(
            (first.as_str(), separator.as_str(), second.as_str()),
            ("First instruction", "\n\n", "Second instruction")
        );

        let mut qwen4 = input();
        prepare_family_request(Model::Qwen4, &mut qwen4).unwrap();
        assert_eq!(qwen4.messages.len(), 5);
        assert!(matches!(qwen4.messages[1].role, llm::Role::System));
        assert!(matches!(qwen4.speculative, Some(llm::Speculative::Auto)));
    }

    #[test]
    fn failed_load_retirement_takes_precedence_over_cancellation_and_memory() {
        for primary in [
            llm::Error::Canceled,
            llm::admit_load_memory(2, 1).unwrap_err(),
        ] {
            let cause = primary.to_string();
            let fault = runtime_fault(llm::Error::backend(llm::LoadRetirementFailed {
                load: primary,
                synchronization: llm::Error::Load("fixture device fence failure".into()),
            }));
            assert_eq!(fault.code, "LocalSynchronizationFailed");
            assert!(fault.detail.contains(&cause));
            assert!(fault.detail.contains("fixture device fence failure"));
        }
        assert_eq!(runtime_fault(llm::Error::Canceled).code, "LocalCancelled");
        assert_eq!(
            runtime_fault(llm::admit_load_memory(2, 1).unwrap_err()).code,
            "LocalMemoryUnavailable"
        );
    }

    #[test]
    fn native_input_preparation_decodes_a_bounded_image_and_compiles_the_schema() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::from_raw(1, 1, vec![245, 27, 33])
            .unwrap()
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let mut request = local::Request {
            messages: vec![local::Message {
                role: local::Role::User,
                content: vec![local::Content::Image {
                    media_type: "image/png".into(),
                    bytes: png.into_inner(),
                }],
                tools: Vec::new(),
                thinking: None,
            }],
            parameters: GenerationParameters {
                thinking: Some(Thinking::Disabled),
                ..Default::default()
            },
            effort: Some(NativeEffort::None),
            tools: Vec::new(),
            schema: Some(
                serde_json::json!({"type":"object","properties":{"color":{"type":"string"}},"required":["color"],"additionalProperties":false}),
            ),
            max_new_tokens: 16,
            deadline_ms: 1000,
        };
        let native = materialize(&request, llm::CancelFlag::new()).unwrap();
        assert_eq!(native.thinking, llm::ThinkingMode::Disabled);
        assert_eq!(native.reasoning_effort, None);
        assert!(matches!(
            native.constraint,
            Some(llm::Constraint::JsonSchema(_))
        ));
        assert!(
            matches!(&native.messages[0].content[0], llm::Content::Image(image)
            if image.width == 1 && image.height == 1 && image.pixels == [245,27,33])
        );
        request.schema = Some(serde_json::json!({"$ref":"https://schema.invalid/foreign"}));
        assert!(matches!(
            materialize(&request, llm::CancelFlag::new()),
            Err(local::Fault {
                code: "LocalUnsupportedSchema",
                ..
            })
        ));
    }
    #[test]
    fn constrained_stop_needs_a_full_document_and_keeps_observed_usage_on_refusal() {
        let request = local::Request {
            messages: vec![],
            parameters: GenerationParameters::default(),
            effort: None,
            tools: vec![],
            schema: Some(
                serde_json::json!({"type":"object","properties":{"color":{"type":"string"}},"required":["color"],"additionalProperties":false}),
            ),
            max_new_tokens: 16,
            deadline_ms: 1000,
        };
        let native = materialize(&request, llm::CancelFlag::new()).unwrap();
        let fixture = |text: &str| llm::TextLlmOutput {
            finish_reason: Some(llm::FinishReason::Stop),
            text: text.into(),
            usage: llm::Usage {
                prompt_tokens: 4,
                generated_tokens: 5,
            },
            ..Default::default()
        };
        let mut usage = Vec::new();
        let mut event = |delta| {
            if let local::Delta::Usage(value) = delta {
                usage.push(value);
            }
        };
        assert!(matches!(
            finish_generation(&native, fixture(r#"{"color":"red"}"#), None, &mut event),
            Ok(local::Output {
                finish: local::Finish::Stop,
                ..
            })
        ));
        for output in ["{", "", r#"{"color":1}"#] {
            assert!(matches!(
                finish_generation(&native, fixture(output), None, &mut event),
                Err(local::Fault {
                    code: "LocalConstrainedOutputIncomplete",
                    ..
                })
            ));
        }
        assert_eq!(usage.len(), 4);
        assert!(
            usage
                .iter()
                .all(|usage| usage.prompt_tokens == Some(4) && usage.generated_tokens == Some(5))
        );

        let mut request = request;
        request.parameters.stop = Some(vec!["{".into()]);
        assert!(matches!(
            materialize(&request, llm::CancelFlag::new()),
            Err(local::Fault {
                code: "LocalConstrainedStopUnsupported",
                ..
            })
        ));
    }

    struct ScriptedToolModel {
        descriptor: llm::TextLlmDescriptor,
        output: llm::TextLlmOutput,
        completion: llm::ToolCallCompletion,
        strict_calls: std::cell::Cell<usize>,
        ordinary_calls: std::cell::Cell<usize>,
    }

    impl llm::TextLlm for ScriptedToolModel {
        fn descriptor(&self) -> &llm::TextLlmDescriptor {
            &self.descriptor
        }

        fn validate(&self, _: &llm::TextLlmRequest) -> llm::Result<()> {
            Ok(())
        }

        fn generate(
            &self,
            _: &llm::TextLlmRequest,
            _: &mut dyn FnMut(llm::StreamEvent),
        ) -> llm::Result<llm::TextLlmOutput> {
            self.ordinary_calls.set(self.ordinary_calls.get() + 1);
            Ok(self.output.clone())
        }

        fn generate_with_strict_tool_completion(
            &self,
            _: &llm::TextLlmRequest,
            _: &mut dyn FnMut(llm::StreamEvent),
        ) -> llm::Result<llm::StrictTextLlmOutput> {
            self.strict_calls.set(self.strict_calls.get() + 1);
            Ok(llm::StrictTextLlmOutput {
                output: self.output.clone(),
                tool_completion: self.completion,
            })
        }
    }

    #[test]
    fn offered_tools_require_strict_stop_and_terminal_usage_is_kept() {
        let mut request = llm::TextLlmRequest::new(vec![llm::Message::user("fixture")], 12);
        let model = ScriptedToolModel {
            descriptor: llm::TextLlmDescriptor {
                id: "fixture".into(),
                family: "fixture".into(),
                backend: "fixture".into(),
                capabilities: Default::default(),
            },
            output: llm::TextLlmOutput {
                finish_reason: Some(llm::FinishReason::Stop),
                usage: llm::Usage {
                    prompt_tokens: 9,
                    generated_tokens: 7,
                },
                ..Default::default()
            },
            completion: llm::ToolCallCompletion::Complete,
            strict_calls: std::cell::Cell::new(0),
            ordinary_calls: std::cell::Cell::new(0),
        };
        let (plain, completion) = generate_native(&model, &request, &mut |_| {}).unwrap();
        assert!(completion.is_none());
        assert!(finish_generation(&request, plain, completion, &mut |_| {}).is_ok());
        assert_eq!(model.ordinary_calls.get(), 1);
        assert_eq!(model.strict_calls.get(), 0);

        request.tools.push(llm::ToolSpec::new(
            "lookup",
            "Look up a record",
            serde_json::json!({"type":"object"}),
        ));
        let arguments = serde_json::from_value(serde_json::json!({"id": 7})).unwrap();
        let mut model = model;
        model.output.tool_calls = vec![llm::ToolCall::new("lookup", arguments)];
        let (complete, completion) = generate_native(&model, &request, &mut |_| {}).unwrap();
        let complete = finish_generation(&request, complete, completion, &mut |_| {}).unwrap();
        assert!(matches!(complete.finish, local::Finish::Stop));
        assert_eq!(complete.tools.len(), 1);
        assert_eq!(complete.tools[0].name, "lookup");
        assert_eq!(complete.tools[0].arguments["id"], 7);
        assert_eq!(model.ordinary_calls.get(), 1);
        assert_eq!(model.strict_calls.get(), 1);

        for reason in [
            llm::FinishReason::Length,
            llm::FinishReason::ContentFilter,
            llm::FinishReason::Cancelled,
        ] {
            let mut output = model.output.clone();
            output.finish_reason = Some(reason);
            let completed = finish_generation(&request, output, completion, &mut |_| {}).unwrap();
            assert!(completed.tools.is_empty(), "{reason:?}");
        }

        // The runtime may suppress all parsed calls on malformed output. The typed
        // completion proves whether an empty call list represents a valid reply.
        model.output.tool_calls.clear();
        model.completion = llm::ToolCallCompletion::Incomplete;
        for reason in [
            llm::FinishReason::Stop,
            llm::FinishReason::Length,
            llm::FinishReason::Cancelled,
        ] {
            model.output.finish_reason = Some(reason);
            let (partial, completion) = generate_native(&model, &request, &mut |_| {}).unwrap();
            let mut observed = None;
            let result = finish_generation(&request, partial, completion, &mut |delta| {
                if let local::Delta::Usage(usage) = delta {
                    observed = Some(usage);
                }
            });
            if reason == llm::FinishReason::Cancelled {
                assert!(
                    matches!(result, Ok(local::Output {finish: local::Finish::Cancelled, tools, ..}) if tools.is_empty())
                );
            } else {
                assert!(matches!(
                    result,
                    Err(local::Fault {
                        code: "LocalIncompleteToolCall",
                        ..
                    })
                ));
            }
            let observed = observed.unwrap();
            assert_eq!(
                (observed.prompt_tokens, observed.generated_tokens),
                (Some(9), Some(7))
            );
        }
        assert_eq!(model.ordinary_calls.get(), 1);
        assert_eq!(model.strict_calls.get(), 4);
    }

    #[test]
    fn a_parsed_tool_without_documented_closure_proof_stays_private() {
        let request = llm::TextLlmRequest::new(vec![llm::Message::user("fixture")], 12);
        let fixture = llm::TextLlmOutput {
            finish_reason: Some(llm::FinishReason::Stop),
            tool_calls: vec![llm::ToolCall::new("fixture", Default::default())],
            ..Default::default()
        };
        assert!(matches!(
            finish_generation(&request, fixture, None, &mut |_| {}),
            Err(local::Fault {
                code: "LocalUnverifiedToolCall",
                ..
            })
        ));
    }
}
