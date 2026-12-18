//! Real-adapter tests: the shared contract suite plus SQLite-specific durability, schema,
//! migration, exclusivity, scheduling and fault cases. Temporary data roots, no inference.
#![allow(clippy::result_large_err)]
use super::writer::TxGuard;
use super::*;
use devworks_core::context::InvocationContext;
use devworks_core::gateway::{AdmittedCommand, Gateway};
use devworks_core::ports::storage::contract::StoreHarness;
use devworks_core::ports::storage::*;
use devworks_core::ports::{
    AuthorityDenial, AuthorityPort, AuthorityRequest, Authorization, CommandHandler, Decided,
    GrantUse, HandlerFailure,
};
use devworks_core::protocol::results::DomainDecision;
use devworks_core::protocol::{
    CommandReply, Counter, EventId, OperationId, Rejection, Revision, RootId,
};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::task::{Context, Poll, Wake, Waker};

use devworks_test_support::{NumberedIds, T0, TempRoot, TestClock, TestIds};

pub(super) struct Harness {
    root: TempRoot,
    clock: Arc<TestClock>,
    ids: Arc<TestIds>,
    tune: fn(&mut SqliteConfig),
}
impl Harness {
    pub(super) fn new() -> Self {
        Self::tuned(|_| {})
    }
    fn tuned(tune: fn(&mut SqliteConfig)) -> Self {
        Self {
            root: TempRoot::new("devworks-store-test"),
            clock: Arc::new(TestClock::new(T0)),
            ids: Arc::new(TestIds::new()),
            tune,
        }
    }
    fn config(&self) -> SqliteConfig {
        let mut c = SqliteConfig::new(
            self.root.path().to_path_buf(),
            self.clock.clone(),
            self.ids.clone(),
            ActorId(Id::new("host").unwrap()),
        );
        (self.tune)(&mut c);
        c
    }
    /// Opens the store. An empty root is first seeded with a migrated copy carrying the identity,
    /// ledger time and build a fresh bootstrap would have written (see `seed`).
    pub(super) fn store(&self) -> SqliteStore {
        let mut config = self.config();
        config.relax_durability_for_tests();
        if !config.data_root.join(DATABASE_FILE).exists() {
            seed_migrated_store(
                &config.data_root,
                self.ids.next_id(IdKind::Store).as_str(),
                self.now(),
                &config.app_build,
            );
        }
        SqliteStore::open(config).expect("open store")
    }
    /// Opens the store, bootstrapping an empty root by applying every migration.
    pub(super) fn bootstrapped_store(&self) -> SqliteStore {
        SqliteStore::open(self.config()).expect("open store")
    }
    pub(super) fn raw(&self) -> Connection {
        let c = Connection::open(self.root.join(DATABASE_FILE)).unwrap();
        c.pragma_update(None, "foreign_keys", true).unwrap();
        super::project_purge::guard::register(&c, false).unwrap();
        c
    }
}
impl StoreHarness for Harness {
    fn open(&mut self) -> Arc<dyn ApplicationStore> {
        Arc::new(self.store())
    }
    fn set_now(&self, ms: i64) {
        self.clock.0.store(ms, Ordering::SeqCst);
    }
    fn now(&self) -> i64 {
        self.clock.0.load(Ordering::SeqCst)
    }
}

mod agent_messages;
mod allocations;
mod artifacts;
mod authority;
mod browser;
mod connections;
mod conventions;
mod decisions;
mod diagnostics;
mod dreaming;
mod embedding;
mod evals;
mod git;
mod github;
mod graph;
mod help;
mod indexing;
mod instructions;
mod jobs;
mod knowledge;
mod maintenance;
mod mcp;
mod mcp_inbound;
mod operations;
mod packages;
mod projects;
mod replies;
mod resources;
mod router;
mod runs;
mod schemas;
mod sessions;
mod settings;
mod usage;
mod usage_copies;
mod usage_reports;
mod web;
mod work;

mod contract {
    devworks_core::store_contract_tests!(super::Harness::new());
}

fn write<T: Send + 'static>(
    s: &dyn ApplicationStore,
    f: impl FnOnce(&mut dyn WriteTransaction) -> Result<T, StorageError> + Send + 'static,
) -> Result<T, StorageError> {
    run_write(s, WriteOptions::fixture(), f)
}
fn append(
    tx: &mut dyn WriteTransaction,
    kind: &str,
    payload: serde_json::Value,
) -> Result<i64, StorageError> {
    let id = EventId(tx.new_id(IdKind::Event));
    let actor = tx.store().host_actor.clone();
    tx.history().append(NewEvent {
        id,
        actor,
        project_id: None,
        root_id: None,
        operation_id: None,
        aggregate_kind: "test".into(),
        aggregate_id: "t".into(),
        aggregate_revision: 1,
        kind: kind.into(),
        payload,
    })
}
fn sequence(s: &dyn ApplicationStore) -> i64 {
    read_snapshot(s, &ReadOptions::default(), |r| {
        Ok(r.stamp().committed_sequence)
    })
    .unwrap()
}

// --- durability settings and runtime identity ---------------------------------------------------

/// Every schema object and every row of every table (sorted), plus `user_version`.
fn full_dump(conn: &Connection) -> Vec<String> {
    let mut out = vec![format!(
        "user_version={}",
        conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .unwrap()
    )];
    let mut objects = conn
        .prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")
        .unwrap();
    let objects: Vec<(String, String, String, Option<String>)> = objects
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    for (kind, name, table, sql) in &objects {
        out.push(format!("{kind} {name} on {table}: {sql:?}"));
        let virtual_table = sql
            .as_deref()
            .is_some_and(|s| s.starts_with("CREATE VIRTUAL TABLE"));
        if kind != "table" || virtual_table {
            continue;
        }
        let mut rows = conn.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
        let width = rows.column_count();
        let mut dumped: Vec<String> = rows
            .query_map([], |r| {
                (0..width)
                    .map(|i| r.get::<_, rusqlite::types::Value>(i))
                    .collect::<Result<Vec<_>, _>>()
            })
            .unwrap()
            .map(|row| format!("{name}: {:?}", row.unwrap()))
            .collect();
        dumped.sort();
        out.extend(dumped);
    }
    out
}

#[test]
fn seeded_store_matches_a_fresh_bootstrap() {
    let fresh = Harness::new();
    let seeded = Harness::new();
    for h in [&fresh, &seeded] {
        h.set_now(T0 + 1234);
    }
    drop(fresh.bootstrapped_store());
    drop(seeded.store());
    assert_eq!(
        fresh.ids.issued(),
        seeded.ids.issued(),
        "the same identities were drawn in the same order"
    );
    let (fresh, seeded) = (full_dump(&fresh.raw()), full_dump(&seeded.raw()));
    assert!(fresh.len() > 100, "the dump covers the shipped schema");
    assert_eq!(fresh, seeded);
}

#[test]
fn effective_durability_settings_are_verified() {
    let h = Harness::new();
    let s = h.bootstrapped_store();
    let w = s.writer_settings().unwrap();
    assert_eq!(w.journal_mode.to_ascii_lowercase(), "wal");
    assert!(w.foreign_keys);
    assert_eq!(w.synchronous, 2, "synchronous=FULL on the writer");
    assert!(!w.query_only);
    if cfg!(target_os = "macos") {
        assert!(w.fullfsync, "macOS full-fsync requested and honoured");
        assert!(w.checkpoint_fullfsync);
    }
    let r = s.reader_settings().unwrap();
    assert!(r.foreign_keys && r.query_only);
    // A reader cannot write even if asked to.
    let lease = s.lease(None).unwrap();
    let conn = lease.conn.as_ref().unwrap();
    assert!(conn.execute("DELETE FROM actors", []).is_err());
}

#[test]
fn shared_test_store_uses_relaxed_durability() {
    let h = Harness::new();
    let s = h.store();
    let w = s.writer_settings().unwrap();
    assert_eq!(w.journal_mode.to_ascii_lowercase(), "wal");
    assert!(w.foreign_keys && !w.query_only);
    assert_eq!(w.synchronous, 1, "synchronous=NORMAL on the test writer");
    assert!(!w.fullfsync && !w.checkpoint_fullfsync);
    let r = s.reader_settings().unwrap();
    assert!(r.foreign_keys && r.query_only);
}

#[test]
fn runtime_identity_meets_the_baseline() {
    let h = Harness::new();
    let s = h.store();
    let id = s.runtime_identity();
    let v: Vec<i32> = id
        .engine_version
        .split('.')
        .map(|p| p.parse().unwrap())
        .collect();
    assert!(
        v[0] * 1_000_000 + v[1] * 1_000 + v[2] >= MIN_SQLITE_VERSION,
        "{}",
        id.engine_version
    );
    assert!(rusqlite::version_number() >= MIN_SQLITE_VERSION);
    assert!(id.compile_options.iter().any(|o| o == "ENABLE_FTS5"));
    assert_eq!(
        id.extensions,
        [("sqlite-vec".to_owned(), EXPECTED_VEC_VERSION.to_owned())]
    );
    // The bundled vector functions and FTS5 work on the store's own connections.
    let d: f64 = s
        .with_writer_connection(|c| {
            db(c.query_row(
                "SELECT vec_distance_L2(vec_f32('[0,0]'), vec_f32('[3,4]'))",
                [],
                |r| r.get(0),
            ))
        })
        .unwrap();
    assert!((d - 5.0).abs() < 1e-9);
    let fts: i64 = s
        .with_writer_connection(|c| {
            db(c.query_row(
                "SELECT count(*) FROM knowledge_claim_fts WHERE knowledge_claim_fts MATCH 'x'",
                [],
                |r| r.get(0),
            ))
        })
        .unwrap();
    assert_eq!(fts, 0);
}

// --- data root, boots, schema ---------------------------------------------------------------------

#[test]
fn one_write_owner_per_data_root() {
    let h = Harness::new();
    let s = h.store();
    match SqliteStore::open(h.config()) {
        Err(StorageError::StorageUnavailable {
            cause: Unavailable::DataRootInUse,
            ..
        }) => {}
        other => panic!("second owner admitted: {:?}", other.map(|_| ())),
    }
    drop(s);
    assert!(SqliteStore::open(h.config()).is_ok());
}

#[test]
fn boot_epochs_record_clean_and_interrupted_shutdowns() {
    let h = Harness::new();
    let s = h.store();
    assert_eq!(s.previous_shutdown(), None);
    let first = s.info().boot_id.unwrap();
    drop(s);
    let s = h.store();
    assert_eq!(s.previous_shutdown(), Some("Clean"));
    let second = s.info().boot_id.unwrap();
    assert_ne!(first, second);
    drop(s);
    // Simulate a crash of the second boot (no clean stop recorded).
    h.raw()
        .execute(
            "UPDATE app_boots SET stopped_at=NULL,shutdown_state='Open' WHERE id=?1",
            [second.as_str()],
        )
        .unwrap();
    let s = h.store();
    assert_eq!(s.previous_shutdown(), Some("Interrupted"));
    drop(s);
    let state: String = h
        .raw()
        .query_row(
            "SELECT shutdown_state FROM app_boots WHERE id=?1",
            [second.as_str()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "Interrupted");
}

/// Schema objects, without the planner statistics tables that clean shutdown's
/// `PRAGMA optimize` creates.
fn schema(conn: &Connection) -> Vec<(String, String, String, Option<String>)> {
    let mut s = conn
        .prepare(
            "SELECT type,name,tbl_name,sql FROM sqlite_schema WHERE name NOT LIKE 'sqlite_stat%' \
             ORDER BY type,name",
        )
        .unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[test]
fn every_shipped_migration_matches_its_recorded_checksum() {
    for (index, m) in MIGRATIONS.iter().enumerate() {
        assert_eq!(m.version, index as i64 + 1, "MIGRATIONS must be contiguous");
        assert_eq!(
            m.checksum(),
            m.expected_sha256,
            "migration {} text differs from its recorded checksum. A shipped \
                migration is \
                immutable: every store that applied it would refuse to open, so revert \
                the edit and \
                add a new migration instead. Only a migration that has never been \
                released may change; \
                then set `expected_sha256` of version {} in MIGRATIONS \
                (crates/devworks-adapters/src/storage/sqlite/migrations.rs) to the new \
                value.",
            m.version,
            m.version,
        );
    }
}

#[test]
fn migration_one_is_exactly_the_adopted_schema_fixture() {
    let fixture = Connection::open_in_memory().unwrap();
    fixture
        .execute_batch(include_str!(
            "../../../../../docs/architecture/persistence-schema.sql"
        ))
        .unwrap();
    let h = Harness::new();
    let s = SqliteStore::open_with(h.config(), &MIGRATIONS[..1]).unwrap();
    drop(s);
    assert_eq!(schema(&h.raw()), schema(&fixture));
    assert_eq!(
        MIGRATIONS[0].checksum(),
        MIGRATION_0001_SHA256,
        "an applied migration was edited"
    );
    assert_eq!(
        MIGRATIONS[1].checksum(),
        MIGRATION_0002_SHA256,
        "an applied migration was edited"
    );
    // Migration 2 upgrades a version-1 store in place: claims gain their boot binding.
    let s = SqliteStore::open_with(h.config(), &through(2)).unwrap();
    let report = s.compatibility().unwrap();
    assert_eq!(
        (
            report.store_schema_version,
            report.minimum_writer,
            report.migrations.len()
        ),
        (2, 2, 2)
    );
    drop(s);
    let has_column: bool = h
        .raw()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('queue_entries') WHERE \
                name='claim_boot_id')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(has_column);
}

#[test]
fn the_watcher_feature_ledger_upgrades_with_its_pending_watch() {
    let h = Harness::new();
    let watcher = MIGRATIONS[68];
    let mut legacy = MIGRATIONS[..66].to_vec();
    legacy.push(Migration {
        version: 67,
        minimum_reader: 67,
        minimum_writer: 67,
        ..watcher
    });
    let store = SqliteStore::open_with(h.config(), &legacy).unwrap();
    store.with_writer_connection(|conn| {
        db(conn.execute_batch(
            "INSERT INTO actors VALUES('watch-owner','human','Watch owner');
             INSERT INTO conversations(id,created_at) VALUES('watch-conversation',0);
             INSERT INTO sessions(id,conversation_id,agent_id,context_epoch,revision)
                 VALUES('watch-session','watch-conversation','watch-owner',0,1);
             INSERT INTO watchers(id,revision,phase,source_kind,session_id,actor_id,
                                  tail_bytes,output_truncated,stop_requested,created_at,updated_at,github_json)
                 VALUES('pending-watch',1,'Active','GitHub','watch-session','watch-owner',0,0,0,0,0,
                        '{\"repositoryId\":\"watch-repo\",\"workflowRunId\":\"42\"}');",
        ))
    }).unwrap();
    let old = store.compatibility().unwrap().migrations[66].clone();
    drop(store);

    let upgraded = SqliteStore::open(h.config()).unwrap();
    let current = upgraded.compatibility().unwrap();
    assert_eq!(
        current.store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
    assert_eq!(current.migrations[66].checksum, MIGRATIONS[66].checksum());
    assert_eq!(current.migrations[67].checksum, MIGRATIONS[67].checksum());
    assert_eq!(current.migrations[68].checksum, old.checksum);
    assert_eq!(current.migrations[68].app_build, old.app_build);
    assert_eq!(current.migrations[68].applied_at_ms, old.applied_at_ms);
    assert_eq!(
        h.raw().query_row(
            "SELECT phase || ':' || json_extract(github_json,'$.workflowRunId') FROM watchers WHERE id='pending-watch'",
            [],
            |row| row.get::<_, String>(0),
        ).unwrap(),
        "Active:42",
    );
}

/// A version-1 store with pending deliveries upgrades in place through migrations 2 and 3: their
/// event sequences are backfilled, they stay unordered and claimable, and older writers are then
/// refused write access.
#[test]
fn migration_three_upgrades_existing_deliveries() {
    let delivery = MIGRATIONS
        .iter()
        .find(|m| m.version == 3)
        .expect("durable delivery migration");
    assert_eq!(
        delivery.checksum(),
        MIGRATION_0003_SHA256,
        "an applied migration was edited"
    );
    let h = Harness::new();
    let s = SqliteStore::open_with(h.config(), &through(1)).unwrap();
    drop(s);
    // Seed a v1 delivery row directly (v1 has no partition/sequence columns).
    let c = h.raw();
    c.execute_batch(
        "INSERT INTO events(id,actor_id,aggregate_kind,aggregate_id,\
            aggregate_revision,kind,created_at,payload_json) VALUES('ev-old','host',\
            'fixture','a',1,'Old',0,'{}');
         INSERT INTO events(id,actor_id,\
            aggregate_kind,aggregate_id,aggregate_revision,kind,created_at,\
            payload_json) VALUES('ev-v1','host','fixture','a',1,'Changed',0,\
            '{}');
         INSERT INTO queue_entries(id,consumer,event_id,priority,\
            ready_at,state,payload_json) VALUES('q-v1','work','ev-v1',0,0,'Ready',\
            '{}');
         INSERT INTO queue_entries(id,consumer,event_id,priority,\
            ready_at,state,payload_json) VALUES('q-failed','work','ev-old',0,7,\
            'Failed','{}');",
    )
    .unwrap();
    drop(c);
    let s = h.store();
    let e = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.queue().entry(&Id::new("q-v1").unwrap())
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        (
            e.event_sequence,
            e.revision,
            e.partition.clone(),
            e.last_error.clone()
        ),
        (2, 1, None, None)
    );
    assert_eq!(
        (e.cancel_requested, e.awaiting_eligibility, e.failed_at_ms),
        (false, false, None)
    );
    // A failed delivery is backfilled with a failure time so it keeps its inspection position.
    let failed = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.queue().entry(&Id::new("q-failed").unwrap())
    })
    .unwrap()
    .unwrap();
    assert_eq!(
        (failed.state, failed.failed_at_ms),
        (QueueState::Failed, Some(7))
    );
    let claimed = write(&s, |tx| {
        tx.queue().claim_ready(&ClaimRequest {
            consumer: "work".into(),
            owner: Id::new("w").unwrap(),
            lease_ms: 1_000,
            limit: 10,
        })
    })
    .unwrap();
    assert_eq!(claimed.len(), 1);
    let report = s.compatibility().unwrap();
    assert!(report.store_schema_version >= 3 && report.minimum_writer >= 3);
    drop(s);
    // A build older than the store's reader floor may not even read it: from migration 5 an
    // older reader would misreport the `mcp_client` actor kind as corruption. (A build between
    // the reader and writer floors reads but does not write; see the floor test.)
    match SqliteStore::open_with(h.config(), &through(2)) {
        Err(StorageError::IncompatibleSchema(_)) => {}
        Ok(old) => panic!("an older build opened the store: {:?}", old.info().access),
        Err(other) => panic!("{other}"),
    }
}

