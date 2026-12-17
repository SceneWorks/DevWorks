//! Shared fixtures: the real composition root (SQLite store, managed files, native process and
//! power adapters) booted in a temporary data root, the shell driven headlessly by
//! `egui_kittest`, and scripted native dialogs. No window, GPU, inference or network.
#![allow(dead_code)]
use devworks_adapters::storage::sqlite::{DATABASE_FILE, seed_migrated_store};
use devworks_core::locks::LockExt;
use devworks_core::ports::{IdKind, IdSource};
use devworks_desktop::backend::{Backend, TextPreviewRead};
use devworks_desktop::host::{DesktopConfig, Engine};
use devworks_desktop::memory;
use devworks_desktop::platform::HostIds;
pub use devworks_desktop::settings_screen::pages::Page;
use devworks_desktop::shell::{Dialogs, HostControl, Shell, ShellInit};
use devworks_test_support::TempRoot;
use eframe::egui;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Heavy native cases share a process budget. Acquire once at case entry, before any boot,
/// and retain the guard through every runtime, harness and temporary-root cleanup. A case
/// may deliberately own multiple apps; acquiring per Engine would deadlock those scenarios.
#[must_use = "retain the native-case guard through case cleanup"]
pub struct NativeRuntimeCase {
    _owned: (),
}
static NATIVE_CASES: (Mutex<usize>, std::sync::Condvar) =
    (Mutex::new(0), std::sync::Condvar::new());
const NATIVE_CASE_LIMIT: usize = 2;

pub fn native_runtime_case() -> NativeRuntimeCase {
    let mut active = NATIVE_CASES.0.locked();
    while *active >= NATIVE_CASE_LIMIT {
        active = NATIVE_CASES
            .1
            .wait(active)
            .unwrap_or_else(|p| p.into_inner());
    }
    *active += 1;
    NativeRuntimeCase { _owned: () }
}
impl Drop for NativeRuntimeCase {
    fn drop(&mut self) {
        let mut active = NATIVE_CASES.0.locked();
        *active -= 1;
        NATIVE_CASES.1.notify_one();
    }
}

/// A temporary data root, removed when dropped (with the sibling directories it hands out).
pub struct Root(pub PathBuf, TempRoot);
impl Root {
    pub fn new(name: &str) -> Self {
        // Cargo's per-target scratch directory, not the system temp directory: on GitHub's
        // Windows runners %TEMP% is on the C: OS disk, whose flush latency stalls the hundreds of
        // durable commits of native Help startup past `SETTLE_BOUND`.
        let guard = TempRoot::under(
            std::path::Path::new(env!("CARGO_TARGET_TMPDIR")),
            &format!("devworks-desktop-{name}"),
        );
        let p = guard.path().to_path_buf();
        let guard = guard
            .created()
            .and_removes(p.with_extension("files"))
            .and_removes(p.with_extension("dirs"));
        Self(p, guard)
    }
    pub fn memory(&self) -> PathBuf {
        self.0.join(memory::FILE)
    }
    /// Changes whenever the runtime makes durable progress on this root: the files in the
    /// artifact store (each newly published Help topic adds one) plus the modification time of
    /// the SQLite write-ahead log (every commit). Idle, neither moves.
    pub fn write_progress(&self) -> u64 {
        fn count(dir: &std::path::Path) -> u64 {
            std::fs::read_dir(dir).map_or(0, |entries| {
                entries
                    .flatten()
                    .map(|e| match e.file_type() {
                        Ok(t) if t.is_dir() => count(&e.path()),
                        _ => 1,
                    })
                    .sum()
            })
        }
        let wal = std::fs::metadata(self.0.join(format!("{DATABASE_FILE}-wal")))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_micros() as u64);
        count(&self.0.join("artifacts")).wrapping_add(wal)
    }
    /// A file beside (not inside) the data root.
    pub fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let dir = self.0.with_extension("files");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }
    pub fn dir(&self, name: &str) -> PathBuf {
        let p = self.0.with_extension("dirs").join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

pub fn config(root: &Path) -> DesktopConfig {
    let mut c = DesktopConfig::new(root);
    c.relax_sqlite_durability_for_tests = true;
    // A fresh store applies every migration with its checks and flushed commits, seconds per
    // root on CI. An empty root instead gets a copy of one store migrated once per test binary,
    // equal to what the host would bootstrap; a root that already holds a store is left alone.
    if !root.join(DATABASE_FILE).exists() {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after the epoch")
            .as_millis() as i64;
        seed_migrated_store(
            root,
            HostIds::new().next_id(IdKind::Store).as_str(),
            now_ms,
            &c.app_build,
        );
    }
    c.user_name = "Test user".into();
    c.shutdown_bound = Duration::from_secs(5);
    // Tests never scan the user's real repository base directory.
    c.indexing.discover_at_boot = false;
    // Nor the user's shared skill folder.
    c.shared_skills = None;
    c.shared_evals = None;
    // Never the real OS secret store or the network.
    c.secrets = Some(Arc::new(
        devworks_core::ports::secrets::SessionSecrets::new(),
    ));
    c.http = Some(Arc::new(devworks_core::ports::http::NoNetwork));
    // Nor a docker, podman or container CLI on the host: Settings probes them, and a Docker
    // Desktop `docker version` can take the full probe timeout.
    c.container_search_path = Some(Arc::new(|| Some(std::ffi::OsString::new())));
    c
}

pub fn start(root: &Root) -> Engine {
    Engine::start(config(&root.0)).expect("the runtime boots")
}

/// Scripted dialog results, consumed in order.
#[derive(Clone, Default)]
pub struct Script {
    pub files: Arc<Mutex<Vec<Vec<PathBuf>>>>,
    pub folders: Arc<Mutex<Vec<PathBuf>>>,
    /// Save-dialog answers, consumed in order.
    pub saves: Arc<Mutex<Vec<PathBuf>>>,
}
impl Dialogs for Script {
    fn save_file(&mut self, _: &str) -> Option<PathBuf> {
        let mut f = self.saves.lock().unwrap();
        (!f.is_empty()).then(|| f.remove(0))
    }
    fn pick_files(&mut self) -> Vec<PathBuf> {
        let mut f = self.files.lock().unwrap();
        if f.is_empty() {
            Vec::new()
        } else {
            f.remove(0)
        }
    }
    fn pick_folder(&mut self, _: Option<&str>) -> Option<PathBuf> {
        let mut f = self.folders.lock().unwrap();
        (!f.is_empty()).then(|| f.remove(0))
    }
}

pub fn shell_with(
    backend: Result<Arc<dyn Backend>, String>,
    root: &Root,
    dialogs: Script,
    control: Option<Box<dyn HostControl>>,
) -> Shell {
    Shell::new(ShellInit {
        backend,
        dialogs: Box::new(dialogs),
        memory_path: Some(root.memory()),
        control,
        version: "0.1.0-test".into(),
    })
}

pub fn shell(engine: &Engine, root: &Root, dialogs: Script) -> Shell {
    shell_with(Ok(engine.backend()), root, dialogs, None)
}

pub fn harness(shell: Shell, w: f32, h: f32) -> Harness<'static, Shell> {
    Harness::builder()
        .with_size(egui::vec2(w, h))
        .with_max_steps(12)
        .build_ui_state(|ui, shell: &mut Shell| shell.ui(ui), shell)
}

