//! One owned inference transport. No provider callback runs inside a storage transaction.
//! Only this owner can attest local closure; EOF does not assert remote billing completion.
use super::accounting::{self, Admission, AttemptEnd, LocalQuiescence, Observation};
use crate::ports::storage::*;
use crate::protocol::Id;
pub use crate::services::write_fence::WriteFence;
use crate::services::{router::InferenceRouter, runs::ControlService};
use std::sync::Arc;

/// A prepared transport, exclusively owned by one invocation of `AttemptHost::drive`.
/// `next` must observe cancellation while waiting. `close` returns only after all local
/// transport work/callbacks have ceased, including when `start` or `next` failed.
pub trait OwnedInferenceSource: Send {
    fn start(&mut self, attempt: &StoredInferenceAttempt) -> Result<(), StorageError>;
    fn start_cancellable(
        &mut self,
        attempt: &StoredInferenceAttempt,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError> {
        if cancellation.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        self.start(attempt)
    }
    fn next(&mut self, cancellation: &Cancellation)
    -> Result<Option<InferenceFrame>, StorageError>;
    fn close(&mut self) -> Result<(), StorageError>;
    /// Embedded execution can return final measurements after cancellation stops output polling.
    /// These reports cannot publish content or tool calls. An error may carry measurements
    /// while leaving physical custody outstanding.
    fn close_with_report(&mut self) -> Result<Option<CloseReport>, CloseFailure> {
        self.close()?;
        Ok(None)
    }
    /// A qualified source may prove no request was sent; unknown send boundaries stay unknown.
    fn start_failure_outcome(&self) -> AttemptEnd {
        AttemptEnd::UnknownTail
    }
}
pub struct CloseReport {
    pub outcome: AttemptEnd,
    pub usage: Option<Observation>,
    /// An execution refusal can survive physical closure without claiming an uncertain owner.
    pub failure: Option<StorageError>,
}
#[derive(Debug)]
pub struct CloseFailure {
    pub error: StorageError,
    pub usage: Option<Box<Observation>>,
}
impl From<StorageError> for CloseFailure {
    fn from(error: StorageError) -> Self {
        Self { error, usage: None }
    }
}
#[derive(Clone, Debug)]
pub enum InferenceFrame {
    Usage(Observation),
    Output(crate::providers::decode::DecodedFrame),
    ResponseHead(crate::providers::ProviderResponseHead),
    UsageDimensions(super::dimensions::ObservedDimensions),
    SamplerObservation(crate::providers::sampler::SamplerTurnCapture),
    Terminal(AttemptEnd),
}
/// Trusted native result owner. The transport emits data only; this separate host sink stages
/// local artifacts and commits through the SAME fence as accounting. Provider callbacks never
/// run inside a writer or while the sink holds a publication fence.
pub trait OwnedInferenceSink: Send {
    fn response_head(
        &mut self,
        _attempt: &StoredInferenceAttempt,
        _head: crate::providers::ProviderResponseHead,
        _fence: &WriteFence,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    fn sampler_observation(
        &mut self,
        _attempt: &StoredInferenceAttempt,
        _observation: crate::providers::sampler::SamplerTurnCapture,
        _fence: &WriteFence,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    fn accept(
        &mut self,
        attempt: &StoredInferenceAttempt,
        frame: crate::providers::decode::DecodedFrame,
        fence: &WriteFence,
        cancellation: &Cancellation,
    ) -> Result<(), StorageError>;

    /// Called only after physical source closure, including an interrupted/error tail.
    fn finish(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
    ) -> Result<(), StorageError>;

    /// Records host-owned failure evidence without releasing custody or publishing content.
    /// This runs inside the same writer as the unclosed-owner record and must not run I/O.
    fn record_unclosed(
        &mut self,
        _tx: &mut dyn WriteTransaction,
        _attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        Ok(())
    }

    /// Returns the outcome actually accepted at the terminal publication boundary.
    fn finish_accepted(
        &mut self,
        attempt: &StoredInferenceAttempt,
        outcome: AttemptEnd,
        fence: &WriteFence,
        _cancellation: &Cancellation,
    ) -> Result<AttemptEnd, StorageError> {
        self.finish(attempt, outcome, fence)?;
        Ok(outcome)
    }
}
#[derive(Clone, Debug)]
pub enum DriveOutcome {
    Settled(StoredAttemptBalance),
    Refused(Admission),
    /// The durable dispatch may already have an owner. Never open a second source.
    AlreadyDispatched,
    CancelledBeforeDispatch,
}

/// Additional custody of a native attempt borrowed by a managed evaluation. Both calls
/// run inside the owner's write transaction, before a reservation or dispatch can commit.
pub trait AttemptCustody: Send + Sync {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError>;
    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError>;
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError>;
}

pub struct AttemptHost {
    store: Arc<dyn ApplicationStore>,
    control: Arc<ControlService>,
    router: Arc<InferenceRouter>,
    fence: Arc<WriteFence>,
    process: Option<accounting::HostProcessIdentity>,
}
impl AttemptHost {
    pub fn new(
        store: Arc<dyn ApplicationStore>,
        control: Arc<ControlService>,
        router: Arc<InferenceRouter>,
    ) -> Self {
        Self {
            store,
            control,
            router,
            fence: Arc::new(WriteFence::default()),
            process: None,
        }
    }
    pub fn with_process_host(mut self, host: &dyn crate::ports::process::ProcessHost) -> Self {
        self.process = host
            .current_identity()
            .map(|p| accounting::HostProcessIdentity {
                pid: p.pid,
                birth: p.birth,
            });
        self
    }
    pub fn with_write_fence(mut self, fence: Arc<WriteFence>) -> Self {
        self.fence = fence;
        self
    }
    fn write<T, F>(&self, work: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
    {
        self.fence.write(self.store.as_ref(), work)
    }
    /// Creates the actual logical request and its canonical attempt in one write. Tariff
    /// resolution happens before this call; admission rechecks its publication fences.
    pub fn admit(
        &self,
        context: crate::context::InvocationContext,
        logical: crate::services::router::RequestAdmission,
        category: crate::services::router::accounting::ReportCategory,
        request: accounting::AttemptRequest,
    ) -> Result<Admission, StorageError> {
        self.admit_fenced(context, logical, category, request, Vec::new())
    }
    /// An auxiliary owner carries the actual authorization facts of its source operation.
    /// These are rechecked atomically before even creating its native request intent.
    pub fn admit_fenced(
        &self,
        context: crate::context::InvocationContext,
        logical: crate::services::router::RequestAdmission,
        category: crate::services::router::accounting::ReportCategory,
        request: accounting::AttemptRequest,
        source_fences: Vec<crate::ports::AuthorityFence>,
    ) -> Result<Admission, StorageError> {
        self.admit_with_custody(context, logical, category, request, source_fences, None)
    }

    pub fn admit_with_custody(
        &self,
        context: crate::context::InvocationContext,
        logical: crate::services::router::RequestAdmission,
        category: crate::services::router::accounting::ReportCategory,
        request: accounting::AttemptRequest,
        source_fences: Vec<crate::ports::AuthorityFence>,
        custody: Option<Arc<dyn AttemptCustody>>,
    ) -> Result<Admission, StorageError> {
        if logical.request_id != request.request_id {
            return Err(StorageError::ScopeDenied);
        }
        let router = self.router.clone();
        let control = self.control.clone();
        let process = self.process.clone();
        let work = move |tx: &mut dyn WriteTransaction| {
            if !crate::services::fences::inference_fences_hold(tx, &context, &source_fences)? {
                return Err(StorageError::ScopeDenied);
            }
            let prior = tx.router().route_request(&logical.request_id)?;
            // A new vision request may replan if admission creates no physical attempt.
            // Persist its logical and physical admission together under the same fence.
            let first_vision =
                prior.is_none() && logical.purpose == crate::services::router::Purpose::Vision;
            let admission_point = first_vision.then(|| tx.savepoint()).transpose()?;
            if let Some(prior) = prior {
                let op = tx
                    .operations()
                    .operation(&prior.operation_id)?
                    .ok_or_else(|| StorageError::InvalidRecord("logical journal missing".into()))?;
                if op.args_digest != logical.args_digest
                    || prior.project_id != logical.project_id
                    || prior.session_id != logical.session_id
                    || prior.purpose != logical.purpose.as_str()
                    || op.payload.get("actorId").and_then(|a| a.as_str())
                        != Some(context.principal().0.as_str())
                    || op.payload.get("reportCategory").and_then(|a| a.as_str())
                        != Some(category.as_str())
                {
                    return Err(StorageError::ScopeDenied);
                }
            } else {
                router.admit_owned_request(tx, &context, &logical, category)?;
            }
            let admission = router.admit_attempt_with_process(
                tx,
                &control,
                &context,
                &request,
                process.as_ref(),
            )?;
            if let (Some(custody), Admission::Admitted { attempt, .. }) = (&custody, &admission) {
                custody.claim(tx, attempt)?;
            }
            if let Some(savepoint) = admission_point {
                if matches!(admission, Admission::Admitted { .. }) {
                    tx.release(savepoint)?;
                } else {
                    tx.rollback_to(savepoint)?;
                }
            }
            Ok(admission)
        };
        self.fence
            .admit(self.store.as_ref(), work, |admission| match admission {
                Admission::Admitted { attempt, .. } => Some(attempt.attempt_id.clone()),
                _ => None,
            })
    }

    /// Blocking host worker entry point. The caller retains the cancellation handle for
    /// stop/shutdown while the owned source waits; no database lock spans source work.
    pub fn drive(
        &self,
        id: Id,
        source: Box<dyn OwnedInferenceSource>,
        cancellation: Cancellation,
    ) -> Result<DriveOutcome, StorageError> {
        self.drive_with_sink(id, source, None, cancellation)
    }
    pub fn drive_with_sink(
        &self,
        id: Id,
        source: Box<dyn OwnedInferenceSource>,
        sink: Option<Box<dyn OwnedInferenceSink>>,
        cancellation: Cancellation,
    ) -> Result<DriveOutcome, StorageError> {
        self.drive_with_custody(id, source, sink, cancellation, None)
    }

    pub fn drive_with_custody(
        &self,
        id: Id,
        mut source: Box<dyn OwnedInferenceSource>,
        mut sink: Option<Box<dyn OwnedInferenceSink>>,
        cancellation: Cancellation,
        custody: Option<Arc<dyn AttemptCustody>>,
    ) -> Result<DriveOutcome, StorageError> {
        if cancellation.is_cancelled() {
            self.write(move |tx| {
                accounting::cancel_admitted(tx, &id, "host cancelled before transport dispatch")
            })?;
            return Ok(DriveOutcome::CancelledBeforeDispatch);
        }
        let router = self.router.clone();
        let control = self.control.clone();
        let dispatch_id = id.clone();
        let live_custody = custody.clone();
        let admission = self.write(move |tx| {
            let dispatch = tx.savepoint()?;
            let checked = router
                .mark_attempt_dispatched(tx, &control, &dispatch_id)
                .and_then(|result| {
                    if let (
                        Some(custody),
                        Admission::Admitted {
                            attempt,
                            reused: false,
                        },
                    ) = (&custody, &result)
                    {
                        custody.dispatch(tx, attempt)?;
                    }
                    Ok(result)
                });
            let admission = match checked {
                Ok(admission) => {
                    tx.release(dispatch)?;
                    admission
                }
                Err(error @ (StorageError::ScopeDenied | StorageError::LeaseLost { .. })) => {
                    // Undo partial dispatch work, then retire the reservation in this write.
                    // Return the denial only once the cancellation has committed.
                    tx.rollback_to(dispatch)?;
                    if let Some(attempt) = tx.usage().inference_attempt(&dispatch_id)?
                        && attempt.state == AttemptState::Admitted
                        && tx.store().boot_id.as_ref()
                            == Some(&accounting::snapshot(&attempt)?.admitted_boot_id)
                    {
                        accounting::cancel_admitted(
                            tx,
                            &dispatch_id,
                            "final transport dispatch lost authority or custody",
                        )?;
                    }
                    return Ok(Err(error));
                }
                // A transient failure or unknown commit leaves the attempt available for
                // the existing retry or recovery path.
                Err(error) => return Err(error),
            };
            if !matches!(admission, Admission::Admitted { .. }) {
                accounting::cancel_admitted(
                    tx,
                    &dispatch_id,
                    "final transport admission was fenced",
                )?;
            }
            Ok(Ok(admission))
        })??;
        let attempt = match admission {
            Admission::Admitted { reused: true, .. } => return Ok(DriveOutcome::AlreadyDispatched),
            Admission::Admitted {
                attempt,
                reused: false,
            } => attempt,
            refusal => return Ok(DriveOutcome::Refused(refusal)),
        };
        let bound = accounting::snapshot(&attempt)?;
        let mut outcome = AttemptEnd::UnknownTail;
        let mut failure = source.start_cancellable(&attempt, &cancellation).err();
        let mut output_denied = false;
        if failure.is_some() {
            outcome = source.start_failure_outcome();
        }
        // Custody is checked once, before the first frame. While the stream runs the owner's
        // registry polls `cancellation_required` and cancels this handle, so a streamed frame
        // costs no store read.
        if failure.is_none() {
            match self.custody_interrupted(&attempt, live_custody) {
                Err(error) => {
                    failure = Some(error);
                    cancellation.cancel();
                }
                Ok(true) => cancellation.cancel(),
                Ok(false) => {}
            }
        }
        if failure.is_none() {
            loop {
                if cancellation.is_cancelled() {
                    break;
                }
                match source.next(&cancellation) {
                    Ok(Some(InferenceFrame::UsageDimensions(dimensions))) => {
                        let current = attempt.clone();
                        let control = self.control.clone();
                        if let Err(error) = self.write(move |tx| {
                            super::dimensions::observe(tx, &control, &current, dimensions)
                        }) {
                            failure = Some(error);
                            cancellation.cancel();
                            break;
                        }
                    }
                    Ok(Some(InferenceFrame::Usage(observation))) => {
                        let control = self.control.clone();
                        let id = id.clone();
                        if let Err(error) = self
                            .write(move |tx| accounting::observe(tx, &control, &id, &observation))
                        {
                            failure = Some(error);
                            cancellation.cancel();
                            break;
                        }
                    }
                    Ok(Some(InferenceFrame::ResponseHead(head))) => {
                        if let Some(sink) = sink.as_mut()
                            && let Err(error) = sink.response_head(&attempt, head, &self.fence)
                        {
                            failure = Some(error);
                            cancellation.cancel();
                            break;
                        }
                    }
                    Ok(Some(InferenceFrame::SamplerObservation(observation))) => {
                        if let Some(sink) = sink.as_mut()
                            && let Err(error) =
                                sink.sampler_observation(&attempt, observation, &self.fence)
                        {
                            failure = Some(error);
                            cancellation.cancel();
                            break;
                        }
                    }
                    Ok(Some(InferenceFrame::Output(frame))) => {
                        // A producer may already have pulled a delta when cancellation won the
                        // race. Keep any previously accepted partial answer, but reject this delta.
                        if cancellation.is_cancelled()
                            && matches!(
                                frame,
                                crate::providers::decode::DecodedFrame::TextDelta { .. }
                                    | crate::providers::decode::DecodedFrame::ReasoningDelta { .. }
                            )
                        {
                            break;
                        }
                        let result = match sink.as_mut() {
                            Some(sink) => sink.accept(&attempt, frame, &self.fence, &cancellation),
                            None => Err(StorageError::InvalidRecord(
                                "provider output has no trusted sink".into(),
                            )),
                        };
                        if let Err(error) = result {
                            if !matches!(error, StorageError::Cancelled)
                                || !cancellation.is_cancelled()
                            {
                                output_denied = matches!(error, StorageError::ScopeDenied);
                                failure = Some(error);
                                cancellation.cancel();
                            }
                            break;
                        }
                    }
                    Ok(Some(InferenceFrame::Terminal(terminal))) => {
                        outcome = terminal;
                        break;
                    }
                    Ok(None) => break,
                    Err(error) => {
                        failure = Some(error);
                        cancellation.cancel();
                        break;
                    }
                }
            }
        }
        let cancelled_before_close = cancellation.is_cancelled();
        if cancelled_before_close && let Err(error) = self.note_cancellation_requested(&attempt) {
            output_denied = false;
            failure = Some(error);
        }
        // Keep the ownership lease until physical closure. A terminal outcome already observed
        // remains the provider's outcome even if cancellation arrives during close.
        let closed = source.close_with_report();
        let cancelled_after_close = cancellation.is_cancelled();
        if !cancelled_before_close
            && cancelled_after_close
            && let Err(error) = self.note_cancellation_requested(&attempt)
        {
            output_denied = false;
            failure = Some(error);
        }
        // A failed close leaves the reservation and inference quiescence guard in place.
        // A host restart can reconcile it once this process's exclusive data-root owner exits.
        let report = closed.map_err(|CloseFailure { error, usage }| {
            let current = attempt.clone();
            let control = self.control.clone();
            let unclosed_sink = sink.take();
            let _ = self.write(move |tx| {
                accounting::note_unclosed_owner(
                    tx,
                    &current,
                    "local inference transport closure failed",
                    outcome == AttemptEnd::UnknownTail,
                )?;
                if let Some(usage) = usage {
                    let observed = tx.savepoint()?;
                    if accounting::observe(tx, &control, &current.attempt_id, &usage).is_ok() {
                        tx.release(observed)?;
                    } else {
                        tx.rollback_to(observed)?;
                    }
                }
                if let Some(mut sink) = unclosed_sink {
                    let receipt = tx.savepoint()?;
                    if sink.record_unclosed(tx, &current).is_ok() {
                        tx.release(receipt)?;
                    } else {
                        tx.rollback_to(receipt)?;
                    }
                }
                Ok(())
            });
            error
        })?;
        let closed_local_with_cancellation = attempt.endpoint_profile == "EmbeddedLocal"
            && report
                .as_ref()
                .is_some_and(|report| report.outcome == AttemptEnd::Cancelled)
            && cancelled_after_close;
        let closed_after_output_denial = closed_local_with_cancellation && output_denied;
        let mut closed_failure = None;
        if let Some(report) = report {
            closed_failure = report.failure;
            outcome =
                if closed_failure.is_some() || (failure.is_some() && !closed_after_output_denial) {
                    AttemptEnd::Failed
                } else if cancellation.is_cancelled() {
                    AttemptEnd::Cancelled
                } else {
                    report.outcome
                };
            if let Some(observation) = report.usage {
                let control = self.control.clone();
                let id = id.clone();
                if let Err(error) =
                    self.write(move |tx| accounting::observe(tx, &control, &id, &observation))
                {
                    failure = Some(error);
                    outcome = AttemptEnd::Failed;
                }
            }
            if cancellation.is_cancelled() && closed_failure.is_none() && failure.is_none() {
                outcome = AttemptEnd::Cancelled;
            }
        }
        if let Some(sink) = sink.as_mut() {
            match sink.finish_accepted(&attempt, outcome, &self.fence, &cancellation) {
                Ok(accepted) => outcome = accepted,
                Err(error) if closed_failure.is_none() => {
                    // A stopped Work turn loses publication authority. Keep that refusal
                    // while recording the cancellation the local transport already closed.
                    if !(closed_local_with_cancellation
                        && (failure.is_none() || closed_after_output_denial)
                        && outcome == AttemptEnd::Cancelled
                        && matches!(error, StorageError::ScopeDenied))
                    {
                        outcome = AttemptEnd::UnknownTail;
                    }
                    failure = Some(error);
                }
                // Authority can also refuse result publication after refusing final dispatch.
                // Return the original typed refusal after settling the known closed attempt.
                Err(_) => {}
            }
        }
        if outcome == AttemptEnd::Cancelled
            && cancellation.is_cancelled()
            && !cancelled_after_close
            && let Err(error) = self.note_cancellation_requested(&attempt)
        {
            failure = Some(error);
        }
        let proof = LocalQuiescence {
            attempt_id: id,
            boot_id: bound.admitted_boot_id,
        };
        let control = self.control.clone();
        let balance = self.write(move |tx| accounting::settle(tx, &control, &proof, outcome))?;
        if let Some(error) = closed_failure.or(failure) {
            return Err(error);
        }
        Ok(DriveOutcome::Settled(balance))
    }
    fn note_cancellation_requested(
        &self,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        let current = attempt.clone();
        self.write(move |tx| accounting::note_cancellation_requested(tx, &current))
    }

    /// Advisory cancellation for the runtime's independently polled owned transport registry.
    /// A failed/panicking driver cannot certify physical closure. Persist that fact through
    /// the same fence, so another call in the same managed turn cannot silently retry it.
    pub fn retain_unclosed(&self, id: Id) -> Result<(), StorageError> {
        self.write(move |tx| {
            let Some(attempt) = tx.usage().inference_attempt(&id)? else {
                return Ok(());
            };
            let Some(balance) = tx.usage().attempt_balance(&id)? else {
                return Ok(());
            };
            if !balance.local_quiescent
                && accounting::summary(&balance)?
                    .custody_recovery_reason
                    .is_none()
            {
                accounting::note_unclosed_owner(
                    tx,
                    &attempt,
                    "owned inference driver ended without verified transport closure",
                    true,
                )?;
            }
            Ok(())
        })
    }

    pub fn cancellation_required(&self, id: &Id) -> Result<bool, StorageError> {
        self.cancellation_with_custody(id, None)
    }
    pub fn cancellation_with_custody(
        &self,
        id: &Id,
        custody: Option<Arc<dyn AttemptCustody>>,
    ) -> Result<bool, StorageError> {
        let attempt = read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            s.usage().inference_attempt(id)
        })?
        .ok_or_else(|| StorageError::InvalidRecord("owned inference attempt disappeared".into()))?;
        self.custody_interrupted(&attempt, custody)
    }
    fn custody_interrupted(
        &self,
        attempt: &StoredInferenceAttempt,
        custody: Option<Arc<dyn AttemptCustody>>,
    ) -> Result<bool, StorageError> {
        if self.interrupted(attempt)? {
            return Ok(true);
        }
        if let Some(custody) = custody {
            let attempt = attempt.clone();
            return self.write(move |tx| match custody.before_send(tx, &attempt) {
                Ok(()) => Ok(false),
                Err(StorageError::ScopeDenied | StorageError::LeaseLost { .. }) => Ok(true),
                Err(e) => Err(e),
            });
        }
        Ok(false)
    }
    fn interrupted(&self, attempt: &StoredInferenceAttempt) -> Result<bool, StorageError> {
        read_snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
            if let Some(feature) = &attempt.feature_id {
                let root = crate::protocol::RootId(feature.clone());
                if crate::services::runs::active_blockers(
                    s.runs(),
                    &BlockerFilter::RootLevel(root),
                )?
                .iter()
                .any(|b| b.cause.manual_resume())
                {
                    return Ok(true);
                }
            }
            let bound = accounting::snapshot(attempt)?;
            if attempt.work_id.is_none()
                && let Some(run_id) = &attempt.job_run_id
                && !s.jobs().job_run(run_id)?.is_some_and(|run| {
                    Some(run.revision) == bound.job_run_revision
                        && run.boot_id.as_ref() == Some(&bound.admitted_boot_id)
                        && run.status == "Running"
                        && !run.cancel_requested
                        && run.hold.is_none()
                })
            {
                return Ok(true);
            }
            if let Some(proof) = &bound.dispatch {
                let owner = match &proof.assignment_id {
                    Some(id) => s.runs().assignment(id)?,
                    None => crate::services::runs::coordinator(s.runs(), &proof.root_id)?,
                };
                if !owner.is_some_and(|a| {
                    a.generation == proof.assignment_generation
                        && a.root_id == proof.root_id
                        && a.execution_id.as_ref() == Some(&proof.execution_id)
                        && matches!(
                            a.state,
                            AssignmentState::Active
                                | AssignmentState::Waiting
                                | AssignmentState::Ready
                        )
                }) {
                    return Ok(true);
                }
                if let Some(session) = &attempt.session_id
                    && !s.runs().session_turn(session)?.is_some_and(|t| {
                        t.turn_id == proof.turn_id
                            && t.execution_id == proof.execution_id
                            && t.owner_epoch == proof.owner_epoch
                    })
                {
                    return Ok(true);
                }
            }
            if let Some(root) = &attempt.execution_root_id {
                if s.runs()
                    .root_control(root)?
                    .is_some_and(|c| c.desired == DesiredExecution::Paused)
                {
                    return Ok(true);
                }
                if let Some(execution) = &attempt.execution_id {
                    let bound = accounting::snapshot(attempt)?;
                    if !s.runs().activation(execution)?.is_some_and(|a| {
                        matches!(a.phase, ActivationPhase::Claimed | ActivationPhase::Running)
                            && Some(a.owner_epoch) == bound.dispatch.as_ref().map(|p| p.owner_epoch)
                    }) {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        })
    }
}

/// Owned read page; process probing happens after this snapshot has ended.
pub struct RecoveryCandidates {
    stamp: SnapshotStamp,
    boot: Id,
    rows: Vec<(StoredInferenceAttempt, Option<StoredAttemptBalance>)>,
}
pub struct PreparedRecovery {
    candidates: RecoveryCandidates,
    probes: Vec<crate::ports::process::Probe>,
}
#[derive(Clone, Debug)]
pub struct RecoveryProgress {
    pub visited: Vec<Id>,
    pub unresolved: usize,
    pub unclosed: Vec<Id>,
}
pub fn recovery_candidates(
    read: &dyn ReadSnapshot,
    boot: Id,
    after: Option<&Id>,
    limit: u16,
) -> Result<RecoveryCandidates, StorageError> {
    // Only attempts still holding local custody can need recovery; settled history is skipped
    // by the store's index instead of being paged and discarded here.
    let rows = read
        .usage()
        .unquiesced_attempts(after, limit)?
        .into_iter()
        .map(|a| {
            let balance = read.usage().attempt_balance(&a.attempt_id)?;
            Ok((a, balance))
        })
        .collect::<Result<_, StorageError>>()?;
    Ok(RecoveryCandidates {
        stamp: read.stamp().clone(),
        boot,
        rows,
    })
}
pub fn probe_recovery(
    candidates: RecoveryCandidates,
    host: Option<&dyn crate::ports::process::ProcessHost>,
) -> Result<PreparedRecovery, StorageError> {
    use crate::ports::process::Probe;
    let probes = candidates
        .rows
        .iter()
        .map(|(attempt, balance)| {
            let bound = accounting::snapshot(attempt)?;
            if bound.admitted_boot_id == candidates.boot
                || balance.as_ref().is_some_and(|b| b.local_quiescent)
            {
                return Ok(Probe::Unknown("already current or closed".into()));
            }
            Ok(
                match (host, bound.host_process.as_ref().and_then(|p| p.native())) {
                    (Some(host), Some(identity)) => host.probe(&identity),
                    _ => Probe::Unknown(
                        "native host identity or process probe was unavailable".into(),
                    ),
                },
            )
        })
        .collect::<Result<_, StorageError>>()?;
    Ok(PreparedRecovery { candidates, probes })
}
pub fn apply_recovery(
    tx: &mut dyn WriteTransaction,
    control: &ControlService,
    page: PreparedRecovery,
) -> Result<RecoveryProgress, StorageError> {
    use crate::ports::process::Probe;
    if tx.store().store_id != page.candidates.stamp.store_id
        || tx.store().restore_epoch != page.candidates.stamp.restore_epoch
        || tx.store().boot_id.as_ref() != Some(&page.candidates.boot)
    {
        return Err(StorageError::ScopeDenied);
    }
    let mut result = RecoveryProgress {
        visited: Vec::with_capacity(page.candidates.rows.len()),
        unresolved: 0,
        unclosed: Vec::new(),
    };
    for ((prepared, balance), probe) in page.candidates.rows.into_iter().zip(page.probes) {
        result.visited.push(prepared.attempt_id.clone());
        let bound = accounting::snapshot(&prepared)?;
        if bound.admitted_boot_id == page.candidates.boot
            || balance.as_ref().is_some_and(|b| b.local_quiescent)
        {
            continue;
        }
        let Some(current) = tx.usage().inference_attempt(&prepared.attempt_id)? else {
            continue;
        };
        let current_balance = tx.usage().attempt_balance(&current.attempt_id)?;
        if current_balance.as_ref().is_some_and(|b| b.local_quiescent) {
            continue;
        }
        if current != prepared
            || current_balance.as_ref().map(|b| b.revision) != balance.as_ref().map(|b| b.revision)
        {
            result.unresolved += 1;
            result.unclosed.push(current.attempt_id.clone());
            continue;
        }
        if probe != Probe::Gone {
            let reason = match probe {
                Probe::Alive => "the admitted host process is still alive",
                Probe::Unknown(_) => "the admitted host process cannot be verified gone",
                Probe::Gone => unreachable!(),
            };
            accounting::note_unclosed_owner(tx, &current, reason, true)?;
            result.unresolved += 1;
            result.unclosed.push(current.attempt_id.clone());
            continue;
        }
        if current.state == AttemptState::Admitted {
            accounting::cancel_admitted(
                tx,
                &current.attempt_id,
                "the admitted host process is verified gone before dispatch",
            )?;
        } else if matches!(
            current.state,
            AttemptState::Dispatched | AttemptState::UnknownTail
        ) {
            accounting::settle(
                tx,
                control,
                &LocalQuiescence {
                    attempt_id: current.attempt_id,
                    boot_id: bound.admitted_boot_id,
                },
                AttemptEnd::UnknownTail,
            )?;
        } else {
            result.unresolved += 1;
        }
    }
    Ok(result)
}
