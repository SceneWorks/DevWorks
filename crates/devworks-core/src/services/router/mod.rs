//! `InferenceRouter`: direct tiers, named models, Open Router Auto, effort, availability and
//! durable session pins behind `router.catalog`, `.route`, `.pin`, `.availability` and
//! `.request_status`, registered through [`crate::services::UseCases::with_router`]. The native
//! composer and agent tools reach the same use cases through the gateway; host inference
//! pipelines use [`InferenceRouter::route_auxiliary`] and [`InferenceRouter::admit_request`].
//!
//! # Intent (ROUTE-19)
//!
//! * `Tier {Max|High|Mid|Low}` pools the members configured in Settings
//!   (`routing.tier<Tier>.members`, in order). Membership is editable configuration: any
//!   catalog model, including a custom one, joins a tier by being listed there.
//! * `Model {modelId}` names that catalog model directly. A named model is never translated to a
//!   tier: when it is not eligible the request waits or is refused, it does not fail over.
//! * `OpenRouterAuto` is OpenRouter's own automatic upstream route (an `OpenRouterChat` catalog
//!   entry with upstream `openrouter/auto` or `openrouter/auto-beta`), never a synonym for a
//!   DevWorks tier.
//!
//! # Eligibility (ROUTE-03, ROUTE-13, ROUTE-20)
//!
//! A pooled model is eligible when it is enabled, declares every required capability (`vision`,
//! `tools`, `context:N` with a declared window) and the requested effort, has a usable
//! connection of its endpoint profile ([`ConnectionDirectory`]: connected, and listing the model
//! once discovered) and is not cooling. `Default` effort delegates to the provider; an explicit
//! effort is honoured exactly or the model is ineligible, so a failover can never drop it.
//! Unknown capability labels are refused, never ignored.
//!
//! # Pins (ROUTE-14, ROUTE-15)
//!
//! Every session has at most one pin. `router.route` reuses an eligible pin for the same intent
//! and effort (`NoChange`); otherwise it allocates one in the same unit of work as the receipt:
//! a tier takes one durable round-robin turn over its eligible members, a named model or Open
//! Router Auto takes that route. A pin whose model became ineligible fails over to an eligible
//! replacement of the same pool (never another tier) and keeps it after the original recovers.
//! An effort change on a model that declares the new effort keeps the model. `router.pin` is
//! the explicit change at a request boundary (expected pin revision; capabilities of the last
//! routed request still apply). When nothing in the pool is eligible the command is refused and
//! the pin is unchanged: `CapacityWait` while a cooldown is the only obstacle (the earliest
//! expiry is `router.availability`'s `retryAtMs`), `CredentialsRequired` when a sign-in would
//! help, `UnsupportedCapability` otherwise. Restoring a pin never resumes feature or issue work.
//!
//! # Auxiliary requests
//!
//! Titles, compaction, enrichment and vision extraction use
//! [`InferenceRouter::route_auxiliary`]: the session's pin when it is eligible, otherwise the
//! first eligible member of the requested pool, without taking a round-robin turn or writing
//! the session's pin.
//! Embeddings use the explicitly selected, persistently qualified space from
//! [`embedding_spaces::EmbeddingSpaceService`]; they never select a conversation model or tier.
//!
//! # Retained CodeGraph behavior
//!
//! `LlmProvidersController.ListProviderModels` maps to `router.catalog`; its provider and
//! analysis/review/assistant configuration endpoints map to `router.connections` and
//! `router.configure` (the provider-connection item) and to the routing settings.
pub mod accounting;
pub mod auto_routing;
pub mod connections;
mod decision_models;
pub mod decisions;
pub mod embedding_spaces;
pub mod latest;
pub mod qualified_adapter;
pub mod select;
pub mod trial_profile;

use crate::context::{InvocationContext, PrincipalKind};
use crate::gateway::{AdmittedCommand, AdmittedQuery};
use crate::operations::{OperationInput, router as ops};
use crate::ports::router::ConnectionDirectory;
use crate::ports::storage::{
    ConfigScope, ConfigurationRead, HistoryRead, NewEvent, NewOperation, PIN_REASONS, ReadSnapshot,
    RouterRead, StorageError, StoredConnection, StoredCooldown, StoredPin, StoredRouteModel,
    StoredRouteRequest, StoredSession, WriteTransaction,
};
use crate::ports::{
    Clock, CommandHandler, Decided, HandlerFailure, IdKind, IdSource, QueryAnswer, QueryHandler,
};
use crate::protocol::records::{
    EffortName, EndpointKind, OperationRef, RouteAvailability, RouteCatalogModel, RouteChoice,
    RouteIntent, RouteModel, TierName,
};
use crate::protocol::results::{DomainDecision, OperationResult};
use crate::protocol::support::{BoundedList, BoundedText};
use crate::protocol::{
    ActorId, CorrelationId, Counter, DomainErrorCode, DomainFault, EventId, Id, OperationId,
    ProjectId, RetryAdvice, RevisionDimension, RootId,
};
use crate::services::cursor::{self, CursorBinding};
use crate::services::kernel::{
    Failure, Refusal, counter, decided, label, not_found, project_visible, query_fault, rev,
    visible_session,
};
use crate::settings::catalog::descriptor;
use crate::settings::model::{chain, current_chain};
use select::{Assessed, Need, Unavailable};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The operations [`InferenceRouter`] is registered for.
pub const OPERATIONS: [&str; 6] = [
    "router.catalog",
    "router.route",
    "router.pin",
    "router.availability",
    "router.request_status",
    "router.decision_models",
];

/// Tiers in selector order, with their membership setting.
pub const TIERS: [(&str, &str); 4] = [
    ("Max", "routing.tierMax.members"),
    ("High", "routing.tierHigh.members"),
    ("Mid", "routing.tierMid.members"),
    ("Low", "routing.tierLow.members"),
];
/// History aggregate of a session's route pin (its ID is the session ID).
pub const PIN_AGGREGATE: &str = "route_pin";
/// History event of a written pin.
pub const PIN_EVENT: &str = "RoutePinned";
/// Journal capability of a logical inference request.
pub const REQUEST_CAPABILITY: &str = "router.request";
/// The most catalog rows the router reads for one decision.
const CATALOG_LIMIT: u16 = 500;

/// What an inference request is for. Only a conversation request (`router.route`) allocates or
/// replaces a session pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Conversation,
    Compaction,
    Title,
    Enrichment,
    Embedding,
    Vision,
    Decision,
    TierClassification,
}
impl Purpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Conversation => "Conversation",
            Self::Compaction => "Compaction",
            Self::Title => "Title",
            Self::Enrichment => "Enrichment",
            Self::Embedding => "Embedding",
            Self::Vision => "Vision",
            Self::Decision => "Decision",
            Self::TierClassification => "TierClassification",
        }
    }
}

/// An auxiliary route request (no pin is written).
#[derive(Clone, Debug)]
pub struct AuxiliaryRequest {
    pub purpose: Purpose,
    /// The conversation it serves, whose eligible pin it reuses.
    pub session_id: Option<Id>,
    pub intent: RouteIntent,
    pub effort: EffortName,
    pub required_capabilities: Vec<String>,
}
/// The route an auxiliary request takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuxiliaryRoute {
    pub model_id: Id,
    pub connection_id: Id,
    pub upstream_model_id: String,
    pub endpoint_profile: String,
    /// `EffortName` wire names.
    pub requested_effort: String,
    pub effective_effort: String,
    /// The session pin it reused, if any.
    pub pin_id: Option<Id>,
}
impl AuxiliaryRoute {
    /// Carry the route's actual pin into durable admission, including a named local
    /// override of a separately configured auxiliary pool.
    pub fn selection(
        &self,
        read: &dyn RouterRead,
        source: Option<&Id>,
        fallback: RouteIntent,
    ) -> Result<(RouteIntent, Option<accounting::PinFence>), StorageError> {
        let Some(id) = &self.pin_id else {
            return Ok((fallback, None));
        };
        let pin = read
            .session_pin(source.ok_or(StorageError::ScopeDenied)?)?
            .filter(|p| {
                p.pin_id == *id
                    && p.model_id == self.model_id
                    && p.connection_id == self.connection_id
            })
            .ok_or(StorageError::ScopeDenied)?;
        Ok((
            intent_of(&pin.intent)?,
            Some(accounting::PinFence {
                id: id.clone(),
                revision: pin.revision,
            }),
        ))
    }
}

/// Why a route is unavailable, with the pool's block codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteBlocked {
    pub unavailable: Unavailable,
    pub codes: Vec<&'static str>,
}

/// What a logical-request pipeline records when it admits an inference request routed by this
/// service (the provider transports bind here).
#[derive(Clone, Debug)]
pub struct RequestAdmission {
    pub request_id: Id,
    pub purpose: Purpose,
    pub session_id: Option<Id>,
    pub project_id: Option<ProjectId>,
    pub root_id: Option<RootId>,
    pub model_id: Id,
    pub connection_id: Id,
    pub pin_id: Option<Id>,
    /// Digest of the normalized request.
    pub args_digest: String,
}

pub struct InferenceRouter {
    ids: Arc<dyn IdSource>,
    clock: Arc<dyn Clock>,
    connections: Arc<dyn ConnectionDirectory>,
}

// ---------------------------------------------------------------------------------------------
// Wire helpers

fn wire<T: Serialize>(v: &T) -> String {
    serde_json::to_value(v)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}
fn parse_wire<T: DeserializeOwned>(s: &str) -> Result<T, StorageError> {
    serde_json::from_value(Value::String(s.to_owned()))
        .map_err(|_| StorageError::InvalidRecord(format!("stored router value {s}")))
}
/// The canonical stored form of an intent (fields are emitted in declaration order).
pub fn intent_key(intent: &RouteIntent) -> String {
    serde_json::to_string(intent).unwrap_or_default()
}
fn intent_of(key: &str) -> Result<RouteIntent, StorageError> {
    serde_json::from_str(key).map_err(|_| StorageError::InvalidRecord("stored route intent".into()))
}
fn wire_label(s: &str) -> BoundedText<1, 256> {
    label(s, "unknown")
}

