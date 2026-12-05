//! Settings → Provider connections over the real runtime (DW-18): the native panel lists
//! connections from `router.connections`, adds an API-key connection through the host intake and
//! `router.configure`, tests it with an authenticated model list and makes Open Router Auto
//! routable. The key goes to a session-only secret store and never into a frame, the store or
//! the accessibility tree. The provider is a scripted in-memory transport: no network, no
//! inference.
mod common;

use common::*;
use devworks_core::ports::http::{HttpError, HttpRequest, HttpResponse, HttpTransport};
use devworks_core::ports::secrets::SessionSecrets;
use devworks_core::protocol::records::ConnectionRecord;
use devworks_core::protocol::records::{EffortName, RouteIntent};
use devworks_desktop::backend::{HostedProvider, HostedProviderAccount, SecretStoreStatus};
use devworks_desktop::connections_screen::{
    ADD_LABEL, ConnectionAction, ConnectionsPanel, ConnectionsView, NEW_KEY_LABEL, NEW_NAME_LABEL,
    SESSION_ONLY_LABEL,
};
use devworks_desktop::host::Engine;
use devworks_desktop::ops;
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use std::sync::{Arc, Mutex};

/// OpenRouter's model list, answered only with the right key.
#[derive(Default)]
struct OpenRouter {
    seen: Mutex<Vec<HttpRequest>>,
}
impl HttpTransport for OpenRouter {
    fn send(&self, r: &HttpRequest) -> Result<HttpResponse, HttpError> {
        self.seen.lock().unwrap().push(r.clone());
        if r.url == "https://openrouter.ai/api/v1/models"
            && r.header_value("authorization") == Some("Bearer sk-or-desktop")
        {
            return Ok(HttpResponse {
                status: 200,
                body: br#"{"data":[{"id":"openrouter/auto"},{"id":"a/b","context_length":8000},{"id":"c/d","context_length":4000},{"id":"openai/gpt-6.1-sol","context_length":100000,"supported_parameters":["tools"]}]}"#.to_vec(),
            });
        }
        Ok(HttpResponse {
            status: 401,
            body: Vec::new(),
        })
    }
}

fn type_into(
    h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>,
    label: &str,
    text: &str,
) {
    h.get_by_role_and_label(Role::TextInput, label)
        .scroll_to_me();
    for _ in 0..3 {
        h.step();
    }
    h.get_by_role_and_label(Role::TextInput, label).focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, label)
        .type_text(text);
    h.step();
}

#[test]
fn settings_adds_tests_and_routes_an_api_key_connection_without_exposing_the_key() {
    let root = Root::new("connections");
    let http = Arc::new(OpenRouter::default());
    let secrets = Arc::new(SessionSecrets::new());
    let mut c = config(&root.0);
    c.http = Some(http.clone());
    c.secrets = Some(secrets.clone());
    c.connection_tick = None;
    let engine = Engine::start(c).expect("the runtime boots");
    let backend = engine.backend();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1000.0);
    settle(&mut h);
    open_settings(&mut h, Page::Connections);
    assert!(has_text(
        &h,
        "No API, endpoint, or Codex connection has been added."
    ));

    // Choose OpenRouter, name it and type its key.
    click(&mut h, Role::Button, "Add OpenRouter");
    type_into(&mut h, NEW_NAME_LABEL, "OpenRouter");
    type_into(&mut h, NEW_KEY_LABEL, "sk-or-desktop");
    click(&mut h, Role::Button, ADD_LABEL);
    assert!(
        has_text(&h, "Adding the connection: done."),
        "{:?}",
        labels(&h, Role::Label)
    );
    assert!(
        h.query_by_role_and_label(Role::TextInput, NEW_NAME_LABEL)
            .is_none(),
        "the form closes once it is submitted"
    );
    // Its actions and facts stand behind the arrow of its row.
    assert!(
        h.query_by_role_and_label(Role::Button, "Test connection")
            .is_none()
    );
    click(&mut h, Role::Button, "Details of OpenRouter");
    assert!(has_text(&h, "Credential stored (revision 1)"));
    // The key went to the secret store, not the tree, the frames or the store's rows.
    assert_eq!(secrets.len(), 1);
    assert!(!has_text(&h, "sk-or-desktop"));
    let listed = ops::connection_records(backend.query(
        "router.connections",
        &ops::router_connections(&*backend, None),
    ))
    .unwrap()
    .0;
    assert_eq!(listed.len(), 1);
    assert!(
        !serde_json::to_string(&listed)
            .unwrap()
            .contains("sk-or-desktop")
    );
    let db = std::fs::read(root.0.join("workspace.sqlite")).unwrap();
    assert!(!db.windows(13).any(|w| w == b"sk-or-desktop"));

    // Test it: an authenticated model list, no inference.
    click(&mut h, Role::Button, "Test connection");
    assert!(has_text(&h, "Test passed"), "{:?}", labels(&h, Role::Label));
    assert!(has_text(&h, "4 models discovered"));
    // Official price maintenance shares this scripted port with connection discovery.
    // Public pricing probes stay credential-free and never qualify provider inference.
    assert!(http.seen.lock().unwrap().iter().all(|r| {
        r.url.ends_with("/models")
            || [
                devworks_core::ports::usage::OfficialPriceProvider::OpenAi,
                devworks_core::ports::usage::OfficialPriceProvider::Anthropic,
            ]
            .into_iter()
            .any(|provider| {
                r.url == format!("{}.md", provider.source_url())
                    && r.method == devworks_core::ports::http::Method::Get
                    && r.header_value("authorization").is_none()
                    && r.header_value("x-api-key").is_none()
            })
    }));

    // The router routes Open Router Auto through it now.
    let a = ops::availability(backend.query(
        "router.availability",
        &ops::router_availability(
            &*backend,
            &RouteIntent::OpenRouterAuto {},
            &EffortName::Default,
            None,
        ),
    ))
    .unwrap();
    assert!(a.available, "{a:?}");
    assert_eq!(a.eligible_model_ids.0[0].as_str(), "openrouter-auto");

    let sol = h
        .state()
        .settings
        .connections
        .catalog
        .items
        .iter()
        .find(|m| m.id.as_str() == "sol-latest")
        .unwrap();
    assert_eq!(
        sol.available,
        Some(true),
        "the manual check's completed inventory reached Settings"
    );
    assert_eq!(sol.resolves_to_model_ids.as_ref().unwrap().0.len(), 1);

    // Removing the key: the secret is deleted and routing needs credentials again.
    click(&mut h, Role::Button, "Remove key");
    assert!(has_text(&h, "No credential stored"));
    assert_eq!(
        secrets.len(),
        0,
        "the removed key is deleted from the secret store"
    );
    drop(h);
    drop(engine);
}

