//! Join exactly the native result bytes delivered in a provider context to the Knowledge
//! or convention version selected by the scoped tool dispatcher. Tool output cannot author
//! these history receipts.
use super::{adoption::knowledge, comparison::SubjectRevision};
use crate::providers::recording::call_binding;
use crate::{
    fingerprint::{canonical_digest, sha256_hex},
    ports::storage::*,
    protocol::{
        EventId, Id,
        provider::{ToolCallKey, ToolOutcome},
        records::*,
        results::{DomainCommandReply, DomainDecision, DomainQueryReply, OperationResult},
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
    outcome: &ToolOutcome,
    bytes: Option<&[u8]>,
) -> Result<(), StorageError> {
    record_for(tx, None, session, key, outcome, bytes)
}

pub fn record_for(
    tx: &mut dyn WriteTransaction,
    ctx: Option<&crate::context::InvocationContext>,
    session: &Id,
    key: &ToolCallKey,
    outcome: &ToolOutcome,
    bytes: Option<&[u8]>,
) -> Result<(), StorageError> {
    let Some(call) = tx
        .sessions()
        .tool_call(session, &key.attempt_id.0, &key.native_call_id)?
    else {
        return Ok(());
    };
    use crate::registry::{self, Mode};
    let (operation, mode) = if let Some(op) = call.capability_id.strip_prefix("devworks-query/") {
        (op, Mode::Query)
    } else if let Some(op) = call.capability_id.strip_prefix("devworks-command/") {
        (op, Mode::Command)
    } else {
        return Ok(());
    };
    let Some(desc) = registry::find(operation).filter(|d| d.modes.iter().any(|b| b.mode == mode))
    else {
        return Ok(());
    };
    let terminal;
    let (result, bytes) = match (mode, outcome, bytes) {
        (Mode::Query, ToolOutcome::Completed { .. }, Some(bytes)) => {
            let Ok(DomainQueryReply::Result { result, .. }) = serde_json::from_slice(bytes) else {
                return Ok(());
            };
            (Some(result), bytes)
        }
        (
            Mode::Command,
            ToolOutcome::Completed { .. } | ToolOutcome::OperationAccepted { .. },
            Some(bytes),
        ) => {
            let Ok(DomainCommandReply::Recorded { receipt, .. }) = serde_json::from_slice(bytes)
            else {
                return Ok(());
            };
            let result = match (&outcome, receipt.decision) {
                (
                    ToolOutcome::Completed { .. },
                    DomainDecision::Applied { result } | DomainDecision::NoChange { result },
                ) => Some(result),
                (
                    ToolOutcome::OperationAccepted { operation_id, .. },
                    DomainDecision::Accepted {
                        operation_id: actual,
                    },
                ) if desc.completion && operation_id == &actual => None,
                _ => return Ok(()),
            };
            (result, bytes)
        }
        (
            _,
            ToolOutcome::Failed { .. }
            | ToolOutcome::ApprovalRequired { .. }
            | ToolOutcome::DependencyBlocked { .. }
            | ToolOutcome::CancelledBeforeDispatch
            | ToolOutcome::OutcomeUnknown { .. },
            None,
        ) => {
            // The host renders precisely this typed terminal status into the provider context.
            terminal =
                serde_json::to_vec(outcome).map_err(|_| super::invalid("native tool outcome"))?;
            (None, terminal.as_slice())
        }
        _ => return Ok(()),
    };
    if result.as_ref().is_some_and(|r| r.operation() != operation) {
        return Ok(());
    }
    let mut loaded = Vec::new();
    let mut scoped_convention = None;
    let mut claims: Vec<&KnowledgeClaim> = vec![];
    if let Some(result) = &result {
        match result {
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
            OperationResult::KnowledgeSearch { value } => {
                use crate::protocol::records::KnowledgeSearchResult;
                claims.extend(match value {
                    KnowledgeSearchResult::Legacy(page) => &page.items.0,
                    KnowledgeSearchResult::Current(page) => &page.items.0,
                });
            }
            OperationResult::KnowledgeTaggedLessons { value } => {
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
                let mut revision = knowledge::convention_revision(tx.conventions(), &actual)?;
                if let ConventionReadOutcome::Document { view } = outcome
                    && matches!(view.format, ConventionFormat::Markdown)
                    && view.passage.is_some()
                {
                    let baseline = knowledge::delivery_binding(&actual.id, &revision)?;
                    if let Some(reason) = &view.reason {
                        let Some(ctx) = ctx else { return Ok(()) };
                        let Some(d) = super::applicability::assignment_decision_in(tx, ctx, None)?
                        else {
                            return Ok(());
                        };
                        let Some((generation, a)) = super::applicability::matched_approval_in(
                            tx,
                            &actual.id,
                            &d.context,
                            &d.connection,
                            &baseline,
                        )?
                        else {
                            return Ok(());
                        };
                        if reason.0
                            != crate::services::conventions::scoped_passage_reason(generation)
                        {
                            return Ok(());
                        }
                        let Some(candidate) = a.candidate else {
                            return Ok(());
                        };
                        revision = candidate;
                        scoped_convention = Some(super::production_scope::Source {
                            id: actual.id.clone(),
                            baseline,
                            run: Some(a.run),
                            generation,
                        });
                    } else {
                        scoped_convention = Some(super::production_scope::Source {
                            id: actual.id.clone(),
                            baseline,
                            run: None,
                            generation: 0,
                        });
                    }
                }
                loaded.push(LoadedRevision {
                    category: "eval.convention".into(),
                    id: actual.id.clone(),
                    revision,
                });
            }
            OperationResult::SkillsRead { value } => {
                use crate::services::instructions::scoped;
                let revision = if value
                    .content
                    .version_id
                    .as_str()
                    .starts_with(scoped::VERSION_PREFIX)
                {
                    let Some(ctx) = ctx else { return Ok(()) };
                    let Some(exact) = scoped::recorded_revision_in(tx, ctx, value)? else {
                        return Ok(());
                    };
                    exact
                } else {
                    let Some(row) = tx
                        .instructions()
                        .instruction_revision(&value.id, value.revision.get())?
                    else {
                        return Ok(());
                    };
                    if row.content != json!(value.content) {
                        return Ok(());
                    }
                    super::adoption::revision(row.revision, &row.content_digest)?
                };
                loaded.push(LoadedRevision {
                    category: "eval.skill".into(),
                    id: value.id.clone(),
                    revision,
                });
            }
            _ if known_without_instruction_sources(operation, desc.result_type) => {}
            _ => return Ok(()),
        }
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
    if call.ordinal != key.ordinal.get() {
        return Ok(());
    }
    seal(
        tx,
        session,
        &call,
        bytes,
        &loaded,
        scoped_convention.as_ref(),
    )
}

/// Only the host's state-only update of a registered native command has empty
/// instruction provenance. Embedded remote output and held-command replies need their
/// own content evidence and deliberately receive no receipt here.
pub fn record_operation_status(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    call: &StoredToolCall,
    operation: &OperationRecord,
    rendered: &str,
) -> Result<(), StorageError> {
    let Some(name) = call.capability_id.strip_prefix("devworks-command/") else {
        return Ok(());
    };
    if &call.session_id != session
        || call.operation_id.as_ref() != Some(&operation.id)
        || !crate::registry::find(name).is_some_and(|d| d.completion)
        || !known_without_instruction_sources(name, "")
    {
        return Ok(());
    }
    let expected = json!({"operationId":operation.id,"revision":operation.revision,"state":operation.state,"untrustedRemoteContent":null});
    if rendered
        .strip_prefix("Tool operation update: ")
        .and_then(|body| serde_json::from_str::<serde_json::Value>(body).ok())
        .as_ref()
        != Some(&expected)
    {
        return Ok(());
    }
    seal(tx, session, call, rendered.as_bytes(), &[], None)
}

fn seal(
    tx: &mut dyn WriteTransaction,
    session: &Id,
    call: &StoredToolCall,
    bytes: &[u8],
    loaded: &[LoadedRevision],
    scoped_convention: Option<&super::production_scope::Source>,
) -> Result<(), StorageError> {
    let Some(entry) = tx
        .sessions()
        .entries(session, call.call_sequence - 1, 1)?
        .into_iter()
        .next()
        .filter(|e| e.sequence == call.call_sequence)
    else {
        return Ok(());
    };
    let Ok(crate::protocol::provider::TranscriptBody::ToolCallRecorded { tool_call }) =
        serde_json::from_value(entry.body)
    else {
        return Ok(());
    };
    if tool_call.call.attempt_id.0 != call.attempt_id
        || tool_call.call.ordinal.get() != call.ordinal
        || tool_call.call.native_call_id != call.native_call_id
        || tool_call.capability_id.as_str() != call.capability_id
    {
        return Ok(());
    }
    let binding = call_binding(&call.native_call_id, &tool_call.arguments);
    let id = event_id(session, &binding, &sha256_hex(bytes));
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
        payload: json!({"sources":loaded,"call":tool_call.call,"scopedConvention":scoped_convention}),
    })?;
    Ok(())
}

