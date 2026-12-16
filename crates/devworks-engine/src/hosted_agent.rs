//! Explicit project chat and whole-assignment turns. The engine owns the durable dispatch
//! marker, fence and handoff. A connector owns the qualified runtime and its process tree.
mod assignment;
mod chat;
mod checkout;
pub(crate) use assignment::child;
pub(crate) use chat::{chat, recover_chat, stop_requested};
mod chat_view;
pub use chat_view::{ChatPage, ChatState, ChatStop};

use crate::providers::live::LiveTurns;
use crate::runs::LaunchEnd;
use crate::{store, turn_engine::TurnEngine};
use devworks_core::context::{InvocationContext, PrincipalKind};
use devworks_core::ports::IdKind;
use devworks_core::ports::storage::{
    ActivationOutcome, ActivationPurpose, ApplicationStore, AssignmentState, HostedTurnState,
    StorageError, StoredHostedNativeSession, StoredSession, WriteOptions, WriteTransaction,
};
use devworks_core::protocol::provider::{ArtifactRef, TranscriptBody, UserContent};
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{AttemptId, Id, ProjectId};
use devworks_core::services::approvals::{disclosure, hosted_permission};
use devworks_core::services::runs::substrate::{ActivationFailure, Admission, DispatchRequest};
use devworks_core::services::runs::{ControlService, Target, root_assignments};
use devworks_core::services::sessions::{
    hosted::{
        HostedAgentCatalog, HostedAgentPurpose, HostedChatAttachmentCapabilities, require_offer,
    },
    transcript::{AppendPath, BatchOutcome, SessionBatch, SessionWriter, append_session_batch},
    turn::batch_of,
};
use serde::Serialize;
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::watch;

pub type HostedTurnFuture = Pin<Box<dyn Future<Output = HostedTurnEnd> + Send + 'static>>;

pub const MAX_STEERING_BYTES: usize = 8 * 1024;

pub struct HostedSteering {
    human: InvocationContext,
    text: String,
}

impl HostedSteering {
    pub fn text(&self) -> &str {
        &self.text
    }
}

pub trait HostedAgentConnector: HostedAgentCatalog + std::fmt::Debug {
    fn can_steer_chat(&self, _project: &ProjectId, _session: &Id, _turn: &Id) -> bool {
        false
    }
    fn steer_chat(
        &self,
        _project: &ProjectId,
        _session: &Id,
        _turn: &Id,
        _message: HostedSteering,
    ) -> Result<(), StorageError> {
        Err(StorageError::ScopeDenied)
    }

    /// Releases idle custody after the engine commits the exact Chat Stop.
    fn close_idle_chat(&self, _session: &Id) {}
    /// Releases idle custody before the app's owned-process shutdown.
    fn close_idle_chats(&self) {}

    fn run(
        &self,
        context: InvocationContext,
        turn: HostedTurn,
        stop: watch::Receiver<bool>,
    ) -> HostedTurnFuture;
}

pub struct HostedTurn {
    pub disclosure: Option<disclosure::HostedClearance>,
    pub id: Id,
    pub selection: HostedAgentSelection,
    pub prompt: String,
    pub attachments: Vec<HostedPromptAttachment>,
    pub resume: bool,
    pub native_session_id: String,
    pub native_message_id: String,
    /// Present when the provider, rather than DevWorks, assigned the session ID.
    pub retained_native_session: Option<StoredHostedNativeSession>,
    pub events: HostedTurnEvents,
}

pub struct HostedPromptAttachment {
    pub reference: ArtifactRef,
    pub bytes: Vec<u8>,
}

struct HostedPrompt {
    text: String,
    attachments: Vec<ArtifactRef>,
    uploader: Option<InvocationContext>,
}

impl From<String> for HostedPrompt {
    fn from(text: String) -> Self {
        Self {
            text,
            attachments: Vec::new(),
            uploader: None,
        }
    }
}

