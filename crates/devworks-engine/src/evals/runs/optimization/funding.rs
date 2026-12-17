//! Budget custody for routed, text-only campaign inference.
use super::super::{Worker, unavailable};
use crate::{mcp_sampling::McpSampling, package_host::inference::evaluation_grant, store};
use devworks_core::{
    context::{InvocationContext, PrincipalKind},
    ports::{
        mcp::{SamplingCall, SamplingMessage, SamplingRefusal},
        storage::*,
    },
    protocol::{Id, OperationId, records::EvalSuiteRunUsage},
    services::{evals::runs, usage::host::AttemptCustody},
};
pub(super) use runs::funding::Funding;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

pub(super) async fn quote(
    worker: &Worker,
    ctx: &InvocationContext,
    request: runs::Request,
    max_attempts: u32,
) -> Result<Funding, StorageError> {
    let router = worker
        .live
        .get()
        .ok_or(StorageError::ViewUnavailable)?
        .router
        .clone();
    let ctx = ctx.clone();
    store::read(&worker.store, move |read| {
        Funding::prepare(read, &router, &ctx, request, max_attempts)
    })
    .await
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Class {
    Proposal,
    Trial,
    Judging,
}

fn class_key(attempt: &Id) -> String {
    format!("optimization/attempt-class/{}", attempt.as_str())
}

pub(super) fn trial_custody_claimed(
    evals: &dyn EvalRead,
    project: &devworks_core::protocol::ProjectId,
    run: &Id,
    attempt: &Id,
) -> Result<bool, StorageError> {
    Ok(evals.eval_evidence(project, run, &class_key(attempt))? == Some(json!(Class::Trial)))
}

struct CampaignCustody {
    owner: InvocationContext,
    funding: Funding,
    training_dataset: Option<Id>,
    producer: Option<devworks_core::protocol::provider::Digest>,
    deadline_ms: i64,
    class: Class,
    cancel: Cancellation,
}

impl CampaignCustody {
    fn active(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if self.cancel.is_cancelled()
            || tx.now_ms() >= self.deadline_ms
            || tx
                .evals()
                .eval_evidence(
                    &self.funding.request.project_id,
                    self.owner.invocation_id(),
                    "optimization/cancel-v1",
                )?
                .is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
    fn check(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.active(tx)?;
        if let Some(producer) = &self.producer {
            crate::evals::scope::authorize_tx(tx, &self.owner)?;
            crate::evals::scope::project_tx(tx, &self.owner, &self.funding.request.project_id)?;
            if tx.running_image().as_ref() != Some(producer) {
                return Err(StorageError::ScopeDenied);
            }
        }
        if let Some(id) = &self.training_dataset {
            let p = &self.funding.request.project_id;
            crate::evals::scope::authorize_tx(tx, &self.owner)?;
            crate::evals::scope::project_tx(tx, &self.owner, p)?;
            let grant = super::training::approval(tx.evals(), &self.owner, p, id)?
                .ok_or(StorageError::ScopeDenied)?;
            grant.validate_project(tx.projects(), p)?;
            grant.active_suite(tx.instructions())?;
            if super::training::route(attempt)? != grant.route
                || tx.running_image() != Some(grant.producer)
            {
                return Err(StorageError::ScopeDenied);
            }
        }

        self.funding.authorize_attempt(tx, &self.owner, attempt)
    }
}

impl AttemptCustody for CampaignCustody {
    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)?;
        let project = &self.funding.request.project_id;
        let run = self.owner.invocation_id();
        let key = class_key(&attempt.attempt_id);
        let class = json!(self.class);
        if let Some(previous) = tx.evals().eval_evidence(project, run, &key)? {
            return if previous == class {
                Ok(())
            } else {
                Err(StorageError::ScopeDenied)
            };
        }
        // Commit the class with admission. All amounts, including failed attempts,
        // come directly from the provider's existing physical usage journal.
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: project.clone(),
            run_id: run.clone(),
            key,
            body: class,
            calibration: None,
        })
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)
    }
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.check(tx, attempt)
    }
}

