//! Search in Settings covers every page: settings, connections, models, the MCP servers of the
//! workspace and the current project, and the panels.
mod common;
use common::*;
use devworks_core::operations::{OperationInput, mcp};
use devworks_desktop::backend::Backend;
use devworks_desktop::ops;
use devworks_desktop::shell::Shell;
use eframe::egui::accesskit::Role;
use eframe::egui::{Key, Modifiers};
use egui_kittest::{Harness, kittest::Queryable};
use serde_json::{Value, json};

type Ui = Harness<'static, Shell>;

fn search(h: &mut Ui, text: &str) {
    let field = "Search settings";
    h.get_by_role_and_label(Role::TextInput, field).focus();
    h.step();
    h.key_press_modifiers(Modifiers::COMMAND, Key::A);
    h.key_press(Key::Backspace);
    h.step();
    if !text.is_empty() {
        h.get_by_role_and_label(Role::TextInput, field)
            .type_text(text);
    }
    settle(h);
}
fn has_button(h: &Ui, name: &str) -> bool {
    h.query_by_role_and_label(Role::Button, name).is_some()
}
fn configure(backend: &dyn Backend, action: Value) {
    let action = serde_json::from_value(action).unwrap();
    let frame = ops::router_configure(backend, action);
    assert!(ops::configured(backend.command("router.configure", &frame)).unwrap());
}
fn add_server(backend: &dyn Backend, scope: Value, name: &str) {
    let input = json!({"scope": scope, "name": name,
        "transport": {"kind": "Http", "endpoint": "https://mcp.example.test/mcp"}});
    let input: mcp::ConfigureInput = serde_json::from_value(input).unwrap();
    let input = OperationInput::Mcp(mcp::Input::Configure(input));
    let frame = ops::mcp_command(backend, input);
    ops::mcp_command_status(backend.command("mcp.configure", &frame)).unwrap();
}

/// A connection, a model, a server of the workspace and one of the selected project.
fn seeded(root: &Root) -> (devworks_desktop::host::Engine, String) {
    let engine = start(root);
    let backend = engine.backend();
    configure(
        &*backend,
        json!({"kind": "Connection", "name": "Lantern endpoint", "profile": "CompatibleChat",
            "endpoint": "http://localhost:11434/v1", "enabled": true, "localFree": true}),
    );
    configure(
        &*backend,
        json!({"kind": "Model", "model": {
            "id": "lantern-large", "displayName": "Lantern large",
            "endpointProfile": "AnthropicMessages", "upstreamModelId": "lantern-l",
            "enabled": true, "tierMemberships": [], "efforts": [], "imageInput": false,
            "tools": true, "revision": "1", "contextTokens": "100000"}}),
    );
    let made = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(&*backend, "Harbor", "", &[]),
    ))
    .unwrap();
    let project = made.id.0.as_str().to_owned();
    add_server(&*backend, json!({"kind": "Workspace"}), "Lantern notes");
    let scope = json!({"kind": "Project", "projectId": project});
    add_server(&*backend, scope, "Lantern charts");
    (engine, project)
}

