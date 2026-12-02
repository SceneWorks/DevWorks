//! The Settings screen (SET-01/02, SET-07/08, the SET-03..06 surfaces the settings service
//! supports today): the pages of [`pages`], with their settings rendered from core's
//! toolkit-independent [`SettingsView`] and the panels other modules draw. Values come
//! from `settings.read_effective` / `.explain_source`; local checks reuse core validation through
//! the view; saving submits the view's exact `settings.save_revision` input. Configured values,
//! drafts, validation and runtime health are kept apart.
use crate::connections_screen::{ConnectionAction, ConnectionsPanel};
use crate::mcp_panel::{McpAction, McpPanel};
use crate::memory::SettingsMemory;
use crate::theme;
use crate::web_panel::{WebAction, WebPanel, WebSettings};
use crate::widgets::{self, Tone, ViewState, chip};
use devworks_core::protocol::records::{
    AccountAction, ContainerCapability, GithubAccountState, ItemState, RepositoryRecord,
    SettingEntry,
};
use devworks_core::settings::catalog::{
    Adoption, Category, ValueKind, WEB_FETCH_MAX_REDIRECTS_KEY, WEB_FETCH_PRIVATE_KEY,
    WEB_SEARCH_CREDENTIAL_KEY, WEB_SEARCH_PROVIDER_KEY, WEB_TIMEOUT_KEY,
};
use devworks_core::settings::view::{Health, Item, SettingsView, Source, Status};
use eframe::egui::{self, RichText, Ui};
use pages::{Entry, Page, Panel};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
pub mod archives;
pub mod pages;
pub(crate) mod retention;
mod secrets;

/// The keys whose runtime health is checked: configured directories and keep-awake.
pub const KEEP_AWAKE: &str = "power.keepAwake";

#[derive(Default)]
pub struct SettingsScreen {
    pub view: Option<SettingsView>,
    pub loading: bool,
    pub error: Option<String>,
    pub saving: bool,
    /// The save's outcome is not known: still blocking a second save, but nothing is running
    /// until "Confirm outcomes" resubmits it.
    pub unconfirmed: bool,
    pub validating: bool,
    /// The next read follows a successful save (drafts are cleared, not kept as a conflict).
    pub after_save: bool,
    /// The draft values the pending save submitted, by key. Drafts that differ from them when
    /// the save's follow-up read arrives were edited meanwhile and stay unsaved.
    pub submitted: BTreeMap<String, Value>,
    pub message: Option<(Tone, String)>,
    pub page: Page,
    pub query: String,
    pub(crate) retention: retention::Panel,
    pub(crate) archives: archives::Panel,
    /// Drafts restored from the previous launch, applied once the view loads.
    pub restored: BTreeMap<String, Value>,
    pub explained: BTreeSet<String>,
    pub scrolls: crate::virtual_list::Scrolls,
    buffers: HashMap<&'static str, String>,
    secret_inputs: HashMap<&'static str, secrets::Input>,
    /// Only the key currently entering the native store; excluded from SettingsMemory.
    pub(crate) secret_intake: Option<String>,
    /// Settings → Provider connections (DW-18).
    pub connections: ConnectionsPanel,
    /// The web search and fetch section of Tools & web.
    pub web: WebPanel,
    pub mcp: McpPanel,
    pub github_account: Option<GithubAccountState>,
    pub github_loading: bool,
    pub github_busy: bool,
    pub github_error: Option<String>,
    pub github_repositories: Vec<RepositoryRecord>,
    pub github_repos_next_cursor: Option<String>,
    pub github_repos_loading: bool,
    pub github_org_filter: String,
    pub(crate) incoming_mcp: crate::mcp_inbound_panel::Panel,
    pub container_capabilities: Option<Vec<ContainerCapability>>,
    pub container_error: Option<String>,
    /// Roles and skills (DW-34).
    pub instructions: crate::instructions_screen::InstructionsPanel,
    /// The drafts the pending `settings.validate` checked; a report for other drafts is stale.
    pub(crate) validated_drafts: Option<BTreeMap<String, Value>>,
    /// The settings revision each pending `settings.explain_source` was asked at; a chain read
    /// before the view moved to another revision is stale.
    pub(crate) explained_at: BTreeMap<String, Option<i64>>,
}

/// A section Settings shows that another screen owns: it draws it in the space Settings gives.
pub enum HostSection<'a> {
    /// The repository indexing sources, with the repository paths (General).
    Indexing,
    /// Roles and skills.
    Instructions(&'a mut crate::instructions_screen::InstructionsPanel),
}

/// What the screen asks the shell to do.
#[derive(Clone, Debug)]
pub enum SettingsAction {
    Reload,
    RefreshContainers,
    ReadGithub,
    ChangeGithub(AccountAction),
    DiscoverGithubRepositories(Option<String>),
    Validate,
    Save,
    /// Native user input only; the worker stages it before preparing the reference-only save.
    StoreSecret {
        key: String,
        value: Option<devworks_core::ports::secrets::Secret>,
    },
    Explain(String),
    ChooseDirectory(String),
    OpenAddOns,
    OpenNotifications,
    OpenImports,
    OpenUpdates,
    OpenRetention,
    OpenWorkspaceArchives,
    /// A page showing provider records was opened (load connections and the catalog).
    OpenConnections,
    OpenHelp(String),
    Connection(ConnectionAction),
    /// A web search, fetch or activity load from Tools & web.
    Web(WebAction),
    Mcp(McpAction),
    IncomingMcp(crate::mcp_inbound_panel::Action),
}

