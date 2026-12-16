//! Native host attempt admission and observation. The journal supplies the attempt identity;
//! codecs cannot choose budget ownership, prices, a free connection or dispatch authority.
use super::money::{MoneyError, reported_usd_micros};
use super::{
    budget,
    meter::{Meter, ObservationSemantics, Quantities},
    pricing::{self, PricingContext},
};
use crate::ports::storage::*;
use crate::ports::usage::{CostClassification, PriceQuery, PriceQuote};
use crate::protocol::{ActorId, AssignmentId, EventId, Id, OperationState, RootId};
use crate::services::runs::substrate::{DispatchRequest, Fenced};
use crate::services::runs::{ControlService, Target};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchIdentity {
    pub root_id: RootId,
    pub execution_id: Id,
    pub owner_epoch: i64,
    pub assignment_id: Option<AssignmentId>,
    pub assignment_generation: i64,
    pub turn_id: Id,
    pub implementation: bool,
}
#[derive(Clone, Debug)]
pub struct AttemptRequest {
    /// Durable identity of this admission, reused if its acknowledgment is lost.
    pub admission_key: Id,
    pub request_id: Id,
    pub actor_id: ActorId,
    pub work_id: Option<Id>,
    pub job_run_id: Option<Id>,
    pub role: String,
    pub query: PriceQuery,
    pub quote: PriceQuote,
    pub price_generation: i64,
    pub override_revision: i64,
    pub pricing: PricingContext,
    pub selection: crate::services::router::accounting::AttemptSelection,
    pub input_tokens: i64,
    pub output_headroom: i64,
    pub unit_headroom: Vec<super::meter::MeasuredQuantity>,
    pub expected_context_epoch: Option<i64>,
    pub dispatch: Option<DispatchIdentity>,
    /// Bounded observable cache changes/digests only; never prompt or tool-argument copies.
    pub cache_diagnostics: Vec<crate::protocol::records::UsageCacheDiagnostic>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostProcessIdentity {
    pub pid: u32,
    pub birth: String,
}
impl HostProcessIdentity {
    pub(super) fn native(&self) -> Option<crate::ports::process::NativeIdentity> {
        (self.pid > 0 && !self.birth.is_empty()).then(|| crate::ports::process::NativeIdentity {
            pid: self.pid,
            birth: self.birth.clone(),
            group: None,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AdmittedSnapshot {
    pub admission_key: Id,
    pub intent_digest: String,
    pub quote: PriceQuote,
    pub query: PriceQuery,
    pub price_generation: i64,
    pub override_revision: i64,
    pub pricing: PricingContext,
    pub selection: crate::services::router::accounting::AttemptSelection,
    pub work_revision: Option<i64>,
    pub parent_feature_id: Option<Id>,
    pub quoted_provider_model_id: Option<String>,
    pub reservation_micro_usd: Option<i64>,
    pub admitted_boot_id: Id,
    #[serde(default)]
    pub host_process: Option<HostProcessIdentity>,
    pub principal_revision: Option<i64>,
    pub policy_digest: Option<String>,
    pub authority_project_id: Option<crate::protocol::ProjectId>,
    pub context_epoch: Option<i64>,
    /// Primary job orchestration custody; delegated managed work retains only provenance.
    #[serde(default)]
    pub job_run_revision: Option<i64>,
    pub dispatch: Option<DispatchIdentity>,
    pub cache_diagnostics: Vec<crate::protocol::records::UsageCacheDiagnostic>,
}
#[derive(Clone, Debug)]
pub enum Admission {
    Admitted {
        attempt: StoredInferenceAttempt,
        reused: bool,
    },
    Blocked(budget::BudgetBlock),
    Fenced(Fenced),
    SourceChanged(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportedCost {
    /// Decimal as reported. A longer one is stored cut to `REPORTED_LEXEME_CAP` characters as
    /// evidence only; the rounded result is kept in `BalanceSummary`.
    pub amount: String,
    pub currency: String,
    /// The provider's original lexeme (for example `1e-200`), cut to `REPORTED_LEXEME_CAP`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_lexeme: Option<String>,
}
/// Longest reported amount or lexeme stored, in characters.
pub const REPORTED_LEXEME_CAP: usize = 128;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Observation {
    pub key: String,
    pub sequence: i64,
    pub semantics: ObservationSemantics,
    pub quantities: Quantities,
    pub reported_cost: Option<ReportedCost>,
    pub provider_model_id: Option<String>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BalanceSummary {
    pub meter: Meter,
    pub reported_cost: Option<ReportedCost>,
    /// The reported USD amount rounded half up to micro-USD when it is representable.
    #[serde(default)]
    pub reported_micro_usd: Option<i64>,
    /// Why the reported USD amount could not be tracked (below one micro-USD or out of range).
    #[serde(default)]
    pub reported_untracked: Option<String>,
    pub unknown_components: Vec<String>,
    pub finished_at_ms: Option<i64>,
    pub cancellation_requested: bool,
    #[serde(default)]
    pub reported_service_tier: Option<String>,
    #[serde(default)]
    pub reported_processing_region: Option<String>,
    #[serde(default)]
    pub pricing_dimension_mismatches: Vec<String>,
    #[serde(default)]
    pub custody_recovery_reason: Option<String>,
    pub outcome: Option<String>,
}

fn invalid(message: &str) -> StorageError {
    StorageError::InvalidRecord(message.into())
}
fn encoded<T: Serialize>(value: &T) -> Result<Value, StorageError> {
    serde_json::to_value(value).map_err(|_| invalid("invalid accounting value"))
}
pub fn snapshot(attempt: &StoredInferenceAttempt) -> Result<AdmittedSnapshot, StorageError> {
    serde_json::from_value(attempt.pricing_snapshot.clone())
        .map_err(|_| invalid("invalid admitted price snapshot"))
}
pub fn summary(balance: &StoredAttemptBalance) -> Result<BalanceSummary, StorageError> {
    serde_json::from_value(balance.summary.clone()).map_err(|_| invalid("invalid attempt balance"))
}

/// Validates the immutable quotation's publication and override fences inside the write owner.
fn quote_current(
    tx: &mut dyn WriteTransaction,
    request: &AttemptRequest,
) -> Result<Option<String>, StorageError> {
    let Some(connection) = tx.router().connection(&request.query.connection_id)? else {
        return Ok(Some("serving connection is unavailable".into()));
    };
    if request.quote.connection_revision != Some(connection.revision)
        || request.query.endpoint_profile != connection.profile
    {
        return Ok(Some(
            "serving connection or billing policy changed; refresh the quote".into(),
        ));
    }
    if request.quote.classification == CostClassification::LocalFree && !connection.local_free {
        return Err(StorageError::ScopeDenied);
    }

    if tx
        .usage()
        .price_override_revision(&request.query.catalog_model_id)?
        != request.override_revision
    {
        return Ok(Some(
            "price override changed; refresh the quote before admission".into(),
        ));
    }
    if let Some(provider) = request.quote.publication_provider {
        let current = tx.usage().current_price_snapshot(provider.id())?;
        let same = match (
            &request.quote.snapshot_id,
            request.quote.price_revision,
            current.as_ref(),
        ) {
            (None, None, None) => true,
            (Some(id), Some(revision), Some(current)) => {
                id == &current.id && revision == current.revision
            }
            _ => false,
        };
        if !same {
            return Ok(Some(
                "price publication changed; refresh the quote before admission".into(),
            ));
        }
    } else if let Some(id) = &request.quote.snapshot_id {
        let Some(source) = tx.usage().price_snapshot(id)? else {
            return Ok(Some("admitted price source is unavailable".into()));
        };
        if request.quote.price_revision != Some(source.revision)
            || tx
                .usage()
                .current_price_snapshot(&source.provider)?
                .as_ref()
                .map(|s| &s.id)
                != Some(id)
        {
            return Ok(Some(
                "price publication changed; refresh the quote before admission".into(),
            ));
        }
    }
    Ok(None)
}

fn intent(request: &AttemptRequest, route: &StoredRouteRequest) -> Result<String, StorageError> {
    let value = json!({
        "requestId": request.request_id,
        "actorId": request.actor_id,
        "workId": request.work_id,
        "jobRunId": request.job_run_id,
        "role": request.role,
        "modelId": route.model_id,
        "connectionId": route.connection_id,
        "sessionId": route.session_id,
        "purpose": route.purpose,
        "selection": request.selection,
        "inputTokens": request.input_tokens,
        "outputHeadroom": request.output_headroom,
        "unitHeadroom": request.unit_headroom,
        "dispatch": request.dispatch
    });
    crate::fingerprint::canonical_digest(&value).map_err(|_| invalid("invalid accounting intent"))
}

fn prior_work_owner_unclosed(
    tx: &mut dyn WriteTransaction,
    work: &Id,
    owner: &DispatchIdentity,
    session: &Id,
    dispatching: Option<&Id>,
) -> Result<bool, StorageError> {
    let mut after = None;
    loop {
        let rows = tx.usage().inference_attempts(
            &UsageAttemptFilter {
                work_id: Some(work.clone()),
                ..Default::default()
            },
            after.as_ref(),
            MAX_PAGE,
        )?;
        for attempt in &rows {
            if dispatching == Some(&attempt.attempt_id) {
                continue;
            }
            // Monetary attribution alone (for example a manual Human feature chat) does
            // not establish managed-execution custody. Never infer it from work membership.
            let (Some(root), Some(execution)) = (&attempt.execution_root_id, &attempt.execution_id)
            else {
                continue;
            };
            let balance = tx.usage().attempt_balance(&attempt.attempt_id)?;
            if balance.as_ref().is_some_and(|b| b.local_quiescent) {
                continue;
            }
            let bound = snapshot(attempt)?;
            // Inconsistent positive custody remains fenced; it is not a manual conversation.
            let Some(prior_owner) = bound.dispatch.as_ref() else {
                return Ok(true);
            };
            if prior_owner.root_id != *root || prior_owner.execution_id != *execution {
                return Ok(true);
            }
            let uncertain = balance
                .as_ref()
                .map(summary)
                .transpose()?
                .is_some_and(|s| s.custody_recovery_reason.is_some());
            if uncertain {
                return Ok(true);
            }
            if prior_owner != owner
                && (balance.as_ref().is_none_or(|b| b.unknown_tail)
                    || !matches!(
                        attempt.state,
                        AttemptState::Admitted | AttemptState::Dispatched
                    )
                    || tx.store().boot_id.as_ref() != Some(&bound.admitted_boot_id)
                    || !concurrent_plan_review(tx, work, owner, session, prior_owner, attempt)?)
            {
                return Ok(true);
            }
        }
        if rows.len() < usize::from(MAX_PAGE) {
            return Ok(false);
        }
        after = rows.last().map(|a| a.attempt_id.clone());
    }
}

// The coordinator and its isolated plan reviewer share feature-level accounting, but each
// owns a separate live turn. Preserve the recovery fence for prior turns, epochs, and boot IDs.
fn concurrent_plan_review(
    tx: &mut dyn WriteTransaction,
    work: &Id,
    owner: &DispatchIdentity,
    session: &Id,
    prior: &DispatchIdentity,
    attempt: &StoredInferenceAttempt,
) -> Result<bool, StorageError> {
    if owner.root_id.0 != *work
        || prior.root_id != owner.root_id
        || prior.execution_id != owner.execution_id
        || prior.owner_epoch != owner.owner_epoch
    {
        return Ok(false);
    }
    let Some(prior_session) = attempt.session_id.as_ref().filter(|id| *id != session) else {
        return Ok(false);
    };
    let (Some(current), Some(previous)) = (
        managed_assignment(tx.runs(), owner)?,
        managed_assignment(tx.runs(), prior)?,
    ) else {
        return Ok(false);
    };
    if !assignment_owns_turn(tx, &current, owner, session)?
        || !assignment_owns_turn(tx, &previous, prior, prior_session)?
    {
        return Ok(false);
    }
    let reviewer = if current.purpose == AssignmentPurpose::Primary
        && previous.parent_id.as_ref() == Some(&current.id)
    {
        previous
    } else if previous.purpose == AssignmentPurpose::Primary
        && current.parent_id.as_ref() == Some(&previous.id)
    {
        current
    } else {
        return Ok(false);
    };
    crate::services::work::plan_review::owns_attempt(
        tx.work(),
        work,
        &reviewer.id,
        &reviewer.session_id,
        &owner.execution_id,
        owner.owner_epoch,
    )
}

fn prior_job_owner_unclosed(
    tx: &mut dyn WriteTransaction,
    run: &Id,
    revision: i64,
) -> Result<bool, StorageError> {
    let boot = tx.store().boot_id.clone();
    let mut after = None;
    loop {
        let rows = tx.usage().inference_attempts(
            &UsageAttemptFilter {
                job_run_id: Some(run.clone()),
                ..Default::default()
            },
            after.as_ref(),
            MAX_PAGE,
        )?;
        for attempt in &rows {
            if attempt.work_id.is_some() {
                continue;
            }
            let bound = snapshot(attempt)?;
            let balance = tx.usage().attempt_balance(&attempt.attempt_id)?;
            if balance.as_ref().is_some_and(|b| b.local_quiescent) {
                continue;
            }
            let uncertain = balance
                .as_ref()
                .map(summary)
                .transpose()?
                .is_some_and(|s| s.custody_recovery_reason.is_some());
            if Some(&bound.admitted_boot_id) != boot.as_ref()
                || bound.job_run_revision != Some(revision)
                || uncertain
            {
                return Ok(true);
            }
        }
        if rows.len() < usize::from(MAX_PAGE) {
            return Ok(false);
        }
        after = rows.last().map(|a| a.attempt_id.clone());
    }
}

pub(crate) fn admit_attempt(
    tx: &mut dyn WriteTransaction,
    control: &ControlService,
    router: &crate::services::router::InferenceRouter,
    ctx: &crate::context::InvocationContext,
    request: &AttemptRequest,
    host_process: Option<&HostProcessIdentity>,
) -> Result<Admission, StorageError> {
    if ctx.principal() != &request.actor_id
        || tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
        || &tx.store().store_id != ctx.store_id()
        || tx.store().restore_epoch != ctx.restore_epoch().get()
    {
        return Err(StorageError::ScopeDenied);
    }
    let (principal_revision, policy_digest) = if matches!(
        ctx.principal_kind(),
        crate::context::PrincipalKind::Human | crate::context::PrincipalKind::Host
    ) {
        (None, None)
    } else {
        let principal = tx
            .authority()
            .principal(ctx.principal())?
            .ok_or(StorageError::ScopeDenied)?;
        if !principal.active
            || principal.kind != ctx.principal_kind()
            || principal
                .project_id
                .as_ref()
                .is_some_and(|p| ctx.project_id() != Some(p))
        {
            return Err(StorageError::ScopeDenied);
        }
        if let Some(role) = principal.role
            && format!("{role:?}") != request.role
        {
            return Err(StorageError::ScopeDenied);
        }
        let policy =
            crate::authority::policy::resolve_policy(tx.configuration(), ctx.project_id())?;
        if policy.profile.is_none() {
            return Err(StorageError::ScopeDenied);
        }
        (Some(principal.revision), Some(policy.digest()))
    };

    let route = tx
        .router()
        .route_request(&request.request_id)?
        .ok_or_else(|| invalid("logical router request is not admitted"))?;
    if !crate::services::kernel::project_visible(ctx, route.project_id.as_ref()) {
        return Err(StorageError::ScopeDenied);
    }
    if request.role.trim().is_empty()
        || request.role.len() > 128
        || request.cache_diagnostics.len() > 128
    {
        return Err(invalid("invalid accounting role or diagnostics"));
    }
    if tx.actors().actor_kind(&request.actor_id)?.is_none() {
        return Err(StorageError::ScopeDenied);
    }
    let operation = tx
        .operations()
        .operation(&route.operation_id)?
        .ok_or_else(|| invalid("missing router journal operation"))?;
    let digest = intent(request, &route)?;
    use crate::services::router::{
        CLAUDE_SUBSCRIPTION_RETIRED_TARGET, HISTORICAL_ROUTE_UNVERIFIED_TARGET,
        is_retired_claude_subscription,
    };
    if operation.payload["endpointProfile"]
        .as_str()
        .is_some_and(is_retired_claude_subscription)
    {
        return Ok(Admission::SourceChanged(
            CLAUDE_SUBSCRIPTION_RETIRED_TARGET.into(),
        ));
    }
    let mut replay = None;
    let mut has_attempt = false;
    for prior in &operation.attempts {
        if let Some(attempt) = tx.usage().inference_attempt(&prior.id.0)? {
            if is_retired_claude_subscription(&attempt.endpoint_profile) {
                return Ok(Admission::SourceChanged(
                    CLAUDE_SUBSCRIPTION_RETIRED_TARGET.into(),
                ));
            }
            has_attempt = true;
            let before = snapshot(&attempt)?;
            if before.admission_key == request.admission_key {
                if before.intent_digest != digest {
                    return Err(invalid(
                        "attempt admission key reused with different intent",
                    ));
                }
                replay = Some(attempt);
            }
        }
    }
    if let Some(attempt) = replay {
        return Ok(Admission::Admitted {
            attempt,
            reused: true,
        });
    }
    if !has_attempt && operation.payload.get("endpointProfile").is_none() {
        return Ok(Admission::SourceChanged(
            HISTORICAL_ROUTE_UNVERIFIED_TARGET.into(),
        ));
    }
    if let Some(reason) = router.attempt_route_current(
        tx,
        route.session_id.as_ref(),
        &request.selection,
        &request.query,
    )? {
        return Ok(Admission::SourceChanged(reason));
    }
    if let Some(reason) = quote_current(tx, request)? {
        return Ok(Admission::SourceChanged(reason));
    }
    let mut work_id = request.work_id.clone();
    let mut dispatch_control_revision = None;
    if let Some(dispatch) = &request.dispatch {
        if ctx.principal_kind() == crate::context::PrincipalKind::Human {
            return Err(StorageError::ScopeDenied);
        }
        let owner = managed_owner(tx, dispatch, route.session_id.as_ref())?;
        if work_id.as_ref().is_some_and(|id| id != &owner.work_id.0) {
            return Err(StorageError::ScopeDenied);
        }
        work_id = Some(owner.work_id.0);
        match control.begin_dispatch(
            tx,
            &DispatchRequest {
                root: dispatch.root_id.clone(),
                execution_id: dispatch.execution_id.clone(),
                owner_epoch: dispatch.owner_epoch,
                target: Target::Assignment(owner.id),
                purpose: if dispatch.implementation {
                    ActivationPurpose::Implementation
                } else {
                    ActivationPurpose::Planning
                },
            },
        )? {
            Ok(admitted) => dispatch_control_revision = Some(admitted.control_revision),
            Err(fenced) => return Ok(Admission::Fenced(fenced)),
        }
    }
    if let Some(session_id) = &route.session_id {
        let session = tx
            .sessions()
            .session(session_id)?
            .ok_or_else(|| invalid("missing inference session"))?;
        if session.closed() {
            return Err(StorageError::ScopeDenied);
        }
        if ctx.principal_kind() != crate::context::PrincipalKind::Host {
            let human = ctx.principal_kind() == crate::context::PrincipalKind::Human;
            if (!human
                && (ctx.session_id() != Some(session_id) || session.agent_id != *ctx.principal()))
                || (human && ctx.session_id().is_some_and(|id| id != session_id))
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        if request.expected_context_epoch != Some(session.context_epoch) {
            return Ok(Admission::SourceChanged(
                "session context epoch changed before inference admission".into(),
            ));
        }
        if work_id.is_none() {
            work_id = session.root_id.map(|id| id.0);
        }
        if session.project_id != route.project_id {
            return Err(StorageError::ScopeDenied);
        }
    }
    // Manual Human chats have no managed activation. Every autonomous work-owned request
    // must carry its real active turn, including coordinator requests without a worker ID.
    if work_id.is_some()
        && request.dispatch.is_none()
        && ctx.principal_kind() != crate::context::PrincipalKind::Human
    {
        return Err(StorageError::ScopeDenied);
    }
    let work = work_id
        .as_ref()
        .map(|id| tx.work().work(id))
        .transpose()?
        .flatten();
    if work_id.is_some() && work.is_none() {
        return Err(invalid("missing inference work"));
    }
    if let Some(work) = &work
        && route.project_id.as_ref() != Some(&work.project_id)
    {
        return Err(StorageError::ScopeDenied);
    }
    if request.dispatch.is_none()
        && let Some(work) = &work
    {
        let root = tx
            .sessions()
            .work_root(&RootId(work.id.clone()))?
            .ok_or_else(|| invalid("missing inference work root"))?;
        let allowed =
            control.evaluate(tx.runs(), &root, &Target::Root, ActivationPurpose::Planning)?;
        if !allowed.eligible {
            return Ok(Admission::Fenced(Fenced::Blocked(Box::new(allowed))));
        }
    }
    if let (Some(work), Some(owner), Some(session)) =
        (&work_id, &request.dispatch, &route.session_id)
        && prior_work_owner_unclosed(tx, work, owner, session, None)?
    {
        return Ok(Admission::Fenced(Fenced::LeaseLost(
            "an earlier work turn still has an unclosed inference transport".into(),
        )));
    }
    let feature_id = work.as_ref().and_then(|work| {
        if work.is_feature() {
            Some(work.id.clone())
        } else {
            work.parent_feature_id.clone()
        }
    });
    let mut job_run_revision = None;
    if let Some(run_id) = &request.job_run_id {
        let run = tx
            .jobs()
            .job_run(run_id)?
            .ok_or_else(|| invalid("missing inference job run"))?;
        if run.project_id.is_some() && run.project_id != route.project_id {
            return Err(StorageError::ScopeDenied);
        }
        // Delegated feature/issue work retains a finished run as provenance; its managed
        // root, not the schedule's later lifecycle, owns that work. Discovery is run-owned.
        if request.dispatch.is_none() && work_id.is_none() {
            let owned = crate::services::jobs::discovery::owned_run(tx, run_id)?;
            if owned.cancel_requested || owned.hold.is_some() || owned.status != "Running" {
                return Ok(Admission::Fenced(Fenced::StopRequested));
            }
            if prior_job_owner_unclosed(tx, run_id, owned.revision)? {
                return Ok(Admission::Fenced(Fenced::LeaseLost(
                    "an earlier job owner still has an unclosed inference transport".into(),
                )));
            }
            job_run_revision = Some(owned.revision);
            if owned.agent_actor.as_ref() != Some(ctx.principal())
                && ctx.principal_kind() != crate::context::PrincipalKind::Host
                && !crate::services::evals::runs::authorized_job_attempt(tx, ctx, &owned)?
            {
                return Err(StorageError::ScopeDenied);
            }
        }
    }
    let reserved = pricing::reservation(
        &request.quote,
        request.input_tokens,
        request.output_headroom,
        &request.pricing,
        &request.unit_headroom,
    )
    .map_err(|_| invalid("invalid monetary reservation"))?;
    if let Some(feature) = &feature_id
        && let Some(block) = budget::check(tx.usage(), feature, reserved.tracked_micro_usd)?
    {
        return Ok(Admission::Blocked(block));
    }
    let binding = AttemptBinding {
        execution_id: request
            .dispatch
            .as_ref()
            .map(|d| crate::protocol::ExecutionId(d.execution_id.clone())),
        owner_generation: request.dispatch.as_ref().map(|d| d.owner_epoch),
        control_revision: dispatch_control_revision,
        policy_revision: Some(ctx.policy_revision().get()),
    };
    let journal = tx
        .operations()
        .begin_attempt(&operation.id, operation.revision, binding)?;
    let connection = tx
        .router()
        .connection(&request.query.connection_id)?
        .ok_or_else(|| invalid("serving connection disappeared"))?;
    let access_mode = if connection.profile == "EmbeddedLocal" {
        if !connection.local_free
            || connection.endpoint != "embedded-local"
            || connection.credential_ref.is_some()
            || request.quote.classification != CostClassification::LocalFree
        {
            return Err(StorageError::ScopeDenied);
        }
        "Local"
    } else {
        let profile = crate::services::router::connections::profiles::profile(&connection.profile)
            .ok_or_else(|| invalid("unsupported serving profile"))?;
        if profile.subscription {
            "Subscription"
        } else {
            match profile.auth {
                crate::services::router::connections::profiles::Auth::ApiKey { required: true } => {
                    "ApiKey"
                }
                _ if connection.local_free => "Local",
                _ => "Custom",
            }
        }
    }
    .to_owned();
    let admitted = AdmittedSnapshot {
        admission_key: request.admission_key.clone(),
        intent_digest: digest,
        quote: request.quote.clone(),
        query: request.query.clone(),
        price_generation: request.price_generation,
        override_revision: request.override_revision,
        pricing: request.pricing.clone(),
        selection: request.selection.clone(),
        work_revision: work.as_ref().map(|w| w.revision),
        parent_feature_id: work.as_ref().and_then(|w| w.parent_feature_id.clone()),
        quoted_provider_model_id: request.query.provider_model_id.clone(),
        reservation_micro_usd: reserved.tracked_micro_usd,
        admitted_boot_id: journal.boot_id.clone(),
        host_process: host_process.cloned(),
        principal_revision,
        policy_digest,
        authority_project_id: ctx.project_id().cloned(),
        context_epoch: request.expected_context_epoch,
        job_run_revision,
        dispatch: request.dispatch.clone(),
        cache_diagnostics: request.cache_diagnostics.clone(),
    };
    let attempt = StoredInferenceAttempt {
        attempt_id: journal.id.0,
        request_id: request.request_id.clone(),
        operation_id: operation.id.clone(),
        attempt_number: journal.attempt_no,
        project_id: route.project_id,
        feature_id,
        work_id,
        assignment_id: request
            .dispatch
            .as_ref()
            .and_then(|d| d.assignment_id.clone()),
        execution_root_id: request.dispatch.as_ref().map(|d| d.root_id.clone()),
        execution_id: request.dispatch.as_ref().map(|d| d.execution_id.clone()),
        session_id: route.session_id,
        job_run_id: request.job_run_id.clone(),
        actor_id: request.actor_id.clone(),
        role: request.role.clone(),
        purpose: route.purpose,
        catalog_model_id: request.query.catalog_model_id.clone(),
        connection_id: request.query.connection_id.clone(),
        endpoint_profile: request.query.endpoint_profile.clone(),
        access_mode,
        // Configured/quoted upstream is retained in AdmittedSnapshot. Only a response
        // observation can establish which model the provider actually served.
        provider_model_id: None,
        pricing_snapshot: encoded(&admitted)?,
        state: AttemptState::Admitted,
        revision: 1,
        created_at_ms: tx.now_ms(),
    };
    tx.usage().insert_inference_attempt(&attempt)?;
    // Queue refusals, cancellation and failures before the first send still settle this
    // exact attempt. A later pin or protected transition invalidates its callbacks.
    if let Some(session) = ctx.session_id().or(attempt.session_id.as_ref())
        && let Some(stamp) =
            crate::services::approvals::disclosure::publication_stamp(tx.router(), session)?
    {
        tx.router()
            .record_protected_attempt(&attempt.attempt_id, &stamp)?;
    }
    let state = BalanceSummary {
        unknown_components: reserved.unknown_components,
        ..Default::default()
    };
    tx.usage().put_attempt_balance(
        &StoredAttemptBalance {
            attempt_id: attempt.attempt_id.clone(),
            revision: 1,
            priced_micro_usd: if request.quote.classification == CostClassification::LocalFree {
                Some(0)
            } else {
                None
            },
            reserved_micro_usd: reserved.tracked_micro_usd,
            classification: request.quote.classification,
            monetary_complete: request.quote.classification == CostClassification::LocalFree,
            incomplete: true,
            unknown_tail: false,
            local_quiescent: false,
            summary: encoded(&state)?,
        },
        None,
    )?;
    log(
        tx,
        &attempt,
        "InferenceAttemptAdmitted",
        None,
        json!({"reservationMicroUsd":reserved.tracked_micro_usd,"monetaryComplete":reserved.monetary_complete}),
    )?;
    Ok(Admission::Admitted {
        attempt,
        reused: false,
    })
}

pub(super) fn log(
    tx: &mut dyn WriteTransaction,
    attempt: &StoredInferenceAttempt,
    kind: &str,
    delta: Option<i64>,
    payload: Value,
) -> Result<(), StorageError> {
    let event = tx.new_id(crate::ports::IdKind::Event);
    tx.history().append(NewEvent {
        id: EventId(event.clone()),
        actor: attempt.actor_id.clone(),
        project_id: attempt.project_id.clone(),
        root_id: attempt
            .feature_id
            .clone()
            .or_else(|| attempt.work_id.clone())
            .map(RootId),
        operation_id: Some(attempt.operation_id.clone()),
        aggregate_kind: "inference_attempt".into(),
        aggregate_id: attempt.attempt_id.as_str().into(),
        aggregate_revision: attempt.revision,
        kind: kind.into(),
        payload: payload.clone(),
    })?;
    let created_at_ms = tx.now_ms();
    tx.usage().append_usage_change(&StoredUsageChange {
        event_id: event,
        attempt_id: Some(attempt.attempt_id.clone()),
        feature_id: attempt.feature_id.clone(),
        kind: kind.into(),
        delta_micro_usd: delta,
        payload,
        created_at_ms,
    })
}

fn managed_owner(
    tx: &mut dyn WriteTransaction,
    proof: &DispatchIdentity,
    session: Option<&Id>,
) -> Result<StoredAssignment, StorageError> {
    let session = session.ok_or_else(|| invalid("managed inference has no session"))?;
    let owner = managed_assignment(tx.runs(), proof)?
        .ok_or_else(|| invalid("managed inference owner is unavailable"))?;
    if !assignment_owns_turn(tx, &owner, proof, session)? {
        return Err(StorageError::ScopeDenied);
    }
    Ok(owner)
}

fn managed_assignment(
    runs: &dyn RunRead,
    proof: &DispatchIdentity,
) -> Result<Option<StoredAssignment>, StorageError> {
    match &proof.assignment_id {
        Some(id) => runs.assignment(id),
        None => crate::services::runs::coordinator(runs, &proof.root_id),
    }
}

fn assignment_owns_turn(
    tx: &mut dyn WriteTransaction,
    owner: &StoredAssignment,
    proof: &DispatchIdentity,
    session: &Id,
) -> Result<bool, StorageError> {
    if owner.root_id != proof.root_id
        || owner.session_id != *session
        || owner.generation != proof.assignment_generation
        || owner.execution_id.as_ref() != Some(&proof.execution_id)
        || !owner.state.is_live()
    {
        return Ok(false);
    }
    let current_boot = tx.store().boot_id.clone();
    Ok(tx.runs().session_turn(session)?.is_some_and(|turn| {
        turn.turn_id == proof.turn_id
            && turn.assignment_id == owner.id
            && turn.execution_id == proof.execution_id
            && turn.owner_epoch == proof.owner_epoch
            && Some(turn.boot_id) == current_boot
    }))
}

fn journal_attempt(
    tx: &mut dyn WriteTransaction,
    attempt: &StoredInferenceAttempt,
) -> Result<(OperationRecord, AttemptRecord), StorageError> {
    let op = tx
        .operations()
        .operation(&attempt.operation_id)?
        .ok_or_else(|| invalid("missing inference operation"))?;
    let journal = op
        .attempts
        .iter()
        .find(|a| a.id.0 == attempt.attempt_id)
        .cloned()
        .ok_or_else(|| invalid("missing inference journal attempt"))?;
    Ok((op, journal))
}

/// Final local admission, immediately before a transport starts. A membership move between
/// reservation and dispatch fences this attempt rather than charging its old owner for new work.
pub(crate) fn mark_dispatched(
    tx: &mut dyn WriteTransaction,
    control: &ControlService,
    id: &Id,
) -> Result<Admission, StorageError> {
    let mut attempt = tx
        .usage()
        .inference_attempt(id)?
        .ok_or_else(|| invalid("unknown inference attempt"))?;
    if matches!(
        attempt.state,
        AttemptState::Dispatched
            | AttemptState::Settled
            | AttemptState::UnknownTail
            | AttemptState::CancelledBeforeDispatch
    ) {
        return Ok(Admission::Admitted {
            attempt,
            reused: true,
        });
    }
    if attempt.state != AttemptState::Admitted {
        return Err(invalid("inference attempt is not dispatchable"));
    }
    let bound = snapshot(&attempt)?;
    let Some(connection) = tx.router().connection(&attempt.connection_id)? else {
        return Ok(Admission::SourceChanged(
            "serving connection was removed".into(),
        ));
    };
    if bound.quote.connection_revision != Some(connection.revision)
        || !connection.enabled
        || connection.lifecycle != "Connected"
    {
        return Ok(Admission::SourceChanged(
            "serving connection or billing policy changed".into(),
        ));
    }
    if let Some(revision) = bound.principal_revision
        && !tx
            .authority()
            .principal(&attempt.actor_id)?
            .is_some_and(|binding| binding.active && binding.revision == revision)
    {
        return Ok(Admission::SourceChanged(
            "inference principal was changed or revoked".into(),
        ));
    }
    if let Some(digest) = &bound.policy_digest
        && &crate::authority::policy::resolve_policy(
            tx.configuration(),
            bound.authority_project_id.as_ref(),
        )?
        .digest()
            != digest
    {
        return Ok(Admission::SourceChanged(
            "inference access policy changed".into(),
        ));
    }
    if tx.store().boot_id.as_ref() != Some(&bound.admitted_boot_id) {
        return Err(invalid("inference attempt belongs to an earlier host boot"));
    }
    if attempt.work_id.is_none()
        && let Some(run_id) = &attempt.job_run_id
    {
        let current = tx.jobs().job_run(run_id)?;
        if !current.is_some_and(|run| {
            Some(run.revision) == bound.job_run_revision
                && run.boot_id.as_ref() == Some(&bound.admitted_boot_id)
                && run.status == "Running"
                && !run.cancel_requested
                && run.hold.is_none()
        }) {
            return Ok(Admission::Fenced(Fenced::StopRequested));
        }
    }
    if let Some(work) = &attempt.work_id {
        let current = tx
            .work()
            .work(work)?
            .ok_or_else(|| invalid("missing inference work"))?;
        let owner = if current.is_feature() {
            Some(current.id.clone())
        } else {
            current.parent_feature_id.clone()
        };
        if owner != attempt.feature_id {
            return Ok(Admission::Fenced(Fenced::Invalid(
                "work membership changed after reservation".into(),
            )));
        }
        // A sibling can lose custody between reservation and the final transport admission.
        if current.is_feature()
            && let (Some(dispatch), Some(session)) = (&bound.dispatch, &attempt.session_id)
            && prior_work_owner_unclosed(tx, work, dispatch, session, Some(id))?
        {
            return Ok(Admission::Fenced(Fenced::LeaseLost(
                "an earlier work turn still has an unclosed inference transport".into(),
            )));
        }
    }
    if let Some(dispatch) = &bound.dispatch {
        let owner = managed_owner(tx, dispatch, attempt.session_id.as_ref())?;
        if let Err(fenced) = control.begin_dispatch(
            tx,
            &DispatchRequest {
                root: dispatch.root_id.clone(),
                execution_id: dispatch.execution_id.clone(),
                owner_epoch: dispatch.owner_epoch,
                target: Target::Assignment(owner.id),
                purpose: if dispatch.implementation {
                    ActivationPurpose::Implementation
                } else {
                    ActivationPurpose::Planning
                },
            },
        )? {
            return Ok(Admission::Fenced(fenced));
        }
    } else if let Some(work) = &attempt.work_id {
        let root = tx
            .sessions()
            .work_root(&RootId(work.clone()))?
            .ok_or_else(|| invalid("missing feature"))?;
        let allowed =
            control.evaluate(tx.runs(), &root, &Target::Root, ActivationPurpose::Planning)?;
        if !allowed.eligible {
            return Ok(Admission::Fenced(Fenced::Blocked(Box::new(allowed))));
        }
    }
    if let Some(session) = &attempt.session_id
        && tx
            .sessions()
            .session(session)?
            .as_ref()
            .map(|s| s.context_epoch)
            != bound.context_epoch
    {
        return Ok(Admission::SourceChanged(
            "session context epoch changed before transport dispatch".into(),
        ));
    }
    // The already-owned reservation is not reserved twice; actual spend and bootstrap remain
    // current gates even for a free or untracked route.
    if let Some(feature) = &attempt.feature_id
        && let Some(block) = budget::check(tx.usage(), feature, None)?
    {
        return Ok(Admission::Blocked(block));
    }
    let (op, journal) = journal_attempt(tx, &attempt)?;
    if op.latest_attempt().map(|a| &a.id) != Some(&journal.id) {
        return Err(invalid("inference journal owner was superseded"));
    }
    tx.operations().transition(
        &op.id,
        op.revision,
        Some(&journal.fence()),
        OperationState::Dispatching,
        Some(json!({"accountingAttemptId":attempt.attempt_id})),
    )?;
    let expected = attempt.revision;
    attempt.revision += 1;
    attempt.state = AttemptState::Dispatched;
    tx.usage().update_inference_attempt(&attempt, expected)?;
    log(
        tx,
        &attempt,
        "InferenceAttemptDispatched",
        None,
        json!({"attemptNumber":attempt.attempt_number}),
    )?;
    Ok(Admission::Admitted {
        attempt,
        reused: false,
    })
}

fn cap_text(text: &str) -> String {
    text.chars().take(REPORTED_LEXEME_CAP).collect()
}
/// Round a reported USD decimal to micro-USD half up. A value the ledger cannot hold becomes
/// the reason it stays an untracked component; it never fails the observation.
fn reported_usd_outcome(amount: &str) -> Result<i64, String> {
    reported_usd_micros(amount).map_err(|error| {
        match error {
            MoneyError::SubMicro => "reported USD amount rounds to zero micro-USD",
            MoneyError::Overflow => "reported USD amount exceeds the ledger range",
            MoneyError::InvalidDecimal => "reported USD amount exceeds the supported length",
        }
        .into()
    })
}
/// Validate the reported cost, round it from the full amount, then bound what is stored.
fn bound_reported_cost(
    observation: &Observation,
) -> Result<(Observation, Option<Result<i64, String>>), StorageError> {
    let mut bounded = observation.clone();
    let Some(reported) = &mut bounded.reported_cost else {
        return Ok((bounded, None));
    };
    if reported.currency.is_empty()
        || reported.currency.len() > 16
        || !reported.currency.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return Err(invalid("invalid usage currency"));
    }
    let mut parts = reported.amount.split('.');
    let whole = parts.next().unwrap_or("");
    let fraction = parts.next();
    if whole.is_empty()
        || !whole.bytes().all(|b| b.is_ascii_digit())
        || fraction.is_some_and(|f| f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()))
        || parts.next().is_some()
    {
        return Err(invalid("invalid reported amount"));
    }
    let outcome = reported
        .currency
        .eq_ignore_ascii_case("USD")
        .then(|| reported_usd_outcome(&reported.amount));
    if reported.amount.chars().count() > REPORTED_LEXEME_CAP {
        let mut amount = cap_text(&reported.amount);
        if amount.ends_with('.') {
            amount.pop();
        }
        reported.amount = amount;
    }
    reported.raw_lexeme = reported.raw_lexeme.as_deref().map(cap_text);
    Ok((bounded, outcome))
}

/// Dedupe immutable observations before merging fields. A later reported charge replaces an
/// estimate of the same attempt through one explicit delta, never a second expense.
pub fn observe(
    tx: &mut dyn WriteTransaction,
    control: &ControlService,
    id: &Id,
    observation: &Observation,
) -> Result<StoredAttemptBalance, StorageError> {
    if observation.key.is_empty() || observation.key.len() > 256 || observation.sequence <= 0 {
        return Err(invalid("invalid usage observation identity"));
    }
    let (bounded, reported_usd) = bound_reported_cost(observation)?;
    let observation = &bounded;
    let payload = encoded(observation)?;
    let digest = crate::fingerprint::canonical_digest(&payload)
        .map_err(|_| invalid("invalid usage observation"))?;
    if let Some(before) = tx.usage().usage_observation(id, &observation.key)? {
        if before.digest != digest {
            return Err(invalid("usage observation identity changed payload"));
        }
        return tx
            .usage()
            .attempt_balance(id)?
            .ok_or_else(|| invalid("missing observed balance"));
    }
    let mut attempt = tx
        .usage()
        .inference_attempt(id)?
        .ok_or_else(|| invalid("unknown inference attempt"))?;
    if !matches!(
        attempt.state,
        AttemptState::Dispatched | AttemptState::Settled | AttemptState::UnknownTail
    ) {
        return Err(invalid("usage is not bound to a dispatched attempt"));
    }
    let bound = snapshot(&attempt)?;
    let before = tx
        .usage()
        .attempt_balance(id)?
        .ok_or_else(|| invalid("missing inference balance"))?;
    let mut state = summary(&before)?;
    state
        .meter
        .observe(
            observation.sequence,
            observation.semantics,
            &observation.quantities,
        )
        .map_err(|_| invalid("invalid or out-of-order usage quantities"))?;
    if let Some(reported) = &observation.reported_cost {
        if reported.currency.is_empty()
            || reported.currency.len() > 16
            || !reported.currency.bytes().all(|b| b.is_ascii_alphabetic())
        {
            return Err(invalid("invalid usage currency"));
        }
        state.reported_cost = Some(reported.clone());
        (state.reported_micro_usd, state.reported_untracked) = match reported_usd {
            Some(Ok(micro_usd)) => (Some(micro_usd), None),
            Some(Err(reason)) => (None, Some(reason)),
            None => (None, None),
        };
    }
    if let Some(model) = &observation.provider_model_id {
        let _: crate::protocol::support::Text = serde_json::from_value(json!(model))
            .map_err(|_| invalid("invalid provider-resolved identity"))?;
        attempt.provider_model_id = Some(model.clone());
    }
    let mut priced = pricing::estimate(&bound.quote, &state.meter.quantities, &bound.pricing)
        .map_err(|_| invalid("usage estimate overflow or invalid quantities"))?;
    let mut effective = bound.quote.classification;
    if bound.quote.classification != CostClassification::LocalFree
        && attempt.provider_model_id.is_some()
        && attempt.provider_model_id != bound.quoted_provider_model_id
    {
        priced.tracked_micro_usd = None;
        priced.monetary_complete = false;
        priced.unknown_components =
            vec!["provider-resolved model has no exact admitted tariff".into()];
        effective = CostClassification::Untracked;
    }
    if bound.quote.classification != CostClassification::LocalFree
        && !state.pricing_dimension_mismatches.is_empty()
    {
        priced.tracked_micro_usd = None;
        priced.monetary_complete = false;
        priced.unknown_components = state.pricing_dimension_mismatches.clone();
        effective = CostClassification::Untracked;
    }
    // Billing access is an admitted transport fact, independent of whether a matching
    // API-equivalent tariff happened to be available when this attempt was quoted.
    let subscription = attempt.access_mode == "Subscription"
        || crate::services::router::connections::profiles::profile(&attempt.endpoint_profile)
            .is_some_and(|profile| profile.subscription);
    if let Some(reported) = &state.reported_cost
        && !subscription
        && !matches!(
            bound.quote.classification,
            CostClassification::LocalFree | CostClassification::SubscriptionApiEquivalent
        )
    {
        if reported.currency.eq_ignore_ascii_case("USD") {
            // Summaries stored before the rounded value was recorded carry a full amount.
            let outcome = match (state.reported_micro_usd, &state.reported_untracked) {
                (Some(micro_usd), _) => Ok(micro_usd),
                (None, Some(reason)) => Err(reason.clone()),
                (None, None) => reported_usd_outcome(&reported.amount),
            };
            match outcome {
                Ok(amount) => {
                    priced.tracked_micro_usd = Some(amount);
                    priced.monetary_complete = true;
                    priced.unknown_components.clear();
                    effective = CostClassification::ReportedCharge;
                }
                Err(reason) => {
                    priced.tracked_micro_usd = None;
                    priced.monetary_complete = false;
                    priced.unknown_components = vec![reason];
                    effective = CostClassification::Untracked;
                }
            }
        } else {
            priced.tracked_micro_usd = None;
            priced.monetary_complete = false;
            priced.unknown_components =
                vec!["reported currency has no configured USD conversion basis".into()];
            effective = CostClassification::Untracked;
        }
    }
    state.unknown_components = priced.unknown_components;
    let reserved = if matches!(
        attempt.state,
        AttemptState::Settled | AttemptState::UnknownTail
    ) {
        before.reserved_micro_usd
    } else {
        bound.reservation_micro_usd.map(|reserved| {
            reserved
                .saturating_sub(priced.tracked_micro_usd.unwrap_or(0))
                .max(0)
        })
    };
    let changed_model = attempt.provider_model_id
        != tx
            .usage()
            .inference_attempt(id)?
            .and_then(|a| a.provider_model_id);
    if changed_model {
        let expected = attempt.revision;
        attempt.revision += 1;
        tx.usage().update_inference_attempt(&attempt, expected)?;
    }
    let balance = StoredAttemptBalance {
        attempt_id: id.clone(),
        revision: before.revision + 1,
        priced_micro_usd: priced.tracked_micro_usd,
        reserved_micro_usd: reserved,
        classification: effective,
        monetary_complete: priced.monetary_complete,
        incomplete: before.incomplete,
        unknown_tail: before.unknown_tail,
        local_quiescent: before.local_quiescent,
        summary: encoded(&state)?,
    };
    let recorded_at_ms = tx.now_ms();
    tx.usage()
        .insert_usage_observation(&StoredUsageObservation {
            attempt_id: id.clone(),
            observation_key: observation.key.clone(),
            sequence: observation.sequence,
            digest,
            payload: payload.clone(),
            recorded_at_ms,
        })?;
    tx.usage()
        .put_attempt_balance(&balance, Some(before.revision))?;
    tx.operations().observe(
        &attempt.operation_id,
        attempt.attempt_number,
        json!({"usageObservation":observation.key,"sequence":observation.sequence}),
    )?;
    let delta = match (before.priced_micro_usd, balance.priced_micro_usd) {
        (None, None) => None,
        (before, after) => Some(
            after
                .unwrap_or(0)
                .checked_sub(before.unwrap_or(0))
                .ok_or_else(|| invalid("cost correction overflow"))?,
        ),
    };
    log(
        tx,
        &attempt,
        "InferenceUsageObserved",
        delta,
        json!({
            "observationKey": observation.key,
            "pricedMicroUsd": balance.priced_micro_usd,
            "classification": balance.classification.as_str(),
            "monetaryComplete": balance.monetary_complete,
            "unknownComponents": state.unknown_components
        }),
    )?;
    if let Some(feature) = &attempt.feature_id
        && let Some(work) = tx.work().work(feature)?
    {
        budget::reconcile(tx, control, &work)?;
    }
    Ok(balance)
}

pub(super) fn note_unclosed_owner(
    tx: &mut dyn WriteTransaction,
    attempt: &StoredInferenceAttempt,
    reason: &str,
    unknown_tail: bool,
) -> Result<(), StorageError> {
    let Some(before) = tx.usage().attempt_balance(&attempt.attempt_id)? else {
        return Ok(());
    };
    let mut state = summary(&before)?;
    if state.custody_recovery_reason.as_deref() == Some(reason)
        && (!unknown_tail || before.unknown_tail)
    {
        return Ok(());
    }
    state.custody_recovery_reason = Some(reason.into());
    let balance = StoredAttemptBalance {
        revision: before.revision + 1,
        incomplete: true,
        unknown_tail: before.unknown_tail || unknown_tail,
        summary: encoded(&state)?,
        ..before.clone()
    };
    tx.usage()
        .put_attempt_balance(&balance, Some(before.revision))?;
    log(
        tx,
        attempt,
        "InferenceOwnerUnverified",
        None,
        json!({"reason":reason,"localTransportClosed":false,"reservationRetained":balance.reserved_micro_usd}),
    )
}

/// Constructed only by the owned source driver after its local transport has actually exited.
/// It says nothing about a missing remote tail or an as-yet unreported provider charge.
pub struct LocalQuiescence {
    pub(super) attempt_id: Id,
    pub(super) boot_id: Id,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptEnd {
    Completed,
    ToolCallsReady,
    Incomplete,
    Failed,
    Cancelled,
    UnknownTail,
}
impl AttemptEnd {
    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "Completed",
            Self::ToolCallsReady => "ToolCallsReady",
            Self::Incomplete => "Incomplete",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
            Self::UnknownTail => "UnknownTail",
        }
    }
}

pub(super) fn settle(
    tx: &mut dyn WriteTransaction,
    control: &ControlService,
    closed: &LocalQuiescence,
    outcome: AttemptEnd,
) -> Result<StoredAttemptBalance, StorageError> {
    let mut attempt = tx
        .usage()
        .inference_attempt(&closed.attempt_id)?
        .ok_or_else(|| invalid("unknown quiesced attempt"))?;
    let bound = snapshot(&attempt)?;
    if bound.admitted_boot_id != closed.boot_id {
        return Err(invalid("transport quiescence belongs to another owner"));
    }
    if !matches!(
        attempt.state,
        AttemptState::Dispatched | AttemptState::Settled | AttemptState::UnknownTail
    ) {
        return Err(invalid("attempt was never dispatched"));
    }
    let before = tx
        .usage()
        .attempt_balance(&attempt.attempt_id)?
        .ok_or_else(|| invalid("missing inference balance"))?;
    let mut state = summary(&before)?;
    if state.finished_at_ms.is_some()
        && state.outcome.as_deref() == Some(outcome.label())
        && before.reserved_micro_usd.is_none()
    {
        return Ok(before);
    }
    state.finished_at_ms = Some(tx.now_ms());
    state.outcome = Some(outcome.label().into());
    let expected = attempt.revision;
    attempt.revision += 1;
    attempt.state = if outcome == AttemptEnd::UnknownTail {
        AttemptState::UnknownTail
    } else {
        AttemptState::Settled
    };
    tx.usage().update_inference_attempt(&attempt, expected)?;
    let balance = StoredAttemptBalance {
        attempt_id: attempt.attempt_id.clone(),
        revision: before.revision + 1,
        priced_micro_usd: before.priced_micro_usd,
        reserved_micro_usd: None,
        classification: before.classification,
        monetary_complete: before.monetary_complete,
        incomplete: !matches!(outcome, AttemptEnd::Completed | AttemptEnd::ToolCallsReady),
        unknown_tail: outcome == AttemptEnd::UnknownTail,
        local_quiescent: true,
        summary: encoded(&state)?,
    };
    tx.usage()
        .put_attempt_balance(&balance, Some(before.revision))?;
    let (op, journal) = journal_attempt(tx, &attempt)?;
    let observation = json!({"outcome":outcome.label(),"transportQuiescent":true,"accountingAttemptId":attempt.attempt_id});
    if op
        .latest_attempt()
        .is_some_and(|last| last.id == journal.id)
        && matches!(
            op.state,
            OperationState::Dispatching
                | OperationState::OutcomeUnknown
                | OperationState::NeedsInput
        )
    {
        let to = match outcome {
            AttemptEnd::Completed | AttemptEnd::ToolCallsReady => OperationState::ObservedComplete,
            AttemptEnd::UnknownTail => OperationState::OutcomeUnknown,
            _ => OperationState::Failed,
        };
        if op.state != to && transition_allowed(op.state, to) {
            tx.operations().transition(
                &op.id,
                op.revision,
                Some(&journal.fence()),
                to,
                Some(observation.clone()),
            )?;
        } else {
            tx.operations()
                .observe(&op.id, journal.attempt_no, observation)?;
        }
    } else {
        tx.operations()
            .observe(&op.id, journal.attempt_no, observation)?;
    }
    log(
        tx,
        &attempt,
        "InferenceAttemptSettled",
        None,
        json!({
            "outcome": outcome.label(),
            "releasedReservationMicroUsd": before.reserved_micro_usd,
            "unknownTail": balance.unknown_tail,
            "monetaryComplete": balance.monetary_complete
        }),
    )?;
    if let Some(feature) = &attempt.feature_id
        && let Some(work) = tx.work().work(feature)?
    {
        budget::reconcile(tx, control, &work)?;
    }
    Ok(balance)
}

/// Records the host's local cancellation request without asserting a provider outcome.
pub(crate) fn note_cancellation_requested(
    tx: &mut dyn WriteTransaction,
    attempt: &StoredInferenceAttempt,
) -> Result<(), StorageError> {
    let current = tx
        .usage()
        .inference_attempt(&attempt.attempt_id)?
        .ok_or_else(|| invalid("missing cancellation attempt"))?;
    if current.pricing_snapshot != attempt.pricing_snapshot
        || current.state != AttemptState::Dispatched
    {
        return Ok(());
    }
    let before = tx
        .usage()
        .attempt_balance(&attempt.attempt_id)?
        .ok_or_else(|| invalid("missing cancellation balance"))?;
    let mut state = summary(&before)?;
    if state.cancellation_requested {
        return Ok(());
    }
    state.cancellation_requested = true;
    let balance = StoredAttemptBalance {
        revision: before.revision + 1,
        summary: encoded(&state)?,
        ..before.clone()
    };
    tx.usage()
        .put_attempt_balance(&balance, Some(before.revision))?;
    log(
        tx,
        attempt,
        "InferenceCancellationRequested",
        None,
        json!({"localCancellationRequested":true}),
    )?;
    Ok(())
}

/// A preflight fenced by membership, policy or budget never opened a transport. Retiring that
/// reservation cannot cancel a newer journal attempt or fabricate a provider cancellation.
pub fn cancel_admitted(
    tx: &mut dyn WriteTransaction,
    id: &Id,
    reason: &str,
) -> Result<StoredAttemptBalance, StorageError> {
    let mut attempt = tx
        .usage()
        .inference_attempt(id)?
        .ok_or_else(|| invalid("unknown inference attempt"))?;
    let before = tx
        .usage()
        .attempt_balance(id)?
        .ok_or_else(|| invalid("missing inference balance"))?;
    if attempt.state == AttemptState::CancelledBeforeDispatch {
        return Ok(before);
    }
    if attempt.state != AttemptState::Admitted {
        return Err(invalid(
            "a dispatched inference requires actual transport quiescence",
        ));
    }
    let expected = attempt.revision;
    attempt.revision += 1;
    attempt.state = AttemptState::CancelledBeforeDispatch;
    tx.usage().update_inference_attempt(&attempt, expected)?;
    let mut state = summary(&before)?;
    state.finished_at_ms = Some(tx.now_ms());
    state.outcome = Some("CancelledBeforeDispatch".into());
    state.unknown_components.clear();
    let balance = StoredAttemptBalance {
        attempt_id: id.clone(),
        revision: before.revision + 1,
        priced_micro_usd: Some(0),
        reserved_micro_usd: None,
        classification: before.classification,
        monetary_complete: true,
        incomplete: false,
        unknown_tail: false,
        local_quiescent: true,
        summary: encoded(&state)?,
    };
    tx.usage()
        .put_attempt_balance(&balance, Some(before.revision))?;
    let (op, journal) = journal_attempt(tx, &attempt)?;
    if op
        .latest_attempt()
        .is_some_and(|last| last.id == journal.id)
        && op.state == OperationState::Preflighted
    {
        tx.operations().transition(
            &op.id,
            op.revision,
            Some(&journal.fence()),
            OperationState::CancelledBeforeDispatch,
            Some(json!({"reason":reason})),
        )?;
    }
    log(
        tx,
        &attempt,
        "InferenceAttemptCancelledBeforeDispatch",
        None,
        json!({"reason":reason,"releasedReservationMicroUsd":before.reserved_micro_usd}),
    )?;
    Ok(balance)
}
