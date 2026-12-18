//! Shared fixtures: the real SQLite adapter in a temporary data root, a controllable wall clock,
//! deterministic identifiers, scripted handlers and executors. No inference, network or sleeps
//! used as synchronization.
#![allow(dead_code, clippy::result_large_err)]
use devworks_adapters::storage::sqlite::{
    DATABASE_FILE, LOCK_FILE, SqliteConfig, SqliteStore, WorkProbe, seed_migrated_store,
};
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::storage::*;
use devworks_core::ports::{
    AuthorityDenial, AuthorityPort, AuthorityRequest, Authorization, Clock, IdKind, IdSource,
    ManualMonotonicClock, MonotonicClock,
};
use devworks_core::protocol::{ActorId, Counter, EventId, Id, OperationId, Revision};
use devworks_core::registry::AuthorityClass;
use devworks_engine::{
    Consumer, Delivery, DeliveryHandler, Dispatcher, DispatcherConfig, EffectExecutor,
    EffectFuture, EffectResult, Outcome, RetryPolicy,
};
use devworks_test_support::{TempRoot, seed};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[path = "native_runtime_case.rs"]
mod case_budget;
#[path = "help_startup.rs"]
mod help_startup;

/// Suppresses unrelated background Help publication in sync-sensitive runtime fixtures.
pub struct UnusedHelpGeneration;
impl devworks_core::ports::CommandHandler for UnusedHelpGeneration {
    fn decide(
        &self,
        _: &devworks_core::context::InvocationContext,
        _: &devworks_core::gateway::AdmittedCommand,
        _: &mut dyn WriteTransaction,
    ) -> Result<devworks_core::ports::Decided, devworks_core::ports::HandlerFailure> {
        Err(StorageError::ScopeDenied.into())
    }
}

/// Acquire first in a heavy case so its owned permit drops after every app/runtime and on panic.
/// Multiple apps, commands and tasks within the case retain their original concurrency.
#[must_use = "hold the case permit until runtime cleanup has finished"]
pub fn native_runtime_case() -> impl Drop {
    case_budget::acquire()
}

/// A large indexing fixture owns the complete case budget; internal parser/runtime work
/// remains concurrent and every original watchdog still starts after case admission.
#[must_use = "hold the case permit until runtime cleanup has finished"]
pub fn exclusive_native_runtime_case() -> impl Drop {
    case_budget::acquire_exclusive()
}

/// Failure-only metadata snapshot; no source/document bodies are read or printed.
pub fn help_startup_diagnostics<'a>(
    store: &'a dyn ApplicationStore,
    dispatcher: &'a Dispatcher,
) -> impl Drop + 'a {
    help_startup::watch(store, dispatcher)
}

pub use devworks_test_support::{T0, TestClock, TestIds};

pub struct SimulatedClock {
    pub wall: Arc<TestClock>,
    pub monotonic: ManualMonotonicClock,
}
impl SimulatedClock {
    pub fn over(wall: Arc<TestClock>) -> Self {
        Self {
            wall,
            monotonic: ManualMonotonicClock::default(),
        }
    }
}
impl Clock for SimulatedClock {
    fn now_ms(&self) -> Counter {
        self.wall.now_ms()
    }
}
impl MonotonicClock for SimulatedClock {
    fn monotonic_now(&self) -> std::time::Instant {
        self.monotonic.monotonic_now()
    }
}

