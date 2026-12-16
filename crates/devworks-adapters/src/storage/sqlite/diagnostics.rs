//! SQLite diagnostic log records: `diagnostic_records` (migration 12) and the storage health
//! probes of [`SqliteStore`] (OPS-01).
use super::conn::db;
use super::repos::{Snapshot, Unit};
use super::support::{corrupt, id_of, invalid, page_limit};
use super::{DATABASE_FILE, MIGRATIONS, SqliteStore, migrations};
use devworks_core::locks::LockExt;
use devworks_core::ports::diagnostics::{
    Metric, StorageDatabase, StorageFiles, StorageHealthProbe,
};
use devworks_core::ports::storage::*;
use devworks_core::protocol::{ActorId, Id, OperationId, ProjectId};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

fn opt_id(s: Option<String>) -> Result<Option<Id>, StorageError> {
    s.map(id_of).transpose()
}

const COLUMNS: &str = "sequence,id,recorded_at,severity,component,code,message,origin,actor_id,\
    correlation_id,project_id,operation,operation_id,target_kind,target_id,\
    stage,source_revision,attempt,started_at,finished_at,progress_completed,\
    progress_total,outcome,error_class,output,output_omitted_bytes,\
    redactions,evidence_json,metrics_json,recovery_json";

struct Raw {
    sequence: i64,
    id: String,
    recorded_at: i64,
    severity: String,
    component: String,
    code: String,
    message: String,
    origin: String,
    actor: String,
    correlation: Option<String>,
    project: Option<String>,
    operation: Option<String>,
    operation_id: Option<String>,
    target_kind: Option<String>,
    target_id: Option<String>,
    stage: Option<String>,
    source_revision: Option<String>,
    attempt: Option<i64>,
    started_at: Option<i64>,
    finished_at: Option<i64>,
    completed: Option<i64>,
    total: Option<i64>,
    outcome: Option<String>,
    error_class: Option<String>,
    output: Option<String>,
    omitted: i64,
    redactions: i64,
    evidence: Option<String>,
    metrics: String,
    recovery: String,
}
fn raw(r: &Row<'_>) -> rusqlite::Result<Raw> {
    Ok(Raw {
        sequence: r.get(0)?,
        id: r.get(1)?,
        recorded_at: r.get(2)?,
        severity: r.get(3)?,
        component: r.get(4)?,
        code: r.get(5)?,
        message: r.get(6)?,
        origin: r.get(7)?,
        actor: r.get(8)?,
        correlation: r.get(9)?,
        project: r.get(10)?,
        operation: r.get(11)?,
        operation_id: r.get(12)?,
        target_kind: r.get(13)?,
        target_id: r.get(14)?,
        stage: r.get(15)?,
        source_revision: r.get(16)?,
        attempt: r.get(17)?,
        started_at: r.get(18)?,
        finished_at: r.get(19)?,
        completed: r.get(20)?,
        total: r.get(21)?,
        outcome: r.get(22)?,
        error_class: r.get(23)?,
        output: r.get(24)?,
        omitted: r.get(25)?,
        redactions: r.get(26)?,
        evidence: r.get(27)?,
        metrics: r.get(28)?,
        recovery: r.get(29)?,
    })
}
fn record(r: Raw) -> Result<StoredDiagnostic, StorageError> {
    Ok(StoredDiagnostic {
        sequence: r.sequence,
        id: id_of(r.id)?,
        recorded_at_ms: r.recorded_at,
        severity: r.severity,
        component: r.component,
        code: r.code,
        message: r.message,
        origin: r.origin,
        actor: ActorId(id_of(r.actor)?),
        correlation_id: opt_id(r.correlation)?,
        project_id: opt_id(r.project)?.map(ProjectId),
        operation: r.operation,
        operation_id: opt_id(r.operation_id)?.map(OperationId),
        target_kind: r.target_kind,
        target_id: opt_id(r.target_id)?,
        stage: r.stage,
        source_revision: r.source_revision,
        attempt: r.attempt,
        started_at_ms: r.started_at,
        finished_at_ms: r.finished_at,
        progress_completed: r.completed,
        progress_total: r.total,
        outcome: r.outcome,
        error_class: r.error_class,
        output: r.output,
        output_omitted_bytes: r.omitted,
        redactions: r.redactions,
        evidence_json: r.evidence,
        metrics_json: r.metrics,
        recovery_json: r.recovery,
    })
}

