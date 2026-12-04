//! The composer's route and effort selectors over the real runtime (UI-10, ROUTE-19, ROUTE-20):
//! tiers before named models, a separate effort selector, one selection shared by Home and the
//! sidebar, the selection of an unpinned chat restored after a restart, a pinned conversation
//! changed through `router.pin` (and an unconfirmed change confirmed with its identical frame at
//! the next launch), and truthful availability when no provider is connected. Connections are
//! scripted; no provider is contacted and no inference runs.
mod common;

use common::*;
use devworks_core::ports::router::{ConnectionDirectory, ConnectionState, ConnectionStatus};
use devworks_core::ports::storage::{RouterRead, StorageError};
use devworks_core::protocol::Id;
use devworks_core::protocol::records::RouteIntent;
use devworks_desktop::backend::Backend;
use devworks_desktop::chat::{COMPOSER_LABEL, SEND_LABEL};
use devworks_desktop::host::Engine;
use devworks_desktop::ops;
use devworks_desktop::routing::{EFFORT_LABEL, ROUTE_LABEL};
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;
use std::sync::Arc;

/// Anthropic API and Codex subscription model inventories.
struct Connected;
impl ConnectionDirectory for Connected {
    fn connections(&self, _: &dyn RouterRead) -> Result<Vec<ConnectionStatus>, StorageError> {
        Ok([
            ("AnthropicMessages", "conn-claude"),
            ("CodexSubscriptionResponses", "conn-codex"),
        ]
        .into_iter()
        .map(|(profile, id)| ConnectionStatus {
            id: Id::new(id).unwrap(),
            profile: profile.into(),
            state: ConnectionState::Connected,
            discovered: Some(if profile == "AnthropicMessages" {
                [
                    "claude-fable-5-1",
                    "claude-opus-5-5",
                    "claude-sonnet-5-5",
                    "claude-haiku-5-5",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect()
            } else {
                ["gpt-6-astra", "gpt-6.1-sol", "gpt-5.6-terra", "gpt-6-luna"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            }),
            allowed: Vec::new(),
            excluded: Vec::new(),
        })
        .collect())
    }
}

fn start_connected(root: &Root) -> Engine {
    let mut c = config(&root.0);
    c.connections = Some(Arc::new(Connected));
    let engine = Engine::start(c).expect("the runtime boots");
    // Keep the fixture models and tier ordering while exercising the independent API profile.
    let db = rusqlite::Connection::open(root.0.join("workspace.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    db.execute(
        "UPDATE router_models SET endpoint_profile = 'AnthropicMessages'
         WHERE endpoint_profile = 'ClaudeSubscriptionMessages'",
        [],
    )
    .unwrap();
    engine
}

fn combo_text(
    h: &egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    label: &str,
) -> String {
    let n = h.get_by_role_and_label(Role::ComboBox, label);
    n.accesskit_node().value().unwrap_or_default()
}

/// Opens the selector `combo` and picks `option`.
fn choose(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    combo: &str,
    option: &str,
) {
    pick(h, combo, option);
    settle(h);
}

fn pick(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    combo: &str,
    option: &str,
) {
    h.get_by_role_and_label(Role::ComboBox, combo).click();
    h.step();
    h.step();
    // The option is activated as an assistive technology would (a pointer click in the
    // headless popup does not hit-test).
    h.query_all_by_label(option)
        .find(|n| n.accesskit_node().role() != Role::ComboBox)
        .unwrap_or_else(|| panic!("option {option} in {combo}"))
        .click_accesskit();
}

fn options(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    combo: &str,
) -> Vec<String> {
    h.get_by_role_and_label(Role::ComboBox, combo).click();
    h.step();
    h.step();
    let got: Vec<String> = h
        .query_all_by_role(Role::Button)
        .chain(h.query_all_by_role(Role::ListBoxOption))
        .filter_map(|n| n.accesskit_node().label())
        .collect();
    // Close the popup again.
    h.key_press(eframe::egui::Key::Escape);
    settle(h);
    got
}

fn pin_of(backend: &dyn Backend, session: &str) -> Option<(String, RouteIntent, String)> {
    let a = ops::availability(backend.query(
        "router.availability",
        &ops::router_availability(
            backend,
            &RouteIntent::Tier {
                tier: devworks_core::protocol::records::TierName::High,
            },
            &devworks_core::protocol::records::EffortName::Default,
            Some(session),
        ),
    ))
    .unwrap();
    a.pin.map(|p| {
        (
            p.model_id.as_str().to_owned(),
            p.intent,
            serde_json::to_value(&p.requested_effort)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned(),
        )
    })
}

fn wait_for_pin(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    backend: &dyn Backend,
    session: &str,
) {
    step_until(h, "the native coordinator saves the initial pin", |_| {
        pin_of(backend, session).is_some()
    });
}

fn wait_for_visible_pin(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    session: &str,
) {
    step_until(h, "the visible route reflects the stored pin", |s| {
        s.chat
            .routing
            .status
            .get(session)
            .and_then(|status| status.availability.as_ref())
            .is_some_and(|availability| availability.pin.is_some())
    });
    settle(h);
}

fn workspace_reply_routes(root: &Root, session: &str) -> Vec<serde_json::Value> {
    let db = rusqlite::Connection::open(root.0.join("workspace.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    db.prepare(
        "SELECT payload_json FROM operations WHERE capability='workspace.reply'
                AND json_extract(payload_json,'$.sessionId')=?1 ORDER BY id",
    )
    .unwrap()
    .query_map([session], |row| row.get::<_, String>(0))
    .unwrap()
    .map(|payload| {
        serde_json::from_str::<serde_json::Value>(&payload.unwrap()).unwrap()["route"].clone()
    })
    .collect()
}

#[test]
fn the_composer_offers_tiers_then_named_models_and_a_separate_effort() {
    let root = Root::new("routing-selectors");
    let engine = start_connected(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    assert_eq!(
        combo_text(&h, ROUTE_LABEL),
        "Tier High",
        "the default selection"
    );
    let routes = options(&mut h, ROUTE_LABEL);
    let wanted = [
        "Tier Max",
        "Tier High",
        "Tier Mid",
        "Tier Low",
        "Open Router Auto",
        "Fable",
        "Opus",
        "Sonnet",
        "Haiku",
        "Astra",
        "Sol",
        "Terra",
        "Luna",
    ];
    let positions: Vec<usize> = wanted
        .iter()
        .map(|w| {
            routes
                .iter()
                .position(|r| r == w)
                .unwrap_or_else(|| panic!("{w} missing from {routes:?}"))
        })
        .collect();
    assert!(positions.windows(2).all(|p| p[0] < p[1]), "{routes:?}");
    for (_, label) in devworks_desktop::routing::LATEST_FAMILIES {
        assert!(
            routes.iter().any(|r| r == label),
            "{label} missing from {routes:?}"
        );
    }
    assert!(has_text(&h, "available:"));
    // A named model is chosen directly; effort is a separate choice from what it declares.
    choose(&mut h, ROUTE_LABEL, "Opus");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Opus");
    let efforts = options(&mut h, EFFORT_LABEL);
    for e in ["Provider default", "Low", "Medium", "High", "Max"] {
        assert!(efforts.iter().any(|x| x == e), "{e} in {efforts:?}");
    }
    assert!(
        !efforts.iter().any(|x| x == "Minimal"),
        "Opus declares no Minimal"
    );
    choose(&mut h, EFFORT_LABEL, "High");
    assert_eq!(combo_text(&h, EFFORT_LABEL), "Effort: High");
    assert_eq!(
        combo_text(&h, ROUTE_LABEL),
        "Opus",
        "effort never changes the route"
    );
    assert!(has_text(&h, "Opus · High · available:"));
    // The sidebar shows the same conversation's selection.
    click_nav(&mut h, "Settings");
    click(&mut h, Role::Button, "Workspace coordinator");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Opus");
    assert_eq!(combo_text(&h, EFFORT_LABEL), "Effort: High");
    // An unpinned chat's selection is restored after a restart.
    h.state_mut().on_exit();
    drop(h);
    drop(engine);
    let engine = start(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click_nav(&mut h, "Chat");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Opus");
    assert_eq!(combo_text(&h, EFFORT_LABEL), "Effort: High");
    // Starting the conversation carries the selection over to it; its first message routes it,
    // and with nothing connected the router refuses (no pin) while the message is still saved.
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("first");
    settle(&mut h);
    click(&mut h, Role::Button, SEND_LABEL);
    let session = h.state().chat.selected.clone().expect("started");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Opus");
    assert_eq!(combo_text(&h, EFFORT_LABEL), "Effort: High");
    assert!(
        pin_of(&*engine.backend(), &session).is_none(),
        "nothing eligible: no pin"
    );
    assert!(has_text(
        &h,
        "Opus · High · no eligible model: no provider connection"
    ));
}

#[test]
fn a_pinned_conversation_shows_its_pin_and_changes_through_router_pin() {
    let root = Root::new("routing-pin");
    let engine = start_connected(&root);
    let backend = engine.backend();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    let session = h.state().chat.selected.clone().unwrap();
    assert!(has_text(
        &h,
        "Tier High · Provider default · available: Opus, Sol"
    ));
    // The first message routes the conversation: its selection becomes its durable pin.
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("hello");
    settle(&mut h);
    click(&mut h, Role::Button, SEND_LABEL);
    wait_for_pin(&mut h, &*backend, &session);
    assert_eq!(pin_of(&*backend, &session).unwrap().0, "opus");
    click_nav(&mut h, "Artifacts");
    click_nav(&mut h, "Chat");
    wait_for_visible_pin(&mut h, &session);
    assert!(
        has_text(&h, "Pinned: claude-opus-5-5 · Provider default"),
        "{:?}",
        labels(&h, Role::Label)
    );
    // A change of a pinned conversation is the explicit router.pin command.
    choose(&mut h, ROUTE_LABEL, "Sonnet");
    let (model, intent, effort) = pin_of(&*backend, &session).unwrap();
    assert_eq!(model, "sonnet");
    assert!(
        matches!(intent, RouteIntent::Model { .. }),
        "named, never a tier"
    );
    assert_eq!(effort, "Default");
    choose(&mut h, EFFORT_LABEL, "Medium");
    assert_eq!(pin_of(&*backend, &session).unwrap().2, "Medium");
    assert!(has_text(&h, "Pinned: claude-sonnet-5-5 · Medium"));
    // Back to a tier: router selection with pinning.
    choose(&mut h, ROUTE_LABEL, "Tier Low");
    let (model, intent, effort) = pin_of(&*backend, &session).unwrap();
    assert_eq!(
        model, "haiku",
        "the Low cursor's first turn among eligible members"
    );
    assert!(matches!(intent, RouteIntent::Tier { .. }));
    assert_eq!(
        effort, "Medium",
        "effort persists independently of the route"
    );
    // The pin survives a restart and is what the composer shows.
    h.state_mut().on_exit();
    assert_eq!(
        devworks_desktop::memory::Memory::load(&root.memory())
            .selected_session
            .as_deref(),
        Some(session.as_str()),
    );
    drop(h);
    drop(backend);
    drop(engine);
    let engine = start_connected(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    step_until(&mut h, "the saved conversation reopens", |s| {
        s.chat.selected.as_deref() == Some(session.as_str())
    });
    wait_for_visible_pin(&mut h, &session);
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Tier Low");
    assert!(has_text(&h, "Pinned: claude-haiku-5-5 · Medium"));
}

#[test]
fn a_retired_tier_pin_requires_a_concrete_selection_in_the_desktop() {
    use devworks_core::ports::storage::{StoredPin, WriteOptions, run_write};
    use devworks_desktop::memory::Memory;

    let root = Root::new("routing-retired-pin");
    let engine = start_connected(&root);
    let backend = engine.backend();
    let session = ops::started(backend.command(
        "sessions.start",
        &ops::session_start(backend.as_ref(), "Historical subscription conversation"),
    ))
    .unwrap()
    .id;
    let pin_session = session.clone();
    run_write(
        &**engine.host().runtime().store(),
        WriteOptions::fixture(),
        move |tx| {
            tx.router().put_session_pin(
                &StoredPin {
                    session_id: pin_session,
                    pin_id: Id::new("fixture-retired-pin").unwrap(),
                    revision: 1,
                    model_id: Id::new("legacy-opus").unwrap(),
                    connection_id: Id::new("legacy-connection").unwrap(),
                    upstream_model_id: Some("legacy-claude-opus".into()),
                    endpoint_profile: Some("ClaudeSubscriptionMessages".into()),
                    identity_origin: "Resolved".into(),
                    intent: json!({"kind":"Tier","tier":"High"}).to_string(),
                    requested_effort: "High".into(),
                    effective_effort: "High".into(),
                    required_capabilities: vec![],
                    replaced_pin_id: None,
                    reason: "Initial".into(),
                    updated_at_ms: 1,
                },
                None,
            )
        },
    )
    .unwrap();
    Memory {
        selected_session: Some(session.as_str().to_owned()),
        ..Default::default()
    }
    .save(&root.memory())
    .unwrap();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    wait_for_visible_pin(&mut h, session.as_str());
    assert!(has_text(
        &h,
        "The direct Claude subscription route was retired."
    ));
    assert!(
        h.get_by_role_and_label(Role::ComboBox, EFFORT_LABEL)
            .accesskit_node()
            .is_disabled()
    );
    let menu = options(&mut h, ROUTE_LABEL);
    for unsupported in [
        "Tier Low",
        "DevWorks Auto",
        "Haiku Latest",
        "Open Router Auto",
    ] {
        assert!(!menu.iter().any(|item| item == unsupported), "{menu:?}");
    }
    assert_eq!(
        pin_of(backend.as_ref(), session.as_str()).unwrap().0,
        "legacy-opus"
    );
    choose(&mut h, ROUTE_LABEL, "Sonnet");
    let (model, intent, effort) = pin_of(backend.as_ref(), session.as_str()).unwrap();
    assert_eq!(model, "sonnet");
    assert!(matches!(intent, RouteIntent::Model { .. }));
    assert_eq!(effort, "Default");
}

#[test]
fn an_unconfirmed_pin_change_is_confirmed_with_its_frame_at_the_next_launch() {
    let root = Root::new("routing-pin-unknown");
    let engine = start_connected(&root);
    let real = engine.backend();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    let session = h.state().chat.selected.clone().unwrap();
    let route = devworks_desktop::frame::fixture::command(
        &*real,
        "router.route",
        json!({"sessionId": session, "expectedContextEpoch": "0",
            "intent": {"kind": "Tier", "tier": "High"}, "effort": "Default",
            "requiredCapabilities": []}),
    );
    ops::command_result(real.command("router.route", &route)).unwrap();
    h.state_mut().on_exit();
    drop(h);
    // The change commits but its acknowledgments are lost (including the client's own retries).
    let lossy = LoseAcks::over(real.clone(), "router.pin", 16);
    let mut h = harness(
        shell_with(Ok(lossy.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    choose(&mut h, ROUTE_LABEL, "Haiku");
    assert!(has_text(
        &h,
        "Not yet confirmed whether the model change was saved"
    ));
    let lost = lossy.request_keys();
    assert!(lost.windows(2).all(|w| w[0] == w[1]), "{lost:?}");
    h.state_mut().on_exit();
    drop(h);
    // The next launch confirms it with the identical request, which replays its receipt.
    let honest = LoseAcks::over(real.clone(), "router.pin", 0);
    let mut h = harness(
        shell_with(Ok(honest.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let keys = honest.request_keys();
    assert!(
        !keys.is_empty() && keys.iter().all(|k| *k == lost[0]),
        "{keys:?} vs {lost:?}"
    );
    assert_eq!(pin_of(&*real, &session).unwrap().0, "haiku");
    assert!(has_text(&h, "Pinned: claude-haiku-5-5"));
}

fn start_before_availability(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    gate: &Gate,
) -> String {
    gate.close();
    h.get_by_role_and_label(Role::Button, "New Chat").click();
    step_until(h, "the conversation starts", |s| s.chat.selected.is_some());
    h.state().chat.selected.clone().unwrap()
}

/// Model a first-route marker saved by a shell that owned routing separately from append.
fn legacy_first_route(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    gate: &Gate,
) -> String {
    let session = start_before_availability(h, gate);
    h.state_mut()
        .chat
        .routing
        .first_route
        .insert(session.clone());
    session
}

/// Save a native workspace message while its availability query is held.
fn send_before_availability(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    gate: &Gate,
) -> String {
    let session = start_before_availability(h, gate);
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("before availability");
    h.step();
    h.get_by_role_and_label(Role::Button, SEND_LABEL).click();
    step_until(h, "the message is saved", |s| {
        s.chat.sending.is_none()
            && s.chat
                .drafts
                .get(&session)
                .is_some_and(|d| d.text.is_empty())
    });
    assert!(
        !h.state().chat.routing.status.contains_key(&session),
        "its availability is still unknown"
    );
    session
}

#[test]
fn a_native_reply_routes_the_saved_message_before_desktop_availability_returns() {
    let root = Root::new("routing-first-late");
    let engine = start_connected(&root);
    let real = engine.backend();
    let gate = Gate::new("router.availability");
    let routes = LoseAcks::over(gate.over(real.clone()), "router.route", 0);
    let mut h = harness(
        shell_with(Ok(routes.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = send_before_availability(&mut h, &gate);
    let high = json!({"intent":{"kind":"Tier","tier":"High"},"effort":"Default"});
    assert_eq!(
        workspace_reply_routes(&root, &session).as_slice(),
        std::slice::from_ref(&high)
    );
    wait_for_pin(&mut h, &*real, &session);
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    gate.open();
    settle(&mut h);
    assert!(routes.request_keys().is_empty());
    assert!(h.state().chat.routing.first_route.is_empty());
    // A later message carries the same selection and uses the established pin.
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("second");
    settle(&mut h);
    click(&mut h, Role::Button, SEND_LABEL);
    assert!(routes.request_keys().is_empty());
    assert_eq!(
        workspace_reply_routes(&root, &session),
        [high.clone(), high]
    );
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
}

#[test]
fn a_first_route_still_waiting_at_close_is_routed_once_at_the_next_launch() {
    let root = Root::new("routing-first-restart");
    let engine = start_connected(&root);
    let real = engine.backend();
    let gate = Gate::new("router.availability");
    let mut h = harness(
        shell_with(Ok(gate.over(real.clone())), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = legacy_first_route(&mut h, &gate);
    h.state_mut().on_exit();
    gate.open();
    drop(h);
    assert!(
        pin_of(&*real, &session).is_none(),
        "nothing was routed before the close"
    );
    let routes = LoseAcks::over(real.clone(), "router.route", 0);
    let mut h = harness(
        shell_with(Ok(routes.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    assert_eq!(
        routes.request_keys().len(),
        1,
        "routed exactly once after the relaunch"
    );
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    assert!(has_text(&h, "Pinned: claude-opus-5-5"));
}

#[test]
fn a_routing_settings_save_refreshes_the_selectors_catalog() {
    use devworks_desktop::memory::Memory;
    let root = Root::new("routing-settings");
    // An unsaved draft of Tier Low's membership, applied when Settings loads.
    let mut memory = Memory::default();
    memory
        .settings
        .drafts
        .insert("routing.tierLow.members".into(), json!(["astra"]));
    memory.save(&root.memory()).unwrap();
    let engine = start_connected(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    choose(&mut h, ROUTE_LABEL, "Tier Low");
    let before = options(&mut h, EFFORT_LABEL);
    assert!(
        !before.iter().any(|e| e == "Minimal"),
        "Haiku and Luna declare no Minimal"
    );
    click_nav(&mut h, "Settings");
    click(&mut h, Role::Button, "Save changes");
    click_nav(&mut h, "Chat");
    // The selectors now offer what the router allocates from: Astra, which declares Minimal.
    let after = options(&mut h, EFFORT_LABEL);
    assert!(after.iter().any(|e| e == "Minimal"), "{after:?}");
}

#[test]
fn returning_to_a_conversation_rereads_a_pin_changed_meanwhile() {
    let root = Root::new("routing-reselect");
    let engine = start_connected(&root);
    let backend = engine.backend();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    let first = h.state().chat.selected.clone().unwrap();
    let route = devworks_desktop::frame::fixture::command(
        &*backend,
        "router.route",
        json!({"sessionId": first, "expectedContextEpoch": "0",
            "intent": {"kind": "Tier", "tier": "High"}, "effort": "Default",
            "requiredCapabilities": []}),
    );
    ops::command_result(backend.command("router.route", &route)).unwrap();
    click_nav(&mut h, "Artifacts");
    click_nav(&mut h, "Chat");
    step_until(&mut h, "the pin is known", |s| {
        s.chat
            .routing
            .status
            .get(&first)
            .and_then(|st| st.availability.as_ref())
            .is_some_and(|a| a.pin.is_some())
    });
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    // Meanwhile another surface (an agent, the sidebar of another window) repins the first.
    let pin = ops::router_pin(
        &*backend,
        &first,
        1,
        &RouteIntent::Model {
            model_id: Id::new("haiku").unwrap(),
        },
        &devworks_core::protocol::records::EffortName::Default,
    );
    ops::pinned(backend.command("router.pin", &pin)).unwrap();
    click(&mut h, Role::Button, "Chat History");
    click(&mut h, Role::Button, "Conversation 1");
    assert_eq!(h.state().chat.selected.as_deref(), Some(first.as_str()));
    assert!(
        has_text(&h, "Pinned: claude-haiku-5-5"),
        "not the stale Opus pin"
    );
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Haiku");
}

fn route_selector_enabled(h: &egui_kittest::Harness<'_, devworks_desktop::shell::Shell>) -> bool {
    !h.get_by_role_and_label(Role::ComboBox, ROUTE_LABEL)
        .accesskit_node()
        .is_disabled()
}

/// Sends one message in a started conversation whose availability (no pin yet) is known.
fn send_first(h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>) -> String {
    click(h, Role::Button, "New Chat");
    let session = h.state().chat.selected.clone().unwrap();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("first");
    h.step();
    h.get_by_role_and_label(Role::Button, SEND_LABEL).click();
    session
}

#[test]
fn the_selection_cannot_change_while_the_native_message_carrying_it_is_saved() {
    let root = Root::new("routing-first-lock");
    let engine = start_connected(&root);
    let real = engine.backend();
    let gate = Gate::holding_replies("sessions.append_message");
    let mut h = harness(
        shell_with(Ok(gate.over(real.clone())), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    gate.close();
    let session = send_first(&mut h);
    step_until(&mut h, "the exact workspace message is in flight", |s| {
        s.chat.sending.as_deref() == Some(session.as_str())
    });
    h.run_steps(2);
    assert!(
        !route_selector_enabled(&h),
        "locked while the exact message carrying Tier High is uncertain"
    );
    gate.open();
    settle(&mut h);
    wait_for_pin(&mut h, &*real, &session);
    assert!(route_selector_enabled(&h));
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    click_nav(&mut h, "Artifacts");
    click_nav(&mut h, "Chat");
    wait_for_visible_pin(&mut h, &session);
    choose(&mut h, ROUTE_LABEL, "Sonnet");
    assert_eq!(pin_of(&*real, &session).unwrap().0, "sonnet");
}

#[test]
fn an_unconfirmed_native_message_keeps_its_selection_locked_across_relaunch() {
    let root = Root::new("routing-first-lock-restart");
    let engine = start_connected(&root);
    let real = engine.backend();
    // The message never reaches the runtime; its exact route remains unconfirmed.
    let lossy = LoseAcks::losing_requests(real.clone(), "sessions.append_message", 16);
    let mut h = harness(
        shell_with(Ok(lossy.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = send_first(&mut h);
    settle(&mut h);
    assert!(
        !route_selector_enabled(&h),
        "locked while its outcome is unknown"
    );
    h.state_mut().on_exit();
    drop(h);
    // At the next launch the identical request is resubmitted (held here): still locked.
    let lost = lossy.request_keys();
    assert!(
        !lost.is_empty() && lost.iter().all(|k| *k == lost[0]),
        "{lost:?}"
    );
    let gate = Gate::new("sessions.append_message");
    gate.close();
    let resubmitted = LoseAcks::over(gate.over(real.clone()), "sessions.append_message", 0);
    let mut h = harness(
        shell_with(Ok(resubmitted.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    for _ in 0..20 {
        h.step();
    }
    step_until(&mut h, "the conversation is shown", |s| {
        s.chat.selected.as_deref() == Some(session.as_str())
            && s.chat
                .routing
                .status
                .get(&session)
                .is_some_and(|st| st.availability.is_some())
    });
    h.run_steps(2);
    assert!(
        !route_selector_enabled(&h),
        "still locked after the relaunch"
    );
    gate.open();
    settle(&mut h);
    wait_for_pin(&mut h, &*real, &session);
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    assert_eq!(workspace_reply_routes(&root, &session).len(), 1);
    assert!(route_selector_enabled(&h));
    let keys = resubmitted.request_keys();
    assert!(
        !keys.is_empty() && keys.iter().all(|k| *k == lost[0]),
        "the identical request"
    );
}

#[test]
fn the_selectors_gather_every_catalog_page() {
    let root = Root::new("routing-catalog-pages");
    let engine = start(&root);
    // More custom models than one page holds (catalog edits arrive with DW-18; seeded here).
    let db = rusqlite::Connection::open(root.0.join("workspace.sqlite")).unwrap();
    db.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
    for i in 0..250 {
        db.execute(
            "INSERT INTO router_models VALUES(?1,?2,'CompatibleChat',?1,1,'[]',0,1,NULL,?3,1,0,NULL)",
            rusqlite::params![format!("custom-{i:03}"), format!("Custom {i:03}"), 1000 + i],
        )
        .unwrap();
    }
    drop(db);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    let catalog = &h.state().chat.routing.catalog.items;
    assert_eq!(
        catalog.len(),
        267,
        "every page, including the eight logical aliases"
    );
    assert_eq!(catalog.last().unwrap().id.as_str(), "custom-249");
    assert!(!h.state().chat.routing.catalog.loading());
    let routes = options(&mut h, ROUTE_LABEL);
    assert!(
        routes
            .iter()
            .any(|r| r == "Custom 249 (availability unknown)"),
        "the last page reaches the selector"
    );
}

#[test]
fn a_waiting_first_route_of_a_conversation_beyond_the_listed_page_is_still_routed() {
    let root = Root::new("routing-first-unlisted");
    let engine = start_connected(&root);
    let real = engine.backend();
    let gate = Gate::new("router.availability");
    let mut h = harness(
        shell_with(Ok(gate.over(real.clone())), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = legacy_first_route(&mut h, &gate);
    h.state_mut().on_exit();
    gate.open();
    drop(h);
    // More conversations start than one listed page holds; the waiting one is not on it.
    for i in 0..ops::PAGE_LIMIT {
        ops::started(real.command(
            "sessions.start",
            &ops::session_start(&*real, &format!("Later {i}")),
        ))
        .unwrap();
    }
    assert!(!listed_sessions(&*real).contains(&session));
    let list = Gate::holding_replies("sessions.list");
    list.close();
    let mut h = harness(
        shell_with(Ok(list.over(real.clone())), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    step_until(&mut h, "the first page is held", |_| list.has_waiter());
    h.state_mut().chat.draft_mut().text = "Draft during workspace restoration".into();
    list.open();
    settle(&mut h);
    assert_eq!(
        pin_of(&*real, &session).unwrap().0,
        "opus",
        "its record is read, then routed"
    );
    assert_eq!(
        h.state().chat.selected.as_deref(),
        Some(session.as_str()),
        "a restored History selection outside the first page is still selected"
    );
    assert_eq!(
        h.state().chat.draft().unwrap().text,
        "Draft during workspace restoration"
    );
    assert!(h.state().chat.routing.first_route.is_empty());
}

#[test]
fn a_first_route_refused_while_the_window_closes_is_routed_at_the_next_launch() {
    use devworks_desktop::shell::Lifecycle;
    let root = Root::new("routing-first-closing");
    let engine = start_connected(&root);
    let real = engine.backend();
    // The persisted legacy route waits for availability until the window starts closing.
    let gate = Gate::holding_replies("router.availability");
    let routes = LoseAcks::over(gate.over(real.clone()), "router.route", 0);
    let mut h = harness(
        shell_with(Ok(routes.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = legacy_first_route(&mut h, &gate);
    h.state_mut().request_close();
    h.step();
    gate.open();
    step_until(&mut h, "the window closed", |s| {
        matches!(s.lifecycle(), Lifecycle::Closed)
    });
    assert!(
        routes.request_keys().is_empty(),
        "nothing is admitted while closing"
    );
    assert!(
        h.state().chat.routing.first_route.contains(&session),
        "it keeps waiting"
    );
    drop(h);
    let again = LoseAcks::over(real.clone(), "router.route", 0);
    let mut h = harness(
        shell_with(Ok(again.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    assert_eq!(
        again.request_keys().len(),
        1,
        "routed once at the next launch"
    );
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    assert!(h.state().chat.routing.first_route.is_empty());
}

/// A backend whose calls of held operations wait until the test releases them, so the order in
/// which their replies reach the shell is chosen by the test, not by thread timing. Released
/// calls are counted when they returned; the shell then receives them in that order.
struct Held {
    inner: Arc<dyn Backend>,
    state: std::sync::Mutex<HeldState>,
    changed: std::sync::Condvar,
    /// Forward the runtime's change hints (off: only released replies reach the shell).
    hints: bool,
}
#[derive(Default)]
struct HeldState {
    held: std::collections::BTreeSet<String>,
    /// Per operation: calls arrived, calls released, calls returned.
    counts: std::collections::BTreeMap<String, (u64, u64, u64)>,
    /// Per operation: the body of each call that arrived, in arrival order.
    bodies: std::collections::BTreeMap<String, Vec<serde_json::Value>>,
}
impl Held {
    fn over(inner: Arc<dyn Backend>, held: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            inner,
            state: std::sync::Mutex::new(HeldState {
                held: held.iter().map(|s| (*s).to_owned()).collect(),
                ..Default::default()
            }),
            changed: std::sync::Condvar::new(),
            hints: false,
        })
    }
    /// Holds nothing until [`Self::hold`], and forwards the runtime's change hints.
    fn with_hints(inner: Arc<dyn Backend>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            state: std::sync::Mutex::new(HeldState::default()),
            changed: std::sync::Condvar::new(),
            hints: true,
        })
    }
    fn hold(&self, operation: &str) {
        self.state.lock().unwrap().held.insert(operation.to_owned());
    }
    fn gated<T>(&self, operation: &str, frame: &[u8], call: impl FnOnce() -> T) -> T {
        let mut st = self.state.lock().unwrap();
        if !st.held.contains(operation) {
            drop(st);
            return call();
        }
        // The question asked, without the envelope's per-request id.
        let body =
            serde_json::from_slice::<serde_json::Value>(frame).expect("frames are JSON")["body"]
                .clone();
        st.bodies
            .entry(operation.to_owned())
            .or_default()
            .push(body);
        let c = st.counts.entry(operation.to_owned()).or_default();
        let ticket = c.0;
        c.0 += 1;
        self.changed.notify_all();
        while st.held.contains(operation) && st.counts[operation].1 <= ticket {
            st = self.changed.wait(st).unwrap();
        }
        drop(st);
        let out = call();
        let mut st = self.state.lock().unwrap();
        st.counts.entry(operation.to_owned()).or_default().2 += 1;
        self.changed.notify_all();
        out
    }
    fn arrived(&self, operation: &str) -> u64 {
        self.state
            .lock()
            .unwrap()
            .counts
            .get(operation)
            .map_or(0, |c| c.0)
    }
    /// The bodies of the calls of `operation` that arrived while it was held.
    fn bodies(&self, operation: &str) -> Vec<serde_json::Value> {
        self.state
            .lock()
            .unwrap()
            .bodies
            .get(operation)
            .cloned()
            .unwrap_or_default()
    }
    /// Releases every call of `operation` that has arrived and waits until each returned, then
    /// gives the client's worker a moment to hand its reply over (failure-only bound).
    fn release(&self, operation: &str) {
        let mut st = self.state.lock().unwrap();
        let c = st.counts.entry(operation.to_owned()).or_default();
        c.1 = c.0;
        let target = c.1;
        self.changed.notify_all();
        while st.counts[operation].2 < target {
            st = self.changed.wait(st).unwrap();
        }
        drop(st);
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    /// Stops holding every operation.
    fn open_all(&self) {
        self.state.lock().unwrap().held.clear();
        self.changed.notify_all();
    }
}
impl Backend for Held {
    fn query(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::QueryOutcome {
        self.gated(operation, frame, || self.inner.query(operation, frame))
    }
    fn command(&self, operation: &str, frame: &[u8]) -> devworks_core::gateway::CommandOutcome {
        self.gated(operation, frame, || self.inner.command(operation, frame))
    }
    fn mint_workspace_upload(&self, file: &std::path::Path) -> Result<Id, String> {
        self.inner.mint_workspace_upload(file)
    }
    fn mint_project_upload(
        &self,
        project: &devworks_core::protocol::ProjectId,
        file: &std::path::Path,
    ) -> Result<devworks_core::protocol::Id, String> {
        self.inner.mint_project_upload(project, file)
    }
    fn keep_awake_health(&self) -> devworks_core::settings::view::Health {
        self.inner.keep_awake_health()
    }
    fn hints(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        if self.hints { self.inner.hints() } else { None }
    }
    fn set_waker(&self, waker: devworks_desktop::backend::Waker) {
        self.inner.set_waker(waker)
    }
    fn token(&self, prefix: &str) -> String {
        self.inner.token(prefix)
    }
    fn scratch_dir(&self) -> std::path::PathBuf {
        self.inner.scratch_dir()
    }
    fn read_stream(&self, stream: &Id, max: u64) -> Result<Vec<u8>, String> {
        self.inner.read_stream(stream, max)
    }
}

/// The reply orders after a relaunch with a first route waiting: which of the availability and
/// sessions-list replies comes first, and in which order the session-record and route replies
/// reach the shell in one frame.
#[derive(Clone, Copy, Debug)]
enum Order {
    /// Availability first (the record is not listed yet: it is read), then one frame applying
    /// the record's reply before the route's (the CI race).
    StatusThenRecordBeforeRoute,
    /// Availability first, then one frame applying the route's reply before the record's.
    StatusThenRouteBeforeRecord,
    /// The sessions list first, then availability.
    ListThenStatus,
}

fn relaunch_in_order(order: Order) {
    let root = Root::new(&format!("routing-order-{order:?}"));
    let engine = start_connected(&root);
    let real = engine.backend();
    let gate = Gate::new("router.availability");
    let mut h = harness(
        shell_with(Ok(gate.over(real.clone())), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    let session = legacy_first_route(&mut h, &gate);
    h.state_mut().on_exit();
    gate.open();
    drop(h);

    let held = Held::over(
        real.clone(),
        &[
            "router.availability",
            "sessions.list",
            "sessions.get",
            "router.route",
        ],
    );
    let routes = LoseAcks::over(held.clone(), "router.route", 0);
    let mut h = harness(
        shell_with(Ok(routes.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    let wait = |h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
                what: &str,
                op: &str,
                n: u64| {
        step_until(h, what, |_| held.arrived(op) >= n);
    };
    wait(
        &mut h,
        "the waiting route's availability is asked",
        "router.availability",
        1,
    );
    wait(&mut h, "the conversations are listed", "sessions.list", 1);
    match order {
        Order::StatusThenRecordBeforeRoute | Order::StatusThenRouteBeforeRecord => {
            held.release("router.availability");
            h.step();
            // Not listed yet: its record is read before routing.
            wait(&mut h, "the record is read", "sessions.get", 1);
            assert!(routes.request_keys().is_empty());
            held.release("sessions.list");
            h.step();
            wait(&mut h, "the route is submitted", "router.route", 1);
            let (first, second) = match order {
                Order::StatusThenRecordBeforeRoute => ("sessions.get", "router.route"),
                _ => ("router.route", "sessions.get"),
            };
            held.release(first);
            held.release(second);
            // Both replies are applied in this one frame, in that order.
            h.step();
        }
        Order::ListThenStatus => {
            held.release("sessions.list");
            h.step();
            held.release("router.availability");
            h.step();
            wait(&mut h, "the route is submitted", "router.route", 1);
            held.release("router.route");
            h.step();
        }
    }
    held.open_all();
    settle(&mut h);
    assert_eq!(
        routes.request_keys().len(),
        1,
        "{order:?}: routed exactly once after the relaunch"
    );
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
    assert!(h.state().chat.routing.first_route.is_empty());
    assert!(h.state().chat.routing.first_in_flight.is_empty());
}

#[test]
fn a_waiting_first_route_is_sent_once_in_every_reply_order_after_a_relaunch() {
    for order in [
        Order::StatusThenRecordBeforeRoute,
        Order::StatusThenRouteBeforeRecord,
        Order::ListThenStatus,
    ] {
        relaunch_in_order(order);
    }
}

#[test]
fn refreshes_never_stack_availability_queries_on_a_slow_router() {
    let root = Root::new("routing-slow-availability");
    let engine = start_connected(&root);
    let real = engine.backend();
    let held = Held::with_hints(real.clone());
    let mut h = harness(
        shell_with(Ok(held.clone()), &root, Script::default(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    // The router stops answering availability.
    held.hold("router.availability");
    h.get_by_role_and_label(Role::Button, "New Chat").click();
    step_until(&mut h, "the conversation starts", |s| {
        s.chat.selected.is_some()
    });
    let session = h.state().chat.selected.clone().unwrap();
    // A hint-driven refresh before the start's reply is applied may also ask about the new
    // chat's draft (no session): a different question, so only identical ones are counted.
    let about_session = |b: &serde_json::Value| b["sessionId"] == json!(session);
    step_until(&mut h, "its availability is asked", |_| {
        held.bodies("router.availability").iter().any(about_session)
    });
    // Runtime changes elsewhere wake the shell's refreshes again and again.
    for i in 0..6 {
        ops::started(real.command(
            "sessions.start",
            &ops::session_start(&*real, &format!("Elsewhere {i}")),
        ))
        .unwrap();
        for _ in 0..5 {
            h.step();
        }
    }
    let asked = held.bodies("router.availability");
    for (i, q) in asked.iter().enumerate() {
        assert!(
            !asked[..i].contains(q),
            "the same question is not asked again while it is unanswered: {q}"
        );
    }
    // So a worker is still free for the message's save.
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("while the router is slow");
    h.step();
    h.get_by_role_and_label(Role::Button, SEND_LABEL).click();
    step_until(&mut h, "the message is saved", |s| {
        s.chat.sending.is_none()
            && s.chat
                .drafts
                .get(&session)
                .is_some_and(|d| d.text.is_empty())
    });
    held.open_all();
    settle(&mut h);
    wait_for_pin(&mut h, &*real, &session);
    assert_eq!(pin_of(&*real, &session).unwrap().0, "opus");
}

#[test]
fn unavailable_latest_routes_are_offered_shared_and_keep_the_selected_effort() {
    let root = Root::new("routing-latest-unavailable");
    let engine = start(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    let choices = options(&mut h, ROUTE_LABEL);
    for (_, label) in devworks_desktop::routing::LATEST_FAMILIES {
        assert!(choices.iter().any(|x| x == label), "{label} in {choices:?}");
    }
    assert!(
        !choices.iter().any(|x| x == "Opus"),
        "unavailable concrete versions are not new choices"
    );
    choose(&mut h, ROUTE_LABEL, "Astra Latest");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Astra Latest");
    let efforts = options(&mut h, EFFORT_LABEL);
    assert!(efforts.iter().any(|e| e == "Provider default"));
    assert!(
        !efforts.iter().any(|e| e == "High"),
        "no declared current target, no invented effort"
    );
    click_nav(&mut h, "Settings");
    click(&mut h, Role::Button, "Workspace coordinator");
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Astra Latest");
    let key = h.state().chat.draft_key();
    h.state_mut()
        .chat
        .routing
        .selections
        .get_mut(&key)
        .unwrap()
        .effort = devworks_core::protocol::records::EffortName::High;
    settle(&mut h);
    assert_eq!(
        combo_text(&h, EFFORT_LABEL),
        "Effort: High",
        "saved constraint is retained"
    );
}

fn project_conversation(
    backend: &dyn Backend,
    project: &devworks_core::protocol::ProjectId,
    work: Option<&Id>,
    title: &str,
) -> Id {
    let mut body = json!({
        "scope":{"kind":"Project","projectId":project},
        "title":title,
    });
    if let Some(work) = work {
        body["rootId"] = json!(work);
    }
    let bytes = devworks_desktop::frame::fixture::command(backend, "sessions.start", body);
    ops::started(backend.command("sessions.start", &bytes))
        .unwrap()
        .id
}

#[test]
fn the_shared_feature_composer_saves_route_effort_and_all_attachment_inputs() {
    use devworks_core::ports::storage::{
        ArtifactScope, LinkPurpose, ReadOptions, SubjectKey, read_snapshot,
    };
    use devworks_core::protocol::provider::{TranscriptBody, UserContent};
    use devworks_core::protocol::records::ArtifactReadContent;
    use devworks_desktop::chat::ATTACH_LABEL;
    use devworks_desktop::memory::{Memory, SidebarTab};
    use devworks_desktop::work_ops;
    use eframe::egui;
    let _native_case = native_runtime_case();
    let root = Root::new("feature-composer");
    let engine = start_connected(&root);
    let backend = engine.backend();
    let b = backend.as_ref();
    let home = ops::started(b.command("sessions.start", &ops::session_start(b, "Workspace A")))
        .unwrap()
        .id;
    let project = ops::project_changed(b.command(
        "projects.create",
        &ops::project_create(b, "Composer project", "", &[]),
    ))
    .unwrap()
    .id;
    let backlog = devworks_core::services::work::workflow::default_status_id(&project, "backlog");
    let feature = work_ops::work_changed(b.command(
        "features.create",
        &devworks_desktop::frame::fixture::command(
            b,
            "features.create",
            json!({
                "projectId":project,"creation":{"kind":"Single","title":"Feature B",
                    "description":"","repositoryIds":[],"statusId":backlog,"priority":1}
            }),
        ),
    ))
    .unwrap();
    let session = project_conversation(b, &project, Some(&feature.id), "Feature B chat");
    let picked = root.file("picked.txt", b"picked attachment");
    let dropped = root.file("dropped.txt", b"dropped attachment");
    let dialogs = Script::default();
    dialogs.files.lock().unwrap().push(vec![picked]);
    Memory {
        selected_session: Some(home.as_str().into()),
        linked_session: Some(session.as_str().into()),
        sidebar_tab: SidebarTab::History,
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let route_gate = Gate::holding_replies("router.route");
    let mut h = harness(
        shell_with(Ok(route_gate.over(backend.clone())), &root, dialogs, None),
        1440.0,
        1000.0,
    );
    settle(&mut h);
    assert_eq!(h.state().chat.selected.as_deref(), Some(session.as_str()));
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Managed default");
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .type_text("Feature-specific input.");
    settle(&mut h);
    assert!(
        !h.get_by_role_and_label(Role::Button, SEND_LABEL)
            .accesskit_node()
            .is_disabled()
    );
    route_gate.close();
    pick(&mut h, ROUTE_LABEL, "Opus");
    step_until(&mut h, "the first route is saved but unconfirmed", |_| {
        route_gate.has_waiter()
    });
    let blocked = h
        .get_by_role_and_label(Role::Button, SEND_LABEL)
        .accesskit_node()
        .is_disabled();
    route_gate.open();
    assert!(blocked);
    settle(&mut h);
    choose(&mut h, EFFORT_LABEL, "High");
    let (model, intent, effort) = pin_of(b, session.as_str()).unwrap();
    assert!(matches!(intent, RouteIntent::Model { .. }));
    assert_eq!(effort, "High");
    assert!(pin_of(b, home.as_str()).is_none());

    click(&mut h, Role::Button, ATTACH_LABEL);
    h.input_mut().dropped_files.push(Arc::new(Dropped(dropped)));
    settle(&mut h);
    h.get_by_role_and_label(Role::TextInput, COMPOSER_LABEL)
        .focus();
    h.step();
    h.event(egui::Event::PasteImage(Arc::new(egui::ColorImage::filled(
        [3, 3],
        egui::Color32::GREEN,
    ))));
    settle(&mut h);
    assert_eq!(h.state().chat.draft().unwrap().stored().len(), 3);
    click(&mut h, Role::Button, SEND_LABEL);

    let page = ops::transcript_page(b.query(
        "sessions.transcript",
        &ops::transcript(b, session.as_str(), None),
    ))
    .unwrap();
    assert_eq!(page.session_id, session);
    let mut messages = page.entries.iter().filter_map(|entry| match &entry.body {
        TranscriptBody::UserMessage { content } => Some(content),
        _ => None,
    });
    let content = messages.next().expect("the feature message");
    assert!(messages.next().is_none());
    assert!(matches!(&content[0], UserContent::Text{ text } if text == "Feature-specific input."));
    let mut files = Vec::new();
    for part in &content[1..] {
        let UserContent::Attachment { artifact } = part else {
            panic!("expected an attachment")
        };
        let stored = read_snapshot(
            engine.host().runtime().store().as_ref(),
            &ReadOptions::default(),
            |read| {
                let row = read.artifacts().artifact(&artifact.artifact_id)?.unwrap();
                assert_eq!(row.scope, ArtifactScope::Project(project.clone()));
                assert!(
                    read.artifacts()
                        .links(&artifact.artifact_id)?
                        .iter()
                        .any(|link| {
                            link.version_id == artifact.version_id
                                && link.subject == SubjectKey::session(&session)
                                && link.purpose == LinkPurpose::Reference
                        })
                );
                Ok(row)
            },
        )
        .unwrap();
        let read =
            ops::read_content(b.query("artifacts.read", &ops::artifact_read(b, artifact))).unwrap();
        let body = match read {
            ArtifactReadContent::Text { content, .. } => content.0.into_bytes(),
            ArtifactReadContent::Binary { stream_id, .. } => {
                b.read_stream(&stream_id, 1024 * 1024).unwrap()
            }
        };
        if artifact.media_type == "image/png" {
            assert_eq!(
                image::load_from_memory(&body)
                    .unwrap()
                    .to_rgba8()
                    .get_pixel(0, 0)
                    .0,
                [0, 255, 0, 255]
            );
        } else {
            files.push((stored.title, body));
        }
    }
    files.sort();
    assert_eq!(
        files,
        vec![
            ("dropped.txt".into(), b"dropped attachment".to_vec()),
            ("picked.txt".into(), b"picked attachment".to_vec()),
        ]
    );
    assert!(
        ops::transcript_page(b.query(
            "sessions.transcript",
            &ops::transcript(b, home.as_str(), None)
        ))
        .unwrap()
        .entries
        .is_empty()
    );

    h.state_mut().on_exit();
    drop(h);
    drop(backend);
    drop(engine);
    let engine = start_connected(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1000.0);
    settle(&mut h);
    assert_eq!(h.state().chat.selected.as_deref(), Some(session.as_str()));
    assert_eq!(combo_text(&h, ROUTE_LABEL), "Opus");
    assert_eq!(combo_text(&h, EFFORT_LABEL), "Effort: High");
    let (restored_model, restored_intent, restored_effort) =
        pin_of(engine.backend().as_ref(), session.as_str()).unwrap();
    assert_eq!((restored_model, restored_effort), (model, effort));
    assert!(devworks_desktop::routing::same_intent(
        &restored_intent,
        &intent
    ));
    click_nav(&mut h, "Settings");
    click(&mut h, Role::Button, "Workspace coordinator");
    assert_eq!(h.state().chat.selected.as_deref(), Some(home.as_str()));
    click_nav(&mut h, "Chat");
    assert_eq!(h.state().chat.selected.as_deref(), Some(home.as_str()));
    assert_eq!(h.state().chat.tab, SidebarTab::History);
}

#[test]
fn a_rootless_project_chat_waits_for_authoritative_scope_before_attaching() {
    use devworks_desktop::memory::Memory;
    let _native_case = native_runtime_case();
    let root = Root::new("rootless-composer");
    let engine = start_connected(&root);
    let backend = engine.backend();
    let b = backend.as_ref();
    let project = ops::project_changed(b.command(
        "projects.create",
        &ops::project_create(b, "Rootless conversation project", "", &[]),
    ))
    .unwrap()
    .id;
    let session = project_conversation(b, &project, None, "Rootless project chat");
    let file = root.file("rootless.txt", b"the project owns this file");
    Memory {
        linked_session: Some(session.as_str().into()),
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let gate = Gate::holding_replies("sessions.get");
    gate.close();
    let mut h = harness(
        shell_with(
            Ok(gate.over(backend.clone())),
            &root,
            Script::default(),
            None,
        ),
        1440.0,
        1000.0,
    );
    step_until(&mut h, "the session record is held", |_| gate.has_waiter());
    h.input_mut()
        .dropped_files
        .push(Arc::new(Dropped(file.clone())));
    h.step();
    assert!(
        h.state()
            .chat
            .draft()
            .is_none_or(|draft| draft.attachments.is_empty())
    );
    assert!(
        ops::sessions(b.query("sessions.list", &ops::sessions_list(b, None)))
            .unwrap()
            .items
            .is_empty()
    );
    gate.open();
    settle(&mut h);
    let record = h.state().chat.selected_session().unwrap();
    assert_eq!(record.project_id.as_ref(), Some(&project));
    assert!(record.root_id.is_none());
    assert_eq!(record.accepts_input, Some(true));
    choose(&mut h, ROUTE_LABEL, "Open Router Auto");
    assert!(pin_of(b, session.as_str()).is_none());
    assert_eq!(
        combo_text(&h, ROUTE_LABEL),
        "Managed default",
        "a refused first route restores the configured default"
    );
    h.input_mut().dropped_files.push(Arc::new(Dropped(file)));
    settle(&mut h);
    let [artifact]: [_; 1] = h.state().chat.draft().unwrap().stored().try_into().unwrap();
    use devworks_core::ports::storage::{ArtifactScope, ReadOptions, read_snapshot};
    let scope = read_snapshot(
        engine.host().runtime().store().as_ref(),
        &ReadOptions::default(),
        |read| {
            Ok(read
                .artifacts()
                .artifact(&artifact.artifact_id)?
                .unwrap()
                .scope)
        },
    )
    .unwrap();
    assert_eq!(scope, ArtifactScope::Project(project));

    click(&mut h, Role::Button, "New Chat");
    let workspace = h.state().chat.selected_session().unwrap();
    assert_ne!(workspace.id, session);
    assert!(workspace.project_id.is_none());
    assert_eq!(h.state().chat.draft_key(), workspace.id.as_str());
    assert!(
        h.state()
            .chat
            .draft()
            .is_none_or(|draft| draft.attachments.is_empty())
    );
    assert_eq!(
        h.state().chat.drafts[session.as_str()].stored(),
        vec![artifact]
    );
}
