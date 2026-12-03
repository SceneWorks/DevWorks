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
use crate::units;
use crate::web_panel::{WebAction, WebPanel, WebSettings};
use crate::widgets::{self, Tone, ViewState, chip};
use devworks_core::protocol::records::{
    AccountAction, ContainerCapability, GithubAccountState, ItemState, RepositoryRecord,
    SettingEntry,
};
use devworks_core::settings::catalog::{
    Category, ValueKind, WEB_SEARCH_CREDENTIAL_KEY, WEB_SEARCH_PROVIDER_KEY,
};
use devworks_core::settings::view::{Health, Item, SettingsView, Status};
use eframe::egui::{self, RichText, Ui};
use pages::{Entry, Page, Panel};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
pub mod archives;
pub mod pages;
mod panels;
pub(crate) mod retention;
pub(crate) mod rows;
mod secrets;
pub(crate) mod text;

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
    /// What became of the other parts of the last save, by name.
    parts: BTreeMap<String, (Tone, String)>,
    /// The indexing sources were sent from here: their outcome is still to be told.
    pub(crate) sources_sent: bool,
    /// The height the save bar took, kept free below the scrolled page.
    footer: f32,
    pub page: Page,
    pub query: String,
    pub(crate) retention: retention::Panel,
    pub(crate) archives: archives::Panel,
    /// Drafts restored from the previous launch, applied once the view loads.
    pub restored: BTreeMap<String, Value>,
    pub explained: BTreeSet<String>,
    pub scrolls: crate::virtual_list::Scrolls,
    /// The settings whose details are open.
    open: BTreeSet<&'static str>,
    /// What is typed in the editors that do not show their value as it is stored, by setting.
    buffers: HashMap<&'static str, String>,
    numbers: HashMap<&'static str, units::Entry>,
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

/// How far one part of the save is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Saved,
    Unsaved,
    /// Sent, without an outcome yet.
    Running,
    /// Its outcome is not known until Confirm outcomes finds it.
    Unconfirmed,
}
impl Part {
    pub fn of<T: crate::edit::Fields>(edit: &crate::edit::Edit<T>) -> Self {
        match (edit.is_pending(), edit.is_dirty()) {
            (true, _) if edit.problem().is_some() => Self::Unconfirmed,
            (true, _) => Self::Running,
            (false, true) => Self::Unsaved,
            (false, false) => Self::Saved,
        }
    }
}