#[test]
fn every_shipped_table_is_strict_and_its_foreign_keys_resolve() {
    let h = Harness::new();
    drop(h.store());
    let c = h.raw();
    let tables: Vec<(String, bool)> = c
        .prepare(
            "SELECT name,strict FROM pragma_table_list WHERE schema='main' AND \
            type='table' AND name NOT LIKE 'sqlite_%' AND name NOT LIKE \
            'search_fts_%' ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? == 1)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(tables.len() > 70, "{}", tables.len());
    let mut foreign_keys = 0;
    for (table, strict) in &tables {
        assert!(*strict, "{table} is not STRICT");
        let fks: Vec<(i64, String, String, Option<String>)> = c
            .prepare(&format!(
                "SELECT id,\"table\",\"from\",\"to\" FROM \
                pragma_foreign_key_list('{table}') ORDER BY id,seq"
            ))
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let mut by_id: std::collections::BTreeMap<i64, (String, Vec<Option<String>>)> =
            Default::default();
        for (fid, parent, _, to) in fks {
            let e = by_id.entry(fid).or_insert((parent, Vec::new()));
            e.1.push(to);
        }
        for (parent, to) in by_id.values() {
            foreign_keys += 1;
            // Parent key: named columns, or the parent's primary key when omitted.
            let pk: Vec<String> = c
                .prepare(&format!(
                    "SELECT name FROM pragma_table_info('{parent}') WHERE pk>0 ORDER BY pk"
                ))
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert!(
                !pk.is_empty() || to.iter().all(Option::is_some),
                "{table} -> missing parent {parent}"
            );
            let cols: Vec<String> = to
                .iter()
                .zip(pk.iter().map(Some).chain(std::iter::repeat(None)))
                .map(|(t, p)| t.clone().or_else(|| p.cloned()).expect("parent column"))
                .collect();
            let mut want = cols.clone();
            want.sort();
            // The parent key must be the primary key or exactly one unique index, otherwise
            // SQLite raises "foreign key mismatch" at the first write.
            let mut sorted_pk = pk.clone();
            sorted_pk.sort();
            let unique = sorted_pk == want
                || c.prepare(&format!(
                    "SELECT name FROM pragma_index_list('{parent}') WHERE \"unique\"=1"
                ))
                .unwrap()
                .query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .map(|i| i.unwrap())
                .any(|index| {
                    let mut ic: Vec<String> = c
                        .prepare(&format!("SELECT name FROM pragma_index_info('{index}')"))
                        .unwrap()
                        .query_map([], |r| r.get(0))
                        .unwrap()
                        .collect::<Result<_, _>>()
                        .unwrap();
                    ic.sort();
                    ic == want
                });
            assert!(
                unique,
                "{table} -> {parent}({cols:?}) is not a unique parent key"
            );
        }
    }
    assert!(foreign_keys > 80, "{foreign_keys}");
    let s = h.store();
    assert!(s.integrity_check().unwrap().ok());
    // Foreign keys are enforced on store connections: an orphan receipt is refused.
    let orphan = s.with_writer_connection(|c| {
        db(c.execute(
            "INSERT INTO command_receipts VALUES('nobody','s','k','x','d',NULL,'{}',1)",
            [],
        ))
    });
    assert!(
        matches!(orphan, Err(StorageError::InvalidRecord(_))),
        "{orphan:?}"
    );
}

/// This build's migrations up to and including `version` (versions may have gaps).
#[test]
fn parallel_migrations_adopt_exact_code_intelligence_branch_stores() {
    for previous in [64, 65] {
        let h = Harness::new();
        let mut legacy = through(63);
        legacy.push(Migration {
            version: 64,
            minimum_reader: 57,
            minimum_writer: 63,
            ..MIGRATIONS[66]
        });
        if previous == 65 {
            legacy.push(Migration {
                version: 65,
                minimum_reader: 57,
                minimum_writer: 65,
                ..MIGRATIONS[67]
            });
        }
        drop(SqliteStore::open_with(h.config(), &legacy).unwrap());
        let conn = h.raw();
        conn.execute(
            "INSERT INTO analysis_runs VALUES('prior-analysis','operation','project',?1,?1,7,1,'{}')",
            ["a".repeat(64)],
        )
        .unwrap();
        if previous == 65 {
            conn.execute(
                r#"INSERT INTO database_sensitive_policies VALUES('',NULL,'{"prior":true}')"#,
                [],
            )
            .unwrap();
        }
        drop(conn);
        let store = h.store();
        assert!(store.integrity_check().unwrap().problems.is_empty());
        drop(store);
        let conn = h.raw();
        let ledger = super::migrations::ledger(&conn).unwrap();
        assert_eq!(ledger.len(), MIGRATIONS.len());
        for (applied, canonical) in ledger.iter().zip(MIGRATIONS) {
            assert_eq!(applied.version, canonical.version);
            assert_eq!(applied.checksum, canonical.checksum());
        }
        assert_eq!(
            conn.query_row("SELECT id FROM analysis_runs", [], |row| row
                .get::<_, String>(0))
                .unwrap(),
            "prior-analysis"
        );
        assert_eq!(
            conn.query_row(
                "SELECT count(*) FROM database_sensitive_policies WHERE json_extract(policy_json,'$.prior')=1",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap(),
            i64::from(previous == 65)
        );
    }
}

fn through(version: i64) -> Vec<Migration> {
    MIGRATIONS
        .iter()
        .copied()
        .filter(|m| m.version <= version)
        .collect()
}

/// Tables migration 52 drops: migration 1 created them and no build ever wrote them.
const UNWRITTEN_TABLES: [&str; 30] = [
    "approvals",
    "provider_connections",
    "provider_models",
    "routing_cursors",
    "router_availability",
    "price_snapshots",
    "published_prices",
    "price_overrides",
    "inference_requests",
    "provider_attempts",
    "tool_calls",
    "session_events",
    "resource_grants",
    "usage_entries",
    "attempt_costs",
    "budget_reservations",
    "documents",
    "extractions",
    "knowledge_entries",
    "knowledge_links",
    "knowledge_revisions",
    "knowledge_tags",
    "knowledge_shares",
    "search_chunks",
    "chunk_vectors",
    "search_fts",
    "import_mappings",
    "maintenance_operations",
    "github_issue_intake",
    "review_source_evidence",
];

#[test]
fn upgraded_store_drops_unwritten_tables_keeps_rebuilt_rows_and_indexes_capability_reads() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(51)).unwrap());
    h.raw()
        .execute_batch(
            "INSERT INTO actors VALUES('human-a','human','Human');
             \
                INSERT INTO projects VALUES('project-a','A','Active',1,1,\
                1);
             INSERT INTO work_items(id,project_id,kind,title,\
                priority,manual_order,revision,scope_revision,created_at,\
                brief_json)
               VALUES('feature-a','project-a','feature','F',\
                1,0,1,1,1,'{}');
             INSERT INTO feature_plans(feature_id,\
                revision,approved_plan_json,approved_by,approved_at,pending_plan_json,\
                pending_revision)
               VALUES('feature-a',3,'{\"a\":1}',\
                'human-a',5,'{\"b\":2}',4);
             INSERT INTO conversations \
                VALUES('conv-a','feature-a',0);
             INSERT INTO sessions(id,\
                conversation_id,agent_id,root_id,context_epoch,revision,project_id,\
                created_at)
               VALUES('session-a','conv-a','human-a',\
                'feature-a',0,1,'project-a',1);
             INSERT INTO \
                transcript_chunks(session_id,seq,kind,payload_json,entry_id,batch_id,\
                context_epoch,actor_id,created_at)
               VALUES('session-a',1,\
                'Message','{\"text\":\"kept\"}','entry-a','batch-a',2,'human-a',7);",
        )
        .unwrap();
    drop(SqliteStore::open_with(h.config(), MIGRATIONS).unwrap());
    let c = h.raw();
    let exists = |name: &str| -> bool {
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
            [name],
            |r| r.get(0),
        )
        .unwrap()
    };
    for table in UNWRITTEN_TABLES {
        assert!(!exists(table), "{table} survived the upgrade");
    }
    assert!(
        !exists("search_fts_data"),
        "FTS shadow tables go with search_fts"
    );
    let columns = |table: &str| -> Vec<String> {
        let mut s = c
            .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
            .unwrap();
        s.query_map([table], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    assert!(!columns("feature_plans").contains(&"pending_proposal_id".to_owned()));
    assert!(!columns("transcript_chunks").contains(&"provider_attempt_id".to_owned()));
    let plan: (i64, String, String, i64, String, i64) = c
        .query_row(
            "SELECT revision,approved_plan_json,approved_by,approved_at,\
                pending_plan_json,pending_revision FROM feature_plans",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        plan,
        (
            3,
            "{\"a\":1}".into(),
            "human-a".into(),
            5,
            "{\"b\":2}".into(),
            4
        )
    );
    let chunk: (String, String, String, i64, String, i64) = c
        .query_row(
            "SELECT payload_json,entry_id,batch_id,context_epoch,actor_id,created_at \
                FROM transcript_chunks WHERE session_id='session-a' AND seq=1",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        chunk,
        (
            "{\"text\":\"kept\"}".into(),
            "entry-a".into(),
            "batch-a".into(),
            2,
            "human-a".into(),
            7
        )
    );
    assert!(exists("transcript_entry_identity"));
    let violations: i64 = c
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(violations, 0);
    // The capability read is served by the new index, with no table scan.
    let plan = c
        .prepare(
            "EXPLAIN QUERY PLAN SELECT id FROM operations WHERE capability=?1 \
             AND state IN(SELECT value FROM json_each(?2)) AND (?3 IS NULL OR id>?3) \
             ORDER BY id LIMIT ?4",
        )
        .unwrap()
        .query_map(params!["x", "[\"Pending\"]", None::<String>, 10], |r| {
            r.get::<_, String>(3)
        })
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
        .join("\n");
    assert!(
        plan.contains("SEARCH operations USING COVERING INDEX operations_capability_state"),
        "{plan}"
    );
}

/// Migration 54 on a store with history: Knowledge tallies count the existing deliveries,
/// lesson events and open challenges, and each MCP server's catalog moves out of its scope's
/// configuration into its own namespace, leaving the configuration without catalogs.
#[test]
fn upgrade_counts_knowledge_tallies_and_moves_each_mcp_catalog_apart() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(53)).unwrap());
    let catalog = |name: &str| {
        json!({"capabilities": [{"id": format!("mcp-{name}"), "kind": "tool"}],
            "schemas": {format!("schema-{name}"): {"type": "object"}},
            "resource_uris": {}})
    };
    let server = |name: &str| {
        let mut server = json!({"public": {"id": name, "name": name},
            "transport": {"kind": "Http"}});
        for (key, value) in catalog(name).as_object().unwrap() {
            server[key] = value.clone();
        }
        server
    };
    let blob = json!({"servers": [server("srv-a"), server("srv-b")]}).to_string();
    h.raw()
        .execute_batch(&format!(
            "INSERT INTO actors VALUES('human-a','human','Human');
             \
                INSERT INTO projects VALUES('project-a','A','Active',1,1,\
                1);
             INSERT INTO work_items(id,project_id,kind,title,\
                priority,manual_order,revision,scope_revision,created_at,\
                brief_json)
               VALUES('feature-a','project-a','feature','F',\
                1,0,1,1,1,'{{}}');
             INSERT INTO conversations \
                VALUES('conv-a','feature-a',0);
             INSERT INTO conversations \
                VALUES('conv-b','feature-a',0);
             INSERT INTO sessions(id,\
                conversation_id,agent_id,root_id,context_epoch,revision,project_id,\
                created_at)
               VALUES('session-a','conv-a','human-a',\
                'feature-a',0,1,'project-a',1);
             INSERT INTO sessions(id,\
                conversation_id,agent_id,root_id,context_epoch,revision,project_id,\
                created_at)
               VALUES('session-b','conv-b','human-a',\
                'feature-a',0,1,'project-a',1);
             INSERT INTO \
                knowledge_entities(id,scope_key,revision,label,entity_type,aliases_json,\
                canonical_key,author_id,created_at,updated_at)
               \
                VALUES('entity-a','workspace',1,'Habits','topic','[]','topic|habits',\
                'human-a',1,1);
             INSERT INTO knowledge_claims(id,scope_key,\
                revision,kind,entry_kind,lifecycle,subject_id,predicate,author_id,\
                created_at,updated_at,body_json)
               VALUES('claim-a',\
                'workspace',1,'Fact','Fact','Active','entity-a','states','human-a',1,1,\
                '{{}}');
             INSERT INTO knowledge_deliveries \
                VALUES('session-a','claim-a',1,5),('session-a','claim-a',2,9),\
                ('session-b','claim-a',1,7);
             INSERT INTO \
                knowledge_lesson_events(claim_id,event_key,source,actor_id,at,\
                write_id)
               VALUES('claim-a','Prompt|1','Prompt','human-a',\
                1,'w1'),('claim-a','Prompt|2','Prompt','human-a',2,'w2');
             \
                INSERT INTO knowledge_challenges(id,claim_id,state,reason,evidence_json,\
                author_id,opened_at,resolved_at,resolved_by,resolution)
               \
                VALUES('ch-1','claim-a','Open','r','[]','human-a',1,NULL,NULL,\
                NULL),
                     ('ch-2','claim-a','Retired','r','[]',\
                'human-a',1,2,'human-a','done');
             INSERT INTO \
                configuration_revisions VALUES('workspace','outgoing_mcp',2,1,\
                '{blob}');
             INSERT INTO effective_configuration \
                VALUES('workspace','outgoing_mcp',2);"
        ))
        .unwrap();
    let s = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
    let id = |s: &str| Id::new(s).unwrap();
    let tally = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.knowledge().knowledge_claim_tally(&id("claim-a"))
    })
    .unwrap();
    assert_eq!(tally.lesson_events, 2);
    assert_eq!(tally.open_challenges, 1);
    assert_eq!(
        (tally.deliveries.sessions, tally.deliveries.last_at_ms),
        (2, Some(9))
    );
    // The triggers keep the tallies current for later writes.
    write(&s, move |tx| {
        tx.knowledge()
            .record_knowledge_delivery(&id("session-b"), &id("claim-a"), 2, 11)?;
        let mut challenge = tx.knowledge().knowledge_challenge(&id("ch-1"))?.unwrap();
        challenge.state = "Upheld".into();
        challenge.resolved_at_ms = Some(12);
        challenge.resolved_by = Some(ActorId(id("human-a")));
        challenge.resolution = Some("kept".into());
        tx.knowledge().put_knowledge_challenge(&challenge)
    })
    .unwrap();
    let tally = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.knowledge().knowledge_claim_tally(&id("claim-a"))
    })
    .unwrap();
    assert_eq!(tally.open_challenges, 0);
    assert_eq!(
        (tally.deliveries.sessions, tally.deliveries.last_at_ms),
        (2, Some(11))
    );
    let configuration = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.configuration()
            .current(&ConfigScope::Workspace, "outgoing_mcp")
    })
    .unwrap()
    .unwrap();
    assert_eq!(configuration.revision, 3);
    assert_eq!(
        configuration.body,
        json!({"servers": [
            {"public": {"id": "srv-a", "name": "srv-a"}, "transport": {"kind": "Http"}},
            {"public": {"id": "srv-b", "name": "srv-b"}, "transport": {"kind": "Http"}}]})
    );
    for name in ["srv-a", "srv-b"] {
        let moved = read_snapshot(&s, &ReadOptions::default(), |r| {
            r.configuration()
                .current(&ConfigScope::Workspace, &format!("outgoing_mcp/{name}"))
        })
        .unwrap()
        .unwrap();
        let mut expected = catalog(name);
        expected["retired"] = json!({});
        assert_eq!((moved.revision, moved.body), (2, expected));
    }
}

