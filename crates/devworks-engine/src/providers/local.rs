//! Bridges the synchronous device owner to the shared inference attempt and sink.

use super::sink::ResultChannel;
use devworks_core::{
    locks::LockExt,
    ports::storage::{
        Cancellation, CancellationRegistration, StorageError, StoredInferenceAttempt, Unavailable,
        Wake,
    },
    protocol::provider::EndpointProfile,
    providers::{
        PreparedRequest,
        decode::{
            DecodeError, DecodeErrorKind, DecodedFrame, DecodedToolCall, NativeObservation,
            NativeReplay,
        },
        effort::NativeEffort,
        local::{self, Delta, Finish, LoadedSnapshot, Runtime, Usage},
        meter::{ObservationSemantics, Quantities},
    },
    services::usage::{
        accounting::{AttemptEnd, Observation},
        host::{CloseFailure, CloseReport, InferenceFrame, OwnedInferenceSource},
    },
};
use serde_json::json;
use std::{
    collections::{BTreeSet, VecDeque},
    sync::{Arc, Condvar, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

type SendGate = Box<dyn Fn(u64) -> Result<(), StorageError> + Send>;
const POLL: Duration = Duration::from_millis(20);
const MAX_ADMITTED: usize = 3;
const MAX_EVENTS: usize = 64;

pub(super) struct Worker {
    shared: Arc<Shared>,
    unstarted: Mutex<Option<Arc<dyn Runtime>>>,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    exited: tokio::sync::watch::Sender<Option<bool>>,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    active: Option<Cancellation>,
    admitted: usize,
    stopped: bool,
    quarantined: bool,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum AdmissionRefusal {
    QueueFull,
    Quarantined,
    Stopped,
}

impl AdmissionRefusal {
    pub(super) fn code(self) -> Option<&'static str> {
        match self {
            Self::QueueFull => Some("LocalQueueFull"),
            Self::Quarantined => Some("LocalDeviceQuarantined"),
            Self::Stopped => None,
        }
    }

    pub(super) fn from_code(code: &str) -> Option<Self> {
        match code {
            "LocalQueueFull" => Some(Self::QueueFull),
            "LocalDeviceQuarantined" => Some(Self::Quarantined),
            _ => None,
        }
    }

    pub(super) fn storage(self) -> StorageError {
        match self {
            Self::QueueFull => {
                unavailable("LocalQueueFull: the local accelerator queue is full".into())
            }
            Self::Quarantined => unavailable(
                "LocalDeviceQuarantined: synchronization failed; restart DevWorks to recover"
                    .into(),
            ),
            Self::Stopped => StorageError::Cancelled,
        }
    }
}

#[derive(Debug)]
enum SubmitError {
    Admission(AdmissionRefusal),
    Storage(StorageError),
}

pub(super) struct Slot(Arc<Shared>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.queue.locked().admitted -= 1;
    }
}

#[derive(Debug)]
enum WorkerFailure {
    Synchronization(CloseFailure),
    Unclosed(StorageError),
}

struct Job {
    attempt_id: String,
    snapshot: String,
    upstream: String,
    request: Arc<local::Request>,
    gate: SendGate,
    cancellation: Cancellation,
    deadline: Instant,
    events: Events,
    complete: mpsc::Sender<Result<CloseReport, WorkerFailure>>,
    result: ResultChannel,
    _slot: Slot,
}

struct Events {
    sender: mpsc::SyncSender<InferenceFrame>,
    space: Arc<Wake>,
    #[cfg(test)]
    full: Option<mpsc::Sender<()>>,
}

impl Events {
    fn send(&self, cancellation: &Cancellation, deadline: Instant, frame: DecodedFrame) -> bool {
        let mut event = InferenceFrame::Output(frame);
        loop {
            let generation = self.space.generation();
            if cancellation.is_cancelled() {
                return false;
            }
            if Instant::now() >= deadline {
                cancellation.cancel();
                return false;
            }
            match self.sender.try_send(event) {
                Ok(()) => return true,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
                Err(mpsc::TrySendError::Full(frame)) => {
                    #[cfg(test)]
                    if let Some(full) = &self.full {
                        let _ = full.send(());
                    }
                    event = frame;
                    self.space.wait_after(generation, POLL);
                }
            }
        }
    }
}

struct DeviceLease(&'static str);
static DEVICES: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

impl DeviceLease {
    fn acquire(key: &'static str) -> Result<Self, String> {
        DEVICES
            .locked()
            .insert(key)
            .then(|| Self(key))
            .ok_or_else(|| format!("LocalDeviceBusy: {key} already has an owner"))
    }
}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        DEVICES.locked().remove(self.0);
    }
}

