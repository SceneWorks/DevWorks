//! The composer's route and effort selectors (UI-10, ROUTE-19, ROUTE-20), shared by Home and the
//! coordinator sidebar because both render the same conversation key.
//!
//! The route selector offers Tier Max, High, Mid and Low first, then the named-model group from
//! `router.catalog`: the eight stable latest-family choices, Open Router Auto, and available
//! concrete versions (custom models included). Unavailable records remain in Settings. Effort
//! is a separate selector: Provider default, plus the explicit efforts the
//! selected route declares (a tier offers what its members declare; picking one makes the tier's
//! other members ineligible rather than silently dropping it). Labels never encode effort.
//!
//! A conversation's selection is its durable pin once it has one (`router.availability`
//! revision 2 reports it); a change is the explicit `router.pin` command. Before the first pin
//! (a new chat, or one no request has routed yet) the selection is view state kept in
//! `ui-state.json` and sent with the conversation's first routed request. The status line shows
//! the pinned model or the truthful availability of the selection: its blockers, and the
//! earliest cooldown expiry when that is all it waits for (rechecked then, never earlier).
use crate::paged::Paged;
use devworks_core::protocol::records::{
    EffortName, RouteAvailability, RouteCatalogModel, RouteChoice, RouteIntent, TierName,
};
use devworks_core::protocol::wire_name;
use devworks_core::services::router::{
    CLAUDE_SUBSCRIPTION_RETIRED, CLAUDE_SUBSCRIPTION_RETIRED_BINDING,
    CLAUDE_SUBSCRIPTION_RETIRED_TARGET, HISTORICAL_ROUTE_UNVERIFIED,
    HISTORICAL_ROUTE_UNVERIFIED_TARGET, can_replace_retired_claude_pin,
    is_retired_claude_subscription,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The selection of a conversation that has no pin yet.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Selection {
    pub intent: RouteIntent,
    pub effort: EffortName,
}
impl PartialEq for Selection {
    fn eq(&self, other: &Self) -> bool {
        same_intent(&self.intent, &other.intent)
            && wire_name(&self.effort) == wire_name(&other.effort)
    }
}
impl Default for Selection {
    /// Tier High with the provider's default effort (the reference router's default tier).
    fn default() -> Self {
        Self {
            intent: RouteIntent::Tier {
                tier: TierName::High,
            },
            effort: EffortName::Default,
        }
    }
}

/// What the router last said about a conversation's selection.
#[derive(Clone, Debug, Default)]
pub struct Status {
    pub availability: Option<RouteAvailability>,
    pub error: Option<String>,
}

impl Status {
    pub(crate) fn replacement_guidance(&self) -> Option<&'static str> {
        let availability = self.availability.as_ref()?;
        if availability
            .pin
            .as_ref()
            .and_then(|pin| pin.resolved_endpoint_profile.as_ref())
            .is_some_and(|profile| is_retired_claude_subscription(&wire_name(profile)))
            || (!availability.available
                && availability
                    .blocked_reason_codes
                    .0
                    .iter()
                    .any(|reason| reason.0 == CLAUDE_SUBSCRIPTION_RETIRED_BINDING))
        {
            return Some(CLAUDE_RETIREMENT_RECOVERY);
        }
        (!availability.available
            && availability
                .blocked_reason_codes
                .0
                .iter()
                .any(|reason| reason.0 == HISTORICAL_ROUTE_UNVERIFIED))
        .then_some(HISTORICAL_ROUTE_RECOVERY)
    }
}

pub(crate) const CLAUDE_RETIREMENT_RECOVERY: &str = "The direct Claude subscription route was retired. Choose a different specific model or open Project Chat to use Claude Code.";
pub(crate) const HISTORICAL_ROUTE_RECOVERY: &str =
    "DevWorks could not verify the saved route. Choose a different specific model before sending.";

fn replacement_model(model: &RouteCatalogModel) -> bool {
    selectable(model)
        && !is_open_router_auto(model)
        && can_replace_retired_claude_pin(&intent_of(model))
}

pub(crate) fn replacement_options(
    catalog: &[RouteCatalogModel],
    prior: &RouteIntent,
) -> Vec<(String, RouteIntent)> {
    catalog
        .iter()
        .filter(|model| replacement_model(model))
        .map(concrete_model_option)
        .filter(|(_, intent)| !same_intent(prior, intent))
        .collect()
}