// ---------------------------------------------------------------------------------------------
// The panel alone, over records as `router.connections` lists them (no runtime).

struct Panel {
    panel: ConnectionsPanel,
    actions: Vec<ConnectionAction>,
}

fn record(v: serde_json::Value) -> ConnectionRecord {
    serde_json::from_value(v).expect("a revision-2 connection record")
}

fn panel(
    records: Vec<ConnectionRecord>,
    store: Option<SecretStoreStatus>,
) -> egui_kittest::Harness<'static, Panel> {
    panel_of(ConnectionsView::Connections, records, store)
}

fn panel_of(
    view: ConnectionsView,
    records: Vec<ConnectionRecord>,
    store: Option<SecretStoreStatus>,
) -> egui_kittest::Harness<'static, Panel> {
    let mut panel = ConnectionsPanel::default();
    panel.loaded(records);
    panel.secret_store = store;
    let mut h = egui_kittest::Harness::builder()
        .with_size(eframe::egui::vec2(1200.0, 1800.0))
        .build_ui_state(
            move |ui, s: &mut Panel| {
                let mut actions = Vec::new();
                // As Settings draws it: in the page's scroll area.
                s.panel.status_ui(ui, &mut actions);
                eframe::egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| s.panel.ui(ui, view, 0, &mut actions));
                s.actions.extend(actions);
            },
            Panel {
                panel,
                actions: Vec::new(),
            },
        );
    h.run();
    h
}

fn show_details(h: &mut egui_kittest::Harness<'_, Panel>, name: &str) {
    h.get_by_role_and_label(Role::Button, &format!("Details of {name}"))
        .click();
    h.run();
}

fn button(h: &egui_kittest::Harness<'_, Panel>, label: &str) -> bool {
    h.query_by_role_and_label(Role::Button, label).is_some()
}

fn press(h: &mut egui_kittest::Harness<'_, Panel>, label: &str) -> serde_json::Value {
    h.state_mut().actions.clear();
    h.get_by_role_and_label(Role::Button, label).click();
    h.run();
    match h.state().actions.as_slice() {
        [
            ConnectionAction::Configure { action, .. }
            | ConnectionAction::ConfigureEdit { action, .. },
        ] => serde_json::to_value(action).unwrap(),
        other => panic!("{label}: {other:?}"),
    }
}

/// The cutover retains the old connection and credential handle as history.
fn retired_claude() -> ConnectionRecord {
    record(
        serde_json::json!({"id": "claude", "revision": "4", "name": "Claude",
        "profile": "ClaudeSubscriptionMessages", "state": "Disabled", "credentialRef": "h-claude",
        "subscriptionRiskAccepted": true, "endpoint": "https://api.anthropic.com",
        "lifecycle": "Disabled", "enabled": false, "credentialRevision": "1"}),
    )
}

#[test]
fn retired_claude_stays_visible_without_connection_actions() {
    let mut h = panel(vec![retired_claude()], None);
    h.get_by_label("Retired");
    show_details(&mut h, "Claude");
    h.get_by_label("This connection and its model records are kept for history.");
    for absent in [
        "Add Claude subscription",
        "Accept and enable",
        "Sign in",
        "Sign in again",
        "Test connection",
        "Refresh models",
        "Edit",
        "Turn on",
        "Remove connection",
        "Sign out",
    ] {
        assert!(!button(&h, absent), "{absent} is shown");
    }
    assert!(
        h.query_all_by_label_contains("Use the Claude Code account above")
            .next()
            .is_some()
    );
    assert!(button(&h, "Add Anthropic API key"));
    assert!(h.state().actions.is_empty());
}

