//! The save bar of Settings: one Save sends the settings, the edited models, the indexing sources
//! and the incoming MCP listener, each with its own command. What is refused, changed elsewhere,
//! half typed or not confirmed stays, and nothing else does.
mod common;
use common::*;
use devworks_core::protocol::records::RouteCatalogModel;
use devworks_desktop::backend::Backend;
use devworks_desktop::ops;
use devworks_desktop::shell::Shell;
use eframe::egui::accesskit::Role;
use eframe::egui::{Event, Key, Modifiers};
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable},
};
use serde_json::{Value, json};
use std::sync::Arc;

type Ui = Harness<'static, Shell>;

/// The runtime with three models, as a person would add them.
fn runtime(root: &Root) -> devworks_desktop::host::Engine {
    let engine = start(root);
    let backend = engine.backend();
    for (id, name) in [
        ("model-a", "First model"),
        ("model-b", "Second model"),
        ("model-c", "Third model"),
    ] {
        let action = json!({"kind": "Model", "model": {
            "id": id, "displayName": name, "endpointProfile": "AnthropicMessages",
            "upstreamModelId": id, "enabled": true, "tierMemberships": [], "efforts": [],
            "imageInput": false, "tools": true, "revision": "1", "contextTokens": "100000"}});
        let action = serde_json::from_value(action).unwrap();
        let frame = ops::router_configure(&*backend, action);
        assert!(ops::configured(backend.command("router.configure", &frame)).unwrap());
    }
    engine
}

fn open(backend: Arc<dyn Backend>, root: &Root) -> Ui {
    let shell = shell_with(Ok(backend), root, Script::default(), None);
    let mut h = harness(shell, 1440.0, 1400.0);
    settle(&mut h);
    h
}
fn replace(h: &mut Ui, label: &str, text: &str) {
    h.get_by_role_and_label(Role::TextInput, label)
        .scroll_to_me();
    settle(h);
    h.get_by_role_and_label(Role::TextInput, label).focus();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.get_by_role_and_label(Role::TextInput, label)
        .type_text(text);
    settle(h);
}
fn field(h: &Ui, label: &str) -> String {
    let node = h.get_by_role_and_label(Role::TextInput, label);
    node.value().unwrap_or_default()
}
fn save(h: &mut Ui) {
    click(h, Role::Button, "Save changes");
}
fn can_save(h: &Ui) -> bool {
    let save = h.get_by_role_and_label(Role::Button, "Save changes");
    !save.accesskit_node().is_disabled()
}

/// The stored models a person can edit.
fn models(backend: &dyn Backend) -> Vec<RouteCatalogModel> {
    let frame = ops::router_catalog_all(backend, None);
    let (items, next) = ops::route_models(backend.query("router.catalog", &frame)).unwrap();
    assert!(next.is_none());
    let editable = |m: &RouteCatalogModel| m.id.as_str().starts_with("model-");
    items.into_iter().filter(editable).collect()
}
fn model(backend: &dyn Backend, id: &str) -> RouteCatalogModel {
    let mut all = models(backend).into_iter();
    all.find(|m| m.id.as_str() == id).expect("a stored model")
}
fn context(m: &RouteCatalogModel) -> &str {
    m.context_tokens.as_ref().map_or("", |c| &c.0)
}
/// Another window changes a model.
fn configure(backend: &dyn Backend, m: &RouteCatalogModel, change: impl Fn(&mut Value)) {
    let mut fields = serde_json::to_value(m).unwrap();
    let keep = [
        "id",
        "displayName",
        "endpointProfile",
        "upstreamModelId",
        "enabled",
        "tierMemberships",
        "efforts",
        "imageInput",
        "tools",
        "revision",
        "contextTokens",
        "connectionId",
    ];
    fields
        .as_object_mut()
        .unwrap()
        .retain(|k, _| keep.contains(&k.as_str()));
    change(&mut fields);
    let action = json!({"kind": "Model", "model": fields, "expectedRevision": m.revision});
    let action = serde_json::from_value(action).unwrap();
    let frame = ops::router_configure(backend, action);
    assert!(ops::configured(backend.command("router.configure", &frame)).unwrap());
}
fn setting(backend: &dyn Backend, key: &str) -> Value {
    let read = backend.query("settings.read_effective", &ops::settings_read(backend));
    let (_, entries) = ops::settings_entries(read).unwrap();
    let entry = entries.into_iter().find(|e| e.key.0 == key).unwrap();
    entry.value.value.0
}
fn edit_models(h: &mut Ui) {
    open_settings(h, Page::Models);
    let folded = labels(h, Role::DisclosureTriangle);
    let header = folded.iter().find(|l| l.starts_with("Not available yet"));
    let header = header.expect("models without a connection").clone();
    click(h, Role::DisclosureTriangle, &header);
}