impl Worker {
    pub(super) fn new(runtime: Arc<dyn Runtime>) -> Self {
        Self {
            shared: Arc::new(Shared::default()),
            unstarted: Mutex::new(Some(runtime)),
        }
    }

    pub(super) fn reserve(&self) -> Result<Slot, AdmissionRefusal> {
        let mut queue = self.shared.queue.locked();
        queue.check_open()?;
        if queue.admitted >= MAX_ADMITTED {
            return Err(AdmissionRefusal::QueueFull);
        }
        queue.admitted += 1;
        Ok(Slot(self.shared.clone()))
    }

    #[cfg(feature = "test-support")]
    pub(super) fn waiting(&self) -> usize {
        self.shared.queue.locked().pending.len()
    }

    fn submit(&self, job: Job) -> Result<Option<CancellationRegistration>, SubmitError> {
        {
            let mut unstarted = self.unstarted.locked();
            self.shared
                .queue
                .locked()
                .check_open()
                .map_err(SubmitError::Admission)?;
            if let Some(runtime) = unstarted.as_ref() {
                let lease = runtime
                    .device_key()
                    .map(DeviceLease::acquire)
                    .transpose()
                    .map_err(|error| SubmitError::Storage(unavailable(error)))?;
                let runtime = runtime.clone();
                let shared = self.shared.clone();
                thread::Builder::new()
                    .name("devworks-local-accelerator".into())
                    .spawn(move || {
                        let released = work(runtime, shared.clone(), lease);
                        shared.exited.send_replace(Some(released));
                    })
                    .map_err(|error| SubmitError::Storage(unavailable(error.to_string())))?;
                *unstarted = None;
            }
        }
        let shared = Arc::downgrade(&self.shared);
        let id = job.attempt_id.clone();
        let registration = job.cancellation.on_cancel(move || {
            let Some(shared) = shared.upgrade() else {
                return;
            };
            let job = {
                let mut queue = shared.queue.locked();
                queue
                    .pending
                    .iter()
                    .position(|job| job.attempt_id == id)
                    .and_then(|index| queue.pending.remove(index))
            };
            if let Some(job) = job {
                job.finish(Ok(cancelled()));
            }
        });
        let mut queue = self.shared.queue.locked();
        queue.check_open().map_err(SubmitError::Admission)?;
        if job.cancellation.is_cancelled() {
            drop(queue);
            job.finish(Ok(cancelled()));
            return Ok(None);
        }
        queue.pending.push_back(job);
        self.shared.ready.notify_one();
        Ok(Some(registration))
    }

    pub(super) fn stop(&self) -> tokio::sync::watch::Receiver<Option<bool>> {
        let (runtime, active, pending) = {
            let mut unstarted = self.unstarted.locked();
            let mut queue = self.shared.queue.locked();
            queue.stopped = true;
            self.shared.ready.notify_one();
            (
                unstarted.take(),
                queue.active.clone(),
                std::mem::take(&mut queue.pending),
            )
        };
        if let Some(runtime) = runtime {
            drop(runtime);
            self.shared.exited.send_replace(Some(true));
        }
        if let Some(active) = active {
            active.cancel();
        }
        for job in pending {
            job.cancellation.cancel();
            job.finish(Ok(cancelled()));
        }
        self.shared.exited.subscribe()
    }
}