#[test]
fn hosted_accounts_show_status_and_native_repair_in_provider_connections() {
    let mut h = panel(Vec::new(), None);
    for (provider, status, command) in [
        (
            HostedProvider::ClaudeCode,
            "Signed out",
            "claude auth login --claudeai",
        ),
        (
            HostedProvider::Antigravity,
            "Google AI Pro signed in",
            "agy acp --login",
        ),
    ] {
        h.state_mut().panel.hosted_accounts.insert(
            provider,
            HostedProviderAccount {
                status,
                guidance: "Use the provider account you want DevWorks to use.",
                sign_in_command: Some(command.into()),
            },
        );
        h.run();
        h.get_by_label(status);
        h.get_by_role_and_label(
            Role::Button,
            &format!("Sign in or repair {}", provider.name()),
        )
        .click();
        h.run();
        h.get_by_label(command);
        assert!(button(
            &h,
            &format!("Copy {} sign-in command", provider.name())
        ));
        assert!(matches!(
            press_any(&mut h, &format!("Check {} account", provider.name())),
            ConnectionAction::CheckHostedAccount(checked) if provider == checked
        ));
    }
    assert!(h.query_by_label("Prepare project worktree").is_none());
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
#[test]
#[ignore = "checks a cached Google AI subscription and a disposable Claude Code profile"]
fn native_cli_account_status_from_settings_without_a_project() {
    let root = Root::new("cli-account-settings");
    let mut config = config(&root.0);
    config.connection_tick = None;
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    config.antigravity_executable = Some(
        std::env::var_os("DEVWORKS_TEST_ANTIGRAVITY_BINARY")
            .map_or_else(|| home.join(".local/bin/agy"), std::path::PathBuf::from),
    );
    config.claude_code_installation = Some((
        home.join(".local/bin/claude"),
        root.0.join("claude-account"),
    ));
    let engine = Engine::start(config).expect("start a desktop workspace with no projects");
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1000.0);
    open_settings(&mut h, Page::Connections);
    let accounts = &h.state().settings.connections.hosted_accounts;
    let claude = &accounts[&HostedProvider::ClaudeCode];
    assert_eq!(claude.status, "Signed out", "{}", claude.guidance);
    let antigravity = &accounts[&HostedProvider::Antigravity];
    assert!(
        matches!(
            antigravity.status,
            "Google AI Pro signed in" | "Google AI Ultra signed in"
        ),
        "{}: {}",
        antigravity.status,
        antigravity.guidance
    );
    click(&mut h, Role::Button, "Sign in or repair Claude Code");
    assert!(has_text(&h, "auth login --claudeai"));
    click(&mut h, Role::Button, "Sign in or repair Antigravity");
    assert!(has_text(&h, "acp --login"));
}

#[test]
fn connection_removal_confirms_the_discovered_count_and_cancels_without_a_command() {
    let mut reviewed = serde_json::json!({
        "id": "openrouter", "revision": "4", "name": "OpenRouter", "profile": "OpenRouterChat",
        "state": "Enabled", "lifecycle": "Connected", "healthy": false,
        "subscriptionRiskAccepted": false, "endpoint": "https://openrouter.ai/api/v1"
    });
    reviewed["removalPreview"] = serde_json::json!({
        "discoveredModelCount": "11", "protectedModelCount": "0", "bindingDigest": "d".repeat(64)
    });
    let mut h = panel(vec![record(reviewed)], None);
    h.get_by_role_and_label(Role::Button, "Remove connection")
        .click();
    h.run();
    assert!(h.state().actions.is_empty());
    h.get_by_label("11 discovered models are still bound to this connection. Removing this connection will remove those models. Are you sure?");
    h.get_by_role_and_label(Role::Button, "Cancel").click();
    h.run();
    assert!(h.state().actions.is_empty());
    assert!(!button(&h, "Remove connection and models"));

    h.get_by_role_and_label(Role::Button, "Remove connection")
        .click();
    h.run();
    let sent = press(&mut h, "Remove connection and models");
    assert_eq!(sent["kind"], "RemoveConnectionWithDiscoveredModels");
    assert_eq!(sent["connectionId"], "openrouter");
    assert_eq!(sent["expectedRevision"], "4");
    assert_eq!(sent["bindingDigest"], "d".repeat(64));
}

#[test]
fn the_session_only_fallback_follows_the_secret_store_state_not_a_message() {
    let locked = SecretStoreStatus {
        name: "macOS Keychain".into(),
        session_only: false,
        unavailable: Some("the keychain is locked".into()),
    };
    // No message mentions the store (a background refresh hit it): the fallback is offered.
    let mut h = panel(Vec::new(), Some(locked));
    assert!(
        h.query_all_by_label_contains("the keychain is locked")
            .next()
            .is_some()
    );
    h.get_by_role_and_label(Role::Button, SESSION_ONLY_LABEL)
        .click();
    h.run();
    assert!(matches!(
        h.state().actions.as_slice(),
        [ConnectionAction::UseSessionOnly]
    ));
    // A message that merely mentions the store offers nothing while the store is available.
    let available = SecretStoreStatus {
        name: "macOS Keychain".into(),
        session_only: false,
        unavailable: None,
    };
    let mut h = panel(Vec::new(), Some(available));
    h.state_mut().panel.message = Some((
        devworks_desktop::widgets::Tone::Bad,
        "Adding the connection: the secret store refused the key".into(),
    ));
    h.run();
    assert!(!button(&h, SESSION_ONLY_LABEL));
    // Once session-only, it is not offered again.
    let session = SecretStoreStatus {
        name: "memory".into(),
        session_only: true,
        unavailable: Some("the keychain is locked".into()),
    };
    let h = panel(Vec::new(), Some(session));
    assert!(!button(&h, SESSION_ONLY_LABEL));
}

fn type_in(h: &mut egui_kittest::Harness<'_, Panel>, role: Role, label: &str, text: &str) {
    h.get_by_role_and_label(role, label).focus();
    h.run();
    h.get_by_role_and_label(role, label).type_text(text);
    h.run();
}

/// Opens the editor and fills the OpenRouter constraint fields.
fn edit_constraints(h: &mut egui_kittest::Harness<'_, Panel>, provider: &str) {
    show_details(h, "OpenRouter");
    h.get_by_role_and_label(Role::Button, "Edit").click();
    h.run();
    type_in(
        h,
        Role::TextInput,
        "OpenRouter allowed models",
        "anthropic/*, openai/gpt-5*",
    );
    type_in(
        h,
        Role::TextInput,
        "OpenRouter excluded models",
        "anthropic/claude-haiku*",
    );
    type_in(
        h,
        Role::MultilineTextInput,
        "OpenRouter provider routing",
        provider,
    );
}

