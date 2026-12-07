//! An owner decision to release local session context to one destination. The normal
//! route pin records selection; the disclosure decision takes effect only at the send gate.
use super::{model, writes};
use crate::context::InvocationContext;
use crate::fingerprint::canonical_digest_or_text;
use crate::operations::approvals::ProposeInput;
use crate::ports::storage::*;
use crate::protocol::data::DataScope;
use crate::protocol::provider::Digest;
use crate::protocol::records::{HostedAgentSelection, RevisionedRef, RouteIntent};
use crate::protocol::{AssignmentId, Id, Revision};
use crate::services::kernel::{Failure, content, label};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const OPERATION: &str = "router.disclose_context";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Destination {
    Provider {
        connection: Id,
        model: Id,
    },
    Delegation {
        assignment: AssignmentId,
        connector: HostedAgentSelection,
    },
}

/// Source session is host attribution, independent of the route pool being queried.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub session: Id,
    pub destination: Destination,
    pub purpose: String,
    pub input_digest: String,
    pub conversation_intent: Option<RouteIntent>,
    pub intent: Value,
}

struct Scope {
    reviewed: Value,
    lane: Option<Value>,
    summary: String,
    revision: i64,
}

// A pending review reads its scope on a snapshot. The final check uses the same
// projection inside the writer that consumes the receipt.
enum ScopeReader<'a> {
    Snapshot(&'a dyn ReadSnapshot),
    Writer(&'a mut dyn WriteTransaction),
}
impl ScopeReader<'_> {
    fn router(&mut self) -> &dyn RouterRead {
        match self {
            Self::Snapshot(r) => r.router(),
            Self::Writer(tx) => tx.router(),
        }
    }
    fn sessions(&mut self) -> &dyn SessionRead {
        match self {
            Self::Snapshot(r) => r.sessions(),
            Self::Writer(tx) => tx.sessions(),
        }
    }
    fn runs(&mut self) -> &dyn RunRead {
        match self {
            Self::Snapshot(r) => r.runs(),
            Self::Writer(tx) => tx.runs(),
        }
    }
    fn store(&self) -> (&crate::protocol::StoreId, i64) {
        match self {
            Self::Snapshot(r) => (&r.stamp().store_id, r.stamp().restore_epoch),
            Self::Writer(tx) => (&tx.store().store_id, tx.store().restore_epoch),
        }
    }
}

