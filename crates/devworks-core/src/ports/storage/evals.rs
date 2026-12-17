//! Immutable eval reports, stored separately from the session and the work they measure.
use super::{ConfigScope, EventRecord, StorageError};
use crate::protocol::records::IndexRunRecord;
use crate::protocol::{Id, ProjectId};
use serde_json::Value;

/// Maximum serialized report size admitted by the repository.
pub const MAX_EVAL_REPORT_BYTES: usize = 1_048_576;

/// A report binds its measurement definition to the exact source snapshot it graded.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredEvalRun {
    pub id: Id,
    pub suite_id: Id,
    pub suite_revision: i64,
    pub project_id: Option<ProjectId>,
    pub session_id: Id,
    pub session_revision: i64,
    /// Last durable transcript sequence captured by the grading snapshot.
    pub session_sequence: i64,
    /// Lowercase SHA-256 over the measurement definition.
    pub measurement_digest: String,
    pub created_at_ms: i64,
    pub source_watermark: i64,
    pub report: Value,
}

/// An immutable report for a durable external command. It has no transcript session.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredMcpEvalRun {
    pub id: Id,
    pub project_id: ProjectId,
    pub command_id: Id,
    pub source_sequence: i64,
    pub measurement_digest: String,
    pub evidence_digest: String,
    /// The source attestation is immutable or its recorded effect has settled.
    pub source_final: bool,
    pub report: Value,
}

/// The ordered key of an immutable recorded report, without loading its evidence yet.
pub struct EvalSuiteReportKey {
    pub id: Id,
    pub created_at_ms: i64,
    pub is_mcp: bool,
    pub source_id: Id,
}

/// The newest-first durable key of a suite run intent.
pub struct EvalSuiteRunKey {
    pub id: Id,
    pub created_at_ms: i64,
}

/// One immutable part of an evaluation run. Each owner assigns keys to its manifest, source and results.
#[derive(Clone, Debug)]
pub struct EvalEvidence {
    pub run_id: Id,
    pub project_id: ProjectId,
    pub key: String,
    pub body: Value,
    /// Only calibration records populate these fields, after comparing with recorded votes.
    pub calibration: Option<(String, bool, bool)>,
}

/// Cohort membership comes from the session clock, native accounting and the exact graded
/// terminal boundary. Null report IDs denote work awaiting its first common grade.
pub struct EvalMonitorSession {
    pub session: Id,
    pub task_kind: String,
    pub steps: i64,
    pub model: String,
    pub routing: String,
    pub report: Option<Id>,
}

