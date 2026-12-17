//! Trusted native output persistence. Provider bytes are data, never a storage callback.
use super::live::{LiveTurns, PreviewDelta};
use devworks_core::locks::LockExt;
use devworks_core::{
    context::InvocationContext,
    ports::{IdKind, storage::*},
    protocol::{AttemptId, Counter, EventId, Protocol, Revision, provider::*},
    providers::{
        PreparedRequest,
        decode::{DecodedFrame, DecodedToolCall},
        sampler::{RolloutFinishReason, SamplerTurnCapture, SamplerTurnObservation},
    },
    services::{
        artifacts::{ArtifactService, version_ref},
        evals::skill_delivery::{self, RecordedSkillRead},
        sessions::{
            transcript::{BatchOutcome, SessionBatch, SessionWriter},
            turn::{self, TurnAssembler},
        },
        usage::{
            accounting::{self, AttemptEnd},
            host::{OwnedInferenceSink, WriteFence},
        },
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

/// Host-only completed result. Embeddings have their own durable vector artifacts; they never
/// masquerade as assistant text or alter a conversation pin.
#[derive(Clone, Debug, Default)]
pub struct ProviderResult {
    pub attempt_id: Option<AttemptId>,
    pub binding: Option<NativeBinding>,
    /// Transcript position before this native turn's first durable entry. Replay uses it to
    /// select only this attempt's exchange, even after other turns append to the session.
    pub turn_start_sequence: Option<i64>,
    pub(crate) guarded_plan: Option<crate::guarded_tools::BoundPlan>,
    pub source_context: Option<ArtifactRef>,
    /// Trusted host-selected instruction targets at the original generation admission.
    pub instruction_targets: Option<Vec<(devworks_core::protocol::Id, Vec<String>)>>,
    pub vector_artifacts: Vec<ArtifactRef>,
    pub result_artifact: Option<ArtifactRef>,
    pub outcome: Option<AttemptEnd>,
    pub faults: Vec<String>,
    pub retry_at_ms: Option<i64>,
    /// Effective output cap from the encoded embedded-local request.
    pub effective_output_reservation_tokens: Option<u32>,
    /// Exact sampler-side turn observation captured at the serving boundary (DW-475).
    /// Populated only when the attempt settled cleanly with valid sampler telemetry.
    pub sampler_observation: Option<SamplerTurnObservation>,
    /// Fail-closed refusal reason when sampler telemetry was corrupt or the attempt was partial.
    pub sampler_capture_error: Option<String>,
}
impl ProviderResult {
    pub(super) fn refuse_local(
        &mut self,
        attempt: &StoredInferenceAttempt,
        refusal: super::local::AdmissionRefusal,
    ) -> StorageError {
        if let Some(code) = refusal.code() {
            self.attempt_id = Some(AttemptId(attempt.attempt_id.clone()));
            self.outcome = Some(AttemptEnd::Failed);
            self.faults.push(code.into());
        }
        refusal.storage()
    }

    pub(super) fn local_refusal(&self) -> Option<StorageError> {
        let [code] = self.faults.as_slice() else {
            return None;
        };
        match self.outcome {
            Some(AttemptEnd::Failed) => {
                super::local::AdmissionRefusal::from_code(code).map(|refusal| refusal.storage())
            }
            Some(AttemptEnd::UnknownTail) => super::local::replay_synchronization_failure(code),
            _ => None,
        }
    }

    pub(super) fn receipt_payload(&self, attempt: &StoredInferenceAttempt) -> Value {
        let mut payload = json!({
            "outcome": self.outcome.map(|o| o.label()),
            "attemptId": self.attempt_id,
            "sessionId": attempt.session_id,
            "binding": self.binding,
            "turnStartSequence": self.turn_start_sequence,
            "sourceContext": self.source_context,
            "instructionTargets": self.instruction_targets,
            "vectorArtifacts": self.vector_artifacts,
            "resultArtifact": self.result_artifact,
            "faults": self.faults,
            "retryAtMs": self.retry_at_ms
        });
        if let Some(plan) = &self.guarded_plan {
            payload["guardedPlan"] = json!(plan);
        }
        if let Some(tokens) = self.effective_output_reservation_tokens {
            payload["effectiveOutputReservationTokens"] = json!(tokens);
        }
        payload
    }
}

pub(super) fn append_provider_receipt(
    tx: &mut dyn WriteTransaction,
    attempt: &StoredInferenceAttempt,
    payload: Value,
) -> Result<EventId, StorageError> {
    let event = EventId(tx.new_id(IdKind::Event));
    tx.history().append(NewEvent {
        id: event.clone(),
        actor: attempt.actor_id.clone(),
        project_id: attempt.project_id.clone(),
        root_id: attempt.execution_root_id.clone(),
        operation_id: Some(attempt.operation_id.clone()),
        aggregate_kind: skill_delivery::PROVIDER_RESULT_AGGREGATE.into(),
        aggregate_id: attempt.attempt_id.as_str().into(),
        aggregate_revision: 1,
        kind: skill_delivery::PROVIDER_RESULT_KIND.into(),
        payload,
    })?;
    Ok(event)
}

pub type ResultChannel = Arc<Mutex<ProviderResult>>;

pub struct SourceProvenance {
    pub context: Option<ArtifactRef>,
    pub document_index: Option<(devworks_core::protocol::Id, i64)>,
    pub document_vision_witness: Option<String>,
    pub instruction_targets: Option<Vec<(devworks_core::protocol::Id, Vec<String>)>>,
}

const MAX_CONTENT_BYTES: usize = 64 * 1024 * 1024;
const MAX_CONTENT_ITEMS: usize = 65536;
const MAX_DELEGATE_CALLS_PER_TURN: usize = 16;

enum ArtifactKind {
    Evidence,
    ToolArguments(Option<RecordedSkillRead>),
    NativeContinuation,
    CompactionSummary,
    SampledText,
    ManagedTurn,
    DocumentVision,
    Dreaming,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Detached {
    No,
    Compaction,
    SampledText,
    DocumentVision,
    Dreaming,
}
pub struct ProviderSink {
    store: Arc<dyn ApplicationStore>,
    artifacts: Arc<ArtifactService>,
    context: InvocationContext,
    prepared: PreparedRequest,
    detached: Detached,
    managed: Option<super::managed_turn::ManagedFrames>,
    private_route_health: bool,
    intermediate_tool_window: bool,
    assembler: TurnAssembler,
    /// Private content slots use provider item/sub-block positions, independently of when
    /// completion evidence becomes releasable. No placeholder enters the transcript.
    content: BTreeMap<(u64, u64), Vec<ProviderBody>>,
    content_bytes: usize,
    content_items: usize,
    vision_output_limit: bool,
    delegate_calls: usize,
    live: Option<Arc<LiveTurns>>,
    live_session: Option<devworks_core::protocol::Id>,
    reasoning_cancel: Option<CancellationRegistration>,
    local_cancellation: Option<Cancellation>,
    local_terminal_cancelled: bool,
    last_sequence: Option<i64>,
    turn_start_sequence: Option<i64>,
    source_context: Option<ArtifactRef>,
    document_index: Option<(devworks_core::protocol::Id, i64)>,
    document_vision_witness: Option<String>,
    instruction_targets: Option<Vec<(devworks_core::protocol::Id, Vec<String>)>>,
    sequence: i64,
    embedding: Option<(
        devworks_core::protocol::data::EmbeddingSpace,
        Vec<ArtifactRef>,
    )>,
    vectors: BTreeMap<u64, Vec<f32>>,
    result: ResultChannel,
    limit: devworks_core::providers::limits::LimitReading,
    retry_at: Option<i64>,
    http_status: u16,
    entitlement_refused: bool,
    limited: bool,
    access: Option<devworks_core::providers::ProviderAccessBasis>,
    evidence: Vec<Value>,
    evidence_bytes: usize,
    sampler_capture: Option<SamplerTurnCapture>,
}
impl ProviderSink {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        context: InvocationContext,
        prepared: PreparedRequest,
        source: SourceProvenance,
        embedding: Option<(
            devworks_core::protocol::data::EmbeddingSpace,
            Vec<ArtifactRef>,
        )>,
        result: ResultChannel,
    ) -> Self {
        Self {
            store,
            artifacts,
            context,
            prepared,
            detached: Detached::No,
            managed: None,
            private_route_health: false,
            intermediate_tool_window: false,
            assembler: TurnAssembler::positioned(),
            content: BTreeMap::new(),
            content_bytes: 0,
            content_items: 0,
            vision_output_limit: false,
            delegate_calls: 0,
            live: None,
            live_session: None,
            reasoning_cancel: None,
            local_cancellation: None,
            local_terminal_cancelled: false,
            last_sequence: None,
            turn_start_sequence: None,
            source_context: source.context,
            instruction_targets: source.instruction_targets,
            document_index: source.document_index,
            document_vision_witness: source.document_vision_witness,
            sequence: 0,
            embedding,
            vectors: BTreeMap::new(),
            result,
            limit: Default::default(),
            retry_at: None,
            http_status: 0,
            entitlement_refused: false,
            limited: false,
            access: None,
            evidence: Vec::new(),
            evidence_bytes: 0,
            sampler_capture: None,
        }
    }
    pub(crate) fn with_compaction(mut self) -> Self {
        self.detached = Detached::Compaction;
        self
    }
    /// Text for an MCP sampling request: an artifact only, with no transcript or live preview.
    pub(crate) fn with_private_route_health(mut self, managed: bool) -> Self {
        self.private_route_health = managed;
        self
    }
    pub(crate) fn with_managed_turn(mut self) -> Self {
        self.detached = Detached::SampledText;
        self.managed = Some(Default::default());
        self
    }
    pub(crate) fn with_sampled_text(mut self) -> Self {
        self.detached = Detached::SampledText;
        self
    }
    pub(crate) fn with_document_vision(mut self) -> Self {
        self.detached = Detached::DocumentVision;
        self
    }

    pub(crate) fn with_dreaming(mut self) -> Self {
        self.detached = Detached::Dreaming;
        self
    }

    pub(crate) fn with_turn_start_sequence(mut self, sequence: Option<i64>) -> Self {
        self.turn_start_sequence = sequence;
        self
    }
    pub(crate) fn with_live(mut self, live: Arc<LiveTurns>) -> Self {
        self.live = Some(live);
        self
    }

    fn accept_preview_delta(
        &mut self,
        attempt: &StoredInferenceAttempt,
        delta: PreviewDelta<'_>,
        fence: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        let (Some(live), Some(session)) = (&self.live, &attempt.session_id) else {
            return cancellation.while_active(|| Ok(()));
        };
        let should_watch = matches!(&delta, PreviewDelta::Reasoning(text) if !text.is_empty());
        let context = self.context.clone();
        let current = attempt.clone();
        let binding = self.prepared.identity.binding.clone();
        let epoch = binding.context_epoch.get();
        let attempt_id = &self.prepared.identity.attempt_id;
        fence.publication(|| {
            run_write(self.store.as_ref(), WriteOptions::observed(), move |tx| {
                validate(tx, &context, &current)?;
                validate_binding(tx, &binding)
            })?;
            // Validation can wait on the writer. Let Stop win if the delta has yet to commit.
            cancellation.while_active(|| live.append(session, attempt_id, epoch, delta))
        })?;
        self.live_session = Some(session.clone());
        if should_watch && self.reasoning_cancel.is_none() {
            self.reasoning_cancel =
                Some(live.watch_reasoning_cancellation(session, attempt_id, cancellation));
        }
        Ok(())
    }

    /// A later window still needs to check its tools before Chat publishes a terminal answer.
    /// Intermediate windows retain provider evidence and native continuations.
    pub(crate) fn with_intermediate_tool_window(mut self) -> Self {
        self.intermediate_tool_window = true;
        self
    }
    fn evidence(
        &mut self,
        attempt: &StoredInferenceAttempt,
        value: Value,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        if self.detached == Detached::DocumentVision {
            // Keep only the typed result and metered usage. Raw native frames may contain
            // transcribed document text and must not create an independent provider artifact.
            return Ok(());
        }
        self.evidence_bytes = self.evidence_bytes.saturating_add(value.to_string().len());
        self.evidence.push(value);
        if self.evidence_bytes >= 1024 * 1024 {
            self.flush_evidence(attempt, fence)?;
        }
        Ok(())
    }
    fn flush_evidence(
        &mut self,
        attempt: &StoredInferenceAttempt,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        if self.evidence.is_empty() {
            return Ok(());
        }
        let bytes = serde_json::to_vec(&json!({
            "version": 1,
            "requestId": attempt.request_id,
            "attemptId": attempt.attempt_id,
            "binding": self.prepared.identity.binding,
            "observations": self.evidence
        }))
        .map_err(|_| invalid("provider evidence JSON"))?;
        self.artifact(
            attempt,
            &bytes,
            "Provider evidence batch",
            "application/vnd.devworks.provider-evidence+json",
            ArtifactKind::Evidence,
            fence,
        )?;
        self.evidence.clear();
        self.evidence_bytes = 0;
        Ok(())
    }
    fn stage_content(
        &mut self,
        position: (u64, u64),
        body: ProviderBody,
    ) -> Result<(), StorageError> {
        // The decoder independently bounds the complete raw response to 32 MiB and 65536
        // observations. Bound this private representation too, including generated refs.
        let (bytes, limit) = if self.detached == Detached::DocumentVision {
            let ProviderBody::TextDelta { text, .. } = &body else {
                return Err(invalid("document vision emitted non-text content"));
            };
            (
                text.len(),
                devworks_core::services::documents::vision::MAX_TRANSCRIPTION_BYTES,
            )
        } else {
            (
                serde_json::to_vec(&body)
                    .map_err(|_| invalid("provider content JSON"))?
                    .len(),
                MAX_CONTENT_BYTES,
            )
        };
        if self.vision_output_limit {
            return Ok(());
        }
        if self.content_items >= MAX_CONTENT_ITEMS
            || self.content_bytes.saturating_add(bytes) > limit
        {
            if self.detached == Detached::DocumentVision {
                // Discard any partial transcription while the producer drains usage and closes.
                self.content.clear();
                self.vision_output_limit = true;
                return Ok(());
            }
            return Err(invalid("private provider turn exceeds content bound"));
        }
        self.content_bytes += bytes;
        self.content_items += 1;
        self.content.entry(position).or_default().push(body);
        Ok(())
    }

    fn position(&self, ordinal: u64, part: u64, kind: u64) -> (u64, u64) {
        if matches!(
            self.prepared.profile,
            EndpointProfile::CompatibleChat | EndpointProfile::OpenRouterChat
        ) {
            // Chat's single native reasoning unit/call group reserves its first observed
            // position. Native call ordinals remain independent within the call group.
            (part, if kind == 2 { ordinal } else { 0 })
        } else {
            (ordinal, part)
        }
    }

    fn event(
        &mut self,
        attempt: &StoredInferenceAttempt,
        body: ProviderBody,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        let sequence = self.sequence + 1;
        self.assembler
            .accept(&ProviderEvent {
                protocol: Protocol::Draft1,
                request_id: self.prepared.identity.request_id.clone(),
                attempt_id: self.prepared.identity.attempt_id.clone(),
                binding: self.prepared.identity.binding.clone(),
                sequence: Revision::new(sequence).map_err(invalid)?,
                event: body,
            })
            .map_err(|_| invalid("invalid normalized provider turn"))?;
        let bodies = self.assembler.take();
        let cancellation = if self.assembler.terminal().is_some() {
            self.local_cancellation.take()
        } else {
            None
        };
        if let Some((before, last, cancelled)) =
            self.append(attempt, bodies, fence, cancellation)?
        {
            self.turn_start_sequence.get_or_insert(before);
            self.last_sequence = Some(last);
            self.local_terminal_cancelled |= cancelled;
        }
        self.sequence = sequence;
        Ok(())
    }
    fn append(
        &self,
        attempt: &StoredInferenceAttempt,
        mut bodies: Vec<TranscriptBody>,
        fence: &WriteFence,
        cancellation: Option<Cancellation>,
    ) -> Result<Option<(i64, i64, bool)>, StorageError> {
        if bodies.is_empty() && cancellation.is_none() {
            return Ok(None);
        }
        let store = self.store.clone();
        let context = self.context.clone();
        let attempt = attempt.clone();
        let epoch = self.prepared.identity.binding.context_epoch.get();
        let binding = self.prepared.identity.binding.clone();
        let mut turn_boundary = self
            .last_sequence
            .is_none()
            .then(|| self.prepared.evaluation_sources.clone());
        fence.write(store.as_ref(), move |tx| {
            validate(tx, &context, &attempt)?;
            validate_binding(tx, &binding)?;
            // Accept the terminal state before writing its rows. If cancellation already
            // won, append the accepted answer as interrupted and discard the native items
            // and calls. None of the broker effects are possible before this transaction.
            let cancelled = cancellation
                .is_some_and(|cancellation| cancellation.while_active(|| Ok(())).is_err());
            if cancelled {
                bodies.retain(|body| matches!(body, TranscriptBody::AssistantAttempt { .. }));
                match bodies.last_mut() {
                    Some(TranscriptBody::AssistantAttempt { interrupted, .. }) => {
                        *interrupted = true;
                    }
                    _ => bodies.push(turn::interruption_marker(
                        attempt.request_id.clone(),
                        AttemptId(attempt.attempt_id.clone()),
                    )),
                }
            }
            if bodies.is_empty() {
                return Ok(None);
            }
            let session = attempt
                .session_id
                .as_ref()
                .ok_or(StorageError::ScopeDenied)?;
            let before = tx
                .sessions()
                .session(session)?
                .ok_or(StorageError::ScopeDenied)?
                .last_durable_sequence();
            for chunk in bodies.chunks(128) {
                let current = tx
                    .sessions()
                    .session(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let batch_id = tx.new_id(IdKind::TranscriptBatch);
                let batch = turn::batch_of(
                    session,
                    batch_id,
                    epoch,
                    current.next_sequence,
                    chunk.to_vec(),
                    || tx.new_id(IdKind::TranscriptEntry),
                );
                let mut batch = SessionBatch::entries(batch);
                if let Some(effective) = turn_boundary.take() {
                    batch.context_sources = devworks_core::services::evals::production::boundary(
                        effective,
                        tx.running_image(),
                    );
                }
                match SessionWriter::append_in(tx, &context, &batch)? {
                    BatchOutcome::Accepted(_) | BatchOutcome::Replayed(_) => {}
                    BatchOutcome::Refused(_) => return Err(StorageError::ScopeDenied),
                }
            }
            Ok(Some((
                before,
                tx.sessions()
                    .session(session)?
                    .ok_or(StorageError::ScopeDenied)?
                    .last_durable_sequence(),
                cancelled,
            )))
        })
    }
    fn artifact(
        &self,
        attempt: &StoredInferenceAttempt,
        bytes: &[u8],
        title: &str,
        media_type: &str,
        kind: ArtifactKind,
        fence: &WriteFence,
    ) -> Result<ArtifactRef, StorageError> {
        let service = self.artifacts.clone();
        let store = self.store.clone();
        let context = self.context.clone();
        let attempt = attempt.clone();
        let title = title.to_owned();
        let media_type = media_type.to_owned();
        let binding = self.prepared.identity.binding.clone();
        let source_context = self.source_context.clone();
        let vision = matches!(kind, ArtifactKind::DocumentVision)
            .then(|| {
                self.document_index
                    .clone()
                    .zip(self.document_vision_witness.clone())
                    .ok_or(StorageError::ScopeDenied)
            })
            .transpose()?;
        let skill_read = match &kind {
            ArtifactKind::ToolArguments(observed) => observed.clone(),
            _ => None,
        };
        let artifact_kind = match kind {
            ArtifactKind::Evidence | ArtifactKind::ToolArguments(_) => "ProviderEvidence",
            ArtifactKind::NativeContinuation => {
                devworks_core::services::artifacts::derivation::DerivedKind::ProviderNativeContinuation
                    .as_str()
            }
            ArtifactKind::CompactionSummary => "ProviderCompactionSummary",
            ArtifactKind::SampledText => "ProviderSampledText",
            ArtifactKind::ManagedTurn=>"ManagedTrialProviderTurn",
            ArtifactKind::Dreaming => "DreamingProviderResult",
            ArtifactKind::DocumentVision =>
                devworks_core::kernel::derivation::DerivedKind::DocumentVisionOutput.as_str(),
        };
        fence.publication(|| {
            // Existing artifact staging journals and file publication run off the DB writer.
            let staged = service
                .stage_host_bytes(
                    store.as_ref(),
                    bytes,
                    json!({
                        "kind": "ProviderOutput",
                        "requestId": attempt.request_id,
                        "attemptId": attempt.attempt_id
                    }),
                )?
                .map_err(|_| invalid("provider artifact staging failed"))?;
            let pending = staged.clone();
            let service_in = service.clone();
            let committed = run_write(store.as_ref(), WriteOptions::observed(), move |tx| {
                validate(tx, &context, &attempt)?;
                validate_binding(tx, &binding)?;
                let scope = attempt
                    .project_id
                    .clone()
                    .map_or(ArtifactScope::Workspace, ArtifactScope::Project);
                let mut provenance = json!({
                    "kind": artifact_kind,
                    "nativeBinding": binding,
                    "requestId": attempt.request_id,
                    "attemptId": attempt.attempt_id,
                    "actorId": attempt.actor_id,
                    "sessionId": attempt.session_id,
                    "sourceContext": source_context,
                    "workId": attempt.work_id,
                    (skill_delivery::SKILL_READ_FIELD): skill_read,
                    "dispatch": accounting::snapshot(&attempt)?.dispatch
                });
                if let Some(((run, generation), settings_witness)) = vision {
                    let document = document_source(tx, &run, generation, Some(&settings_witness))?;
                    provenance["documentSource"] = json!(document);
                }
                let version = service_in.commit_host_bytes_in_scope(
                    tx,
                    &pending,
                    devworks_core::services::artifacts::host::HostArtifactPublication {
                        title: &title,
                        media_type: &media_type,
                        provenance,
                        scope,
                        owner: attempt.actor_id.clone(),
                    },
                )?;
                let reference = version_ref(&version);
                let event = EventId(tx.new_id(IdKind::Event));
                tx.history().append(NewEvent {
                    id: event,
                    actor: attempt.actor_id.clone(),
                    project_id: attempt.project_id.clone(),
                    root_id: attempt.execution_root_id.clone(),
                    operation_id: Some(attempt.operation_id.clone()),
                    aggregate_kind: "provider_output".into(),
                    aggregate_id: attempt.attempt_id.as_str().into(),
                    aggregate_revision: 1,
                    kind: "ProviderArtifactRecorded".into(),
                    payload: json!({
                        "artifact": reference,
                        "mediaType": media_type,
                        "requestId": attempt.request_id
                    }),
                })?;
                Ok(reference)
            });
            service.settle_host_bytes(store.as_ref(), &staged, committed.is_ok());
            committed
        })
    }
    fn call(
        &mut self,
        attempt: &StoredInferenceAttempt,
        call: DecodedToolCall,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        if !matches!(self.detached, Detached::No | Detached::Dreaming) && self.managed.is_none() {
            return Err(invalid("detached generation cannot emit tool calls"));
        }
        let tool = self
            .prepared
            .tools
            .iter()
            .find(|t| t.wire_name == call.name)
            .ok_or(StorageError::ScopeDenied)?
            .clone();
        if matches!(
            tool.capability_id.as_str(),
            "devworks-command/agents.delegate" | "devworks/agents.delegate"
        ) {
            if self.delegate_calls >= MAX_DELEGATE_CALLS_PER_TURN {
                return Err(invalid("delegate calls exceed per-turn limit"));
            }
            self.delegate_calls += 1;
        }
        let position = self.position(call.ordinal, call.content_position.unwrap_or(0), 2);
        if let Some(frames) = &mut self.managed {
            return frames.call(position, tool, call);
        }
        let skill_read = if skill_delivery::is_skill_read(tool.capability_id.as_str()) {
            skill_delivery::decode_skill_read(call.arguments_raw.as_bytes())
        } else {
            None
        };
        let arguments = self.artifact(
            attempt,
            call.arguments_raw.as_bytes(),
            "Provider tool arguments",
            "application/json",
            ArtifactKind::ToolArguments(skill_read),
            fence,
        )?;
        let bytes =
            serde_json::to_vec(&call.native_item).map_err(|_| invalid("native tool JSON"))?;
        let native_item = self.artifact(
            attempt,
            &bytes,
            "Provider tool item",
            "application/json",
            ArtifactKind::Evidence,
            fence,
        )?;
        self.stage_content(
            position,
            ProviderBody::ToolCallComplete {
                tool_call: CompleteToolCall {
                    call: ToolCallKey {
                        attempt_id: self.prepared.identity.attempt_id.clone(),
                        native_call_id: call.native_call_id,
                        ordinal: Counter::new(
                            i64::try_from(call.ordinal).map_err(|_| invalid("tool ordinal"))?,
                        )
                        .map_err(invalid)?,
                    },
                    capability_id: tool.capability_id,
                    input_schema: tool.input_schema,
                    arguments,
                    native_item,
                },
            },
        )
    }
}
fn invalid(message: impl Into<String>) -> StorageError {
    StorageError::InvalidRecord(message.into())
}
fn document_source(
    tx: &mut dyn WriteTransaction,
    run: &devworks_core::protocol::Id,
    generation: i64,
    settings_witness: Option<&str>,
) -> Result<ArtifactRef, StorageError> {
    if let Some(witness) = settings_witness {
        let settings = devworks_core::services::documents::vision::policy(tx.configuration())?;
        if !settings.enabled || witness != settings.witness {
            return Err(StorageError::ScopeDenied);
        }
    }
    devworks_core::services::documents::indexing::embedding_source_in(tx, run, generation)?
        .ok_or(StorageError::ScopeDenied)
}

pub(crate) fn validate_binding(
    tx: &mut dyn WriteTransaction,
    binding: &NativeBinding,
) -> Result<(), StorageError> {
    let current = tx
        .router()
        .connection(&binding.connection_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if current.account_revision != binding.account_revision.get()
        || current.profile != format!("{:?}", binding.endpoint_profile)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

/// Every publication rechecks captured authority and execution ownership in its commit unit.
pub(crate) fn validate(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    attempt: &StoredInferenceAttempt,
) -> Result<(), StorageError> {
    validate_attempt_owner(
        tx,
        ctx,
        attempt,
        devworks_core::ports::storage::AttemptState::Dispatched,
    )?;
    devworks_core::services::approvals::disclosure::validate_publication(
        tx.router(),
        ctx.session_id().or(attempt.session_id.as_ref()),
        &attempt.attempt_id,
    )
}

pub(crate) fn validate_attempt_owner(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    attempt: &StoredInferenceAttempt,
    state: devworks_core::ports::storage::AttemptState,
) -> Result<(), StorageError> {
    let bound = accounting::snapshot(attempt)?;
    if &tx.store().store_id != ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
        || tx.store().boot_id.as_ref() != Some(&bound.admitted_boot_id)
        || ctx.principal() != &attempt.actor_id
        || ctx.project_id() != attempt.project_id.as_ref()
        || tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
    {
        return Err(StorageError::ScopeDenied);
    }
    let current = tx
        .usage()
        .inference_attempt(&attempt.attempt_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if current.state != state
        || current.request_id != attempt.request_id
        || current.actor_id != attempt.actor_id
        || current.pricing_snapshot != attempt.pricing_snapshot
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(revision) = bound.principal_revision
        && !tx
            .authority()
            .principal(&attempt.actor_id)?
            .is_some_and(|p| p.active && p.revision == revision)
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(digest) = &bound.policy_digest
        && &devworks_core::authority::policy::resolve_policy(
            tx.configuration(),
            bound.authority_project_id.as_ref(),
        )?
        .digest()
            != digest
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(session) = &attempt.session_id {
        let current = tx
            .sessions()
            .session(session)?
            .ok_or(StorageError::ScopeDenied)?;
        if current.closed()
            || Some(current.context_epoch) != bound.context_epoch
            || ctx.session_id() != Some(session)
        {
            return Err(StorageError::ScopeDenied);
        }
    }
    if let Some(proof) = &bound.dispatch {
        let assignment = match &proof.assignment_id {
            Some(id) => tx.runs().assignment(id)?,
            None => devworks_core::services::runs::coordinator(tx.runs(), &proof.root_id)?,
        }
        .ok_or(StorageError::ScopeDenied)?;
        let activation = tx
            .runs()
            .activation(&proof.execution_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if assignment.generation != proof.assignment_generation
            || assignment.execution_id.as_ref() != Some(&proof.execution_id)
            || assignment.root_id != proof.root_id
            || !assignment.state.is_live()
            || activation.owner_epoch != proof.owner_epoch
            || activation.boot_id != bound.admitted_boot_id
            || !matches!(
                activation.phase,
                ActivationPhase::Claimed | ActivationPhase::Running
            )
            || tx
                .runs()
                .root_control(&proof.root_id)?
                .is_some_and(|r| r.desired == DesiredExecution::Paused)
        {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(session) = &attempt.session_id
            && !tx.runs().session_turn(session)?.is_some_and(|t| {
                t.turn_id == proof.turn_id
                    && t.execution_id == proof.execution_id
                    && t.owner_epoch == proof.owner_epoch
            })
        {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(())
}
impl OwnedInferenceSink for ProviderSink {
    fn response_head(
        &mut self,
        attempt: &StoredInferenceAttempt,
        head: devworks_core::providers::ProviderResponseHead,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        let store = self.store.clone();
        let current = attempt.clone();
        let context = self.context.clone();
        let now = fence.write(store.as_ref(), move |tx| {
            validate(tx, &context, &current)?;
            Ok(tx.now_ms())
        })?;
        self.http_status = head.status;
        self.limit =
            devworks_core::providers::limits::headers(&self.prepared.profile, &head.headers, now);
        self.retry_at = head
            .headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case("retry-after"))
            .and_then(|(_, v)| devworks_core::providers::limits::retry_after(now, v));
        self.evidence(
            attempt,
            json!({
                "kind": "host_http_response",
                "status": head.status,
                "headers": head.headers
            }),
            fence,
        )?;
        self.access = Some(head.access);
        Ok(())
    }

    fn sampler_observation(
        &mut self,
        attempt: &StoredInferenceAttempt,
        observation: SamplerTurnCapture,
        _fence: &WriteFence,
    ) -> Result<(), StorageError> {
        if attempt.attempt_id != self.prepared.identity.attempt_id.0 {
            return Err(StorageError::ScopeDenied);
        }
        if self.sampler_capture.is_some() {
            self.sampler_capture = Some(SamplerTurnCapture::Rejected {
                reason: "duplicate sampler observation for a single attempt".into(),
            });
            return Ok(());
        }
        self.sampler_capture = Some(observation);
        Ok(())
    }

    fn accept(
        &mut self,
        attempt: &StoredInferenceAttempt,
        frame: DecodedFrame,
        fence: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        if self.prepared.profile == EndpointProfile::EmbeddedLocal && cancellation.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        match frame {
            DecodedFrame::TextDelta {
                block_index,
                content_index,
                text,
            } => {
                if self.embedding.is_some() {
                    return Err(invalid("embedding response contains generation text"));
                }
                // Only accepted answer text can enter canonical replay.
                self.accept_preview_delta(
                    attempt,
                    PreviewDelta::Answer(&text),
                    fence,
                    cancellation,
                )?;
                let position = self.position(block_index, content_index, 1);
                for chunk in turn::chunks(&text) {
                    if let Some(frames) = &mut self.managed {
                        let block_index = Counter::new(
                            i64::try_from(block_index).map_err(|_| invalid("block index"))?,
                        )
                        .map_err(invalid)?;
                        frames.add(
                            position,
                            super::managed_turn::ManagedFrame::Text {
                                block_index,
                                text: chunk.to_string(),
                            },
                        )?;
                        continue;
                    }
                    self.stage_content(
                        position,
                        ProviderBody::TextDelta {
                            block_index: Counter::new(
                                i64::try_from(block_index).map_err(|_| invalid("block index"))?,
                            )
                            .map_err(invalid)?,
                            text: chunk.into(),
                        },
                    )?;
                }
            }
            DecodedFrame::ReasoningDelta { text } => {
                if self.embedding.is_some() {
                    return Err(invalid("embedding response contains generation reasoning"));
                }
                self.accept_preview_delta(
                    attempt,
                    PreviewDelta::Reasoning(&text),
                    fence,
                    cancellation,
                )?;
            }
            DecodedFrame::ToolCallComplete { call } => self.call(attempt, call, fence)?,
            DecodedFrame::Native { observation } => {
                if observation.value.get("error").is_some()
                    || observation.value.get("detail").is_some()
                {
                    let store = self.store.clone();
                    let current = attempt.clone();
                    let context = self.context.clone();
                    let now = fence.write(store.as_ref(), move |tx| {
                        validate(tx, &context, &current)?;
                        Ok(tx.now_ms())
                    })?;
                    self.retry_at =
                        devworks_core::providers::limits::body_reset(&observation.value, now)
                            .or(self.retry_at);
                }
                self.evidence(
                    attempt,
                    json!({
                        "kind": observation.kind,
                        "ordinal": observation.ordinal,
                        "rawJson": observation.raw_json,
                        "replay": format!("{:?}", observation.replay)
                    }),
                    fence,
                )?;
                if let (Some(item), Some(ordinal)) =
                    (&observation.continuation, observation.ordinal)
                {
                    let pos = self.position(ordinal, observation.content_position.unwrap_or(0), 0);
                    if let Some(frames) = &mut self.managed {
                        frames.add(
                            pos,
                            super::managed_turn::ManagedFrame::NativeContinuation {
                                item: item.clone(),
                            },
                        )?;
                    }
                }
                if let Some(value) = observation
                    .continuation
                    .filter(|_| matches!(self.detached, Detached::No | Detached::Dreaming))
                {
                    let bytes = serde_json::to_vec(&value)
                        .map_err(|_| invalid("native continuation JSON"))?;
                    let artifact = self.artifact(
                        attempt,
                        &bytes,
                        "Provider native continuation",
                        "application/json",
                        ArtifactKind::NativeContinuation,
                        fence,
                    )?;
                    let position = self.position(
                        observation
                            .ordinal
                            .ok_or_else(|| invalid("native content position"))?,
                        observation.content_position.unwrap_or(0),
                        0,
                    );
                    self.stage_content(
                        position,
                        ProviderBody::NativeContinuation {
                            binding: self.prepared.identity.binding.clone(),
                            artifact,
                        },
                    )?;
                }
            }
            DecodedFrame::Usage { observation } => {
                self.evidence(
                    attempt,
                    json!({
                        "kind": "usage",
                        "rawJson": observation.raw_json,
                        "inputSemantics": format!("{:?}", observation.input_semantics),
                        "validationErrors": observation.validation_errors
                    }),
                    fence,
                )?;
            }
            DecodedFrame::Embedding { index, vector } => {
                let Some((space, inputs)) = &self.embedding else {
                    return Err(invalid("unexpected embedding"));
                };
                if index >= inputs.len() as u64
                    || vector.len() != space.dimensions as usize
                    || vector.iter().any(|v| !v.is_finite())
                    || self.vectors.insert(index, vector).is_some()
                {
                    return Err(invalid("invalid embedding batch"));
                }
            }
            DecodedFrame::Identity {
                model,
                generation_id,
            } => {
                let bytes = serde_json::to_vec(&json!({
                    "model": model,
                    "generationId": generation_id
                }))
                .map_err(|_| invalid("identity JSON"))?;
                self.evidence(
                    attempt,
                    json!({
                        "kind": "reported_identity",
                        "rawJson": String::from_utf8(bytes).map_err(|_| invalid("identity UTF8"))?
                    }),
                    fence,
                )?;
            }
            DecodedFrame::Error { error } => {
                self.entitlement_refused |= matches!(
                    error.kind,
                    devworks_core::providers::decode::DecodeErrorKind::ModelUnavailable
                );
                self.limited |= matches!(
                    error.kind,
                    devworks_core::providers::decode::DecodeErrorKind::Cooldown
                        | devworks_core::providers::decode::DecodeErrorKind::Overloaded
                );
                self.result.locked().faults.push(format!(
                    "{:?}:{}",
                    error.kind,
                    error.code.as_deref().unwrap_or("provider_error")
                ));

                let bytes = serde_json::to_vec(&json!({
                    "kind": format!("{:?}", error.kind),
                    "code": error.code,
                    "message": error.message
                }))
                .map_err(|_| invalid("error JSON"))?;
                self.evidence(
                    attempt,
                    json!({
                        "kind": "error",
                        "rawJson": String::from_utf8(bytes).map_err(|_| invalid("error UTF8"))?
                    }),
                    fence,
                )?;
            }
            DecodedFrame::Heartbeat => {}
            DecodedFrame::Terminal { .. } => {
                return Err(invalid("terminal must follow physical transport closure"));
            }
        }
        Ok(())
    }
    fn finish(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        self.finish_output(attempt, outcome, fence)?;
        let outcome = if self.local_terminal_cancelled {
            AttemptEnd::Cancelled
        } else {
            outcome
        };
        let sampler_capture = self.sampler_capture.take();
        let clean_terminal = matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady)
            && (200..300).contains(&self.http_status);
        let (sampler_observation, sampler_capture_error) = match sampler_capture {
            Some(SamplerTurnCapture::Complete(obs))
                if clean_terminal && obs.finish_reason == RolloutFinishReason::Stop =>
            {
                (Some(obs), None)
            }
            Some(SamplerTurnCapture::Complete(obs)) => (
                None,
                Some(format!(
                    "refused sampler capture for non-trainable terminal (outcome={outcome:?}, http={}, finish_reason={:?})",
                    self.http_status, obs.finish_reason
                )),
            ),
            Some(SamplerTurnCapture::Rejected { reason }) => (None, Some(reason)),
            None => (None, None),
        };
        let result = {
            let mut result = self.result.locked();
            result.attempt_id = Some(AttemptId(attempt.attempt_id.clone()));
            result.binding = Some(self.prepared.identity.binding.clone());
            result.turn_start_sequence = self.turn_start_sequence;
            result.source_context = self.source_context.clone();
            result.instruction_targets = self.instruction_targets.clone();
            result.effective_output_reservation_tokens = self
                .prepared
                .local
                .as_ref()
                .map(|request| request.max_new_tokens);
            result.sampler_observation = sampler_observation;
            result.sampler_capture_error = sampler_capture_error;
            result.clone()
        };
        let context = self.context.clone();
        let current = attempt.clone();
        let store = self.store.clone();
        let eval_context = if self.detached == Detached::No
            && ((200..300).contains(&self.http_status)
                || (self.prepared.profile == EndpointProfile::EmbeddedLocal
                    && matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady)))
        {
            self.prepared.recorded_context.clone()
        } else {
            None
        };
        let skill_eligibility = if self.detached == Detached::No {
            self.prepared.skill_eligibility.clone()
        } else {
            None
        };
        let role = if eval_context.is_none() && skill_eligibility.is_none() {
            None
        } else if context.workspace_reply().is_some() {
            Some(
                devworks_core::protocol::Id::new(
                    devworks_core::settings::catalog::AgentRole::WorkspaceCoordinator.as_str(),
                )
                .expect("workspace coordinator ID"),
            )
        } else {
            // Admission already bound this role to the caller's authority revision.
            skill_delivery::provider_role(&current.role)
        };
        let eval_revisions = self.prepared.recorded_revisions.clone();
        let context_delivery = self
            .prepared
            .recorded_context
            .as_ref()
            .and_then(|c| c.context_delivery.clone());
        fence.write(store.as_ref(), move |tx| {
            validate(tx, &context, &current)?;
            let mut payload = result.receipt_payload(&current);
            if let Some(delivery) = context_delivery {
                payload["contextDelivery"] = json!(delivery);
            }
            payload["evalRole"] = json!(role);
            payload[skill_delivery::CONTEXT_FIELD] = json!(eval_context);
            payload[skill_delivery::ELIGIBILITY_FIELD] = json!(skill_eligibility);
            payload[skill_delivery::REVISIONS_FIELD] = json!(eval_revisions);
            let event = append_provider_receipt(tx, &current, payload)?;
            if let Some(session) = current.session_id
                && (eval_context.is_some() || skill_eligibility.is_some())
            {
                let observation = EventId(tx.new_id(IdKind::Event));
                tx.history().append(NewEvent {
                    id: observation,
                    actor: current.actor_id,
                    project_id: current.project_id,
                    root_id: current.execution_root_id,
                    operation_id: Some(current.operation_id),
                    aggregate_kind: skill_delivery::EVAL_SESSION_AGGREGATE.into(),
                    aggregate_id: session.as_str().into(),
                    aggregate_revision: 1,
                    kind: skill_delivery::NATIVE_CONTEXT_KIND.into(),
                    payload: json!({"providerResultId":event,"attemptId":current.attempt_id}),
                })?;
            }
            Ok(())
        })
    }
    fn finish_accepted(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<AttemptEnd, StorageError> {
        let mut outcome = outcome;
        if self.prepared.profile == EndpointProfile::EmbeddedLocal
            && matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady)
        {
            if self.managed.is_some() || self.detached != Detached::No {
                // Detached results do not append a terminal transcript batch.
                if cancellation.while_active(|| Ok(())).is_err() {
                    outcome = AttemptEnd::Cancelled;
                }
            } else {
                self.local_cancellation = Some(cancellation.clone());
            }
        }
        self.finish(attempt, outcome, fence)?;
        Ok(if self.local_terminal_cancelled {
            AttemptEnd::Cancelled
        } else {
            outcome
        })
    }
}

impl ProviderSink {
    fn finish_output(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
    ) -> Result<(), StorageError> {
        if let Some(access) = self.access.as_ref().filter(|a| {
            !self.private_route_health
                && !self.entitlement_refused
                && matches!(self.http_status, 401 | 403)
                && !(self.http_status == 401 && a.oauth)
        }) {
            let store = self.store.clone();
            let current = attempt.clone();
            let context = self.context.clone();
            let access = access.clone();
            let status = self.http_status;
            fence.write(store.as_ref(), move |tx| {
                validate(tx, &context, &current)?;
                devworks_core::services::router::connections::record_inference_rejection(
                    tx,
                    &access,
                    status,
                    current.execution_root_id.as_ref(),
                )
                .map(|_| ())
            })?;
        }
        self.flush_evidence(attempt, fence)?;
        if !self.entitlement_refused
            && (self.limit.exhausted || self.limited || self.http_status == 429)
        {
            let reset = self.limit.reset_at_ms.or(self.retry_at);
            if let Some(until_ms) = reset {
                if !self.private_route_health {
                    let store = self.store.clone();
                    let current = attempt.clone();
                    let context = self.context.clone();
                    fence.write(store.as_ref(), move |tx| {
                        validate(tx, &context, &current)?;
                        if until_ms > tx.now_ms() {
                            let now = tx.now_ms();
                            tx.router().record_cooldown(&StoredCooldown {
                                model_id: current.catalog_model_id,
                                until_ms,
                                reason: "RateLimited".into(),
                                observed_at_ms: now,
                            })?;
                        }
                        Ok(())
                    })?;
                }
                self.result.locked().retry_at_ms = Some(until_ms);
            }
        }
        if let Some((space, inputs)) = &self.embedding {
            let dimensions = space.dimensions;
            if outcome == AttemptEnd::Completed {
                if self.vectors.len() != inputs.len()
                    || !(0..inputs.len() as u64).all(|i| self.vectors.contains_key(&i))
                {
                    return Err(invalid("embedding population incomplete"));
                }
                let vector_bytes: Vec<Vec<u8>> = self
                    .vectors
                    .values()
                    .map(|vector| vector.iter().flat_map(|v| v.to_le_bytes()).collect())
                    .collect();
                let descriptors: Vec<_> = vector_bytes
                    .iter()
                    .enumerate()
                    .map(|(index, bytes)| {
                        json!({
                            "index": index,
                            "sha256": devworks_core::fingerprint::sha256_hex(bytes),
                            "byteCount": bytes.len()
                        })
                    })
                    .collect();
                let manifest = serde_json::to_vec(&json!({
                    "version": 1,
                    "kind": "EmbeddingResult",
                    "space": space,
                    "dimensions": dimensions,
                    "requestId": attempt.request_id,
                    "attemptId": attempt.attempt_id,
                    "binding": self.prepared.identity.binding,
                    "registration": accounting::snapshot(attempt)?.selection,
                    "inputs": inputs,
                    "vectors": descriptors
                }))
                .map_err(|_| invalid("embedding result JSON"))?;
                let mut bytes = vector_bytes;
                bytes.push(manifest);
                let service = self.artifacts.clone();
                let store = self.store.clone();
                let context = self.context.clone();
                let current = attempt.clone();
                let binding = self.prepared.identity.binding.clone();
                let document_index = self.document_index.clone();
                let vision_witness = self.document_vision_witness.clone();
                let mut published = fence.publication(|| {
                    let mut staged = Vec::new();
                    for bytes in &bytes {
                        match service.stage_host_bytes(
                            store.as_ref(),
                            bytes,
                            json!({
                                "kind": "EmbeddingResult",
                                "requestId": current.request_id,
                                "attemptId": current.attempt_id
                            }),
                        )? {
                            Ok(file) => staged.push(file),
                            Err(_) => {
                                for file in &staged {
                                    service.settle_host_bytes(store.as_ref(), file, false);
                                }
                                return Err(invalid("embedding staging failed"));
                            }
                        }
                    }
                    let pending = staged.clone();
                    let native = service.clone();
                    let committed =
                        run_write(store.as_ref(), WriteOptions::settlement(), move |tx| {
                            validate(tx, &context, &current)?;
                            validate_binding(tx, &binding)?;
                            use devworks_core::services::artifacts::host::HostArtifactPublication;
                            let document_source = document_index
                                .map(|(run, generation)| {
                                    document_source(tx, &run, generation, vision_witness.as_deref())
                                })
                                .transpose()?;
                            let mut references = Vec::new();
                            for (index, file) in pending.iter().enumerate() {
                                let mut provenance = json!({
                                    "requestId": current.request_id,
                                    "attemptId": current.attempt_id,
                                    "inputIndex": index,
                                    "binding": binding
                                });
                                if let Some(source) = &document_source {
                                    use devworks_core::kernel::derivation::DerivedKind;
                                    provenance["kind"] =
                                        json!(DerivedKind::DocumentEmbeddingOutput.as_str());
                                    provenance["documentSource"] = json!(source);
                                }
                                let version = native.commit_host_bytes_in_scope(
                                    tx,
                                    file,
                                    HostArtifactPublication {
                                        title: if index + 1 == pending.len() {
                                            "Provider embedding result"
                                        } else {
                                            "Provider embedding vector"
                                        },
                                        media_type: if index + 1 == pending.len() {
                                            "application/vnd.devworks.embedding-result+json"
                                        } else {
                                            "application/vnd.devworks.float32-le"
                                        },
                                        provenance,
                                        scope: current.project_id.clone().map_or(
                                            ArtifactScope::Workspace,
                                            ArtifactScope::Project,
                                        ),
                                        owner: current.actor_id.clone(),
                                    },
                                )?;
                                references.push(version_ref(&version));
                            }
                            let event = EventId(tx.new_id(IdKind::Event));
                            tx.history().append(NewEvent {
                                id: event,
                                actor: current.actor_id,
                                project_id: current.project_id,
                                root_id: current.execution_root_id,
                                operation_id: Some(current.operation_id),
                                aggregate_kind: "provider_output".into(),
                                aggregate_id: current.attempt_id.as_str().into(),
                                aggregate_revision: 1,
                                kind: "ProviderEmbeddingResultRecorded".into(),
                                payload: json!({
                                    "requestId": current.request_id,
                                    "attemptId": current.attempt_id,
                                    "binding": binding,
                                    "artifacts": references
                                }),
                            })?;
                            Ok(references)
                        });
                    for file in &staged {
                        service.settle_host_bytes(store.as_ref(), file, committed.is_ok());
                    }
                    committed
                })?;
                let result = published
                    .pop()
                    .ok_or_else(|| invalid("missing embedding manifest"))?;
                let artifacts = published;
                let mut channel = self.result.locked();
                channel.vector_artifacts = artifacts;
                channel.result_artifact = Some(result);
                channel.outcome = Some(outcome);
            } else {
                self.result.locked().outcome = Some(outcome);
            }
            return Ok(());
        }
        if let Some(frames) = self.managed.take() {
            if matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady) {
                let bytes = serde_json::to_vec(&frames.finish())
                    .map_err(|_| invalid("managed provider turn encoding"))?;
                let artifact = self.artifact(
                    attempt,
                    &bytes,
                    "Managed trial provider turn",
                    super::managed_turn::MEDIA_TYPE,
                    ArtifactKind::ManagedTurn,
                    fence,
                )?;
                self.result.locked().result_artifact = Some(artifact);
            }
            self.result.locked().outcome = Some(outcome);
            return Ok(());
        }
        if self.detached == Detached::Dreaming {
            if matches!(
                outcome,
                AttemptEnd::Completed | AttemptEnd::ToolCallsReady | AttemptEnd::Incomplete
            ) {
                let complete_calls = outcome == AttemptEnd::ToolCallsReady;
                let bodies = std::mem::take(&mut self.content)
                    .into_values()
                    .flatten()
                    .filter(|body| {
                        matches!(body, ProviderBody::TextDelta { .. })
                            || (complete_calls
                                && matches!(
                                    body,
                                    ProviderBody::ToolCallComplete { .. }
                                        | ProviderBody::NativeContinuation { .. }
                                ))
                    })
                    .collect::<Vec<_>>();
                let bytes =
                    serde_json::to_vec(&bodies).map_err(|_| invalid("Dreaming provider result"))?;
                let artifact = self.artifact(
                    attempt,
                    &bytes,
                    "Dreaming round result",
                    "application/json",
                    ArtifactKind::Dreaming,
                    fence,
                )?;
                self.result.locked().result_artifact = Some(artifact);
            }
            self.result.locked().outcome = Some(outcome);
            return Ok(());
        }
        if self.detached != Detached::No {
            if self.vision_output_limit {
                let mut result = self.result.locked();
                result.outcome = Some(AttemptEnd::Incomplete);
                result.faults.push("VisionTextLimit".into());
                return Ok(());
            }
            let compaction = self.detached == Detached::Compaction;
            let vision = self.detached == Detached::DocumentVision;
            // A sampling request returns text that hit its token limit; compaction does not.
            if outcome == AttemptEnd::Completed
                || (!compaction && !vision && outcome == AttemptEnd::Incomplete)
            {
                let mut summary = String::new();
                for (_, bodies) in std::mem::take(&mut self.content) {
                    for body in bodies {
                        let ProviderBody::TextDelta { text, .. } = body else {
                            return Err(invalid("detached generation emitted non-text content"));
                        };
                        if vision && summary.len().saturating_add(text.len())
                            > devworks_core::services::documents::vision::MAX_TRANSCRIPTION_BYTES
                        {
                            return Err(invalid("document vision output exceeds limit"));
                        }
                        summary.push_str(&text);
                    }
                }
                if compaction && summary.trim().is_empty() {
                    return Err(invalid("empty compaction summary"));
                }
                let (title, kind) = if compaction {
                    (
                        "Provider compaction summary",
                        ArtifactKind::CompactionSummary,
                    )
                } else if vision {
                    (
                        "Document vision transcription",
                        ArtifactKind::DocumentVision,
                    )
                } else {
                    ("Provider sampled text", ArtifactKind::SampledText)
                };
                match self.artifact(
                    attempt,
                    summary.as_bytes(),
                    title,
                    "text/plain; charset=utf-8",
                    kind,
                    fence,
                ) {
                    Ok(artifact) => self.result.locked().result_artifact = Some(artifact),
                    Err(StorageError::ScopeDenied) if vision => {
                        // Preserve the known closed outcome and metered usage while discarding
                        // the bytes the document's current authority no longer permits.
                        let mut result = self.result.locked();
                        result.outcome = Some(AttemptEnd::Incomplete);
                        result.faults.push("VisionAuthorityChanged".into());
                        return Ok(());
                    }
                    Err(error) => return Err(error),
                }
            }
            self.result.locked().outcome = Some(outcome);
            return Ok(());
        }
        if outcome == AttemptEnd::ToolCallsReady {
            self.result.locked().guarded_plan = crate::guarded_tools::BoundPlan::from_bodies(
                self.content.values().flatten(),
                |call| {
                    self.prepared
                        .tools
                        .iter()
                        .find(|t| {
                            t.capability_id == call.capability_id
                                && t.input_schema == call.input_schema
                        })
                        .map(|t| t.wire_name.clone())
                },
            );
        }
        let terminal = match outcome {
            AttemptEnd::Completed => TurnOutcome::Completed,
            AttemptEnd::ToolCallsReady => TurnOutcome::ToolCallsReady,
            AttemptEnd::Incomplete => TurnOutcome::Incomplete,
            AttemptEnd::Failed => TurnOutcome::Failed,
            AttemptEnd::Cancelled => TurnOutcome::Cancelled,
            AttemptEnd::UnknownTail => TurnOutcome::OutcomeUnknown,
        };
        let successful = matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady);
        let provisional_answer = self.intermediate_tool_window && outcome == AttemptEnd::Completed;
        for (block, (_, bodies)) in std::mem::take(&mut self.content).into_iter().enumerate() {
            for mut body in bodies {
                let text = matches!(body, ProviderBody::TextDelta { .. });
                if (!successful && !text) || (provisional_answer && text) {
                    continue;
                }
                if let ProviderBody::TextDelta { block_index, .. } = &mut body {
                    *block_index = Counter::new(
                        i64::try_from(block).map_err(|_| invalid("content position"))?,
                    )
                    .map_err(invalid)?;
                }
                self.event(attempt, body, fence)?;
            }
        }
        self.event(
            attempt,
            ProviderBody::Terminal {
                outcome: terminal,
                native_stop_reason: None,
            },
            fence,
        )?;
        if let (Some(live), Some(session), Some(sequence)) =
            (&self.live, &self.live_session, self.last_sequence)
        {
            fence.publication(|| {
                live.finalize(session, &self.prepared.identity.attempt_id, sequence);
                Ok(())
            })?;
        }
        self.result.locked().outcome = Some(if self.local_terminal_cancelled {
            AttemptEnd::Cancelled
        } else {
            outcome
        });
        Ok(())
    }
}

impl Drop for ProviderSink {
    fn drop(&mut self) {
        if let (Some(live), Some(session)) = (&self.live, &self.live_session) {
            live.discard(session, &self.prepared.identity.attempt_id);
        }
    }
}
