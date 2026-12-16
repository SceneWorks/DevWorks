//! A decision is a compare-and-swap on the evidence, live material and scope the
//! owner reviewed. It never edits a role, skill, knowledge item or installed build.
use super::*;
use devworks_core::services::evals::{
    adoption::{self, Change},
    applicability as active, monitor,
    policy::Policy,
};

const DECISION: &str = "optimization/decision-v1";
const REVERT: &str = "optimization/revert-v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub enum ReviewAction {
    Approve,
    Reject,
    Rollback,
}

pub(super) struct Decision {
    pub project: ProjectId,
    pub run: Id,
    pub binding: Digest,
    pub action: ReviewAction,
    pub reason: String,
    pub accept_override: bool,
}

struct Review {
    value: Value,
    change: Change,
    source: Id,
    generation: usize,
    approval: Option<active::ApprovedRevision>,
    binding: Digest,
}

fn selected(s: &Snapshot) -> Result<(&Variant, &Digest), StorageError> {
    if s.status() != "qualified" {
        return Err(StorageError::ScopeDenied);
    }
    match s.steps.as_slice() {
        [
            ..,
            Step::Selection {
                winner, selection, ..
            },
            Step::Confirmed { qualified: true },
        ] => Ok((winner, selection)),
        _ => Err(StorageError::ScopeDenied),
    }
}

fn change(s: &Snapshot) -> Result<Change, StorageError> {
    let (v, _) = selected(s)?;
    let b = &s.campaign.contract.baseline;
    Ok(Change {
        subject: b.subject.clone(),
        source_id: b.id.clone(),
        baseline: Some(b.revision.clone()),
        candidate: v.revision.clone(),
    })
}

