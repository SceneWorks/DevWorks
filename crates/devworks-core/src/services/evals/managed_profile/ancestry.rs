//! Preserve the native delegation chain without transferring a parent session's conversation.
use super::*;
use crate::protocol::{ActorId, Counter, provider::ArtifactRef, records::CheckpointRecord};

#[derive(Clone, Debug, Serialize)]
pub struct FrozenAncestor {
    pub assignment: AssignmentId,
    pub actor: ActorId,
    pub session: Id,
    pub session_revision: i64,
    pub context_epoch: i64,
    pub authority_revision: i64,
    pub assignment_revision: i64,
    pub generation: i64,
    pub scope: (Option<String>, Option<String>, Option<i64>),
    #[serde(serialize_with = "serialize_role")]
    pub role: AgentRole,
    pub role_instructions: String,
    pub role_revisions: Value,
    pub brief: String,
    pub tasks: Vec<FrozenWork>,
    pub checkpoint: Option<FrozenCheckpoint>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FrozenCheckpoint {
    pub record: CheckpointRecord,
    pub entry: Option<(Id, Id, i64, Digest)>,
    pub artifact_scope_revision: i64,
    pub artifact_reference_revision: i64,
}

pub(super) fn capture(
    s: &mut SourceRead,
    child: &StoredAssignment,
    project: &ProjectId,
    root: &StoredWork,
    checkpoint: Option<Id>,
) -> Result<Vec<FrozenAncestor>, StorageError> {
    let mut result = Vec::new();
    let mut next = child.parent_id.clone();
    let mut requested = checkpoint;
    while let Some(id) = next {
        if id == child.id
            || result
                .iter()
                .any(|line: &FrozenAncestor| line.assignment == id)
        {
            return Err(StorageError::ScopeDenied);
        }
        let a = s.runs().assignment(&id)?.ok_or(StorageError::ScopeDenied)?;
        let data = s
            .runs()
            .agent_assignment_context(&id)?
            .ok_or(StorageError::ScopeDenied)?;
        let session = s
            .sessions()
            .session(&a.session_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let authority = s
            .authority()
            .principal(&session.agent_id)?
            .ok_or(StorageError::ScopeDenied)?;
        let role = AgentRole::parse(data.role_id.as_str()).ok_or(StorageError::ScopeDenied)?;
        let expected = if a.parent_id.is_some() {
            AgentRole::Worker
        } else if root.is_feature() {
            AgentRole::FeatureCoordinator
        } else {
            AgentRole::IssueCoordinator
        };
        if role != expected
            || data.project_id != *project
            || a.root_id != child.root_id
            || a.execution_id != child.execution_id
            || a.state != AssignmentState::Active
            || session.closed()
            || session.root_id.as_ref() != Some(&child.root_id)
            || session.project_id.as_ref() != Some(project)
            || !authority.active
            || authority.role != Some(role)
            || authority.kind != PrincipalKind::Agent
            || authority.project_id.as_ref() != Some(project)
        {
            return Err(StorageError::ScopeDenied);
        }
        let checkpoint = if let Some(needed) = requested {
            let record: CheckpointRecord =
                serde_json::from_value(a.checkpoint.clone().ok_or(StorageError::ScopeDenied)?)
                    .map_err(|_| invalid())?;
            if record.id != needed
                || record.assignment_id != id
                || record.revision.get() > a.revision
                || record.transcript_sequence.get() > session.last_durable_sequence()
            {
                return Err(StorageError::ScopeDenied);
            }
            let seq = record.transcript_sequence.get();
            let entry = if seq == 0 {
                None
            } else {
                let row = s
                    .sessions()
                    .entries(&session.id, seq - 1, 1)?
                    .into_iter()
                    .next()
                    .filter(|r| r.sequence == seq)
                    .ok_or(StorageError::ScopeDenied)?;
                Some((
                    row.entry_id,
                    row.batch_id,
                    row.context_epoch,
                    Digest(crate::fingerprint::canonical_digest(&row.body).map_err(|_| invalid())?),
                ))
            };
            let artifact = s
                .artifacts()
                .artifact(&record.content.artifact_id)?
                .filter(|a| a.state == ArtifactState::Live)
                .ok_or(StorageError::ScopeDenied)?;
            let version = s
                .artifacts()
                .version(&record.content.version_id)?
                .filter(|v| v.live())
                .ok_or(StorageError::ScopeDenied)?;
            if crate::services::artifacts::version_ref(&version) != record.content {
                return Err(StorageError::ScopeDenied);
            }
            Some(FrozenCheckpoint {
                record,
                entry,
                artifact_scope_revision: artifact.scope_revision,
                artifact_reference_revision: artifact.reference_revision,
            })
        } else {
            None
        };
        let mut tasks = Vec::new();
        for id in serde_json::from_value::<Vec<Id>>(data.task_ids).map_err(|_| invalid())? {
            let row = s
                .work()
                .work(&id)?
                .filter(|w| {
                    w.project_id == *project
                        && (w.id == root.id || w.parent_feature_id.as_ref() == Some(&root.id))
                })
                .ok_or(StorageError::ScopeDenied)?;
            tasks.push(work(&row)?);
        }
        result.push(FrozenAncestor {
            assignment: id,
            actor: session.agent_id,
            session: session.id,
            session_revision: session.revision,
            context_epoch: session.context_epoch,
            authority_revision: authority.revision,
            assignment_revision: a.revision,
            generation: a.generation,
            scope: (a.scope_key, a.scope_digest, a.plan_revision),
            role,
            role_instructions: data.role_instructions,
            role_revisions: data.role_revisions,
            brief: data.brief,
            tasks,
            checkpoint,
        });
        next = a.parent_id;
        requested = data.source_checkpoint_id;
    }
    if requested.is_some() {
        return Err(StorageError::ScopeDenied);
    }
    result.reverse();
    Ok(result)
}

pub(super) fn checkpoint(
    tx: &mut dyn WriteTransaction,
    parent: &InvocationContext,
    source: &FrozenCheckpoint,
) -> Result<Id, StorageError> {
    // The retained checkpoint keeps its original entry identity in the sealed source. The
    // projected checkpoint belongs to the child's actual agent and its own transcript position.
    let row = tx
        .runs()
        .assignment(parent.assignment_id().ok_or(StorageError::ScopeDenied)?)?
        .ok_or(StorageError::ScopeDenied)?;
    let session = tx
        .sessions()
        .session(&row.session_id)?
        .ok_or(StorageError::ScopeDenied)?;
    let content: ArtifactRef = source.record.content.clone();
    Ok(agents::checkpoint_assignment(
        tx,
        parent,
        &crate::operations::agents::CheckpointInput {
            assignment_id: row.id,
            expected_revision: Revision::new(row.revision).map_err(|_| invalid())?,
            transcript_sequence: Counter::new(session.last_durable_sequence())
                .map_err(|_| invalid())?,
            content,
        },
    )
    .map_err(mapped)?
    .id)
}