fn equals(column: &str, v: Option<String>, clauses: &mut Vec<String>, p: &mut Vec<Sql>) {
    if let Some(v) = v {
        clauses.push(format!("{column} = ?"));
        p.push(Sql::Text(v));
    }
}

/// The `WHERE` clause and parameters of a filter (without ordering or limit).
fn predicate(f: &DiagnosticFilter) -> (String, Vec<Sql>) {
    let mut clauses = vec!["sequence > ?".to_owned()];
    let mut p: Vec<Sql> = vec![Sql::Integer(f.after_sequence)];
    if let Some(b) = f.before_sequence {
        clauses.push("sequence < ?".into());
        p.push(Sql::Integer(b));
    }
    if let Some(c) = &f.component {
        // Exact, case-sensitive: `LIKE` folds ASCII case, which would let a component spelled in
        // another case pass for a host channel.
        clauses.push("(component = ? OR substr(component, 1, ?) = ?)".into());
        p.push(Sql::Text(c.clone()));
        p.push(Sql::Integer(c.chars().count() as i64 + 1));
        p.push(Sql::Text(format!("{c}.")));
    }
    if let Some(r) = f.min_severity {
        clauses.push("severity_rank >= ?".into());
        p.push(Sql::Integer(i64::from(r)));
    }
    let text = |i: Option<&Id>| i.map(|i| i.as_str().to_owned());
    equals("outcome", f.outcome.clone(), &mut clauses, &mut p);
    equals("operation", f.operation.clone(), &mut clauses, &mut p);
    equals(
        "operation_id",
        text(f.operation_id.as_ref().map(|o| &o.0)),
        &mut clauses,
        &mut p,
    );
    equals(
        "correlation_id",
        text(f.correlation_id.as_ref()),
        &mut clauses,
        &mut p,
    );
    equals(
        "target_id",
        text(f.target_id.as_ref()),
        &mut clauses,
        &mut p,
    );
    equals("stage", f.stage.clone(), &mut clauses, &mut p);
    equals(
        "project_id",
        text(f.project_id.as_ref().map(|o| &o.0)),
        &mut clauses,
        &mut p,
    );
    if let DiagnosticAudience::Project(project) = &f.audience {
        clauses.push("(project_id IS NULL OR project_id = ?)".into());
        p.push(Sql::Text(project.0.as_str().to_owned()));
    }
    if let Some(s) = &f.search {
        // ASCII case-insensitive substring of any searchable member.
        clauses.push(
            "(instr(lower(code), lower(?)) > 0 OR instr(lower(message), lower(?)) > \
                0 OR instr(lower(coalesce(stage, '')), lower(?)) > 0 OR \
                instr(lower(coalesce(operation, '')), lower(?)) > 0 OR \
                instr(lower(coalesce(output, '')), lower(?)) > 0)"
                .into(),
        );
        for _ in 0..5 {
            p.push(Sql::Text(s.clone()));
        }
    }
    if let Some(t) = f.since_ms {
        clauses.push("recorded_at >= ?".into());
        p.push(Sql::Integer(t));
    }
    if let Some(t) = f.until_ms {
        clauses.push("recorded_at <= ?".into());
        p.push(Sql::Integer(t));
    }
    (clauses.join(" AND "), p)
}

