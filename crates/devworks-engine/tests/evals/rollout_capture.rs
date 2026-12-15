use super::*;
use core_llm::{
    ChatMlTemplate, ChatTemplate, Content as LlmContent, Message as LlmMessage,
    RenderOptions as LlmRenderOptions, Role as LlmRole, ToolCall as LlmToolCall,
    ToolSpec as LlmToolSpec,
};
use devworks_adapters::storage::sqlite::DATABASE_FILE;
use devworks_core::{
    authority::redact::Redactor,
    context::{InvocationContext, PrincipalKind},
    fingerprint::sha256_hex,
    ports::{
        http::{Entropy, HttpRequest, NoNetwork},
        provider_http::*,
        secrets::SessionSecrets,
        usage::{PriceQuery, PriceResolver},
    },
    protocol::{
        ActorId, AttemptId, Counter, Id, ProjectId, Protocol, Revision,
        provider::{
            ArtifactRef, Attribution, ContextChangeReason, InferenceInput, InferenceOptions,
            InferencePurpose, InferenceRequest, ModelSelection, ToolOutcome, ToolSchema,
            TranscriptBody,
        },
        records::{EffortName, RouteIntent},
    },
    providers::{
        ResponseMode,
        context::{
            ContentBlock, GenerationParameters, Message, MessageRole, ProviderContext, TextBlock,
        },
    },
    services::{
        UseCases,
        artifacts::{ArtifactService, version_ref},
        evals::rollout_capture::{
            BaseModelFamily, DataPermissionBinding, DatasetSplit, EpisodeOutcomeKind,
            PolicyIdentity, ROLLOUT_INTERCHANGE_SCHEMA_VERSION, RewardRecord, RolloutCaptureError,
            RolloutDestination, RolloutEpisode, RolloutFinishReason, RolloutInterchangeBundle,
            RolloutTurn, SamplingSupport, SamplingSupportKind, TaskIdentity, ToolReceiptRef,
            compute_bundle_fixture_digest, seal_rollout_bundle, sha256_digest_ref,
            validate_rollout_bundle,
        },
        router::{
            InferenceRouter, Purpose, RequestAdmission,
            accounting::{AttemptSelection, ReportCategory},
            connections::ConnectionService,
        },
        runs::ControlService,
        usage::{
            accounting::{AttemptEnd, AttemptRequest},
            meter::InputSemantics,
            pricing::PricingContext,
        },
    },
};
use devworks_engine::{
    evals::rollout_capture::{
        CORE_LLM_RENDERER_REVISION, CoreLlmPromptVerifier, EngineRolloutCaptureError,
        QWEN4_RENDERER_ID, QWEN38_RENDERER_ID, RolloutEpisodeRecorder,
    },
    providers::{
        driver::{NativeInvocation, NativeProviders, ProviderComposition, ProviderInvocation},
        schemas::RegisteredSchemas,
    },
    usage::UsageRuntime,
};
use devworks_test_support::seed;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

const QWEN38_JINJA_CHAT_TEMPLATE: &str = r#"{%- if tools -%}
<|im_start|>system
{%- if messages[0].role == 'system' %}
{{ messages[0].content }}
{%- endif %}
# Tools
<tools>
{%- for tool in tools %}
{{ tool | tojson }}
{%- endfor %}
</tools><|im_end|>
{%- else -%}
{%- if messages[0].role == 'system' %}
<|im_start|>system
{{ messages[0].content }}<|im_end|>
{%- endif -%}
{%- endif -%}
{%- for message in messages -%}
{%- if not (loop.first and message.role == 'system') -%}
<|im_start|>{{ message.role }}
{{ message.content }}
{%- if message.tool_calls -%}
{%- for tc in message.tool_calls %}
<tool_call>
{"name": {{ tc.function.name | tojson }}, "arguments": {{ tc.function.arguments | tojson }}}
</tool_call>
{%- endfor -%}
{%- endif -%}<|im_end|>
{%- endif -%}
{%- endfor -%}
{%- if add_generation_prompt -%}
<|im_start|>assistant
{%- endif -%}"#;

/// Deterministic offline ByteLevel BPE tokenizer JSON with all 256 byte tokens plus Qwen control
/// markers (`<|im_start|>`, `<|im_end|>`, `<think>`, `</think>`, `<tool_call>`, `</tool_call>`,
/// `<tool_response>`, `</tool_response>`). Zero network access, zero model weights, 100% lossless.
fn deterministic_qwen_tokenizer_json() -> String {
    let mut byte_chars: Vec<(u8, char)> = Vec::with_capacity(256);
    let mut direct: Vec<u8> = Vec::new();
    for b in 33u8..=126 {
        direct.push(b);
    }
    for b in 161u8..=172 {
        direct.push(b);
    }
    for b in 174u8..=255 {
        direct.push(b);
    }
    let mut extra = 0u32;
    for b in 0u8..=255 {
        let ch = if direct.contains(&b) {
            char::from(b)
        } else {
            let mapped = char::from_u32(256 + extra).expect("valid unicode scalar");
            extra += 1;
            mapped
        };
        byte_chars.push((b, ch));
    }

    let mut vocab = Map::new();
    for (idx, (_, ch)) in byte_chars.into_iter().enumerate() {
        vocab.insert(ch.to_string(), json!(idx));
    }

    let specials = [
        (256u32, "<|im_start|>", true),
        (257u32, "<|im_end|>", true),
        (258u32, "<think>", false),
        (259u32, "</think>", false),
        (260u32, "<tool_call>", false),
        (261u32, "</tool_call>", false),
        (262u32, "<tool_response>", true),
        (263u32, "</tool_response>", true),
    ];
    let added_tokens: Vec<Value> = specials
        .iter()
        .map(|(id, content, special)| {
            json!({
                "id": id,
                "content": content,
                "single_word": false,
                "lstrip": false,
                "rstrip": false,
                "normalized": false,
                "special": special
            })
        })
        .collect();

    let doc = json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": added_tokens,
        "normalizer": null,
        "pre_tokenizer": {
            "type": "ByteLevel",
            "add_prefix_space": false,
            "trim_offsets": true,
            "use_regex": false
        },
        "post_processor": null,
        "decoder": {
            "type": "ByteLevel",
            "add_prefix_space": true,
            "trim_offsets": true,
            "use_regex": true
        },
        "model": {
            "type": "BPE",
            "dropout": null,
            "unk_token": null,
            "continuing_subword_prefix": null,
            "end_of_word_suffix": null,
            "fuse_unk": false,
            "byte_fallback": false,
            "vocab": vocab,
            "merges": []
        }
    });
    serde_json::to_string(&doc).expect("serialize tokenizer json")
}

fn hex(seed: &str) -> String {
    sha256_hex(seed.as_bytes())
}

fn dref(seed: &str) -> String {
    sha256_digest_ref(seed.as_bytes())
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("dw475_rollout_interchange_v1.json")
}

fn standard_support(family: BaseModelFamily) -> SamplingSupport {
    match family {
        BaseModelFamily::Qwen4Moe => SamplingSupport {
            support_kind: SamplingSupportKind::TopKTopPFiltered,
            temperature: 0.75,
            top_p: 0.9375,
            top_k: 40,
            presence_penalty: 0.0,
            presence_penalty_generated_only: true,
            repetition_penalty: 1.0,
            repetition_context: 64,
            constraint_digest: None,
        },
        BaseModelFamily::Qwen38Dense => SamplingSupport {
            support_kind: SamplingSupportKind::FullSoftmax,
            temperature: 0.5,
            top_p: 1.0,
            top_k: 0,
            presence_penalty: 0.0,
            presence_penalty_generated_only: true,
            repetition_penalty: 1.0,
            repetition_context: 0,
            constraint_digest: None,
        },
    }
}

fn builtin_query_tool_spec() -> LlmToolSpec {
    LlmToolSpec::new(
        "sessions_get_query",
        "Inspect the current session state",
        json!({
            "type": "object",
            "properties": {
                "sessionId": {"type": "string"}
            },
            "required": ["sessionId"]
        }),
    )
}

fn seed_rollout_projects(store: &dyn ApplicationStore) {
    seed::rows(
        store,
        &[
            seed::ProjectSeed::new("proj-owner")
                .name("Owner")
                .created_at(T0),
            seed::ProjectSeed::new("proj-train")
                .name("Train")
                .created_at(T0),
            seed::ProjectSeed::new("proj-dev")
                .name("Dev")
                .created_at(T0),
        ],
        &[],
    )
    .unwrap();
    write(store, |tx| {
        tx.projects().insert_project(&StoredProject {
            id: ProjectId(id("proj-denied")),
            name: "Denied Archived Project".into(),
            description: "Archived project excluded from training rollouts".into(),
            lifecycle: ARCHIVED.into(),
            revision: 1,
            scope_revision: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            archived_at_ms: Some(T0),
            deleted_at_ms: None,
            archive_epoch: 1,
            archive_stop_pending: false,
        })
    })
    .unwrap();
}

struct EntropyFixture;
impl Entropy for EntropyFixture {
    fn fill(&self, out: &mut [u8]) {
        out.fill(7);
    }
}

#[derive(Clone)]
struct ScriptedHttpReply {
    status: u16,
    content_type: &'static str,
    chunks: Vec<Vec<u8>>,
    wait_for_cancel: bool,
}

struct SamplerHttpDouble {
    replies: Mutex<VecDeque<ScriptedHttpReply>>,
    requests: Mutex<Vec<HttpRequest>>,
}

impl SamplerHttpDouble {
    fn new(replies: Vec<ScriptedHttpReply>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            requests: Mutex::new(Vec::new()),
        }
    }
}

struct ScriptedClose(Arc<AtomicBool>);
impl StreamCloser for ScriptedClose {
    fn close(&self) -> Result<(), TransportError> {
        self.0.store(true, Ordering::SeqCst);
        Ok(())
    }
}

struct ScriptedStream {
    head: ResponseHead,
    chunks: VecDeque<Vec<u8>>,
    closed: Arc<AtomicBool>,
    wait_for_cancel: bool,
}

