//! Resolve the subject used by native trials and bind the decision to its production owner.
use super::{Change, Reader, SubjectRevision, knowledge, revision};
use crate::{
    fingerprint::{canonical_digest, sha256_hex},
    ports::storage::*,
    protocol::{
        Id, ProjectId,
        provider::{ArtifactRef, Digest},
        records::{EvalSubjectKind, EvalSubjectRef},
    },
    services::{
        evals::applicability, instructions, knowledge as lessons, settings::role_instructions,
    },
    settings::catalog::AgentRole,
};
use serde_json::Value;

pub enum ActiveText {
    Text(String),
    Artifact(ArtifactRef),
    Role(String, Option<i64>),
    Skill,
}

struct Source {
    revision: SubjectRevision,
    binding: Digest,
    text: ActiveText,
}

impl Reader<'_> {
    fn conventions(&mut self) -> &dyn ConventionRead {
        match self {
            Self::Snapshot(s) => s.conventions(),
            Self::Write(t) => t.conventions(),
        }
    }
    fn knowledge(&mut self) -> &dyn KnowledgeRead {
        match self {
            Self::Snapshot(s) => s.knowledge(),
            Self::Write(t) => t.knowledge(),
        }
    }
}

/// The native trial loads authorized bytes and resources from these exact references.
pub fn trial_source(
    snapshot: &dyn ReadSnapshot,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    id: &Id,
) -> Result<(SubjectRevision, ActiveText, Digest), StorageError> {
    let source = source(&mut Reader::Snapshot(snapshot), project, subject, id)?;
    Ok((source.revision, source.text, source.binding))
}

fn source(
    read: &mut Reader<'_>,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    id: &Id,
) -> Result<Source, StorageError> {
    let project_row = match read {
        Reader::Snapshot(s) => s.projects().project(project)?,
        Reader::Write(t) => t.projects().project(project)?,
    };
    if !project_row.is_some_and(|p| p.lifecycle == ACTIVE) {
        return Err(StorageError::ScopeDenied);
    }
    match subject.kind {
        EvalSubjectKind::Skill => {
            let catalog =
                instructions::adoption::effective_skills_in(read.instructions(), Some(project))?;
            let skill = catalog
                .skills
                .iter()
                .find(|s| &s.instruction_id == id && s.name == subject.name.0)
                .ok_or(StorageError::ViewUnavailable)?;
            // Only approved material can leave the instruction owner's draft confinement.
            let record = read
                .instructions()
                .instruction_revision(id, skill.revision)?;
            if !record.is_some_and(|r| {
                r.state == InstructionRevisionState::Approved && r.confined_project.is_none()
            }) {
                return Err(StorageError::ViewUnavailable);
            }
            let binding = instructions::scoped::binding(read, project, skill, &catalog.digest)?
                .ok_or(StorageError::ViewUnavailable)?;
            Ok(Source {
                revision: revision(skill.revision, &skill.content_digest)?,
                text: ActiveText::Skill,
                binding,
            })
        }
        EvalSubjectKind::Role => role_source(read, project, subject, id),
        EvalSubjectKind::Convention => {
            let scopes = [
                KnowledgeScope::Project(project.clone()),
                KnowledgeScope::Workspace,
            ];
            let row = read
                .conventions()
                .convention(id, None, &scopes)?
                .filter(|r| r.slug == subject.name.0 && r.lifecycle == "Active")
                .ok_or(StorageError::ViewUnavailable)?;
            let revision = knowledge::convention_revision(read.conventions(), &row)?;
            let artifact =
                serde_json::from_value(row.content_ref.ok_or(StorageError::ViewUnavailable)?)
                    .map_err(|_| StorageError::ViewUnavailable)?;
            Ok(Source {
                binding: knowledge::delivery_binding(id, &revision)?,
                revision,
                text: ActiveText::Artifact(artifact),
            })
        }
        EvalSubjectKind::LessonRule if id.as_str() == subject.name.0 => {
            let row = read
                .knowledge()
                .knowledge_claim(id)?
                .filter(|r| r.scope.project().is_none_or(|p| p == project))
                .ok_or(StorageError::ViewUnavailable)?;
            let threshold = lessons::recurrence_threshold(read.config(), &row.scope)?;
            let rule = lessons::current_rule(read.knowledge(), &row, threshold, project)?
                .ok_or(StorageError::ViewUnavailable)?;
            let history = read
                .knowledge()
                .knowledge_history_at(id, row.revision)?
                .ok_or(StorageError::ViewUnavailable)?;
            let revision = revision(row.revision, &knowledge::rule_content(&history.snapshot))?;
            Ok(Source {
                binding: knowledge::delivery_binding(id, &revision)?,
                revision,
                text: ActiveText::Text(rule.text),
            })
        }
        _ => Err(StorageError::ScopeDenied),
    }
}

