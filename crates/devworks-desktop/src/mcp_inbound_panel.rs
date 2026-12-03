//! Native settings for external clients connecting to DevWorks.

use crate::backend::Backend;
use crate::connections_screen::{edit_chip, is_conflict};
use crate::edit::{Edit, Fields, pick};
use crate::frame::{self, Negotiate};
use crate::ops;
use crate::widgets::{self, Tone, chip};
use devworks_core::operations::{OperationInput, mcp_server as wire};
use devworks_core::protocol::records::{
    ItemState, McpClientAccess, McpClientAccessAction, McpInboundStatus, McpServerBinding,
    PageRequest,
};
use devworks_core::protocol::results::OperationResult;
use devworks_core::protocol::support::{BoundedList, BoundedText, Limit, Port};
use devworks_core::protocol::{Id, ProjectId, Revision};
use eframe::egui::{self, Ui};
use serde_json::json;
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub enum Action {
    Reload,
    Save(Box<OperationInput>),
    CopyCredential(Id, Revision),
}

type ClientsPage = devworks_core::protocol::support::Page<McpClientAccess>;

#[derive(Default)]
pub struct Panel {
    pub(crate) status: Option<McpInboundStatus>,
    pub(crate) clients: Vec<McpClientAccess>,
    pub(crate) busy: bool,
    pub(crate) message: Option<String>,
    stdio_paths: Option<(PathBuf, PathBuf)>,
    load_requested: bool,
    /// Whether and how DevWorks listens; the save bar of Settings saves it.
    pub(crate) listener: Option<Edit<Listener>>,
    registration: String,
    client: Option<GrantDraft>,
}

/// The listener's settings, as their rows show them.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Listener {
    enabled: bool,
    stdio: bool,
    http: bool,
    port: String,
}
impl Listener {
    fn stored(status: &McpInboundStatus) -> Self {
        let bindings = &status.settings.bindings.0;
        let port = status.settings.http_port.as_ref();
        Self {
            enabled: status.settings.enabled,
            stdio: bindings
                .iter()
                .any(|b| matches!(b, McpServerBinding::Stdio)),
            http: bindings
                .iter()
                .any(|b| matches!(b, McpServerBinding::LoopbackHttp)),
            port: port.map_or_else(String::new, |p| p.get().to_string()),
        }
    }
}
impl Fields for Listener {
    fn rebased(&self, base: &Self, stored: &Self) -> Self {
        Self {
            enabled: pick(&self.enabled, &base.enabled, &stored.enabled),
            stdio: pick(&self.stdio, &base.stdio, &stored.stdio),
            http: pick(&self.http, &base.http, &stored.http),
            port: pick(&self.port, &base.port, &stored.port),
        }
    }
}

#[derive(Clone, PartialEq)]
struct GrantDraft {
    id: Id,
    revision: Revision,
    enabled: bool,
    name: String,
    projects: String,
    repositories: String,
    worktrees: String,
    reads: String,
    commands: String,
}

fn join<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    values.into_iter().collect::<Vec<_>>().join(", ")
}

impl From<&McpClientAccess> for GrantDraft {
    fn from(access: &McpClientAccess) -> Self {
        Self {
            id: access.client_id.clone(),
            revision: access.revision.clone(),
            enabled: access.enabled,
            name: access.name.0.clone(),
            projects: join(access.project_ids.0.iter().map(|p| p.0.as_str())),
            repositories: join(access.repository_ids.0.iter().map(Id::as_str)),
            worktrees: join(access.worktree_ids.0.iter().map(Id::as_str)),
            reads: join(access.read_operations.0.iter().map(|r| r.0.as_str())),
            commands: join(access.command_operations.0.iter().map(|r| r.0.as_str())),
        }
    }
}

fn split(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn ids(value: &str) -> Result<Vec<Id>, &'static str> {
    split(value).map(Id::new).collect()
}

impl GrantDraft {
    fn action(&self) -> Result<McpClientAccessAction, &'static str> {
        Ok(McpClientAccessAction::Replace {
            client_id: self.id.clone(),
            expected_revision: self.revision.clone(),
            name: BoundedText(self.name.trim().into()),
            enabled: self.enabled,
            project_ids: BoundedList(ids(&self.projects)?.into_iter().map(ProjectId).collect()),
            repository_ids: BoundedList(ids(&self.repositories)?),
            worktree_ids: BoundedList(ids(&self.worktrees)?),
            read_operations: BoundedList(
                split(&self.reads).map(|r| BoundedText(r.into())).collect(),
            ),
            command_operations: BoundedList(
                split(&self.commands)
                    .map(|r| BoundedText(r.into()))
                    .collect(),
            ),
        })
    }
}