/// Migration 62 on a store with skills and lessons already in it: every existing row is kept,
/// no revision has a link, and a link between an existing revision and lesson is then recorded
/// and read from both sides. A link to a lesson or revision that does not exist is refused.
#[test]
fn upgrade_adds_revision_lesson_links_beside_existing_skills_and_lessons() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(61)).unwrap());
    let has_table = |name: &str| -> bool {
        h.raw()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name=?1)",
                [name],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert!(!has_table("instruction_revision_lessons"));
    h.raw()
        .execute_batch(
            "INSERT INTO actors VALUES('human-a','human','Human');
             \
                INSERT INTO knowledge_entities(id,scope_key,revision,label,entity_type,\
                aliases_json,canonical_key,author_id,created_at,\
                updated_at)
               VALUES('entity-a','workspace',1,'Habits',\
                'topic','[]','topic|habits','human-a',1,1);
             INSERT INTO \
                knowledge_claims(id,scope_key,revision,kind,entry_kind,lifecycle,\
                subject_id,predicate,author_id,created_at,updated_at,body_json,\
                rule_state,lesson_source)
               VALUES('lesson-a','workspace',\
                1,'Lesson','Lesson','Active','entity-a','lesson','human-a',1,1,'{}',\
                'Candidate','Prompt');
             INSERT INTO instructions(id,kind,\
                name,scope_key,project_id,origin,root_path,source_path,latest_revision,\
                active_revision,enabled,present,version,created_at,updated_at,\
                confined_project_id)
               VALUES('skill-a','Skill','deploy',\
                'workspace',NULL,'Harness','/r','/r/skill-a',2,2,1,1,1,0,0,\
                NULL);
             INSERT INTO instruction_revisions(instruction_id,\
                revision,content_json,content_digest,state,author,origin_json,\
                resources_json,applicability_json,created_at)
               \
                VALUES('skill-a',1,'{}',replace(hex(zeroblob(32)),'0','a'),'Approved',\
                'human-a','{}','[]','[]',0),
                     ('skill-a',2,'{}',\
                replace(hex(zeroblob(32)),'0','b'),'Approved','human-a','{}','[]','[]',\
                0);",
        )
        .unwrap();
    let s = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
    assert!(has_table("instruction_revision_lessons"));
    let id = |s: &str| Id::new(s).unwrap();
    let (skill, lesson) = (id("skill-a"), id("lesson-a"));
    let existing = read_snapshot(&s, &ReadOptions::default(), |r| {
        let revisions = r.instructions().instruction_revisions(&skill, None, 10)?;
        let linked = r.instructions().instruction_revision_lessons(&skill, 2)?;
        let by_lesson = r
            .instructions()
            .lesson_instruction_revisions(&lesson, None, 10)?;
        Ok((revisions.len(), linked, by_lesson))
    })
    .unwrap();
    assert_eq!(existing, (2, Vec::new(), Vec::new()));
    let (link_skill, link_lesson) = (skill.clone(), lesson.clone());
    write(&s, move |tx| {
        tx.instructions().link_instruction_revision_lessons(
            &link_skill,
            2,
            std::slice::from_ref(&link_lesson),
        )?;
        tx.instructions()
            .link_instruction_revision_lessons(&link_skill, 1, &[link_lesson])
    })
    .unwrap();
    let (by_revision, by_lesson) = read_snapshot(&s, &ReadOptions::default(), |r| {
        Ok((
            r.instructions().instruction_revision_lessons(&skill, 2)?,
            r.instructions()
                .lesson_instruction_revisions(&lesson, None, 10)?,
        ))
    })
    .unwrap();
    assert_eq!(by_revision, vec![lesson.clone()]);
    assert_eq!(by_lesson, vec![(skill.clone(), 1), (skill.clone(), 2)]);
    let after_first = read_snapshot(&s, &ReadOptions::default(), |r| {
        r.instructions()
            .lesson_instruction_revisions(&lesson, Some((&skill, 1)), 10)
    })
    .unwrap();
    assert_eq!(after_first, vec![(skill.clone(), 2)]);
    for (item, number, named) in [
        ("skill-a", 2, "no-such-lesson"),
        ("skill-a", 3, "lesson-a"),
        ("no-skill", 1, "lesson-a"),
    ] {
        let (item, named) = (id(item), id(named));
        assert!(
            write(&s, move |tx| tx
                .instructions()
                .link_instruction_revision_lessons(&item, number, &[named]))
            .is_err(),
            "{number}"
        );
    }
}

#[test]
fn upgrade_refuses_to_drop_a_table_that_holds_a_row() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(51)).unwrap());
    h.raw()
        .execute("INSERT INTO routing_cursors VALUES('pool',1,1)", [])
        .unwrap();
    assert!(SqliteStore::open_with(h.config(), MIGRATIONS).is_err());
    let c = h.raw();
    let version: i64 = c
        .query_row("SELECT max(version) FROM schema_migrations", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(version, 51);
    let kept: i64 = c
        .query_row("SELECT count(*) FROM routing_cursors", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 1);
}

/// Prepared statements SQLite still holds on `c`. A cached statement stays prepared until the
/// cache evicts it.
fn live_statements(c: &Connection) -> usize {
    let mut n = 0;
    // SAFETY: `c.handle()` is a valid open handle while `c` is borrowed, and sqlite3_next_stmt
    // only walks the connection's statement list (a null start returns the first statement).
    let mut stmt = unsafe { rusqlite::ffi::sqlite3_next_stmt(c.handle(), std::ptr::null_mut()) };
    while !stmt.is_null() {
        n += 1;
        // SAFETY: as above; `stmt` came from this connection's statement list.
        stmt = unsafe { rusqlite::ffi::sqlite3_next_stmt(c.handle(), stmt) };
    }
    n
}

#[test]
fn writer_and_reader_connections_keep_hundreds_of_cached_statements() {
    let h = Harness::new();
    drop(h.store());
    let path = h.root.join(DATABASE_FILE);
    for role in [conn::Role::Writer, conn::Role::Reader] {
        let c = conn::open(&path, role, Duration::from_secs(1)).unwrap();
        let before = live_statements(&c);
        for i in 0..300 {
            c.prepare_cached(&format!("SELECT {i}")).unwrap();
        }
        // rusqlite's default cache of 16 would keep only the last 16 of these prepared.
        assert_eq!(live_statements(&c) - before, 300);
    }
    let writer = conn::open(&path, conn::Role::Writer, Duration::from_secs(1)).unwrap();
    let limit: i64 = writer
        .pragma_query_value(None, "journal_size_limit", |r| r.get(0))
        .unwrap();
    assert_eq!(limit, conn::JOURNAL_SIZE_LIMIT_BYTES);
}

#[test]
fn shipped_migrations_increase_and_settings_apply_on_top() {
    assert!(MIGRATIONS.windows(2).all(|w| w[0].version < w[1].version));
    let settings = MIGRATIONS
        .iter()
        .find(|m| m.version == 4)
        .expect("settings migration");
    assert_eq!(
        settings.checksum(),
        MIGRATION_0004_SHA256,
        "an applied migration was edited"
    );
    // Applying a migration overwrites the store's writer floor, so declared floors may never
    // decrease: a later migration would otherwise re-admit writers an earlier one refused.
    assert!(
        MIGRATIONS
            .windows(2)
            .all(|w| w[0].minimum_writer <= w[1].minimum_writer),
        "a shipped migration lowers the writer floor"
    );
    let highest_floor = MIGRATIONS.iter().map(|m| m.minimum_writer).max().unwrap();
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(2)).unwrap());
    // Upgrade one shipped migration at a time: the store floor tracks the highest floor declared
    // so far and never decreases.
    let mut floor = 0;
    for m in MIGRATIONS.iter().filter(|m| m.version > 2) {
        let s = SqliteStore::open_with(h.config(), &through(m.version)).unwrap();
        let report = s.compatibility().unwrap();
        let declared = through(m.version)
            .iter()
            .map(|applied| applied.minimum_writer)
            .max()
            .unwrap();
        assert_eq!(
            (report.store_schema_version, report.minimum_writer),
            (m.version, declared),
            "after migration {}",
            m.version
        );
        assert!(
            report.minimum_writer >= floor,
            "after migration {}",
            m.version
        );
        floor = report.minimum_writer;
    }
    let s = h.store();
    let report = s.compatibility().unwrap();
    assert_eq!(
        report.store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
    assert_eq!(
        report.minimum_writer, highest_floor,
        "the store keeps the highest declared writer floor"
    );
    let authority = MIGRATIONS
        .iter()
        .find(|m| m.version == 5)
        .expect("authority migration");
    assert_eq!(
        authority.checksum(),
        MIGRATION_0005_SHA256,
        "an applied migration was edited"
    );
    assert_eq!(authority.minimum_writer, 5);
    assert!(report.migrations.iter().any(|m| m.version == 4));
    drop(s);
    assert_eq!(version_and_ledger(&h, "configuration_proposals").0, 1);
}

// Fixture migrations never ship in MIGRATIONS, so they record no checksum.
const EXTRA: Migration = Migration {
    version: 3,
    minimum_reader: 1,
    minimum_writer: 3,
    sql: "CREATE TABLE fixture_extra(id TEXT PRIMARY KEY) STRICT;",
    expected_sha256: "",
    rebuilds_tables: false,
};
const BROKEN: Migration = Migration {
    version: 4,
    minimum_reader: 1,
    minimum_writer: 4,
    sql: "CREATE TABLE fixture_partial(id TEXT PRIMARY KEY) STRICT; INSERT INTO \
        no_such_table VALUES(1);",
    expected_sha256: "",
    rebuilds_tables: false,
};
/// Leaves a (deferred) foreign-key violation behind: the in-transaction check must refuse it.
const DANGLING: Migration = Migration {
    version: 4,
    minimum_reader: 1,
    minimum_writer: 4,
    sql: "CREATE TABLE fixture_dangling(id TEXT PRIMARY KEY) STRICT; PRAGMA \
        defer_foreign_keys=ON; INSERT INTO command_receipts VALUES('nobody','s',\
        'k','x','d',NULL,'{}',1);",
    expected_sha256: "",
    rebuilds_tables: false,
};

