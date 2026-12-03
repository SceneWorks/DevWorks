//! The panels that stand as rows among the settings of their page: ways to other screens, the
//! GitHub account, the container runtimes, web tests and the indexing sources.
use super::*;
use devworks_core::protocol::wire_name;
use widgets::named_button;

impl Panel {
    /// Whether the panel draws rows of its own, in one group with the settings around it.
    pub(super) fn is_row(self) -> bool {
        link(self).is_some()
            || matches!(
                self,
                Self::AutoRubric
                    | Self::Web
                    | Self::Indexing
                    | Self::ContainerHealth
                    | Self::GitHubAccount
            )
    }
}

/// A panel that is a way to another screen: its title, what is there and where it goes.
fn link(panel: Panel) -> Option<(&'static str, &'static str, SettingsAction)> {
    Some(match panel {
        Panel::Updates => (
            "App updates",
            "Check the release channel and review an update before it installs.",
            SettingsAction::OpenUpdates,
        ),
        Panel::Notifications => (
            "Notification preferences",
            "Choose what DevWorks tells you about, and how.",
            SettingsAction::OpenNotifications,
        ),
        Panel::AddOns => (
            "Add-ons",
            "Install packs, and review what they may do.",
            SettingsAction::OpenAddOns,
        ),
        Panel::Archives => (
            "Workspace backup and restore",
            "Make a backup now, or restore one.",
            SettingsAction::OpenWorkspaceArchives,
        ),
        Panel::Imports => (
            "Import work history",
            "Bring selected work in from another tracker.",
            SettingsAction::OpenImports,
        ),
        Panel::Retention => (
            "Operational retention",
            "Review old operational records before they are removed.",
            SettingsAction::OpenRetention,
        ),
        _ => return None,
    })
}

/// What the closures of a row work on.
type Work<'a> = (&'a mut SettingsScreen, &'a mut Vec<SettingsAction>);

