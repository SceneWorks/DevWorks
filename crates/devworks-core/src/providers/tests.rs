#![cfg(test)]
use super::capabilities::Support;
use super::{capabilities::*, context::*, encode::*, materialize::Materials, *};
use crate::protocol::provider::*;
use crate::protocol::{Counter, Id, Revision};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[test]
fn transcript_context_preserves_notices_and_skips_durable_dispatch_markers() {
    use crate::ports::storage::StoredEntry;
    use crate::protocol::ActorId;
    let mut material = Material::new();
    let first = material.put(b"Opened project", "text/plain");
    let second = material.put(b"Navigated issue", "text/plain");
    let make_entry = |sequence: i64, body: TranscriptBody| StoredEntry {
        session_id: id("session"),
        sequence,
        entry_id: id(&format!("entry-{sequence}")),
        batch_id: id(&format!("batch-{sequence}")),
        context_epoch: 0,
        actor: ActorId(id("actor")),
        kind: "transcript".into(),
        created_at_ms: sequence,
        body: serde_json::to_value(body).unwrap(),
    };
    let entries = vec![
        make_entry(
            1,
            TranscriptBody::HostNotice {
                source: id("source-1"),
                artifact: first,
            },
        ),
        make_entry(
            2,
            TranscriptBody::UserMessage {
                content: vec![UserContent::Text {
                    text: "Do it".into(),
                }],
            },
        ),
        make_entry(
            3,
            TranscriptBody::ToolDispatchStarted {
                call: ToolCallKey {
                    attempt_id: AttemptId(id("attempt")),
                    native_call_id: "recorded-call".into(),
                    ordinal: Counter::new(1).unwrap(),
                },
            },
        ),
        make_entry(
            4,
            TranscriptBody::HostNotice {
                source: id("source-2"),
                artifact: second,
            },
        ),
    ];
    let context = ProviderContext::from_transcript(
        &entries,
        vec![],
        GenerationParameters::default(),
        |artifact| Ok(String::from_utf8(material.blobs[artifact.sha256.as_str()].clone()).unwrap()),
        |_| None,
    )
    .unwrap();
    let texts: Vec<_> = context
        .messages
        .iter()
        .map(|message| match &message.content[0] {
            ContentBlock::Text { text, .. } => text.as_str(),
            _ => panic!("expected text"),
        })
        .collect();
    assert_eq!(texts, ["Opened project", "Do it", "Navigated issue"]);
    assert!(
        ProviderContext::from_transcript(
            &entries[1..],
            vec![],
            GenerationParameters::default(),
            |_| unreachable!(),
            |_| None,
        )
        .is_err()
    );
    let mut mixed = entries.clone();
    mixed[2].session_id = id("foreign-session");
    assert!(
        ProviderContext::from_transcript(
            &mixed,
            vec![],
            GenerationParameters::default(),
            |_| Ok(String::new()),
            |_| None,
        )
        .is_err()
    );
}
fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}
struct Material {
    blobs: BTreeMap<String, Vec<u8>>,
    schema: Value,
    reads: std::cell::Cell<usize>,
    tool_reads: std::cell::Cell<usize>,
    tool_description: String,
}
impl Material {
    fn new() -> Self {
        Self {
            blobs: BTreeMap::new(),
            reads: std::cell::Cell::new(0),
            tool_reads: std::cell::Cell::new(0),
            tool_description: "Look up the exact current record.".into(),
            schema: json!({"type":"object","properties":{"x":{"type":"string"}},"additionalProperties":false}),
        }
    }
    fn put(&mut self, bytes: &[u8], media: &str) -> ArtifactRef {
        let sha = crate::fingerprint::sha256_hex(bytes);
        self.blobs.insert(sha.clone(), bytes.to_vec());
        ArtifactRef {
            artifact_id: id("artifact"),
            version_id: id("version"),
            sha256: sha.try_into().unwrap(),
            byte_length: Counter::new(bytes.len() as i64).unwrap(),
            media_type: media.into(),
        }
    }
    fn schema_ref(&self) -> SchemaRef {
        SchemaRef {
            schema_id: "test/input".to_owned().try_into().unwrap(),
            revision: Revision::new(1).unwrap(),
            sha256: crate::fingerprint::sha256_hex(
                crate::jcs::canonicalize(&self.schema).unwrap().as_bytes(),
            )
            .try_into()
            .unwrap(),
        }
    }
}
impl Materials for Material {
    fn artifact(&self, r: &ArtifactRef, max: u64) -> Result<Vec<u8>, ProviderError> {
        self.reads.set(self.reads.get() + 1);
        let b = self
            .blobs
            .get(r.sha256.as_str())
            .ok_or(ProviderError::MaterialUnavailable)?;
        if b.len() as u64 > max {
            return Err(ProviderError::TooLarge);
        }
        Ok(b.clone())
    }
    fn native(
        &self,
        reference: &ArtifactRef,
        _binding: &NativeBinding,
        max: u64,
    ) -> Result<Vec<u8>, ProviderError> {
        self.artifact(reference, max)
    }
    fn schema(&self, _: &SchemaRef) -> Result<Value, ProviderError> {
        Ok(self.schema.clone())
    }
    fn tool(&self, alias: &ToolSchema) -> Result<PreparedTool, ProviderError> {
        self.tool_reads.set(self.tool_reads.get() + 1);
        Ok(PreparedTool {
            wire_name: alias.wire_name.clone(),
            capability_id: alias.capability_id.clone(),
            input_schema: alias.input_schema.clone(),
            schema: self.schema.clone(),
            description: Some(self.tool_description.clone()),
        })
    }
}
fn context() -> ProviderContext {
    ProviderContext {
        version: 1,
        instructions: vec![TextBlock {
            text: "Rules".into(),
            cache: None,
        }],
        instruction_stamps: vec![],
        skill_stamp: None,
        lesson_stamp: None,
        messages: vec![Message {
            role: MessageRole::User,
            content: vec![ContentBlock::Text {
                text: "Hello".into(),
                cache: None,
            }],
        }],
        parameters: GenerationParameters::default(),
    }
}

#[test]
fn provider_context_requires_ordered_completed_tool_exchanges() {
    let mut material = Material::new();
    let arguments = material.put(b"{}", "application/json");
    let call = || ContentBlock::ToolCall {
        call_id: "call".into(),
        wire_name: "lookup".into(),
        arguments: arguments.clone(),
    };
    let result = || ContentBlock::ToolResult {
        call_id: "call".into(),
        operation_id: None,
        content: vec![ResultBlock::Text { text: "ok".into() }],
        is_error: false,
        cache: None,
    };
    let mut unmatched = context();
    unmatched.messages.push(Message {
        role: MessageRole::User,
        content: vec![result()],
    });
    assert!(matches!(
        unmatched.validate(),
        Err(ProviderError::InvalidInput("tool_result_order"))
    ));

    let mut pending = context();
    pending.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![call()],
    });
    assert!(matches!(
        pending.validate(),
        Err(ProviderError::InvalidInput("unanswered_tool_call"))
    ));
    pending.messages.push(Message {
        role: MessageRole::User,
        content: vec![result()],
    });
    assert!(pending.validate().is_ok());
    pending.messages.push(Message {
        role: MessageRole::User,
        content: vec![result()],
    });
    assert!(matches!(
        pending.validate(),
        Err(ProviderError::InvalidInput("tool_result_order"))
    ));
}

#[test]
fn explicit_provider_epoch_conversion_preserves_completed_tool_exchange() {
    let mut material = Material::new();
    let native = material.put(b"opaque", "application/json");
    let arguments = material.put(b"{}", "application/json");
    let previous = binding(EndpointProfile::OpenAiResponses);
    let next = NativeBinding {
        connection_id: id("other-connection"),
        endpoint_profile: EndpointProfile::AnthropicMessages,
        context_epoch: Counter::new(1).unwrap(),
        ..previous.clone()
    };
    let mut current = context();
    current.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "Looked it up".into(),
                cache: None,
            },
            ContentBlock::Native {
                binding: previous.clone(),
                artifact: native.clone(),
            },
            ContentBlock::ToolCall {
                call_id: "call-1".into(),
                wire_name: "get_record".into(),
                arguments,
            },
        ],
    });
    current.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::ToolResult {
            call_id: "call-1".into(),
            operation_id: None,
            content: vec![ResultBlock::Text {
                text: "found".into(),
            }],
            is_error: false,
            cache: None,
        }],
    });
    let (converted, omitted) = current.converted_for_new_epoch(&previous, &next).unwrap();
    assert_eq!(omitted[0].sha256, native.sha256);
    assert_eq!(converted.messages.len(), 3);
    assert_eq!(converted.messages[1].content.len(), 2);
    assert!(matches!(
        converted.messages[1].content[1],
        ContentBlock::ToolCall { .. }
    ));
    assert!(matches!(
        converted.messages[2].content[0],
        ContentBlock::ToolResult { .. }
    ));
    let mut request_material = Material::new();
    request_material.put(b"{}", "application/json");
    let mut converted_request = request(&mut request_material, &converted);
    if let InferenceInput::Generation { context_epoch, .. } = &mut converted_request.input {
        *context_epoch = Counter::new(1).unwrap();
    }
    let encoded = prepare(
        identity(next.clone()),
        &converted_request,
        &caps(next.clone()),
        &request_material,
        None,
        &limits(),
    )
    .unwrap();
    assert_eq!(
        body(&encoded)["messages"][1]["content"][1]["type"],
        "tool_use"
    );

    let mut unanswered = context();
    unanswered.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolCall {
            call_id: "call-2".into(),
            wire_name: "get_record".into(),
            arguments: native,
        }],
    });
    assert_eq!(
        unanswered
            .converted_for_new_epoch(&previous, &next)
            .unwrap_err(),
        ProviderError::InvalidInput("unanswered_tool_call")
    );
}