#[test]
fn settings_edits_open_router_constraints_and_turns_a_connection_off() {
    let mut r = record(
        serde_json::json!({"id": "or", "revision": "2", "name": "OpenRouter",
        "profile": "OpenRouterChat", "state": "Enabled", "credentialRef": "h-or",
        "subscriptionRiskAccepted": false, "endpoint": "https://openrouter.ai/api/v1",
        "lifecycle": "Connected", "credentialRevision": "1"}),
    );
    r.enabled = Some(true);
    let mut h = panel(vec![r.clone()], None);
    show_details(&mut h, "OpenRouter");
    let off = press(&mut h, "Turn off");
    assert_eq!(off["kind"], "Connection");
    assert_eq!(off["enabled"], false);
    assert_eq!(off["endpoint"], "https://openrouter.ai/api/v1");

    // An invalid provider object is refused in place, never sent.
    let mut h = panel(vec![r.clone()], None);
    edit_constraints(&mut h, r#"{"sort": "cheapest"}"#);
    h.state_mut().actions.clear();
    h.get_by_role_and_label(Role::Button, "Save connection")
        .click();
    h.run();
    assert!(h.state().actions.is_empty());
    assert!(
        h.query_all_by_label_contains("The provider routing is not valid")
            .next()
            .is_some()
    );
    // A valid one is sent with the lists, as the wire members.
    let mut h = panel(vec![r.clone()], None);
    edit_constraints(
        &mut h,
        r#"{"order": ["anthropic"], "allowFallbacks": false}"#,
    );
    let saved = press(&mut h, "Save connection");
    assert_eq!(
        saved["openRouter"],
        serde_json::json!({"allowedModels": ["anthropic/*", "openai/gpt-5*"],
            "excludedModels": ["anthropic/claude-haiku*"],
            "provider": {"order": ["anthropic"], "allowFallbacks": false}})
    );

    // A turned-off connection says so and offers to turn it on.
    r.enabled = Some(false);
    let mut h = panel(vec![r], None);
    assert!(h.query_by_label("Turned off").is_some());
    show_details(&mut h, "OpenRouter");
    assert!(
        h.query_all_by_label_contains("Turned off: not used for routing")
            .next()
            .is_some()
    );
    assert!(button(&h, "Turn on"));
}

/// Opens a combo box by its accessible label and picks an option.
fn choose(h: &mut egui_kittest::Harness<'_, Panel>, combo: &str, option: &str) {
    h.get_by_role_and_label(Role::ComboBox, combo).click();
    h.run();
    h.get_by_role_and_label(Role::Button, option).click();
    h.run();
}

fn add_kind(h: &mut egui_kittest::Harness<'_, Panel>, kind: &str) {
    h.get_by_role_and_label(Role::Button, &format!("Add {kind}"))
        .click();
    h.run();
}

#[test]
fn a_key_hidden_by_another_kind_is_never_sent_to_the_secret_store() {
    let mut h = panel(Vec::new(), None);
    add_kind(&mut h, "OpenRouter");
    type_in(
        &mut h,
        Role::TextInput,
        NEW_KEY_LABEL,
        "sk-typed-then-hidden",
    );
    // A subscription takes no key: the field is hidden and its text discarded.
    add_kind(&mut h, "Codex subscription");
    assert!(
        h.query_by_role_and_label(Role::TextInput, NEW_KEY_LABEL)
            .is_none()
    );
    type_in(&mut h, Role::TextInput, NEW_NAME_LABEL, "Codex");
    match press_any(&mut h, ADD_LABEL) {
        ConnectionAction::Configure { action, key, .. } => {
            let action = serde_json::to_value(action).unwrap();
            assert_eq!(action["profile"], "CodexSubscriptionResponses");
            assert!(key.is_none(), "the hidden key is never staged");
        }
        other => panic!("{other:?}"),
    }
    // A key hidden by a kind change and shown again by switching back is gone: it was
    // discarded when it was hidden, not kept for a later submission.
    let mut h = panel(Vec::new(), None);
    add_kind(&mut h, "OpenRouter");
    type_in(
        &mut h,
        Role::TextInput,
        NEW_KEY_LABEL,
        "sk-hidden-then-shown",
    );
    add_kind(&mut h, "Codex subscription");
    add_kind(&mut h, "OpenRouter");
    type_in(&mut h, Role::TextInput, NEW_NAME_LABEL, "x");
    match press_any(&mut h, ADD_LABEL) {
        ConnectionAction::Configure { key, .. } => assert!(key.is_none()),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_model_binding_hidden_by_another_profile_is_not_sent() {
    let lm = record(
        serde_json::json!({"id": "lmstudio", "revision": "1", "name": "LM Studio",
        "profile": "CompatibleChat", "state": "Enabled", "subscriptionRiskAccepted": false,
        "endpoint": "http://localhost:1234/v1", "lifecycle": "Connected"}),
    );
    let mut h = panel_of(ConnectionsView::Models, vec![lm], None);
    h.get_by_label("Add a model by hand").click();
    h.run();
    choose(&mut h, "New model profile", "OpenAI-compatible endpoint");
    choose(&mut h, "New model connection", "LM Studio");
    // Another profile: the LM Studio binding is not offered for it, so it is not sent.
    choose(&mut h, "New model profile", "OpenRouter");
    type_in(&mut h, Role::TextInput, "New model ID", "m1");
    type_in(&mut h, Role::TextInput, "New model name", "M1");
    type_in(
        &mut h,
        Role::TextInput,
        "New model upstream ID",
        "vendor/m1",
    );
    match press_any(&mut h, "Add model") {
        ConnectionAction::Configure { action, .. } => {
            let action = serde_json::to_value(action).unwrap();
            assert_eq!(action["model"]["endpointProfile"], "OpenRouterChat");
            assert!(action["model"].get("connectionId").is_none(), "{action}");
        }
        other => panic!("{other:?}"),
    }
}

fn press_any(h: &mut egui_kittest::Harness<'_, Panel>, label: &str) -> ConnectionAction {
    h.state_mut().actions.clear();
    h.get_by_role_and_label(Role::Button, label).click();
    h.run();
    let mut actions = std::mem::take(&mut h.state_mut().actions);
    assert_eq!(actions.len(), 1, "{actions:?}");
    actions.remove(0)
}

#[test]
fn an_editor_key_hidden_by_a_profile_change_is_not_sent() {
    let api = record(
        serde_json::json!({"id": "c1", "revision": "1", "name": "Mine",
        "profile": "AnthropicMessages", "state": "Enabled", "subscriptionRiskAccepted": false,
        "endpoint": "https://api.anthropic.com", "lifecycle": "Connected"}),
    );
    let mut h = panel(vec![api], None);
    show_details(&mut h, "Mine");
    h.get_by_role_and_label(Role::Button, "Edit").click();
    h.run();
    type_in(&mut h, Role::TextInput, "Mine key", "sk-ant-typed");
    // Another window made it a subscription: the key field is hidden while the editor is open.
    let sub = record(
        serde_json::json!({"id": "c1", "revision": "2", "name": "Mine",
        "profile": "CodexSubscriptionResponses", "state": "Partial",
        "subscriptionRiskAccepted": false, "endpoint": "https://chatgpt.com/backend-api/codex",
        "lifecycle": "Disconnected"}),
    );
    h.state_mut().panel.loaded(vec![sub]);
    h.run();
    assert!(
        h.query_by_role_and_label(Role::TextInput, "Mine key")
            .is_none()
    );
    assert!(
        h.get_by_role_and_label(Role::Button, "Save connection")
            .accesskit_node()
            .is_disabled(),
        "a concurrent profile edit requires an explicit revision review"
    );
    h.get_by_role_and_label(Role::Button, "Review and use current connection revision")
        .click();
    h.run();
    match press_any(&mut h, "Save connection") {
        ConnectionAction::ConfigureEdit { key, .. } => assert!(key.is_none(), "never staged"),
        other => panic!("{other:?}"),
    }
}

fn prepare_recovery_connection(h: &mut egui_kittest::Harness<'_, devworks_desktop::shell::Shell>) {
    open_settings(h, Page::Connections);
    click(h, Role::Button, "Add OpenRouter");
    type_into(h, NEW_NAME_LABEL, "Recoverable provider");
    type_into(h, NEW_KEY_LABEL, "sk-recovery-private");
}

fn assert_provider_recovery(
    root: &Root,
    backend: Arc<dyn devworks_desktop::backend::Backend>,
    expected: &[u8],
) {
    let again = LoseAcks::over(backend.clone(), "router.configure", 0);
    let mut h = harness(
        shell_with(Ok(again.clone()), root, Script::default(), None),
        1440.0,
        1000.0,
    );
    assert!(h.state().settings.connections.sequence >= 1);
    settle(&mut h);
    assert_eq!(h.state().unconfirmed_count(), 0);
    assert!(h.state().settings.connections.busy.is_empty());
    assert_eq!(
        again.frames.lock().unwrap().as_slice(),
        &[expected.to_vec()]
    );
    let records = ops::connection_records(backend.query(
        "router.connections",
        &ops::router_connections(&*backend, None),
    ))
    .unwrap()
    .0;
    assert_eq!(records.len(), 1, "exactly one logical connection");
    assert_eq!(records[0].name.0.as_str(), "Recoverable provider");
}

#[test]
fn provider_unknown_outcomes_retain_the_exact_command_across_relaunch() {
    // Cover both a committed command with lost acknowledgments and a lost request that
    // reaches the service for the first time only after restoration.
    for lost_request in [false, true] {
        let root = Root::new("provider-unknown");
        let engine = start(&root);
        let real = engine.backend();
        let lossy = if lost_request {
            LoseAcks::losing_requests(real.clone(), "router.configure", 4)
        } else {
            LoseAcks::over(real.clone(), "router.configure", 4)
        };
        let mut h = harness(
            shell_with(Ok(lossy.clone()), &root, Script::default(), None),
            1440.0,
            1000.0,
        );
        settle(&mut h);
        prepare_recovery_connection(&mut h);
        click(&mut h, Role::Button, ADD_LABEL);
        assert_eq!(h.state().unconfirmed_count(), 1);
        assert_eq!(h.state().settings.connections.busy.len(), 1);
        let frames = lossy.frames.lock().unwrap().clone();
        assert_eq!(frames.len(), 4);
        assert!(frames.iter().all(|f| f == &frames[0]));
        assert!(!String::from_utf8_lossy(&frames[0]).contains("sk-recovery-private"));
        h.state_mut().on_exit();
        let saved = devworks_desktop::memory::Memory::load(&root.memory());
        assert_eq!(saved.pending.commands.len(), 1);
        assert_eq!(saved.pending.commands[0].operation, "router.configure");
        assert_eq!(saved.pending.commands[0].frame, frames[0]);
        assert!(
            !String::from_utf8_lossy(&std::fs::read(root.memory()).unwrap())
                .contains("sk-recovery-private")
        );
        drop(h);
        assert_provider_recovery(&root, real, &frames[0]);
    }
}

#[test]
fn a_provider_command_held_during_close_is_confirmed_after_relaunch() {
    let root = Root::new("provider-close");
    let engine = start(&root);
    let real = engine.backend();
    let seen = LoseAcks::over(real.clone(), "router.configure", 0);
    let gate = Gate::holding_replies("router.configure");
    let mut h = harness(
        shell_with(Ok(gate.over(seen.clone())), &root, Script::default(), None),
        1440.0,
        1000.0,
    );
    settle(&mut h);
    prepare_recovery_connection(&mut h);
    gate.close();
    h.get_by_role_and_label(Role::Button, ADD_LABEL).click();
    step_until(&mut h, "provider command admitted", |_| {
        !seen.frames.lock().unwrap().is_empty()
    });
    h.state_mut().request_close();
    step_until(&mut h, "closed with provider command still pending", |s| {
        matches!(s.lifecycle(), devworks_desktop::shell::Lifecycle::Closed)
    });
    let saved = devworks_desktop::memory::Memory::load(&root.memory());
    // Always release the worker, including if a following assertion fails.
    gate.open();
    let frame = seen.frames.lock().unwrap()[0].clone();
    assert_eq!(saved.pending.commands.len(), 1);
    assert_eq!(saved.pending.commands[0].frame, frame);
    assert!(!String::from_utf8_lossy(&frame).contains("sk-recovery-private"));
    drop(h);
    assert_provider_recovery(&root, real, &frame);
}

fn catalog() -> Vec<devworks_core::protocol::records::RouteCatalogModel> {
    serde_json::from_value(serde_json::json!([
        {"id":"retired-version", "displayName":"Retired version", "endpointProfile":"CompatibleChat", "upstreamModelId":"retired-upstream",
         "enabled":true, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":true, "revision":"1",
         "available":false, "availabilityReason":"NotDiscovered", "contextTokens":"8192"},
        {"id":"astra-latest", "displayName":"Astra Latest", "endpointProfile":"CodexSubscriptionResponses", "upstreamModelId":"astra-latest",
         "enabled":false, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":false, "revision":"1",
         "latestFamily":"astra", "resolvesToModelIds":[], "availabilityReason":"NoInventory"},
        {"id":"sol-latest", "displayName":"Sol Latest", "endpointProfile":"CodexSubscriptionResponses", "upstreamModelId":"sol-latest",
         "enabled":false, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":false, "revision":"1",
         "latestFamily":"sol", "resolvesToModelIds":["sol-6"], "available":true},
        {"id":"sol-6", "displayName":"Sol", "endpointProfile":"CompatibleChat", "upstreamModelId":"gpt-6-sol",
         "enabled":true, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":true, "revision":"3",
         "available":true, "contextTokens":"272000"},
        {"id":"local-new", "displayName":"Local new", "endpointProfile":"CompatibleChat", "upstreamModelId":"local-new",
         "enabled":true, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":true, "revision":"1",
         "availabilityReason":"NoInventory"},
        {"id":"opus", "displayName":"Opus", "endpointProfile":"ClaudeSubscriptionMessages", "upstreamModelId":"claude-opus",
         "enabled":true, "tierMemberships":[], "efforts":[], "imageInput":false, "tools":true, "revision":"1",
         "availabilityReason":"NoConnection", "contextTokens":"1000000"}
    ]))
    .unwrap()
}

#[test]
fn models_that_can_be_used_come_first_and_the_others_start_folded() {
    let lm = record(
        serde_json::json!({"id": "lmstudio", "revision": "1", "name": "LM Studio",
        "profile": "CompatibleChat", "state": "Enabled", "subscriptionRiskAccepted": false,
        "endpoint": "http://localhost:1234/v1", "lifecycle": "Connected"}),
    );
    let mut h = panel_of(ConnectionsView::Models, vec![lm], None);
    h.state_mut().panel.catalog_loaded(catalog());
    h.run();
    let top =
        |h: &egui_kittest::Harness<'_, Panel>, label: &str| h.get_by_label(label).rect().top();
    assert!(top(&h, "Latest versions") < top(&h, "Sol Latest"));
    assert!(top(&h, "Current: Sol") < top(&h, "From LM Studio"));
    assert!(top(&h, "From LM Studio") < top(&h, "Sol"));
    assert!(
        h.query_by_label("gpt-6-sol · 272,000 tokens of context")
            .is_some()
    );
    // Not confirmed by its provider yet, but its connection can still serve it.
    assert!(top(&h, "Local new") < top(&h, "Not available yet · 3"));
    for folded in ["Opus", "Astra Latest", "Retired version"] {
        assert!(h.query_by_label(folded).is_none(), "{folded}");
    }

    h.get_by_label("Not available yet · 3").click();
    h.run();
    for unfolded in ["Opus", "Astra Latest", "Retired version"] {
        assert!(h.query_by_label(unfolded).is_some(), "{unfolded}");
    }
    assert!(
        h.query_by_label("no current version · waiting for complete provider inventory")
            .is_some()
    );
    for reason in [
        "claude-opus · 1,000,000 tokens of context · direct Claude subscription retired",
        "retired-upstream · 8,192 tokens of context · not offered by its connection",
    ] {
        assert!(h.query_by_label(reason).is_some(), "{reason}");
    }
    // An alias has nothing to edit; an unavailable version keeps its own controls.
    assert!(
        h.query_by_role_and_label(Role::Button, "Details of Astra Latest")
            .is_none()
    );
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Astra Latest enabled")
            .is_none()
    );
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Opus enabled")
            .is_none()
    );
    show_details(&mut h, "Retired version");
    assert!(
        h.query_by_label("Upstream model: retired-upstream")
            .is_some()
    );
    assert!(
        h.query_by_role_and_label(Role::TextInput, "Retired version context tokens")
            .is_some()
    );
}

#[test]
fn models_of_a_connection_the_router_does_not_use_are_not_available() {
    let lm = |change: serde_json::Value| {
        let mut v = serde_json::json!({"id": "lmstudio", "revision": "1", "name": "LM Studio",
            "profile": "CompatibleChat", "state": "Enabled", "subscriptionRiskAccepted": false,
            "endpoint": "http://localhost:1234/v1", "lifecycle": "Connected", "enabled": true});
        v.as_object_mut()
            .unwrap()
            .extend(change.as_object().unwrap().clone());
        record(v)
    };
    for (change, usable) in [
        (serde_json::json!({}), true),
        (serde_json::json!({"lifecycle": "Refreshing"}), true),
        (serde_json::json!({"lifecycle": "Unavailable"}), true),
        (serde_json::json!({"enabled": false}), false),
        (serde_json::json!({"lifecycle": "Disabled"}), false),
        (serde_json::json!({"lifecycle": "Disconnected"}), false),
        (
            serde_json::json!({"lifecycle": "ReauthenticationRequired"}),
            false,
        ),
    ] {
        let mut h = panel_of(ConnectionsView::Models, vec![lm(change.clone())], None);
        h.state_mut().panel.catalog_loaded(catalog());
        h.run();
        assert_eq!(
            h.query_by_label("From LM Studio").is_some(),
            usable,
            "{change}"
        );
        h.get_by_label_contains("Not available yet").click();
        h.run();
        let why =
            "gpt-6-sol · 272,000 tokens of context · its connection is turned off or signed out";
        assert_eq!(h.query_by_label(why).is_none(), usable, "{change}");
    }
    // Until the connections are read, nothing says a model cannot be used.
    let mut h = panel_of(ConnectionsView::Models, Vec::new(), None);
    h.state_mut().panel.connections.loaded = false;
    h.state_mut().panel.catalog_loaded(catalog());
    h.run();
    assert!(h.query_by_label("From your connections").is_some());
    assert!(h.query_by_label("Sol").is_some());
}

#[test]
fn an_outcome_stays_in_view_and_a_command_does_not_take_the_focus() {
    let mut h = panel_of(ConnectionsView::Models, Vec::new(), None);
    h.state_mut().panel.catalog_loaded(catalog());
    h.set_size(eframe::egui::vec2(700.0, 320.0)).run();
    h.get_by_label("Add a model by hand").scroll_to_me();
    h.run();
    h.get_by_label("Add a model by hand").click();
    h.run();
    h.get_by_role_and_label(Role::Button, "Add model")
        .scroll_to_me();
    h.run();
    h.get_by_role_and_label(Role::Button, "Add model").click();
    h.run();
    let message = h.get_by_label_contains("is not valid.").rect();
    assert!(
        message.top() >= 0.0 && message.bottom() < 320.0,
        "{message:?}"
    );

    let field = "New model name";
    h.get_by_role_and_label(Role::TextInput, field).focus();
    h.run();
    for busy in [vec![(1, "Testing the connection".to_owned())], Vec::new()] {
        h.state_mut().panel.busy = busy;
        h.run();
        assert!(
            h.get_by_role_and_label(Role::TextInput, field)
                .accesskit_node()
                .is_focused()
        );
    }
}

#[test]
fn an_edited_model_says_so_and_fits_a_narrow_page() {
    let mut h = panel_of(ConnectionsView::Models, Vec::new(), None);
    h.state_mut().panel.catalog_loaded(catalog());
    h.run();
    h.get_by_label_contains("Not available yet").click();
    h.run();
    let unsaved = |h: &egui_kittest::Harness<'_, Panel>| h.query_by_label("Unsaved").is_some();
    assert!(!unsaved(&h));
    h.get_by_role_and_label(Role::CheckBox, "Retired version enabled")
        .click();
    h.run();
    assert!(unsaved(&h));
    h.get_by_role_and_label(Role::Button, "Details of Retired version")
        .click();
    h.run();
    h.get_by_role_and_label(Role::Button, "Discard changes to Retired version")
        .click();
    h.run();
    assert!(!unsaved(&h));
    assert!(h.state_mut().panel.model_changes().0.is_empty());

    h.get_by_role_and_label(Role::CheckBox, "Retired version enabled")
        .click();
    h.run();
    // The settings pane can be this narrow after navigation and text scaling.
    let size = eframe::egui::vec2(380.0, 380.0);
    h.set_size(size).run();
    h.get_by_role_and_label(Role::CheckBox, "Retired version enabled")
        .scroll_to_me();
    h.run();
    let screen = eframe::egui::Rect::from_min_size(eframe::egui::Pos2::ZERO, size);
    for (role, label) in [
        (Role::CheckBox, "Retired version enabled"),
        (Role::Button, "Details of Retired version"),
    ] {
        let rect = h.get_by_role_and_label(role, label).rect();
        assert!(screen.contains_rect(rect), "{label} at {rect:?}");
    }
    let (changes, _) = h.state_mut().panel.model_changes();
    let [(id, name, action)] = changes.as_slice() else {
        panic!("one change: {changes:?}");
    };
    assert_eq!(
        (id.as_str(), name.as_str()),
        ("retired-version", "Retired version")
    );
    let saved = serde_json::to_value(action).unwrap();
    assert_eq!(saved["model"]["enabled"], false);
    assert!(
        h.state_mut().panel.model_changes().0.is_empty(),
        "a change is sent once"
    );
}

#[test]
fn a_row_keeps_room_for_its_title_on_a_narrow_page() {
    let chat = record(
        serde_json::json!({"id": "a", "revision": "1", "name": "A connection",
        "profile": "CodexSubscriptionResponses", "state": "Enabled", "subscriptionRiskAccepted": false,
        "credentialRef": "h-a", "endpoint": "https://chatgpt.com/backend-api/codex",
        "lifecycle": "Connected", "discoveredModelCount": "12"}),
    );
    let mut h = panel(vec![chat], None);
    let rect = |h: &egui_kittest::Harness<'_, Panel>, label: &str| h.get_by_label(label).rect();
    let view = "View models of A connection";
    let height = rect(&h, "A connection").height();
    assert!(rect(&h, view).left() > rect(&h, "A connection").right());
    assert!(rect(&h, view).top() < rect(&h, "Codex subscription · 12 models").bottom());

    // The page at the smallest window.
    h.set_size(eframe::egui::vec2(262.0, 400.0)).run();
    assert_eq!(
        rect(&h, "A connection").height(),
        height,
        "the name stays on one line"
    );
    assert!(rect(&h, view).top() >= rect(&h, "Codex subscription · 12 models").bottom());
    for label in [view, "Connected", "Details of A connection"] {
        assert!(rect(&h, label).right() <= 262.0, "{label}");
    }
    // Every width settles in one of the two layouts, also when widening.
    for width in (262..=520).chain((262..=520).rev()) {
        h.set_size(eframe::egui::vec2(width as f32, 400.0)).run();
        assert_eq!(rect(&h, "A connection").height(), height, "at {width}");
    }
    h.set_size(eframe::egui::vec2(1200.0, 400.0)).run();
    assert!(rect(&h, view).top() < rect(&h, "Codex subscription · 12 models").bottom());
}

#[test]
fn a_connection_that_needs_the_user_shows_its_details_by_itself() {
    let fine = record(
        serde_json::json!({"id": "a", "revision": "1", "name": "Fine",
        "profile": "CodexSubscriptionResponses", "state": "Enabled", "subscriptionRiskAccepted": false,
        "credentialRef": "h-a", "endpoint": "https://chatgpt.com/backend-api/codex", "lifecycle": "Connected"}),
    );
    let signed_out = record(
        serde_json::json!({"id": "b", "revision": "1", "name": "Signed out",
        "profile": "CodexSubscriptionResponses", "state": "Partial", "subscriptionRiskAccepted": false,
        "endpoint": "https://chatgpt.com/backend-api/codex", "lifecycle": "Disconnected"}),
    );
    let mut h = panel(vec![fine, signed_out], None);
    assert!(button(&h, "Sign in"));
    assert!(
        !button(&h, "Sign in again"),
        "a working connection stays one row"
    );
    show_details(&mut h, "Signed out");
    assert!(!button(&h, "Sign in"), "the user can fold it");
    // A folded connection whose sign-in runs out later opens again.
    show_details(&mut h, "Fine");
    show_details(&mut h, "Fine");
    assert!(!button(&h, "Sign in again"));
    let mut records = h.state().panel.connections.items.clone();
    let working = records.clone();
    records[0].lifecycle =
        serde_json::from_value(serde_json::json!("ReauthenticationRequired")).ok();
    h.state_mut().panel.loaded(records);
    h.run();
    assert!(button(&h, "Sign in again"));
    h.state_mut().panel.loaded(working);
    h.run();
    show_details(&mut h, "Fine");
    assert!(button(&h, "Sign in again"));
    // An open editor keeps the row open.
    h.get_by_role_and_label(Role::Button, "Edit").click();
    h.run();
    assert!(
        h.get_by_role_and_label(Role::Button, "Details of Fine")
            .accesskit_node()
            .is_disabled()
    );
    assert!(button(&h, "Save connection"));
}

/// Holds a background inventory response so the UI can inspect the last completed snapshot.
#[derive(Default)]
struct BackgroundInventory {
    gate: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
    provider: OpenRouter,
}
impl HttpTransport for BackgroundInventory {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let mut gate = self.gate.lock().unwrap();
        gate.0 = true;
        self.changed.notify_all();
        while !gate.1 {
            gate = self.changed.wait(gate).unwrap();
        }
        drop(gate);
        self.provider.send(request)
    }
}
impl BackgroundInventory {
    fn wait_started(&self) {
        let guard = self.gate.lock().unwrap();
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, std::time::Duration::from_secs(5), |s| !s.0)
            .unwrap();
        assert!(guard.0, "background refresh started");
    }
    fn finish(&self) {
        self.gate.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}