fn version_and_ledger(h: &Harness, table: &str) -> (i64, i64, i64) {
    h.raw()
        .query_row(
            "SELECT (SELECT count(*) FROM sqlite_schema WHERE name=?1),(SELECT \
                schema_version FROM store_meta),(SELECT count(*) FROM schema_migrations)",
            [table],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

/// The DW-F8 feature migrations, canonically 71–77, as a published DW-F8 ledger numbered them:
/// the five document migrations after 63 (base 63), or all seven after main's 66 (base 66).
pub(super) fn feature_document_migrations(base: i64, count: usize) -> Vec<Migration> {
    let mut migrations = through(base);
    migrations.extend(
        MIGRATIONS[70..70 + count]
            .iter()
            .map(|migration| Migration {
                version: migration.version - 70 + base,
                minimum_reader: if base == 63 { 57 } else { 66 },
                minimum_writer: migration.version - 70 + base,
                ..*migration
            }),
    );
    migrations
}

/// The store schema, so a reconciled ledger can be compared with a store built in order.
fn schema_definitions(conn: &Connection) -> Vec<(String, String, Option<String>)> {
    let mut statement = conn
        .prepare("SELECT type,name,sql FROM sqlite_schema ORDER BY type,name")
        .unwrap();
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn published_feature_document_prefixes_converge_without_rewriting_evidence() {
    let canonical_schema = {
        let fresh = Harness::new();
        drop(fresh.store());
        schema_definitions(&fresh.raw())
    };
    for (base, published) in [(63, 5), (66, 7)] {
        for count in 1..=published {
            feature_document_prefix_converges(base, count, &canonical_schema);
        }
    }
}

fn feature_document_prefix_converges(
    base: i64,
    count: usize,
    canonical_schema: &[(String, String, Option<String>)],
) {
    {
        let h = Harness::new();
        let mut config = h.config();
        config.app_build = "document-feature".into();
        let legacy =
            SqliteStore::open_with(config, &feature_document_migrations(base, count)).unwrap();
        let id = |name| Id::new(name).unwrap();
        write(&legacy, move |tx| {
            let digest = "a".repeat(64);
            let generation = "branch-blob".to_owned();
            let owner = tx.store().host_actor.clone();
            tx.artifacts()
                .put_blob(&digest, 4, &generation, "blobs/fixture")?;
            tx.artifacts().insert_artifact(&StoredArtifact {
                id: id("branch-document"),
                origin_project_id: None,
                origin_work_id: None,
                title: "Saved document".into(),
                revision: 1,
                scope: ArtifactScope::Workspace,
                owner: Some(owner),
                retention: ArtifactRetention::Explicit,
                scope_revision: 1,
                reference_revision: 1,
                current_version_id: None,
                state: ArtifactState::Live,
                created_at_ms: T0,
                provenance: json!({}),
            })?;
            tx.artifacts().insert_version(&StoredVersion {
                id: id("branch-version"),
                artifact_id: id("branch-document"),
                version_no: 1,
                blob_digest: digest,
                byte_count: 4,
                blob_generation: generation,
                media_type: "text/plain".into(),
                created_at_ms: T0,
                deleted_at_ms: None,
                source: json!({}),
            })
        })
        .unwrap();
        drop(legacy);
        let conn = h.raw();
        conn.execute_batch(
            "INSERT INTO document_retrieval_preferences VALUES('branch-document',0);
             INSERT INTO document_extractions VALUES('branch-extraction','branch-version',1,
                replace(hex(zeroblob(32)),'0','a'),'{}',1);
             INSERT INTO document_extracted_blocks VALUES('branch-block','branch-extraction',0,
                'retained migration marker','{}','[]');
             INSERT INTO document_index_versions(version_id,latest_operation,stage,published_generation,published_revision)
                VALUES('branch-version','branch-index','Ready','branch-generation',1);",
        ).unwrap();
        if count >= 3 {
            conn.execute(
                "INSERT INTO document_embedding_runs(run_id,extraction_id,configuration_digest)
                 VALUES('branch-embedding','branch-extraction',replace(hex(zeroblob(32)),'0','b'))",
                [],
            )
            .unwrap();
        }
        if count >= 4 {
            conn.execute(
                "INSERT INTO document_extraction_keys VALUES('branch-version','branch-key','branch-extraction','[]')",
                [],
            ).unwrap();
        }
        if count >= 5 {
            conn.execute(
                "UPDATE document_index_versions SET published_at=123 WHERE version_id='branch-version'",
                [],
            ).unwrap();
        }
        let before = migrations::ledger(&conn).unwrap();
        drop(conn);
        let upgraded = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
        let after = upgraded.compatibility().unwrap().migrations;
        assert_eq!(after.len(), MIGRATIONS.len());
        let base = base as usize;
        assert_eq!(&after[..base], &before[..base]);
        for old in &before[base..] {
            let moved = old.version - base as i64 + 70;
            let canonical = &after[(moved - 1) as usize];
            assert_eq!(canonical.version, moved);
            assert_eq!(canonical.checksum, old.checksum);
            assert_eq!(canonical.app_build, "document-feature");
            assert_eq!(canonical.applied_at_ms, old.applied_at_ms);
        }
        for main in &MIGRATIONS[base..70] {
            assert_eq!(after[(main.version - 1) as usize].checksum, main.checksum());
        }
        for remaining in &MIGRATIONS[70 + count..] {
            assert_eq!(
                after[(remaining.version - 1) as usize].checksum,
                remaining.checksum()
            );
        }
        let conn = h.raw();
        assert_eq!(schema_definitions(&conn), canonical_schema);
        let text: String = conn
            .query_row(
                "SELECT text FROM document_extracted_blocks WHERE id='branch-block'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(text, "retained migration marker");
        let lexical: i64 = conn.query_row(
            "SELECT count(*) FROM document_lexical_fts WHERE document_lexical_fts MATCH 'marker'",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(lexical, 1);
        if count >= 3 {
            let retained: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM document_embedding_runs WHERE run_id='branch-embedding')",
                [], |row| row.get(0),
            ).unwrap();
            assert!(retained);
        }
        if count >= 4 {
            let key: String = conn.query_row(
                "SELECT identity_key FROM document_extraction_keys WHERE extraction_id='branch-extraction'",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(key, "branch-key");
        }
        if count >= 5 {
            let published: i64 = conn.query_row(
                "SELECT published_at FROM document_index_versions WHERE version_id='branch-version'",
                [], |row| row.get(0),
            ).unwrap();
            assert_eq!(published, 123);
        }
        drop(conn);
        drop(upgraded);
        let reopened = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
        assert_eq!(reopened.compatibility().unwrap().migrations, after);
    }
}

/// The registrar admits historical operations at their original negotiated revision.
#[test]
fn feature_ledger_reconciliation_retains_operation_receipt_event_and_job_revisions() {
    for base in [63, 66] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &feature_document_migrations(base, 2)).unwrap());
        let conn = h.raw();
        let actor: String = conn
            .query_row("SELECT id FROM actors ORDER BY id LIMIT 1", [], |r| {
                r.get(0)
            })
            .unwrap();
        for (id, operation, revision) in [
            ("op-dream", "dreaming.run", 9),
            ("op-document", "documents.read", 13),
            ("op-database", "database.read", 9),
        ] {
            conn.execute(
                "INSERT INTO operations(id,capability,schema_version,args_digest,payload_json,\
                    state,revision,created_at) VALUES(?1,?2,?3,'digest','{}','Completed',1,0)",
                params![id, operation, revision],
            )
            .unwrap();
            let result = json!({"contract": "fixture", "schemaRevision": revision}).to_string();
            conn.execute(
                "INSERT INTO command_receipts(actor_id,scope_key,idempotency_key,command_kind,\
                    payload_digest,operation_id,result_json,created_at) \
                    VALUES(?1,'scope',?2,?3,'digest',?2,?4,0)",
                params![actor, id, operation, result],
            )
            .unwrap();
            let payload = json!({"operation": operation, "schemaRevision": revision}).to_string();
            conn.execute(
                "INSERT INTO events(id,actor_id,aggregate_kind,aggregate_id,aggregate_revision,\
                    kind,created_at,payload_json) VALUES(?1,?2,'command',?4,1,'CommandDecided',0,?3)",
                params![format!("event-{id}"), actor, payload, id],
            )
            .unwrap();
        }
        // A purged receipt keeps only its contract, revision and purge outcome.
        conn.execute(
            "INSERT INTO command_receipts(actor_id,scope_key,idempotency_key,command_kind,\
                payload_digest,result_json,created_at) VALUES(?1,'scope','purged-dream',\
                'dreaming.run','digest',?2,0)",
            params![
                actor,
                json!({"contract": "fixture", "schemaRevision": 9, "purged": {}}).to_string()
            ],
        )
        .unwrap();
        let schema = devworks_core::services::jobs::argument_schema(
            "dreaming.run",
            devworks_core::registry::SchemaRevision(9),
        )
        .unwrap();
        let saved = json!({"kind": "Native", "capabilityId": "dreaming-run",
            "arguments": {"schema": schema, "value": {"scope": {"kind": "Workspace"}}}});
        conn.execute(
            "INSERT INTO schedules(id,revision,title,kind,schedule_json,timezone,definition_json,\
                enabled,authorized,activated_epoch,anchor_at,created_at,updated_at,project_epoch) \
                VALUES('nightly',1,'Nightly Dreaming','Native','{}','UTC',?1,1,1,0,0,0,0,0)",
            [devworks_core::jcs::canonicalize(&saved).unwrap()],
        )
        .unwrap();
        drop(conn);
        drop(SqliteStore::open_with(h.config(), MIGRATIONS).unwrap());
        let conn = h.raw();
        let purged: i64 = conn
            .query_row(
                "SELECT json_extract(result_json,'$.schemaRevision') FROM command_receipts \
                    WHERE idempotency_key='purged-dream'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(purged, 9, "{base}");
        let job: String = conn
            .query_row(
                "SELECT definition_json FROM schedules WHERE id='nightly'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let job: serde_json::Value = serde_json::from_str(&job).unwrap();
        assert_eq!(
            job["arguments"]["schema"],
            serde_json::to_value(&schema).unwrap()
        );
        for (id, expected) in [("op-dream", 9), ("op-document", 13), ("op-database", 9)] {
            let stored: (Option<i64>, Option<i64>, Option<i64>) = conn
                .query_row(
                    "SELECT (SELECT schema_version FROM operations WHERE id=?1),\
                        (SELECT json_extract(result_json,'$.schemaRevision') FROM command_receipts \
                            WHERE idempotency_key=?1),\
                        (SELECT json_extract(payload_json,'$.schemaRevision') FROM events \
                            WHERE aggregate_id=?1)",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap();
            assert_eq!(
                stored,
                (Some(expected), Some(expected), Some(expected)),
                "{base} {id}"
            );
        }
    }
}

#[test]
fn original_f8_dream_command_replays_after_migration_with_the_same_request_key() {
    use devworks_core::services::{UseCases, dreaming::DreamingService};
    let h = Harness::new();
    let original = SqliteStore::open_with(h.config(), &feature_document_migrations(66, 6)).unwrap();
    seed(&original);
    let authority = Granting(Mutex::new(Authorization::direct()));
    let cases = UseCases::new().with_dreaming(Arc::new(DreamingService::new(h.ids.clone())));
    let submit = |store: &SqliteStore, revision: u32, key: &str| {
        let gateway = Gateway {
            authority: &authority,
            store,
            ids: h.ids.as_ref(),
        };
        let frame = json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":revision,
            "requestKey":key,"body":{"kind":"dreaming.run",
            "scope":{"kind":"Workspace"},"expectedSettingsRevision":"1"}});
        cases
            .command_with(
                &gateway,
                &ctx(store),
                "dreaming.run",
                frame.to_string().as_bytes(),
                WriteOptions::fixture(),
            )
            .unwrap()
    };
    let CommandReply::Recorded {
        receipt,
        replayed: false,
        ..
    } = submit(&original, 9, "original-f8-run")
    else {
        panic!("the original installer command was not recorded")
    };
    assert!(
        !matches!(receipt.decision, DomainDecision::Refused { .. }),
        "{receipt:?}"
    );
    drop(original);
    let upgraded = h.store();
    let replay = submit(&upgraded, 9, "original-f8-run");
    assert!(
        matches!(replay, CommandReply::Recorded { receipt: saved, replayed:true, .. } if serde_json::to_value(&saved).unwrap() == serde_json::to_value(&receipt).unwrap())
    );
    assert!(matches!(
        submit(&upgraded, 24, "original-f8-run"),
        CommandReply::Rejected {
            code: Rejection::IdempotencyConflict,
            ..
        }
    ));

    // Older main binaries already rewrote this metadata on F8 upgrade. Its original
    // fingerprint still proves which wire envelope committed the receipt.
    h.raw().execute("UPDATE command_receipts SET result_json=json_set(result_json,'$.schemaRevision',24) WHERE idempotency_key='original-f8-run'", []).unwrap();
    assert!(matches!(
        submit(&upgraded, 9, "original-f8-run"),
        CommandReply::Recorded { replayed: true, .. }
    ));
    assert!(matches!(
        submit(&upgraded, 24, "original-f8-run"),
        CommandReply::Rejected {
            code: Rejection::IdempotencyConflict,
            ..
        }
    ));
    assert!(matches!(
        submit(&upgraded, 24, "original-main-run"),
        CommandReply::Recorded {
            replayed: false,
            ..
        }
    ));
    assert!(matches!(
        submit(&upgraded, 9, "original-main-run"),
        CommandReply::Rejected {
            code: Rejection::IdempotencyConflict,
            ..
        }
    ));
    assert!(matches!(
        submit(&upgraded, 24, "original-main-run"),
        CommandReply::Recorded { replayed: true, .. }
    ));
}

#[test]
fn both_f8_ledgers_refuse_a_missing_declared_document_index_without_writes() {
    for base in [63, 66] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &feature_document_migrations(base, 5)).unwrap());
        h.raw()
            .execute_batch(
                "DROP INDEX document_embedding_preparation_source;
            INSERT INTO actors VALUES('f8-witness','human','Original owner')",
            )
            .unwrap();
        let before = file_digest(&h);
        assert!(
            matches!(SqliteStore::open(h.config()), Err(StorageError::IncompatibleSchema(message)) if message.contains("shipped schema"))
        );
        assert_eq!(file_digest(&h), before);
    }
}

#[test]
fn feature_document_reconciliation_rejects_a_mixed_ledger() {
    for base in [63, 66] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &feature_document_migrations(base, 2)).unwrap());
        let conn = h.raw();
        conn.execute(
            "UPDATE schema_migrations SET checksum=?1 WHERE version=?2",
            params![MIGRATIONS[64].checksum(), base + 2],
        )
        .unwrap();
        let before = migrations::ledger(&conn).unwrap();
        drop(conn);
        assert!(matches!(
            SqliteStore::open_with(h.config(), MIGRATIONS),
            Err(StorageError::IncompatibleSchema(_))
        ));
        assert_eq!(migrations::ledger(&h.raw()).unwrap(), before);
    }
}

#[test]
fn feature_document_migrations_refuse_entries_above_the_deployed_schema() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &through(66)).unwrap());
    let conn = h.raw();
    conn.execute(
        "INSERT INTO schema_migrations (version,checksum,applied_at,app_build) VALUES
            (?1,'unknown',0,'other-branch')",
        [MIGRATIONS.last().unwrap().version + 1],
    )
    .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);

    assert!(matches!(
        SqliteStore::open_with(h.config(), MIGRATIONS),
        Err(StorageError::IncompatibleSchema(_))
    ));
    assert_eq!(version_and_ledger(&h, "document_extractions"), (0, 66, 67));
    assert_eq!(migrations::ledger(&h.raw()).unwrap(), before);
}

#[test]
fn feature_document_reconciliation_rolls_back_all_ledger_and_schema_changes() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &feature_document_migrations(63, 5)).unwrap());
    let conn = h.raw();
    conn.execute("DROP INDEX allocation_claims_project_slot", [])
        .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);
    assert!(SqliteStore::open_with(h.config(), MIGRATIONS).is_err());
    assert_eq!(version_and_ledger(&h, "router_decision_pool"), (0, 68, 68));
    assert_eq!(migrations::ledger(&h.raw()).unwrap(), before);
}

#[test]
fn feature_document_reconciliation_rolls_back_if_the_missing_suffix_fails() {
    for base in [63, 66] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &feature_document_migrations(base, 1)).unwrap());
        let conn = h.raw();
        conn.execute(
            "CREATE TABLE document_lexical_rows (fixture_fault INTEGER)",
            [],
        )
        .unwrap();
        let before = migrations::ledger(&conn).unwrap();
        drop(conn);

        let Err(error) = SqliteStore::open_with(h.config(), MIGRATIONS) else {
            panic!("the conflicting table should fail the lexical migration");
        };
        assert!(
            error.to_string().contains("document_lexical_rows"),
            "{error}"
        );
        assert_eq!(
            version_and_ledger(&h, "analysis_runs"),
            (0, base + 1, base + 1)
        );
        let conn = h.raw();
        assert_eq!(migrations::ledger(&conn).unwrap(), before);
        assert_eq!(
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap(),
            base + 1,
        );
        conn.execute("DROP TABLE document_lexical_rows", [])
            .unwrap();
        drop(conn);
        let upgraded = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
        assert_eq!(
            upgraded.compatibility().unwrap().store_schema_version,
            MIGRATIONS.last().unwrap().version,
        );
    }
}

fn application_entries() -> impl Iterator<Item = &'static Migration> {
    MIGRATIONS[78..82].iter().chain(&MIGRATIONS[70..76])
}