impl HostedPrompt {
    async fn exact_attachments(
        &self,
        engine: &TurnEngine,
        selection: &HostedAgentSelection,
        capabilities: HostedChatAttachmentCapabilities,
    ) -> Result<Vec<HostedPromptAttachment>, &'static str> {
        use devworks_core::services::sessions::hosted::{
            MAX_CHAT_ATTACHMENT_BYTES, accepts_chat_attachments,
        };
        if self.attachments.is_empty() {
            return Ok(Vec::new());
        }
        if !accepts_chat_attachments(selection, capabilities, &self.attachments) {
            return Err("The selected project agent cannot accept these attachments.");
        }
        let uploader = self
            .uploader
            .clone()
            .ok_or("The attachment owner could not be verified.")?;
        let artifacts = engine.artifacts().clone();
        let store = engine.store().clone();
        let references = self.attachments.clone();
        tokio::task::spawn_blocking(move || {
            references
                .into_iter()
                .map(|reference| {
                    let (bytes, _) = artifacts
                        .read_exact(&*store, &uploader, &reference, MAX_CHAT_ATTACHMENT_BYTES)
                        .map_err(|_| "The exact project attachment is no longer available.")?;
                    if devworks_core::services::sessions::hosted::chat_attachment_format(&reference.media_type)
                        == Some(devworks_core::services::sessions::hosted::HostedAttachmentFormat::EmbeddedText)
                        && std::str::from_utf8(&bytes).is_err()
                    {
                        return Err("An attached text file is not UTF-8.");
                    }
                    Ok(HostedPromptAttachment { reference, bytes })
                })
                .collect()
        })
        .await
        .map_err(|_| "The project attachment read was interrupted.")?
    }
}

#[derive(Debug)]
pub enum HostedTurnEnd {
    Completed(String),
    /// No prompt was sent and no effect occurred.
    Refused(String),
    /// A human denied an action after dispatch and the native process settled.
    Denied(String),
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
    /// A structured provider update, never an instruction or authority grant.
    SessionUpdate(serde_json::Value),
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
    live_text: Option<Arc<LiveTurns>>,
}

impl HostedTurnEvents {
    pub async fn record(&self, event: HostedEvent) -> Result<(), StorageError> {
        let value = serde_json::to_value(&event).map_err(|_| invalid("hosted event"))?;
        let owner = self.owner.clone();
        let delta = match (&self.live_text, event) {
            (Some(preview), HostedEvent::TextDelta(text)) => Some((preview.clone(), text)),
            _ => None,
        };
        let may_publish = delta.is_some();
        let session_id = owner.session().clone();
        let attempt = AttemptId(owner.turn.clone());
        store::write_then(
            &self.store,
            WriteOptions::observed(),
            move |tx| {
                let session = owner.current(tx)?;
                let current =
                    may_publish && chat::live_reply_current(tx.queue(), &session.id, &owner.turn)?;
                tx.sessions()
                    .append_hosted_event(owner.session(), &owner.turn, &value)?;
                Ok(current.then_some(session.context_epoch))
            },
            move |epoch| {
                if let (Some((preview, text)), Some(epoch)) = (delta, *epoch) {
                    // Presentation capacity cannot fail a hosted turn.
                    let _ = preview.text(&session_id, &attempt, epoch, &text);
                }
            },
        )
        .await?;
        Ok(())
    }
}

