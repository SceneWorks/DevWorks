//! Join exactly the native result bytes delivered in a provider context to the Knowledge
//! or convention version selected by the scoped tool dispatcher. Tool output cannot author
//! these history receipts.
use super::{adoption::knowledge, comparison::SubjectRevision};
use crate::{
    fingerprint::{canonical_digest, sha256_hex},
    ports::storage::*,
    protocol::{
        EventId, Id,
        provider::ToolCallKey,
        records::*,
        results::{DomainQueryReply, OperationResult},
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoadedRevision {
    pub category: String,
    pub id: Id,
    pub revision: SubjectRevision,
}
pub fn event_id(session: &Id, call: &str, digest: &str) -> EventId {
    EventId(
        Id::new(
            canonical_digest(&json!(["eval-native-tool-material", session, call, digest]))
                .expect("native tool locator"),
        )
        .expect("digest id"),
    )
}
pub fn record(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    key: &ToolCallKey,
    bytes: &[u8],
) -> Result<(), StorageError> {
    let Some(call) = tx
        .sessions()
        .tool_call(session, &key.attempt_id.0, &key.native_call_id)?
    else {
        return Ok(());
    };
    let Some(operation) = call.capability_id.strip_prefix("devworks-query/") else {
        return Ok(());
    };
    if !operation.starts_with("conventions.")
        && !operation.starts_with("knowledge.")
        && !operation.starts_with("skills.")
    {
        return Ok(());
    }
    let Ok(DomainQueryReply::Result { result, .. }) =
        serde_json::from_slice::<DomainQueryReply>(bytes)
    else {
        return Ok(());
    };
    if operation != result.operation() {
        return Ok(());
    }
    let mut loaded = Vec::new();
    let mut claims: Vec<&KnowledgeClaim> = vec![];
    match &result {
        OperationResult::KnowledgeRead { value }
        | OperationResult::KnowledgeQuery { value }
        | OperationResult::KnowledgeSubgraph { value }
        | OperationResult::KnowledgeEntityBundle { value }
        | OperationResult::KnowledgeEntityGraph { value }
        | OperationResult::KnowledgeClaimBundle { value }
        | OperationResult::KnowledgeExpandFrontier { value } => {
            if value.truncated {
                return Ok(());
            }
            claims.extend(&value.claims.0);
        }
        OperationResult::KnowledgeSearch { value }
        | OperationResult::KnowledgeTaggedLessons { value } => {
            claims.extend(&value.items.0);
        }
        OperationResult::ConventionsRead {
            value: ConventionReadResult::Current(outcome),
        } => {
            let row = match outcome {
                ConventionReadOutcome::Document { view } => &view.convention,
                ConventionReadOutcome::Resource { convention, .. } => convention,
                _ => return Ok(()),
            };
            let Some(actual) = tx.conventions().convention(
                &row.id,
                Some(row.revision.get()),
                &[KnowledgeScope::from(&row.scope)],
            )?
            else {
                return Ok(());
            };
            loaded.push(LoadedRevision {
                category: "eval.convention".into(),
                id: actual.id.clone(),
                revision: knowledge::convention_revision(tx.conventions(), &actual)?,
            });
        }
        OperationResult::SkillsRead { value } => {
            let Some(row) = tx
                .instructions()
                .instruction_revision(&value.id, value.revision.get())?
            else {
                return Ok(());
            };
            if row.content != json!(value.content) {
                return Ok(());
            }
            loaded.push(LoadedRevision {
                category: "eval.skill".into(),
                id: value.id.clone(),
                revision: super::adoption::revision(row.revision, &row.content_digest)?,
            });
        }
        _ => return Ok(()),
    }
    for row in claims {
        if let Some(lesson) = &row.lesson
            && matches!(lesson.rule_state, RuleState::Effective)
        {
            let Some(record) = tx
                .knowledge()
                .knowledge_history_at(&row.id, row.revision.get())?
            else {
                return Ok(());
            };
            loaded.push(LoadedRevision {
                category: "eval.rule".into(),
                id: row.id.clone(),
                revision: SubjectRevision {
                    revision: row.revision.clone(),
                    content: crate::protocol::provider::Digest(knowledge::rule_content(
                        &record.snapshot,
                    )),
                },
            });
        }
    }
    if loaded.len() > 64 {
        return Ok(());
    }
    let id = event_id(session, &key.native_call_id, &sha256_hex(bytes));
    if tx.history().event(&id)?.is_some() {
        return Ok(());
    }
    let owner = tx
        .sessions()
        .session(session)?
        .ok_or(StorageError::ScopeDenied)?;
    let actor = tx.store().host_actor.clone();
    tx.history().append(NewEvent {
        id,
        actor,
        project_id: owner.project_id,
        root_id: owner.root_id,
        operation_id: None,
        aggregate_kind: "eval_tool_source".into(),
        aggregate_id: session.as_str().into(),
        aggregate_revision: call.call_sequence,
        kind: "EvaluationToolMaterialDelivered".into(),
        payload: json!({"sources":loaded,"call":key}),
    })?;
    Ok(())
}