#[test]
fn one_save_sends_every_part_and_keeps_only_what_was_refused_or_is_not_valid() {
    let root = Root::new("save-parts");
    let engine = runtime(&root);
    let backend = engine.backend();
    let all = models(&*backend);
    let [saved, moved, typed, ..] = all.as_slice() else {
        panic!("three models");
    };
    let mut h = open(backend.clone(), &root);
    open_settings(&mut h, Page::Delivery);
    click(&mut h, Role::CheckBox, "Auto-merge");
    replace(&mut h, "Review rounds", "4");
    open_settings(&mut h, Page::Repositories);
    click(&mut h, Role::Button, "Edit indexing sources");
    replace(&mut h, "Largest file", "1.5");
    open_settings(&mut h, Page::Mcp);
    click(&mut h, Role::CheckBox, "Local stdio bridge");
    edit_models(&mut h);
    for (m, tokens) in [(saved, "111000"), (moved, "222000"), (typed, "many")] {
        let name = &m.display_name.0;
        click(&mut h, Role::Button, &format!("Details of {name}"));
        replace(&mut h, &format!("{name} context tokens"), tokens);
    }
    assert!(has_text(&h, "7 unsaved changes on"));
    for page in [Page::Repositories, Page::Delivery, Page::Mcp] {
        let name = format!("Go to {}", page.menu_label());
        assert!(
            h.query_by_role_and_label(Role::Link, &name).is_some(),
            "{name}"
        );
    }

    // Another window changes one of the models meanwhile: its context, which is edited here, and
    // whether it is enabled, which is not.
    configure(&*backend, moved, |m| {
        m["contextTokens"] = json!("9000");
        m["enabled"] = json!(!moved.enabled);
    });
    save(&mut h);
    assert_eq!(setting(&*backend, "delivery.autoMerge"), json!(false));
    assert_eq!(setting(&*backend, "delivery.maxReviewFixCycles"), json!(4));
    let sources = backend.index_sources(None).unwrap();
    assert_eq!(sources.max_file_bytes, 1_536);
    assert_eq!(context(&model(&*backend, saved.id.as_str())), "111000");
    assert_eq!(context(&model(&*backend, moved.id.as_str())), "9000");
    let stored = model(&*backend, typed.id.as_str());
    assert_eq!(context(&stored), context(typed));

    // Two parts are left, each with its reason, on the page the bar names.
    assert!(has_text(&h, "2 unsaved changes on"));
    assert!(has_text(&h, "Settings saved.") && has_text(&h, "Indexing sources saved."));
    assert!(has_text(&h, "Incoming connections saved."));
    let name = &moved.display_name.0;
    assert!(has_text(&h, &format!("{name} not saved.")));
    assert!(has_text(&h, "This changed elsewhere while you edited it."));
    assert!(has_text(&h, "many is not a positive token count"));
    let tokens = format!("{name} context tokens");
    assert_eq!(field(&h, &tokens), "222000", "the edit is kept");

    // Saving again changes only the field edited here, at the current revision.
    save(&mut h);
    let now = model(&*backend, moved.id.as_str());
    assert_eq!(context(&now), "222000");
    assert_eq!(
        now.enabled, !moved.enabled,
        "the other window's change stays"
    );
    assert!(has_text(&h, "1 unsaved change on"));
    let tokens = format!("{} context tokens", typed.display_name.0);
    replace(&mut h, &tokens, "333000");
    save(&mut h);
    assert!(!has_text(&h, "unsaved change"));
    assert_eq!(context(&model(&*backend, typed.id.as_str())), "333000");
}

