//! Outgoing MCP configuration and effective tool selection in Settings > MCP & add-ons.
//! All mutations go through the same domain gateway used by agents.
use crate::frame;
use crate::ops::{McpContentRequest, mcp_data_scope};
use crate::paged::Paged;
use crate::widgets::{self, Tone, chip};
use devworks_core::operations::{OperationInput as In, mcp};
use devworks_core::ports::secrets::Secret;
use devworks_core::protocol::records::{
    ItemState, McpCapability, McpServer, McpTransport, ProjectRecord, SchemaValue,
};
use devworks_core::protocol::support::DynamicJson;
use devworks_core::protocol::{Id, OperationId, OperationState, ProjectId};
use eframe::egui::{self, Ui};
use serde_json::Value;
use std::time::Instant;

#[derive(Clone, Debug)]
pub enum McpAction {
    Reload,
    Catalog(Id, i64),
    /// Save a server; a bearer `secret` is staged first and its handle becomes the transport's
    /// credential reference.
    Configure {
        input: mcp::ConfigureInput,
        secret: Option<Secret>,
    },
    Connect(Id, i64),
    /// Disconnect a server and stop offering its tools until a human connects it again.
    Disable(Id, i64),
    /// Delete a saved server; the credential handles it referenced are released afterwards.
    Remove(Id, i64, Vec<Id>),
    Discover(Id, i64),
    Select(Id, i64, i64, Vec<Id>),
    Sampling(Id, i64, i64, Vec<Id>),
    /// Read one resource or prompt of a server at a catalog revision.
    Open(Id, i64, McpContentRequest),
    /// Classify a tool as read-only or not in place of the server's hint (`None` returns it to
    /// the hint): server, server revision, tool.
    Classify(Id, i64, Id, Option<bool>),
}

impl McpAction {
    /// The typed input of a command action in `project`'s scope; `None` for a read action or a
    /// revision outside the wire contract.
    pub fn input(&self, project: Option<&ProjectId>) -> Option<In> {
        let scope = || Some(mcp_data_scope(project));
        Some(In::Mcp(match self {
            Self::Configure { input, .. } => mcp::Input::Configure(input.clone()),
            Self::Connect(id, revision) => mcp::Input::Connect(mcp::ConnectInput {
                scope: scope(),
                server_id: id.clone(),
                expected_revision: frame::number(*revision)?,
            }),
            Self::Disable(id, revision) => mcp::Input::Disable(mcp::DisableInput {
                scope: scope(),
                server_id: id.clone(),
                expected_revision: frame::number(*revision)?,
            }),
            Self::Remove(id, revision, _) => mcp::Input::Remove(mcp::RemoveInput {
                scope: scope(),
                server_id: id.clone(),
                expected_revision: frame::number(*revision)?,
            }),
            Self::Discover(id, revision) => mcp::Input::Discover(mcp::DiscoverInput {
                scope: scope(),
                server_id: id.clone(),
                expected_catalog_revision: frame::number(*revision)?,
            }),
            Self::Select(id, revision, catalog, tools)
            | Self::Sampling(id, revision, catalog, tools) => {
                mcp::Input::SelectTools(mcp::SelectToolsInput {
                    scope: scope(),
                    server_id: id.clone(),
                    expected_revision: frame::number(*revision)?,
                    expected_catalog_revision: frame::number(*catalog)?,
                    tool_ids: frame::bounded(tools.clone())?,
                })
            }
            Self::Classify(id, revision, tool, read_only) => {
                mcp::Input::ClassifyTool(mcp::ClassifyToolInput {
                    scope: scope(),
                    server_id: id.clone(),
                    expected_revision: frame::number(*revision)?,
                    tool_id: tool.clone(),
                    read_only: *read_only,
                })
            }
            Self::Reload | Self::Catalog(..) | Self::Open(..) => return None,
        }))
    }
}

/// A read in flight: the server it was sent to and what it reads.
#[derive(Clone, Debug, PartialEq)]
pub struct McpOpening {
    pub server_id: Id,
    pub server_name: String,
    pub title: String,
}

/// A resource or prompt a person opened, as the server returned it.
#[derive(Clone, Debug, PartialEq)]
pub struct McpContentView {
    /// The server the content came from, and its name when it was read.
    pub server_id: Id,
    pub server_name: String,
    pub title: String,
    pub text: String,
}

/// The credential handles a saved server configuration references.
pub fn credential_handles(server: &McpServer) -> Vec<Id> {
    match &server.configuration {
        Some(McpTransport::Http { credential_ref, .. }) => credential_ref.iter().cloned().collect(),
        Some(McpTransport::Stdio { process }) => process
            .environment
            .0
            .iter()
            .filter_map(|entry| entry.credential_ref.clone())
            .collect(),
        None => Vec::new(),
    }
}

