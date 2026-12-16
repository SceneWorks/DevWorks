//! The SQLite implementation of `devworks_core::ports::storage` (STORE-01/08/09/11).
//!
//! # Boundary and runtime rationale
//!
//! * **One embedded file, no daemon (ARCH-01, STORE-01).** `workspace.sqlite` in the data root
//!   holds authoritative records, history, the durable queue/outbox and later the graph/FTS5/
//!   sqlite-vec tables, so related mutations stay atomic without multi-file coordination.
//! * **One write owner per data root.** An OS advisory lock on `workspace.lock` admits one store
//!   per data root; a second open fails with `DataRootInUse`. Inside the process one dedicated
//!   writer thread owns the only write connection (module `writer`); reads use a bounded pool of
//!   query-only connections on the caller's (non-UI) thread.
//! * **Verified durability.** WAL, `foreign_keys=ON` on every connection, `synchronous=FULL` and
//!   (macOS) `fullfsync` on the writer are read back after being set; startup refuses SQLite
//!   older than 3.51.3, missing FTS5/thread safety, or an unexpected sqlite-vec identity. Only the
//!   writer commits, so only it checkpoints; readers are closed before the writer on shutdown.
//! * **Schema gate before writes (STORE-06).** Module `migrations` checks store identity, minimum
//!   reader/writer versions and the checksum ledger before any write access; a newer
//!   incompatible store opens read-only for diagnostics, never migrated or rewritten.
//! * **No automatic backup (STORE-05/07/13).** Nothing here copies the store; manual backup and
//!   restore extend [`StorageMaintenance`] in their own item.
//! * **SQL stays here.** Statements exist only in this module's files: `repos` and the per-family
//!   repository files beside it, `migrations`, and the writer and connection setup. Nothing in the
//!   public API exposes rusqlite types, rows, statements or a generic execute-SQL.
//! * **Async facade.** [`write_async`] wraps the same admission with a Tokio `oneshot`; dropping
//!   the future stops waiting but never rolls back an admitted job.
mod agent_messages;
mod allocations;
mod analysis;
mod artifacts;
mod authority;
mod browser;
mod configuration;
mod conn;
mod connections;
mod conventions;
mod decisions;
pub(crate) mod diagnostics;
mod documents;
mod dreaming;
mod embedding;
mod evals;
mod git;
mod github;
mod graph;
mod handoff;
mod help;
mod indexing;
mod instructions;
mod jobs;
mod knowledge;
mod maintenance;
pub mod managed_profiles;
mod migrations;
mod notification_delivery;
mod packages;
mod project_purge;
mod projects;
mod repos;
mod resources;
mod retention_policy;
mod router;
mod runs;
mod schemas;
#[cfg(any(test, feature = "test-support"))]
mod seed;
mod sessions;
mod support;
pub mod update;
mod usage;
mod watchers;
mod work;
mod work_imports;
pub mod workspace_archive;
mod writer;

#[cfg(test)]
mod tests;

pub use conn::{EXPECTED_VEC_VERSION, EffectiveSettings, MIN_SQLITE_VERSION};
pub use migrations::{
    MIGRATION_0001_SHA256, MIGRATION_0002_SHA256, MIGRATION_0003_SHA256, MIGRATION_0004_SHA256,
    MIGRATION_0005_SHA256, MIGRATION_0006_SHA256, MIGRATION_0007_SHA256, MIGRATION_0008_SHA256,
    MIGRATION_0009_SHA256, MIGRATION_0010_SHA256, MIGRATION_0011_SHA256, MIGRATION_0012_SHA256,
    MIGRATION_0013_SHA256, MIGRATION_0014_SHA256, MIGRATION_0015_SHA256, MIGRATION_0016_SHA256,
    MIGRATION_0017_SHA256, MIGRATION_0018_SHA256, MIGRATION_0019_SHA256, MIGRATION_0020_SHA256,
    MIGRATION_0021_SHA256, MIGRATION_0022_SHA256, MIGRATION_0023_SHA256, MIGRATION_0024_SHA256,
    MIGRATION_0025_SHA256, MIGRATION_0026_SHA256, MIGRATION_0027_SHA256, MIGRATION_0028_SHA256,
    MIGRATION_0029_SHA256, MIGRATION_0030_SHA256, MIGRATION_0031_SHA256, MIGRATION_0032_SHA256,
    MIGRATION_0033_SHA256, MIGRATION_0034_SHA256, MIGRATION_0035_SHA256, MIGRATIONS, Migration,
};
#[cfg(any(test, feature = "test-support"))]
pub use seed::{migrated_fixture_at_version, seed_migrated_store};