#[test]
fn the_sources_and_the_listener_say_what_changed_elsewhere_before_they_save() {
    let root = Root::new("save-conflicts");
    let engine = start(&root);
    let backend = engine.backend();
    let mut h = open(backend.clone(), &root);
    let mut other = open(backend.clone(), &Root::new("save-conflicts-other"));
    for h in [&mut h, &mut other] {
        open_settings(h, Page::Repositories);
        click(h, Role::Button, "Edit indexing sources");
        open_settings(h, Page::Mcp);
    }
    // The other window saves first: another field of the sources, another switch.
    open_settings(&mut other, Page::Repositories);
    replace(&mut other, "Largest file", "2");
    replace(&mut other, "Structural languages", "rust");
    open_settings(&mut other, Page::Mcp);
    click(&mut other, Role::CheckBox, "Local stdio bridge");
    save(&mut other);
    assert!(!has_text(&other, "unsaved change"));

    click(&mut h, Role::CheckBox, "Loopback HTTP");
    replace(&mut h, "HTTP port", "4545");
    open_settings(&mut h, Page::Repositories);
    replace(&mut h, "Largest file", "3");
    save(&mut h);
    assert!(has_text(&h, "This changed elsewhere while you edited it."));
    assert!(has_text(&h, "2 unsaved changes on"));
    assert_eq!(field(&h, "Largest file"), "3", "the edit is kept");
    assert_eq!(
        field(&h, "Structural languages"),
        "rust",
        "what was not edited follows the store"
    );
    assert_eq!(backend.index_sources(None).unwrap().max_file_bytes, 2_048);
    save(&mut h);
    assert!(!has_text(&h, "unsaved change"));
    let sources = backend.index_sources(None).unwrap();
    assert_eq!(sources.max_file_bytes, 3_072);
    assert_eq!(sources.structural_languages, ["rust"]);
    open_settings(&mut h, Page::Mcp);
    for name in ["Local stdio bridge", "Loopback HTTP"] {
        assert!(
            is_on(&h.get_by_role_and_label(Role::CheckBox, name)),
            "{name}"
        );
    }
    assert_eq!(field(&h, "HTTP port"), "4545");
}

#[test]
fn a_port_that_is_not_one_is_marked_and_discard_all_clears_every_page() {
    let root = Root::new("save-discard");
    let engine = start(&root);
    let backend = engine.backend();
    let mut h = open(backend.clone(), &root);
    open_settings(&mut h, Page::Mcp);
    click(&mut h, Role::CheckBox, "Loopback HTTP");
    replace(&mut h, "HTTP port", "0");
    open_settings(&mut h, Page::Delivery);
    click(&mut h, Role::CheckBox, "Auto-merge");
    save(&mut h);
    assert_eq!(setting(&*backend, "delivery.autoMerge"), json!(false));
    open_settings(&mut h, Page::Mcp);
    assert!(has_text(&h, "Enter an HTTP port from 1 to 65535."));
    assert!(has_text(&h, "1 unsaved change on"));
    open_settings(&mut h, Page::Repositories);
    click(&mut h, Role::Button, "Edit indexing sources");
    replace(&mut h, "Exclusions", "nothing");
    click(&mut h, Role::Button, "Discard all");
    assert!(!has_text(&h, "unsaved change"));
    assert!(field(&h, "Exclusions").contains("**/node_modules/**"));
    open_settings(&mut h, Page::Mcp);
    let http = h.get_by_role_and_label(Role::CheckBox, "Loopback HTTP");
    assert!(!is_on(&http));
}

#[test]
fn unsaved_edits_and_an_unknown_outcome_are_there_again_after_a_restart() {
    let root = Root::new("save-restart");
    let engine = runtime(&root);
    let real = engine.backend();
    let first = models(&*real).remove(0);
    let name = first.display_name.0.clone();
    let tokens = format!("{name} context tokens");
    // More losses than automatic resubmissions: the model's change is saved, but not answered.
    let lossy = LoseAcks::over(real.clone(), "router.configure", 4);
    let mut h = open(lossy.clone(), &root);
    edit_models(&mut h);
    click(&mut h, Role::Button, &format!("Details of {name}"));
    replace(&mut h, &tokens, "123000");
    save(&mut h);
    assert!(has_text(&h, "Not yet confirmed whether this was saved."));
    assert!(!can_save(&h), "it is not sent a second time");
    // Other parts still save, and it alone cannot be discarded.
    open_settings(&mut h, Page::Delivery);
    click(&mut h, Role::CheckBox, "Auto-merge");
    save(&mut h);
    assert_eq!(setting(&*real, "delivery.autoMerge"), json!(false));
    open_settings(&mut h, Page::Repositories);
    click(&mut h, Role::Button, "Edit indexing sources");
    replace(&mut h, "Largest file", "7");
    open_settings(&mut h, Page::Mcp);
    click(&mut h, Role::CheckBox, "Local stdio bridge");
    assert!(has_text(&h, "3 unsaved changes on"));
    h.state_mut().on_exit();
    drop(h);

    let remembered = std::fs::read_to_string(root.memory()).unwrap();
    assert!(remembered.contains("123000"));
    // The next launch loses it again: the edits are back, and the model still waits.
    let again = LoseAcks::over(real.clone(), "router.configure", 4);
    let mut h = open(again.clone(), &root);
    click_nav(&mut h, "Settings");
    assert!(has_text(&h, "3 unsaved changes on"));
    click(&mut h, Role::Button, "Discard all");
    assert!(has_text(&h, "1 unsaved change on"));
    edit_models(&mut h);
    click(&mut h, Role::Button, &format!("Details of {name}"));
    assert_eq!(field(&h, &tokens), "123000");
    assert!(has_text(&h, "Not confirmed"));
    click(&mut h, Role::Button, "Confirm outcomes");
    assert!(!has_text(&h, "unsaved change"));
    assert_eq!(context(&model(&*real, first.id.as_str())), "123000");
    let mut keys = lossy.request_keys();
    keys.extend(again.request_keys());
    assert!(
        keys.iter().all(|k| *k == keys[0]),
        "the same command every time: {keys:?}"
    );
}