/// A concrete pin never follows identity edits to its mutable catalog configuration row.
fn pin_matches_model(pin: &StoredPin, model: &StoredRouteModel) -> bool {
    pin.upstream_model_id.as_deref() == Some(model.upstream_model_id.as_str())
        && pin.endpoint_profile.as_deref() == Some(model.endpoint_profile.as_str())
}

/// The wire choice of a stored pin.
pub fn choice_of(pin: &StoredPin) -> Result<RouteChoice, StorageError> {
    Ok(RouteChoice {
        model_id: pin.model_id.clone(),
        connection_id: pin.connection_id.clone(),
        intent: intent_of(&pin.intent)?,
        requested_effort: parse_wire(&pin.requested_effort)?,
        effective_effort: parse_wire(&pin.effective_effort)?,
        pin_id: pin.pin_id.clone(),
        pin_revision: rev(pin.revision),
        replaced_pin_id: pin.replaced_pin_id.clone(),
        resolved_upstream_model_id: pin.upstream_model_id.clone().map(BoundedText),
        resolved_endpoint_profile: pin
            .endpoint_profile
            .as_deref()
            .map(parse_wire)
            .transpose()?,
        resolved_identity_origin: Some(wire_label(&pin.identity_origin)),
    })
}

/// The wire record of a catalog model with its tier memberships.
pub fn route_model(
    m: &StoredRouteModel,
    members: &BTreeMap<&'static str, Vec<Id>>,
) -> Result<RouteModel, StorageError> {
    let mut tiers = Vec::new();
    for (tier, _) in TIERS {
        if members.get(tier).is_some_and(|ids| ids.contains(&m.id)) {
            tiers.push(parse_wire::<TierName>(tier)?);
        }
    }
    let efforts = m
        .efforts
        .iter()
        .map(|e| parse_wire::<EffortName>(e))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RouteModel {
        id: m.id.clone(),
        display_name: wire_label(&m.display_name),
        endpoint_profile: parse_wire::<EndpointKind>(&m.endpoint_profile)?,
        upstream_model_id: BoundedText(m.upstream_model_id.clone()),
        enabled: m.enabled,
        tier_memberships: BoundedList(tiers),
        efforts: BoundedList(efforts),
        image_input: m.image_input,
        tools: m.tools,
        revision: rev(m.revision),
        context_tokens: m
            .context_tokens
            .filter(|n| *n > 0)
            .map(|n| crate::protocol::support::PositiveCounter(n.to_string())),
        connection_id: m.connection_id.clone(),
    })
}

/// Query-only projection; configuration input remains the exact concrete model record.
fn catalog_model(
    m: &StoredRouteModel,
    members: &BTreeMap<&'static str, Vec<Id>>,
) -> Result<RouteCatalogModel, StorageError> {
    let m = route_model(m, members)?;
    Ok(RouteCatalogModel {
        id: m.id,
        display_name: m.display_name,
        endpoint_profile: m.endpoint_profile,
        upstream_model_id: m.upstream_model_id,
        enabled: m.enabled,
        tier_memberships: m.tier_memberships,
        efforts: m.efforts,
        image_input: m.image_input,
        tools: m.tools,
        revision: m.revision,
        context_tokens: m.context_tokens,
        connection_id: m.connection_id,
        latest_family: None,
        resolves_to_model_ids: None,
        available: None,
        availability_reason: None,
        offered_efforts: None,
    })
}

/// The explicit efforts `models` declare between them, lowest first, each once. Default is never
/// listed: every selection offers it.
fn offered_efforts<'a>(
    models: impl IntoIterator<Item = &'a StoredRouteModel>,
) -> Result<crate::protocol::support::Items<EffortName>, StorageError> {
    const ORDER: [&str; 6] = ["Minimal", "Low", "Medium", "High", "XHigh", "Max"];
    let declared: Vec<&String> = models.into_iter().flat_map(|m| &m.efforts).collect();
    ORDER
        .into_iter()
        .filter(|effort| declared.iter().any(|d| d.as_str() == *effort))
        .map(parse_wire::<EffortName>)
        .collect::<Result<Vec<_>, _>>()
        .map(BoundedList)
}

// ---------------------------------------------------------------------------------------------
// Routing facts

/// Everything one routing decision reads, gathered once.
struct Facts {
    members: BTreeMap<&'static str, Vec<Id>>,
    models: BTreeMap<String, StoredRouteModel>,
    /// Display order.
    ordered: Vec<Id>,
    cooling: BTreeMap<String, i64>,
    /// Qualified adapter routes that failed durable admission, integrity, revocation, or LocalFree checks.
    adapter_blocks: BTreeMap<String, &'static str>,
    /// Verified base route upstream model IDs for admitted qualified adapter routes (used for
    /// `EmbeddedLocal` discovery checks against installed snapshot IDs in `discovered`).
    adapter_base_routes: BTreeMap<String, String>,
}

/// The configured members of every tier (Settings, workspace scope), in order.
pub fn tier_members(
    read: &dyn ConfigurationRead,
) -> Result<BTreeMap<&'static str, Vec<Id>>, StorageError> {
    let layers = current_chain(read, &ConfigScope::Workspace)?;
    let mut out = BTreeMap::new();
    for (tier, key) in TIERS {
        let d = descriptor(key).expect("catalog setting");
        let entries = chain(d, &layers).map_err(|m| {
            StorageError::InvalidRecord(format!("{} stored under another schema", m.key))
        })?;
        let value = entries
            .first()
            .map(|e| e.value.value.0.clone())
            .unwrap_or_else(|| d.default_value());
        let ids = value
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().and_then(|s| Id::new(s).ok()))
                    .collect()
            })
            .unwrap_or_default();
        out.insert(tier, ids);
    }
    Ok(out)
}

fn round_robin_index(turn: i64, len: usize) -> usize {
    turn.rem_euclid(len as i64) as usize
}

fn all_models(read: &dyn RouterRead) -> Result<Vec<StoredRouteModel>, StorageError> {
    let mut out: Vec<StoredRouteModel> = Vec::new();
    loop {
        let after = out.last().map(|m| (m.position, m.id.as_str()));
        let page = read.route_models(after, CATALOG_LIMIT)?;
        let full = page.len() == CATALOG_LIMIT as usize;
        out.extend(page);
        if !full {
            return Ok(out);
        }
    }
}

/// Native route inputs that can alter either arm. Discovery, credential generations,
/// account state and cooldown expiry can change independently of a settings save.
pub(crate) fn trial_environment(read: &dyn RouterRead, now: i64) -> Result<String, StorageError> {
    let models = all_models(read)?
        .into_iter()
        .map(|m| (m.id, m.revision))
        .collect::<Vec<_>>();
    let decisions = connections::all_decision_models(read)?
        .into_iter()
        .map(|m| (m.id, m.revision))
        .collect::<Vec<_>>();
    let accounts = connections::all_connections(read)?
        .into_iter()
        .map(|c| {
            (
                c.id,
                c.revision,
                c.account_revision,
                c.access_expires_at_ms.is_some_and(|at| at <= now),
            )
        })
        .collect::<Vec<_>>();
    let cooldowns = read
        .cooldowns()?
        .into_iter()
        .map(|c| (c.model_id, c.until_ms, c.observed_at_ms, c.until_ms > now))
        .collect::<Vec<_>>();
    Ok(crate::fingerprint::canonical_digest_or_text(
        &serde_json::json!([models, decisions, accounts, cooldowns]),
    ))
}

fn collect_adapter_connections(
    rows: &[StoredRouteModel],
    router: &dyn RouterRead,
) -> Result<BTreeMap<String, Option<StoredConnection>>, StorageError> {
    let mut conns = BTreeMap::new();
    for row in rows {
        if qualified_adapter::is_qualified_adapter_upstream(&row.upstream_model_id) {
            let conn = row
                .connection_id
                .as_ref()
                .map(|id| router.connection(id))
                .transpose()?
                .flatten();
            conns.insert(row.id.as_str().to_owned(), conn);
        }
    }
    Ok(conns)
}

fn collect_adapter_state(
    rows: &[StoredRouteModel],
    conns: &BTreeMap<String, Option<StoredConnection>>,
    history: &dyn HistoryRead,
) -> (BTreeMap<String, &'static str>, BTreeMap<String, String>) {
    let mut blocks = BTreeMap::new();
    let mut base_routes = BTreeMap::new();
    for row in rows {
        if qualified_adapter::is_qualified_adapter_upstream(&row.upstream_model_id) {
            let conn = conns.get(row.id.as_str()).and_then(|c| c.as_ref());
            match qualified_adapter::verify_catalog_adapter_eligibility(row, conn, history) {
                Ok(Some(record)) => {
                    let base = rows.iter().find(|candidate| {
                        candidate.id == record.base_route_model_id
                            && !qualified_adapter::is_qualified_adapter_upstream(
                                &candidate.upstream_model_id,
                            )
                            && (row.endpoint_profile
                                != qualified_adapter::QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                                || (candidate.endpoint_profile
                                    == qualified_adapter::QUALIFIED_ADAPTER_EMBEDDED_PROFILE
                                    && candidate.connection_id == row.connection_id))
                    });
                    match base {
                        None => {
                            blocks.insert(
                                row.id.as_str().to_owned(),
                                qualified_adapter::ADAPTER_BASE_ROUTE_MISSING,
                            );
                        }
                        Some(base) => {
                            base_routes
                                .insert(row.id.as_str().to_owned(), base.upstream_model_id.clone());
                        }
                    }
                }
                Ok(None) => {}
                Err(code) => {
                    blocks.insert(row.id.as_str().to_owned(), code);
                }
            }
        }
    }
    (blocks, base_routes)
}

