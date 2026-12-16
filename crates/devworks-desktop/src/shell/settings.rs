//! Settings requests and replies: settings and their drafts (`settings.*`), web tools and MCP
//! servers, Provider connections and embedding spaces (`router.*`) and credential
//! intake. Every change is the same command an agent tool submits; a save whose outcome is not
//! known keeps its exact frame (Confirm outcomes, and the next launch, resubmit it). Roles and
//! skills, and the repository indexing sources, are drawn inside it by their own screens.
use super::CONNECTION_POLL;
use crate::backend::{
    HostedProvider, HostedProviderAccount, Reply, TaskOutput, Unresolved, is_unknown,
};
use crate::indexing_screen::{self as indexing, IndexAction};
use crate::mcp_panel::McpAction;
use crate::memory::RouteMemory;
use crate::ops::{self, Failure};
use crate::paged::{Applied, Page};
use crate::projects_ops::ProjectsSlot;
use crate::route::Route;
use crate::screen::{Cx, Effect, Screen, ScreenContext, ScreenId, controller};
use crate::settings_ops::SettingsSlot;
use crate::settings_screen::pages::Page as SettingsPage;
use crate::settings_screen::{HostSection, KEEP_AWAKE, Part, SettingsAction, SettingsScreen};
use crate::web_panel::WebAction;
use crate::widgets::{self, Tone};
use devworks_core::operations::{OperationInput as In, github, mcp};
use devworks_core::protocol::records::{
    AccountAction, ConnectionLifecycle, ItemState, McpTransport, RouterConfigAction,
};
use devworks_core::protocol::{DomainErrorCode, Id, ProjectId};
use devworks_core::settings::validate::codes;
use devworks_core::settings::view::{Health, SettingsView};
use eframe::egui::{self, Ui};
use std::time::{Duration, Instant};

controller!(SettingsCtl, settings: SettingsScreen);

/// What the save bar calls the incoming MCP listener.
const LISTENER: &str = "Incoming connections";

impl Screen for SettingsScreen {
    type Slot = SettingsSlot;
    const ID: ScreenId = ScreenId::Settings;
    fn load(&mut self, cx: &mut Cx, _route: Route) {
        if self.view.is_none() && !self.loading {
            SettingsCtl { settings: self, cx }.load_settings();
        }
    }
    /// Background discovery commits independently of the manual refresh command: the completed
    /// inventory is read on normal hints and periodic repair. Loading keeps unsaved model edits
    /// and leaves unknown configure outcomes untouched.
    fn refresh(&mut self, cx: &mut Cx, _route: Route) {
        if self.page == SettingsPage::GitHub && !self.github_loading && !self.github_busy {
            SettingsCtl { settings: self, cx }.load_github_account();
        }
        if self.page.router().is_some() && !self.connections.connections.loading() {
            SettingsCtl { settings: self, cx }.load_connections();
        }
    }
    fn apply(&mut self, cx: &mut Cx, slot: SettingsSlot, reply: Reply) {
        if slot == SettingsSlot::LocalSnapshots {
            self.local_snapshots.apply(reply);
            return;
        }
        if crate::settings_screen::retention::is_slot(&slot) {
            self.retention.apply(cx, slot, reply);
            return;
        }
        if crate::settings_screen::archives::is_slot(&slot) {
            self.archives.apply(cx, slot, reply);
            return;
        }
        if let Some((slot, reply)) =
            (SettingsCtl { settings: self, cx }).apply_settings(slot, reply)
        {
            cx.unhandled(&slot, reply);
        }
    }
    fn ui(&mut self, cx: &mut Cx, route: Route, ui: &mut Ui) {
        let online = cx.online().map_err(str::to_owned);
        self.mcp.projects = cx.projects.list.items.clone();
        let mut actions = Vec::new();
        // Repository indexing sources sit with the repository paths (General).
        let mut index_actions = Vec::new();
        let up = online.is_ok();
        let mut indexing_screen = cx.indexing.take();
        let load_sources = indexing_screen
            .as_ref()
            .is_some_and(|i| !i.sources_read && i.sources_error.is_none());
        let sources = indexing_screen
            .as_ref()
            .and_then(|i| i.sources.as_ref())
            .map_or(Part::Saved, Part::of);
        // What became of the sources this bar sent (their own screen applies the reply).
        if self.sources_sent
            && let Some(outcome) = indexing_screen
                .as_mut()
                .and_then(|i| i.sources_outcome.take())
        {
            self.sources_sent = outcome == Err(true);
            self.part_saved("Indexing sources", outcome);
        }
        {
            let mut host = |ui: &mut Ui, section: HostSection| match section {
                HostSection::Indexing { divided } => {
                    if let Some(i) = indexing_screen.as_deref_mut() {
                        indexing::sources_rows(ui, i, divided, up, false, &mut index_actions);
                    }
                    let runs = widgets::Row {
                        title: "Indexing runs",
                        caption: "Progress, failures and diagnostics of every run.",
                        divided: true,
                        ..Default::default()
                    };
                    runs.show_button(ui, "Open", "Open indexing runs", || {
                        index_actions.push(IndexAction::Runs);
                    });
                }
                // The panel is a screen of its own: it draws itself and runs its own actions.
                HostSection::Instructions(panel) => Screen::ui(panel, cx, route, ui),
            };
            SettingsScreen::ui(
                self,
                ui,
                online.as_ref().map(|_| ()).map_err(String::as_str),
                sources,
                &mut actions,
                &mut host,
            );
        }
        for a in &actions {
            match a {
                SettingsAction::Save if sources == Part::Unsaved => {
                    index_actions.push(IndexAction::SaveSources);
                }
                SettingsAction::DiscardAll if sources == Part::Unsaved => {
                    index_actions.push(IndexAction::DiscardSources);
                }
                _ => {}
            }
        }
        let mut ctl = SettingsCtl { settings: self, cx };
        ctl.settings_actions(actions, ui.ctx());
        ctl.settings.sources_sent |= index_actions
            .iter()
            .any(|a| matches!(a, IndexAction::SaveSources));
        if index_actions.iter().any(|a| matches!(a, IndexAction::Runs)) {
            ctl.effects.push(Effect::SetRoute(Route::Indexing));
        }
        if load_sources && up {
            index_actions.insert(0, IndexAction::LoadSources);
        }
        for action in index_actions {
            ctl.index(action);
        }
        if up
            && ctl.settings.page == SettingsPage::GitHub
            && ctl.settings.github_account.is_none()
            && ctl.settings.github_error.is_none()
            && !ctl.settings.github_loading
            && !ctl.settings.github_busy
        {
            ctl.load_github_account();
        }
        // A remembered page of provider records reads them once the runtime is up.
        // So does an edit an earlier run left: it is saved against what is stored now.
        let edited = ctl.settings.connections.unsaved_models().next().is_some();
        if up
            && (ctl.settings.page.router().is_some() || edited)
            && ctl.settings.connections.last_load.is_none()
        {
            ctl.load_connections();
        }
        if up
            && ctl.settings.page == SettingsPage::Models
            && ctl.settings.local_snapshots.needs_read()
        {
            ctl.local_snapshot_action(crate::settings_screen::local_snapshots::Action::Refresh);
        }
        if up && ctl.settings.page == SettingsPage::Connections {
            for provider in HostedProvider::ALL {
                if !ctl
                    .settings
                    .connections
                    .hosted_accounts
                    .contains_key(&provider)
                {
                    ctl.check_hosted_account(provider);
                }
            }
        }
        if up && ctl.settings.searching() {
            let project = ctl.selected_project().map(str::to_owned);
            let known = ctl.settings.servers.project.as_ref();
            let moved = known.map(|(id, _)| id.0.as_str()) != project.as_deref();
            if !ctl.settings.search_read || moved {
                ctl.settings.search_read = true;
                ctl.read_for_search(project);
            }
        }
        if up
            && ctl.settings.incoming_mcp.listener.is_some()
            && let Some(action) = ctl.settings.incoming_mcp.first_load()
        {
            ctl.incoming_mcp_action(action, ui.ctx());
        }
        let ctx = ui.ctx().clone();
        ctl.poll_connections(&ctx);
        ctl.poll_mcp(&ctx);
        self.retention.window(cx, &ctx);
        self.archives.window(cx, &ctx);
    }
    fn restore_in_flight(&mut self, slot: &SettingsSlot, u: &Unresolved) {
        match slot {
            SettingsSlot::RetentionApply(id) => self.retention.restore(id),
            SettingsSlot::Configure(n) => {
                let p = &mut self.connections;
                p.sequence = p.sequence.max(*n);
                p.restore_edit(*n, u.frame());
                p.restore_model_save(*n, u.frame());
                p.busy.push((*n, u.label.clone()));
            }
            SettingsSlot::IncomingMcpSave => self.incoming_mcp.busy = true,
            SettingsSlot::IncomingMcpListener => {
                if let Some(edit) = &mut self.incoming_mcp.listener {
                    edit.in_flight();
                }
            }
            SettingsSlot::SettingsSave => {
                self.saving = true;
                self.unconfirmed = true;
            }
            _ => {}
        }
    }
    fn help_topic(&self, _route: Route, _mem: &RouteMemory) -> Option<&'static str> {
        Some(SettingsScreen::help_topic(self))
    }
    fn context(&self, _route: Route, mem: &RouteMemory) -> ScreenContext {
        ScreenContext {
            tab: mem.tab,
            selection: mem.selection.clone(),
        }
    }
}