pub(crate) fn retirement_replacement(catalog: &[RouteCatalogModel], intent: &RouteIntent) -> bool {
    if !can_replace_retired_claude_pin(intent) {
        return false;
    }
    let RouteIntent::Model { model_id } = intent else {
        return false;
    };
    catalog
        .iter()
        .any(|model| &model.id == model_id && replacement_model(model))
}

#[derive(Default)]
pub struct Routing {
    /// The complete query catalog, read page by page and shown only once every page is read;
    /// selection options filter unavailable concrete models.
    pub catalog: Paged<RouteCatalogModel>,
    pub catalog_loaded: bool,
    pub catalog_error: Option<String>,
    /// Selections by conversation key (a session ID, or the new-chat draft key).
    pub selections: BTreeMap<String, Selection>,
    pub status: BTreeMap<String, Status>,
    /// Conversations whose first message is saved but whose routing waits for the router to
    /// say whether they are pinned yet (kept across a restart).
    pub first_route: std::collections::BTreeSet<String>,
    /// The cooldown expiry each conversation's status was last rechecked for, so a router
    /// that still reports it (clocks differ slightly) is not asked again every frame.
    pub rechecked: BTreeMap<String, i64>,
    /// Conversations whose first route is being saved: their selection is the one it carries,
    /// so it cannot change until the pin is confirmed (or the route refused).
    pub first_in_flight: std::collections::BTreeSet<String>,
    /// Conversations whose explicit pin change is submitted and not yet decided (kept while its
    /// outcome is unknown, and restored with it after a relaunch).
    pub pin_in_flight: std::collections::BTreeSet<String>,
    /// The selection each conversation's availability query in flight asks about: a refresh
    /// for the same selection waits for it instead of asking again, so a slow router never
    /// fills the client's few workers with identical queries.
    pub status_asked: BTreeMap<String, Selection>,
}

impl Routing {
    /// Forgets everything derived from the catalog and routing settings (after they changed):
    /// the catalog is reloaded and each conversation's availability asked again.
    pub fn invalidate(&mut self) {
        self.catalog_loaded = false;
        self.status.clear();
        self.rechecked.clear();
    }
    /// Whether the conversation's selection may change now: not while its first route, which
    /// carries the current selection, is waiting or being saved.
    pub fn selection_locked(&self, key: &str) -> bool {
        self.first_route.contains(key)
            || self.first_in_flight.contains(key)
            || self.pin_in_flight.contains(key)
    }
}

/// Accessible names of the two selectors.
pub const ROUTE_LABEL: &str = "Model or tier";
pub const EFFORT_LABEL: &str = "Effort";
/// The tiers, in selector order.
pub const TIERS: [(TierName, &str); 4] = [
    (TierName::Max, "Tier Max"),
    (TierName::High, "Tier High"),
    (TierName::Mid, "Tier Mid"),
    (TierName::Low, "Tier Low"),
];
/// Stable logical routes are always offered, including before discovery completes.
pub const LATEST_FAMILIES: [(&str, &str); 8] = [
    ("astra-latest", "Astra Latest"),
    ("sol-latest", "Sol Latest"),
    ("terra-latest", "Terra Latest"),
    ("luna-latest", "Luna Latest"),
    ("fable-latest", "Fable Latest"),
    ("opus-latest", "Opus Latest"),
    ("sonnet-latest", "Sonnet Latest"),
    ("haiku-latest", "Haiku Latest"),
];

pub fn is_latest(m: &RouteCatalogModel) -> bool {
    devworks_core::protocol::helpers::router::alias_family(m.id.as_str()).is_some()
}

pub fn selectable(m: &RouteCatalogModel) -> bool {
    !is_retired_claude_subscription(&wire_name(&m.endpoint_profile))
        && (is_latest(m) || (m.enabled && (is_open_router_auto(m) || m.available != Some(false))))
}

/// Whether a catalog model is an automatic route at OpenRouter.
pub fn is_open_router_auto(m: &RouteCatalogModel) -> bool {
    wire_name(&m.endpoint_profile) == "OpenRouterChat"
        && devworks_core::ports::router::is_open_router_auto(&m.upstream_model_id.0)
}

/// The intent a catalog entry selects: Open Router Auto is its own intent, every other model is
/// named directly (never translated to a tier).
pub fn intent_of(m: &RouteCatalogModel) -> RouteIntent {
    match (is_open_router_auto(m), m.upstream_model_id.0.as_str()) {
        (true, "openrouter/auto") => RouteIntent::OpenRouterAuto {},
        (true, "openrouter/auto-beta") => RouteIntent::OpenRouterAutoBeta {},
        _ => RouteIntent::Model {
            model_id: m.id.clone(),
        },
    }
}