fn facts(snapshot: &dyn ReadSnapshot, now: i64) -> Result<Facts, StorageError> {
    facts_with(
        tier_members(snapshot.configuration())?,
        snapshot.router(),
        snapshot.history(),
        now,
    )
}
fn routing_models(router: &dyn RouterRead) -> Result<Vec<StoredRouteModel>, StorageError> {
    let mut rows = all_models(router)?;
    // An older store could contain a user model whose ID is the exact identity of an
    // installed snapshot. Preserve its configuration without offering that name for egress.
    let conflicts = rows
        .iter_mut()
        .filter(|m| {
            m.endpoint_profile != "EmbeddedLocal"
                && crate::fingerprint::is_sha256_hex(m.id.as_str())
        })
        .collect::<Vec<_>>();
    if !conflicts.is_empty() {
        let registered = router.local_snapshots()?;
        for model in conflicts {
            if registered
                .iter()
                .any(|row| row.identity == model.id.as_str())
            {
                model.enabled = false;
            }
        }
    }
    Ok(rows)
}

fn facts_with(
    members: BTreeMap<&'static str, Vec<Id>>,
    router: &dyn RouterRead,
    history: &dyn HistoryRead,
    now: i64,
) -> Result<Facts, StorageError> {
    let rows = routing_models(router)?;
    let conns = collect_adapter_connections(&rows, router)?;
    let (adapter_blocks, adapter_base_routes) = collect_adapter_state(&rows, &conns, history);
    let ordered = rows.iter().map(|m| m.id.clone()).collect();
    let models = rows
        .into_iter()
        .map(|m| (m.id.as_str().to_owned(), m))
        .collect();
    let cooldowns: Vec<StoredCooldown> = router.cooldowns()?;
    Ok(Facts {
        members,
        models,
        ordered,
        cooling: select::active_cooldowns(&cooldowns, now),
        adapter_blocks,
        adapter_base_routes,
    })
}
fn facts_from_tx(
    members: BTreeMap<&'static str, Vec<Id>>,
    tx: &mut dyn WriteTransaction,
    now: i64,
) -> Result<Facts, StorageError> {
    let (rows, conns, cooldowns) = {
        let router = tx.router();
        let rows = routing_models(router)?;
        let conns = collect_adapter_connections(&rows, router)?;
        let cooldowns = router.cooldowns()?;
        (rows, conns, cooldowns)
    };
    let (adapter_blocks, adapter_base_routes) = collect_adapter_state(&rows, &conns, tx.history());
    let ordered = rows.iter().map(|m| m.id.clone()).collect();
    let models = rows
        .into_iter()
        .map(|m| (m.id.as_str().to_owned(), m))
        .collect();
    Ok(Facts {
        members,
        models,
        ordered,
        cooling: select::active_cooldowns(&cooldowns, now),
        adapter_blocks,
        adapter_base_routes,
    })
}

impl Facts {
    /// The model IDs `intent` pools, in allocation order.
    fn pool(&self, intent: &RouteIntent) -> Vec<Id> {
        match intent {
            RouteIntent::Tier { tier } => self
                .members
                .get(wire(tier).as_str())
                .cloned()
                .unwrap_or_default(),
            RouteIntent::Model { model_id } => vec![model_id.clone()],
            RouteIntent::DevWorksAuto {} => Vec::new(),
            RouteIntent::OpenRouterAuto {} | RouteIntent::OpenRouterAutoBeta {} => self
                .ordered
                .iter()
                .filter(|id| {
                    self.models.get(id.as_str()).is_some_and(|m| {
                        m.endpoint_profile == select::OPEN_ROUTER_PROFILE
                            && m.upstream_model_id
                                == match intent {
                                    RouteIntent::OpenRouterAutoBeta {} => "openrouter/auto-beta",
                                    _ => "openrouter/auto",
                                }
                    })
                })
                .cloned()
                .collect(),
        }
    }
    /// A family slot retains its configured position and custom models remain exact.
    fn family_slot(id: &Id, tier: bool) -> Option<&'static str> {
        latest::alias_family(id.as_str()).or_else(|| {
            tier.then(|| latest::family(id.as_str()).map(|(name, _)| name))
                .flatten()
        })
    }

    /// Whether a concrete pin still belongs to this selection, irrespective of promotion.
    fn contains_pin(&self, intent: &RouteIntent, pin: &StoredPin) -> bool {
        let Some(model) = self.models.get(pin.model_id.as_str()) else {
            return false;
        };
        if !pin_matches_model(pin, model) {
            return false;
        }
        // Before Beta had its own intent, Auto could select it. Keep that exact saved pin
        // while it is eligible. New Auto selections and replacements use ordinary Auto.
        if matches!(intent, RouteIntent::OpenRouterAuto {})
            && model.endpoint_profile == select::OPEN_ROUTER_PROFILE
            && model.upstream_model_id == "openrouter/auto-beta"
        {
            return true;
        }
        let family = latest::parse(&model.upstream_model_id).map(|p| p.family);
        self.pool(intent).iter().any(|id| {
            match Self::family_slot(id, matches!(intent, RouteIntent::Tier { .. })) {
                Some(slot) => family == Some(slot),
                None => id == &pin.model_id,
            }
        })
    }

    fn assess_pin(
        &self,
        intent: &RouteIntent,
        pin: &StoredPin,
        connections: &[crate::ports::router::ConnectionStatus],
        need: &Need,
    ) -> Option<Assessed> {
        self.contains_pin(intent, pin).then(|| {
            let scope: Vec<_> = connections
                .iter()
                .filter(|c| c.id == pin.connection_id)
                .cloned()
                .collect();
            let mut assessed = select::assess_with_alias(
                &pin.model_id,
                self.models.get(pin.model_id.as_str()),
                self.adapter_base_routes
                    .get(pin.model_id.as_str())
                    .map(String::as_str),
                &scope,
                &self.cooling,
                need,
                Some(&pin.connection_id),
            );
            assessed.apply_adapter_block(self.adapter_blocks.get(pin.model_id.as_str()).copied());
            let is_adapter = self.models.get(pin.model_id.as_str()).is_some_and(|m| {
                qualified_adapter::is_qualified_adapter_upstream(&m.upstream_model_id)
            }) || pin
                .upstream_model_id
                .as_deref()
                .is_some_and(qualified_adapter::is_qualified_adapter_upstream);
            if is_adapter && !matches!(intent, RouteIntent::Model { .. }) {
                assessed.apply_adapter_block(Some(qualified_adapter::ADAPTER_OPT_IN_ONLY));
            }
            assessed
        })
    }

    fn assess_pool(
        &self,
        intent: &RouteIntent,
        connections: &[crate::ports::router::ConnectionStatus],
        need: &Need,
        preferred: Option<(&Id, &Id)>,
    ) -> Vec<Assessed> {
        let mut out = Vec::new();
        let tier = matches!(intent, RouteIntent::Tier { .. });
        for slot in self.pool(intent) {
            let family = Self::family_slot(&slot, tier);
            let targets = family.map(|family| {
                if tier {
                    latest::scoped_versions(family, &self.models, connections)
                        .into_iter()
                        .flatten()
                        .collect()
                } else {
                    latest::scoped_targets(family, &self.models, connections)
                }
            });
            let undiscovered = targets.as_ref().is_some_and(Vec::is_empty);
            let ids = match (family, targets) {
                (Some(_), Some(targets)) if !targets.is_empty() => targets
                    .into_iter()
                    .map(|target| (target.model_id, Some(target.connection_id)))
                    .collect(),
                (Some(family), _) => {
                    // Keep the unavailable slot's actual configuration reasons visible.
                    let configured: Vec<Id> = self
                        .ordered
                        .iter()
                        .filter(|id| {
                            self.models.get(id.as_str()).is_some_and(|m| {
                                latest::parse(&m.upstream_model_id)
                                    .is_some_and(|p| p.family == family)
                            })
                        })
                        .cloned()
                        .collect();
                    if configured.is_empty() {
                        vec![(
                            Id::new(latest::alias_id(family)).expect("reserved alias"),
                            None,
                        )]
                    } else {
                        configured.into_iter().map(|id| (id, None)).collect()
                    }
                }
                _ => vec![(slot, None)],
            };
            let mut assessed = Vec::new();
            // Each configured family is one round-robin slot, regardless of how many
            // connections expose it. Scope ordering is stable, and only eligible scopes
            // compete. Preserve every reason when no scope is usable.
            for (id, target_connection) in ids {
                // A family version belongs to the exact scope that listed it.
                let scope = match target_connection.as_ref() {
                    Some(target) => connections
                        .iter()
                        .find(|c| &c.id == target)
                        .map(std::slice::from_ref)
                        .unwrap_or_default(),
                    None => connections,
                };
                let conn = target_connection
                    .as_ref()
                    .or_else(|| preferred.filter(|(m, _)| *m == &id).map(|(_, c)| c));
                let mut candidate = select::assess_with_alias(
                    &id,
                    self.models.get(id.as_str()),
                    self.adapter_base_routes
                        .get(id.as_str())
                        .map(String::as_str),
                    scope,
                    &self.cooling,
                    need,
                    conn,
                );
                candidate.apply_adapter_block(self.adapter_blocks.get(id.as_str()).copied());
                if !matches!(intent, RouteIntent::Model { .. })
                    && self.models.get(id.as_str()).is_some_and(|m| {
                        qualified_adapter::is_qualified_adapter_upstream(&m.upstream_model_id)
                    })
                {
                    candidate.apply_adapter_block(Some(qualified_adapter::ADAPTER_OPT_IN_ONLY));
                }
                if undiscovered && candidate.eligible() {
                    candidate.connection = None;
                    candidate.blocks.push(select::Block::NotDiscovered);
                }
                if family.is_some() && candidate.eligible() {
                    assessed.clear();
                    assessed.push(candidate);
                    break;
                }
                assessed.push(candidate);
            }
            for a in assessed {
                if !out.iter().any(|old: &Assessed| {
                    old.model_id == a.model_id
                        && old.connection == a.connection
                        && old.blocks == a.blocks
                }) {
                    out.push(a);
                }
            }
        }
        out
    }
}

