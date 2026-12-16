//! Eligibility is a finite set of public, pre-decision contexts. Separate campaigns can
//! evaluate the same revision on different models without combining their outcomes.
use super::adoption::Reader;
use crate::ports::storage::{
    EvalEvidence, EvalRead, ReadSnapshot, RouterRead, RunRead, SessionRead, StorageError, WorkRead,
    WriteTransaction,
};
use crate::protocol::{Id, ProjectId, provider::Digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DecisionContext {
    pub project: ProjectId,
    pub model: Id,
    pub family: Id,
    pub phase: Id,
    pub role: Id,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenScope {
    pub groups: Vec<DecisionContext>,
}

impl FrozenScope {
    pub fn allows(&self, current: &DecisionContext) -> bool {
        self.groups.contains(current)
    }
    pub fn binding(&self) -> Result<Digest, StorageError> {
        crate::fingerprint::canonical_digest(&json!([
            "optimization-scope-v1",
            self,
            "approved-baseline"
        ]))
        .map_err(|_| StorageError::ScopeDenied)?
        .try_into()
        .map_err(|_| StorageError::ScopeDenied)
    }
}

/// Exact physical model and account used by the training, selection and confirmation.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RouteBinding {
    pub model: Id,
    pub model_revision: i64,
    pub connection: Id,
    pub connection_revision: i64,
    pub account_revision: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Treatment {
    Text(String),
    Policy(Value),
}

/// Written only by the confirmation/approval owner in its approval transaction.
/// The baseline binding is the digest of the effective material at this delivery point.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ApprovedRevision {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<super::trial::SubjectRevision>,
    pub run: Id,
    pub scope: FrozenScope,
    pub build: Digest,
    pub route: RouteBinding,
    pub baseline: Digest,
    pub treatment: Treatment,
}

fn key(revision: usize) -> String {
    format!("optimization/active-v1/{revision}")
}

/// The source ID belongs to the subject owner. Evidence is project-local and contiguous.
pub fn head(
    read: &dyn EvalRead,
    project: &ProjectId,
    source: &Id,
) -> Result<(usize, Option<ApprovedRevision>), StorageError> {
    let (lo, body) = evidence_head(|i| read.eval_evidence(project, source, &key(i)))?;
    Ok((
        lo,
        serde_json::from_value(body.unwrap_or(Value::Null))
            .map_err(|_| StorageError::ScopeDenied)?,
    ))
}

/// Find the last contiguous record in a one-based append-only evidence stream.
pub fn evidence_head(
    mut lookup: impl FnMut(usize) -> Result<Option<Value>, StorageError>,
) -> Result<(usize, Option<Value>), StorageError> {
    let mut lo = 0usize;
    let mut hi = 1usize;
    let mut body = None;
    while let Some(v) = lookup(hi)? {
        body = Some(v);
        lo = hi;
        hi = hi.checked_mul(2).ok_or(StorageError::ScopeDenied)?;
    }
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        if let Some(v) = lookup(mid)? {
            lo = mid;
            body = Some(v);
        } else {
            hi = mid;
        }
    }
    Ok((lo, body))
}

/// The caller owns approval, rollback authorization, and exact evidence checks. A stale
/// decision cannot replace a newer one. None restores the baseline immediately.
pub fn append(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    source: &Id,
    expected: usize,
    approval: Option<&ApprovedRevision>,
) -> Result<(), StorageError> {
    if head(tx.evals(), project, source)?.0 != expected {
        return Err(StorageError::Busy);
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: source.clone(),
        key: key(expected.checked_add(1).ok_or(StorageError::ScopeDenied)?),
        body: json!(approval),
        calibration: None,
    })
}