/// What the shell and other screens ask of the Settings controller.
impl SettingsScreen {
    /// Reads the settings again, with the container runtimes, projects and MCP servers.
    pub(crate) fn reload(&mut self, cx: &mut Cx) {
        SettingsCtl { settings: self, cx }.load_settings();
    }
    /// Shows Provider connections and reads them.
    pub(crate) fn show_connections_topic(&mut self, cx: &mut Cx) {
        self.show(SettingsPage::Connections);
        SettingsCtl { settings: self, cx }.load_connections();
    }
    /// Shows Embeddings & decisions and reads it.
    pub(crate) fn show_embedding_setup(&mut self, cx: &mut Cx) {
        self.show(SettingsPage::Embeddings);
        SettingsCtl { settings: self, cx }.load_connections();
    }
    /// Shows Roles & skills.
    pub(crate) fn show_instructions(&mut self) {
        self.show(SettingsPage::Roles);
    }
    /// Confirm outcomes resubmits a save: it runs again (and says so) until its outcome arrives.
    pub(crate) fn outcomes_confirmed(&mut self) {
        self.unconfirmed = false;
    }
}

impl SettingsCtl<'_, '_> {
    fn load_settings(&mut self) {
        if let Some(backend) = self.backend() {
            self.settings.connections.secret_store = Some(backend.secret_store());
        }
        self.settings.loading = true;
        self.query(
            SettingsSlot::SettingsRead,
            "Loading settings",
            "settings.read_effective",
            ops::settings_read,
        );
        self.refresh_container_capabilities();
        if !self.projects.list.loaded && !self.pending(&ProjectsSlot::ProjectsList) {
            self.load_projects();
        }
        self.load_mcp_servers(false);
    }
    fn refresh_container_capabilities(&mut self) {
        self.query(
            SettingsSlot::ContainerCapabilities,
            "Checking container runtimes",
            "containers.capabilities",
            ops::container_capabilities,
        );
    }

    fn settings_revision(&self) -> Option<i64> {
        self.settings.view.as_ref().map(|v| v.revision)
    }

    fn explain(&mut self, key: String) {
        self.settings
            .explained_at
            .insert(key.clone(), self.settings_revision());
        let k = key.clone();
        self.query(
            SettingsSlot::SettingsExplain(key),
            "Explaining a setting",
            "settings.explain_source",
            move |b| ops::settings_explain(b, &k),
        );
    }

    fn check_settings_health(&mut self, revision: i64) {
        if let Some(b) = self.backend() {
            self.settings.set_health(KEEP_AWAKE, b.keep_awake_health());
        }
        let dirs = self.settings.directories();
        if dirs.is_empty() {
            return;
        }
        self.query(
            SettingsSlot::SettingsHealth,
            "Checking directories",
            "settings.validate",
            move |b| {
                let entries: Vec<(&str, serde_json::Value)> =
                    dirs.iter().map(|(k, v)| (*k, v.clone())).collect();
                ops::settings_validate_values(b, revision, &entries)
            },
        );
    }

    fn load_github_account(&mut self) {
        if self.settings.github_loading {
            return;
        }
        self.settings.github_loading = self.query(
            SettingsSlot::GithubAccount,
            "Reading GitHub account",
            "github.account",
            |backend| {
                crate::frame::build(
                    backend,
                    crate::frame::Negotiate::Latest,
                    Some(In::Github(github::Input::AccountQuery(
                        github::AccountQueryInput {},
                    ))),
                )
            },
        );
    }

    fn change_github_account(&mut self, action: AccountAction) {
        if !self.settings.github_busy {
            self.settings.github_busy = self.command(
                SettingsSlot::GithubAccountChange,
                "Updating GitHub authorization",
                "github.account",
                move |backend| {
                    crate::frame::build(
                        backend,
                        crate::frame::Negotiate::Latest,
                        Some(In::Github(github::Input::AccountCommand(
                            github::AccountCommandInput {
                                action,
                                connection_id: None,
                                auth_flow_id: None,
                            },
                        ))),
                    )
                },
            );
        }
    }

    fn discover_github_repositories(&mut self, cursor: Option<String>) {
        if self.settings.github_repos_loading {
            return;
        }
        let org = self.settings.github_org_filter.trim().to_owned();
        self.settings.github_repos_loading = self.query(
            SettingsSlot::GithubRepositories,
            "Discovering GitHub repositories",
            "github.repositories",
            move |backend| {
                use devworks_core::protocol::{
                    records::PageRequest,
                    support::{BoundedText, Limit},
                };
                crate::frame::build(
                    backend,
                    crate::frame::Negotiate::Latest,
                    Some(In::Github(github::Input::Repositories(
                        github::RepositoriesInput {
                            account_id: Id::new("github-com").expect("static GitHub account ID"),
                            page: PageRequest {
                                limit: Limit::new(50).expect("bounded GitHub repository page"),
                                cursor: cursor.map(BoundedText),
                            },
                            organization: (!org.is_empty()).then_some(BoundedText(org)),
                        },
                    ))),
                )
            },
        );
    }

    fn save_settings(&mut self) {
        let view = self.settings.view.as_ref();
        if self.settings.saving || view.is_none_or(SettingsView::has_blocking_issues) {
            return;
        }
        let Some(b) = self.backend() else { return };
        let Some(frame) = self
            .settings
            .view
            .as_ref()
            .and_then(|v| ops::settings_submit(&*b, v, false))
        else {
            return;
        };
        self.settings.saving = true;
        self.settings.message = None;
        self.settings.submitted = self.settings.drafts();
        if let Some(c) = self.client.as_deref_mut() {
            c.command(
                SettingsSlot::SettingsSave.into(),
                "Saving settings",
                "settings.save_revision",
                frame,
            );
        }
    }

    fn save_models(&mut self) {
        let (changes, held) = self.settings.connections.model_changes();
        for name in held {
            self.settings.part_saved(&name, Err(false));
        }
        for (id, name, action) in changes {
            let sequence = self.configure(format!("Saving {name}"), action, None, false);
            let panel = &mut self.settings.connections;
            panel.saving_model(sequence.unwrap_or_default(), id);
            if sequence.is_none() {
                let offline = Failure::Other("DevWorks is offline or closing.".into());
                panel.model_saved(0, Err(&offline));
                self.settings.part_saved(&name, Err(false));
            }
        }
    }

