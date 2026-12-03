//! Search over every page of Settings: the settings, the panels, and the provider connections,
//! models and MCP servers people have. A setting is changed in its result; everything else opens
//! on its page.
use super::*;
use crate::paged::Paged;
use devworks_core::protocol::records::{McpServer, McpTransport};
use devworks_core::protocol::{ProjectId, wire_name};

/// One result.
pub(super) enum Found {
    Setting(&'static str),
    Thing(Thing),
}

/// Something that is opened on its page.
#[derive(Clone)]
pub(super) struct Thing {
    title: String,
    caption: String,
    target: Target,
}

/// What to show once its page is open.
#[derive(Clone)]
enum Target {
    /// A row or section of the page, by its title.
    Titled,
    /// A row of the page, by the ID of its record.
    Record(String),
    Model(String),
    Server(Option<ProjectId>, devworks_core::protocol::Id),
}

/// The MCP servers search looks through: the workspace's, and those of the current project.
#[derive(Default)]
pub struct Servers {
    pub(crate) workspace: Paged<McpServer>,
    pub(crate) project: Option<(ProjectId, Paged<McpServer>)>,
}
impl Servers {
    /// The list of one scope (`None`: the workspace).
    pub(crate) fn of(&mut self, project: Option<&ProjectId>) -> Option<&mut Paged<McpServer>> {
        match (project, &mut self.project) {
            (None, _) => Some(&mut self.workspace),
            (Some(id), Some((of, list))) if id == of => Some(list),
            (Some(_), _) => None,
        }
    }
}

/// Whether every word of a query is in a text.
struct Query(Vec<String>);
impl Query {
    fn finds(&self, words: &[&str]) -> bool {
        let words = words.join(" ").to_lowercase();
        self.0.iter().all(|t| words.contains(t.as_str()))
    }
}

impl SettingsScreen {
    pub(crate) fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// What matches the search, by page in menu order.
    pub(super) fn found(&self) -> BTreeMap<Page, Vec<Found>> {
        let mut out: BTreeMap<Page, Vec<Found>> = BTreeMap::new();
        if !self.searching() {
            return out;
        }
        let terms = self.query.split_whitespace().map(str::to_lowercase);
        let query = Query(terms.collect());
        for item in self.view.iter().flat_map(SettingsView::items) {
            let d = item.descriptor;
            let Some(page) = Page::of_setting(d.key) else {
                continue;
            };
            let (label, line) = (text::label(d), text::line(d.key));
            let words = [d.key, label, line, d.label, d.description, page.title()];
            if !query.finds(&words) {
                continue;
            }
            // The Roles and skills panel edits the role instructions.
            let found = if pages::ROLE_KEYS.contains(&d.key) && !item.is_dirty() {
                let role = AgentRole::ALL
                    .into_iter()
                    .find(|r| r.instructions_key() == d.key);
                Found::Thing(Thing {
                    title: role
                        .map_or(label, crate::instructions_ops::role_title)
                        .into(),
                    caption: line.into(),
                    target: Target::Titled,
                })
            } else {
                Found::Setting(d.key)
            };
            out.entry(page).or_default().push(found);
        }
        let mut add = |page: Page, words: &[&str], title: &str, caption: &str, target: Target| {
            let of_page = [page.title(), title, caption];
            if query.finds(&[words, of_page.as_slice()].concat()) {
                out.entry(page).or_default().push(Found::Thing(Thing {
                    title: title.to_owned(),
                    caption: caption.to_owned(),
                    target,
                }));
            }
        };
        for page in Page::ALL {
            for entry in page.sections().iter().flat_map(|s| s.entries) {
                if let Entry::Panel(panel) = entry {
                    for (title, caption) in panels::things(*panel) {
                        add(page, &[], title, caption, Target::Titled);
                    }
                }
            }
        }
        let providers = &self.connections;
        for c in &providers.connections.items {
            let kind = crate::connections_screen::profile_label(&wire_name(&c.profile));
            let endpoint = c.endpoint.as_ref().map_or("", |e| e.0.as_str());
            let words = [c.id.as_str(), endpoint];
            let target = Target::Record(c.id.as_str().to_owned());
            add(Page::Connections, &words, &c.name.0, kind, target);
        }
        for m in &providers.catalog.items {
            let (id, upstream) = (m.id.as_str(), m.upstream_model_id.0.as_str());
            let kind = crate::connections_screen::profile_label(&wire_name(&m.endpoint_profile));
            // The connection tells models apart that a provider names alike.
            let mut connections = providers.connections.items.iter();
            let bound = connections.find(|c| Some(&c.id) == m.connection_id.as_ref());
            let from = bound.map_or(kind, |c| c.name.0.as_str());
            let caption = format!("{upstream} · {from}");
            let target = Target::Model(id.to_owned());
            add(Page::Models, &[id], &m.display_name.0, &caption, target);
        }
        for m in &providers.decision_models.items {
            let (id, name) = (m.id.as_str(), &m.display_name.0);
            let target = Target::Record(id.to_owned());
            add(Page::Embeddings, &[], name, id, target);
        }
        for s in providers
            .embedding_spaces
            .page()
            .iter()
            .flat_map(|p| &p.items.0)
        {
            let model = &s.upstream_model_id.0;
            let target = Target::Record(s.id.as_str().to_owned());
            add(Page::Embeddings, &[], &s.name.0, model, target);
        }
        let workspace = self.servers.workspace.items.iter().map(|s| (None, s));
        let project = self.servers.project.iter().flat_map(|(id, list)| {
            let scope = Some(id.clone());
            list.items.iter().map(move |s| (scope.clone(), s))
        });
        for (scope, server) in workspace.chain(project) {
            let name = scope.as_ref().map(|id| {
                let mut known = self.mcp.projects.iter();
                let project = known.find(|p| &p.id == id);
                project.map_or(id.0.as_str(), |p| p.name.0.as_str())
            });
            let endpoint = match &server.configuration {
                Some(McpTransport::Http { endpoint, .. }) => endpoint.0.as_str(),
                Some(McpTransport::Stdio { process }) => process.executable_ref.as_str(),
                None => "",
            };
            let caption = format!("MCP server · {}", name.unwrap_or("Workspace"));
            let target = Target::Server(scope, server.id.clone());
            add(Page::Mcp, &[endpoint], &server.name.0, &caption, target);
        }
        out
    }

