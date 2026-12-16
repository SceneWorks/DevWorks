//! Scoped views of approved replacement text. The installed item and its resources
//! remain the authority for precedence, revisions, visibility, and artifact access.
use super::{EffectiveSkill, EffectiveSkills, effective_skills_in};
use crate::{
    authority::reach::{Reach, reach},
    context::{InvocationContext, PrincipalKind},
    fingerprint::{canonical_digest, sha256_hex},
    ports::storage::{ReadSnapshot, StorageError, WriteTransaction},
    protocol::{
        Counter, Id, ProjectId,
        provider::{ArtifactRef, Digest},
        records::InstructionRecord,
    },
    services::{
        evals::{
            adoption::Reader,
            applicability::{self, Treatment},
            trial::SubjectRevision,
        },
        settings::role_instructions,
    },
    settings::catalog::AgentRole,
};
use serde_json::json;

pub(crate) const VERSION_PREFIX: &str = "skopt-";

pub(crate) fn binding(
    read: &mut Reader<'_>,
    project: &ProjectId,
    skill: &EffectiveSkill,
    catalog: &str,
) -> Result<Option<Digest>, StorageError> {
    let Some(item) = read
        .instructions()
        .instruction_item(&skill.instruction_id)?
    else {
        return Ok(None);
    };
    // A real saved or pending revision always owns its number.
    if item.confined_project.is_some()
        || item.active_revision != Some(skill.revision)
        || item.latest_revision != skill.revision
        || item
            .observed_digest
            .as_ref()
            .is_some_and(|v| v != &skill.content_digest)
    {
        return Ok(None);
    }
    let role = role_instructions(read.config(), AgentRole::Worker, Some(project))
        .map_err(super::adoption::trial_error)?;
    let digest = canonical_digest(&json!([
        "scoped-skill-v1",
        project,
        skill,
        catalog,
        item.version,
        role.source.source_scope,
        role.source.revision,
        role.text
    ]))
    .map_err(|_| StorageError::ViewUnavailable)?;
    Ok(Some(
        digest
            .try_into()
            .map_err(|_| StorageError::ViewUnavailable)?,
    ))
}

