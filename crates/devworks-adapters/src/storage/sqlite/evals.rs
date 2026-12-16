//! Bounded, insert-only eval reports (migration 24).
use super::conn::db;
use super::repos::{EVENT_COLUMNS, Snapshot, Unit, event_of, event_row};
use super::support::{corrupt, id_of, invalid, page_limit};
use devworks_core::ports::storage::*;
use devworks_core::protocol::records::IndexRunRecord;
use devworks_core::protocol::results::OperationResult;
use devworks_core::protocol::{CONTRACT, Id, ProjectId};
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

/// Loop over MCP actors first so a large native history never becomes a candidate scan.
fn mcp_pending(
    conn: &Connection,
    after: i64,
    through: i64,
    measurement_digest: &str,
    binding: Option<&str>,
    excluded: &[String],
    limit: u16,
) -> Result<Vec<EventRecord>, StorageError> {
    let mut statement = db(conn.prepare_cached(&format!(
        "SELECT {EVENT_COLUMNS} FROM (SELECT id AS mcp_actor FROM actors WHERE kind='mcp_client')
         CROSS JOIN events INDEXED BY event_external_eval_candidates
         WHERE actor_id=mcp_actor AND aggregate_kind='command' AND kind='CommandDecided'
           AND project_id IS NOT NULL AND seq>?1 AND seq<=?2
           AND NOT EXISTS (
             SELECT 1 FROM mcp_eval_runs WHERE measurement_digest=?3
               AND source_sequence=events.seq AND source_final=1
               AND (?5 IS NULL OR project_id IN (SELECT value FROM json_each(?6))
                 OR json_extract(report_json,'$.nativeGradingReceipt')=?5)
           )
         ORDER BY seq LIMIT ?4"
    )))?;
    let rows = db(statement.query_map(
        params![
            after,
            through,
            measurement_digest,
            limit,
            binding,
            serde_json::to_string(excluded).map_err(|_| corrupt("MCP suite exclusions"))?
        ],
        event_row,
    ))?;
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
            source_final,report_json FROM mcp_eval_runs WHERE {tail}"
    )))?;
    let rows = db(statement.query_map(values, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get(3)?,
            row.get(4)?,
            row.get(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, String>(7)?,
        ))
    }))?;
    db(rows.collect::<rusqlite::Result<Vec<_>>>())?
        .into_iter()
        .map(
            |(id, project, command, sequence, measurement, evidence, source_final, report)| {
                Ok(StoredMcpEvalRun {
                    id: id_of(id)?,
                    project_id: ProjectId(id_of(project)?),
                    command_id: id_of(command)?,
                    source_sequence: sequence,
                    measurement_digest: measurement,
                    evidence_digest: evidence,
                    source_final,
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
            fn current_eval_adoption(&self, source: &Id, scope: &ConfigScope) -> Result<Option<EventRecord>, StorageError> {
                // The installed subject's journal and a scoped treatment can both be active.
                let row = db(self.conn.query_row(&format!(
                    "SELECT {EVENT_COLUMNS} FROM events
                     WHERE aggregate_kind='eval_adoption' AND aggregate_id=?1 AND kind='EvalSubjectAdopted'
                       AND json_extract(payload_json,'$.scope')=?2
                       AND json_extract(payload_json,'$.provenance') IS NOT 'optimization'
                     ORDER BY seq DESC LIMIT 1"
                ),params![source.as_str(),scope.key()],event_row).optional())?;
                row.map(event_of).transpose()
            }
            fn eval_adoptions(&self, after: i64, through: i64, limit: u16) -> Result<Vec<EventRecord>, StorageError> {
                page_limit(limit)?;
                let mut stmt = db(self.conn.prepare_cached(&format!(
                    "SELECT {EVENT_COLUMNS} FROM events WHERE aggregate_kind='eval_adoption'
                     AND kind='EvalSubjectAdopted' AND seq>?1 AND seq<=?2
                     AND NOT EXISTS(
                       SELECT 1 FROM events newer
                       WHERE newer.aggregate_kind='eval_adoption' AND newer.aggregate_id=events.aggregate_id
                         AND newer.kind='EvalSubjectAdopted' AND newer.seq>events.seq AND newer.seq<=?2
                         AND json_extract(newer.payload_json,'$.evidence.optimization.source') IS json_extract(events.payload_json,'$.evidence.optimization.source')
                         AND (json_extract(newer.payload_json,'$.provenance') IS 'optimization')=(json_extract(events.payload_json,'$.provenance') IS 'optimization')
                         AND json_extract(newer.payload_json,'$.scope')=json_extract(events.payload_json,'$.scope')
                     )
                     ORDER BY seq LIMIT ?3"
                )))?;
                let rows = db(stmt.query_map(params![after,through,limit], event_row))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(event_of).collect()
            }

            fn eval_monitor_sessions(&self, project: Option<&ProjectId>, from: i64, until: i64, binding: &str, after: Option<&Id>, limit: u16) -> Result<Vec<EvalMonitorSession>, StorageError> {
                page_limit(limit)?;
                let scope = if project.is_some() {"AND s.project_id=?4"} else {"AND ?4 IS NULL"};
                let mut stmt = db(self.conn.prepare_cached(&format!(
                    "SELECT s.id, COALESCE(w.kind,'conversation'), s.next_seq-1,
                      (SELECT CASE COUNT(DISTINCT catalog_model_id) WHEN 0 THEN 'unrecorded' WHEN 1 THEN MIN(catalog_model_id) ELSE 'mixed' END FROM usage_attempts WHERE session_id=s.id),
                      (SELECT CASE COUNT(DISTINCT endpoint_profile) WHEN 0 THEN 'unrecorded' WHEN 1 THEN MIN(endpoint_profile) ELSE 'mixed' END FROM usage_attempts WHERE session_id=s.id),
                      (SELECT r.id FROM eval_runs r WHERE r.session_id=s.id AND r.session_revision=s.revision
                         AND r.session_sequence=s.next_seq-1 AND json_extract(r.report_json,'$.nativeGradingReceipt')=?3 ORDER BY r.id LIMIT 1)
                     FROM sessions s LEFT JOIN work_items w ON w.id=s.root_id
                     LEFT JOIN projects p ON p.id=s.project_id WHERE s.created_at>=?1 AND s.created_at<?2
                     AND (s.project_id IS NULL OR p.lifecycle='Active') {scope} AND (?5 IS NULL OR s.id>?5) ORDER BY s.id LIMIT ?6"
                )))?;
                let rows = db(stmt.query_map(params![from,until,binding,project.map(|p| p.0.as_str()),after.map(Id::as_str),limit], |r| {
                    Ok((r.get::<_,String>(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get::<_,Option<String>>(5)?))
                }))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(|(session,task_kind,steps,model,routing,report)| Ok(EvalMonitorSession{
                    session:id_of(session)?, task_kind,steps,model,routing,report:report.map(id_of).transpose()?,
                })).collect()
            }

            fn eval_evidence(
                &self,
                project: &ProjectId,
                run: &Id,
                key: &str,
            ) -> Result<Option<serde_json::Value>, StorageError> {
                let body: Option<String> = db(self.conn.query_row(
                    "SELECT body FROM eval_evidence WHERE project_id=?1 AND run_id=?2 AND evidence_key=?3",
                    params![project.0.as_str(), run.as_str(), key],
                    |row| row.get(0),
                ).optional())?;
                body.map(|s| serde_json::from_str(&s).map_err(|_| corrupt("rubric evidence")))
                    .transpose()
            }

            fn sealed_report_locations(&self, digest: &str) -> Result<Vec<(ProjectId, Id)>, StorageError> {
                let mut query = db(self.conn.prepare_cached(
                    "SELECT project_id,run_id FROM eval_evidence WHERE evidence_key=?1
                     AND json_extract(body,'$.report.reportDigest')=?2 ORDER BY project_id,run_id LIMIT 2"
                ))?;
                let rows = db(query.query_map(params![devworks_core::services::evals::sealed_comparison::SEALED_COMPARISON_REPORT_EVIDENCE_KEY, digest], |r| {
                    Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?))
                }))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(|(project,run)| Ok((ProjectId(id_of(project)?),id_of(run)?))).collect()
            }
            fn training_dataset_ids(&self, project: &ProjectId, after: Option<&Id>, limit: u16) -> Result<Vec<Id>, StorageError> {
                page_limit(limit)?;
                let mut query = db(self.conn.prepare_cached("SELECT run_id FROM eval_evidence WHERE project_id=?1 AND run_id>?2 AND evidence_key=?3 ORDER BY run_id LIMIT ?4"))?;
                let rows = db(query.query_map(params![project.0.as_str(),after.map_or("",Id::as_str),devworks_core::services::evals::training_dataset::TRAINING_DATASET_MANIFEST_EVIDENCE_KEY,limit], |r|r.get::<_,String>(0)))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(id_of).collect()
            }

            fn unindexed_optimization_campaigns(&self, project: &ProjectId, limit: u16) -> Result<Vec<Id>, StorageError> {
                page_limit(limit)?;
                let mut query = db(self.conn.prepare_cached(
                    "SELECT p.run_id FROM eval_evidence p WHERE p.project_id=?1 AND p.evidence_key='optimization/plan-v1'
                     AND NOT EXISTS (SELECT 1 FROM eval_evidence s WHERE s.project_id=p.project_id AND s.run_id=p.run_id AND s.evidence_key='optimization/splits-v1' AND s.body='true')
                     ORDER BY p.run_id LIMIT ?2"
                ))?;
                let rows = db(query.query_map(params![project.0.as_str(),limit], |r|r.get::<_,String>(0)))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(id_of).collect()
            }

            fn unindexed_suite_runs(&self, project: &ProjectId, after: Option<&Id>, limit: u16) -> Result<Vec<Id>, StorageError> {
                page_limit(limit)?;
                let mut query = db(self.conn.prepare_cached(
                    "SELECT r.run_id FROM eval_evidence r WHERE r.project_id=?1 AND r.run_id>?2
                     AND r.evidence_key='suite/run'
                     AND json_extract(r.body,'$.plan.estimate.expectedTrials') IS NOT '0'
                     AND NOT EXISTS (SELECT 1 FROM eval_evidence e WHERE e.project_id=r.project_id AND e.run_id=r.run_id AND e.evidence_key=?3 AND e.body='true')
                     ORDER BY r.run_id LIMIT ?4"
                ))?;
                let rows = db(query.query_map(params![project.0.as_str(), after.map_or("",Id::as_str), devworks_core::services::evals::comparison::rsi::SUITE_EXPOSURE, limit], |r|r.get::<_,String>(0)))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(id_of).collect()
            }

            fn rubric_runs(&self, project: &ProjectId, metric: &Id, after: Option<&Id>, limit: u16) -> Result<Vec<Id>, StorageError> {
                page_limit(limit)?;
                let mut query = db(self.conn.prepare_cached("SELECT run_id FROM eval_evidence WHERE project_id=?1 AND run_id>?2 AND evidence_key='manifest' AND json_extract(body,'$.run.rubric.id')=?3 ORDER BY run_id LIMIT ?4"))?;
                let rows = db(query.query_map(params![project.0.as_str(),after.map_or("",Id::as_str),metric.as_str(),limit], |r|r.get::<_,String>(0)))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(id_of).collect()
            }

            fn rubric_agreement(
                &self,
                project: &ProjectId,
                configuration: &str,
            ) -> Result<(i64, i64, i64), StorageError> {
                db(self.conn.query_row(
                    "SELECT COALESCE(SUM(agreed),0), COUNT(*), COALESCE(SUM(blind),0)
                     FROM eval_evidence WHERE project_id=?1 AND configuration=?2",
                    params![project.0.as_str(), configuration],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ))
            }

            fn session_eval_events(
                &self, session: &Id, start_ms: i64, end_ms: i64, after: i64, limit: u16,
            ) -> Result<Vec<EventRecord>, StorageError> {
                page_limit(limit)?;
                let mut stmt = db(self.conn.prepare_cached(&format!(
                    "SELECT {EVENT_COLUMNS} FROM events
                     WHERE aggregate_kind='eval_session' AND aggregate_id=?1
                       AND seq>?2 AND created_at>=?3 AND created_at<?4 ORDER BY seq LIMIT ?5",
                )))?;
                let rows = db(stmt.query_map(params![session.as_str(),after,start_ms,end_ms,limit], event_row))?;
                db(rows.collect::<rusqlite::Result<Vec<_>>>())?.into_iter().map(event_of).collect()
            }

            fn unlinked_package_skill_reads(
                &self, project: Option<&ProjectId>, start_ms: i64, end_ms: i64,
            ) -> Result<bool, StorageError> {
                db(db(self.conn.prepare_cached(
                    "SELECT EXISTS(SELECT 1 FROM events
                     WHERE aggregate_kind='package' AND kind='PackageBrokerCallStarted'
                       AND project_id IS ?1 AND created_at>=?2 AND created_at<?3
                       AND json_extract(payload_json,'$.operation')='skills.read'
                       AND json_extract(payload_json,'$.evalLinked') IS NOT 1 LIMIT 1)",
                ))?.query_row(params![project.map(|project| project.0.as_str()),start_ms,end_ms], |row| row.get(0)))
            }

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

            fn mcp_command_count(
                &self,
                project: Option<&ProjectId>,
                start_ms: i64,
                end_ms: i64,
            ) -> Result<u64, StorageError> {
                let count: i64 = db(db(self.conn.prepare_cached(
                    "SELECT COUNT(*) FROM (SELECT id AS mcp_actor FROM actors WHERE kind='mcp_client')
                     CROSS JOIN events INDEXED BY event_external_eval_candidates
                     WHERE actor_id=mcp_actor AND aggregate_kind='command' AND kind='CommandDecided'
                       AND project_id IS NOT NULL AND (?1 IS NULL OR project_id=?1)
                       AND created_at>=?2 AND created_at<?3",
                ))?.query_row(params![project.map(|p| p.0.as_str()), start_ms, end_ms], |row| row.get(0)))?;
                Ok(count as u64)
            }

            fn mcp_command_events(
                &self,
                after: i64,
                through: i64,
                measurement_digest: &str,
                binding: Option<&str>,
                excluded_projects: &[String],
                limit: u16,
            ) -> Result<Vec<EventRecord>, StorageError> {
                page_limit(limit)?;
                mcp_pending(self.conn, after, through, measurement_digest, binding, excluded_projects, limit)
            }

            fn mcp_index_receipt(
                &self,
                event: &EventRecord,
            ) -> Result<Option<IndexRunRecord>, StorageError> {
                let Some(operation) = event.payload["operation"].as_str() else {
                    return Ok(None);
                };
                let result: Option<String> = db(db(self.conn.prepare_cached(
                    "SELECT json_extract(result_json,'$.receipt.decision.result')
                     FROM command_receipts
                     WHERE actor_id=?1 AND command_kind=?2 AND payload_digest=?3
                       AND json_extract(result_json,'$.receipt.commandId')=?4
                       AND json_extract(result_json,'$.receipt.committedSequence')=?5
                       AND json_extract(result_json,'$.contract')=?6
                       AND json_extract(result_json,'$.schemaRevision')=?7
                       AND json_extract(result_json,'$.receipt.decision.kind')=?8
                       AND json_extract(result_json,'$.receipt.requestDigest')=?3",
                ))?
                .query_row(
                    params![
                        event.actor.0.as_str(),
                        operation,
                        event.payload["requestDigest"].as_str(),
                        event.aggregate_id,
                        event.sequence.to_string(),
                        CONTRACT,
                        event.payload["schemaRevision"].as_i64(),
                        event.payload["decision"].as_str(),
                    ],
                    |row| row.get(0),
                )
                .optional())?
                .flatten();
                let Some(result) =
                    result.and_then(|r| serde_json::from_str::<OperationResult>(&r).ok())
                else {
                    return Ok(None);
                };
                Ok(match (operation, result) {
                    ("indexing.index", OperationResult::IndexingIndex { value })
                    | ("indexing.reindex", OperationResult::IndexingReindex { value })
                    | (
                        "indexing.refresh_overlay",
                        OperationResult::IndexingRefreshOverlay { value },
                    ) => Some(value),
                    _ => None,
                })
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

            fn eval_suite_report_keys(
                &self,
                project: Option<&ProjectId>,
                suite: &Id,
                suite_revision: Option<i64>,
                before: Option<(i64, bool, &Id)>,
                limit: u16,
            ) -> Result<Vec<EvalSuiteReportKey>, StorageError> {
                page_limit(limit)?;
                let (created_at, is_mcp, id) = before
                    .map(|(at, mcp, id)| (at, u8::from(mcp), id.as_str()))
                    .unwrap_or((i64::MAX, 2, ""));
                let mut query = db(self.conn.prepare_cached(
                    "WITH recorded AS (
                        SELECT id, created_at, 0 AS is_mcp, session_id AS source_id
                        FROM eval_runs
                        WHERE project_id IS ?1 AND suite_id = ?2 AND created_at <= ?4
                          AND (?3 IS NULL OR suite_revision = ?3)
                          AND (created_at, 0, id) < (?4, ?5, ?6)
                        ORDER BY created_at DESC, id DESC LIMIT ?7
                    ), incoming AS (
                        SELECT id, CAST(json_extract(report_json, '$.createdAtMs') AS INTEGER) AS created_at,
                               1 AS is_mcp, command_id AS source_id
                        FROM mcp_eval_runs
                        WHERE project_id = ?1 AND json_extract(report_json, '$.suite.id') = ?2
                          AND CAST(json_extract(report_json, '$.createdAtMs') AS INTEGER) <= ?4
                          AND (?3 IS NULL OR CAST(json_extract(report_json, '$.suite.revision') AS INTEGER) = ?3)
                          AND (CAST(json_extract(report_json, '$.createdAtMs') AS INTEGER), 1, id) < (?4, ?5, ?6)
                        ORDER BY created_at DESC, id DESC LIMIT ?7
                    )
                    SELECT id, created_at, is_mcp, source_id FROM recorded
                    UNION ALL SELECT id, created_at, is_mcp, source_id FROM incoming
                    ORDER BY created_at DESC, is_mcp DESC, id DESC LIMIT ?7",
                ))?;
                let rows = db(query.query_map(
                    params![project.map(|p| p.0.as_str()), suite.as_str(), suite_revision,
                            created_at, is_mcp, id, limit],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                ))?;
                db(rows.collect::<rusqlite::Result<Vec<(String, i64, bool, String)>>>())?
                    .into_iter()
                    .map(|(id, created_at_ms, is_mcp, source_id)| {
                        Ok(EvalSuiteReportKey {
                            id: id_of(id)?,
                            created_at_ms,
                            is_mcp,
                            source_id: id_of(source_id)?,
                        })
                    })
                    .collect()
            }

            fn eval_suite_run_keys(
                &self,
                project: &ProjectId,
                suite: &Id,
                suite_revision: Option<i64>,
                before: Option<(i64, &Id)>,
                limit: u16,
            ) -> Result<Vec<EvalSuiteRunKey>, StorageError> {
                page_limit(limit)?;
                let (time, id) = before.map_or((i64::MAX, None), |(time, id)| (time, Some(id.as_str())));
                let mut query = db(self.conn.prepare_cached(
                    "SELECT id, created_at FROM operations
                     WHERE capability IN ('evals.start_suite_run', 'evals.schedule_suite_run')
                       AND json_extract(payload_json, '$.plan.request.projectId') = ?1
                       AND json_extract(payload_json, '$.plan.request.suiteId') = ?2
                       AND (?3 IS NULL OR CAST(json_extract(payload_json, '$.plan.request.suiteRevision') AS INTEGER) = ?3)
                       AND created_at <= ?4
                       AND (created_at < ?4 OR ?5 IS NULL OR id < ?5)
                     ORDER BY created_at DESC, id DESC LIMIT ?6",
                ))?;
                let rows = db(query.query_map(params![project.0.as_str(), suite.as_str(), suite_revision, time, id, limit],
                    |row| Ok((row.get(0)?, row.get(1)?))))?;
                db(rows.collect::<rusqlite::Result<Vec<(String, i64)>>>())?
                    .into_iter().map(|(id, created_at_ms)| Ok(EvalSuiteRunKey { id: id_of(id)?, created_at_ms }))
                    .collect()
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
    fn insert_eval_evidence(&mut self, row: &EvalEvidence) -> Result<(), StorageError> {
        let (configuration, agreed, blind) = match &row.calibration {
            Some((config, agreed, blind)) => (Some(config.as_str()), Some(*agreed), Some(*blind)),
            None => (None, None, None),
        };
        db(self.conn.execute("INSERT INTO eval_evidence(project_id,run_id,evidence_key,body,configuration,agreed,blind)
            VALUES (?1,?2,?3,?4,?5,?6,?7)", params![row.project_id.0.as_str(),row.run_id.as_str(),row.key,row.body.to_string(),configuration,agreed,blind]))?;
        Ok(())
    }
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
                measurement_digest,evidence_digest,source_final,report_json) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                run.id.as_str(),
                run.project_id.0.as_str(),
                run.command_id.as_str(),
                run.source_sequence,
                run.measurement_digest,
                run.evidence_digest,
                run.source_final,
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
