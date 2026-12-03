//! Settings → Roles and skills (DW-34: SKILL-01/02/04/08, CAP-ROLES). File-backed skills and
//! per-role instructions with their revision history, human drafts and restores. Every read
//! and change is a gateway operation the shell submits for this panel; agent proposals are
//! decided in Approvals, never here.
use crate::instructions_ops::{self as iop, Kind, Origin, State};
use crate::paged::{Fetch, Paged};
use crate::settings_screen::text;
use crate::theme;
use crate::widgets::{self, Tone, ViewState, chip};
use devworks_core::protocol::records::{
    EvalSkillDeliveryPage, EvalSkillDeliveryRow, InstructionRecord, ProjectRecord, SkillResource,
};
use devworks_core::settings::catalog::AgentRole;
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What the panel asks the shell to do.
#[derive(Clone, Debug, PartialEq)]
pub enum InstructionAction {
    /// Discover every skill (all pages) and read every role's active record.
    Load,
    /// Load the selected item's history, shown text and resources.
    LoadDetail,
    /// Load the text of one revision (from the loaded history) of the selected item.
    View(i64),
    /// A human draft: `target` is `(instructionId, latest revision)`, `None` a new harness skill.
    /// `project` is the project whose own skill store the skill lives in (`None`: the
    /// workspace); an existing item is saved in its own scope.
    Save {
        kind: Kind,
        project: Option<String>,
        target: Option<(String, i64)>,
        name: String,
        text: String,
    },
    /// Restore (activate) an approved revision.
    Restore {
        kind: Kind,
        id: String,
        expected: i64,
        target: i64,
    },
    ReviewObserved {
        id: String,
        target: i64,
        digest: String,
    },
    /// Turn a skill off or on; `expected` is its latest revision.
    SetEnabled {
        id: String,
        expected: i64,
        enabled: bool,
    },
    OpenApprovals,
    MeasureSkillDelivery {
        next: bool,
    },
}

/// The item whose detail is shown.
#[derive(Clone, Debug)]
pub struct Selection {
    pub kind: Kind,
    pub id: String,
    /// The `name` a draft of this item states (skill name, or role key).
    pub draft_name: String,
    pub title: String,
    pub record: InstructionRecord,
}

#[derive(Default)]
pub struct Detail {
    /// Fences the text reply (one document, not a list) on its own, so viewing another
    /// revision never strands the history or resource listing in flight.
    pub text_generation: u64,
    /// The revision the resource listing belongs to (its pages are requested with it).
    pub resources_revision: Option<i64>,
    /// The selected item's history, every page read before it shows.
    pub history: Paged<InstructionRecord>,
    /// The revision whose text is shown and its text (`None` while loading).
    pub shown: Option<i64>,
    pub text: Option<Result<String, String>>,
    pub resources: Paged<SkillResource>,
    /// The text and resources wait for the history: they load from its current revision, so
    /// the shown text and the save's expected revision come from one observation.
    pub follow_history: bool,
}
impl Detail {
    pub fn latest(&self) -> Option<i64> {
        match self.history.result() {
            Some(Ok(h)) => iop::latest_revision(h),
            _ => None,
        }
    }
}

/// A change submitted for this panel and not yet settled.
#[derive(Clone, Debug)]
pub struct Pending {
    pub token: u64,
    pub kind: Kind,
    /// The draft (target, name) and its text, or `None` for a restore.
    pub draft: Option<(Option<(String, i64)>, String)>,
    /// The project the draft is scoped to (`None`: the workspace).
    pub project: Option<String>,
    pub stage: Stage,
    /// `Some(enabled)` for a skill switched off or on.
    pub toggle: Option<bool>,
    /// The staged text file, owned until its `artifacts.save` has a definite outcome.
    pub staged: Option<PathBuf>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Preparing,
    Storing,
    Saving,
    /// The outcome is unknown; the shell's Confirm outcomes resubmits the exact frame.
    Unknown,
}