/// The four tiers, eight stable family choices, then offered concrete versions and upstream auto.
pub fn options(catalog: &[RouteCatalogModel]) -> Vec<(String, RouteIntent)> {
    let mut out = vec![("DevWorks Auto".into(), RouteIntent::DevWorksAuto {})];
    out.extend(TIERS.iter().map(|(tier, label)| {
        (
            (*label).to_owned(),
            RouteIntent::Tier { tier: tier.clone() },
        )
    }));
    out.extend(LATEST_FAMILIES.iter().map(|(id, label)| {
        (
            catalog
                .iter()
                .find(|m| m.id.as_str() == *id)
                .map(|m| m.display_name.0.clone())
                .unwrap_or_else(|| (*label).into()),
            RouteIntent::Model {
                model_id: devworks_core::protocol::Id::new(*id).expect("stable alias"),
            },
        )
    }));
    out.extend([
        ("Open Router Auto".into(), RouteIntent::OpenRouterAuto {}),
        (
            "Open Router Auto Beta".into(),
            RouteIntent::OpenRouterAutoBeta {},
        ),
    ]);
    out.extend(
        catalog
            .iter()
            .filter(|m| !is_latest(m) && !is_open_router_auto(m) && selectable(m))
            .map(concrete_model_option),
    );
    out
}

fn concrete_model_option(model: &RouteCatalogModel) -> (String, RouteIntent) {
    let label = if model.available.is_none() {
        format!("{} (availability unknown)", model.display_name.0)
    } else {
        model.display_name.0.clone()
    };
    (label, intent_of(model))
}

pub fn same_intent(a: &RouteIntent, b: &RouteIntent) -> bool {
    serde_json::to_value(a).ok() == serde_json::to_value(b).ok()
}

/// The label of an intent.
pub fn intent_label(catalog: &[RouteCatalogModel], intent: &RouteIntent) -> String {
    if let RouteIntent::Model { model_id } = intent
        && let Some(model) = catalog.iter().find(|m| &m.id == model_id)
    {
        return model.display_name.0.clone();
    }
    options(catalog)
        .into_iter()
        .find(|(_, i)| same_intent(i, intent))
        .map(|(l, _)| l)
        .unwrap_or_else(|| match intent {
            RouteIntent::Model { model_id } => catalog
                .iter()
                .find(|m| &m.id == model_id)
                .map(|m| m.display_name.0.clone())
                .unwrap_or_else(|| model_id.as_str().to_owned()),
            RouteIntent::DevWorksAuto {} => "DevWorks Auto".into(),
            RouteIntent::OpenRouterAuto {} => "Open Router Auto".into(),
            RouteIntent::OpenRouterAutoBeta {} => "Open Router Auto Beta".into(),
            RouteIntent::Tier { tier } => format!("Tier {}", wire_name(tier)),
        })
}

/// The efforts offered for `intent`: Provider default, then every explicit effort the catalog
/// says the selection offers (lowest first). The router decides what each row offers
/// (`offeredEfforts`); a tier offers what its member rows offer.
pub fn efforts(catalog: &[RouteCatalogModel], intent: &RouteIntent) -> Vec<EffortName> {
    const ORDER: [EffortName; 6] = [
        EffortName::Minimal,
        EffortName::Low,
        EffortName::Medium,
        EffortName::High,
        EffortName::XHigh,
        EffortName::Max,
    ];
    let declared: Vec<String> = catalog
        .iter()
        .filter(|m| !is_retired_claude_subscription(&wire_name(&m.endpoint_profile)))
        .filter(|m| match intent {
            RouteIntent::Tier { tier } => m
                .tier_memberships
                .0
                .iter()
                .any(|t| wire_name(t) == wire_name(tier)),
            RouteIntent::Model { model_id } => &m.id == model_id,
            RouteIntent::DevWorksAuto {} => !m.tier_memberships.0.is_empty(),
            RouteIntent::OpenRouterAuto {} | RouteIntent::OpenRouterAutoBeta {} => {
                same_intent(&intent_of(m), intent)
            }
        })
        .flat_map(|m| m.offered_efforts.iter().flat_map(|e| e.0.iter()))
        .map(wire_name)
        .collect();
    let mut out = vec![EffortName::Default];
    out.extend(
        ORDER
            .into_iter()
            .filter(|e| declared.iter().any(|d| *d == wire_name(e))),
    );
    out
}

