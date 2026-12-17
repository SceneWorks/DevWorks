use super::*;
pub(super) const CANCEL: &str = "optimization/cancel-v1";
const PLAN: &str = "optimization/plan-v1";
pub(super) fn key(i: usize) -> String {
    format!("optimization/step-v1/{i}")
}
pub(super) fn index(actor: &ActorId) -> Result<Id, StorageError> {
    identity("optimization-index", &json!(actor))
}
use devworks_core::services::evals::applicability::evidence_head;
pub(super) fn put(
    tx: &mut dyn WriteTransaction,
    p: &ProjectId,
    id: &Id,
    key: &str,
    body: Value,
) -> Result<(), StorageError> {
    if let Some(old) = tx.evals().eval_evidence(p, id, key)? {
        if body == old {
            return Ok(());
        }
        return Err(StorageError::Busy);
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: p.clone(),
        run_id: id.clone(),
        key: key.into(),
        body,
        calibration: None,
    })
}
pub(super) fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, StorageError> {
    serde_json::from_value(value).map_err(|_| unavailable("Invalid optimization history"))
}
pub(super) fn context(
    worker: &Worker,
    ctx: &InvocationContext,
    run: &Id,
    project: &ProjectId,
) -> InvocationContext {
    HostIngress::new(worker.store.as_ref())
        .context(
            ctx.principal().clone(),
            ctx.principal_kind(),
            run.clone(),
            run.clone(),
            ctx.restore_epoch().clone(),
            ctx.policy_revision().clone(),
        )
        .with_lineage(Some(project.clone()), None, None)
}
pub(super) fn guard(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    p: &ProjectId,
) -> Result<(), StorageError> {
    scope::authorize_tx(tx, ctx)?;
    scope::project_tx(tx, ctx, p)
}
const TICKET: &str = "optimization/estimate-v1";
/// A fresh review gets its own retry key. Losing a Start response can never
/// authorize a duplicate run, even when no model request has happened yet.
pub(super) async fn ticket(
    w: &Worker,
    ctx: &InvocationContext,
    contract: &Contract,
) -> Result<Digest, StorageError> {
    issue_ticket(
        w,
        ctx,
        &contract.request.project,
        hash(contract)?,
        "optimization",
        TICKET,
    )
    .await
}