#[derive(Default)]
pub struct InstructionsPanel {
    pub requested: bool,
    /// The discovered skills: the workspace's, then each active project's, read as one list.
    pub skills: Paged<InstructionRecord>,
    /// Active role records by role item ID (absent while loading).
    pub roles: BTreeMap<String, Result<InstructionRecord, String>>,
    pub selected: Option<Selection>,
    pub detail: Detail,
    /// The edited text of the selected item.
    pub editor: Option<Editor>,
    /// A new harness skill being written (name, text).
    pub new_skill: Option<(String, String)>,
    /// The project the new skill is for (`None`: the workspace, every project).
    pub new_skill_project: Option<String>,
    /// The projects a skill can be scoped to, as the shell last read them (id, name).
    pub projects: Vec<(String, String)>,
    /// Every active project, gathered page by page by this panel (the shell's own list holds
    /// only the pages the Projects screen has shown).
    pub all_projects: Paged<ProjectRecord>,
    /// The workspace's discovery request, held until the project list is complete.
    pub held_discovery: Option<Fetch>,
    /// Projects whose own skills the running discovery has still to read, and the one it is
    /// reading now.
    pub discover_queue: Vec<String>,
    pub discover_project: Option<String>,
    pub pending: Option<Pending>,
    pub message: Option<(Tone, String)>,
    pub sequence: u64,
    pub skill_delivery_pending: Option<u64>,
    pub skill_delivery: Option<Result<EvalSkillDeliveryPage, String>>,
    /// The selected item was drawn this frame.
    shown: bool,
    folders_open: bool,
    delivery_open: bool,
    /// A refresh is re-reading the selected item's record: its details load once that record
    /// arrives, so the shown text and the expected revision come from the same observation.
    pub reload_selected: bool,
}

/// Text being edited and the newest revision it was based on. A save expects that revision, so
/// a revision recorded since (by a refresh, another client or a file edit) is a conflict
/// rather than silently overwritten.
#[derive(Clone, Debug)]
pub struct Editor {
    pub text: String,
    pub base: i64,
}