/// Longest time [`settle`] waits for the shell to stop repainting. A UI that never stops (a
/// real repaint loop) fails at this bound with egui's repaint causes, never silently.
pub const SETTLE_BOUND: Duration = Duration::from_secs(30);

/// Runs frames until every request the shell made has been answered and applied, then lets
/// the UI settle (which also runs the accessibility check: every input has a name).
///
/// Frames are not timed, but replies arrive from worker threads: while a request is in
/// flight its spinner repaints every frame, so under load `Harness::run` can use up its frame
/// budget before the reply lands (seen as "would have settled after N steps" with the spinner
/// as the cause). A request can also start during that run (a runtime hint re-queries the
/// visible transcript). So a run that exceeds the budget is retried after the requests in
/// flight finish, until [`SETTLE_BOUND`]; only then is it a failure.
pub fn settle(h: &mut Harness<'_, Shell>) {
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        for _ in 0..40 {
            h.step();
            assert!(h.state().wait_idle(), "requests finish");
            h.step();
            if h.state().client().is_none_or(|c| c.activities().is_empty()) {
                break;
            }
        }
        match h.try_run() {
            Ok(_) => {
                // A runtime hint inside the shell's refresh interval re-reads the screen when
                // that interval ends: wait for it, so the screen reflects the hint.
                if let Some(due) = h.state().hint_refresh_due_at()
                    && std::time::Instant::now() < deadline
                {
                    std::thread::sleep(due.saturating_duration_since(std::time::Instant::now()));
                    h.step();
                    continue;
                }
                // A final frame may submit a query after its spinner/status bar rendered.
                // Its worker has not necessarily sent the repaint wake yet: a quiet egui
                // frame alone does not mean its backend replies were applied.
                if h.state().client().is_none_or(|c| c.activities().is_empty()) {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "requests never settled within {SETTLE_BOUND:?}"
                );
            }
            Err(e) if std::time::Instant::now() < deadline => {
                let _ = e;
            }
            Err(e) => panic!("the shell never stopped repainting within {SETTLE_BOUND:?}: {e}"),
        }
    }
}

/// Labels of every node with `role` in tree order.
pub fn labels(h: &Harness<'_, Shell>, role: egui::accesskit::Role) -> Vec<String> {
    h.query_all_by_role(role)
        .filter_map(|n| n.accesskit_node().label())
        .collect()
}

