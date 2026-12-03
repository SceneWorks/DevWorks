//! Owner-only lifecycle for one hosted agent tool request. The normal approval
//! gateway records the human decision. Only the live driver can spend it on its child.
use super::{authority_binding, model, restore_source_context, save_source_context, writes};
use crate::context::{InvocationContext, PrincipalKind};
use crate::fingerprint::{canonical_digest_or_text, sha256_hex};
use crate::operations::approvals::ProposeInput;
use crate::ports::storage::*;
use crate::protocol::data::DataScope;
use crate::protocol::provider::Digest;
use crate::protocol::records::{HostedAgentSelection, RevisionedRef};
use crate::protocol::{ActorId, AssignmentId, Counter, Id, Revision, RootId, StoreId};
use crate::services::kernel::{Failure, content, label};
use crate::services::runs::{control_of, substrate::Admission};
use crate::services::sessions::workspace_reply::CONSUMER;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const OPERATION: &str = "hosted.tool_permission";

/// Captured by the hosted turn owner when the engine admits this turn.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Turn {
    id: Id,
    activation: Option<(Id, i64)>,
    assignment: Option<AssignmentFence>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssignmentFence {
    generation: Option<i64>,
    plan_revision: Option<i64>,
    activation_generation: i64,
    instruction_revision: i64,
    stop_epoch: i64,
}

impl Turn {
    pub fn admitted(ctx: &InvocationContext, id: &Id, admission: Option<&Admission>) -> Self {
        Self {
            id: id.clone(),
            activation: ctx.activation().map(|(id, epoch)| (id.clone(), epoch)),
            assignment: admission.map(|a| AssignmentFence {
                generation: a.assignment_generation,
                plan_revision: a.plan_revision,
                activation_generation: a.generation,
                instruction_revision: a.instruction_revision,
                stop_epoch: a.stop_epoch,
            }),
        }
    }

    pub fn owner_digest(&self, ctx: &InvocationContext) -> String {
        let identity = json!([
            ctx.store_id(),
            ctx.restore_epoch(),
            ctx.session_id(),
            ctx.assignment_id(),
            self.activation,
            self.assignment.as_ref().map(|a| (
                a.generation,
                a.plan_revision,
                a.activation_generation,
                a.instruction_revision,
                a.stop_epoch,
            )),
        ]);
        // Preserve the existing turn-owner fingerprint on disk.
        sha256_hex(identity.to_string().as_bytes())
    }