/// A section Settings shows that another screen owns: it draws it in the space Settings gives.
pub enum HostSection<'a> {
    /// The repository indexing sources, as rows below others when `divided`.
    Indexing { divided: bool },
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
    /// Saves every unsaved change Settings shows.
    Save,
    DiscardAll,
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
        if self.page != page {
            self.forget_successes();
        }
        self.page = page;
        self.set_query(String::new());
    }
    fn set_query(&mut self, query: String) {
        self.query = query;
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
        self.connections.restore_models(&m.models);
        self.incoming_mcp.listener = m.listener.clone().map(crate::edit::Edit::restored);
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
            models: self.connections.model_memory(),
            listener: self
                .incoming_mcp
                .listener
                .clone()
                .filter(crate::edit::Edit::is_unsaved),
            index_sources: None,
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
        view.items()
            .iter()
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
        sources: Part,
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
                |ui, st, _| st.0.body(ui, online, sources, st.1, host),
            );
        });
        ui.allocate_rect(full, egui::Sense::hover());
    }

    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// How many settings match the search, by page in menu order.
    fn matches(&self) -> BTreeMap<Page, Vec<&'static str>> {
        let query = self.query.to_lowercase();
        let terms: Vec<&str> = query.split_whitespace().collect();
        let mut out: BTreeMap<Page, Vec<&'static str>> = BTreeMap::new();
        for item in self.view.iter().flat_map(SettingsView::items) {
            let d = item.descriptor;
            let Some(page) = Page::of_setting(d.key) else {
                continue;
            };
            let words = [
                d.key,
                text::label(d),
                text::line(d.key),
                d.label,
                d.description,
                page.title(),
            ];
            let words = words.join(" ").to_lowercase();
            if terms.iter().all(|t| words.contains(t)) {
                out.entry(page).or_default().push(d.key);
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
        sources: Part,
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
        }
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
        // The bar stands below the page, so nothing moves under the pointer when it appears.
        let height = (ui.available_height() - self.footer).max(60.0);
        let area = scrolls.area(&salt).max_height(height);
        let out = area.show(ui, |ui| {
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
        let footer = ui.scope(|ui| self.footer_ui(ui, sources, actions));
        let footer = footer.response.rect.height();
        let footer = if footer > 0.0 {
            footer + ui.spacing().item_spacing.y
        } else {
            0.0
        };
        if (footer - self.footer).abs() > 0.5 {
            self.footer = footer;
            ui.ctx()
                .request_discard("the save bar of Settings changed its height");
        }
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
            self.rows_ui(ui, &keys, actions);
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
            if section.title == pages::ADVANCED {
                self.advanced_ui(ui, section.entries, online, actions, host);
                continue;
            }
            if !section.title.is_empty() {
                let note = match section.title {
                    pages::FIXED => "DevWorks always does this. It cannot be changed.",
                    _ => "",
                };
                widgets::section_title(ui, section.title, note);
                ui.add_space(4.0);
            }
            self.entries_ui(ui, section.entries, online, actions, host);
        }
    }

    /// The settings few people change, folded until one of them has an unsaved change.
    fn advanced_ui(
        &mut self,
        ui: &mut Ui,
        entries: &'static [Entry],
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        let items = || {
            let view = self.view.as_ref();
            entries.iter().filter_map(move |e| match e {
                Entry::Setting(key) => view?.item(key),
                Entry::Panel(_) => None,
            })
        };
        let unsaved = items().any(Item::is_dirty);
        let changed = items().filter(|i| i.status == Status::Overridden).count();
        let mut title = format!("{} · {}", pages::ADVANCED, entries.len());
        if changed > 0 {
            title.push_str(&format!(", {changed} changed"));
        }
        egui::CollapsingHeader::new(RichText::new(title).size(15.0).color(theme::TEXT))
            .id_salt(("advanced", self.page.id()))
            .open(unsaved.then_some(true))
            .show_unindented(ui, |ui| {
                self.entries_ui(ui, entries, online, actions, host);
            });
    }

    /// Draws the settings and links that follow each other as the rows of one group, and every
    /// other panel by itself.
    fn entries_ui(
        &mut self,
        ui: &mut Ui,
        entries: &'static [Entry],
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        let is_row = |e: &Entry| match e {
            Entry::Setting(_) => true,
            Entry::Panel(p) => p.is_row(),
        };
        for group in entries.chunk_by(|a, b| is_row(a) && is_row(b)) {
            if let [Entry::Panel(panel)] = group
                && !panel.is_row()
            {
                self.panel_ui(ui, *panel, online, actions, host);
            } else {
                widgets::row_group(ui, |ui| {
                    for (i, entry) in group.iter().enumerate() {
                        match entry {
                            Entry::Setting(key) => self.item_ui(ui, key, i > 0, actions),
                            Entry::Panel(p) => {
                                self.panel_rows_ui(ui, *p, i > 0, online, actions, host);
                            }
                        }
                    }
                });
            }
            ui.add_space(8.0);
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
        match panel {
            Panel::Router(view) => {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                let mut out = Vec::new();
                self.connections.ui(ui, view, now, &mut out);
                actions.extend(out.into_iter().map(SettingsAction::Connection));
            }
            Panel::RolesAndSkills => {
                // A draft an earlier version left in a role's text box stays in view until it is
                // saved or discarded.
                let drafted: Vec<&'static str> = pages::ROLE_KEYS
                    .into_iter()
                    .filter(|k| self.drafted(k))
                    .collect();
                if !drafted.is_empty() {
                    self.rows_ui(ui, &drafted, actions);
                    ui.add_space(8.0);
                }
                host(ui, HostSection::Instructions(&mut self.instructions));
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
            // Drawn as rows.
            _ => {}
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
        }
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
                        let names: Vec<&str> = c
                        .changed
                        .iter()
                        .filter_map(|k| devworks_core::settings::catalog::descriptor(k))
                        .map(text::label)
                        .collect();
                    ui.label(format!("Also changed: {}", names.join(", ")));
                }
            });
    }

    /// What is unsaved outside the settings themselves, with the page it is on.
    fn parts(&self, sources: Part) -> Vec<(Page, Part)> {
        let models = self.connections.unsaved_models();
        let mut parts: Vec<(Page, Part)> =
            models.map(|(_, e)| (Page::Models, Part::of(e))).collect();
        parts.push((Page::Repositories, sources));
        if let Some(edit) = &self.incoming_mcp.listener {
            parts.push((Page::Mcp, Part::of(edit)));
        }
        parts.retain(|(_, p)| *p != Part::Saved);
        parts
    }

    /// Below the scrolled page: what became of the last save, what changed elsewhere, and
    /// everything that is unsaved, whatever page it is on.
    fn footer_ui(&mut self, ui: &mut Ui, sources: Part, actions: &mut Vec<SettingsAction>) {
        let settings = self.view.as_ref().map_or(0, |v| v.dirty_keys().len());
        let parts = self.parts(sources);
        let count = settings + parts.len();
        if count == 0 && self.message.is_none() && self.parts.is_empty() {
            return;
        }
        ui.add_space(6.0);
        if let Some((tone, text)) = &self.message {
            chip(ui, text.clone(), *tone);
        }
        // One line for each kind of outcome, however many models were saved together.
        for tone in [Tone::Good, Tone::Attention, Tone::Bad] {
            let said = self.parts.values().filter(|(t, _)| *t == tone);
            let said: Vec<&str> = said.map(|(_, text)| text.as_str()).collect();
            let (first, more) = said.split_at(said.len().min(4));
            if !first.is_empty() {
                let mut text = first.join(" ");
                if !more.is_empty() {
                    text.push_str(&format!(" And {} more.", more.len()));
                }
                chip(ui, text, tone);
            }
        }
        self.conflict(ui);
        if count == 0 {
            return;
        }
        let blocked = self
            .view
            .as_ref()
            .is_some_and(SettingsView::has_blocking_issues);
        let can_save = (settings > 0 && !blocked && !self.saving)
            || parts.iter().any(|(_, p)| *p == Part::Unsaved);
        let running =
            (self.saving && !self.unconfirmed) || parts.iter().any(|(_, p)| *p == Part::Running);
        let mut pages: Vec<Page> = parts.iter().map(|(page, _)| *page).collect();
        let keys = self.view.iter().flat_map(SettingsView::dirty_keys);
        pages.extend(keys.filter_map(Page::of_setting));
        pages.sort_unstable();
        pages.dedup();
        egui::Frame::new()
            .fill(theme::RAISED)
            .stroke(theme::line())
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    let changes = if count == 1 { "change" } else { "changes" };
                    ui.label(format!("{count} unsaved {changes} on"));
                    for page in pages {
                        if page == self.page && !self.searching() {
                            ui.label(page.title());
                            continue;
                        }
                        let r = ui.link(page.title());
                        let name = format!("Go to {}", page.menu_label());
                        if widgets::named(r, egui::Role::Link, name).clicked() {
                            self.show(page);
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    // A button that does not fit goes to the next line whole.
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                    let save = ui
                        .add_enabled(can_save, egui::Button::new("Save changes"))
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
                    if settings > 0 {
                        let b = egui::Button::new("Validate");
                        if ui.add_enabled(!self.validating, b).clicked() {
                            actions.push(SettingsAction::Validate);
                        }
                    }
                    let discard = self.secret_intake.is_none();
                    if widgets::named_button(ui, discard, "Discard all", "Discard all") {
                        actions.push(SettingsAction::DiscardAll);
                    }
                    if running {
                        ui.add(egui::Spinner::new());
                    }
                });
            });
    }

    /// Clears every edit the bar counts, except one whose outcome is open.
    pub fn discard_all(&mut self) {
        // Settings whose save is running, or not confirmed, stay what they are.
        if !self.saving {
            if let Some(view) = &mut self.view {
                view.discard_all();
            }
            // Editor text (model lists) shows drafts too: drop it with them.
            self.buffers.clear();
            self.numbers.clear();
            self.secret_inputs.clear();
            self.message = None;
        }
        self.connections.discard_models();
        if let Some(edit) = &mut self.incoming_mcp.listener {
            edit.discard();
        }
        self.parts.clear();
    }

    /// Drops what the last save told about what it saved. Why something is not saved stays until
    /// that is sent again or discarded.
    pub(crate) fn forget_successes(&mut self) {
        let done = |tone: &Tone| matches!(tone, Tone::Good | Tone::Neutral);
        self.message.take_if(|(tone, _)| done(tone));
        self.parts.retain(|_, (tone, _)| !done(tone));
    }
    /// What became of one part of the save, besides the settings themselves.
    pub(crate) fn part_saved(&mut self, name: &str, outcome: Result<(), bool>) {
        let said = match outcome {
            Ok(()) => (Tone::Good, format!("{name} saved.")),
            Err(true) => (
                Tone::Attention,
                format!("{name}: not yet confirmed. Use Confirm outcomes to check again."),
            ),
            Err(false) => (Tone::Bad, format!("{name} not saved.")),
        };
        self.parts.insert(name.to_owned(), said);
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