/// A temporary data root reopened across simulated process restarts.
pub struct Harness {
    pub root: PathBuf,
    /// Removes the root when the harness drops.
    _root: TempRoot,
    pub clock: Arc<TestClock>,
    pub ids: Arc<TestIds>,
    /// Read connections of every store opened (0: the adapter's default).
    pub readers: AtomicUsize,
}
impl Harness {
    pub fn new() -> Self {
        // Cargo's per-target scratch directory, not the system temp directory: on GitHub's
        // Windows runners %TEMP% is on the C: OS disk, whose flush latency stalls the hundreds of
        // durable commits of native Help startup past the `within` guard.
        Self::under(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")))
    }
    pub fn under(base: &std::path::Path) -> Self {
        let guard = TempRoot::under(base, "devworks-engine-test");
        Self {
            root: guard.path().to_path_buf(),
            _root: guard,
            clock: Arc::new(TestClock::new(T0)),
            ids: Arc::new(TestIds::new()),
            readers: AtomicUsize::new(0),
        }
    }
    /// Opens (or reopens, as a new boot) the store.
    pub fn open(&self) -> Arc<dyn ApplicationStore> {
        Arc::new(self.open_sqlite())
    }
    pub fn open_sqlite(&self) -> SqliteStore {
        self.open_sqlite_with(None)
    }
    /// Opens the store with a probe that counts the SQLite work of every read and write.
    pub fn open_counted(&self) -> CountingStore {
        let probe = Arc::new(WorkProbe::default());
        CountingStore {
            store: Arc::new(self.open_sqlite_with(Some(probe.clone()))),
            probe,
        }
    }
    /// Waits until no store owns the data root. An app dropped without shutdown (a simulated
    /// crash) can leave a detached thread, such as the browser egress proxy, to drop the last
    /// store handle; that drop stops the writer, whose closing checkpoint flushes to disk, while
    /// the test would already reopen. A real crash ends the process, so nothing waits there.
    pub fn wait_released(&self) {
        let lock = std::fs::File::open(self.root.join(LOCK_FILE)).expect("data-root lock file");
        let deadline = std::time::Instant::now() + HANG_BUDGET;
        loop {
            match lock.try_lock_shared() {
                Ok(()) => return lock.unlock().expect("release probe lock"),
                Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => panic!("data root not released within 30 s: {e:?}"),
            }
        }
    }
    fn open_sqlite_with(&self, probe: Option<Arc<WorkProbe>>) -> SqliteStore {
        let mut config = SqliteConfig::new(
            self.root.clone(),
            self.clock.clone(),
            self.ids.clone(),
            ActorId(Id::new("host").unwrap()),
        );
        config.relax_durability_for_tests();
        // An empty root gets a migrated copy with the identity, ledger time and build a fresh
        // bootstrap would write, instead of re-running every migration in every test.
        if !self.root.join(DATABASE_FILE).exists() {
            seed_migrated_store(
                &self.root,
                self.ids.next_id(IdKind::Store).as_str(),
                self.now(),
                &config.app_build,
            );
        }
        let readers = self.readers.load(Ordering::SeqCst);
        if readers > 0 {
            config.read_connections = readers;
        }
        config.work_probe = probe;
        SqliteStore::open(config).expect("open store")
    }
    pub fn now(&self) -> i64 {
        self.clock.0.load(Ordering::SeqCst)
    }
    pub fn advance(&self, ms: i64) {
        self.clock.0.fetch_add(ms, Ordering::SeqCst);
    }
    pub fn clock(&self) -> Arc<dyn Clock> {
        self.clock.clone()
    }
    /// The artifact service over `ports` and `store` for a fixture that drives it directly
    /// (seeding, reading) before or beside boot. The booted runtime builds its own from the same
    /// ports through the one engine builder (`CoreServices`); read that from the `Runtime`.
    pub fn artifact_service(
        &self,
        store: &Arc<dyn devworks_core::ports::storage::ApplicationStore>,
        ports: &devworks_engine::ArtifactComposition,
    ) -> Arc<devworks_core::services::artifacts::ArtifactService> {
        let ids: Arc<dyn devworks_core::ports::IdSource> = self.ids.clone();
        devworks_engine::CoreServices::for_fixture(store, &self.clock(), &ids, ports).artifacts
    }
}

/// The SQLite store with a probe that counts its work: read snapshots, SQLite virtual-machine
/// steps on the read and on the write connections, and database pages the reads fetched.
pub struct CountingStore {
    pub store: Arc<dyn ApplicationStore>,
    pub probe: Arc<WorkProbe>,
}
/// Store work one request performed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreWork {
    pub snapshots: u64,
    pub read_steps: u64,
    pub write_steps: u64,
    pub read_pages: u64,
}
impl CountingStore {
    /// The store work `request` performs on this thread: its read snapshots, steps and pages, and
    /// every write the store's writer runs meanwhile.
    pub fn count<T>(&self, request: impl FnOnce() -> T) -> (T, StoreWork) {
        let p = &self.probe;
        let (snapshots, read, write, pages) = (
            p.snapshots(),
            p.read_steps(),
            p.write_steps(),
            p.read_pages(),
        );
        // A background reader the runtime's bounded shutdown abandoned can still be stepping on
        // this store; only the reads this thread makes for the request are its work.
        p.attribute_reads(true);
        let value = request();
        p.attribute_reads(false);
        (
            value,
            StoreWork {
                snapshots: p.snapshots() - snapshots,
                read_steps: p.read_steps() - read,
                write_steps: p.write_steps() - write,
                read_pages: p.read_pages() - pages,
            },
        )
    }
}