pub(crate) async fn closed_by(
    mut exited: tokio::sync::watch::Receiver<Option<bool>>,
    deadline: tokio::time::Instant,
) -> bool {
    loop {
        if let Some(released) = *exited.borrow_and_update() {
            return released;
        }
        if !matches!(
            tokio::time::timeout_at(deadline, exited.changed()).await,
            Ok(Ok(()))
        ) {
            return false;
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

impl Queue {
    fn check_open(&self) -> Result<(), AdmissionRefusal> {
        if self.quarantined {
            return Err(AdmissionRefusal::Quarantined);
        }
        if self.stopped {
            return Err(AdmissionRefusal::Stopped);
        }
        Ok(())
    }
}

impl Job {
    fn finish(self, report: Result<CloseReport, WorkerFailure>) {
        let Self {
            events,
            complete,
            _slot,
            ..
        } = self;
        drop(events);
        drop(_slot);
        let _ = complete.send(report);
    }
}

fn cancelled() -> CloseReport {
    CloseReport {
        outcome: AttemptEnd::Cancelled,
        usage: None,
        failure: None,
    }
}

struct Resident {
    snapshot: String,
    loaded: LoadedSnapshot,
}

fn work(runtime: Arc<dyn Runtime>, shared: Arc<Shared>, lease: Option<DeviceLease>) -> bool {
    let mut resident = None;
    loop {
        let job = {
            let mut queue = shared.queue.locked();
            while queue.pending.is_empty() && !queue.stopped {
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(|error| error.into_inner());
            }
            let job = queue.pending.pop_front();
            queue.active = job.as_ref().map(|job| job.cancellation.clone());
            job
        };
        let Some(job) = job else { break };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            execute(&*runtime, &mut resident, &job)
        }))
        .unwrap_or_else(|_| {
            Err(WorkerFailure::Unclosed(unavailable(
                "LocalDeviceQuarantined: native worker panicked".into(),
            )))
        });
        if result.is_err() {
            let pending = {
                let mut queue = shared.queue.locked();
                queue.quarantined = true;
                queue.active = None;
                std::mem::take(&mut queue.pending)
            };
            job.finish(result);
            for job in pending {
                let refusal = AdmissionRefusal::Quarantined;
                job.result
                    .locked()
                    .faults
                    .push(refusal.code().expect("quarantine has a code").into());
                job.finish(Ok(CloseReport {
                    outcome: AttemptEnd::Failed,
                    usage: None,
                    failure: Some(refusal.storage()),
                }));
            }
            // A failed native fence does not prove release, even when the host stops.
            std::mem::forget(resident);
            std::mem::forget(lease);
            return false;
        }
        shared.queue.locked().active = None;
        job.finish(result);
    }
    // The acknowledgement belongs to the thread entry point after all native ownership and
    // the worker's runtime/store references have been dropped.
    drop(resident);
    drop(runtime);
    drop(lease);
    true
}

const SYNCHRONIZATION_FAILURE: &str = "LocalSynchronizationFailed: ";

fn synchronization_failure(detail: String, usage: Option<Observation>) -> WorkerFailure {
    let detail = devworks_core::authority::redact::Redactor::new().redact_text(&detail);
    let bounded = detail.chars().take(2048).collect::<String>();
    WorkerFailure::Synchronization(CloseFailure {
        error: unavailable(format!(
            "{SYNCHRONIZATION_FAILURE}{bounded}. Restart DevWorks to recover the accelerator."
        )),
        usage: usage.map(Box::new),
    })
}

pub(super) fn replay_synchronization_failure(diagnostic: &str) -> Option<StorageError> {
    diagnostic
        .starts_with(SYNCHRONIZATION_FAILURE)
        .then(|| unavailable(diagnostic.to_owned()))
}