pub(super) fn custody(
    ctx: &InvocationContext,
    funding: &Funding,
    deadline_ms: i64,
    class: Class,
    cancel: &Cancellation,
) -> Arc<dyn AttemptCustody> {
    scoped_custody(ctx, funding, deadline_ms, class, cancel, None)
}

pub(super) fn comparison_custody(
    ctx: &InvocationContext,
    campaign: &super::Campaign,
    cancel: &Cancellation,
) -> Arc<dyn AttemptCustody> {
    Arc::new(CampaignCustody {
        training_dataset: None,
        producer: Some(campaign.contract.producer.clone()),
        owner: ctx.clone(),
        funding: campaign.contract.funding.clone(),
        deadline_ms: campaign.deadline,
        class: Class::Trial,
        cancel: cancel.clone(),
    })
}
pub(super) fn scoped_custody(
    ctx: &InvocationContext,
    funding: &Funding,
    deadline_ms: i64,
    class: Class,
    cancel: &Cancellation,
    training_dataset: Option<Id>,
) -> Arc<dyn AttemptCustody> {
    Arc::new(CampaignCustody {
        training_dataset,
        producer: None,
        owner: ctx.clone(),
        funding: funding.clone(),
        deadline_ms,
        class,
        cancel: cancel.clone(),
    })
}