fn review(
    db: &dyn EvalRead,
    s: &Snapshot,
    live: Option<(Digest, Value)>,
    image: Option<Digest>,
) -> Result<Review, StorageError> {
    let c = &s.campaign.contract;
    let run = &s.campaign.run;
    let p = &c.request.project;
    let (v, selection) = selected(s)?;
    let (plan, report) = rsi::reviewed(db, p, run)?;
    let change = change(s)?;
    let scope = v.scope.as_ref();
    let scope_binding = scope
        .map(FrozenScope::binding)
        .transpose()?
        .unwrap_or_else(|| c.scope.clone());
    if !report.qualified
        || plan.selection != *selection
        || plan.scope != scope_binding
        || plan.owner != c.owner
        || plan.producer != c.producer
        || plan.measurement_binding != c.measurement
        || plan.policy != hash((&c.request, &c.baseline, &v.revision))?
        || plan.model != c.request.model
        || json!(plan.limits) != json!(c.request.limits)
        || json!(plan.subject) != json!(change)
        || plan.original != c.baseline.revision
    {
        return Err(StorageError::ScopeDenied);
    }
    let managed = c.build.is_some();
    let is_policy = !v.policy.unchanged();
    let source = if is_policy {
        Policy::source()
    } else {
        c.baseline.id.clone()
    };
    let (generation, head) = active::head(db, p, &source)?;
    let decision = db.eval_evidence(p, run, DECISION)?.unwrap_or_default();
    let revert = db.eval_evidence(p, run, REVERT)?;
    let monitor = monitor::latest_optimization(db, p, run)?.unwrap_or_default();
    let owned = head
        .as_ref()
        .is_some_and(|a| a.run == *run && a.candidate.as_ref() == Some(&v.revision))
        && decision["revision"].as_u64() == Some(generation as u64);
    let status = if managed {
        "managed"
    } else if revert.is_some() {
        "reverted"
    } else if decision["action"] == "Reject" {
        "rejected"
    } else if owned {
        "active"
    } else if !decision.is_null() {
        "superseded"
    } else {
        "pending"
    };
    let mut approval = None;
    let mut assessment = Value::Null;
    let mut delivery = None;
    if let Some((baseline, eval)) = live {
        assessment = eval;
        delivery = Some(baseline.clone());
        if let Some(groups) = scope.filter(|s| {
            !s.groups.is_empty()
                && s.groups
                    .iter()
                    .all(|g| g.project == *p && g.model == c.request.model)
        }) && c.baseline.owner_binding.as_ref() == Some(&baseline)
            && !managed
            && image.as_ref() == Some(&c.producer)
            && c.baseline.treatment(v.replacement.as_deref(), v.policy)? == v.revision
        {
            let (baseline, treatment) = match (&v.replacement, is_policy) {
                (Some(text), false) => (baseline, active::Treatment::Text(text.clone())),
                (None, true) => (
                    Policy::baseline(),
                    active::Treatment::Policy(json!(v.policy)),
                ),
                _ => return Err(StorageError::ScopeDenied),
            };
            approval = Some(active::ApprovedRevision {
                candidate: Some(v.revision.clone()),
                run: run.clone(),
                scope: groups.clone(),
                build: c.producer.clone(),
                route: c.funding.route_binding(),
                baseline,
                treatment,
            });
        }
    }
    let can_approve = status == "pending" && head.is_none() && approval.is_some();
    let can_rollback = status == "active"
        && approval.is_some()
        && json!(head) == json!(approval)
        && decision["delivery"] == json!(delivery)
        && monitor["confounded"] != true;
    let reason = if let Some(r) = &revert {
        r["reason"].clone()
    } else if managed {
        json!("Use the managed update review. Installation and restart require their own checks.")
    } else if status == "pending" && !can_approve {
        json!(
            "Check the installed baseline, active approval, build and deployment scope. This result cannot replace an active revision."
        )
    } else if status == "active" && !can_rollback {
        json!(
            "A change or confounding prevents a safe rollback. Check the current baseline and monitoring evidence."
        )
    } else {
        decision["reason"].clone()
    };
    let mut value = json!({"run":run,"project":p,"status":status,"subject":c.request.subject,
        "baseline":c.baseline,"candidate":v,"scope":{"eligibility":scope,"binding":scope_binding,
        "route":c.funding.route_binding(),"build":c.producer,"fallback":"approved baseline"},
        "limits":c.request.limits,"report":report,"review":assessment,"monitor":monitor,"reason":reason,
        "canRollback":can_rollback,"canApprove":can_approve,"managedProposal":managed.then_some(&c.request.source),
        "decision":decision,"rollback":revert,"delivery":delivery});
    let binding = hash((&value, generation, &head, &image))?;
    value["binding"] = json!(binding);
    Ok(Review {
        value,
        change,
        source,
        generation,
        approval,
        binding,
    })
}

fn read_one(
    read: &dyn ReadSnapshot,
    ctx: &InvocationContext,
    p: &ProjectId,
    run: Id,
) -> Result<Option<Value>, StorageError> {
    let s = snapshot(read.evals(), ctx, p.clone(), run)?.ok_or(StorageError::ScopeDenied)?;
    if s.status() != "qualified" {
        return Ok(None);
    }
    let live = if s.campaign.contract.build.is_some() {
        None
    } else {
        match adoption::optimization::review(read, p, &change(&s)?) {
            Err(StorageError::ScopeDenied | StorageError::ViewUnavailable) => None,
            other => Some(other?),
        }
    };
    Ok(Some(
        review(read.evals(), &s, live, read.running_image())?.value,
    ))
}

pub(super) async fn list(
    w: &Worker,
    ctx: InvocationContext,
    p: ProjectId,
) -> Result<Value, StorageError> {
    store::read(&w.store, move |read| {
        scope::authorize(read, &ctx)?;
        scope::project(read, &ctx, &p)?;
        let idx = index(ctx.principal())?;
        let db = read.evals();
        let (n, _) = active::evidence_head(|i| db.eval_evidence(&p, &idx, &key(i)))?;
        let mut rows = vec![];
        for i in (1..=n).rev() {
            let id = decode(
                db.eval_evidence(&p, &idx, &key(i))?
                    .ok_or(StorageError::ScopeDenied)?,
            )?;
            if let Some(row) = read_one(read, &ctx, &p, id)? {
                rows.push(row);
            }
        }
        Ok(Value::Array(rows))
    })
    .await
}