    fn save_listener(&mut self) {
        let panel = &mut self.settings.incoming_mcp;
        let Some(input) = panel.listener_change() else {
            // Changed, but not to be sent as it is.
            let edit = panel.listener.as_ref();
            if edit.is_some_and(|e| Part::of(e) == Part::Unsaved) {
                self.settings.part_saved(LISTENER, Err(false));
            }
            return;
        };
        let operation = input.operation();
        let sent = self.command(
            SettingsSlot::IncomingMcpListener,
            "Saving the incoming MCP listener",
            operation,
            move |backend| ops::mcp_command(backend, input),
        );
        if !sent {
            let offline = Failure::Other("DevWorks is offline or closing.".into());
            self.settings.incoming_mcp.listener_saved(Err(&offline));
            self.settings.part_saved(LISTENER, Err(false));
        }
    }

    fn settings_actions(&mut self, actions: Vec<SettingsAction>, ui: &egui::Context) {
        for a in actions {
            match a {
                SettingsAction::Reload => self.load_settings(),
                SettingsAction::RefreshContainers => self.refresh_container_capabilities(),
                SettingsAction::ReadGithub => self.load_github_account(),
                SettingsAction::ChangeGithub(action) => self.change_github_account(action),
                SettingsAction::DiscoverGithubRepositories(cursor) => {
                    self.discover_github_repositories(cursor);
                }
                SettingsAction::Validate => {
                    let Some(b) = self.backend() else { continue };
                    let Some(frame) = self
                        .settings
                        .view
                        .as_ref()
                        .and_then(|v| ops::settings_submit(&*b, v, true))
                    else {
                        continue;
                    };
                    self.settings.validating = true;
                    self.settings.validated_drafts = Some(self.settings.drafts());
                    if let Some(c) = self.client.as_deref_mut() {
                        c.query(
                            SettingsSlot::SettingsValidate.into(),
                            "Validating settings",
                            "settings.validate",
                            frame,
                        );
                    }
                }
                SettingsAction::Save => {
                    self.settings.forget_successes();
                    self.save_settings();
                    self.save_models();
                    self.save_listener();
                }
                SettingsAction::DiscardAll => self.settings.discard_all(),
                SettingsAction::StoreSecret { key, value } => {
                    self.store_setting_secret(&key, value)
                }
                SettingsAction::Explain(key) => self.explain(key),
                SettingsAction::ChooseDirectory(key) => {
                    let start = self
                        .settings
                        .view
                        .as_ref()
                        .and_then(|v| v.item(&key))
                        .and_then(|i| i.shown().as_str().map(str::to_owned));
                    if let Some(p) = self.dialogs.pick_folder(start.as_deref()) {
                        self.settings.choose(&key, p.display().to_string());
                    }
                }
                SettingsAction::OpenAddOns => self.navigate(Route::AddOns),
                SettingsAction::OpenNotifications => {
                    self.effects.push(Effect::OpenNotifications);
                }
                SettingsAction::OpenImports => self.effects.push(Effect::OpenImports),
                SettingsAction::OpenUpdates => self.effects.push(Effect::OpenUpdates),
                SettingsAction::OpenRetention => self.settings.retention.open(),
                SettingsAction::OpenWorkspaceArchives => self.settings.archives.open(),
                SettingsAction::OpenConnections => self.load_connections(),
                SettingsAction::OpenHelp(topic) => self.effects.push(Effect::OpenHelp(topic)),
                SettingsAction::Connection(a) => self.connection_action(a),
                SettingsAction::LocalSnapshot(action) => self.local_snapshot_action(action),
                SettingsAction::Web(action) => self.web_action(action),
                SettingsAction::Mcp(action) => self.mcp_action(action),
                SettingsAction::IncomingMcp(action) => self.incoming_mcp_action(action, ui),
            }
        }
    }

    fn local_snapshot_action(&mut self, action: crate::settings_screen::local_snapshots::Action) {
        use crate::settings_screen::local_snapshots::{Action, prepare_request};

        if matches!(action, Action::Cancel) {
            self.settings.local_snapshots.cancel();
            return;
        }
        if self.settings.local_snapshots.is_busy() {
            return;
        }
        let Some(client) = self.cx.client.as_deref_mut() else {
            return;
        };
        let prepared = prepare_request(
            action,
            || client.control_epoch(),
            || self.cx.dialogs.pick_folder(None),
        );
        if let Some((request, received)) = prepared {
            self.settings
                .local_snapshots
                .start(client, request, received);
        }
    }

    fn load_incoming_mcp(&mut self) {
        self.settings.incoming_mcp.busy = self.client.as_deref_mut().is_some_and(|client| {
            client.task(
                SettingsSlot::IncomingMcpLoad.into(),
                "Loading incoming MCP",
                |backend| {
                    let (status, clients) = crate::mcp_inbound_panel::load(backend)?;
                    Ok(TaskOutput::IncomingMcp {
                        status: Box::new(status),
                        clients,
                        stdio_paths: backend.incoming_mcp_stdio_paths(),
                    })
                },
            )
        });
    }

    fn incoming_mcp_action(
        &mut self,
        action: crate::mcp_inbound_panel::Action,
        ui: &egui::Context,
    ) {
        use crate::mcp_inbound_panel::Action;
        self.settings.incoming_mcp.message = None;
        match action {
            Action::Reload => self.load_incoming_mcp(),
            Action::Save(input) => {
                let operation = input.operation();
                self.settings.incoming_mcp.busy = self.command(
                    SettingsSlot::IncomingMcpSave,
                    "Saving incoming MCP access",
                    operation,
                    move |backend| ops::mcp_command(backend, *input),
                );
            }
            Action::CopyCredential(id, revision) => {
                let ui = ui.clone();
                self.settings.incoming_mcp.busy =
                    self.client.as_deref_mut().is_some_and(|client| {
                        client.task(
                            SettingsSlot::IncomingMcpCredential.into(),
                            "Preparing pairing credential",
                            move |backend| {
                                let secret =
                                    backend.provision_inbound_mcp_credential(&id, &revision)?;
                                ui.copy_text(secret.expose().to_owned());
                                Ok(TaskOutput::Refreshed)
                            },
                        )
                    });
            }
        }
    }

    /// Reads what a search looks through besides the settings themselves.
    fn read_for_search(&mut self, project: Option<String>) {
        let unread = self.settings.view.is_none() || self.settings.error.is_some();
        if unread && !self.settings.loading {
            self.load_settings();
        }
        self.load_connections();
        let servers = &mut self.settings.servers;
        let project = project.and_then(|p| Id::new(p).ok()).map(ProjectId);
        if servers.project.as_ref().map(|(id, _)| id) != project.as_ref() {
            servers.project = project.clone().map(|id| (id, Default::default()));
        }
        for scope in std::iter::once(None).chain(project.map(Some)) {
            if let Some(list) = self.settings.servers.of(scope.as_ref()) {
                let fetch = list.reload_all();
                self.send_search_servers(scope, fetch);
            }
        }
    }
    fn send_search_servers(&mut self, scope: Option<ProjectId>, fetch: crate::paged::Fetch) {
        let slot = SettingsSlot::McpSearch(
            scope.as_ref().map(|p| p.0.as_str().to_owned()),
            fetch.generation,
        );
        let Some(list) = self.settings.servers.of(scope.as_ref()) else {
            return;
        };
        self.cx.paged(
            list,
            fetch,
            slot,
            "Reading MCP servers",
            "mcp.servers",
            move |backend, cursor| ops::mcp_servers(backend, scope.as_ref(), cursor),
        );
    }

    fn mcp_scope_key(&self) -> String {
        self.settings.mcp.project.as_ref().map_or_else(
            || "workspace".to_owned(),
            |project| format!("project:{}", project.0.as_str()),
        )
    }

    fn load_mcp_servers(&mut self, append: bool) {
        let panel = &mut self.settings.mcp;
        // Every page is read in turn on arrival (there is no Load more), so a reload ends with
        // the whole list and cannot collapse it.
        let Some(fetch) = (if append {
            panel.servers.more_page()
        } else {
            Some(panel.servers.reload())
        }) else {
            return;
        };
        let scope = panel.project.clone();
        let scope_key = self.mcp_scope_key();
        let slot = SettingsSlot::McpServers(scope_key, fetch.cursor.clone());
        self.cx.paged(
            &mut self.settings.mcp.servers,
            fetch,
            slot,
            "Loading MCP servers",
            "mcp.servers",
            move |backend, cursor| ops::mcp_servers(backend, scope.as_ref(), cursor),
        );
    }