#[test]
fn a_search_finds_every_kind_of_thing_and_shows_it_on_its_page() {
    let root = Root::new("search-kinds");
    let (engine, project) = seeded(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1200.0);
    settle(&mut h);
    open_settings(&mut h, Page::Delivery);
    // Without a current project, only the workspace's servers are looked through.
    search(&mut h, "lantern");
    let (connection, model, notes, charts) = (
        "Show Lantern endpoint in Provider connections settings",
        "Show Lantern large in Models settings",
        "Show Lantern notes in MCP & add-ons settings",
        "Show Lantern charts in MCP & add-ons settings",
    );
    for name in [connection, model, notes] {
        assert!(has_button(&h, name), "{name}");
    }
    assert!(!has_button(&h, charts));
    h.state_mut().select_project(Some(project.clone()));
    settle(&mut h);
    assert!(has_button(&h, charts), "the current project's servers");
    assert!(has_text(&h, "MCP server · Harbor"));
    // The menu lists the pages with a match, and how many there are.
    assert!(has_button(&h, "MCP & add-ons settings, 2 found"));
    assert!(has_button(&h, "Models settings, 1 found"));
    assert!(!has_button(&h, "Knowledge settings, 0 found"));

    // A server of the project opens in that project, with its details.
    click(&mut h, Role::Button, charts);
    assert_eq!(h.state().settings.page, Page::Mcp);
    assert_eq!(h.state().settings.query, "");
    let shown = h.state().settings.mcp.project.as_ref();
    assert_eq!(shown.map(|p| p.0.as_str()), Some(project.as_str()));
    assert!(has_text(&h, "Catalog revision"));
    // A model opens although its group is folded.
    search(&mut h, "lantern-l");
    click(&mut h, Role::Button, model);
    assert_eq!(h.state().settings.page, Page::Models);
    assert!(
        h.query_by_role_and_label(Role::TextInput, "Lantern large context tokens")
            .is_some()
    );
    // So do a panel and the instructions of a role.
    search(&mut h, "vector embedding space");
    let name = "Show Add an embedding space in Embeddings & decisions settings";
    click(&mut h, Role::Button, name);
    assert_eq!(h.state().settings.page, Page::Embeddings);
    search(&mut h, "dreaming instructions");
    click(
        &mut h,
        Role::Button,
        "Show Dreaming agent role in Roles & skills settings",
    );
    assert_eq!(h.state().settings.page, Page::Roles);
}

#[test]
fn a_setting_is_changed_in_its_result_and_clearing_returns_to_the_page() {
    let root = Root::new("search-edit");
    let (engine, _) = seeded(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1200.0);
    settle(&mut h);
    open_settings(&mut h, Page::Delivery);
    // By what the row says, by the name the catalog has, and by its key.
    for words in ["keep awake", "KEEP the computer awake", "power.keepAwake"] {
        search(&mut h, words);
        assert!(
            h.query_by_role_and_label(Role::CheckBox, "Keep the computer awake")
                .is_some(),
            "{words}"
        );
    }
    click(&mut h, Role::CheckBox, "Keep the computer awake");
    assert!(has_text(&h, "1 unsaved change on"));
    click(&mut h, Role::Button, "Clear search");
    assert_eq!(h.state().settings.page, Page::Delivery);
    assert!(has_text(
        &h,
        "Merge once checks, review and approvals pass."
    ));
    assert!(has_text(&h, "1 unsaved change on"));
    click(&mut h, Role::Button, "Save changes");
    assert!(has_text(&h, "Settings saved."));

    search(&mut h, "no such thing anywhere");
    assert!(has_text(&h, "Nothing in Settings matches"));
}

#[test]
fn a_search_says_what_it_is_still_reading_and_what_it_could_not_read() {
    let root = Root::new("search-states");
    let (engine, _) = seeded(&root);
    let gate = Gate::holding_replies("mcp.servers");
    let backend = gate.over(engine.backend());
    let shell = shell_with(Ok(backend), &root, Script::default(), None);
    let mut h = harness(shell, 1440.0, 1200.0);
    settle(&mut h);
    open_settings(&mut h, Page::General);
    gate.close();
    h.state_mut().settings.query = "lantern".into();
    step_until(&mut h, "the models are there", |s| {
        s.settings.connections.catalog.loaded
    });
    // The other sources are not held, but under load they may still be loading, and the
    // line then lists them too: wait (bounded) until only the held MCP read remains.
    wait_for_text(&mut h, "Still reading: workspace MCP servers.");
    assert!(
        has_button(&h, "Show Lantern large in Models settings"),
        "what is read is shown meanwhile"
    );
    gate.open();
    settle(&mut h);
    assert!(!has_text(&h, "Still reading"));
    let server = "Show Lantern notes in MCP & add-ons settings";
    assert!(has_button(&h, server));

    let failing = Gate::new("mcp.servers");
    let shell = shell_with(
        Ok(failing.over(engine.backend())),
        &Root::new("search-states-2"),
        Script::default(),
        None,
    );
    let mut h = harness(shell, 1440.0, 1200.0);
    settle(&mut h);
    open_settings(&mut h, Page::General);
    failing.fail_next_query();
    search(&mut h, "lantern");
    assert!(has_text(&h, "Not searched, because it could not be read:"));
    assert!(has_text(&h, "workspace MCP servers"));
    assert!(!has_button(&h, server));
    click(&mut h, Role::Button, "Read again");
    assert!(!has_text(&h, "could not be read"));
    assert!(has_button(&h, server));
}

