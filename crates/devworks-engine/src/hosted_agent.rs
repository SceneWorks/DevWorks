//! Explicit project chat and whole-assignment turns. The engine owns the durable dispatch
//! marker, fence and handoff. A connector owns the qualified runtime and its process tree.
mod assignment;
mod chat;
pub(crate) use assignment::child;
pub(crate) use chat::{chat, recover_chat};

use crate::{store, turn_engine::TurnEngine};
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::IdKind;
use devworks_core::ports::storage::{
    ApplicationStore, HostedTurnState, StorageError, StoredSession, WriteOptions, WriteTransaction,
};
use devworks_core::protocol::provider::TranscriptBody;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{AttemptId, Id};
use devworks_core::services::runs::substrate::Admission;
use devworks_core::services::sessions::{
    hosted::{HostedAgentCatalog, HostedAgentPurpose, require_offer},
    transcript::{BatchOutcome, SessionBatch, SessionWriter},
    turn::batch_of,
};
use serde::Serialize;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::watch;

pub type HostedTurnFuture = Pin<Box<dyn Future<Output = HostedTurnEnd> + Send + 'static>>;

pub trait HostedAgentConnector: HostedAgentCatalog + std::fmt::Debug {
    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture;
}

pub struct HostedTurn {
    pub id: Id,
    pub selection: HostedAgentSelection,
    pub prompt: String,
    pub resume: bool,
    pub native_session_id: String,
    pub native_message_id: String,
    pub events: HostedTurnEvents,
}

#[derive(Debug)]
pub enum HostedTurnEnd {
    Completed(String),
    /// No prompt was sent and no effect occurred.
    Refused(String),
    /// The connector verified the process tree stopped.
    Interrupted(String),
    /// Possible earlier effects or surviving descendants require reconciliation.
    Unresolved(String),
}

#[derive(Debug, Serialize)]
pub enum HostedPermissionDecision {
    Requested,
    Granted,
    Denied,
    Cancelled,
}

#[derive(Debug, Serialize)]
pub enum HostedEvent {
    ProcessStarted {
        process: Id,
    },
    TextDelta(String),
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cache_creation_input_tokens: Option<u64>,
        cache_read_input_tokens: Option<u64>,
        estimated_conversation_cost_usd: Option<f64>,
    },
    RateLimit {
        status: Option<String>,
        overage_status: Option<String>,
        overage: Option<bool>,
    },
    Permission {
        id: u64,
        tool: String,
        decision: HostedPermissionDecision,
    },
}

#[derive(Clone)]
pub struct HostedTurnEvents {
    store: Arc<dyn ApplicationStore>,
    owner: Owner,
}

impl HostedTurnEvents {
    pub async fn record(&self, event: HostedEvent) -> Result<(), StorageError> {
        let value = serde_json::to_value(event).map_err(|_| invalid("hosted event"))?;
        let owner = self.owner.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            owner.current(tx)?;
            tx.sessions()
                .append_hosted_event(owner.session(), &owner.turn, &value)
        })
        .await
    }
}

#[derive(Clone)]
struct Owner {
    ctx: InvocationContext,
    turn: Id,
    admission: Option<Admission>,
}

fn invalid(detail: &str) -> StorageError {
    StorageError::InvalidRecord(detail.to_owned())
}