pub(super) async fn issue_ticket(
    w: &Worker,
    ctx: &InvocationContext,
    project: &ProjectId,
    binding: Digest,
    identity_kind: &'static str,
    key: &'static str,
) -> Result<Digest, StorageError> {
    let ctx = ctx.clone();
    let project = project.clone();
    store::write(&w.store, WriteOptions::command(), move |tx| {
        guard(tx, &ctx, &project)?;
        let estimate = hash((&binding, tx.new_id(devworks_core::ports::IdKind::Operation)))?;
        let run = identity(identity_kind, &json!(estimate))?;
        put(tx, &project, &run, key, json!(binding))?;
        Ok(estimate)
    })
    .await
}
pub(super) async fn start(
    w: &Worker,
    ctx: &InvocationContext,
    contract: Contract,
    materials: &Materials,
    estimate: &Digest,
) -> Result<Id, StorageError> {
    let binding = hash(&contract)?;
    let ctx = ctx.clone();
    let development = materials
        .inputs
        .iter()
        .filter(|i| i.split != Split::Sealed)
        .map(|i| (i.lineage.clone(), i.case.frozen.case_identity()))
        .collect::<Vec<_>>();
    let split_keys = training::split_keys(materials)?;
    let run = identity("optimization", &json!(estimate))?;
    store::write(&w.store, WriteOptions::command(), move |tx| {
        let project = contract.request.project.clone();
        guard(tx, &ctx, &project)?;
        if tx.evals().eval_evidence(&project, &run, TICKET)? != Some(json!(binding)) {
            return Err(unavailable(
                "Estimate changed. Review the current controls before starting.",
            ));
        }
        contract.funding.validate(tx, &ctx)?;
        if tx.running_image() != Some(contract.producer.clone()) {
            return Err(StorageError::ScopeDenied);
        }
        if tx.evals().eval_evidence(&project, &run, PLAN)?.is_some() {
            return Ok(run);
        }
        training::register_splits(tx, &project, &run, &split_keys)?;
        rsi::expose_development(tx, &project, &development)?;
        let deadline = tx
            .now_ms()
            .checked_add(i64::from(contract.request.minutes) * 60_000)
            .ok_or(StorageError::ScopeDenied)?;
        let body = Campaign {
            contract,
            run: run.clone(),
            deadline,
        };
        put(tx, &project, &run, PLAN, json!(body))?;
        let idx = index(ctx.principal())?;
        let (seq, _) = evidence_head(|i| tx.evals().eval_evidence(&project, &idx, &key(i)))?;
        put(tx, &project, &idx, &key(seq + 1), json!(run))?;
        Ok(run)
    })
    .await
}
pub(super) struct Snapshot {
    pub campaign: Campaign,
    pub steps: Vec<Step>,
    pub cancelled: bool,
    pub report: Option<Value>,
}
pub(super) async fn load(
    w: &Worker,
    ctx: &InvocationContext,
    project: &ProjectId,
    run: Option<&Id>,
) -> Result<Option<Snapshot>, StorageError> {
    let (ctx, project, run) = (ctx.clone(), project.clone(), run.cloned());
    store::read(&w.store, move |read| {
        scope::authorize(read, &ctx)?;
        scope::project(read, &ctx, &project)?;
        let db = read.evals();
        let run = match run {
            Some(id) => id,
            None => {
                let idx = index(ctx.principal())?;
                let Some(value) = evidence_head(|i| db.eval_evidence(&project, &idx, &key(i)))?.1
                else {
                    return Ok(None);
                };
                decode(value)?
            }
        };
        snapshot(db, &ctx, project, run)
    })
    .await
}
pub(super) fn snapshot(
    db: &dyn EvalRead,
    ctx: &InvocationContext,
    project: ProjectId,
    run: Id,
) -> Result<Option<Snapshot>, StorageError> {
    let campaign: Campaign = decode(
        db.eval_evidence(&project, &run, PLAN)?
            .ok_or(StorageError::ScopeDenied)?,
    )?;
    let c = &campaign.contract;
    if c.owner != *ctx.principal() || c.request.project != project || run != campaign.run {
        return Err(StorageError::ScopeDenied);
    }
    let mut steps = Vec::new();
    while let Some(v) = db.eval_evidence(&project, &run, &key(steps.len()))? {
        if steps.len() >= usize::from(c.request.generations) + 2 {
            return Err(StorageError::ScopeDenied);
        }
        steps.push(decode(v)?)
    }
    let cancelled = db.eval_evidence(&project, &run, CANCEL)?.is_some();
    let report = if matches!(steps.last(), Some(Step::Confirmed { .. })) {
        db.eval_evidence(&project, &run, "rsi/confirmation-v1")?
    } else {
        None
    };
    Ok(Some(Snapshot {
        campaign,
        steps,
        cancelled,
        report,
    }))
}
pub(super) async fn persist(
    w: &Worker,
    ctx: &InvocationContext,
    s: &Snapshot,
    step: Option<Step>,
) -> Result<(), StorageError> {
    let ctx = ctx.clone();
    let i = s.steps.len();
    let c = s.campaign.clone();
    store::write(&w.store, WriteOptions::command(), move |tx| {
        let p = &c.contract.request.project;
        guard(tx, &ctx, p)?;
        if tx.evals().eval_evidence(p, &c.run, CANCEL)?.is_some() {
            return Ok(());
        }
        match step {
            None => {
                if tx.evals().eval_evidence(p, &c.run, &key(i))?.is_some() {
                    return Err(StorageError::Busy);
                }
                put(tx, p, &c.run, CANCEL, json!(true))
            }
            Some(step) => put(tx, p, &c.run, &key(i), json!(step)),
        }
    })
    .await
}
pub(super) async fn clock(
    w: &Worker,
    ctx: &InvocationContext,
    c: &Campaign,
) -> Result<i64, StorageError> {
    let ctx = ctx.clone();
    let c = c.clone();
    store::write(&w.store, WriteOptions::observed(), move |tx| {
        guard(tx, &ctx, &c.contract.request.project)?;
        c.contract.funding.validate(tx, &ctx)?;
        if tx.running_image() != Some(c.contract.producer) {
            return Err(unavailable(
                "The app build changed. Start a new optimization.",
            ));
        }
        Ok(tx.now_ms())
    })
    .await
}
impl Snapshot {
    pub(super) fn status(&self) -> &str {
        if self.cancelled {
            return "cancelled";
        }
        match self.steps.last() {
            Some(Step::Stop(_) | Step::ValidationRejected { .. }) => "stopped",
            Some(Step::Training(h)) if h.retained.is_none() && self.steps.len() == 1 => "unchanged",
            Some(Step::Confirmed { qualified: true }) => "qualified",
            Some(Step::Confirmed { qualified: false }) => "inconclusive",
            _ => "running",
        }
    }
    pub(super) fn training(&self) -> impl Iterator<Item = &History> {
        self.steps.iter().filter_map(|s| match s {
            Step::Training(h) => Some(h.as_ref()),
            _ => None,
        })
    }
    pub(super) async fn view(
        &self,
        w: &Worker,
        ctx: &InvocationContext,
    ) -> Result<Value, StorageError> {
        let c = &self.campaign.contract;
        let usage = funding::usage(w, ctx).await?;
        let (actor, p, id) = (
            ctx.clone(),
            c.request.project.clone(),
            self.campaign.run.clone(),
        );
        let (adapter_report, (policy_report, policy_plan)) = store::read(&w.store, move |read| {
            scope::authorize(read, &actor)?;
            scope::project(read, &actor, &p)?;
            Ok((
                interaction::latest(read.evals(), &p, &id)?,
                policy_comparison::latest(read.evals(), &p, &id)?,
            ))
        })
        .await?;
        let generation = self.training().count();
        let projected = drive::projection(self, &usage);
        let selected_scope = self.steps.iter().find_map(|s| match s {
            Step::Selection { winner, .. } => winner.scope.as_ref(),
            _ => None,
        });
        let binding = selected_scope
            .map(FrozenScope::binding)
            .transpose()?
            .unwrap_or_else(|| c.scope.clone());
        Ok(
            json!({"adapterComparison":adapter_report,"policyComparison":policy_report,"policyComparisonPlan":policy_plan,"run":self.campaign.run,"status":self.status(),"generation":generation,"history":self.steps.iter().map(|step|match step{Step::Training(h)=>json!(h),_=>json!(step)}).collect::<Vec<_>>(),"usage":usage,"report":self.report,"request":c.request,"scope":{"binding":binding,"eligibility":selected_scope,"route":c.funding.route_binding(),"project":c.request.project,"model":c.request.model,"subject":c.request.subject,"fallback":"approved baseline"},"baseline":c.baseline,"maxCalls":c.max_calls,"estimatedMicroUsd":c.funding.estimated_micro_usd(),"deadlineMs":self.campaign.deadline,"economics":projected}),
        )
    }
}