pub(super) async fn decide(
    w: &Worker,
    ctx: InvocationContext,
    d: Decision,
) -> Result<Value, StorageError> {
    let Decision {
        project: p,
        run,
        binding,
        action,
        reason,
        accept_override,
    } = d;
    let reason = reason.trim();
    if reason.is_empty()
        || reason.len() > 4096
        || (accept_override && action != ReviewAction::Approve)
    {
        return Err(StorageError::ScopeDenied);
    }
    let reason = reason.to_owned();
    let actor = ctx.clone();
    let project = p.clone();
    let id = run.clone();
    store::write(&w.store,WriteOptions::command(),move|tx|{
        guard(tx,&actor,&project)?;
        let s=snapshot(tx.evals(),&actor,project.clone(),id.clone())?.ok_or(StorageError::ScopeDenied)?;
        let c=&s.campaign.contract;
        if c.build.is_some(){return Err(StorageError::ScopeDenied);}
        let current=match adoption::optimization::review_in(tx,&project,&change(&s)?) {
            Err(StorageError::ScopeDenied|StorageError::ViewUnavailable) if action==ReviewAction::Reject=>None,
            other=>Some(other?),
        };
        let image=tx.running_image();
        let reviewed=review(tx.evals(),&s,current,image)?;
        let row=&reviewed.value;
        if reviewed.binding!=binding {return Err(StorageError::Busy);}
        let mut receipt=json!({"action":action,"reason":reason,"binding":binding,"actor":actor.principal(),
            "acceptedOverride":accept_override,"delivery":row["delivery"],"at":tx.now_ms()});
        if action==ReviewAction::Reject {
            if row["status"]!="pending"{return Err(StorageError::ScopeDenied);}
            adoption::check_optimization_control(tx,&actor)?;
            return put(tx,&project,&id,DECISION,receipt);
        }
        if action==ReviewAction::Rollback {
            if row["canRollback"]!=true {return Err(StorageError::ScopeDenied);}
            c.funding.validate_control(tx,&actor)?;
            active::append(tx,&project,&reviewed.source,reviewed.generation,None)?;
            return put(tx,&project,&id,REVERT,receipt);
        }
        if row["canApprove"]!=true {return Err(StorageError::ScopeDenied);}
        c.funding.validate(tx,&actor)?;
        let approval=reviewed.approval.ok_or(StorageError::ScopeDenied)?;
        let evaluation=&row["review"];
        let rationale=adoption::decision_reason(evaluation,&reason,accept_override).ok_or(StorageError::ScopeDenied)?;
        active::append(tx,&project,&reviewed.source,reviewed.generation,Some(&approval))?;
        let revision=reviewed.generation+1;
        receipt["revision"]=json!(revision);
        receipt["evaluation"]=json!(evaluation["binding"]);
        receipt["rationale"]=json!(rationale);
        put(tx,&project,&id,DECISION,receipt)?;
        let mut evidence=evaluation["subjects"][0].clone();
        evidence["optimization"]=json!({"run":id,"source":reviewed.source,"revision":revision,
            "scope":approval.scope,"route":approval.route,"build":approval.build,"limits":c.request.limits,
            "baseline":approval.baseline,"measurement":c.measurement,"suite":c.request.suite,
            "suiteRevision":c.request.revision,"acceptedOverride":accept_override,"binding":binding});
        adoption::record_optimization(tx,actor.principal(),&project,&reviewed.change,evidence)
    }).await?;
    store::read(&w.store, move |read| {
        scope::authorize(read, &ctx)?;
        scope::project(read, &ctx, &p)?;
        read_one(read, &ctx, &p, run)?.ok_or(StorageError::ScopeDenied)
    })
    .await
}