impl HttpStream for ScriptedStream {
    fn head(&self) -> &ResponseHead {
        &self.head
    }
    fn closer(&self) -> Arc<dyn StreamCloser> {
        Arc::new(ScriptedClose(self.closed.clone()))
    }
    fn read(&mut self, out: &mut [u8], cancel: &Cancellation) -> Result<usize, TransportError> {
        if cancel.is_cancelled() || self.wait_for_cancel {
            return Err(TransportError {
                phase: SendPhase::AfterSend,
                kind: TransportFailure::Cancelled,
            });
        }
        let Some(mut front) = self.chunks.pop_front() else {
            return Ok(0);
        };
        let n = front.len().min(out.len());
        out[..n].copy_from_slice(&front[..n]);
        if n < front.len() {
            self.chunks.push_front(front.split_off(n));
        }
        Ok(n)
    }
    fn close(&mut self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}

impl StreamingHttp for SamplerHttpDouble {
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
        self.requests.lock().unwrap().push(request.clone());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("scripted TRL-vLLM reply available");
        Ok(Box::new(ScriptedStream {
            head: ResponseHead {
                status: reply.status,
                headers: vec![("content-type".into(), reply.content_type.into())],
            },
            chunks: VecDeque::from(reply.chunks),
            closed: Arc::new(AtomicBool::new(false)),
            wait_for_cancel: reply.wait_for_cancel,
        }))
    }
}

struct TrialServingHarness {
    _h: Harness,
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    driver: Arc<NativeProviders>,
    context: InvocationContext,
    http: Arc<SamplerHttpDouble>,
    session_id: Id,
    model_id: Id,
    upstream_model: String,
    req_seq: Mutex<u64>,
}

impl TrialServingHarness {
    fn new(upstream_model: &str, replies: Vec<ScriptedHttpReply>) -> Self {
        let h = Harness::new();
        let store = h.open();
        seed_rollout_projects(store.as_ref());
        Self::on_store(h, store, upstream_model, "rollout-session", replies)
    }

    fn on_store(
        h: Harness,
        store: Arc<dyn ApplicationStore>,
        upstream_model: &str,
        session_name: &str,
        replies: Vec<ScriptedHttpReply>,
    ) -> Self {
        let session_id = id(session_name);
        let context =
            principal(store.as_ref(), "host", PrincipalKind::Host).with_session(session_id.clone());
        let artifact_ports = ArtifactComposition::new(
            Arc::new(NativeArtifactFiles::new(
                h.root.clone(),
                h.root.with_extension("cache"),
            )),
            Arc::new(HostArtifactSources::new(h.clock(), h.ids.clone())),
            Arc::new(NativeFilesystem::new()),
        );
        let artifacts = h.artifact_service(&store, &artifact_ports);
        let connections = Arc::new(ConnectionService::new(
            h.ids.clone(),
            h.clock(),
            store.clone(),
            Arc::new(NoNetwork),
            Arc::new(SessionSecrets::new()),
            Arc::new(EntropyFixture),
        ));
        let model_id = id("trl-vllm-model");
        let upstream = upstream_model.to_owned();
        let sid = session_id.clone();
        let mid = model_id.clone();
        let conv_id = id(&format!("conv-{session_name}"));
        write(store.as_ref(), move |tx| {
            tx.router().put_connection(
                &StoredConnection {
                    id: id("trl-vllm-conn"),
                    name: "Pinned TRL-vLLM Sampler Bridge".into(),
                    profile: "CompatibleChat".into(),
                    endpoint: "http://127.0.0.1:8000/v1".into(),
                    enabled: true,
                    local_free: true,
                    open_router: None,
                    credential_ref: None,
                    credential_revision: 0,
                    account_revision: 1,
                    refresh_operation_id: None,
                    credential_epoch: None,
                    lifecycle: "Connected".into(),
                    state_reason: None,
                    account_digest: None,
                    access_expires_at_ms: None,
                    risk: None,
                    discovered: Some(vec![DiscoveredModel {
                        id: upstream.clone(),
                        context_tokens: Some(32768),
                    }]),
                    discovered_at_ms: Some(T0),
                    healthy: Some(true),
                    checked_at_ms: Some(T0),
                    revision: 1,
                    created_at_ms: T0,
                    updated_at_ms: T0,
                },
                None,
            )?;
            tx.router().put_route_model(
                &StoredRouteModel {
                    id: mid,
                    display_name: "TRL vLLM Sampler Model".into(),
                    endpoint_profile: "CompatibleChat".into(),
                    upstream_model_id: upstream,
                    enabled: true,
                    efforts: vec![],
                    image_input: false,
                    tools: true,
                    context_tokens: Some(32768),
                    connection_id: Some(id("trl-vllm-conn")),
                    position: 1,
                    revision: 1,
                    updated_at_ms: T0,
                },
                None,
            )?;
            tx.sessions().insert_session(&StoredSession {
                id: sid,
                conversation_id: conv_id,
                agent_id: ActorId(id("host")),
                project_id: None,
                root_id: None,
                title: "Training rollout trial session".into(),
                context_epoch: 0,
                revision: 1,
                created_by: ActorId(id("host")),
                created_at_ms: T0,
                closed_at_ms: None,
                closed_by: None,
                next_sequence: 1,
                checkpoint_sequence: 0,
            })
        })
        .unwrap();

        let router = Arc::new(InferenceRouter::new(
            h.ids.clone(),
            h.clock(),
            connections.clone(),
        ));
        let usage = UsageRuntime::new(
            store.clone(),
            Arc::new(ControlService::new(h.ids.clone())),
            Some(router.clone()),
        );
        let cases = UseCases::new()
            .with_router(router)
            .with_connections(connections.clone())
            .with_agents(Arc::new(
                devworks_core::services::agents::AgentService::new(
                    h.ids.clone(),
                    Arc::new(ControlService::new(h.ids.clone())),
                ),
            ))
            .with_sessions(Arc::new(
                devworks_core::services::sessions::SessionService::new(
                    h.ids.clone(),
                    store.clone(),
                ),
            ));
        let schemas = Arc::new(RegisteredSchemas::new(
            store.clone(),
            cases,
            None,
            artifacts.clone(),
        ));
        let http = Arc::new(SamplerHttpDouble::new(replies));
        let driver = NativeProviders::new(
            store.clone(),
            artifacts.clone(),
            connections,
            usage,
            schemas,
            ProviderComposition::new(http.clone()),
        );
        Self {
            _h: h,
            store,
            artifacts,
            driver,
            context,
            http,
            session_id,
            model_id,
            upstream_model: upstream_model.to_owned(),
            req_seq: Mutex::new(0),
        }
    }

    /// Create a fresh session on the same store & `IdSource` (preserving unique attempt IDs
    /// across symmetric retries and model families) and install a fresh HTTP double script.
    fn reset_for_episode(
        &mut self,
        upstream_model: &str,
        session_name: &str,
        replies: Vec<ScriptedHttpReply>,
    ) {
        let session_id = id(session_name);
        let conv_id = id(&format!("conv-{session_name}"));
        let upstream = upstream_model.to_owned();
        let mid = self.model_id.clone();
        let sid = session_id.clone();
        let title = format!("Training rollout {session_name}");
        write(self.store.as_ref(), move |tx| {
            let conn = tx
                .router()
                .connection(&id("trl-vllm-conn"))?
                .expect("connection exists");
            let mut updated_conn = conn.clone();
            updated_conn.discovered = Some(vec![DiscoveredModel {
                id: upstream.clone(),
                context_tokens: Some(32768),
            }]);
            updated_conn.revision += 1;
            tx.router()
                .put_connection(&updated_conn, Some(conn.revision))?;
            let model = tx.router().route_model(&mid)?.expect("model exists");
            let mut updated_model = model.clone();
            updated_model.upstream_model_id = upstream;
            updated_model.revision += 1;
            tx.router()
                .put_route_model(&updated_model, Some(model.revision))?;
            tx.sessions().insert_session(&StoredSession {
                id: sid,
                conversation_id: conv_id,
                agent_id: ActorId(id("host")),
                project_id: None,
                root_id: None,
                title,
                context_epoch: 0,
                revision: 1,
                created_by: ActorId(id("host")),
                created_at_ms: T0,
                closed_at_ms: None,
                closed_by: None,
                next_sequence: 1,
                checkpoint_sequence: 0,
            })
        })
        .unwrap();
        self.session_id = session_id.clone();
        self.context =
            principal(self.store.as_ref(), "host", PrincipalKind::Host).with_session(session_id);
        self.upstream_model = upstream_model.to_owned();
        *self.http.replies.lock().unwrap() = VecDeque::from(replies);
        self.http.requests.lock().unwrap().clear();
    }

    fn stage_context(&self, bytes: &[u8]) -> ArtifactRef {
        let staged = self
            .artifacts
            .stage_host_bytes(self.store.as_ref(), bytes, json!({"rollout": true}))
            .unwrap()
            .unwrap();
        let file = staged.clone();
        let service = self.artifacts.clone();
        let version = write(self.store.as_ref(), move |tx| {
            service.commit_host_bytes(
                tx,
                &file,
                "Rollout prompt context",
                "application/json",
                json!({"rollout": true}),
            )
        })
        .unwrap();
        self.artifacts
            .settle_host_bytes(self.store.as_ref(), &staged, true);
        version_ref(&version)
    }