/// Asserts that the store work of one request did not grow when unrelated history grew: no
/// more read snapshots, and at most 2% more SQLite steps on either connection. The allowance
/// covers B-tree bookkeeping a larger table can add to the same insert or seek; work that
/// visits history grows with it, far past 2%. Pages read are reported but not compared here:
/// an indexed seek fetches one more page once its B-tree gains a level.
pub fn assert_no_growth(path: &str, small: StoreWork, large: StoreWork) {
    eprintln!("{path}: before {small:?}, after tenfold history {large:?}");
    let within = |small: u64, large: u64| large <= small + small / 50;
    assert!(
        large.snapshots <= small.snapshots
            && within(small.read_steps, large.read_steps)
            && within(small.write_steps, large.write_steps),
        "{path}: store work grew with unrelated history: {small:?} -> {large:?}"
    );
}

const HANG_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

thread_local! {
    /// Time this thread has spent in [`DurableWork`] phases: finished total, and the start of
    /// the running phase.
    static DURABLE_WORK: std::cell::Cell<(std::time::Duration, Option<std::time::Instant>)> =
        const { std::cell::Cell::new((std::time::Duration::ZERO, None)) };
}
fn durable_work_elapsed() -> std::time::Duration {
    DURABLE_WORK.with(|cell| {
        let (finished, running) = cell.get();
        finished + running.map_or(std::time::Duration::ZERO, |since| since.elapsed())
    })
}

/// Failure-only guard for a test body whose regression mode is a hang (it awaits a signal that
/// only arrives if the code under test works). It never orders anything: a passing run finishes
/// long before it, and on expiry it fails the test instead of leaving it hung. Time the body
/// spends in a [`DurableWork`] phase is not counted: that phase has its own stall guard.
pub async fn within<F: std::future::Future>(what: &str, body: F) -> F::Output {
    let started = std::time::Instant::now();
    let excused = durable_work_elapsed();
    let mut body = std::pin::pin!(body);
    loop {
        let budget = HANG_BUDGET + (durable_work_elapsed() - excused);
        let left = budget.saturating_sub(started.elapsed());
        if left.is_zero() {
            panic!("{what}: did not finish within 30 s; the awaited signal never arrived");
        }
        if let Ok(output) = tokio::time::timeout(left, body.as_mut()).await {
            return output;
        }
    }
}

/// Guards a wait on startup work whose length is a count of durable commits, such as native Help
/// generation (about 650 SQLite commits and 550 artifact flushes). On macOS each of those is an
/// `F_FULLFSYNC`, about 4 ms on an idle Apple SSD and slower for every other process flushing the
/// same drive, so no fixed bound fits. While the phase lives, [`within`] does not count its time;
/// instead [`DurableWork::check`] fails the test once `progress` (for example
/// [`TestIds::issued`]) stops advancing for 30 s.
pub struct DurableWork<F: FnMut() -> u64> {
    what: &'static str,
    progress: F,
    seen: u64,
    progressed: std::time::Instant,
    stall: std::time::Duration,
}
impl<F: FnMut() -> u64> DurableWork<F> {
    pub fn start(what: &'static str, progress: F) -> Self {
        Self::start_with(what, HANG_BUDGET, progress)
    }
    /// [`Self::start`] failing after `stall` without progress instead of 30 s.
    pub fn start_with(what: &'static str, stall: std::time::Duration, mut progress: F) -> Self {
        DURABLE_WORK.with(|cell| {
            let (finished, running) = cell.get();
            assert!(running.is_none(), "{what}: durable-work phases do not nest");
            cell.set((finished, Some(std::time::Instant::now())));
        });
        Self {
            what,
            seen: progress(),
            progress,
            progressed: std::time::Instant::now(),
            stall,
        }
    }
    /// Call on every poll of the wait.
    pub fn check(&mut self) {
        let now = (self.progress)();
        if now != self.seen {
            self.seen = now;
            self.progressed = std::time::Instant::now();
        } else if self.progressed.elapsed() >= self.stall {
            panic!(
                "{}: no progress for {:?}; the awaited startup work stalled",
                self.what, self.stall
            );
        }
    }
}
impl<F: FnMut() -> u64> Drop for DurableWork<F> {
    fn drop(&mut self) {
        DURABLE_WORK.with(|cell| {
            let (finished, running) = cell.get();
            cell.set((
                finished + running.map_or(std::time::Duration::ZERO, |since| since.elapsed()),
                None,
            ));
        });
    }
}

