use super::{REPORT_PAGE, invalid, mcp, stored_report};
use crate::context::InvocationContext;
use crate::operations::evals::SuiteResultsInput;
use crate::ports::storage::{EvalSuiteReportKey, ReadSnapshot, StorageError};
use crate::protocol::records::{EvalSuiteResult, EvalSuiteResultsPage};
use crate::protocol::results::OperationResult;
use crate::protocol::support::Limit;
use crate::protocol::{DomainErrorCode, Id, Revision};
use crate::services::cursor::{self, CursorBinding};
use crate::services::kernel::{Failure, Refusal, not_found, project_visible, visible_session};

fn position(row: &EvalSuiteReportKey) -> (i64, bool, Id) {
    (row.created_at_ms, row.is_mcp, row.id.clone())
}

fn encode(row: &EvalSuiteReportKey) -> String {
    format!(
        "{}:{}:{}",
        row.created_at_ms,
        u8::from(row.is_mcp),
        row.id.as_str()
    )
}

fn decode(cursor: &str) -> Result<(i64, bool, Id), StorageError> {
    let parse = || {
        let mut parts = cursor.splitn(3, ':');
        let at = parts.next()?.parse::<i64>().ok().filter(|at| *at >= 0)?;
        let is_mcp = match parts.next()? {
            "0" => false,
            "1" => true,
            _ => return None,
        };
        Some((at, is_mcp, Id::new(parts.next()?).ok()?))
    };
    parse().ok_or(StorageError::CursorExpired)
}

fn visible(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteResultsInput,
    row: &EvalSuiteReportKey,
) -> Result<bool, Failure> {
    let check = if row.is_mcp {
        let Some(project) = &input.project_id else {
            return Ok(false);
        };
        mcp::visible(
            snapshot
                .evals()
                .mcp_command_event(project, &row.source_id)?,
            snapshot.sessions(),
            ctx,
            project,
            &row.source_id,
        )
        .map(|_| true)
    } else {
        visible_session(snapshot.sessions(), ctx, &row.source_id).map(|session| {
            session.project_id == input.project_id
                && ctx
                    .root_id()
                    .is_none_or(|root| session.root_id.as_ref() == Some(root))
        })
    };
    match check {
        Err(Failure::Refused(r)) if r.code == DomainErrorCode::NotFound => Ok(false),
        result => result,
    }
}

pub(super) fn query(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteResultsInput,
) -> Result<(OperationResult, i64), Failure> {
    if !project_visible(ctx, input.project_id.as_ref()) {
        return Err(Refusal::new(DomainErrorCode::PermissionDenied, "eval_scope", None).into());
    }
    let scope = match &input.project_id {
        Some(project) => snapshot
            .sessions()
            .project_scope_revision(project)?
            .ok_or_else(|| not_found("project", &project.0))?,
        None => 1,
    };
    let binding = CursorBinding::new(
        ctx,
        "evals.suite_results",
        &[
            input.project_id.as_ref().map_or("", |p| p.0.as_str()),
            input.suite_id.as_str(),
            input.suite_revision.as_ref().map_or("", Revision::as_str),
            ctx.root_id().map_or("", |root| root.0.as_str()),
            ctx.session_id().map_or("", Id::as_str),
        ],
        scope,
    );
    let mut request = input.page.clone();
    request.limit = Limit::new(request.limit.get().min(REPORT_PAGE)).expect("report page");
    let page = cursor::page(
        &binding,
        &request,
        |before, n| {
            let before = before.map(decode).transpose()?;
            cursor::scan(
                before,
                n,
                |before, batch| {
                    Ok::<_, Failure>(snapshot.evals().eval_suite_report_keys(
                        input.project_id.as_ref(),
                        &input.suite_id,
                        input.suite_revision.as_ref().map(Revision::get),
                        before.as_ref().map(|(at, mcp, id)| (*at, *mcp, id)),
                        batch,
                    )?)
                },
                |r| Some(position(r)),
                |r| visible(snapshot, ctx, input, r),
            )
        },
        encode,
    )?
    .try_into_page(|row| {
        let read = snapshot.evals();
        let missing = || invalid("evaluation report vanished within its snapshot");
        let result = if row.is_mcp {
            let report = mcp::stored(read.mcp_eval_run(&row.id)?.ok_or_else(missing)?)?;
            EvalSuiteResult::RecordedMcpCommand { report }
        } else {
            let report = stored_report(read.eval_run(&row.id)?.ok_or_else(missing)?.report)?;
            if report.id != row.id
                || report.session_id != row.source_id
                || report.project_id != input.project_id
                || report.suite.id != input.suite_id
                || input
                    .suite_revision
                    .as_ref()
                    .is_some_and(|r| *r != report.suite.revision)
            {
                return Err(invalid("recorded evaluation report identity"));
            }
            EvalSuiteResult::RecordedSession { report }
        };
        Ok::<_, StorageError>(result)
    })?;
    Ok((
        OperationResult::EvalsSuiteResults {
            value: EvalSuiteResultsPage {
                items: page.items,
                next_cursor: page.next_cursor,
                has_more: page.has_more,
            },
        },
        scope,
    ))
}