#[test]
fn provider_epoch_removes_old_cache_hints_before_responses_encoding() {
    let previous = binding(EndpointProfile::AnthropicMessages);
    let next = NativeBinding {
        endpoint_profile: EndpointProfile::OpenAiResponses,
        context_epoch: Counter::new(1).unwrap(),
        ..previous.clone()
    };
    let mut source = context();
    source.instructions[0].cache = Some(CacheBreakpoint { ttl: None });
    if let ContentBlock::Text { cache, .. } = &mut source.messages[0].content[0] {
        *cache = Some(CacheBreakpoint { ttl: None });
    }
    source.parameters.tool_cache = Some(BTreeMap::from([(
        "old-tool".into(),
        CacheBreakpoint { ttl: None },
    )]));
    let same_provider = NativeBinding {
        context_epoch: Counter::new(1).unwrap(),
        ..previous.clone()
    };
    let (adopted, _) = source
        .clone()
        .converted_for_new_epoch(&previous, &same_provider)
        .unwrap();
    assert!(adopted.instructions[0].cache.is_some());
    let mut unsupported = source.clone();
    unsupported.parameters.top_k = Some(20);
    assert!(matches!(
        unsupported.converted_for_new_epoch(&previous, &next),
        Err(ProviderError::Unsupported("epoch_destination_parameters"))
    ));
    let (converted, omitted) = source.converted_for_new_epoch(&previous, &next).unwrap();
    assert!(omitted.is_empty());
    assert!(converted.instructions[0].cache.is_none());
    assert!(matches!(
        converted.messages[0].content[0],
        ContentBlock::Text { cache: None, .. }
    ));
    assert!(converted.parameters.tool_cache.is_none());
    run(EndpointProfile::OpenAiResponses, &converted);
}
fn binding(profile: EndpointProfile) -> NativeBinding {
    NativeBinding {
        connection_id: id("connection"),
        account_revision: Revision::new(1).unwrap(),
        endpoint_profile: profile,
        model_id: id("catalog"),
        context_epoch: Counter::new(0).unwrap(),
    }
}
fn identity(b: NativeBinding) -> RequestIdentity {
    RequestIdentity {
        request_id: id("request"),
        attempt_id: crate::protocol::AttemptId(id("attempt")),
        binding: b,
        upstream_model: "exact-model-1-snapshot".into(),
    }
}
fn caps(b: NativeBinding) -> Capabilities {
    let mut c = Capabilities::unknown(b);
    c.images = Support::Supported;
    c.tools = Support::Supported;
    c.parallel_tools = Support::Supported;
    c.structured_output = Support::Supported;
    c.embeddings = Support::Supported;
    c.embedding_dimensions = EmbeddingDimensions::Parameter;
    c.sampling = Support::Supported;
    c.top_k = Support::Supported;
    c.stop = Support::Supported;
    c.thinking = Support::Supported;
    c.prompt_cache_key = Support::Supported;
    c.prompt_cache_retention = Support::Supported;
    c.cache_breakpoints = Support::Supported;
    c.cache_tool_breakpoints = Support::Supported;
    c.cache_minimum_input_tokens = Some(1024);
    c.cache_maximum_breakpoints = Some(4);
    c.cache_breakpoint_ttls = vec!["5m".into(), "1h".into()];
    c.cache_retentions = vec!["in_memory".into(), "24h".into()];
    c
}
fn request(m: &mut Material, c: &ProviderContext) -> InferenceRequest {
    let reference = m.put(
        &serde_json::to_vec(c).unwrap(),
        "application/vnd.devworks.provider-context+json",
    );
    serde_json::from_value(json!({
        "protocol": "1.0-draft.1",
        "requestId": "request",
        "purpose": "Conversation",
        "attribution": {"kind": "Workspace", "sessionId": "session"},
        "authorityRevision": "1",
        "controlGeneration": "1",
        "instructionRevision": "1",
        "cancellationRevision": "1",
        "options": {
            "selection": {"kind": "Model", "modelId": "catalog"},
            "deadlineMs": 30000
        },
        "input": {
            "kind": "Generation",
            "sessionId": "session",
            "context": reference,
            "contextEpoch": "0",
            "tools": [],
            "responseHeadroomTokens": "1024",
            "requiresImages": false,
            "requiresParallelTools": false
        }
    }))
    .unwrap()
}
fn limits() -> PreparationLimits {
    PreparationLimits {
        context_bytes: 4 * 1024 * 1024,
        artifact_bytes: 4 * 1024 * 1024,
        request_bytes: 8 * 1024 * 1024,
    }
}
fn run(profile: EndpointProfile, c: &ProviderContext) -> PreparedRequest {
    let mut m = Material::new();
    let r = request(&mut m, c);
    let b = binding(profile);
    prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()).unwrap()
}
fn body(r: &PreparedRequest) -> Value {
    serde_json::from_slice(&r.body).unwrap()
}
#[test]
fn all_generation_profiles_encode_distinct_native_shapes_without_credentials() {
    for profile in [
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
        EndpointProfile::OpenRouterChat,
        EndpointProfile::CompatibleChat,
    ] {
        let p = run(profile.clone(), &context());
        let v = body(&p);
        assert_eq!(v["model"], "exact-model-1-snapshot");
        assert!(v.get("actorId").is_none());
        assert!(
            p.headers
                .iter()
                .all(|(k, _)| !k.eq_ignore_ascii_case("authorization")
                    && !k.eq_ignore_ascii_case("x-api-key"))
        );
        match profile {
            EndpointProfile::AnthropicMessages | EndpointProfile::ClaudeSubscriptionMessages => {
                assert_eq!(v["messages"][0]["content"][0]["text"], "Hello");
                assert!(
                    p.headers
                        .iter()
                        .any(|(k, v)| k == "anthropic-version" && v == "2023-06-01")
                );
                if profile == EndpointProfile::AnthropicMessages {
                    assert_eq!(v["system"].as_array().unwrap().len(), 1);
                    assert_eq!(v["system"][0]["text"], "Rules");
                    assert!(!p.headers.iter().any(|(k, _)| k == "anthropic-beta"));
                } else {
                    assert_eq!(v["system"].as_array().unwrap().len(), 2);
                    assert!(
                        v["system"][0]["text"]
                            .as_str()
                            .unwrap()
                            .starts_with("You are Claude Code")
                    );
                    assert!(
                        p.headers
                            .iter()
                            .any(|(k, v)| k == "anthropic-beta" && v == "oauth-2025-04-20")
                    );
                }
            }
            EndpointProfile::OpenAiResponses | EndpointProfile::CodexSubscriptionResponses => {
                assert_eq!(v["input"][0]["content"][0]["type"], "input_text");
                if profile == EndpointProfile::CodexSubscriptionResponses {
                    assert_eq!(v["store"], false);
                    assert_eq!(v["include"], json!(["reasoning.encrypted_content"]));
                    assert!(v.get("max_output_tokens").is_none());
                    assert_eq!(
                        p.session_key.as_ref().unwrap(),
                        v["prompt_cache_key"].as_str().unwrap()
                    );
                } else {
                    assert_eq!(v["max_output_tokens"], 1024);
                    assert!(v.get("store").is_none());
                }
            }
            _ => assert_eq!(v["messages"][1]["content"], "Hello"),
        }
    }
}
#[test]
fn embedding_batch_keeps_order_dimensions_and_exact_upstream() {
    let mut m = Material::new();
    let one = m.put("first🧪".as_bytes(), "text/plain");
    let two = m.put(b"second", "text/plain");
    let mut r = request(&mut m, &context());
    r.purpose = InferencePurpose::Embedding;
    r.input = InferenceInput::Embedding {
        embedding_space_id: id("space"),
        dimensions: 3,
        inputs: vec![one, two],
    };
    let b = binding(EndpointProfile::Embedding);
    let p = prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()).unwrap();
    assert_eq!(p.path, "/embeddings");
    assert_eq!(p.response_mode, ResponseMode::Aggregate);
    assert_eq!(p.embedding_dimensions, Some(3));
    assert_eq!(body(&p)["input"], json!(["first🧪", "second"]));
    assert_eq!(body(&p)["dimensions"], 3);
}
#[test]
fn retained_sampling_stop_tool_choice_parallel_and_cache_are_explicit() {
    let mut c = context();
    c.parameters.temperature = Some(0.4);
    c.parameters.top_p = Some(0.8);
    c.parameters.top_k = Some(7);
    c.parameters.stop = Some(vec!["DONE".into()]);
    c.parameters.parallel_tool_calls = Some(false);
    c.parameters.tool_choice = Some(ToolChoice::Auto);
    c.instructions[0].cache = Some(CacheBreakpoint {
        ttl: Some("1h".into()),
    });
    let p = run(EndpointProfile::AnthropicMessages, &c);
    let v = body(&p);
    assert_eq!(v["temperature"], 0.4);
    assert_eq!(v["top_p"], 0.8);
    assert_eq!(v["top_k"], 7);
    assert_eq!(v["stop_sequences"], json!(["DONE"]));
    assert_eq!(v["tool_choice"]["disable_parallel_tool_use"], true);
    assert_eq!(
        v["system"][0]["cache_control"],
        json!({"type":"ephemeral","ttl":"1h"})
    );
    let mut m = Material::new();
    let r = request(&mut m, &c);
    let b = binding(EndpointProfile::AnthropicMessages);
    let mut cap = caps(b.clone());
    cap.sampling = Support::Unknown;
    assert!(matches!(
        prepare(identity(b), &r, &cap, &m, None, &limits()),
        Err(ProviderError::Unsupported("sampling"))
    ));
}
#[test]
fn codex_refuses_api_only_controls_and_aggregates_through_streaming() {
    let mut c = context();
    c.parameters.response_mode = Some(ResponseMode::Aggregate);
    let p = run(EndpointProfile::CodexSubscriptionResponses, &c);
    assert_eq!(p.response_mode, ResponseMode::Aggregate);
    assert_eq!(body(&p)["stream"], true);
    c.parameters.temperature = Some(0.2);
    let mut m = Material::new();
    let r = request(&mut m, &c);
    let b = binding(EndpointProfile::CodexSubscriptionResponses);
    assert!(matches!(
        prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()),
        Err(ProviderError::Unsupported("codex_parameter"))
    ));
    assert_eq!(
        body(&run(EndpointProfile::OpenAiResponses, &c))["temperature"],
        0.2
    );
}
#[test]
fn exact_native_bindings_and_tool_argument_bytes_survive() {
    let mut m = Material::new();
    let args = m.put(b"{ \"x\" : \"hello\" }", "application/json");
    let opaque =
        json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque.signature","summary":[]});
    let artifact = m.put(&serde_json::to_vec(&opaque).unwrap(), "application/json");
    let b = binding(EndpointProfile::OpenAiResponses);
    let mut c = context();
    c.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![
            ContentBlock::Native {
                binding: b.clone(),
                artifact,
            },
            ContentBlock::Text {
                text: "Before".into(),
                cache: None,
            },
            ContentBlock::ToolCall {
                call_id: "call-a".into(),
                wire_name: "lookup".into(),
                arguments: args,
            },
        ],
    });
    c.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::ToolResult {
            call_id: "call-a".into(),
            operation_id: None,
            content: vec![ResultBlock::Text {
                text: "found".into(),
            }],
            is_error: false,
            cache: None,
        }],
    });
    let r = request(&mut m, &c);
    let p = prepare(
        identity(b.clone()),
        &r,
        &caps(b.clone()),
        &m,
        None,
        &limits(),
    )
    .unwrap();
    let v = body(&p);
    assert_eq!(p.artifact_refs.len(), 3); // context + opaque item + exact arguments
    assert!(
        p.artifact_refs
            .iter()
            .any(|r| r.sha256.as_str() == crate::fingerprint::sha256_hex(b"{ \"x\" : \"hello\" }"))
    );
    assert_eq!(v["input"][1], opaque);
    assert_eq!(v["input"][2]["content"][0]["text"], "Before");
    assert_eq!(v["input"][3]["call_id"], "call-a");
    assert_eq!(v["input"][3]["arguments"], "{ \"x\" : \"hello\" }");
    if let ContentBlock::Native { binding, .. } = &mut c.messages[1].content[0] {
        binding.account_revision = Revision::new(2).unwrap();
    }
    let r = request(&mut m, &c);
    assert!(matches!(
        prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()),
        Err(ProviderError::ForeignNative)
    ));
}
#[test]
fn image_artifacts_are_encoded_or_refused_never_omitted() {
    let mut m = Material::new();
    let image = m.put(&[0, 255, 128, 1], "image/png");
    let mut c = context();
    c.messages[0].content.push(ContentBlock::Image {
        artifact: image,
        detail: None,
        cache: None,
    });
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CompatibleChat,
    ] {
        let b = binding(profile.clone());
        let r = request(&mut m, &c);
        let p = prepare(
            identity(b.clone()),
            &r,
            &caps(b.clone()),
            &m,
            None,
            &limits(),
        )
        .unwrap();
        let v = String::from_utf8(p.body).unwrap();
        assert!(v.contains("AP+AAQ=="));
        let mut cap = caps(b.clone());
        cap.images = Support::Unknown;
        assert!(matches!(
            prepare(identity(b), &r, &cap, &m, None, &limits()),
            Err(ProviderError::Unsupported("images"))
        ));
    }
}
#[test]
fn schema_ref_digest_and_limits_are_enforced_before_prepared_bytes() {
    let mut m = Material::new();
    let mut r = request(&mut m, &context());
    let schema = m.schema_ref();
    r.options.output_schema = Some(schema.clone());
    let b = binding(EndpointProfile::OpenAiResponses);
    let cap = caps(b.clone());
    let p = prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap();
    assert_eq!(body(&p)["text"]["format"]["schema"], m.schema);
    m.schema = json!({"type":"string"});
    assert!(matches!(
        prepare(identity(b.clone()), &r, &cap, &m, None, &limits()),
        Err(ProviderError::InvalidInput("schema_digest"))
    ));
    r.options.output_schema = None;
    let mut small = limits();
    small.request_bytes = 1;
    assert!(matches!(
        prepare(identity(b), &r, &cap, &m, None, &small),
        Err(ProviderError::TooLarge)
    ));
}
#[test]
fn openrouter_auto_beta_uses_its_distinct_retained_plugin_and_provider_constraints() {
    let o: crate::protocol::records::OpenRouterConstraints = serde_json::from_value(json!({
        "allowedModels": ["vendor/*"],
        "excludedModels": ["vendor/old"],
        "costTier": "low",
        "provider": {
            "order": ["preferred"],
            "allowFallbacks": false,
            "requireParameters": true,
            "dataCollection": "deny",
            "maxPrice": {"prompt": "1.5", "completion": "3"}
        }
    }))
    .unwrap();
    let map = crate::providers::openrouter::open_router_request_fields(&o, "openrouter/auto-beta");
    assert_eq!(map["plugins"][0]["id"], "auto-beta-router");
    assert_eq!(map["plugins"][0]["allowed_models"], json!(["vendor/*"]));
    assert_eq!(map["provider"]["allow_fallbacks"], false);
    assert_eq!(map["provider"]["max_price"]["prompt"], 1.5);
}
#[test]
fn context_is_versioned_closed_and_cannot_supply_host_authority() {
    let mut v = serde_json::to_value(context()).unwrap();
    v["actorId"] = json!("human");
    assert!(serde_json::from_value::<ProviderContext>(v).is_err());
    let mut c = context();
    c.version = 2;
    assert_eq!(
        c.validate(),
        Err(ProviderError::InvalidInput("context_version"))
    );
}

