//! Expose the result of one retained suite member without serving private worker or judge material.
use super::{rubric, runs, stored_report, trial};
use crate::context::InvocationContext;
use crate::operations::evals::SuiteRunEvidenceInput;
use crate::ports::storage::{EvalRead, ReadSnapshot};
use crate::protocol::records::{
    EvalOutcome, EvalRubricOutputCoverage, EvalSuiteEvidenceKind, EvalSuiteRunEvidence,
};
use crate::protocol::results::OperationResult;
use crate::protocol::support::{BoundedList, Probability};
use crate::protocol::{Counter, DomainErrorCode, Id, ProjectId};
use crate::services::kernel::{Failure, Refusal, content, counter, not_found, visible_session};

pub(super) fn query(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteRunEvidenceInput,
) -> Result<(OperationResult, i64), Failure> {
    let project = &input.project_id;
    let run = visible_run(snapshot, ctx, input)?;
    let missing = || not_found("eval_suite_run_evidence", &input.evidence_id);
    let read = snapshot.evals();
    let id = &input.evidence_id;
    let evidence = match input.evidence_kind {
        EvalSuiteEvidenceKind::Trial => {
            let receipt = trial_receipt(read, project, &run, id)?;
            let (score, outcome) = trial_outcome(&receipt);
            EvalSuiteRunEvidence::Trial {
                id: receipt.id,
                check_id: receipt.check_id,
                repetition: counter(i64::from(receipt.repetition)),
                outcome,
                score,
                case_digest: receipt.case_identity,
                measurement_digest: receipt.measurement,
                isolation_verified: receipt.isolation_verified,
                step_ids: BoundedList(receipt.steps),
                detection_limit: content(&receipt.detection_limit),
            }
        }
        EvalSuiteEvidenceKind::Rubric => {
            let (manifest, index) = rubric_manifest(read, &run, input)?;
            let report = rubric::report_for(read, &manifest, index)?;
            let expected = manifest.run.rubric.judge.votes;
            let outputs = report
                .outputs
                .into_iter()
                .zip(report.splits)
                .map(|(output_id, split)| {
                    let outcome = match split.majority(expected) {
                        Some(rubric::Verdict::Pass) => EvalOutcome::Passed,
                        Some(rubric::Verdict::Fail) => EvalOutcome::Failed,
                        Some(rubric::Verdict::Unclear) | None => EvalOutcome::Unclear,
                    };
                    EvalRubricOutputCoverage {
                        output_id,
                        outcome,
                        passed: counter(i64::from(split.passed)),
                        failed: counter(i64::from(split.failed)),
                        unclear: counter(i64::from(split.unclear)),
                    }
                })
                .collect();
            let errors = report
                .votes
                .iter()
                .filter(|vote| vote.grader_error.is_some())
                .count();
            EvalSuiteRunEvidence::Rubric {
                id: id.clone(),
                instance_id: report.instance,
                rubric_id: report.rubric.id,
                rubric_revision: report.rubric.revision,
                expected_votes: counter(i64::from(expected)),
                received_votes: counter(report.votes.len() as i64),
                grader_errors: counter(errors as i64),
                blind: report.blind,
                gate_eligible: report.gate_eligible,
                outputs: BoundedList(outputs),
            }
        }
        EvalSuiteEvidenceKind::RecordedSession => {
            let row = read
                .eval_run(id)?
                .filter(|row| row.project_id.as_ref() == Some(project))
                .ok_or_else(missing)?;
            let session = visible_session(snapshot.sessions(), ctx, &row.session_id)?;
            if session.project_id.as_ref() != Some(project)
                || ctx
                    .root_id()
                    .is_some_and(|root| session.root_id.as_ref() != Some(root))
            {
                return Err(missing().into());
            }
            let report = stored_report(row.report)?;
            if report.id != *id
                || report.project_id.as_ref() != Some(project)
                || report.session_id != session.id
                || report.suite.id != run.plan.request.suite_id
                || report.suite.revision != run.plan.request.suite_revision
            {
                return Err(missing().into());
            }
            EvalSuiteRunEvidence::RecordedSession { report }
        }
    };
    let scope = snapshot
        .sessions()
        .project_scope_revision(project)?
        .ok_or_else(|| not_found("project", &project.0))?;
    Ok((
        OperationResult::EvalsSuiteRunEvidence { value: evidence },
        scope,
    ))
}

pub(super) fn visible_run(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteRunEvidenceInput,
) -> Result<runs::Run, Failure> {
    let run = runs::read_visible_run(snapshot, ctx, &input.project_id, &input.run_id)?;
    let missing = || not_found("eval_suite_run_evidence", &input.evidence_id);
    let terminal = runs::terminal(snapshot.evals(), &run)?.ok_or_else(missing)?;
    if input.instance_index.is_some()
        && !matches!(input.evidence_kind, EvalSuiteEvidenceKind::Rubric)
    {
        return Err(Refusal::new(
            DomainErrorCode::InvalidArgument,
            "eval_rubric_instance",
            None,
        )
        .into());
    }
    let ids = match input.evidence_kind {
        EvalSuiteEvidenceKind::Trial => terminal.trial_ids,
        EvalSuiteEvidenceKind::Rubric => terminal.rubric_run_ids,
        EvalSuiteEvidenceKind::RecordedSession => terminal.recorded_report_ids,
    };
    if !ids.contains(&input.evidence_id) {
        return Err(missing().into());
    }
    Ok(run)
}

pub(super) fn trial_receipt(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &runs::Run,
    id: &Id,
) -> Result<trial::TrialReceipt, Failure> {
    trial::load_receipt(read, project, id)?
        .filter(|receipt| receipt.owner == run.runner)
        .ok_or_else(|| not_found("eval_suite_run_evidence", id).into())
}

pub(super) fn rubric_manifest(
    read: &dyn EvalRead,
    run: &runs::Run,
    input: &SuiteRunEvidenceInput,
) -> Result<(rubric::Manifest, usize), Failure> {
    let id = &input.evidence_id;
    let project = &input.project_id;
    let missing = || not_found("eval_suite_run_evidence", id);
    let index = usize::try_from(input.instance_index.as_ref().map_or(0, Counter::get))
        .map_err(|_| missing())?;
    let manifest = rubric::manifest(read, project, id)?;
    if manifest.run.id != *id
        || manifest.run.project != *project
        || manifest.run.suite_run != run.id
        || manifest.owner != run.runner
        || index >= manifest.run.sample.len()
    {
        return Err(missing().into());
    }
    Ok((manifest, index))
}

pub(super) fn trial_outcome(receipt: &trial::TrialReceipt) -> (Option<Probability>, EvalOutcome) {
    let score = receipt.score.and_then(Probability::new);
    match (
        receipt.isolation_verified,
        receipt.unavailable.is_none(),
        score,
        receipt.passed,
    ) {
        (true, true, Some(score), Some(passed)) => (
            Some(score),
            if passed {
                EvalOutcome::Passed
            } else {
                EvalOutcome::Failed
            },
        ),
        _ => (None, EvalOutcome::EvidenceUnavailable),
    }
}