fn save(input: wire::Input) -> Action {
    Action::Save(Box::new(OperationInput::McpServer(input)))
}

fn access(action: McpClientAccessAction) -> Action {
    save(wire::Input::SetClientAccess(wire::SetClientAccessInput {
        action,
    }))
}

impl Panel {
    pub(crate) fn loaded(
        &mut self,
        status: McpInboundStatus,
        clients: Vec<McpClientAccess>,
        stdio_paths: Option<(PathBuf, PathBuf)>,
    ) {
        let stored = Listener::stored(&status);
        let revision = status.settings.revision.as_str().to_owned();
        match &mut self.listener {
            Some(edit) => edit.read(stored, revision),
            none => *none = Some(Edit::new(stored, revision)),
        }
        self.status = Some(status);
        let before = std::mem::replace(&mut self.clients, clients);
        self.stdio_paths = stdio_paths;
        if let Some(draft) = self.client.take() {
            let record = |all: &[McpClientAccess]| {
                all.iter()
                    .find(|c| c.client_id == draft.id)
                    .map(GrantDraft::from)
            };
            // Only an untouched form, or one that is now saved, follows what is stored.
            let shows = |r: &GrantDraft| {
                let mut r = r.clone();
                r.revision = draft.revision.clone();
                r == draft
            };
            let stored = record(&self.clients);
            let follows =
                stored.as_ref().is_none_or(&shows) || record(&before).as_ref().is_none_or(&shows);
            self.client = if follows { stored } else { Some(draft) };
        }
    }

    /// The first read, when it is still to be made.
    pub(crate) fn first_load(&mut self) -> Option<Action> {
        let first = !std::mem::replace(&mut self.load_requested, true);
        first.then_some(Action::Reload)
    }

