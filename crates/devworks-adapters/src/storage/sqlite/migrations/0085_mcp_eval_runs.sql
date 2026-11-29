-- Recorded incoming MCP commands are independent of transcript sessions.
CREATE TABLE mcp_eval_runs (
 id TEXT PRIMARY KEY,
 project_id TEXT NOT NULL REFERENCES projects,
 command_id TEXT NOT NULL,
 source_sequence INTEGER NOT NULL CHECK(source_sequence>0),
 measurement_digest TEXT NOT NULL CHECK(length(measurement_digest)=64 AND measurement_digest NOT GLOB '*[^0-9a-f]*'),
 evidence_digest TEXT NOT NULL CHECK(length(evidence_digest)=64 AND evidence_digest NOT GLOB '*[^0-9a-f]*'),
 source_final INTEGER NOT NULL CHECK(source_final IN (0,1)),
 report_json TEXT NOT NULL CHECK(json_valid(report_json) AND length(CAST(report_json AS BLOB))<=1048576)
) STRICT;
CREATE INDEX mcp_eval_runs_command ON mcp_eval_runs(project_id,command_id,id);
CREATE INDEX mcp_eval_runs_final ON mcp_eval_runs(measurement_digest,source_sequence)
 WHERE source_final=1;
CREATE INDEX event_external_eval_candidates ON events(actor_id,seq)
 WHERE aggregate_kind='command' AND kind='CommandDecided' AND project_id IS NOT NULL;
CREATE TRIGGER mcp_eval_runs_immutable_update BEFORE UPDATE ON mcp_eval_runs
 BEGIN SELECT RAISE(ABORT,'eval reports are immutable'); END;
CREATE TRIGGER mcp_eval_runs_immutable_delete BEFORE DELETE ON mcp_eval_runs
 WHEN NOT project_purge_allowed('mcp_eval_runs',json_array(OLD.id),'Delete')
 BEGIN SELECT RAISE(ABORT,'eval reports are immutable'); END;
