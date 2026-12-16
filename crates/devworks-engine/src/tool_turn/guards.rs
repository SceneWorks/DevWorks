//! Admission and evidence for conditional calls, fenced by the ordinary dispatch marker.
use super::*;
use crate::guarded_tools::{BoundPlan, GuardCondition, GuardStep};
use devworks_core::protocol::EventId;

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

pub(super) struct DispatchOwner(String);
impl DispatchOwner {
    pub fn claim(store: &StoreId, session: &Id, key: &ToolCallKey) -> Result<Self, StorageError> {
        let identity = json!([store, session, key]).to_string();
        if !IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(identity.clone())
        {
            return Err(StorageError::Busy);
        }
        Ok(Self(identity))
    }
}
impl Drop for DispatchOwner {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}
#[derive(Clone)]
pub(super) struct GuardedCall {
    pub step: GuardStep,
    pub prerequisite: Option<CompleteToolCall>,
    earlier: Vec<ToolCallKey>,
    pub recovered_after_stop: bool,
    pub decision: EventId,
    pub epoch: i64,
    pub start: i64,
}

pub(super) enum Decision {
    Allow,
    Refuse(&'static str),
    Wait,
}

fn receipt_id(session: &Id, key: &ToolCallKey) -> EventId {
    EventId(
        Id::new(sha256_hex(
            json!(["guardedToolReceipt", session, key])
                .to_string()
                .as_bytes(),
        ))
        .expect("digest identity"),
    )
}

impl GuardedCall {
    pub fn from_event(
        plan: BoundPlan,
        event: &EventRecord,
        call: &CompleteToolCall,
    ) -> Option<Self> {
        let (step, prerequisite) = plan.bound(call)?;
        let binding: NativeBinding =
            serde_json::from_value(event.payload["binding"].clone()).ok()?;
        let BoundPlan::Valid { calls, .. } = &plan else {
            return None;
        };
        Some(Self {
            earlier: calls
                .iter()
                .take_while(|c| *c != call)
                .map(|c| c.call.clone())
                .collect(),
            recovered_after_stop: false,
            step: step.clone(),
            prerequisite: prerequisite.cloned(),
            decision: event.id.clone(),
            epoch: binding.context_epoch.get(),
            start: event.payload["turnStartSequence"].as_i64()?,
        })
    }

    pub fn check(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        session: &StoredSession,
        call: &ToolCallKey,
    ) -> Result<Decision, StorageError> {
        use Decision::*;
        if session.context_epoch != self.epoch
            || !crate::guard_policy::enabled_in(tx, ctx, &call.attempt_id.0)?
        {
            return Ok(Refuse("guarded_policy_or_epoch_changed"));
        }
        let Some(attempt) = tx.usage().inference_attempt(&call.attempt_id.0)? else {
            return Err(StorageError::ScopeDenied);
        };
        if attempt.state != AttemptState::Settled
            || attempt.session_id.as_ref() != Some(&session.id)
        {
            return Err(StorageError::ScopeDenied);
        }
        match crate::providers::sink::validate_attempt_owner(
            tx,
            ctx,
            &attempt,
            AttemptState::Settled,
        ) {
            Ok(()) => {}
            Err(StorageError::ScopeDenied) => return Ok(Refuse("guarded_owner_changed")),
            Err(error) => return Err(error),
        }
        if let Some(feature) = attempt.feature_id
            && (devworks_core::services::usage::budget::check(tx.usage(), &feature, Some(0))?
                .is_some()
                || devworks_core::services::runs::active_blockers(
                    tx.runs(),
                    &BlockerFilter::RootLevel(devworks_core::protocol::RootId(feature)),
                )?
                .iter()
                .any(|hold| hold.cause == HoldCause::BudgetContinue))
        {
            return Ok(Refuse("guarded_budget_unavailable"));
        }
        let tail = session.last_durable_sequence() - self.start;
        if !(1..=128).contains(&tail)
            || tx
                .sessions()
                .entries(&session.id, self.start, 128)?
                .iter()
                .any(|entry| {
                    matches!(
                        entry.kind.as_str(),
                        "UserMessage" | "HostNotice" | "ContextEpochChanged"
                    )
                })
        {
            return Ok(Refuse("guarded_context_changed"));
        }
        let Some(condition) = &self.step.when else {
            return Ok(Allow);
        };
        let prior = self
            .prerequisite
            .as_ref()
            .ok_or(StorageError::ScopeDenied)?;
        let outcome = match self.prior_outcome(tx, &session.id, &prior.call)? {
            Ok(outcome) => outcome,
            Err(decision) => return Ok(decision),
        };
        let condition = self.condition(tx, condition, outcome)?;
        if !matches!(condition, Allow) {
            return Ok(condition);
        }
        for earlier in self.earlier.iter().filter(|k| *k != &prior.call) {
            let outcome = match self.prior_outcome(tx, &session.id, earlier)? {
                Ok(outcome) => outcome,
                Err(decision) => return Ok(decision),
            };
            let condition = match outcome {
                ToolOutcome::Completed { .. } => continue,
                ToolOutcome::OperationAccepted { .. } => self.condition(
                    tx,
                    &GuardCondition::OperationSucceeded { after: 0 },
                    outcome,
                )?,
                _ => Refuse("guarded_plan_stopped"),
            };
            if !matches!(condition, Allow) {
                return Ok(condition);
            }
        }
        Ok(Allow)
    }