impl SettingsScreen {
    pub(super) fn panel_rows_ui(
        &mut self,
        ui: &mut Ui,
        panel: Panel,
        divided: bool,
        online: Result<(), &str>,
        actions: &mut Vec<SettingsAction>,
        host: &mut dyn FnMut(&mut Ui, HostSection<'_>),
    ) {
        match panel {
            Panel::AutoRubric => self.rubric_ui(ui, divided, actions),
            Panel::Web => {
                let settings = self.web_settings();
                let mut web = Vec::new();
                self.web.rows_ui(ui, divided, &settings, online, &mut web);
                actions.extend(web.into_iter().map(SettingsAction::Web));
            }
            Panel::Indexing => host(ui, HostSection::Indexing { divided }),
            Panel::ContainerHealth => self.containers_ui(ui, divided, actions),
            Panel::GitHubAccount => {
                self.github_account_ui(ui, divided, actions);
                self.github_repositories_ui(ui, actions);
            }
            _ => {
                if let Some((title, caption, action)) = link(panel) {
                    let row = widgets::Row {
                        title,
                        caption,
                        divided,
                        ..Default::default()
                    };
                    row.show_button(ui, "Open", &format!("Open {title}"), || {
                        actions.push(action);
                    });
                }
            }
        }
    }

    /// Draws a row whose arrow remembers its place by `id`.
    fn panel_row(
        &mut self,
        ui: &mut Ui,
        id: &'static str,
        row: widgets::Row<'_>,
        actions: &mut Vec<SettingsAction>,
        controls: impl FnOnce(&mut Ui, &mut Work<'_>),
        details: impl FnOnce(&mut Ui, &mut Work<'_>),
    ) {
        let mut open = self.open.contains(id);
        let mut work = (&mut *self, actions);
        ui.push_id(id, |ui| {
            row.show(ui, Some(&mut open), &mut work, controls, details);
        });
        if open {
            self.open.insert(id);
        } else {
            self.open.remove(id);
        }
    }

    fn rubric_ui(&mut self, ui: &mut Ui, divided: bool, actions: &mut Vec<SettingsAction>) {
        use devworks_core::services::router::auto_routing::{RUBRIC, RUBRIC_VERSION};
        let row = widgets::Row {
            title: "DevWorks Auto rubric",
            caption: &format!("How DevWorks Auto picks a tier (version {RUBRIC_VERSION})."),
            divided,
            ..Default::default()
        };
        self.panel_row(
            ui,
            "rubric",
            row,
            actions,
            |_, _| {},
            |ui, _| {
                let tiers = RUBRIC.iter();
                widgets::facts(ui, tiers.map(|(tier, what)| (*tier, (*what).to_owned())));
            },
        );
    }

    fn github_account_ui(&mut self, ui: &mut Ui, divided: bool, actions: &mut Vec<SettingsAction>) {
        let account = self.github_account.as_ref();
        let login = account
            .and_then(|view| view.account.as_ref())
            .map(|a| a.login.0.clone());
        let failure = account.and_then(|view| view.failure.as_ref()).map(|e| &e.0);
        let alert = self.github_error.as_ref().or(failure).cloned();
        let row = widgets::Row {
            title: "GitHub.com account",
            caption: "The account the saved credential belongs to.",
            divided,
            alert: alert.as_deref().map(|e| (e, Tone::Bad)),
            ..Default::default()
        };
        self.panel_row(
            ui,
            "github-account",
            row,
            actions,
            |ui, (s, actions)| {
                let idle = !s.github_busy && !s.saving;
                let verify = "Verify the saved GitHub credential";
                if named_button(ui, idle, "Verify", verify) {
                    actions.push(SettingsAction::ChangeGithub(AccountAction::Refresh));
                }
                match &login {
                    Some(login) => chip(ui, login, Tone::Good),
                    None => chip(ui, "Not verified", Tone::Neutral),
                };
            },
            |ui, (s, actions)| {
                let mut facts = Vec::new();
                if let Some(view) = &s.github_account {
                    if let Some(host) = &view.api_host {
                        facts.push(("API", host.0.clone()));
                    }
                    if let Some(status) = &view.authorization_state {
                        facts.push(("Authorization", status.0.clone()));
                    }
                    if let Some(scopes) = &view.granted_scopes {
                        let scopes: Vec<&str> = scopes.0.iter().map(|s| s.0.as_str()).collect();
                        let scopes = match scopes.as_slice() {
                            [] => "None".to_owned(),
                            some => some.join(", "),
                        };
                        facts.push(("Reported scopes", scopes));
                    } else if login.is_some() {
                        let unknown = "GitHub did not report token scopes.";
                        facts.push(("Reported scopes", unknown.into()));
                    }
                }
                widgets::facts(ui, facts);
                ui.horizontal_wrapped(|ui| {
                    ui.hyperlink_to("github.com", "https://github.com");
                    if let Some(login) = &login {
                        ui.hyperlink_to(login, format!("https://github.com/{login}"));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    let read = "Read account status";
                    if named_button(ui, !s.github_loading, read, read) {
                        actions.push(SettingsAction::ReadGithub);
                    }
                    let can = !s.github_busy && login.is_some();
                    if named_button(ui, can, "Disconnect", "Disconnect the GitHub account") {
                        actions.push(SettingsAction::ChangeGithub(AccountAction::Disconnect));
                    }
                });
            },
        );
    }

    fn github_repositories_ui(&mut self, ui: &mut Ui, actions: &mut Vec<SettingsAction>) {
        let verified = self
            .github_account
            .as_ref()
            .is_some_and(|view| view.account.is_some());
        let found = match self.github_repositories.len() {
            0 if verified => "Find repositories this account can reach.".to_owned(),
            0 => "Verify the account to find the repositories it can reach.".to_owned(),
            1 => "1 repository found.".to_owned(),
            n => format!("{n} repositories found."),
        };
        let row = widgets::Row {
            title: "Repositories on GitHub",
            caption: &found,
            divided: true,
            ..Default::default()
        };
        let can = verified && !self.github_repos_loading;
        let mut show = false;
        self.panel_row(
            ui,
            "github-repositories",
            row,
            actions,
            |ui, (_, actions)| {
                if named_button(ui, can, "Discover", "Discover GitHub repositories") {
                    show = true;
                    actions.push(SettingsAction::DiscoverGithubRepositories(None));
                }
            },
            |ui, (s, actions)| {
                let input = ui.add(
                    egui::TextEdit::singleline(&mut s.github_org_filter)
                        .hint_text("Organization filter (optional)")
                        .desired_width(220.0),
                );
                let name = "GitHub organization filter";
                if widgets::named(input, egui::Role::TextInput, name).changed() {
                    s.github_repos_next_cursor = None;
                }
                for repo in &s.github_repositories {
                    if let Some(url) = &repo.remote_url {
                        let clean = url.0.strip_suffix(".git").unwrap_or(&url.0);
                        let label = widgets::github_link_label(clean)
                            .unwrap_or_else(|| repo.name.0.clone());
                        ui.hyperlink_to(label, clean);
                    } else {
                        ui.label(&repo.name.0);
                    }
                }
                if let Some(cursor) = &s.github_repos_next_cursor
                    && named_button(ui, can, "Next repositories", "Next repositories")
                {
                    let next = Some(cursor.clone());
                    actions.push(SettingsAction::DiscoverGithubRepositories(next));
                }
            },
        );
        if show {
            self.open.insert("github-repositories");
        }
    }

    fn containers_ui(&mut self, ui: &mut Ui, divided: bool, actions: &mut Vec<SettingsAction>) {
        let selected = self
            .view
            .as_ref()
            .and_then(|view| view.item("containers.preferredRuntime"))
            .and_then(|item| item.effective.as_str())
            .unwrap_or_default()
            .to_owned();
        let healthy = self.container_capabilities.as_ref().map(|all| {
            all.iter()
                .any(|r| r.engine_id.as_str() == selected && matches!(r.state, ItemState::Healthy))
        });
        let name = text::choice(&selected).to_owned();
        let (caption, state) = match healthy {
            None if self.container_error.is_some() => {
                ("Runtime health is not known.".to_owned(), None)
            }
            None => ("Checking the container runtimes…".to_owned(), None),
            Some(true) => (
                format!("Agents use {name}."),
                Some(("Available", Tone::Good)),
            ),
            Some(false) => (
                format!("{name} is chosen above, but it cannot be used right now."),
                Some(("Unavailable", Tone::Attention)),
            ),
        };
        let error = self.container_error.clone();
        let row = widgets::Row {
            title: "Runtime health",
            caption: &caption,
            divided,
            alert: error.as_deref().map(|e| (e, Tone::Bad)),
            ..Default::default()
        };
        self.panel_row(
            ui,
            "containers",
            row,
            actions,
            |ui, (_, actions)| {
                if named_button(ui, true, "Refresh", "Refresh runtime status") {
                    actions.push(SettingsAction::RefreshContainers);
                }
                if let Some((text, tone)) = state {
                    chip(ui, text, tone);
                }
            },
            |ui, (s, _)| {
                for record in s.container_capabilities.iter().flatten() {
                    let operations: Vec<&str> =
                        record.capabilities.0.iter().map(|n| n.0.as_str()).collect();
                    let operations = match operations.as_slice() {
                        [] => "none qualified".to_owned(),
                        some => some.join(", "),
                    };
                    let state = wire_name(&record.state);
                    ui.push_id(record.engine_id.as_str(), |ui| {
                        ui.label(text::choice(record.engine_id.as_str()));
                        let mut facts = vec![("State", state), ("Operations", operations)];
                        for d in &record.diagnostics.0 {
                            facts.push(("Reported", d.message.0.clone()));
                        }
                        widgets::facts(ui, facts);
                    });
                }
            },
        );
    }
}