fn list(
    conn: &Connection,
    f: &DiagnosticFilter,
    limit: u16,
) -> Result<Vec<StoredDiagnostic>, StorageError> {
    page_limit(limit)?;
    let (clause, mut p) = predicate(f);
    p.push(Sql::Integer(i64::from(limit)));
    let order = if f.descending { "DESC" } else { "ASC" };
    let mut s = db(conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM diagnostic_records WHERE {clause} ORDER BY sequence {order} LIMIT ?"
    )))?;
    let rows =
        db(db(s.query_map(params_from_iter(p), raw))?.collect::<rusqlite::Result<Vec<_>>>())?;
    rows.into_iter().map(record).collect()
}
fn count(conn: &Connection, f: &DiagnosticFilter) -> Result<i64, StorageError> {
    let (clause, p) = predicate(f);
    db(conn.query_row(
        &format!("SELECT count(*) FROM diagnostic_records WHERE {clause}"),
        params_from_iter(p),
        |r| r.get(0),
    ))
}
fn one(conn: &Connection, id: &Id) -> Result<Option<StoredDiagnostic>, StorageError> {
    let found = db(conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM diagnostic_records WHERE id=?1"),
            [id.as_str()],
            raw,
        )
        .optional())?;
    found.map(record).transpose()
}
fn stats(conn: &Connection) -> Result<DiagnosticStats, StorageError> {
    let (records, oldest): (i64, Option<i64>) = db(conn.query_row(
        "SELECT count(*), min(recorded_at) FROM diagnostic_records",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ))?;
    let latest: Option<i64> = db(conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name='diagnostic_records'",
            [],
            |r| r.get(0),
        )
        .optional())?;
    let pruned_through: i64 = db(conn.query_row(
        "SELECT pruned_through FROM diagnostic_retention WHERE singleton=1",
        [],
        |r| r.get(0),
    ))?;
    let version: i64 = db(conn.query_row(
        "SELECT schema_version FROM store_meta WHERE singleton=1",
        [],
        |row| row.get(0),
    ))?;
    let retention_generation = if version >= 68 {
        db(conn.query_row(
            "SELECT retention_generation FROM diagnostic_retention WHERE singleton=1",
            [],
            |r| r.get(0),
        ))?
    } else {
        0
    };
    Ok(DiagnosticStats {
        records,
        latest_sequence: latest.unwrap_or(0),
        oldest_recorded_at_ms: oldest,
        pruned_through,
        retention_generation,
    })
}