impl Owner {
    fn session(&self) -> &Id {
        self.ctx.session_id().expect("constructed from a session")
    }
    fn current(&self, tx: &mut dyn WriteTransaction) -> Result<StoredSession, StorageError> {
        let session = tx
            .sessions()
            .session(self.session())?
            .ok_or(StorageError::ScopeDenied)?;
        if !tx
            .projects()
            .project(self.ctx.project_id().ok_or(StorageError::ScopeDenied)?)?
            .is_some_and(|p| p.lifecycle == devworks_core::ports::storage::ACTIVE)
            || self.ctx.principal_kind() != PrincipalKind::Agent
            || self.ctx.store_id() != &tx.store().store_id
            || self.ctx.restore_epoch().get() != tx.store().restore_epoch
            || session.closed()
            || self.ctx.project_id().is_none()
            || self.ctx.project_id() != session.project_id.as_ref()
            || self.ctx.root_id() != session.root_id.as_ref()
            || self.ctx.principal() != &session.agent_id
            || !tx
                .authority()
                .principal(self.ctx.principal())?
                .is_some_and(|p| {
                    p.active && p.kind == PrincipalKind::Agent && p.project_id == session.project_id
                })
        {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(admission) = &self.admission {
            assignment::current(tx, &self.ctx, admission)?;
        }
        Ok(session)
    }
}

enum Begin {
    Launch(HostedAgentSelection, bool),
    Replayed,
    Held,
}

fn begin(
    tx: &mut dyn WriteTransaction,
    owner: &Owner,
    catalog: &dyn HostedAgentCatalog,
    purpose: HostedAgentPurpose,
) -> Result<Begin, StorageError> {
    let session = owner.current(tx)?;
    let selection = tx
        .sessions()
        .hosted_agent(&session.id)?
        .ok_or(StorageError::ScopeDenied)?;
    require_offer(
        Some(catalog),
        session
            .project_id
            .as_ref()
            .ok_or(StorageError::ScopeDenied)?,
        purpose,
        &selection,
    )
    .map_err(|e| e.into_storage())?;
    let identity = serde_json::to_vec(&(
        owner.ctx.store_id(),
        owner.ctx.restore_epoch(),
        owner.ctx.session_id(),
        owner.ctx.assignment_id(),
        owner.ctx.activation(),
        owner.admission.as_ref().map(|a| {
            (
                a.assignment_generation,
                a.plan_revision,
                a.generation,
                a.instruction_revision,
                a.stop_epoch,
            )
        }),
    ))
    .map_err(|_| invalid("hosted turn owner"))?;
    let digest = devworks_core::fingerprint::sha256_hex(&identity);
    if tx
        .sessions()
        .hosted_turn_owner(&session.id, &owner.turn)?
        .is_some_and(|prior| prior != digest)
    {
        return Ok(Begin::Held);
    }
    match tx.sessions().hosted_turn_state(&session.id, &owner.turn)? {
        Some(HostedTurnState::Completed) => return Ok(Begin::Replayed),
        Some(_) => return Ok(Begin::Held),
        None => {}
    }
    if matches!(
        tx.sessions().latest_hosted_turn(&session.id)?,
        Some(HostedTurnState::Started | HostedTurnState::Unresolved)
    ) {
        return Ok(Begin::Held);
    }
    let resume = tx.sessions().hosted_session_has_history(&session.id)?;
    tx.sessions()
        .start_hosted_turn(&session.id, &owner.turn, &digest)?;
    Ok(Begin::Launch(selection, resume))
}

fn native_uuid(domain: &str, ctx: &InvocationContext, id: &Id) -> String {
    // RFC 9562 version 8 (application-defined), variant 10. Stable without persisting credentials
    // or treating arbitrary DevWorks identifiers as native CLI UUIDs.
    let input = serde_json::to_vec(&(
        domain,
        ctx.store_id(),
        ctx.restore_epoch(),
        ctx.session_id(),
        id,
    ))
    .expect("scalar identifiers");
    let mut digest = devworks_core::fingerprint::sha256_hex(&input).into_bytes();
    digest[12] = b'8';
    let variant = u8::from_str_radix(std::str::from_utf8(&digest[16..17]).unwrap(), 16).unwrap();
    digest[16] = b"89ab"[usize::from(variant & 3)];
    let hex = std::str::from_utf8(&digest).unwrap();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

async fn drive(
    engine: &TurnEngine,
    owner: Owner,
    prepared: Begin,
    prompt: String,
    stop: watch::Receiver<bool>,
) -> HostedTurnEnd {
    let (selection, resume) = match prepared {
        Begin::Replayed => return HostedTurnEnd::Completed(String::new()),
        Begin::Held => {
            return HostedTurnEnd::Unresolved(
                "An earlier hosted turn requires reconciliation.".into(),
            );
        }
        Begin::Launch(sel, resume) => (sel, resume),
    };
    let connector = engine
        .hosted_agents
        .as_ref()
        .expect("admission used this connector");
    let turn = HostedTurn {
        native_session_id: native_uuid("hosted-session", &owner.ctx, owner.session()),
        native_message_id: native_uuid("hosted-turn", &owner.ctx, &owner.turn),
        id: owner.turn.clone(),
        selection,
        prompt,
        resume,
        events: HostedTurnEvents {
            store: engine.store().clone(),
            owner: owner.clone(),
        },
    };
    let stop_fence = stop.clone();
    let end = connector.run(owner.ctx.clone(), turn, stop).await;
    let controls = engine.runs().service().clone();
    let result = store::write(engine.store(), WriteOptions::observed(), move |tx| {
        // A verified stop proves process settlement, but does not establish that the CLI
        // created resumable history. Keep an ambiguous first prompt on hold until reconciled.
        let end = if owner.admission.is_none()
            && matches!(&end, HostedTurnEnd::Interrupted(_))
            && !tx.sessions().hosted_session_has_history(owner.session())?
        {
            tx.sessions().append_hosted_event(
                owner.session(),
                &owner.turn,
                &serde_json::json!({"NativeStopVerified": true}),
            )?;
            HostedTurnEnd::Unresolved(
                "The process stopped before native session history could be confirmed.".into(),
            )
        } else {
            end
        };
        let session = match owner.current(tx) {
            Ok(session) => session,
            Err(StorageError::ScopeDenied) => {
                // A stopped or replaced owner cannot publish. Preserve the process outcome on
                // its original intent so recovery can distinguish verified stop from uncertainty.
                let (state, terminal) = match end {
                    HostedTurnEnd::Interrupted(detail) => (
                        HostedTurnState::Interrupted,
                        HostedTurnEnd::Interrupted(detail),
                    ),
                    HostedTurnEnd::Refused(detail) => {
                        (HostedTurnState::Refused, HostedTurnEnd::Refused(detail))
                    }
                    _ => (
                        HostedTurnState::Unresolved,
                        HostedTurnEnd::Unresolved(
                            "Late hosted result retained after ownership changed.".into(),
                        ),
                    ),
                };
                tx.sessions().append_hosted_event(
                    owner.session(),
                    &owner.turn,
                    &serde_json::json!({"OwnerNoLongerCurrent":true}),
                )?;
                tx.sessions()
                    .settle_hosted_turn(owner.session(), &owner.turn, state)?;
                return Ok(terminal);
            }
            Err(error) => return Err(error),
        };
        let end = if *stop_fence.borrow() && matches!(&end, HostedTurnEnd::Completed(_)) {
            HostedTurnEnd::Unresolved("Completion arrived after stop.".into())
        } else {
            end
        };
        let state = match &end {
            HostedTurnEnd::Completed(text) => {
                if text.trim().is_empty() || text.len() > 65536 {
                    return Err(invalid(
                        "hosted result exceeds transcript bounds or has no text",
                    ));
                }
                if let Some(admission) = &owner.admission {
                    use devworks_core::services::runs::substrate::{ResultAcceptance, ResultClaim};
                    let (activation, epoch) =
                        owner.ctx.activation().ok_or(StorageError::ScopeDenied)?;
                    let claim = ResultClaim {
                        assignment: owner
                            .ctx
                            .assignment_id()
                            .ok_or(StorageError::ScopeDenied)?
                            .clone(),
                        assignment_generation: admission
                            .assignment_generation
                            .ok_or(StorageError::ScopeDenied)?,
                        execution_id: activation.clone(),
                        owner_epoch: epoch,
                        plan_revision: admission.plan_revision,
                    };
                    if let ResultAcceptance::Stale(reason) =
                        controls.accept_result(tx, owner.ctx.principal(), &claim)?
                    {
                        tx.sessions().settle_hosted_turn(
                            &session.id,
                            &owner.turn,
                            HostedTurnState::Unresolved,
                        )?;
                        return Ok(HostedTurnEnd::Unresolved(reason));
                    }
                }
                let batch = batch_of(
                    &session.id,
                    tx.new_id(IdKind::TranscriptBatch),
                    session.context_epoch,
                    session.next_sequence,
                    vec![TranscriptBody::AssistantAttempt {
                        request_id: owner.turn.clone(),
                        attempt_id: AttemptId(owner.turn.clone()),
                        visible_text: text.clone(),
                        interrupted: false,
                    }],
                    || tx.new_id(IdKind::TranscriptEntry),
                );
                match SessionWriter::append_in(tx, &owner.ctx, &SessionBatch::entries(batch))? {
                    BatchOutcome::Accepted(_) => {}
                    _ => return Err(invalid("hosted transcript append refused")),
                }
                HostedTurnState::Completed
            }
            HostedTurnEnd::Refused(_) => HostedTurnState::Refused,
            HostedTurnEnd::Interrupted(_) => HostedTurnState::Interrupted,
            HostedTurnEnd::Unresolved(_) => HostedTurnState::Unresolved,
        };
        tx.sessions()
            .settle_hosted_turn(&session.id, &owner.turn, state)?;
        Ok(end)
    })
    .await;
    result.unwrap_or_else(|error| {
        HostedTurnEnd::Unresolved(format!("Hosted result needs reconciliation: {error}"))
    })
}