    fn load_mcp_capabilities(&mut self, server_id: Id, append: bool) {
        let Some(server) = self
            .settings
            .mcp
            .servers
            .items
            .iter()
            .find(|server| server.id == server_id)
        else {
            return;
        };
        let revision = server.catalog_revision.get();
        let scope = self.settings.mcp.project.clone();
        let panel = &mut self.settings.mcp;
        let Some(fetch) = (if append {
            panel.capabilities.more_page()
        } else {
            Some(panel.capabilities.reload())
        }) else {
            return;
        };
        let slot = SettingsSlot::McpCapabilities(
            self.mcp_scope_key(),
            server_id.as_str().to_owned(),
            fetch.cursor.clone(),
        );
        self.cx.paged(
            &mut self.settings.mcp.capabilities,
            fetch,
            slot,
            "Loading MCP capabilities",
            "mcp.capabilities",
            move |backend, cursor| {
                ops::mcp_capabilities(backend, scope.as_ref(), &server_id, revision, cursor)
            },
        );
    }

    /// A removed or replaced bearer token leaves its stored secret unreferenced once the new
    /// configuration is saved; delete it then.
    fn release_dropped_mcp_credentials(
        &mut self,
        saved: &devworks_core::protocol::records::McpServer,
    ) {
        let Some(old) = self
            .settings
            .mcp
            .servers
            .items
            .iter()
            .find(|server| server.id == saved.id)
        else {
            return;
        };
        let kept = crate::mcp_panel::credential_handles(saved);
        let dropped: Vec<Id> = crate::mcp_panel::credential_handles(old)
            .into_iter()
            .filter(|handle| !kept.contains(handle))
            .collect();
        self.release_mcp_credentials(dropped);
    }

    /// Delete the stored secrets behind MCP handles no saved server references any more.
    fn release_mcp_credentials(&mut self, dropped: Vec<Id>) {
        if dropped.is_empty() {
            return;
        }
        if let Some(client) = self.client.as_deref_mut() {
            client.task(
                SettingsSlot::McpRelease.into(),
                "Removing MCP credential",
                move |backend| {
                    backend.release_mcp_credentials(dropped)?;
                    // Nothing to submit: the release reply only reports a failure.
                    Ok(TaskOutput::Prepared { frame: Vec::new() })
                },
            );
        }
    }

    fn mcp_action(&mut self, action: McpAction) {
        if let McpAction::Sampling(id, ..) = &action {
            self.settings.mcp.reconnect = Some(id.clone());
        }
        match action {
            McpAction::Reload => self.load_mcp_servers(false),
            McpAction::Catalog(id, _revision) => self.load_mcp_capabilities(id, false),
            McpAction::Open(id, catalog_revision, request) => {
                let server = id.clone();
                let scope = self.settings.mcp.project.clone();
                let slot = SettingsSlot::McpContent(self.mcp_scope_key(), id.as_str().to_owned());
                let submitted = self.online().is_ok()
                    && self.client.as_deref_mut().is_some_and(|client| {
                        client.network_task(slot.into(), "Reading MCP content", move |backend| {
                            ops::mcp_content(
                                backend,
                                scope.as_ref(),
                                &id,
                                catalog_revision,
                                &request,
                            )
                            .map(TaskOutput::McpContent)
                        })
                    });
                if !submitted {
                    self.settings
                        .mcp
                        .opened(&server, Err("the app is offline or closing".into()));
                }
            }
            mut other => {
                let pending_server = match &other {
                    McpAction::Connect(id, _)
                    | McpAction::Disable(id, _)
                    | McpAction::Discover(id, _) => Some(id.clone()),
                    McpAction::Remove(id, _, handles) => {
                        self.settings.mcp.removing = Some(handles.clone());
                        Some(id.clone())
                    }
                    _ => None,
                };
                let secret = match &mut other {
                    McpAction::Configure { secret, .. } => secret.take(),
                    _ => None,
                };
                let submitted = match (other.input(self.settings.mcp.project.as_ref()), secret) {
                    (None, _) => false,
                    (Some(mut input), Some(secret)) => {
                        self.online().is_ok()
                            && self.client.as_deref_mut().is_some_and(|client| {
                                client.task(
                                    SettingsSlot::McpCommand.into(),
                                    "Storing MCP credential",
                                    move |backend| {
                                        let handle = backend.stage_mcp_api_key(secret)?;
                                        // The key goes to the OS secret store first; only its
                                        // handle travels.
                                        if let In::Mcp(mcp::Input::Configure(configure)) =
                                            &mut input
                                            && let McpTransport::Http { credential_ref, .. } =
                                                &mut configure.transport
                                        {
                                            *credential_ref = Some(handle);
                                        }
                                        Ok(TaskOutput::Prepared {
                                            frame: ops::mcp_command(backend, input),
                                        })
                                    },
                                )
                            })
                    }
                    (Some(input), None) => self.command(
                        SettingsSlot::McpCommand,
                        "Updating MCP",
                        input.operation(),
                        move |backend| ops::mcp_command(backend, input),
                    ),
                };
                if !submitted {
                    self.settings.mcp.busy = false;
                    self.settings.mcp.reconnect = None;
                    self.settings.mcp.removing = None;
                    self.settings.mcp.error = Some("MCP command could not be submitted.".into());
                } else {
                    self.settings.mcp.pending_server = pending_server;
                    self.settings.mcp.pending_operation = None;
                    self.settings.mcp.last_operation_poll = None;
                }
            }
        }
    }

    /// Runs a web fetch, search or activity load through the same use cases agents call.
    fn web_action(&mut self, action: WebAction) {
        match action {
            WebAction::Fetch(url) => {
                if !self.query(
                    SettingsSlot::WebFetch,
                    "Fetching a page",
                    "web.fetch",
                    |b| ops::web_fetch(b, &url),
                ) {
                    self.settings.web.fetching = false;
                }
            }
            WebAction::Search { query, provider } => {
                if !self.query(
                    SettingsSlot::WebSearch,
                    "Searching the web",
                    "web.search",
                    |b| ops::web_search(b, &query, &provider),
                ) {
                    self.settings.web.searching = false;
                }
            }
            WebAction::LoadActivity => {
                // One page, never extended: nothing to keep.
                let fetch = self.settings.web.activity.reload();
                self.cx.paged(
                    &mut self.settings.web.activity,
                    fetch,
                    SettingsSlot::WebActivity,
                    "Loading web activity",
                    "workspace.logs",
                    |b, _| ops::web_activity(b),
                );
            }
        }
    }

    // -----------------------------------------------------------------------------------------
    // Settings → Provider connections (DW-18)

    /// Loads every connection and the whole catalog, page by page, as new loads.
    fn load_connections(&mut self) {
        if let Some(b) = self.backend() {
            self.settings.connections.secret_store = Some(b.secret_store());
        }
        // Each list reads every page before it replaces what is shown.
        let p = &mut self.settings.connections;
        p.last_load = Some(Instant::now());
        let fetch = p.connections.reload_all();
        self.send_connections(fetch);
        let fetch = self.settings.connections.catalog.reload_all();
        self.send_connection_catalog(fetch);
        let fetch = self.settings.connections.decision_models.reload_all();
        self.send_decision_models(fetch);
        self.load_embedding_spaces(None);
    }

    fn send_connections(&mut self, fetch: crate::paged::Fetch) {
        let slot = SettingsSlot::Connections(fetch.generation);
        self.cx.paged(
            &mut self.settings.connections.connections,
            fetch,
            slot,
            "Loading provider connections",
            "router.connections",
            ops::router_connections,
        );
    }
    fn send_connection_catalog(&mut self, fetch: crate::paged::Fetch) {
        let slot = SettingsSlot::ConnectionCatalog(fetch.generation);
        self.cx.paged(
            &mut self.settings.connections.catalog,
            fetch,
            slot,
            "Loading models",
            "router.catalog",
            ops::router_catalog_all,
        );
    }