fn export_intent(
    conn: &Connection,
    actor: &ActorId,
    scope_key: &str,
    request_key: &str,
) -> Result<Option<ExportIntent>, StorageError> {
    type Row = (String, String, Option<String>, String, i64);
    let found: Option<Row> = db(conn
        .query_row(
            "SELECT project_id,selection_sha256,command,claim,created_at FROM diagnostic_exports WHERE actor_id=?1 AND scope_key=?2 AND request_key=?3",
            params![actor.0.as_str(), scope_key, request_key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional())?;
    found
        .map(|(project, selection, command, claim, created)| {
            Ok(ExportIntent {
                actor: actor.clone(),
                scope_key: scope_key.to_owned(),
                request_key: request_key.to_owned(),
                project_id: ProjectId(id_of(project)?),
                selection_sha256: selection,
                command,
                claim,
                created_at_ms: created,
            })
        })
        .transpose()
}

macro_rules! diagnostic_reads {
    ($t:ty) => {
        impl DiagnosticRead for $t {
            fn diagnostic(&self, id: &Id) -> Result<Option<StoredDiagnostic>, StorageError> {
                one(self.conn, id)
            }
            fn diagnostics(
                &self,
                filter: &DiagnosticFilter,
                limit: u16,
            ) -> Result<Vec<StoredDiagnostic>, StorageError> {
                list(self.conn, filter, limit)
            }
            fn count_diagnostics(&self, filter: &DiagnosticFilter) -> Result<i64, StorageError> {
                count(self.conn, filter)
            }
            fn diagnostic_stats(&self) -> Result<DiagnosticStats, StorageError> {
                stats(self.conn)
            }
            fn export_intent(
                &self,
                actor: &ActorId,
                scope_key: &str,
                request_key: &str,
            ) -> Result<Option<ExportIntent>, StorageError> {
                export_intent(self.conn, actor, scope_key, request_key)
            }
        }
    };
}
diagnostic_reads!(Snapshot<'_>);
diagnostic_reads!(Unit<'_>);

impl DiagnosticRepository for Unit<'_> {
    fn append_diagnostic(
        &mut self,
        d: &StoredDiagnostic,
    ) -> Result<StoredDiagnostic, StorageError> {
        let rank = severity_rank(&d.severity)
            .ok_or_else(|| invalid(format!("unknown severity '{}'", d.severity)))?;
        if one(self.conn, &d.id)?.is_some() {
            return Err(StorageError::Duplicate {
                kind: "diagnostic",
                id: d.id.as_str().to_owned(),
            });
        }
        let opt = |v: &Option<Id>| v.as_ref().map(|i| i.as_str().to_owned());
        db(self.conn.execute(
            "INSERT INTO diagnostic_records(id,recorded_at,severity,severity_rank,\
                component,code,message,origin,actor_id,correlation_id,project_id,\
                operation,operation_id,target_kind,target_id,stage,source_revision,\
                attempt,started_at,finished_at,progress_completed,progress_total,\
                outcome,error_class,output,output_omitted_bytes,redactions,\
                evidence_json,metrics_json,recovery_json) VALUES(?1,?2,?3,?4,?5,?6,?7,\
                ?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,\
                ?26,?27,?28,?29,?30)",
            params![
                d.id.as_str(),
                d.recorded_at_ms,
                d.severity,
                i64::from(rank),
                d.component,
                d.code,
                d.message,
                d.origin,
                d.actor.0.as_str(),
                opt(&d.correlation_id),
                d.project_id.as_ref().map(|p| p.0.as_str().to_owned()),
                d.operation,
                d.operation_id.as_ref().map(|o| o.0.as_str().to_owned()),
                d.target_kind,
                opt(&d.target_id),
                d.stage,
                d.source_revision,
                d.attempt,
                d.started_at_ms,
                d.finished_at_ms,
                d.progress_completed,
                d.progress_total,
                d.outcome,
                d.error_class,
                d.output,
                d.output_omitted_bytes,
                d.redactions,
                d.evidence_json,
                d.metrics_json,
                d.recovery_json,
            ],
        ))?;
        let sequence = self.conn.last_insert_rowid();
        Ok(StoredDiagnostic {
            sequence,
            ..d.clone()
        })
    }

    fn prune_diagnostics(
        &mut self,
        older_than_ms: i64,
        keep_at_most: i64,
    ) -> Result<PrunedDiagnostics, StorageError> {
        if keep_at_most < 0 {
            return Err(invalid("the record cap is non-negative"));
        }
        use super::maintenance::raise_diagnostic_boundary;
        use super::retention_policy::DIAGNOSTIC_HOLD;

        let mut boundary = 0;
        let mut remove = |filter: &str, argument: i64| {
            let sql = format!(
                "DELETE FROM diagnostic_records WHERE sequence IN (
                   SELECT r.sequence FROM diagnostic_records r
                   WHERE ({filter}) AND ({DIAGNOSTIC_HOLD}) IS NULL
                   ORDER BY r.sequence LIMIT 500
                 ) RETURNING sequence"
            );
            let mut statement = db(self.conn.prepare_cached(&sql))?;
            let rows = db(statement.query_map([argument], |row| row.get::<_, i64>(0)))?;
            let mut removed = 0;
            for row in rows {
                boundary = boundary.max(db(row)?);
                removed += 1;
            }
            Ok::<_, StorageError>(removed)
        };
        let expired = remove("r.recorded_at < ?1", older_than_ms)?;
        let over_cap = remove(
            "r.sequence <= (SELECT sequence FROM diagnostic_records ORDER BY sequence DESC LIMIT 1 OFFSET ?1)",
            keep_at_most,
        )?;
        if boundary > 0 {
            raise_diagnostic_boundary(self.conn, boundary)?;
        }
        // An intent with a command is replay evidence owned by the gateway.
        db(self.conn.execute(
            "DELETE FROM diagnostic_exports WHERE rowid IN (
                SELECT rowid FROM diagnostic_exports WHERE command IS NULL AND created_at < ?1
                ORDER BY created_at,rowid LIMIT 500
            )",
            [older_than_ms],
        ))?;
        Ok(PrunedDiagnostics { expired, over_cap })
    }

    fn claim_export_intent(&mut self, i: &ExportIntent) -> Result<ExportIntent, StorageError> {
        if i.command.is_some() {
            return Err(invalid(
                "an export intent is claimed before its command exists",
            ));
        }
        // Insert-if-absent, then re-read inside the same write: exactly one claimant per
        // receipt identity, and an existing intent is never touched.
        db(self.conn.execute(
            "INSERT INTO diagnostic_exports(actor_id,scope_key,request_key,\
                project_id,selection_sha256,command,claim,created_at) VALUES(?1,?2,?3,\
                ?4,?5,NULL,?6,?7) ON CONFLICT(actor_id,scope_key,request_key) DO NOTHING",
            params![
                i.actor.0.as_str(),
                i.scope_key,
                i.request_key,
                i.project_id.0.as_str(),
                i.selection_sha256,
                i.claim,
                i.created_at_ms,
            ],
        ))?;
        export_intent(self.conn, &i.actor, &i.scope_key, &i.request_key)?
            .ok_or_else(|| corrupt("a claimed export intent is missing"))
    }

    fn complete_export_intent(
        &mut self,
        i: &ExportIntent,
        command: &str,
    ) -> Result<bool, StorageError> {
        Ok(db(self.conn.execute(
            "UPDATE diagnostic_exports SET command=?5 WHERE actor_id=?1 AND scope_key=?2 AND request_key=?3 AND claim=?4 AND command IS NULL",
            params![i.actor.0.as_str(), i.scope_key, i.request_key, i.claim, command],
        ))? == 1)
    }

    fn take_over_export_intent(
        &mut self,
        i: &ExportIntent,
        from: &str,
    ) -> Result<bool, StorageError> {
        Ok(db(self.conn.execute(
            "UPDATE diagnostic_exports SET claim=?5, created_at=?6 WHERE actor_id=?1 AND scope_key=?2 AND request_key=?3 AND claim=?4 AND command IS NULL",
            params![
                i.actor.0.as_str(),
                i.scope_key,
                i.request_key,
                from,
                i.claim,
                i.created_at_ms
            ],
        ))? == 1)
    }

    fn release_export_intent(&mut self, i: &ExportIntent) -> Result<bool, StorageError> {
        Ok(db(self.conn.execute(
            "DELETE FROM diagnostic_exports WHERE actor_id=?1 AND scope_key=?2 AND request_key=?3 AND claim=?4 AND command IS NULL",
            params![i.actor.0.as_str(), i.scope_key, i.request_key, i.claim],
        ))? == 1)
    }
}

// ---------------------------------------------------------------------------------------------
// Storage health probes

fn file_bytes(path: &Path) -> Metric {
    match std::fs::metadata(path) {
        Ok(m) => Metric::Available(m.len()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Metric::Available(0),
        Err(e) => Metric::Unavailable(format!("{}: {e}", path.display())),
    }
}

/// Bytes available to this user and the size of the volume holding `dir`.
#[cfg(unix)]
// `statvfs` field widths differ between platforms (32-bit block counts on macOS).
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
pub(crate) fn volume(dir: &Path) -> (Metric, Metric) {
    use std::os::unix::ffi::OsStrExt;
    let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        let why = "the data-root path contains a NUL byte".to_owned();
        return (Metric::Unavailable(why.clone()), Metric::Unavailable(why));
    };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `s` a writable statvfs the call fills.
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        let why = format!("statvfs failed: {}", std::io::Error::last_os_error());
        return (Metric::Unavailable(why.clone()), Metric::Unavailable(why));
    }
    let frsize = if s.f_frsize > 0 {
        s.f_frsize as u64
    } else {
        s.f_bsize as u64
    };
    (
        Metric::Available((s.f_bavail as u64).saturating_mul(frsize)),
        Metric::Available((s.f_blocks as u64).saturating_mul(frsize)),
    )
}
#[cfg(windows)]
pub(crate) fn volume(dir: &Path) -> (Metric, Metric) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
    let (mut available, mut total, mut free) = (0u64, 0u64, 0u64);
    // SAFETY: `wide` is a NUL-terminated UTF-16 path and the outputs are writable u64s.
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok == 0 {
        let why = format!(
            "GetDiskFreeSpaceExW failed: {}",
            std::io::Error::last_os_error()
        );
        return (Metric::Unavailable(why.clone()), Metric::Unavailable(why));
    }
    (Metric::Available(available), Metric::Available(total))
}
#[cfg(not(any(unix, windows)))]
pub(crate) fn volume(_: &Path) -> (Metric, Metric) {
    let why = "free-space reporting is not supported on this platform".to_owned();
    (Metric::Unavailable(why.clone()), Metric::Unavailable(why))
}