pub fn effort_label(e: &EffortName) -> String {
    match e {
        EffortName::Default => "Provider default".into(),
        EffortName::XHigh => "Extra high".into(),
        other => wire_name(other),
    }
}

/// A blocker code in words.
pub fn reason(code: &str) -> &'static str {
    match code {
        CLAUDE_SUBSCRIPTION_RETIRED
        | CLAUDE_SUBSCRIPTION_RETIRED_BINDING
        | CLAUDE_SUBSCRIPTION_RETIRED_TARGET => "direct Claude subscription retired",
        HISTORICAL_ROUTE_UNVERIFIED | HISTORICAL_ROUTE_UNVERIFIED_TARGET => {
            "saved route could not be verified"
        }
        "NoConnection" => "no provider connection (add one in Settings)",
        "NotAllowed" | "Excluded" => "excluded by its connection's model constraints",
        "CredentialsRequired" => "sign-in required",
        "ConnectionUnavailable" => "provider temporarily unavailable",
        "ConnectionDisabled" => "connection disabled",
        "NotDiscovered" => "not offered by its connection",
        "Cooling" => "cooling down after a provider limit",
        "Disabled" => "turned off in the catalog",
        "NotInCatalog" => "not in the catalog",
        "EffortUnsupported" => "the selected effort is not supported",
        "VisionUnsupported" => "images are not supported",
        "ToolsUnsupported" => "tools are not supported",
        "ContextUnknown" => "context window not declared",
        "ContextTooSmall" => "context window too small",
        "EmptyPool" => "no members are configured",
        "NoInventory" => "waiting for complete provider inventory",
        "AutoNeedsFirstInput" => "the first request will classify the conversation",
        "AutoRequiresNewSession" => "start a new conversation to use DevWorks Auto",
        _ => "unavailable",
    }
}

/// The status line of a selection: the pinned route, or the selection's truthful availability.
pub fn status_line(
    catalog: &[RouteCatalogModel],
    selection: &Selection,
    status: Option<&Status>,
) -> String {
    let route = intent_label(catalog, &selection.intent);
    let effort = effort_label(&selection.effort);
    let Some(status) = status else {
        return format!("{route} · {effort} · checking availability…");
    };
    if let Some(e) = &status.error {
        return format!("{route} · {effort} · availability unknown: {e}");
    }
    let Some(a) = &status.availability else {
        return format!("{route} · {effort} · checking availability…");
    };
    if let Some(guidance) = status.replacement_guidance() {
        let prior = a.pin.as_ref().map_or_else(|| route.clone(), model_label);
        return format!("{prior} · {guidance}");
    }
    if let (Some(pin), Some(true)) = (&a.pin, a.pin_eligible) {
        return format!("{route} · Pinned: {} · {effort}", model_label(pin));
    }
    let pinned = a
        .pin
        .as_ref()
        .map(|p| format!("Pinned: {} (not eligible now) · ", model_label(p)))
        .unwrap_or_default();
    if a.available {
        let names: Vec<String> = a
            .eligible_model_ids
            .0
            .iter()
            .map(|id| {
                catalog
                    .iter()
                    .find(|m| &m.id == id)
                    .map_or_else(|| id.as_str().to_owned(), |m| m.display_name.0.clone())
            })
            .collect();
        return format!(
            "{pinned}{route} · {effort} · available: {}",
            names.join(", ")
        );
    }
    let reasons: Vec<&str> = a
        .blocked_reason_codes
        .0
        .iter()
        .map(|c| reason(&c.0))
        .collect();
    let wait = a
        .retry_at_ms
        .as_ref()
        .map(|t| {
            format!(
                "; rechecked at {}",
                crate::widgets::local_time_seconds(t.get())
            )
        })
        .unwrap_or_default();
    format!(
        "{pinned}{route} · {effort} · no eligible model: {}{wait}",
        reasons.join("; ")
    )
}

