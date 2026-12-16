use super::*;
use devworks_core::{
    protocol::Id,
    providers::{context::GenerationParameters, local::Profile},
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const WAIT: Duration = Duration::from_secs(10);

struct Gate {
    entered: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

type GateControl = (mpsc::Receiver<()>, mpsc::Sender<()>);

fn gate(slot: &Mutex<Option<Gate>>) -> GateControl {
    let (entered, entered_rx) = mpsc::channel();
    let (resume, resume_rx) = mpsc::channel();
    *slot.lock().unwrap() = Some(Gate {
        entered,
        resume: resume_rx,
    });
    (entered_rx, resume)
}

fn hold(slot: &Mutex<Option<Gate>>) {
    let gate = slot.lock().unwrap().take();
    if let Some(gate) = gate {
        gate.entered.send(()).unwrap();
        gate.resume.recv_timeout(WAIT).unwrap();
    }
}

#[derive(Default)]
struct Fixture {
    log: Mutex<Vec<String>>,
    cold: Mutex<Option<Gate>>,
    synchronizing: Mutex<Option<Gate>>,
    dropping: Mutex<Option<Gate>>,
    device: Option<&'static str>,
    publication: AtomicU64,
    unreadable: AtomicBool,
    fail_sync: AtomicBool,
}

impl Fixture {
    fn note(&self, action: &str, snapshot: &str) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{action} {snapshot}"));
    }
}

#[derive(Clone)]
struct Script(Arc<Fixture>);

impl Drop for Script {
    fn drop(&mut self) {
        if self.0.device.is_some() {
            self.0.note("release", "runtime");
        }
    }
}

impl Runtime for Script {
    fn device_key(&self) -> Option<&'static str> {
        self.0.device
    }

    fn profile(&self, _: &Id) -> Result<Profile, StorageError> {
        unreachable!("these tests enter after catalog qualification")
    }

    fn publication(&self, _: &str) -> Result<u64, local::Fault> {
        Ok(self.0.publication.load(Ordering::SeqCst))
    }

    fn load(&self, snapshot: &str, _: &Cancellation) -> Result<LoadedSnapshot, local::Fault> {
        self.0.note("load", snapshot);
        hold(&self.0.cold);
        Ok(LoadedSnapshot {
            publication: self.publication(snapshot)?,
            model: Box::new(Model {
                script: self.0.clone(),
                snapshot: snapshot.into(),
            }),
        })
    }
}

struct Model {
    script: Arc<Fixture>,
    snapshot: String,
}

impl Drop for Model {
    fn drop(&mut self) {
        self.script.note("drop", &self.snapshot);
        hold(&self.script.dropping);
    }
}

impl local::Loaded for Model {
    fn generate(
        &self,
        _: &local::Request,
        _: &Cancellation,
        emit: &mut dyn FnMut(Delta),
    ) -> Result<local::Output, local::Fault> {
        self.script.note("generate", &self.snapshot);
        emit(Delta::Reasoning("thinking".into()));
        if self.script.unreadable.swap(false, Ordering::SeqCst) {
            return Err(local::Fault {
                code: "LocalSnapshotUnreadable",
                detail: "fixture read failure".into(),
            });
        }
        Ok(local::Output {
            finish: Finish::Stop,
            tools: vec![],
            reasoning: None,
            usage: Usage::default(),
        })
    }

    fn synchronize(&self) -> Result<(), local::Fault> {
        self.script.note("synchronize", &self.snapshot);
        hold(&self.script.synchronizing);
        if self.script.fail_sync.load(Ordering::SeqCst) {
            return Err(local::Fault {
                code: "LocalSynchronizationFailed",
                detail: "fixture device synchronization failed".into(),
            });
        }
        Ok(())
    }
}

struct Run {
    cancellation: Cancellation,
    events: mpsc::Receiver<InferenceFrame>,
    completion: mpsc::Receiver<Result<CloseReport, WorkerFailure>>,
    _registration: Option<CancellationRegistration>,
}

impl Run {
    // The real source drains frames before awaiting the independent completion.
    fn outcome(&self) -> AttemptEnd {
        while self.events.recv_timeout(WAIT).is_ok() {}
        self.completion.recv_timeout(WAIT).unwrap().unwrap().outcome
    }
}