    /// Stage a `ProviderContext` artifact and perform a real context compaction boundary via
    /// `SessionWriter::append_in` (`TranscriptBody::ContextEpochChanged` with
    /// `ContextChangeReason::Compaction`), returning the exact published epoch `ArtifactRef`
    /// required by `NativeProviders` for the post-compaction turn.
    fn compact_context_epoch(
        &self,
        new_epoch: i64,
        compacted_prompt: &str,
        streaming: bool,
    ) -> ArtifactRef {
        let ctx_payload = ProviderContext {
            version: 1,
            instructions: vec![TextBlock {
                text: "DevWorks coding trial harness [compacted epoch=1]".into(),
                cache: None,
            }],
            instruction_stamps: vec![],
            skill_stamp: None,
            lesson_stamp: None,
            messages: vec![Message {
                role: MessageRole::User,
                content: vec![ContentBlock::Text {
                    text: compacted_prompt.into(),
                    cache: None,
                }],
            }],
            parameters: GenerationParameters {
                response_mode: Some(if streaming {
                    ResponseMode::Streaming
                } else {
                    ResponseMode::Aggregate
                }),
                ..Default::default()
            },
        };
        let compacted_ref = self.stage_context(&serde_json::to_vec(&ctx_payload).unwrap());
        let published = compacted_ref.clone();
        let sid = self.session_id.clone();
        let ctx = self.context.clone();
        write(self.store.as_ref(), move |tx| {
            use devworks_core::ports::IdKind;
            use devworks_core::services::sessions::{
                transcript::{BatchOutcome, SessionBatch, SessionWriter},
                turn,
            };
            let current = tx.sessions().session(&sid)?.expect("session exists");
            let batch_id = tx.new_id(IdKind::TranscriptBatch);
            let batch = turn::batch_of(
                &sid,
                batch_id,
                new_epoch,
                current.next_sequence,
                vec![TranscriptBody::ContextEpochChanged {
                    previous_epoch: Counter::new(current.context_epoch).unwrap(),
                    next_epoch: Counter::new(new_epoch).unwrap(),
                    reason: ContextChangeReason::Compaction,
                    context: published,
                }],
                || tx.new_id(IdKind::TranscriptEntry),
            );
            match SessionWriter::append_in(tx, &ctx, &SessionBatch::entries(batch))? {
                BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_) => Ok(()),
                BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
            }
        })
        .expect("compaction ContextEpochChanged commits cleanly");
        compacted_ref
    }

    fn selected_query_tool(&self) -> ToolSchema {
        self.driver
            .schemas()
            .builtin(
                "sessions.get",
                devworks_core::registry::Mode::Query,
                devworks_core::registry::SchemaRevision(1),
                "sessions_get_query",
            )
            .expect("sessions_get_query builtin schema")
    }

    /// Read the durable `ToolCallRecorded` entry emitted by `ProviderSink` for `attempt_id`,
    /// persist the broker tool output artifact, record `TranscriptBody::ToolResponseRecorded`
    /// through `SessionWriter::append_in`, and return the linked [`ToolReceiptRef`].
    fn execute_broker_tool_call(
        &self,
        attempt_id: &AttemptId,
        tool_output_json: &str,
    ) -> ToolReceiptRef {
        let entries = read(self.store.as_ref(), |s| {
            s.sessions().entries(&self.session_id, 0, 500)
        });
        let recorded = entries
            .into_iter()
            .filter_map(|e| {
                serde_json::from_value::<TranscriptBody>(e.body)
                    .ok()
                    .and_then(|b| match b {
                        TranscriptBody::ToolCallRecorded { tool_call }
                            if &tool_call.call.attempt_id == attempt_id =>
                        {
                            Some(tool_call)
                        }
                        _ => None,
                    })
            })
            .next()
            .expect("ProviderSink recorded durable ToolCallRecorded entry");

        let artifact = self.stage_context(tool_output_json.as_bytes());
        let receipt_digest = format!("sha256:{}", artifact.sha256.as_str());
        let call_key = recorded.call.clone();
        let call_id = call_key.native_call_id.clone();
        let tool_name = recorded.capability_id.as_str().to_owned();
        let sid = self.session_id.clone();
        let ctx = self.context.clone();
        write(self.store.as_ref(), move |tx| {
            use devworks_core::ports::IdKind;
            use devworks_core::services::sessions::{
                transcript::{BatchOutcome, SessionBatch, SessionWriter},
                turn,
            };
            let current = tx.sessions().session(&sid)?.expect("session exists");
            let batch_id = tx.new_id(IdKind::TranscriptBatch);
            let batch = turn::batch_of(
                &sid,
                batch_id,
                current.context_epoch,
                current.next_sequence,
                vec![TranscriptBody::ToolResponseRecorded {
                    call: call_key,
                    outcome: ToolOutcome::Completed {
                        artifacts: vec![artifact],
                    },
                }],
                || tx.new_id(IdKind::TranscriptEntry),
            );
            match SessionWriter::append_in(tx, &ctx, &SessionBatch::entries(batch))? {
                BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_) => Ok(()),
                BatchOutcome::Refused(_) => Err(StorageError::ScopeDenied),
            }
        })
        .expect("broker ToolResponseRecorded commits cleanly");

        ToolReceiptRef {
            call_id,
            tool_name,
            receipt_digest,
            outcome: "ok".into(),
        }
    }

    async fn run_turn(
        &self,
        prompt_text: &str,
        context_epoch: i64,
        streaming: bool,
        tools: Vec<ToolSchema>,
        cancellation: Option<Cancellation>,
    ) -> Result<ProviderInvocation, StorageError> {
        let ctx_payload = ProviderContext {
            version: 1,
            instructions: vec![TextBlock {
                text: "DevWorks coding trial harness".into(),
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
                response_mode: Some(if streaming {
                    ResponseMode::Streaming
                } else {
                    ResponseMode::Aggregate
                }),
                ..Default::default()
            },
        };
        let context_ref = self.stage_context(&serde_json::to_vec(&ctx_payload).unwrap());
        self.run_turn_with_context(prompt_text, context_ref, context_epoch, tools, cancellation)
            .await
    }

    async fn run_turn_with_context(
        &self,
        prompt_label: &str,
        context_ref: ArtifactRef,
        context_epoch: i64,
        tools: Vec<ToolSchema>,
        cancellation: Option<Cancellation>,
    ) -> Result<ProviderInvocation, StorageError> {
        let seq = {
            let mut g = self.req_seq.lock().unwrap();
            *g += 1;
            *g
        };
        let req_id = id(&format!("req-{seq}"));
        let adm_id = id(&format!("adm-{seq}"));
        let request = InferenceRequest {
            options: InferenceOptions {
                selection: ModelSelection::Model {
                    model_id: self.model_id.clone(),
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
            request_id: req_id.clone(),
            purpose: InferencePurpose::Conversation,
            attribution: Attribution::Workspace {
                session_id: self.session_id.clone(),
            },
            input: InferenceInput::Generation {
                session_id: self.session_id.clone(),
                context: context_ref,
                context_epoch: Counter::new(context_epoch).unwrap(),
                tools,
                response_headroom_tokens: Revision::new(64).unwrap(),
                requires_images: false,
                requires_parallel_tools: false,
            },
        };
        let query = PriceQuery {
            catalog_model_id: self.model_id.clone(),
            provider_model_id: Some(self.upstream_model.clone()),
            connection_id: id("trl-vllm-conn"),
            endpoint_profile: "CompatibleChat".into(),
            service_tier: None,
            input_tokens: Some(32),
            cache_write_ttl_ms: None,
            processing_region: None,
            required_modalities: vec!["Text".into()],
        };
        let quote = read(self.store.as_ref(), |s| {
            devworks_core::services::prices::CatalogPriceResolver.quote(s, &query)
        });
        let attempt = AttemptRequest {
            admission_key: adm_id,
            request_id: req_id.clone(),
            actor_id: self.context.principal().clone(),
            work_id: None,
            job_run_id: None,
            role: "Host".into(),
            query,
            quote,
            price_generation: read(self.store.as_ref(), |s| s.usage().price_revision()),
            override_revision: 1,
            pricing: PricingContext {
                input_semantics: InputSemantics::Unknown,
                cache_read_possible: false,
                cache_write_possible: false,
                cache_write_ttl_ms: None,
            },
            selection: AttemptSelection::Conversation {
                intent: RouteIntent::Model {
                    model_id: self.model_id.clone(),
                },
                effort: EffortName::Default,
                required_capabilities: vec![],
                pin: None,
            },
            input_tokens: 32,
            output_headroom: 64,
            unit_headroom: vec![],
            expected_context_epoch: Some(context_epoch),
            dispatch: None,
            cache_diagnostics: vec![],
        };
        let logical = RequestAdmission {
            request_id: req_id,
            purpose: Purpose::Conversation,
            session_id: Some(self.session_id.clone()),
            project_id: None,
            root_id: None,
            model_id: self.model_id.clone(),
            connection_id: id("trl-vllm-conn"),
            pin_id: None,
            args_digest: sha256_hex(prompt_label.as_bytes()),
        };
        self.driver
            .produce_cancellable(
                NativeInvocation {
                    source_fences: vec![],
                    instruction_targets: None,
                    context: self.context.clone(),
                    logical,
                    category: ReportCategory::Assistant,
                    attempt,
                    request,
                    nested: None,
                },
                cancellation,
            )
            .await
    }
}

/// Build an aggregate TRL-owned vLLM `/v1/chat/completions` JSON reply carrying exact
/// `prompt_token_ids`, `token_ids`, `processed_logprobs`, `sampling_support`, and `policy_version`.
#[allow(clippy::too_many_arguments)]
fn trl_vllm_aggregate_reply(
    model: &str,
    policy_version: &str,
    prompt_token_ids: &[u32],
    sampled_token_ids: &[u32],
    processed_logprobs: &[f32],
    support: &SamplingSupport,
    content: Option<&str>,
    tool_call: Option<(&str, &str, &str)>,
    finish_reason: &str,
) -> ScriptedHttpReply {
    let mut message = json!({"role": "assistant"});
    if let Some(text) = content {
        message["content"] = json!(text);
    } else {
        message["content"] = Value::Null;
    }
    if let Some((call_id, name, args_json)) = tool_call {
        message["tool_calls"] = json!([{
            "id": call_id,
            "type": "function",
            "function": {"name": name, "arguments": args_json}
        }]);
    }
    let body = json!({
        "id": format!("chatcmpl-{policy_version}-{finish_reason}"),
        "object": "chat.completion",
        "model": model,
        "policy_version": policy_version,
        "prompt_token_ids": prompt_token_ids,
        "sampling_support": support,
        "choices": [{
            "index": 0,
            "message": message,
            "token_ids": sampled_token_ids,
            "processed_logprobs": processed_logprobs,
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": prompt_token_ids.len(),
            "completion_tokens": sampled_token_ids.len(),
            "total_tokens": prompt_token_ids.len() + sampled_token_ids.len()
        }
    });
    ScriptedHttpReply {
        status: 200,
        content_type: "application/json",
        chunks: vec![serde_json::to_vec(&body).unwrap()],
        wait_for_cancel: false,
    }
}

/// Build a streaming SSE TRL-owned vLLM `/v1/chat/completions` reply emitting token IDs and
/// processed logprobs across multiple SSE chunks (conforming to vLLM OpenAI-compatible SSE +
/// TRL sampler extensions).
#[allow(clippy::too_many_arguments)]
fn trl_vllm_streaming_reply(
    model: &str,
    policy_version: &str,
    prompt_token_ids: &[u32],
    sampled_token_ids: &[u32],
    processed_logprobs: &[f32],
    support: &SamplingSupport,
    content: Option<&str>,
    tool_call: Option<(&str, &str, &str)>,
    finish_reason: &str,
) -> ScriptedHttpReply {
    let split = (sampled_token_ids.len() / 2).max(1);
    let mut sse = String::new();

    // Chunk 1: prompt_token_ids + vllm_sampler metadata + first half of sampled tokens/logprobs.
    let mut delta1 = json!({"role": "assistant"});
    if let Some(text) = content {
        delta1["content"] = json!(text);
    }
    if let Some((call_id, name, args_json)) = tool_call {
        delta1["tool_calls"] = json!([{
            "index": 0,
            "id": call_id,
            "type": "function",
            "function": {"name": name, "arguments": args_json}
        }]);
    }
    let lp_chunk1: Vec<Value> = sampled_token_ids[..split]
        .iter()
        .zip(&processed_logprobs[..split])
        .map(|(&tid, &lp)| json!({"token": format!("t{tid}"), "token_id": tid, "logprob": lp}))
        .collect();
    let chunk1 = json!({
        "id": format!("chatcmpl-sse-{policy_version}"),
        "object": "chat.completion.chunk",
        "model": model,
        "vllm_sampler": {
            "policy_version": policy_version,
            "sampling_support": support
        },
        "prompt_token_ids": prompt_token_ids,
        "choices": [{
            "index": 0,
            "delta": delta1,
            "token_ids": &sampled_token_ids[..split],
            "logprobs": {"content": lp_chunk1},
            "finish_reason": null
        }]
    });
    sse.push_str(&format!("data: {chunk1}\n\n"));

    // Chunk 2: remaining tokens/logprobs + terminal finish_reason + usage.
    let lp_chunk2: Vec<Value> = sampled_token_ids[split..]
        .iter()
        .zip(&processed_logprobs[split..])
        .map(|(&tid, &lp)| json!({"token": format!("t{tid}"), "token_id": tid, "logprob": lp}))
        .collect();
    let chunk2 = json!({
        "id": format!("chatcmpl-sse-{policy_version}"),
        "object": "chat.completion.chunk",
        "model": model,
        "choices": [{
            "index": 0,
            "delta": {},
            "token_ids": &sampled_token_ids[split..],
            "logprobs": {"content": lp_chunk2},
            "finish_reason": finish_reason
        }],
        "usage": {
            "prompt_tokens": prompt_token_ids.len(),
            "completion_tokens": sampled_token_ids.len(),
            "total_tokens": prompt_token_ids.len() + sampled_token_ids.len()
        }
    });
    sse.push_str(&format!("data: {chunk2}\n\n"));
    sse.push_str("data: [DONE]\n\n");

    ScriptedHttpReply {
        status: 200,
        content_type: "text/event-stream",
        chunks: vec![sse.into_bytes()],
        wait_for_cancel: false,
    }
}

/// Conversation messages for a 3-turn coding-agent episode:
/// - Turn 0 (epoch 0): system + user task -> model calls `read_file`
/// - Turn 1 (epoch 0): tool continuation (adds assistant tool_call + broker tool output!)
/// - Turn 2 (epoch 1): post-compaction summary + continuation -> final answer
struct EpisodeMessages {
    turn0: Vec<LlmMessage>,
    turn1: Vec<LlmMessage>,
    turn2: Vec<LlmMessage>,
}

fn build_episode_messages(task_prompt: &str, retry_hint: &str) -> EpisodeMessages {
    let sys = LlmMessage::text(LlmRole::System, "Fix parser bug with minimal diff.");
    let user0 = LlmMessage::text(LlmRole::User, task_prompt);
    let mut call_args = Map::new();
    call_args.insert("sessionId".to_owned(), json!("rollout-session"));
    let assistant_tool = LlmMessage {
        role: LlmRole::Assistant,
        content: vec![],
        thinking: Some("Inspect session state before patching src/parser.rs.".into()),
        tool_calls: vec![LlmToolCall {
            name: "sessions_get_query".into(),
            arguments: call_args,
        }],
    };
    let tool_out = LlmMessage {
        role: LlmRole::Tool,
        content: vec![LlmContent::Text(
            "{\"sessionId\":\"rollout-session\",\"file\":\"src/parser.rs\",\"snippet\":\"pub fn parse(x: &str) -> i32 { x.trim().parse().unwrap_or(0) }\"}".into(),
        )],
        thinking: None,
        tool_calls: vec![],
    };

    let compacted_sys = LlmMessage::text(
        LlmRole::System,
        "Fix parser bug with minimal diff. [Compacted epoch=1: read src/parser.rs]",
    );
    let compacted_user = LlmMessage::text(
        LlmRole::User,
        format!("Continue from compacted context ({retry_hint}) and emit final patch summary."),
    );

    EpisodeMessages {
        turn0: vec![sys.clone(), user0.clone()],
        turn1: vec![sys, user0, assistant_tool, tool_out],
        turn2: vec![compacted_sys, compacted_user],
    }
}

/// Build the deterministic scored training bundle containing BOTH Qwen 4 (`Qwen/Qwen4-35B-A3B`)
/// and Qwen 3.8 (`Qwen/Qwen3.8-27B`) multi-turn tool-continuation + compaction episodes with
/// reward-varying symmetric retry groups (`retry_index: 0` score 0.0 vs `retry_index: 1` score 1.0).
///
/// Every turn's `prompt_token_ids` is computed by the real pinned `core-llm` renderer!
fn build_canonical_dw475_fixture_bundle() -> RolloutInterchangeBundle {
    let tok_json = deterministic_qwen_tokenizer_json();
    let qwen4_verifier = CoreLlmPromptVerifier::for_qwen4_json(&tok_json, 2).unwrap();
    let qwen38_verifier =
        CoreLlmPromptVerifier::for_qwen38_json(&tok_json, QWEN38_JINJA_CHAT_TEMPLATE).unwrap();
    let tools = [builtin_query_tool_spec()];
    let opts_with_tools = LlmRenderOptions::generation().with_tools(&tools);
    let opts_no_tools = LlmRenderOptions::generation();

    let mut episodes = Vec::new();

    for (family, verifier, repo, rev, policy_ver, group_id, task_id, task_prompt) in [
        (
            BaseModelFamily::Qwen4Moe,
            &qwen4_verifier,
            "Qwen/Qwen4-35B-A3B",
            "qwen4-35b-a3b-2026.12",
            "qwen4-35b-a3b-pol-v1",
            "grp-qwen4-parser-01",
            "task-parser-whitespace-qwen4",
            "Fix whitespace handling in src/parser.rs.",
        ),
        (
            BaseModelFamily::Qwen38Dense,
            &qwen38_verifier,
            "Qwen/Qwen3.8-27B",
            "qwen38-27b-2026.12",
            "qwen38-27b-pol-v1",
            "grp-qwen38-parser-01",
            "task-parser-whitespace-qwen38",
            "Fix signed integer parsing in src/parser.rs.",
        ),
    ] {
        let support = standard_support(family);
        let task = TaskIdentity {
            task_id: task_id.into(),
            case_identity: format!("case-{task_id}"),
            lineage_id: format!("lineage-{task_id}"),
            suite_id: "suite-devworks-coding-v1".into(),
            suite_revision: "1".into(),
            grader_digest: dref(&format!("grader-{task_id}")),
            fixture_digest: dref(&format!("case-fixture-{task_id}")),
            repo_state_digest: dref(&format!("repo-state-{task_id}")),
            harness_revision: "devworks-harness-2026.12".into(),
            role_digest: dref("role-engineer-v1"),
            tool_schema_digest: dref("tool-schema-read-file-v1"),
        };
        let policy = PolicyIdentity {
            policy_version: policy_ver.into(),
            base_family: family,
            base_model_repo: repo.into(),
            base_model_revision: rev.into(),
            base_config_sha256: hex(&format!("config-{repo}")),
            adapter_digest: None,
            template: verifier.template_identity().clone(),
        };

        for (retry_index, passed, score, final_text, final_lps) in [
            (
                0u32,
                false,
                0.0f64,
                "Patch failed edge case.",
                vec![-0.5f32, -0.75, -0.25, -0.5],
            ),
            (
                1u32,
                true,
                1.0f64,
                "Patch trims input and passes tests.",
                vec![-0.125f32, -0.25, -0.0625, -0.125],
            ),
        ] {
            let msgs = build_episode_messages(task_prompt, &format!("retry-{retry_index}"));
            let p0 = verifier
                .render_prompt_token_ids(&msgs.turn0, &opts_with_tools)
                .unwrap();
            let p1 = verifier
                .render_prompt_token_ids(&msgs.turn1, &opts_with_tools)
                .unwrap();
            let p2 = verifier
                .render_prompt_token_ids(&msgs.turn2, &opts_no_tools)
                .unwrap();

            let s0: Vec<u32> = verifier
                .tokenizer()
                .encode("read_file", false)
                .unwrap()
                .into_iter()
                .take(4)
                .collect();
            let s1: Vec<u32> = verifier
                .tokenizer()
                .encode("found trim bug", false)
                .unwrap()
                .into_iter()
                .take(4)
                .collect();
            let s2: Vec<u32> = verifier
                .tokenizer()
                .encode(final_text, false)
                .unwrap()
                .into_iter()
                .take(4)
                .collect();

            let mut m0 = vec![0u8; p0.len()];
            m0.extend(std::iter::repeat_n(1u8, s0.len()));
            let mut m1 = vec![0u8; p1.len()];
            m1.extend(std::iter::repeat_n(1u8, s1.len()));
            let mut m2 = vec![0u8; p2.len()];
            m2.extend(std::iter::repeat_n(1u8, s2.len()));

            let tag = format!("{}-r{retry_index}", family.as_str());
            let turns = vec![
                RolloutTurn {
                    turn_index: 0,
                    context_epoch: 0,
                    attempt_id: format!("att-{tag}-t0"),
                    policy_version: policy_ver.into(),
                    prompt_token_ids: p0,
                    sampled_token_ids: s0,
                    processed_logprobs: vec![-0.25, -0.5, -0.125, -0.25],
                    sampling_support: support.clone(),
                    action_mask: m0,
                    tool_receipts: vec![ToolReceiptRef {
                        call_id: format!("call-{tag}-query-1"),
                        tool_name: "sessions_get_query".into(),
                        receipt_digest: dref(&format!("receipt-{tag}-query-1")),
                        outcome: "ok".into(),
                    }],
                    finish_reason: RolloutFinishReason::Stop,
                },
                RolloutTurn {
                    turn_index: 1,
                    context_epoch: 0,
                    attempt_id: format!("att-{tag}-t1"),
                    policy_version: policy_ver.into(),
                    prompt_token_ids: p1,
                    sampled_token_ids: s1,
                    processed_logprobs: vec![-0.375, -0.25, -0.5, -0.125],
                    sampling_support: support.clone(),
                    action_mask: m1,
                    tool_receipts: vec![],
                    finish_reason: RolloutFinishReason::Stop,
                },
                RolloutTurn {
                    turn_index: 2,
                    context_epoch: 1,
                    attempt_id: format!("att-{tag}-t2"),
                    policy_version: policy_ver.into(),
                    prompt_token_ids: p2,
                    sampled_token_ids: s2,
                    processed_logprobs: final_lps,
                    sampling_support: support.clone(),
                    action_mask: m2,
                    tool_receipts: vec![],
                    finish_reason: RolloutFinishReason::Stop,
                },
            ];

            episodes.push(RolloutEpisode {
                episode_id: format!("ep-{tag}"),
                attempt_id: format!("att-ep-{tag}"),
                group_id: group_id.into(),
                retry_index,
                task: task.clone(),
                policy: policy.clone(),
                turns,
                reward: RewardRecord {
                    score,
                    passed,
                    grader_digest: task.grader_digest.clone(),
                    evidence_digest: dref(&format!("reward-ev-{tag}")),
                    reproducible: true,
                    outcome_kind: EpisodeOutcomeKind::Completed,
                },
            });
        }
    }

    let bundle = RolloutInterchangeBundle {
        schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
        producer_repo: "SceneWorks/DevWorks".into(),
        producer_revision: "dw-475-v1".into(),
        dataset_manifest_digest: dref("dw473-dataset-manifest-v1"),
        fixture_digest: String::new(),
        split: DatasetSplit::Training,
        permissions: DataPermissionBinding {
            training_authorized: true,
            derived_data_authorized: true,
            destination: RolloutDestination::LocalNativeTraining,
            external_use_approved: false,
            permission_digest: dref("dw475-local-training-perm-v1"),
            denied_or_quarantined: false,
        },
        episodes,
    };
    seal_rollout_bundle(bundle, &Redactor::new()).expect("canonical dw475 fixture seals cleanly")
}

#[test]
fn dw475_ac1_real_multiturn_qwen4_and_qwen38_tool_continuation_compaction_and_core_llm_parity() {
    let tok_json = deterministic_qwen_tokenizer_json();
    let qwen4_verifier = CoreLlmPromptVerifier::for_qwen4_json(&tok_json, 2).unwrap();
    let qwen38_verifier =
        CoreLlmPromptVerifier::for_qwen38_json(&tok_json, QWEN38_JINJA_CHAT_TEMPLATE).unwrap();
    let tools = [builtin_query_tool_spec()];
    let opts_tools = LlmRenderOptions::generation().with_tools(&tools);
    let opts_plain = LlmRenderOptions::generation();

    runtime().block_on(async {
        // Single shared store & IdSource across all episodes and retries so every durable
        // StoredInferenceAttempt.attempt_id is globally unique in SQLite!
        let mut fx = TrialServingHarness::new("Qwen/Qwen4-35B-A3B", vec![]);
        let mut all_episodes = Vec::new();

        for (family, verifier, repo, policy_ver, streaming, group_id) in [
            (
                BaseModelFamily::Qwen4Moe,
                &qwen4_verifier,
                "Qwen/Qwen4-35B-A3B",
                "qwen4-live-pol-v1",
                false, // aggregate TRL-vLLM JSON
                "grp-live-qwen4",
            ),
            (
                BaseModelFamily::Qwen38Dense,
                &qwen38_verifier,
                "Qwen/Qwen3.8-27B",
                "qwen38-live-pol-v1",
                true, // streaming TRL-vLLM SSE
                "grp-live-qwen38",
            ),
        ] {
            let support = standard_support(family);
            let task = TaskIdentity {
                task_id: format!("task-live-{}", family.as_str()),
                case_identity: format!("case-live-{}", family.as_str()),
                lineage_id: format!("lin-live-{}", family.as_str()),
                suite_id: "suite-live-v1".into(),
                suite_revision: "1".into(),
                grader_digest: dref(&format!("live-grader-{}", family.as_str())),
                fixture_digest: dref(&format!("live-fixture-{}", family.as_str())),
                repo_state_digest: dref(&format!("live-repo-{}", family.as_str())),
                harness_revision: "devworks-harness-2026.12".into(),
                role_digest: dref("role-engineer-v1"),
                tool_schema_digest: dref("tool-schema-read-file-v1"),
            };
            let policy = PolicyIdentity {
                policy_version: policy_ver.into(),
                base_family: family,
                base_model_repo: repo.into(),
                base_model_revision: "rev-2026.12".into(),
                base_config_sha256: hex(&format!("cfg-{repo}")),
                adapter_digest: None,
                template: verifier.template_identity().clone(),
            };

            // Run two symmetric retries (retry_index 0 -> 1) through the real DevWorks
            // NativeProviders -> AttemptHost -> NativeProviderSource -> ProviderSink path!
            for (retry_index, passed, score) in [(0u32, false, 0.0f64), (1u32, true, 1.0f64)] {
                let msgs = build_episode_messages(
                    "Inspect src/parser.rs and repair integer parsing.",
                    &format!("retry-{retry_index}"),
                );
                let p0 = verifier
                    .render_prompt_token_ids(&msgs.turn0, &opts_tools)
                    .unwrap();
                let p1 = verifier
                    .render_prompt_token_ids(&msgs.turn1, &opts_tools)
                    .unwrap();
                let p2 = verifier
                    .render_prompt_token_ids(&msgs.turn2, &opts_plain)
                    .unwrap();

                let s0 = vec![100u32, 101, 102, 103];
                let lp0 = vec![-0.25f32, -0.5, -0.125, -0.25];
                let s1 = vec![104u32, 105, 106, 107];
                let lp1 = vec![-0.375f32, -0.25, -0.5, -0.125];
                let s2 = vec![108u32, 109, 110, 111];
                let lp2 = if passed {
                    vec![-0.125f32, -0.25, -0.0625, -0.125]
                } else {
                    vec![-0.5f32, -0.75, -0.25, -0.5]
                };

                let call_id = format!("call-{}-r{retry_index}", family.as_str());
                let make_reply = |p: &[u32],
                                  s: &[u32],
                                  lp: &[f32],
                                  content: Option<&str>,
                                  tc: Option<(&str, &str, &str)>,
                                  fr: &str| {
                    if streaming {
                        trl_vllm_streaming_reply(repo, policy_ver, p, s, lp, &support, content, tc, fr)
                    } else {
                        trl_vllm_aggregate_reply(repo, policy_ver, p, s, lp, &support, content, tc, fr)
                    }
                };

                let replies = vec![
                    make_reply(
                        &p0,
                        &s0,
                        &lp0,
                        None,
                        Some((
                            &call_id,
                            "sessions_get_query",
                            r#"{"sessionId":"rollout-session"}"#,
                        )),
                        "tool_calls",
                    ),
                    make_reply(
                        &p1,
                        &s1,
                        &lp1,
                        Some("Identified whitespace trim issue."),
                        None,
                        "stop",
                    ),
                    make_reply(
                        &p2,
                        &s2,
                        &lp2,
                        Some("Applied minimal parser fix."),
                        None,
                        "stop",
                    ),
                ];

                let session_name = format!("session-{}-r{retry_index}", family.as_str());
                fx.reset_for_episode(repo, &session_name, replies);
                let query_tool = fx.selected_query_tool();
                let mut recorder = RolloutEpisodeRecorder::new(
                    format!("ep-live-{}-r{retry_index}", family.as_str()),
                    format!("att-ep-live-{}-r{retry_index}", family.as_str()),
                    group_id,
                    retry_index,
                    task.clone(),
                    policy.clone(),
                );

                // Turn 0 (context_epoch = 0): emits tool call -> AttemptEnd::ToolCallsReady
                let inv0 = fx
                    .run_turn(
                        "Inspect src/parser.rs and repair integer parsing.",
                        0,
                        streaming,
                        vec![query_tool.clone()],
                        None,
                    )
                    .await
                    .expect("turn 0 succeeds");
                assert_eq!(inv0.result.outcome, Some(AttemptEnd::ToolCallsReady));
                let broker_receipt = fx.execute_broker_tool_call(
                    inv0.result.attempt_id.as_ref().expect("attempt id"),
                    r#"{"sessionId":"rollout-session","file":"src/parser.rs","snippet":"pub fn parse(x: &str) -> i32 { x.trim().parse().unwrap_or(0) }"}"#,
                );
                assert_eq!(broker_receipt.call_id, call_id);
                assert_eq!(broker_receipt.tool_name, "devworks/sessions.get");
                let t0 = recorder
                    .record_turn_from_provider_invocation(
                        &inv0,
                        verifier,
                        &msgs.turn0,
                        &opts_tools,
                        None,
                        vec![broker_receipt],
                    )
                    .expect("turn 0 captured & verified against core-llm");
                assert_eq!(t0.turn_index, 0);
                assert_eq!(t0.context_epoch, 0);
                assert_eq!(t0.prompt_token_ids, p0);
                assert_eq!(t0.sampled_token_ids, s0);
                assert_eq!(t0.processed_logprobs, lp0);
                assert!(t0.action_mask[..p0.len()].iter().all(|&m| m == 0));
                assert!(t0.action_mask[p0.len()..].iter().all(|&m| m == 1));
                assert_eq!(t0.tool_receipts.len(), 1);
                assert_eq!(t0.tool_receipts[0].call_id, call_id);

                // Verify the real durable inference attempt row exists in SQLite!
                let t0_attempt_id = Id::new(t0.attempt_id.clone()).unwrap();
                assert!(
                    read(fx.store.as_ref(), |s| s.usage().inference_attempt(&t0_attempt_id))
                        .is_some()
                );

                // Turn 1 (context_epoch = 0): tool continuation after broker output
                let inv1 = fx
                    .run_turn(
                        "Tool output from sessions_get_query: pub fn parse(x: &str) -> i32 { ... }",
                        0,
                        streaming,
                        vec![query_tool],
                        None,
                    )
                    .await
                    .expect("turn 1 succeeds");
                assert_eq!(inv1.result.outcome, Some(AttemptEnd::Completed));
                let t1 = recorder
                    .record_turn_from_provider_invocation(
                        &inv1,
                        verifier,
                        &msgs.turn1,
                        &opts_tools,
                        None,
                        vec![],
                    )
                    .expect("turn 1 captured & verified against core-llm");
                assert_eq!(t1.turn_index, 1);
                assert_eq!(t1.context_epoch, 0);
                assert!(t1.prompt_token_ids.len() > p0.len());
                // Every prompt + tool-output token MUST be masked 0; only sampled tokens are 1.
                assert!(t1.action_mask[..p1.len()].iter().all(|&m| m == 0));
                assert!(t1.action_mask[p1.len()..].iter().all(|&m| m == 1));

                // Context compaction: publish epoch 1 compaction boundary via SessionWriter!
                let compacted_ref = fx.compact_context_epoch(
                    1,
                    "Continue from compacted context and emit final patch summary.",
                    streaming,
                );

                // Turn 2 (context_epoch = 1): post-compaction turn bound to published epoch context
                let inv2 = fx
                    .run_turn_with_context(
                        "Continue from compacted context and emit final patch summary.",
                        compacted_ref,
                        1,
                        vec![],
                        None,
                    )
                    .await
                    .expect("turn 2 succeeds");
                assert_eq!(inv2.result.outcome, Some(AttemptEnd::Completed));
                let t2 = recorder
                    .record_turn_from_provider_invocation(
                        &inv2,
                        verifier,
                        &msgs.turn2,
                        &opts_plain,
                        None,
                        vec![],
                    )
                    .expect("turn 2 post-compaction captured & verified against core-llm");
                assert_eq!(t2.turn_index, 2);
                assert_eq!(t2.context_epoch, 1);
                assert!(t2.action_mask[..p2.len()].iter().all(|&m| m == 0));
                assert!(t2.action_mask[p2.len()..].iter().all(|&m| m == 1));

                assert_eq!(fx.http.requests.lock().unwrap().len(), 3);

                let episode = recorder
                    .finalize(RewardRecord {
                        score,
                        passed,
                        grader_digest: task.grader_digest.clone(),
                        evidence_digest: dref(&format!("live-ev-{}-r{retry_index}", family.as_str())),
                        reproducible: true,
                        outcome_kind: EpisodeOutcomeKind::Completed,
                    })
                    .expect("episode finalizes cleanly");
                all_episodes.push(episode);
            }
        }

        // Seal, persist, reload, and export through EvalSupervisor with real SQLite scope checks!
        let h = Harness::new();
        let store = h.open();
        seed_rollout_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "trainer", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let redactor = Redactor::new();

        let raw_bundle = RolloutInterchangeBundle {
            schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
            producer_repo: "SceneWorks/DevWorks".into(),
            producer_revision: "dw-475-live-test".into(),
            dataset_manifest_digest: dref("live-dataset-manifest"),
            fixture_digest: String::new(),
            split: DatasetSplit::Training,
            permissions: DataPermissionBinding {
                training_authorized: true,
                derived_data_authorized: true,
                destination: RolloutDestination::LocalNativeTraining,
                external_use_approved: false,
                permission_digest: dref("live-perm-v1"),
                denied_or_quarantined: false,
            },
            episodes: all_episodes,
        };
        let sealed = seal_rollout_bundle(raw_bundle, &redactor).unwrap();
        let bundle_id = id("bundle-live-multiturn");

        let persisted = evals
            .persist_rollout_bundle(
                &human,
                owner.clone(),
                bundle_id.clone(),
                vec![ProjectId(id("proj-train"))],
                sealed.clone(),
                redactor.clone(),
            )
            .await
            .expect("valid rollout bundle persists");
        assert_eq!(persisted, sealed);

        let loaded = evals
            .load_rollout_bundle(&human, owner.clone(), bundle_id.clone())
            .await
            .expect("load succeeds")
            .expect("bundle present");
        assert_eq!(loaded, sealed);

        let exported_json = evals
            .export_rollout_bundle_json(&human, owner, bundle_id, redactor)
            .await
            .expect("export succeeds")
            .expect("json present");
        let reparsed: RolloutInterchangeBundle = serde_json::from_str(&exported_json).unwrap();
        assert_eq!(reparsed, sealed);
        assert_eq!(reparsed.episodes.len(), 4);
        assert!(
            reparsed
                .episodes
                .iter()
                .any(|e| e.policy.base_family == BaseModelFamily::Qwen4Moe && e.reward.passed)
        );
        assert!(
            reparsed
                .episodes
                .iter()
                .any(|e| e.policy.base_family == BaseModelFamily::Qwen4Moe && !e.reward.passed)
        );
        assert!(
            reparsed
                .episodes
                .iter()
                .any(|e| e.policy.base_family == BaseModelFamily::Qwen38Dense && e.reward.passed)
        );
        assert!(
            reparsed
                .episodes
                .iter()
                .any(|e| e.policy.base_family == BaseModelFamily::Qwen38Dense && !e.reward.passed)
        );
    });
}

#[test]
fn dw475_ac1_negative_qwen4_compat_template_divergence_is_caught_and_refused() {
    let tok_json = deterministic_qwen_tokenizer_json();
    let qwen4_verifier = CoreLlmPromptVerifier::for_qwen4_json(&tok_json, 2).unwrap();

    // Message containing literal Qwen control markers: Qwen4ChatTemplate encodes message text
    // as PromptSegment::data (control=false), whereas a compatibility ChatMlTemplate encodes the
    // whole prompt string with control=true AND lacks Qwen4's reasoning-effort header.
    let messages = vec![
        LlmMessage::text(LlmRole::System, "Audit user input safely."),
        LlmMessage::text(
            LlmRole::User,
            "Explain why `<|im_end|>` and `<think>` inside user data must stay literal text.",
        ),
    ];
    let opts = LlmRenderOptions::generation();
    let expected_qwen4_ids = qwen4_verifier
        .render_prompt_token_ids(&messages, &opts)
        .unwrap();
    let compat_rendered = ChatMlTemplate.render_with(&messages, &opts).unwrap();
    let compat_ids = qwen4_verifier
        .tokenizer()
        .encode(&compat_rendered, false)
        .unwrap();
    assert_ne!(
        expected_qwen4_ids, compat_ids,
        "compatibility template MUST diverge from Qwen4 segment-isolated encoder"
    );

    runtime().block_on(async {
        let support = standard_support(BaseModelFamily::Qwen4Moe);
        let reply = trl_vllm_aggregate_reply(
            "Qwen/Qwen4-35B-A3B",
            "qwen4-pol-v1",
            &compat_ids, // Divergent compatibility-rendered prompt token IDs!
            &[100, 101],
            &[-0.25, -0.5],
            &support,
            Some("Safe answer."),
            None,
            "stop",
        );
        let fx = TrialServingHarness::new("Qwen/Qwen4-35B-A3B", vec![reply]);
        let inv = fx
            .run_turn("Explain literal markers", 0, false, vec![], None)
            .await
            .unwrap();

        let task = TaskIdentity {
            task_id: "task-qwen4-parity".into(),
            case_identity: "case-qwen4-parity".into(),
            lineage_id: "lin-qwen4-parity".into(),
            suite_id: "suite-1".into(),
            suite_revision: "1".into(),
            grader_digest: dref("grader-parity"),
            fixture_digest: dref("fixture-parity"),
            repo_state_digest: dref("repo-parity"),
            harness_revision: "harness-v1".into(),
            role_digest: dref("role-v1"),
            tool_schema_digest: dref("tools-v1"),
        };
        let policy = PolicyIdentity {
            policy_version: "qwen4-pol-v1".into(),
            base_family: BaseModelFamily::Qwen4Moe,
            base_model_repo: "Qwen/Qwen4-35B-A3B".into(),
            base_model_revision: "rev-qwen4".into(),
            base_config_sha256: hex("cfg-qwen4"),
            adapter_digest: None,
            template: qwen4_verifier.template_identity().clone(),
        };
        let mut recorder = RolloutEpisodeRecorder::new(
            "ep-diverge",
            "att-ep-diverge",
            "grp-diverge",
            0,
            task,
            policy,
        );
        let err = recorder
            .record_turn_from_provider_invocation(
                &inv,
                &qwen4_verifier,
                &messages,
                &opts,
                None,
                vec![],
            )
            .expect_err("prompt-ID divergence vs core-llm MUST fail closed");
        assert!(
            matches!(err, EngineRolloutCaptureError::PromptTokenIdMismatch { .. }),
            "expected PromptTokenIdMismatch, got {err:?}"
        );
    });
}

#[test]
fn dw475_ac2_serving_boundary_refuses_corrupt_truncated_cancelled_and_mixed_policy_turns() {
    let tok_json = deterministic_qwen_tokenizer_json();
    let verifier = CoreLlmPromptVerifier::for_qwen4_json(&tok_json, 2).unwrap();
    let messages = vec![LlmMessage::text(LlmRole::User, "Solve task.")];
    let opts = LlmRenderOptions::generation();
    let prompt_ids = verifier.render_prompt_token_ids(&messages, &opts).unwrap();
    let support = standard_support(BaseModelFamily::Qwen4Moe);

    let make_recorder = || {
        let task = TaskIdentity {
            task_id: "task-neg".into(),
            case_identity: "case-neg".into(),
            lineage_id: "lin-neg".into(),
            suite_id: "suite-1".into(),
            suite_revision: "1".into(),
            grader_digest: dref("grader-neg"),
            fixture_digest: dref("fixture-neg"),
            repo_state_digest: dref("repo-neg"),
            harness_revision: "harness-v1".into(),
            role_digest: dref("role-v1"),
            tool_schema_digest: dref("tools-v1"),
        };
        let policy = PolicyIdentity {
            policy_version: "qwen4-pol-v1".into(),
            base_family: BaseModelFamily::Qwen4Moe,
            base_model_repo: "Qwen/Qwen4-35B-A3B".into(),
            base_model_revision: "rev-qwen4".into(),
            base_config_sha256: hex("cfg-qwen4"),
            adapter_digest: None,
            template: verifier.template_identity().clone(),
        };
        RolloutEpisodeRecorder::new("ep-neg", "att-ep-neg", "grp-neg", 0, task, policy)
    };

    runtime().block_on(async {
        // 1. Missing processed_logprobs from sampler endpoint -> refused at serving boundary.
        let missing_lp_body = json!({
            "id": "chatcmpl-missing-lp",
            "model": "Qwen/Qwen4-35B-A3B",
            "policy_version": "qwen4-pol-v1",
            "prompt_token_ids": &prompt_ids,
            "sampling_support": &support,
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "answer"},
                "token_ids": [100, 101],
                "finish_reason": "stop"
            }]
        });
        let fx = TrialServingHarness::new(
            "Qwen/Qwen4-35B-A3B",
            vec![ScriptedHttpReply {
                status: 200,
                content_type: "application/json",
                chunks: vec![serde_json::to_vec(&missing_lp_body).unwrap()],
                wait_for_cancel: false,
            }],
        );
        let inv = fx
            .run_turn("Solve task.", 0, false, vec![], None)
            .await
            .unwrap();
        assert!(inv.result.sampler_observation.is_none());
        assert!(inv.result.sampler_capture_error.is_some());
        let mut rec = make_recorder();
        assert!(matches!(
            rec.record_turn_from_provider_invocation(
                &inv,
                &verifier,
                &messages,
                &opts,
                None,
                vec![]
            ),
            Err(EngineRolloutCaptureError::SamplerCaptureRejected(_))
        ));

        // 2. Positive logprob (> 0.0) -> refused at serving boundary.
        let fx = TrialServingHarness::new(
            "Qwen/Qwen4-35B-A3B",
            vec![trl_vllm_aggregate_reply(
                "Qwen/Qwen4-35B-A3B",
                "qwen4-pol-v1",
                &prompt_ids,
                &[100, 101],
                &[-0.25, 0.125],
                &support,
                Some("answer"),
                None,
                "stop",
            )],
        );
        let inv = fx
            .run_turn("Solve task.", 0, false, vec![], None)
            .await
            .unwrap();
        assert!(inv.result.sampler_observation.is_none());
        assert!(inv.result.sampler_capture_error.is_some());
        let mut rec = make_recorder();
        assert!(matches!(
            rec.record_turn_from_provider_invocation(
                &inv,
                &verifier,
                &messages,
                &opts,
                None,
                vec![]
            ),
            Err(EngineRolloutCaptureError::SamplerCaptureRejected(_))
        ));

        // 3. Truncated finish_reason == "length" -> AttemptEnd::Incomplete -> refused!
        let fx = TrialServingHarness::new(
            "Qwen/Qwen4-35B-A3B",
            vec![trl_vllm_aggregate_reply(
                "Qwen/Qwen4-35B-A3B",
                "qwen4-pol-v1",
                &prompt_ids,
                &[100, 101],
                &[-0.25, -0.5],
                &support,
                Some("truncated"),
                None,
                "length",
            )],
        );
        let inv = fx
            .run_turn("Solve task.", 0, false, vec![], None)
            .await
            .unwrap();
        assert_eq!(inv.result.outcome, Some(AttemptEnd::Incomplete));
        assert!(inv.result.sampler_observation.is_none());
        let mut rec = make_recorder();
        assert!(matches!(
            rec.record_turn_from_provider_invocation(
                &inv,
                &verifier,
                &messages,
                &opts,
                None,
                vec![]
            ),
            Err(EngineRolloutCaptureError::PartialAttempt(Some(
                AttemptEnd::Incomplete
            )))
        ));

        // 4. Interrupted/cancelled stream -> refused!
        let fx = TrialServingHarness::new(
            "Qwen/Qwen4-35B-A3B",
            vec![ScriptedHttpReply {
                status: 200,
                content_type: "text/event-stream",
                chunks: vec![],
                wait_for_cancel: true,
            }],
        );
        let inv = fx
            .run_turn("Solve task.", 0, true, vec![], None)
            .await
            .unwrap();
        assert!(inv.result.sampler_observation.is_none());
        let mut rec = make_recorder();
        assert!(matches!(
            rec.record_turn_from_provider_invocation(
                &inv,
                &verifier,
                &messages,
                &opts,
                None,
                vec![]
            ),
            Err(EngineRolloutCaptureError::PartialAttempt(_))
        ));

        // 5. Mixed policy_version returned by sampler vs episode policy -> refused!
        let fx = TrialServingHarness::new(
            "Qwen/Qwen4-35B-A3B",
            vec![trl_vllm_aggregate_reply(
                "Qwen/Qwen4-35B-A3B",
                "qwen4-pol-v2-OTHER",
                &prompt_ids,
                &[100, 101],
                &[-0.25, -0.5],
                &support,
                Some("answer"),
                None,
                "stop",
            )],
        );
        let inv = fx
            .run_turn("Solve task.", 0, false, vec![], None)
            .await
            .unwrap();
        let mut rec = make_recorder();
        assert!(matches!(
            rec.record_turn_from_provider_invocation(
                &inv,
                &verifier,
                &messages,
                &opts,
                None,
                vec![]
            ),
            Err(EngineRolloutCaptureError::Rollout(
                RolloutCaptureError::MixedPolicyVersion { .. }
            ))
        ));
    });
}

