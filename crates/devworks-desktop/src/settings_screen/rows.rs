//! One setting as one row: its label, a line on what it does and its control. Everything else
//! about it stands behind the arrow.
use super::*;
use crate::backend::SecretStoreStatus;
use devworks_core::settings::catalog::{Adoption, ScopeKind};
use devworks_core::settings::validate::codes;

/// What the editors of one row work on.
struct Editing<'a> {
    item: &'a Item,
    label: &'static str,
    buffers: &'a mut HashMap<&'static str, String>,
    numbers: &'a mut HashMap<&'static str, units::Entry>,
    secret_inputs: &'a mut HashMap<&'static str, secrets::Input>,
    secret_store: Option<&'a SecretStoreStatus>,
    saving: bool,
    /// A credential for this setting is on its way to the secret store.
    intake_pending: bool,
    explained: bool,
    actions: &'a mut Vec<SettingsAction>,
    edit: Option<Value>,
    discard: bool,
    inherit: bool,
    open: bool,
}

impl SettingsScreen {
    /// Settings that stand together, such as those a search found on one page.
    pub(super) fn rows_ui(
        &mut self,
        ui: &mut Ui,
        keys: &[&'static str],
        actions: &mut Vec<SettingsAction>,
    ) {
        widgets::row_group(ui, |ui| {
            for (i, key) in keys.iter().enumerate() {
                self.item_ui(ui, key, i > 0, actions);
            }
        });
    }

    pub(super) fn item_ui(
        &mut self,
        ui: &mut Ui,
        key: &'static str,
        divided: bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        let Some(view) = &self.view else { return };
        let Some(item) = view.item(key).cloned() else {
            return;
        };
        let d = item.descriptor;
        let role = pages::ROLE_KEYS.contains(&key);
        let label = text::label(d);
        let changed = view
            .conflict
            .as_ref()
            .is_some_and(|c| c.changed.contains(&key));
        let mut alert = alert(&item, changed);
        if d.kind == ValueKind::SecretRef
            && let Some(store) = &self.connections.secret_store
            && let Some(why) = &store.unavailable
        {
            alert = Some((format!("Credential store unavailable: {why}"), Tone::Bad));
        }
        let row = widgets::Row {
            title: label,
            caption: text::line(key),
            divided,
            // The text box of a role is all there is to see of its draft.
            pinned: role && item.is_dirty(),
            alert: alert.as_ref().map(|(text, tone)| (text.as_str(), *tone)),
        };
        if role && !item.is_dirty() {
            // The Roles and skills panel edits it.
            row.show(ui, None, &mut (), |_, _| {}, |_, _| {});
            return;
        }
        let mut open = self.open.contains(key);
        let mut st = Editing {
            item: &item,
            label,
            buffers: &mut self.buffers,
            numbers: &mut self.numbers,
            secret_inputs: &mut self.secret_inputs,
            secret_store: self.connections.secret_store.as_ref(),
            saving: self.saving,
            intake_pending: self.secret_intake.as_deref() == Some(key),
            explained: self.explained.contains(key),
            actions,
            edit: None,
            discard: false,
            inherit: false,
            open: false,
        };
        ui.push_id(key, |ui| {
            row.show(
                ui,
                Some(&mut open),
                &mut st,
                |ui, st| st.controls_ui(ui),
                |ui, st| st.details_ui(ui),
            );
        });
        let Editing {
            edit,
            discard,
            inherit,
            open: show,
            ..
        } = st;
        if open || show {
            self.open.insert(key);
        } else {
            self.open.remove(key);
        }
        let Some(view) = &mut self.view else { return };
        if discard || inherit {
            if discard {
                view.discard(key);
            } else {
                let _ = view.inherit(key);
            }
            self.buffers.remove(key);
            self.numbers.remove(key);
            self.secret_inputs.remove(key);
        } else if let Some(v) = edit {
            let _ = view.edit(key, v);
        }
    }
}

/// What is wrong with a setting, in the words and units its row uses.
pub(crate) fn alert(item: &Item, changed: bool) -> Option<(String, Tone)> {
    let d = item.descriptor;
    let mut lines = Vec::new();
    let mut tone = Tone::Attention;
    let typed = number_draft(item).and_then(|(number, entry)| number.value(&entry).err());
    if let Some(why) = typed {
        tone = Tone::Bad;
        lines.push(why);
    } else {
        for issue in &item.issues {
            if issue.blocking {
                tone = Tone::Bad;
            }
            lines.push(match d.kind {
                ValueKind::Integer { min, max } if issue.code == codes::RANGE => {
                    let range = text::number_of(d.key).measure.range(min, max);
                    format!("Enter {range}.")
                }
                _ => issue.message.replace(d.label, text::label(d)),
            });
        }
    }
    if changed {
        let now = text::value(d, &item.effective);
        lines.push(format!(
            "Changed elsewhere to: {now}. Saving replaces that."
        ));
    }
    if let Health::Unavailable(why) = &item.health {
        lines.push(format!("Unavailable: {why}"));
    }
    (!lines.is_empty()).then(|| (lines.join("\n"), tone))
}

/// A number typed so far that is no value yet: its draft is the text.
fn number_draft(item: &Item) -> Option<(units::Number, units::Entry)> {
    let ValueKind::Integer { .. } = item.descriptor.kind else {
        return None;
    };
    let number = text::number_of(item.descriptor.key);
    let typed = item.shown().as_str()?;
    Some((number, units::Entry::restore(number.measure, typed)))
}

/// The number editor of a setting; `id` keeps the keyboard in it while the page around it moves.
/// Returns the new draft when it changed: the stored value, or the text itself while that is no
/// value.
pub(crate) fn number_editor(
    ui: &mut Ui,
    id: egui::Id,
    item: &Item,
    numbers: &mut HashMap<&'static str, units::Entry>,
) -> Option<Value> {
    let d = item.descriptor;
    let number = text::number_of(d.key);
    let draft = |entry: &units::Entry| match number.value(entry) {
        Ok(v) => json!(v),
        Err(_) => json!(entry.draft(number.measure)),
    };
    // What is typed stays as typed for as long as it means the value the setting has.
    if numbers.get(d.key).map(draft).as_ref() != Some(item.shown()) {
        let entry = number_draft(item).map_or_else(
            || number.entry(item.shown().as_i64().unwrap_or_default()),
            |(_, entry)| entry,
        );
        numbers.insert(d.key, entry);
    }
    let entry = numbers.get_mut(d.key)?;
    units::editor(ui, id, number, entry, text::label(d)).then(|| draft(entry))
}

pub(super) fn named(
    r: egui::Response,
    role: egui::Role,
    name: impl Into<String>,
) -> egui::Response {
    let (enabled, name) = (r.enabled(), name.into());
    r.widget_info(|| egui::WidgetInfo::labeled(role, enabled, name.clone()));
    r
}

impl Editing<'_> {
    /// The text field of the setting, wherever on the page it stands.
    fn id(&self) -> egui::Id {
        egui::Id::unique(("setting", self.item.descriptor.key))
    }