impl InstructionsPanel {
    pub fn next_token(&mut self) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.sequence
    }
    /// Selects an item and resets its detail (a new generation fences older replies).
    pub fn select(&mut self, selection: Selection) {
        // The lists keep their request counters, so a reply to the previous item's read stays
        // refused.
        let mut history = std::mem::take(&mut self.detail.history);
        let mut resources = std::mem::take(&mut self.detail.resources);
        history.reset();
        resources.reset();
        self.detail = Detail {
            history,
            resources,
            text_generation: self.detail.text_generation.wrapping_add(1),
            shown: Some(selection.record.revision.get()),
            ..Detail::default()
        };
        self.editor = None;
        self.selected = Some(selection);
    }
    pub fn skill_selection(record: &InstructionRecord) -> Selection {
        Selection {
            kind: Kind::Skill,
            id: record.id.as_str().to_owned(),
            draft_name: record.name.0.clone(),
            title: record.name.0.clone(),
            record: record.clone(),
        }
    }
    pub fn role_selection(role: AgentRole, record: &InstructionRecord) -> Selection {
        Selection {
            kind: Kind::Role,
            id: record.id.as_str().to_owned(),
            draft_name: role.as_str().to_owned(),
            title: iop::role_title(role).to_owned(),
            record: record.clone(),
        }
    }
    fn busy(&self) -> bool {
        self.pending.is_some()
    }
    fn project_name(&self, id: &str) -> String {
        self.projects
            .iter()
            .find(|(p, _)| p == id)
            .map_or_else(|| id.to_owned(), |(_, name)| name.clone())
    }

    pub fn ui(&mut self, ui: &mut Ui, online: bool, actions: &mut Vec<InstructionAction>) {
        if !online {
            widgets::state_block(
                ui,
                &ViewState::Offline {
                    reason: "Roles and skills need the running application.".into(),
                },
            );
            return;
        }
        if !self.requested {
            self.requested = true;
            actions.push(InstructionAction::Load);
        }
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Role instructions", "");
            if widgets::named_button(ui, true, "Refresh", "Refresh roles and skills") {
                actions.push(InstructionAction::Load);
            }
            if widgets::secondary_button(ui, "Open Approvals").clicked() {
                actions.push(InstructionAction::OpenApprovals);
            }
            if let Some(p) = &self.pending {
                ui.spinner();
                widgets::caption(
                    ui,
                    match p.stage {
                        Stage::Preparing => "Preparing text…",
                        Stage::Storing => "Storing text…",
                        Stage::Saving => "Saving…",
                        Stage::Unknown => "Outcome not confirmed; use Confirm outcomes.",
                    },
                );
            }
        });
        widgets::caption(
            ui,
            "Instructions guide an agent; they never grant tools or permissions. Running agents \
             adopt a change at their next safe step. Changes agents propose wait in Approvals.",
        );
        if let Some((tone, text)) = &self.message {
            chip(ui, text.clone(), *tone);
        }
        ui.add_space(4.0);
        self.shown = false;
        self.roles_ui(ui, actions);
        ui.add_space(16.0);
        self.skills_ui(ui, actions);
        // An item that left its list, or whose list is being read, keeps its edit in view.
        if !self.shown
            && let Some(selection) = self.selected.clone()
        {
            ui.add_space(8.0);
            widgets::row_group(ui, |ui| {
                let caption = "Not in the list right now.";
                self.record_ui(ui, selection, caption, false, actions);
            });
        }
        ui.add_space(8.0);
    }

    /// Draws a role or a skill; the selected one shows its history, text and resources.
    fn record_ui(
        &mut self,
        ui: &mut Ui,
        selection: Selection,
        caption: &str,
        divided: bool,
        actions: &mut Vec<InstructionAction>,
    ) {
        let skill = selection.kind == Kind::Skill;
        let status = iop::record_status(&selection.record);
        let selected = self.selected.as_ref();
        let mut open = selected.is_some_and(|s| s.kind == selection.kind && s.id == selection.id);
        let before = open;
        self.shown |= open;
        let row = widgets::Row {
            title: &selection.title,
            caption,
            divided,
            // An edit is never folded away.
            pinned: open && self.editor.is_some(),
            ..Default::default()
        };
        ui.push_id(&selection.id, |ui| {
            row.show(
                ui,
                Some(&mut open),
                &mut (&mut *self, &mut *actions),
                |ui, _| status_chips(ui, &status, selection.record.revision.get(), skill, false),
                |ui, (s, actions)| s.detail_ui(ui, actions),
            );
        });
        if open && !before {
            self.shown = true;
            self.select(selection);
            actions.push(InstructionAction::LoadDetail);
        } else if before && !open {
            self.selected = None;
            self.editor = None;
        }
    }

    fn skills_ui(&mut self, ui: &mut Ui, actions: &mut Vec<InstructionAction>) {
        ui.horizontal_wrapped(|ui| {
            widgets::section_title(ui, "Skills", "");
            if self.new_skill.is_none()
                && widgets::named_button(ui, !self.busy(), "New skill", "New harness skill")
            {
                self.new_skill = Some((String::new(), String::new()));
            }
        });
        widgets::caption(
            ui,
            "Text agents can read when a task needs it. A change made on disk waits for you to \
             confirm it in the skill's history; until then the previous version stays active.",
        );
        ui.add_space(4.0);
        self.new_skill_ui(ui, actions);
        match self
            .skills
            .result()
            .map(|r| r.cloned().map_err(String::clone))
        {
            None => {
                widgets::state_block(
                    ui,
                    &ViewState::Loading {
                        what: "skills".into(),
                    },
                );
            }
            Some(Err(e)) => {
                let failed = ViewState::Failed {
                    what: "skills".into(),
                    error: e,
                };
                if widgets::state_block(ui, &failed) == widgets::StateAction::Retry {
                    actions.push(InstructionAction::Load);
                }
            }
            Some(Ok(list)) if list.is_empty() => {
                widgets::state_block(
                    ui,
                    &ViewState::Empty {
                        title: "No skills found".into(),
                        body: "Add a skill directory with a SKILL.md under ~/.agents/skills, or \
                           create a harness skill."
                            .into(),
                    },
                );
            }
            Some(Ok(list)) => {
                widgets::row_group(ui, |ui| {
                    for (i, record) in list.iter().enumerate() {
                        let mut caption = Vec::new();
                        if let Some(project) = iop::record_project(record) {
                            caption.push(format!("Project: {}", self.project_name(&project)));
                        }
                        caption.extend(iop::location(record));
                        let selection = Self::skill_selection(record);
                        self.record_ui(ui, selection, &caption.join(" · "), i > 0, actions);
                    }
                });
            }
        }
        ui.add_space(8.0);
        widgets::row_group(ui, |ui| {
            let mut open = self.folders_open;
            let row = widgets::Row {
                title: "Where skills are kept",
                caption: "Shared, harness and project folders, and which one wins.",
                ..Default::default()
            };
            row.show(
                ui,
                Some(&mut open),
                &mut (),
                |_, _| {},
                |ui, _| {
                    let folders = [
                        ("Shared", "~/.agents/skills. DevWorks never writes there."),
                        ("Harness", "<data folder>/skills"),
                        (
                            "Project",
                            "<data folder>/project-skills/<project>. Offered only to agents \
                             working in that project, where it takes precedence over a workspace \
                             skill of the same name.",
                        ),
                    ];
                    widgets::facts(ui, folders.map(|(name, text)| (name, text.to_owned())));
                },
            );
            self.folders_open = open;
            let mut open = self.delivery_open;
            let row = widgets::Row {
                title: "Skill delivery and context size",
                caption: "How often skills are offered and opened, and what they cost.",
                divided: true,
                ..Default::default()
            };
            row.show(
                ui,
                Some(&mut open),
                self,
                |_, _| {},
                |ui, s| s.delivery_ui(ui, actions),
            );
            self.delivery_open = open;
        });
    }

    fn delivery_ui(&mut self, ui: &mut Ui, actions: &mut Vec<InstructionAction>) {
        if ui
            .add_enabled(
                self.skill_delivery_pending.is_none(),
                egui::Button::new("Measure last 7 days"),
            )
            .clicked()
        {
            actions.push(InstructionAction::MeasureSkillDelivery { next: false });
        }
        if self.skill_delivery_pending.is_some() {
            ui.spinner();
        }
        match &self.skill_delivery {
            Some(Ok(page)) => {
                let scope = match &page.scope {
                    devworks_core::protocol::data::DataScope::Workspace => "Workspace sessions",
                    devworks_core::protocol::data::DataScope::Project { project_id } => {
                        project_id.0.as_str()
                    }
                };
                ui.label(format!(
                    "{} · {} native sessions · {} external MCP records unavailable",
                    scope,
                    page.coverage.native_sessions.get(),
                    page.coverage
                        .external_mcp_records_evidence_unavailable
                        .get()
                ));
                ui.label(format!("Unavailable session evidence · eligibility {} · delivery {} · reads {} · context size {}",
                                page.coverage.eligibility_evidence_unavailable.get(),
                                page.coverage.delivery_evidence_unavailable.get(),
                                page.coverage.opening_evidence_unavailable.get(),
                                page.coverage.always_on_evidence_unavailable.get()));
                for row in &page.items.0 {
                    match row {
                        EvalSkillDeliveryRow::Skill {
                            instruction_id,
                            revision,
                            eligible_sessions,
                            delivered_sessions,
                            delivery_observed_sessions,
                            opened_sessions,
                            opening_observed_sessions,
                            unreachable,
                            unused,
                        } => {
                            ui.label(format!(
                                "{} r{} · {} eligible · delivered {}/{} · opened {}/{}{}{}",
                                instruction_id.as_str(),
                                revision.get(),
                                eligible_sessions.get(),
                                delivered_sessions.get(),
                                delivery_observed_sessions.get(),
                                opened_sessions.get(),
                                opening_observed_sessions.get(),
                                if *unreachable { " · Unreachable" } else { "" },
                                if *unused { " · Unused" } else { "" }
                            ));
                        }
                        EvalSkillDeliveryRow::AlwaysOn {
                            role,
                            role_revision,
                            session_count,
                            median_tokens_times_two,
                            min_tokens,
                            max_tokens,
                            ..
                        } => {
                            ui.label(format!(
                                "{} · {} · {} sessions · median {} tokens · range {}–{}",
                                role.as_str(),
                                role_revision
                                    .as_ref()
                                    .map_or("Mixed revisions", |revision| revision.0.as_str()),
                                session_count.get(),
                                median_tokens_times_two.get() as f64 / 2.0,
                                min_tokens.get(),
                                max_tokens.get()
                            ));
                        }
                    }
                }
                if page.has_more
                    && ui
                        .add_enabled(
                            self.skill_delivery_pending.is_none(),
                            egui::Button::new("Next page"),
                        )
                        .clicked()
                {
                    actions.push(InstructionAction::MeasureSkillDelivery { next: true });
                }
            }
            Some(Err(error)) => {
                ui.label(error);
            }
            None => {}
        }
    }

    fn new_skill_ui(&mut self, ui: &mut Ui, actions: &mut Vec<InstructionAction>) {
        let busy = self.busy();
        let projects = &self.projects;
        let project = &mut self.new_skill_project;
        let Some((name, text)) = &mut self.new_skill else {
            return;
        };
        let mut close = false;
        egui::Frame::new()
            .stroke(theme::soft_line())
            .corner_radius(theme::radius())
            .inner_margin(theme::margin(8, 6))
            .show(ui, |ui| {
                ui.label("New harness skill");
                widgets::caption(
                    ui,
                    "The name is the skill's directory under <data folder>/skills, or under \
                     the project's own folder for a project skill (one path segment).",
                );
                let chosen = |p: &Option<String>| match p {
                    None => "Workspace (every project)".to_owned(),
                    Some(id) => projects
                        .iter()
                        .find(|(pid, _)| pid == id)
                        .map_or_else(|| id.clone(), |(_, n)| format!("Project: {n}")),
                };
                let r = egui::ComboBox::from_label("Skill scope")
                    .selected_text(chosen(project))
                    .show_ui(ui, |ui| {
                        ui.selectable_value(project, None, "Workspace (every project)");
                        for (id, name) in projects.iter() {
                            ui.selectable_value(
                                project,
                                Some(id.clone()),
                                format!("Project: {name}"),
                            );
                        }
                    });
                labelled(r.response, egui::Role::ComboBox, "Skill scope");
                if project.is_some() {
                    widgets::caption(
                        ui,
                        "Only agents working in this project are offered it, and it takes \
                         precedence there over a workspace skill of the same name.",
                    );
                }
                let r = ui.add(egui::TextEdit::singleline(name).hint_text("skill-name"));
                labelled(r, egui::Role::TextInput, "New skill name");
                let r = ui.add(
                    egui::TextEdit::multiline(text)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .code_editor(),
                );
                labelled(r, egui::Role::TextInput, "New skill text");
                let name_ok = iop::valid_skill_name(name);
                let text_ok = iop::savable_text(text);
                if !name.is_empty() && !name_ok {
                    widgets::caption(ui, "Use one directory name without separators.");
                }
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            name_ok && text_ok && !busy,
                            egui::Button::new("Create skill"),
                        )
                        .clicked()
                    {
                        actions.push(InstructionAction::Save {
                            kind: Kind::Skill,
                            project: project.clone(),
                            target: None,
                            name: name.clone(),
                            text: text.clone(),
                        });
                    }
                    if widgets::secondary_button(ui, "Cancel").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.new_skill = None;
            self.new_skill_project = None;
        }
    }

    fn roles_ui(&mut self, ui: &mut Ui, actions: &mut Vec<InstructionAction>) {
        widgets::row_group(ui, |ui| {
            for (i, role) in AgentRole::ALL.into_iter().enumerate() {
                let title = iop::role_title(role);
                let caption = text::line(role.instructions_key());
                let record = self.roles.get(&iop::role_id(role)).cloned();
                let (record, failed) = match record {
                    Some(Ok(record)) => (Some(record), None),
                    Some(Err(e)) => (None, Some(e)),
                    None => (None, None),
                };
                if let Some(record) = record {
                    let selection = Self::role_selection(role, &record);
                    self.record_ui(ui, selection, caption, i > 0, actions);
                    continue;
                }
                let row = widgets::Row {
                    title,
                    caption,
                    divided: i > 0,
                    alert: failed.as_deref().map(|e| (e, Tone::Bad)),
                    ..Default::default()
                };
                let loading = failed.is_none();
                row.show(
                    ui,
                    None,
                    &mut (),
                    |ui, _| {
                        ui.add_visible(loading, egui::Spinner::new());
                    },
                    |_, _| {},
                );
            }
        });
    }

    fn detail_ui(&mut self, ui: &mut Ui, actions: &mut Vec<InstructionAction>) {
        let Some(sel) = self.selected.clone() else {
            return;
        };
        let busy = self.busy();
        let status = iop::record_status(&sel.record);
        ui.horizontal_wrapped(|ui| {
            status_chips(
                ui,
                &status,
                sel.record.revision.get(),
                sel.kind == Kind::Skill,
                true,
            );
            if sel.kind == Kind::Role
                && AgentRole::parse(&sel.draft_name).is_some_and(AgentRole::read_only)
            {
                widgets::caption(ui, "Always read-only (harness policy)");
            }
        });
        if let Some(loc) = iop::location(&sel.record) {
            widgets::caption(ui, format!("Location: {loc}"));
        }
        let shared = status.origin == Origin::Shared;
        if shared {
            widgets::caption(
                ui,
                "Saving creates a harness override; the shared original is not changed.",
            );
        }
        let latest = self.detail.latest();
        if sel.kind == Kind::Skill {
            let label = if status.disabled {
                "Enable skill"
            } else {
                "Disable skill"
            };
            ui.horizontal_wrapped(|ui| {
                if ui
                    .add_enabled(!busy && latest.is_some(), egui::Button::new(label))
                    .clicked()
                    && let Some(expected) = latest
                {
                    actions.push(InstructionAction::SetEnabled {
                        id: sel.id.clone(),
                        expected,
                        enabled: status.disabled,
                    });
                }
                widgets::caption(
                    ui,
                    if status.disabled {
                        "Disabled: agents are not offered this skill. Its history is kept."
                    } else {
                        "Disabling keeps the skill and its history but stops offering it to agents."
                    },
                );
            });
        }

        // History
        ui.add_space(4.0);
        ui.label(RichText::new("History").strong());
        match self.detail.history.result() {
            None => {
                widgets::state_block(
                    ui,
                    &ViewState::Loading {
                        what: "history".into(),
                    },
                );
            }
            Some(Err(e)) => {
                if widgets::state_block(
                    ui,
                    &ViewState::Failed {
                        what: "history".into(),
                        error: e.clone(),
                    },
                ) == widgets::StateAction::Retry
                {
                    actions.push(InstructionAction::LoadDetail);
                }
            }
            Some(Ok(history)) if history.is_empty() => {
                widgets::state_block(
                    ui,
                    &ViewState::Empty {
                        title: "No revisions".into(),
                        body: "This item has no recorded revisions yet.".into(),
                    },
                );
            }
            Some(Ok(history)) => {
                for record in history {
                    let s = iop::record_status(record);
                    let revision = record.revision.get();
                    ui.horizontal_wrapped(|ui| {
                        ui.label(format!("Revision {revision}"));
                        chip(ui, s.state.label(), state_tone(s.state));
                        if !record.approved {
                            chip(ui, "not approved", Tone::Neutral);
                        } else if s.state != State::Approved {
                            chip(ui, "approved", Tone::Good);
                        }
                        if s.active {
                            chip(ui, "active", Tone::Accent);
                        }
                        if let Some(outcome) = iop::approval_outcome(record) {
                            chip(ui, outcome, Tone::Neutral);
                        }
                        if let Some(who) = iop::made_by(record) {
                            widgets::caption(ui, who);
                        }
                        if let Some(why) = &record.rationale {
                            widgets::caption(ui, format!("Why: {}", why.0));
                        }
                        if let Some(lessons) = iop::learned_from(record) {
                            widgets::caption(ui, lessons);
                        }
                        if self.detail.shown == Some(revision) {
                            widgets::caption(ui, "shown");
                        } else if widgets::secondary_button(
                            ui,
                            &format!("View revision {revision}"),
                        )
                        .clicked()
                        {
                            actions.push(InstructionAction::View(revision));
                        }
                        if iop::restorable(record) {
                            let label = format!("Restore revision {revision}");
                            if ui
                                .add_enabled(!busy && latest.is_some(), egui::Button::new(label))
                                .clicked()
                                && let Some(expected) = latest
                            {
                                actions.push(InstructionAction::Restore {
                                    kind: sel.kind,
                                    id: sel.id.clone(),
                                    expected,
                                    target: revision,
                                });
                            }
                        } else if iop::confirmable(record) {
                            let digest = record
                                .applicability
                                .0
                                .iter()
                                .find_map(|l| l.0.strip_prefix("digest:"));
                            if ui
                                .add_enabled(
                                    !busy && digest.is_some(),
                                    egui::Button::new(format!(
                                        "Review observed revision {revision}"
                                    )),
                                )
                                .clicked()
                                && let Some(digest) = digest
                            {
                                actions.push(InstructionAction::ReviewObserved {
                                    id: sel.id.clone(),
                                    target: revision,
                                    digest: digest.into(),
                                });
                            }
                        } else if !record.approved && !s.active && s.state == State::Proposed {
                            widgets::caption(ui, "Decided in Approvals");
                        }
                    });
                }
            }
        }

        // Text
        ui.add_space(4.0);
        ui.label(
            RichText::new(match self.detail.shown {
                Some(r) => format!("Text (revision {r})"),
                None => "Text".into(),
            })
            .strong(),
        );
        let mut start_edit = None;
        match &self.detail.text {
            None => {
                widgets::state_block(
                    ui,
                    &ViewState::Loading {
                        what: "instruction text".into(),
                    },
                );
            }
            Some(Err(e)) => {
                if widgets::state_block(
                    ui,
                    &ViewState::Failed {
                        what: "instruction text".into(),
                        error: e.clone(),
                    },
                ) == widgets::StateAction::Retry
                {
                    actions.push(InstructionAction::LoadDetail);
                }
            }
            Some(Ok(text)) if self.editor.is_none() => {
                let mut shown = text.as_str();
                let r = ui.add(
                    egui::TextEdit::multiline(&mut shown)
                        .desired_rows(6)
                        .desired_width(f32::INFINITY)
                        .code_editor(),
                );
                labelled(r, egui::Role::TextInput, &format!("{} text", sel.title));
                if ui
                    .add_enabled(
                        !busy && latest.is_some(),
                        egui::Button::new(if shared {
                            "Edit as harness override"
                        } else {
                            "Edit"
                        }),
                    )
                    .clicked()
                {
                    start_edit = latest.map(|base| Editor {
                        text: text.clone(),
                        base,
                    });
                }
            }
            Some(Ok(_)) => {}
        }
        if let Some(editor) = start_edit {
            self.editor = Some(editor);
        }
        let mut close = false;
        if let Some(Editor { text, base }) = &mut self.editor {
            let base = *base;
            let r = ui.add(
                egui::TextEdit::multiline(text)
                    .desired_rows(10)
                    .desired_width(f32::INFINITY)
                    .code_editor(),
            );
            labelled(
                r,
                egui::Role::TextInput,
                &format!("Edit {} text", sel.title),
            );
            if !iop::savable_text(text) {
                widgets::caption(ui, "Instruction text must not be blank.");
            }
            if latest.is_some_and(|latest| latest != base) {
                widgets::caption(
                    ui,
                    "A newer revision was recorded since editing began; saving reports a conflict.",
                );
            }
            ui.horizontal(|ui| {
                let enabled = !busy && iop::savable_text(text);
                if ui.add_enabled(enabled, egui::Button::new("Save")).clicked() {
                    actions.push(InstructionAction::Save {
                        kind: sel.kind,
                        project: iop::record_project(&sel.record),
                        target: Some((sel.id.clone(), base)),
                        name: sel.draft_name.clone(),
                        text: text.clone(),
                    });
                }
                if widgets::secondary_button(ui, "Cancel edit").clicked() {
                    close = true;
                }
            });
        }
        // Reset saves the role's catalog default text as a new revision; an earlier revision
        // is not assumed to hold it (it may be a customization recorded first).
        if sel.kind == Kind::Role
            && let Some(default) = iop::role_default_text(&sel.draft_name)
        {
            let enabled = !busy && latest.is_some();
            if ui
                .add_enabled(enabled, egui::Button::new("Reset to default"))
                .clicked()
                && let Some(expected) = latest
            {
                actions.push(InstructionAction::Save {
                    kind: Kind::Role,
                    project: None,
                    target: Some((sel.id.clone(), expected)),
                    name: sel.draft_name.clone(),
                    text: default,
                });
            }
        }
        if close {
            self.editor = None;
        }

        // Resources
        if sel.kind == Kind::Skill {
            ui.add_space(4.0);
            ui.label(RichText::new("Resources").strong());
            match self.detail.resources.result() {
                None => {
                    widgets::state_block(
                        ui,
                        &ViewState::Loading {
                            what: "resources".into(),
                        },
                    );
                }
                Some(Err(e)) => {
                    widgets::state_block(
                        ui,
                        &ViewState::Failed {
                            what: "resources".into(),
                            error: e.clone(),
                        },
                    );
                }
                Some(Ok(list)) if list.is_empty() => {
                    widgets::caption(ui, "No resource files beside the skill text.");
                }
                Some(Ok(list)) => {
                    widgets::caption(
                        ui,
                        format!(
                            "{} resource file{} (read-only; paths are kept with the skill \
                             directory)",
                            list.len(),
                            if list.len() == 1 { "" } else { "s" }
                        ),
                    );
                    for r in list {
                        let a = &r.artifact;
                        widgets::caption(
                            ui,
                            format!(
                                "{}{} · {} · {} bytes · sha256 {}",
                                r.path.0,
                                if r.executable { " (executable)" } else { "" },
                                a.media_type,
                                a.byte_length.get(),
                                &a.sha256.as_str()[..12]
                            ),
                        );
                    }
                }
            }
        }
    }
}

