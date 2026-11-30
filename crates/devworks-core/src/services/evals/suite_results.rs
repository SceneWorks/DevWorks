use super::{REPORT_PAGE, invalid, mcp, stored_report};
use crate::context::InvocationContext;
use crate::operations::evals::SuiteResultsInput;
use crate::ports::storage::{
    ConfigScope, EvalSuiteReportKey, InstructionFilter, InstructionKind, InstructionOrigin,
    InstructionRevisionState, ReadSnapshot, StorageError,
};
use crate::protocol::records::{EvalSuiteExceptionOverlay, EvalSuiteResult, EvalSuiteResultsPage};
use crate::protocol::results::OperationResult;
use crate::protocol::support::{BoundedList, Limit};
use crate::protocol::{DomainErrorCode, Id, Revision};
use crate::services::cursor::{self, CursorBinding};
use crate::services::instructions;
use crate::services::kernel::{Failure, Refusal, not_found, project_visible, rev, visible_session};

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
                related_exceptions: shared_override(snapshot, ctx, input)?,
            },
        },
        scope,
    ))
}

/// A named Harness item is related only if its first recorded revision names this exact Shared
/// source. Scope the accepted instances again before returning their reasons.
fn shared_override(
    snapshot: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    input: &SuiteResultsInput,
) -> Result<Option<EvalSuiteExceptionOverlay>, Failure> {
    let read = snapshot.instructions();
    let Some(shared) = read.instruction_item(&input.suite_id)?.filter(|item| {
        item.kind == InstructionKind::Suite
            && item.origin == InstructionOrigin::Shared
            && instructions::item_visible(ctx, item)
    }) else {
        return Ok(None);
    };
    let filter = InstructionFilter {
        kind: Some(InstructionKind::Suite),
        scopes: vec![ConfigScope::Workspace],
        name: Some(shared.name),
    };
    let Some(harness) = read
        .instruction_items(&filter, None, crate::ports::storage::MAX_PAGE)?
        .into_iter()
        .find(|item| {
            item.origin == InstructionOrigin::Harness && instructions::item_visible(ctx, item)
        })
    else {
        return Ok(None);
    };
    let Some(first) = read.instruction_revision(&harness.id, 1)? else {
        return Ok(None);
    };
    let source = &first.origin["overrides"];
    let Some(source_revision) = source["revision"]
        .as_i64()
        .filter(|n| *n > 0 && source["instructionId"].as_str() == Some(input.suite_id.as_str()))
    else {
        return Ok(None);
    };
    if input
        .suite_revision
        .as_ref()
        .is_some_and(|wanted| wanted.get() != source_revision)
    {
        return Ok(None);
    }
    let Some(active) = harness.active_revision else {
        return Ok(None);
    };
    let Some(revision) = read
        .instruction_revision(&harness.id, active)?
        .filter(|row| {
            row.state == InstructionRevisionState::Approved
                && instructions::revision_visible(ctx, row)
        })
    else {
        return Ok(None);
    };
    let parsed = instructions::suite::parsed_of(&revision)?;
    let mut exceptions = Vec::new();
    for exception in parsed.exceptions {
        match visible_session(
            snapshot.sessions(),
            ctx,
            &exception.matched_instance.session_id,
        ) {
            Ok(session)
                if session.project_id == input.project_id
                    && ctx
                        .root_id()
                        .is_none_or(|root| session.root_id.as_ref() == Some(root)) =>
            {
                exceptions.push(exception);
            }
            Ok(_) => (),
            Err(Failure::Refused(r)) if r.code == DomainErrorCode::NotFound => (),
            Err(failure) => return Err(failure),
        }
    }
    Ok(Some(EvalSuiteExceptionOverlay {
        suite_id: harness.id.clone(),
        source_revision: rev(source_revision),
        suite_revision: rev(active),
        latest_revision: rev(instructions::visible_latest(read, ctx, &harness)?),
        checks: BoundedList(parsed.checks),
        exceptions: BoundedList(exceptions),
    }))
}
