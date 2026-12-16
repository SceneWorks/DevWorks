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
    fn evals(&mut self) -> &dyn EvalRead {
        match self {
            Self::Snapshot(s) => s.evals(),
            Self::Write(tx) => tx.evals(),
        }
    }
}
fn resolve_current(
    mut read: Reader<'_>,
    source: &Id,
    current: Option<&DecisionContext>,
    connection: &Id,
    baseline: &Digest,
    explicit_choice: bool,
) -> Result<Option<Treatment>, StorageError> {
    let Some(current) = current.filter(|_| !explicit_choice) else {
        return Ok(None);
    };
    let Some(a) = head(read.evals(), &current.project, source)?.1 else {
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
        Ok(Some(a.treatment))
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
    resolve_current(
        Reader::Write(tx),
        source,
        current,
        connection,
        baseline,
        explicit_choice,
    )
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
    resolve_current(
        Reader::Snapshot(read),
        source,
        current,
        connection,
        baseline,
        explicit_choice,
    )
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

fn decision(
    mut read: Reader<'_>,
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
    let phase = match (phase, role) {
        (Some(phase), _) => phase,
        (None, AgentRole::Worker) => "implementation",
        _ => return Ok(None),
    };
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
    decision(Reader::Snapshot(read), ctx, phase)
}
pub fn assignment_decision_in(
    tx: &mut dyn WriteTransaction,
    ctx: &crate::context::InvocationContext,
    phase: Option<&str>,
) -> Result<Option<NativeDecision>, StorageError> {
    decision(Reader::Write(tx), ctx, phase)
}
