//! Bounded, insert-only eval reports (migration 24).
use super::conn::db;
use super::repos::{EVENT_COLUMNS, Snapshot, Unit, event_of, event_row};
use super::support::{corrupt, id_of, invalid, page_limit};
use devworks_core::ports::storage::*;
use devworks_core::protocol::{Id, ProjectId};
use rusqlite::{Connection, OptionalExtension, params};

fn runs<P: rusqlite::Params>(
    conn: &Connection,
    tail: &str,
    params: P,
) -> Result<Vec<StoredEvalRun>, StorageError> {
    let mut statement = db(conn.prepare_cached(&format!(
        "SELECT id,suite_id,suite_revision,project_id,session_id,\
            session_revision,session_sequence,measurement_digest,created_at,\
            source_watermark,report_json FROM eval_runs WHERE {tail}"
    )))?;
    let rows = db(db(statement.query_map(params, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, String>(7)?,
            row.get::<_, i64>(8)?,
            row.get::<_, i64>(9)?,
            row.get::<_, String>(10)?,
        ))
    }))?
    .collect::<rusqlite::Result<Vec<_>>>())?;
    rows.into_iter()
        .map(
            |(
                run,
                suite,
                suite_revision,
                project,
                session,
                session_revision,
                session_sequence,
                measurement_digest,
                created_at_ms,
                source_watermark,
                report,
            )| {
                Ok(StoredEvalRun {
                    id: id_of(run)?,
                    suite_id: id_of(suite)?,
                    suite_revision,
                    project_id: project.map(id_of).transpose()?.map(ProjectId),
                    session_id: id_of(session)?,
                    session_revision,
                    session_sequence,
                    measurement_digest,
                    created_at_ms,
                    source_watermark,
                    report: serde_json::from_str(&report)
                        .map_err(|_| corrupt("invalid eval report JSON"))?,
                })
            },
        )
        .collect()
}
// Actor kind is durable attribution. A denied attempt has no CommandDecided event.
// Validate the secret-free admission binding in the eval owner, so a legacy or damaged MCP
// record can still contribute explicit unavailable coverage.
const MCP_COMMAND_FILTER: &str = "aggregate_kind='command' AND kind='CommandDecided'
    AND project_id IS NOT NULL AND actor_id IN (SELECT id FROM actors WHERE kind='mcp_client')";

fn mcp_events<P: rusqlite::Params>(
    conn: &Connection,
    tail: &str,
    values: P,
) -> Result<Vec<EventRecord>, StorageError> {
    let mut statement = db(conn.prepare_cached(&format!(
        "SELECT {EVENT_COLUMNS} FROM events WHERE {MCP_COMMAND_FILTER} AND {tail}"
    )))?;
    let rows = db(statement.query_map(values, event_row))?;
    db(rows.collect::<rusqlite::Result<Vec<_>>>())?
        .into_iter()
        .map(event_of)
        .collect()
}

fn mcp_runs<P: rusqlite::Params>(
    conn: &Connection,
    tail: &str,
    values: P,
) -> Result<Vec<StoredMcpEvalRun>, StorageError> {
    let mut statement = db(conn.prepare_cached(&format!(
        "SELECT id,project_id,command_id,source_sequence,measurement_digest,evidence_digest,
            report_json FROM mcp_eval_runs WHERE {tail}"
    )))?;
    let rows = db(statement.query_map(values, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get::<_, String>(6)?,
        ))
    }))?;
    db(rows.collect::<rusqlite::Result<Vec<_>>>())?
        .into_iter()
        .map(
            |(id, project, command, sequence, measurement, evidence, report)| {
                Ok(StoredMcpEvalRun {
                    id: id_of(id)?,
                    project_id: ProjectId(id_of(project)?),
                    command_id: id_of(command)?,
                    source_sequence: sequence,
                    measurement_digest: measurement,
                    evidence_digest: evidence,
                    report: serde_json::from_str(&report)
                        .map_err(|_| corrupt("invalid MCP eval report JSON"))?,
                })
            },
        )
        .collect()
}