    /// The control on the row, then (to its left) what is unusual about the setting.
    fn controls_ui(&mut self, ui: &mut Ui) {
        let item = self.item;
        let d = item.descriptor;
        let shown = item.shown();
        if d.locked() {
            ui.label(RichText::new(text::value(d, shown)).color(theme::MUTED));
            return;
        }
        let room = ui.available_width();
        // Widgets that belong together keep their order on either side of the row.
        let together = |ui: &mut Ui, width: f32, add: &mut dyn FnMut(&mut Ui)| {
            let size = egui::vec2(width.min(room), ui.spacing().interact_size.y);
            let layout = egui::Layout::left_to_right(egui::Align::Center);
            ui.allocate_ui_with_layout(size, layout, |ui| add(ui));
        };
        match d.kind {
            ValueKind::Bool => {
                let mut v = shown.as_bool().unwrap_or(false);
                let state = if v { "On" } else { "Off" };
                let r = named(ui.checkbox(&mut v, state), egui::Role::CheckBox, self.label);
                if r.changed() {
                    self.edit = Some(json!(v));
                }
            }
            ValueKind::Integer { .. } => {
                self.edit = number_editor(ui, self.id(), item, self.numbers)
            }
            ValueKind::Choice(options) => {
                let current = shown.as_str().unwrap_or_default();
                let r = egui::ComboBox::from_id_salt(d.key)
                    .width(150.0)
                    .selected_text(text::choice(current))
                    .show_ui(ui, |ui| {
                        for o in options {
                            if ui
                                .selectable_label(current == *o, text::choice(o))
                                .clicked()
                            {
                                self.edit = Some(json!(o));
                            }
                        }
                    })
                    .response;
                named(r, egui::Role::ComboBox, self.label);
            }
            ValueKind::Directory => together(ui, 340.0, &mut |ui| {
                let mut path = shown.as_str().unwrap_or_default().to_owned();
                let choose = 84.0;
                let r = ui.add(
                    egui::TextEdit::singleline(&mut path)
                        .id(self.id())
                        .desired_width((ui.available_width() - choose).max(120.0)),
                );
                if named(r, egui::Role::TextInput, self.label).changed() {
                    self.edit = Some(json!(path));
                }
                let name = format!("Choose directory for {}", self.label);
                if named(ui.button("Choose…"), egui::Role::Button, name).clicked() {
                    self.actions
                        .push(SettingsAction::ChooseDirectory(d.key.to_owned()));
                }
            }),
            ValueKind::ModelList => {
                let width = 300.0_f32.min(room);
                self.edit = self.list_editor(ui, "Model IDs, comma separated", width, 1);
            }
            ValueKind::SecretRef => {
                let stored = shown.get("secretRef").is_some();
                let (what, tone) = if stored {
                    ("Replace", Tone::Good)
                } else {
                    ("Enter", Tone::Neutral)
                };
                let b = widgets::secondary_button(ui, what);
                let b = named(b, egui::Role::Button, format!("{what} {}", self.label));
                self.open |= b.clicked();
                chip(ui, text::value(d, shown), tone);
            }
            ValueKind::ExecutableNames
            | ValueKind::ToolOverrides
            | ValueKind::PackageIndexSources => {
                let b = widgets::secondary_button(ui, "Edit");
                let b = named(b, egui::Role::Button, format!("Edit {}", self.label));
                self.open |= b.clicked();
                widgets::caption(ui, text::value(d, shown));
            }
            ValueKind::PackageConnections => widgets::caption(ui, text::value(d, shown)),
            ValueKind::Instructions => {}
        }
        if item.issues.iter().any(|i| i.blocking) {
            chip(ui, "Not valid", Tone::Bad);
        } else if item.is_dirty() {
            chip(ui, "Unsaved", Tone::Accent);
        } else if item.status == Status::Overridden && d.kind != ValueKind::SecretRef {
            chip(ui, "Changed", Tone::Neutral);
        }
        if d.not_yet_active() {
            chip(ui, "Not yet active", Tone::Attention);
        }
    }