    fn prior_outcome(
        &self,
        tx: &mut dyn WriteTransaction,
        session: &Id,
        prior: &ToolCallKey,
    ) -> Result<Result<ToolOutcome, Decision>, StorageError> {
        let row = tx
            .sessions()
            .tool_call(session, &prior.attempt_id.0, &prior.native_call_id)?;
        let Some(row) = row else {
            return Ok(Err(Decision::Refuse("guarded_prerequisite_missing")));
        };
        if row.ordinal != prior.ordinal.get() {
            return Ok(Err(Decision::Refuse("guarded_prerequisite_changed")));
        }
        let Some(sequence) = row.response_sequence else {
            return Ok(Err(Decision::Wait));
        };
        let Some(receipt) = tx.history().event(&receipt_id(session, prior))? else {
            return Ok(Err(Decision::Refuse("guarded_prerequisite_unverified")));
        };
        if receipt.kind != "GuardedToolReceipt"
            || receipt.payload["decision"] != json!(self.decision)
            || receipt.payload["call"] != json!(prior)
            || receipt.payload["sequence"] != sequence
        {
            return Ok(Err(Decision::Refuse("guarded_prerequisite_unverified")));
        }
        let outcome: ToolOutcome =
            serde_json::from_value(receipt.payload["outcome"].clone()).map_err(invalid)?;
        if receipt.payload["recoveredAfterStop"] == true {
            return Ok(Err(Decision::Refuse("guarded_plan_stopped")));
        }
        Ok(Ok(outcome))
    }

    fn condition(
        &self,
        tx: &mut dyn WriteTransaction,
        condition: &GuardCondition,
        outcome: ToolOutcome,
    ) -> Result<Decision, StorageError> {
        use Decision::*;
        match (condition, outcome) {
            (GuardCondition::Completed { .. }, ToolOutcome::Completed { .. }) => Ok(Allow),
            (
                GuardCondition::OperationSucceeded { .. },
                ToolOutcome::OperationAccepted { operation_id, .. },
            ) => {
                let Some(op) = tx.operations().operation(&operation_id)? else {
                    return Ok(Refuse("guarded_operation_unverified"));
                };
                match op.state {
                    OperationState::IntentRecorded
                    | OperationState::Preflighted
                    | OperationState::Dispatching
                    | OperationState::RetryPending => Ok(Wait),
                    OperationState::ObservedComplete if operation_succeeded(&op) => Ok(Allow),
                    _ => Ok(Refuse("guarded_operation_unsuccessful")),
                }
            }
            _ => Ok(Refuse("guarded_condition_unmet")),
        }
    }