#[test]
fn typing_in_a_model_keeps_the_keyboard_when_the_bar_appears() {
    let root = Root::new("save-typing");
    let engine = runtime(&root);
    let backend = engine.backend();
    let first = models(&*backend).remove(0);
    let name = &first.display_name.0;
    let mut h = open(backend.clone(), &root);
    edit_models(&mut h);
    click(&mut h, Role::Button, &format!("Details of {name}"));
    let tokens = format!("{name} context tokens");
    h.get_by_role_and_label(Role::TextInput, &tokens).focus();
    h.step();
    h.key_press(Key::End);
    for c in ["1", "2", "3"] {
        h.step();
        h.event(Event::Text(c.into()));
        h.run_steps(3);
    }
    assert_eq!(field(&h, &tokens), format!("{}123", context(&first)));
    assert!(has_text(&h, "1 unsaved change on"));
}

#[test]
fn settings_whose_save_is_not_confirmed_are_not_discarded() {
    let root = Root::new("save-open-settings");
    let engine = start(&root);
    let real = engine.backend();
    let lossy = LoseAcks::losing_requests(real.clone(), "settings.save_revision", 4);
    let mut h = open(lossy, &root);
    open_settings(&mut h, Page::Delivery);
    click(&mut h, Role::CheckBox, "Auto-merge");
    save(&mut h);
    let open_outcome = "Not yet confirmed whether the settings were saved";
    assert!(has_text(&h, open_outcome));
    // Another page has an edit to drop: the open save stays, with what it says.
    open_settings(&mut h, Page::Mcp);
    assert!(has_text(&h, open_outcome));
    click(&mut h, Role::CheckBox, "Local stdio bridge");
    assert!(has_text(&h, "2 unsaved changes on"));
    click(&mut h, Role::Button, "Discard all");
    assert!(has_text(&h, "1 unsaved change on") && has_text(&h, open_outcome));
    assert_eq!(setting(&*real, "delivery.autoMerge"), json!(true));
    click(&mut h, Role::Button, "Confirm outcomes");
    assert!(!has_text(&h, "unsaved change"));
    assert_eq!(setting(&*real, "delivery.autoMerge"), json!(false));
}

#[test]
fn an_unconfirmed_model_does_not_keep_the_others_from_following_the_store() {
    let root = Root::new("save-open-model");
    let engine = runtime(&root);
    let real = engine.backend();
    let all = models(&*real);
    let [first, second, ..] = all.as_slice() else {
        panic!("two models");
    };
    let lossy = LoseAcks::over(real.clone(), "router.configure", 4);
    let mut h = open(lossy, &root);
    edit_models(&mut h);
    let tokens = |m: &RouteCatalogModel| format!("{} context tokens", m.display_name.0);
    for m in [first, second] {
        let name = format!("Details of {}", m.display_name.0);
        click(&mut h, Role::Button, &name);
    }
    replace(&mut h, &tokens(first), "111000");
    save(&mut h);
    assert!(has_text(&h, "Not confirmed"));
    replace(&mut h, &tokens(second), "222000");
    // Saved from a page that does not read the models again by itself.
    open_settings(&mut h, Page::General);
    configure(&*real, second, |m| m["contextTokens"] = json!("9000"));
    save(&mut h);
    if context(&model(&*real, second.id.as_str())) == "9000" {
        save(&mut h);
    }
    assert_eq!(context(&model(&*real, second.id.as_str())), "222000");
    assert!(has_text(&h, "1 unsaved change on"));
}