    fn details_ui(&mut self, ui: &mut Ui) {
        let item = self.item;
        let d = item.descriptor;
        match d.kind {
            ValueKind::SecretRef => secrets::editor(
                ui,
                self.secret_inputs.entry(d.key).or_default(),
                item,
                self.saving,
                self.secret_store,
                self.actions,
            ),
            _ => self.edit = self.edit.take().or_else(|| self.wide_editor(ui)),
        }
        ui.label(RichText::new(d.description).small().color(theme::MUTED));
        let mut facts = vec![(
            "In effect",
            format!(
                "{} · {}",
                text::value(d, &item.effective),
                text::source(&item.source)
            ),
        )];
        if !d.locked() {
            facts.push(("Default", text::value(d, &(d.default)())));
            if let ValueKind::Integer { min, max } = d.kind {
                facts.push(("Allowed", text::number_of(d.key).measure.range(min, max)));
            }
            let scope = match (
                d.allows(ScopeKind::Project),
                d.allows(ScopeKind::Repository),
            ) {
                (_, true) => "The workspace, a project or a repository",
                (true, false) => "The workspace or a project",
                (false, false) => "The workspace only",
            };
            facts.push(("Can be set for", scope.into()));
            facts.push(("Takes effect", adoption_label(d.adoption).into()));
        }
        if d.kind == ValueKind::Directory || d.key == KEEP_AWAKE {
            let health = match &item.health {
                Health::NotChecked => "Not checked yet".to_owned(),
                Health::Available => "Available".to_owned(),
                Health::Unavailable(why) => format!("Unavailable: {why}"),
            };
            facts.push(("Right now", health));
        }
        facts.push(("Key", d.key.to_owned()));
        widgets::facts(ui, facts);
        if self.explained && item.chain.len() > 1 {
            for layer in &item.chain {
                let source = text::source(&layer.source);
                widgets::caption(ui, format!("{source}: {}", text::value(d, &layer.value)));
            }
        }
        let overridden = item.status == Status::Overridden;
        if !item.is_dirty() && !overridden {
            return;
        }
        ui.horizontal_wrapped(|ui| {
            let mut button = |enabled: bool, shown: &str, name: String| {
                let b = ui
                    .add_enabled_ui(enabled, |ui| widgets::secondary_button(ui, shown))
                    .inner;
                named(b, egui::Role::Button, name).clicked()
            };
            let label = self.label;
            if item.is_dirty() {
                let name = format!("Discard change to {label}");
                self.discard = button(!self.intake_pending, "Discard change", name);
            }
            if overridden {
                let name = format!("Reset {label} to default");
                self.inherit = button(!self.intake_pending, "Reset to default", name);
                if button(true, "Explain source", format!("Explain source of {label}")) {
                    self.actions.push(SettingsAction::Explain(d.key.to_owned()));
                }
            }
        });
    }