pub trait EvalRead {
    fn current_eval_adoption(
        &self,
        source: &Id,
        scope: &ConfigScope,
    ) -> Result<Option<EventRecord>, StorageError>;
    fn eval_adoptions(
        &self,
        after: i64,
        through: i64,
        limit: u16,
    ) -> Result<Vec<EventRecord>, StorageError>;
    fn eval_monitor_sessions(
        &self,
        project: Option<&ProjectId>,
        from: i64,
        until: i64,
        binding: &str,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<EvalMonitorSession>, StorageError>;

    fn eval_evidence(
        &self,
        project: &ProjectId,
        run: &Id,
        key: &str,
    ) -> Result<Option<Value>, StorageError>;
    /// Up to two locations of an exact DW-477 report, to distinguish a unique
    /// persisted report from absent or ambiguous legacy provenance.
    fn sealed_report_locations(&self, digest: &str) -> Result<Vec<(ProjectId, Id)>, StorageError>;
    /// Frozen DW-473 manifests in exclusive ascending dataset ID order, including historical freezes.
    fn training_dataset_ids(
        &self,
        project: &ProjectId,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<Id>, StorageError>;
    /// Optimizer campaigns that predate the training split ledger, in run ID order.
    fn unindexed_optimization_campaigns(
        &self,
        project: &ProjectId,
        limit: u16,
    ) -> Result<Vec<Id>, StorageError>;
    /// Trial-producing suite runs without verified case exposure, in ascending ID order.
    fn unindexed_suite_runs(
        &self,
        project: &ProjectId,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<Id>, StorageError>;
    /// Native rubric manifests for a project and metric, in exclusive ascending run order.
    fn rubric_runs(
        &self,
        project: &ProjectId,
        metric: &Id,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<Id>, StorageError>;
    /// Matching human labels, total labels and labels given blind for this measurement.
    fn rubric_agreement(
        &self,
        project: &ProjectId,
        configuration: &str,
    ) -> Result<(i64, i64, i64), StorageError>;
    /// Native attempt and package skill read witnesses, indexed by the durable session.
    fn session_eval_events(
        &self,
        session: &Id,
        start_ms: i64,
        end_ms: i64,
        after: i64,
        limit: u16,
    ) -> Result<Vec<EventRecord>, StorageError>;
    /// Older package broker records do not identify the originating session. When such a
    /// record lies in the selected project/time, a native no-open claim lacks evidence.
    fn unlinked_package_skill_reads(
        &self,
        project: Option<&ProjectId>,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<bool, StorageError>;
    /// A decided command of a registered historical MCP client in the exact project.
    fn mcp_command_event(
        &self,
        project: &ProjectId,
        command: &Id,
    ) -> Result<Option<EventRecord>, StorageError>;
    /// Count durable external work records within a half-open UTC period. DevWorks does not
    /// record an external conversation ID, so the denominator is command records, not sessions.
    fn mcp_command_count(
        &self,
        project: Option<&ProjectId>,
        start_ms: i64,
        end_ms: i64,
    ) -> Result<u64, StorageError>;
    /// Keyset page of external commands lacking final evidence for this measurement.
    fn mcp_command_events(
        &self,
        after: i64,
        through: i64,
        measurement_digest: &str,
        binding: Option<&str>,
        excluded_projects: &[String],
        limit: u16,
    ) -> Result<Vec<EventRecord>, StorageError>;
    /// The typed indexing result in the exact receipt for this decided command.
    fn mcp_index_receipt(
        &self,
        event: &EventRecord,
    ) -> Result<Option<IndexRunRecord>, StorageError>;
    fn mcp_eval_run(&self, id: &Id) -> Result<Option<StoredMcpEvalRun>, StorageError>;
    fn mcp_eval_runs(
        &self,
        project: &ProjectId,
        command: &Id,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredMcpEvalRun>, StorageError>;
    /// Newest-first keyset page of reports for one exact owning scope and suite.
    fn eval_suite_report_keys(
        &self,
        project: Option<&ProjectId>,
        suite: &Id,
        suite_revision: Option<i64>,
        before: Option<(i64, bool, &Id)>,
        limit: u16,
    ) -> Result<Vec<EvalSuiteReportKey>, StorageError>;
    fn eval_suite_run_keys(
        &self,
        project: &ProjectId,
        suite: &Id,
        suite_revision: Option<i64>,
        before: Option<(i64, &Id)>,
        limit: u16,
    ) -> Result<Vec<EvalSuiteRunKey>, StorageError>;
    fn eval_run(&self, id: &Id) -> Result<Option<StoredEvalRun>, StorageError>;
    /// Ascending opaque ID order, exclusive cursor; limit is `1..=MAX_PAGE`.
    fn eval_runs(
        &self,
        session_id: &Id,
        after: Option<&Id>,
        limit: u16,
    ) -> Result<Vec<StoredEvalRun>, StorageError>;
}

pub trait EvalRepository: EvalRead {
    fn insert_eval_evidence(&mut self, row: &EvalEvidence) -> Result<(), StorageError>;
    /// Inserts once; duplicate identities never replace or amend a report.
    fn insert_eval_run(&mut self, run: &StoredEvalRun) -> Result<(), StorageError>;
    fn insert_mcp_eval_run(&mut self, run: &StoredMcpEvalRun) -> Result<(), StorageError>;
}