fn state_tone(state: State) -> Tone {
    match state {
        State::Approved => Tone::Good,
        State::Proposed => Tone::Attention,
        State::Rejected => Tone::Bad,
        State::Draft | State::Unknown => Tone::Neutral,
    }
}

/// The state of a record: with `all`, the ordinary facts too; on a row, only what is unusual.
fn status_chips(ui: &mut Ui, s: &iop::Status, revision: i64, skill: bool, all: bool) {
    if skill {
        chip(ui, s.origin.label(), Tone::Neutral);
    }
    if all {
        chip(ui, format!("revision {revision}"), Tone::Neutral);
        if s.active {
            chip(ui, "active", Tone::Accent);
        }
    }
    match s.effective {
        Some(true) if all => {
            chip(ui, "effective", Tone::Good);
        }
        Some(true) => {}
        Some(false) => {
            chip(ui, "overridden", Tone::Attention);
        }
        None => {}
    }
    if s.disabled {
        chip(ui, "disabled", Tone::Attention);
    }
    if s.missing {
        chip(ui, "missing", Tone::Bad);
    }
    if s.awaiting_confirmation {
        chip(ui, "awaiting your confirmation", Tone::Attention);
    }
    if s.disk_change_pending {
        chip(ui, "change on disk awaiting confirmation", Tone::Attention);
    }
}