impl Reader<'_> {
    fn router(&mut self) -> &dyn RouterRead {
        match self {
            Self::Snapshot(s) => s.router(),
            Self::Write(tx) => tx.router(),
        }
    }
    fn runs(&mut self) -> &dyn RunRead {
        match self {
            Self::Snapshot(s) => s.runs(),
            Self::Write(tx) => tx.runs(),
        }
    }
    fn sessions(&mut self) -> &dyn SessionRead {
        match self {
            Self::Snapshot(s) => s.sessions(),
            Self::Write(tx) => tx.sessions(),
        }
    }
    fn work(&mut self) -> &dyn WorkRead {
        match self {
            Self::Snapshot(s) => s.work(),
            Self::Write(tx) => tx.work(),
        }
    }
    pub(crate) fn evals(&mut self) -> &dyn EvalRead {
        match self {
            Self::Snapshot(s) => s.evals(),
            Self::Write(tx) => tx.evals(),
        }
    }
}
pub(crate) fn matching(
    read: &mut Reader<'_>,
    source: &Id,
    current: Option<&DecisionContext>,
    connection: &Id,
    baseline: &Digest,
    explicit_choice: bool,
) -> Result<Option<(usize, ApprovedRevision)>, StorageError> {
    let Some(current) = current.filter(|_| !explicit_choice) else {
        return Ok(None);
    };
    let (sequence, Some(a)) = head(read.evals(), &current.project, source)? else {
        return Ok(None);
    };
    if !a.scope.allows(current)
        || a.route.model != current.model
        || &a.route.connection != connection
        || &a.baseline != baseline
        || read.running_image().as_ref() != Some(&a.build)
    {
        return Ok(None);
    }
    let model = read.router().route_model(&current.model)?;
    let conn = read.router().connection(connection)?;
    if model.is_some_and(|m| m.enabled && m.revision == a.route.model_revision)
        && conn.is_some_and(|c| {
            c.enabled
                && c.revision == a.route.connection_revision
                && c.account_revision == a.route.account_revision
        })
    {
        Ok(Some((sequence, a)))
    } else {
        Ok(None)
    }
}
pub fn resolve_in(
    tx: &mut dyn WriteTransaction,
    source: &Id,
    current: Option<&DecisionContext>,
    connection: &Id,
    baseline: &Digest,
    explicit_choice: bool,
) -> Result<Option<Treatment>, StorageError> {
    matching(
        &mut Reader::Write(tx),
        source,
        current,
        connection,
        baseline,
        explicit_choice,
    )
    .map(|v| v.map(|(_, a)| a.treatment))
}
/// Used by native consumers with their current source material. Unknown, ambiguous,
/// overridden or drifted contexts retain the current owner-approved baseline.
pub fn resolve(
    read: &dyn ReadSnapshot,
    source: &Id,
    current: Option<&DecisionContext>,
    connection: &Id,
    baseline: &Digest,
    explicit_choice: bool,
) -> Result<Option<Treatment>, StorageError> {
    matching(
        &mut Reader::Snapshot(read),
        source,
        current,
        connection,
        baseline,
        explicit_choice,
    )
    .map(|v| v.map(|(_, a)| a.treatment))
}

/// Bind the exact live role and its mirrored resource revision. The approval owner
/// captures this same digest in the decision transaction.
pub fn role_binding(
    instructions: &dyn crate::ports::storage::InstructionRead,
    id: &Id,
    text: &str,
    settings_revision: i64,
) -> Result<Digest, StorageError> {
    let mirror = if let Some(item) = instructions.instruction_item(id)? {
        if let Some(active) = item.active_revision {
            let rev = instructions
                .instruction_revision(id, active)?
                .ok_or(StorageError::ViewUnavailable)?;
            Some((item.enabled, item.present, active, rev.content_digest))
        } else {
            None
        }
    } else {
        None
    };
    crate::fingerprint::canonical_digest(&json!([
        "effective-role-v1",
        id,
        settings_revision,
        text,
        mirror
    ]))
    .map_err(|_| StorageError::ScopeDenied)?
    .try_into()
    .map_err(|_| StorageError::ScopeDenied)
}

/// Skip scope, route and material resolution until this source has its first decision.
pub fn has_decisions(
    read: &dyn EvalRead,
    project: &ProjectId,
    source: &Id,
) -> Result<bool, StorageError> {
    Ok(read.eval_evidence(project, source, &key(1))?.is_some())
}
/// Host-derived route and work context. A missing model, ambiguous task, explicit
/// model/effort or stale binding has no eligible decision.
pub struct NativeDecision {
    pub context: DecisionContext,
    pub connection: Id,
}

pub fn readiness_planning(
    read: &dyn ReadSnapshot,
    role: Option<crate::settings::catalog::AgentRole>,
    root: &Id,
) -> Result<bool, StorageError> {
    planning_override(&mut Reader::Snapshot(read), role, root)
}
fn planning_override(
    read: &mut Reader<'_>,
    role: Option<crate::settings::catalog::AgentRole>,
    root: &Id,
) -> Result<bool, StorageError> {
    use crate::{services::work::plan_review, settings::catalog::AgentRole};
    Ok(match role {
        Some(AgentRole::PlanReviewer) => true,
        Some(AgentRole::FeatureCoordinator) => !match read {
            Reader::Snapshot(s) => {
                plan_review::reports_needing_disposition(s.work(), s.indexing(), root, false)?
            }
            Reader::Write(tx) => plan_review::reports_needing_disposition_in(*tx, root)?,
        }
        .is_empty(),
        _ => false,
    })
}