#[test]
fn pending_migrations_upgrade_in_one_transaction_with_one_validation() {
    let h = Harness::new();
    let old = &MIGRATIONS[..MIGRATIONS.partition_point(|m| m.version <= 87)];
    drop(SqliteStore::open_with(h.config(), old).unwrap());
    let pending = &MIGRATIONS[old.len()..];
    // The batch must include a table rebuild, which needs foreign-key enforcement switched off.
    assert!(pending.iter().any(|m| m.rebuilds_tables));
    let conn = h.raw();
    let mut bad = MIGRATIONS.to_vec();
    bad.last_mut().unwrap().sql = "INSERT INTO missing_pending_migration_fixture VALUES (1);";
    assert!(migrations::prepare(&conn, &bad, || "unused".into(), h.now(), "fixture").is_err());
    let meta = migrations::read_meta(&conn).unwrap().unwrap();
    assert_eq!(meta.schema_version, 87);
    assert_eq!(migrations::ledger(&conn).unwrap().len(), old.len());
    assert_eq!(user_version(&conn), 87);
    assert!(
        !conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'hosted_agent_turns')",
                [],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
    assert!(
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, bool>(0))
            .unwrap()
    );

    let before = migrations::VERIFICATIONS.with(std::cell::Cell::get);
    let (meta, _) =
        migrations::prepare(&conn, MIGRATIONS, || "unused".into(), h.now(), "fixture").unwrap();
    assert_eq!(
        migrations::VERIFICATIONS.with(std::cell::Cell::get) - before,
        1
    );
    let latest = MIGRATIONS.last().unwrap();
    assert_eq!(
        (
            meta.schema_version,
            meta.minimum_reader,
            meta.minimum_writer
        ),
        (latest.version, latest.minimum_reader, latest.minimum_writer)
    );
    assert_eq!(user_version(&conn), latest.version);
    assert!(
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, bool>(0))
            .unwrap()
    );
    let ledger = migrations::ledger(&conn).unwrap();
    assert_eq!(ledger.len(), MIGRATIONS.len());
    for (row, migration) in ledger.iter().zip(MIGRATIONS) {
        assert_eq!(
            (row.version, &row.checksum),
            (migration.version, &migration.checksum())
        );
    }
}

fn user_version(conn: &Connection) -> i64 {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap()
}

#[test]
fn a_batch_with_a_table_rebuild_runs_without_foreign_key_actions_and_rejects_orphans() {
    const PARENT: &str = "CREATE TABLE batch_parent(id INTEGER PRIMARY KEY);
        CREATE TABLE batch_child(parent INTEGER NOT NULL REFERENCES batch_parent(id));
        INSERT INTO batch_parent VALUES (1);
        INSERT INTO batch_child VALUES (1);";
    const ORPHAN: &str = "INSERT INTO batch_child VALUES (2);";
    const REBUILD: &str = "CREATE TABLE batch_parent_new(id INTEGER PRIMARY KEY);
        INSERT INTO batch_parent_new SELECT id FROM batch_parent;
        DROP TABLE batch_parent;
        ALTER TABLE batch_parent_new RENAME TO batch_parent;";
    // With enforcement on, dropping the referenced parent fails.
    let premise = Connection::open_in_memory().unwrap();
    premise.pragma_update(None, "foreign_keys", true).unwrap();
    premise.execute_batch(PARENT).unwrap();
    assert!(premise.execute_batch(REBUILD).is_err());

    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), MIGRATIONS).unwrap());
    let conn = h.raw();
    let latest = MIGRATIONS.last().unwrap();
    let extra = |offset: i64, sql: &'static str, rebuilds_tables: bool| Migration {
        version: latest.version + offset,
        minimum_reader: latest.minimum_reader,
        minimum_writer: latest.minimum_writer,
        sql,
        expected_sha256: "",
        rebuilds_tables,
    };
    let enforced = |conn: &Connection| {
        conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, bool>(0))
            .unwrap()
    };

    // Enforcement is off for the whole batch, so only the final check can catch the orphan.
    let mut orphaned = MIGRATIONS.to_vec();
    orphaned.extend([
        extra(1, PARENT, false),
        extra(2, ORPHAN, false),
        extra(3, REBUILD, true),
    ]);
    let Err(error) = migrations::prepare(&conn, &orphaned, || "unused".into(), h.now(), "fixture")
    else {
        panic!("an orphaned row must fail the post-migration check");
    };
    assert!(
        error.to_string().contains("foreign-key violations"),
        "{error}"
    );
    let meta = migrations::read_meta(&conn).unwrap().unwrap();
    assert_eq!(meta.schema_version, latest.version);
    assert_eq!(migrations::ledger(&conn).unwrap().len(), MIGRATIONS.len());
    assert_eq!(user_version(&conn), latest.version);
    assert!(enforced(&conn));

    let mut rebuilt = MIGRATIONS.to_vec();
    rebuilt.extend([extra(1, PARENT, false), extra(2, REBUILD, true)]);
    let before = migrations::VERIFICATIONS.with(std::cell::Cell::get);
    let (meta, _) =
        migrations::prepare(&conn, &rebuilt, || "unused".into(), h.now(), "fixture").unwrap();
    assert_eq!(
        migrations::VERIFICATIONS.with(std::cell::Cell::get) - before,
        1
    );
    assert_eq!(meta.schema_version, latest.version + 2);
    assert_eq!(user_version(&conn), latest.version + 2);
    assert!(enforced(&conn));
    let children: i64 = conn
        .query_row("SELECT count(*) FROM batch_child", [], |row| row.get(0))
        .unwrap();
    assert_eq!(children, 1);
}

#[test]
fn migrations_never_rely_on_foreign_key_actions() {
    // Foreign-key enforcement is off for a whole upgrade batch whenever a pending migration
    // rebuilds tables, so an action on a parent table would run for some stores and not others.
    let normalized: Vec<(i64, bool, String)> = MIGRATIONS
        .iter()
        .map(|m| {
            let sql = m.sql.to_ascii_lowercase();
            (
                m.version,
                m.rebuilds_tables,
                sql.split_whitespace().collect::<Vec<_>>().join(" "),
            )
        })
        .collect();
    let action = regex::Regex::new(
        r"references ([a-z_0-9]+)(?: ?\([^)]*\))?(?: on (?:delete|update) [a-z ]+?)*? on (?:delete|update) (?:cascade|set null|set default)",
    )
    .unwrap();
    assert!(action.is_match("references p(id) on delete cascade"));
    assert!(action.is_match("references p on update no action on delete set null"));
    let mut parents = Vec::new();
    for (version, _, sql) in &normalized {
        for found in action.captures_iter(sql) {
            parents.push((found[1].to_owned(), *version));
        }
    }
    let mut names: Vec<&str> = parents.iter().map(|(parent, _)| parent.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    assert_eq!(
        names,
        [
            "convention_chunks",
            "convention_sections",
            "graph_read_pins",
            "help_topics",
            "index_views",
            "schema_sources",
            "schema_views",
            "source_units",
        ],
        "a new foreign-key action: confirm no migration changes its parent table"
    );
    for (parent, declared) in &parents {
        let changes = regex::Regex::new(&format!(
            r"\b(?:delete from|update(?: or [a-z]+)?|replace into|insert or replace into|or replace into) {parent}\b"
        ))
        .unwrap();
        let drop = regex::Regex::new(&format!(r"\bdrop table (?:if exists )?{parent}\b")).unwrap();
        for (version, rebuilds_tables, sql) in &normalized {
            if version < declared {
                continue;
            }
            assert!(
                !changes.is_match(sql),
                "migration {version} changes {parent}, whose foreign-key actions may not run"
            );
            assert!(
                *rebuilds_tables || !drop.is_match(sql),
                "migration {version} drops {parent} outside a table rebuild"
            );
        }
    }
}

#[test]
fn claude_cutover_preserves_historical_identity_on_upgrade_and_restore() {
    use crate::fs::workspace_archive::digest_private_file;

    let old = Harness::new();
    let legacy = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 90)];
    assert_eq!(legacy.last().unwrap().version, 90);
    let current = MIGRATIONS.last().unwrap();
    let latest = current.version;
    let minimum_reader = current.minimum_reader;
    std::fs::create_dir_all(old.root.path()).unwrap();
    let source = old.root.join(DATABASE_FILE);
    let conn = old.raw();
    migrations::prepare(
        &conn,
        legacy,
        || "claude-cutover".into(),
        old.now(),
        "legacy",
    )
    .unwrap();
    conn.execute_batch(
        r#"INSERT INTO actors VALUES ('user','Human','Fixture user');
           INSERT INTO projects VALUES ('project','Fixture project','Active',1,1,1);
           INSERT INTO conversations VALUES ('chat',NULL,1),('hosted-chat',NULL,1);
           INSERT INTO sessions
               (id,conversation_id,agent_id,project_id,context_epoch,revision,hosted_agent_json)
           VALUES
               ('old-chat','chat','user','project',1,1,NULL),
               ('claude-code-chat','hosted-chat','user','project',1,1,
                '{"kind":"ClaudeCode","model":"haiku","worktree":"scope","worktreeRevision":"1"}');
           INSERT INTO transcript_chunks(session_id,seq,kind,payload_json)
               VALUES ('old-chat',1,'UserMessage','{"content":[{"kind":"Text","text":"Historical Chat"}]}');
           INSERT INTO usage_origins
               (source_kind,source_id,session_id,payload_json,recorded_at,classification,
                monetary_complete,incomplete,unknown_tail)
           VALUES ('Legacy','legacy-usage','old-chat','{"profile":"ClaudeSubscriptionMessages"}',
                   1,'Unknown',0,0,1);
           INSERT INTO router_connections
               (id,name,profile,endpoint,enabled,credential_ref,credential_revision,credential_epoch,
                lifecycle,healthy,revision,created_at,updated_at)
           VALUES
               ('direct','Legacy Claude','ClaudeSubscriptionMessages','https://api.anthropic.com',1,
                'legacy-owned-token',4,0,'Connected',1,12,1,1),
               ('messages','Claude API','AnthropicMessages','https://api.anthropic.com',1,
                'independent-owned-key',6,0,'Connected',1,10,1,1);
           INSERT INTO router_pins
               (session_id,pin_id,revision,model_id,connection_id,intent_json,requested_effort,
                effective_effort,capabilities_json,reason,updated_at,upstream_model_id,
                endpoint_profile,identity_origin)
           VALUES
               ('old-chat','historical-pin',8,'old-model','direct','{"kind":"Tier","tier":"Balanced"}',
                'Default','Default','[]','Initial',1,'historic-upstream','ClaudeSubscriptionMessages',
                'Resolved');"#,
    ).unwrap();
    let rows = |conn: &Connection, id: &str| {
        conn.query_row(
        "SELECT enabled,credential_ref,credential_revision,revision FROM router_connections WHERE id=?1",
        [id], |row| Ok((row.get::<_, bool>(0)?,row.get::<_, String>(1)?,row.get::<_, i64>(2)?,row.get::<_, i64>(3)?)),
    ).unwrap()
    };
    let pin = |conn: &Connection| {
        conn.query_row(
        "SELECT pin_id,revision,model_id,connection_id,endpoint_profile FROM router_pins WHERE session_id='old-chat'",
        [], |row| Ok((row.get::<_, String>(0)?,row.get::<_, i64>(1)?,row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,row.get::<_, String>(4)?)),
    ).unwrap()
    };
    let history = |conn: &Connection| {
        conn.query_row(
            "SELECT
                 (SELECT payload_json FROM transcript_chunks WHERE session_id='old-chat' AND seq=1),
                 (SELECT payload_json FROM usage_origins WHERE source_id='legacy-usage'),
                 (SELECT hosted_agent_json FROM sessions WHERE id='claude-code-chat')",
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .unwrap()
    };
    assert!(rows(&conn, "direct").0);
    let (_, handle, token_revision, connection_revision) = rows(&conn, "direct");
    let expected_history = (false, handle, token_revision, connection_revision);
    let api = rows(&conn, "messages");
    let before = pin(&conn);
    let history_before = history(&conn);
    drop(conn);

    let active = Harness::new();
    let store = active.store();
    let cancel = Cancellation::default();
    let reviewed = WorkspaceArchive {
        format: ARCHIVE_FORMAT.into(),
        revision: ARCHIVE_REVISION,
        operation_id: Id::new("claude-restore").unwrap(),
        app_build: "legacy".into(),
        checkpoint: store.inspect_checkpoint(&source, old.now()).unwrap(),
        database: digest_private_file(&source, u64::MAX, &cancel).unwrap(),
    };
    let restored = active.root.join("claude-cutover-restored.sqlite");
    let prepared = store
        .migrate_checkpoint(&source, &reviewed, &restored, "cutover", &cancel)
        .unwrap();
    assert_eq!(prepared.schema_version, latest);
    assert_eq!(prepared.store_id, reviewed.checkpoint.store_id);
    assert!(
        rows(&old.raw(), "direct").0,
        "reviewing a restore must leave its source intact"
    );
    let verify = |conn: &Connection| {
        assert_eq!(rows(conn, "direct"), expected_history);
        assert_eq!(rows(conn, "messages"), api);
        assert_eq!(pin(conn), before);
        assert_eq!(history(conn), history_before);
        assert!(matches!(
            migrations::check(conn, legacy),
            Err(StorageError::IncompatibleSchema(reason)) if reason.contains(&format!("requires reader version {minimum_reader}"))
        ));
    };
    verify(&Connection::open(restored).unwrap());
    for _ in 0..2 {
        let upgraded = old.store();
        assert_eq!(
            upgraded.compatibility().unwrap().store_schema_version,
            latest
        );
        drop(upgraded);
        verify(&old.raw());
    }
    // The release qualification can also pass the exact v90 desktop executable.
    if let Some(legacy_desktop) = std::env::var_os("DEVWORKS_CUTOVER_LEGACY_DESKTOP") {
        let output = std::process::Command::new(legacy_desktop)
            .arg("--data-dir")
            .arg(old.root.path())
            .args(["--close-after-secs", "1"])
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .env_remove("ANTHROPIC_AUTH_TOKEN")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&format!(
            "requires reader version {latest}; this build is 90"
        )));
        assert!(!stderr.contains("runtime booted"));
        verify(&old.raw());
    }
}

fn historical_application(
    prefix: usize,
    suffix: impl Iterator<Item = &'static Migration>,
) -> Vec<Migration> {
    let mut migrations = MIGRATIONS[..prefix].to_vec();
    migrations.extend(suffix.enumerate().map(|(index, migration)| {
        let version = (prefix + index + 1) as i64;
        Migration {
            version,
            minimum_reader: match migration.version {
                69 | 70 => version,
                79 => 66,
                _ => 68,
            },
            minimum_writer: version,
            ..*migration
        }
    }));
    migrations
}

pub(super) fn application_test_migrations(count: usize) -> Vec<Migration> {
    historical_application(66, application_entries().take(count))
}

pub(super) fn f12_test_migrations() -> Vec<Migration> {
    historical_application(68, application_entries().chain([&MIGRATIONS[76]]))
}

/// The combined local test installers shipped watcher SQL at 79 and 80.
pub(super) fn combined_test_migrations() -> Vec<Migration> {
    let source = historical_application(68, application_entries().chain(&MIGRATIONS[68..70]));
    let checksums = source[68..78]
        .iter()
        .map(Migration::checksum)
        .collect::<Vec<_>>();
    assert_eq!(checksums, DW62_SUFFIX_SHA256[..10]);
    assert_eq!(
        source[78..]
            .iter()
            .map(Migration::checksum)
            .collect::<Vec<_>>(),
        [
            "b4655417647e74fda9a997fa35e0fb814a8f9ec2b1aa5e83a8ad391a66b494b5",
            "7e3c3df3cf96d962469169ba453d7437afb505b060ecb89cb00d6021fd0d0db3",
        ],
    );
    source
}

