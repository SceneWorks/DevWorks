//! Host-owned preview of a text replacement in a disposable native trial.
use super::*;
use devworks_core::services::evals::policy::Policy;
use devworks_core::{
    ports::storage::{ConfigScope, KnowledgeScope, ReadSnapshot},
    protocol::{
        provider::ArtifactRef,
        records::{EvalSubjectKind, EvalSubjectRef},
    },
    services::{
        evals::adoption,
        instructions::{
            self,
            adoption::{TrialInstruction, TrialSkillSubject},
        },
        settings::role_instructions,
    },
    settings::catalog::AgentRole,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ActiveBaseline {
    pub subject: EvalSubjectRef,
    pub id: Id,
    pub revision: SubjectRevision,
    pub text: String,
    // Freeze the other effective skills and role, including when only the subject is edited.
    delivery: Option<Digest>,
}

impl ActiveBaseline {
    pub(crate) fn build(subject: EvalSubjectRef, id: Id, revision: SubjectRevision) -> Self {
        Self {
            subject,
            id,
            revision,
            text: String::new(),
            delivery: None,
        }
    }
    pub(crate) fn treatment(
        &self,
        replacement: Option<&str>,
        policy: Policy,
    ) -> Result<SubjectRevision, StorageError> {
        let revision = replacement
            .map(|text| self.candidate(text))
            .transpose()?
            .unwrap_or_else(|| self.revision.clone());
        if policy.unchanged() {
            return Ok(revision);
        }
        if policy.context.version != 1 {
            return Err(StorageError::ScopeDenied);
        }
        let next = self
            .revision
            .revision
            .get()
            .checked_add(1)
            .ok_or_else(|| invalid("revision overflow"))?;
        Ok(SubjectRevision {
            revision: Revision::new(next).map_err(invalid)?,
            content: digest(&(
                "isolated-policy-v1",
                include_str!("../context.rs"),
                include_str!("../../../../devworks-core/src/providers/context_policy.rs"),
                include_str!("../../../../devworks-core/src/providers/context_policy/native.rs"),
                &self.subject,
                &self.id,
                &self.revision,
                &self.delivery,
                revision,
                policy,
            )),
        })
    }
    pub(crate) fn candidate(&self, text: &str) -> Result<SubjectRevision, StorageError> {
        if text.trim().is_empty() || text.len() > 32768 || text == self.text {
            return Err(invalid(
                "optimization requires a bounded replacement distinct from the active text",
            ));
        }
        let next = self
            .revision
            .revision
            .get()
            .checked_add(1)
            .ok_or_else(|| invalid("revision overflow"))?;
        Ok(SubjectRevision {
            revision: Revision::new(next).map_err(invalid)?,
            content: digest(&(
                "isolated-draft-v1",
                &self.subject,
                &self.id,
                &self.revision,
                &self.delivery,
                text,
            )),
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FrozenDraft {
    baseline: Digest,
    replacement: Option<String>,
    #[serde(default, skip_serializing_if = "Policy::unchanged")]
    pub(super) policy: Policy,
}

enum ActiveText {
    Text(String),
    Artifact(ArtifactRef),
    Role(String, Option<i64>),
    Skill,
}

struct Material {
    baseline: ActiveBaseline,
    skills: Option<tools::SandboxSkills>,
    role: Option<String>,
    resources: BTreeMap<String, Vec<u8>>,
}

fn source(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: &ProjectId,
    subject: &EvalSubjectRef,
    id: &Id,
) -> Result<(SubjectRevision, ActiveText), StorageError> {
    if read.stamp().store_id != *ctx.store_id()
        || read.stamp().restore_epoch != ctx.restore_epoch().get()
        || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
        || !read
            .projects()
            .project(project)?
            .is_some_and(|p| p.lifecycle == ACTIVE)
    {
        return Err(StorageError::ScopeDenied);
    }
    match subject.kind {
        EvalSubjectKind::Skill => {
            let skill =
                instructions::adoption::effective_skills_in(read.instructions(), Some(project))?
                    .skills
                    .into_iter()
                    .find(|s| &s.instruction_id == id && s.name == subject.name.0)
                    .ok_or(StorageError::ViewUnavailable)?;
            Ok((
                adoption::revision(skill.revision, &skill.content_digest)?,
                ActiveText::Skill,
            ))
        }
        EvalSubjectKind::Role => {
            let role = AgentRole::parse(&subject.name.0).ok_or(StorageError::ScopeDenied)?;
            let actual = role_instructions(read.configuration(), role, Some(project))
                .map_err(|_| StorageError::ViewUnavailable)?;
            let scope = ConfigScope::from(&actual.source.source_scope);
            if instructions::role_item_id(role, &scope) != *id {
                return Err(StorageError::ScopeDenied);
            }
            let text_hash = sha256_hex(actual.text.as_bytes());
            let mirror = match read
                .instructions()
                .instruction_item(id)?
                .and_then(|i| i.active_revision)
            {
                Some(n) => read
                    .instructions()
                    .instruction_revision(id, n)?
                    .filter(|r| r.content["sha256"].as_str() == Some(text_hash.as_str())),
                None => None,
            };
            let setting_hash =
                devworks_core::fingerprint::canonical_digest(&actual.source.value.value.0)
                    .map_err(|_| StorageError::ViewUnavailable)?;
            let revision = if let Some(event) = read.evals().current_eval_adoption(id, &scope)? {
                let rev: SubjectRevision =
                    serde_json::from_value(event.payload["subject"]["candidate"].clone())
                        .map_err(|_| StorageError::ViewUnavailable)?;
                let matches = if event.payload["evidence"]["owner"] == "settings" {
                    rev.revision.get() <= actual.source.revision.get()
                        && rev.content.as_str() == setting_hash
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
                adoption::revision(mirror.revision, &mirror.content_digest)?
            } else {
                adoption::revision(actual.source.revision.get(), &setting_hash)?
            };
            Ok((
                revision,
                ActiveText::Role(actual.text, mirror.map(|m| m.revision)),
            ))
        }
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
            let identity = adoption::knowledge::convention_revision(read.conventions(), &row)?;
            let artifact =
                serde_json::from_value(row.content_ref.ok_or(StorageError::ViewUnavailable)?)
                    .map_err(|_| StorageError::ViewUnavailable)?;
            Ok((identity, ActiveText::Artifact(artifact)))
        }
        EvalSubjectKind::LessonRule if id.as_str() == subject.name.0 => {
            let row = devworks_core::services::knowledge::rules_for(read, Some(project), None)?
                .into_iter()
                .find(|r| r.id == *id)
                .ok_or(StorageError::ViewUnavailable)?;
            let history = read
                .knowledge()
                .knowledge_history_at(id, row.revision.get())?
                .ok_or(StorageError::ViewUnavailable)?;
            let revision = adoption::revision(
                row.revision.get(),
                &adoption::knowledge::rule_content(&history.snapshot),
            )?;
            Ok((
                revision,
                ActiveText::Text(row.value.ok_or(StorageError::ViewUnavailable)?.0),
            ))
        }
        _ => Err(StorageError::ScopeDenied),
    }
}

impl NativeTrials {
    pub(crate) async fn optimization_baseline(
        &self,
        ctx: &InvocationContext,
        subject: &EvalSubjectRef,
        id: &Id,
    ) -> Result<ActiveBaseline, StorageError> {
        Ok(self.active_material(ctx, subject, id).await?.baseline)
    }

    async fn active_material(
        &self,
        ctx: &InvocationContext,
        subject: &EvalSubjectRef,
        id: &Id,
    ) -> Result<Material, StorageError> {
        let project = project(ctx, self.store.as_ref())?;
        if ctx.root_id().is_some() || ctx.assignment_id().is_some() {
            return Err(StorageError::ScopeDenied);
        }
        let (ctx, subject, id, owner) = (ctx.clone(), subject.clone(), id.clone(), self.clone());
        tokio::task::spawn_blocking(move || {
            let (revision, active) = devworks_core::ports::storage::read_snapshot(
                owner.store.as_ref(),
                &Default::default(),
                |read| source(read, &ctx, &project, &subject, &id),
            )?;
            let mut skills = None;
            let mut role = None;
            let mut delivery = None;
            let mut resources = BTreeMap::new();
            let text = match active {
                ActiveText::Text(text) => text,
                ActiveText::Role(text, mirror) => {
                    if let Some(n) = mirror {
                        let actual = owner
                            .instructions
                            .as_ref()
                            .ok_or(StorageError::ViewUnavailable)?
                            .trial_instruction(&ctx, &id, &id, n)?;
                        if actual.text != text {
                            return Err(StorageError::ViewUnavailable);
                        }
                        delivery = Some(actual.digest);
                        resources = actual
                            .resources
                            .into_iter()
                            .map(|r| (format!("instruction/{}", r.path), r.bytes))
                            .collect();
                    }
                    text
                }
                ActiveText::Artifact(reference) => {
                    let (bytes, _) = owner
                        .artifacts
                        .read_exact(owner.store.as_ref(), &ctx, &reference, 32768)
                        .map_err(|_| StorageError::ViewUnavailable)?;
                    String::from_utf8(bytes).map_err(|_| StorageError::ViewUnavailable)?
                }
                ActiveText::Skill => {
                    let service = owner
                        .instructions
                        .as_ref()
                        .ok_or(StorageError::ViewUnavailable)?;
                    let n = revision.revision.get();
                    let actual = service.trial_instruction(&ctx, &id, &id, n)?;
                    let (scope, change) = service.instruction_trial_change(&ctx, &id, n)?;
                    let TrialInstruction {
                        skill,
                        text: fixed_role,
                        digest: effective,
                        ..
                    } = service.proposal_trial_instruction(&ctx, &scope, &change, true)?;
                    let catalog = skill.ok_or(StorageError::ViewUnavailable)?;
                    if actual.digest != revision.content
                        || effective != revision.content
                        || catalog.subject != TrialSkillSubject::Present(id.clone())
                        || change.baseline.as_ref() != Some(&revision)
                        || change.candidate != revision
                    {
                        return Err(StorageError::ViewUnavailable);
                    }
                    delivery = Some(digest(&(&fixed_role, &catalog.controls, &catalog.stamp)));
                    role = Some(fixed_role);
                    skills = Some(tools::SandboxSkills {
                        catalog,
                        draft: None,
                    });
                    actual.text
                }
            };
            if text.len() > 32768 {
                return Err(invalid("active trial instructions exceed native limit"));
            }
            Ok(Material {
                baseline: ActiveBaseline {
                    id,
                    revision,
                    subject,
                    text,
                    delivery,
                },
                role,
                skills,
                resources,
            })
        })
        .await
        .map_err(|_| invalid("optimization source unavailable"))?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn begin_optimization(
        &self,
        ctx: &InvocationContext,
        mut arm: TrialArm,
        baseline: &ActiveBaseline,
        replacement: Option<&str>,
        policy: Policy,
        case: &FrozenTrial,
        repetitions: u16,
    ) -> Result<(), StorageError> {
        let material = self
            .active_material(ctx, &baseline.subject, &baseline.id)
            .await?;
        let baseline_digest = digest(baseline);
        if baseline_digest != digest(&material.baseline)
            || arm.subject != baseline.id
            || arm.subject_field != SubjectField::Instructions
        {
            return Err(StorageError::ScopeDenied);
        }
        let revision = baseline.treatment(replacement, policy)?;
        if arm.revision != revision.revision {
            return Err(StorageError::ScopeDenied);
        }
        arm.instructions = material
            .role
            .unwrap_or_else(|| replacement.unwrap_or(&baseline.text).into());
        let instruction = InstructionBinding {
            item: baseline.id.clone(),
            content: revision.content,
            subject: baseline.subject.clone(),
            skill: material.skills.as_ref().map(|s| s.catalog.subject.clone()),
            skill_controls: material.skills.map(|s| s.catalog.controls),
            dreaming: None,
            settings: None,
            preparation: None,
            proposal: None,
        };
        let draft = FrozenDraft {
            baseline: baseline_digest,
            policy,
            replacement: replacement.map(ToOwned::to_owned),
        };
        self.begin_bound(
            ctx,
            arm,
            case,
            repetitions,
            Some(OwnerInput::Optimization(Box::new((instruction, draft)))),
        )
        .await
    }

    pub(super) async fn apply_optimization(
        &self,
        ctx: &InvocationContext,
        m: &Manifest,
        draft: &FrozenDraft,
        workspace: &mut Workspace,
    ) -> Result<(), StorageError> {
        let bound = m.instruction.as_ref().ok_or(StorageError::ScopeDenied)?;
        let material = self
            .active_material(ctx, &bound.subject, &m.arm.subject)
            .await?;
        let baseline = &material.baseline;
        let expected = baseline.treatment(draft.replacement.as_deref(), draft.policy)?;
        let instructions = material
            .role
            .as_deref()
            .or(draft.replacement.as_deref())
            .unwrap_or(&baseline.text);
        if digest(baseline) != draft.baseline
            || m.arm.subject_field != SubjectField::Instructions
            || expected.content != bound.content
            || expected.revision != m.arm.revision
            || instructions != m.arm.instructions
            || bound.preparation.is_some()
            || bound.item != baseline.id
            || material.skills.as_ref().map(|s| &s.catalog.controls)
                != bound.skill_controls.as_ref()
            || material.skills.as_ref().map(|s| &s.catalog.subject) != bound.skill.as_ref()
        {
            return Err(StorageError::ScopeDenied);
        }
        Self::apply_workspace(workspace, material, &expected, draft.replacement.as_deref())
    }
    fn apply_workspace(
        workspace: &mut Workspace,
        mut material: Material,
        revision: &SubjectRevision,
        replacement: Option<&str>,
    ) -> Result<(), StorageError> {
        if let (Some(skills), Some(replacement)) = (&mut material.skills, replacement) {
            skills.replace(&material.baseline.id, revision, replacement)?;
        }
        workspace.skills = material.skills.map(Arc::new);
        workspace.instruction_resources = Arc::new(material.resources);
        Ok(())
    }
}

impl NativeTrials {
    /// Replay only the stored candidate's actions. Each control starts from a clean
    /// disposable repository, with the same host tools as ordinary native trials.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn qualify_optimized_example(
        &self,
        ctx: &InvocationContext,
        id: &Id,
        frozen: &FrozenTrial,
        actions: &[Value],
        baseline: &ActiveBaseline,
        revision: &SubjectRevision,
        replacement: Option<&str>,
        policy: Policy,
        receipt: &TrialReceipt,
        build: Option<&build::BuildTrials>,
    ) -> Result<crate::trials::qualification::TaskQualificationRun, StorageError> {
        let mut workspace = self.workspace.clone();
        let build = match (build, &receipt.build, replacement, receipt.subject_field) {
            (Some(host), Some(evidence), None, SubjectField::Build)
                if policy.unchanged()
                    && host.native
                    && evidence.role == BuildArm::Candidate
                    && host.authority.revision(evidence.role)? == *revision
                    && host
                        .authority
                        .proposal()
                        .is_some_and(|(_, p)| Some(p) == receipt.proposal_preparation.as_ref()) =>
            {
                Some((host, evidence))
            }
            (None, None, _, SubjectField::Instructions)
                if replacement.is_some() || !policy.unchanged() =>
            {
                None
            }
            _ => return Err(StorageError::ScopeDenied),
        };
        if build.is_none() {
            let material = self
                .active_material(ctx, &baseline.subject, &baseline.id)
                .await?;
            if digest(&material.baseline) != digest(baseline)
                || material.baseline.treatment(replacement, policy)? != *revision
            {
                return Err(StorageError::ScopeDenied);
            }
            Self::apply_workspace(&mut workspace, material, revision, replacement)?;
        }
        use crate::trials::qualification::*;
        let reference = ScriptedPolicy(|turn: QualificationTurn| {
            actions
                .get(usize::from(turn.turn).saturating_sub(1))
                .cloned()
                .ok_or("incomplete candidate trajectory")
        });
        let noop = ScriptedPolicy(|_| Ok(json!({"answer":"No changes made"})));
        let wrong = ScriptedPolicy(|_| Ok(json!({"answer":"Incorrect control answer"})));
        let cancel = Cancellation::new();
        let open_worker = || async {
            let Some((host, evidence)) = build else {
                return Ok(None);
            };
            self.authorize_build_measurement(
                host,
                &receipt.check_id,
                receipt.measurement_binding.as_ref(),
                frozen,
            )
            .await?;
            host.current(&receipt.project, &receipt.subject, evidence)
                .map_err(invalid)?;
            let opened = host
                .open(
                    self.store.clone(),
                    self.artifacts.clone(),
                    ctx.clone(),
                    evidence,
                    &cancel,
                )
                .await
                .map_err(invalid)?;
            if build_environment(
                &trial_environment(&receipt.configuration.git_version),
                host,
                evidence,
                Some(&opened.environment),
            ) != receipt.settings.environment
            {
                return Err(StorageError::ScopeDenied);
            }
            Ok(Some(opened.worker))
        };
        qualify_with_workspace(
            id,
            frozen,
            (workspace, policy),
            MAX_TURNS,
            QualificationControlArms {
                reference: &reference,
                alternate_valid: None,
                no_op: &noop,
                known_wrong: &wrong,
                extra_contamination_probes: vec![],
            },
            cancel.clone(),
            open_worker,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use devworks_core::protocol::support::BoundedText;

    #[test]
    fn trial_revision_binds_exact_text_subject_active_revision_and_delivery() {
        let source = ActiveBaseline {
            subject: EvalSubjectRef {
                kind: EvalSubjectKind::Role,
                name: BoundedText("worker".into()),
            },
            id: Id::new("worker").unwrap(),
            revision: SubjectRevision {
                revision: Revision::new(1).unwrap(),
                content: digest(&"old"),
            },
            text: "old".into(),
            delivery: None,
        };
        assert!(source.candidate("old").is_err());
        let mut policy = Policy::default();
        assert_eq!(source.treatment(None, policy).unwrap(), source.revision);
        policy.context.deltas = true;
        let delta = source.treatment(None, policy).unwrap();
        assert_ne!(delta, source.revision);
        assert_ne!(delta, source.candidate("new").unwrap());
        policy.context.compaction_timing = true;
        assert_ne!(delta, source.treatment(None, policy).unwrap());
        policy.context.version = 2;
        assert!(source.treatment(None, policy).is_err());
        let selected = source.candidate("new").unwrap();
        assert_eq!(selected, source.candidate("new").unwrap());
        assert_ne!(selected, source.candidate("NEW").unwrap());
        let mut other = source.clone();
        other.id = Id::new("other").unwrap();
        assert_ne!(selected, other.candidate("new").unwrap());
        other = source.clone();
        other.revision.content = digest(&"different active material");
        assert_ne!(selected, other.candidate("new").unwrap());
        other = source;
        other.delivery = Some(digest(&"changed instructions"));
        assert_ne!(selected, other.candidate("new").unwrap());
    }
}
