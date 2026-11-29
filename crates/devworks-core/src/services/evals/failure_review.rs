//! A sampled failure must resolve to a real failed instance of an approved measurement.
//! Reviewers inspect its exact source before recording an assessment. Proposal drafts retain
//! stable source locators without copying private transcript text into shared knowledge.
use super::{
    comparison::{self, SubjectRevision, WorkSource},
    invalid,
    measurement::ResolvedSuite,
};
use crate::{
    context::InvocationContext,
    fingerprint::canonical_digest,
    ports::storage::*,
    protocol::{
        ActorId, Id, ProjectId,
        provider::{Digest, TranscriptBody},
        records::*,
        support::Check,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FailureSelection {
    pub source: WorkSource,
    pub report: Id,
    pub check: Id,
    /// A session report identifies the exact instance. An MCP command report has one per check.
    pub step: Option<EvalStepSource>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailureSample {
    pub selection: FailureSelection,
    pub rule: String,
    pub predicate: EvalPredicate,
    pub source: Value,
    pub suite: Id,
    pub measurement: Digest,
    pub report_evidence: Digest,
    pub fingerprint: Digest,
}

fn native_step(
    read: &dyn ReadSnapshot,
    session: &StoredSession,
    report: &EvalReport,
    check: &EvalDeterministicCheck,
    step: &EvalStepSource,
    observed: Option<&EvalObservedValue>,
) -> Result<Value, StorageError> {
    if let EvalPredicate::RecordFieldEquals {
        source, pointer, ..
    } = &check.predicate
    {
        let repo = match source {
            EvalRecordSource::WorkState => super::records::RecordRead::Work(read.work()),
            EvalRecordSource::HistoryEvent => super::records::RecordRead::History(read.history()),
            _ => super::records::RecordRead::Sessions(read.sessions()),
        };
        let mut body = None;
        super::records::visit_records(
            repo,
            session,
            source,
            report.source_watermark.get(),
            &mut |row| {
                if json!(row.source) == json!(step)
                    && row.body.pointer(&pointer.0) == observed.map(|o| &o.value.0)
                {
                    body = Some(row.body)
                }
                Ok(())
            },
        )?;
        return body.ok_or_else(|| invalid("sampled source record changed or is unavailable"));
    }
    let entry = comparison::transcript_step(read.sessions(), step)?
        .ok_or_else(|| invalid("sampled transcript entry is unavailable"))?;
    if let Ok(TranscriptBody::ToolCallRecorded { tool_call }) =
        serde_json::from_value(entry.body.clone())
    {
        let call = read
            .sessions()
            .tool_call(
                &session.id,
                &tool_call.call.attempt_id.0,
                &tool_call.call.native_call_id,
            )?
            .ok_or_else(|| invalid("sampled tool call is unavailable"))?;
        let position = call
            .response_sequence
            .filter(|n| *n <= report.session_sequence.get())
            .ok_or_else(|| invalid("sampled tool response is unavailable"))?;
        let response = read
            .sessions()
            .entries(&session.id, position - 1, 1)?
            .into_iter()
            .find(|row| row.sequence == position)
            .ok_or_else(|| invalid("sampled tool response missing"))?;
        return Ok(
            json!({"entry":entry.body,"response":response.body,"responseEntry":response.entry_id,"responseSequence":position}),
        );
    }
    Ok(entry.body)
}

pub fn inspect(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    selection: &FailureSelection,
    subject: &EvalSubjectRef,
) -> Result<FailureSample, StorageError> {
    let suites =
        super::monitor::applicable_suites(read, &ConfigScope::Project(project.clone()), subject)?;
    let (snapshot, bound, report_evidence, source) = match &selection.source {
        WorkSource::Session { session_id } => {
            let mut row = read
                .evals()
                .eval_run(&selection.report)?
                .ok_or(StorageError::ScopeDenied)?;
            let session = read
                .sessions()
                .session(session_id)?
                .filter(|s| s.project_id.as_ref() == Some(project))
                .ok_or(StorageError::ScopeDenied)?;
            if row.session_id != session.id || row.project_id.as_ref() != Some(project) {
                return Err(StorageError::ScopeDenied);
            }
            let bound = super::take_grading_receipt(&mut row.report)?;
            let report = super::stored_report(row.report)?;
            let step = selection
                .step
                .as_ref()
                .filter(|s| s.session_id == session.id)
                .ok_or_else(|| invalid("exact failing step required"))?;
            let instance = report
                .runs
                .0
                .iter()
                .flat_map(|run| &run.instances.0)
                .find(|i| {
                    i.check_id == selection.check
                        && matches!(i.outcome, EvalOutcome::Failed)
                        && i.source.as_ref().is_some_and(|s| json!(s) == json!(step))
                })
                .ok_or_else(|| invalid("selected step did not fail this check"))?;
            let check = report
                .suite
                .checks
                .0
                .iter()
                .find(|c| c.id == selection.check)
                .ok_or_else(|| invalid("unknown check"))?;
            let source = native_step(
                read,
                &session,
                &report,
                check,
                step,
                instance.observed_value.as_ref(),
            )?;
            (report.suite, bound, report.evidence_digest, source)
        }
        WorkSource::McpCommand {
            project_id,
            command_id,
        } => {
            if project_id != project || selection.step.is_some() {
                return Err(StorageError::ScopeDenied);
            }
            let mut row = read
                .evals()
                .mcp_eval_run(&selection.report)?
                .filter(|r| {
                    r.project_id == *project && &r.command_id == command_id && r.source_final
                })
                .ok_or(StorageError::ScopeDenied)?;
            let bound = super::take_grading_receipt(&mut row.report)?;
            let report = super::mcp::stored(row)?;
            if !report
                .run
                .instances
                .0
                .iter()
                .any(|i| i.check_id == selection.check && matches!(i.outcome, EvalOutcome::Failed))
            {
                return Err(invalid("selected command did not fail this check"));
            }
            let projection =
                super::mcp::sample_projection(read, project, command_id, &report.evidence_digest)?;
            (
                report.suite,
                bound,
                report.evidence_digest,
                json!({"event":report.source,"record":projection}),
            )
        }
        WorkSource::NativeTrial { .. } => {
            return Err(invalid(
                "a production failure requires a recorded session or command",
            ));
        }
    };
    let suite = suites
        .iter()
        .find(|s| {
            s.snapshot.id == snapshot.id
                && s.snapshot.revision == snapshot.revision
                && s.measurement.binding().ok() == bound
                && json!(s.snapshot) == json!(snapshot)
        })
        .ok_or_else(|| invalid("the graded suite is not the current applicable measurement"))?;
    let check = snapshot
        .checks
        .0
        .iter()
        .find(|c| c.id == selection.check)
        .ok_or_else(|| invalid("unknown check"))?;
    let measurement = suite.measurement.binding()?;
    let fingerprint = Digest(
        canonical_digest(&json!([
            selection,
            project,
            subject,
            measurement,
            report_evidence,
            check,
            source
        ]))
        .map_err(|_| invalid("failure source digest"))?,
    );
    Ok(FailureSample {
        selection: selection.clone(),
        rule: check.rule_ref.0.clone(),
        predicate: check.predicate.clone(),
        source,
        suite: snapshot.id,
        measurement,
        report_evidence,
        fingerprint,
    })
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Assessment {
    ObservedBehavior,
    GraderDefect,
    Unclear,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewedFailure {
    pub id: Id,
    pub project: ProjectId,
    pub subject: EvalSubjectRef,
    pub selection: FailureSelection,
    pub measurement: Digest,
    pub rule: String,
    pub fingerprint: Digest,
    pub reviewer: ActorId,
    pub assessment: Assessment,
    pub rationale: String,
}

pub fn record_assessment(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    sample: &FailureSample,
    assessment: Assessment,
    rationale: String,
) -> Result<ReviewedFailure, StorageError> {
    super::authorize_regrade(tx, ctx, Some(project))?;
    if ctx.root_id().is_some() || rationale.trim().is_empty() || rationale.len() > 4096 {
        return Err(invalid(
            "failure assessment requires a scoped reviewer and an explanation",
        ));
    }
    let id = Id::new(
        canonical_digest(&json!([
            "failure-review",
            project,
            sample.fingerprint,
            ctx.principal(),
            assessment,
            rationale
        ]))
        .map_err(|_| invalid("failure review identity"))?,
    )
    .map_err(invalid)?;
    let review = ReviewedFailure {
        id: id.clone(),
        project: project.clone(),
        subject: subject.clone(),
        selection: sample.selection.clone(),
        measurement: sample.measurement.clone(),
        rule: sample.rule.clone(),
        fingerprint: sample.fingerprint.clone(),
        reviewer: ctx.principal().clone(),
        assessment,
        rationale,
    };
    if tx
        .evals()
        .eval_evidence(project, &id, "failure/review")?
        .is_none()
    {
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: project.clone(),
            run_id: id,
            key: "failure/review".into(),
            body: json!(review),
            calibration: None,
        })?;
    }
    Ok(review)
}

#[derive(Clone, Debug)]
pub struct CandidateDraft {
    pub subject: EvalSubjectRef,
    pub source_id: Id,
    pub candidate: SubjectRevision,
    pub edit: String,
    pub rationale: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseValidation {
    pub projects: Vec<ProjectId>,
    pub receipts: Vec<Id>,
    pub applicable_other_project: bool,
    pub unknown_case_projects: usize,
    pub status: &'static str,
}

pub fn case_validation(
    read: &dyn EvalRead,
    motivating: &ProjectId,
    suites: &[ResolvedSuite],
    draft: &CandidateDraft,
    receipts: &[(ProjectId, Id)],
) -> Result<CaseValidation, StorageError> {
    let mut projects = Vec::new();
    let mut runs = Vec::new();
    let other = suites
        .iter()
        .flat_map(|s| s.case_projects.values())
        .any(|c| &c.project != motivating);
    let unknown = suites.iter().map(|s| s.unknown_case_projects).sum();
    for (project, id) in receipts {
        let receipt = super::trial::load_receipt(read, project, id)?
            .ok_or_else(|| invalid("unknown validation trial receipt"))?;
        let case = receipt
            .case_identity
            .as_ref()
            .ok_or_else(|| invalid("trial has no frozen case identity"))?;
        if receipt.subject != draft.source_id
            || receipt.subject_revision != draft.candidate
            || !receipt.isolation_verified
            || receipt.unavailable.is_some()
            || receipt.score.is_none()
            || receipt.passed.is_none()
        {
            return Err(invalid("trial did not measure the candidate"));
        }
        let case_project = suites
            .iter()
            .find_map(|suite| {
                if suite.measurement.binding().ok() != receipt.measurement_binding
                    || !suite.metrics.iter().any(|m| m.check_id == receipt.check_id)
                {
                    return None;
                }
                suite
                    .case_projects
                    .values()
                    .find(|c| {
                        &c.case_identity == case
                            && c.snapshot.as_ref() == Some(&receipt.snapshot)
                            && c.fixture.as_ref() == Some(&receipt.fixture)
                    })
                    .map(|c| c.project.clone())
            })
            .ok_or_else(|| invalid("validation case is outside current applicable suites"))?;
        if !projects.contains(&case_project) {
            projects.push(case_project)
        }
        if !runs.contains(id) {
            runs.push(id.clone())
        }
    }
    let status = if projects.iter().any(|p| p != motivating) {
        "validated_on_other_project"
    } else if other {
        "requires_other_project_validation"
    } else if projects.is_empty() {
        "unvalidated"
    } else if unknown > 0 {
        "case_project_evidence_incomplete"
    } else {
        "validated_only_on_motivating_project"
    };
    Ok(CaseValidation {
        projects,
        receipts: runs,
        applicable_other_project: other,
        unknown_case_projects: unknown,
        status,
    })
}

pub fn proposal_input(
    project: &ProjectId,
    draft: &CandidateDraft,
    general: bool,
    reviews: &[ReviewedFailure],
    validation: &CaseValidation,
) -> Result<crate::operations::knowledge::RecordInput, StorageError> {
    if draft.edit.trim().is_empty()
        || draft.rationale.trim().is_empty()
        || draft.rationale.len() > 4096
        || draft.edit.len() > 8192
    {
        return Err(invalid("draft edit and split rationale are required"));
    }
    let scope = if general { "general" } else { "project" };
    let value = json!({"scope":scope,"subject":draft.subject,"sourceId":draft.source_id,"revision":draft.candidate,"edit":draft.edit,"splitRationale":draft.rationale,"caseValidation":validation});
    let evidence=reviews.iter().map(|r|json!({"id":r.id,"source":{"kind":"Observation","sourceRef":r.selection.report,"locator":serde_json::to_string(&r.selection).expect("review selection")}, "snippet":format!("{} — {}",r.rule,r.rationale),"sourceRevision":r.measurement})).collect::<Vec<_>>();
    // The originating project owns the confidential review and each draft until a human
    // promotes the proposed general instruction. Both drafts are Knowledge proposals, so the
    // existing scoped Dreaming intake can find them without publishing a project transcript.
    let input:crate::operations::knowledge::RecordInput=serde_json::from_value(json!({"scope":{"kind":"Project","projectId":project},"batch":{
        "entities":[{"clientId":"subject","label":draft.subject.name,"entityType":"EvaluationSubject","aliases":[]}],
        "claims":[{"kind":"Proposal","entryKind":"Proposal","subjectId":"subject","predicate":"proposes","value":draft.edit,"valueJson":value,"confidence":1.0,"evidenceIds":reviews.iter().map(|r|&r.id).collect::<Vec<_>>(),"tags":["eval-improvement",scope],"source":"evaluation"}],"evidence":evidence
    }})).map_err(|e|invalid(&format!("invalid improvement draft: {e}")))?;
    input.check().map_err(StorageError::InvalidRecord)?;
    Ok(input)
}