/// Schema object names (tables, indexes, triggers, views) of a connection, excluding SQLite's
/// own and FTS shadow tables' internals that SQLite creates itself.
fn objects(conn: &Connection) -> Result<BTreeSet<String>, StorageError> {
    let mut s = db(conn.prepare(
        "SELECT type || ':' || name FROM sqlite_schema WHERE name NOT LIKE 'sqlite_stat%'",
    ))?;
    let names = db(db(s.query_map([], |r| r.get::<_, String>(0)))?.collect())?;
    Ok(names)
}

type SchemaObjects = BTreeSet<String>;
type SchemaCell = Arc<Mutex<Option<SchemaObjects>>>;

/// Only immutable expected metadata is cached. Each live database is still inspected anew.
struct ExpectedSchemas {
    versions: Mutex<BTreeMap<i64, SchemaCell>>,
}
impl ExpectedSchemas {
    const fn new() -> Self {
        Self {
            versions: Mutex::new(BTreeMap::new()),
        }
    }
    fn get(
        &self,
        version: i64,
        build: impl FnOnce() -> Result<SchemaObjects, StorageError>,
    ) -> Result<SchemaObjects, StorageError> {
        let cell = self
            .versions
            .locked()
            .entry(version)
            .or_insert_with(|| Arc::new(Mutex::new(None)))
            .clone();
        // Single-flight per version. The global map lock is released before building the
        // private in-memory schema; no actual store transaction or writer is involved.
        let mut ready = cell.locked();
        if let Some(found) = ready.as_ref() {
            return Ok(found.clone());
        }
        let found = build()?;
        *ready = Some(found.clone());
        Ok(found)
    }
}
static EXPECTED_SCHEMAS: ExpectedSchemas = ExpectedSchemas::new();