macro_rules! eval_reads {
    ($type:ty) => {
        impl EvalRead for $type {
            fn mcp_command_event(
                &self,
                project: &ProjectId,
                command: &Id,
            ) -> Result<Option<EventRecord>, StorageError> {
                Ok(mcp_events(
                    self.conn,
                    "project_id=?1 AND aggregate_id=?2 ORDER BY seq LIMIT 1",
                    params![project.0.as_str(), command.as_str()],
                )?
                .into_iter()
                .next())
            }

            fn mcp_command_events(
                &self,
                after: i64,
                through: i64,
                limit: u16,
            ) -> Result<Vec<EventRecord>, StorageError> {
                page_limit(limit)?;
                mcp_events(
                    self.conn,
                    "seq>?1 AND seq<=?2 ORDER BY seq LIMIT ?3",
                    params![after, through, limit],
                )
            }

            fn mcp_eval_run(&self, id: &Id) -> Result<Option<StoredMcpEvalRun>, StorageError> {
                Ok(mcp_runs(self.conn, "id=?1", [id.as_str()])?
                    .into_iter()
                    .next())
            }

            fn mcp_eval_runs(
                &self,
                project: &ProjectId,
                command: &Id,
                after: Option<&Id>,
                limit: u16,
            ) -> Result<Vec<StoredMcpEvalRun>, StorageError> {
                page_limit(limit)?;
                mcp_runs(
                    self.conn,
                    "project_id=?1 AND command_id=?2 AND id>?3 ORDER BY id LIMIT ?4",
                    params![
                        project.0.as_str(),
                        command.as_str(),
                        after.map_or("", Id::as_str),
                        limit
                    ],
                )
            }

            fn eval_run(&self, id: &Id) -> Result<Option<StoredEvalRun>, StorageError> {
                Ok(runs(self.conn, "id=?1", [id.as_str()])?.into_iter().next())
            }
            fn eval_runs(
                &self,
                session_id: &Id,
                after: Option<&Id>,
                limit: u16,
            ) -> Result<Vec<StoredEvalRun>, StorageError> {
                page_limit(limit)?;
                runs(
                    self.conn,
                    "session_id=?1 AND id>?2 ORDER BY id LIMIT ?3",
                    params![
                        session_id.as_str(),
                        after.map_or("", Id::as_str),
                        i64::from(limit)
                    ],
                )
            }
        }
    };
}
eval_reads!(Snapshot<'_>);
eval_reads!(Unit<'_>);

impl EvalRepository for Unit<'_> {
    fn insert_mcp_eval_run(&mut self, run: &StoredMcpEvalRun) -> Result<(), StorageError> {
        let report = serde_json::to_string(&run.report)
            .map_err(|_| invalid("cannot serialize MCP eval report"))?;
        if report.len() > MAX_EVAL_REPORT_BYTES
            || !devworks_core::fingerprint::is_sha256_hex(&run.measurement_digest)
            || !devworks_core::fingerprint::is_sha256_hex(&run.evidence_digest)
            || !self
                .mcp_command_event(&run.project_id, &run.command_id)?
                .is_some_and(|e| e.sequence == run.source_sequence)
        {
            return Err(invalid("MCP eval report evidence or identity"));
        }
        db(self.conn.execute(
            "INSERT INTO mcp_eval_runs (id,project_id,command_id,source_sequence,
                measurement_digest,evidence_digest,report_json) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![
                run.id.as_str(),
                run.project_id.0.as_str(),
                run.command_id.as_str(),
                run.source_sequence,
                run.measurement_digest,
                run.evidence_digest,
                report
            ],
        ))?;
        Ok(())
    }

    fn insert_eval_run(&mut self, run: &StoredEvalRun) -> Result<(), StorageError> {
        if run.suite_revision < 0
            || run.session_revision < 0
            || run.session_sequence < 0
            || run.created_at_ms < 0
            || run.source_watermark < 0
        {
            return Err(invalid(
                "eval revisions, sequence, time and watermark must be nonnegative",
            ));
        }
        if !devworks_core::fingerprint::is_sha256_hex(&run.measurement_digest) {
            return Err(invalid("eval measurement digest must be lowercase SHA-256"));
        }
        let report = serde_json::to_string(&run.report)
            .map_err(|_| invalid("eval report cannot be serialized"))?;
        if report.len() > MAX_EVAL_REPORT_BYTES {
            return Err(invalid("eval report exceeds size bound"));
        }
        if self.eval_run(&run.id)?.is_some() {
            return Err(StorageError::Duplicate {
                kind: "eval_run",
                id: run.id.as_str().into(),
            });
        }
        let session = db(self
            .conn
            .query_row(
                "SELECT project_id,revision,next_seq FROM sessions WHERE id=?1",
                [run.session_id.as_str()],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional())?
        .ok_or_else(|| StorageError::NotFound {
            kind: "session",
            id: run.session_id.as_str().into(),
        })?;
        if session.0.as_deref() != run.project_id.as_ref().map(|project| project.0.as_str()) {
            return Err(StorageError::ScopeDenied);
        }
        if session.1 != run.session_revision {
            return Err(invalid("eval source session revision changed"));
        }
        if session.2 - 1 != run.session_sequence {
            return Err(invalid("eval source transcript sequence changed"));
        }
        if run.source_watermark > self.committed_sequence()? {
            return Err(invalid("eval source watermark is in the future"));
        }
        db(self.conn.execute(
            "INSERT INTO eval_runs(id,suite_id,suite_revision,project_id,session_id,\
                session_revision,session_sequence,measurement_digest,created_at,\
                source_watermark,report_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
            params![
                run.id.as_str(),
                run.suite_id.as_str(),
                run.suite_revision,
                run.project_id.as_ref().map(|project| project.0.as_str()),
                run.session_id.as_str(),
                run.session_revision,
                run.session_sequence,
                run.measurement_digest,
                run.created_at_ms,
                run.source_watermark,
                report
            ],
        ))?;
        Ok(())
    }
}