impl Request {
    fn scope(&self, mut read: ScopeReader<'_>) -> Result<Option<Scope>, StorageError> {
        let routes = read.router().protected_routes(&self.session)?;
        let is_conversation = self.purpose == "Conversation";
        if routes.is_empty() && !is_conversation {
            return Ok(None);
        }
        let source = if routes.is_empty() {
            None
        } else {
            let source = read
                .sessions()
                .session(&self.session)?
                .ok_or(StorageError::ScopeDenied)?;
            if source.closed() {
                return Err(StorageError::ScopeDenied);
            }
            Some(source)
        };
        let (destination, lane, summary) = match &self.destination {
            Destination::Provider { connection, model } => {
                let c = read
                    .router()
                    .connection(connection)?
                    .ok_or(StorageError::ScopeDenied)?;
                // A local conversation requires its own committed pin before worker admission.
                if is_conversation && (!routes.is_empty() || c.profile == "EmbeddedLocal") {
                    let selected = read
                        .router()
                        .session_pin(&self.session)?
                        .ok_or(StorageError::ScopeDenied)?;
                    let intent = self
                        .conversation_intent
                        .as_ref()
                        .ok_or(StorageError::ScopeDenied)?;
                    if selected.connection_id != *connection
                        || selected.model_id != *model
                        || selected.endpoint_profile.as_deref() != Some(c.profile.as_str())
                        || selected.intent != crate::services::router::intent_key(intent)
                        || (c.profile == "EmbeddedLocal"
                            && !routes
                                .iter()
                                .any(|r| r.session == self.session && r.local_pin.is_some()))
                    {
                        return Err(StorageError::ScopeDenied);
                    }
                }
                if routes.is_empty() || c.profile == "EmbeddedLocal" {
                    return Ok(None);
                }
                if !c.enabled {
                    return Err(StorageError::ScopeDenied);
                }
                let identity = json!({"connection":c.id,"profile":c.profile,"endpoint":c.endpoint,
                    "accountRevision":c.account_revision,"accountDigest":c.account_digest,"restoreEpoch":read.store().1});
                let lane = if self.purpose == "Conversation" {
                    let mut ancestors = Vec::new();
                    for route in routes.iter().filter(|r| r.session != self.session) {
                        let pin = read.router().session_pin(&route.session)?;
                        ancestors.push(json!([
                            route.session,
                            route.revision,
                            pin.map(|p| (p.pin_id, p.revision))
                        ]));
                    }
                    Some(json!({"provider":identity, "ancestors":ancestors}))
                } else {
                    None
                };
                if lane.is_some()
                    && routes
                        .iter()
                        .any(|r| r.session == self.session && r.destination == lane)
                {
                    return Ok(None);
                }
                (
                    json!({"provider":identity,"model":model}),
                    lane,
                    format!(
                        "Send protected session context to {} ({})",
                        c.name, c.profile
                    ),
                )
            }
            Destination::Delegation {
                assignment,
                connector,
            } => {
                let a = read
                    .runs()
                    .assignment(assignment)?
                    .ok_or(StorageError::ScopeDenied)?;
                if a.parent_id.is_none()
                    || a.session_id != self.session
                    || read.sessions().hosted_agent(&self.session)?.as_ref() != Some(connector)
                {
                    return Err(StorageError::ScopeDenied);
                }
                (
                    json!({"assignment":assignment,"connector":connector,"parent":a.parent_id,"generation":a.generation,"revision":a.revision}),
                    None,
                    format!(
                        "Send this protected assignment to {}",
                        connector.provider_label()
                    ),
                )
            }
        };
        let source = source.ok_or(StorageError::ScopeDenied)?;
        let mut lineage = Vec::new();
        for route in routes {
            let session = read
                .sessions()
                .session(&route.session)?
                .ok_or(StorageError::ScopeDenied)?;
            let pin = read.router().session_pin(&route.session)?;
            let head = read.sessions().provider_context_head(&route.session)?;
            lineage.push(json!({"session":route.session,"transcriptSequence":session.last_durable_sequence(),
                "epoch":session.context_epoch,"protectionRevision":route.revision,"lastLocalPin":route.local_pin,
                "pin":pin.map(|p|json!([p.pin_id,p.revision,p.intent])),
                "sealedContext":head.map(|h|json!([h.revision,h.context_epoch,h.observed_sequence,h.artifact]))}));
        }
        Ok(Some(Scope {
            reviewed: json!({"session":self.session,"restoreEpoch":read.store().1,
                "store":read.store().0,"lineage":lineage,"destination":destination,
                "purpose":self.purpose,"inputSha256":self.input_digest,"intent":self.intent}),
            lane,
            summary,
            revision: source.revision,
        }))
    }
}