#[test]
fn tool_result_errors_and_grouped_images_keep_call_and_artifact_order() {
    for profile in [
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
    ] {
        let mut m = Material::new();
        let one = m.put(&[1], "image/png");
        let two = m.put(&[2], "image/png");
        let args = m.put(b"{}", "application/json");
        let mut c = context();
        c.messages.push(Message {
            role: MessageRole::Assistant,
            content: vec![
                ContentBlock::ToolCall {
                    call_id: "first".into(),
                    wire_name: "tool".into(),
                    arguments: args.clone(),
                },
                ContentBlock::ToolCall {
                    call_id: "second".into(),
                    wire_name: "tool".into(),
                    arguments: args,
                },
            ],
        });
        c.messages.push(Message {
            role: MessageRole::User,
            content: vec![
                ContentBlock::ToolResult {
                    call_id: "first".into(),
                    operation_id: None,
                    content: vec![
                        ResultBlock::Text {
                            text: "first failed".into(),
                        },
                        ResultBlock::Image {
                            artifact: one,
                            detail: None,
                        },
                    ],
                    is_error: true,
                    cache: None,
                },
                ContentBlock::ToolResult {
                    call_id: "second".into(),
                    operation_id: None,
                    content: vec![
                        ResultBlock::Text {
                            text: "second result".into(),
                        },
                        ResultBlock::Image {
                            artifact: two,
                            detail: None,
                        },
                    ],
                    is_error: false,
                    cache: None,
                },
                ContentBlock::Text {
                    text: "Continue".into(),
                    cache: None,
                },
            ],
        });
        let b = binding(profile.clone());
        let r = request(&mut m, &c);
        let p = prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()).unwrap();
        let v = body(&p);
        let responses = matches!(
            profile,
            EndpointProfile::OpenAiResponses | EndpointProfile::CodexSubscriptionResponses
        );
        let rows = if responses {
            v["input"].as_array().unwrap()
        } else {
            v["messages"].as_array().unwrap()
        };
        let outputs = rows
            .iter()
            .filter(|r| {
                if responses {
                    r["type"] == "function_call_output"
                } else {
                    r["role"] == "tool"
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(outputs.len(), 2);
        assert_eq!(
            outputs[0][if responses { "call_id" } else { "tool_call_id" }],
            "first"
        );
        assert_eq!(
            outputs[1][if responses { "call_id" } else { "tool_call_id" }],
            "second"
        );
        let error: Value = serde_json::from_str(
            outputs[0][if responses { "output" } else { "content" }]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        // Only the flag and the joined text: no internal result record or artifact reference.
        assert_eq!(error, json!({"is_error": true, "content": "first failed"}));
        let images = rows
            .iter()
            .find(|r| r["role"] == "user" && r["content"].as_array().is_some_and(|c| c.len() == 2))
            .unwrap();
        let urls = images["content"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                if responses {
                    v["image_url"].as_str().unwrap()
                } else {
                    v["image_url"]["url"].as_str().unwrap()
                }
            })
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            ["data:image/png;base64,AQ==", "data:image/png;base64,Ag=="]
        );
        let output_index = rows
            .iter()
            .position(|r| std::ptr::eq(r, outputs[1]))
            .unwrap();
        let image_index = rows.iter().position(|r| std::ptr::eq(r, images)).unwrap();
        assert!(image_index > output_index);
        assert!(
            !String::from_utf8(p.body)
                .unwrap()
                .contains("[image omitted")
        );
    }
}

#[test]
fn current_registered_tool_metadata_is_required_and_descriptions_reach_each_profile() {
    let mut m = Material::new();
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        let mut r = request(&mut m, &context());
        let alias = ToolSchema {
            capability_id: "test/lookup".to_owned().try_into().unwrap(),
            wire_name: "lookup".into(),
            input_schema: m.schema_ref(),
        };
        if let InferenceInput::Generation { tools, .. } = &mut r.input {
            tools.push(alias.clone());
        }
        let b = binding(profile.clone());
        let p = prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()).unwrap();
        let v = body(&p);
        let tool = if matches!(
            profile,
            EndpointProfile::CompatibleChat | EndpointProfile::OpenRouterChat
        ) {
            &v["tools"][0]["function"]
        } else {
            &v["tools"][0]
        };
        assert_eq!(tool["description"], "Look up the exact current record.");
        assert_eq!(tool["name"], "lookup");
        assert_eq!(p.tools[0].capability_id.as_str(), "test/lookup");
    }
    struct Bare;
    impl Materials for Bare {
        fn artifact(&self, _: &ArtifactRef, _: u64) -> Result<Vec<u8>, ProviderError> {
            Err(ProviderError::MaterialUnavailable)
        }
        fn schema(&self, _: &SchemaRef) -> Result<Value, ProviderError> {
            Ok(json!({"type":"object"}))
        }
    }
    let alias = ToolSchema {
        capability_id: "test/lookup".to_owned().try_into().unwrap(),
        wire_name: "lookup".into(),
        input_schema: m.schema_ref(),
    };
    assert!(matches!(
        materialize::tools(&Bare, &[alias], |_| Ok(())),
        Err(ProviderError::MaterialUnavailable)
    ));
}
#[test]
fn messages_tool_schema_exposes_variant_fields_without_changing_the_registered_schema() {
    for keyword in ["oneOf", "allOf", "anyOf"] {
        let mut material = Material::new();
        let mut schema = json!({
            "$defs": {"Lookup": {"type": "object", "properties": {"id": {"type": "string"}}}}
        });
        schema[keyword] = json!([
            {"$ref": "#/$defs/Lookup"},
            {"type": "object", "properties": {"query": {"type": "string"}}}
        ]);
        material.schema = schema.clone();
        let mut request = request(&mut material, &context());
        let schema_ref = material.schema_ref();
        let InferenceInput::Generation { tools, .. } = &mut request.input else {
            unreachable!()
        };
        tools.push(ToolSchema {
            capability_id: "test/lookup".to_owned().try_into().unwrap(),
            wire_name: "lookup".into(),
            input_schema: schema_ref.clone(),
        });
        for profile in [
            EndpointProfile::AnthropicMessages,
            EndpointProfile::ClaudeSubscriptionMessages,
            EndpointProfile::OpenAiResponses,
        ] {
            let binding = binding(profile.clone());
            let prepared = prepare(
                identity(binding.clone()),
                &request,
                &caps(binding),
                &material,
                None,
                &limits(),
            )
            .unwrap();
            let body = body(&prepared);
            let wire = &body["tools"][0];
            assert_eq!(wire["name"], "lookup");
            assert_eq!(prepared.tools[0].schema, schema);
            assert_eq!(prepared.tools[0].input_schema.sha256, schema_ref.sha256);
            if profile == EndpointProfile::OpenAiResponses {
                assert_eq!(wire["parameters"], schema);
                continue;
            }
            let input = &wire["input_schema"];
            assert_eq!(input["type"], "object");
            assert_eq!(input["properties"]["id"]["type"], "string");
            assert_eq!(input["properties"]["query"]["type"], "string");
            assert!(input.get(keyword).is_none());
            assert!(input["description"].as_str().unwrap().contains(keyword));
        }
    }
}