use conn::{Role, db};
use devworks_core::context::PrincipalKind;
use devworks_core::locks::LockExt;
use devworks_core::ports::storage::{
    AccessMode, ApplicationStore, Cancellation, CompatibilityReport, IntegrityReport, ReadOptions,
    ReadSnapshot, RuntimeIdentity, StorageError, StorageMaintenance, StoreInfo, Unavailable,
    WriteOptions, WriteTransaction, write_job,
};
use devworks_core::ports::{Clock, IdKind, IdSource};
use devworks_core::protocol::{ActorId, Id, StoreId};
use rusqlite::{Connection, OptionalExtension, params};
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use writer::{WriterConfig, WriterHandle};

pub const DATABASE_FILE: &str = "workspace.sqlite";
pub const LOCK_FILE: &str = "workspace.lock";

/// Composition-root configuration.
#[cfg_attr(test, derive(Clone))]
pub struct SqliteConfig {
    pub data_root: PathBuf,
    pub clock: Arc<dyn Clock>,
    pub ids: Arc<dyn IdSource>,
    /// Host principal that attributes store-owned bookkeeping.
    pub host_actor: ActorId,
    /// Application build identity recorded with applied migrations.
    pub app_build: String,
    /// The desktop's native file owners, used only under the stopped-store lock.
    pub workspace_archives: Option<Arc<crate::fs::workspace_archive::NativeWorkspaceArchives>>,
    /// Signed update startup must verify the exact stopped-store witness before any writes.
    pub app_update: Option<devworks_core::ports::update::InstallApproval>,
    /// Executable digest supplied by the trusted desktop composition.
    pub running_image: Option<devworks_core::protocol::provider::Digest>,
    /// Size of the query-only read connection pool.
    pub read_connections: usize,
    /// Bound of each writer mailbox (per priority class).
    pub mailbox_capacity: usize,
    /// After this many consecutive authoritative jobs with bulk work waiting, one bulk job runs.
    pub bulk_share: u32,
    /// Longest wait for a free read connection before `Busy`.
    pub read_wait: Duration,
    /// Bounded SQLite busy handling per connection.
    pub busy_timeout: Duration,
    relaxed_durability: bool,
    /// Diagnostics only: counts the SQLite work every connection of this store performs.
    /// Absent in production, where reads keep their coarse cancellation check.
    pub work_probe: Option<Arc<WorkProbe>>,
}

/// Store work counted by [`SqliteConfig::work_probe`]: read snapshots, SQLite virtual-machine
/// steps on the read and on the write connections (one progress callback per step, so a scan
/// costs steps in proportion to the rows it visits) and database pages the reads fetched.
/// While [`WorkProbe::attribute_reads`] holds a thread's reads, only the reads that thread runs
/// are counted, step by step, so a background reader on the same store adds nothing to a
/// measured request even when its snapshot opened earlier.
#[derive(Debug, Default)]
pub struct WorkProbe {
    snapshots: AtomicU64,
    read_steps: AtomicU64,
    write_steps: AtomicU64,
    read_pages: AtomicU64,
    attributed: std::sync::atomic::AtomicBool,
}

