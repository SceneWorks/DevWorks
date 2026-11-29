//! What running agents adopt at their next safe step: the effective skill set with exact
//! revisions and digests. Only active (approved) revisions are ever part of it, so a pending or
//! rejected proposal can never appear here; a change of the set's digest is the adoption
//! boundary that a session records (SKILL-03, SKILL-05).
use super::queries::{Standing, skill_items_in};
use super::{HARNESS_ROOT_ID, SHARED_ROOT_ID};
use crate::fingerprint::sha256_hex;
use crate::ports::storage::{InstructionOrigin, InstructionRead, StorageError};
use crate::protocol::{Id, ProjectId};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveSkill {
    pub instruction_id: Id,
    pub name: String,
    pub root_id: &'static str,
    pub source_path: Option<String>,
    pub revision: i64,
    pub content_digest: String,
    /// The instruction text artifact (`ArtifactRef`).
    pub content: Value,
    /// `[{path, artifact, sha256, byteCount, script}]` resolved relative to the skill directory.
    pub resources: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffectiveSkills {
    /// SHA-256 over the ordered `(name, instruction, revision, digest)` tuples and conflicts.
    pub digest: String,
    pub skills: Vec<EffectiveSkill>,
    /// Material same-precedence conflicts, visible for reconciliation: each entry lists the
    /// conflicting instruction items; none of them is in effect.
    pub conflicts: Vec<SkillConflict>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillConflict {
    /// The case-folded name the items share.
    pub name: String,
    pub instruction_ids: Vec<Id>,
}
impl EffectiveSkills {
    /// The stamp a provider context binds; `None` when there is nothing to bind.
    pub fn stamp(&self) -> Option<crate::providers::instructions::SkillStamp> {
        if self.skills.is_empty() && self.conflicts.is_empty() {
            return None;
        }
        Some(crate::providers::instructions::SkillStamp {
            digest: self.digest.clone(),
            skills: self
                .skills
                .iter()
                .map(|s| crate::providers::instructions::SkillStampEntry {
                    name: s.name.clone(),
                    instruction_id: s.instruction_id.clone(),
                    root_id: s.root_id.to_owned(),
                    revision: s.revision,
                    content_digest: s.content_digest.clone(),
                })
                .collect(),
            conflicts: self.conflicts.iter().map(|c| c.name.clone()).collect(),
        })
    }
    /// Names whose effective revision differs from `adopted` (added, changed or removed).
    pub fn transitions(&self, adopted: &EffectiveSkills) -> Vec<String> {
        let mut changed: Vec<String> = Vec::new();
        for s in &self.skills {
            match adopted.skills.iter().find(|a| a.name == s.name) {
                Some(a) if a.instruction_id == s.instruction_id && a.revision == s.revision => {}
                _ => changed.push(s.name.clone()),
            }
        }
        for a in &adopted.skills {
            if !self.skills.iter().any(|s| s.name == a.name) {
                changed.push(a.name.clone());
            }
        }
        changed.sort();
        changed.dedup();
        changed
    }
}

/// The current effective workspace skill set, one per name, harness overrides first.
pub fn effective_skills(read: &dyn InstructionRead) -> Result<EffectiveSkills, StorageError> {
    effective_skills_in(read, None)
}

/// The skill set an agent working in `project` adopts (`None`: no project): the workspace's
/// skills plus that project's own, a project's skill overriding a workspace skill of the same
/// name. Another project's skills are never part of it.
pub fn effective_skills_in(
    read: &dyn InstructionRead,
    project: Option<&ProjectId>,
) -> Result<EffectiveSkills, StorageError> {
    let mut skills = Vec::new();
    let mut conflicts: Vec<SkillConflict> = Vec::new();
    for (item, standing) in skill_items_in(read, project)? {
        if standing == Standing::Conflict {
            let name = item.name.to_lowercase();
            match conflicts.iter_mut().find(|c| c.name == name) {
                Some(c) => c.instruction_ids.push(item.id.clone()),
                None => conflicts.push(SkillConflict {
                    name,
                    instruction_ids: vec![item.id.clone()],
                }),
            }
            continue;
        }
        if standing != Standing::Effective {
            continue;
        }
        let Some(active) = item.active_revision else {
            continue;
        };
        let Some(revision) = read.instruction_revision(&item.id, active)? else {
            continue;
        };
        skills.push(EffectiveSkill {
            instruction_id: item.id.clone(),
            name: item.name.clone(),
            root_id: if item.origin == InstructionOrigin::Shared {
                SHARED_ROOT_ID
            } else {
                HARNESS_ROOT_ID
            },
            source_path: item.source_path.clone(),
            revision: revision.revision,
            content_digest: revision.content_digest,
            content: revision.content,
            resources: revision.resources,
        });
    }
    let digest = sha256_hex(
        serde_json::to_string(
            &skills
                .iter()
                .map(|s| {
                    (
                        &s.name,
                        s.instruction_id.as_str(),
                        s.revision,
                        &s.content_digest,
                    )
                })
                .collect::<Vec<_>>(),
        )
        .expect("digest input")
        .chain_conflicts(&conflicts)
        .as_bytes(),
    );
    Ok(EffectiveSkills {
        digest,
        skills,
        conflicts,
    })
}

trait ChainConflicts {
    fn chain_conflicts(self, conflicts: &[SkillConflict]) -> String;
}
impl ChainConflicts for String {
    fn chain_conflicts(mut self, conflicts: &[SkillConflict]) -> String {
        if !conflicts.is_empty() {
            self.push_str(&serde_json::to_string(conflicts).expect("conflicts"));
        }
        self
    }
}

/// The exact revision material available to an isolated instruction trial.
pub struct TrialInstruction {
    pub subject: crate::protocol::records::EvalSubjectRef,
    pub text: String,
    pub resources: Vec<crate::ports::skill_files::SkillFile>,
    pub digest: crate::protocol::provider::Digest,
}
impl super::InstructionService {
    /// Resolve the prompt and every resource through the instruction owner's managed
    /// artifacts. A same-name override may compare against its current effective baseline.
    pub fn trial_instruction(
        &self,
        ctx: &crate::context::InvocationContext,
        logical: &Id,
        actual: &Id,
        revision: i64,
    ) -> Result<TrialInstruction, StorageError> {
        use crate::ports::storage::{InstructionKind, read_snapshot};
        let (item, revision) = read_snapshot(&*self.store, &Default::default(), |s| {
            if ctx.principal_kind() != crate::context::PrincipalKind::Human
                || s.stamp().store_id != *ctx.store_id()
                || s.stamp().restore_epoch != ctx.restore_epoch().get()
                || s.actors().actor_kind(ctx.principal())?
                    != Some(crate::context::PrincipalKind::Human)
            {
                return Err(StorageError::ScopeDenied);
            }
            let load = |id: &Id| {
                s.instructions()
                    .instruction_item(id)?
                    .filter(|i| super::item_visible(ctx, i))
                    .ok_or(StorageError::ScopeDenied)
            };
            let item = load(actual)?;
            if item.kind == InstructionKind::Suite {
                return Err(StorageError::ScopeDenied);
            }
            if logical != actual {
                let target = load(logical)?;
                if item.kind != InstructionKind::Skill
                    || target.kind != item.kind
                    || !target.name.eq_ignore_ascii_case(&item.name)
                    || !effective_skills_in(s.instructions(), target.scope.project_id())?
                        .skills
                        .iter()
                        .any(|r| &r.instruction_id == actual && r.revision == revision)
                {
                    return Err(StorageError::ScopeDenied);
                }
            }
            let revision = s
                .instructions()
                .instruction_revision(actual, revision)?
                .filter(|r| super::revision_visible(ctx, r))
                .ok_or(StorageError::ScopeDenied)?;
            Ok((item, revision))
        })?;
        let mut files = self.revision_files(item.kind, &revision)?.into_iter();
        let first = files.next().ok_or(StorageError::ViewUnavailable)?;
        let resources = files.collect::<Vec<_>>();
        let hashes = resources
            .iter()
            .map(|r| {
                (
                    r.path.clone(),
                    crate::fingerprint::sha256_hex(&r.bytes),
                    r.executable,
                )
            })
            .collect::<Vec<_>>();
        let digest =
            super::scan::revision_digest(&crate::fingerprint::sha256_hex(&first.bytes), &hashes);
        if digest != revision.content_digest {
            return Err(StorageError::ViewUnavailable);
        }
        let kind = match item.kind {
            InstructionKind::Skill => crate::protocol::records::EvalSubjectKind::Skill,
            InstructionKind::Role => crate::protocol::records::EvalSubjectKind::Role,
            InstructionKind::Suite => return Err(StorageError::ScopeDenied),
        };
        Ok(TrialInstruction {
            subject: crate::protocol::records::EvalSubjectRef {
                kind,
                name: crate::protocol::support::BoundedText(item.name),
            },
            text: String::from_utf8(first.bytes).map_err(|_| StorageError::ViewUnavailable)?,
            resources,
            digest: digest
                .try_into()
                .map_err(|_| StorageError::ViewUnavailable)?,
        })
    }
}