/// The schema objects of a freshly migrated store at `version` (computed once per version).
fn expected_objects(version: i64) -> Result<SchemaObjects, StorageError> {
    EXPECTED_SCHEMAS.get(version, || build_expected_objects(version))
}
fn build_expected_objects(version: i64) -> Result<SchemaObjects, StorageError> {
    let conn = db(Connection::open_in_memory())?;
    db(conn.pragma_update(None, "foreign_keys", true))?;
    let through: Vec<_> = MIGRATIONS
        .iter()
        .copied()
        .filter(|m| m.version <= version)
        .collect();
    migrations::prepare(&conn, &through, || "expected-schema".into(), 0, "health")?;
    objects(&conn)
}

/// Complete cold immutable catalogue work before a runtime can launch its health monitor.
/// A diagnostic failure does not change store admission; database() still reports/retries it.
pub(super) fn prepare_expected_schema(version: i64) {
    let _ = expected_objects(version);
}

impl SqliteStore {
    fn directory(&self) -> &Path {
        self.database_path().parent().unwrap_or(Path::new("."))
    }
}

impl StorageHealthProbe for SqliteStore {
    fn files(&self) -> StorageFiles {
        let dir = self.directory();
        let (free, total) = volume(dir);
        StorageFiles {
            database_bytes: file_bytes(&dir.join(DATABASE_FILE)),
            wal_bytes: file_bytes(&dir.join(format!("{DATABASE_FILE}-wal"))),
            free_bytes: free,
            total_bytes: total,
        }
    }