thread_local! {
    /// Whether this thread's reads are the ones an attributed [`WorkProbe`] counts.
    static MEASURED_READER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Database pages the connection has fetched (page cache hits and misses): a large value read
/// costs a page per overflow page, which virtual-machine steps do not show.
fn page_fetches(conn: &Connection) -> u64 {
    let mut total = 0u64;
    for status in [
        rusqlite::ffi::SQLITE_DBSTATUS_CACHE_HIT,
        rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
    ] {
        let (mut current, mut highwater) = (0, 0);
        // SAFETY: `conn.handle()` is this open connection's handle while `conn` is borrowed,
        // and sqlite3_db_status only writes the two counters passed to it.
        let rc = unsafe {
            rusqlite::ffi::sqlite3_db_status(conn.handle(), status, &mut current, &mut highwater, 0)
        };
        if rc == rusqlite::ffi::SQLITE_OK {
            total += u64::try_from(current).unwrap_or(0);
        }
    }
    total
}
impl WorkProbe {
    /// With `true`, counts only the reads the calling thread runs until it calls this again with
    /// `false`, after which every read counts.
    pub fn attribute_reads(&self, to_this_thread: bool) {
        MEASURED_READER.with(|measured| measured.set(to_this_thread));
        self.attributed.store(to_this_thread, Ordering::SeqCst);
    }
    /// Whether read work the current thread does now is counted.
    fn counts_here(&self) -> bool {
        !self.attributed.load(Ordering::Relaxed) || MEASURED_READER.with(std::cell::Cell::get)
    }
    /// Database pages the read connections fetched so far.
    pub fn read_pages(&self) -> u64 {
        self.read_pages.load(Ordering::SeqCst)
    }
    /// Read snapshots opened so far.
    pub fn snapshots(&self) -> u64 {
        self.snapshots.load(Ordering::SeqCst)
    }
    /// Virtual-machine steps on the read connections so far.
    pub fn read_steps(&self) -> u64 {
        self.read_steps.load(Ordering::SeqCst)
    }
    /// Virtual-machine steps on the write connection so far.
    pub fn write_steps(&self) -> u64 {
        self.write_steps.load(Ordering::SeqCst)
    }
}

impl SqliteConfig {
    pub fn new(
        data_root: impl Into<PathBuf>,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdSource>,
        host_actor: ActorId,
    ) -> Self {
        Self {
            data_root: data_root.into(),
            clock,
            ids,
            host_actor,
            running_image: None,
            app_build: concat!("devworks-adapters/", env!("CARGO_PKG_VERSION")).to_owned(),
            read_connections: 4,
            mailbox_capacity: 64,
            bulk_share: 4,
            read_wait: Duration::from_secs(5),
            busy_timeout: Duration::from_secs(5),
            relaxed_durability: false,
            work_probe: None,
            workspace_archives: None,
            app_update: None,
        }
    }

    /// Use WAL with NORMAL synchronization and no macOS full-fsync on a test store's writer.
    #[cfg(any(test, feature = "test-support"))]
    pub fn relax_durability_for_tests(&mut self) {
        self.relaxed_durability = true;
    }
}

/// Longest delay before a cancelled read stops waiting for a free connection.
const CANCEL_POLL: Duration = Duration::from_millis(10);

struct ReadPool {
    idle: Mutex<Vec<Connection>>,
    available: Condvar,
    wait: Duration,
}
impl ReadPool {
    fn checkout(
        &self,
        cancel: Option<&Cancellation>,
        operation_deadline: Option<Instant>,
    ) -> Result<Connection, StorageError> {
        let deadline = Instant::now() + self.wait;
        let mut idle = self.idle.locked();
        loop {
            if cancel.is_some_and(Cancellation::is_cancelled)
                || operation_deadline.is_some_and(|until| Instant::now() >= until)
            {
                return Err(StorageError::Cancelled);
            }
            if let Some(c) = idle.pop() {
                return Ok(c);
            }
            let until = operation_deadline.map_or(deadline, |until| until.min(deadline));
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(
                    if operation_deadline.is_some_and(|until| Instant::now() >= until) {
                        StorageError::Cancelled
                    } else {
                        StorageError::Busy
                    },
                );
            }
            // Wake at least every CANCEL_POLL so a cancelled caller stops waiting promptly.
            idle = self
                .available
                .wait_timeout(idle, left.min(CANCEL_POLL))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
    fn checkin(&self, conn: Connection) {
        self.idle.locked().push(conn);
        self.available.notify_one();
    }
}

/// Ends the read transaction and returns the connection to the pool, even on panic.
struct ReadLease<'p> {
    pool: &'p ReadPool,
    conn: Option<Connection>,
}
impl Drop for ReadLease<'_> {
    fn drop(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            // Remove callbacks before cleanup on success, error, cancellation AND panic. A
            // connection whose hook or rollback cannot be cleared never re-enters the pool.
            if conn.progress_handler(0, None::<fn() -> bool>).is_err() {
                return;
            }
            if !conn.is_autocommit() && conn.execute_batch("ROLLBACK").is_err() {
                return;
            }
            self.pool.checkin(conn);
        }
    }
}