fn labelled(r: egui::Response, role: egui::Role, label: &str) -> egui::Response {
    let enabled = r.enabled();
    let label = label.to_owned();
    r.widget_info(|| egui::WidgetInfo::labeled(role, enabled, label.clone()));
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::kittest::Queryable;

    fn rec(revision: i64) -> InstructionRecord {
        serde_json::from_value(serde_json::json!({
            "id": "skill-1", "revision": revision.to_string(), "name": "lint",
            "scope": {"kind": "Workspace"},
            "content": {"artifactId": "art-1", "versionId": "ver-1",
                "sha256": "a".repeat(64), "byteLength": "3", "mediaType": "text/markdown"},
            "approved": true, "applicability": ["origin:harness", "state:approved", "active"],
        }))
        .expect("record")
    }

    #[test]
    fn skill_delivery_report_is_reachable_from_roles_and_skills() {
        let panel = InstructionsPanel {
            requested: true,
            skills: Paged::from_items(vec![]),
            ..InstructionsPanel::default()
        };
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 1200.0))
            .build_ui_state(
                |ui, state: &mut (InstructionsPanel, Vec<InstructionAction>)| {
                    state.0.ui(ui, true, &mut state.1);
                },
                (panel, Vec::new()),
            );
        harness.run_steps(2);
        harness
            .get_by_label("Details of Skill delivery and context size")
            .click();
        harness.run_steps(6);
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Measure last 7 days")
            .click();
        harness.run_steps(2);
        assert!(
            harness
                .state()
                .1
                .contains(&InstructionAction::MeasureSkillDelivery { next: false })
        );
    }

    #[test]
    fn a_save_expects_the_revision_its_edit_began_from() {
        let mut panel = InstructionsPanel {
            requested: true,
            skills: Paged::from_items(vec![rec(2)]),
            ..InstructionsPanel::default()
        };
        panel.select(InstructionsPanel::skill_selection(&rec(1)));
        // A refresh has since loaded revision 2, recorded elsewhere while the edit was open.
        panel.detail.history = Paged::from_items(vec![rec(2), rec(1)]);
        panel.detail.text = Some(Ok("revision 2".into()));
        panel.editor = Some(Editor {
            text: "edited from revision 1".into(),
            base: 1,
        });
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 2400.0))
            .build_ui_state(
                |ui, state: &mut (InstructionsPanel, Vec<InstructionAction>)| {
                    let (panel, actions) = state;
                    panel.ui(ui, true, actions);
                },
                (panel, Vec::new()),
            );
        // The resource list is still loading (a spinner), so the frames are stepped.
        harness.run_steps(2);
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, "Save")
            .click();
        harness.run_steps(2);
        let saves: Vec<_> = harness
            .state()
            .1
            .iter()
            .filter_map(|a| match a {
                InstructionAction::Save { target, .. } => target.clone(),
                _ => None,
            })
            .collect();
        assert_eq!(saves, [("skill-1".to_owned(), 1)]);
    }

    fn saves_after_clicking(mut panel: InstructionsPanel, button: &str) -> Vec<Option<String>> {
        panel.requested = true;
        panel.skills = Paged::from_items(vec![]);
        let mut harness = egui_kittest::Harness::builder()
            .with_size(egui::vec2(1200.0, 2400.0))
            .build_ui_state(
                |ui, state: &mut (InstructionsPanel, Vec<InstructionAction>)| {
                    let (panel, actions) = state;
                    panel.ui(ui, true, actions);
                },
                (panel, Vec::new()),
            );
        harness.run_steps(2);
        harness
            .get_by_role_and_label(egui::accesskit::Role::Button, button)
            .click();
        harness.run_steps(2);
        harness
            .state()
            .1
            .iter()
            .filter_map(|a| match a {
                InstructionAction::Save { project, .. } => Some(project.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_new_skill_is_saved_for_the_chosen_project() {
        let panel = |project: Option<&str>| InstructionsPanel {
            new_skill: Some(("deploy".into(), "Deploy.".into())),
            new_skill_project: project.map(str::to_owned),
            projects: vec![("project-a".into(), "Project A".into())],
            ..InstructionsPanel::default()
        };
        assert_eq!(
            saves_after_clicking(panel(Some("project-a")), "Create skill"),
            [Some("project-a".to_owned())]
        );
        assert_eq!(saves_after_clicking(panel(None), "Create skill"), [None]);
    }

    #[test]
    fn an_existing_project_skill_is_saved_in_its_own_project() {
        let mut record = rec(1);
        record.scope = devworks_core::protocol::data::DataScope::Project {
            project_id: devworks_core::protocol::ProjectId(
                devworks_core::protocol::Id::new("project-a").unwrap(),
            ),
        };
        let mut panel = InstructionsPanel::default();
        panel.select(InstructionsPanel::skill_selection(&record));
        panel.detail.history = Paged::from_items(vec![record]);
        panel.detail.text = Some(Ok("text".into()));
        panel.editor = Some(Editor {
            text: "edited".into(),
            base: 1,
        });
        assert_eq!(
            saves_after_clicking(panel, "Save"),
            [Some("project-a".to_owned())]
        );
    }
}