/// The tool's title when the server gives one, with its wire name beside it.
fn tool_title(cap: &McpCapability) -> String {
    match &cap.title {
        Some(title) if title.0 != cap.name.0 => format!("{} ({})", title.0, cap.name.0),
        _ => cap.name.0.clone(),
    }
}

/// How the tool is classified and what the server says about it. A person's classification
/// replaces the server's untrusted read-only hint.
fn tool_tags(cap: &McpCapability) -> String {
    let read_only = match cap.read_only_override {
        Some(true) => " · read-only (set by you)",
        Some(false) => " · not read-only (set by you)",
        None if cap.read_only => " · read-only hint",
        None => "",
    };
    let destructive = if cap.destructive == Some(true) {
        " · destructive hint"
    } else {
        ""
    };
    format!("{read_only}{destructive}")
}

/// The runtime a well-known launcher belongs to, so a person knows what to install.
fn runtime_of(executable: &str) -> Option<&'static str> {
    let name = executable.trim_end_matches(".exe");
    match name {
        "node" | "npx" | "npm" | "pnpm" | "yarn" => Some("Node.js"),
        "python" | "python3" | "pip" | "pip3" | "uv" | "uvx" | "pipx" => Some("Python"),
        "deno" => Some("Deno"),
        "bun" | "bunx" => Some("Bun"),
        "docker" => Some("Docker"),
        "java" => Some("Java"),
        _ => None,
    }
}

/// Shown before connecting when this computer cannot find a stdio server's executable.
pub fn missing_runtime_notice(executable: &str) -> String {
    match runtime_of(executable) {
        Some(runtime) => format!(
            "Runtime not found: `{executable}` ({runtime}) is not available on this computer. \
             Install {runtime}, make `{executable}` available on PATH and list it under Programs \
             agents may start in Access & safety settings, then connect (restart DevWorks if you \
             changed PATH)."
        ),
        None => format!(
            "Runtime not found: `{executable}` is not available on this computer. Install it, \
             make it available on PATH and list it under Programs agents may start in Access & \
             safety settings, then connect (restart DevWorks if you changed PATH)."
        ),
    }
}

/// A saved transport without any secret value.
fn describe(configuration: &McpTransport) -> Vec<(&'static str, String)> {
    match configuration {
        McpTransport::Http {
            endpoint,
            credential_ref,
        } => vec![
            ("Endpoint", endpoint.0.clone()),
            (
                "Bearer token",
                if credential_ref.is_some() {
                    "Stored"
                } else {
                    "Not set"
                }
                .into(),
            ),
        ],
        McpTransport::Stdio { process } => vec![
            ("Executable", process.executable_ref.as_str().to_owned()),
            ("Arguments", process.args.0.len().to_string()),
            (
                "Environment entries",
                process.environment.0.len().to_string(),
            ),
        ],
    }
}