// Only instruction owners convey an official loaded revision. Other recognized native
// work and history results can quote text without installing it as a role, skill or rule.
fn known_without_instruction_sources(operation: &str, result: &str) -> bool {
    let family = operation.split('.').next().unwrap_or_default();
    matches!(
        family,
        "addons"
            | "containers"
            | "desktop"
            | "documents"
            | "github"
            | "help"
            | "imports"
            | "jobs"
            | "maintenance"
            | "mcp_server"
            | "next_work"
            | "process"
            | "queue"
            | "releases"
            | "resources"
            | "reviews"
            | "router"
            | "schemas"
            | "ui"
            | "watch"
            | "web"
            | "workflows"
            | "workspace"
            | "projects"
            | "repositories"
            | "features"
            | "issues"
            | "tasks"
            | "work"
            | "history"
            | "plans"
            | "approvals"
            | "notifications"
            | "sessions"
            | "runs"
            | "operations"
            | "usage"
            | "code"
            | "analysis"
            | "indexing"
            | "git"
            | "artifacts"
            | "database"
            | "terminal"
            | "filesystem"
            | "browser"
            | "connections"
            | "models"
            | "scheduler"
            | "agents"
            | "evals"
    ) || matches!(result, "KnowledgeWriteReceipt" | "ConventionWriteReceipt")
}