    /// The listener's save, when there is one to send. One that cannot be sent as it is stays
    /// with its reason.
    pub(crate) fn listener_change(&mut self) -> Option<OperationInput> {
        let edit = self.listener.as_mut()?;
        if !edit.is_dirty() || edit.is_pending() {
            return None;
        }
        let port = edit.draft.port.trim().parse().ok().and_then(Port::new);
        if edit.draft.http && port.is_none() {
            edit.invalid("Enter an HTTP port from 1 to 65535.".into());
            return None;
        }
        let revision = Revision::new(edit.revision().parse().ok()?).ok()?;
        let draft = edit.submit()?;
        let mut bindings = Vec::new();
        if draft.stdio {
            bindings.push(McpServerBinding::Stdio);
        }
        if draft.http {
            bindings.push(McpServerBinding::LoopbackHttp);
        }
        let input = wire::ConfigureInput {
            expected_revision: revision,
            enabled: draft.enabled,
            bindings: BoundedList(bindings),
            http_port: if draft.http { port } else { None },
        };
        Some(OperationInput::McpServer(wire::Input::Configure(input)))
    }
    pub(crate) fn listener_saved(&mut self, outcome: Result<(), &ops::Failure>) {
        let Some(edit) = &mut self.listener else {
            return;
        };
        match outcome {
            Ok(()) => edit.saved(None),
            Err(ops::Failure::Unknown) => edit.unconfirmed(),
            Err(e) => edit.refused(e.describe(), is_conflict(e)),
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, online: bool, actions: &mut Vec<Action>) {
        if online {
            actions.extend(self.first_load());
        }
        ui.add_space(12.0);
        let idle = online && !self.busy;
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Apps that connect to DevWorks", "");
            if widgets::named_button(ui, idle, "Refresh", "Refresh client access") {
                actions.push(Action::Reload);
            }
            if let Some(status) = &self.status {
                let name = "Copy setup for connecting an app";
                if widgets::named_button(ui, idle, "Copy setup", name) {
                    ui.ctx().copy_text(setup(status, self.stdio_paths.as_ref()));
                }
            }
        });
        widgets::caption(ui, "Each app gets its own access and its own credential.");
        if let Some(message) = &self.message {
            widgets::caption(ui, message);
        }
        ui.add_space(4.0);
        ui.add_enabled_ui(idle, |ui| {
            widgets::row_group(ui, |ui| {
                let listens = self.status.is_some();
                if let Some(status) = self.status.clone() {
                    self.listener_ui(ui, &status);
                }
                for (i, client) in self.clients.clone().iter().enumerate() {
                    ui.push_id(client.client_id.as_str(), |ui| {
                        self.client_ui(ui, client, listens || i > 0, actions);
                    });
                }
                self.register_ui(ui, listens || !self.clients.is_empty(), actions);
            });
        });
        ui.add_space(8.0);
    }

    /// Whether and how DevWorks listens.
    fn listener_ui(&mut self, ui: &mut Ui, status: &McpInboundStatus) {
        let Some(edit) = &mut self.listener else {
            return;
        };
        let problem = edit.problem().map(str::to_owned);
        let diagnostic = status.diagnostic.as_ref().map(|d| d.0.as_str());
        let name = "Allow incoming connections";
        widgets::Row {
            title: name,
            caption: "Registered apps can reach DevWorks over MCP.",
            alert: problem
                .as_deref()
                .or(diagnostic)
                .map(|text| (text, Tone::Attention)),
            ..Default::default()
        }
        .show(
            ui,
            None,
            edit,
            |ui, edit| {
                widgets::switch(ui, &mut edit.draft.enabled, name);
                edit_chip(ui, edit);
            },
            |_, _| {},
        );
        let draft = &mut edit.draft;
        let name = "Local stdio bridge";
        widgets::Row {
            title: name,
            caption: "For apps that start a program on this computer.",
            divided: true,
            ..Default::default()
        }
        .show(
            ui,
            None,
            &mut draft.stdio,
            |ui, on| {
                widgets::switch(ui, on, name);
            },
            |_, _| {},
        );
        let name = "Loopback HTTP";
        let endpoint = status.endpoint.as_ref();
        let endpoint = endpoint.map(|e| format!("Listening at {}", e.0));
        widgets::Row {
            title: name,
            caption: endpoint
                .as_deref()
                .unwrap_or("For apps on this computer that connect to a port."),
            divided: true,
            pinned: draft.http,
            ..Default::default()
        }
        .show(
            ui,
            None,
            draft,
            |ui, draft| {
                widgets::switch(ui, &mut draft.http, name);
            },
            |ui, draft| {
                ui.horizontal(|ui| {
                    let label = ui.label("HTTP port");
                    let field = egui::TextEdit::singleline(&mut draft.port)
                        .id(egui::Id::unique("incoming-mcp-port"))
                        .desired_width(80.0);
                    ui.add(field).labelled_by(label.id);
                });
            },
        );
    }

    fn client_ui(
        &mut self,
        ui: &mut Ui,
        client: &McpClientAccess,
        divided: bool,
        actions: &mut Vec<Action>,
    ) {
        let mut open = self
            .client
            .as_ref()
            .is_some_and(|d| d.id == client.client_id);
        let before = open;
        // An edit is never folded away.
        let stored = GrantDraft::from(client);
        let changed = self
            .client
            .as_ref()
            .is_some_and(|d| d.id == client.client_id && *d != stored);
        let count = |n: usize, one: &str, many: &str| match n {
            1 => format!("1 {one}"),
            _ => format!("{n} {many}"),
        };
        let operations = client.read_operations.0.len() + client.command_operations.0.len();
        let caption = format!(
            "Registered app · {} · {}",
            count(client.project_ids.0.len(), "project", "projects"),
            count(operations, "operation", "operations"),
        );
        widgets::Row {
            title: &client.name.0,
            caption: &caption,
            divided,
            pinned: changed,
            ..Default::default()
        }
        .show(
            ui,
            Some(&mut open),
            &mut (&mut *self, &mut *actions),
            |ui, _| {
                let (text, tone) = if client.enabled {
                    ("Enabled", Tone::Good)
                } else {
                    ("Disabled", Tone::Neutral)
                };
                chip(ui, text, tone);
            },
            |ui, (s, actions)| {
                s.access_ui(ui, actions);
                if changed && widgets::secondary_button(ui, "Discard access changes").clicked() {
                    s.client = Some(stored);
                }
            },
        );
        if open != before {
            self.client = open.then(|| client.into());
        }
    }

    /// What the open client may do, and its credential.
    fn access_ui(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let Some(draft) = &mut self.client else {
            return;
        };
        ui.checkbox(&mut draft.enabled, "Enable this client");
        text(ui, "Client name", &mut draft.name);
        widgets::caption(ui, "Separate exact IDs or operation names with commas.");
        text(ui, "Project IDs", &mut draft.projects);
        text(ui, "Repository IDs", &mut draft.repositories);
        text(ui, "Worktree IDs", &mut draft.worktrees);
        text(ui, "Read operations", &mut draft.reads);
        text(ui, "Command operations", &mut draft.commands);
        ui.horizontal_wrapped(|ui| {
            if ui.button("Save client access").clicked() {
                match draft.action() {
                    Ok(action) => actions.push(access(action)),
                    Err(_) => self.message = Some("Enter valid scope IDs.".into()),
                }
            }
            if widgets::secondary_button(ui, "Copy pairing credential").clicked() {
                actions.push(Action::CopyCredential(
                    draft.id.clone(),
                    draft.revision.clone(),
                ));
            }
            if widgets::secondary_button(ui, "Rotate credential").clicked() {
                actions.push(access(McpClientAccessAction::RotateCredential {
                    client_id: draft.id.clone(),
                    expected_revision: draft.revision.clone(),
                }));
            }
            if widgets::secondary_button(ui, "Revoke client").clicked() {
                actions.push(access(McpClientAccessAction::Revoke {
                    client_id: draft.id.clone(),
                    expected_revision: draft.revision.clone(),
                }));
            }
        });
    }

    fn register_ui(&mut self, ui: &mut Ui, divided: bool, actions: &mut Vec<Action>) {
        widgets::Row {
            title: "Register an app",
            caption: "It starts without access. You choose what it may do.",
            divided,
            ..Default::default()
        }
        .show(
            ui,
            None,
            &mut self.registration,
            |ui, name| {
                widgets::together(ui, 320.0, |ui| {
                    let field = egui::TextEdit::singleline(name)
                        .hint_text("App name")
                        .desired_width((ui.available_width() - 96.0).max(120.0));
                    widgets::named(ui.add(field), egui::Role::TextInput, "New client name");
                    let can = !name.trim().is_empty();
                    if ui.add_enabled(can, egui::Button::new("Register")).clicked() {
                        actions.push(access(McpClientAccessAction::Register {
                            name: BoundedText(name.trim().into()),
                        }));
                        name.clear();
                    }
                });
            },
            |_, _| {},
        );
    }
}