impl HostedTurnEvents {
    /// Save an authorized steering message before dispatch. It is a user entry
    /// owned by the existing reply operation and creates no new delivery to replay.
    pub async fn append_steering(&self, steering: HostedSteering) -> Result<(), StorageError> {
        let owner = self.owner.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            let session = owner.current(tx)?;
            let ctx = steering.human;
            let turn = owner.permission_turn();
            turn.ensure_current(tx, &owner.ctx)?;
            if owner.admission.is_some()
                || ctx.principal_kind() != PrincipalKind::Human
                || ctx.principal() != &session.created_by
                || ctx.store_id() != &tx.store().store_id
                || ctx.restore_epoch().get() != tx.store().restore_epoch
                || ctx.root_id().is_some()
                || ctx.assignment_id().is_some()
                || ctx.session_id().is_some_and(|id| id != &session.id)
                || ctx
                    .project_id()
                    .is_some_and(|id| Some(id) != session.project_id.as_ref())
                || tx.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
                || !steering_text(&steering.text)
                || tx
                    .sessions()
                    .hosted_turn_owner(&session.id, &owner.turn)?
                    .as_deref()
                    != Some(turn.owner_digest(&owner.ctx).as_str())
                || tx.sessions().hosted_turn_state(&session.id, &owner.turn)?
                    != Some(HostedTurnState::Started)
            {
                return Err(StorageError::ScopeDenied);
            }
            let batch_id = tx.new_id(IdKind::TranscriptBatch);
            let entry_id = tx.new_id(IdKind::TranscriptEntry);
            let batch = batch_of(
                &session.id,
                batch_id,
                session.context_epoch,
                session.next_sequence,
                vec![TranscriptBody::UserMessage {
                    content: vec![UserContent::Text {
                        text: steering.text,
                    }],
                }],
                || entry_id.clone(),
            );
            match append_session_batch(
                tx,
                &ctx,
                ctx.principal(),
                &SessionBatch::entries(batch),
                AppendPath::UserMessage,
            )? {
                BatchOutcome::Accepted(_) => Ok(()),
                _ => Err(StorageError::ScopeDenied),
            }
        })
        .await
    }

    /// Persist a provider-assigned session identity before the first prompt.
    pub async fn bind_native_session(
        &self,
        native_session_id: &str,
        binding: serde_json::Value,
    ) -> Result<(), StorageError> {
        let native = StoredHostedNativeSession {
            session_id: native_session_id.to_owned(),
            binding,
        };
        let owner = self.owner.clone();
        store::write(&self.store, WriteOptions::observed(), move |tx| {
            let session = owner.current(tx)?;
            let turn = owner.permission_turn();
            turn.ensure_current(tx, &owner.ctx)?;
            if tx
                .sessions()
                .hosted_turn_owner(&session.id, &owner.turn)?
                .as_deref()
                != Some(turn.owner_digest(&owner.ctx).as_str())
            {
                return Err(StorageError::ScopeDenied);
            }
            tx.sessions()
                .bind_hosted_native_session(&session.id, &owner.turn, &native)
        })
        .await
    }

    pub fn permission_turn(&self) -> hosted_permission::Turn {
        self.owner.permission_turn()
    }
}

#[derive(Clone)]
struct Owner {
    ctx: InvocationContext,
    turn: Id,
    admission: Option<Admission>,
    publication: Option<Option<String>>,
}

pub(super) fn steering_text(text: &str) -> bool {
    !text.trim().is_empty()
        && !text.contains('\0')
        && !text.trim_start().starts_with('/')
        && text.len() <= MAX_STEERING_BYTES
}

fn invalid(detail: &str) -> StorageError {
    StorageError::InvalidRecord(detail.to_owned())
}