    fn send_decision_models(&mut self, fetch: crate::paged::Fetch) {
        let slot = SettingsSlot::DecisionModels(fetch.generation);
        self.cx.paged(
            &mut self.settings.connections.decision_models,
            fetch,
            slot,
            "Loading decision models",
            "router.decision_models",
            ops::router_decision_models,
        );
    }

    fn load_embedding_spaces(&mut self, cursor: Option<String>) {
        let panel = &mut self.settings.connections.embedding_spaces;
        panel.last_load = Some(Instant::now());
        // Each read replaces the page shown, so the request is a first-page read whose frame
        // carries the cursor of the page asked for.
        let fetch = panel.spaces.resume(false);
        let slot = SettingsSlot::EmbeddingSpaces(fetch.generation);
        self.cx.paged(
            &mut self.settings.connections.embedding_spaces.spaces,
            fetch,
            slot,
            "Loading embedding spaces",
            "router.embedding_spaces",
            move |b, _| ops::router_embedding_spaces(b, cursor.as_deref()),
        );
    }

    fn connection_action(&mut self, action: crate::connections_screen::ConnectionAction) {
        use crate::connections_screen::ConnectionAction as A;
        let saving_editor = matches!(&action, A::ConfigureEdit { .. });
        match action {
            A::ShowModels => self.settings.show(SettingsPage::Models),
            A::Reload => self.load_connections(),
            A::CheckHostedAccount(provider) => self.check_hosted_account(provider),
            A::EmbeddingPrice(model) => {
                self.effects.push(Effect::OpenPrices(model));
            }
            A::EmbeddingSpaces { cursor } => self.load_embedding_spaces(cursor),
            A::Decide(input) => {
                let slot = SettingsSlot::SystemOneDecide;
                if !self.cx.waiting(&slot)
                    && self
                        .cx
                        .command(slot, "Submitting decision", "router.decide", move |b| {
                            ops::router_decide(b, *input)
                        })
                {
                    self.settings.connections.decision_output = Some("Submitting decision…".into());
                }
            }
            A::DecisionCompletion(operation) => {
                if let Some(client) = self.client.as_deref_mut() {
                    client.task(
                        SettingsSlot::SystemOneCompletion.into(),
                        "Reading decision result",
                        move |backend| {
                            backend
                                .systemone_completion(&operation)
                                .map(|completion| {
                                    TaskOutput::SystemOneCompletion(Box::new(completion))
                                })
                                .map_err(|fault| ops::Failure::Refused(*fault).describe())
                        },
                    );
                }
            }
            A::UseSessionOnly => {
                if let Some(b) = self.backend() {
                    match b.use_session_only_secrets() {
                        Ok(()) => {
                            self.settings.connections.message = Some((
                                Tone::Attention,
                                "Credentials are kept in memory for this session only; sign in \
                                 again after a restart."
                                    .into(),
                            ));
                            self.settings.connections.secret_store = Some(b.secret_store());
                        }
                        Err(e) => self.settings.connections.message = Some((Tone::Bad, e)),
                    }
                }
            }
            A::Configure { label, action, key } | A::ConfigureEdit { label, action, key } => {
                self.configure(label, action, key, saving_editor);
            }
        }
    }

    fn check_hosted_account(&mut self, provider: HostedProvider) {
        let checking = &mut self.settings.connections.checking_hosted_accounts;
        if checking.contains(&provider) || self.cx.online().is_err() {
            return;
        }
        if let Some(client) = self.cx.client.as_deref_mut()
            && client.network_task(
                SettingsSlot::HostedProviderAccount(provider).into(),
                &format!("Checking {} account", provider.name()),
                move |backend| {
                    Ok(TaskOutput::HostedProviderAccount(
                        backend.hosted_provider_account(provider),
                    ))
                },
            )
        {
            checking.insert(provider);
        }
    }

    /// Submits one change of the router's configuration. Answers its sequence number, or `None`
    /// when it could not be submitted.
    fn configure(
        &mut self,
        label: String,
        action: RouterConfigAction,
        key: Option<devworks_core::ports::secrets::Secret>,
        saving_editor: bool,
    ) -> Option<u64> {
        if self.online().is_err() {
            self.settings.connections.message =
                Some((Tone::Bad, "DevWorks is offline or closing.".into()));
            return None;
        }
        let p = &mut self.settings.connections;
        p.sequence += 1;
        let n = p.sequence;
        if saving_editor {
            p.preparing_edit(n, &action);
        }
        let submitted = self.client.as_deref_mut().is_some_and(|c| {
            c.task(SettingsSlot::Configure(n).into(), &label, move |b| {
                let mut action = action;
                // The key goes to the OS secret store first; only its handle travels.
                if let Some(key) = key {
                    let handle = b
                        .stage_api_key(key)
                        .map_err(|e| format!("the secret store refused the key: {e}"))?;
                    if let RouterConfigAction::Connection { credential_ref, .. } = &mut action {
                        *credential_ref = Some(handle);
                    }
                }
                Ok(TaskOutput::Prepared {
                    frame: ops::router_configure(b, action),
                })
            })
        });
        if submitted {
            self.settings.connections.busy.push((n, label));
        } else {
            self.settings.connections.edit_finished(n, false, false);
            self.settings.connections.message =
                Some((Tone::Bad, "The change was not submitted.".into()));
        }
        submitted.then_some(n)
    }

    /// Reloads the connections panel while a sign-in is open (a device code finishes in the
    /// background), at most every few seconds.
    fn poll_connections(&mut self, ctx: &egui::Context) {
        let p = &self.settings.connections;
        let signing_in = p.connections.items.iter().any(|r| {
            r.lifecycle.as_ref().is_some_and(|l| {
                matches!(
                    l,
                    ConnectionLifecycle::Authorizing | ConnectionLifecycle::Refreshing
                )
            })
        });
        let qualifying = p.embedding_spaces.qualifying();
        if self.settings.page.router().is_none() || (!signing_in && !qualifying) {
            return;
        }
        let due =
            !p.connections.loading() && p.last_load.is_none_or(|t| t.elapsed() >= CONNECTION_POLL);
        if due {
            self.load_connections();
        }
        ctx.request_repaint_after(CONNECTION_POLL);
    }

    fn poll_mcp(&mut self, ctx: &egui::Context) {
        let Some(operation) = self.settings.mcp.pending_operation.clone() else {
            return;
        };
        let interval = Duration::from_secs(2);
        let slot = SettingsSlot::McpOperation(self.mcp_scope_key());
        if !self.pending(&slot)
            && self
                .settings
                .mcp
                .last_operation_poll
                .is_none_or(|last| last.elapsed() >= interval)
        {
            self.settings.mcp.last_operation_poll = Some(Instant::now());
            self.query(
                slot,
                "Checking MCP operation",
                "history.operation_status",
                move |backend| crate::usage_ops::operation_status(backend, &operation),
            );
        }
        ctx.request_repaint_after(interval);
    }