#[allow(
    clippy::too_many_arguments,
    reason = "The exact request, budget and owner must be bound before sampling"
)]
pub(super) async fn propose(
    worker: &Worker,
    ctx: &InvocationContext,
    funding: &Funding,
    deadline_ms: i64,
    request_id: Id,
    system: String,
    prompt: String,
    cancel: &Cancellation,
) -> Result<String, StorageError> {
    if cancel.is_cancelled() {
        return Err(StorageError::Cancelled);
    }
    let guard = Arc::new(CampaignCustody {
        training_dataset: None,
        producer: None,
        owner: ctx.clone(),
        funding: funding.clone(),
        deadline_ms,
        class: Class::Proposal,
        cancel: cancel.clone(),
    });
    let check = guard.clone();
    store::write(&worker.store, WriteOptions::host_state(), move |tx| {
        check.active(tx)?;
        check.funding.validate(tx, &check.owner)
    })
    .await?;
    let live = worker.live.get().ok_or(StorageError::ViewUnavailable)?;
    let (store, owner) = (worker.store.clone(), ctx.clone());
    let grant = tokio::task::spawn_blocking(move || {
        evaluation_grant(
            store.as_ref(),
            &owner,
            &OperationId(owner.invocation_id().clone()),
        )
    })
    .await
    .map_err(|_| StorageError::ViewUnavailable)?
    .map_err(|_| StorageError::ScopeDenied)?;
    let call = SamplingCall {
        ordinal: 1,
        messages: vec![SamplingMessage {
            assistant: false,
            text: prompt,
        }],
        system_prompt: Some(system),
        max_tokens: funding.request.max_tokens,
        temperature: None,
        stop_sequences: vec![],
    };
    let sampler = McpSampling::for_evaluation(
        worker.store.clone(),
        worker.artifacts.clone(),
        live.providers.clone(),
        live.router.clone(),
        request_id.clone(),
        funding.request.model_id.clone(),
    )
    .with_evaluation_custody(Some(guard.clone()));
    let (result, attempt, binding) = sampler
        .sample_with_attempt(&grant, &call, Some(cancel.clone()))
        .await
        .map_err(|err| {
            if cancel.is_cancelled() {
                return StorageError::Cancelled;
            }
            match err {
                SamplingRefusal::Unauthorized(_) => StorageError::ScopeDenied,
                SamplingRefusal::InvalidRequest(s) | SamplingRefusal::Failed(s) => unavailable(s),
            }
        })?;
    let attempt = attempt.ok_or(StorageError::ScopeDenied)?.0;
    store::write(&worker.store, WriteOptions::host_state(), move |tx| {
        // Recorded results bypass transport custody. Check the same campaign and class before releasing the text.
        guard.active(tx)?;
        guard.funding.validate(tx, &guard.owner)?;
        let project = &guard.funding.request.project_id;
        let run = guard.owner.invocation_id();
        let row = tx
            .usage()
            .inference_attempt(&attempt)?
            .ok_or(StorageError::ScopeDenied)?;
        if row.request_id != request_id
            || row.session_id != Some(runs::usage_session(run))
            || row.actor_id != *guard.owner.principal()
            || row.project_id.as_ref() != Some(project)
            || binding.model_id != guard.funding.request.model_id
            || row.catalog_model_id != binding.model_id
            || tx
                .evals()
                .eval_evidence(project, run, &class_key(&attempt))?
                != Some(json!(Class::Proposal))
        {
            return Err(StorageError::ScopeDenied);
        }
        if result.truncated {
            return Err(unavailable("The proposer reached its output limit."));
        }
        Ok(result.text)
    })
    .await
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ClassUsage {
    pub attempts: i64,
    pub spent_micro_usd: i64,
    pub reserved_micro_usd: i64,
    pub monetary_incomplete_attempts: i64,
    pub unknown_tail_attempts: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CampaignUsage {
    pub totals: EvalSuiteRunUsage,
    pub by_class: BTreeMap<Class, ClassUsage>,
}

pub(super) async fn usage(
    worker: &Worker,
    ctx: &InvocationContext,
) -> Result<CampaignUsage, StorageError> {
    let owner = ctx.clone();
    store::read(&worker.store, move |read| {
        let project = owner.project_id().ok_or(StorageError::ScopeDenied)?;
        if owner.store_id() != &read.stamp().store_id
            || owner.restore_epoch().get() != read.stamp().restore_epoch
            || owner.principal_kind() != PrincipalKind::Human
            || read.actors().actor_kind(owner.principal())? != Some(PrincipalKind::Human)
            || !read
                .projects()
                .project(project)?
                .is_some_and(|p| p.lifecycle == ACTIVE)
        {
            return Err(StorageError::ScopeDenied);
        }
        let run = owner.invocation_id();
        let session = runs::usage_session(run);
        let mut by_class = BTreeMap::<Class, ClassUsage>::new();
        let totals = runs::usage_summary(read.usage(), &session)?;
        let mut after = None;
        loop {
            let page = read
                .usage()
                .task_attempts(None, &session, after.as_ref(), 128)?;
            let more = page.len() == 128;
            after = page.last().map(|a| a.attempt_id.clone());
            for a in page {
                if a.actor_id != *owner.principal()
                    || a.project_id.as_ref() != Some(project)
                    || a.session_id.as_ref() != Some(&session)
                {
                    return Err(StorageError::ScopeDenied);
                }
                let tag = read
                    .evals()
                    .eval_evidence(project, run, &class_key(&a.attempt_id))?
                    .ok_or(StorageError::ScopeDenied)?;
                let class = serde_json::from_value(tag)
                    .map_err(|_| unavailable("Invalid campaign expense class"))?;
                let b = read
                    .usage()
                    .attempt_balance(&a.attempt_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                let entry = by_class.entry(class).or_default();
                entry.attempts += 1;
                entry.spent_micro_usd = entry
                    .spent_micro_usd
                    .checked_add(b.priced_micro_usd.unwrap_or_default())
                    .ok_or_else(|| unavailable("Campaign cost overflow"))?;
                entry.reserved_micro_usd = entry
                    .reserved_micro_usd
                    .checked_add(b.reserved_micro_usd.unwrap_or_default())
                    .ok_or_else(|| unavailable("Campaign reservation overflow"))?;
                entry.monetary_incomplete_attempts += i64::from(
                    !b.monetary_complete && a.state != AttemptState::CancelledBeforeDispatch,
                );
                entry.unknown_tail_attempts += i64::from(b.unknown_tail);
            }
            if !more {
                break;
            }
        }
        Ok(CampaignUsage { totals, by_class })
    })
    .await
}