#[test]
fn things_named_alike_are_told_apart_and_each_comes_into_view() {
    let root = Root::new("search-alike");
    let (engine, _) = seeded(&root);
    let backend = engine.backend();
    for n in 0..30 {
        let (id, name) = if n % 29 == 0 {
            (format!("twin-{n}"), "Twin".to_owned())
        } else {
            (format!("other-{n:02}"), format!("Other {n:02}"))
        };
        configure(
            &*backend,
            json!({"kind": "Model", "model": {
                "id": id, "displayName": name, "endpointProfile": "AnthropicMessages",
                "upstreamModelId": id, "enabled": true, "tierMemberships": [], "efforts": [],
                "imageInput": false, "tools": true, "revision": "1"}}),
        );
    }
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 700.0);
    settle(&mut h);
    open_settings(&mut h, Page::General);
    for id in ["twin-29", "twin-0"] {
        search(&mut h, "twin");
        let start = format!("Show Twin ({id} · ");
        let named = labels(&h, Role::Button);
        let name = named.iter().find(|l| l.starts_with(&start));
        let name = name.expect("a result of its own").clone();
        click(&mut h, Role::Button, &name);
        // The details of the one chosen are open, and in view.
        let upstream = format!("Upstream model: {id}");
        let shown = h.get_by_label(&upstream).rect();
        assert!(
            shown.top() > 150.0 && shown.bottom() < 700.0,
            "{id}: {shown:?}"
        );
    }
    // So does what is a section or a folded form.
    search(&mut h, "by hand");
    let name = "Show Add a model by hand in Models settings";
    click(&mut h, Role::Button, name);
    let form = h
        .get_by_role_and_label(Role::TextInput, "New model ID")
        .rect();
    assert!(form.top() > 150.0 && form.top() < 700.0, "{form:?}");
    search(&mut h, "own endpoint");
    let name = "Show Add your own endpoint in Provider connections settings";
    click(&mut h, Role::Button, name);
    let section = h.get_by_label("Add your own endpoint").rect();
    assert!(section.top() > 150.0 && section.bottom() < 700.0);
}

#[test]
fn showing_a_server_keeps_an_open_change() {
    let root = Root::new("search-open-edit");
    let (engine, _) = seeded(&root);
    add_server(&*engine.backend(), json!({"kind": "Workspace"}), "Second");
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1200.0);
    settle(&mut h);
    open_settings(&mut h, Page::Mcp);
    click(&mut h, Role::Button, "Add an MCP server");
    let name = "MCP server name";
    h.get_by_role_and_label(Role::TextInput, name).focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, name)
        .type_text("Half typed");
    settle(&mut h);
    search(&mut h, "second");
    click(
        &mut h,
        Role::Button,
        "Show Second in MCP & add-ons settings",
    );
    assert!(has_text(&h, "Save or discard the open change here first."));
    let typed = h.get_by_role_and_label(Role::TextInput, name).value();
    assert_eq!(typed.as_deref(), Some("Half typed"));
    click(&mut h, Role::Button, "Cancel adding an MCP server");
    search(&mut h, "second");
    click(
        &mut h,
        Role::Button,
        "Show Second in MCP & add-ons settings",
    );
    assert!(has_text(&h, "Catalog revision"));
}