impl SettingsScreen {
    /// The local Help topic of the page shown.
    pub fn help_topic(&self) -> &'static str {
        self.page.help_id()
    }
    /// Shows `page`, leaving a search.
    pub fn show(&mut self, page: Page) {
        self.page = page;
        self.set_query(String::new());
    }
    fn set_query(&mut self, query: String) {
        self.query = query;
        if let Some(v) = &mut self.view {
            v.set_query(&self.query);
        }
    }
    pub fn restore(&mut self, m: &SettingsMemory) {
        // An earlier version remembered the label of a category.
        let category = || {
            let label = m.category.as_deref()?;
            Category::ALL.into_iter().find(|c| c.label() == label)
        };
        self.page = m
            .page
            .as_deref()
            .and_then(Page::from_id)
            .or_else(|| category().map(Page::of_category))
            .unwrap_or_default();
        self.query = m.query.clone();
        self.restored = m.drafts.clone();
        self.retention
            .restore_preview(m.retention_preview.as_deref());
    }
    pub fn memory(&self) -> SettingsMemory {
        let drafts = match &self.view {
            Some(v) => v
                .dirty_keys()
                .into_iter()
                .filter_map(|k| Some((k.to_owned(), v.item(k)?.draft.clone()?)))
                .collect(),
            None => self.restored.clone(),
        };
        SettingsMemory {
            page: Some(self.page.id().to_owned()),
            category: None,
            query: self.query.clone(),
            drafts,
            retention_preview: self.retention.preview_id(),
        }
    }

    /// Applies a `settings.read_effective` result: builds the view the first time (re-applying
    /// restored drafts), afterwards refreshes it keeping drafts (a moved revision with drafts
    /// becomes a visible conflict), or clears drafts after this screen's own save.
    pub fn loaded(&mut self, revision: i64, entries: &[SettingEntry]) {
        self.loading = false;
        self.error = None;
        match &mut self.view {
            None => {
                let mut view = SettingsView::new(
                    devworks_core::ports::storage::ConfigScope::Workspace,
                    revision,
                    entries,
                );
                for (k, v) in std::mem::take(&mut self.restored) {
                    let _ = view.edit(&k, v);
                }
                self.view = Some(view);
                // A save replayed at launch can answer before the launch's own read; its
                // follow-up read then builds the view and settles the save here.
                if self.after_save {
                    self.after_save = false;
                    self.saving = false;
                }
            }
            Some(view) if self.after_save => {
                // Edits made while the save or this read were pending are not part of what
                // was saved: re-apply them as drafts against the new revision.
                let submitted = std::mem::take(&mut self.submitted);
                let later: Vec<(&'static str, Value)> = view
                    .dirty_keys()
                    .into_iter()
                    .filter_map(|k| Some((k, view.item(k)?.draft.clone()?)))
                    .filter(|(k, v)| submitted.get(*k) != Some(v))
                    .collect();
                view.saved(revision, entries);
                for (k, v) in later {
                    let _ = if v.is_null() {
                        view.inherit(k)
                    } else {
                        view.edit(k, v).map(|_| ())
                    };
                }
                self.after_save = false;
                self.saving = false;
            }
            Some(view) => view.refresh(revision, entries),
        }
        self.buffers.clear();
        if let Some(view) = &mut self.view {
            view.set_query(&self.query);
        }
    }

    pub fn set_health(&mut self, key: &str, health: Health) {
        if let Some(v) = &mut self.view {
            v.set_health(key, health);
        }
    }

    /// Directory values to probe for health (configured values, not drafts).
    pub fn directories(&self) -> Vec<(&'static str, Value)> {
        let Some(view) = &self.view else {
            return Vec::new();
        };
        view.visible_all()
            .into_iter()
            .filter(|i| i.descriptor.kind == ValueKind::Directory)
            .map(|i| (i.descriptor.key, i.effective.clone()))
            .collect()
    }

    /// The whole screen: search and the page menu on the left, the page on the right. `host`
    /// draws the sections other screens own, in the same scrolled page.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        let full = ui.available_rect_before_wrap();
        let nav_width = 230.0_f32.min(full.width() * 0.35);
        let gap = 16.0;
        let left = egui::Rect::from_min_size(full.min, egui::vec2(nav_width, full.height()));
        let right = egui::Rect::from_min_max(
            egui::pos2(full.min.x + nav_width + gap, full.min.y),
            full.max,
        );
        ui.scope_builder(egui::UiBuilder::new().max_rect(left), |ui| {
            widgets::secondary_pane(ui, "Settings pages", |ui| self.nav(ui, actions));
        });
        ui.scope_builder(egui::UiBuilder::new().max_rect(right), |ui| {
            let searching = self.searching();
            let found;
            let (title, summary) = if searching {
                found = format!("Results for “{}”", self.query.trim());
                (found.as_str(), "Settings on every page.")
            } else {
                (self.page.title(), self.page.summary())
            };
            let mut st = (&mut *self, &mut *actions);
            widgets::pane(
                ui,
                widgets::Header {
                    title,
                    summary,
                    tabs: &[],
                    tab: 0,
                },
                &mut st,
                |ui, st| {
                    if searching {
                        if widgets::secondary_button(ui, "Clear search").clicked() {
                            st.0.set_query(String::new());
                        }
                    } else {
                        let label = format!("Help for {}", st.0.page.title());
                        let b = widgets::secondary_button(ui, "Help");
                        b.widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::Button, true, &label)
                        });
                        if b.clicked() {
                            st.1.push(SettingsAction::OpenHelp(st.0.help_topic().into()));
                        }
                    }
                },
                |ui, st, _| st.0.body(ui, online, st.1, host),
            );
        });
        ui.allocate_rect(full, egui::Sense::hover());
    }

    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// How many settings match the search, by page in menu order.
    fn matches(&self) -> BTreeMap<Page, Vec<&'static str>> {
        let mut out: BTreeMap<Page, Vec<&'static str>> = BTreeMap::new();
        for item in self.view.iter().flat_map(SettingsView::visible) {
            let key = item.descriptor.key;
            if let Some(page) = Page::of_setting(key) {
                out.entry(page).or_default().push(key);
            }
        }
        out
    }

    fn nav(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let mut query = self.query.clone();
        let r = ui.add(
            egui::TextEdit::singleline(&mut query)
                .hint_text("Search settings")
                .desired_width(f32::INFINITY),
        );
        r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Search settings"));
        if r.changed() {
            self.set_query(query);
        }
        ui.add_space(6.0);
        let searching = self.searching();
        let matches = self.matches();
        let mut pick = None;
        egui::ScrollArea::vertical()
            .id_salt("settings-menu")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut group = "";
                for page in Page::ALL {
                    let n = matches.get(&page).map_or(0, Vec::len);
                    // A search hides pages with no match; without one every page is listed.
                    if searching && n == 0 && self.view.is_some() {
                        continue;
                    }
                    if page.group() != group {
                        group = page.group();
                        ui.add_space(8.0);
                        widgets::caption(ui, group);
                    }
                    let text = if searching && n > 0 {
                        format!("{} · {n}", page.title())
                    } else {
                        page.title().to_owned()
                    };
                    let selected = !searching && self.page == page;
                    let r = ui.add_sized(
                        [ui.available_width(), ui.spacing().interact_size.y],
                        egui::Button::selectable(selected, text).right_text(""),
                    );
                    r.widget_info(|| {
                        let mut name = page.menu_label();
                        if searching {
                            name.push_str(&format!(", {n} found"));
                        }
                        egui::WidgetInfo::selected(egui::Role::Button, true, selected, name)
                    });
                    if r.clicked() {
                        pick = Some(page);
                    }
                }
            });
        if let Some(page) = pick {
            let loaded = self.page.router().is_some() && !searching;
            self.show(page);
            if page.router().is_some() && !loaded {
                actions.push(SettingsAction::OpenConnections);
            }
        }
    }

    fn body(
        &mut self,
        ui: &mut Ui,
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        if let Err(reason) = online {
            widgets::state_block(
                ui,
                &ViewState::Offline {
                    reason: reason.to_owned(),
                },
            );
            return;
        }
        let searching = self.searching();
        // The pages of provider records do not read the settings.
        let provider = self.page.router().is_some() && !searching;
        if !provider {
            if let Some(e) = &self.error {
                let state = if self.view.is_some() {
                    ViewState::Stale {
                        what: "settings".into(),
                    }
                } else {
                    ViewState::Failed {
                        what: "settings".into(),
                        error: e.clone(),
                    }
                };
                if widgets::state_block(ui, &state) == widgets::StateAction::Retry {
                    actions.push(SettingsAction::Reload);
                }
            }
            if self.view.is_none() {
                if self.error.is_none() {
                    widgets::state_block(
                        ui,
                        &ViewState::Loading {
                            what: "settings".into(),
                        },
                    );
                }
                return;
            }
            self.scope_row(ui);
        }
        if let Some((tone, text)) = &self.message {
            chip(ui, text.clone(), *tone);
        }
        self.conflict(ui);
        self.save_bar(ui, actions);
        if provider {
            let mut out = Vec::new();
            self.connections.status_ui(ui, &mut out);
            actions.extend(out.into_iter().map(SettingsAction::Connection));
        }
        ui.add_space(6.0);
        let salt = if searching {
            "settings-search".to_owned()
        } else {
            format!("settings-{}", self.page.id())
        };
        let mut scrolls = std::mem::take(&mut self.scrolls);
        let out = scrolls.area(&salt).show(ui, |ui| {
            // Leaves the scroll bar a margin of its own.
            ui.set_max_width(ui.available_width() - 14.0);
            if searching {
                self.results_ui(ui, actions);
            } else {
                self.page_ui(ui, online, actions, host);
            }
        });
        scrolls.record(&salt, out.state.clamped_offset().y);
        self.scrolls = scrolls;
    }

    fn results_ui(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let matches = self.matches();
        if matches.is_empty() {
            widgets::state_block(
                ui,
                &ViewState::Empty {
                    title: "No settings match".into(),
                    body: "Try another word, or clear the search.".into(),
                },
            );
        }
        for (page, keys) in matches {
            ui.horizontal(|ui| {
                widgets::section_title(ui, page.title(), "");
                let b = widgets::secondary_button(ui, "Go to page");
                b.widget_info(|| {
                    let name = format!("Go to {}", page.menu_label());
                    egui::WidgetInfo::labeled(egui::Role::Button, true, name)
                });
                if b.clicked() {
                    self.show(page);
                }
            });
            for key in keys {
                // Role instructions are edited in their own panel only.
                if pages::ROLE_KEYS.contains(&key) && !self.drafted(key) {
                    if let Some(d) = devworks_core::settings::catalog::descriptor(key) {
                        widgets::caption(ui, d.label);
                    }
                } else {
                    self.item_ui(ui, key, actions);
                    ui.add_space(8.0);
                }
            }
            ui.add_space(12.0);
        }
    }

    fn drafted(&self, key: &str) -> bool {
        self.view
            .as_ref()
            .and_then(|v| v.item(key))
            .is_some_and(Item::is_dirty)
    }

    fn page_ui(
        &mut self,
        ui: &mut Ui,
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        for (i, section) in self.page.sections().iter().enumerate() {
            if i > 0 {
                ui.add_space(12.0);
            }
            if !section.title.is_empty() {
                widgets::section_title(ui, section.title, "");
                ui.add_space(4.0);
            }
            for entry in section.entries {
                match entry {
                    Entry::Setting(key) => self.item_ui(ui, key, actions),
                    Entry::Panel(panel) => self.panel_ui(ui, *panel, online, actions, host),
                }
                ui.add_space(8.0);
            }
        }
    }

    fn panel_ui(
        &mut self,
        ui: &mut Ui,
        panel: Panel,
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        let mut open = |ui: &mut Ui, label: &str, action: SettingsAction| {
            if widgets::secondary_button(ui, label).clicked() {
                actions.push(action);
            }
        };
        match panel {
            Panel::Updates => open(ui, "App updates", SettingsAction::OpenUpdates),
            Panel::Notifications => open(
                ui,
                "Notification preferences",
                SettingsAction::OpenNotifications,
            ),
            Panel::AddOns => open(ui, "Add-ons", SettingsAction::OpenAddOns),
            Panel::Imports => open(ui, "Import work history", SettingsAction::OpenImports),
            Panel::Archives => open(
                ui,
                "Workspace backup and restore",
                SettingsAction::OpenWorkspaceArchives,
            ),
            Panel::Retention => open(
                ui,
                "Review operational retention",
                SettingsAction::OpenRetention,
            ),
            Panel::Router(view) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                let mut out = Vec::new();
                self.connections.ui(ui, view, now, &mut out);
                actions.extend(out.into_iter().map(SettingsAction::Connection));
            }
            Panel::AutoRubric => {
                use devworks_core::services::router::auto_routing::{RUBRIC, RUBRIC_VERSION};
                egui::CollapsingHeader::new(format!(
                    "DevWorks Auto rubric (version {RUBRIC_VERSION})"
                ))
                .show(ui, |ui| {
                    for (tier, description) in RUBRIC {
                        ui.label(format!("{tier} · {description}"));
                    }
                });
            }
            Panel::RolesAndSkills => {
                // A draft an earlier version left in a role's text box stays in view until it is
                // saved or discarded.
                for key in pages::ROLE_KEYS {
                    if self.drafted(key) {
                        self.item_ui(ui, key, actions);
                        ui.add_space(8.0);
                    }
                }
                host(ui, HostSection::Instructions(&mut self.instructions));
            }
            Panel::Web => {
                let settings = self.web_settings();
                let mut web = Vec::new();
                self.web.ui(ui, &settings, online, &mut web);
                actions.extend(web.into_iter().map(SettingsAction::Web));
            }
            Panel::McpServers => {
                let mut mcp = Vec::new();
                self.mcp.ui(ui, online.is_ok(), &mut mcp);
                actions.extend(mcp.into_iter().map(SettingsAction::Mcp));
            }
            Panel::IncomingMcp => {
                let mut incoming = Vec::new();
                self.incoming_mcp.ui(ui, online.is_ok(), &mut incoming);
                actions.extend(incoming.into_iter().map(SettingsAction::IncomingMcp));
            }
            Panel::Indexing => host(ui, HostSection::Indexing),
            Panel::ContainerHealth => self.container_status_ui(ui, actions),
            Panel::GitHubAccount => self.github_account_ui(ui, actions),
        }
    }

    fn github_account_ui(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        ui.heading("GitHub.com account");
        ui.label(
            "Verify the GitHub API credential saved above. Git uses its own transport credentials.",
        );
        if let Some(error) = &self.github_error {
            chip(ui, error.clone(), Tone::Bad);
        }
        if let Some(view) = &self.github_account {
            if let Some(host) = &view.api_host {
                ui.hyperlink_to(&host.0, "https://github.com");
            }
            if let Some(status) = &view.authorization_state {
                ui.label(format!("Authorization · {}", status.0));
            }
            if let Some(account) = &view.account {
                ui.hyperlink_to(
                    &account.login.0,
                    format!("https://github.com/{}", account.login.0),
                );
            }
            if let Some(scopes) = &view.granted_scopes {
                let scopes = scopes
                    .0
                    .iter()
                    .map(|scope| scope.0.as_str())
                    .collect::<Vec<_>>();
                ui.label(format!(
                    "Reported scopes · {}",
                    if scopes.is_empty() {
                        "None".into()
                    } else {
                        scopes.join(", ")
                    }
                ));
            } else if view.account.is_some() {
                ui.label("GitHub did not report token scopes.");
            }
            if let Some(error) = &view.failure {
                chip(ui, error.0.clone(), Tone::Bad);
            }
        }
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    !self.github_loading,
                    egui::Button::new("Read account status"),
                )
                .clicked()
            {
                actions.push(SettingsAction::ReadGithub);
            }
            if ui
                .add_enabled(
                    !self.github_busy && !self.saving,
                    egui::Button::new("Verify saved credential"),
                )
                .clicked()
            {
                actions.push(SettingsAction::ChangeGithub(AccountAction::Refresh));
            }
            if ui
                .add_enabled(
                    !self.github_busy
                        && self
                            .github_account
                            .as_ref()
                            .is_some_and(|view| view.account.is_some()),
                    egui::Button::new("Disconnect"),
                )
                .clicked()
            {
                actions.push(SettingsAction::ChangeGithub(AccountAction::Disconnect));
            }
        });
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            let input = ui.add(
                egui::TextEdit::singleline(&mut self.github_org_filter)
                    .hint_text("Organization filter (optional)")
                    .desired_width(220.0),
            );
            input.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "GitHub organization filter")
            });
            if input.changed() {
                self.github_repos_next_cursor = None;
            }
            let can_discover = !self.github_repos_loading
                && self
                    .github_account
                    .as_ref()
                    .is_some_and(|view| view.account.is_some());
            if ui
                .add_enabled(can_discover, egui::Button::new("Discover repositories"))
                .clicked()
            {
                actions.push(SettingsAction::DiscoverGithubRepositories(None));
            }
            if let Some(cursor) = &self.github_repos_next_cursor
                && ui
                    .add_enabled(can_discover, egui::Button::new("Next repositories"))
                    .clicked()
            {
                actions.push(SettingsAction::DiscoverGithubRepositories(Some(
                    cursor.clone(),
                )));
            }
        });
        for repo in &self.github_repositories {
            ui.horizontal_wrapped(|ui| {
                if let Some(url) = &repo.remote_url {
                    let clean = url.0.strip_suffix(".git").unwrap_or(&url.0);
                    let label =
                        widgets::github_link_label(clean).unwrap_or_else(|| repo.name.0.clone());
                    ui.hyperlink_to(label, clean);
                } else {
                    ui.label(&repo.name.0);
                }
            });
        }
    }

    fn container_status_ui(&self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Container runtime health").strong());
            if widgets::secondary_button(ui, "Refresh runtime status").clicked() {
                actions.push(SettingsAction::RefreshContainers);
            }
        });
        let selected = self
            .view
            .as_ref()
            .and_then(|view| view.item("containers.preferredRuntime"))
            .and_then(|item| item.effective.as_str())
            .unwrap_or("unavailable");
        let Some(capabilities) = &self.container_capabilities else {
            widgets::caption(
                ui,
                self.container_error
                    .as_deref()
                    .unwrap_or("Checking runtime health…"),
            );
            return;
        };
        let effective = capabilities.iter().find(|record| {
            record.engine_id.as_str() == selected && matches!(record.state, ItemState::Healthy)
        });
        widgets::caption(
            ui,
            format!(
                "Selected: {selected} · Effective: {}",
                effective.map_or("unavailable", |record| record.engine_id.as_str()),
            ),
        );
        for record in capabilities {
            let operations = record
                .capabilities
                .0
                .iter()
                .map(|name| name.0.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            widgets::caption(
                ui,
                format!(
                    "{} · {:?} · Operations: {}",
                    record.engine_id.as_str(),
                    record.state,
                    if operations.is_empty() {
                        "none qualified"
                    } else {
                        &operations
                    },
                ),
            );
            for diagnostic in &record.diagnostics.0 {
                widgets::caption(ui, diagnostic.message.0.clone());
            }
        }
    }

    /// The effective (saved) web settings the web section summarizes.
    pub fn web_settings(&self) -> WebSettings {
        let effective = |key: &str| {
            self.view
                .as_ref()
                .and_then(|v| v.item(key))
                .map(|i| i.effective.clone())
                .unwrap_or(Value::Null)
        };
        WebSettings {
            provider: effective(WEB_SEARCH_PROVIDER_KEY)
                .as_str()
                .filter(|p| *p != "none")
                .map(str::to_owned),
            credential_configured: effective(WEB_SEARCH_CREDENTIAL_KEY)
                .get("secretRef")
                .is_some(),
            allow_private: effective(WEB_FETCH_PRIVATE_KEY).as_bool().unwrap_or(false),
            max_redirects: effective(WEB_FETCH_MAX_REDIRECTS_KEY).as_i64(),
            timeout_ms: effective(WEB_TIMEOUT_KEY).as_i64(),
        }
    }

    fn scope_row(&self, ui: &mut Ui) {
        ui.horizontal_wrapped(|ui| {
            ui.label("Scope:");
            chip(ui, "Workspace", Tone::Accent);
            ui.add_enabled(false, egui::Button::new("Project…"))
                .on_disabled_hover_text(
                    "A project's repository base directory override is edited from All \
                     projects (select the project). Project-scope inheritance is enforced by the \
                     settings service.",
                );
            if let Some(v) = &self.view {
                widgets::caption(ui, format!("Revision {}", v.revision));
            }
        });
    }

    fn conflict(&self, ui: &mut Ui) {
        let Some(c) = self.view.as_ref().and_then(|v| v.conflict.clone()) else {
            return;
        };
        egui::Frame::new()
            .fill(theme::AMBER_BG)
            .stroke(egui::Stroke::new(1.0, theme::AMBER))
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(format!(
                        "Settings changed elsewhere (from revision {} to {}). Your unsaved changes are kept; review before saving again.",
                        c.previous_revision, c.current_revision
                    ))
                    .color(theme::AMBER),
                );
                if !c.changed.is_empty() {
                    ui.label(format!("Also changed: {}", c.changed.join(", ")));
                }
            });
    }

    fn save_bar(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let Some(view) = &mut self.view else { return };
        if !view.is_dirty() {
            return;
        }
        let buffers = &mut self.buffers;
        let secret_inputs = &mut self.secret_inputs;
        let n = view.dirty_keys().len();
        let blocked = view.has_blocking_issues();
        egui::Frame::new()
            .fill(theme::RAISED)
            .stroke(theme::line())
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!(
                        "{n} unsaved change{}",
                        if n == 1 { "" } else { "s" }
                    ));
                    if ui
                        .add_enabled_ui(self.secret_intake.is_none(), |ui| {
                            widgets::secondary_button(ui, "Discard all")
                        })
                        .inner
                        .clicked()
                    {
                        view.discard_all();
                        // Editor text (model lists) shows drafts too: drop it with them.
                        buffers.clear();
                        secret_inputs.clear();
                    }
                    if ui
                        .add_enabled(!self.validating, egui::Button::new("Validate"))
                        .clicked()
                    {
                        actions.push(SettingsAction::Validate);
                    }
                    let save = ui
                        .add_enabled(!blocked && !self.saving, egui::Button::new("Save changes"))
                        .on_disabled_hover_text(if blocked {
                            "Fix the highlighted values first."
                        } else if self.unconfirmed {
                            "The previous save is not confirmed yet."
                        } else {
                            "Saving…"
                        });
                    if save.clicked() {
                        actions.push(SettingsAction::Save);
                    }
                    if self.saving && !self.unconfirmed {
                        ui.add(egui::Spinner::new());
                    }
                });
            });
    }

    fn item_ui(&mut self, ui: &mut Ui, key: &'static str, actions: &mut Vec<SettingsAction>) {
        let Some(view) = &mut self.view else { return };
        let Some(item) = view.item(key).cloned() else {
            return;
        };
        let d = item.descriptor;
        let explained = self.explained.contains(key);
        let intake_pending = self.secret_intake.as_deref() == Some(key);
        let mut edit: Option<Value> = None;
        let mut inherit = false;
        let mut discard = false;
        egui::Frame::new()
            .fill(theme::BG)
            .stroke(if item.is_dirty() {
                egui::Stroke::new(1.0, theme::ACCENT)
            } else {
                theme::soft_line()
            })
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(d.label).strong());
                    let (text, tone) = status(&item);
                    chip(ui, text, tone);
                    if d.not_yet_active() {
                        chip(ui, "Not yet active", Tone::Attention);
                    }
                    if item.is_dirty() {
                        chip(ui, "Unsaved", Tone::Accent);
                    }
                });
                ui.label(RichText::new(d.description).color(theme::MUTED));
                let enabled = item.editable;
                ui.add_enabled_ui(enabled, |ui| {
                    if d.kind == ValueKind::SecretRef {
                        secrets::editor(
                            ui,
                            self.secret_inputs.entry(d.key).or_default(),
                            &item,
                            self.saving,
                            self.connections.secret_store.as_ref(),
                            actions,
                        );
                    } else {
                        edit = self_editor(ui, &mut self.buffers, &item, actions);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    widgets::caption(
                        ui,
                        format!(
                            "Effective: {} · Source: {}",
                            short(&item.effective),
                            source_label(&item.source)
                        ),
                    );
                    widgets::caption(ui, adoption_label(d.adoption));
                });
                health_line(ui, &item);
                for issue in &item.issues {
                    ui.label(RichText::new(&issue.message).color(if issue.blocking {
                        theme::RED
                    } else {
                        theme::AMBER
                    }));
                }
                if explained && item.chain.len() > 1 {
                    for layer in &item.chain {
                        widgets::caption(
                            ui,
                            format!("{}: {}", source_label(&layer.source), short(&layer.value)),
                        );
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    if item.is_dirty()
                        && ui
                            .add_enabled_ui(!intake_pending, |ui| {
                                widgets::secondary_button(
                                    ui,
                                    &format!("Discard change to {}", d.label),
                                )
                            })
                            .inner
                            .clicked()
                    {
                        discard = true;
                    }
                    if item.editable
                        && item.status == Status::Overridden
                        && ui
                            .add_enabled_ui(!intake_pending, |ui| {
                                widgets::secondary_button(
                                    ui,
                                    &format!("Reset {} to default", d.label),
                                )
                            })
                            .inner
                            .clicked()
                    {
                        inherit = true;
                    }
                    if widgets::secondary_button(ui, &format!("Explain source of {}", d.label))
                        .clicked()
                    {
                        actions.push(SettingsAction::Explain(key.to_owned()));
                    }
                });
            });
        if discard {
            view.discard(key);
            self.buffers.remove(key);
            self.secret_inputs.remove(key);
        } else if inherit {
            let _ = view.inherit(key);
            self.buffers.remove(key);
            self.secret_inputs.remove(key);
        } else if let Some(v) = edit {
            let _ = view.edit(key, v);
        }
    }

    /// The current drafts by key (what a validation or save would submit).
    pub fn drafts(&self) -> BTreeMap<String, Value> {
        self.view
            .as_ref()
            .map(|v| {
                v.dirty_keys()
                    .into_iter()
                    .filter_map(|k| Some((k.to_owned(), v.item(k)?.draft.clone()?)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Applies a chosen directory to its setting as a draft.
    pub fn choose(&mut self, key: &str, path: String) {
        if let Some(v) = &mut self.view {
            let _ = v.edit(key, json!(path));
        }
    }
}

fn self_editor(
    ui: &mut Ui,
    buffers: &mut HashMap<&'static str, String>,
    item: &Item,
    actions: &mut Vec<SettingsAction>,
) -> Option<Value> {
    let d = item.descriptor;
    let shown = item.shown().clone();
    let named = |r: egui::Response, typ: egui::Role| {
        let label = d.label.to_owned();
        let enabled = r.enabled();
        r.widget_info(|| egui::WidgetInfo::labeled(typ, enabled, label.clone()));
        r
    };
    match d.kind {
        ValueKind::Bool => {
            let mut v = shown.as_bool().unwrap_or(false);
            let r = ui.checkbox(&mut v, "Enabled");
            named(r, egui::Role::CheckBox).changed().then(|| json!(v))
        }
        ValueKind::Integer { min, max } => {
            let mut v = shown.as_i64().unwrap_or(min);
            let r = ui.add(egui::DragValue::new(&mut v).range(min..=max));
            named(r, egui::Role::SpinButton).changed().then(|| json!(v))
        }
        ValueKind::Choice(options) => {
            let current = shown.as_str().unwrap_or_default().to_owned();
            let mut picked = None;
            egui::ComboBox::from_id_salt(d.key)
                .selected_text(&current)
                .show_ui(ui, |ui| {
                    for o in options {
                        if ui.selectable_label(current == *o, *o).clicked() {
                            picked = Some(json!(o));
                        }
                    }
                })
                .response
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::ComboBox, true, d.label));
            picked
        }
        ValueKind::Directory => {
            let mut text = shown.as_str().unwrap_or_default().to_owned();
            let mut out = None;
            ui.horizontal(|ui| {
                let r = ui.add(
                    egui::TextEdit::singleline(&mut text)
                        .desired_width((ui.available_width() - 110.0).max(120.0)),
                );
                if named(r, egui::Role::TextInput).changed() {
                    out = Some(json!(text));
                }
                let label = format!("Choose directory for {}", d.label);
                let r = ui.button("Choose…").on_hover_text(&label);
                r.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, label.clone())
                });
                if r.clicked() {
                    actions.push(SettingsAction::ChooseDirectory(d.key.to_owned()));
                }
            });
            out
        }
        ValueKind::Instructions => {
            let mut text = shown.as_str().unwrap_or_default().to_owned();
            let r = ui.add(
                egui::TextEdit::multiline(&mut text)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY),
            );
            named(r, egui::Role::TextInput)
                .changed()
                .then(|| json!(text))
        }
        ValueKind::ModelList | ValueKind::ExecutableNames => {
            let buffer = buffers.entry(d.key).or_insert_with(|| {
                shown
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default()
            });
            let r = ui.add(
                egui::TextEdit::singleline(buffer)
                    .hint_text(if d.kind == ValueKind::ModelList {
                        "Model IDs, comma separated"
                    } else {
                        "Command names, comma separated"
                    })
                    .desired_width(f32::INFINITY),
            );
            named(r, egui::Role::TextInput).changed().then(|| {
                json!(
                    buffer
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                )
            })
        }
        ValueKind::ToolOverrides => {
            let mut choices = shown.as_object().cloned().unwrap_or_default();
            let mut changed = false;
            ui.collapsing("Built-in tools", |ui| {
                ui.horizontal(|ui| {
                    if ui.button("Select all").clicked() {
                        for tool in devworks_core::registry::all() {
                            choices.insert(format!("devworks/{}", tool.name), json!(true));
                        }
                        changed = true;
                    }
                    if ui.button("Deselect all").clicked() {
                        for tool in devworks_core::registry::all() {
                            choices.insert(format!("devworks/{}", tool.name), json!(false));
                        }
                        changed = true;
                    }
                });
                for tool in devworks_core::registry::all() {
                    let key = format!("devworks/{}", tool.name);
                    let mut selected = choices.get(&key).and_then(Value::as_bool).unwrap_or(true);
                    if ui.checkbox(&mut selected, tool.name).changed() {
                        choices.insert(key, json!(selected));
                        changed = true;
                    }
                }
            });
            ui.label("Package tools use exact capability IDs. Select external MCP tools in MCP & add-ons settings.");
            let mut remove = None;
            for (key, value) in &mut choices {
                if key.starts_with("devworks/") {
                    continue;
                }
                ui.horizontal(|ui| {
                    let mut selected = value.as_bool().unwrap_or(false);
                    if ui.checkbox(&mut selected, key.as_str()).changed() {
                        *value = json!(selected);
                        changed = true;
                    }
                    if ui.button("Remove").clicked() {
                        remove = Some(key.clone());
                    }
                });
            }
            if let Some(key) = remove {
                choices.remove(&key);
                changed = true;
            }
            let buffer = buffers.entry(d.key).or_default();
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(buffer).hint_text("package/id"));
                if ui.button("Add tool").clicked() && !buffer.is_empty() {
                    choices.insert(std::mem::take(buffer), json!(true));
                    changed = true;
                }
            });
            changed.then_some(Value::Object(choices))
        }
        ValueKind::PackageIndexSources => {
            // One row per source with its own location and key fields: a location (a directory
            // path may contain spaces) is never split from its key by a delimiter.
            let mut sources: Vec<(String, String)> = shown
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|s| {
                            (
                                s["location"].as_str().unwrap_or("").to_owned(),
                                s["publicKey"].as_str().unwrap_or("").to_owned(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            let mut changed = false;
            let mut remove = None;
            let labeled = |r: egui::Response, role: egui::Role, label: String| {
                r.widget_info(|| egui::WidgetInfo::labeled(role, true, label.clone()));
                r
            };
            for (n, (location, key)) in sources.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(location)
                            .hint_text("https://… or /absolute/directory")
                            .desired_width((ui.available_width() - 360.0).max(160.0)),
                    );
                    let label = format!("{} {} location", d.label, n + 1);
                    changed |= labeled(r, egui::Role::TextInput, label).changed();
                    let r = ui.add(
                        egui::TextEdit::singleline(key)
                            .hint_text("Publisher key (64 hex digits)")
                            .desired_width(240.0),
                    );
                    let label = format!("{} {} key", d.label, n + 1);
                    changed |= labeled(r, egui::Role::TextInput, label).changed();
                    let label = format!("Remove {} {}", d.label, n + 1);
                    if labeled(ui.button("Remove"), egui::Role::Button, label).clicked() {
                        remove = Some(n);
                    }
                });
            }
            if let Some(n) = remove {
                sources.remove(n);
                changed = true;
            }
            let label = format!("Add {}", d.label);
            if labeled(ui.button("Add source"), egui::Role::Button, label).clicked() {
                sources.push((String::new(), String::new()));
                changed = true;
            }
            changed.then(|| {
                json!(
                    sources
                        .iter()
                        .map(|(l, k)| json!({"location": l, "publicKey": k}))
                        .collect::<Vec<_>>()
                )
            })
        }
        // Shown only: a connection's credential needs the secret intake, which this list does not
        // offer yet. Connections are changed through the settings operations.
        ValueKind::PackageConnections => {
            let connections = shown.as_array().cloned().unwrap_or_default();
            if connections.is_empty() {
                ui.label("No connections.");
            }
            for c in connections {
                ui.label(format!(
                    "{}: {} (endpoint {}, {})",
                    c["name"].as_str().unwrap_or(""),
                    c["baseUrl"].as_str().unwrap_or(""),
                    c["endpointId"].as_str().unwrap_or(""),
                    if c.get("credential").is_some() {
                        "credential in the secret store"
                    } else {
                        "no credential"
                    }
                ));
            }
            None
        }
        // Secret input uses the dedicated transient native-intake editor in item_ui.
        ValueKind::SecretRef => None,
    }
}

