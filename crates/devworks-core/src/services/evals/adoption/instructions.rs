use super::*;
use crate::protocol::records::{ApprovalViewRecord, EvalSubjectKind};
use crate::protocol::support::{BoundedText, DynamicJson};
use crate::services::instructions::adoption::effective_skills_in;

pub(crate) fn effective_skill(
    read: &dyn InstructionRead,
    item: &StoredInstructionItem,
) -> Result<Option<(Id, SubjectRevision)>, StorageError> {
    effective_skills_in(read, item.scope.project_id())?
        .skills
        .into_iter()
        .find(|s| s.name.eq_ignore_ascii_case(&item.name))
        .map(|s| Ok((s.instruction_id, revision(s.revision, &s.content_digest)?)))
        .transpose()
}

pub(crate) fn enabled(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    item: &StoredInstructionItem,
    before: Option<(Id, SubjectRevision)>,
) -> Result<(), StorageError> {
    let after = effective_skill(tx.instructions(), item)?;
    if before == after {
        return Ok(());
    }
    let candidate = match &after {
        Some((_, revision)) => revision.clone(),
        None => revision(
            item.version,
            &digest(&json!({"enabled":false,"item":item.id})),
        )?,
    };
    let change = Change {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::Skill,
            name: BoundedText(item.name.clone()),
        },
        source_id: item.id.clone(),
        baseline: before.as_ref().map(|(_, r)| r.clone()),
        candidate,
    };
    let mut evidence = evaluate(&mut Reader::Write(tx), &item.scope, &change)?;
    evidence["previousInstruction"] = json!(before.as_ref().map(|(id, _)| id));
    evidence["activeInstruction"] = json!(after.as_ref().map(|(id, _)| id));
    adopted(
        tx,
        actor,
        &item.scope,
        &change,
        evidence,
        if item.enabled {
            "InstructionEnabled"
        } else {
            "InstructionDisabled"
        },
    )
}
pub(crate) fn change(
    read: &dyn InstructionRead,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<Option<Change>, StorageError> {
    let kind = match item.kind {
        InstructionKind::Skill => EvalSubjectKind::Skill,
        InstructionKind::Role => EvalSubjectKind::Role,
        InstructionKind::Suite => return Ok(None),
    };
    let active = if item.kind == InstructionKind::Skill {
        effective_skills_in(read, item.scope.project_id())?
            .skills
            .into_iter()
            .find(|s| s.name.eq_ignore_ascii_case(&item.name))
            .map(|s| (s.revision, s.content_digest))
    } else if let Some(n) = item.active_revision {
        read.instruction_revision(&item.id, n)?
            .map(|r| (r.revision, r.content_digest))
    } else {
        None
    };
    let baseline = active.map(|(n, d)| revision(n, &d)).transpose()?;
    Ok(Some(Change {
        subject: EvalSubjectRef {
            kind,
            name: BoundedText(item.name.clone()),
        },
        source_id: item.id.clone(),
        baseline,
        candidate: revision(target.revision, &target.content_digest)?,
    }))
}

pub(crate) fn result(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<Option<(Change, Value)>, StorageError> {
    let Some(change) = change(read.instructions(), item, target)? else {
        return Ok(None);
    };
    Ok(Some((change.clone(), evaluate(read, scope, &change)?)))
}

pub(crate) fn approved_review(
    read: &mut Reader<'_>,
    p: &StoredApproval,
) -> Result<Option<Value>, StorageError> {
    if !matches!(
        p.operation_kind.as_str(),
        "skills.rollback" | "roles.rollback"
    ) || p.payload["content"]["kind"] != "SavedOperation"
    {
        return Ok(None);
    }
    let item = read
        .instructions()
        .instruction_item(&p.target_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let target = read
        .instructions()
        .instruction_revision(&p.target_id, p.target_revision)?
        .ok_or(StorageError::ScopeDenied)?;
    let result = result(read, &p.scope, &item, &target)?;
    Ok(result.and_then(|(_, result)| review(vec![result], target.origin["kind"] != "HumanSaved")))
}

pub(crate) fn attach_view(view: &mut ApprovalViewRecord, review: Option<Value>) {
    if let Some(evaluation) = review {
        let content = view
            .reviewed_content
            .get_or_insert_with(|| DynamicJson(json!({})));
        content.0["evaluation"] = evaluation;
    }
}

pub(crate) fn observe(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
    provenance: &str,
    reviewed_binding: Option<&Value>,
) -> Result<(), StorageError> {
    if let Some((change, mut evidence)) = result(&mut Reader::Write(tx), &item.scope, item, target)?
    {
        // An approval may be confined to a project even when the adopted item is shared.
        // Its digest identifies the exact Human decision without copying private case data.
        if let Some(binding) = reviewed_binding {
            evidence["reviewedComparison"] = binding.clone();
        }
        adopted(tx, actor, &item.scope, &change, evidence, provenance)?;
    }
    Ok(())
}

/// A previous deferred grant can only be replaced when it is no longer valid.
pub(crate) fn expired_grant(
    tx: &mut dyn WriteTransaction,
    target: &StoredInstructionRevision,
) -> Result<bool, StorageError> {
    let Some(id) = target.approval_id.as_ref() else {
        return Ok(false);
    };
    let Some(p) = tx
        .decisions()
        .approval(id)?
        .filter(|p| p.state == "Approved")
    else {
        return Ok(false);
    };
    let Some(review) = approved_review(&mut Reader::Write(tx), &p)? else {
        return Ok(false);
    };
    let exact = tx
        .decisions()
        .human_decision(crate::ports::storage::ApprovalSource::Generic, id)?
        .and_then(|decision| {
            decision
                .reviewed_snapshot
                .pointer("/reviewedContent/evaluation")
                .cloned()
        });
    Ok(exact.as_ref() != Some(&review))
}