    /// A list typed as names between commas.
    fn list_editor(&mut self, ui: &mut Ui, hint: &str, width: f32, rows: usize) -> Option<Value> {
        let id = self.id();
        let key = self.item.descriptor.key;
        let shown = self.item.shown();
        let draft = |typed: &String| {
            let names = typed.split([',', '\n']).map(str::trim);
            json!(names.filter(|s| !s.is_empty()).collect::<Vec<_>>())
        };
        // As for a number: typed text stays while it means the value the setting has.
        if self.buffers.get(key).map(draft).as_ref() != Some(shown) {
            let names = shown.as_array().into_iter().flatten();
            let names: Vec<&str> = names.filter_map(Value::as_str).collect();
            self.buffers.insert(key, names.join(", "));
        }
        let buffer = self.buffers.get_mut(key)?;
        let field = if rows > 1 {
            egui::TextEdit::multiline(buffer).desired_rows(rows)
        } else {
            egui::TextEdit::singleline(buffer)
        };
        let r = ui.add(field.id(id).hint_text(hint).desired_width(width));
        let changed = named(r, egui::Role::TextInput, self.label).changed();
        changed.then(|| draft(buffer))
    }

    /// The editors that need the width of the page.
    fn wide_editor(&mut self, ui: &mut Ui) -> Option<Value> {
        let d = self.item.descriptor;
        let shown = self.item.shown().clone();
        match d.kind {
            ValueKind::Instructions => {
                let mut text = shown.as_str().unwrap_or_default().to_owned();
                let r = ui.add(
                    egui::TextEdit::multiline(&mut text)
                        .id(self.id())
                        .desired_rows(4)
                        .desired_width(f32::INFINITY),
                );
                named(r, egui::Role::TextInput, self.label)
                    .changed()
                    .then(|| json!(text))
            }
            ValueKind::ExecutableNames => {
                self.list_editor(ui, "Command names, comma separated", f32::INFINITY, 3)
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
                        let mut selected =
                            choices.get(&key).and_then(Value::as_bool).unwrap_or(true);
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
                let buffer = self.buffers.entry(d.key).or_default();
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
                        let label = format!("{} {} location", self.label, n + 1);
                        changed |= labeled(r, egui::Role::TextInput, label).changed();
                        let r = ui.add(
                            egui::TextEdit::singleline(key)
                                .hint_text("Publisher key (64 hex digits)")
                                .desired_width(240.0),
                        );
                        let label = format!("{} {} key", self.label, n + 1);
                        changed |= labeled(r, egui::Role::TextInput, label).changed();
                        let label = format!("Remove {} {}", self.label, n + 1);
                        if labeled(ui.button("Remove"), egui::Role::Button, label).clicked() {
                            remove = Some(n);
                        }
                    });
                }
                if let Some(n) = remove {
                    sources.remove(n);
                    changed = true;
                }
                let label = format!("Add {}", self.label);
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
            _ => None,
        }
    }
}

fn adoption_label(a: Adoption) -> &'static str {
    match a {
        Adoption::Immediate => "Right away",
        Adoption::NextSafeStep => "At each running agent's next safe step",
        Adoption::NextAdmission => "The next time DevWorks needs it, running work included",
        Adoption::NewClonesOnly => "For new clones only; existing repositories keep their paths",
    }
}
