-- Find the newest immutable reports for one owning scope and suite.
CREATE INDEX eval_runs_suite ON eval_runs(project_id, suite_id, created_at DESC, id DESC);
CREATE INDEX mcp_eval_runs_suite ON mcp_eval_runs(
 project_id, json_extract(report_json, '$.suite.id'),
 CAST(json_extract(report_json, '$.createdAtMs') AS INTEGER) DESC, id DESC
);

-- Match exact suite ownership on durable on-demand, proposal and scheduled run intents.
CREATE INDEX operations_suite_run_history ON operations(
 json_extract(payload_json, '$.plan.request.projectId'),
 json_extract(payload_json, '$.plan.request.suiteId'),
 created_at DESC, id DESC
) WHERE capability IN ('evals.start_suite_run', 'evals.schedule_suite_run');