    pub fn record(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        session: &StoredSession,
        call: &ToolCallKey,
        outcome: &ToolOutcome,
        dispatched: bool,
    ) -> Result<(), StorageError> {
        let id = receipt_id(&session.id, call);
        let prerequisite = self
            .prerequisite
            .as_ref()
            .map(|p| receipt_id(&session.id, &p.call));
        let payload = json!({
            "session":session.id, "call":call, "decision":self.decision, "step":self.step,
            "prerequisiteReceipt":prerequisite, "outcome":outcome, "sequence":session.next_sequence,
            "recoveredAfterStop":self.recovered_after_stop, "avoidedModelDecision":dispatched && self.step.when.is_some()
        });
        tx.history().append(NewEvent {
            id: id.clone(),
            actor: ctx.principal().clone(),
            project_id: ctx.project_id().cloned(),
            root_id: ctx.root_id().cloned(),
            operation_id: None,
            aggregate_kind: "guarded_tool".into(),
            aggregate_id: id.0.as_str().into(),
            aggregate_revision: 1,
            kind: "GuardedToolReceipt".into(),
            payload,
        })?;
        Ok(())
    }
}

/// Settle an already-started action from host evidence alone. Do not stage approvals,
/// re-enter a command handler, or publish the private body of a revoked tool result.
pub(super) fn settled_outcome(
    store: &dyn ApplicationStore,
    artifacts: &Arc<ArtifactService>,
    schemas: &RegisteredSchemas,
    ctx: &InvocationContext,
    session: &Id,
    call: &CompleteToolCall,
) -> Result<Option<ToolOutcome>, StorageError> {
    let arguments = || {
        let (bytes, _) = artifacts
            .read_exact(store, ctx, &call.arguments, 8 * 1024 * 1024)
            .map_err(artifact_read_fault)?;
        devworks_core::framing::parse(&bytes).map_err(|_| StorageError::ScopeDenied)
    };
    let operation = if let Ok((descriptor, mode, revision)) = selected_builtin(schemas, call) {
        if mode != Mode::Command {
            return Ok(None);
        }
        let raw = frame(
            session,
            &call.call,
            descriptor,
            mode,
            revision,
            arguments()?,
        )
        .map_err(invalid)?;
        let request = admission::decode(
            Selection {
                mode,
                operation: descriptor.name,
            },
            &raw,
        )
        .map_err(|_| StorageError::ScopeDenied)?;
        let Some(receipt) = read_snapshot(store, &Default::default(), |r| {
            request.matching_receipt(r.receipts(), ctx)
        })?
        else {
            return Ok(None);
        };
        match receipt.receipt.decision {
            DomainDecision::Applied { .. } | DomainDecision::NoChange { .. } => {
                return Ok(Some(ToolOutcome::Completed { artifacts: vec![] }));
            }
            DomainDecision::Refused { fault } if fault.code == DomainErrorCode::OutcomeUnknown => {
                let Some(id) = receipt.receipt.operation_id else {
                    return Ok(None);
                };
                (id, None)
            }
            DomainDecision::Refused { fault } => {
                return Ok(Some(failed(&format!("domain_{:?}", fault.code)).0));
            }
            DomainDecision::Accepted { operation_id } => (operation_id, None),
        }
    } else if call.capability_id.as_str().starts_with("mcp/") {
        use devworks_core::services::mcp;
        let canonical = devworks_core::jcs::canonicalize(&arguments()?).map_err(invalid)?;
        (
            mcp::tool_operation_id(session, &call.call),
            Some((
                "mcp.tool",
                mcp::tool_call_digest(
                    call.capability_id.as_str(),
                    call.input_schema.sha256.as_str(),
                    &canonical,
                ),
            )),
        )
    } else {
        use devworks_core::services::packages::invoke;
        (
            invoke::tool_operation_id(session, &call.call),
            Some((invoke::CAPABILITY, crate::package_tools::call_digest(call))),
        )
    };
    let (id, binding) = operation;
    let Some(op) = read_snapshot(store, &Default::default(), |r| {
        r.operations().operation(&id)
    })?
    else {
        return Ok(None);
    };
    if binding.is_some_and(|(cap, digest)| op.capability != cap || op.args_digest != digest) {
        return Ok(None);
    }
    Ok(match op.state {
        OperationState::ObservedComplete => Some(ToolOutcome::OperationAccepted {
            operation_id: id,
            artifacts: vec![],
        }),
        OperationState::Failed => Some(failed("guarded_operation_unsuccessful").0),
        OperationState::CancelledBeforeDispatch => Some(failed("guarded_operation_cancelled").0),
        _ => None,
    })
}

fn operation_succeeded(op: &OperationRecord) -> bool {
    if !matches!(
        op.capability.as_str(),
        "process.execute" | "process.install_project_dependencies"
    ) {
        // An external operation can report transport completion with an application error.
        // A process result is the supported typed success predicate.
        return false;
    }
    let Some(effect) = op.latest_attempt().and_then(|a| {
        a.observations
            .iter()
            .rev()
            .filter_map(|o| o.get("effect").or_else(|| o.get("reconciliation")))
            .find(|e| e["outcome"] == "completed")
    }) else {
        return false;
    };
    process_succeeded(&op.capability, &effect["evidence"])
}

fn process_succeeded(capability: &str, evidence: &Value) -> bool {
    use devworks_core::protocol::results::OperationResult;
    let Ok(result) = serde_json::from_value::<OperationResult>(evidence["result"].clone()) else {
        return false;
    };
    if result.operation() != capability
        || evidence["timedOut"] == true
        || !evidence["signal"].is_null()
    {
        return false;
    }
    matches!(result,
        OperationResult::ProcessExecute {value} | OperationResult::ProcessInstallProjectDependencies {value}
        if value.exit_code==Some(0) && value.state==OperationState::ObservedComplete
    )
}

const UNRESOLVED: &str = "Guarded action already started and its outcome cannot be established. Human reconciliation required.";

pub fn hold_unknown(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session: &Id,
    key: &ToolCallKey,
) -> Result<StorageError, StorageError> {
    let (ctx, session, key) = (ctx.clone(), session.clone(), key.clone());
    run_write(store, WriteOptions::settlement(), move |tx| {
        let row = authorized_session(&mut *tx, &ctx, &session, SessionActors::AgentsAndHosts)?;
        let origin = sha256_hex(
            json!(["unresolved_guarded_action", session, key])
                .to_string()
                .as_bytes(),
        );
        let id = EventId(Id::new(&origin).map_err(invalid)?);
        if tx.history().event(&id)?.is_some() {
            return Ok(());
        }
        if let Some(root_id) = row.root_id
            && let Some(root) = tx.sessions().work_root(&root_id)?
        {
            devworks_core::services::runs::raise_blocker(
                tx,
                ctx.principal(),
                &root,
                devworks_core::services::runs::HoldSubject {
                    assignment: ctx.assignment_id().cloned(),
                    operation: None,
                },
                HoldCause::Reconciliation,
                &origin,
                1,
                UNRESOLVED,
                json!({"session":session,"action":key}),
            )?;
        }
        tx.history().append(NewEvent {
            id,
            actor: ctx.principal().clone(),
            project_id: ctx.project_id().cloned(),
            root_id: ctx.root_id().cloned(),
            operation_id: None,
            aggregate_kind: "guarded_tool".into(),
            aggregate_id: origin,
            aggregate_revision: 1,
            kind: "GuardedActionNeedsReconciliation".into(),
            payload: json!({"session":session,"action":key,"reason":UNRESOLVED}),
        })?;
        Ok(())
    })?;
    Ok(StorageError::unavailable(
        Unavailable::UnsupportedRuntime,
        UNRESOLVED,
    ))
}
pub fn require_operation(
    store: &dyn ApplicationStore,
    ctx: &InvocationContext,
    session: &Id,
    key: &ToolCallKey,
    id: &OperationId,
) -> Result<(), StorageError> {
    if read_snapshot(store, &ReadOptions::default(), |s| {
        Ok(s.operations().operation(id)?.is_some())
    })? {
        Ok(())
    } else {
        Err(hold_unknown(store, ctx, session, key)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn guarded_compile_to_test_requires_verified_zero_exit_and_matching_capability() {
        let receipt = json!({"result":{"kind":"process.execute","value":{
            "id":"compile","revision":"1","state":"ObservedComplete","ownerId":"agent",
            "exitCode":0,"truncated":false
        }}});
        assert!(process_succeeded("process.execute", &receipt));
        assert!(!process_succeeded(
            "process.install_project_dependencies",
            &receipt
        ));
        for (pointer, bad) in [
            ("/result/value/exitCode", json!(1)),
            ("/result/value/exitCode", Value::Null),
            ("/result/value/state", json!("Failed")),
        ] {
            let mut failed = receipt.clone();
            *failed.pointer_mut(pointer).unwrap() = bad;
            assert!(!process_succeeded("process.execute", &failed));
        }
        let mut timed = receipt;
        timed["timedOut"] = json!(true);
        assert!(!process_succeeded("process.execute", &timed));
        assert!(!process_succeeded(
            "process.execute",
            &json!({"stdout":"success"})
        ));
    }
}