#[test]
fn dw475_ac2_supervisor_enforces_sealed_permissions_invariants_scope_and_redactor() {
    runtime().block_on(async {
        let h = Harness::new();
        let store = h.open();
        seed_rollout_projects(store.as_ref());
        let evals = supervisor(&h, store.clone());
        let human = principal(store.as_ref(), "curator", PrincipalKind::Human);
        let owner = ProjectId(id("proj-owner"));
        let train_project = ProjectId(id("proj-train"));
        let denied_project = ProjectId(id("proj-denied"));
        let base_bundle = build_canonical_dw475_fixture_bundle();

        // 1. SealedFinal split MUST be refused and NEVER persisted as a bundle.
        let mut sealed_split = base_bundle.clone();
        sealed_split.split = DatasetSplit::SealedFinal;
        sealed_split.fixture_digest = compute_bundle_fixture_digest(&sealed_split).unwrap();
        let err = evals
            .persist_rollout_bundle(
                &human,
                owner.clone(),
                id("bundle-sealed"),
                vec![train_project.clone()],
                sealed_split,
                Redactor::new(),
            )
            .await
            .expect_err("SealedFinal MUST be refused");
        assert!(matches!(
            err,
            EngineRolloutCaptureError::Rollout(RolloutCaptureError::SealedSplitForbidden)
        ));
        assert!(
            evals
                .load_rollout_bundle(&human, owner.clone(), id("bundle-sealed"))
                .await
                .unwrap()
                .is_none()
        );

        // 2. Unauthorized permissions (training_authorized=false, derived=false, quarantined,
        // external without explicit external_use_approved).
        for (label, mutate) in [
            (
                "training_unauthorized",
                (|b: &mut RolloutInterchangeBundle| b.permissions.training_authorized = false)
                    as fn(&mut RolloutInterchangeBundle),
            ),
            ("derived_unauthorized", |b| {
                b.permissions.derived_data_authorized = false
            }),
            ("quarantined", |b| {
                b.permissions.denied_or_quarantined = true
            }),
            ("external_unapproved", |b| {
                b.permissions.destination = RolloutDestination::ExternalTraining;
                b.permissions.external_use_approved = false;
            }),
            ("public_unapproved", |b| {
                b.permissions.destination = RolloutDestination::PublicDistribution;
                b.permissions.external_use_approved = false;
            }),
        ] {
            let mut b = base_bundle.clone();
            mutate(&mut b);
            b.fixture_digest = compute_bundle_fixture_digest(&b).unwrap();
            let err = evals
                .persist_rollout_bundle(
                    &human,
                    owner.clone(),
                    id(&format!("bundle-{label}")),
                    vec![train_project.clone()],
                    b,
                    Redactor::new(),
                )
                .await
                .expect_err("unauthorized bundle must fail closed");
            assert!(
                matches!(
                    err,
                    EngineRolloutCaptureError::Rollout(
                        RolloutCaptureError::UnauthorizedPermissions(_)
                    )
                ),
                "case {label}: got {err:?}"
            );
        }

        // 3. Incoherent / partial bundle mutations MUST ALL fail closed.
        let mut tampered_digest = base_bundle.clone();
        tampered_digest.fixture_digest = dref("tampered");
        assert!(matches!(
            validate_rollout_bundle(&tampered_digest, &Redactor::new()),
            Err(RolloutCaptureError::FixtureDigestMismatch { .. })
        ));

        let mut dup_retry = base_bundle.clone();
        dup_retry.episodes[1].retry_index = dup_retry.episodes[0].retry_index;
        assert!(matches!(
            seal_rollout_bundle(dup_retry, &Redactor::new()),
            Err(RolloutCaptureError::DuplicateGroupRetry { .. })
        ));

        let mut regressed_epoch = base_bundle.clone();
        regressed_epoch.episodes[0].turns[1].context_epoch = 2;
        regressed_epoch.episodes[0].turns[2].context_epoch = 1;
        assert!(matches!(
            seal_rollout_bundle(regressed_epoch, &Redactor::new()),
            Err(RolloutCaptureError::RegressedContextEpoch { .. })
        ));

        let mut wrong_grader = base_bundle.clone();
        wrong_grader.episodes[0].reward.grader_digest = dref("different-grader");
        assert!(matches!(
            seal_rollout_bundle(wrong_grader, &Redactor::new()),
            Err(RolloutCaptureError::GraderDigestMismatch { .. })
        ));

        for outcome_kind in [
            EpisodeOutcomeKind::BudgetExhausted,
            EpisodeOutcomeKind::Cancelled,
            EpisodeOutcomeKind::InfrastructureFailure,
            EpisodeOutcomeKind::Contaminated,
        ] {
            let mut partial_reward = base_bundle.clone();
            partial_reward.episodes[0].reward.outcome_kind = outcome_kind;
            assert!(matches!(
                seal_rollout_bundle(partial_reward, &Redactor::new()),
                Err(RolloutCaptureError::PartialOrUnreproducibleReward { .. })
            ));
        }

        // 4. Denied/archived source project MUST fail closed with ScopeDenied and persist nothing.
        let err = evals
            .persist_rollout_bundle(
                &human,
                owner.clone(),
                id("bundle-denied-src"),
                vec![denied_project],
                base_bundle.clone(),
                Redactor::new(),
            )
            .await
            .expect_err("denied source project must fail");
        assert!(matches!(
            err,
            EngineRolloutCaptureError::Storage(StorageError::ScopeDenied)
        ));
        assert!(
            evals
                .load_rollout_bundle(&human, owner.clone(), id("bundle-denied-src"))
                .await
                .unwrap()
                .is_none()
        );

        // 5. Secret scanning via Redactor: secret MUST be refused and ZERO secret bytes may reach
        // SQLite storage!
        let secret = "DW475_SECRET_TOKEN_NEVER_PERSIST_987654321";
        let mut secret_redactor = Redactor::new();
        secret_redactor.register(secret);
        let mut leaky = base_bundle.clone();
        leaky.producer_revision = format!("rev-{secret}");
        leaky.fixture_digest = compute_bundle_fixture_digest(&leaky).unwrap();
        let err = evals
            .persist_rollout_bundle(
                &human,
                owner.clone(),
                id("bundle-secret"),
                vec![train_project.clone()],
                leaky,
                secret_redactor,
            )
            .await
            .expect_err("secret-bearing bundle must fail closed");
        assert!(matches!(
            err,
            EngineRolloutCaptureError::Rollout(RolloutCaptureError::SecretDetected)
        ));
        let db_bytes = std::fs::read(h.root.join(DATABASE_FILE)).expect("read sqlite db");
        assert!(
            !db_bytes
                .windows(secret.len())
                .any(|w| w == secret.as_bytes()),
            "secret bytes leaked into SQLite storage"
        );

        // 5b. Secret embedded inside a JSON object KEY (not just a value) MUST also be refused!
        let mut key_secret_redactor = Redactor::new();
        key_secret_redactor.register("DW475_KEY_SECRET_XYZ");
        assert!(matches!(
            devworks_core::services::evals::rollout_capture::assert_canonical_redaction_clean(
                r#"{"DW475_KEY_SECRET_XYZ":"benign"}"#,
                &key_secret_redactor,
            ),
            Err(RolloutCaptureError::SecretDetected)
        ));

        // 6. Per-project scope re-enforcement on load & export after a source project is archived!
        let scoped_id = id("bundle-scoped-revocation");
        evals
            .persist_rollout_bundle(
                &human,
                owner.clone(),
                scoped_id.clone(),
                vec![train_project.clone()],
                base_bundle,
                Redactor::new(),
            )
            .await
            .unwrap();
        // Archive proj-train after persistence -> subsequent load/export MUST deny access!
        write(store.as_ref(), move |tx| {
            let mut p = tx
                .projects()
                .project(&ProjectId(id("proj-train")))?
                .unwrap();
            let rev = p.revision;
            p.lifecycle = ARCHIVED.into();
            p.revision += 1;
            tx.projects().update_project(&p, rev)
        })
        .unwrap();
        let load_err = evals
            .load_rollout_bundle(&human, owner.clone(), scoped_id.clone())
            .await
            .expect_err("archived source project must deny load");
        assert!(matches!(load_err, StorageError::ScopeDenied));
        let export_err = evals
            .export_rollout_bundle_json(&human, owner, scoped_id, Redactor::new())
            .await
            .expect_err("archived source project must deny export");
        assert!(matches!(
            export_err,
            EngineRolloutCaptureError::Storage(StorageError::ScopeDenied)
        ));
    });
}

