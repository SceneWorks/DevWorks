use devworks_core::{
    context::InvocationContext,
    ports::storage::{ConfigScope, ReadSnapshot, StorageError, StoredInferenceAttempt},
    protocol::provider::{InferencePurpose, InferenceRequest},
    services::{
        evals::applicability::{self, Treatment},
        instructions, settings,
    },
    settings::catalog::AgentRole,
};

/// Re-resolve for each provider request so rollback or a changed route cannot reuse
/// candidate bytes from the previous context head.
pub(crate) fn scoped_role(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    request: &InferenceRequest,
    attempt: &StoredInferenceAttempt,
) -> Result<Option<(String, String)>, StorageError> {
    let phase = match request.purpose {
        InferencePurpose::Planning => "planning",
        InferencePurpose::Implementation => "implementation",
        _ => return Ok(None),
    };
    let (Some(project), Some(role_id)) = (
        ctx.project_id(),
        devworks_core::services::evals::skill_delivery::provider_role(&attempt.role),
    ) else {
        return Ok(None);
    };
    let Some(role) = AgentRole::parse(role_id.as_str()) else {
        return Ok(None);
    };
    if role.read_only() {
        return Ok(None);
    }
    let mut known = false;
    for scope in [
        ConfigScope::Project(project.clone()),
        ConfigScope::Workspace,
    ] {
        let source = instructions::role_item_id(role, &scope);
        if applicability::has_decisions(read.evals(), project, &source)? {
            known = true;
            break;
        }
    }
    if !known {
        return Ok(None);
    }
    let Some(d) = applicability::assignment_decision(read, ctx, Some(phase))? else {
        return Ok(None);
    };
    if d.context.model != attempt.catalog_model_id || d.connection != attempt.connection_id {
        return Ok(None);
    }
    if d.context.role != role_id {
        return Ok(None);
    }
    let Ok(effective) =
        settings::role_instructions(read.configuration(), role, Some(&d.context.project))
    else {
        return Ok(None);
    };
    let id = instructions::role_item_id(role, &ConfigScope::from(&effective.source.source_scope));
    let binding = applicability::role_binding(
        read.instructions(),
        &id,
        &effective.text,
        effective.source.revision.get(),
    )?;
    match applicability::resolve(read, &id, Some(&d.context), &d.connection, &binding, false)? {
        Some(Treatment::Text(text)) => Ok(Some((effective.text, text))),
        _ => Ok(None),
    }
}