#[test]
fn app_operations_prefix_preserves_rows_and_exact_migration_evidence() {
    let fresh = Harness::new();
    drop(fresh.store());
    let fresh_schema = super::workspace_archive::schema_digest(&fresh.raw()).unwrap();
    let old = Harness::new();
    let legacy = application_test_migrations(4);
    drop(SqliteStore::open_with(old.config(), &legacy).unwrap());
    let conn = old.raw();
    conn.execute_batch(
        r#"INSERT INTO work_import_configs
               SELECT 'import',id,'fixture',1,'{"retained":"import"}' FROM actors LIMIT 1;
           INSERT INTO operational_retention_previews
               SELECT 'retention',id,'Diagnostics',1,99,NULL,NULL,
                   '{"retained":"retention"}' FROM actors LIMIT 1;
           INSERT INTO workspace_archive_runs
               SELECT 'archive',id,NULL,1,'Prepared','{"retained":"archive"}' FROM actors LIMIT 1;
           INSERT INTO app_update_state VALUES(1,'{"retained":"update"}');"#,
    )
    .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);
    let combined = old.store();
    let after = combined.compatibility().unwrap().migrations;
    assert_eq!(&after[..66], &before[..66]);
    assert_eq!(after.len(), MIGRATIONS.len());
    for (now, then) in after[78..82].iter().zip(&before[66..70]) {
        assert_eq!(now.version, then.version + 12);
        assert_eq!(now.checksum, then.checksum);
        assert_eq!(now.app_build, then.app_build);
        assert_eq!(now.applied_at_ms, then.applied_at_ms);
    }
    let conn = old.raw();
    assert_eq!(
        super::workspace_archive::schema_digest(&conn).unwrap(),
        fresh_schema
    );
    for (table, value) in [
        ("work_import_configs", "import"),
        ("operational_retention_previews", "retention"),
        ("workspace_archive_runs", "archive"),
        ("app_update_state", "update"),
    ] {
        let retained: String = conn
            .query_row(
                &format!("SELECT json_extract(record_json, '$.retained') FROM {table}"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, value);
    }
    drop(conn);
    drop(combined);
    assert_eq!(old.store().compatibility().unwrap().migrations, after);
}

#[test]
fn colliding_lineages_reject_inconsistent_witnesses_before_writes() {
    for (history, corrupt) in [
        (application_test_migrations(4), "PRAGMA user_version=69"),
        (
            application_test_migrations(4),
            "UPDATE store_meta SET minimum_reader=66",
        ),
        (
            feature_document_migrations(66, 6),
            "DELETE FROM schema_migrations WHERE version=68",
        ),
        (
            feature_document_migrations(66, 6),
            "UPDATE schema_migrations SET checksum=(SELECT checksum FROM schema_migrations WHERE version=70) WHERE version=69",
        ),
    ] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &history).unwrap());
        let conn = h.raw();
        conn.execute_batch(corrupt).unwrap();
        drop(conn);
        let unchanged = file_digest(&h);
        assert!(matches!(
            SqliteStore::open(h.config()),
            Err(StorageError::IncompatibleSchema(_))
        ));
        assert_eq!(file_digest(&h), unchanged);
    }
}

#[test]
fn reconciled_documents_roll_back_app_operations_on_a_late_collision() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &feature_document_migrations(66, 6)).unwrap());
    let conn = h.raw();
    conn.execute_batch("CREATE TABLE app_update_state (fixture_fault INTEGER)")
        .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);
    assert!(SqliteStore::open(h.config()).is_err());
    assert_eq!(version_and_ledger(&h, "work_import_configs"), (0, 72, 72));
    let conn = h.raw();
    assert_eq!(migrations::ledger(&conn).unwrap(), before);
    conn.execute_batch("DROP TABLE app_update_state").unwrap();
    drop(conn);
    let combined = h.store();
    assert_eq!(
        combined.compatibility().unwrap().store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
}

/// The ledger checksums the signed DW-62 build (23751f08d) records at versions 67–78.
const DW62_SUFFIX_SHA256: [&str; 12] = [
    "dab03fc587c9d7b3fb8cfc1a3ad9f9caedff1ba7bd0f52739e02552982267ce6",
    "9cf44f5dc2de0ab5b235807f1abedca2866b83b2b1724729bd120bebe0c6548a",
    "ebf85fad80712a1b22f554570f1fa668c15a807fe69095cd6891e302a5eefcde",
    "d1ebef486a64086c5867aee1e1e62bdda234bfc91a5306b0565e01cb9401a945",
    "86858d73dcabddcf74b3962cd4640748ff124cdbd878c82c6d5e08bd27e6515f",
    "468f2f78d01262bff6935776e3cfd34f0e04a6d94c360219c048aa40eaaf38f6",
    "62eb7aba9b1a09afb4e34d4a29051da30a82d88f0d8139bad07be6aff763e269",
    "e8f23f6b6cd58789dbbc05676dbb8ea9f22d0de36145101a5960094997941c1c",
    "0c06990075b6703f1be0dd23e6720a3dedd6f2ea84e90a77307b70bce42781c3",
    "8e2fe487746aaa58fc4c80bd692a181fd17934f934ccee4c808fb9e921d7e72c",
    "7e4772630d9f1125814cb53ffa641fcf371afea8c7801d2c6065c590b61b95d4",
    "a604659ef41800df6389f9094fd42f27c15e4d7623d8718a9efae1c533d1ae01",
];

/// The signed DW-62 catalogue appends document transfers and repository analysis.
pub(super) fn dw62_test_migrations() -> Vec<Migration> {
    let migrations = historical_application(
        66,
        application_entries().chain([&MIGRATIONS[76], &MIGRATIONS[66]]),
    );
    let checksums = migrations[66..]
        .iter()
        .map(Migration::checksum)
        .collect::<Vec<_>>();
    assert_eq!(checksums, DW62_SUFFIX_SHA256);
    migrations
}

fn dw62_profile(h: &Harness) {
    authored_transfer_profile(h, &dw62_test_migrations(), "dw-62");
    author_analysis_run(h);
}

fn author_analysis_run(h: &Harness) {
    h.raw()
        .execute_batch(
            r#"INSERT INTO analysis_runs VALUES('dw62-analysis','dw62-analysis-op','workspace',
                   replace(hex(zeroblob(32)),'0','c'),replace(hex(zeroblob(32)),'0','d'),
                   0,1,'{"retained":"analysis"}');"#,
        )
        .unwrap();
}

fn authored_transfer_profile(h: &Harness, catalogue: &[Migration], app_build: &str) {
    let mut config = h.config();
    config.app_build = app_build.into();
    let legacy = SqliteStore::open_with(config, catalogue).unwrap();
    let id = |name| Id::new(name).unwrap();
    write(&legacy, move |tx| {
        tx.actors().register(
            &ActorId(id("incoming-client")),
            devworks_core::context::PrincipalKind::McpClient,
            "Incoming client",
        )?;
        let digest = "a".repeat(64);
        let generation = "dw62-blob".to_owned();
        let owner = tx.store().host_actor.clone();
        tx.artifacts()
            .put_blob(&digest, 4, &generation, "blobs/dw62")?;
        tx.artifacts().insert_artifact(&StoredArtifact {
            id: id("dw62-document"),
            origin_project_id: None,
            origin_work_id: None,
            title: "Transferred document".into(),
            revision: 1,
            scope: ArtifactScope::Workspace,
            owner: Some(owner),
            retention: ArtifactRetention::Explicit,
            scope_revision: 1,
            reference_revision: 1,
            current_version_id: None,
            state: ArtifactState::Live,
            created_at_ms: T0,
            provenance: json!({}),
        })
    })
    .unwrap();
    drop(legacy);
    h.raw()
        .execute_batch(
            r#"INSERT INTO projects(id,title,lifecycle,revision,scope_revision,created_at)
                   VALUES('dw62-source','Source','Active',1,1,0),
                         ('dw62-destination','Destination','Active',1,1,0);
               INSERT INTO document_transfers VALUES('dw62-transfer','dw62-document',
                   'dw62-source','dw62-destination','{"retained":"transfer"}',1,'Pending');
               INSERT INTO app_update_state VALUES(1,'{"retained":"update"}');"#,
        )
        .unwrap();
}

#[test]
fn interrupted_dw62_upgrade_preserves_the_exact_transfer_prefix_before_analysis() {
    let h = Harness::new();
    let source = dw62_test_migrations();
    authored_transfer_profile(&h, &source[..77], "dw-62");
    let before = migrations::ledger(&h.raw()).unwrap();
    assert_eq!(version_and_ledger(&h, "analysis_runs"), (0, 77, 77));

    let upgraded = h.store();
    let after = upgraded.compatibility().unwrap().migrations;
    assert_rekeyed_rows(
        &before[66..],
        &after,
        &[79, 80, 81, 82, 71, 72, 73, 74, 75, 76, 77],
    );
    assert_eq!(
        version_and_ledger(&h, "analysis_runs"),
        (
            1,
            MIGRATIONS.last().unwrap().version,
            i64::try_from(MIGRATIONS.len()).unwrap()
        )
    );
    let retained: String = h.raw().query_row(
        "SELECT json_extract(proposal_json,'$.retained') FROM document_transfers WHERE id='dw62-transfer'",
        [], |r| r.get(0),
    ).unwrap();
    assert_eq!(retained, "transfer");
    drop(upgraded);
    assert_eq!(h.store().compatibility().unwrap().migrations, after);
}

#[test]
fn the_published_dw62_profile_upgrades_atomically_and_keeps_its_rows_and_evidence() {
    let fresh = Harness::new();
    drop(fresh.store());
    let fresh_schema = super::workspace_archive::schema_digest(&fresh.raw()).unwrap();
    let h = Harness::new();
    dw62_profile(&h);
    let conn = h.raw();
    let store_id: String = conn
        .query_row("SELECT store_id FROM store_meta", [], |r| r.get(0))
        .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);

    let upgraded = h.store();
    let report = upgraded.compatibility().unwrap();
    let after = report.migrations;
    assert_eq!(
        report.store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
    assert_eq!(after.len(), MIGRATIONS.len());
    for (saved, migration) in after.iter().zip(MIGRATIONS) {
        assert_eq!(
            (saved.version, &saved.checksum),
            (migration.version, &migration.checksum())
        );
    }
    assert_eq!(&after[..66], &before[..66]);
    // Every retained DW-62 row keeps its recorded checksum, build and time.
    assert_rekeyed_rows(
        &before[66..],
        &after,
        &[79, 80, 81, 82, 71, 72, 73, 74, 75, 76, 77, 67],
    );
    assert_eq!(after[67].version, 68);
    assert_ne!(after[67].app_build, "dw-62");
    let conn = h.raw();
    assert_eq!(
        super::workspace_archive::schema_digest(&conn).unwrap(),
        fresh_schema
    );
    let (kept_id, user_version): (String, i64) = conn
        .query_row(
            "SELECT store_id,(SELECT user_version FROM pragma_user_version) FROM store_meta",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        (kept_id, user_version),
        (store_id, MIGRATIONS.last().unwrap().version)
    );
    for (query, value) in [
        (
            "SELECT json_extract(proposal_json,'$.retained') FROM document_transfers",
            "transfer",
        ),
        (
            "SELECT json_extract(payload_json,'$.retained') FROM analysis_runs",
            "analysis",
        ),
        (
            "SELECT json_extract(record_json,'$.retained') FROM app_update_state",
            "update",
        ),
        (
            "SELECT kind FROM actors WHERE id='incoming-client'",
            "mcp_client",
        ),
    ] {
        let retained: String = conn.query_row(query, [], |r| r.get(0)).unwrap();
        assert_eq!(retained, value);
    }
    drop(conn);
    drop(upgraded);
    assert_eq!(h.store().compatibility().unwrap().migrations, after);
}

fn assert_rekeyed_rows(before: &[AppliedMigration], after: &[AppliedMigration], targets: &[usize]) {
    assert_eq!(before.len(), targets.len());
    for (old, &target) in before.iter().zip(targets) {
        let expected = AppliedMigration {
            version: target as i64,
            ..old.clone()
        };
        assert_eq!(after[target - 1], expected);
    }
}

#[test]
fn the_f12_profile_preserves_transfers_and_application_provenance() {
    let h = Harness::new();
    authored_transfer_profile(&h, &f12_test_migrations(), "f12");
    author_analysis_run(&h);
    let before = migrations::ledger(&h.raw()).unwrap();
    let upgraded = h.store();
    let after = upgraded.compatibility().unwrap().migrations;
    assert_eq!(&after[..68], &before[..68]);
    assert_rekeyed_rows(
        &before[68..],
        &after,
        &[79, 80, 81, 82, 71, 72, 73, 74, 75, 76, 77],
    );
    let conn = h.raw();
    assert_eq!(
        conn.query_row(
            "SELECT json_extract(proposal_json,'$.retained') FROM document_transfers",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "transfer",
    );
    assert_eq!(
        conn.query_row(
            "SELECT json_extract(record_json,'$.retained') FROM app_update_state",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap(),
        "update",
    );
    assert!(upgraded.integrity_check().unwrap().problems.is_empty());
}

#[test]
fn installer_ledger_with_a_missing_unique_restore_index_keeps_its_source_profile() {
    for source in [
        combined_test_migrations(),
        dw62_test_migrations(),
        f12_test_migrations(),
    ] {
        let h = Harness::new();
        drop(SqliteStore::open_with(h.config(), &source).unwrap());
        let conn = h.raw();
        conn.execute_batch(
            "INSERT INTO app_update_state VALUES(1,'{\"owner\":\"original\"}');
            DROP INDEX workspace_archive_one_awaiting_restore",
        )
        .unwrap();
        let before = migrations::ledger(&conn).unwrap();
        let meta = migrations::read_meta(&conn).unwrap().unwrap();
        let physical = schema_definitions(&conn);
        drop(conn);
        let unchanged = file_digest(&h);
        assert!(
            matches!(SqliteStore::open(h.config()), Err(StorageError::IncompatibleSchema(message)) if message.contains("shipped schema"))
        );
        assert_eq!(file_digest(&h), unchanged);
        let conn = h.raw();
        assert_eq!(migrations::ledger(&conn).unwrap(), before);
        assert_eq!(schema_definitions(&conn), physical);
        let retained = migrations::read_meta(&conn).unwrap().unwrap();
        assert_eq!(
            (
                retained.store_id,
                retained.schema_version,
                retained.minimum_reader,
                retained.minimum_writer
            ),
            (
                meta.store_id,
                meta.schema_version,
                meta.minimum_reader,
                meta.minimum_writer
            )
        );
        let owner: String = conn
            .query_row(
                "SELECT json_extract(record_json,'$.owner') FROM app_update_state",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(owner, "original");
    }
}

#[test]
fn combined_installer_reconciliation_rolls_back_after_schema_and_ledger_writes() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &combined_test_migrations()).unwrap());
    let conn = h.raw();
    conn.execute_batch(
        "INSERT INTO app_update_state VALUES(1,'{\"retained\":true}');
         CREATE TABLE knowledge_claim_vectors(fixture_fault INTEGER)",
    )
    .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    let before_schema = schema_definitions(&conn);
    drop(conn);

    // Migration 77 would create document_transfers after the ledger rows were rekeyed.
    // The later real claim-vector migration fails when it tries to create its own table.
    let Err(error) = SqliteStore::open(h.config()) else {
        panic!("claim-vector migration should fail on the existing table");
    };
    assert!(
        error.to_string().contains("knowledge_claim_vectors"),
        "{error}"
    );
    let conn = h.raw();
    assert_eq!(migrations::ledger(&conn).unwrap(), before);
    assert_eq!(schema_definitions(&conn), before_schema);
    assert_eq!(version_and_ledger(&h, "document_transfers"), (0, 80, 80));
    let meta = migrations::read_meta(&conn).unwrap().unwrap();
    assert_eq!((meta.minimum_reader, meta.minimum_writer), (80, 80));
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        80,
    );
    conn.execute("DROP TABLE knowledge_claim_vectors", [])
        .unwrap();
    drop(conn);
    let upgraded = h.store();
    assert!(upgraded.integrity_check().unwrap().problems.is_empty());
    assert_eq!(
        upgraded.compatibility().unwrap().store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
}