fn execute(
    runtime: &dyn Runtime,
    resident: &mut Option<Resident>,
    job: &Job,
) -> Result<CloseReport, WorkerFailure> {
    let cancel = &job.cancellation;
    if Instant::now() >= job.deadline {
        cancel.cancel();
    }
    if cancel.is_cancelled() {
        return Ok(cancelled());
    }
    let mut usage = Usage::default();
    let mut touched = false;
    let mut gate_failure = None;
    use super::preview_trace::{self, Details, Event};
    let trace = |event| preview_trace::attempt(&job.attempt_id, event, Details::default());
    let send = |frame| {
        job.events.send(cancel, job.deadline, frame);
    };
    let send_delta = |nonempty, frame, started, queued, rejected| {
        if nonempty {
            trace(started);
        }
        let sent = job.events.send(cancel, job.deadline, frame);
        if nonempty {
            trace(if sent { queued } else { rejected });
        }
    };
    let result = (|| {
        let current_publication = if let Some(current) = resident.as_ref()
            && current.snapshot == job.snapshot
        {
            match runtime.publication(&job.snapshot) {
                Ok(publication) => publication == current.loaded.publication,
                // Cold resolution can verify a repaired exact publication.
                Err(fault) if fault.code == "LocalSnapshotMissing" => false,
                Err(fault) => return Err(fault),
            }
        } else {
            false
        };
        if !current_publication {
            // A resident retained by the worker was already synchronized by its preceding job.
            *resident = None;
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let loaded = runtime.load(&job.snapshot, cancel)?;
            touched = true;
            *resident = Some(Resident {
                snapshot: job.snapshot.clone(),
                loaded,
            });
        }
        let current = resident
            .as_ref()
            .expect("successful admission has a resident");
        if cancel.is_cancelled() {
            return Ok(None);
        }
        if let Err(error) = (job.gate)(current.loaded.publication) {
            gate_failure = Some(error);
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Ok(None);
        }
        touched = true;
        let output =
            current
                .loaded
                .model
                .generate(&job.request, cancel, &mut |event| match event {
                    Delta::Text(text) => {
                        if !text.is_empty() {
                            trace(Event::NativeAnswer);
                        }
                        send_delta(
                            !text.is_empty(),
                            DecodedFrame::TextDelta {
                                block_index: 0,
                                content_index: 0,
                                text,
                            },
                            Event::AnswerQueueStarted,
                            Event::AnswerQueued,
                            Event::AnswerQueueRejected,
                        );
                    }
                    Delta::Reasoning(text) => {
                        if !text.is_empty() {
                            trace(Event::NativeReasoning);
                        }
                        if job.request.effort != Some(NativeEffort::None) {
                            send_delta(
                                !text.is_empty(),
                                DecodedFrame::ReasoningDelta { text },
                                Event::ReasoningQueueStarted,
                                Event::ReasoningQueued,
                                Event::ReasoningQueueRejected,
                            );
                        } else if !text.is_empty() {
                            trace(Event::ReasoningDisabled);
                        }
                    }
                    Delta::Usage(observed) => usage = observed,
                });
        trace(Event::NativeReturned);
        output.map(Some)
    })();
    if let Ok(Some(output)) = &result {
        usage = Usage {
            prompt_tokens: output.usage.prompt_tokens.or(usage.prompt_tokens),
            generated_tokens: output.usage.generated_tokens.or(usage.generated_tokens),
            prefix_hit_tokens: output.usage.prefix_hit_tokens.or(usage.prefix_hit_tokens),
        };
    }
    let usage = observation(usage, job.upstream.clone());
    if touched
        && let Some(current) = resident.as_ref()
        && let Err(error) = current.loaded.model.synchronize()
    {
        return Err(synchronization_failure(error.detail, usage));
    }
    let failure = gate_failure.filter(|error| !matches!(error, StorageError::Cancelled));
    let outcome = match result {
        Ok(Some(output)) => {
            if cancel.is_cancelled() {
                AttemptEnd::Cancelled
            } else {
                complete(output, &job.request, &job.attempt_id, &mut |frame| {
                    send(frame)
                })
            }
        }
        Ok(None) if failure.is_some() => AttemptEnd::Failed,
        Ok(None) => AttemptEnd::Cancelled,
        Err(fault) if fault.code == "LocalSynchronizationFailed" => {
            return Err(synchronization_failure(fault.detail, usage));
        }
        Err(fault) if fault.code == "LocalCancelled" => AttemptEnd::Cancelled,
        Err(fault) => {
            if matches!(
                fault.code,
                "LocalSnapshotUnreadable" | "LocalSnapshotMissing"
            ) && resident
                .as_ref()
                .is_some_and(|current| current.snapshot == job.snapshot)
            {
                *resident = None;
            }
            send(fault_frame(fault));
            AttemptEnd::Failed
        }
    };
    Ok(CloseReport {
        outcome,
        usage,
        failure,
    })
}

