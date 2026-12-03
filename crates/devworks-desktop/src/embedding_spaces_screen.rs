//! Settings-owned explicit embedding configuration. Every state comes from the router owner;
//! the panel neither qualifies a model nor chooses a conversational/default route.
use crate::connections_screen::ConnectionAction;
use crate::frame;
use crate::paged::Paged;
use crate::widgets::{self, Tone, chip};
use devworks_core::protocol::records::{
    ConnectionRecord, EmbeddingDimensionMode, EmbeddingMetric, EmbeddingSpacePage,
    EmbeddingSpaceRecord, RouterConfigAction,
};
use devworks_core::protocol::wire_name;
use eframe::egui::{self, Ui};

#[derive(Default)]
pub struct EmbeddingSpacesPanel {
    /// The page of embedding spaces shown: one page object (with the selection it carries) that
    /// each read replaces, so a later page never mixes with an earlier one.
    pub spaces: Paged<EmbeddingSpacePage>,
    /// A refused form or action (not a list read; list failures are `spaces.error`).
    pub error: Option<String>,
    pub last_load: Option<std::time::Instant>,
    name: String,
    connection: Option<(String, String)>,
    model: String,
    dimensions: String,
    parameter: bool,
    l2: bool,
    /// The form for a new space is shown.
    adding: bool,
    /// The space whose details are shown.
    open: Option<String>,
}
/// The action creating an embedding space from the form's text, `None` when a value is outside
/// the wire types.
pub(crate) fn create_action(
    name: &str,
    connection: &str,
    connection_revision: &str,
    model: &str,
    dimensions: u32,
    parameter: bool,
    l2: bool,
) -> Option<RouterConfigAction> {
    Some(RouterConfigAction::CreateEmbeddingSpace {
        name: frame::text(name)?,
        connection_id: frame::id(connection)?,
        expected_connection_revision: frame::text(connection_revision)?,
        upstream_model_id: frame::text(model)?,
        dimensions: frame::number(dimensions.into())?,
        dimension_mode: if parameter {
            EmbeddingDimensionMode::Parameter
        } else {
            EmbeddingDimensionMode::Native
        },
        metric: if l2 {
            EmbeddingMetric::L2
        } else {
            EmbeddingMetric::Cosine
        },
    })
}
fn field(ui: &mut Ui, label: &str, text: &mut String) {
    let name = ui.label(label);
    // A fixed id keeps the keyboard here while the list above changes.
    let field = egui::TextEdit::singleline(text)
        .id(egui::Id::unique(("embedding-space", label)))
        .desired_width(320.0);
    ui.add(field).labelled_by(name.id);
}
fn configure(actions: &mut Vec<ConnectionAction>, label: String, action: RouterConfigAction) {
    actions.push(ConnectionAction::Configure {
        label,
        action,
        key: None,
        code: None,
    });
}
fn stop_using(
    ui: &mut Ui,
    page: &EmbeddingSpacePage,
    enabled: bool,
    actions: &mut Vec<ConnectionAction>,
) {
    let name = "Stop using embedding space";
    if widgets::named_button(ui, enabled, "Stop using", name) {
        configure(
            actions,
            "Clear embedding selection".into(),
            RouterConfigAction::ClearEmbeddingSpace {
                expected_selection_revision: page.selection_revision.clone(),
            },
        );
    }
}
impl EmbeddingSpacesPanel {
    /// The page of spaces shown.
    pub fn page(&self) -> Option<&EmbeddingSpacePage> {
        self.spaces.items.first()
    }
    pub fn loaded(&mut self, page: EmbeddingSpacePage) {
        self.spaces.replace(vec![page]);
        self.error = None;
    }
    pub fn qualifying(&self) -> bool {
        self.page().is_some_and(|p| {
            p.items
                .0
                .iter()
                .any(|r| wire_name(&r.status) == "Qualifying")
        })
    }
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        connections: &[ConnectionRecord],
        idle: bool,
        actions: &mut Vec<ConnectionAction>,
    ) {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Embedding spaces", "");
            let reload = "Reload embedding spaces";
            if widgets::named_button(ui, true, "Reload", reload) {
                actions.push(ConnectionAction::EmbeddingSpaces { cursor: None });
            }
            // A background refresh keeps its layout and inspected revisions. Current-source
            // validation and CAS still run when a user submits a retained action.
            ui.add_visible(self.spaces.loading(), egui::Spinner::new());
        });
        widgets::caption(
            ui,
            "What future indexing and searches use. Nothing is selected automatically; without \
             a selected space, retrieval can report its lexical fallback.",
        );
        if let Some(error) = self.error.as_ref().or(self.spaces.error.as_ref()) {
            chip(ui, error, Tone::Bad);
        }
        let actionable = idle && (!self.spaces.loading() || self.page().is_some());
        if let Some(reason) = self.page().and_then(|p| p.availability_reason.as_ref()) {
            chip(ui, &reason.0, Tone::Attention);
        }
        ui.add_space(4.0);
        let page = self.page().cloned();
        widgets::row_group(ui, |ui| {
            let records = page
                .iter()
                .flat_map(|p| p.items.0.iter().map(move |r| (p, r)));
            let mut divided = false;
            for (page, record) in records {
                ui.push_id(record.id.as_str(), |ui| {
                    self.space_ui(ui, page, record, divided, actionable, actions);
                });
                divided = true;
            }
            // The space in use can be on another page than the one shown.
            if let Some(page) = &page
                && let Some(id) = &page.selected_candidate_id
                && !page.items.0.iter().any(|r| &r.id == id)
            {
                let row = widgets::Row {
                    title: id.as_str(),
                    caption: "In use. Its details are on another page of this list.",
                    divided,
                    ..Default::default()
                };
                row.show(
                    ui,
                    None,
                    &mut *actions,
                    |ui, actions| stop_using(ui, page, actionable, actions),
                    |_, _| {},
                );
                divided = true;
            }
            self.add_ui(ui, connections, divided, actionable, actions);
        });
        if let Some(page) = &page
            && page.has_more
            && let Some(cursor) = &page.next_cursor
            && widgets::secondary_button(ui, "More embedding spaces").clicked()
        {
            actions.push(ConnectionAction::EmbeddingSpaces {
                cursor: Some(cursor.0.clone()),
            });
        }
    }

    fn space_ui(
        &mut self,
        ui: &mut Ui,
        page: &EmbeddingSpacePage,
        record: &EmbeddingSpaceRecord,
        divided: bool,
        actionable: bool,
        actions: &mut Vec<ConnectionAction>,
    ) {
        let id = record.id.as_str();
        let state = wire_name(&record.status);
        let used = page.selected_candidate_id.as_ref() == Some(&record.id);
        let mut open = self.open.as_deref() == Some(id);
        let before = open;
        let row = widgets::Row {
            id,
            title: &record.name.0,
            caption: &format!(
                "{} · {} dimensions · {}",
                record.upstream_model_id.0,
                record.dimensions.0,
                wire_name(&record.metric)
            ),
            divided,
            alert: record
                .reason
                .as_ref()
                .map(|r| (r.0.as_str(), Tone::Attention)),
            ..Default::default()
        };
        row.show(
            ui,
            Some(&mut open),
            actions,
            |ui, actions| {
                let name = &record.name.0;
                if used {
                    stop_using(ui, page, actionable, actions);
                    chip(ui, "In use", Tone::Good);
                    return;
                }
                let text = format!("Use embedding space {name}");
                if state == "Qualified" && widgets::named_button(ui, actionable, "Use", &text) {
                    configure(
                        actions,
                        format!("Select embedding space {name}"),
                        RouterConfigAction::SelectEmbeddingSpace {
                            candidate_id: record.id.clone(),
                            expected_revision: record.revision.clone(),
                            expected_selection_revision: page.selection_revision.clone(),
                        },
                    );
                }
                chip(ui, &state, Tone::Neutral);
            },
            |ui, actions| {
                let mut facts = vec![
                    ("Status", state.clone()),
                    ("Space", record.space_id.as_str().to_owned()),
                ];
                if let Some(operation) = &record.qualification_operation {
                    facts.push((
                        "Qualification operation",
                        format!(
                            "{} ({})",
                            operation.operation_id.0.as_str(),
                            wire_name(&operation.state)
                        ),
                    ));
                }
                widgets::facts(ui, facts);
                let name = &record.name.0;
                ui.horizontal_wrapped(|ui| {
                    let text = format!("Queue qualification for {name} (may incur usage)");
                    if record.can_qualify
                        && widgets::named_button(ui, actionable, "Qualify (may incur usage)", &text)
                    {
                        configure(
                            actions,
                            format!("Queue qualification for {name}"),
                            RouterConfigAction::QualifyEmbeddingSpace {
                                candidate_id: record.id.clone(),
                                expected_revision: record.revision.clone(),
                            },
                        );
                    }
                    let text = format!("Configure price for {name}");
                    if let Some(model) = &record.pricing_model_id
                        && widgets::named_button(ui, actionable, "Configure price", &text)
                    {
                        actions.push(ConnectionAction::EmbeddingPrice(model.as_str().into()));
                    }
                });
                if record.can_qualify {
                    widgets::caption(
                        ui,
                        "Qualification sends one fixed probe through that connection and records \
                         its usage.",
                    );
                }
            },
        );
        if open != before {
            self.open = open.then(|| id.to_owned());
        }
    }

    fn add_ui(
        &mut self,
        ui: &mut Ui,
        connections: &[ConnectionRecord],
        divided: bool,
        actionable: bool,
        actions: &mut Vec<ConnectionAction>,
    ) {
        let row = widgets::Row {
            title: "Add an embedding space",
            caption: "An embedding connection, a model and its vector shape.",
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
                    ("Cancel", "Cancel adding an embedding space")
                } else {
                    ("Add", "Add an embedding space")
                };
                if widgets::named_button(ui, true, text, name) {
                    s.adding = !s.adding;
                }
            },
            |ui, (s, actions)| {
                ui.add_enabled_ui(actionable, |ui| s.form_ui(ui, connections, actions));
            },
        );
    }

    fn form_ui(
        &mut self,
        ui: &mut Ui,
        connections: &[ConnectionRecord],
        actions: &mut Vec<ConnectionAction>,
    ) {
        field(ui, "Embedding space name", &mut self.name);
        let current = self
            .connection
            .as_ref()
            .and_then(|(id, _)| connections.iter().find(|c| c.id.as_str() == id));
        egui::ComboBox::from_label("Embedding connection")
            .selected_text(current.map_or("Choose an embedding connection", |c| c.name.0.as_str()))
            .show_ui(ui, |ui| {
                for c in connections
                    .iter()
                    .filter(|c| wire_name(&c.profile) == "Embedding")
                {
                    if ui
                        .selectable_label(
                            self.connection
                                .as_ref()
                                .is_some_and(|(id, _)| id == c.id.as_str()),
                            &c.name.0,
                        )
                        .clicked()
                    {
                        self.connection = Some((c.id.as_str().into(), c.revision.as_str().into()));
                    }
                }
            });
        field(ui, "Embedding upstream model", &mut self.model);
        field(ui, "Embedding dimensions (1–65536)", &mut self.dimensions);
        ui.checkbox(&mut self.parameter, "Send dimensions parameter");
        ui.checkbox(&mut self.l2, "Use L2 distance instead of Cosine");
        if self.l2 {
            ui.label(
                "Conventions search requires Cosine. With L2, it reports lexical \
                fallback.",
            );
        }
        let dimensions = self
            .dimensions
            .parse::<u32>()
            .ok()
            .filter(|d| (1..=65536).contains(d));
        let valid = self.connection.is_some()
            && !self.name.trim().is_empty()
            && !self.model.trim().is_empty()
            && dimensions.is_some();
        if ui
            .add_enabled(valid, egui::Button::new("Create embedding space"))
            .clicked()
            && let (Some((connection, revision)), Some(dimensions)) = (&self.connection, dimensions)
        {
            match create_action(
                &self.name,
                connection,
                revision,
                &self.model,
                dimensions,
                self.parameter,
                self.l2,
            ) {
                Some(action) => {
                    configure(actions, "Create embedding space".into(), action);
                    self.adding = false;
                }
                None => {
                    self.error = Some(
                        "The embedding space is not valid: check the name, the connection and \
                        the model."
                            .into(),
                    )
                }
            }
        }
        widgets::caption(ui, "Creating a space sends no inference.");
    }
}
