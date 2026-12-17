//! Evaluate active suite protection at this call's historical subject and repository scope.
use super::*;
use crate::services::instructions::{role_item_id, skill_name_key, suite};
use crate::settings::catalog::AgentRole;

pub(super) struct ProtectedSuite {
    pub(super) scope: ConfigScope,
    checks: Grading,
    subjects: Vec<EvalSubjectRef>,
}

pub(super) fn suites(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    repositories: &[Id],
) -> Result<Vec<ProtectedSuite>, StorageError> {
    let mut scopes = vec![ConfigScope::Project(project.clone())];
    scopes.extend(repositories.iter().map(|repo| ConfigScope::Repository {
        project: project.clone(),
        repository: repo.clone(),
    }));
    let mut seen = HashSet::new();
    let mut out = vec![];
    for scope in scopes {
        for (item, revision) in super::super::adoption::active_suites(
            &mut super::super::adoption::Reader::Snapshot(read),
            &scope,
            None,
        )? {
            if !seen.insert(item.id) {
                continue;
            }
            let parsed = suite::parsed_of(&revision)?;
            let mut checks = Grading::default();
            checks.add_checks(&parsed.checks);
            if !checks.required.is_empty() {
                out.push(ProtectedSuite {
                    scope: item.scope,
                    checks,
                    subjects: parsed.measures,
                });
            }
        }
    }
    Ok(out)
}

impl ProtectedSuite {
    pub(super) fn protects(
        &self,
        read: &dyn ReadSnapshot,
        project: &ProjectId,
        capability: &str,
        revision: &EvalRevisionContext,
    ) -> Result<bool, StorageError> {
        if !self.checks.protects(capability) {
            return Ok(false);
        }
        let EvalRevisionContext::Exact { sources, .. } = revision else {
            return Ok(true);
        };
        if self.subjects.is_empty() {
            return Ok(true);
        }
        for subject in &self.subjects {
            if could_apply(read, project, subject, &sources.0, &self.scope)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn could_apply(
    read: &dyn ReadSnapshot,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    sources: &[EvalRevisionSource],
    scope: &ConfigScope,
) -> Result<bool, StorageError> {
    use EvalSubjectKind::*;
    let name = subject.name.0.as_str();
    let scopes = [
        ConfigScope::Workspace,
        ConfigScope::Project(project.clone()),
        scope.clone(),
    ];
    let category = match subject.kind {
        Skill => "eval.skill",
        Role => "eval.role",
        Convention => "eval.convention",
        LessonRule => "eval.rule",
        Routing => "eval.routing",
        // A build or package may be named differently from its installed source.
        Build | PackageContribution => return Ok(true),
    };
    for source in sources.iter().filter(|s| {
        s.kind.0 == category
            || (s.kind.0 == "eval.override" && matches!(subject.kind, Skill | Role))
    }) {
        if source.source_id.as_str() == format!("none-{}", source.kind.0.replace('.', "-")) {
            continue;
        }
        let applies = match subject.kind {
            Skill => read
                .instructions()
                .instruction_item(&source.source_id)?
                .is_none_or(|item| skill_name_key(&item.name) == skill_name_key(name)),
            Role => AgentRole::parse(name).is_none_or(|role| {
                scopes
                    .iter()
                    .any(|scope| role_item_id(role, scope) == source.source_id)
            }),
            Convention => read
                .conventions()
                .convention(
                    &source.source_id,
                    Some(source.revision.get()),
                    &[
                        KnowledgeScope::Workspace,
                        KnowledgeScope::Project(project.clone()),
                    ],
                )?
                .is_none_or(|r| r.slug == name),
            LessonRule => source.source_id.as_str() == name,
            Routing => scopes.iter().any(|s| {
                crate::fingerprint::canonical_digest_or_text(&json!([s.key(), name]))
                    == source.source_id.as_str()
            }),
            Build | PackageContribution => true,
        };
        if applies {
            return Ok(true);
        }
    }
    Ok(false)
}