/// Awaits `body`, a wait on durable startup or generation work (such as native Help
/// generation), as one [`DurableWork`] phase: it fails once `progress` (for example
/// [`TestIds::issued`]) stops advancing for 30 s, however long a progressing run takes. The
/// body is polled throughout and checked every 250 ms, so a body that never returns still fails.
pub async fn durable<P: FnMut() -> u64, F: std::future::Future>(
    what: &'static str,
    progress: P,
    body: F,
) -> F::Output {
    durable_for(what, HANG_BUDGET, progress, body).await
}
/// [`durable`] failing after `stall` without progress instead of 30 s.
pub async fn durable_for<P: FnMut() -> u64, F: std::future::Future>(
    what: &'static str,
    stall: std::time::Duration,
    progress: P,
    body: F,
) -> F::Output {
    let mut phase = DurableWork::start_with(what, stall, progress);
    let mut body = std::pin::pin!(body);
    loop {
        if let Ok(output) =
            tokio::time::timeout(std::time::Duration::from_millis(250), body.as_mut()).await
        {
            return output;
        }
        phase.check();
    }
}

/// A current-thread runtime with timers.
pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
}

pub fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}

pub fn write<T: Send + 'static>(
    s: &dyn ApplicationStore,
    f: impl FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
) -> Result<T, StorageError> {
    run_write(s, WriteOptions::fixture(), f)
}
pub fn read<T>(
    s: &dyn ApplicationStore,
    f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>,
) -> T {
    read_snapshot(s, &ReadOptions::default(), f).expect("read")
}

pub fn event(tx: &mut dyn WriteTransaction, kind: &str) -> Result<EventId, StorageError> {
    let e = EventId(tx.new_id(IdKind::Event));
    let actor = tx.store().host_actor.clone();
    tx.history().append(NewEvent {
        id: e.clone(),
        actor,
        project_id: None,
        root_id: None,
        operation_id: None,
        aggregate_kind: "fixture".into(),
        aggregate_id: "a".into(),
        aggregate_revision: 1,
        kind: kind.into(),
        payload: json!({}),
    })?;
    Ok(e)
}
pub fn intent(tx: &mut dyn WriteTransaction) -> Result<OperationId, StorageError> {
    let op = OperationId(tx.new_id(IdKind::Operation));
    tx.operations().record_intent(NewOperation {
        id: op.clone(),
        root_id: None,
        assignment_id: None,
        capability: "fixture.effect".into(),
        schema_version: 1,
        args_digest: "digest".into(),
        payload: json!({}),
    })?;
    Ok(op)
}
pub fn enqueue_tx(
    tx: &mut dyn WriteTransaction,
    consumer: &str,
    partition: Option<&str>,
    operation: Option<OperationId>,
    payload: serde_json::Value,
) -> Result<QueueEntry, StorageError> {
    let event_id = event(tx, "Changed")?;
    let entry = tx.new_id(IdKind::QueueEntry);
    tx.queue().enqueue(NewQueueEntry {
        id: entry,
        consumer: consumer.into(),
        event_id,
        root_id: None,
        operation_id: operation,
        partition: partition.map(str::to_owned),
        priority: 0,
        ready_at_ms: 0,
        payload,
    })
}
pub fn enqueue(
    s: &dyn ApplicationStore,
    consumer: &str,
    partition: Option<&str>,
    payload: serde_json::Value,
) -> QueueEntry {
    let (c, p) = (consumer.to_owned(), partition.map(str::to_owned));
    write(s, move |tx| enqueue_tx(tx, &c, p.as_deref(), None, payload)).unwrap()
}
pub fn entry(s: &dyn ApplicationStore, e: &Id) -> QueueEntry {
    read(s, |r| r.queue().entry(e)).expect("entry")
}

