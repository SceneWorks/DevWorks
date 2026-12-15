//! The native scheduled-inference pipeline (JOB-05..07): each inference job run is one agent
//! turn of the job's own principal, driven by the same background turn loop as a workspace reply
//! ([`crate::background_turn`]).
//!
//! [`ScheduledInference::start`] opens (or, on resumption, reattaches) the run's session: owned
//! by the job's agent in the job's project scope, its first transcript entry the host notice of
//! the saved prompt. The turn routes through the router, offers the agent's full selected tool
//! inventory and submits every tool call through the gateway under the agent's principal, so
//! effective tool permissions, approvals, readiness and pauses apply as for any agent. Usage is
//! attributed to the run and its session.
//!
//! The turn starts once the scheduler recorded the handoff, so its inference is admitted at the
//! run revision the handoff saved. When the turn ends the pipeline reports it through
//! [`JobService::finish_inference`], always at the run's current revision. A run the scheduler already ended (cancelled, say) is left as it is.
use crate::background_turn::{JobTurn, TurnEnd, TurnHolds, TurnSource};
use crate::turn_engine::TurnEngine;
use devworks_core::context::{HostIngress, PrincipalKind};
use devworks_core::locks::LockExt;
use devworks_core::ports::IdKind;
use devworks_core::ports::storage::{
    ApplicationStore, ArtifactScope, Cancellation, OperationRecord, ReadOptions, StorageError,
    StoredSession, WriteOptions, read_snapshot, run_write,
};
use devworks_core::protocol::provider::TranscriptBody;
use devworks_core::protocol::{Counter, Id, OperationId, Revision};
use devworks_core::services::artifacts::{host::HostArtifactPublication, version_ref};
use devworks_core::services::diagnostics::DiagnosticService;
use devworks_core::services::jobs::JobService;
use devworks_core::services::jobs::runner::{
    InferenceJobs, InferenceOutcome, InferenceRefusal, InferenceStart, handed_off,
};
use devworks_core::services::sessions::MAX_HOST_NOTICE_BYTES;
use devworks_core::services::sessions::transcript::{BatchOutcome, SessionBatch, SessionWriter};
use devworks_core::services::sessions::turn;
use devworks_core::settings::catalog::AgentRole;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use tokio::task::JoinHandle;

/// The visible reason of a run handed over before the turn engine is ready.
const NOT_READY: &str = "Scheduled inference is starting: the agent turn engine is not ready yet. \
    Nothing was sent to a model.";
const NOTHING_SENT: &str = "Nothing was sent to a model.";
/// How long a finished turn waits for the scheduler to record its handoff before it leaves the
/// run to the scheduler's supervision of unsettled starts (and records a diagnostic).
const REPORT_BOUND: Duration = Duration::from_secs(300);
/// The longest wait between retries of a report the store refused.
const MAX_REPORT_BACKOFF: Duration = Duration::from_secs(30);

/// The engine's [`InferenceJobs`] port.
pub(crate) struct ScheduledInference {
    engine: OnceLock<Weak<TurnEngine>>,
    jobs: Arc<JobService>,
    diagnostics: Arc<DiagnosticService>,
    /// Live turns by run; each task removes its own entry (by its turn number) when it ends.
    turns: Arc<Mutex<HashMap<String, LiveTurn>>>,
    next_turn: AtomicU64,
    stopping: Arc<AtomicBool>,
}

