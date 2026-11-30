//! Scoped listing of the existing suite intents, with counts from their immutable receipts.
use super::{runs, suite_run_evidence::trial_outcome, trial};
use crate::context::InvocationContext;
use crate::operations::evals::SuiteRunHistoryInput;
use crate::ports::storage::{EvalSuiteRunKey, ReadSnapshot, StorageError};
use crate::protocol::records::{EvalOutcome, EvalSuiteRunHistoryItem, EvalSuiteRunHistoryPage};
use crate::protocol::results::OperationResult;
use crate::protocol::support::Limit;
use crate::protocol::{DomainErrorCode, Id, OperationId, Revision};
use crate::services::cursor::{self, CursorBinding};
use crate::services::kernel::{Failure, Refusal, counter, not_found, project_visible};

fn resume(value: &str) -> Result<(i64, Id), StorageError> {
    let (time, id) = value.split_once(':').ok_or(StorageError::CursorExpired)?;
    let at = time
        .parse::<i64>()
        .ok()
        .filter(|at| *at >= 0)
        .ok_or(StorageError::CursorExpired)?;
    let id = Id::new(id).map_err(|_| StorageError::CursorExpired)?;
    Ok((at, id))
}

pub(super) fn query(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteRunHistoryInput,
) -> Result<(OperationResult, i64), Failure> {
    let project = &input.project_id;
    if !project_visible(ctx, Some(project)) {
        return Err(Refusal::new(DomainErrorCode::PermissionDenied, "eval_scope", None).into());
    }
    let scope = snapshot
        .sessions()
        .project_scope_revision(project)?
        .ok_or_else(|| not_found("project", &project.0))?;
    let binding = CursorBinding::new(
        ctx,
        "evals.suite_run_history",
        &[
            project.0.as_str(),
            input.suite_id.as_str(),
            input.suite_revision.as_ref().map_or("", Revision::as_str),
            ctx.root_id().map_or("", |root| root.0.as_str()),
            ctx.session_id().map_or("", Id::as_str),
        ],
        scope,
    );
    let scoped =
        |key: &EvalSuiteRunKey| match runs::read_visible_run(snapshot, ctx, project, &key.id) {
            Ok(run) => Ok(Some(run)),
            Err(Failure::Refused(r)) if r.code == DomainErrorCode::NotFound => Ok(None),
            Err(Failure::Storage(StorageError::ScopeDenied)) => Ok(None),
            Err(error) => Err(error),
        };
    let mut request = input.page.clone();
    // At most 4 × the executor's bounded trial receipts are materialized per query.
    request.limit = Limit::new(request.limit.get().min(4)).expect("run page");
    let page = cursor::page(
        &binding,
        &request,
        |before, limit| {
            cursor::scan(
                before.map(resume).transpose()?,
                limit,
                |before, batch| {
                    Ok::<_, Failure>(snapshot.evals().eval_suite_run_keys(
                        project,
                        &input.suite_id,
                        input.suite_revision.as_ref().map(Revision::get),
                        before.as_ref().map(|(time, id)| (*time, id)),
                        batch,
                    )?)
                },
                |row| Some((row.created_at_ms, row.id.clone())),
                |row| Ok(scoped(row)?.is_some()),
            )
        },
        |row| format!("{}:{}", row.created_at_ms, row.id.as_str()),
    )?
    .try_into_page(|key| {
        let run = scoped(&key)?.ok_or_else(|| not_found("eval_suite_run", &key.id))?;
        if run.plan.request.suite_id != input.suite_id
            || input
                .suite_revision
                .as_ref()
                .is_some_and(|revision| *revision != run.plan.request.suite_revision)
        {
            return Err(not_found("eval_suite_run", &key.id).into());
        }
        let terminal = runs::terminal(snapshot.evals(), &run)?;
        let operation = snapshot
            .operations()
            .operation(&OperationId(key.id.clone()))?;
        let view = runs::run_view(
            &run,
            terminal,
            snapshot.usage(),
            operation.map(|op| op.state),
        )?;
        let (mut passed, mut failed, mut unavailable) = (0, 0, 0);
        for trial_id in &view.trial_ids.0 {
            match trial::load_receipt(snapshot.evals(), project, trial_id)?
                .filter(|receipt| receipt.owner == run.runner)
                .map(|receipt| trial_outcome(&receipt).1)
            {
                Some(EvalOutcome::Passed) => passed += 1,
                Some(EvalOutcome::Failed) => failed += 1,
                _ => unavailable += 1,
            }
        }
        Ok::<_, Failure>(EvalSuiteRunHistoryItem {
            id: key.id,
            suite_revision: view.suite_revision,
            state: view.state,
            created_at_ms: counter(key.created_at_ms),
            trial_passed: counter(passed),
            trial_failed: counter(failed),
            trial_unavailable: counter(unavailable),
            expected_trials: view.estimate.expected_trials,
            rubric_runs: counter(view.rubric_run_ids.0.len() as i64),
            recorded_reports: counter(view.recorded_report_ids.0.len() as i64),
        })
    })?;
    Ok((
        OperationResult::EvalsSuiteRunHistory {
            value: EvalSuiteRunHistoryPage {
                items: page.items,
                next_cursor: page.next_cursor,
                has_more: page.has_more,
            },
        },
        scope,
    ))
}