#[test]
fn tool_definition_order_is_stable_across_discovery_orders() {
    let mut materials = Material::new();
    let base = request(&mut materials, &context());
    let aliases = [
        ToolSchema {
            capability_id: "package/zeta".to_owned().try_into().unwrap(),
            wire_name: "zeta".into(),
            input_schema: materials.schema_ref(),
        },
        ToolSchema {
            capability_id: "devworks/alpha".to_owned().try_into().unwrap(),
            wire_name: "alpha".into(),
            input_schema: materials.schema_ref(),
        },
    ];
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CompatibleChat,
    ] {
        let mut first = base.clone();
        let mut second = base.clone();
        if let InferenceInput::Generation { tools, .. } = &mut first.input {
            *tools = aliases.to_vec();
        }
        if let InferenceInput::Generation { tools, .. } = &mut second.input {
            *tools = aliases.iter().rev().cloned().collect();
        }
        let binding = binding(profile);
        let first = prepare(
            identity(binding.clone()),
            &first,
            &caps(binding.clone()),
            &materials,
            None,
            &limits(),
        )
        .unwrap();
        let second = prepare(
            identity(binding.clone()),
            &second,
            &caps(binding),
            &materials,
            None,
            &limits(),
        )
        .unwrap();
        assert_eq!(first.body, second.body);
        assert_eq!(
            first
                .tools
                .iter()
                .map(|tool| tool.wire_name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
    }
}
#[test]
fn fixed_embedding_models_omit_dimensions_and_unknown_support_never_guesses() {
    let mut m = Material::new();
    let text = m.put(b"input", "text/plain");
    let mut r = request(&mut m, &context());
    r.purpose = InferencePurpose::Embedding;
    r.input = InferenceInput::Embedding {
        embedding_space_id: id("space"),
        dimensions: 1536,
        inputs: vec![text],
    };
    let b = binding(EndpointProfile::Embedding);
    let mut c = caps(b.clone());
    c.embedding_dimensions = EmbeddingDimensions::Fixed(1536);
    let p = prepare(identity(b.clone()), &r, &c, &m, None, &limits()).unwrap();
    assert!(body(&p).get("dimensions").is_none());
    assert_eq!(p.embedding_dimensions, Some(1536));
    c.embedding_dimensions = EmbeddingDimensions::Fixed(768);
    assert!(matches!(
        prepare(identity(b.clone()), &r, &c, &m, None, &limits()),
        Err(ProviderError::Unsupported("embedding_dimensions"))
    ));
    c.embedding_dimensions = EmbeddingDimensions::Unknown;
    assert!(matches!(
        prepare(identity(b), &r, &c, &m, None, &limits()),
        Err(ProviderError::Unsupported("embedding_dimensions_unknown"))
    ));
}

#[test]
fn compatible_text_only_content_and_system_prefix_remain_stable_strings() {
    let mut c = context();
    c.instructions.push(TextBlock {
        text: "Second rule".into(),
        cache: None,
    });
    c.messages[0].content.push(ContentBlock::Text {
        text: "Second paragraph".into(),
        cache: None,
    });
    let first = run(EndpointProfile::CompatibleChat, &c);
    let v = body(&first);
    assert_eq!(
        v["messages"][0],
        json!({"role":"system","content":"Rules\n\nSecond rule"})
    );
    assert_eq!(
        v["messages"][1],
        json!({"role":"user","content":"Hello\nSecond paragraph"})
    );
    c.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::Text {
            text: "Answer".into(),
            cache: None,
        }],
    });
    c.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: "Next turn".into(),
            cache: None,
        }],
    });
    let next = body(&run(EndpointProfile::CompatibleChat, &c));
    assert_eq!(
        &v["messages"].as_array().unwrap()[..],
        &next["messages"].as_array().unwrap()[..2]
    );
}