fn text(ui: &mut Ui, label: &str, buffer: &mut String) {
    let label = ui.label(label);
    let field = egui::TextEdit::singleline(buffer).desired_width(480.0);
    ui.add(field).labelled_by(label.id);
}

/// Structural setup information only. A separately provisioned local credential is never
/// accepted by this function. Protocol versions come from actual host status.
fn setup(status: &McpInboundStatus, stdio_paths: Option<&(PathBuf, PathBuf)>) -> String {
    let mut value = json!({
        "available": matches!(status.state, ItemState::Enabled),
        "supportedProtocolVersions": status.protocol_versions.0,
    });
    for binding in &status.settings.bindings.0 {
        match binding {
            McpServerBinding::Stdio => {
                let (command, args) = match stdio_paths
                    .and_then(|(exe, root)| Some((exe.to_str()?, root.to_str()?)))
                {
                    Some((exe, root)) => (exe, vec!["mcp", "--data-dir", root]),
                    None => (
                        "<installed DevWorks executable>",
                        vec!["mcp", "--data-dir", "<active DevWorks data directory>"],
                    ),
                };
                value["stdio"] = json!({
                    "command": command,
                    "args": args,
                    "environment": {"DEVWORKS_MCP_TOKEN": "<protected credential reference>"},
                });
            }
            McpServerBinding::LoopbackHttp => {
                let endpoint = status.endpoint.as_ref().map(|endpoint| endpoint.0.clone());
                value["http"] = json!({
                    "url": endpoint,
                    "configuredPort": status.settings.http_port.as_ref().map(Port::get),
                    "authentication": "Manual local pairing",
                    "headers": {"Authorization": "Bearer <pairing credential>"},
                });
            }
        }
    }
    serde_json::to_string_pretty(&value).expect("JSON setup")
}

fn query(backend: &dyn Backend, input: wire::Input) -> Result<OperationResult, String> {
    let input = OperationInput::McpServer(input);
    let operation = input.operation();
    let frame = frame::build(backend, Negotiate::Latest, Some(input));
    ops::query_result(backend.query(operation, &frame))
        .map(|result| result.0)
        .map_err(|failure| failure.describe())
}

pub(crate) fn load(
    backend: &dyn Backend,
) -> Result<(McpInboundStatus, Vec<McpClientAccess>), String> {
    let OperationResult::McpServerStatus { value: status } =
        query(backend, wire::Input::Status(wire::StatusInput {}))?
    else {
        return Err("Could not read incoming MCP status.".into());
    };
    let mut clients = Vec::new();
    let mut cursor = None;
    loop {
        let input = wire::Input::Clients(wire::ClientsInput {
            page: PageRequest {
                limit: Limit::new(128).expect("valid limit"),
                cursor,
            },
        });
        let OperationResult::McpServerClients {
            value: ClientsPage {
                items, next_cursor, ..
            },
        } = query(backend, input)?
        else {
            return Err("Could not read incoming MCP clients.".into());
        };
        clients.extend(items.0);
        if next_cursor.is_none() {
            return Ok((status, clients));
        }
        cursor = next_cursor;
    }
}