pub(crate) fn decision(
    read: &mut Reader<'_>,
    ctx: &crate::context::InvocationContext,
    phase: Option<&str>,
) -> Result<Option<NativeDecision>, StorageError> {
    use crate::{
        context::PrincipalKind, ports::storage::AssignmentState, protocol::records::RouteIntent,
        settings::catalog::AgentRole,
    };
    let (Some(project), Some(session), Some(assignment_id)) =
        (ctx.project_id(), ctx.session_id(), ctx.assignment_id())
    else {
        return Ok(None);
    };
    if ctx.principal_kind() != PrincipalKind::Agent {
        return Ok(None);
    }
    let Some(pin) = read.router().session_pin(session)? else {
        return Ok(None);
    };
    let intent = serde_json::from_str::<RouteIntent>(&pin.intent).ok();
    if !matches!(
        intent,
        Some(RouteIntent::Tier { .. } | RouteIntent::DevWorksAuto {})
    ) || pin.requested_effort != "Default"
        || pin.identity_origin != "Resolved"
    {
        return Ok(None);
    }
    let Some(a) = read.runs().assignment(assignment_id)? else {
        return Ok(None);
    };
    if a.state != AssignmentState::Active
        || &a.session_id != session
        || Some(&a.root_id) != ctx.root_id()
    {
        return Ok(None);
    }
    let Some(s) = read.sessions().session(session)? else {
        return Ok(None);
    };
    if s.closed() || &s.agent_id != ctx.principal() || s.project_id.as_ref() != Some(project) {
        return Ok(None);
    }
    let Some(source) = read.runs().agent_assignment_context(assignment_id)? else {
        return Ok(None);
    };
    let Some(role) = AgentRole::parse(source.role_id.as_str()) else {
        return Ok(None);
    };
    let Ok(tasks) = serde_json::from_value::<Vec<Id>>(source.task_ids) else {
        return Ok(None);
    };
    if source.project_id != *project || tasks.len() > 1 {
        return Ok(None);
    }
    let work_id = tasks.first().unwrap_or(&a.work_id.0);
    let Some(work) = read.work().work(work_id)? else {
        return Ok(None);
    };
    if work.project_id != *project {
        return Ok(None);
    }
    let Some(turn) = read.runs().session_turn(session)? else {
        return Ok(None);
    };
    let Some(activation) = read.runs().activation(&turn.execution_id)? else {
        return Ok(None);
    };
    let (store_id, restore_epoch, boot) = match read {
        Reader::Snapshot(s) => (
            &s.stamp().store_id,
            s.stamp().restore_epoch,
            s.stamp().boot_id.as_ref(),
        ),
        Reader::Write(tx) => (
            &tx.store().store_id,
            tx.store().restore_epoch,
            tx.store().boot_id.as_ref(),
        ),
    };
    if store_id != ctx.store_id()
        || restore_epoch != ctx.restore_epoch().get()
        || boot != Some(&turn.boot_id)
        || turn.assignment_id != a.id
        || a.execution_id.as_ref() != Some(&turn.execution_id)
        || activation.root_id != a.root_id
        || activation.owner_epoch != turn.owner_epoch
        || turn.boot_id != activation.boot_id
        || ctx
            .activation()
            .is_some_and(|(owner, epoch)| owner != &turn.execution_id || epoch != turn.owner_epoch)
    {
        return Ok(None);
    }
    let implementation = activation.purpose
        == crate::ports::storage::ActivationPurpose::Implementation
        && !planning_override(read, Some(role), &a.root_id.0)?;
    let actual_phase = if implementation {
        "implementation"
    } else {
        "planning"
    };
    if phase.is_some_and(|p| p != actual_phase) {
        return Ok(None);
    }
    let phase = actual_phase;
    Ok(Some(NativeDecision {
        context: DecisionContext {
            project: project.clone(),
            model: pin.model_id,
            role: source.role_id,
            phase: Id::new(phase).map_err(|_| StorageError::ScopeDenied)?,
            family: Id::new(if work.kind == "task" && work.parent_feature_id.is_none() {
                "issue".to_owned()
            } else {
                work.kind
            })
            .map_err(|_| StorageError::ScopeDenied)?,
        },
        connection: pin.connection_id,
    }))
}
pub fn assignment_decision(
    read: &dyn ReadSnapshot,
    ctx: &crate::context::InvocationContext,
    phase: Option<&str>,
) -> Result<Option<NativeDecision>, StorageError> {
    decision(&mut Reader::Snapshot(read), ctx, phase)
}
pub fn assignment_decision_in(
    tx: &mut dyn WriteTransaction,
    ctx: &crate::context::InvocationContext,
    phase: Option<&str>,
) -> Result<Option<NativeDecision>, StorageError> {
    decision(&mut Reader::Write(tx), ctx, phase)
}