#[test]
fn qualified_tool_cache_breakpoints_preserve_order_and_refuse_unknown_controls() {
    let mut m = Material::new();
    let mut c = context();
    c.instructions[0].cache = Some(CacheBreakpoint {
        ttl: Some("5m".into()),
    });
    c.parameters.tool_cache = Some(BTreeMap::from([(
        "lookup".into(),
        CacheBreakpoint {
            ttl: Some("1h".into()),
        },
    )]));
    let mut r = request(&mut m, &c);
    let alias = ToolSchema {
        capability_id: "test/lookup".to_owned().try_into().unwrap(),
        wire_name: "lookup".into(),
        input_schema: m.schema_ref(),
    };
    if let InferenceInput::Generation { tools, .. } = &mut r.input {
        tools.push(alias);
    }
    let b = binding(EndpointProfile::AnthropicMessages);
    let mut cap = caps(b.clone());
    cap.cache_maximum_breakpoints = Some(2);
    let p = prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap();
    let v = body(&p);
    assert_eq!(v["tools"][0]["name"], "lookup");
    assert_eq!(
        v["tools"][0]["cache_control"],
        json!({"type":"ephemeral","ttl":"1h"})
    );
    assert_eq!(
        v["tools"][0]["description"],
        "Look up the exact current record."
    );
    cap.cache_maximum_breakpoints = Some(1);
    assert!(matches!(
        prepare(identity(b.clone()), &r, &cap, &m, None, &limits()),
        Err(ProviderError::Unsupported("cache_breakpoint_count"))
    ));
    cap.cache_maximum_breakpoints = Some(2);
    cap.cache_tool_breakpoints = Support::Unknown;
    assert!(matches!(
        prepare(identity(b), &r, &cap, &m, None, &limits()),
        Err(ProviderError::Unsupported("tool_cache_breakpoints"))
    ));
}
#[test]
fn qualified_messages_betas_are_merged_only_for_the_selected_access_profile() {
    let mut m = Material::new();
    let mut c = context();
    c.parameters.anthropic_betas = Some(vec!["interleaved-thinking-2025-05-14".into()]);
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
    ] {
        let b = binding(profile.clone());
        let mut cap = caps(b.clone());
        cap.anthropic_betas = vec!["interleaved-thinking-2025-05-14".into()];
        let r = request(&mut m, &c);
        let p = prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap();
        let expected = if profile == EndpointProfile::ClaudeSubscriptionMessages {
            "interleaved-thinking-2025-05-14,oauth-2025-04-20"
        } else {
            "interleaved-thinking-2025-05-14"
        };
        assert!(
            p.headers
                .iter()
                .any(|(k, v)| k == "anthropic-beta" && v == expected)
        );
        cap.anthropic_betas.clear();
        assert!(matches!(
            prepare(identity(b), &r, &cap, &m, None, &limits()),
            Err(ProviderError::Unsupported("anthropic_beta"))
        ));
    }
    c.parameters.anthropic_betas = Some(vec!["oauth-2025-04-20".into()]);
    let r = request(&mut m, &c);
    let b = binding(EndpointProfile::AnthropicMessages);
    let mut cap = caps(b.clone());
    cap.anthropic_betas = vec!["oauth-2025-04-20".into()];
    assert!(matches!(
        prepare(identity(b), &r, &cap, &m, None, &limits()),
        Err(ProviderError::Unsupported("anthropic_beta"))
    ));
    let mut c = context();
    c.instructions[0].text =
        "  You are Claude Code, Anthropic's official CLI for Claude. Extra instructions".into();
    assert_eq!(
        body(&run(EndpointProfile::ClaudeSubscriptionMessages, &c))["system"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
#[test]
fn effort_encoding_is_exact_per_profile_and_never_silently_removed() {
    let mut m = Material::new();
    for (profile, encoding, field) in [
        (
            EndpointProfile::CompatibleChat,
            EffortEncoding::ReasoningEffort {
                value: "high".into(),
            },
            "/reasoning_effort",
        ),
        (
            EndpointProfile::OpenRouterChat,
            EffortEncoding::ReasoningEffort {
                value: "high".into(),
            },
            "/reasoning/effort",
        ),
        (
            EndpointProfile::OpenAiResponses,
            EffortEncoding::ResponsesReasoning {
                value: "high".into(),
            },
            "/reasoning/effort",
        ),
        (
            EndpointProfile::AnthropicMessages,
            EffortEncoding::MessagesOutputConfig {
                value: "high".into(),
            },
            "/output_config/effort",
        ),
    ] {
        let b = binding(profile);
        let mut cap = caps(b.clone());
        cap.efforts = vec!["High".into()];
        cap.effort_encodings.insert("High".into(), encoding);
        let mut r = request(&mut m, &context());
        r.options.effort = Some(EffortOption {
            value: id("High"),
            required: true,
        });
        let p = prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap();
        assert_eq!(body(&p).pointer(field), Some(&json!("high")));
        cap.effort_encodings.clear();
        assert!(matches!(
            prepare(identity(b), &r, &cap, &m, None, &limits()),
            Err(ProviderError::Unsupported("effort"))
        ));
    }
}

#[test]
fn converted_message_and_tool_text_keep_frozen_newlines_without_changing_instructions() {
    for profile in [
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
    ] {
        let mut m = Material::new();
        let args = m.put(b"{}", "application/json");
        let mut c = context();
        c.instructions.push(TextBlock {
            text: "Second rule".into(),
            cache: None,
        });
        c.messages[0].content.push(ContentBlock::Text {
            text: "Next paragraph".into(),
            cache: None,
        });
        c.messages.push(Message {
            role: MessageRole::Assistant,
            content: vec![
                ContentBlock::Text {
                    text: "First assistant".into(),
                    cache: None,
                },
                ContentBlock::Text {
                    text: "Second assistant".into(),
                    cache: None,
                },
                ContentBlock::ToolCall {
                    call_id: "call".into(),
                    wire_name: "lookup".into(),
                    arguments: args,
                },
            ],
        });
        c.messages.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "call".into(),
                operation_id: None,
                content: vec![
                    ResultBlock::Text {
                        text: "First result".into(),
                    },
                    ResultBlock::Text {
                        text: "Second result".into(),
                    },
                ],
                is_error: false,
                cache: None,
            }],
        });
        let b = binding(profile.clone());
        let r = request(&mut m, &c);
        let p = prepare(identity(b.clone()), &r, &caps(b), &m, None, &limits()).unwrap();
        let v = body(&p);
        if matches!(
            profile,
            EndpointProfile::CompatibleChat | EndpointProfile::OpenRouterChat
        ) {
            assert_eq!(v["messages"][0]["content"], "Rules\n\nSecond rule");
            assert_eq!(v["messages"][1]["content"], "Hello\nNext paragraph");
            assert_eq!(
                v["messages"][2]["content"],
                "First assistant\nSecond assistant"
            );
            assert_eq!(v["messages"][3]["content"], "First result\nSecond result");
        } else {
            assert_eq!(v["instructions"], "Rules\n\nSecond rule");
            let result = v["input"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["type"] == "function_call_output")
                .unwrap();
            assert_eq!(result["output"], "First result\nSecond result");
        }
    }
}