    fn database(&self) -> Result<StorageDatabase, StorageError> {
        let compatibility = self.compatibility()?;
        let lease = self.lease(None)?;
        let conn = lease.conn.as_ref().expect("leased");
        let journal_mode: String = db(conn.query_row("PRAGMA journal_mode", [], |r| r.get(0)))?;
        let page_size: i64 = db(conn.query_row("PRAGMA page_size", [], |r| r.get(0)))?;
        let page_count: i64 = db(conn.query_row("PRAGMA page_count", [], |r| r.get(0)))?;
        let freelist: i64 = db(conn.query_row("PRAGMA freelist_count", [], |r| r.get(0)))?;
        let present = objects(conn)?;
        let expected = expected_objects(compatibility.store_schema_version)?;
        let missing: Vec<String> = expected.difference(&present).cloned().collect();
        Ok(StorageDatabase {
            compatibility,
            journal_mode: journal_mode.to_ascii_lowercase(),
            page_size: page_size.max(0) as u64,
            page_count: page_count.max(0) as u64,
            freelist_pages: freelist.max(0) as u64,
            expected_objects: expected.len() as u64,
            missing_objects: missing,
        })
    }

    fn integrity(&self, cancellation: &Cancellation) -> Result<IntegrityReport, StorageError> {
        self.check_integrity(cancellation)
    }
}

#[cfg(test)]
mod expected_schema_tests {
    use super::*;
    use std::sync::{
        Barrier,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn cold_catalogue_is_single_flight_and_preserves_exact_native_schema_objects() {
        let harness = super::super::tests::Harness::new();
        let store = harness.store(); // Register the same native SQLite runtime as store boot.
        let version = MIGRATIONS.last().unwrap().version;
        let cache = Arc::new(ExpectedSchemas::new());
        let barrier = Arc::new(Barrier::new(4));
        let builds = Arc::new(AtomicUsize::new(0));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let (cache, barrier, builds) = (cache.clone(), barrier.clone(), builds.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    cache
                        .get(version, || {
                            builds.fetch_add(1, Ordering::SeqCst);
                            build_expected_objects(version)
                        })
                        .unwrap()
                })
            })
            .collect();
        let mut results = workers.into_iter().map(|w| w.join().unwrap());
        let expected = results.next().unwrap();
        assert!(expected.contains("index:diagnostic_records_recorded"));
        assert!(results.all(|set| set == expected));
        assert_eq!(
            builds.load(Ordering::SeqCst),
            1,
            "concurrent cold owners build once"
        );
        assert_eq!(
            cache
                .get(version, || panic!("ready catalogue rebuilt"))
                .unwrap(),
            expected
        );
        // The cache contains expected names only; the actual database is still inspected.
        let healthy = store.database().unwrap();
        assert!(healthy.missing_objects.is_empty());
        assert_eq!(healthy.expected_objects, expected.len() as u64);
    }

    #[test]
    fn store_open_finishes_pure_catalogue_work_before_any_monitor_can_start() {
        let harness = super::super::tests::Harness::new();
        let store = harness.store();
        let version = store.compatibility().unwrap().store_schema_version;
        let cell = EXPECTED_SCHEMAS
            .versions
            .lock()
            .unwrap()
            .get(&version)
            .cloned()
            .expect("store opening owns expected catalogue preparation");
        let expected = cell.lock().unwrap().as_ref().unwrap().clone();
        assert!(!expected.is_empty());
        // Warming expected metadata must never cache the health of this real database.
        store
            .with_writer_connection(|conn| {
                db(conn.execute_batch("DROP INDEX diagnostic_records_recorded"))
            })
            .unwrap();
        let changed = store.database().unwrap();
        assert_eq!(
            changed.missing_objects,
            vec!["index:diagnostic_records_recorded"]
        );
        assert_eq!(changed.expected_objects, expected.len() as u64);
    }

    #[test]
    fn a_failed_pure_build_remains_retryable_and_returned_sets_cannot_mutate_the_cache() {
        let cache = ExpectedSchemas::new();
        assert!(matches!(
            cache.get(1, || Err(invalid("controlled expected schema failure"))),
            Err(StorageError::InvalidRecord(_))
        ));
        let expected = BTreeSet::from(["table:actual-name".to_owned()]);
        let mut returned = cache.get(1, || Ok(expected.clone())).unwrap();
        returned.clear();
        assert_eq!(
            cache
                .get(1, || panic!("successful catalogue rebuilt"))
                .unwrap(),
            expected
        );
    }
}