pub fn has_text(h: &Harness<'_, Shell>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

/// Steps frames (with a short pause) until `text` is on screen; fails after [`SETTLE_BOUND`].
/// For text drawn from a background reply, or text a background refresh hides for a few
/// frames (the Documents access re-check): a fixed frame count is too few on a loaded runner.
pub fn wait_for_text(h: &mut Harness<'_, Shell>, text: &str) {
    let deadline = std::time::Instant::now() + SETTLE_BOUND;
    while !has_text(h, text) {
        assert!(
            std::time::Instant::now() < deadline,
            "{text:?} was not shown within {SETTLE_BOUND:?}"
        );
        h.step();
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Whether a toggle-like control (selectable tab, toggle button) is on.
pub fn is_on(n: &egui_kittest::Node<'_>) -> bool {
    n.accesskit_node().toggled() == Some(egui::accesskit::Toggled::True)
}

/// A left-navigation button (the toolbar repeats some labels, such as Help).
pub fn nav<'t>(h: &'t Harness<'_, Shell>, label: &'t str) -> egui_kittest::Node<'t> {
    h.query_all_by_role_and_label(egui::accesskit::Role::Button, label)
        .find(|n| n.rect().right() <= devworks_desktop::theme::NAV + 1.0)
        .unwrap_or_else(|| panic!("navigation button {label}"))
}

pub fn click_nav(h: &mut Harness<'_, Shell>, label: &str) {
    nav(h, label).click();
    settle(h);
}

/// Opens a page of Settings from anywhere.
pub fn open_settings(h: &mut Harness<'_, Shell>, page: Page) {
    h.state_mut()
        .navigate(devworks_desktop::route::Route::Settings);
    click(h, egui::accesskit::Role::Button, &page.menu_label());
}

/// The settings revision the Settings screen shows.
pub fn settings_revision(h: &Harness<'_, Shell>) -> i64 {
    h.state().settings.view.as_ref().map_or(0, |v| v.revision)
}

/// Scrolls the control into view (as a user would) and clicks it after layout converges.
/// A fixed frame count can leave deferred scroll/layout changes beneath the click.
pub fn click(h: &mut Harness<'_, Shell>, role: egui::accesskit::Role, label: &str) {
    // Direct state injection must be rendered before querying the target's geometry.
    settle(h);
    h.get_by_role_and_label(role, label).scroll_to_me();
    settle(h);
    h.get_by_role_and_label(role, label).click();
    settle(h);
}

/// A dropped file for `RawInput::dropped_files`.
#[derive(Debug)]
pub struct Dropped(pub PathBuf);
impl egui::DroppedFile for Dropped {
    fn path(&self) -> &Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// A tiny valid PNG (2×2 opaque blue).
pub fn png() -> Vec<u8> {
    let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([0, 0, 255, 255]));
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// A gate on one operation of a real backend: while closed, that operation waits (a request
/// "in flight"); everything else passes straight through.
#[derive(Clone)]
pub struct Gate {
    operation: &'static str,
    frame_field: Option<&'static str>,
    open: Arc<(Mutex<bool>, std::sync::Condvar)>,
    /// Hold the reply after the request ran (its snapshot or commit is already taken), rather
    /// than the request before it runs.
    after: bool,
    /// Forward the runtime's change hints (off: every hint is missed, so only the shell's own
    /// bookkeeping can repair a stale reply).
    hints: bool,
    /// Refuse every matching query (the shell keeps what it had; nothing replaces it).
    refuse: bool,
    fail_query: Arc<std::sync::atomic::AtomicBool>,
    waiters: Arc<std::sync::atomic::AtomicUsize>,
    /// Matching calls of a gated host method (see [`Gated`]), held or not.
    calls: Arc<std::sync::atomic::AtomicUsize>,
}
impl Gate {
    pub fn new(operation: &'static str) -> Self {
        Self {
            operation,
            frame_field: None,
            open: Arc::new((Mutex::new(true), std::sync::Condvar::new())),
            after: false,
            hints: true,
            refuse: false,
            fail_query: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            waiters: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }
    /// A gate that lets the request run and holds only its reply (a slow response).
    pub fn holding_replies(operation: &'static str) -> Self {
        Self {
            after: true,
            ..Self::new(operation)
        }
    }
    /// The same gate over a backend whose change hints never arrive.
    pub fn missing_hints(self) -> Self {
        Self {
            hints: false,
            ..self
        }
    }
    /// Hold only frames containing this JSON-pointer field (for example a later-page cursor).
    pub fn with_frame_field(self, pointer: &'static str) -> Self {
        Self {
            frame_field: Some(pointer),
            ..self
        }
    }
    /// The same gate refusing every matching query (as [`Self::fail_next_query`], each time),
    /// while the real backend serves everything else.
    pub fn refusing_queries(self) -> Self {
        Self {
            refuse: true,
            ..self
        }
    }
    /// Refuse the next matching query while preserving the real backend for other work.
    pub fn fail_next_query(&self) {
        self.fail_query.store(true, Ordering::SeqCst);
    }
    pub fn close(&self) {
        *self.open.0.lock().unwrap() = false;
    }
    pub fn has_waiter(&self) -> bool {
        self.waiters.load(Ordering::SeqCst) > 0
    }
    /// How many matching requests are held at the gate now.
    pub fn waiters(&self) -> usize {
        self.waiters.load(Ordering::SeqCst)
    }
    /// How many times a gated host method (`sessions.append_screen_context`,
    /// `read_coordinator_notice`, `index_sources`, `stage_pasted_image`) was called.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
    /// Counts one call of a gated host method, waits while the gate is closed, and says whether
    /// the call is refused ([`Self::refusing_queries`] refuses these calls too).
    fn host_call(&self, operation: &str, frame: &[u8]) -> bool {
        if !self.matches(operation, frame) {
            return false;
        }
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.after {
            self.wait(operation, frame);
        }
        self.refuse
    }
    pub fn open(&self) {
        *self.open.0.lock().unwrap() = true;
        self.open.1.notify_all();
    }
    pub fn over(&self, inner: Arc<dyn Backend>) -> Arc<dyn Backend> {
        Arc::new(Gated {
            inner,
            gate: self.clone(),
        })
    }
    fn matches(&self, operation: &str, frame: &[u8]) -> bool {
        operation == self.operation
            && self.frame_field.is_none_or(|pointer| {
                serde_json::from_slice::<serde_json::Value>(frame)
                    .is_ok_and(|v| v.pointer(pointer).is_some())
            })
    }
    fn wait(&self, operation: &str, frame: &[u8]) {
        if self.matches(operation, frame) {
            let mut open = self.open.0.lock().unwrap();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            while !*open {
                open = self.open.1.wait(open).unwrap();
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

struct Gated {
    inner: Arc<dyn Backend>,
    gate: Gate,
}
impl Backend for Gated {
    fn text_preview(
        &self,
        session: &devworks_core::protocol::Id,
    ) -> Result<Option<devworks_engine::providers::live::LiveTurn>, String> {
        self.inner.text_preview(session)
    }

    fn read_text_preview(
        &self,
        session: &devworks_core::protocol::Id,
        revisions: [u64; 2],
    ) -> Result<TextPreviewRead, String> {
        use devworks_core::ports::storage::StorageError;
        use devworks_engine::providers::live::{PreviewHandover, PreviewOutcome};
        let operation = "text_preview";
        let refuse = self.gate.host_call(operation, b"{}")
            || (operation == self.gate.operation
                && self.gate.fail_query.swap(false, Ordering::SeqCst));
        let mut read = self.inner.read_text_preview(session, revisions)?;
        if refuse && let PreviewOutcome::Current(turn) = &read.outcome {
            read.outcome = PreviewOutcome::Failed {
                error: StorageError::Busy,
                handover: turn.as_ref().and_then(PreviewHandover::from_turn),
            };
        }
        Ok(read)
    }

    fn text_preview_revisions(&self, session: &str) -> [u64; 2] {
        self.inner.text_preview_revisions(session)
    }

    fn hosted_chat_history(
        &self,
        project: &devworks_core::protocol::ProjectId,
        after: Option<&devworks_core::ports::storage::SessionPosition>,
    ) -> Result<devworks_engine::hosted_agent::ChatPage, String> {
        let operation = "hosted_chat_history";
        if self.gate.host_call(operation, b"{}")
            || (operation == self.gate.operation
                && self.gate.fail_query.swap(false, Ordering::SeqCst))
        {
            return Err("Controlled project Chat history failure.".into());
        }
        self.inner.hosted_chat_history(project, after)
    }

    fn hosted_chat_state(
        &self,
        session: &devworks_core::protocol::Id,
    ) -> Result<Option<devworks_engine::hosted_agent::ChatState>, String> {
        if self.gate.host_call("hosted_chat_state", b"{}") {
            return Err("Controlled project Chat state failure.".into());
        }
        self.inner.hosted_chat_state(session)
    }

    fn query(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::QueryOutcome {
        if (self.gate.refuse && self.gate.matches(operation, frame))
            || (operation == self.gate.operation
                && self.gate.fail_query.swap(false, Ordering::SeqCst))
        {
            return Err(devworks_core::gateway::GatewayFailure::NoUseCase(
                "controlled query fault".into(),
            ));
        }
        if !self.gate.after {
            self.gate.wait(operation, frame);
        }
        let out = self.inner.query(operation, frame);
        if self.gate.after {
            self.gate.wait(operation, frame);
        }
        out
    }
    fn command(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::CommandOutcome {
        if !self.gate.after {
            self.gate.wait(operation, frame);
        }
        let out = self.inner.command(operation, frame);
        if self.gate.after {
            self.gate.wait(operation, frame);
        }
        out
    }
    fn control_epoch(&self) -> devworks_core::services::desktop::ControlEpoch {
        self.inner.control_epoch()
    }
    fn append_home_reply(
        &self,
        frame: &[u8],
        received: devworks_core::protocol::helpers::ControlEpoch,
    ) -> devworks_core::gateway::CommandOutcome {
        self.inner.append_home_reply(frame, received)
    }
    fn human_decision(
        &self,
        frame: &[u8],
        received: devworks_core::services::desktop::ControlEpoch,
    ) -> devworks_core::gateway::CommandOutcome {
        let operation = "approvals.record_human_decision";
        if !self.gate.after {
            self.gate.wait(operation, frame);
        }
        let out = self.inner.human_decision(frame, received);
        if self.gate.after {
            self.gate.wait(operation, frame);
        }
        out
    }
    fn repository_deletion_supported(&self) -> bool {
        self.inner.repository_deletion_supported()
    }
    fn repository_deletion_preview(
        &self,
        repository: &devworks_core::protocol::Id,
    ) -> Result<devworks_core::authority::deletion::DeletionPreview, String> {
        self.inner.repository_deletion_preview(repository)
    }
    /// Gated as the `delete_repository` operation (its reply held with [`Gate::holding_replies`]).
    fn delete_repository(
        &self,
        reviewed: &devworks_core::authority::deletion::DeletionPreview,
        received: devworks_core::services::desktop::ControlEpoch,
    ) -> Result<devworks_core::authority::destructive::RemovalOutcome, String> {
        let operation = "delete_repository";
        if !self.gate.after {
            self.gate.wait(operation, b"{}");
        }
        let out = self.inner.delete_repository(reviewed, received);
        if self.gate.after {
            self.gate.wait(operation, b"{}");
        }
        out
    }
    fn refresh_packages(&self) -> Result<(), String> {
        self.inner.refresh_packages()
    }
    fn fetch_index_bundle(&self, package: &str, digest: &str) -> Result<PathBuf, String> {
        self.inner.fetch_index_bundle(package, digest)
    }
    fn stage_api_key(
        &self,
        key: devworks_core::ports::secrets::Secret,
    ) -> Result<devworks_core::protocol::Id, String> {
        self.inner.stage_api_key(key)
    }
    fn secret_store(&self) -> devworks_desktop::backend::SecretStoreStatus {
        self.inner.secret_store()
    }
    fn mint_workspace_upload(&self, file: &Path) -> Result<devworks_core::protocol::Id, String> {
        self.inner.mint_workspace_upload(file)
    }
    fn mint_project_upload(
        &self,
        project: &devworks_core::protocol::ProjectId,
        file: &std::path::Path,
    ) -> Result<devworks_core::protocol::Id, String> {
        self.inner.mint_project_upload(project, file)
    }
    fn keep_awake_health(&self) -> devworks_core::settings::view::Health {
        self.inner.keep_awake_health()
    }
    fn hints(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.gate.hints.then(|| self.inner.hints()).flatten()
    }
    fn set_waker(&self, waker: devworks_desktop::backend::Waker) {
        self.inner.set_waker(waker)
    }
    fn token(&self, prefix: &str) -> String {
        self.inner.token(prefix)
    }
    fn scratch_dir(&self) -> PathBuf {
        self.inner.scratch_dir()
    }
    /// Gated as the `stage_pasted_image` operation.
    fn stage_pasted_image(
        &self,
        session: Option<&devworks_core::protocol::Id>,
        png: &[u8],
    ) -> Result<PathBuf, String> {
        if self.gate.host_call("stage_pasted_image", b"{}") {
            return Err("controlled staging fault".into());
        }
        self.inner.stage_pasted_image(session, png)
    }
    fn stage_project_text(
        &self,
        project: Option<&devworks_core::protocol::ProjectId>,
        extension: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        self.inner.stage_project_text(project, extension, bytes)
    }
    fn read_stream(
        &self,
        stream: &devworks_core::protocol::Id,
        max: u64,
    ) -> Result<Vec<u8>, String> {
        self.inner.read_stream(stream, max)
    }
    /// Gated as the `sessions.append_screen_context` operation.
    fn append_screen_context(&self, frame: &[u8]) -> devworks_core::gateway::CommandOutcome {
        if self.gate.host_call("sessions.append_screen_context", frame) {
            return Err(devworks_core::gateway::GatewayFailure::NoUseCase(
                "controlled screen-context fault".into(),
            ));
        }
        self.inner.append_screen_context(frame)
    }
    /// Gated as the `read_coordinator_notice` operation.
    fn read_coordinator_notice(
        &self,
        reference: &devworks_core::protocol::provider::ArtifactRef,
    ) -> Result<String, String> {
        if self.gate.host_call("read_coordinator_notice", b"{}") {
            return Err("controlled notice fault".into());
        }
        self.inner.read_coordinator_notice(reference)
    }
    /// Gated as the `index_sources` operation.
    fn index_sources(
        &self,
        project: Option<&str>,
    ) -> Result<devworks_core::ports::storage::StoredSourceConfig, String> {
        if self.gate.host_call("index_sources", b"{}") {
            return Err("controlled index sources fault".into());
        }
        self.inner.index_sources(project)
    }
}

/// Run ten frames while the backend request is held. A watchdog releases the request
/// if a frame blocks on it, so the test can report the failure instead of hanging.
pub struct Held {
    reached: bool,
    advanced_before_release: bool,
    finish: Option<std::sync::mpsc::Sender<()>>,
    releaser: Option<std::thread::JoinHandle<()>>,
}
impl Held {
    pub fn run(
        h: &mut Harness<'_, Shell>,
        trigger: impl FnOnce(&mut Harness<'_, Shell>),
        held: impl Fn(&Shell) -> bool,
        release: impl FnOnce() + Send + 'static,
    ) -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::mpsc::RecvTimeoutError;

        let (frames_done, wait_for_frames) = std::sync::mpsc::channel();
        let (finish, finished) = std::sync::mpsc::channel();
        let frames_or_timeout = Arc::new(AtomicBool::new(false));
        let watchdog = frames_or_timeout.clone();
        let releaser = std::thread::spawn(move || {
            let wait_for_assertions = match wait_for_frames.recv_timeout(HOLD) {
                Ok(()) => true,
                Err(RecvTimeoutError::Timeout) => watchdog.swap(true, Ordering::AcqRel),
                Err(RecvTimeoutError::Disconnected) => false,
            };
            if wait_for_assertions {
                let _ = finished.recv();
            }
            release();
        });
        trigger(h);
        while !held(h.state()) && !frames_or_timeout.load(Ordering::Acquire) {
            h.step();
        }
        let reached = held(h.state());
        for _ in 0..10 {
            h.step();
        }
        let advanced_before_release = !frames_or_timeout.swap(true, Ordering::AcqRel);
        if advanced_before_release {
            let _ = frames_done.send(());
        }
        Self {
            reached,
            advanced_before_release,
            finish: Some(finish),
            releaser: Some(releaser),
        }
    }
    /// Asserts the frames kept running while the request waited, then waits for its release.
    pub fn assert_frames_advanced(mut self, what: &str) {
        assert!(self.reached, "{what}: the request was never seen waiting");
        assert!(
            self.advanced_before_release,
            "{what}: frames did not advance before the request was released"
        );
        drop(self.finish.take());
        self.releaser.take().expect("releaser").join().unwrap();
    }
}
impl Drop for Held {
    fn drop(&mut self) {
        drop(self.finish.take());
        if let Some(releaser) = self.releaser.take() {
            let _ = releaser.join();
        }
    }
}

/// Maximum time a failed test can hold the request.
const HOLD: Duration = Duration::from_secs(6);

/// Whether a request labelled `label` is in flight.
pub fn in_flight(shell: &Shell, label: &str) -> bool {
    shell
        .client()
        .is_some_and(|c| c.activities().iter().any(|a| a.label == label))
}

/// A real backend that loses the acknowledgment of the next `losses` admissions of one
/// command: each still runs (and commits) but replies `CommandStatusUnknown`, as after a
/// crash between commit and reply. Every frame it saw is recorded.
pub struct LoseAcks {
    inner: Arc<dyn Backend>,
    operation: &'static str,
    /// Lose the request itself (it never runs), not only its acknowledgment.
    requests: bool,
    losses: std::sync::atomic::AtomicUsize,
    pub frames: Mutex<Vec<Vec<u8>>>,
    /// Applied to every query reply (as JSON) before the shell sees it.
    rewrite: Mutex<Option<QueryRewrite>>,
}
type QueryRewrite = Box<dyn Fn(&mut serde_json::Value) + Send + Sync>;
impl LoseAcks {
    pub fn over(inner: Arc<dyn Backend>, operation: &'static str, losses: usize) -> Arc<Self> {
        Arc::new(Self {
            inner,
            operation,
            requests: false,
            losses: std::sync::atomic::AtomicUsize::new(losses),
            frames: Mutex::new(Vec::new()),
            rewrite: Mutex::new(None),
        })
    }
    /// Loses the first `losses` requests before they reach the runtime (nothing commits).
    pub fn losing_requests(
        inner: Arc<dyn Backend>,
        operation: &'static str,
        losses: usize,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner,
            operation,
            requests: true,
            losses: std::sync::atomic::AtomicUsize::new(losses),
            frames: Mutex::new(Vec::new()),
            rewrite: Mutex::new(None),
        })
    }
    /// Rewrites every later query reply, as the runtime would answer once its state changed.
    pub fn rewrite_queries(
        &self,
        rewrite: impl Fn(&mut serde_json::Value) + Send + Sync + 'static,
    ) {
        *self.rewrite.lock().unwrap() = Some(Box::new(rewrite));
    }
    /// Request keys of every admission of the command, in order.
    pub fn request_keys(&self) -> Vec<String> {
        self.frames
            .lock()
            .unwrap()
            .iter()
            .map(|f| {
                serde_json::from_slice::<serde_json::Value>(f).unwrap()["requestKey"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }
}
impl Backend for LoseAcks {
    fn query(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::QueryOutcome {
        let reply = self.inner.query(operation, frame);
        let rewrite = self.rewrite.lock().unwrap();
        match (rewrite.as_ref(), reply) {
            (Some(rewrite), Ok(reply)) => {
                let mut value = serde_json::to_value(&reply).unwrap();
                rewrite(&mut value);
                Ok(serde_json::from_value(value).unwrap())
            }
            (_, reply) => reply,
        }
    }
    fn command(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::CommandOutcome {
        if operation != self.operation {
            return self.inner.command(operation, frame);
        }
        self.frames.lock().unwrap().push(frame.to_vec());
        let lose = self
            .losses
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if !lose || !self.requests {
            let out = self.inner.command(operation, frame);
            if !lose {
                return out;
            }
        }
        Ok(
            serde_json::from_value(serde_json::json!({"kind": "CommandStatusUnknown",
            "protocol": "1.0-draft.1", "requestKey": "lost", "correlationId": "lost"}))
            .unwrap(),
        )
    }
    fn control_epoch(&self) -> devworks_core::services::desktop::ControlEpoch {
        self.inner.control_epoch()
    }
    fn human_decision(
        &self,
        frame: &[u8],
        received: devworks_core::services::desktop::ControlEpoch,
    ) -> devworks_core::gateway::CommandOutcome {
        if self.operation != "approvals.record_human_decision" {
            return self.inner.human_decision(frame, received);
        }
        self.frames.lock().unwrap().push(frame.to_vec());
        let lose = self
            .losses
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok();
        if !lose || !self.requests {
            let out = self.inner.human_decision(frame, received);
            if !lose {
                return out;
            }
        }
        Ok(serde_json::from_value(serde_json::json!({"kind":"CommandStatusUnknown","protocol":"1.0-draft.1","requestKey":"lost","correlationId":"lost"})).unwrap())
    }
    fn index_sources(
        &self,
        project: Option<&str>,
    ) -> Result<devworks_core::ports::storage::StoredSourceConfig, String> {
        self.inner.index_sources(project)
    }
    fn refresh_packages(&self) -> Result<(), String> {
        self.inner.refresh_packages()
    }
    fn fetch_index_bundle(&self, package: &str, digest: &str) -> Result<PathBuf, String> {
        self.inner.fetch_index_bundle(package, digest)
    }
    fn stage_api_key(
        &self,
        key: devworks_core::ports::secrets::Secret,
    ) -> Result<devworks_core::protocol::Id, String> {
        self.inner.stage_api_key(key)
    }
    fn secret_store(&self) -> devworks_desktop::backend::SecretStoreStatus {
        self.inner.secret_store()
    }
    fn mint_workspace_upload(&self, file: &Path) -> Result<devworks_core::protocol::Id, String> {
        self.inner.mint_workspace_upload(file)
    }
    fn mint_project_upload(
        &self,
        project: &devworks_core::protocol::ProjectId,
        file: &std::path::Path,
    ) -> Result<devworks_core::protocol::Id, String> {
        self.inner.mint_project_upload(project, file)
    }
    fn keep_awake_health(&self) -> devworks_core::settings::view::Health {
        self.inner.keep_awake_health()
    }
    fn hints(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        self.inner.hints()
    }
    fn set_waker(&self, waker: devworks_desktop::backend::Waker) {
        self.inner.set_waker(waker)
    }
    fn token(&self, prefix: &str) -> String {
        self.inner.token(prefix)
    }
    fn scratch_dir(&self) -> PathBuf {
        self.inner.scratch_dir()
    }
    fn stage_pasted_image(
        &self,
        session: Option<&devworks_core::protocol::Id>,
        png: &[u8],
    ) -> Result<PathBuf, String> {
        self.inner.stage_pasted_image(session, png)
    }
    fn stage_project_text(
        &self,
        project: Option<&devworks_core::protocol::ProjectId>,
        extension: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, String> {
        self.inner.stage_project_text(project, extension, bytes)
    }
    fn read_stream(
        &self,
        stream: &devworks_core::protocol::Id,
        max: u64,
    ) -> Result<Vec<u8>, String> {
        self.inner.read_stream(stream, max)
    }
}

/// Steps (with a short pause, failure-only bounded) until `done` holds.
/// Waits until the real Help catalog answers `screen` with `topic` available. A settled
/// `Unavailable` reply is not a published catalog, and the initial publication is a count of
/// durable writes, so like [`step_until_progressing`] this fails only once `root`'s
/// [`Root::write_progress`] stops advancing for [`SETTLE_BOUND`].
pub fn wait_for_screen_help(engine: &Engine, root: &Root, screen: &str, topic: &str) {
    use devworks_core::protocol::records::HelpAvailability;
    let backend = engine.backend();
    let mut seen = root.write_progress();
    let mut deadline = std::time::Instant::now() + SETTLE_BOUND;
    loop {
        let frame = devworks_desktop::help_ops::context(backend.as_ref(), screen, None);
        let page =
            devworks_desktop::help_ops::topics(backend.query("help.topic_for_screen", &frame))
                .expect("actual native Help response");
        if matches!(page.availability, HelpAvailability::Available)
            && page.items.0.iter().any(|t| t.id.as_str() == topic)
        {
            return;
        }
        let now = root.write_progress();
        if now != seen {
            seen = now;
            deadline = std::time::Instant::now() + SETTLE_BOUND;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Help for {screen} never published (no progress for 30 s): availability={:?}; snapshot={:?}",
            page.availability,
            page.snapshot
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Longest [`wait_progressing`] tolerates [`Root::write_progress`] standing still.
pub const STALL_BOUND: Duration = Duration::from_secs(120);
/// Ceiling on a whole [`wait_progressing`], so unrelated endless progress cannot hang a test.
pub const PROGRESS_CEILING: Duration = Duration::from_secs(600);

/// Polls `poll` every 5 ms until it returns `Ok`. For a wait on background Help generation,
/// whose length is a count of durable commits and so grows with machine load. It fails with
/// the latest `Err` text once `root`'s [`Root::write_progress`] stops advancing for
/// [`STALL_BOUND`], or after [`PROGRESS_CEILING`] in all.
pub fn wait_progressing<T>(
    root: &Root,
    what: &str,
    mut poll: impl FnMut() -> Result<T, String>,
) -> T {
    let started = std::time::Instant::now();
    let mut seen = root.write_progress();
    let mut progressed = started;
    loop {
        let waiting = match poll() {
            Ok(value) => return value,
            Err(waiting) => waiting,
        };
        let now = root.write_progress();
        if now != seen {
            seen = now;
            progressed = std::time::Instant::now();
        }
        assert!(
            progressed.elapsed() < STALL_BOUND,
            "{what} never completed (no progress for {STALL_BOUND:?}); latest: {waiting}"
        );
        assert!(
            started.elapsed() < PROGRESS_CEILING,
            "{what} never completed within {PROGRESS_CEILING:?}; latest: {waiting}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub fn step_until(h: &mut Harness<'_, Shell>, what: &str, done: impl Fn(&Shell) -> bool) {
    step_until_progressing(h, what, || 0, done);
}

/// [`step_until`] for a wait whose length is a count of durable writes, such as the initial
/// Help publication: on macOS about 1,300 SQLite commits and 900 artifact flushes, each an
/// `F_FULLFSYNC` (about 4 ms on an idle Apple SSD, slower for every other process flushing the
/// same drive), so no fixed bound fits. Fails once `progress` (for example
/// [`Root::write_progress`]) stops advancing for [`SETTLE_BOUND`].
pub fn step_until_progressing(
    h: &mut Harness<'_, Shell>,
    what: &str,
    mut progress: impl FnMut() -> u64,
    done: impl Fn(&Shell) -> bool,
) {
    let mut seen = progress();
    let mut deadline = std::time::Instant::now() + SETTLE_BOUND;
    let mut sampled = std::time::Instant::now();
    while !done(h.state()) {
        if sampled.elapsed() >= Duration::from_millis(250) {
            sampled = std::time::Instant::now();
            let now = progress();
            if now != seen {
                seen = now;
                deadline = sampled + SETTLE_BOUND;
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{what} never happened (no progress for 30 s); route={:?}; help_scope={:?}; help_selected={:?}; help_loading={}; help_reading={}; help_error={:?}; help_read_error={:?}; help_notice={:?}; database_selected={:?}; database_busy={}; database_loading={}; database_error={:?}; database_notice={:?}; database_sources={:?}",
            h.state().route(),
            h.state().help.scope,
            h.state().help.selected,
            h.state().help.topics.loading(),
            h.state().help.reading,
            h.state().help.topics.error,
            h.state().help.read_error,
            h.state().help.notice,
            h.state().databases.selected,
            h.state().databases.busy,
            h.state().databases.connections.loading(),
            h.state().databases.error,
            h.state().databases.notice,
            h.state().databases.connections
        );
        h.step();
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Workspace sessions as the runtime lists them.
pub fn listed_sessions(backend: &dyn Backend) -> Vec<String> {
    devworks_desktop::ops::sessions(backend.query(
        "sessions.list",
        &devworks_desktop::ops::sessions_list(backend, None),
    ))
    .unwrap()
    .items
    .into_iter()
    .map(|s| s.id.as_str().to_owned())
    .collect()
}

/// Holds the store's one writer with an owned no-op transaction until dropped: every write waits
/// behind it, while WAL readers continue. It never completes a native producer or manufactures a
/// reply; all reads still use the gateway.
pub struct WriterHold {
    release: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    cancel: devworks_core::ports::storage::Cancellation,
    worker:
        Option<std::thread::JoinHandle<Result<(), devworks_core::ports::storage::StorageError>>>,
}
impl WriterHold {
    pub fn new(store: std::sync::Arc<dyn devworks_core::ports::storage::ApplicationStore>) -> Self {
        use devworks_core::ports::storage::{Cancellation, StorageError, WriteOptions, run_write};
        let release =
            std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (entered, admitted) = std::sync::mpsc::sync_channel(1);
        let cancel = Cancellation::new();
        let options = WriteOptions {
            cancellation: Some(cancel.clone()),
            ..WriteOptions::fixture()
        };
        let gate = release.clone();
        let worker = std::thread::spawn(move || {
            run_write(&*store, options, move |_| {
                entered.send(()).map_err(|_| StorageError::Cancelled)?;
                let mut open = gate.0.locked();
                while !*open {
                    open = gate.1.wait(open).unwrap_or_else(|p| p.into_inner());
                }
                Ok(())
            })
        });
        let hold = Self {
            release,
            cancel,
            worker: Some(worker),
        };
        admitted
            .recv_timeout(SETTLE_BOUND)
            .expect("the real writer slot is admitted");
        hold
    }
}
impl Drop for WriterHold {
    fn drop(&mut self) {
        self.cancel.cancel();
        *self.release.0.locked() = true;
        self.release.1.notify_one();
        let result = self.worker.take().expect("owned writer worker").join();
        if !std::thread::panicking() {
            assert!(
                matches!(
                    result,
                    Ok(Ok(())) | Ok(Err(devworks_core::ports::storage::StorageError::Cancelled))
                ),
                "writer control finishes: {result:?}"
            );
        }
    }
}