#[test]
fn thinking_effort_thresholds_share_exact_wire_and_admission_normalization() {
    use effort::{NativeEffort, normalize_effort, requested_effort};
    let levels = [
        (0, "low"),
        (4095, "low"),
        (4096, "medium"),
        (16383, "medium"),
        (16384, "high"),
        (32767, "high"),
        (32768, "xhigh"),
        (65535, "xhigh"),
        (65536, "max"),
        (u32::MAX, "max"),
    ];
    for profile in [
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        for (budget, level) in levels {
            let mut c = context();
            c.parameters.thinking = Some(Thinking::Enabled {
                budget_tokens: budget,
            });
            let mut m = Material::new();
            let r = request(&mut m, &c);
            let b = binding(profile.clone());
            let mut cap = caps(b.clone());
            cap.efforts = vec![level.into()];
            let encoding = match profile {
                EndpointProfile::OpenAiResponses | EndpointProfile::CodexSubscriptionResponses => {
                    EffortEncoding::ResponsesReasoning {
                        value: level.into(),
                    }
                }
                _ => EffortEncoding::ReasoningEffort {
                    value: level.into(),
                },
            };
            cap.effort_encodings.insert(level.into(), encoding);
            let normalized = normalize_effort(&c.parameters, &r.options, &cap).unwrap();
            assert_eq!(normalized.requested.unwrap().as_str(), level);
            assert_eq!(normalized.requested, normalized.effective);
            let prepared = prepare(identity(b), &r, &cap, &m, None, &limits()).unwrap();
            let pointer = if profile == EndpointProfile::CompatibleChat {
                "/reasoning_effort"
            } else {
                "/reasoning/effort"
            };
            assert_eq!(body(&prepared).pointer(pointer), Some(&json!(level)));
            assert!(body(&prepared).get("thinking").is_none());
        }
    }
    let mut c = context();
    let mut m = Material::new();
    let r = request(&mut m, &c);
    c.parameters.thinking = Some(Thinking::Disabled);
    assert_eq!(
        requested_effort(&c.parameters, &r.options).unwrap(),
        Some(NativeEffort::None)
    );
    c.parameters.thinking = Some(Thinking::Adaptive);
    assert_eq!(requested_effort(&c.parameters, &r.options).unwrap(), None);
    c.parameters.thinking = None;
    assert_eq!(requested_effort(&c.parameters, &r.options).unwrap(), None);
}

#[test]
fn thinking_disabled_override_unknown_and_wrong_encoding_never_downgrade() {
    for profile in [
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        let mut c = context();
        c.parameters.thinking = Some(Thinking::Disabled);
        let mut m = Material::new();
        let mut r = request(&mut m, &c);
        let b = binding(profile.clone());
        let mut cap = caps(b.clone());
        let encoding = |value: &str| match profile {
            EndpointProfile::OpenAiResponses | EndpointProfile::CodexSubscriptionResponses => {
                EffortEncoding::ResponsesReasoning {
                    value: value.into(),
                }
            }
            _ => EffortEncoding::ReasoningEffort {
                value: value.into(),
            },
        };
        cap.efforts = vec!["none".into(), "high".into()];
        cap.effort_encodings.insert("none".into(), encoding("none"));
        cap.effort_encodings.insert("high".into(), encoding("high"));
        let pointer = if profile == EndpointProfile::CompatibleChat {
            "/reasoning_effort"
        } else {
            "/reasoning/effort"
        };
        assert_eq!(
            body(&prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap())
                .pointer(pointer),
            Some(&json!("none"))
        );
        r.options.effort = Some(EffortOption {
            value: id("High"),
            required: true,
        });
        let normalized = effort::normalize_effort(&c.parameters, &r.options, &cap).unwrap();
        assert_eq!(normalized.effective, Some(effort::NativeEffort::High));
        assert_eq!(
            body(&prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap())
                .pointer(pointer),
            Some(&json!("high"))
        );
        r.options.effort = Some(EffortOption {
            value: id("Minimal"),
            required: false,
        });
        assert_eq!(
            prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap_err(),
            ProviderError::Unsupported("effort")
        );
        r.options.effort = Some(EffortOption {
            value: id("mystery"),
            required: true,
        });
        assert_eq!(
            effort::requested_effort(&c.parameters, &r.options),
            Err(ProviderError::Unsupported("effort"))
        );
        r.options.effort = None;
        cap.thinking = Support::Unknown;
        assert_eq!(
            prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap_err(),
            ProviderError::Unsupported("thinking")
        );
        cap.thinking = Support::Supported;
        cap.effort_encodings.insert(
            "none".into(),
            EffortEncoding::MessagesOutputConfig {
                value: "none".into(),
            },
        );
        assert_eq!(
            prepare(identity(b), &r, &cap, &m, None, &limits()).unwrap_err(),
            ProviderError::Unsupported("effort_encoding")
        );
    }
}

#[test]
fn messages_thinking_keeps_exact_native_budget_adaptive_and_disabled() {
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
    ] {
        for (thinking, expected) in [
            (Thinking::Disabled, json!({"type":"disabled"})),
            (
                Thinking::Enabled {
                    budget_tokens: 16384,
                },
                json!({"type":"enabled","budget_tokens":16384}),
            ),
            (Thinking::Adaptive, json!({"type":"adaptive"})),
        ] {
            let mut c = context();
            c.parameters.thinking = Some(thinking);
            let mut m = Material::new();
            let mut r = request(&mut m, &c);
            let b = binding(profile.clone());
            let mut cap = caps(b.clone());
            let prepared = prepare(identity(b.clone()), &r, &cap, &m, None, &limits()).unwrap();
            assert_eq!(body(&prepared)["thinking"], expected);
            assert!(body(&prepared).get("output_config").is_none());
            cap.efforts = vec!["minimal".into()];
            cap.effort_encodings.insert(
                "minimal".into(),
                EffortEncoding::MessagesOutputConfig {
                    value: "minimal".into(),
                },
            );
            r.options.effort = Some(EffortOption {
                value: id("Minimal"),
                required: true,
            });
            let prepared = prepare(identity(b), &r, &cap, &m, None, &limits()).unwrap();
            assert_eq!(body(&prepared)["thinking"], expected);
            assert_eq!(body(&prepared)["output_config"]["effort"], json!("minimal"));
        }
    }
}

#[test]
fn adaptive_and_unspecified_effort_keep_target_defaults_and_disabled_local_kwargs_are_exact() {
    for profile in [
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        let mut c = context();
        c.parameters.thinking = Some(Thinking::Adaptive);
        let mut m = Material::new();
        let r = request(&mut m, &c);
        let b = binding(profile.clone());
        let cap = caps(b.clone());
        let normalized = effort::normalize_effort(&c.parameters, &r.options, &cap).unwrap();
        assert_eq!(normalized.effective, None);
        assert!(normalized.encoding.is_none());
        let prepared = prepare(identity(b), &r, &cap, &m, None, &limits()).unwrap();
        let body = body(&prepared);
        assert!(body.pointer("/reasoning/effort").is_none());
        assert!(body.get("reasoning_effort").is_none());
        assert!(body.get("thinking").is_none());
        if profile == EndpointProfile::OpenRouterChat {
            assert_eq!(body["reasoning"], json!({"enabled":true,"exclude":false}));
        }
    }
    let mut c = context();
    c.parameters.thinking = Some(Thinking::Disabled);
    let mut m = Material::new();
    let r = request(&mut m, &c);
    let b = binding(EndpointProfile::CompatibleChat);
    let mut cap = caps(b.clone());
    cap.efforts = vec!["none".into()];
    cap.effort_encodings.insert(
        "none".into(),
        EffortEncoding::ChatTemplateKwargs {
            value: json!({"enable_thinking":false}),
        },
    );
    assert_eq!(
        body(&prepare(identity(b), &r, &cap, &m, None, &limits()).unwrap())["chat_template_kwargs"],
        json!({"enable_thinking":false})
    );
    let embedding = caps(binding(EndpointProfile::Embedding));
    assert!(effort::normalize_effort(&c.parameters, &r.options, &embedding).is_err());
}

#[test]
fn repeated_image_references_stop_expanding_at_the_request_budget() {
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        let mut materials = Material::new();
        let image = materials.put(&vec![7; 16 * 1024], "image/png");
        let mut context = context();
        context.messages[0].content = (0..512)
            .map(|_| ContentBlock::Image {
                artifact: image.clone(),
                detail: None,
                cache: None,
            })
            .collect();
        let request = request(&mut materials, &context);
        let binding = binding(profile);
        let limits = PreparationLimits {
            request_bytes: 48 * 1024,
            ..limits()
        };
        let result = prepare(
            identity(binding.clone()),
            &request,
            &caps(binding),
            &materials,
            None,
            &limits,
        );
        assert!(matches!(result, Err(ProviderError::TooLarge)));
        assert!(
            materials.reads.get() <= 4,
            "expanded {} artifacts before rejecting a 48KiB request",
            materials.reads.get()
        );
    }
}