/// The exact read-only tier annotations published by a qualified catalog revision. Reused
/// when a concrete Model edit echoes catalog metadata; tier settings have their own command.
fn catalog_tier_members(
    members: &BTreeMap<&'static str, Vec<Id>>,
    models: &BTreeMap<String, StoredRouteModel>,
    connections: &[crate::ports::router::ConnectionStatus],
    revision: u32,
) -> BTreeMap<&'static str, Vec<Id>> {
    members
        .iter()
        .map(|(tier, ids)| {
            let ids = ids
                .iter()
                .flat_map(|id| match Facts::family_slot(id, true) {
                    Some(family) if revision >= 3 => {
                        vec![Id::new(latest::alias_id(family)).expect("reserved alias")]
                    }
                    Some(family) => latest::targets(family, models, connections),
                    None => vec![id.clone()],
                })
                .collect();
            (*tier, ids)
        })
        .collect()
}

/// A retained pin may recover even after promotion removes it from the allocation pool.
/// Include only dynamic blockers in diagnostics; this must never add an allocation candidate
/// or make an older pin a substitute for capabilities or effort it does not support.
fn include_recoverable_pin(pool: &mut Vec<Assessed>, pin: Option<&Assessed>) {
    if let Some(pin) = pin
        && !pin.eligible()
        && pin.blocks.iter().all(|b| !b.is_static())
        && !pool
            .iter()
            .any(|a| a.model_id == pin.model_id && a.blocks == pin.blocks)
    {
        pool.push(pin.clone());
    }
}

// ---------------------------------------------------------------------------------------------
// Refusals

/// Historical native Messages profile. Claude Code uses its own authenticated host.
pub const RETIRED_CLAUDE_SUBSCRIPTION_PROFILE: &str = "ClaudeSubscriptionMessages";
pub const CLAUDE_SUBSCRIPTION_RETIRED: &str = "ClaudeSubscriptionRetired";
pub const CLAUDE_SUBSCRIPTION_RETIRED_BINDING: &str = "ClaudeSubscriptionRetiredBinding";
pub const CLAUDE_SUBSCRIPTION_RETIRED_TARGET: &str = "claude_subscription_retired";
pub const HISTORICAL_ROUTE_UNVERIFIED: &str = "HistoricalRouteUnverified";
pub const HISTORICAL_ROUTE_UNVERIFIED_TARGET: &str = "historical_route_unverified";

#[derive(Clone, Copy)]
pub enum HistoricalRouteBlock {
    RetiredClaude,
    Unverified,
}

impl HistoricalRouteBlock {
    fn code(self) -> &'static str {
        match self {
            Self::RetiredClaude => CLAUDE_SUBSCRIPTION_RETIRED_BINDING,
            Self::Unverified => HISTORICAL_ROUTE_UNVERIFIED,
        }
    }

    pub fn target(self) -> &'static str {
        match self {
            Self::RetiredClaude => CLAUDE_SUBSCRIPTION_RETIRED_TARGET,
            Self::Unverified => HISTORICAL_ROUTE_UNVERIFIED_TARGET,
        }
    }

    fn refusal(self, session: Option<&Id>) -> Failure {
        Refusal::new(
            DomainErrorCode::UnsupportedCapability,
            self.target(),
            session.cloned(),
        )
        .retry(RetryAdvice::Never)
        .into()
    }

    fn blocked(self) -> RouteBlocked {
        RouteBlocked {
            unavailable: Unavailable::Unsupported,
            codes: vec![self.code()],
        }
    }
}

pub fn is_retired_claude_subscription(profile: &str) -> bool {
    profile == RETIRED_CLAUDE_SUBSCRIPTION_PROFILE
}

/// Whether this intent can name a replacement for a retired subscription pin.
pub fn can_replace_retired_claude_pin(intent: &RouteIntent) -> bool {
    matches!(intent, RouteIntent::Model { model_id }
        if latest::alias_family(model_id.as_str()).is_none()
            && !matches!(model_id.as_str(), "openrouter-auto" | "openrouter-auto-beta"))
}

/// A concrete pin proves its billing lane. A pin with unknown provenance cannot
/// inherit the identity of catalog rows subsequently created with the same IDs.
pub fn historical_pin_block(
    read: &dyn RouterRead,
    pin: &StoredPin,
) -> Result<Option<HistoricalRouteBlock>, StorageError> {
    use HistoricalRouteBlock::{RetiredClaude, Unverified};
    if let Some(profile) = pin.endpoint_profile.as_deref() {
        if is_retired_claude_subscription(profile) {
            return Ok(Some(RetiredClaude));
        }
        if pin.identity_origin == "Resolved" {
            return Ok(None);
        }
    }
    if retired_claude_route(read, &pin.model_id, &pin.connection_id)? {
        Ok(Some(RetiredClaude))
    } else if pin.identity_origin == "Unknown" {
        Ok(Some(Unverified))
    } else {
        Ok(None)
    }
}

fn retired_claude_route(
    read: &dyn RouterRead,
    model: &Id,
    connection: &Id,
) -> Result<bool, StorageError> {
    Ok(read
        .connection(connection)?
        .is_some_and(|c| is_retired_claude_subscription(&c.profile))
        || read
            .route_model(model)?
            .is_some_and(|m| is_retired_claude_subscription(&m.endpoint_profile)))
}

fn historical_session_block(
    read: &dyn RouterRead,
    session: Option<&Id>,
) -> Result<Option<HistoricalRouteBlock>, StorageError> {
    match session
        .map(|id| read.session_pin(id))
        .transpose()?
        .flatten()
    {
        Some(pin) => historical_pin_block(read, &pin),
        None => Ok(None),
    }
}

fn retired_route_refusal(session: Option<&Id>) -> Failure {
    HistoricalRouteBlock::RetiredClaude.refusal(session)
}

const ROUTE: &str = "route";
const PIN: &str = "route_pin";
const MODEL: &str = "route_model";
const CAPABILITY: &str = "capability";
const REQUEST: &str = "route_request";

fn invalid(kind: &'static str) -> Failure {
    Refusal::new(DomainErrorCode::InvalidArgument, kind, None).into()
}

/// The refusal of a route with no eligible member.
fn blocked(intent: &RouteIntent, pool: &[Assessed], session: Option<&Id>) -> Failure {
    if let RouteIntent::Model { model_id } = intent
        && pool
            .iter()
            .all(|a| a.blocks == [select::Block::NotInCatalog])
    {
        return not_found(MODEL, model_id).into();
    }
    let unavailable = select::unavailable(pool);
    if unavailable == Unavailable::Unsupported
        && pool
            .iter()
            .any(|a| a.blocks.contains(&select::Block::ClaudeSubscriptionRetired))
    {
        return retired_route_refusal(session);
    }
    let (code, retry) = match unavailable {
        Unavailable::Cooling(_) | Unavailable::Connection => (
            DomainErrorCode::CapacityWait,
            RetryAdvice::AfterBlockerClears,
        ),
        Unavailable::Credentials => (
            DomainErrorCode::CredentialsRequired,
            RetryAdvice::AfterBlockerClears,
        ),
        Unavailable::EmptyPool | Unavailable::Unsupported => {
            (DomainErrorCode::UnsupportedCapability, RetryAdvice::Never)
        }
    };
    Refusal::new(code, ROUTE, session.cloned())
        .retry(retry)
        .into()
}