/// A database handler that records each delivery and follows a script.
pub type Script = dyn Fn(&Delivery, usize) -> Outcome + Send + Sync;
pub struct Recorder {
    pub seen: Mutex<Vec<(String, Option<String>, i64)>>,
    pub calls: AtomicUsize,
    pub script: Box<Script>,
}
impl Recorder {
    pub fn new(script: impl Fn(&Delivery, usize) -> Outcome + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            seen: Mutex::new(Vec::new()),
            calls: AtomicUsize::new(0),
            script: Box::new(script),
        })
    }
    pub fn ok() -> Arc<Self> {
        Self::new(|_, _| Outcome::Completed)
    }
    pub fn seen(&self) -> Vec<(String, Option<String>, i64)> {
        self.seen.lock().unwrap().clone()
    }
}
impl DeliveryHandler for Recorder {
    fn apply(&self, _: &mut dyn WriteTransaction, d: &Delivery) -> Result<Outcome, StorageError> {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        let outcome = (self.script)(d, n);
        if outcome == Outcome::Completed {
            self.seen.lock().unwrap().push((
                d.entry.consumer.clone(),
                d.entry.partition.clone(),
                d.entry.event_sequence,
            ));
        }
        Ok(outcome)
    }
}

pub fn consumer(name: &str, handler: Arc<dyn DeliveryHandler>) -> Consumer {
    Consumer {
        name: name.into(),
        handler,
        effect: None,
        async_handler: None,
        eligibility: None,
        stop_grace_ms: 5_000,
        retry: RetryPolicy {
            base_delay_ms: 100,
            max_delay_ms: 10_000,
            max_attempts: 3,
        },
        max_in_flight: None,
    }
}

pub fn dispatcher(
    h: &Harness,
    store: Arc<dyn ApplicationStore>,
    consumers: Vec<Consumer>,
) -> Dispatcher {
    dispatcher_with(h, store, consumers, |_| {})
}
pub fn dispatcher_with(
    h: &Harness,
    store: Arc<dyn ApplicationStore>,
    consumers: Vec<Consumer>,
    tune: impl FnOnce(&mut DispatcherConfig),
) -> Dispatcher {
    let mut cfg = DispatcherConfig::new(id("dispatcher-1"));
    tune(&mut cfg);
    Dispatcher::new(store, h.clock(), consumers, cfg).unwrap()
}

/// An external effect fixture: counts executions/observations, can be gated by the test, and
/// returns scripted results. Clones share state.
#[derive(Clone)]
pub struct Effects(Arc<EffectState>);
pub struct EffectState {
    pub executed: AtomicUsize,
    /// Notified (with a stored permit) each time an effect starts executing.
    pub started: tokio::sync::Notify,
    pub observed: AtomicUsize,
    pub running: AtomicUsize,
    pub max_running: AtomicUsize,
    pub gate: Mutex<Option<tokio::sync::watch::Receiver<bool>>>,
    pub result: Mutex<EffectResult>,
    pub observation: Mutex<EffectResult>,
    /// The `last_claim` flag of each execution, in order.
    pub last_claims: Mutex<Vec<bool>>,
}
impl std::ops::Deref for Effects {
    type Target = EffectState;
    fn deref(&self) -> &EffectState {
        &self.0
    }
}
impl Effects {
    pub fn new(result: EffectResult) -> Self {
        Self(Arc::new(EffectState {
            executed: AtomicUsize::new(0),
            started: tokio::sync::Notify::new(),
            observed: AtomicUsize::new(0),
            running: AtomicUsize::new(0),
            max_running: AtomicUsize::new(0),
            gate: Mutex::new(None),
            result: Mutex::new(result),
            observation: Mutex::new(EffectResult::Unknown("not observable".into())),
            last_claims: Mutex::new(Vec::new()),
        }))
    }
    /// Effects then wait until the returned sender sends `true`.
    pub fn gated(&self) -> tokio::sync::watch::Sender<bool> {
        let (tx, rx) = tokio::sync::watch::channel(false);
        *self.gate.lock().unwrap() = Some(rx);
        tx
    }
    pub fn executor(&self) -> Arc<dyn EffectExecutor> {
        Arc::new(self.clone())
    }
    pub fn executed(&self) -> usize {
        self.executed.load(Ordering::SeqCst)
    }
}
impl EffectExecutor for Effects {
    fn execute(&self, _: OperationRecord) -> EffectFuture {
        let me = self.clone();
        Box::pin(async move {
            me.executed.fetch_add(1, Ordering::SeqCst);
            me.started.notify_one();
            let now = me.running.fetch_add(1, Ordering::SeqCst) + 1;
            me.max_running.fetch_max(now, Ordering::SeqCst);
            let gate = me.gate.lock().unwrap().clone();
            match gate {
                Some(mut g) => {
                    while !*g.borrow() {
                        if g.changed().await.is_err() {
                            break;
                        }
                    }
                }
                None => tokio::task::yield_now().await,
            }
            me.running.fetch_sub(1, Ordering::SeqCst);
            me.result.lock().unwrap().clone()
        })
    }
    fn execute_claim<'a>(
        &self,
        operation: OperationRecord,
        _: Cancellation,
        _: devworks_engine::dispatch::EffectCapacity<'a>,
        last_claim: bool,
    ) -> devworks_engine::dispatch::ScopedEffectFuture<'a> {
        self.last_claims.lock().unwrap().push(last_claim);
        self.execute(operation)
    }
    fn observe(&self, _: OperationRecord) -> EffectFuture {
        let me = self.clone();
        Box::pin(async move {
            me.observed.fetch_add(1, Ordering::SeqCst);
            me.observation.lock().unwrap().clone()
        })
    }
}

