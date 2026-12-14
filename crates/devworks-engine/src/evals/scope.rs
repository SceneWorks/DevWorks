use devworks_core::authority::policy::resolve_policy;
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::storage::{ACTIVE, ReadSnapshot, StorageError, WriteTransaction};
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::evals::comparison::{
    ComparisonCohorts, RecordedGrade, RubricSelection, WorkSource,
};

pub(super) fn authorize(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
) -> Result<(), StorageError> {
    if ctx.principal_kind() != PrincipalKind::Human
        || read.stamp().store_id != *ctx.store_id()
        || read.stamp().restore_epoch != ctx.restore_epoch().get()
        || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(project) = ctx.project_id()
        && !read
            .projects()
            .project(project)?
            .is_some_and(|project| project.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    let policy = resolve_policy(read.configuration(), ctx.project_id())?;
    if policy.profile.is_none()
        || policy
            .profile_source
            .is_some_and(|source| source.revision > ctx.policy_revision().get())
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

fn visible_project(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: Option<&ProjectId>,
) -> Result<(), StorageError> {
    if ctx.project_id().is_some_and(|scope| project != Some(scope)) {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(project) = project {
        if !read
            .projects()
            .project(project)?
            .is_some_and(|project| project.lifecycle == ACTIVE)
        {
            return Err(StorageError::ScopeDenied);
        }
        let policy = resolve_policy(read.configuration(), Some(project))?;
        if policy.profile.is_none()
            || policy
                .profile_source
                .is_some_and(|source| source.revision > ctx.policy_revision().get())
        {
            return Err(StorageError::ScopeDenied);
        }
    }
    Ok(())
}

pub(super) fn project(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<(), StorageError> {
    if ctx.root_id().is_some() {
        return Err(StorageError::ScopeDenied);
    }
    visible_project(read, ctx, Some(project))
}

/// Re-verify caller identity, store/restore epoch, active project lifecycle, and policy revision
/// inside a write transaction to close TOCTOU gaps between read-snapshot checks and commits.
pub(super) fn authorize_tx(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
) -> Result<(), StorageError> {
    if ctx.principal_kind() != PrincipalKind::Human
        || tx.store().store_id != *ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
        || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(project) = ctx.project_id()
        && !tx
            .projects()
            .project(project)?
            .is_some_and(|project| project.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    let policy = resolve_policy(tx.configuration(), ctx.project_id())?;
    if policy.profile.is_none()
        || policy
            .profile_source
            .is_some_and(|source| source.revision > ctx.policy_revision().get())
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

/// Re-verify project visibility, active lifecycle, and policy revision inside a write transaction.
pub(super) fn project_tx(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    project: &ProjectId,
) -> Result<(), StorageError> {
    if ctx.root_id().is_some() {
        return Err(StorageError::ScopeDenied);
    }
    if ctx.project_id().is_some_and(|scope| project != scope) {
        return Err(StorageError::ScopeDenied);
    }
    if !tx
        .projects()
        .project(project)?
        .is_some_and(|project| project.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    let policy = resolve_policy(tx.configuration(), Some(project))?;
    if policy.profile.is_none()
        || policy
            .profile_source
            .is_some_and(|source| source.revision > ctx.policy_revision().get())
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

pub(super) fn session(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    session: &Id,
) -> Result<(), StorageError> {
    let row = read
        .sessions()
        .session(session)?
        .ok_or(StorageError::ScopeDenied)?;
    if ctx
        .root_id()
        .is_some_and(|root| row.root_id.as_ref() != Some(root))
    {
        return Err(StorageError::ScopeDenied);
    }
    visible_project(read, ctx, row.project_id.as_ref())
}

fn source(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    source: &WorkSource,
) -> Result<(), StorageError> {
    match source {
        WorkSource::Session { session_id } => session(read, ctx, session_id),
        WorkSource::NativeTrial { project_id, .. } => project(read, ctx, project_id),
        WorkSource::McpCommand {
            project_id,
            command_id,
        } => {
            visible_project(read, ctx, Some(project_id))?;
            if !read
                .evals()
                .mcp_command_event(project_id, command_id)?
                .is_some_and(|event| {
                    event.project_id.as_ref() == Some(project_id)
                        && ctx
                            .root_id()
                            .is_none_or(|root| event.root_id.as_ref() == Some(root))
                })
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(())
        }
    }
}

fn report(
    read: &dyn ReadSnapshot,
    source: &WorkSource,
    grade: Option<&RecordedGrade>,
) -> Result<(), StorageError> {
    let Some(grade) = grade else {
        return Ok(());
    };
    let allowed = match source {
        WorkSource::Session { session_id } => read
            .evals()
            .eval_run(&grade.report_id)?
            .is_some_and(|row| row.session_id == *session_id),
        WorkSource::McpCommand {
            project_id,
            command_id,
        } => read
            .evals()
            .mcp_eval_run(&grade.report_id)?
            .is_some_and(|row| row.project_id == *project_id && row.command_id == *command_id),
        WorkSource::NativeTrial { .. } => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(StorageError::ScopeDenied)
    }
}

pub(super) fn cohorts(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    cohorts: &ComparisonCohorts,
    rubrics: &[RubricSelection],
) -> Result<(), StorageError> {
    authorize(read, ctx)?;
    match cohorts {
        ComparisonCohorts::NativeTrials { project_id, .. } => project(read, ctx, project_id)?,
        ComparisonCohorts::MatchedTrials { pairs } => {
            for pair in pairs {
                for (run, grade) in [
                    (&pair.baseline, &pair.baseline_report),
                    (&pair.candidate, &pair.candidate_report),
                ] {
                    let session_id = &run.transcript.session_id;
                    session(read, ctx, session_id)?;
                    report(
                        read,
                        &WorkSource::Session {
                            session_id: session_id.clone(),
                        },
                        grade.as_ref(),
                    )?;
                }
            }
        }
        ComparisonCohorts::Production {
            baseline,
            candidate,
            ..
        } => {
            for run in baseline.runs.iter().chain(&candidate.runs) {
                source(read, ctx, &run.source)?;
                report(read, &run.source, run.report.as_ref())?;
                report(read, &run.source, run.prior_report.as_ref())?;
            }
        }
    }
    for rubric in rubrics {
        visible_project(read, ctx, Some(&rubric.project_id))?;
        source(read, ctx, &rubric.source)?;
    }
    Ok(())
}