    fn apply_settings(
        &mut self,
        slot: SettingsSlot,
        reply: Reply,
    ) -> Option<(SettingsSlot, Reply)> {
        use devworks_core::protocol::results::OperationResult;
        match (slot, reply) {
            (SettingsSlot::HostedProviderAccount(provider), Reply::Task(result)) => {
                let panel = &mut self.settings.connections;
                panel.checking_hosted_accounts.remove(&provider);
                let account = match result {
                    Ok(TaskOutput::HostedProviderAccount(account)) => account,
                    _ => HostedProviderAccount {
                        status: "Account status unverified",
                        guidance: "The account check did not finish. Check the account again.",
                        sign_in_command: None,
                    },
                };
                panel.hosted_accounts.insert(provider, account);
            }
            (SettingsSlot::GithubAccount, Reply::Query(outcome)) => {
                self.settings.github_loading = false;
                if !self.settings.github_busy {
                    match ops::query_result(outcome).map(|(result, _)| result) {
                        Ok(OperationResult::GithubAccount { value }) => {
                            self.settings.github_account = Some(value);
                            self.settings.github_error = None;
                        }
                        Err(error) => self.settings.github_error = Some(error.describe()),
                        _ => {
                            self.settings.github_error =
                                Some("Unexpected GitHub account response".into())
                        }
                    }
                }
            }
            (SettingsSlot::GithubAccountChange, Reply::Command(outcome)) => {
                self.settings.github_busy = false;
                match ops::command_result(outcome) {
                    Ok(OperationResult::GithubAccount { value }) => {
                        if value.account.is_none() {
                            self.settings.github_repositories.clear();
                            self.settings.github_repos_next_cursor = None;
                        }
                        self.settings.github_account = Some(value);
                        self.settings.github_error = None;
                    }
                    Err(error) => self.settings.github_error = Some(error.describe()),
                    _ => {
                        self.settings.github_error =
                            Some("Unexpected GitHub account response".into())
                    }
                }
            }
            (SettingsSlot::GithubRepositories, Reply::Query(outcome)) => {
                self.settings.github_repos_loading = false;
                match ops::query_result(outcome).map(|(result, _)| result) {
                    Ok(OperationResult::GithubRepositories { value }) => {
                        self.settings.github_repositories = value.items.0;
                        self.settings.github_repos_next_cursor = value.next_cursor.map(|c| c.0);
                        self.settings.github_error = None;
                    }
                    Err(error) => self.settings.github_error = Some(error.describe()),
                    _ => {
                        self.settings.github_error =
                            Some("Unexpected GitHub repository response".into())
                    }
                }
            }
            // Started before a session mutation was applied: it may lack that change.
            (SettingsSlot::ContainerCapabilities, Reply::Query(q)) => {
                match ops::container_capability_entries(q) {
                    Ok(entries) => {
                        self.settings.container_capabilities = Some(entries);
                        self.settings.container_error = None;
                    }
                    Err(error) => self.settings.container_error = Some(error.describe()),
                }
            }
            (SettingsSlot::SettingsRead, Reply::Query(q)) => match ops::settings_entries(q) {
                Ok((revision, entries)) => {
                    self.settings.loaded(revision, &entries);
                    self.check_settings_health(revision);
                }
                Err(e) => {
                    self.settings.loading = false;
                    // The save committed but its result could not be read back: keep every
                    // draft (a later save of an already-saved value is a no-op change).
                    self.settings.after_save = false;
                    self.settings.saving = false;
                    self.settings.submitted.clear();
                    self.settings.error = Some(e.describe());
                }
            },
            (SettingsSlot::SettingsValidate, Reply::Query(_))
                if self.settings.validated_drafts.take() != Some(self.settings.drafts()) =>
            {
                // The drafts changed while it ran: its findings describe other values.
                self.settings.validating = false;
                self.settings.message = Some((
                    Tone::Neutral,
                    "Values changed while validating; validate again.".into(),
                ));
            }
            (SettingsSlot::SettingsValidate, Reply::Query(q)) => {
                self.settings.validating = false;
                match ops::settings_report(q) {
                    Ok(report) => {
                        let valid = report.valid;
                        if let Some(v) = &mut self.settings.view {
                            v.apply_report(&report);
                        }
                        self.settings.message = Some(if valid {
                            (Tone::Good, "The changes are valid.".into())
                        } else {
                            (Tone::Bad, "Some values need attention.".into())
                        });
                    }
                    Err(e) => self.settings.message = Some((Tone::Bad, e.describe())),
                }
            }
            (SettingsSlot::SettingsHealth, Reply::Query(q)) => {
                if let Ok(report) = ops::settings_report(q) {
                    for (key, _) in self.settings.directories() {
                        let unavailable = report
                            .issues
                            .0
                            .iter()
                            .find(|i| i.path.0 == key && i.code.0 == codes::PATH_UNAVAILABLE);
                        let health = match unavailable {
                            Some(i) => Health::Unavailable(i.message.0.clone()),
                            None => Health::Available,
                        };
                        self.settings.set_health(key, health);
                    }
                }
            }
            (SettingsSlot::SettingsSave, Reply::Command(c)) => {
                let outcome = ops::settings_saved(c);
                self.settings.unconfirmed = matches!(outcome, Err(Failure::Unknown));
                match outcome {
                    Err(Failure::Unknown) => {
                        // Still "saving": the identical request confirms it, never a new one.
                        self.settings.message = Some((
                            Tone::Attention,
                            "Not yet confirmed whether the settings were saved. Use Confirm \
                             outcomes to check again."
                                .into(),
                        ));
                        self.announce("Settings: outcome not confirmed.");
                    }
                    Ok(()) => {
                        // Tier membership and other routing settings may have changed: the
                        // selectors' catalog and every availability are read again.
                        self.cx.invalidate_routing();
                        // Still saving until the follow-up read settles the drafts.
                        self.settings.after_save = true;
                        self.settings.message = Some((Tone::Good, "Settings saved.".into()));
                        self.announce("Settings saved.");
                        self.load_settings();
                    }
                    Err(e) => {
                        self.settings.saving = false;
                        self.settings.submitted.clear();
                        let conflict = matches!(&e, Failure::Refused(f) if f.code == DomainErrorCode::RevisionConflict);
                        self.settings.message = Some((
                            Tone::Bad,
                            if conflict {
                                "Settings changed elsewhere; your changes are kept for review."
                                    .into()
                            } else {
                                e.describe()
                            },
                        ));
                        self.announce("Settings were not saved.");
                        if conflict {
                            self.load_settings();
                        }
                    }
                }
            }
            (SettingsSlot::SettingsExplain(key), Reply::Query(_))
                if self.settings.explained_at.get(&key).copied().flatten()
                    != self.settings_revision() =>
            {
                // The view moved to another revision meanwhile: explain it at that one.
                self.explain(key);
            }
            (SettingsSlot::WebFetch, Reply::Query(q)) => {
                let web = &mut self.settings.web;
                web.fetching = false;
                match ops::web_document(q) {
                    Ok(doc) => {
                        web.document = Some(doc);
                        web.fetch_error = None;
                    }
                    Err(e) => web.fetch_error = Some(e.describe()),
                }
                self.web_action(WebAction::LoadActivity);
            }
            (SettingsSlot::WebSearch, Reply::Query(q)) => {
                let web = &mut self.settings.web;
                web.searching = false;
                match ops::web_results(q) {
                    Ok(results) => {
                        web.results = Some(results);
                        web.search_error = None;
                    }
                    Err(e) => web.search_error = Some(e.describe()),
                }
                self.web_action(WebAction::LoadActivity);
            }
            (SettingsSlot::WebActivity, Reply::Query(q)) => {
                let page = ops::web_entries(q)
                    .map(|entries| Page::new(entries, None))
                    .map_err(|e| e.describe());
                self.settings.web.activity.apply_current(page);
            }
            (SettingsSlot::McpSearch(scope, g), Reply::Query(q)) => {
                let scope = scope.and_then(|p| Id::new(p).ok()).map(ProjectId);
                let page = ops::mcp_server_page(q)
                    .map(|(servers, next)| Page::new(servers, next))
                    .map_err(|error| error.describe());
                // A reply for a project no longer current has no list.
                if let Some(list) = self.settings.servers.of(scope.as_ref())
                    && let Applied::Continue(fetch) = list.apply(g, page)
                {
                    self.send_search_servers(scope, fetch);
                }
            }
            (SettingsSlot::McpServers(scope, _), Reply::Query(_))
                if scope != self.mcp_scope_key() => {}
            (SettingsSlot::McpServers(..), Reply::Query(q)) => {
                let page = ops::mcp_server_page(q)
                    .map(|(servers, next)| Page::new(servers, next))
                    .map_err(|error| error.describe());
                match self.settings.mcp.servers.apply_current(page) {
                    Applied::Replaced | Applied::Appended => {
                        let more = self.settings.mcp.servers.more();
                        self.settings.mcp.servers_loaded(!more);
                        if more {
                            self.load_mcp_servers(true);
                        } else {
                            self.settings.mcp.last_refresh = Some(Instant::now());
                            if let Some(server) =
                                self.settings.mcp.selected.as_ref().and_then(|id| {
                                    self.settings
                                        .mcp
                                        .servers
                                        .items
                                        .iter()
                                        .find(|server| &server.id == id)
                                })
                                && matches!(server.state, ItemState::Failed)
                            {
                                self.settings.mcp.error = Some(server.last_failure.as_ref().map_or_else(
                                    || "The MCP server operation failed. Check its configuration and retry.".into(),
                                    |failure| failure.0.clone(),
                                ));
                            }
                            if let Some(server) =
                                self.settings.mcp.selected.as_ref().and_then(|id| {
                                    self.settings
                                        .mcp
                                        .servers
                                        .items
                                        .iter()
                                        .find(|server| &server.id == id)
                                })
                            {
                                self.load_mcp_capabilities(server.id.clone(), false);
                            }
                        }
                    }
                    Applied::Failed => {
                        self.settings.mcp.error = self.settings.mcp.servers.error.clone();
                    }
                    _ => {}
                }
            }
            (SettingsSlot::McpContent(scope, _), Reply::Task(_))
                if scope != self.mcp_scope_key() => {}
            (SettingsSlot::McpContent(_, server), Reply::Task(t)) => {
                if let Ok(server) = Id::new(server) {
                    self.settings.mcp.opened(
                        &server,
                        match t {
                            Ok(TaskOutput::McpContent(text)) => Ok(text),
                            Ok(_) => Err("unexpected reply".into()),
                            Err(error) => Err(error),
                        },
                    );
                }
            }
            (SettingsSlot::McpCapabilities(scope, _, _), Reply::Query(_))
                if scope != self.mcp_scope_key() => {}
            (SettingsSlot::McpCapabilities(_, server, _), Reply::Query(q)) => {
                let page = ops::mcp_capability_page(q)
                    .map(|(capabilities, next)| Page::new(capabilities, next))
                    .map_err(|error| error.describe());
                // A reply for a server no longer selected belongs to a list that was reset.
                let Ok(id) = Id::new(server) else {
                    return None;
                };
                match self.settings.mcp.capabilities.apply_current(page) {
                    applied @ (Applied::Replaced | Applied::Appended) => {
                        self.settings
                            .mcp
                            .catalog_loaded(&id, applied == Applied::Replaced);
                        if self.settings.mcp.capabilities.more() {
                            self.load_mcp_capabilities(id, true);
                        }
                    }
                    Applied::Failed => {
                        self.settings.mcp.error = self.settings.mcp.capabilities.error.clone();
                    }
                    _ => {}
                }
            }
            (SettingsSlot::McpCommand, Reply::Task(Ok(TaskOutput::Prepared { frame }))) => {
                if !self.client.as_deref_mut().is_some_and(|client| {
                    client.command(
                        SettingsSlot::McpCommand.into(),
                        "Updating MCP",
                        "mcp.configure",
                        frame,
                    )
                }) {
                    self.settings.mcp.busy = false;
                    self.settings.mcp.error =
                        Some("MCP configuration could not be submitted.".into());
                }
            }
            (SettingsSlot::McpCommand, Reply::Task(Err(error))) => {
                self.settings.mcp.busy = false;
                self.settings.mcp.pending_server = None;
                self.settings.mcp.error = Some(error);
            }
            (SettingsSlot::IncomingMcpLoad, Reply::Task(result)) => {
                let panel = &mut self.settings.incoming_mcp;
                panel.busy = false;
                match result {
                    Ok(TaskOutput::IncomingMcp {
                        status,
                        clients,
                        stdio_paths,
                    }) => panel.loaded(*status, clients, stdio_paths),
                    Err(error) => panel.message = Some(error),
                    _ => {}
                }
            }
            (SettingsSlot::IncomingMcpSave, Reply::Command(result)) => {
                let panel = &mut self.settings.incoming_mcp;
                panel.busy = false;
                match ops::command_result(result) {
                    Ok(_) => {
                        panel.message = Some("Incoming MCP settings saved.".into());
                        self.load_incoming_mcp();
                    }
                    Err(error) => panel.message = Some(error.describe()),
                }
            }
            (SettingsSlot::IncomingMcpListener, Reply::Command(result)) => {
                let outcome = ops::command_result(result).map(|_| ());
                self.settings
                    .incoming_mcp
                    .listener_saved(outcome.as_ref().map(|_| ()));
                let outcome = outcome.map_err(|e| matches!(e, Failure::Unknown));
                self.settings.part_saved(LISTENER, outcome);
                self.load_incoming_mcp();
            }
            // The worker failed: the client still holds the exact command.
            (SettingsSlot::IncomingMcpListener, Reply::Task(_)) => {
                let panel = &mut self.settings.incoming_mcp;
                panel.listener_saved(Err(&Failure::Unknown));
                self.settings.part_saved(LISTENER, Err(true));
            }
            (SettingsSlot::IncomingMcpCredential, Reply::Task(result)) => {
                let panel = &mut self.settings.incoming_mcp;
                panel.busy = false;
                panel.message = Some(match result {
                    Ok(_) => "Pairing credential copied.".into(),
                    Err(error) => error,
                });
            }
            (SettingsSlot::McpRelease, Reply::Task(Err(error))) => {
                self.settings.mcp.error = Some(format!(
                    "The removed MCP token could not be deleted: {error}"
                ));
            }
            (SettingsSlot::McpRelease, Reply::Task(Ok(_))) => {}
            (SettingsSlot::McpCommand, Reply::Command(c)) => {
                self.settings.mcp.busy = false;
                match ops::mcp_command_status(c) {
                    Ok((message, operation, configured)) => {
                        self.settings.mcp.message = Some(message);
                        self.settings.mcp.error = None;
                        let reconnect = self.settings.mcp.reconnect.take();
                        // A removed server's tokens are no longer referenced once the removal
                        // is saved, whether or not its session has closed yet.
                        if let Some(handles) = self.settings.mcp.removing.take() {
                            if self.settings.mcp.pending_server.as_ref()
                                == self.settings.mcp.selected.as_ref()
                            {
                                self.settings.mcp.selected = None;
                                self.settings.mcp.capabilities.reset();
                            }
                            self.release_mcp_credentials(handles);
                        }
                        if let Some(server) = &configured {
                            self.release_dropped_mcp_credentials(server);
                            self.settings.mcp.saved(server);
                        }
                        if let Some(server) = &configured {
                            self.settings.mcp.selected = Some(server.id.clone());
                        }
                        self.settings.mcp.pending_operation = operation;
                        if self.settings.mcp.pending_operation.is_none() {
                            self.settings.mcp.pending_server = None;
                        }
                        self.load_mcp_servers(false);
                        if let Some(server) =
                            configured.filter(|s| reconnect.as_ref() == Some(&s.id))
                        {
                            self.mcp_action(McpAction::Connect(server.id, server.revision.get()));
                        }
                    }
                    Err(error) => {
                        self.settings.mcp.reconnect = None;
                        self.settings.mcp.removing = None;
                        self.settings.mcp.keep_selection = false;
                        self.settings.mcp.pending_server = None;
                        self.settings.mcp.pending_operation = None;
                        self.settings.mcp.error = Some(error.describe());
                    }
                }
            }
            (SettingsSlot::McpOperation(scope), Reply::Query(_))
                if scope != self.mcp_scope_key() => {}
            (SettingsSlot::McpOperation(_), Reply::Query(q)) => match ops::query_result(q) {
                Ok((
                    devworks_core::protocol::results::OperationResult::HistoryOperationStatus {
                        value,
                    },
                    _,
                )) => {
                    if self
                        .settings
                        .mcp
                        .observed_operation(&value.operation_id, value.state)
                    {
                        self.load_mcp_servers(false);
                    }
                }
                Ok(_) => {
                    self.settings.mcp.error =
                        Some("Unexpected MCP operation status response".into())
                }
                Err(error) => self.settings.mcp.error = Some(error.describe()),
            },
            (SettingsSlot::SettingsExplain(key), Reply::Query(q)) => match ops::settings_chain(q) {
                Ok(chain) => {
                    if let Some(v) = &mut self.settings.view {
                        v.apply_explanation(&key, &chain);
                    }
                    self.settings.explained.insert(key);
                }
                Err(e) => self.settings.message = Some((Tone::Bad, e.describe())),
            },
            (SettingsSlot::EmbeddingSpaces(g), Reply::Query(q)) => {
                let panel = &mut self.settings.connections.embedding_spaces;
                let reply = ops::embedding_space_page(q)
                    .map(|page| Page::new(vec![page], None))
                    .map_err(|error| error.describe());
                match panel.spaces.apply(g, reply) {
                    Applied::Stale => return None,
                    Applied::Replaced => panel.error = None,
                    _ => {}
                }
            }
            (SettingsSlot::Connections(g), Reply::Query(q)) => {
                let page = ops::connection_records(q)
                    .map(|(items, next)| crate::paged::Page::new(items, next))
                    .map_err(|e| e.describe());
                let panel = &mut self.settings.connections;
                match panel.connections.apply(g, page) {
                    Applied::Continue(fetch) => self.send_connections(fetch),
                    Applied::Replaced => panel.adopt_connections(),
                    Applied::Stale => return None,
                    Applied::Failed | Applied::Appended | Applied::Fenced => {}
                }
            }
            (SettingsSlot::DecisionModels(g), Reply::Query(q)) => {
                let page = ops::decision_model_records(q).map_err(|e| e.describe());
                match self.settings.connections.decision_models.apply(g, page) {
                    Applied::Stale => return None,
                    Applied::Continue(fetch) => self.send_decision_models(fetch),
                    _ => {}
                }
            }
            (SettingsSlot::SystemOneDecide, Reply::Command(outcome)) => {
                let panel = &mut self.settings.connections;
                panel.decision_output = Some(match ops::accepted_decision(outcome) {
                    Ok(id) => {
                        panel.decision_operation = Some(id);
                        "Decision accepted".into()
                    }
                    Err(error) => error.describe(),
                });
            }
            (
                SettingsSlot::SystemOneCompletion,
                Reply::Task(Ok(TaskOutput::SystemOneCompletion(completion))),
            ) => {
                use devworks_core::protocol::results::{OperationCompletion, OperationResult};
                let panel = &mut self.settings.connections;
                panel.decision_output = Some(match *completion {
                    None => "Decision pending".into(),
                    Some(complete) => {
                        panel.decision_operation = None;
                        match complete {
                            OperationCompletion::Succeeded {
                                result: OperationResult::RouterDecide { value },
                                ..
                            } => serde_json::to_string_pretty(&value.output.value.0)
                                .unwrap_or_default(),
                            OperationCompletion::Failed { fault, .. } => {
                                ops::Failure::Refused(fault).describe()
                            }
                            OperationCompletion::OutcomeUnknown { .. } => {
                                "Decision outcome is unknown".into()
                            }
                            _ => "Unexpected decision result".into(),
                        }
                    }
                });
            }
            (SettingsSlot::ConnectionCatalog(g), Reply::Query(q)) => {
                let page = ops::route_models(q)
                    .map(|(items, next)| crate::paged::Page::new(items, next))
                    .map_err(|e| e.describe());
                let panel = &mut self.settings.connections;
                match panel.catalog.apply(g, page) {
                    Applied::Continue(fetch) => self.send_connection_catalog(fetch),
                    Applied::Replaced => panel.adopt_catalog(),
                    Applied::Stale => return None,
                    Applied::Failed | Applied::Appended | Applied::Fenced => {}
                }
            }
            (SettingsSlot::Configure(n), Reply::Task(Ok(TaskOutput::Prepared { frame }))) => {
                self.settings.connections.prepared_edit(n, &frame);
                let label = self
                    .settings
                    .connections
                    .busy
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| "Configuring provider".into());
                // Preparation has no router effects. The client owns the exact frame before
                // admission, including when a close has already stopped new requests.
                let slot = crate::backend::Slot::from(SettingsSlot::Configure(n));
                let kept = self.client.as_deref_mut().is_some_and(|client| {
                    client.command(slot.clone(), &label, "router.configure", frame)
                        || client.unconfirmed().iter().any(|u| u.slot == slot)
                });
                if !kept {
                    let why = "DevWorks could not send this change. Try again.";
                    let p = &mut self.settings.connections;
                    p.busy.retain(|(k, _)| *k != n);
                    p.edit_finished(n, false, false);
                    let failure = Failure::Other(why.into());
                    match p.model_saved(n, Err(&failure)) {
                        Some(name) => self.settings.part_saved(&name, Err(false)),
                        None => p.message = Some((Tone::Bad, format!("{label}: {why}"))),
                    }
                }
            }
            (SettingsSlot::Configure(n), Reply::Command(outcome)) => {
                let unknown = is_unknown(&outcome);
                let result = ops::configured(outcome);
                let p = &mut self.settings.connections;
                let label = p
                    .busy
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_default();
                if !unknown {
                    p.busy.retain(|(k, _)| *k != n);
                }
                p.edit_finished(n, result.is_ok(), unknown);
                if let Some(name) = p.model_saved(n, result.as_ref().map(|_| ())) {
                    let more = p.saving_models();
                    let outcome = result.map(|_| ()).map_err(|_| unknown);
                    self.settings.part_saved(&name, outcome);
                    // One read follows the last of the models saved together.
                    if !more {
                        self.load_connections();
                    }
                    self.cx.invalidate_routing();
                    return None;
                }
                p.message = Some(match result {
                    Ok(true) => (Tone::Good, format!("{label}: done.")),
                    Ok(false) => (Tone::Neutral, format!("{label}: nothing changed.")),
                    Err(ops::Failure::Refused(fault))
                        if fault.target_kind.as_ref().is_some_and(|kind| kind.0 == "connection_models_changed") =>
                    {
                        (Tone::Bad, "Model bindings changed. Click Remove connection again to review the current models.".into())
                    }
                    Err(e) => (Tone::Bad, format!("{label}: {}", e.describe())),
                });
                self.load_connections();
                self.cx.invalidate_routing();
            }
            (SettingsSlot::Configure(n), Reply::Task(t)) => {
                // A task failure before preparation has no router effects. A failed command
                // worker, however, leaves its exact frame unresolved in the client.
                let unconfirmed = self.client.as_ref().is_some_and(|c| {
                    c.unconfirmed()
                        .iter()
                        .any(|u| u.slot == crate::backend::Slot::from(SettingsSlot::Configure(n)))
                });
                let p = &mut self.settings.connections;
                p.edit_finished(n, false, unconfirmed);
                let why = match &t {
                    Err(e) => e.clone(),
                    Ok(_) => "unexpected reply".to_owned(),
                };
                let failure = if unconfirmed {
                    Failure::Unknown
                } else {
                    Failure::Other(why)
                };
                if let Some(name) = p.model_saved(n, Err(&failure)) {
                    if !unconfirmed {
                        p.busy.retain(|(k, _)| *k != n);
                    }
                    let more = p.saving_models();
                    self.settings.part_saved(&name, Err(unconfirmed));
                    if !more {
                        self.load_connections();
                    }
                    return None;
                }
                let label = p
                    .busy
                    .iter()
                    .find(|(k, _)| *k == n)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_default();
                if !unconfirmed {
                    p.busy.retain(|(k, _)| *k != n);
                }
                p.message = Some((
                    if unconfirmed {
                        Tone::Attention
                    } else {
                        Tone::Bad
                    },
                    match t {
                        Err(e) => format!(
                            "{label}: {e}{}",
                            if unconfirmed {
                                ". The original change is awaiting confirmation."
                            } else {
                                ""
                            }
                        ),
                        Ok(_) => format!("{label}: unexpected reply."),
                    },
                ));
            }
            (SettingsSlot::SettingsSecret(key), Reply::Task(result)) => {
                self.setting_secret_prepared(&key, result)
            }
            other => return Some(other),
        }
        None
    }
}
