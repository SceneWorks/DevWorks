//! One row per physical attempt, sourced from canonical usage balances and attempt history.
use super::{accounting, pricing::PricingContext, reports::attempt_tokens};
use crate::{
    ports::{
        storage::{
            AttemptState, EventFilter, ReadSnapshot, StorageError, StoredAttemptBalance,
            StoredInferenceAttempt,
        },
        usage::CostClassification,
    },
    protocol::Id,
};
use serde::{Serialize, Serializer};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttemptEconomics {
    pub attempt_id: Id,
    pub request_id: Id,
    pub session_id: Option<Id>,
    pub purpose: String,
    pub role: String,
    pub model_id: Id,
    pub provider_model_id: Option<String>,
    #[serde(serialize_with = "serialize_attempt_state")]
    pub state: AttemptState,
    pub outcome: Option<String>,
    pub attempt_number: i64,
    /// Total input. Cache counts are a breakdown of this amount.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_write_tokens: Option<i64>,
    pub priced_micro_usd: Option<i64>,
    pub cost_classification: Option<CostClassification>,
    pub monetary_complete: bool,
    pub incomplete: bool,
    pub unknown_tail: bool,
    pub gaps: Vec<String>,
    pub is_local: bool,
    pub is_retry: bool,
    pub recovery_reason: Option<String>,
    pub created_at_ms: i64,
    pub dispatched_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    /// Admission to recorded settlement. Settling an unknown tail can involve recovery time.
    pub elapsed_ms: Option<i64>,
    /// Local transport wall time from dispatch to settlement when both ends are known.
    pub local_inference_ms: Option<i64>,
}

fn serialize_attempt_state<S: Serializer>(state: &AttemptState, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(state.as_str())
}

pub(crate) fn attempt_economics(
    read: &dyn ReadSnapshot,
    a: StoredInferenceAttempt,
) -> Result<AttemptEconomics, StorageError> {
    let admitted = accounting::snapshot(&a)?;
    let balance = read.usage().attempt_balance(&a.attempt_id)?;
    let dispatched_at_ms = if matches!(
        a.state,
        AttemptState::Dispatched | AttemptState::Settled | AttemptState::UnknownTail
    ) {
        // Dispatch changes the attempt from revision 1 to 2. Usage observations and
        // transport settlements follow dispatch. The indexed prefix covers old rows too.
        read.history()
            .page(
                &EventFilter::Aggregate {
                    kind: "inference_attempt".into(),
                    id: a.attempt_id.as_str().into(),
                },
                0,
                2,
            )?
            .events
            .into_iter()
            .find(|event| event.kind == "InferenceAttemptDispatched")
            .map(|event| event.created_at_ms)
    } else {
        None
    };
    project(a, balance.as_ref(), &admitted.pricing, dispatched_at_ms)
}

fn span(start: i64, finish: Option<i64>) -> Option<i64> {
    finish?.checked_sub(start).filter(|duration| *duration >= 0)
}