impl Owner {
    fn permission_turn(&self) -> hosted_permission::Turn {
        hosted_permission::Turn::admitted(&self.ctx, &self.turn, self.admission.as_ref())
    }
    fn session(&self) -> &Id {
        self.ctx.session_id().expect("constructed from a session")
    }
    fn current(&self, tx: &mut dyn WriteTransaction) -> Result<StoredSession, StorageError> {
        if let Some(expected) = &self.publication
            && disclosure::publication_stamp(tx.router(), self.session())? != *expected
        {
            return Err(StorageError::ScopeDenied);
        }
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
    Launch {
        selection: HostedAgentSelection,
        resume: bool,
        retained: Option<StoredHostedNativeSession>,
    },
    Refused(String),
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
    let project = session
        .project_id
        .as_ref()
        .ok_or(StorageError::ScopeDenied)?;
    let digest = owner.permission_turn().owner_digest(&owner.ctx);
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
    let offer = || require_offer(Some(catalog), project, purpose, &selection);
    if purpose == HostedAgentPurpose::Delegation {
        use devworks_core::services::kernel::Failure;
        let enabled = devworks_core::services::sessions::hosted::require_delegation_enabled(
            tx.configuration(),
            project,
            &selection,
        );
        let refusal = match enabled {
            Ok(()) => match offer() {
                Ok(()) => None,
                Err(Failure::Refused(_)) => {
                    Some("The selected hosted agent or model is unavailable.")
                }
                Err(error) => return Err(error.into_storage()),
            },
            Err(Failure::Refused(_)) => Some("Hosted delegation is disabled for this project."),
            Err(error) => return Err(error.into_storage()),
        };
        if let Some(detail) = refusal {
            tx.sessions()
                .start_hosted_turn(&session.id, &owner.turn, &digest)?;
            return Ok(Begin::Refused(detail.into()));
        }
    } else {
        offer().map_err(|error| error.into_storage())?;
    }
    let resume = tx.sessions().hosted_session_has_history(&session.id)?;
    let retained = tx.sessions().hosted_native_session(&session.id)?;
    if matches!(selection, HostedAgentSelection::Antigravity { .. }) && resume && retained.is_none()
    {
        return Ok(Begin::Held);
    }
    tx.sessions()
        .start_hosted_turn(&session.id, &owner.turn, &digest)?;
    Ok(Begin::Launch {
        selection,
        resume,
        retained,
    })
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

async fn prepare_disclosure(
    engine: &TurnEngine,
    owner: &Owner,
    selection: &HostedAgentSelection,
    prompt: &HostedPrompt,
    stop: &watch::Receiver<bool>,
) -> Result<Option<disclosure::HostedClearance>, StorageError> {
    let Some(assignment) = owner.ctx.assignment_id() else {
        return Ok(None);
    };
    let request = disclosure::Request {
        session: owner.session().clone(),
        purpose: "HostedDelegation".into(),
        conversation_intent: None,
        input_digest: devworks_core::fingerprint::canonical_digest_or_text(&serde_json::json!([
            prompt.text,
            prompt.attachments
        ])),
        destination: disclosure::Destination::Delegation {
            assignment: assignment.clone(),
            connector: selection.clone(),
        },
        intent: serde_json::json!({"turn":owner.turn,"selection":selection}),
    };
    let context = owner.ctx.clone();
    let app = engine.store().clone();
    let cancelled = stop.clone();
    store::blocking(move || {
        let approval = disclosure::await_owner(&*app, &context, &request, || {
            *cancelled.borrow() || cancelled.has_changed().is_err()
        })?;
        Ok::<_, StorageError>(Some(disclosure::HostedClearance { request, approval }))
    })
    .await
}

async fn drive(
    engine: &TurnEngine,
    mut owner: Owner,
    prepared: Begin,
    prompt: HostedPrompt,
    stop: watch::Receiver<bool>,
) -> HostedTurnEnd {
    let stop_fence = stop.clone();
    let end = match prepared {
        Begin::Replayed => return HostedTurnEnd::Completed(String::new()),
        Begin::Held => {
            return HostedTurnEnd::Unresolved(
                "An earlier hosted turn requires reconciliation.".into(),
            );
        }
        Begin::Refused(detail) => HostedTurnEnd::Refused(detail),
        Begin::Launch {
            selection,
            resume,
            retained,
        } => {
            let connector = engine
                .hosted_agents
                .as_ref()
                .expect("admission used this connector");
            let attachment_capabilities =
                owner
                    .ctx
                    .project_id()
                    .map_or_else(Default::default, |project| {
                        connector.chat_attachment_capabilities(
                            project,
                            &selection,
                            owner.session(),
                            retained.as_ref(),
                        )
                    });
            let prepared = async {
                let clearance = prepare_disclosure(engine, &owner, &selection, &prompt, &stop)
                    .await
                    .map_err(|_| "Protected assignment disclosure was refused.")?;
                let session = owner.session().clone();
                let stamp = store::read(engine.store(), move |r| {
                    disclosure::publication_stamp(r.router(), &session)
                })
                .await
                .map_err(|_| "The hosted session is unavailable.")?;
                if stamp.is_some() && clearance.is_none() {
                    return Err("Protected sessions cannot open hosted chat.");
                }
                let attachments = prompt
                    .exact_attachments(engine, &selection, attachment_capabilities)
                    .await?;
                Ok((clearance, stamp, attachments))
            }
            .await;
            match prepared {
                Ok((disclosure, stamp, attachments)) => {
                    owner.publication = Some(stamp);
                    let turn = HostedTurn {
                        disclosure,
                        native_session_id: native_uuid(
                            "hosted-session",
                            &owner.ctx,
                            owner.session(),
                        ),
                        native_message_id: native_uuid("hosted-turn", &owner.ctx, &owner.turn),
                        retained_native_session: retained,
                        id: owner.turn.clone(),
                        selection,
                        prompt: prompt.text,
                        attachments,
                        resume,
                        events: HostedTurnEvents {
                            store: engine.store().clone(),
                            owner: owner.clone(),
                            live_text: owner
                                .admission
                                .is_none()
                                .then(|| engine.hosted_chat_text.clone()),
                        },
                    };
                    connector.run(owner.ctx.clone(), turn, stop).await
                }
                Err(reason) => HostedTurnEnd::Refused(reason.into()),
            }
        }
    };
    let chat_preview = owner
        .admission
        .is_none()
        .then(|| (owner.session().clone(), AttemptId(owner.turn.clone())));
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
                    HostedTurnEnd::Refused(detail) | HostedTurnEnd::Denied(detail) => {
                        (HostedTurnState::Refused, HostedTurnEnd::Interrupted(detail))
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
                return Ok((terminal, None));
            }
            Err(error) => return Err(error),
        };
        let cancelled = *stop_fence.borrow()
            || (owner.admission.is_none() && stop_requested(tx.queue(), &session.id, &owner.turn)?);
        let end = match end {
            HostedTurnEnd::Completed(_) if cancelled => {
                HostedTurnEnd::Unresolved("Completion arrived after stop.".into())
            }
            HostedTurnEnd::Completed(text) if text.trim().is_empty() || text.len() > 65536 => {
                HostedTurnEnd::Unresolved(
                    "The hosted runtime did not supply a bounded result to verify.".into(),
                )
            }
            HostedTurnEnd::Completed(_)
                if matches!(
                    tx.sessions().hosted_agent(&session.id)?,
                    Some(HostedAgentSelection::Antigravity { .. })
                ) && tx.sessions().hosted_native_session(&session.id)?.is_none() =>
            {
                HostedTurnEnd::Unresolved(
                    "Antigravity completed without a retained native session.".into(),
                )
            }
            HostedTurnEnd::Refused(detail) | HostedTurnEnd::Denied(detail) if cancelled => {
                HostedTurnEnd::Interrupted(detail)
            }
            end => end,
        };
        let state = match &end {
            HostedTurnEnd::Completed(text) => {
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
                        return Ok((HostedTurnEnd::Unresolved(reason), None));
                    }
                }
                append_result(tx, &owner, &session, text.clone())?;
                if owner.admission.is_some() {
                    settle_assignment(tx, &controls, &owner, AssignmentState::Completed)?;
                }
                HostedTurnState::Completed
            }
            HostedTurnEnd::Refused(detail) | HostedTurnEnd::Denied(detail) => {
                if owner.admission.is_some() {
                    append_result(tx, &owner, &session, store::bounded(detail))?;
                    settle_assignment(tx, &controls, &owner, AssignmentState::Failed)?;
                }
                HostedTurnState::Refused
            }
            HostedTurnEnd::Interrupted(_) => HostedTurnState::Interrupted,
            HostedTurnEnd::Unresolved(_) => HostedTurnState::Unresolved,
        };
        tx.sessions()
            .settle_hosted_turn(&session.id, &owner.turn, state)?;
        let completed = matches!(state, HostedTurnState::Completed);
        Ok((end, completed.then_some(session.next_sequence)))
    })
    .await;
    if let Some((session, attempt)) = chat_preview {
        match &result {
            Ok((_, Some(sequence))) => engine
                .hosted_chat_text
                .finalize(&session, &attempt, *sequence),
            _ => engine.hosted_chat_text.discard(&session, &attempt),
        }
    }
    result.map(|(end, _)| end).unwrap_or_else(|error| {
        HostedTurnEnd::Unresolved(format!("Hosted result needs reconciliation: {error}"))
    })
}