/// Return a stable proposal for the exact reviewed transcript, sealed input and destination.
/// The caller commits Pending before reporting a refusal or waiting for the human.
pub fn prepare(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    request: &Request,
) -> Result<Admission, StorageError> {
    let Some(scope) = request.scope(ScopeReader::Writer(tx))? else {
        return Ok(Admission::Allowed(None));
    };
    let id = approval_id(&scope.reviewed)?;
    if let Some(p) = tx.decisions().approval(&id)? {
        if p.state == "Pending" {
            return Ok(Admission::Pending(id));
        }
        return if approved(tx, &p, &scope)? {
            Ok(Admission::Allowed(Some(id)))
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    let source = tx
        .sessions()
        .session(&request.session)?
        .ok_or(StorageError::ScopeDenied)?;
    if ctx.project_id() != source.project_id.as_ref()
        || ctx.store_id() != &tx.store().store_id
        || ctx.restore_epoch().get() != tx.store().restore_epoch
    {
        return Err(StorageError::ScopeDenied);
    }
    let (data, config) =
        source
            .project_id
            .map_or((DataScope::Workspace, ConfigScope::Workspace), |project| {
                (
                    DataScope::Project {
                        project_id: project.clone(),
                    },
                    ConfigScope::Project(project),
                )
            });
    let proposal = ProposeInput {
        scope: data,
        operation_kind: label(OPERATION, "operation"),
        target: RevisionedRef {
            id: request.session.clone(),
            revision: Revision::new(scope.revision).map_err(invalid)?,
        },
        content_digest: Digest(model::hash(&scope.reviewed)),
        summary: content(&scope.summary),
        artifact: None,
        payload: None,
    };
    let p = writes::stage_generic(
        tx,
        ctx,
        &proposal,
        config,
        json!({"reviewed":scope.reviewed,"binding":scope.reviewed,"request":request}),
        Some(id.clone()),
    )
    .map_err(|failure| match failure {
        Failure::Storage(e) => e,
        Failure::Refused(_) => StorageError::ScopeDenied,
    })?;
    model::generic(&p, true, None)?;
    Ok(Admission::Pending(id))
}

pub enum Admission {
    Allowed(Option<Id>),
    Pending(Id),
}

fn invalid(e: impl ToString) -> StorageError {
    StorageError::InvalidRecord(e.to_string())
}
fn approval_id(reviewed: &Value) -> Result<Id, StorageError> {
    Id::new(format!("disclosure-{}", canonical_digest_or_text(reviewed))).map_err(invalid)
}
fn exact(p: &StoredApproval, scope: &Scope) -> Result<bool, StorageError> {
    Ok(p.operation_kind == OPERATION
        && p.id == approval_id(&scope.reviewed)?
        && p.payload["reviewed"] == scope.reviewed
        && p.payload["binding"] == scope.reviewed
        && p.content_digest == model::hash(&scope.reviewed)
        && p.scope_digest == model::scope_digest(&scope.reviewed, None))
}
pub(super) fn validate_approval(
    tx: &mut dyn WriteTransaction,
    p: &StoredApproval,
) -> Result<(), StorageError> {
    let request: Request = serde_json::from_value(p.payload["request"].clone()).map_err(invalid)?;
    let scope = request
        .scope(ScopeReader::Writer(tx))?
        .ok_or(StorageError::ScopeDenied)?;
    if exact(p, &scope)? {
        Ok(())
    } else {
        Err(StorageError::ScopeDenied)
    }
}

fn approved(
    tx: &mut dyn WriteTransaction,
    p: &StoredApproval,
    scope: &Scope,
) -> Result<bool, StorageError> {
    if p.state != "Approved" || !exact(p, scope)? || tx.router().disclosure_consumed(&p.id)? {
        return Ok(false);
    }
    let Some(a) = tx
        .decisions()
        .human_decision(ApprovalSource::Generic, &p.id)?
    else {
        return Ok(false);
    };
    Ok(tx.decisions().notification_users()?.contains(&a.actor)
        && a.decision == "Approved"
        && a.content_digest == p.content_digest
        && a.scope_digest == p.scope_digest
        && p.decided_by.as_ref() == Some(&a.actor)
        && p.decided_at_ms == Some(a.at_ms)
        && a.reviewed_proposal_revision.checked_add(1) == Some(p.revision)
        && model::generic(p, true, None)?
            .reviewed_content
            .as_ref()
            .map(|v| &v.0)
            == a.reviewed_snapshot.get("reviewedContent"))
}

/// Called by the trusted provider/hosted transport just before it writes the prompt.
pub fn dispatch(
    tx: &mut dyn WriteTransaction,
    request: &Request,
    expected: Option<&Id>,
) -> Result<(), StorageError> {
    let Some((id, scope)) = authorized_scope(tx, request, expected)? else {
        return Ok(());
    };
    tx.router()
        .consume_disclosure(&id, &request.session, scope.lane.as_ref())
}

/// Wait on the owning blocking task, outside the writer and prior to any external
/// preparation. Cancellation, shutdown and the caller's deadline interrupt the wait.
pub fn await_owner(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    request: &Request,
    stopped: impl Fn() -> bool,
) -> Result<Option<Id>, StorageError> {
    if stopped() {
        return Err(StorageError::Cancelled);
    }
    let protected = read_snapshot(store, &ReadOptions::default(), |r| {
        r.router().protected_routes(&request.session)
    })?;
    if protected.is_empty() {
        return Ok(None);
    }
    let context = ctx.clone();
    let sealed = request.clone();
    let admission = run_write(store, WriteOptions::host_state(), move |tx| {
        prepare(tx, &context, &sealed)
    })?;
    let pending = match admission {
        Admission::Allowed(id) => return Ok(id),
        Admission::Pending(id) => id,
    };
    loop {
        if stopped() {
            expire_pending(store, pending)?;
            return Err(StorageError::Cancelled);
        }
        let (state, stale) = read_snapshot(store, &ReadOptions::default(), |r| {
            let Some(row) = r.decisions().approval(&pending)? else {
                return Ok((None, false));
            };
            if row.state == "Pending" {
                let current = match request.scope(ScopeReader::Snapshot(r)) {
                    Ok(Some(scope)) => exact(&row, &scope)?,
                    Ok(None) | Err(StorageError::ScopeDenied) => false,
                    Err(error) => return Err(error),
                };
                return Ok((Some(row.state), !current));
            }
            Ok((Some(row.state), false))
        })?;
        if stale {
            expire_pending(store, pending)?;
            return Err(StorageError::ScopeDenied);
        }
        match state.as_deref() {
            Some("Approved") => {
                let request = request.clone();
                let id = pending.clone();
                return run_write(store, WriteOptions::observed(), move |tx| {
                    let scope = request
                        .scope(ScopeReader::Writer(tx))?
                        .ok_or(StorageError::ScopeDenied)?;
                    let row = tx
                        .decisions()
                        .approval(&id)?
                        .ok_or(StorageError::ScopeDenied)?;
                    if approved(tx, &row, &scope)? {
                        Ok(Some(id))
                    } else {
                        Err(StorageError::ScopeDenied)
                    }
                });
            }
            Some("Pending") => std::thread::sleep(std::time::Duration::from_millis(200)),
            _ => return Err(StorageError::ScopeDenied),
        }
    }
}

fn expire_pending(store: &dyn ApplicationStore, id: Id) -> Result<(), StorageError> {
    run_write(store, WriteOptions::host_state(), move |tx| {
        if let Some(mut p) = tx.decisions().approval(&id)?
            && p.state == "Pending"
        {
            let revision = p.revision;
            p.revision += 1;
            p.state = "Expired".into();
            tx.decisions().put_approval(&p, Some(revision))?;
        }
        Ok(())
    })
}

#[derive(Clone, Debug)]
pub struct HostedClearance {
    pub request: Request,
    pub approval: Option<Id>,
}

/// Final hosted prompt check. The separate hosted tool permission gate may be called
/// repeatedly during a tool effect and never spends a disclosure decision.
pub fn hosted_prompt(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    clearance: Option<&HostedClearance>,
) -> Result<(), StorageError> {
    let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    match clearance {
        Some(c) if &c.request.session == session => dispatch(tx, &c.request, c.approval.as_ref()),
        None if tx.router().protected_routes(session)?.is_empty() => Ok(()),
        _ => Err(StorageError::ScopeDenied),
    }
}

/// A transcript append by the accepted attempt advances the head. Publication instead
/// compares the protected route generations and concrete pin that owned the send.
pub fn publication_stamp(
    read: &dyn RouterRead,
    session: &Id,
) -> Result<Option<String>, StorageError> {
    let routes = read.protected_routes(session)?;
    if routes.is_empty() {
        return Ok(None);
    }
    let mut pins = Vec::new();
    for r in routes {
        let pin = read.session_pin(&r.session)?;
        pins.push(json!([
            r.session,
            r.revision,
            pin.map(|p| (p.pin_id, p.revision))
        ]));
    }
    Ok(Some(canonical_digest_or_text(&json!([session, pins]))))
}

/// Results may arrive after accounting has settled. Their source must still own the
/// route generation recorded with the actual native attempt.
pub fn validate_publication(
    read: &dyn RouterRead,
    session: Option<&Id>,
    attempt: &Id,
) -> Result<(), StorageError> {
    let current = session
        .map(|id| publication_stamp(read, id))
        .transpose()?
        .flatten();
    if current == read.protected_attempt_stamp(attempt)? {
        Ok(())
    } else {
        Err(StorageError::ScopeDenied)
    }
}

pub fn check_prepared(
    tx: &mut dyn WriteTransaction,
    request: &Request,
    expected: Option<&Id>,
) -> Result<(), StorageError> {
    authorized_scope(tx, request, expected).map(|_| ())
}

fn authorized_scope(
    tx: &mut dyn WriteTransaction,
    request: &Request,
    expected: Option<&Id>,
) -> Result<Option<(Id, Scope)>, StorageError> {
    let Some(scope) = request.scope(ScopeReader::Writer(tx))? else {
        return if expected.is_none() {
            Ok(None)
        } else {
            Err(StorageError::ScopeDenied)
        };
    };
    let id = approval_id(&scope.reviewed)?;
    if expected != Some(&id) {
        return Err(StorageError::ScopeDenied);
    }
    let p = tx
        .decisions()
        .approval(&id)?
        .ok_or(StorageError::ScopeDenied)?;
    if approved(tx, &p, &scope)? {
        Ok(Some((id, scope)))
    } else {
        Err(StorageError::ScopeDenied)
    }
}