    pub fn ensure_current(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<(), StorageError> {
        self.current(tx, ctx).map(|_| ())
    }

    fn current(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<Option<ChatDelivery>, StorageError> {
        let (Some((id, epoch)), Some(fence), Some(assignment_id), Some(root)) = (
            &self.activation,
            &self.assignment,
            ctx.assignment_id(),
            ctx.root_id(),
        ) else {
            if self.activation.is_some()
                || self.assignment.is_some()
                || ctx.assignment_id().is_some()
                || ctx.root_id().is_some()
            {
                return Err(StorageError::ScopeDenied);
            }
            // Stop commits to the queue first. A cooperative process notification can
            // arrive later, so both human approval and native consumption check the
            // durable claim in their own transaction.
            let session = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
            let entry = tx
                .queue()
                .partition_head(CONSUMER, session.as_str())?
                .ok_or(StorageError::ScopeDenied)?;
            if entry.operation_id.as_ref().map(|op| &op.0) != Some(&self.id)
                || entry.state != QueueState::Claimed
                || entry.cancel_requested
                || entry.claim_boot_id != tx.store().boot_id
                || entry
                    .lease_until_ms
                    .is_none_or(|until| until <= tx.now_ms())
            {
                return Err(StorageError::ScopeDenied);
            }
            return Ok(Some(ChatDelivery {
                id: entry.id,
                generation: entry.generation,
                cancellation_epoch: entry.cancellation_epoch,
            }));
        };
        let control = control_of(tx.runs(), root)?;
        let activation = tx.runs().activation(id)?.ok_or(StorageError::ScopeDenied)?;
        let assignment = tx
            .runs()
            .assignment(assignment_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if activation.owner_epoch != *epoch
            || activation.phase != ActivationPhase::Running
            || &activation.root_id != root
            || tx.store().boot_id.as_ref() != Some(&activation.boot_id)
            || activation
                .lease_until_ms
                .is_none_or(|until| until <= tx.now_ms())
            || control.desired != DesiredExecution::Enabled
            || activation.generation != fence.activation_generation
            || control.generation != fence.activation_generation
            || control.stop_epoch != fence.stop_epoch
            || control.instruction_revision != fence.instruction_revision
            || control.adopted_plan_revision != fence.plan_revision
            || assignment.purpose != AssignmentPurpose::Child
            || assignment.parent_id.is_none()
            || &assignment.root_id != root
            || assignment.state != AssignmentState::Active
            || Some(assignment.generation) != fence.generation
            || ctx.session_id() != Some(&assignment.session_id)
            || assignment.execution_id.as_ref() != Some(id)
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(None)
    }
}

/// The exact worktree whose path the qualified host passed to the native process.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Worktree {
    pub id: Id,
    repository: Id,
    work: Id,
    ownership_revision: i64,
    revision: i64,
    path: String,
}

impl From<StoredGitWorktree> for Worktree {
    fn from(tree: StoredGitWorktree) -> Self {
        Self {
            id: tree.id,
            repository: tree.repository_id,
            work: tree.work_id,
            ownership_revision: tree.ownership_revision,
            revision: tree.revision,
            path: tree.path,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub process: Id,
    pub worktree: Worktree,
    pub native_session: String,
    pub message: String,
    pub ordinal: u64,
    pub tool_use: String,
    pub tool: String,
    pub input: Value,
}

impl Request {
    pub fn proposal_id(&self) -> Id {
        // Using the native handle makes a staging retry idempotent, including a lost
        // acknowledgement. Changed arguments for the same handle cannot create another row.
        let digest = canonical_digest_or_text(&json!([self.process, self.message, self.ordinal]));
        Id::new(format!("hosted-permission-{digest}")).expect("fixed opaque ID")
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatDelivery {
    id: Id,
    generation: i64,
    cancellation_epoch: i64,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fence {
    store: StoreId,
    restore_epoch: Counter,
    principal: ActorId,
    root: Option<RootId>,
    assignment: Option<AssignmentId>,
    turn: Turn,
    chat_delivery: Option<ChatDelivery>,
    session: Id,
    session_context_epoch: i64,
    boot: Id,
    process_revision: i64,
    arguments_digest: String,
}

/// The current native process and checkout that may receive a hosted prompt.
pub struct DispatchTarget<'a> {
    pub process: &'a Id,
    pub worktree: &'a Worktree,
    pub native_session: &'a str,
}

impl Request {
    fn dispatch_target(&self) -> DispatchTarget<'_> {
        DispatchTarget {
            process: &self.process,
            worktree: &self.worktree,
            native_session: &self.native_session,
        }
    }
}

pub fn authorize_dispatch(
    tx: &mut dyn WriteTransaction,
    context: &InvocationContext,
    turn: &Turn,
    target: DispatchTarget<'_>,
) -> Result<(), StorageError> {
    live_fence(tx, context, turn, target, &Value::Null).map(|_| ())
}

fn live_fence(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    turn: &Turn,
    target: DispatchTarget<'_>,
    input: &Value,
) -> Result<Fence, StorageError> {
    let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?;
    let session_id = ctx.session_id().ok_or(StorageError::ScopeDenied)?;
    let boot = tx
        .store()
        .boot_id
        .clone()
        .ok_or(StorageError::ScopeDenied)?;
    if ctx.store_id() != &tx.store().store_id
        || ctx.restore_epoch().get() != tx.store().restore_epoch
        || ctx.principal_kind() != PrincipalKind::Agent
        || !tx
            .projects()
            .project(project)?
            .is_some_and(|p| p.lifecycle == ACTIVE)
        || !tx.authority().principal(ctx.principal())?.is_some_and(|p| {
            p.active && p.kind == PrincipalKind::Agent && p.project_id.as_ref() == Some(project)
        })
    {
        return Err(StorageError::ScopeDenied);
    }
    let session = tx
        .sessions()
        .session(session_id)?
        .ok_or(StorageError::ScopeDenied)?;
    if session.closed()
        || session.project_id.as_ref() != Some(project)
        || session.root_id.as_ref() != ctx.root_id()
        || &session.agent_id != ctx.principal()
        || tx.sessions().hosted_turn_state(session_id, &turn.id)? != Some(HostedTurnState::Started)
        || tx
            .sessions()
            .hosted_turn_process(session_id, &turn.id)?
            .as_ref()
            != Some(target.process)
        || tx
            .sessions()
            .hosted_turn_owner(session_id, &turn.id)?
            .as_deref()
            != Some(turn.owner_digest(ctx).as_str())
    {
        return Err(StorageError::ScopeDenied);
    }
    let selection = tx.sessions().hosted_agent(session_id)?;
    if let (Some(_), Some(selection)) = (ctx.assignment_id(), selection.as_ref()) {
        crate::services::sessions::hosted::require_delegation_enabled(
            tx.configuration(),
            project,
            selection,
        )
        .map_err(|_| StorageError::ScopeDenied)?;
    }
    if matches!(selection, Some(HostedAgentSelection::Antigravity { .. }))
        && tx
            .sessions()
            .hosted_native_session(session_id)?
            .is_none_or(|native| native.session_id != target.native_session)
    {
        return Err(StorageError::ScopeDenied);
    }
    let chat_delivery = turn.current(tx, ctx)?;
    let process = tx
        .resources()
        .process(target.process)?
        .ok_or(StorageError::ScopeDenied)?;
    if process.boot_id != boot
        || process.phase != ProcessPhase::Running
        || process.project_id.as_ref() != Some(project)
        || process.session_id.as_ref() != Some(session_id)
        || process.root_id.as_ref() != ctx.root_id()
        || process.assignment_id.as_ref() != ctx.assignment_id()
        || &process.actor != ctx.principal()
    {
        return Err(StorageError::ScopeDenied);
    }
    let tree = tx
        .git()
        .git_worktree(&target.worktree.id)?
        .ok_or(StorageError::ScopeDenied)?;
    if tree.removed
        || tree.location.is_none()
        || !tx
            .projects()
            .members(project)?
            .contains(&tree.repository_id)
        || tx
            .work()
            .work(&tree.work_id)?
            .as_ref()
            .map(|work| &work.project_id)
            != Some(project)
        || ctx.assignment_id().is_some_and(|id| {
            tree.owner_assignment_id.as_ref() != Some(id)
                || tree.owner_root_id.as_ref() != ctx.root_id()
                || &tree.owner != ctx.principal()
        })
        || ctx.worktree().is_some_and(|bound| {
            bound.id() != &tree.id
                || bound.repository_id() != &tree.repository_id
                || bound.work_id() != &tree.work_id
                || bound.ownership_revision() != tree.ownership_revision
        })
        || Worktree::from(tree) != *target.worktree
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(Fence {
        store: ctx.store_id().clone(),
        restore_epoch: ctx.restore_epoch().clone(),
        principal: ctx.principal().clone(),
        root: ctx.root_id().cloned(),
        assignment: ctx.assignment_id().cloned(),
        turn: turn.clone(),
        chat_delivery,
        session: session_id.clone(),
        session_context_epoch: session.context_epoch,
        boot,
        process_revision: process.revision,
        arguments_digest: canonical_digest_or_text(input),
    })
}

fn same_request(
    p: &StoredApproval,
    ctx: &InvocationContext,
    turn: &Turn,
    request: &Request,
) -> bool {
    p.operation_kind == OPERATION
        && p.scope.project_id() == ctx.project_id()
        && p.target_id == request.process
        && p.restore_epoch == ctx.restore_epoch().get()
        && p.author == *ctx.principal()
        && p.author_kind == ctx.principal_kind()
        && p.payload["sourceContext"] == save_source_context(ctx)
        && p.payload["binding"]["turn"] == json!(turn)
        && p.payload["reviewed"]["request"] == json!(request)
        && p.content_digest == model::hash(&p.payload["reviewed"])
        && p.scope_digest == model::scope_digest(&p.payload["binding"], p.payload.get("authority"))
}

pub fn stage(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    turn: &Turn,
    request: &Request,
) -> Result<Id, StorageError> {
    let id = request.proposal_id();
    if let Some(p) = tx.decisions().approval(&id)? {
        return if same_request(&p, ctx, turn, request) {
            Ok(id)
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    let fence = live_fence(tx, ctx, turn, request.dispatch_target(), &request.input)?;
    let project = ctx.project_id().ok_or(StorageError::ScopeDenied)?.clone();
    let selection = tx
        .sessions()
        .hosted_agent(ctx.session_id().ok_or(StorageError::ScopeDenied)?)?
        .ok_or(StorageError::ScopeDenied)?;
    let reviewed = json!({"request": request, "scope": fence, "project": project});
    let operation = ProposeInput {
        scope: DataScope::Project {
            project_id: project.clone(),
        },
        operation_kind: label(OPERATION, "operation"),
        target: RevisionedRef {
            id: request.process.clone(),
            revision: Revision::new(fence.process_revision).map_err(invalid)?,
        },
        content_digest: Digest(model::hash(&reviewed)),
        summary: content(&format!(
            "{} requests {}",
            selection.provider_label(),
            request.tool
        )),
        artifact: None,
        payload: None,
    };
    let authority = authority_binding(tx, ctx)?;
    let p = writes::stage_generic(
        tx,
        ctx,
        &operation,
        ConfigScope::Project(project),
        json!({"reviewed": reviewed, "binding": fence, "authority": authority}),
        Some(id.clone()),
    )
    .map_err(|failure| match failure {
        Failure::Storage(error) => error,
        Failure::Refused(_) => StorageError::ScopeDenied,
    })?;
    // An input too large for the existing review UI must never be approved.
    model::generic(&p, true, None)?;
    Ok(id)
}

fn invalid(detail: impl ToString) -> StorageError {
    StorageError::InvalidRecord(detail.to_string())
}

fn validate_current(
    tx: &mut dyn WriteTransaction,
    p: &StoredApproval,
    ctx: &InvocationContext,
    turn: &Turn,
    request: &Request,
) -> Result<(), StorageError> {
    if !same_request(p, ctx, turn, request)
        || p.payload["authority"] != authority_binding(tx, ctx)?
        || p.payload["binding"]
            != json!(live_fence(
                tx,
                ctx,
                turn,
                request.dispatch_target(),
                &request.input
            )?)
        || p.payload["binding"] != p.payload["reviewed"]["scope"]
        || p.payload["reviewed"]["project"] != json!(ctx.project_id())
        || p.payload["binding"]["processRevision"] != p.target_revision
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(())
}

/// Runs inside approvals.record_human_decision, before the existing immutable audit is stored.
pub(super) fn validate_approval(
    tx: &mut dyn WriteTransaction,
    p: &StoredApproval,
) -> Result<(), StorageError> {
    let ctx = restore_source_context(
        tx.store(),
        &p.author,
        p.author_kind,
        &p.payload["sourceContext"],
    )?;
    let turn: Turn =
        serde_json::from_value(p.payload["binding"]["turn"].clone()).map_err(invalid)?;
    let request =
        serde_json::from_value(p.payload["reviewed"]["request"].clone()).map_err(invalid)?;
    validate_current(tx, p, &ctx, &turn, &request)
}

pub fn consume(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    turn: &Turn,
    request: &Request,
) -> Result<bool, StorageError> {
    let id = request.proposal_id();
    let Some(p) = tx
        .decisions()
        .approval(&id)?
        .filter(|row| row.state == "Approved")
    else {
        return Ok(false);
    };
    match validate_current(tx, &p, ctx, turn, request) {
        Err(StorageError::ScopeDenied) => return Ok(false),
        result => result?,
    }
    let Some(a) = tx
        .decisions()
        .human_decision(ApprovalSource::Generic, &id)?
    else {
        return Ok(false);
    };
    let public = model::generic(&p, true, None)?;
    if a.decision != "Approved"
        || a.content_digest != p.content_digest
        || a.scope_digest != p.scope_digest
        || p.decided_by.as_ref() != Some(&a.actor)
        || p.decided_at_ms != Some(a.at_ms)
        || a.reviewed_proposal_revision.checked_add(1) != Some(p.revision)
        || public.reviewed_content.as_ref().map(|v| &v.0)
            != a.reviewed_snapshot.get("reviewedContent")
    {
        return Ok(false);
    }
    tx.decisions()
        .close_hosted_permission(&id, HostedPermissionClose::Consumed)
}

pub fn withdraw(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    turn: &Turn,
    request: &Request,
) -> Result<(), StorageError> {
    let id = request.proposal_id();
    let Some(mut p) = tx.decisions().approval(&id)? else {
        return Ok(());
    };
    if !same_request(&p, ctx, turn, request) {
        return Err(StorageError::ScopeDenied);
    }
    if tx
        .decisions()
        .close_hosted_permission(&id, HostedPermissionClose::Withdrawn)?
        && p.state == "Pending"
    {
        let revision = p.revision;
        p.revision += 1;
        p.state = "Expired".into();
        tx.decisions().put_approval(&p, Some(revision))?;
    }
    Ok(())
}
