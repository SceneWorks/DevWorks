//! A campaign binds one routed model and tariff for every physical attempt.
use super::{
    Quote, Request, Spending, active_revision, covered_spending, quote, selection_in, usage_session,
};
use crate::{
    context::{InvocationContext, PrincipalKind},
    ports::{storage::*, usage::CostClassification},
    protocol::{ActorId, OperationId, Revision, StoreId},
    services::{router::InferenceRouter, usage::accounting},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Funding {
    pub request: Request,
    quote: Quote,
    owner: ActorId,
    store: StoreId,
    restore_epoch: i64,
    policy_revision: Revision,
    project_epoch: i64,
    suite_content: String,
    max_attempts: u32,
    // Notify the advancing owner even when dispatch rolls its transaction back.
    // Authoritative balances always come from the persisted attempt journal.
    #[serde(skip)]
    exhausted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    estimated_micro_usd: i64,
}

impl Funding {
    pub fn prepare(
        read: &dyn ReadSnapshot,
        router: &InferenceRouter,
        ctx: &InvocationContext,
        request: Request,
        max_attempts: u32,
    ) -> Result<Self, StorageError> {
        request.check()?;
        if max_attempts == 0 || request.limit_micro_usd.is_none() {
            return Err(StorageError::InvalidRecord(
                "Campaign needs physical call and spending limits".into(),
            ));
        }
        if ctx.project_id() != Some(&request.project_id)
            || ctx.root_id().is_some()
            || ctx.assignment_id().is_some()
            || ctx.principal_kind() != PrincipalKind::Human
            || read.actors().actor_kind(ctx.principal())? != Some(PrincipalKind::Human)
            || ctx.store_id() != &read.stamp().store_id
            || ctx.restore_epoch().get() != read.stamp().restore_epoch
        {
            return Err(StorageError::ScopeDenied);
        }
        let project = read
            .projects()
            .project(&request.project_id)?
            .filter(|p| p.lifecycle == ACTIVE)
            .ok_or(StorageError::ScopeDenied)?;
        let suite = super::selection(read.instructions(), read.packages(), &request)?;
        let quote = quote(read, router, &request.model_id, request.max_tokens)?;
        let estimated_micro_usd = quote
            .cost
            .filter(|cost| *cost >= 0 && quote.complete)
            .and_then(|cost| cost.checked_mul(i64::from(max_attempts)))
            .ok_or_else(|| {
                StorageError::InvalidRecord("Campaign needs a complete bounded price".into())
            })?;
        Ok(Self {
            request,
            quote,
            owner: ctx.principal().clone(),
            store: ctx.store_id().clone(),
            restore_epoch: ctx.restore_epoch().get(),
            policy_revision: ctx.policy_revision().clone(),
            project_epoch: project.archive_epoch,
            suite_content: suite.revision.content_digest,
            max_attempts,
            exhausted: Default::default(),
            estimated_micro_usd,
        })
    }

    pub fn route_binding(&self) -> crate::services::evals::applicability::RouteBinding {
        let quote = &self.quote;
        crate::services::evals::applicability::RouteBinding {
            model: quote.model.clone(),
            model_revision: quote.model_revision,
            connection: quote.connection.clone(),
            connection_revision: quote.connection_revision,
            account_revision: quote.account_revision,
        }
    }

    pub fn exhausted(&self) -> bool {
        self.exhausted.load(std::sync::atomic::Ordering::Acquire)
    }
    pub fn estimated_micro_usd(&self) -> i64 {
        self.estimated_micro_usd
    }

    pub fn validate(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<(), StorageError> {
        self.validate_control(tx, ctx)?;
        self.quote.recheck_price(tx)
    }

    pub fn validate_control(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
    ) -> Result<(), StorageError> {
        if ctx.principal_kind() != PrincipalKind::Human
            || ctx.principal() != &self.owner
            || ctx.project_id() != Some(&self.request.project_id)
            || ctx.root_id().is_some()
            || ctx.assignment_id().is_some()
            || ctx.policy_revision() != &self.policy_revision
            || ctx.store_id() != &self.store
            || tx.store().store_id != self.store
            || ctx.restore_epoch().get() != self.restore_epoch
            || tx.store().restore_epoch != self.restore_epoch
            || tx.actors().actor_kind(&self.owner)? != Some(PrincipalKind::Human)
            || !tx
                .projects()
                .project(&self.request.project_id)?
                .is_some_and(|p| p.lifecycle == ACTIVE && p.archive_epoch == self.project_epoch)
        {
            return Err(StorageError::ScopeDenied);
        }
        let (item, revision) = active_revision(tx.instructions(), &self.request)?;
        if revision.content_digest != self.suite_content {
            return Err(StorageError::ScopeDenied);
        }
        if item.origin == InstructionOrigin::Package {
            selection_in(tx.packages(), &self.request, item, revision)?;
        }
        crate::services::conventions::control::check(
            tx,
            ctx,
            &OperationId(ctx.invocation_id().clone()),
            &[],
            None,
        )?;
        self.quote.recheck_route(tx)
    }

    pub fn authorize_attempt(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.validate(tx, ctx)?;
        let session = usage_session(ctx.invocation_id());
        let bound = accounting::snapshot(attempt)?;
        if attempt.session_id.as_ref() != Some(&session)
            || attempt.project_id.as_ref() != ctx.project_id()
            || attempt.actor_id != self.owner
            || !self.quote.matches(&bound)
            || tx.store().boot_id.as_ref() != Some(&bound.admitted_boot_id)
        {
            return Err(StorageError::ScopeDenied);
        }
        let spending =
            covered_spending(tx.usage(), &session, attempt)?.ok_or(StorageError::ScopeDenied)?;
        if !within_limits(
            &spending,
            self.max_attempts,
            self.request
                .limit_micro_usd
                .ok_or(StorageError::ScopeDenied)?,
            bound.quote.classification == CostClassification::LocalFree,
        ) {
            self.exhausted
                .store(true, std::sync::atomic::Ordering::Release);
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }
}

fn within_limits(spending: &Spending, attempts: u32, limit: i64, free: bool) -> bool {
    spending.attempts <= i64::from(attempts)
        && (free
            || i128::from(spending.spent) - i128::from(spending.current_spent) < i128::from(limit))
        && i128::from(spending.spent) + i128::from(spending.reserved) <= i128::from(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn includes_previous_failures_reservations_and_current_paid_attempt_at_cap() {
        let mut s = Spending {
            attempts: 2,
            spent: 6,
            reserved: 4,
            current_spent: 0,
            current_reservation: 4,
        };
        assert!(within_limits(&s, 2, 10, false));
        assert!(!within_limits(&s, 1, 10, false));
        assert!(!within_limits(&s, 2, 9, false));
        s.spent = 10;
        s.reserved = 0;
        assert!(!within_limits(&s, 2, 10, false));
        s.current_spent = 4;
        assert!(within_limits(&s, 2, 10, false));
    }
    #[test]
    fn free_attempts_can_run_with_zero_funding_but_still_consume_calls() {
        let s = Spending {
            attempts: 1,
            spent: 0,
            reserved: 0,
            current_spent: 0,
            current_reservation: 0,
        };
        assert!(within_limits(&s, 1, 0, true));
        assert!(!within_limits(&s, 0, 0, true));
        assert!(!within_limits(&s, 1, 0, false));
    }
}
