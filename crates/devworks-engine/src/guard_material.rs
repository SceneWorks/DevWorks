//! Pre-admission guarded instructions and their physical send binding.
use devworks_core::{
    context::InvocationContext,
    ports::{
        AuthorityFence,
        storage::{ReadSnapshot, StorageError},
    },
    protocol::{Id, provider::NativeBinding},
    providers::context::{ProviderContext, TextBlock},
    services::evals::{
        applicability,
        policy::{Applied, GuardedMaterial, Policy},
    },
};

pub(crate) fn append(material: &mut ProviderContext) {
    material.instructions.push(TextBlock {
        text: crate::guarded_tools::INSTRUCTIONS.to_owned(),
        cache: None,
    });
}

pub(crate) fn ordinary(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    binding: &NativeBinding,
    phase: &str,
    material: &mut ProviderContext,
) -> Result<Option<AuthorityFence>, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    if !applicability::has_decisions(read.evals(), project, &Policy::source())? {
        return Ok(None);
    }
    let Some(d) = applicability::assignment_decision(read, ctx, Some(phase))?
        .filter(|d| d.context.model == binding.model_id && d.connection == binding.connection_id)
    else {
        return Ok(None);
    };
    let Some(witness) = GuardedMaterial::resolve(read, d)? else {
        return Ok(None);
    };
    append(material);
    Ok(Some(AuthorityFence::GuardedMaterial {
        witness: Box::new(witness),
    }))
}

/// A policy enabled after the request was frozen cannot authorize its earlier bytes.
pub(crate) fn verify(
    fences: &[AuthorityFence],
    active: Option<&Applied>,
    model: &Id,
    connection: &Id,
) -> Result<(), StorageError> {
    let mut guarded = fences.iter().filter_map(|f| match f {
        AuthorityFence::GuardedMaterial { witness } => Some(witness.as_ref()),
        _ => None,
    });
    match (guarded.next(), active.filter(|a| a.policy.guarded)) {
        (None, None) => Ok(()),
        (Some(witness), Some(active))
            if guarded.next().is_none()
                && &witness.applied == active
                && &active.context.model == model
                && &witness.connection == connection =>
        {
            Ok(())
        }
        _ => Err(StorageError::ScopeDenied),
    }
}