    /// The lists search looks through that are not there yet, and those that failed.
    fn unread(&self) -> (Vec<&'static str>, Vec<String>) {
        fn look<T>(
            name: &'static str,
            list: &Paged<T>,
            unread: &mut (Vec<&'static str>, Vec<String>),
        ) {
            if list.loading() {
                unread.0.push(name);
            } else if let Some(e) = &list.error {
                unread.1.push(format!("{name}: {e}"));
            } else if !list.loaded {
                unread.0.push(name);
            }
        }
        let mut unread = (Vec::new(), Vec::new());
        match (&self.view, &self.error) {
            (_, Some(e)) => unread.1.push(format!("settings: {e}")),
            (None, None) => unread.0.push("settings"),
            (Some(_), None) => {}
        }
        look(
            "provider connections",
            &self.connections.connections,
            &mut unread,
        );
        look("models", &self.connections.catalog, &mut unread);
        look(
            "decision models",
            &self.connections.decision_models,
            &mut unread,
        );
        let spaces = &self.connections.embedding_spaces.spaces;
        look("embedding spaces", spaces, &mut unread);
        look(
            "workspace MCP servers",
            &self.servers.workspace,
            &mut unread,
        );
        if let Some((_, list)) = &self.servers.project {
            look("project MCP servers", list, &mut unread);
        }
        unread
    }

    pub(super) fn results_ui(
        &mut self,
        ui: &mut Ui,
        found: &BTreeMap<Page, Vec<Found>>,
        actions: &mut Vec<SettingsAction>,
    ) {
        let (loading, failed) = self.unread();
        // Its line is always there: a read that comes and goes must not move the results.
        widgets::caption(
            ui,
            if loading.is_empty() {
                " ".to_owned()
            } else {
                format!("Still reading: {}.", loading.join(", "))
            },
        );
        let spaces = self.connections.embedding_spaces.page();
        if spaces.is_some_and(|p| p.has_more) {
            widgets::caption(
                ui,
                "Only the first embedding spaces are searched. Their page lists the others.",
            );
        }
        if !failed.is_empty() {
            ui.horizontal_wrapped(|ui| {
                let text = format!(
                    "Not searched, because it could not be read: {}",
                    failed.join("; ")
                );
                chip(ui, text, Tone::Bad);
                if widgets::secondary_button(ui, "Read again").clicked() {
                    self.search_read = false;
                }
            });
        }
        if found.is_empty() && loading.is_empty() {
            widgets::state_block(
                ui,
                &ViewState::Empty {
                    title: "Nothing in Settings matches".into(),
                    body: "Try another word, or clear the search.".into(),
                },
            );
        }
        let mut chosen = None;
        for (page, results) in found {
            let mut titles: BTreeMap<&str, usize> = BTreeMap::new();
            for result in results {
                if let Found::Thing(thing) = result {
                    *titles.entry(&thing.title).or_default() += 1;
                }
            }
            ui.push_id(page.id(), |ui| {
                ui.horizontal(|ui| {
                    widgets::section_title(ui, page.title(), "");
                    let name = format!("Go to {}", page.menu_label());
                    if widgets::named_button(ui, true, "Go to page", &name) {
                        self.open_page(*page, actions);
                    }
                });
                widgets::row_group(ui, |ui| {
                    for (i, result) in results.iter().enumerate() {
                        match result {
                            Found::Setting(key) => self.item_ui(ui, key, i > 0, actions),
                            Found::Thing(thing) => {
                                let alike = titles[thing.title.as_str()] > 1;
                                let shown =
                                    ui.push_id(i, |ui| thing_ui(ui, *page, thing, i > 0, alike));
                                if shown.inner {
                                    chosen = Some((*page, thing.clone()));
                                }
                            }
                        }
                    }
                });
            });
            ui.add_space(12.0);
        }
        // After the results, so none of them is taken for the row to show.
        if let Some((page, thing)) = chosen {
            self.show_thing(page, thing, actions);
        }
    }

    fn show_thing(&mut self, page: Page, thing: Thing, actions: &mut Vec<SettingsAction>) {
        self.open_page(page, actions);
        self.wanted = Some(match thing.target {
            Target::Titled => thing.title,
            Target::Record(id) => id,
            Target::Model(id) => {
                self.connections.show_model(&id);
                id
            }
            Target::Server(project, id) => {
                let mut mcp = Vec::new();
                self.mcp.show(project, &id, &mut mcp);
                actions.extend(mcp.into_iter().map(SettingsAction::Mcp));
                id.as_str().to_owned()
            }
        });
    }

    /// Shows `page`, reading the provider records it shows.
    pub(super) fn open_page(&mut self, page: Page, actions: &mut Vec<SettingsAction>) {
        let shown = self.page.router().is_some() && !self.searching();
        self.show(page);
        if page.router().is_some() && !shown {
            actions.push(SettingsAction::OpenConnections);
        }
    }
}

/// Draws a result that opens on its page. Answers whether to show it. One of several with the
/// same title is named with its caption.
fn thing_ui(ui: &mut Ui, page: Page, thing: &Thing, divided: bool, alike: bool) -> bool {
    let row = widgets::Row {
        title: &thing.title,
        caption: &thing.caption,
        divided,
        ..Default::default()
    };
    let mut name = format!("Show {}", thing.title);
    if alike {
        name.push_str(&format!(" ({})", thing.caption));
    }
    name.push_str(&format!(" in {}", page.menu_label()));
    let mut show = false;
    row.show_button(ui, "Show", &name, || show = true);
    show
}