/// Who may route or repin a session: the user, the host, or the session's own agent or creator
/// (an agent only from an invocation bound to that session).
fn may_route(
    tx: &mut dyn WriteTransaction,
    ctx: &InvocationContext,
    session: &StoredSession,
) -> Result<(), Failure> {
    let denied = || {
        Failure::from(Refusal::new(
            DomainErrorCode::PermissionDenied,
            ROUTE,
            Some(session.id.clone()),
        ))
    };
    if tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind()) {
        return Err(denied());
    }
    match ctx.principal_kind() {
        PrincipalKind::Human | PrincipalKind::Host => Ok(()),
        kind => {
            let principal = ctx.principal();
            if principal != &session.agent_id && principal != &session.created_by {
                return Err(denied());
            }
            if kind == PrincipalKind::Agent && ctx.session_id() != Some(&session.id) {
                return Err(denied());
            }
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------
// The service

/// How a resolution changed the pin.
enum Resolution {
    Kept(StoredPin),
    Written(StoredPin),
}

impl InferenceRouter {
    pub fn new(
        ids: Arc<dyn IdSource>,
        clock: Arc<dyn Clock>,
        connections: Arc<dyn ConnectionDirectory>,
    ) -> Self {
        Self {
            ids,
            clock,
            connections,
        }
    }

    fn correlation(&self) -> CorrelationId {
        CorrelationId(self.ids.next_id(IdKind::Correlation))
    }

    /// The session a command routes, after scope, ownership, open and (optionally) epoch checks.
    fn session_for(
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        session_id: &Id,
        expected_epoch: Option<&Counter>,
    ) -> Result<StoredSession, Failure> {
        let session = visible_session(tx.sessions(), ctx, session_id)?;
        may_route(tx, ctx, &session)?;
        if session.closed() {
            return Err(Refusal::new(
                DomainErrorCode::Conflict,
                crate::services::sessions::SESSION_CLOSED,
                Some(session.id.clone()),
            )
            .into());
        }
        if let Some(e) = expected_epoch
            && e.get() != session.context_epoch
        {
            return Err(Refusal::new(
                DomainErrorCode::SourceChanged,
                crate::services::sessions::EPOCH_CHANGED,
                Some(session.id.clone()),
            )
            .retry(RetryAdvice::RefreshAndNewRequest)
            .into());
        }
        Ok(session)
    }

    /// Resolves the session's route for `intent` and `need` in the command's unit of work.
    /// An unchanged selection is kept only while its retained concrete identity is eligible.
    #[allow(clippy::too_many_arguments)]
    fn resolve(
        &self,
        tx: &mut dyn WriteTransaction,
        session: &StoredSession,
        actor: &ActorId,
        current: Option<StoredPin>,
        intent: &RouteIntent,
        need: &Need,
        revision: u32,
    ) -> Result<Resolution, Failure> {
        let now = tx.now_ms();
        let key = intent_key(intent);
        let members = tier_members(tx.configuration())?;
        let f = facts_from_tx(members, tx, now)?;
        let connections = self.connections.connections(tx.router())?;
        let Some(effective) =
            auto_routing::effective_intent(tx.router(), Some(&session.id), intent)?
        else {
            let reason = if current.is_some() {
                "auto_requires_new_session"
            } else {
                "auto_needs_first_input"
            };
            return Err(
                Refusal::new(DomainErrorCode::Conflict, reason, Some(session.id.clone()))
                    .retry(RetryAdvice::AfterBlockerClears)
                    .into(),
            );
        };
        if revision < 45
            && current
                .as_ref()
                .is_some_and(|p| p.endpoint_profile.as_deref() == Some("EmbeddedLocal"))
        {
            return Err(Refusal::new(
                DomainErrorCode::UnsupportedCapability,
                "embedded_route_revision",
                Some(session.id.clone()),
            )
            .into());
        }
        let same_intent = current.as_ref().is_some_and(|p| p.intent == key);
        let same_effort = current
            .as_ref()
            .is_some_and(|p| p.requested_effort == need.effort);
        let preferred = current
            .as_ref()
            .filter(|_| same_intent)
            .map(|p| (&p.model_id, &p.connection_id));
        let mut pool = f.assess_pool(&effective, &connections, need, preferred);
        if revision < 45 {
            pool.retain(|a| {
                a.model
                    .as_ref()
                    .is_none_or(|m| m.endpoint_profile != "EmbeddedLocal")
            });
        }
        if revision < 3 && matches!(intent, RouteIntent::OpenRouterAuto {}) {
            pool.extend(f.assess_pool(
                &RouteIntent::OpenRouterAutoBeta {},
                &connections,
                need,
                preferred,
            ));
        }
        let pinned_assessment = current
            .as_ref()
            .filter(|_| same_intent)
            .and_then(|p| f.assess_pin(&effective, p, &connections, need));
        let pinned = current
            .as_ref()
            .zip(pinned_assessment.as_ref().filter(|a| a.eligible()));
        // The pinned model still serves this intent and need.
        if let Some((p, a)) = pinned {
            let connection = a.connection.clone().expect("eligible");
            if same_effort && connection == p.connection_id {
                if p.required_capabilities == need.labels {
                    return Ok(Resolution::Kept(p.clone()));
                }
                // Same route, but this request needs other capabilities: the pin records the
                // latest request's requirements (an explicit change must still meet them), with
                // the reason it was last routed for unchanged.
                let reason = PIN_REASONS
                    .iter()
                    .copied()
                    .find(|r| *r == p.reason)
                    .unwrap_or("Initial");
                let pin = self.write_pin(
                    tx,
                    (session, actor),
                    current.as_ref(),
                    intent,
                    need,
                    a,
                    reason,
                    true,
                )?;
                return Ok(Resolution::Written(pin));
            }
            let reason = if connection != p.connection_id {
                "ConnectionChanged"
            } else {
                "EffortChanged"
            };
            let keep_id = connection == p.connection_id;
            let pin = self.write_pin(
                tx,
                (session, actor),
                current.as_ref(),
                intent,
                need,
                a,
                reason,
                keep_id,
            )?;
            return Ok(Resolution::Written(pin));
        }
        // Failure before first token, a disabled snapshot and a restart all retain the
        // committed local boundary. A mixed tier can try another local member.
        if same_intent
            && current
                .as_ref()
                .is_some_and(|p| p.endpoint_profile.as_deref() == Some("EmbeddedLocal"))
        {
            pool.retain(|a| {
                a.model
                    .as_ref()
                    .is_some_and(|m| m.endpoint_profile == "EmbeddedLocal")
            });
        }
        let eligible: Vec<&Assessed> = pool.iter().filter(|a| a.eligible()).collect();
        if eligible.is_empty() {
            let mut diagnostics = pool.clone();
            include_recoverable_pin(&mut diagnostics, pinned_assessment.as_ref());
            return Err(blocked(intent, &diagnostics, Some(&session.id)));
        }
        let chosen = match &effective {
            RouteIntent::Tier { tier } => {
                let tier = wire(tier);
                let turn = tx.router().tier_cursor(&tier)?;
                let pick = eligible[round_robin_index(turn, eligible.len())];
                tx.router().advance_tier_cursor(&tier, turn)?;
                pick
            }
            RouteIntent::Model { .. }
            | RouteIntent::OpenRouterAuto {}
            | RouteIntent::OpenRouterAutoBeta {} => eligible[0],
            RouteIntent::DevWorksAuto {} => unreachable!("automatic tier must be assigned"),
        };
        let reason = match &current {
            None => "Initial",
            Some(_) if !same_intent => "SelectionChanged",
            Some(_) if !same_effort => "EffortChanged",
            Some(p)
                if p.model_id == chosen.model_id
                    && chosen.connection.as_ref() != Some(&p.connection_id) =>
            {
                "ConnectionChanged"
            }
            Some(_) => "Failover",
        };
        let pin = self.write_pin(
            tx,
            (session, actor),
            current.as_ref(),
            intent,
            need,
            chosen,
            reason,
            false,
        )?;
        Ok(Resolution::Written(pin))
    }

    /// Writes the session's pin (compare-and-set on the current revision) and its history fact,
    /// attributed to the principal that routed it.
    #[allow(clippy::too_many_arguments)]
    fn write_pin(
        &self,
        tx: &mut dyn WriteTransaction,
        (session, actor): (&StoredSession, &ActorId),
        current: Option<&StoredPin>,
        intent: &RouteIntent,
        need: &Need,
        chosen: &Assessed,
        reason: &'static str,
        keep_id: bool,
    ) -> Result<StoredPin, Failure> {
        debug_assert!(PIN_REASONS.contains(&reason));
        let now = tx.now_ms();
        let (pin_id, replaced) = match current {
            Some(p) if keep_id => (p.pin_id.clone(), p.replaced_pin_id.clone()),
            Some(p) => (tx.new_id(IdKind::RoutePin), Some(p.pin_id.clone())),
            None => (tx.new_id(IdKind::RoutePin), None),
        };
        let pin = StoredPin {
            session_id: session.id.clone(),
            pin_id,
            revision: current.map_or(1, |p| p.revision + 1),
            model_id: chosen.model_id.clone(),
            connection_id: chosen.connection.clone().expect("eligible"),
            upstream_model_id: chosen.model.as_ref().map(|m| m.upstream_model_id.clone()),
            endpoint_profile: chosen.model.as_ref().map(|m| m.endpoint_profile.clone()),
            identity_origin: "Resolved".into(),
            intent: intent_key(intent),
            requested_effort: need.effort.clone(),
            // The effective effort is the requested one: `Default` is left to the provider, and
            // an explicit effort is only routed to a model that declares it.
            effective_effort: need.effort.clone(),
            required_capabilities: need.labels.clone(),
            replaced_pin_id: replaced,
            reason: reason.to_owned(),
            updated_at_ms: now,
        };
        let stored = tx
            .router()
            .put_session_pin(&pin, current.map(|p| p.revision))?;
        crate::services::evals::production::record_pin(tx, session, &stored, intent)?;
        let event = EventId(tx.new_id(IdKind::Event));
        tx.history().append(NewEvent {
            id: event,
            actor: actor.clone(),
            project_id: session.project_id.clone(),
            root_id: session.root_id.clone(),
            operation_id: None,
            aggregate_kind: PIN_AGGREGATE.into(),
            aggregate_id: session.id.as_str().to_owned(),
            aggregate_revision: stored.revision,
            kind: PIN_EVENT.into(),
            payload: json!({
                "sessionId": session.id.as_str(),
                "pinId": stored.pin_id.as_str(),
                "modelId": stored.model_id.as_str(),
                "connectionId": stored.connection_id.as_str(),
                "intent": serde_json::from_str::<Value>(&stored.intent).unwrap_or(Value::Null),
                "requestedEffort": stored.requested_effort,
                "effectiveEffort": stored.effective_effort,
                "requiredCapabilities": stored.required_capabilities,
                "replacedPinId": stored.replaced_pin_id.as_ref().map(Id::as_str),
                "previousModelId": current.map(|p| p.model_id.as_str()),
                "resolvedUpstreamModelId": stored.upstream_model_id,
                "resolvedEndpointProfile": stored.endpoint_profile,
                "identityOrigin": stored.identity_origin,
                "previousUpstreamModelId": current.and_then(|p| p.upstream_model_id.as_deref()),
                "previousEndpointProfile": current.and_then(|p| p.endpoint_profile.as_deref()),
                "previousIdentityOrigin": current.map(|p| p.identity_origin.as_str()),
                "reason": reason,
            }),
        })?;
        Ok(stored)
    }

    fn route(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        i: &ops::RouteInput,
        revision: u32,
    ) -> Result<DomainDecision, Failure> {
        let session = Self::session_for(tx, ctx, &i.session_id, Some(&i.expected_context_epoch))?;
        let need = Need::parse(
            &wire(&i.effort),
            i.required_capabilities.0.iter().map(|l| l.0.as_str()),
        )
        .map_err(|_| invalid(CAPABILITY))?;
        let current = tx.router().session_pin(&session.id)?;
        if let Some(pin) = &current
            && let Some(block) = historical_pin_block(tx.router(), pin)?
        {
            return Err(block.refusal(Some(&session.id)));
        }
        if let Some(expected) = &i.expected_pin_revision
            && current.as_ref().map_or(0, |pin| pin.revision) != expected.get()
        {
            return Err(Refusal::new(
                DomainErrorCode::SourceChanged,
                "native_pin_changed",
                Some(session.id),
            )
            .retry(RetryAdvice::RefreshAndNewRequest)
            .into());
        }
        Ok(
            match self.resolve(
                tx,
                &session,
                ctx.principal(),
                current,
                &i.intent,
                &need,
                revision,
            )? {
                Resolution::Kept(p) => DomainDecision::NoChange {
                    result: OperationResult::RouterRoute {
                        value: choice_of(&p)?,
                    },
                },
                Resolution::Written(p) => DomainDecision::Applied {
                    result: OperationResult::RouterRoute {
                        value: choice_of(&p)?,
                    },
                },
            },
        )
    }

    fn pin(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        i: &ops::PinInput,
        revision: u32,
    ) -> Result<DomainDecision, Failure> {
        let session = Self::session_for(tx, ctx, &i.session_id, None)?;
        let Some(current) = tx.router().session_pin(&session.id)? else {
            return Err(not_found(PIN, &session.id).into());
        };
        if current.revision != i.expected_pin_revision.get() {
            return Err(Failure::Storage(StorageError::conflict(
                RevisionDimension::Configuration,
                PIN,
                session.id.clone(),
                i.expected_pin_revision.clone(),
                rev(current.revision),
            )));
        }
        if let Some(block) = historical_pin_block(tx.router(), &current)? {
            // An effort edit or a generic selection cannot authorize another billing lane.
            if ctx.principal_kind() != PrincipalKind::Human
                || current.intent == intent_key(&i.intent)
                || !can_replace_retired_claude_pin(&i.intent)
            {
                return Err(block.refusal(Some(&session.id)));
            }
            if let RouteIntent::Model { model_id } = &i.intent
                && tx.router().route_model(model_id)?.is_some_and(|model| {
                    crate::ports::router::is_open_router_auto(&model.upstream_model_id)
                })
            {
                return Err(block.refusal(Some(&session.id)));
            }
        }
        // The capabilities the session's requests need still apply to an explicit change.
        let need = Need::parse(
            &wire(&i.effort),
            current.required_capabilities.iter().map(String::as_str),
        )
        .map_err(|_| invalid(CAPABILITY))?;
        Ok(
            match self.resolve(
                tx,
                &session,
                ctx.principal(),
                Some(current),
                &i.intent,
                &need,
                revision,
            )? {
                Resolution::Kept(p) => DomainDecision::NoChange {
                    result: OperationResult::RouterPin {
                        value: choice_of(&p)?,
                    },
                },
                Resolution::Written(p) => DomainDecision::Applied {
                    result: OperationResult::RouterPin {
                        value: choice_of(&p)?,
                    },
                },
            },
        )
    }

    // -----------------------------------------------------------------------------------------
    // Queries

    fn catalog(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        i: &ops::CatalogInput,
        revision: u32,
    ) -> Result<OperationResult, Failure> {
        let f = facts(snapshot, self.clock.now_ms().get())?;
        let connections = self.connections.connections(snapshot.router())?;
        let need = Need::parse("Default", []).expect("default request");
        let projected_members = catalog_tier_members(&f.members, &f.models, &connections, revision);
        let binding = CursorBinding::new(
            ctx,
            "router.catalog",
            &[if i.include_disabled { "all" } else { "enabled" }],
            revision as i64,
        );
        let mut rows = Vec::new();
        for id in &f.ordered {
            let m = &f.models[id.as_str()];
            if revision < 45 && m.endpoint_profile == "EmbeddedLocal" {
                continue;
            }
            let retired = is_retired_claude_subscription(&m.endpoint_profile);
            if !i.include_disabled && (!m.enabled || retired) {
                continue;
            }
            let mut row = catalog_model(m, &projected_members)?;
            if retired {
                row.enabled = false;
            }
            if let Some(&adapter_block) = f.adapter_blocks.get(m.id.as_str()) {
                row.available = Some(false);
                row.availability_reason = Some(wire_label(adapter_block));
                row.offered_efforts = Some(BoundedList(Vec::new()));
            } else {
                let mut inventory = select::inventory_with_alias(
                    m,
                    f.adapter_base_routes.get(m.id.as_str()).map(String::as_str),
                    &connections,
                );
                if qualified_adapter::is_qualified_adapter_upstream(&m.upstream_model_id)
                    && inventory.available.is_none()
                    && connections.iter().any(|c| {
                        m.connection_id.as_ref().is_none_or(|id| id == &c.id)
                            && c.profile == m.endpoint_profile
                            && c.state == crate::ports::router::ConnectionState::Connected
                    })
                {
                    inventory.available = Some(true);
                    inventory.reason = None;
                }
                row.available = inventory.available;
                row.availability_reason = inventory.reason.map(wire_label);
                // A model that is turned off or known unavailable is not selectable, so it offers none.
                row.offered_efforts = Some(if m.enabled && inventory.available != Some(false) {
                    offered_efforts([m])?
                } else {
                    BoundedList(Vec::new())
                });
            }
            rows.push((m.position, m.id.as_str().to_owned(), row));
        }
        if revision >= 3 {
            for (position, (family, publisher)) in latest::FAMILIES.into_iter().enumerate() {
                let id = Id::new(latest::alias_id(family)).expect("reserved alias");
                let intent = RouteIntent::Model {
                    model_id: id.clone(),
                };
                let targets = latest::targets(family, &f.models, &connections);
                let pool = f.assess_pool(&intent, &connections, &need, None);
                let current = pool
                    .iter()
                    .find(|a| a.eligible())
                    .and_then(|a| a.model.as_ref())
                    .or_else(|| targets.first().and_then(|id| f.models.get(id.as_str())))
                    .or_else(|| {
                        f.ordered
                            .iter()
                            .filter_map(|id| f.models.get(id.as_str()))
                            .filter(|m| !is_retired_claude_subscription(&m.endpoint_profile))
                            .find(|m| {
                                latest::parse(&m.upstream_model_id)
                                    .is_some_and(|p| p.family == family)
                            })
                    });
                let mut m = current.cloned().unwrap_or_else(|| StoredRouteModel {
                    id: id.clone(),
                    display_name: family.into(),
                    endpoint_profile: if publisher == latest::Publisher::OpenAi {
                        "CodexSubscriptionResponses".into()
                    } else {
                        "AnthropicMessages".into()
                    },
                    upstream_model_id: id.as_str().to_owned(),
                    enabled: false,
                    efforts: Vec::new(),
                    image_input: false,
                    tools: false,
                    context_tokens: None,
                    connection_id: None,
                    position: 0,
                    revision: 1,
                    updated_at_ms: 0,
                });
                m.id = id.clone();
                let mut name = family.to_owned();
                name[..1].make_ascii_uppercase();
                m.display_name = format!("{name} Latest");
                let configured: Vec<_> = f
                    .models
                    .values()
                    .filter(|m| !is_retired_claude_subscription(&m.endpoint_profile))
                    .filter(|m| {
                        latest::parse(&m.upstream_model_id).is_some_and(|p| p.family == family)
                    })
                    .collect();
                let target_rows: Vec<_> = targets
                    .iter()
                    .filter_map(|id| f.models.get(id.as_str()))
                    .collect();
                m.enabled = if target_rows.is_empty() {
                    configured.iter().any(|m| m.enabled)
                } else {
                    target_rows.iter().any(|m| m.enabled)
                };
                // Metadata describes what some current concrete scope declares. It does not
                // imply one scope jointly supports this union; assess_pool checks the full
                // request on each exact target before selecting it.
                m.efforts = target_rows
                    .iter()
                    .flat_map(|m| m.efforts.iter().cloned())
                    .collect();
                m.efforts.sort_by_key(|effort| {
                    ["Minimal", "Low", "Medium", "High", "XHigh", "Max"]
                        .iter()
                        .position(|e| *e == effort)
                });
                m.efforts.dedup();
                m.image_input = target_rows.iter().any(|m| m.image_input);
                m.tools = target_rows.iter().any(|m| m.tools);
                m.context_tokens = target_rows.iter().filter_map(|m| m.context_tokens).max();
                // The alias is a logical family slot, not a configuration row bound to one
                // credential. Every concrete target retains its own binding in metadata.
                m.connection_id = None;
                let mut row = catalog_model(&m, &projected_members)?;
                row.latest_family = Some(Id::new(family).expect("family"));
                row.available = if !targets.is_empty() {
                    Some(true)
                } else if configured
                    .iter()
                    .any(|m| select::inventory(m, &connections).available.is_none())
                {
                    None
                } else {
                    Some(false)
                };
                row.availability_reason = match row.available {
                    Some(true) => None,
                    None => Some(wire_label("NoInventory")),
                    Some(false)
                        if !configured.is_empty()
                            && configured.iter().all(|m| {
                                select::inventory(m, &connections).reason == Some("Excluded")
                            }) =>
                    {
                        Some(wire_label("Excluded"))
                    }
                    Some(false) => Some(wire_label("NoListedFamilyVersion")),
                };
                // An alias offers what the targets it resolves to offer, those it could select.
                row.offered_efforts = Some(if m.enabled && row.available == Some(true) {
                    offered_efforts(target_rows.iter().copied().filter(|m| {
                        m.enabled && select::inventory(m, &connections).available != Some(false)
                    }))?
                } else {
                    BoundedList(Vec::new())
                });
                row.resolves_to_model_ids = Some(BoundedList(targets));
                rows.push((i64::MIN + position as i64, id.as_str().to_owned(), row));
            }
        }
        rows.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
        let page = cursor::page(
            &binding,
            &i.page,
            |after, n| {
                let after = after
                    .map(|at| {
                        let (pos, id) = at.split_once('|').ok_or(StorageError::CursorExpired)?;
                        Ok::<_, StorageError>((
                            pos.parse::<i64>()
                                .map_err(|_| StorageError::CursorExpired)?,
                            id.to_owned(),
                        ))
                    })
                    .transpose()?;
                Ok::<_, StorageError>(
                    rows.iter()
                        .filter(|(p, id, _)| {
                            after
                                .as_ref()
                                .is_none_or(|a| (*p, id.as_str()) > (a.0, a.1.as_str()))
                        })
                        .take(usize::from(n))
                        .collect::<Vec<_>>(),
                )
            },
            |(p, id, _)| format!("{p}|{id}"),
        )?;
        Ok(OperationResult::RouterCatalog {
            value: page.try_into_page(|(_, _, row)| Ok::<_, StorageError>(row.clone()))?,
        })
    }

    /// The truthful availability of `intent` for `effort` and `capabilities` right now, with
    /// `pin` (a session's current pin) and whether it is eligible for them.
    pub fn availability_of(
        &self,
        snapshot: &dyn ReadSnapshot,
        intent: &RouteIntent,
        effort: &EffortName,
        capabilities: &[&str],
        (session_id, pin): (Option<&Id>, Option<&StoredPin>),
        legacy_auto: bool,
    ) -> Result<RouteAvailability, Failure> {
        self.availability_at_revision(
            snapshot,
            intent,
            effort,
            capabilities,
            (session_id, pin),
            if legacy_auto { 2 } else { 45 },
        )
    }

    fn availability_at_revision(
        &self,
        snapshot: &dyn ReadSnapshot,
        intent: &RouteIntent,
        effort: &EffortName,
        capabilities: &[&str],
        (session_id, pin): (Option<&Id>, Option<&StoredPin>),
        revision: u32,
    ) -> Result<RouteAvailability, Failure> {
        if let Some(pin) = pin
            && let Some(block) = historical_pin_block(snapshot.router(), pin)?
        {
            return Ok(RouteAvailability {
                intent: intent.clone(),
                available: false,
                eligible_model_ids: BoundedList(Vec::new()),
                blocked_reason_codes: BoundedList(vec![wire_label(block.code())]),
                retry_at_ms: None,
                pin: Some(choice_of(pin)?),
                pin_eligible: Some(false),
                pin_reason: Some(wire_label(&pin.reason)),
            });
        }
        let now = self.clock.now_ms().get();
        let need = Need::parse(&wire(effort), capabilities.iter().copied())
            .map_err(|_| invalid(CAPABILITY))?;
        let f = facts(snapshot, now)?;
        let connections = self.connections.connections(snapshot.router())?;
        let Some(effective) =
            auto_routing::effective_intent(snapshot.router(), session_id, intent)?
        else {
            return Ok(RouteAvailability {
                intent: intent.clone(),
                available: false,
                eligible_model_ids: BoundedList(Vec::new()),
                blocked_reason_codes: BoundedList(vec![wire_label(if pin.is_some() {
                    "AutoRequiresNewSession"
                } else {
                    "AutoNeedsFirstInput"
                })]),
                retry_at_ms: None,
                pin: pin.map(choice_of).transpose()?,
                pin_eligible: pin.map(|_| false),
                pin_reason: pin.map(|p| wire_label(&p.reason)),
            });
        };
        let mut pool = f.assess_pool(&effective, &connections, &need, None);
        if revision < 3 && matches!(intent, RouteIntent::OpenRouterAuto {}) {
            pool.extend(f.assess_pool(
                &RouteIntent::OpenRouterAutoBeta {},
                &connections,
                &need,
                None,
            ));
        }
        if revision < 45 {
            pool.retain(|a| {
                a.model
                    .as_ref()
                    .is_none_or(|m| m.endpoint_profile != "EmbeddedLocal")
            });
        }
        if pin.is_some_and(|p| {
            p.endpoint_profile.as_deref() == Some("EmbeddedLocal") && p.intent == intent_key(intent)
        }) {
            pool.retain(|a| {
                a.model
                    .as_ref()
                    .is_some_and(|m| m.endpoint_profile == "EmbeddedLocal")
            });
        }
        let mut eligible: Vec<Id> = pool
            .iter()
            .filter(|a| a.eligible())
            .map(|a| a.model_id.clone())
            .collect();
        let pinned_assessment = pin
            .filter(|p| p.intent == intent_key(intent))
            .and_then(|p| f.assess_pin(&effective, p, &connections, &need));
        let pin_eligible = pin.map(|p| {
            p.requested_effort == need.effort
                && pinned_assessment.as_ref().is_some_and(Assessed::eligible)
        });
        if pin_eligible == Some(true)
            && let Some(pin) = pin
            && !eligible.contains(&pin.model_id)
        {
            eligible.push(pin.model_id.clone());
        }
        let available = !eligible.is_empty();
        if !available {
            include_recoverable_pin(&mut pool, pinned_assessment.as_ref());
        }
        let retry_at_ms = if available {
            None
        } else {
            select::earliest_cooldown(&pool).map(counter)
        };
        Ok(RouteAvailability {
            intent: intent.clone(),
            available,
            eligible_model_ids: BoundedList(eligible),
            blocked_reason_codes: BoundedList(
                select::block_codes(&pool)
                    .into_iter()
                    .map(wire_label)
                    .collect(),
            ),
            retry_at_ms,
            pin: pin.map(choice_of).transpose()?,
            pin_eligible,
            pin_reason: pin.map(|p| wire_label(&p.reason)),
        })
    }

    fn availability(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        i: &ops::AvailabilityInput,
        revision: u32,
    ) -> Result<OperationResult, Failure> {
        let pin = match &i.session_id {
            Some(id) => {
                let session = visible_session(snapshot.sessions(), ctx, id)?;
                snapshot.router().session_pin(&session.id)?
            }
            None => None,
        };
        if revision < 45
            && pin
                .as_ref()
                .is_some_and(|p| p.endpoint_profile.as_deref() == Some("EmbeddedLocal"))
        {
            return Err(Refusal::new(
                DomainErrorCode::UnsupportedCapability,
                "embedded_route_revision",
                i.session_id.clone(),
            )
            .into());
        }
        let caps: Vec<&str> = i
            .required_capabilities
            .0
            .iter()
            .map(|l| l.0.as_str())
            .collect();
        self.availability_at_revision(
            snapshot,
            &i.intent,
            &i.effort,
            &caps,
            (i.session_id.as_ref(), pin.as_ref()),
            revision,
        )
        .map(|value| OperationResult::RouterAvailability { value })
    }

    fn request_status(
        &self,
        snapshot: &dyn ReadSnapshot,
        ctx: &InvocationContext,
        i: &ops::RequestStatusInput,
    ) -> Result<OperationResult, Failure> {
        let missing = || Failure::from(not_found(REQUEST, &i.request_id));
        let request = snapshot
            .router()
            .route_request(&i.request_id)?
            .ok_or_else(missing)?;
        if !project_visible(ctx, request.project_id.as_ref()) {
            return Err(missing());
        }
        let op = snapshot
            .operations()
            .operation(&request.operation_id)?
            .ok_or_else(missing)?;
        Ok(OperationResult::RouterRequestStatus {
            value: OperationRef {
                operation_id: op.id,
                state: op.state,
            },
        })
    }

    // -----------------------------------------------------------------------------------------
    // Host pipeline API

    /// Evaluate a workspace tier overlay exactly as a new unpinned managed session would.
    /// The isolated repetition has its own cursor and never modifies production pins or turns.
    pub fn trial_tier_route(
        &self,
        snapshot: &dyn ReadSnapshot,
        key: &str,
        members: Vec<Id>,
        turn: u16,
    ) -> Result<AuxiliaryRoute, StorageError> {
        let tier = TIERS
            .iter()
            .find(|(_, setting)| *setting == key)
            .map(|(tier, _)| *tier)
            .ok_or(StorageError::ScopeDenied)?;
        let intent = RouteIntent::Tier {
            tier: parse_wire::<TierName>(tier)?,
        };
        let mut tiers = tier_members(snapshot.configuration())?;
        tiers.insert(tier, members);
        let facts = facts_with(
            tiers,
            snapshot.router(),
            snapshot.history(),
            self.clock.now_ms().get(),
        )?;
        let connections = self.connections.connections(snapshot.router())?;
        let need = Need::parse(select::DEFAULT_EFFORT, std::iter::empty())
            .map_err(StorageError::InvalidRecord)?;
        let pool = facts.assess_pool(&intent, &connections, &need, None);
        let eligible = pool.iter().filter(|a| a.eligible()).collect::<Vec<_>>();
        if eligible.is_empty() {
            return Err(StorageError::ViewUnavailable);
        }
        let chosen = eligible[round_robin_index(i64::from(turn), eligible.len())];
        let model = chosen.model.as_ref().ok_or(StorageError::ViewUnavailable)?;
        Ok(AuxiliaryRoute {
            model_id: model.id.clone(),
            connection_id: chosen
                .connection
                .clone()
                .ok_or(StorageError::ViewUnavailable)?,
            upstream_model_id: model.upstream_model_id.clone(),
            endpoint_profile: model.endpoint_profile.clone(),
            requested_effort: need.effort.clone(),
            effective_effort: need.effort,
            pin_id: None,
        })
    }

    /// The route of an auxiliary request (titles, compaction, enrichment, embeddings, vision):
    /// the session's pin when it is eligible for this need, otherwise the first eligible member
    /// of `intent`'s pool. Nothing is written: no round-robin turn, no pin.
    pub fn route_auxiliary(
        &self,
        snapshot: &dyn ReadSnapshot,
        request: &AuxiliaryRequest,
    ) -> Result<Result<AuxiliaryRoute, RouteBlocked>, StorageError> {
        self.route_auxiliary_for(snapshot, request, request.session_id.as_ref())
    }

    /// The source can carry a named local selection even when the caller requests an
    /// independently configured auxiliary pool and intentionally omits a routing session.
    pub fn route_auxiliary_for(
        &self,
        snapshot: &dyn ReadSnapshot,
        request: &AuxiliaryRequest,
        source: Option<&Id>,
    ) -> Result<Result<AuxiliaryRoute, RouteBlocked>, StorageError> {
        let source_pin = source
            .map(|id| snapshot.router().session_pin(id))
            .transpose()?
            .flatten();
        let named_local = source_pin.as_ref().is_some_and(|pin| {
            pin.endpoint_profile.as_deref() == Some("EmbeddedLocal")
                && matches!(intent_of(&pin.intent), Ok(RouteIntent::Model { .. }))
        });
        let pin = if named_local || source == request.session_id.as_ref() {
            source_pin
        } else {
            request
                .session_id
                .as_ref()
                .map(|id| snapshot.router().session_pin(id))
                .transpose()?
                .flatten()
        };
        if let Some(pin) = &pin
            && let Some(block) = historical_pin_block(snapshot.router(), pin)?
        {
            return Ok(Err(block.blocked()));
        }
        let now = self.clock.now_ms().get();
        let need = Need::parse(
            &wire(&request.effort),
            request.required_capabilities.iter().map(String::as_str),
        )
        .map_err(StorageError::InvalidRecord)?;
        let f = facts(snapshot, now)?;
        let mut connections = self.connections.connections(snapshot.router())?;
        let vision = request.purpose == Purpose::Vision;
        if vision {
            // These requests reserve a bounded output. The subscription codec cannot honor it.
            connections.retain(|connection| connection.profile != "CodexSubscriptionResponses");
        }
        if let Some(pin) = pin {
            let scope: Vec<_> = connections
                .iter()
                .filter(|c| c.id == pin.connection_id)
                .cloned()
                .collect();
            let mut a = select::assess_with_alias(
                &pin.model_id,
                f.models.get(pin.model_id.as_str()),
                f.adapter_base_routes
                    .get(pin.model_id.as_str())
                    .map(String::as_str),
                &scope,
                &f.cooling,
                &need,
                Some(&pin.connection_id),
            );
            a.apply_adapter_block(f.adapter_blocks.get(pin.model_id.as_str()).copied());
            let pin_is_adapter = f.models.get(pin.model_id.as_str()).is_some_and(|m| {
                qualified_adapter::is_qualified_adapter_upstream(&m.upstream_model_id)
            }) || pin
                .upstream_model_id
                .as_deref()
                .is_some_and(qualified_adapter::is_qualified_adapter_upstream);
            if pin_is_adapter && !matches!(intent_of(&pin.intent)?, RouteIntent::Model { .. }) {
                a.apply_adapter_block(Some(qualified_adapter::ADAPTER_OPT_IN_ONLY));
            }
            if a.eligible()
                && a.model.as_ref().is_some_and(|m| pin_matches_model(&pin, m))
                && (!vision || f.contains_pin(&intent_of(&pin.intent)?, &pin))
            {
                return Ok(Ok(AuxiliaryRoute {
                    model_id: pin.model_id,
                    connection_id: a.connection.expect("eligible"),
                    upstream_model_id: pin.upstream_model_id.expect("matched concrete identity"),
                    endpoint_profile: pin.endpoint_profile.expect("matched concrete identity"),
                    requested_effort: need.effort.clone(),
                    effective_effort: need.effort,
                    pin_id: Some(pin.pin_id),
                }));
            }
            if named_local {
                let pool = [a];
                return Ok(Err(RouteBlocked {
                    unavailable: select::unavailable(&pool),
                    codes: select::block_codes(&pool),
                }));
            }
        }
        let intent = auto_routing::effective_intent(
            snapshot.router(),
            request.session_id.as_ref(),
            &request.intent,
        )?;
        let pool = intent.map_or_else(Vec::new, |intent| {
            f.assess_pool(&intent, &connections, &need, None)
        });
        Ok(match pool.iter().find(|a| a.eligible()) {
            Some(a) => Ok(AuxiliaryRoute {
                model_id: a.model_id.clone(),
                connection_id: a.connection.clone().expect("eligible"),
                upstream_model_id: a
                    .model
                    .as_ref()
                    .expect("eligible")
                    .upstream_model_id
                    .clone(),
                endpoint_profile: a.model.as_ref().expect("eligible").endpoint_profile.clone(),
                requested_effort: need.effort.clone(),
                effective_effort: need.effort,
                pin_id: None,
            }),
            None => Err(RouteBlocked {
                unavailable: select::unavailable(&pool),
                codes: select::block_codes(&pool),
            }),
        })
    }

    /// Records a logical inference request's durable intent in the operation journal and binds
    /// it for `router.request_status`, in the caller's unit of work.
    pub fn admit_request(
        &self,
        tx: &mut dyn WriteTransaction,
        a: &RequestAdmission,
    ) -> Result<OperationId, StorageError> {
        self.admit_request_inner(tx, a, None, accounting::ReportCategory::Unknown)
    }

    /// New host producers preserve the authenticated caller even when no transport attempt
    /// follows. The compatibility entry point above leaves unavailable historical metadata absent.
    pub fn admit_owned_request(
        &self,
        tx: &mut dyn WriteTransaction,
        ctx: &InvocationContext,
        a: &RequestAdmission,
        report_category: accounting::ReportCategory,
    ) -> Result<OperationId, StorageError> {
        if tx.actors().actor_kind(ctx.principal())? != Some(ctx.principal_kind())
            || &tx.store().store_id != ctx.store_id()
            || tx.store().restore_epoch != ctx.restore_epoch().get()
            || !crate::services::kernel::project_visible(ctx, a.project_id.as_ref())
        {
            return Err(StorageError::ScopeDenied);
        }
        self.admit_request_inner(tx, a, Some(ctx.principal()), report_category)
    }
    fn admit_request_inner(
        &self,
        tx: &mut dyn WriteTransaction,
        a: &RequestAdmission,
        actor: Option<&crate::protocol::ActorId>,
        report_category: accounting::ReportCategory,
    ) -> Result<OperationId, StorageError> {
        let (connection_row, model_row) = {
            let router = tx.router();
            (
                router.connection(&a.connection_id)?,
                router.route_model(&a.model_id)?,
            )
        };
        let endpoint_profile = connection_row.as_ref().map(|row| row.profile.clone());
        if endpoint_profile
            .as_deref()
            .is_some_and(is_retired_claude_subscription)
            || model_row
                .as_ref()
                .is_some_and(|model| is_retired_claude_subscription(&model.endpoint_profile))
        {
            return Err(StorageError::InvalidRecord(
                CLAUDE_SUBSCRIPTION_RETIRED_TARGET.into(),
            ));
        }
        if let Some(model) = model_row.as_ref()
            && qualified_adapter::is_qualified_adapter_upstream(&model.upstream_model_id)
            && let Err(code) = qualified_adapter::verify_catalog_adapter_eligibility(
                model,
                connection_row.as_ref(),
                tx.history(),
            )
        {
            return Err(StorageError::InvalidRecord(code.into()));
        }
        if let Some(block) = historical_session_block(tx.router(), a.session_id.as_ref())? {
            return Err(StorageError::InvalidRecord(block.target().into()));
        }
        let operation_id = OperationId(tx.new_id(IdKind::Operation));
        tx.operations().record_intent(NewOperation {
            id: operation_id.clone(),
            root_id: a.root_id.clone(),
            assignment_id: None,
            capability: REQUEST_CAPABILITY.into(),
            schema_version: 1,
            args_digest: a.args_digest.clone(),
            payload: json!({
                "requestId": a.request_id.as_str(),
                "actorId": actor,
                "reportCategory": report_category.as_str(),
                "purpose": a.purpose.as_str(),
                "modelId": a.model_id.as_str(),
                "connectionId": a.connection_id.as_str(),
                "endpointProfile": endpoint_profile,
                "sessionId": a.session_id.as_ref().map(Id::as_str),
                "pinId": a.pin_id.as_ref().map(Id::as_str),
            }),
        })?;
        let created_at_ms = tx.now_ms();
        let route = StoredRouteRequest {
            request_id: a.request_id.clone(),
            operation_id: operation_id.clone(),
            purpose: a.purpose.as_str().into(),
            session_id: a.session_id.clone(),
            project_id: a.project_id.clone(),
            model_id: a.model_id.clone(),
            connection_id: a.connection_id.clone(),
            pin_id: a.pin_id.clone(),
            created_at_ms,
        };
        tx.router().record_route_request(&route)?;
        crate::services::usage::ingest::router_request(tx, &route)?;
        Ok(operation_id)
    }

    /// Records a router-reported cooldown of `model` until `until_ms` (the later expiry wins);
    /// an expiry that is not in the future records nothing.
    pub fn record_cooldown(
        &self,
        tx: &mut dyn WriteTransaction,
        model: &Id,
        until_ms: i64,
        reason: &str,
    ) -> Result<Option<StoredCooldown>, StorageError> {
        let now = tx.now_ms();
        if until_ms <= now {
            return Ok(None);
        }
        tx.router()
            .record_cooldown(&StoredCooldown {
                model_id: model.clone(),
                until_ms,
                reason: reason.to_owned(),
                observed_at_ms: now,
            })
            .map(Some)
    }
}

impl QueryHandler for InferenceRouter {
    fn query(
        &self,
        ctx: &InvocationContext,
        query: &AdmittedQuery,
        snapshot: &dyn ReadSnapshot,
    ) -> Result<QueryAnswer, DomainFault> {
        let OperationInput::Router(input) = query.input() else {
            return Err(
                Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None)
                    .fault(self.correlation()),
            );
        };
        let answered = match input {
            ops::Input::Catalog(i) => self.catalog(snapshot, ctx, i, query.schema_revision().0),
            ops::Input::Availability(i) => {
                self.availability(snapshot, ctx, i, query.schema_revision().0)
            }
            ops::Input::RequestStatus(i) => self.request_status(snapshot, ctx, i),
            ops::Input::DecisionModels(i) => {
                self.decision_models(snapshot, ctx, i, query.schema_revision().0)
            }
            _ => {
                Err(Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None).into())
            }
        };
        let result = answered.map_err(|f| query_fault(f, ROUTE, self.correlation()))?;
        Ok(QueryAnswer {
            stamp: snapshot
                .stamp()
                .read_stamp(ctx.policy_revision().clone(), rev(1)),
            result,
        })
    }
}

impl CommandHandler for InferenceRouter {
    fn decide(
        &self,
        ctx: &InvocationContext,
        command: &AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Decided, HandlerFailure> {
        let outcome = match command.input() {
            OperationInput::Router(ops::Input::Route(i)) => {
                self.route(tx, ctx, i, command.schema_revision().0)
            }
            OperationInput::Router(ops::Input::Pin(i)) => {
                self.pin(tx, ctx, i, command.schema_revision().0)
            }
            _ => {
                Err(Refusal::new(DomainErrorCode::UnsupportedCapability, "operation", None).into())
            }
        };
        decided(tx, outcome)
    }
}