pub fn skill_binding_in(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    id: &Id,
) -> Result<Option<Digest>, StorageError> {
    let catalog = effective_skills_in(tx.instructions(), Some(project))?;
    let Some(skill) = catalog.skills.iter().find(|s| &s.instruction_id == id) else {
        return Ok(None);
    };
    binding(&mut Reader::Write(tx), project, skill, &catalog.digest)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillWitness {
    pub(crate) source: Id,
    version: Id,
    decision: applicability::DecisionContext,
    connection: Id,
    // Only populated for requests that reopen an assigned artifact read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read_access: Option<(i64, i64, i64)>,
}

pub(crate) struct Replacement {
    witness: SkillWitness,
    pub id: Id,
    pub baseline: ArtifactRef,
    pub baseline_revision: i64,
    pub reference: ArtifactRef,
    pub revision: SubjectRevision,
    pub text: String,
}

impl Replacement {
    fn new(
        skill: &EffectiveSkill,
        candidate: SubjectRevision,
        text: String,
        run: &Id,
        sequence: usize,
        current: &applicability::NativeDecision,
    ) -> Result<Option<Self>, StorageError> {
        if skill.revision.checked_add(1) != Some(candidate.revision.get())
            || text.trim().is_empty()
            || text.len() > 32768
        {
            return Ok(None);
        }
        let baseline: ArtifactRef = serde_json::from_value(skill.content.clone())
            .map_err(|_| StorageError::ViewUnavailable)?;
        let sha = sha256_hex(text.as_bytes());
        let identity = canonical_digest(&json!([
            run,
            sequence,
            skill.instruction_id,
            candidate,
            baseline,
            sha
        ]))
        .map_err(|_| StorageError::ViewUnavailable)?;
        let reference = ArtifactRef {
            artifact_id: baseline.artifact_id.clone(),
            version_id: Id::new(format!("{VERSION_PREFIX}{identity}"))
                .map_err(|_| StorageError::ViewUnavailable)?,
            byte_length: Counter::new(text.len() as i64)
                .map_err(|_| StorageError::ViewUnavailable)?,
            sha256: sha.try_into().map_err(|_| StorageError::ViewUnavailable)?,
            media_type: baseline.media_type.clone(),
        };
        Ok(Some(Self {
            witness: SkillWitness {
                source: skill.instruction_id.clone(),
                version: reference.version_id.clone(),
                decision: current.context.clone(),
                connection: current.connection.clone(),
                read_access: None,
            },
            id: skill.instruction_id.clone(),
            baseline,
            baseline_revision: skill.revision,
            reference,
            revision: candidate,
            text,
        }))
    }

    pub(super) fn applies(&self, id: &Id, requested: Option<i64>) -> bool {
        &self.id == id && requested.is_none_or(|n| n == self.revision.revision.get())
    }

    pub(super) fn project_record(&self, record: &mut InstructionRecord) {
        record.content = self.reference.clone();
        record.revision = self.revision.revision.clone();
        if let Some(label) = record
            .applicability
            .0
            .iter_mut()
            .find(|l| l.0.starts_with("digest:"))
        {
            label.0 = format!("digest:{}", self.revision.content.as_str());
        }
        // Authorship and staged decisions on the installed revision describe different bytes.
        record.author = None;
        record.session_id = None;
        record.rationale = None;
        record.approval_outcome = None;
    }
}

fn selected(
    read: &mut Reader<'_>,
    ctx: &InvocationContext,
    set: &EffectiveSkills,
) -> Result<Option<Replacement>, StorageError> {
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    if ctx.principal_kind() != PrincipalKind::Agent || ctx.assignment_id().is_none() {
        return Ok(None);
    }
    let mut approved = Vec::new();
    for skill in &set.skills {
        if applicability::has_decisions(read.evals(), project, &skill.instruction_id)? {
            approved.push(skill)
        }
    }
    if approved.is_empty() {
        return Ok(None);
    }
    let permission = match read {
        Reader::Snapshot(s) => reach(s.authority(), ctx)?,
        Reader::Write(tx) => reach(tx.authority(), ctx)?,
    };
    match permission {
        Some(Reach::Workspace) => (),
        Some(Reach::Project(p)) if &p == project => (),
        _ => return Ok(None),
    }
    let Some(current) = applicability::decision(read, ctx, None)? else {
        return Ok(None);
    };
    let mut selected = None;
    for skill in approved {
        let Some(baseline) = binding(read, project, skill, &set.digest)? else {
            continue;
        };
        let Some((sequence, revision)) = applicability::matching(
            read,
            &skill.instruction_id,
            Some(&current.context),
            &current.connection,
            &baseline,
            false,
        )?
        else {
            continue;
        };
        if let (Treatment::Text(text), Some(candidate)) = (revision.treatment, revision.candidate)
            && let Some(value) =
                Replacement::new(skill, candidate, text, &revision.run, sequence, &current)?
        {
            // Single-subject experiments kept every other skill fixed.
            if selected.is_some() {
                return Ok(None);
            }
            selected = Some(value);
        }
    }
    Ok(selected)
}

pub(crate) fn replacement(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
) -> Result<Option<Replacement>, StorageError> {
    if ctx.principal_kind() != PrincipalKind::Agent || ctx.assignment_id().is_none() {
        return Ok(None);
    }
    let catalog = effective_skills_in(read.instructions(), ctx.project_id())?;
    selected(&mut Reader::Snapshot(read), ctx, &catalog)
}

pub(super) fn replacement_for(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    id: &Id,
) -> Result<Option<Replacement>, StorageError> {
    if ctx.principal_kind() != PrincipalKind::Agent || ctx.assignment_id().is_none() {
        return Ok(None);
    }
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    if !applicability::has_decisions(read.evals(), project, id)? {
        return Ok(None);
    }
    Ok(replacement(read, ctx)?.filter(|change| &change.id == id))
}

pub fn effective_for(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    project: Option<&ProjectId>,
) -> Result<EffectiveSkills, StorageError> {
    let mut set = effective_skills_in(read.instructions(), project)?;
    if project == ctx.project_id()
        && let Some(change) = selected(&mut Reader::Snapshot(read), ctx, &set)?
    {
        project_set(&mut set, &change);
    }
    Ok(set)
}

fn project_set(set: &mut EffectiveSkills, change: &Replacement) {
    if let Some(skill) = set
        .skills
        .iter_mut()
        .find(|s| s.instruction_id == change.id)
    {
        skill.content = json!(change.reference);
        skill.content_digest = change.revision.content.as_str().to_owned();
        skill.revision = change.revision.revision.get();
        set.digest = super::adoption::set_digest(&set.skills, &set.conflicts);
    }
}

/// Substitute only the native catalog block on the per-request material.
pub fn apply_scoped_skills(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    phase: &str,
    route: &crate::protocol::provider::NativeBinding,
    material: &mut crate::providers::context::ProviderContext,
) -> Result<Vec<crate::ports::AuthorityFence>, StorageError> {
    let Some(stamp) = material.skill_stamp.as_ref() else {
        return Ok(vec![]);
    };
    let mut set = effective_skills_in(read.instructions(), ctx.project_id())?;
    if set.stamp().as_ref() != Some(stamp) {
        return Ok(vec![]);
    }
    let Some(mut change) = selected(&mut Reader::Snapshot(read), ctx, &set)? else {
        return Ok(vec![]);
    };
    if change.witness.decision.model != route.model_id
        || change.witness.connection != route.connection_id
        || change.witness.decision.phase.as_str() != phase
    {
        return Ok(vec![]);
    }
    project_set(&mut set, &change);
    let mut fences = Vec::new();
    let mut authorized = None;
    for part in material
        .messages
        .iter_mut()
        .flat_map(|m| &mut m.content)
        .filter_map(|block| match block {
            crate::providers::context::ContentBlock::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
    {
        if let crate::providers::context::ResultBlock::Text { text } = part
            && text.contains(UNAVAILABLE)
        {
            let allowed = match authorized {
                Some(v) => v,
                None => {
                    let access = body_access(read, ctx, &change.baseline)?;
                    let allowed = access.is_some();
                    if let Some((stamp, authorization)) = access {
                        change.witness.read_access = Some(stamp);
                        fences.extend_from_slice(authorization.fences());
                    }
                    authorized = Some(allowed);
                    allowed
                }
            };
            if allowed {
                change.restore_read(text)?;
            }
        }
    }
    let replacement = set.stamp().ok_or(StorageError::ViewUnavailable)?;
    let repository_blocks: usize = material
        .instruction_stamps
        .iter()
        .map(|s| s.sources.len())
        .sum();
    let i = material
        .instructions
        .len()
        .checked_sub(repository_blocks + 1)
        .ok_or(StorageError::ScopeDenied)?;
    if material.instructions[i].text != stamp.text_block().text {
        return Err(StorageError::ScopeDenied);
    }
    material.instructions[i].text = replacement.text_block().text;
    material.skill_stamp = Some(replacement);
    fences.push(crate::ports::AuthorityFence::ScopedSkill {
        witness: Box::new(change.witness),
    });
    Ok(fences)
}

/// Recover the physical source only for the approved page whose body access was
/// witnessed when the host restored this request's frame. The send gate checks the
/// same witness and its authorization fences in the dispatch transaction.
pub(crate) fn witnessed_body(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    expected: &SkillWitness,
) -> Result<Option<(ArtifactRef, ArtifactRef)>, StorageError> {
    if expected.read_access.is_none() {
        return Ok(None);
    }
    let Some(mut change) = replacement(read, ctx)? else {
        return Ok(None);
    };
    change.witness.read_access = body_access(read, ctx, &change.baseline)?.map(|(stamp, _)| stamp);
    Ok((change.witness == *expected).then_some((change.reference, change.baseline)))
}

pub(crate) fn skill_still_current(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    expected: &SkillWitness,
) -> Result<bool, StorageError> {
    let set = effective_skills_in(tx.instructions(), ctx.project_id())?;
    let Some(mut c) = selected(&mut Reader::Write(tx), ctx, &set)? else {
        return Ok(false);
    };
    if expected.read_access.is_some() {
        let viewer = crate::services::artifacts::Viewer::resolve(tx.authority(), ctx)?;
        c.witness.read_access = access_stamp(tx.artifacts(), &viewer, &c.baseline)?;
    }
    Ok(c.witness == *expected)
}

/// Bind bytes returned by the native skill query to the exact approved candidate.
pub(crate) fn recorded_revision_in(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    record: &InstructionRecord,
) -> Result<Option<SubjectRevision>, StorageError> {
    let set = effective_skills_in(tx.instructions(), ctx.project_id())?;
    Ok(selected(&mut Reader::Write(tx), ctx, &set)?
        .filter(|c| {
            c.id == record.id
                && c.revision.revision == record.revision
                && c.reference == record.content
        })
        .map(|c| c.revision))
}

const UNAVAILABLE: &str =
    "Skill text is unavailable in the current scope. Recorded reply SHA-256: ";

/// Save a historical tool result in the logical head without copying the scoped body.
/// The native result artifact remains immutable. An eligible request restores exactly
/// the recorded range and verifies its hash, including the original result envelope.
pub fn history_text(text: String) -> Result<String, StorageError> {
    if !text.contains(VERSION_PREFIX) {
        return Ok(text);
    }
    let Some(mut reply) = scoped_body_reply(&text) else {
        return Ok(text);
    };
    let hash = sha256_hex(text.as_bytes());
    let Some((_, _, _, body)) = body_fields(&mut reply) else {
        return Ok(text);
    };
    body.0 = format!("{UNAVAILABLE}{hash}");
    serde_json::to_string(&reply).map_err(|_| StorageError::ViewUnavailable)
}

type ReadReply = crate::protocol::results::DomainQueryReply;
fn body_fields(
    reply: &mut ReadReply,
) -> Option<(
    &ArtifactRef,
    usize,
    usize,
    &mut crate::protocol::support::Content,
)> {
    use crate::protocol::{records::ArtifactReadContent, results::OperationResult};
    let ReadReply::Result {
        result:
            OperationResult::ArtifactsRead {
                value:
                    ArtifactReadContent::Text {
                        artifact,
                        first_byte,
                        next_byte,
                        content,
                        ..
                    },
            },
        ..
    } = reply
    else {
        return None;
    };
    artifact
        .version_id
        .as_str()
        .starts_with(VERSION_PREFIX)
        .then_some((
            artifact,
            usize::try_from(first_byte.get()).ok()?,
            usize::try_from(next_byte.get()).ok()?,
            content,
        ))
}
fn scoped_body_reply(text: &str) -> Option<ReadReply> {
    let mut reply = serde_json::from_str(text).ok()?;
    body_fields(&mut reply)?;
    Some(reply)
}
impl Replacement {
    fn restore_read(&self, text: &mut String) -> Result<(), StorageError> {
        if !text.contains(UNAVAILABLE) {
            return Ok(());
        }
        let Some(mut reply) = scoped_body_reply(text) else {
            return Ok(());
        };
        let Some((artifact, first, next, content)) = body_fields(&mut reply) else {
            return Ok(());
        };
        if artifact != &self.reference {
            return Ok(());
        }
        let Some(hash) = content.0.strip_prefix(UNAVAILABLE).map(str::to_owned) else {
            return Ok(());
        };
        let Some(bytes) = self.text.get(first..next) else {
            return Ok(());
        };
        content.0 = bytes.into();
        let exact = serde_json::to_string(&reply).map_err(|_| StorageError::ViewUnavailable)?;
        if sha256_hex(exact.as_bytes()) == hash {
            *text = exact;
        }
        Ok(())
    }
}

type AccessStamp = (i64, i64, i64);

fn access_stamp(
    read: &dyn crate::ports::storage::ArtifactRead,
    viewer: &crate::services::artifacts::Viewer<'_>,
    reference: &ArtifactRef,
) -> Result<Option<AccessStamp>, StorageError> {
    use crate::services::artifacts::{version_ref, visible};
    let Some(artifact) = read.artifact(&reference.artifact_id)? else {
        return Ok(None);
    };
    if artifact.state != crate::ports::storage::ArtifactState::Live
        || !visible(read, viewer, &artifact)?
        || !read
            .version(&reference.version_id)?
            .is_some_and(|v| v.live() && version_ref(&v) == *reference)
    {
        return Ok(None);
    }
    Ok(Some((
        artifact.revision,
        artifact.scope_revision,
        artifact.reference_revision,
    )))
}

/// Reopen the original assigned artifact under its normal read permission. A
/// historical result confers no fresh one-shot grant at generation time.
fn body_access(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    source: &ArtifactRef,
) -> Result<Option<(AccessStamp, crate::ports::Authorization)>, StorageError> {
    use crate::{
        operations::{OperationInput, artifacts::Input},
        protocol::{
            Protocol, QueryId,
            data::{ArtifactQuery, ArtifactQueryRequest},
        },
        registry::{Mode, SchemaRevision},
    };
    let viewer = crate::services::artifacts::Viewer::resolve(read.authority(), ctx)?;
    let Some(stamp) = access_stamp(read.artifacts(), &viewer, source)? else {
        return Ok(None);
    };
    let descriptor =
        crate::registry::find("artifacts.read").ok_or(StorageError::ViewUnavailable)?;
    let mode = Mode::Query;
    let binding = descriptor
        .binding(mode)
        .ok_or(StorageError::ViewUnavailable)?;
    let input = OperationInput::Artifacts(Input::Read(ArtifactQueryRequest {
        protocol: Protocol::Draft1,
        query_id: QueryId(ctx.invocation_id().clone()),
        query: ArtifactQuery::Read {
            artifact_id: source.artifact_id.clone(),
            version_id: source.version_id.clone(),
        },
        cursor: None,
        limit: 1,
    }));
    let body = input.body().map_err(|_| StorageError::ViewUnavailable)?;
    let fingerprint = crate::fingerprint::compute(descriptor, mode, SchemaRevision(1), &body)
        .map_err(|_| StorageError::ViewUnavailable)?;
    let request = crate::ports::AuthorityRequest {
        descriptor,
        binding,
        input: &input,
        fingerprint: &fingerprint,
        effect: binding.effect,
        action: None,
    };
    Ok(
        crate::authority::service::decide_in(read, ctx, &request, read.stamp().now_ms, &[])
            .ok()
            .filter(|a| {
                !a.is_replay_only() && a.grants().is_empty() && a.authority_grants().is_empty()
            })
            .map(|a| (stamp, a)),
    )
}