fn model_label(pin: &RouteChoice) -> String {
    match &pin.resolved_upstream_model_id {
        Some(upstream) => {
            let provenance = match pin.resolved_identity_origin.as_ref().map(|s| s.0.as_str()) {
                Some("Migration25CurrentCatalog") => " (version captured during upgrade)",
                _ => "",
            };
            format!("{}{provenance}", upstream.0)
        }
        None => format!("{} (version unknown)", pin.model_id.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str) -> RouteCatalogModel {
        serde_json::from_value(serde_json::json!({
            "id": id, "displayName": id, "endpointProfile": "CompatibleChat",
            "upstreamModelId": id, "enabled": true, "tierMemberships": [], "efforts": [],
            "imageInput": false, "tools": true, "revision": "1"
        }))
        .unwrap()
    }

    #[test]
    fn retired_subscription_stays_in_history_and_its_logical_pin_has_recovery() {
        let mut retired = model("legacy-claude");
        retired.endpoint_profile =
            serde_json::from_value(serde_json::json!("ClaudeSubscriptionMessages")).unwrap();
        let mut api = model("anthropic-api");
        api.endpoint_profile =
            serde_json::from_value(serde_json::json!("AnthropicMessages")).unwrap();
        api.available = Some(true);
        let unknown = model("custom-api");
        let catalog = [retired, api, unknown];
        let choices = options(&catalog);
        assert!(choices.iter().any(|(label, _)| label == "anthropic-api"));
        assert!(!choices.iter().any(|(label, _)| label == "legacy-claude"));
        let selection = Selection::default();
        assert!(!retirement_replacement(&catalog, &selection.intent));
        assert!(!retirement_replacement(&catalog, &intent_of(&catalog[0])));
        assert!(retirement_replacement(&catalog, &intent_of(&catalog[1])));
        assert!(retirement_replacement(&catalog, &intent_of(&catalog[2])));
        assert!(
            replacement_options(&catalog, &selection.intent)
                .iter()
                .any(|(label, _)| label == "custom-api (availability unknown)")
        );
        let availability: RouteAvailability = serde_json::from_value(serde_json::json!({
            "intent": selection.intent,
            "available": false,
            "eligibleModelIds": [],
            "blockedReasonCodes": [CLAUDE_SUBSCRIPTION_RETIRED_BINDING],
            "pinEligible": false,
            "pin": {
                "modelId":"legacy-claude",
                "connectionId":"legacy-connection",
                "intent":selection.intent,
                "requestedEffort":"Default",
                "effectiveEffort":"Default",
                "pinId":"legacy-pin",
                "pinRevision":"4"
            }
        }))
        .unwrap();
        let status = Status {
            availability: Some(availability),
            error: None,
        };
        assert_eq!(
            status.replacement_guidance(),
            Some(CLAUDE_RETIREMENT_RECOVERY)
        );
        let guidance = status_line(&catalog, &selection, Some(&status));
        assert!(guidance.contains("legacy-claude"));
        assert!(guidance.contains("Project Chat"));
        assert_eq!(
            reason(CLAUDE_SUBSCRIPTION_RETIRED_TARGET),
            reason(CLAUDE_SUBSCRIPTION_RETIRED)
        );
        let mixed: RouteAvailability = serde_json::from_value(serde_json::json!({
            "intent": selection.intent,
            "available": false,
            "eligibleModelIds": [],
            "blockedReasonCodes": [CLAUDE_SUBSCRIPTION_RETIRED, "CredentialsRequired"]
        }))
        .unwrap();
        assert!(
            !Status {
                availability: Some(mixed),
                error: None
            }
            .replacement_guidance()
            .is_some()
        );
    }

    #[test]
    fn logical_options_are_stable_and_unavailable_concrete_rows_remain_inspectable() {
        let mut available = model("available-version");
        available.available = Some(true);
        let mut gone = model("retired-version");
        gone.available = Some(false);
        let unknown = model("manual-version");
        let catalog = vec![available, gone, unknown];
        let choices = options(&catalog);
        assert!(matches!(choices[0].1, RouteIntent::DevWorksAuto {}));
        assert_eq!(
            choices[1..5]
                .iter()
                .map(|(label, _)| label.as_str())
                .collect::<Vec<_>>(),
            ["Tier Max", "Tier High", "Tier Mid", "Tier Low"]
        );
        assert_eq!(
            choices
                .iter()
                .filter(|(_, intent)| matches!(intent, RouteIntent::OpenRouterAuto {}))
                .count(),
            1
        );
        assert_eq!(
            choices
                .iter()
                .filter(|(_, intent)| matches!(intent, RouteIntent::OpenRouterAutoBeta {}))
                .count(),
            1
        );
        for (id, label) in LATEST_FAMILIES {
            assert!(choices.iter().any(|(l, i)| l == label
                && matches!(i, RouteIntent::Model { model_id } if model_id.as_str() == id)));
        }
        assert!(choices.iter().any(|(l, _)| l == "available-version"));
        assert!(!choices.iter().any(|(l, _)| l == "retired-version"));
        assert!(
            choices
                .iter()
                .any(|(l, _)| l == "manual-version (availability unknown)")
        );
        let retired = RouteIntent::Model {
            model_id: catalog[1].id.clone(),
        };
        assert_eq!(intent_label(&catalog, &retired), "retired-version");
        assert_eq!(
            catalog.len(),
            3,
            "query records remain available to Settings"
        );
    }

    fn offering(mut m: RouteCatalogModel, efforts: &[&str]) -> RouteCatalogModel {
        m.offered_efforts = Some(serde_json::from_value(serde_json::json!(efforts)).unwrap());
        m
    }

    fn names(efforts: Vec<EffortName>) -> Vec<String> {
        efforts.iter().map(wire_name).collect()
    }

    #[test]
    fn the_effort_selector_offers_what_the_catalog_says_each_selection_offers() {
        let alias = offering(model("astra-latest"), &["High"]);
        let selection = Selection {
            intent: intent_of(&alias),
            effort: EffortName::High,
        };
        let mut catalog = vec![alias, model("astra-v2")];
        assert_eq!(
            names(efforts(&catalog, &selection.intent)),
            ["Default", "High"]
        );
        catalog[0] = offering(model("astra-latest"), &[]);
        assert_eq!(names(efforts(&catalog, &selection.intent)), ["Default"]);
        // A row without the member (an older reply) offers only the provider default.
        let none = vec![model("a")];
        assert_eq!(names(efforts(&none, &selection.intent)), ["Default"]);
    }

    #[test]
    fn a_tier_offers_the_union_of_its_member_rows_lowest_first() {
        let mut high = offering(model("a"), &["High", "Low"]);
        high.tier_memberships = serde_json::from_value(serde_json::json!(["High"])).unwrap();
        let mut other = offering(model("b"), &["Max"]);
        other.tier_memberships = serde_json::from_value(serde_json::json!(["High"])).unwrap();
        let mut outside = offering(model("c"), &["Minimal"]);
        outside.tier_memberships = serde_json::from_value(serde_json::json!(["Low"])).unwrap();
        let catalog = vec![high, other, outside];
        let tier = RouteIntent::Tier {
            tier: serde_json::from_value(serde_json::json!("High")).unwrap(),
        };
        assert_eq!(
            names(efforts(&catalog, &tier)),
            ["Default", "Low", "High", "Max"]
        );
    }

    #[test]
    fn a_pin_keeps_both_names() {
        let mut alias = model("astra-latest");
        alias.display_name = serde_json::from_value(serde_json::json!("Astra Latest")).unwrap();
        let selection = Selection {
            intent: intent_of(&alias),
            effort: EffortName::High,
        };
        let catalog = vec![alias];
        assert_eq!(
            effort_label(&selection.effort),
            "High",
            "constraints are retained"
        );
        let availability: RouteAvailability = serde_json::from_value(serde_json::json!({
            "intent": {"kind":"Model", "modelId":"astra-latest"},
            "available":true, "eligibleModelIds":["astra-v1"], "blockedReasonCodes":[],
            "pinEligible":true,
            "pin":{"intent":{"kind":"Model","modelId":"astra-latest"},"modelId":"astra-v1",
                "connectionId":"codex", "requestedEffort":"High", "effectiveEffort":"High",
                "pinId":"pin-1", "pinRevision":"1", "resolvedUpstreamModelId":"astra-v1",
                "resolvedEndpointProfile":"CodexSubscriptionResponses", "resolvedIdentityOrigin":"AtResolution"}
        }))
        .unwrap();
        let mut legacy_pin = availability.pin.clone().unwrap();
        legacy_pin.resolved_identity_origin =
            Some(serde_json::from_value(serde_json::json!("Migration25CurrentCatalog")).unwrap());
        assert_eq!(
            model_label(&legacy_pin),
            "astra-v1 (version captured during upgrade)"
        );
        legacy_pin.resolved_upstream_model_id = None;
        assert_eq!(model_label(&legacy_pin), "astra-v1 (version unknown)");
        let text = status_line(
            &catalog,
            &selection,
            Some(&Status {
                availability: Some(availability),
                error: None,
            }),
        );
        assert!(
            text.contains("Astra Latest") && text.contains("Pinned: astra-v1"),
            "{text}"
        );
    }
}