fn status(item: &Item) -> (&'static str, Tone) {
    match item.status {
        Status::Default => ("Default", Tone::Neutral),
        Status::Inherited => ("Inherited", Tone::Neutral),
        Status::Overridden => ("Configured", Tone::Accent),
        Status::Enforced => ("Enforced by DevWorks", Tone::Good),
        Status::WorkspaceOnly => ("Workspace only", Tone::Neutral),
    }
}

fn source_label(s: &Source) -> String {
    match s {
        Source::Workspace { revision } => format!("Workspace (revision {revision})"),
        Source::Project { revision } => format!("Project (revision {revision})"),
        Source::Repository { revision } => format!("Repository (revision {revision})"),
        other => other.label().to_owned(),
    }
}

fn adoption_label(a: Adoption) -> &'static str {
    match a {
        Adoption::Immediate => "Applies immediately",
        Adoption::NextSafeStep => "Running agents adopt it at their next safe step",
        Adoption::NextAdmission => "Applies at the next admission decision",
        Adoption::NewClonesOnly => {
            "Used for new clones only; existing repositories keep their paths"
        }
    }
}

fn health_line(ui: &mut Ui, item: &Item) {
    let relevant =
        item.descriptor.kind == ValueKind::Directory || item.descriptor.key == KEEP_AWAKE;
    if !relevant {
        return;
    }
    let (text, tone) = match &item.health {
        Health::NotChecked => ("Runtime health: not checked yet".to_owned(), Tone::Neutral),
        Health::Available => ("Runtime health: available".to_owned(), Tone::Good),
        Health::Unavailable(why) => (
            format!("Runtime health: unavailable — {why}"),
            Tone::Attention,
        ),
    };
    chip(ui, text, tone);
}

fn short(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    let first = s.lines().next().unwrap_or_default();
    if first.chars().count() > 80 || s.lines().count() > 1 {
        format!("{}…", first.chars().take(80).collect::<String>())
    } else {
        first.to_owned()
    }
}

/// `SettingsView` exposes visible items for the current filter; health checks need every item.
trait VisibleAll {
    fn visible_all(&self) -> Vec<&Item>;
}
impl VisibleAll for SettingsView {
    fn visible_all(&self) -> Vec<&Item> {
        devworks_core::settings::catalog::catalog()
            .iter()
            .filter_map(|d| self.item(d.key))
            .collect()
    }
}
