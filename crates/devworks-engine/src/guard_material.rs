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

pub(crate) fn insert_instructions(material: &mut ProviderContext) -> Result<(), StorageError> {
    let stamped = material
        .instruction_stamps
        .iter()
        .map(|stamp| stamp.sources.len())
        .sum::<usize>()
        + usize::from(material.skill_stamp.is_some())
        + usize::from(material.lesson_stamp.is_some());
    let prefix = material
        .instructions
        .len()
        .checked_sub(stamped)
        .ok_or(StorageError::ScopeDenied)?;
    material.instructions.insert(
        prefix,
        TextBlock {
            text: crate::guarded_tools::INSTRUCTIONS.to_owned(),
            cache: None,
        },
    );
    Ok(())
}

pub(crate) fn assignment_policy(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    binding: &NativeBinding,
    phase: &str,
) -> Result<Option<Applied>, StorageError> {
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
    devworks_core::services::evals::policy::resolve(read, d)
}

pub(crate) fn ordinary(
    policy: Option<&Applied>,
    binding: &NativeBinding,
    material: &mut ProviderContext,
) -> Result<Option<AuthorityFence>, StorageError> {
    let Some(applied) = policy.filter(|applied| applied.policy.guarded) else {
        return Ok(None);
    };
    insert_instructions(material)?;
    Ok(Some(AuthorityFence::GuardedMaterial {
        witness: Box::new(GuardedMaterial {
            applied: applied.clone(),
            connection: binding.connection_id.clone(),
        }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::{
        fingerprint::sha256_hex,
        providers::instructions::{
            InstructionBundle, InstructionSource, LessonRule, SkillStamp, SkillStampEntry,
            bind_context, bind_lessons, bind_skills,
        },
    };
    use serde_json::json;

    fn populated() -> ProviderContext {
        let mut material: ProviderContext = serde_json::from_value(json!({
            "version": 1,
            "instructions": [{"text": "Worker role"}],
            "messages": [{"role": "User", "content": [{"kind": "Text", "text": "Read"}]}],
            "parameters": {}
        }))
        .unwrap();
        let id = |value| Id::new(value).unwrap();
        material = bind_lessons(
            material,
            &[LessonRule {
                claim_id: id("lesson"),
                revision: 1,
                text: "Read context.".into(),
                activities: vec![],
                paths: vec![],
            }],
            false,
        )
        .unwrap();
        material = bind_skills(
            material,
            SkillStamp {
                digest: sha256_hex(b"catalog"),
                skills: vec![SkillStampEntry {
                    name: "inspect".into(),
                    instruction_id: id("skill"),
                    root_id: "harness".into(),
                    revision: 1,
                    content_digest: sha256_hex(b"skill"),
                }],
                conflicts: vec![],
            },
        )
        .unwrap();
        material = bind_context(
            material,
            &[InstructionBundle {
                repository_id: id("repo"),
                targets: vec!["src/lib.rs".into()],
                revision: sha256_hex(b"repository"),
                sources: vec![InstructionSource {
                    repository_id: id("repo"),
                    path: "AGENTS.md".into(),
                    applies_to: vec!["src/lib.rs".into()],
                    sha256: sha256_hex(b"Repository instructions"),
                    text: "Repository instructions".into(),
                }],
            }],
        )
        .unwrap();
        material
    }

    #[test]
    fn guarded_instructions_preserve_the_populated_stamp_suffix() {
        let mut material = populated();
        let original = material.instructions.clone();
        insert_instructions(&mut material).unwrap();
        material.validate().unwrap();
        assert_eq!(material.instructions[0].text, original[0].text);
        assert_eq!(
            material.instructions[1].text,
            crate::guarded_tools::INSTRUCTIONS
        );
        assert_eq!(
            material.instructions[2..]
                .iter()
                .map(|block| &block.text)
                .collect::<Vec<_>>(),
            original[1..]
                .iter()
                .map(|block| &block.text)
                .collect::<Vec<_>>(),
        );
    }

    #[test]
    fn recorded_role_binds_guarded_instructions_only_through_the_applied_policy() {
        use devworks_core::providers::recording::RecordedProviderContext;
        let role = Some("Worker role");
        let unguarded = populated();
        let plain = RecordedProviderContext::from_material(&unguarded);
        // Lessons, skills and repository guidance are stamped sources, not role material.
        assert!(plain.role_prefix_is(role, false));
        assert!(!plain.role_prefix_is(role, true));
        let mut guarded = unguarded.clone();
        insert_instructions(&mut guarded).unwrap();
        let recorded = RecordedProviderContext::from_material(&guarded);
        assert!(recorded.role_prefix_is(role, true));
        assert_eq!(
            recorded.first_instruction_digest,
            plain.first_instruction_digest
        );
        // Without the applied policy the guarded bytes are unattributed material.
        assert!(!recorded.role_prefix_is(role, false));
        assert!(!recorded.role_prefix_is(Some("Changed role"), true));
        assert!(!recorded.role_prefix_is(None, true));
        let mut injected = guarded.clone();
        injected.instructions.insert(
            1,
            TextBlock {
                text: "Injected".into(),
                cache: None,
            },
        );
        injected.validate().unwrap();
        let injected = RecordedProviderContext::from_material(&injected);
        assert!(!injected.role_prefix_is(role, true));
        assert!(!injected.role_prefix_is(role, false));
    }
}