struct FinishInventory(Arc<BackgroundInventory>);
impl Drop for FinishInventory {
    fn drop(&mut self) {
        self.0.finish();
    }
}

#[test]
fn a_completed_background_inventory_updates_settings_and_the_shared_selected_alias() {
    let root = Root::new("connections-background-latest");
    let http = Arc::new(BackgroundInventory::default());
    let _finish = FinishInventory(http.clone());
    let mut c = config(&root.0);
    c.http = Some(http.clone());
    c.connection_tick = Some(std::time::Duration::from_millis(10));
    let engine = Engine::start(c).unwrap();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1000.0);
    settle(&mut h);
    let key = h.state().chat.draft_key();
    h.state_mut().chat.routing.selections.insert(
        key.clone(),
        devworks_desktop::routing::Selection {
            intent: serde_json::from_value(
                serde_json::json!({"kind":"Model","modelId":"sol-latest"}),
            )
            .unwrap(),
            effort: EffortName::Default,
        },
    );
    open_settings(&mut h, Page::Connections);
    click(&mut h, Role::Button, "Add OpenRouter");
    type_into(&mut h, NEW_NAME_LABEL, "OpenRouter");
    type_into(&mut h, NEW_KEY_LABEL, "sk-or-desktop");
    click(&mut h, Role::Button, ADD_LABEL);
    http.wait_started();
    assert_ne!(
        h.state()
            .settings
            .connections
            .catalog
            .items
            .iter()
            .find(|m| m.id.as_str() == "sol-latest")
            .unwrap()
            .available,
        Some(true)
    );
    // This completes without another UI action or configure receipt.
    http.finish();
    step_until(
        &mut h,
        "completed background inventory reaches Settings",
        |s| {
            s.settings
                .connections
                .catalog
                .items
                .iter()
                .any(|m| m.id.as_str() == "sol-latest" && m.available == Some(true))
        },
    );
    settle(&mut h);
    click_nav(&mut h, "Chat");
    assert!(
        matches!(&h.state().chat.routing.selections[&key].intent, RouteIntent::Model { model_id } if model_id.as_str() == "sol-latest")
    );
    assert!(has_text(&h, "Sol Latest"));
    assert!(has_text(&h, "available:"));
}