fn role_source(
    read: &mut Reader<'_>,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    id: &Id,
) -> Result<Source, StorageError> {
    let role = AgentRole::parse(&subject.name.0).ok_or(StorageError::ScopeDenied)?;
    let actual = role_instructions(read.config(), role, Some(project))
        .map_err(|_| StorageError::ViewUnavailable)?;
    let scope = ConfigScope::from(&actual.source.source_scope);
    if instructions::role_item_id(role, &scope) != *id {
        return Err(StorageError::ScopeDenied);
    }
    let mirror = match read.instructions().instruction_item(id)? {
        None => None,
        Some(item) => {
            if !item.enabled
                || !item.present
                || item.confined_project.is_some()
                || item.kind != InstructionKind::Role
                || item.name != role.as_str()
                || item.scope != scope
                || item.active_revision != Some(item.latest_revision)
            {
                return Err(StorageError::ViewUnavailable);
            }
            let rev = read
                .instructions()
                .instruction_revision(id, item.latest_revision)?
                .filter(|r| {
                    r.state == InstructionRevisionState::Approved && r.confined_project.is_none()
                })
                .ok_or(StorageError::ViewUnavailable)?;
            if rev.content["sha256"].as_str() == Some(sha256_hex(actual.text.as_bytes()).as_str()) {
                Some(rev)
            } else {
                None
            }
        }
    };
    let settings_revision = actual.source.revision.get();
    let setting_hash = canonical_digest(&actual.source.value.value.0)
        .map_err(|_| StorageError::ViewUnavailable)?;
    let current = if let Some(event) = read.evals().current_eval_adoption(id, &scope)? {
        let rev: SubjectRevision =
            serde_json::from_value(event.payload["subject"]["candidate"].clone())
                .map_err(|_| StorageError::ViewUnavailable)?;
        let matches = if event.payload["evidence"]["owner"] == "settings" {
            rev.revision.get() <= settings_revision && rev.content.as_str() == setting_hash
        } else {
            mirror.as_ref().is_some_and(|m| {
                m.revision == rev.revision.get() && m.content_digest == rev.content.as_str()
            })
        };
        if !matches {
            return Err(StorageError::ViewUnavailable);
        }
        rev
    } else if let Some(mirror) = &mirror {
        revision(mirror.revision, &mirror.content_digest)?
    } else {
        revision(settings_revision, &setting_hash)?
    };
    Ok(Source {
        binding: applicability::role_binding(
            read.instructions(),
            id,
            &actual.text,
            settings_revision,
        )?,
        revision: current,
        text: ActiveText::Role(actual.text, mirror.map(|m| m.revision)),
    })
}

pub fn review(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    change: &Change,
) -> Result<(Digest, Value), StorageError> {
    decision_review(&mut Reader::Snapshot(read), project, change)
}

pub fn review_in(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    change: &Change,
) -> Result<(Digest, Value), StorageError> {
    decision_review(&mut Reader::Write(tx), project, change)
}

fn decision_review(
    read: &mut Reader<'_>,
    project: &ProjectId,
    change: &Change,
) -> Result<(Digest, Value), StorageError> {
    let source = source(read, project, &change.subject, &change.source_id)?;
    if change.baseline.as_ref() != Some(&source.revision) {
        return Err(StorageError::ViewUnavailable);
    }
    let result = super::evaluate(read, &ConfigScope::Project(project.clone()), change)?;
    let evaluation = super::review(vec![result], true).ok_or(StorageError::ViewUnavailable)?;
    Ok((source.binding, evaluation))
}