/// The opened store. Dropping it closes readers, stops the writer (recording a clean boot
/// shutdown) and releases the data-root lock, in that order.
pub struct SqliteStore {
    writer: Option<WriterHandle>,
    readers: ReadPool,
    info: StoreInfo,
    running_image: Option<devworks_core::protocol::provider::Digest>,
    runtime: RuntimeIdentity,
    clock: Arc<dyn Clock>,
    build_schema_version: i64,
    path: PathBuf,
    previous_shutdown: Option<String>,
    work_probe: Option<Arc<WorkProbe>>,
    /// The data-root lock of a read-only store. A writable store hands it to its write owner,
    /// which releases it after closing the write connection.
    lock: Option<File>,
}

impl SqliteStore {
    /// Opens (creating if absent) the store in `config.data_root`.
    pub fn open(config: SqliteConfig) -> Result<Self, StorageError> {
        Self::open_with(config, MIGRATIONS)
    }

    pub(crate) fn open_with(
        config: SqliteConfig,
        migrations: &[Migration],
    ) -> Result<Self, StorageError> {
        let io = |e: std::io::Error| StorageError::unavailable(Unavailable::Io, e.to_string());
        std::fs::create_dir_all(&config.data_root).map_err(io)?;
        let lock = update::try_profile_lock(&config.data_root)?;
        let path = config.data_root.join(DATABASE_FILE);
        if let Some(approved) = &config.app_update {
            update::check_approved(&config.data_root, approved, migrations, true)?;
        } else if let Some(archives) = &config.workspace_archives {
            workspace_archive::recover_restore(&config, archives, &path)?;
        } else {
            workspace_archive::require_no_armed_restore(&config.data_root)?;
        }
        // Gate on a read-only connection first: a foreign file or a store this build may not read
        // is refused before any writer PRAGMA (journal mode, fsync policy) can touch it.
        let gated = if path.exists() {
            migrations::check(&conn::open_probe(&path)?, migrations)?
        } else {
            None
        };
        let read_only = matches!(gated, Some((_, AccessMode::ReadOnly { .. })));
        let now = config.clock.now_ms().get();
        let mut previous_shutdown = None;
        let (writer_conn, runtime, meta, access, boot_id) = if read_only {
            let Some((meta, access)) = gated else {
                unreachable!("read-only implies a gated store")
            };
            let probe = conn::open(&path, Role::Reader, config.busy_timeout)?;
            let runtime = conn::verify_runtime(&probe)?;
            (None, runtime, meta, access, None)
        } else {
            let writer_conn = conn::open_with_durability(
                &path,
                Role::Writer,
                config.busy_timeout,
                config.relaxed_durability,
            )?;
            let runtime = conn::verify_runtime(&writer_conn)?;
            let ids = config.ids.clone();
            let (meta, access) = migrations::prepare(
                &writer_conn,
                migrations,
                || ids.next_id(IdKind::Store).as_str().to_owned(),
                now,
                &config.app_build,
            )?;
            let boot = config.ids.next_id(IdKind::Boot);
            previous_shutdown = record_boot(&writer_conn, &config, &boot, now)?;
            (Some(writer_conn), runtime, meta, access, Some(boot))
        };
        // Pure expected metadata belongs to store boot, before a runtime can schedule its
        // monitor. Replaying the catalogue after shutdown could otherwise strand Tokio's
        // blocking-pool destructor. This never validates or substitutes the actual schema.
        diagnostics::prepare_expected_schema(meta.schema_version);
        let store_id = StoreId(
            Id::new(meta.store_id.clone())
                .map_err(|_| StorageError::IncompatibleSchema("invalid store identity".into()))?,
        );
        let info = StoreInfo {
            store_id,
            restore_epoch: meta.restore_epoch,
            boot_id,
            host_actor: config.host_actor.clone(),
            access,
        };
        let mut idle = Vec::with_capacity(config.read_connections.max(1));
        for _ in 0..config.read_connections.max(1) {
            idle.push(conn::open(&path, Role::Reader, config.busy_timeout)?);
        }
        let mut writer_conn = writer_conn;
        if let (Some(conn), Some(probe)) = (writer_conn.as_mut(), config.work_probe.clone()) {
            db(conn.progress_handler(
                1,
                Some(move || {
                    probe.write_steps.fetch_add(1, Ordering::Relaxed);
                    false
                }),
            ))?;
        }
        let (writer, lock) = match writer_conn {
            Some(writer_conn) => (
                Some(WriterHandle::start(
                    writer_conn,
                    lock,
                    WriterConfig {
                        running_image: config.running_image.clone(),
                        capacity: config.mailbox_capacity,
                        bulk_share: config.bulk_share,
                        clock: config.clock.clone(),
                        ids: config.ids.clone(),
                        info: info.clone(),
                    },
                )?),
                None,
            ),
            None => (None, Some(lock)),
        };
        Ok(Self {
            writer,
            readers: ReadPool {
                idle: Mutex::new(idle),
                available: Condvar::new(),
                wait: config.read_wait,
            },
            info,
            running_image: config.running_image,
            runtime,
            clock: config.clock,
            build_schema_version: migrations.last().map_or(0, |m| m.version),
            path,
            previous_shutdown,
            work_probe: config.work_probe,
            lock,
        })
    }