pub(super) struct Source {
    pub(super) prepared: PreparedRequest,
    pub(super) worker: Arc<Worker>,
    pub(super) slot: Option<Slot>,
    pub(super) result: ResultChannel,
    pub(super) snapshot: String,
    pub(super) gate: Option<SendGate>,
    pub(super) state: Option<Running>,
}

pub(super) struct Running {
    events: mpsc::Receiver<InferenceFrame>,
    space: Arc<Wake>,
    complete: mpsc::Receiver<Result<CloseReport, WorkerFailure>>,
    cancellation: Cancellation,
    _queue_cancel: Option<CancellationRegistration>,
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
            // Already dispatched durably, but no native work started.
            return Ok(());
        }
        let request = self
            .prepared
            .local
            .clone()
            .ok_or(StorageError::ScopeDenied)?;
        let deadline = Instant::now() + Duration::from_millis(u64::from(request.deadline_ms));
        let gate = self.gate.take().ok_or(StorageError::ScopeDenied)?;
        let slot = self.slot.take().ok_or(StorageError::ScopeDenied)?;
        let (sender, events) = mpsc::sync_channel(MAX_EVENTS);
        let (complete, done) = mpsc::channel();
        let space = Wake::new();
        cancellation.wake_on_cancel(&space);
        let queue_cancel = self
            .worker
            .submit(Job {
                request,
                attempt_id: attempt.attempt_id.as_str().to_owned(),
                snapshot: self.snapshot.clone(),
                upstream: self.prepared.identity.upstream_model.clone(),
                cancellation: cancellation.clone(),
                deadline,
                events: Events {
                    sender,
                    space: space.clone(),
                    #[cfg(test)]
                    full: None,
                },
                gate,
                complete,
                result: self.result.clone(),
                _slot: slot,
            })
            .map_err(|error| match error {
                SubmitError::Admission(refusal) => {
                    self.result.locked().refuse_local(attempt, refusal)
                }
                SubmitError::Storage(error) => error,
            })?;
        self.state = Some(Running {
            events,
            space,
            complete: done,
            cancellation: cancellation.clone(),
            _queue_cancel: queue_cancel,
            deadline,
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
                Ok(event) => {
                    state.space.notify();
                    return Ok(Some(event));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
                Err(mpsc::RecvTimeoutError::Timeout) => (),
            }
        }
    }

    fn close(&mut self) -> Result<(), StorageError> {
        self.close_with_report()
            .map(|_| ())
            .map_err(|failure| failure.error)
    }

    fn close_with_report(&mut self) -> Result<Option<CloseReport>, CloseFailure> {
        let Some(Running {
            events,
            space,
            complete,
            _queue_cancel,
            ..
        }) = self.state.take()
        else {
            return Ok(Some(cancelled()));
        };
        drop(events);
        space.notify();
        match complete
            .recv()
            .map_err(|_| unavailable("local inference worker did not close cleanly".into()))?
        {
            Ok(report) => Ok(Some(report)),
            Err(WorkerFailure::Unclosed(error)) => Err(error.into()),
            Err(WorkerFailure::Synchronization(failure)) => {
                if let StorageError::StorageUnavailable { diagnostic, .. } = &failure.error {
                    let mut result = self.result.locked();
                    result.attempt_id = Some(self.prepared.identity.attempt_id.clone());
                    result.binding = Some(self.prepared.identity.binding.clone());
                    result.outcome = Some(AttemptEnd::UnknownTail);
                    result.effective_output_reservation_tokens = self
                        .prepared
                        .local
                        .as_ref()
                        .map(|request| request.max_new_tokens);
                    result.faults = vec![diagnostic.clone()];
                }
                Err(failure)
            }
        }
    }

    fn start_failure_outcome(&self) -> AttemptEnd {
        AttemptEnd::Failed
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            state.cancellation.cancel();
            drop(state.events);
            state.space.notify();
        }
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
        | "LocalIncompleteToolCall"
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

#[cfg(test)]
mod tests;
