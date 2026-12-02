use super::*;
use crate::protocol::records::{ApprovalViewRecord, EvalSubjectKind};
use crate::protocol::support::{BoundedText, DynamicJson};
use crate::services::instructions::{adoption::effective_skills_in, skill_name_key};
use crate::services::settings::EffectiveInstructions;
use crate::settings::catalog::AgentRole;

pub(crate) fn effective_skill(
    read: &dyn InstructionRead,
    item: &StoredInstructionItem,
) -> Result<Option<(Id, SubjectRevision)>, StorageError> {
    let name = skill_name_key(&item.name);
    effective_skills_in(read, item.scope.project_id())?
        .skills
        .into_iter()
        .find(|s| skill_name_key(&s.name) == name)
        .map(|s| Ok((s.instruction_id, revision(s.revision, &s.content_digest)?)))
        .transpose()
}

pub(crate) fn enabled(
    tx: &mut dyn WriteTransaction,
    actor: &ActorId,
    item: &StoredInstructionItem,
    before: Option<(Id, SubjectRevision)>,
    disabled_baseline: Option<SubjectRevision>,
) -> Result<(), StorageError> {
    let after = effective_skill(tx.instructions(), item)?;
    if before == after {
        return Ok(());
    }
    let candidate = match &after {
        Some((_, revision)) => revision.clone(),
        None => disabled_skill_revision(item)?,
    };
    let change = Change {
        subject: EvalSubjectRef {
            kind: EvalSubjectKind::Skill,
            name: BoundedText(item.name.clone()),
        },
        source_id: item.id.clone(),
        baseline: before
            .as_ref()
            .map(|(_, r)| r.clone())
            .or(disabled_baseline),
        candidate,
    };
    let mut evidence = evaluate(&mut Reader::Write(tx), &item.scope, &change)?;
    evidence["previousInstruction"] = json!(before.as_ref().map(|(id, _)| id));
    evidence["activeInstruction"] = json!(after.as_ref().map(|(id, _)| id));
    evidence["latestInstructionRevision"] = json!(item.latest_revision);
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
/// A newly introduced skill has an owner-generated baseline identity, separate from any
/// instruction artifact. The trial exposes no catalog entry for this subject in this arm.
pub fn absent_skill(item: &StoredInstructionItem) -> Result<SubjectRevision, StorageError> {
    revision(
        1,
        &digest(&json!([
            "absent-effective-skill-v1",
            item.id,
            item.scope.key(),
            skill_name_key(&item.name)
        ])),
    )
}

pub(crate) fn effective_role(
    read: &mut Reader<'_>,
    item: &StoredInstructionItem,
) -> Result<
    (
        EffectiveInstructions,
        Option<StoredInstructionRevision>,
        SubjectRevision,
    ),
    StorageError,
> {
    let role = AgentRole::parse(&item.name).ok_or(StorageError::ViewUnavailable)?;
    let effective =
        crate::services::settings::role_instructions(read.config(), role, item.scope.project_id())
            .map_err(|failure| match failure {
                crate::services::settings::Failure::Storage(error) => error,
                crate::services::settings::Failure::Refused(_) => StorageError::ViewUnavailable,
            })?;
    let text = crate::fingerprint::sha256_hex(effective.text.as_bytes());
    let source_scope = ConfigScope::from(&effective.source.source_scope);
    let source_id = crate::services::instructions::role_item_id(role, &source_scope);
    let approved = match read.instructions().instruction_item(&source_id)? {
        Some(source) if source.enabled && source.present => match source.active_revision {
            Some(active) => read
                .instructions()
                .instruction_revision(&source_id, active)?
                .filter(|record| {
                    record.state == InstructionRevisionState::Approved
                        && record.content["sha256"].as_str() == Some(text.as_str())
                }),
            None => None,
        },
        _ => None,
    };
    let content = match &approved {
        Some(revision) => revision.content_digest.clone(),
        None => crate::services::instructions::scan::revision_digest(&text, &[]),
    };
    // A matching mirror can supply immutable resources. The live SettingEntry determines text
    // and revision immediately, including before the mirror catches up with a direct edit.
    let identity = revision(effective.source.revision.get(), &content)?;
    Ok((effective, approved, identity))
}

enum BaselineSource {
    Skill(Option<Id>),
    Role {
        scope: ConfigScope,
        instruction: Option<(Id, i64)>,
        settings_revision: Option<i64>,
    },
}

fn change_with_source(
    read: &mut Reader<'_>,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<Option<(Change, BaselineSource)>, StorageError> {
    let (kind, baseline, source) = match item.kind {
        InstructionKind::Skill => {
            let (id, identity) = match effective_skill(read.instructions(), item)? {
                Some((id, identity)) => (Some(id), identity),
                None => (None, absent_skill(item)?),
            };
            (EvalSubjectKind::Skill, identity, BaselineSource::Skill(id))
        }
        InstructionKind::Role => {
            let (effective, instruction, identity) = effective_role(read, item)?;
            let settings_revision = match item.scope {
                ConfigScope::Workspace => Some(effective.revisions.workspace),
                ConfigScope::Project(_) => effective.revisions.project,
                ConfigScope::Repository { .. } => None,
            };
            (
                EvalSubjectKind::Role,
                identity,
                BaselineSource::Role {
                    scope: ConfigScope::from(&effective.source.source_scope),
                    instruction: instruction.map(|row| (row.instruction_id, row.revision)),
                    settings_revision,
                },
            )
        }
        InstructionKind::Suite => return Ok(None),
    };
    Ok(Some((
        Change {
            subject: EvalSubjectRef {
                kind,
                name: BoundedText(item.name.clone()),
            },
            source_id: item.id.clone(),
            baseline: Some(baseline),
            candidate: revision(target.revision, &target.content_digest)?,
        },
        source,
    )))
}

pub(crate) fn change(
    read: &mut Reader<'_>,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<Option<Change>, StorageError> {
    Ok(change_with_source(read, item, target)?.map(|(change, _)| change))
}

pub(crate) fn result(
    read: &mut Reader<'_>,
    scope: &ConfigScope,
    item: &StoredInstructionItem,
    target: &StoredInstructionRevision,
) -> Result<Option<(Change, Value)>, StorageError> {
    let Some(change) = change(read, item, target)? else {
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
    if let Some((change, source)) = change_with_source(&mut Reader::Write(tx), item, target)? {
        let mut evidence = evaluate(&mut Reader::Write(tx), &item.scope, &change)?;
        evidence["latestInstructionRevision"] = json!(item.latest_revision.max(target.revision));
        match source {
            BaselineSource::Skill(instruction) => {
                evidence["previousInstruction"] = json!(instruction);
            }
            BaselineSource::Role {
                scope,
                instruction,
                settings_revision,
            } => {
                evidence["previousInstructionScope"] = json!(scope.key());
                evidence["previousInstruction"] = json!(instruction.as_ref().map(|(id, _)| id));
                evidence["previousInstructionRevision"] =
                    json!(instruction.as_ref().map(|(_, revision)| revision));
                evidence["previousSettingsRevision"] = json!(settings_revision);
            }
        }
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