fn enqueue(worker: &Worker, id: &str, snapshot: &str, gate: SendGate) -> Run {
    let (sender, events) = mpsc::sync_channel(MAX_EVENTS);
    let (complete, completion) = mpsc::channel();
    let space = Wake::new();
    let cancellation = Cancellation::new();
    cancellation.wake_on_cancel(&space);
    let registration = worker
        .submit(Job {
            attempt_id: id.into(),
            snapshot: snapshot.into(),
            adapter: None,
            adapter_slot_generation: None,
            upstream: snapshot.into(),
            request: Arc::new(local::Request {
                messages: vec![],
                tools: vec![],
                parameters: GenerationParameters::default(),
                effort: None,
                max_new_tokens: 8,
                schema: None,
                deadline_ms: 10_000,
            }),
            gate,
            cancellation: cancellation.clone(),
            deadline: Instant::now() + WAIT,
            events: Events {
                sender,
                space,
                full: None,
            },
            complete,
            result: Default::default(),
            _slot: worker.reserve().unwrap(),
        })
        .unwrap();
    Run {
        cancellation,
        events,
        completion,
        _registration: registration,
    }
}

#[test]
fn cold_load_bounds_waiting_and_cancel_removes_a_job_before_native_work_closes() {
    let fixture = Arc::new(Fixture::default());
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    let (entered, release) = gate(&fixture.cold);
    let first = enqueue(&worker, "first", "a", Box::new(|_| Ok(())));
    entered.recv_timeout(WAIT).unwrap();
    let cancelled = enqueue(
        &worker,
        "cancelled",
        "a",
        Box::new(|_| panic!("cancelled gate ran")),
    );
    let same = enqueue(&worker, "same", "a", Box::new(|_| Ok(())));
    assert!(matches!(worker.reserve(), Err(AdmissionRefusal::QueueFull)));
    cancelled.cancellation.cancel();
    assert_eq!(cancelled.outcome(), AttemptEnd::Cancelled);
    assert!(first.completion.try_recv().is_err());

    let next = enqueue(&worker, "next", "b", Box::new(|_| Ok(())));
    assert_eq!(&*fixture.log.lock().unwrap(), &["load a"]);
    release.send(()).unwrap();
    for run in [first, same, next] {
        assert_eq!(run.outcome(), AttemptEnd::Completed);
    }
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &[
            "load a",
            "generate a",
            "synchronize a",
            "generate a",
            "synchronize a",
            "drop a",
            "load b",
            "generate b",
            "synchronize b"
        ],
    );
}

#[test]
fn cancelled_running_work_keeps_ownership_through_sync_before_switching() {
    let fixture = Arc::new(Fixture::default());
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    let (entered, release) = gate(&fixture.synchronizing);
    let first = enqueue(&worker, "first", "a", Box::new(|_| Ok(())));
    entered.recv_timeout(WAIT).unwrap();
    first.cancellation.cancel();
    let next = enqueue(&worker, "next", "b", Box::new(|_| Ok(())));
    assert!(first.completion.try_recv().is_err());
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &["load a", "generate a", "synchronize a"]
    );
    release.send(()).unwrap();
    assert_eq!(first.outcome(), AttemptEnd::Cancelled);
    assert_eq!(next.outcome(), AttemptEnd::Completed);
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &[
            "load a",
            "generate a",
            "synchronize a",
            "drop a",
            "load b",
            "generate b",
            "synchronize b"
        ],
    );
}

#[test]
fn cancelled_cold_load_fences_its_allocation_before_the_next_load() {
    let fixture = Arc::new(Fixture::default());
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    let (loading, release_load) = gate(&fixture.cold);
    let (syncing, release_sync) = gate(&fixture.synchronizing);
    let first = enqueue(
        &worker,
        "first",
        "a",
        Box::new(|_| panic!("cancelled load dispatched")),
    );
    loading.recv_timeout(WAIT).unwrap();
    first.cancellation.cancel();
    let next = enqueue(&worker, "next", "b", Box::new(|_| Ok(())));
    release_load.send(()).unwrap();
    syncing.recv_timeout(WAIT).unwrap();
    assert!(first.completion.try_recv().is_err());
    assert_eq!(&*fixture.log.lock().unwrap(), &["load a", "synchronize a"]);
    release_sync.send(()).unwrap();
    assert_eq!(first.outcome(), AttemptEnd::Cancelled);
    assert_eq!(next.outcome(), AttemptEnd::Completed);
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &[
            "load a",
            "synchronize a",
            "drop a",
            "load b",
            "generate b",
            "synchronize b",
        ]
    );
}

#[test]
fn sync_failure_quarantines_the_resident_and_refuses_later_work() {
    let fixture = Arc::new(Fixture::default());
    fixture.fail_sync.store(true, Ordering::SeqCst);
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    let (entered, release) = gate(&fixture.synchronizing);
    let active = enqueue(&worker, "active", "a", Box::new(|_| Ok(())));
    entered.recv_timeout(WAIT).unwrap();
    let queued = enqueue(
        &worker,
        "queued",
        "b",
        Box::new(|_| panic!("quarantined gate ran")),
    );
    release.send(()).unwrap();
    assert!(active.completion.recv_timeout(WAIT).unwrap().is_err());
    assert_eq!(queued.outcome(), AttemptEnd::Failed);
    assert!(matches!(
        worker.reserve(),
        Err(AdmissionRefusal::Quarantined)
    ));
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &["load a", "generate a", "synchronize a"]
    );
}