/// Authority fixture: agents may read the queue but not resolve it (host maintenance).
pub struct Authority;
impl AuthorityPort for Authority {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        request: &AuthorityRequest<'_>,
    ) -> Result<Authorization, AuthorityDenial> {
        match (ctx.principal_kind(), request.binding.authority) {
            (PrincipalKind::Agent, AuthorityClass::HostMaintenance) => {
                Err(AuthorityDenial::PermissionDenied)
            }
            _ => Ok(Authorization::direct()),
        }
    }
}

/// A host-registered principal bound to the open store.
pub fn principal(s: &dyn ApplicationStore, name: &str, kind: PrincipalKind) -> InvocationContext {
    let actor = ActorId(id(name));
    let registered = actor.clone();
    write(s, move |tx| {
        tx.actors().register(&registered, kind, "fixture")
    })
    .unwrap();
    let info = s.info();
    devworks_core::context::HostIngress::new(s).context(
        actor,
        kind,
        id(&format!("inv-{name}")),
        id(&format!("ingress-{name}")),
        Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    )
}

/// Seeds project `project-a` (when it does not exist yet) and a feature work item `root` through
/// the repository ports: root-scoped deliveries need an owning root and the engine has no
/// work-item service to create one with a chosen id.
pub fn seed_root(store: &dyn ApplicationStore, root: &str) {
    seed::rows(
        store,
        &[seed::ProjectSeed::new("project-a").name("A").created_at(0)],
        &[seed::WorkSeed::feature(root, "project-a").title("Fixture")],
    )
    .unwrap();
}

/// Submits a `queue.*` resolution for `e` through the shared gateway as `ctx`.
pub fn resolve_queue(
    h: &Harness,
    s: &dyn ApplicationStore,
    ctx: &InvocationContext,
    operation: &str,
    key: &str,
    e: &QueueEntry,
    resolution: &str,
) -> devworks_core::protocol::CommandReply<devworks_core::protocol::results::DomainDecision> {
    let body = format!(
        r#"{{"mode":"Command","protocol":"1.0-draft.1","requestKey":"{key}","body":{{"kind":"{operation}","deliveryId":"{}","expectedRevision":"{}","expectedFence":"{}","resolution":"{resolution}","reason":"operator decision"}}}}"#,
        e.id.as_str(),
        e.revision,
        e.generation
    );
    let ids = h.ids.clone();
    let gateway = devworks_core::gateway::Gateway {
        authority: &Authority,
        store: s,
        ids: &*ids,
    };
    devworks_core::services::UseCases::new()
        .with_queue()
        .command(&gateway, ctx, operation, body.as_bytes())
        .expect("addressed reply")
}