struct LiveTurn {
    turn: u64,
    session: Id,
    cancel: Cancellation,
    /// Set by a requested cancellation (not by shutdown).
    requested: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl ScheduledInference {
    pub(crate) fn new(jobs: Arc<JobService>, diagnostics: Arc<DiagnosticService>) -> Self {
        Self {
            engine: OnceLock::new(),
            jobs,
            diagnostics,
            turns: Arc::new(Mutex::new(HashMap::new())),
            next_turn: AtomicU64::new(0),
            stopping: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(crate) fn bind(&self, engine: &Arc<TurnEngine>) {
        let _ = self.engine.set(Arc::downgrade(engine));
    }

    /// Pauses every live turn for shutdown: its run is recorded interrupted by the job service
    /// and resumes from its session at the next boot.
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        for turn in self.turns.locked().values() {
            turn.cancel.cancel();
        }
    }

    /// Waits for the live turns until `deadline`, then abandons the rest.
    pub(crate) async fn drain(&self, deadline: tokio::time::Instant) {
        let tasks: Vec<JoinHandle<()>> = self
            .turns
            .locked()
            .drain()
            .map(|(_, turn)| turn.task)
            .collect();
        for mut task in tasks {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if let crate::dispatch::Either::Left(()) =
                crate::dispatch::first(tokio::time::sleep(left), &mut task).await
            {
                task.abort();
            }
        }
    }

    fn engine(&self) -> Option<Arc<TurnEngine>> {
        self.engine.get().and_then(Weak::upgrade)
    }
}

impl InferenceJobs for ScheduledInference {
    /// Shutdown is no reason to refuse: the scheduler starts nothing once it is stopped, and a
    /// run begun meanwhile is taken without a turn (see [`Self::start`]).
    fn availability(&self) -> Result<(), String> {
        self.engine().map(|_| ()).ok_or_else(|| NOT_READY.into())
    }

    fn start(&self, run: &InferenceStart) -> Result<Option<Id>, InferenceRefusal> {
        let refuse = |reason: String| InferenceRefusal {
            dispatched: false,
            reason,
        };
        if self.stopping.load(Ordering::SeqCst) {
            // Shutdown began: take the run without starting its turn. Shutdown records it
            // interrupted, and the next boot resumes it like any paused turn (a refusal here
            // would end it Failed and lose the occurrence).
            return Ok(run.session_id.clone());
        }
        let engine = self.engine().ok_or_else(|| refuse(NOT_READY.into()))?;
        if let Some(turn) = self.turns.locked().get(run.run_id.as_str())
            && !turn.task.is_finished()
        {
            return Ok(Some(turn.session.clone()));
        }
        let handle = tokio::runtime::Handle::try_current().map_err(|_| {
            refuse(format!(
                "No runtime runs the scheduled agent. {NOTHING_SENT}"
            ))
        })?;
        let opened = open_session(&engine, run).map_err(|error| {
            refuse(format!(
                "The scheduled agent's session could not be opened ({error}). {NOTHING_SENT}"
            ))
        })?;
        let source = TurnSource::Job(JobTurn {
            run_id: run.run_id.clone(),
            session_id: opened.session.clone(),
            agent: run.agent.clone(),
            project: run.project_id.clone(),
            role: opened.role,
        });
        let cancel = Cancellation::new();
        let report = Reporter {
            store: engine.store().clone(),
            jobs: self.jobs.clone(),
            diagnostics: self.diagnostics.clone(),
            stopping: self.stopping.clone(),
            cancel: cancel.clone(),
            run: run.run_id.clone(),
            operation: opened.operation.clone(),
            attempt: opened.attempt,
            held: AtomicBool::new(run.hold.is_some()),
        };
        let ctx = run.ctx.clone().with_session(opened.session.clone());
        let requested = Arc::new(AtomicBool::new(false));
        let stopping = self.stopping.clone();
        let (stop, asked) = (cancel.clone(), requested.clone());
        let turn = self.next_turn.fetch_add(1, Ordering::SeqCst);
        let (turns, key) = (self.turns.clone(), run.run_id.as_str().to_owned());
        let task = handle.spawn(async move {
            let _own = OwnEntry { turns, key, turn };
            let operation = match report.handoff(&stop).await {
                Handoff::Recorded(operation) => *operation,
                Handoff::Stopped => {
                    if asked.load(Ordering::SeqCst) {
                        report.report(InferenceOutcome::Cancelled).await;
                    }
                    return;
                }
                Handoff::Ended => return,
                Handoff::Unreadable(why) => {
                    report
                        .report(InferenceOutcome::Failed(format!(
                            "The scheduled agent could not read its run's operation ({why}). \
                             {NOTHING_SENT}"
                        )))
                        .await;
                    return;
                }
            };
            let end = crate::background_turn::drive(
                &engine,
                &ctx,
                &source,
                &operation,
                report.attempt,
                &stop,
                None,
                Some(&report),
            )
            .await;
            let outcome = if asked.load(Ordering::SeqCst) {
                InferenceOutcome::Cancelled
            } else {
                match end {
                    TurnEnd::Completed(_) => InferenceOutcome::Succeeded,
                    // Shutdown paused the turn: the run resumes at the next boot.
                    _ if stopping.load(Ordering::SeqCst) => return,
                    TurnEnd::Unavailable { detail, sent: true } => InferenceOutcome::Failed(detail),
                    TurnEnd::Unavailable {
                        detail,
                        sent: false,
                    } => InferenceOutcome::Failed(format!("{detail} {NOTHING_SENT}")),
                    TurnEnd::Unknown(detail) => InferenceOutcome::Unknown(detail),
                    TurnEnd::Stopped => InferenceOutcome::Unknown(
                        "The scheduled agent stopped unexpectedly.".into(),
                    ),
                }
            };
            report.report(outcome).await;
        });
        let mut turns = self.turns.locked();
        // Checked under the lock `stop` takes, after the insert: either `stop` sees this turn,
        // or this sees that it stopped.
        if self.stopping.load(Ordering::SeqCst) {
            cancel.cancel();
        }
        if !task.is_finished() {
            turns.insert(
                run.run_id.as_str().to_owned(),
                LiveTurn {
                    turn,
                    session: opened.session.clone(),
                    cancel,
                    requested,
                    task,
                },
            );
        }
        Ok(Some(opened.session))
    }

    fn cancel(&self, run: &Id) -> Result<bool, String> {
        let turns = self.turns.locked();
        match turns.get(run.as_str()) {
            Some(turn) if !turn.task.is_finished() => {
                turn.requested.store(true, Ordering::SeqCst);
                turn.cancel.cancel();
                Ok(false)
            }
            _ => Ok(true),
        }
    }
}

/// Removes its turn's entry when the turn's task ends (or is aborted), unless a later turn of the
/// run replaced it.
struct OwnEntry {
    turns: Arc<Mutex<HashMap<String, LiveTurn>>>,
    key: String,
    turn: u64,
}
impl Drop for OwnEntry {
    fn drop(&mut self) {
        let mut turns = self.turns.locked();
        if turns
            .get(&self.key)
            .is_some_and(|live| live.turn == self.turn)
        {
            turns.remove(&self.key);
        }
    }
}

struct OpenedSession {
    session: Id,
    operation: OperationId,
    attempt: i64,
    role: AgentRole,
}

fn derived_id(prefix: &str, run: &Id) -> Id {
    Id::new(
        format!("{prefix}-{}", run.as_str())
            .chars()
            .take(128)
            .collect::<String>(),
    )
    .expect("run IDs are ID-safe")
}

/// The run's session, created on its first start; a resumed run reattaches the session it
/// recorded. Its first entry is a host notice with the saved prompt's text: the host reads the
/// prompt (a person's saved artifact, which the agent's own scope need not see) and publishes it
/// as the agent's copy in the session's scope, naming the saved version in its provenance.
fn open_session(engine: &TurnEngine, run: &InferenceStart) -> Result<OpenedSession, StorageError> {
    let store: &dyn ApplicationStore = engine.store().as_ref();
    let info = store.info();
    let session = run
        .session_id
        .clone()
        .unwrap_or_else(|| derived_id("job-session", &run.run_id));
    let host = HostIngress::new(store)
        .context(
            info.host_actor.clone(),
            PrincipalKind::Host,
            run.run_id.clone(),
            Id::new("scheduled-inference").expect("static host identity"),
            Counter::new(info.restore_epoch).map_err(|_| StorageError::ScopeDenied)?,
            Revision::new(1).expect("positive revision"),
        )
        .with_session(session.clone())
        .with_lineage(run.project_id.clone(), None, None);
    let exists = read_snapshot(store, &ReadOptions::default(), |read| {
        Ok(read.sessions().session(&session)?.is_some())
    })?;
    let staged = if exists {
        None
    } else {
        let (bytes, _) = engine
            .artifacts()
            .read_exact(store, &host, &run.prompt, MAX_HOST_NOTICE_BYTES)
            .map_err(|refusal| {
                StorageError::InvalidRecord(format!("the saved prompt is unreadable: {refusal:?}"))
            })?;
        std::str::from_utf8(&bytes)
            .map_err(|_| StorageError::InvalidRecord("the saved prompt is not text".into()))?;
        let staged = engine
            .artifacts()
            .stage_host_bytes(store, &bytes, prompt_provenance(&session, run))?
            .map_err(StorageError::InvalidRecord)?;
        Some(staged)
    };
    let (run_id, agent, project, artifacts, pending, provenance) = (
        run.run_id.clone(),
        run.agent.clone(),
        run.project_id.clone(),
        engine.artifacts().clone(),
        staged.clone(),
        prompt_provenance(&session, run),
    );
    let committed = run_write(store, WriteOptions::host_state(), move |tx| {
        let stored = tx
            .jobs()
            .job_run(&run_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let operation = stored.operation_id.ok_or(StorageError::ScopeDenied)?;
        let attempt = tx
            .operations()
            .operation(&operation)?
            .and_then(|record| record.latest_attempt().map(|attempt| attempt.attempt_no))
            .ok_or(StorageError::ScopeDenied)?;
        let binding = tx
            .authority()
            .principal(&agent)?
            .filter(|binding| {
                binding.active
                    && binding.kind == PrincipalKind::Agent
                    && binding.project_id == project
            })
            .ok_or(StorageError::ScopeDenied)?;
        let role = binding.role.unwrap_or(AgentRole::Scheduled);
        let opened = OpenedSession {
            session: session.clone(),
            operation,
            attempt,
            role,
        };
        if let Some(existing) = tx.sessions().session(&session)? {
            if existing.closed()
                || existing.agent_id != agent
                || existing.root_id.is_some()
                || existing.project_id != project
            {
                return Err(StorageError::ScopeDenied);
            }
            return Ok((opened, false));
        }
        let staged = pending.as_ref().ok_or(StorageError::ScopeDenied)?;
        let now = tx.now_ms();
        tx.sessions().insert_session(&StoredSession {
            id: session.clone(),
            conversation_id: derived_id("job-conversation", &run_id),
            agent_id: agent.clone(),
            project_id: project.clone(),
            root_id: None,
            title: "Scheduled job run".into(),
            context_epoch: 0,
            revision: 1,
            created_by: host.principal().clone(),
            created_at_ms: now,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })?;
        let version = artifacts.commit_host_bytes_in_scope(
            tx,
            staged,
            HostArtifactPublication {
                title: "Scheduled job prompt",
                media_type: "text/plain; charset=utf-8",
                provenance: provenance.clone(),
                scope: project
                    .clone()
                    .map_or(ArtifactScope::Workspace, ArtifactScope::Project),
                // The agent's own copy: a project artifact is visible to its owner.
                owner: agent.clone(),
            },
        )?;
        let batch = turn::batch_of(
            &session,
            tx.new_id(IdKind::TranscriptBatch),
            0,
            1,
            vec![TranscriptBody::HostNotice {
                source: run_id.clone(),
                artifact: version_ref(&version),
            }],
            || tx.new_id(IdKind::TranscriptEntry),
        );
        match SessionWriter::append_in(tx, &host, &SessionBatch::entries(batch))? {
            BatchOutcome::Accepted(_) => Ok((opened, true)),
            BatchOutcome::Replayed(_) => Err(StorageError::ScopeDenied),
            BatchOutcome::Refused(reason) => Err(StorageError::InvalidRecord(format!(
                "the prompt notice was refused: {reason:?}"
            ))),
        }
    });
    if let Some(staged) = &staged {
        engine
            .artifacts()
            .settle_host_bytes(store, staged, matches!(&committed, Ok((_, true))));
    }
    committed.map(|(opened, _)| opened)
}

fn prompt_provenance(session: &Id, run: &InferenceStart) -> serde_json::Value {
    serde_json::json!({"kind":"ScheduledJobPrompt","sessionId":session,"jobRunId":run.run_id,
        "prompt":run.prompt})
}

/// Reports a run's turn to the job service under the attempt the turn runs.
struct Reporter {
    store: Arc<dyn ApplicationStore>,
    jobs: Arc<JobService>,
    diagnostics: Arc<DiagnosticService>,
    stopping: Arc<AtomicBool>,
    cancel: Cancellation,
    run: Id,
    operation: OperationId,
    attempt: i64,
    /// Whether the run is recorded holding on one of its tool calls (or was resumed holding).
    held: AtomicBool,
}

enum Reported {
    Done,
    /// The scheduler has not recorded the handoff yet.
    NotHandedOff,
}

/// What the turn found before it began.
enum Handoff {
    /// The scheduler recorded the handoff: the run's operation, which the turn runs.
    Recorded(Box<OperationRecord>),
    /// The turn's cancellation was requested first.
    Stopped,
    /// The run is no longer this attempt's, or its handoff never came within [`REPORT_BOUND`].
    Ended,
    /// The operation could not be read.
    Unreadable(String),
}

impl Reporter {
    /// Waits for the scheduler to record the handoff before the turn sends anything. The
    /// handoff saves the run (advancing its revision), and inference admitted against the
    /// earlier revision would be fenced by it.
    async fn handoff(&self, stop: &Cancellation) -> Handoff {
        let deadline = tokio::time::Instant::now() + REPORT_BOUND;
        let mut wait = Duration::from_millis(10);
        loop {
            if stop.is_cancelled() {
                return Handoff::Stopped;
            }
            let (run, operation, attempt) =
                (self.run.clone(), self.operation.clone(), self.attempt);
            let read = crate::store::read(&self.store, move |read| {
                let owned = read.jobs().job_run(&run)?.is_some_and(|current| {
                    matches!(current.status.as_str(), "Running" | "Holding")
                        && current.operation_id.as_ref() == Some(&operation)
                });
                Ok((owned, read.operations().operation(&operation)?))
            })
            .await;
            match read {
                Ok((true, Some(record)))
                    if record
                        .latest_attempt()
                        .is_some_and(|latest| latest.attempt_no == attempt) =>
                {
                    if handed_off(&record) {
                        return Handoff::Recorded(Box::new(record));
                    }
                }
                Ok((_, None)) => return Handoff::Unreadable("it is missing".into()),
                Ok(_) => return Handoff::Ended,
                Err(error) => return Handoff::Unreadable(format!("{error}")),
            }
            if tokio::time::Instant::now() >= deadline {
                self.trace(
                    "The scheduler never recorded the handoff of a scheduled inference run; its \
                     turn did not start, and the run is left to the supervision of unsettled \
                     starts."
                        .into(),
                )
                .await;
                return Handoff::Ended;
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(Duration::from_millis(500));
        }
    }

    /// Reports `outcome` once the handoff is recorded. A store refusal is retried with backoff
    /// for as long as the runtime runs (shutdown records the run interrupted instead); a handoff
    /// still unrecorded after [`REPORT_BOUND`] is left to the scheduler's supervision of
    /// unsettled starts, with a diagnostic.
    async fn report(&self, outcome: InferenceOutcome) {
        let deadline = tokio::time::Instant::now() + REPORT_BOUND;
        let mut wait = Duration::from_millis(10);
        let mut traced = false;
        let resuming = matches!(outcome, InferenceOutcome::Resumed);
        let max_backoff = if resuming {
            Duration::from_millis(500)
        } else {
            MAX_REPORT_BACKOFF
        };
        loop {
            if resuming && self.cancel.is_cancelled() {
                return;
            }
            let (jobs, run, operation, attempt, recorded) = (
                self.jobs.clone(),
                self.run.clone(),
                self.operation.clone(),
                self.attempt,
                outcome.clone(),
            );
            let reported =
                crate::store::write(&self.store, WriteOptions::settlement(), move |tx| {
                    let Some(current) = tx.jobs().job_run(&run)? else {
                        return Ok(Reported::Done);
                    };
                    if !matches!(current.status.as_str(), "Running" | "Holding")
                        || current.operation_id.as_ref() != Some(&operation)
                    {
                        return Ok(Reported::Done);
                    }
                    let Some(record) = tx.operations().operation(&operation)? else {
                        return Ok(Reported::Done);
                    };
                    if record
                        .latest_attempt()
                        .is_none_or(|latest| latest.attempt_no != attempt)
                    {
                        // A later attempt owns the run now.
                        return Ok(Reported::Done);
                    }
                    if !handed_off(&record) {
                        return Ok(Reported::NotHandedOff);
                    }
                    match jobs.finish_inference(tx, &run, current.revision, &recorded) {
                        Ok(_) | Err(StorageError::LeaseLost { .. }) => Ok(Reported::Done),
                        Err(error) => Err(error),
                    }
                })
                .await;
            let late = tokio::time::Instant::now() >= deadline;
            match reported {
                Ok(Reported::Done) => return,
                Ok(Reported::NotHandedOff) if late => {
                    self.trace(unrecorded(
                        &outcome,
                        "the scheduler never recorded its handoff; the run is \
                        left to the supervision of unsettled starts",
                    ))
                    .await;
                    return;
                }
                Ok(Reported::NotHandedOff) => {}
                Err(_) if self.stopping.load(Ordering::SeqCst) => return,
                // A held run waits for capacity before it can send another provider request.
                Err(StorageError::Busy) if resuming => {}
                Err(error) => {
                    if late && !traced {
                        traced = true;
                        self.trace(unrecorded(
                            &outcome,
                            &format!("the store refuses it ({error}); retrying"),
                        ))
                        .await;
                    }
                }
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(max_backoff);
        }
    }

    /// A durable trace of a run the turn could not settle in time.
    async fn trace(&self, message: String) {
        use devworks_core::protocol::records::Severity;
        use devworks_core::services::diagnostics::LogEntry;
        let mut entry = LogEntry::new(
            "jobs.inference",
            "report-unrecorded",
            Severity::Error,
            message,
        );
        entry.target_kind = Some("job_run".into());
        entry.target_id = Some(self.run.clone());
        let diagnostics = self.diagnostics.clone();
        let _ = tokio::task::spawn_blocking(move || diagnostics.log(entry)).await;
    }
}

fn unrecorded(outcome: &InferenceOutcome, why: &str) -> String {
    format!("The outcome {outcome:?} of a scheduled inference run is not recorded: {why}.")
}

impl TurnHolds for Reporter {
    fn held(&self, reason: String) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if !self.held.swap(true, Ordering::SeqCst) {
                self.report(InferenceOutcome::Holding(reason)).await;
            }
        })
    }
    fn resumed(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            if self.held.swap(false, Ordering::SeqCst) {
                self.report(InferenceOutcome::Resumed).await;
            }
        })
    }
}