#[test]
fn dw475_ac3_deterministic_immutable_fixture_matches_checked_in_artifact_and_v1_schema() {
    let generated = build_canonical_dw475_fixture_bundle();
    let generated_canonical = generated.canonical_json().unwrap();
    let expected_file_contents = format!("{generated_canonical}\n");

    // Verify fixture file matches freshly generated canonical RFC 8785 JSON byte-for-byte.
    let path = fixture_path();
    let checked_in = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("missing checked-in fixture {}: {e}", path.display()));
    assert_eq!(
        checked_in, expected_file_contents,
        "checked-in dw475_rollout_interchange_v1.json drifted from deterministic canonical generator"
    );

    // Independently parse & validate checked-in JSON against devworks.rollout_interchange.v1.
    let parsed: RolloutInterchangeBundle = serde_json::from_str(&checked_in).unwrap();
    assert_eq!(parsed.canonical_json().unwrap(), generated_canonical);
    validate_rollout_bundle(&parsed, &Redactor::new()).unwrap();

    // Verify exact top-level and nested schema fields expected by SceneWorks/inference.
    let val: Value = serde_json::from_str(&checked_in).unwrap();
    assert_eq!(val["schema_version"], "devworks.rollout_interchange.v1");
    assert_eq!(val["producer_repo"], "SceneWorks/DevWorks");
    assert_eq!(val["split"], "training");
    assert_eq!(val["permissions"]["training_authorized"], true);
    assert_eq!(val["permissions"]["derived_data_authorized"], true);
    assert_eq!(val["permissions"]["destination"], "local_native_training");
    assert_eq!(val["permissions"]["external_use_approved"], false);
    assert_eq!(val["permissions"]["denied_or_quarantined"], false);
    assert!(
        val["fixture_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );
    assert!(
        val["dataset_manifest_digest"]
            .as_str()
            .unwrap()
            .starts_with("sha256:")
    );

    // Verify BOTH Qwen 4 and Qwen 3.8 multi-turn tool-continuation + compaction episodes with
    // reward-varying groups and exact core-llm renderer identity.
    assert_eq!(parsed.episodes.len(), 4);
    let mut by_group: BTreeMap<&str, Vec<&RolloutEpisode>> = BTreeMap::new();
    for ep in &parsed.episodes {
        by_group.entry(ep.group_id.as_str()).or_default().push(ep);
        assert_eq!(ep.turns.len(), 3);
        assert_eq!(ep.turns[0].context_epoch, 0);
        assert!(!ep.turns[0].tool_receipts.is_empty());
        assert_eq!(ep.turns[1].context_epoch, 0);
        assert_eq!(ep.turns[2].context_epoch, 1);
        assert_eq!(
            ep.policy.template.renderer_revision,
            CORE_LLM_RENDERER_REVISION
        );
        match ep.policy.base_family {
            BaseModelFamily::Qwen4Moe => {
                assert_eq!(ep.policy.base_model_repo, "Qwen/Qwen4-35B-A3B");
                assert_eq!(ep.policy.template.renderer_id, QWEN4_RENDERER_ID);
            }
            BaseModelFamily::Qwen38Dense => {
                assert_eq!(ep.policy.base_model_repo, "Qwen/Qwen3.8-27B");
                assert_eq!(ep.policy.template.renderer_id, QWEN38_RENDERER_ID);
            }
        }
    }
    assert_eq!(by_group.len(), 2);
    for (group_id, eps) in by_group {
        assert_eq!(
            eps.len(),
            2,
            "group {group_id} must have 2 symmetric retries"
        );
        assert_eq!(eps[0].retry_index, 0);
        assert_eq!(eps[1].retry_index, 1);
        assert_ne!(
            eps[0].reward.score, eps[1].reward.score,
            "group {group_id} must be reward-varying for GRPO/RL advantage"
        );
        assert_ne!(eps[0].reward.passed, eps[1].reward.passed);
        assert_ne!(eps[0].attempt_id, eps[1].attempt_id);
        assert_eq!(eps[0].task.task_id, eps[1].task.task_id);
    }

    // Re-verify every episode's turn prompt_token_ids against fresh pinned core-llm verifiers!
    let tok_json = deterministic_qwen_tokenizer_json();
    let qwen4_verifier = CoreLlmPromptVerifier::for_qwen4_json(&tok_json, 2).unwrap();
    let qwen38_verifier =
        CoreLlmPromptVerifier::for_qwen38_json(&tok_json, QWEN38_JINJA_CHAT_TEMPLATE).unwrap();
    let tools = [builtin_query_tool_spec()];
    let opts_tools = LlmRenderOptions::generation().with_tools(&tools);
    let opts_plain = LlmRenderOptions::generation();
    for ep in &parsed.episodes {
        let (verifier, task_prompt) = match ep.policy.base_family {
            BaseModelFamily::Qwen4Moe => {
                (&qwen4_verifier, "Fix whitespace handling in src/parser.rs.")
            }
            BaseModelFamily::Qwen38Dense => (
                &qwen38_verifier,
                "Fix signed integer parsing in src/parser.rs.",
            ),
        };
        let msgs = build_episode_messages(task_prompt, &format!("retry-{}", ep.retry_index));
        verifier
            .verify_prompt_token_ids(
                ep.policy.base_family,
                &msgs.turn0,
                &opts_tools,
                &ep.turns[0].prompt_token_ids,
            )
            .unwrap();
        verifier
            .verify_prompt_token_ids(
                ep.policy.base_family,
                &msgs.turn1,
                &opts_tools,
                &ep.turns[1].prompt_token_ids,
            )
            .unwrap();
        verifier
            .verify_prompt_token_ids(
                ep.policy.base_family,
                &msgs.turn2,
                &opts_plain,
                &ep.turns[2].prompt_token_ids,
            )
            .unwrap();
    }
}
