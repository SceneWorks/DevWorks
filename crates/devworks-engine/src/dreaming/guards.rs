//! Check the exact preplanned action against the live sweep and its own durable results.
use super::invalid;
use crate::guarded_tools::{BoundPlan, GuardCondition, GuardStep};
use devworks_core::{
    context::InvocationContext,
    ports::storage::{Cancellation, DreamActionRow, DreamRunRow, StorageError, WriteTransaction},
    protocol::{
        Id,
        provider::{ArtifactRef, CompleteToolCall},
    },
    services::dreaming::SweepLease,
};
use serde_json::{Value, json};

pub(super) fn action_id(logical: &Id, call: &CompleteToolCall) -> Result<Id, StorageError> {
    let identity = json!([logical, call.call.ordinal, call.call.native_call_id]);
    Id::new(format!(
        "dream-action-{}",
        devworks_core::fingerprint::sha256_hex(identity.to_string().as_bytes())
    ))
    .map_err(|_| invalid("invalid action identity"))
}
#[derive(Clone)]
pub(super) struct DreamGuard {
    step: Option<GuardStep>,
    prior: Option<Id>,
    logical: Id,
    ctx: InvocationContext,
    call: CompleteToolCall,
    result: Option<ArtifactRef>,
    cancellation: Cancellation,
}
impl DreamGuard {
    pub fn bind(
        plan: &BoundPlan,
        logical: &Id,
        result: Option<ArtifactRef>,
        ctx: &InvocationContext,
        call: &CompleteToolCall,
        cancellation: &Cancellation,
    ) -> Result<Self, StorageError> {
        let bound = plan.bound(call);
        Ok(Self {
            step: bound.map(|(s, _)| s.clone()),
            prior: bound
                .and_then(|(_, p)| p)
                .map(|p| action_id(logical, p))
                .transpose()?,
            logical: logical.clone(),
            ctx: ctx.clone(),
            call: call.clone(),
            result,
            cancellation: cancellation.clone(),
        })
    }
    pub fn evidence(&self, ran: bool) -> Value {
        json!({"request":self.logical,"decision":self.result,"call":self.call.call,"arguments":self.call.arguments,"step":self.step,"prerequisiteAction":self.prior,"avoidedModelDecision":ran && self.prior.is_some()})
    }
    pub fn refuse(
        &self,
        tx: &mut dyn WriteTransaction,
        lease: &SweepLease,
        row: &DreamRunRow,
        action: &Id,
        args: &Value,
    ) -> Result<Option<DreamActionRow>, StorageError> {
        if self.cancellation.is_cancelled() {
            return Err(StorageError::Cancelled);
        }
        let checkpoint = row.checkpoint.as_ref().ok_or(StorageError::ScopeDenied)?;
        let request = checkpoint
            .request
            .as_ref()
            .ok_or(StorageError::ScopeDenied)?;
        if request.logical_id != self.logical
            || request.attempt_id.as_ref() != Some(&self.call.call.attempt_id)
            || request.result != self.result
        {
            return Err(StorageError::ScopeDenied);
        }
        let allowed = self.step.is_some()
            && crate::guard_policy::enabled_in(tx, &self.ctx, &self.call.call.attempt_id.0)?
            && lease.settings_current(tx, row)?
            && !checkpoint.usage_uncertain
            && checkpoint.turn <= row.policy.max_turns
            && checkpoint
                .input_tokens
                .saturating_add(checkpoint.output_tokens)
                <= u64::from(row.policy.max_tokens)
            && tx.now_ms().saturating_sub(row.started_at_ms) < i64::from(row.policy.max_elapsed_ms)
            && row
                .policy
                .max_micro_usd
                .is_none_or(|cap| checkpoint.priced_micro_usd <= cap);
        let matches = if allowed {
            match (
                self.step.as_ref().and_then(|s| s.when.as_ref()),
                self.prior.as_ref(),
            ) {
                (None, None) => true,
                (Some(cond), Some(id)) => {
                    let prior = tx.dreaming()?.dream_action(&row.id, id)?;
                    prior.is_some_and(|a| {
                        let action = &a.action;
                        if action["guardedDecision"]["request"] != json!(self.logical)
                            || action["result"].get("error").is_some()
                        {
                            return false;
                        }
                        match cond {
                            GuardCondition::Completed { .. } => true,
                            GuardCondition::TrailMatch { .. } => {
                                self.step
                                    .as_ref()
                                    .is_some_and(|s| s.tool == "dream_work_trail")
                                    && trail_matches(action, args)
                            }
                            GuardCondition::OperationSucceeded { .. } => false,
                        }
                    })
                }
                _ => false,
            }
        } else {
            false
        };
        if matches {
            return Ok(None);
        }
        let record = json!({"tool":self.step.as_ref().map(|s| &s.tool),"result":{"error":"GuardedConditionUnmet"},"guardedDecision":self.evidence(false)});
        tx.dreaming()?
            .put_dream_action(&row.id, row.generation, action, &record)
            .map(Some)
    }
}
fn trail_matches(action: &Value, args: &Value) -> bool {
    action["tool"] == "dream_work_trail"
        && args["detail"] == "full"
        && args["expected_hash"]
            .as_str()
            .is_some_and(|s| s.len() == 64)
        && args["id"].is_string()
        && args["kind"].is_string()
        && args.get("cursor").is_none()
        && action["result"]["items"].as_array().is_some_and(|items| {
            items.iter().any(|i| {
                i["kind"] == args["kind"]
                    && i["id"] == args["id"]
                    && i["content_hash"] == args["expected_hash"]
            })
        })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarded_trail_requires_exact_kind_id_and_hash() {
        let hash = "a".repeat(64);
        let item = json!({"tool":"dream_work_trail","result":{"items":[{"kind":"item","id":"a","content_hash":hash}]}});
        let mut args = json!({"kind":"item","id":"a","expected_hash":hash,"detail":"full"});
        assert!(trail_matches(&item, &args));
        args["id"] = json!("b");
        assert!(!trail_matches(&item, &args));
    }
}