#[test]
fn fabricated_dw62_witnesses_are_refused_without_writes() {
    for corrupt in [
        "PRAGMA user_version=77",
        "UPDATE store_meta SET minimum_reader=66",
        "UPDATE store_meta SET minimum_writer=77",
        "DELETE FROM schema_migrations WHERE version=77",
        "UPDATE schema_migrations SET checksum=(SELECT checksum FROM schema_migrations WHERE version=78) WHERE version=77",
        "UPDATE schema_migrations SET checksum='a702716325ba7e39d34906db691762fdb215b7321b67e2ea2bd5fa637901ab69' WHERE version=67",
        "INSERT INTO schema_migrations VALUES(79,'unknown',0,'other-branch')",
    ] {
        let h = Harness::new();
        dw62_profile(&h);
        h.raw().execute_batch(corrupt).unwrap();
        let unchanged = file_digest(&h);
        assert!(
            matches!(
                SqliteStore::open(h.config()),
                Err(StorageError::IncompatibleSchema(_))
            ),
            "{corrupt}"
        );
        assert_eq!(file_digest(&h), unchanged, "{corrupt}");
    }
}

#[test]
fn dw62_reconciliation_rolls_back_when_the_missing_policy_fails() {
    let h = Harness::new();
    dw62_profile(&h);
    let conn = h.raw();
    conn.execute_batch("CREATE TABLE database_sensitive_policies (fixture_fault INTEGER)")
        .unwrap();
    let before = migrations::ledger(&conn).unwrap();
    drop(conn);
    assert!(SqliteStore::open(h.config()).is_err());
    let conn = h.raw();
    assert_eq!(migrations::ledger(&conn).unwrap(), before);
    assert_eq!(version_and_ledger(&h, "document_transfers"), (1, 78, 78));
    assert_eq!(
        conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
            .unwrap(),
        78,
    );
    conn.execute_batch("DROP TABLE database_sensitive_policies")
        .unwrap();
    drop(conn);
    assert_eq!(
        h.store().compatibility().unwrap().store_schema_version,
        MIGRATIONS.last().unwrap().version
    );
}

#[test]
fn migrations_apply_in_order_and_an_interrupted_one_leaves_nothing() {
    let h = Harness::new();
    drop(SqliteStore::open_with(h.config(), &MIGRATIONS[..1]).unwrap());
    let s = SqliteStore::open_with(h.config(), &[MIGRATIONS[0], MIGRATIONS[1], EXTRA]).unwrap();
    let report = s.compatibility().unwrap();
    assert_eq!(
        (
            report.store_schema_version,
            report.build_schema_version,
            report.minimum_writer
        ),
        (3, 3, 3)
    );
    assert_eq!(
        report
            .migrations
            .iter()
            .map(|m| m.version)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    drop(s);
    for (bad, table) in [(BROKEN, "fixture_partial"), (DANGLING, "fixture_dangling")] {
        let failed =
            SqliteStore::open_with(h.config(), &[MIGRATIONS[0], MIGRATIONS[1], EXTRA, bad]);
        assert!(failed.is_err(), "{table}");
        assert_eq!(
            version_and_ledger(&h, table),
            (0, 3, 3),
            "{table} left residue"
        );
    }
    let orphans: i64 = h
        .raw()
        .query_row("SELECT count(*) FROM command_receipts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(orphans, 0);
    assert!(SqliteStore::open_with(h.config(), &[MIGRATIONS[0], MIGRATIONS[1], EXTRA]).is_ok());
}

fn file_digest(h: &Harness) -> String {
    devworks_core::fingerprint::sha256_hex(&std::fs::read(h.root.join(DATABASE_FILE)).unwrap())
}

fn boots(h: &Harness) -> i64 {
    h.raw()
        .query_row("SELECT count(*) FROM app_boots", [], |r| r.get(0))
        .unwrap()
}

#[test]
fn incompatible_stores_are_refused_before_any_write() {
    // Checksum mismatch.
    let h = Harness::new();
    drop(h.store());
    h.raw()
        .execute(
            "UPDATE schema_migrations SET checksum='edited' WHERE version=1",
            [],
        )
        .unwrap();
    let before = boots(&h);
    assert!(matches!(
        SqliteStore::open(h.config()),
        Err(StorageError::IncompatibleSchema(_))
    ));
    assert_eq!(boots(&h), before, "an incompatible store was written");

    // Newer reader requirement: not even opened.
    let h = Harness::new();
    drop(h.store());
    // One past this build's schema version, whatever migrations it ships.
    let newer = MIGRATIONS.last().unwrap().version + 1;
    h.raw()
        .execute(
            "UPDATE store_meta SET schema_version=?1,minimum_reader=?1,minimum_writer=?1",
            [newer],
        )
        .unwrap();
    let digest = file_digest(&h);
    assert!(matches!(
        SqliteStore::open(h.config()),
        Err(StorageError::IncompatibleSchema(_))
    ));
    assert_eq!(file_digest(&h), digest, "a refused store was rewritten");

    // Newer writer requirement: diagnostics/read-only mode, no writes at all.
    let h = Harness::new();
    let s = h.store();
    write(&s, |tx| append(tx, "Kept", json!({}))).unwrap();
    drop(s);
    h.raw()
        .execute(
            "UPDATE store_meta SET schema_version=?1,minimum_writer=?1",
            [newer],
        )
        .unwrap();
    let before = boots(&h);
    let s = h.store();
    assert!(matches!(s.info().access, AccessMode::ReadOnly { .. }));
    assert!(s.info().boot_id.is_none());
    assert!(matches!(
        write(&s, |tx| append(tx, "Refused", json!({}))),
        Err(StorageError::IncompatibleSchema(_))
    ));
    assert_eq!(sequence(&s), 1, "committed data stays readable");
    assert!(matches!(
        s.compatibility().unwrap().access,
        AccessMode::ReadOnly { .. }
    ));
    drop(s);
    assert_eq!(boots(&h), before);

    // A newer but writer-compatible (additive) schema stays writable and is not migrated.
    let h = Harness::new();
    drop(h.store());
    h.raw()
        .execute("UPDATE store_meta SET schema_version=?1", [newer])
        .unwrap();
    let s = h.store();
    assert_eq!(s.info().access, AccessMode::ReadWrite);
    assert_eq!(
        s.compatibility().unwrap().migrations.len(),
        MIGRATIONS.len()
    );

    // Not a DevWorks store.
    let h = Harness::new();
    std::fs::create_dir_all(h.root.path()).unwrap();
    h.raw().execute_batch("CREATE TABLE unrelated(x)").unwrap();
    let digest = file_digest(&h);
    assert!(matches!(
        SqliteStore::open(h.config()),
        Err(StorageError::IncompatibleSchema(_))
    ));
    // Refused before any writer PRAGMA: still a rollback-journal file, byte for byte.
    assert_eq!(file_digest(&h), digest, "a foreign file was rewritten");
    let mode: String = h
        .raw()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "delete");
}

// --- writer behavior ----------------------------------------------------------------------------

#[test]
fn drop_without_commit_rolls_back() {
    let h = Harness::new();
    drop(h.store());
    let c = h.raw();
    {
        let _tx = TxGuard::begin(&c).unwrap();
        c.execute("INSERT INTO actors VALUES('dropped','human','Dropped')", [])
            .unwrap();
    }
    let n: i64 = c
        .query_row("SELECT count(*) FROM actors WHERE id='dropped'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 0);
    assert!(c.is_autocommit());
}

#[test]
fn disk_exhaustion_is_visible_and_preserves_committed_data() {
    let h = Harness::new();
    let s = h.store();
    let kept = write(&s, |tx| append(tx, "Kept", json!({}))).unwrap();
    // Pages freed by dropped tables stay in the file, so the record must outgrow them too.
    let free_bytes = s
        .with_writer_connection(|c| {
            let pages: i64 = db(c.query_row("PRAGMA page_count", [], |r| r.get(0)))?;
            db(
                c.query_row(&format!("PRAGMA max_page_count={pages}"), [], |r| {
                    r.get::<_, i64>(0)
                }),
            )?;
            let free: i64 = db(c.query_row("PRAGMA freelist_count", [], |r| r.get(0)))?;
            let size: i64 = db(c.query_row("PRAGMA page_size", [], |r| r.get(0)))?;
            Ok(usize::try_from(free * size).unwrap())
        })
        .unwrap();
    let big = "x".repeat(free_bytes + 256 * 1024);
    let full = write(&s, move |tx| append(tx, "TooBig", json!({ "blob": big })));
    assert!(
        matches!(
            full,
            Err(StorageError::StorageUnavailable {
                cause: Unavailable::DiskFull,
                ..
            })
        ),
        "{full:?}"
    );
    assert_eq!(sequence(&s), kept);
    assert!(s.integrity_check().unwrap().ok());
    s.with_writer_connection(|c| {
        db(c.query_row("PRAGMA max_page_count=1073741823", [], |r| {
            r.get::<_, i64>(0)
        }))
    })
    .unwrap();
    assert!(write(&s, |tx| append(tx, "AfterSpace", json!({}))).is_ok());
}

fn spawn_blocker(s: &SqliteStore) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (started_tx, started_rx) = mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    s.submit_write(
        WriteOptions::fixture(),
        write_job(
            move |_| {
                started_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                Ok(())
            },
            |_| {},
        ),
    )
    .unwrap();
    started_rx.recv().unwrap();
    let (done_tx, done_rx) = mpsc::channel();
    let _ = done_tx;
    (release_tx, done_rx)
}

#[test]
fn authoritative_work_has_precedence_with_a_reserved_bulk_share_and_bounded_mailboxes() {
    let h = Harness::tuned(|c| {
        c.mailbox_capacity = 4;
        c.bulk_share = 2;
    });
    let s = h.store();
    let (release, _) = spawn_blocker(&s);
    let order = Arc::new(Mutex::new(Vec::new()));
    let (done_tx, done_rx) = mpsc::channel();
    let submit = |label: &'static str, priority: WritePriority| {
        let (order, done) = (order.clone(), done_tx.clone());
        s.submit_write(
            WriteOptions {
                priority,
                ..WriteOptions::fixture()
            },
            write_job(
                move |_| {
                    order.lock().unwrap().push(label);
                    Ok(())
                },
                move |_| {
                    let _ = done.send(());
                },
            ),
        )
    };
    for label in ["A1", "A2", "A3", "A4"] {
        submit(label, WritePriority::Authoritative).unwrap();
    }
    // The authoritative mailbox is full: visible backpressure, nothing buffered beyond it.
    assert!(matches!(
        submit("A5", WritePriority::Authoritative),
        Err(StorageError::Busy)
    ));
    submit("B1", WritePriority::Bulk).unwrap();
    submit("B2", WritePriority::Bulk).unwrap();
    release.send(()).unwrap();
    for _ in 0..6 {
        done_rx.recv().unwrap();
    }
    // The blocker counted as one authoritative job.
    assert_eq!(*order.lock().unwrap(), ["A1", "B1", "A2", "A3", "B2", "A4"]);
}

#[test]
fn bounded_read_pool_reports_busy() {
    let h = Harness::tuned(|c| {
        c.read_connections = 1;
        c.read_wait = Duration::from_millis(20);
    });
    let s = Arc::new(h.store());
    let other = s.clone();
    read_snapshot(&*s, &ReadOptions::default(), move |_| {
        let busy = std::thread::spawn(move || {
            read_snapshot(&*other, &ReadOptions::default(), |_| Ok(())).map(|_| ())
        })
        .join()
        .unwrap();
        assert!(matches!(busy, Err(StorageError::Busy)), "{busy:?}");
        Ok(())
    })
    .unwrap();
    assert!(read_snapshot(&*s, &ReadOptions::default(), |_| Ok(())).is_ok());
}

struct ThreadWaker(std::thread::Thread);
impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

#[test]
fn async_facade_resolves_after_commit_and_dropping_it_never_rolls_back() {
    let h = Harness::new();
    let s = h.store();
    let seq = block_on(write_async(&s, WriteOptions::fixture(), |tx| {
        append(tx, "Async", json!({}))
    }))
    .unwrap();
    assert_eq!(sequence(&s), seq);
    // The caller stops waiting immediately; the admitted job still commits.
    drop(write_async(&s, WriteOptions::fixture(), |tx| {
        append(tx, "Abandoned", json!({}))
    }));
    write(&s, |_| Ok(())).unwrap(); // FIFO barrier on the same mailbox
    assert_eq!(sequence(&s), seq + 1);
}

// --- command path on the real store -------------------------------------------------------------