fn project(
    a: StoredInferenceAttempt,
    balance: Option<&StoredAttemptBalance>,
    pricing: &PricingContext,
    dispatched_at_ms: Option<i64>,
) -> Result<AttemptEconomics, StorageError> {
    let summary = balance
        .map(accounting::summary)
        .transpose()?
        .unwrap_or_default();
    let q = &summary.meter.quantities;
    let tokens = attempt_tokens(q, pricing)
        .map_err(|_| StorageError::InvalidRecord("invalid attempt usage meter".into()))?;
    let priced_micro_usd = balance.and_then(|balance| balance.priced_micro_usd);
    let cost_classification = balance.map(|balance| balance.classification);
    let monetary_complete =
        priced_micro_usd.is_some() && balance.is_some_and(|balance| balance.monetary_complete);
    let incomplete = balance.is_none_or(|balance| balance.incomplete);
    let unknown_tail =
        a.state == AttemptState::UnknownTail || balance.is_some_and(|balance| balance.unknown_tail);
    let is_local = a.access_mode == "Local"
        || a.endpoint_profile == "EmbeddedLocal"
        || cost_classification == Some(CostClassification::LocalFree);
    let never_dispatched = a.state == AttemptState::CancelledBeforeDispatch;
    let finished_at_ms = summary.finished_at_ms;
    let elapsed_ms = span(a.created_at_ms, finished_at_ms);
    let local_inference_ms =
        if is_local && !unknown_tail && summary.custody_recovery_reason.is_none() {
            dispatched_at_ms
                .filter(|start| *start >= a.created_at_ms)
                .and_then(|start| span(start, finished_at_ms))
        } else {
            None
        };
    // A host-declared unsupported cache component contributes zero once input is observed.
    // Supported but unreported components remain unknown.
    let cache_read_tokens = q
        .cached_read_tokens
        .or_else(|| (q.input_tokens.is_some() && !pricing.cache_read_possible).then_some(0));
    let cache_write_tokens = q
        .cache_write_tokens
        .or_else(|| (q.input_tokens.is_some() && !pricing.cache_write_possible).then_some(0));
    let mut gaps = Vec::new();
    for (gap, present) in [
        ("attempt-balance-unavailable", balance.is_none()),
        ("monetary-coverage-incomplete", !monetary_complete),
        ("usage-observation-incomplete", incomplete),
        ("remote-outcome-unknown", unknown_tail),
        (
            "input-tokens-unavailable",
            !never_dispatched && tokens.input.is_none(),
        ),
        (
            "output-tokens-unavailable",
            !never_dispatched && q.output_tokens.is_none(),
        ),
        (
            "cache-read-unavailable",
            !never_dispatched && cache_read_tokens.is_none(),
        ),
        (
            "cache-write-unavailable",
            !never_dispatched && cache_write_tokens.is_none(),
        ),
        ("cache-measurement-conflict", tokens.cache_conflict),
        ("attempt-elapsed-unavailable", elapsed_ms.is_none()),
        (
            "local-inference-time-unavailable",
            is_local && !never_dispatched && local_inference_ms.is_none(),
        ),
    ] {
        if present {
            gaps.push(gap.into());
        }
    }
    if !monetary_complete {
        gaps.extend(summary.unknown_components);
    }
    Ok(AttemptEconomics {
        attempt_id: a.attempt_id,
        request_id: a.request_id,
        session_id: a.session_id,
        purpose: a.purpose,
        role: a.role,
        model_id: a.catalog_model_id,
        provider_model_id: a.provider_model_id,
        state: a.state,
        outcome: summary.outcome,
        attempt_number: a.attempt_number,
        input_tokens: tokens.input,
        output_tokens: q.output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        priced_micro_usd,
        cost_classification,
        monetary_complete,
        incomplete,
        unknown_tail,
        gaps,
        is_local,
        is_retry: a.attempt_number > 1,
        recovery_reason: summary.custody_recovery_reason,
        created_at_ms: a.created_at_ms,
        dispatched_at_ms,
        finished_at_ms,
        elapsed_ms,
        local_inference_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        protocol::{ActorId, OperationId},
        services::usage::meter::{InputSemantics, Meter, Quantities},
    };

    fn attempt(number: i64, state: AttemptState) -> StoredInferenceAttempt {
        let id = |value: &str| Id::new(value).unwrap();
        StoredInferenceAttempt {
            attempt_id: Id::new(format!("attempt-{number}")).unwrap(),
            request_id: id("request"),
            operation_id: OperationId(id("operation")),
            attempt_number: number,
            project_id: None,
            feature_id: None,
            work_id: None,
            assignment_id: None,
            execution_root_id: None,
            execution_id: None,
            session_id: Some(id("session")),
            job_run_id: None,
            actor_id: ActorId(id("actor")),
            role: "CodeReviewer".into(),
            purpose: "Conversation".into(),
            catalog_model_id: id("catalog-model"),
            connection_id: id("connection"),
            endpoint_profile: "OpenAiResponses".into(),
            access_mode: "ApiKey".into(),
            provider_model_id: Some("served-model".into()),
            pricing_snapshot: serde_json::Value::Null,
            state,
            revision: 3,
            created_at_ms: 100,
        }
    }

    fn balance(
        a: &StoredInferenceAttempt,
        classification: CostClassification,
        priced_micro_usd: i64,
        summary: accounting::BalanceSummary,
    ) -> StoredAttemptBalance {
        StoredAttemptBalance {
            attempt_id: a.attempt_id.clone(),
            revision: 2,
            priced_micro_usd: Some(priced_micro_usd),
            reserved_micro_usd: None,
            classification,
            monetary_complete: true,
            incomplete: a.state == AttemptState::UnknownTail,
            unknown_tail: a.state == AttemptState::UnknownTail,
            local_quiescent: true,
            summary: serde_json::to_value(summary).unwrap(),
        }
    }

    #[test]
    fn hosted_receipt_counts_cached_input_and_reasoning_once() {
        let a = attempt(2, AttemptState::Settled);
        let b = balance(
            &a,
            CostClassification::ReportedCharge,
            432,
            accounting::BalanceSummary {
                finished_at_ms: Some(240),
                outcome: Some("Completed".into()),
                meter: Meter {
                    quantities: Quantities {
                        input_tokens: Some(100),
                        output_tokens: Some(20),
                        cached_read_tokens: Some(40),
                        reasoning_tokens: Some(5),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let pricing = PricingContext {
            input_semantics: InputSemantics::Inclusive,
            cache_read_possible: true,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        };
        let result = project(a, Some(&b), &pricing, Some(120)).unwrap();
        assert_eq!(result.input_tokens, Some(100));
        assert_eq!(result.output_tokens, Some(20));
        assert_eq!(result.cache_read_tokens, Some(40));
        assert_eq!(result.cache_write_tokens, Some(0));
        assert_eq!(result.priced_micro_usd, Some(432));
        assert_eq!(
            result.cost_classification,
            Some(CostClassification::ReportedCharge)
        );
        assert!(result.is_retry);
        assert_eq!(result.elapsed_ms, Some(140));
        assert_eq!(result.local_inference_ms, None);
        assert!(result.gaps.is_empty());
        let json = serde_json::to_value(result).unwrap();
        assert_eq!(json["state"], "Settled");
        assert_eq!(json["requestId"], "request");
        assert_eq!(json["pricedMicroUsd"], 432);
    }

    #[test]
    fn local_receipt_distinguishes_elapsed_inference_from_admission_and_recovery() {
        let mut a = attempt(1, AttemptState::Settled);
        a.access_mode = "Local".into();
        let mut summary = accounting::BalanceSummary {
            finished_at_ms: Some(330),
            outcome: Some("ToolCallsReady".into()),
            meter: Meter {
                quantities: Quantities {
                    input_tokens: Some(60),
                    output_tokens: Some(10),
                    cached_read_tokens: Some(30),
                    cache_write_tokens: Some(10),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };
        let pricing = PricingContext {
            input_semantics: InputSemantics::Disjoint,
            cache_read_possible: true,
            cache_write_possible: true,
            cache_write_ttl_ms: None,
        };
        let b = balance(&a, CostClassification::LocalFree, 0, summary.clone());
        let result = project(a.clone(), Some(&b), &pricing, Some(150)).unwrap();
        assert_eq!(result.input_tokens, Some(100));
        assert_eq!(result.priced_micro_usd, Some(0));
        assert_eq!(result.outcome.as_deref(), Some("ToolCallsReady"));
        assert_eq!(result.elapsed_ms, Some(230));
        assert_eq!(result.local_inference_ms, Some(180));
        assert!(result.is_local);

        a.state = AttemptState::UnknownTail;
        summary.custody_recovery_reason = Some("transport could not be verified closed".into());
        summary.outcome = Some("UnknownTail".into());
        let b = balance(&a, CostClassification::LocalFree, 0, summary);
        let result = project(a, Some(&b), &pricing, Some(150)).unwrap();
        assert_eq!(result.priced_micro_usd, Some(0));
        assert_eq!(result.local_inference_ms, None);
        assert!(result.unknown_tail);
        assert!(result.recovery_reason.is_some());
    }

    #[test]
    fn missing_balance_preserves_unknown_money_and_tokens() {
        let a = attempt(1, AttemptState::Dispatched);
        let pricing = PricingContext {
            input_semantics: InputSemantics::Disjoint,
            cache_read_possible: true,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        };
        let result = project(a, None, &pricing, None).unwrap();
        assert_eq!(result.input_tokens, None);
        assert_eq!(result.output_tokens, None);
        assert_eq!(result.cache_read_tokens, None);
        assert_eq!(result.cache_write_tokens, None);
        assert_eq!(result.priced_micro_usd, None);
        assert_eq!(result.cost_classification, None);
        assert!(!result.monetary_complete);
        assert!(result.incomplete);
        assert!(
            result
                .gaps
                .iter()
                .any(|gap| gap == "attempt-balance-unavailable")
        );
    }
}