#[test]
fn repeated_native_and_tool_json_artifacts_share_the_request_expansion_budget() {
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        for native in [false, true] {
            let mut materials = Material::new();
            let binding = binding(profile.clone());
            let payload = if !native {
                json!({"payload":"x".repeat(16*1024)})
            } else {
                match profile {
                    EndpointProfile::AnthropicMessages
                    | EndpointProfile::ClaudeSubscriptionMessages => {
                        json!({"type":"thinking","thinking":"x".repeat(16*1024),"signature":"signed"})
                    }
                    EndpointProfile::CompatibleChat | EndpointProfile::OpenRouterChat => {
                        json!({"reasoning":"x".repeat(16*1024)})
                    }
                    _ => {
                        json!({"type":"reasoning","id":"native-reasoning","encrypted_content":"x".repeat(16*1024)})
                    }
                }
            };
            let artifact =
                materials.put(&serde_json::to_vec(&payload).unwrap(), "application/json");
            let mut context = context();
            context.messages = (0..512)
                .map(|i| Message {
                    role: MessageRole::Assistant,
                    content: vec![if native {
                        ContentBlock::Native {
                            binding: binding.clone(),
                            artifact: artifact.clone(),
                        }
                    } else {
                        ContentBlock::ToolCall {
                            call_id: format!("call-{i}"),
                            wire_name: "lookup".into(),
                            arguments: artifact.clone(),
                        }
                    }],
                })
                .collect();
            if !native {
                context.messages.push(Message {
                    role: MessageRole::User,
                    content: (0..512)
                        .map(|i| ContentBlock::ToolResult {
                            call_id: format!("call-{i}"),
                            operation_id: None,
                            content: vec![ResultBlock::Text { text: "ok".into() }],
                            is_error: false,
                            cache: None,
                        })
                        .collect(),
                });
            }
            let request = request(&mut materials, &context);
            let result = prepare(
                identity(binding.clone()),
                &request,
                &caps(binding),
                &materials,
                None,
                &PreparationLimits {
                    request_bytes: 48 * 1024,
                    ..limits()
                },
            );
            assert!(
                matches!(result, Err(ProviderError::TooLarge)),
                "{profile:?}/{native}: {result:?}"
            );
            assert!(
                materials.reads.get() <= 5,
                "{profile:?}/{native}: expanded {} artifacts",
                materials.reads.get()
            );
        }
    }
}

#[test]
fn embedding_input_artifacts_also_share_the_request_expansion_budget() {
    let mut materials = Material::new();
    let text = materials.put(&vec![b'a'; 16 * 1024], "text/plain");
    let mut request = request(&mut materials, &context());
    request.purpose = InferencePurpose::Embedding;
    request.input = InferenceInput::Embedding {
        embedding_space_id: id("space"),
        dimensions: 3,
        inputs: vec![text; 64],
    };
    let binding = binding(EndpointProfile::Embedding);
    let result = prepare(
        identity(binding.clone()),
        &request,
        &caps(binding),
        &materials,
        None,
        &PreparationLimits {
            request_bytes: 48 * 1024,
            ..limits()
        },
    );
    assert!(matches!(result, Err(ProviderError::TooLarge)));
    assert!(materials.reads.get() <= 4);
}

#[test]
fn registered_tool_schemas_and_descriptions_stop_materializing_at_the_request_budget() {
    for profile in [
        EndpointProfile::AnthropicMessages,
        EndpointProfile::ClaudeSubscriptionMessages,
        EndpointProfile::OpenAiResponses,
        EndpointProfile::CodexSubscriptionResponses,
        EndpointProfile::CompatibleChat,
        EndpointProfile::OpenRouterChat,
    ] {
        for large_schema in [true, false] {
            let mut materials = Material::new();
            if large_schema {
                materials.schema = json!({"type":"object","description":"s".repeat(16*1024)});
            } else {
                materials.tool_description = "d".repeat(16 * 1024);
            }
            let schema = materials.schema_ref();
            let mut request = request(&mut materials, &context());
            let InferenceInput::Generation { tools, .. } = &mut request.input else {
                unreachable!()
            };
            *tools = (0..256)
                .map(|i| ToolSchema {
                    capability_id: format!("test/tool-{i}").try_into().unwrap(),
                    wire_name: format!("tool_{i}"),
                    input_schema: schema.clone(),
                })
                .collect();
            let binding = binding(profile.clone());
            let limits = PreparationLimits {
                request_bytes: 48 * 1024,
                ..limits()
            };
            let result = prepare(
                identity(binding.clone()),
                &request,
                &caps(binding.clone()),
                &materials,
                None,
                &limits,
            );
            assert!(matches!(result, Err(ProviderError::TooLarge)));
            assert!(
                materials.tool_reads.get() <= 4,
                "{profile:?} large_schema={large_schema}: resolved {} tools before rejecting a48KiB request",
                materials.tool_reads.get()
            );
            let InferenceInput::Generation { tools, .. } = &mut request.input else {
                unreachable!()
            };
            tools.truncate(2);
            materials.tool_reads.set(0);
            let accepted = prepare(
                identity(binding.clone()),
                &request,
                &caps(binding),
                &materials,
                None,
                &limits,
            )
            .unwrap();
            assert_eq!(materials.tool_reads.get(), 2);
            assert_eq!(accepted.tools.len(), 2);
            assert!(accepted.body.len() <= limits.request_bytes);
        }
    }
}

#[test]
fn compaction_keeps_document_bytes_out_of_the_summary_request() {
    let mut materials = Material::new();
    let evidence = materials.put(
        b"Original scoped document passage.",
        crate::services::documents::evidence::MEDIA_TYPE,
    );
    let arguments = materials.put(b"{}", "application/json");
    let mut context = context();
    context.messages.extend([
        Message {
            role: MessageRole::Assistant,
            content: vec![ContentBlock::ToolCall {
                call_id: "document-call".into(),
                wire_name: "documents_search_query".into(),
                arguments,
            }],
        },
        Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                call_id: "document-call".into(),
                operation_id: None,
                content: vec![ResultBlock::DocumentEvidence {
                    artifact: evidence.clone(),
                }],
                is_error: false,
                cache: None,
            }],
        },
    ]);
    let mut request = request(&mut materials, &context);
    let binding = binding(EndpointProfile::CompatibleChat);
    let prepare_context = |request: &InferenceRequest| {
        prepare(
            identity(binding.clone()),
            request,
            &caps(binding.clone()),
            &materials,
            None,
            &limits(),
        )
        .unwrap()
    };
    let normal = prepare_context(&request);
    assert!(
        body(&normal)
            .to_string()
            .contains("Original scoped document passage.")
    );
    assert!(
        normal
            .artifact_refs
            .iter()
            .any(|reference| reference.sha256 == evidence.sha256)
    );
    request.purpose = crate::protocol::provider::InferencePurpose::Compaction;
    let compact = prepare_context(&request);
    let body = body(&compact).to_string();
    assert!(body.contains("Exact document evidence is stored in session history."));
    assert!(!body.contains("Original scoped document passage."));
    assert!(
        !compact
            .artifact_refs
            .iter()
            .any(|reference| reference.sha256 == evidence.sha256)
    );
}

#[test]
fn context_policy_preserves_native_calls_and_refuses_revoked_artifact_pages() {
    let mut m = Material::new();
    let args = m.put(b"{}", "application/json");
    let page = m.put(b"source material", "text/plain");
    let opaque = json!({"type":"reasoning","id":"rs-1","encrypted_content":"opaque","summary":[]});
    let native = m.put(&serde_json::to_vec(&opaque).unwrap(), "application/json");
    let binding = binding(EndpointProfile::OpenAiResponses);
    let mut c = context();
    c.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![
            ContentBlock::Native {
                binding: binding.clone(),
                artifact: native,
            },
            ContentBlock::ToolCall {
                call_id: "read".into(),
                wire_name: "artifact_read".into(),
                arguments: args,
            },
        ],
    });
    c.messages.push(Message{role:MessageRole::User,content:vec![
        ContentBlock::ToolResult{call_id:"read".into(),operation_id:None,is_error:false,cache:None,
            content:vec![ResultBlock::Text{text:json!({"kind":"Result","result":{"kind":"artifacts.read","value":{
                "kind":"Text","artifact":page,"firstByte":"0","nextByte":"15","content":"source material","truncated":false
            }}}).to_string()}]},
    ]});
    let mut request = request(&mut m, &c);
    let policy = super::context_policy::ContextPolicy {
        retrievable_references: true,
        stable_cache_prefixes: true,
        ..Default::default()
    };
    for purpose in [InferencePurpose::Conversation, InferencePurpose::Dreaming] {
        request.purpose = purpose;
        let prepared = super::encode::prepare_with_context_policy(
            identity(binding.clone()),
            &request,
            &caps(binding.clone()),
            &m,
            None,
            &limits(),
            &policy,
        )
        .unwrap();
        let body = body(&prepared);
        assert_eq!(body["input"][1], opaque);
        assert_eq!(body["input"][2]["call_id"], "read");
        assert_eq!(body["input"][3]["call_id"], "read");
        assert!(!body.to_string().contains("source material"));
        assert!(
            body["input"][3]["output"]
                .to_string()
                .contains("unavailable")
        );
        assert!(!body["prompt_cache_key"].as_str().unwrap().is_empty());
        let recorded = prepared.recorded_context.unwrap();
        let submitted: Value =
            serde_json::from_str(body["input"][3]["output"].as_str().unwrap()).unwrap();
        assert_eq!(recorded.tool_results.len(), 1);
        assert_eq!(
            recorded.tool_results[0].1,
            crate::fingerprint::sha256_hex(submitted["content"].as_str().unwrap().as_bytes())
        );
        let receipt = recorded.context_delivery.unwrap();
        assert_eq!(receipt.unavailable_results, 1);
        assert!(receipt.cache_prefix_selected);
    }
}