#[test]
fn warm_dispatch_rechecks_its_gate_and_the_exact_snapshot_publication() {
    let fixture = Arc::new(Fixture::default());
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    assert_eq!(
        enqueue(&worker, "first", "a", Box::new(|_| Ok(()))).outcome(),
        AttemptEnd::Completed,
    );
    assert_eq!(
        enqueue(
            &worker,
            "refused",
            "a",
            Box::new(|_| Err(StorageError::ScopeDenied))
        )
        .outcome(),
        AttemptEnd::Failed,
    );
    let changed = fixture.clone();
    assert_eq!(
        enqueue(
            &worker,
            "replaced",
            "a",
            Box::new(move |loaded| {
                let current = changed.publication.fetch_add(1, Ordering::SeqCst) + 1;
                assert_ne!(current, loaded);
                Err(StorageError::ScopeDenied)
            })
        )
        .outcome(),
        AttemptEnd::Failed,
    );
    fixture.unreadable.store(true, Ordering::SeqCst);
    assert_eq!(
        enqueue(&worker, "unreadable", "a", Box::new(|_| Ok(()))).outcome(),
        AttemptEnd::Failed,
    );
    fixture.publication.fetch_add(1, Ordering::SeqCst);
    assert_eq!(
        enqueue(&worker, "repaired", "a", Box::new(|_| Ok(()))).outcome(),
        AttemptEnd::Completed,
    );
    assert_eq!(
        &*fixture.log.lock().unwrap(),
        &[
            "load a",
            "generate a",
            "synchronize a",
            "drop a",
            "load a",
            "generate a",
            "synchronize a",
            "drop a",
            "load a",
            "generate a",
            "synchronize a"
        ],
    );
}

#[test]
fn stop_wakes_a_full_frame_channel_without_a_reader_or_receiver_drop() {
    let (sender, receiver) = mpsc::sync_channel(1);
    sender
        .send(InferenceFrame::Output(DecodedFrame::Heartbeat))
        .unwrap();
    let cancellation = Cancellation::new();
    let space = Wake::new();
    cancellation.wake_on_cancel(&space);
    let (full, observed_full) = mpsc::channel();
    let (finished, observed_finished) = mpsc::channel();
    let token = cancellation.clone();
    let thread = thread::spawn(move || {
        Events {
            sender,
            space,
            full: Some(full),
        }
        .send(&token, Instant::now() + WAIT, DecodedFrame::Heartbeat);
        finished.send(()).unwrap();
    });
    observed_full.recv_timeout(WAIT).unwrap();
    cancellation.cancel();
    observed_finished.recv_timeout(WAIT / 2).unwrap();
    thread.join().unwrap();
    assert!(matches!(
        receiver.try_recv(),
        Ok(InferenceFrame::Output(DecodedFrame::Heartbeat))
    ));
    assert!(matches!(
        receiver.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn another_process_local_worker_cannot_claim_a_device_until_its_lease_drops() {
    let first = DeviceLease::acquire("fixture shared device").unwrap();
    assert!(DeviceLease::acquire("fixture shared device").is_err());
    assert!(DeviceLease::acquire("fixture shared device").is_err());
    drop(first);
    let _next = DeviceLease::acquire("fixture shared device").unwrap();
}

#[tokio::test]
async fn exit_acknowledgement_waits_for_resident_drop_and_device_release_within_the_deadline() {
    const DEVICE: &str = "fixture bounded shutdown device";
    let fixture = Arc::new(Fixture {
        device: Some(DEVICE),
        ..Default::default()
    });
    let worker = Worker::new(Arc::new(Script(fixture.clone())));
    assert_eq!(
        enqueue(&worker, "first", "a", Box::new(|_| Ok(()))).outcome(),
        AttemptEnd::Completed,
    );
    let (dropping, release_drop) = gate(&fixture.dropping);
    let exit = worker.stop();
    dropping.recv_timeout(WAIT).unwrap();
    assert!(DeviceLease::acquire(DEVICE).is_err());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(10);
    assert!(!closed_by(exit.clone(), deadline).await);

    release_drop.send(()).unwrap();
    assert!(closed_by(exit, tokio::time::Instant::now() + WAIT).await);
    assert_eq!(
        fixture.log.lock().unwrap().last().unwrap(),
        "release runtime"
    );
    assert!(DeviceLease::acquire(DEVICE).is_ok());
}