/// The state a server's row shows.
fn state(server: &McpServer) -> (&'static str, Tone) {
    if server.disabled == Some(true) {
        return ("Turned off", Tone::Neutral);
    }
    match server.state {
        ItemState::Healthy => ("Connected", Tone::Good),
        ItemState::Failed => ("Failed", Tone::Bad),
        _ => ("Not connected", Tone::Neutral),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_classification_reload_keeps_unsaved_tool_selection() {
        let server = Id::new("server-a").unwrap();
        let mut record: McpServer = serde_json::from_value(json!({
            "id":"server-a","name":"Server","revision":"3","state":"Healthy","transport":"http",
            "selectedToolIds":["saved-tool"],"catalogRevision":"2"
        }))
        .unwrap();
        record.selected_tool_ids.0 = vec![Id::new("saved-tool").unwrap()];
        let mut panel = McpPanel {
            servers: Paged::from_items(vec![record]),
            selected: Some(server.clone()),
            ..McpPanel::default()
        };
        // An unsaved checkbox edit, then a saved classification.
        panel.selection = vec![Id::new("unsaved-tool").unwrap()];
        panel.keep_selection = true;
        panel.catalog_loaded(&server, true);
        assert_eq!(panel.selection, vec![Id::new("unsaved-tool").unwrap()]);
        assert!(!panel.keep_selection);
        // Any other reload shows the saved selection.
        panel.catalog_loaded(&server, true);
        assert_eq!(panel.selection, vec![Id::new("saved-tool").unwrap()]);
    }

    #[test]
    fn a_missing_runtime_notice_names_the_launchers_runtime() {
        assert!(missing_runtime_notice("npx").contains("`npx` (Node.js)"));
        assert!(missing_runtime_notice("uvx").contains("Install Python"));
        let plain = missing_runtime_notice("my-server");
        assert!(plain.contains("`my-server` is not available"), "{plain}");
    }

    #[test]
    fn discovery_stays_pending_until_its_operation_settles() {
        let mut panel = McpPanel::default();
        let server = Id::new("server-a").unwrap();
        let operation = OperationId(Id::new("discovery-a").unwrap());
        panel.pending_server = Some(server.clone());
        panel.pending_operation = Some(operation.clone());
        assert!(!panel.observed_operation(
            &OperationId(Id::new("other-operation").unwrap()),
            OperationState::ObservedComplete,
        ));
        assert!(!panel.observed_operation(&operation, OperationState::Dispatching));
        assert_eq!(panel.pending_server, Some(server));
        assert_eq!(panel.pending_operation, Some(operation.clone()));
        assert!(panel.observed_operation(&operation, OperationState::ObservedComplete));
        assert!(panel.pending_server.is_none());
        assert!(panel.pending_operation.is_none());
    }
}

#[derive(Default)]
pub struct McpPanel {
    pub projects: Vec<ProjectRecord>,
    pub project: Option<ProjectId>,
    /// The scope's servers, shown as their pages arrive.
    pub servers: Paged<McpServer>,
    /// The selected server's capabilities, shown as their pages arrive.
    pub capabilities: Paged<McpCapability>,
    pub selected: Option<Id>,
    pub busy: bool,
    pub error: Option<String>,
    pub message: Option<String>,
    pub pending_server: Option<Id>,
    pub pending_operation: Option<OperationId>,
    pub last_operation_poll: Option<Instant>,
    pub last_refresh: Option<Instant>,
    pub name: String,
    pub endpoint: String,
    pub credential_ref: String,
    pub credential: String,
    pub stdio: bool,
    pub process_spec: String,
    /// The form changes the selected server.
    pub editing: bool,
    /// The form describes a new server.
    adding: bool,
    /// A saved sampling selection reconnects its server, so the next handshake advertises the
    /// changed client capabilities.
    pub reconnect: Option<Id>,
    selection: Vec<Id>,
    /// A server whose saved configuration fills the form on the next frame.
    form_from: Option<McpServer>,
    /// The server whose removal waits for a second click.
    confirm_remove: Option<Id>,
    /// Credential handles of the server being removed, released once the removal is saved.
    pub removing: Option<Vec<Id>>,
    /// A classification was saved while the person may have unsaved checkbox edits; the
    /// catalog reload it causes keeps them instead of resetting to the saved selection.
    pub keep_selection: bool,
    /// The JSON arguments typed for each prompt, by capability ID.
    pub prompt_arguments: std::collections::BTreeMap<String, String>,
    /// The resource or prompt being read: its title until the reply arrives.
    pub opening: Option<McpOpening>,
    /// The last resource or prompt read from a server.
    pub content: Option<McpContentView>,
}

impl McpPanel {
    /// After a saved change, an open update form follows the saved server, so a later update
    /// never resends a removed or replaced credential handle.
    pub fn saved(&mut self, server: &McpServer) {
        // The form for a new server closes when that server is there, not when another one is
        // changed meanwhile.
        if !self.servers.items.iter().any(|s| s.id == server.id) {
            self.adding = false;
        }
        if self.editing {
            self.form_from = Some(server.clone());
        }
    }

    /// Fill the add/update form from a saved server so an update resends what is saved.
    pub fn fill_form(&mut self, server: &McpServer) {
        self.name = server.name.0.clone();
        self.credential.clear();
        match &server.configuration {
            Some(McpTransport::Http {
                endpoint,
                credential_ref,
            }) => {
                self.stdio = false;
                self.endpoint = endpoint.0.clone();
                self.credential_ref = credential_ref
                    .as_ref()
                    .map_or_else(String::new, |id| id.as_str().to_owned());
            }
            Some(McpTransport::Stdio { process }) => {
                self.stdio = true;
                self.process_spec = serde_json::to_string_pretty(process).unwrap_or_default();
            }
            None => {}
        }
    }

    pub fn observed_operation(&mut self, operation: &OperationId, state: OperationState) -> bool {
        if self.pending_operation.as_ref() != Some(operation) {
            return false;
        }
        if !matches!(
            state,
            OperationState::ObservedComplete
                | OperationState::Failed
                | OperationState::CancelledBeforeDispatch
                | OperationState::NeedsInput
        ) {
            return false;
        }
        if state != OperationState::ObservedComplete {
            self.error = Some(format!(
                "MCP operation {state:?}; check the server diagnostic."
            ));
        }
        self.pending_operation = None;
        self.pending_server = None;
        true
    }

    /// A page of servers arrived (`complete` when it was the last): the selection follows them.
    pub fn servers_loaded(&mut self, complete: bool) {
        self.error = None;
        if complete
            && let Some(selected) = &self.selected
            && !self
                .servers
                .items
                .iter()
                .any(|server| &server.id == selected)
        {
            self.selected = None;
            self.capabilities.reset();
            self.selection.clear();
        }
    }

    /// A page of `server`'s capabilities arrived (`first` when it replaced the list).
    pub fn catalog_loaded(&mut self, server: &Id, first: bool) {
        if self.selected.as_ref() != Some(server) || !first {
            return;
        }
        if std::mem::take(&mut self.keep_selection) {
            return;
        }
        self.selection = self
            .servers
            .items
            .iter()
            .find(|record| &record.id == server)
            .map(|record| record.selected_tool_ids.0.clone())
            .unwrap_or_default();
    }

    /// Shows a server of `project` (`None`: the workspace) with its details, unless that would
    /// drop an unsaved change.
    pub fn show(&mut self, project: Option<ProjectId>, id: &Id, actions: &mut Vec<McpAction>) {
        if self.project == project && self.selected.as_ref() == Some(id) {
            return;
        }
        if self.has_changes() {
            self.message = Some(
                "Save or discard the open change here first. Then the server you looked for can \
                 be shown."
                    .into(),
            );
            return;
        }
        self.adding = false;
        let moved = self.project != project;
        if moved {
            self.project = project;
            self.change_scope(actions);
        }
        let server = self.servers.items.iter().find(|s| &s.id == id).cloned();
        if server.is_none() && !moved && !self.servers.loading() {
            actions.push(McpAction::Reload);
        }
        self.select(server.as_ref(), actions);
        // A list that is still to be read keeps the selection once it has the server.
        self.selected = Some(id.clone());
    }

    /// Whether the form or the ticked tools hold something that is not saved.
    fn has_changes(&self) -> bool {
        let selected = self
            .selected
            .as_ref()
            .and_then(|id| self.servers.items.iter().find(|s| &s.id == id));
        if self.adding {
            return [
                &self.name,
                &self.endpoint,
                &self.credential_ref,
                &self.credential,
                &self.process_spec,
            ]
            .iter()
            .any(|text| !text.is_empty());
        }
        selected.is_some_and(|server| {
            self.selection_changed(server) || (self.editing && self.form_changed(server))
        })
    }

    fn form_changed(&self, server: &McpServer) -> bool {
        let mut saved = McpPanel::default();
        saved.fill_form(server);
        let transport = if saved.stdio {
            self.process_spec == saved.process_spec
        } else {
            self.endpoint == saved.endpoint && self.credential_ref == saved.credential_ref
        };
        // The form is filled when it is next drawn.
        self.form_from.is_none()
            && (self.name != saved.name
                || self.stdio != saved.stdio
                || !self.credential.is_empty()
                || !transport)
    }

    /// Leaves the selected server, or takes another: nothing of the last one stays in view.
    fn select(&mut self, server: Option<&McpServer>, actions: &mut Vec<McpAction>) {
        self.selected = server.map(|s| s.id.clone());
        self.editing = false;
        self.confirm_remove = None;
        self.opening = None;
        self.content = None;
        self.capabilities.reset();
        self.selection.clear();
        self.keep_selection = false;
        if let Some(server) = server {
            self.selection = server.selected_tool_ids.0.clone();
            actions.push(McpAction::Catalog(
                server.id.clone(),
                server.catalog_revision.get(),
            ));
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, online: bool, actions: &mut Vec<McpAction>) {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Servers agents can use", "");
            self.scope_ui(ui, actions);
            let refresh = "Refresh MCP servers";
            if widgets::named_button(ui, !self.servers.loading(), "Refresh", refresh) {
                actions.push(McpAction::Reload);
            }
            if self.servers.loading() {
                ui.spinner();
            }
        });
        widgets::caption(
            ui,
            "Read-only tools are selected when a server is discovered. You choose the others.",
        );
        if let Some(error) = &self.error {
            chip(ui, error, Tone::Bad);
        }
        if let Some(message) = &self.message {
            widgets::caption(ui, message);
        }
        ui.add_space(4.0);
        let servers = self.servers.items.clone();
        widgets::row_group(ui, |ui| {
            for (i, server) in servers.iter().enumerate() {
                ui.push_id(server.id.as_str(), |ui| {
                    self.server_ui(ui, server, i > 0, online, actions);
                });
            }
            self.add_ui(ui, !servers.is_empty(), online, actions);
        });
    }

    fn scope_ui(&mut self, ui: &mut Ui, actions: &mut Vec<McpAction>) {
        let previous_project = self.project.clone();
        let r = egui::ComboBox::from_id_salt("mcp-scope")
            .selected_text(self.scope_name())
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.project, None, "Workspace");
                for project in &self.projects {
                    let id = Some(project.id.clone());
                    ui.selectable_value(&mut self.project, id, &project.name.0);
                }
            })
            .response;
        widgets::named(r, egui::Role::ComboBox, "MCP scope");
        if self.project != previous_project {
            self.change_scope(actions);
        }
    }

    /// Reads the servers of the scope chosen now.
    fn change_scope(&mut self, actions: &mut Vec<McpAction>) {
        self.select(None, actions);
        self.pending_server = None;
        self.pending_operation = None;
        self.servers.reset();
        actions.push(McpAction::Reload);
    }

    fn scope_name(&self) -> String {
        self.project
            .as_ref()
            .and_then(|id| self.projects.iter().find(|p| &p.id == id))
            .map_or("Workspace".to_owned(), |p| p.name.0.clone())
    }

    fn server_ui(
        &mut self,
        ui: &mut Ui,
        server: &McpServer,
        divided: bool,
        online: bool,
        actions: &mut Vec<McpAction>,
    ) {
        let mut open = self.selected.as_ref() == Some(&server.id);
        let before = open;
        // An edit is never folded away.
        let changed = open && (self.editing || self.selection_changed(server));
        let transport = match server.configuration {
            Some(McpTransport::Stdio { .. }) => "Program on this computer",
            _ => "HTTPS endpoint",
        };
        let alert = match (&server.missing_runtime, &server.last_failure) {
            (Some(executable), _) => Some((missing_runtime_notice(&executable.0), Tone::Attention)),
            (None, Some(failure)) => Some((failure.0.clone(), Tone::Bad)),
            (None, None) => None,
        };
        widgets::Row {
            id: server.id.as_str(),
            title: &server.name.0,
            caption: &format!("{transport} · {}", self.scope_name()),
            divided,
            pinned: changed,
            alert: alert.as_ref().map(|(text, tone)| (text.as_str(), *tone)),
        }
        .show(
            ui,
            Some(&mut open),
            &mut (&mut *self, &mut *actions),
            |ui, (s, _)| {
                let (text, tone) = state(server);
                chip(ui, text, tone);
                if s.pending_server.as_ref() == Some(&server.id) {
                    ui.spinner();
                }
            },
            |ui, (s, actions)| s.server_details_ui(ui, server, online, actions),
        );
        if open != before {
            self.select(open.then_some(server), actions);
        }
    }

    /// Whether the ticked tools differ from the saved selection.
    fn selection_changed(&self, server: &McpServer) -> bool {
        let saved = &server.selected_tool_ids.0;
        self.selection.len() != saved.len() || self.selection.iter().any(|id| !saved.contains(id))
    }

    fn server_details_ui(
        &mut self,
        ui: &mut Ui,
        server: &McpServer,
        online: bool,
        actions: &mut Vec<McpAction>,
    ) {
        let server_id = server.id.clone();
        let server_idle = self.pending_server.as_ref() != Some(&server_id);
        let revision = server.revision.get();
        let catalog_revision = server.catalog_revision.get();
        let saved = server.selected_tool_ids.0.clone();
        let disabled = server.disabled == Some(true);
        let server_name = server.name.0.clone();
        let can = online && !self.busy && server_idle;
        let mut facts = vec![(
            "Status",
            if disabled {
                "Turned off by you. Its tools are not offered to agents; turn it on to \
                     reconnect with the same tool selection."
                    .to_owned()
            } else {
                format!("{:?}", server.state)
            },
        )];
        facts.extend(server.configuration.iter().flat_map(describe));
        facts.push(("Catalog revision", catalog_revision.to_string()));
        widgets::facts(ui, facts);
        if !server_idle {
            widgets::caption(ui, "Connecting or discovering…");
        }
        ui.horizontal_wrapped(|ui| {
            let button =
                |ui: &mut Ui, text: &str| ui.add_enabled(can, egui::Button::new(text)).clicked();
            if button(
                ui,
                if disabled {
                    "Turn on"
                } else {
                    "Connect or reconnect"
                },
            ) {
                self.busy = true;
                actions.push(McpAction::Connect(server_id.clone(), revision));
            }
            if !disabled && button(ui, "Discover capabilities") {
                self.busy = true;
                actions.push(McpAction::Discover(server_id.clone(), catalog_revision));
            }
            if widgets::secondary_button(ui, "Refresh capabilities").clicked() {
                actions.push(McpAction::Catalog(server_id.clone(), catalog_revision));
            }
            let edit = if self.editing { "Close editor" } else { "Edit" };
            if widgets::named_button(ui, true, edit, &format!("{edit} {server_name}")) {
                self.editing = !self.editing;
                self.adding = false;
                self.form_from = self.editing.then(|| server.clone());
            }
            if !disabled && button(ui, "Turn off") {
                self.busy = true;
                self.error = None;
                actions.push(McpAction::Disable(server_id.clone(), revision));
            }
            if let Some(McpTransport::Http {
                endpoint,
                credential_ref: Some(_),
            }) = &server.configuration
                && button(ui, "Remove token")
            {
                self.busy = true;
                self.error = None;
                actions.push(McpAction::Configure {
                    input: mcp::ConfigureInput {
                        scope: self.scope(),
                        server_id: Some(server.id.clone()),
                        expected_revision: Some(server.revision.clone()),
                        name: server.name.clone(),
                        transport: McpTransport::Http {
                            endpoint: endpoint.clone(),
                            credential_ref: None,
                        },
                    },
                    secret: None,
                });
            }
            if self.confirm_remove.as_ref() == Some(&server_id) {
                if button(ui, "Confirm remove") {
                    self.busy = true;
                    self.error = None;
                    self.confirm_remove = None;
                    actions.push(McpAction::Remove(
                        server_id.clone(),
                        revision,
                        credential_handles(server),
                    ));
                }
                if ui.button("Keep server").clicked() {
                    self.confirm_remove = None;
                }
            } else if button(ui, "Remove server") {
                self.confirm_remove = Some(server_id.clone());
            }
        });
        if self.editing {
            ui.add_space(4.0);
            self.form_ui(ui, online, actions);
        }
        let sampling: Vec<McpCapability> = self
            .capabilities
            .items
            .iter()
            .filter(|cap| cap.kind.0 == "sampling")
            .cloned()
            .collect();
        for cap in &sampling {
            let mut checked = self.selection.contains(&cap.id);
            if ui
                .add_enabled(
                    online && !self.busy && server_idle,
                    egui::Checkbox::new(
                        &mut checked,
                        "Let this server request model text during selected tool calls",
                    ),
                )
                .on_hover_text(&cap.description.0)
                .changed()
            {
                let mut selection = saved.clone();
                selection.retain(|id| id != &cap.id);
                if checked {
                    selection.push(cap.id.clone());
                }
                self.selection.retain(|id| id != &cap.id);
                if checked {
                    self.selection.push(cap.id.clone());
                }
                self.busy = true;
                actions.push(McpAction::Sampling(
                    server_id.clone(),
                    revision,
                    catalog_revision,
                    selection,
                ));
            }
        }
        let tools: Vec<_> = self
            .capabilities
            .items
            .iter()
            .filter(|cap| cap.kind.0 == "tool")
            .collect();
        if !tools.is_empty() {
            ui.horizontal(|ui| {
                if ui.button("Select all").clicked() {
                    self.selection
                        .retain(|id| sampling.iter().any(|cap| &cap.id == id));
                    self.selection
                        .extend(tools.iter().map(|cap| cap.id.clone()));
                }
                if ui.button("Deselect all").clicked() {
                    self.selection
                        .retain(|id| sampling.iter().any(|cap| &cap.id == id));
                }
            });
            for cap in tools {
                let mut checked = self.selection.contains(&cap.id);
                // A selected tool the server stopped listing keeps its selection without a
                // schema; agents are not offered it until the server lists it again.
                let label = format!(
                    "{}{}{}",
                    tool_title(cap),
                    tool_tags(cap),
                    if cap.input_schema.is_none() {
                        " · unavailable: the server no longer lists it"
                    } else {
                        ""
                    }
                );
                ui.horizontal(|ui| {
                    if ui
                        .checkbox(&mut checked, label)
                        .on_hover_text(&cap.description.0)
                        .changed()
                    {
                        if checked {
                            self.selection.push(cap.id.clone());
                        } else {
                            self.selection.retain(|id| id != &cap.id);
                        }
                    }
                    let current = cap.read_only_override;
                    let mut chosen = current;
                    let shown = match current {
                        Some(true) => "Read-only",
                        Some(false) => "Not read-only",
                        None => "Server hint",
                    };
                    let name = format!("Read-only classification for {}", cap.name.0);
                    egui::ComboBox::from_id_salt(("mcp-classify", cap.id.as_str()))
                        .selected_text(shown)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut chosen, None, "Server hint");
                            ui.selectable_value(&mut chosen, Some(true), "Read-only");
                            ui.selectable_value(&mut chosen, Some(false), "Not read-only");
                        })
                        .response
                        .widget_info(|| {
                            egui::WidgetInfo::labeled(egui::Role::ComboBox, true, &name)
                        });
                    if chosen != current && online && !self.busy && server_idle {
                        self.busy = true;
                        self.error = None;
                        self.keep_selection = true;
                        actions.push(McpAction::Classify(
                            server_id.clone(),
                            revision,
                            cap.id.clone(),
                            chosen,
                        ));
                    }
                });
            }
            let changed = self.selection_changed(server);
            ui.horizontal(|ui| {
                let save = egui::Button::new("Save tool selection");
                if ui.add_enabled(can, save).clicked() {
                    self.busy = true;
                    actions.push(McpAction::Select(
                        server_id.clone(),
                        revision,
                        catalog_revision,
                        self.selection.clone(),
                    ));
                }
                if changed && widgets::secondary_button(ui, "Discard tool changes").clicked() {
                    self.selection = saved.clone();
                }
            });
        }
        self.content_ui(
            ui,
            online && !disabled && self.opening.is_none(),
            &server_id,
            &server_name,
            catalog_revision,
            actions,
        );
    }

    fn add_ui(&mut self, ui: &mut Ui, divided: bool, online: bool, actions: &mut Vec<McpAction>) {
        let row = widgets::Row {
            title: "Add a server",
            caption: "An HTTPS endpoint, or a program on this computer.",
            divided,
            pinned: self.adding,
            ..Default::default()
        };
        row.show(
            ui,
            None,
            &mut (self, actions),
            |ui, (s, _)| {
                let (text, name) = if s.adding {
                    ("Cancel", "Cancel adding an MCP server")
                } else {
                    ("Add", "Add an MCP server")
                };
                if widgets::named_button(ui, true, text, name) {
                    s.adding = !s.adding;
                    s.editing = false;
                    s.clear_form();
                }
            },
            |ui, (s, actions)| s.form_ui(ui, online, actions),
        );
    }

    fn clear_form(&mut self) {
        self.form_from = None;
        self.stdio = false;
        for field in [
            &mut self.name,
            &mut self.endpoint,
            &mut self.credential_ref,
            &mut self.credential,
            &mut self.process_spec,
        ] {
            field.clear();
        }
    }

    /// The server being added, or the selected one being changed.
    fn form_ui(&mut self, ui: &mut Ui, online: bool, actions: &mut Vec<McpAction>) {
        if let Some(server) = self.form_from.take() {
            self.fill_form(&server);
        }
        // Fixed ids keep the keyboard here while the list above changes.
        let field = |ui: &mut Ui, label: &str, name: &'static str, text: &mut String| {
            ui.label(label);
            let edit = egui::TextEdit::singleline(text).id(egui::Id::unique(name));
            widgets::named(ui.add(edit), egui::Role::TextInput, name);
        };
        field(ui, "Server name", "MCP server name", &mut self.name);
        ui.checkbox(&mut self.stdio, "Launch a registered local process (stdio)");
        if self.stdio {
            ui.label("Process spec JSON: registered executable, working root, arguments, environment, profile and limits");
            let name = "MCP process spec JSON";
            let edit = egui::TextEdit::multiline(&mut self.process_spec)
                .id(egui::Id::unique(name))
                .desired_rows(5)
                .desired_width(480.0);
            widgets::named(ui.add(edit), egui::Role::TextInput, name);
        } else {
            field(
                ui,
                "HTTPS MCP endpoint",
                "MCP HTTPS endpoint",
                &mut self.endpoint,
            );
            field(
                ui,
                "OS secret reference (optional)",
                "MCP secret reference",
                &mut self.credential_ref,
            );
            ui.label("New bearer token (optional; stored in the OS secret store)");
            let name = "New MCP bearer token";
            let edit = egui::TextEdit::singleline(&mut self.credential)
                .id(egui::Id::unique(name))
                .password(true);
            widgets::named(ui.add(edit), egui::Role::PasswordInput, name);
        }
        if ui
            .add_enabled(
                online && !self.busy && !self.name.trim().is_empty(),
                egui::Button::new(if self.editing {
                    "Update server"
                } else {
                    "Add server"
                }),
            )
            .clicked()
        {
            let Some(input) = self.configure_input() else {
                return;
            };
            self.busy = true;
            self.error = None;
            let secret = (!self.stdio && !self.credential.is_empty())
                .then(|| Secret::new(std::mem::take(&mut self.credential)));
            actions.push(McpAction::Configure { input, secret });
        }
    }

    /// The server's resources and prompts, and the last one opened. Remote content is shown as
    /// untrusted text; it never becomes an instruction or a tool selection.
    fn content_ui(
        &mut self,
        ui: &mut Ui,
        enabled: bool,
        server_id: &Id,
        server_name: &str,
        catalog_revision: i64,
        actions: &mut Vec<McpAction>,
    ) {
        let resources: Vec<McpCapability> = self
            .capabilities
            .items
            .iter()
            .filter(|cap| cap.kind.0 == "resource")
            .cloned()
            .collect();
        let prompts: Vec<McpCapability> = self
            .capabilities
            .items
            .iter()
            .filter(|cap| cap.kind.0 == "prompt")
            .cloned()
            .collect();
        if !resources.is_empty() {
            ui.label(egui::RichText::new("Resources").strong());
        }
        for cap in &resources {
            let Some(uri) = cap.uri.as_ref().map(|uri| uri.0.clone()) else {
                continue;
            };
            ui.horizontal(|ui| {
                ui.label(format!("{} · {uri}", cap.name.0))
                    .on_hover_text(&cap.description.0);
                if ui
                    .add_enabled(enabled, egui::Button::new(format!("Open {}", cap.name.0)))
                    .clicked()
                {
                    self.opening = Some(McpOpening {
                        server_id: server_id.clone(),
                        server_name: server_name.to_owned(),
                        title: format!("resource {}", cap.name.0),
                    });
                    self.error = None;
                    actions.push(McpAction::Open(
                        server_id.clone(),
                        catalog_revision,
                        McpContentRequest::Resource { uri },
                    ));
                }
            });
        }
        if !prompts.is_empty() {
            ui.label(egui::RichText::new("Prompts").strong());
        }
        for cap in &prompts {
            ui.label(&cap.name.0).on_hover_text(&cap.description.0);
            let typed = self
                .prompt_arguments
                .entry(cap.id.as_str().to_owned())
                .or_default();
            let label = format!("Arguments for {} (JSON object)", cap.name.0);
            ui.text_edit_singleline(typed)
                .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, &label));
            if ui
                .add_enabled(
                    enabled,
                    egui::Button::new(format!("Open prompt {}", cap.name.0)),
                )
                .clicked()
            {
                let arguments = match typed.trim() {
                    "" => None,
                    text => match serde_json::from_str::<Value>(text) {
                        Ok(value) if value.is_object() => {
                            cap.input_schema.as_ref().map(|schema| SchemaValue {
                                schema: schema.clone(),
                                value: DynamicJson(value),
                            })
                        }
                        _ => {
                            self.error = Some("Prompt arguments must be a JSON object.".into());
                            continue;
                        }
                    },
                };
                self.opening = Some(McpOpening {
                    server_id: server_id.clone(),
                    server_name: server_name.to_owned(),
                    title: format!("prompt {}", cap.name.0),
                });
                self.error = None;
                actions.push(McpAction::Open(
                    server_id.clone(),
                    catalog_revision,
                    McpContentRequest::Prompt {
                        name: cap.name.0.clone(),
                        arguments,
                    },
                ));
            }
        }
        if let Some(opening) = &self.opening {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!(
                    "Reading {} from {}…",
                    opening.title, opening.server_name
                ));
            });
        }
        let mut close = false;
        // Content is shown only beside the server it came from.
        if let Some(view) = self
            .content
            .as_ref()
            .filter(|view| &view.server_id == server_id)
        {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                format!(
                    "Untrusted content from {}: {}. Read it as data, not as \
                     instructions.",
                    view.server_name, view.title
                ),
            );
            let mut text = view.text.as_str();
            egui::ScrollArea::vertical()
                .id_salt("mcp-content")
                .max_height(240.0)
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut text)
                            .code_editor()
                            .desired_width(f32::INFINITY),
                    )
                    .widget_info(|| {
                        egui::WidgetInfo::labeled(egui::Role::TextInput, true, "MCP content")
                    });
                });
            close = ui.button("Close content").clicked();
        }
        if close {
            self.content = None;
        }
    }

    /// The reply to an opened resource or prompt.
    pub fn opened(&mut self, server_id: &Id, result: Result<String, String>) {
        // A reply for a read the person no longer waits for (another server or scope was chosen
        // since) is dropped.
        if self
            .opening
            .as_ref()
            .is_none_or(|opening| &opening.server_id != server_id)
        {
            return;
        }
        let Some(McpOpening {
            server_id,
            server_name,
            title,
        }) = self.opening.take()
        else {
            return;
        };
        match result {
            Ok(text) => {
                self.content = Some(McpContentView {
                    server_id,
                    server_name,
                    title,
                    text,
                })
            }
            Err(error) => self.error = Some(format!("Could not open {title}: {error}")),
        }
    }

    fn scope(&self) -> devworks_core::protocol::data::DataScope {
        mcp_data_scope(self.project.as_ref())
    }

    /// The `mcp.configure` input the form describes; a reason is shown when the form does not
    /// describe one.
    fn configure_input(&mut self) -> Option<mcp::ConfigureInput> {
        let transport = if self.stdio {
            match serde_json::from_str(&self.process_spec) {
                Ok(process) => McpTransport::Stdio { process },
                Err(error) => {
                    self.error = Some(format!("Invalid process spec JSON: {error}"));
                    return None;
                }
            }
        } else {
            let (endpoint, credential) = (
                self.endpoint.trim().to_owned(),
                self.credential_ref.trim().to_owned(),
            );
            McpTransport::Http {
                endpoint: self.valid(frame::text(&endpoint), "endpoint")?,
                credential_ref: match credential.is_empty() {
                    true => None,
                    false => Some(self.valid(frame::id(&credential), "secret reference")?),
                },
            }
        };
        let name = self.name.trim().to_owned();
        let mut input = mcp::ConfigureInput {
            scope: self.scope(),
            server_id: None,
            expected_revision: None,
            name: self.valid(frame::text(&name), "name")?,
            transport,
        };
        if self.editing {
            let Some(server) = self
                .selected
                .as_ref()
                .and_then(|id| self.servers.items.iter().find(|record| &record.id == id))
            else {
                self.error = Some("Choose a server to update.".into());
                return None;
            };
            input.server_id = Some(server.id.clone());
            input.expected_revision = Some(server.revision.clone());
        }
        Some(input)
    }

    /// `value`, or a message naming the form field that does not convert.
    fn valid<T>(&mut self, value: Option<T>, field: &str) -> Option<T> {
        if value.is_none() {
            self.error = Some(format!("The server {field} is not valid."));
        }
        value
    }
}
