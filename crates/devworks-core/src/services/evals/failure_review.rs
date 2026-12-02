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
    let scope = ConfigScope::Project(project.clone());
    let key = format!("eval.failure.assessment.{}", sample.fingerprint.as_str());
    let current = tx.configuration().current(&scope, &key)?;
    let active = current
        .as_ref()
        .and_then(|record| record.body["review"].as_str());
    if active != Some(review.id.as_str()) {
        tx.configuration().append_revision(
            &scope,
            &key,
            current.map_or(1, |r| r.revision),
            1,
            json!({"review":review.id}),
        )?;
    }
    Ok(review)
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CandidateDraft {
    pub subject: EvalSubjectRef,
    pub source_id: Option<Id>,
    pub candidate: Option<SubjectRevision>,
    pub edit: String,
    pub rationale: String,
}

/// Bind the written project edit to the exact revision and bytes exercised by its trial.
pub fn local_edit_matches(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    draft: &CandidateDraft,
    source: &Id,
    revision: &SubjectRevision,
) -> Result<bool, StorageError> {
    use super::adoption::knowledge::{convention_revision, rule_content};
    let scope = KnowledgeScope::Project(project.clone());
    match draft.subject.kind {
        EvalSubjectKind::Convention => {
            let Some(row) =
                read.conventions()
                    .convention(source, Some(revision.revision.get()), &[scope])?
            else {
                return Ok(false);
            };
            Ok(row.slug == draft.subject.name.0
                && convention_revision(read.conventions(), &row)? == *revision
                && row.content_ref.as_ref().and_then(|r| r["sha256"].as_str())
                    == Some(crate::fingerprint::sha256_hex(draft.edit.as_bytes()).as_str()))
        }
        EvalSubjectKind::LessonRule => {
            let Some(row) = read
                .knowledge()
                .knowledge_history_at(source, revision.revision.get())?
            else {
                return Ok(false);
            };
            let snapshot = &row.snapshot;
            let actual_scope = serde_json::from_value::<crate::protocol::data::DataScope>(
                snapshot["scope"].clone(),
            )
            .map_err(|_| invalid("lesson revision scope"))?;
            Ok(KnowledgeScope::from(&actual_scope) == scope
                && source.as_str() == draft.subject.name.0
                && snapshot["id"] == json!(source)
                && snapshot["lesson"].is_object()
                && rule_content(snapshot) == revision.content.as_str()
                && snapshot["value"]
                    .as_str()
                    .or_else(|| snapshot["normalizedText"].as_str())
                    == Some(&draft.edit))
        }
        _ => Ok(false),
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CaseValidation {
    pub projects: Vec<ProjectId>,
    pub receipts: Vec<Id>,
    pub failed_receipts: Vec<Id>,
    pub applicable_other_project: bool,
    pub unknown_case_projects: usize,
    pub status: &'static str,
}

pub fn case_validation(
    read: &dyn EvalRead,
    motivating: &ProjectId,
    suites: &[ResolvedSuite],
    unbound_cases: usize,
    draft: &CandidateDraft,
    receipts: &[(ProjectId, Id)],
) -> Result<CaseValidation, StorageError> {
    let mut projects = Vec::new();
    let mut runs = Vec::new();
    let mut failed_receipts = Vec::new();
    let other = suites
        .iter()
        .flat_map(|s| s.case_projects.values())
        .any(|c| &c.project != motivating);
    let motivating_cases = suites
        .iter()
        .flat_map(|s| s.case_projects.values())
        .any(|c| &c.project == motivating);
    let unknown = unbound_cases
        + suites
            .iter()
            .map(|s| s.unknown_case_projects)
            .sum::<usize>();
    for (project, id) in receipts {
        let receipt = super::trial::load_receipt(read, project, id)?
            .ok_or_else(|| invalid("unknown validation trial receipt"))?;
        let case = receipt
            .case_identity
            .as_ref()
            .ok_or_else(|| invalid("trial has no frozen case identity"))?;
        if receipt
            .verified_subject
            .as_ref()
            .is_none_or(|s| json!(s) != json!(draft.subject))
            || Some(&receipt.subject) != draft.source_id.as_ref()
            || Some(&receipt.subject_revision) != draft.candidate.as_ref()
            || (matches!(draft.subject.kind, EvalSubjectKind::Skill)
                && !matches!(&receipt.skill_evidence, Some(super::trial::TrialSkillEvidence::Read { instruction_id }) if instruction_id == &receipt.subject))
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
                            && c.permits(&receipt.check_id, &receipt.measurement)
                    })
                    .map(|c| c.project.clone())
            })
            .ok_or_else(|| invalid("validation case is outside current applicable suites"))?;
        if receipt.passed == Some(false) && !failed_receipts.contains(id) {
            failed_receipts.push(id.clone());
        }
        if !projects.contains(&case_project) {
            projects.push(case_project)
        }
        if !runs.contains(id) {
            runs.push(id.clone())
        }
    }
    let status = if !failed_receipts.is_empty() {
        "candidate_failed_validation"
    } else if projects.iter().any(|p| p != motivating) {
        "validated_on_other_project"
    } else if other {
        "requires_other_project_validation"
    } else if projects.is_empty() && motivating_cases {
        "requires_motivating_project_validation"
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
        failed_receipts,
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

/// Keep two distinct production sources for a recurring failed check. A notification requests
/// inspection; no behavior classification or improvement is inferred from the failed grade.
pub(super) fn nominate(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    suite: &EvalSuiteSnapshot,
    binding: &Digest,
    failures: impl IntoIterator<Item = FailureSelection>,
) -> Result<(), StorageError> {
    use crate::{
        protocol::EventId,
        protocol::support::BoundedText,
        services::notifications::{self, NotificationDraft},
    };
    let mut failures = failures.into_iter().peekable();
    if failures.peek().is_none() {
        return Ok(());
    }
    let Some(item) = tx.instructions().instruction_item(&suite.id)? else {
        return Ok(());
    };
    let Some(revision) = tx
        .instructions()
        .instruction_revision(&suite.id, suite.revision.get())?
    else {
        return Ok(());
    };
    let Some(owner) = super::measurement::resolve(&item, &revision)? else {
        return Ok(());
    };
    if owner.measurement.binding()? != *binding || json!(suite) != json!(owner.snapshot) {
        return Ok(());
    }
    let mut seen = std::collections::BTreeSet::new();
    for failure in failures {
        if !seen.insert(failure.check.as_str().to_owned()) {
            continue;
        }
        let Some(check) = suite.checks.0.iter().find(|c| c.id == failure.check) else {
            continue;
        };
        let group = canonical_digest(&json!([
            "recurring-eval-failure",
            project,
            binding,
            failure.check
        ]))
        .map_err(|_| invalid("failure group identity"))?;
        let group_id = EventId(Id::new(group.clone()).map_err(invalid)?);
        if tx.history().event(&group_id)?.is_some() {
            continue;
        }
        let filter = EventFilter::Aggregate {
            kind: "eval_failure_sample".into(),
            id: group.clone(),
        };
        let before = tx.history().page(&filter, 0, 1)?.events;
        if before
            .first()
            .is_some_and(|e| e.payload["source"] == json!(failure.source))
        {
            continue;
        }
        let actor = tx.store().host_actor.clone();
        if let Some(first) = before.first() {
            let body = json!({"project":project,"subjects":owner.measures,"suite":suite.id,"check":failure.check,"rule":check.rule_ref,"measurement":binding,"samples":[first.payload,failure]});
            tx.history().append(NewEvent {
                id: group_id.clone(),
                actor,
                project_id: Some(project.clone()),
                root_id: None,
                operation_id: None,
                aggregate_kind: "eval_failure_review".into(),
                aggregate_id: group.clone(),
                aggregate_revision: 1,
                kind: "RecurringEvalFailuresObserved".into(),
                payload: body,
            })?;
            notifications::publish(
                tx,
                &NotificationDraft {
                    source: format!("eval-failures-{group}"),
                    category: notifications::FAILURE.into(),
                    decision_id: None,
                    project_id: Some(project.clone()),
                    root_id: None,
                    title: format!("Review recurring failures in {}", suite.name.0),
                    body: format!(
                        "Two production sources failed {}. Inspect the rule and both observed instances.",
                        check.rule_ref.0
                    ),
                    links: vec![NotificationLink {
                        kind: BoundedText("EvalFailures".into()),
                        target_id: Some(group_id.0),
                        url: None,
                        artifact: None,
                        project_id: Some(project.clone()),
                    }],
                    requires_input: true,
                    priority: 1,
                },
            )?;
        } else {
            let sample_id = EventId(tx.new_id(crate::ports::IdKind::Event));
            tx.history().append(NewEvent {
                id: sample_id,
                actor,
                project_id: Some(project.clone()),
                root_id: None,
                operation_id: None,
                aggregate_kind: "eval_failure_sample".into(),
                aggregate_id: group,
                aggregate_revision: 1,
                kind: "EvalFailureSampleObserved".into(),
                payload: json!(failure),
            })?;
        }
    }
    Ok(())
}