fn append_result(
    tx: &mut dyn WriteTransaction,
    owner: &Owner,
    session: &StoredSession,
    text: String,
) -> Result<(), StorageError> {
    let batch = batch_of(
        &session.id,
        tx.new_id(IdKind::TranscriptBatch),
        session.context_epoch,
        session.next_sequence,
        vec![TranscriptBody::AssistantAttempt {
            request_id: owner.turn.clone(),
            attempt_id: AttemptId(owner.turn.clone()),
            visible_text: text,
            interrupted: false,
        }],
        || tx.new_id(IdKind::TranscriptEntry),
    );
    match SessionWriter::append_in(tx, &owner.ctx, &SessionBatch::entries(batch))? {
        BatchOutcome::Accepted(_) => Ok(()),
        _ => Err(invalid("hosted transcript append refused")),
    }
}

fn settle_assignment(
    tx: &mut dyn WriteTransaction,
    controls: &ControlService,
    owner: &Owner,
    state: AssignmentState,
) -> Result<(), StorageError> {
    // owner.current checked the exact active child and generation in this transaction.
    let id = owner.ctx.assignment_id().ok_or(StorageError::ScopeDenied)?;
    let assignment = tx.runs().assignment(id)?.ok_or(StorageError::ScopeDenied)?;
    if root_assignments(tx.runs(), &assignment.root_id, true)?
        .iter()
        .any(|other| other.parent_id.as_ref() == Some(id))
    {
        return Err(invalid("a hosted child has live DevWorks descendants"));
    }
    let actor = tx.store().host_actor.clone();
    controls
        .set_assignment_state(tx, &actor, id, assignment.revision, state, None)?
        .map_err(|fence| invalid(&format!("Hosted child settlement fenced: {fence:?}")))?;
    Ok(())
}

