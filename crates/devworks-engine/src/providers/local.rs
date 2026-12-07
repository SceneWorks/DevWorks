//! Bridges the synchronous device owner to the shared inference attempt and sink.

use devworks_core::{
    ports::storage::{Cancellation, StorageError, StoredInferenceAttempt, Unavailable},
    protocol::provider::EndpointProfile,
    providers::{
        PreparedRequest,
        decode::{
            DecodeError, DecodeErrorKind, DecodedFrame, DecodedToolCall, NativeObservation,
            NativeReplay,
        },
        effort::NativeEffort,
        local::{self, Delta, Finish, Runtime, Usage},
        meter::{ObservationSemantics, Quantities},
    },
    services::usage::{
        accounting::{AttemptEnd, Observation},
        host::{CloseReport, InferenceFrame, OwnedInferenceSource},
    },
};
use serde_json::json;
use std::{
    sync::{Arc, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

type SendGate = Box<dyn Fn() -> Result<(), StorageError> + Send>;
const POLL: Duration = Duration::from_millis(20);

pub(super) struct Source {
    pub(super) prepared: PreparedRequest,
    pub(super) runtime: Arc<dyn Runtime>,
    pub(super) snapshot: String,
    pub(super) gate: Option<SendGate>,
    pub(super) state: Option<Running>,
}

pub(super) struct Running {
    events: mpsc::Receiver<InferenceFrame>,
    work: JoinHandle<Result<CloseReport, StorageError>>,
    deadline: Instant,
}

impl OwnedInferenceSource for Source {
    fn start(&mut self, attempt: &StoredInferenceAttempt) -> Result<(), StorageError> {
        self.start_cancellable(attempt, &Cancellation::new())
    }

    fn start_cancellable(
        &mut self,
        attempt: &StoredInferenceAttempt,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        let identity = &self.prepared.identity;
        if self.state.is_some()
            || identity.attempt_id.0 != attempt.attempt_id
            || identity.request_id != attempt.request_id
            || identity.binding.connection_id != attempt.connection_id
            || identity.binding.model_id != attempt.catalog_model_id
            || attempt.state != devworks_core::ports::storage::AttemptState::Dispatched
            || identity.binding.endpoint_profile != EndpointProfile::EmbeddedLocal
        {
            return Err(StorageError::ScopeDenied);
        }
        if cancellation.is_cancelled() {
            // Already dispatched durably, but no native work started. The close report
            // carries cancellation through the normal receipt and settlement path.
            return Ok(());
        }
        let request = self
            .prepared
            .local
            .clone()
            .ok_or(StorageError::ScopeDenied)?;
        let timeout = Duration::from_millis(u64::from(request.deadline_ms));
        let runtime = self.runtime.clone();
        let snapshot = self.snapshot.clone();
        let gate = self.gate.take().ok_or(StorageError::ScopeDenied)?;
        let cancel = cancellation.clone();
        let (send, events) = mpsc::sync_channel(64);
        let attempt_id = attempt.attempt_id.as_str().to_owned();
        let upstream = self.prepared.identity.upstream_model.clone();
        let work = thread::Builder::new()
            .name("devworks-local-generation".into())
            .spawn(move || {
                let mut usage = Usage::default();
                let mut gate_failure = None;
                let mut send = |frame: DecodedFrame| {
                    // The reader drops its receiver before joining after cancellation, which
                    // releases a callback blocked on backpressure.
                    if !cancel.is_cancelled() {
                        let _ = send.send(InferenceFrame::Output(frame));
                    }
                };
                let (result, loaded) = match runtime.load(&snapshot, &cancel) {
                    Ok(loaded) => {
                        let result = if cancel.is_cancelled() {
                            Ok(None)
                        } else if let Err(error) = gate() {
                            gate_failure = Some(error);
                            Ok(None)
                        } else {
                            loaded
                                .generate(&request, &cancel, &mut |event| match event {
                                    Delta::Text(text) => send(DecodedFrame::TextDelta {
                                        block_index: 0,
                                        content_index: 0,
                                        text,
                                    }),
                                    Delta::Reasoning(text) => {
                                        if request.effort != Some(NativeEffort::None) {
                                            send(DecodedFrame::ReasoningDelta { text });
                                        }
                                    }
                                    Delta::Usage(observed) => usage = observed,
                                })
                                .map(Some)
                        };
                        (result, Some(loaded))
                    }
                    Err(fault) => (Err(fault), None),
                };
                // Results can outlive kernel submission. Release the model only after the
                // backend confirms quiescence. DW-470's persistent owner can retain it warm.
                if let Some(loaded) = loaded
                    && let Err(error) = loaded.synchronize()
                {
                    // The current runtime cannot attest release. Keep the resident allocation.
                    std::mem::forget(loaded);
                    return Err(unavailable(error.detail));
                }
                if let Err(error) = &result
                    && error.code == "LocalSynchronizationFailed"
                {
                    return Err(unavailable(error.detail.clone()));
                }
                let failure =
                    gate_failure.filter(|error| !matches!(error, StorageError::Cancelled));
                let outcome = match result {
                    Ok(Some(result)) => {
                        usage = result.usage;
                        complete(result, &request, &attempt_id, &mut send)
                    }
                    Ok(None) if failure.is_some() => AttemptEnd::Failed,
                    Ok(None) => AttemptEnd::Cancelled,
                    Err(fault) if fault.code == "LocalCancelled" => AttemptEnd::Cancelled,
                    Err(fault) => {
                        send(fault_frame(fault));
                        AttemptEnd::Failed
                    }
                };
                Ok(CloseReport {
                    outcome,
                    usage: observation(usage, upstream),
                    failure,
                })
            })
            .map_err(|error| unavailable(error.to_string()))?;
        self.state = Some(Running {
            events,
            work,
            deadline: Instant::now() + timeout,
        });
        Ok(())
    }

    fn next(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<Option<InferenceFrame>, StorageError> {
        let state = self.state.as_ref().ok_or(StorageError::ScopeDenied)?;
        loop {
            if cancellation.is_cancelled() {
                return Ok(None);
            }
            if Instant::now() >= state.deadline {
                cancellation.cancel();
                return Ok(None);
            }
            match state.events.recv_timeout(POLL) {
                Ok(event) => return Ok(Some(event)),
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
    }

    fn close(&mut self) -> Result<(), StorageError> {
        self.close_with_report().map(|_| ())
    }

    fn close_with_report(&mut self) -> Result<Option<CloseReport>, StorageError> {
        let Some(Running { events, work, .. }) = self.state.take() else {
            return Ok(Some(CloseReport {
                outcome: AttemptEnd::Cancelled,
                usage: None,
                failure: None,
            }));
        };
        drop(events);
        work.join()
            .map_err(|_| unavailable("local inference worker did not close cleanly".into()))?
            .map(Some)
    }

    fn start_failure_outcome(&self) -> AttemptEnd {
        AttemptEnd::Failed
    }
}

fn unavailable(detail: String) -> StorageError {
    StorageError::unavailable(Unavailable::UnsupportedRuntime, detail)
}

fn fault_frame(fault: local::Fault) -> DecodedFrame {
    let kind = match fault.code {
        "LocalSnapshotMissing" | "LocalSnapshotMismatch" | "LocalSnapshotUnreadable" => {
            DecodeErrorKind::ModelUnavailable
        }
        "LocalMemoryUnavailable" | "LocalContextLimit" => DecodeErrorKind::ContextLimit,
        "LocalUnsupportedRequest"
        | "LocalUnsupportedSchema"
        | "LocalParallelToolsUnsupported"
        | "LocalConstrainedOutputIncomplete"
        | "LocalConstrainedStopUnsupported"
        | "LocalUnverifiedToolCall" => DecodeErrorKind::Refusal,
        "LocalInvalidTool" => DecodeErrorKind::InvalidToolCall,
        _ => DecodeErrorKind::Provider,
    };
    DecodedFrame::Error {
        error: DecodeError {
            kind,
            code: Some(fault.code.into()),
            message: fault.detail,
        },
    }
}

fn complete(
    mut output: local::Output,
    request: &local::Request,
    attempt: &str,
    send: &mut dyn FnMut(DecodedFrame),
) -> AttemptEnd {
    match output.finish {
        Finish::Cancelled => return AttemptEnd::Cancelled,
        Finish::Length | Finish::Filtered => return AttemptEnd::Incomplete,
        Finish::Stop => {}
    }
    if output.tools.len() > 1 {
        send(fault_frame(local::Fault {
            code: "LocalParallelToolsUnsupported",
            detail: "The model emitted multiple calls in a serial tool turn.".into(),
        }));
        return AttemptEnd::Failed;
    }
    if request.effort != Some(NativeEffort::None)
        && let Some(reasoning) = output.reasoning
    {
        let item = json!({"localThinking": reasoning});
        send(DecodedFrame::Native {
            observation: NativeObservation {
                ordinal: Some(0),
                content_position: Some(0),
                kind: "local_reasoning".into(),
                value: item.clone(),
                raw_json: item.to_string(),
                replay: NativeReplay::Supported,
                continuation: Some(item),
            },
        });
    }
    let Some(call) = output.tools.pop() else {
        return AttemptEnd::Completed;
    };
    if !request.tools.iter().any(|tool| tool.wire_name == call.name) {
        send(fault_frame(local::Fault {
            code: "LocalInvalidTool",
            detail: "The model called a tool that was not offered.".into(),
        }));
        return AttemptEnd::Failed;
    }
    let id = format!("{attempt}-1");
    let arguments = serde_json::Value::Object(call.arguments);
    send(DecodedFrame::ToolCallComplete {
        call: DecodedToolCall {
            native_call_id: id.clone(),
            native_item_id: None,
            ordinal: 1,
            content_position: None,
            name: call.name.clone(),
            arguments_raw: arguments.to_string(),
            native_item: json!({"id": id, "name": call.name, "arguments": arguments}),
            arguments,
        },
    });
    AttemptEnd::ToolCallsReady
}

fn observation(usage: Usage, upstream: String) -> Option<Observation> {
    if usage.prompt_tokens.is_none()
        && usage.generated_tokens.is_none()
        && usage.prefix_hit_tokens.is_none()
    {
        return None;
    }
    Some(Observation {
        key: "embedded-local-final".into(),
        sequence: 1,
        semantics: ObservationSemantics::Cumulative,
        quantities: Quantities {
            input_tokens: usage.prompt_tokens.map(i64::from),
            output_tokens: usage.generated_tokens.map(i64::from),
            cached_read_tokens: usage.prefix_hit_tokens.and_then(|n| i64::try_from(n).ok()),
            ..Default::default()
        },
        provider_model_id: Some(upstream),
        reported_cost: None,
    })
}