struct Granting(Mutex<Authorization>);
impl AuthorityPort for Granting {
    fn authorize(
        &self,
        _: &InvocationContext,
        _: &AuthorityRequest<'_>,
    ) -> Result<Authorization, AuthorityDenial> {
        Ok(self.0.lock().unwrap().clone())
    }
}
/// Correlation ids of the gateway tests.
fn seq() -> NumberedIds {
    NumberedIds::new("corr")
}
struct Accept {
    calls: AtomicUsize,
    fail: bool,
}
impl CommandHandler for Accept {
    fn decide(
        &self,
        _: &InvocationContext,
        _: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let op = OperationId(tx.new_id(IdKind::Operation));
        tx.operations().record_intent(NewOperation {
            id: op.clone(),
            root_id: Some(RootId(Id::new("root-a").unwrap())),
            assignment_id: None,
            capability: "runs.start".into(),
            schema_version: 1,
            args_digest: "d".into(),
            payload: json!({}),
        })?;
        if self.fail {
            return Err(HandlerFailure::Storage(StorageError::unavailable(
                Unavailable::Io,
                "injected",
            )));
        }
        Ok(Decided {
            decision: DomainDecision::Accepted {
                operation_id: op.clone(),
            },
            operation_id: Some(op),
        })
    }
}
fn start(key: &str) -> String {
    format!(
        r#"{{"protocol":"1.0-draft.1","requestKey":"{key}","command":{{"kind":"runs.start","rootId":"root-a","expectedWorkRevision":"1","expectedControlRevision":"1"}}}}"#
    )
}
fn ctx(s: &SqliteStore) -> InvocationContext {
    let info = s.info();
    devworks_core::context::HostIngress::new(s).context(
        ActorId(Id::new("user-a").unwrap()),
        PrincipalKind::Human,
        Id::new("inv").unwrap(),
        Id::new("ui-main").unwrap(),
        Counter::new(info.restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    )
}
/// Host fixture rows the command path references (owned by later work repositories).
fn seed(s: &SqliteStore) {
    s.with_writer_connection(|c| {
        db(c.execute_batch("INSERT INTO actors VALUES('user-a','human','User A');"))
    })
    .unwrap();
    devworks_test_support::seed::rows(
        s,
        &[devworks_test_support::seed::ProjectSeed::new("project-a").name("Fixture")],
        &[devworks_test_support::seed::WorkSeed::feature("root-a", "project-a").title("Fixture")],
    )
    .unwrap();
}
fn grant_state(s: &SqliteStore) -> GrantRecord {
    read_snapshot(s, &ReadOptions::default(), |r| {
        r.grants().grant(&Id::new("grant-1").unwrap())
    })
    .unwrap()
    .unwrap()
}

#[test]
fn a_lost_acknowledgment_is_resolved_by_the_receipt() {
    let h = Harness::new();
    let s = h.store();
    seed(&s);
    let ids = seq();
    let authority = Granting(Mutex::new(Authorization::direct()));
    let g = Gateway {
        authority: &authority,
        store: &s,
        ids: &ids,
    };
    let handler = Arc::new(Accept {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    s.lose_next_ack();
    let reply = g
        .command(
            &ctx(&s),
            "runs.start",
            start("k-ack").as_bytes(),
            handler.clone(),
        )
        .unwrap();
    assert!(matches!(reply, CommandReply::CommandStatusUnknown { .. }));
    let reply = g
        .command(
            &ctx(&s),
            "runs.start",
            start("k-ack").as_bytes(),
            handler.clone(),
        )
        .unwrap();
    assert!(matches!(
        reply,
        CommandReply::Recorded { replayed: true, .. }
    ));
    assert_eq!(handler.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn grant_use_is_consumed_atomically_with_the_receipt() {
    let h = Harness::new();
    let s = h.store();
    seed(&s);
    write(&s, |tx| {
        devworks_core::authority::fixture_grants(tx)?.issue(NewGrant {
            id: Id::new("grant-1").unwrap(),
            actor: ActorId(Id::new("user-a").unwrap()),
            root_id: RootId(Id::new("root-a").unwrap()),
            authority_source: "explicit-user-instruction".into(),
            binding: json!({"rootId": "root-a"}),
            expires_at_ms: Some(T0 + 60_000),
            uses: Some(1),
        })
    })
    .unwrap();
    let ids = seq();
    let authority = Granting(Mutex::new(Authorization::with_grants(vec![GrantUse {
        grant_id: Id::new("grant-1").unwrap(),
        expected_revision: 1,
    }])));
    let g = Gateway {
        authority: &authority,
        store: &s,
        ids: &ids,
    };
    // A failure after the domain update leaves the grant unspent.
    let failing = Arc::new(Accept {
        calls: AtomicUsize::new(0),
        fail: true,
    });
    let reply = g
        .command(&ctx(&s), "runs.start", start("k-1").as_bytes(), failing)
        .unwrap();
    assert!(matches!(
        reply,
        CommandReply::Rejected {
            code: Rejection::StorageUnavailable,
            ..
        }
    ));
    assert_eq!(grant_state(&s).uses_remaining, Some(1));

    let ok = Arc::new(Accept {
        calls: AtomicUsize::new(0),
        fail: false,
    });
    let reply = g
        .command(&ctx(&s), "runs.start", start("k-1").as_bytes(), ok.clone())
        .unwrap();
    assert!(matches!(
        reply,
        CommandReply::Recorded {
            replayed: false,
            ..
        }
    ));
    let spent = grant_state(&s);
    assert_eq!(
        (spent.uses_remaining, spent.active, spent.revision),
        (Some(0), false, 2)
    );
    // A replay does not spend it again.
    let reply = g
        .command(&ctx(&s), "runs.start", start("k-1").as_bytes(), ok.clone())
        .unwrap();
    assert!(matches!(
        reply,
        CommandReply::Recorded { replayed: true, .. }
    ));
    assert_eq!(grant_state(&s).revision, 2);
    // A new command relying on the spent grant is denied with nothing recorded.
    let before = sequence(&s);
    let reply = g
        .command(&ctx(&s), "runs.start", start("k-2").as_bytes(), ok.clone())
        .unwrap();
    assert!(matches!(
        reply,
        CommandReply::Rejected {
            code: Rejection::PermissionDenied,
            ..
        }
    ));
    assert_eq!(sequence(&s), before);
    assert_eq!(
        ok.calls.load(Ordering::SeqCst),
        2,
        "decided, then rolled back"
    );
}

#[test]
fn driver_types_stay_inside_the_adapter() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    for krate in ["devworks-core", "devworks-extension-protocol"] {
        let manifest =
            std::fs::read_to_string(root.join("crates").join(krate).join("Cargo.toml")).unwrap();
        for driver in ["rusqlite", "libsqlite3", "sqlite-vec", "sqlx", "diesel"] {
            assert!(!manifest.contains(driver), "{krate} depends on {driver}");
        }
    }
    fn scan(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let p = entry.unwrap().path();
            if p.is_dir() {
                scan(&p);
            } else if p.extension().is_some_and(|e| e == "rs") {
                let text = std::fs::read_to_string(&p).unwrap();
                assert!(!text.contains("rusqlite"), "{} names rusqlite", p.display());
            }
        }
    }
    scan(&root.join("crates/devworks-core/src"));
}

#[test]
fn a_panicking_responder_never_stops_the_write_owner() {
    let h = Harness::new();
    let s = h.store();
    s.submit_write(
        WriteOptions::fixture(),
        write_job(
            |tx| append(tx, "Committed", json!({})),
            |_| panic!("responder panicked"),
        ),
    )
    .unwrap();
    // The owner keeps serving; the panicking job's commit stands.
    write(&s, |tx| append(tx, "After", json!({}))).unwrap();
    assert_eq!(sequence(&s), 2);
}

#[test]
fn queued_jobs_are_finished_when_the_owner_stops() {
    let h = Harness::new();
    let s = h.store();
    let (release, _) = spawn_blocker(&s);
    let (tx, rx) = mpsc::channel();
    s.submit_write(
        WriteOptions::fixture(),
        write_job(
            |tx| append(tx, "Queued", json!({})),
            move |r| {
                let _ = tx.send(r.map(|_| ()));
            },
        ),
    )
    .unwrap();
    let stopper = std::thread::spawn(move || drop(s));
    // Let the stop request land before the blocker finishes, then release it.
    std::thread::sleep(Duration::from_millis(20));
    release.send(()).unwrap();
    stopper.join().unwrap();
    // Finished either way (dispatched before the stop was seen, or reported not dispatched).
    let outcome = rx
        .recv()
        .expect("queued job was dropped without being finished");
    assert!(
        matches!(
            outcome,
            Ok(())
                | Err(StorageError::StorageUnavailable {
                    cause: Unavailable::WriterStopped,
                    ..
                })
        ),
        "{outcome:?}"
    );
}

/// A write job can hold the last store handle, so the store is dropped on its own write owner.
/// The owner cannot join itself (on Windows the wait never returns and the data root stays
/// locked). It commits the job, records the clean stop and closes, and only then frees the root.
#[test]
fn a_store_dropped_by_its_own_write_job_commits_stops_cleanly_and_frees_the_data_root() {
    let h = Harness::new();
    let s: Arc<dyn ApplicationStore> = Arc::new(h.store());
    let before = sequence(&*s);
    let (dropped, last) = mpsc::channel::<()>();
    let held = s.clone();
    let (tx, rx) = mpsc::channel();
    s.submit_write(
        WriteOptions::fixture(),
        write_job(
            move |tx| {
                let committed = append(tx, "Last", json!({}))?;
                // Once the caller has let go, this job holds the last handle.
                last.recv().unwrap();
                drop(held);
                Ok(committed)
            },
            move |r| {
                let _ = tx.send(r);
            },
        ),
    )
    .unwrap();
    drop(s);
    dropped.send(()).unwrap();
    let outcome = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("the job holding the last handle was never finished");
    assert!(matches!(outcome, Ok(n) if n > before), "{outcome:?}");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let reopened = loop {
        match SqliteStore::open(h.config()) {
            Ok(store) => break store,
            Err(StorageError::StorageUnavailable {
                cause: Unavailable::DataRootInUse,
                ..
            }) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("the data root was not released: {e:?}"),
        }
    };
    assert_eq!(reopened.previous_shutdown(), Some("Clean"));
    assert_eq!(sequence(&reopened), before + 1);
}

#[test]
fn a_cancelled_read_stops_waiting_promptly() {
    let h = Harness::tuned(|c| {
        c.read_connections = 1;
        c.read_wait = Duration::from_secs(30);
    });
    let s = Arc::new(h.store());
    let other = s.clone();
    read_snapshot(&*s, &ReadOptions::default(), move |_| {
        let token = Cancellation::new();
        let waiter_token = token.clone();
        let waiter = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let r = read_snapshot(
                &*other,
                &ReadOptions {
                    cancellation: Some(waiter_token),
                    deadline_ms: None,
                },
                |_| Ok(()),
            );
            (r.map(|_| ()), started.elapsed())
        });
        std::thread::sleep(Duration::from_millis(20));
        token.cancel();
        let (r, waited) = waiter.join().unwrap();
        assert!(matches!(r, Err(StorageError::Cancelled)), "{r:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
        Ok(())
    })
    .unwrap();
}

mod approval_service;

fn seed_pre_publication_snapshot(harness: &Harness, record: &StoredLocalSnapshot) {
    harness
        .raw()
        .execute(
            "INSERT INTO local_snapshots(identity,enabled,state,pin_json,capabilities_json)
         VALUES (?1,?2,'ready',?3,?4)",
            rusqlite::params![
                record.identity,
                record.enabled,
                record.pin.to_string(),
                record.capabilities.to_string()
            ],
        )
        .unwrap();
}

#[test]
fn local_snapshot_schema_keeps_predecessor_writer_compatible() {
    let harness = Harness::new();
    let at_91 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 91)];
    let at_92 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 92)];
    assert_eq!(at_91.last().unwrap().version, 91);
    assert_eq!(at_92.last().unwrap().version, 92);

    // Qualify the actual upgrade, a routine write from the predecessor, and re-entry into
    // the upgraded build. The predecessor never opens the independent local snapshots table.
    drop(SqliteStore::open_with(harness.config(), at_91).unwrap());
    let store = SqliteStore::open_with(harness.config(), at_92).unwrap();
    let registration = StoredLocalSnapshot {
        publication: 0,
        identity: "a".repeat(64),
        enabled: true,
        state: LocalSnapshotState::Ready,
        pin: json!({"manifestSha256": "b".repeat(64)}),
        capabilities: json!({"tools": true}),
    };
    drop(store);
    seed_pre_publication_snapshot(&harness, &registration);

    let actor = ActorId(Id::new("owner-written-by-predecessor").unwrap());
    let owner = actor.clone();
    let predecessor = SqliteStore::open_with(harness.config(), at_91).unwrap();
    assert_eq!(predecessor.info().access, AccessMode::ReadWrite);
    run_write(&predecessor, WriteOptions::recovery(), move |tx| {
        tx.actors().register(
            &owner,
            devworks_core::context::PrincipalKind::Human,
            "Owner",
        )
    })
    .unwrap();
    drop(predecessor);

    let current = SqliteStore::open_with(harness.config(), MIGRATIONS).unwrap();
    assert_eq!(current.compatibility().unwrap().store_schema_version, 96);
    read_snapshot(&current, &ReadOptions::default(), |tx| {
        assert_eq!(
            tx.actors().actor_kind(&actor)?,
            Some(devworks_core::context::PrincipalKind::Human),
        );
        assert_eq!(tx.router().local_snapshots()?, vec![registration.clone()]);
        Ok(())
    })
    .unwrap();
}

#[test]
fn embedded_router_upgrade_rejects_predecessor_access_without_losing_snapshot_registrations() {
    let harness = Harness::new();
    let at_92 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 92)];
    let old = SqliteStore::open_with(harness.config(), at_92).unwrap();
    let registration = StoredLocalSnapshot {
        publication: 0,
        identity: "c".repeat(64),
        enabled: false,
        state: LocalSnapshotState::Ready,
        pin: json!({"manifestSha256":"d".repeat(64)}),
        capabilities: json!({"tools":true}),
    };
    drop(old);
    seed_pre_publication_snapshot(&harness, &registration);

    let at_94 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 94)];
    let current = SqliteStore::open_with(harness.config(), at_94).unwrap();
    let compatibility = current.compatibility().unwrap();
    assert_eq!(compatibility.store_schema_version, 94);
    assert_eq!(
        (compatibility.minimum_reader, compatibility.minimum_writer),
        (93, 94)
    );
    read_snapshot(&current, &ReadOptions::default(), |read| {
        assert_eq!(read.router().local_snapshots()?, vec![registration.clone()]);
        Ok(())
    })
    .unwrap();
    drop(current);
    assert!(matches!(
        SqliteStore::open_with(harness.config(), at_92),
        Err(StorageError::IncompatibleSchema(reason)) if reason.contains("requires reader version 93")
    ));
    let at_93 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 93)];
    let predecessor = SqliteStore::open_with(harness.config(), at_93).unwrap();
    assert!(matches!(
        predecessor.info().access,
        AccessMode::ReadOnly { .. }
    ));
    assert_eq!(
        read_snapshot(&predecessor, &ReadOptions::default(), |read| read
            .router()
            .local_snapshots())
        .unwrap(),
        vec![registration],
    );
}

#[test]
fn protected_route_upgrade_preserves_a_preexisting_embedded_local_connection_name() {
    let harness = Harness::new();
    let at_94 = &MIGRATIONS[..MIGRATIONS.partition_point(|migration| migration.version <= 94)];
    drop(SqliteStore::open_with(harness.config(), at_94).unwrap());
    harness.raw().execute("INSERT INTO router_connections(id,name,profile,endpoint,enabled,credential_revision,lifecycle,revision,created_at,updated_at)
        VALUES('embedded-local','Existing connection','CompatibleChat','https://existing.test',1,0,'Disconnected',1,0,0)",[]).unwrap();
    let current = SqliteStore::open_with(harness.config(), MIGRATIONS).unwrap();
    read_snapshot(&current, &ReadOptions::default(), |r| {
        let existing = r
            .router()
            .connection(&Id::new("embedded-local").unwrap())?
            .unwrap();
        assert_eq!(existing.endpoint, "https://existing.test");
        let host = r
            .router()
            .connection(&Id::new("embedded-local-1").unwrap())?
            .unwrap();
        assert_eq!(host.profile, "EmbeddedLocal");
        assert!(host.credential_ref.is_none());
        Ok(())
    })
    .unwrap();
    drop(current);
    assert!(matches!(SqliteStore::open_with(harness.config(), at_94),
        Err(StorageError::IncompatibleSchema(reason)) if reason.contains("requires reader version 95")));
}

#[test]
fn rsi_upgrade_reserves_legacy_adapter_preregistration() {
    use devworks_core::protocol::ProjectId;
    let h = Harness::new();
    let at95 = &MIGRATIONS[..MIGRATIONS.partition_point(|m| m.version <= 95)];
    let old = SqliteStore::open_with(h.config(), at95).unwrap();
    devworks_test_support::seed::projects(
        &old,
        &[devworks_test_support::seed::ProjectSeed::new("proj")],
    )
    .unwrap();
    let split = "a".repeat(64);
    let manifest = format!("sha256:{split}");
    run_write(&old,WriteOptions::fixture(),move|tx|tx.evals().insert_eval_evidence(&EvalEvidence{
        project_id:ProjectId(Id::new("proj").unwrap()),run_id:Id::new("run").unwrap(),
        key:"sealed_comparison/preregistration".into(),body:json!({"preregistration":{"bindings":{"sealedSplitManifestDigest":manifest},"preregistrationDigest":"sha256:test"}}),calibration:None})).unwrap();
    drop(old);
    let current = SqliteStore::open_with(h.config(), MIGRATIONS).unwrap();
    let marker = read_snapshot(&current, &ReadOptions::default(), |r| {
        r.evals().eval_evidence(
            &ProjectId(Id::new("proj").unwrap()),
            &Id::new("sealed-comparison-spent-split-ledger").unwrap(),
            &format!("sealed/reservation/{split}"),
        )
    })
    .unwrap();
    assert_eq!(
        marker,
        Some(json!({"family":"adapter","run":"run","binding":"sha256:test"}))
    );
    drop(current);
    assert!(matches!(
        SqliteStore::open_with(h.config(), at95)
            .unwrap()
            .info()
            .access,
        AccessMode::ReadOnly { .. }
    ));
}