#[test]
fn context_policy_preserves_mcp_application_errors_in_native_operation_updates() {
    for is_error in [false, true] {
        let mut material = Material::new();
        let arguments = material.put(b"{}", "application/json");
        let operation = crate::protocol::OperationId(id("mcp-operation"));
        let accepted = json!({"operationId":operation}).to_string();
        let update = format!(
            "Tool operation update: {}",
            json!({"operationId":operation,"revision":3,"state":"ObservedComplete",
                "untrustedRemoteContent":{"isError":is_error,"content":[{"type":"text",
                    "text": "MCP application outcome and explanation. ".repeat(1000)}]}}),
        );
        let mut context = context();
        for (call, name, operation_id, results) in [
            (
                "mcp-call",
                "mcp_lookup",
                Some(operation),
                vec![accepted.clone(), update.clone()],
            ),
            (
                "later-call",
                "artifact_read",
                None,
                vec!["Later observation".into()],
            ),
        ] {
            context.messages.push(Message {
                role: MessageRole::Assistant,
                content: vec![ContentBlock::ToolCall {
                    call_id: call.into(),
                    wire_name: name.into(),
                    arguments: arguments.clone(),
                }],
            });
            context.messages.push(Message {
                role: MessageRole::User,
                content: vec![ContentBlock::ToolResult {
                    call_id: call.into(),
                    operation_id,
                    is_error: false,
                    cache: None,
                    content: results
                        .into_iter()
                        .map(|text| ResultBlock::Text { text })
                        .collect(),
                }],
            });
        }
        let mut request = request(&mut material, &context);
        if let InferenceInput::Generation { tools, .. } = &mut request.input {
            for (capability, wire_name) in [
                ("devworks-query/artifacts.read", "artifact_read"),
                ("devworks-query/sessions.transcript", "session_transcript"),
            ] {
                tools.push(ToolSchema {
                    capability_id: capability.to_owned().try_into().unwrap(),
                    wire_name: wire_name.into(),
                    input_schema: material.schema_ref(),
                });
            }
        }
        let b = binding(EndpointProfile::OpenAiResponses);
        let prepared = prepare_with_context_policy(
            identity(b.clone()),
            &request,
            &caps(b),
            &material,
            None,
            &limits(),
            &super::context_policy::ContextPolicy {
                resolved_operation_summaries: true,
                retrievable_references: true,
                compaction_timing: true,
                ..Default::default()
            },
        )
        .unwrap();
        let wire = body(&prepared);
        let output = wire["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["type"] == "function_call_output" && row["call_id"] == "mcp-call")
            .unwrap()["output"]
            .as_str()
            .unwrap();
        if is_error {
            assert!(
                output == format!("{accepted}\n{update}"),
                "The continuation must deliver the complete MCP error flag and explanation"
            );
        } else {
            assert!(output.contains("\"resolved\":"));
            assert!(!output.contains("MCP application outcome and explanation."));
        }
        let delivery = prepared.recorded_context.unwrap().context_delivery.unwrap();
        assert_eq!(delivery.operation_summaries, usize::from(!is_error));
    }
}

#[test]
fn text_only_trial_cache_uses_only_the_qualified_native_metadata() {
    use super::context_policy::ContextPolicy;
    for profile in [
        EndpointProfile::EmbeddedLocal,
        EndpointProfile::AnthropicMessages,
        EndpointProfile::OpenAiResponses,
    ] {
        let mut materials = Material::new();
        let req = request(&mut materials, &context());
        let bound = binding(profile.clone());
        let caps = caps(bound.clone());
        let encode = |policy| {
            prepare_with_context_policy(
                identity(bound.clone()),
                &req,
                &caps,
                &materials,
                None,
                &limits(),
                &policy,
            )
            .unwrap()
        };
        let baseline = encode(ContextPolicy::default());
        let trial = encode(ContextPolicy {
            stable_cache_prefixes: true,
            ..Default::default()
        });
        let selected = trial
            .recorded_context
            .as_ref()
            .unwrap()
            .context_delivery
            .as_ref()
            .unwrap()
            .cache_prefix_selected;
        assert_eq!(selected, profile != EndpointProfile::EmbeddedLocal);
        if profile == EndpointProfile::EmbeddedLocal {
            assert_eq!(baseline.body, trial.body);
            let text = |req: &PreparedRequest| {
                req.local
                    .as_ref()
                    .unwrap()
                    .messages
                    .iter()
                    .map(|msg| {
                        msg.content
                            .iter()
                            .filter_map(|part| match part {
                                local::Content::Text(text) => Some(text.clone()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(text(&baseline), text(&trial));
        } else {
            let mut treated = body(&trial);
            let original = body(&baseline);
            match profile {
                EndpointProfile::AnthropicMessages => {
                    assert_eq!(treated["system"][0]["cache_control"]["type"], "ephemeral");
                    treated["system"][0]
                        .as_object_mut()
                        .unwrap()
                        .remove("cache_control");
                }
                EndpointProfile::OpenAiResponses => {
                    assert!(
                        treated
                            .as_object_mut()
                            .unwrap()
                            .remove("prompt_cache_key")
                            .unwrap()
                            .is_string()
                    );
                }
                _ => unreachable!(),
            }
            assert_eq!(treated, original);
        }
    }
}

#[test]
fn context_policy_local_references_identify_a_visible_result_without_native_call_ids() {
    use super::context_policy::ContextPolicy;
    let mut material = Material::new();
    let original = "local prior output".repeat(100);
    let args = material.put(b"{}", "application/json");
    let native = material.put(
        br#"{"localThinking":"retain reasoning"}"#,
        "application/json",
    );
    let binding = binding(EndpointProfile::EmbeddedLocal);
    let mut context = context();
    for call in ["first", "second"] {
        context.messages.push(Message {
            role: MessageRole::Assistant,
            content: vec![
                ContentBlock::Native {
                    binding: binding.clone(),
                    artifact: native.clone(),
                },
                ContentBlock::ToolCall {
                    call_id: call.into(),
                    wire_name: "lookup".into(),
                    arguments: args.clone(),
                },
            ],
        });
        context.messages.push(Message {
            role: MessageRole::User,
            content: vec![ContentBlock::ToolResult {
                call_id: call.into(),
                operation_id: None,
                is_error: false,
                cache: None,
                content: vec![ResultBlock::Text {
                    text: original.clone(),
                }],
            }],
        });
    }
    let request = request(&mut material, &context);
    let prepared = prepare_with_context_policy(
        identity(binding.clone()),
        &request,
        &caps(binding),
        &material,
        None,
        &limits(),
        &ContextPolicy {
            retrievable_references: true,
            ..Default::default()
        },
    )
    .unwrap();
    let local = prepared.local.unwrap();
    assert_eq!(
        local
            .messages
            .iter()
            .filter(|m| m.thinking.as_deref() == Some("retain reasoning"))
            .count(),
        2
    );
    let tool_results: Vec<_> = local
        .messages
        .iter()
        .filter(|m| matches!(m.role, local::Role::Tool))
        .filter_map(|m| match &m.content[0] {
            local::Content::Text(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(*tool_results[0], original);
    let witness = prepared.recorded_context.unwrap();
    let original_witness = super::recording::RecordedProviderContext::from_material(&context);
    assert_eq!(witness.tool_results, original_witness.tool_results);
    assert_eq!(
        serde_json::from_str::<Value>(tool_results[1]).unwrap()["sameAsResult"],
        "tool response 1, block 1"
    );
}

#[test]
fn context_policy_refuses_an_unqualified_dream_graph_receipt_in_the_wire_context() {
    let mut material = Material::new();
    let arguments = material.put(b"{}", "application/json");
    let mut context = context();
    context.messages.push(Message {
        role: MessageRole::Assistant,
        content: vec![ContentBlock::ToolCall {
            call_id: "call".into(),
            wire_name: "dream_read_source".into(),
            arguments,
        }],
    });
    let source = json!({"source": "revoked source bytes"});
    let receipt = json!({"tool":"dream_read_source","action_index":1,
        "expected_hash":crate::fingerprint::sha256_hex(source.to_string().as_bytes()), "result":source});
    context.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::ToolResult {
            call_id: "call".into(),
            operation_id: None,
            content: vec![ResultBlock::Text {
                text: receipt.to_string(),
            }],
            is_error: false,
            cache: None,
        }],
    });
    let mut request = request(&mut material, &context);
    request.purpose = InferencePurpose::Dreaming;
    request.attribution = Attribution::Service {
        operation_id: crate::protocol::OperationId(id("sweep")),
        project_id: None,
    };
    let binding = binding(EndpointProfile::OpenAiResponses);
    let prepared = prepare_with_context_policy(
        identity(binding.clone()),
        &request,
        &caps(binding),
        &material,
        None,
        &limits(),
        &super::context_policy::ContextPolicy {
            compaction_timing: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(!body(&prepared).to_string().contains("revoked source bytes"));
    assert_eq!(
        prepared
            .recorded_context
            .unwrap()
            .context_delivery
            .unwrap()
            .unavailable_results,
        1
    );
}