    /// Shutdown state of the most recent earlier boot (`Clean` or `Interrupted`), if any.
    pub fn previous_shutdown(&self) -> Option<&str> {
        self.previous_shutdown.as_deref()
    }

    /// Effective settings of one read connection (diagnostics).
    pub fn reader_settings(&self) -> Result<EffectiveSettings, StorageError> {
        let lease = self.lease(None)?;
        conn::effective(lease.conn.as_ref().expect("leased"))
    }

    /// Effective settings of the write connection, read on the write owner.
    pub fn writer_settings(&self) -> Result<EffectiveSettings, StorageError> {
        self.with_writer_connection(conn::effective)
    }

    fn lease(&self, cancel: Option<&Cancellation>) -> Result<ReadLease<'_>, StorageError> {
        self.lease_bounded(cancel, None)
    }
    fn lease_bounded(
        &self,
        cancel: Option<&Cancellation>,
        deadline: Option<Instant>,
    ) -> Result<ReadLease<'_>, StorageError> {
        Ok(ReadLease {
            pool: &self.readers,
            conn: Some(self.readers.checkout(cancel, deadline)?),
        })
    }

    /// Runs `f` with the raw write connection on the write owner, outside any transaction.
    /// Adapter-internal (diagnostics and tests); never exposed through a port.
    pub(crate) fn with_writer_connection<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, StorageError> + Send + 'static,
    ) -> Result<T, StorageError> {
        let writer = self
            .writer
            .as_ref()
            .ok_or_else(|| StorageError::IncompatibleSchema("store is read-only".into()))?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        writer.submit_raw(Box::new(move |conn: &Connection| {
            let _ = tx.send(f(conn));
        }))?;
        rx.recv().unwrap_or(Err(StorageError::CommitUnknown))
    }

    #[cfg(test)]
    pub(crate) fn lose_next_ack(&self) {
        if let Some(w) = &self.writer {
            w.faults
                .lose_next_ack
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    pub fn database_path(&self) -> &Path {
        &self.path
    }
}

/// Registers the host actor, marks earlier unfinished boots as interrupted and records this boot,
/// in one transaction. Returns the previous boot's shutdown state.
fn record_boot(
    conn: &Connection,
    config: &SqliteConfig,
    boot: &Id,
    now: i64,
) -> Result<Option<String>, StorageError> {
    db(conn.execute_batch("BEGIN IMMEDIATE"))?;
    let result = (|| {
        let previous: Option<String> = db(conn
            .query_row(
                "SELECT CASE WHEN stopped_at IS NULL THEN 'Interrupted' ELSE shutdown_state END FROM app_boots ORDER BY started_at DESC, rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional())?;
        db(conn.execute(
            "UPDATE app_boots SET shutdown_state='Interrupted' WHERE stopped_at IS NULL",
            [],
        ))?;
        db(conn.execute(
            "INSERT INTO actors(id,kind,display_name) SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM actors WHERE id=?1)",
            params![
                config.host_actor.0.as_str(),
                repos::principal_name(PrincipalKind::Host),
                "DevWorks host"
            ],
        ))?;
        db(conn.execute(
            "INSERT INTO app_boots(id,started_at,stopped_at,shutdown_state) VALUES(?1,?2,NULL,'Open')",
            params![boot.as_str(), now],
        ))?;
        Ok(previous)
    })();
    match result {
        Ok(previous) => {
            db(conn.execute_batch("COMMIT"))?;
            Ok(previous)
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

impl Drop for SqliteStore {
    fn drop(&mut self) {
        // Readers first so the last connection to close is the writer (the only checkpointer).
        self.readers.idle.locked().clear();
        // The write owner releases the data root once it has closed the write connection.
        if let Some(mut w) = self.writer.take() {
            w.stop();
        }
        // A read-only store keeps its own lock. Unlock explicitly: Windows releases a lock left
        // on a closing handle only after a delay that depends on system load, so an immediate
        // reopen could see `DataRootInUse`.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

impl ApplicationStore for SqliteStore {
    fn info(&self) -> StoreInfo {
        self.info.clone()
    }

    fn commit_signal(&self) -> Option<devworks_core::ports::storage::CommitSignal> {
        self.writer.as_ref().map(WriterHandle::signal)
    }

    fn submit_write(
        &self,
        options: WriteOptions,
        job: Box<dyn devworks_core::ports::storage::WriteJob>,
    ) -> Result<(), StorageError> {
        match &self.writer {
            Some(w) => w.submit(options, job),
            None => Err(StorageError::IncompatibleSchema(match &self.info.access {
                AccessMode::ReadOnly { reason } => reason.clone(),
                AccessMode::ReadWrite => "write owner unavailable".into(),
            })),
        }
    }

    fn read(
        &self,
        options: &ReadOptions,
        work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        let now = self.clock.now_ms().get();
        let monotonic = options.deadline_ms.and_then(|until| {
            Instant::now().checked_add(Duration::from_millis(
                until.saturating_sub(now).max(0) as u64
            ))
        });
        let expired = || {
            options
                .cancellation
                .as_ref()
                .is_some_and(Cancellation::is_cancelled)
                || monotonic.is_some_and(|until| Instant::now() >= until)
                || options
                    .deadline_ms
                    .is_some_and(|until| self.clock.now_ms().get() >= until)
        };
        if expired() {
            return Err(StorageError::Cancelled);
        }
        let mut lease = self.lease_bounded(options.cancellation.as_ref(), monotonic)?;
        if expired() {
            return Err(StorageError::Cancelled);
        }
        let interrupted = Arc::new(AtomicBool::new(false));
        let flag = interrupted.clone();
        let cancel = options.cancellation.clone();
        let clock = self.clock.clone();
        let deadline = options.deadline_ms;
        if let Some(probe) = self.work_probe.as_ref().filter(|probe| probe.counts_here()) {
            probe.snapshots.fetch_add(1, Ordering::SeqCst);
        }
        let probe = self.work_probe.clone();
        let mut until_check = 0u32;
        db(lease.conn.as_mut().expect("leased").progress_handler(
            if probe.is_some() { 1 } else { 1000 },
            Some(move || {
                if let Some(probe) = &probe {
                    if probe.counts_here() {
                        probe.read_steps.fetch_add(1, Ordering::Relaxed);
                    }
                    until_check += 1;
                    if until_check < 1000 {
                        return false;
                    }
                    until_check = 0;
                }
                let stop = cancel.as_ref().is_some_and(Cancellation::is_cancelled)
                    || monotonic.is_some_and(|until| Instant::now() >= until)
                    || deadline.is_some_and(|until| clock.now_ms().get() >= until);
                if stop {
                    flag.store(true, Ordering::SeqCst);
                }
                stop
            }),
        ))?;
        let conn = lease.conn.as_ref().expect("leased");
        let result = (|| {
            db(conn.execute_batch("BEGIN DEFERRED"))?;
            // The first read establishes the snapshot; every statement shares this snapshot
            // and the same VM progress bound. The lease unregisters before rollback/check-in.
            let stamp = repos::stamp(conn, self.clock.now_ms().get(), self.info.boot_id.clone())?;
            let snapshot = repos::Snapshot {
                conn,
                stamp,
                host_actor: &self.info.host_actor,
                running_image: self.running_image.as_ref(),
            };
            let pages = self.work_probe.as_ref().map(|_| page_fetches(conn));
            work(&snapshot)?;
            if let (Some(probe), Some(before)) = (&self.work_probe, pages)
                && probe.counts_here()
            {
                probe
                    .read_pages
                    .fetch_add(page_fetches(conn).saturating_sub(before), Ordering::SeqCst);
            }
            if expired() {
                return Err(StorageError::Cancelled);
            }
            db(conn.execute_batch("COMMIT"))
        })();
        if interrupted.load(Ordering::SeqCst) {
            Err(StorageError::Cancelled)
        } else {
            result
        }
    }
}

impl StorageMaintenance for SqliteStore {
    fn compatibility(&self) -> Result<CompatibilityReport, StorageError> {
        let lease = self.lease(None)?;
        let conn = lease.conn.as_ref().expect("leased");
        let meta = migrations::read_meta(conn)?
            .ok_or_else(|| StorageError::IncompatibleSchema("store_meta missing".into()))?;
        Ok(CompatibilityReport {
            build_schema_version: self.build_schema_version,
            store_schema_version: meta.schema_version,
            minimum_reader: meta.minimum_reader,
            minimum_writer: meta.minimum_writer,
            access: self.info.access.clone(),
            migrations: migrations::ledger(conn)?,
        })
    }

    fn runtime_identity(&self) -> RuntimeIdentity {
        self.runtime.clone()
    }

    fn integrity_check(&self) -> Result<IntegrityReport, StorageError> {
        self.check_integrity(&Cancellation::new())
    }
}

impl SqliteStore {
    fn check_integrity(
        &self,
        cancellation: &Cancellation,
    ) -> Result<IntegrityReport, StorageError> {
        let mut lease = self.lease(Some(cancellation))?;
        let token = cancellation.clone();
        let conn = lease.conn.as_mut().expect("leased");
        // SQLite checks the VM callback during both the b-tree scan and the SQL integrity
        // checks. ReadLease clears the callback before returning this reader to the pool.
        db(conn.progress_handler(1000, Some(move || token.is_cancelled())))?;
        let result = integrity_report(conn);
        if cancellation.is_cancelled() {
            Err(StorageError::Cancelled)
        } else {
            result
        }
    }
}

fn integrity_report(conn: &Connection) -> Result<IntegrityReport, StorageError> {
    let mut problems = Vec::new();
    let mut stmt = db(conn.prepare("PRAGMA integrity_check"))?;
    let rows: Vec<String> = db(db(stmt.query_map([], |r| r.get(0)))?.collect())?;
    problems.extend(rows.into_iter().filter(|r| r != "ok"));
    let mut stmt = db(conn.prepare("SELECT \"table\",rowid,parent FROM pragma_foreign_key_check"))?;
    let fks: Vec<String> = db(db(stmt.query_map([], |r| {
        Ok(format!(
            "foreign key violation in {} row {:?} -> {}",
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?,
            r.get::<_, String>(2)?
        ))
    }))?
    .collect())?;
    problems.extend(fks);
    Ok(IntegrityReport { problems })
}

/// Async facade over the same write admission: the future resolves after the outcome is known.
/// Dropping it stops waiting; it never rolls back an admitted job (use a [`Cancellation`]).
pub fn write_async<T, F>(
    store: &dyn ApplicationStore,
    options: WriteOptions,
    work: F,
) -> impl Future<Output = Result<T, StorageError>> + Send + 'static
where
    T: Send + 'static,
    F: FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    let admitted = store.submit_write(
        options,
        write_job(work, move |r| {
            let _ = tx.send(r);
        }),
    );
    async move {
        admitted?;
        rx.await.unwrap_or(Err(StorageError::CommitUnknown))
    }
}