fn child_launch_end(end: HostedTurnEnd) -> LaunchEnd {
    match end {
        HostedTurnEnd::Completed(_) => LaunchEnd::Finished {
            outcome: ActivationOutcome::Completed,
            detail: None,
        },
        HostedTurnEnd::Refused(detail) | HostedTurnEnd::Denied(detail) => LaunchEnd::Finished {
            // The hosted launch settled normally. Its durable assignment and watcher report
            // failure to the coordinator, which still owns the overall run.
            outcome: ActivationOutcome::Completed,
            detail: Some(detail),
        },
        HostedTurnEnd::Interrupted(detail) => LaunchEnd::Finished {
            outcome: ActivationOutcome::Interrupted,
            detail: Some(detail),
        },
        HostedTurnEnd::Unresolved(detail) => {
            LaunchEnd::Failed(ActivationFailure::ReconciliationRequired(detail))
        }
    }
}

/// Settle a known refusal before rendering a prompt or starting the connector. A durable
/// intent from an earlier attempt is kept for reconciliation rather than overwritten.
async fn refuse_child(
    engine: &TurnEngine,
    context: &InvocationContext,
    detail: String,
) -> Result<Option<LaunchEnd>, StorageError> {
    let ctx = context.clone();
    let controls = engine.runs().service().clone();
    let end = store::write(engine.store(), WriteOptions::host_state(), move |tx| {
        let assignment = ctx
            .assignment_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone();
        let root = ctx.root_id().ok_or(StorageError::ScopeDenied)?.clone();
        let (execution, owner_epoch) = ctx.activation().ok_or(StorageError::ScopeDenied)?;
        let admission = controls
            .begin_dispatch(
                tx,
                &DispatchRequest {
                    root,
                    execution_id: execution.clone(),
                    owner_epoch,
                    target: Target::Assignment(assignment.clone()),
                    purpose: ActivationPurpose::Implementation,
                },
            )?
            .map_err(|fence| invalid(&format!("Hosted child refusal fenced: {fence:?}")))?;
        let owner = Owner {
            publication: None,
            ctx,
            turn: assignment.0,
            admission: Some(admission),
        };
        let session = owner.current(tx)?;
        if tx.sessions().hosted_agent(&session.id)?.is_none() {
            return Err(StorageError::ScopeDenied);
        }
        if tx
            .sessions()
            .hosted_turn_state(&session.id, &owner.turn)?
            .is_some()
        {
            return Ok(HostedTurnEnd::Unresolved(
                "An earlier hosted turn requires reconciliation.".into(),
            ));
        }
        let digest = owner.permission_turn().owner_digest(&owner.ctx);
        tx.sessions()
            .start_hosted_turn(&session.id, &owner.turn, &digest)?;
        append_result(tx, &owner, &session, store::bounded(&detail))?;
        settle_assignment(tx, &controls, &owner, AssignmentState::Failed)?;
        tx.sessions()
            .settle_hosted_turn(&session.id, &owner.turn, HostedTurnState::Refused)?;
        Ok(HostedTurnEnd::Refused(detail))
    })
    .await?;
    Ok(Some(child_launch_end(end)))
}