/// A compact reference to one exact scoped decision; identical text reapproved later
/// has a different generation. The project-local journal owns the full evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleWitness {
    pub decision: DecisionContext,
    pub connection: Id,
    pub source: Id,
    pub generation: usize,
    pub run: Id,
}

pub struct ScopedRole {
    pub witness: RoleWitness,
    pub before: String,
    pub after: String,
}

pub fn matched_approval(
    read: &dyn ReadSnapshot,
    source: &Id,
    current: &DecisionContext,
    connection: &Id,
    baseline: &Digest,
) -> Result<Option<(usize, ApprovedRevision)>, StorageError> {
    matching(
        &mut Reader::Snapshot(read),
        source,
        Some(current),
        connection,
        baseline,
        false,
    )
}

fn current_role(
    read: &mut Reader<'_>,
    ctx: &crate::context::InvocationContext,
    role: crate::settings::catalog::AgentRole,
    phase: &str,
) -> Result<Option<ScopedRole>, StorageError> {
    use crate::{
        ports::storage::ConfigScope,
        services::{instructions::role_item_id, settings::role_instructions},
    };
    let Some(project) = ctx.project_id() else {
        return Ok(None);
    };
    let sources = [
        ConfigScope::Project(project.clone()),
        ConfigScope::Workspace,
    ];
    let mut active = false;
    for scope in sources {
        if has_decisions(read.evals(), project, &role_item_id(role, &scope))? {
            active = true;
            break;
        }
    }
    if !active {
        return Ok(None);
    }
    let Some(d) = decision(read, ctx, Some(phase))? else {
        return Ok(None);
    };
    if d.context.role.as_str() != role.as_str() {
        return Ok(None);
    }
    let effective = role_instructions(read.config(), role, Some(project))
        .map_err(|_| StorageError::ViewUnavailable)?;
    let source = role_item_id(role, &ConfigScope::from(&effective.source.source_scope));
    let baseline = role_binding(
        read.instructions(),
        &source,
        &effective.text,
        effective.source.revision.get(),
    )?;
    let Some((generation, approved)) = matching(
        read,
        &source,
        Some(&d.context),
        &d.connection,
        &baseline,
        false,
    )?
    else {
        return Ok(None);
    };
    let Treatment::Text(after) = approved.treatment else {
        return Ok(None);
    };
    Ok(Some(ScopedRole {
        witness: RoleWitness {
            decision: d.context,
            connection: d.connection,
            source,
            generation,
            run: approved.run,
        },
        before: effective.text,
        after,
    }))
}
pub fn scoped_role(
    read: &dyn ReadSnapshot,
    ctx: &crate::context::InvocationContext,
    role: crate::settings::catalog::AgentRole,
    phase: &str,
) -> Result<Option<ScopedRole>, StorageError> {
    current_role(&mut Reader::Snapshot(read), ctx, role, phase)
}
pub fn role_still_current(
    tx: &mut dyn WriteTransaction,
    ctx: &crate::context::InvocationContext,
    expected: &RoleWitness,
) -> Result<bool, StorageError> {
    let Some(role) = crate::settings::catalog::AgentRole::parse(expected.decision.role.as_str())
    else {
        return Ok(false);
    };
    Ok(current_role(
        &mut Reader::Write(tx),
        ctx,
        role,
        expected.decision.phase.as_str(),
    )?
    .is_some_and(|v| v.witness == *expected))
}

pub fn matched_approval_in(
    tx: &mut dyn WriteTransaction,
    source: &Id,
    current: &DecisionContext,
    connection: &Id,
    baseline: &Digest,
) -> Result<Option<(usize, ApprovedRevision)>, StorageError> {
    matching(
        &mut Reader::Write(tx),
        source,
        Some(current),
        connection,
        baseline,
        false,
    )
}
