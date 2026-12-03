//! Repository indexing (DW-23, CODE-07, GRAPH-02 baseline): a repository's index facts on the
//! Repositories screen (freshness against the observed `HEAD`, coverage and its gaps,
//! per-language structural/text coverage with grammar identity, semantic pack state, overlays
//! with their lifecycle state, and the latest run), the Indexing screen (runs with stage,
//! progress and failures; their diagnostics), and the section's source configuration
//! (languages, packs, exclusions, size bound) and discovery in Settings and on the Indexing
//! screen. Every change is the same `indexing.*` command an agent submits.
use crate::connections_screen::edit_chip;
use crate::edit::{Edit, Fields, pick};
use crate::paged::{self, Paged};
use crate::route::Route;
use crate::units::{self, Entry, Measure, Number};
use crate::widgets::{self, Header, Tone, ViewState, chip};
use devworks_core::protocol::OperationState;
use devworks_core::protocol::data::CoverageState;
use devworks_core::protocol::records::{
    IndexFreshnessState, IndexRunRecord, LanguageCoverageMode, OverlayState, RepositoryIndexStatus,
    RepositoryRecord, SemanticPackState, Severity,
};
use eframe::egui::{self, RichText, Ui};
use std::collections::BTreeMap;

/// A repository's index status as shown.
#[derive(Clone, Debug)]
pub enum StatusState {
    Loading,
    Ready(Box<RepositoryIndexStatus>),
    Failed(String),
}

/// The workspace section's configuration, as its form shows it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SourcesForm {
    pub languages: String,
    pub packages: String,
    pub excludes: String,
    /// The largest file read, as typed.
    pub largest: Entry,
}
impl Fields for SourcesForm {
    fn rebased(&self, base: &Self, stored: &Self) -> Self {
        Self {
            languages: pick(&self.languages, &base.languages, &stored.languages),
            packages: pick(&self.packages, &base.packages, &stored.packages),
            excludes: pick(&self.excludes, &base.excludes, &stored.excludes),
            largest: pick(&self.largest, &base.largest, &stored.largest),
        }
    }
}
/// How the largest file is read and entered.
pub const LARGEST_FILE: Number = Number::of(Measure::Bytes);

#[derive(Default)]
pub struct IndexingScreen {
    pub status: BTreeMap<String, StatusState>,
    pub runs: Paged<IndexRunRecord>,
    /// The project the runs were read for (`None`: every project).
    pub runs_project: Option<Option<String>>,
    pub sources: Option<Edit<SourcesForm>>,
    /// What became of the last save of the sources: saved, refused (`false`) or not confirmed
    /// (`true`). Settings tells it when it sent them.
    pub sources_outcome: Option<Result<(), bool>>,
    /// The sources were read in this run (an edit can be older).
    pub sources_read: bool,
    /// Why the sources could not be read.
    pub sources_error: Option<String>,
    /// The sources' fields are shown.
    sources_open: bool,
    pub message: Option<(Tone, String)>,
    /// The last discovery's outcome.
    pub discovered: Option<String>,
}

/// What the indexing views ask the shell to do.
#[derive(Clone, Debug)]
pub enum IndexAction {
    Status(String),
    Index {
        repository: String,
        rebuild: bool,
    },
    Cancel(String),
    Refresh {
        repository: String,
        worktree: String,
    },
    Retire {
        overlay: String,
        revision: String,
    },
    Runs,
    /// Read the next page of index runs.
    MoreRuns,
    LoadSources,
    SaveSources,
    DiscardSources,
    Discover,
}

fn freshness_label(s: &IndexFreshnessState) -> (&'static str, Tone) {
    match s {
        IndexFreshnessState::Current => ("Current", Tone::Good),
        IndexFreshnessState::Stale => ("Stale", Tone::Attention),
        IndexFreshnessState::Indexing => ("Indexing", Tone::Accent),
        IndexFreshnessState::NotIndexed => ("Not indexed", Tone::Neutral),
        IndexFreshnessState::Failed => ("Index failed", Tone::Bad),
    }
}
fn overlay_label(s: &OverlayState) -> (&'static str, Tone) {
    match s {
        OverlayState::Queued => ("Queued", Tone::Neutral),
        OverlayState::Indexing => ("Indexing", Tone::Accent),
        OverlayState::Ready => ("Ready", Tone::Good),
        OverlayState::Failed => ("Failed", Tone::Bad),
        OverlayState::Stale => ("Stale", Tone::Attention),
        OverlayState::Expired => ("Expired", Tone::Neutral),
        OverlayState::Unavailable => ("Unavailable", Tone::Neutral),
    }
}
pub fn run_state_label(s: &OperationState) -> (&'static str, Tone) {
    match s {
        OperationState::IntentRecorded => ("Queued", Tone::Neutral),
        OperationState::RetryPending => ("Retry pending", Tone::Attention),
        OperationState::Dispatching => ("Running", Tone::Accent),
        OperationState::ObservedComplete => ("Succeeded", Tone::Good),
        OperationState::Failed => ("Failed", Tone::Bad),
        OperationState::CancelledBeforeDispatch => ("Cancelled", Tone::Neutral),
        _ => ("Unknown", Tone::Attention),
    }
}
fn active(s: &OperationState) -> bool {
    matches!(
        s,
        OperationState::IntentRecorded | OperationState::RetryPending | OperationState::Dispatching
    )
}
fn short_commit(c: &str) -> String {
    c.chars().take(10).collect()
}

/// A run's progress and its non-informational diagnostics.
fn run_line(ui: &mut Ui, r: &IndexRunRecord, enabled: bool, actions: &mut Vec<IndexAction>) {
    ui.horizontal_wrapped(|ui| {
        let (label, tone) = run_state_label(&r.state);
        chip(ui, label, tone);
        let kind = r
            .diagnostics
            .0
            .iter()
            .find(|d| d.code.0 == "run_kind")
            .map_or("Index".to_owned(), |d| d.message.0.clone());
        ui.label(format!("{kind} · {}", r.stage.0));
        match &r.total_units {
            Some(t) => widgets::caption(
                ui,
                format!("{} / {} units", r.completed_units.get(), t.get()),
            ),
            None => widgets::caption(ui, format!("{} units", r.completed_units.get())),
        }
        if active(&r.state)
            && ui
                .add_enabled(enabled, egui::Button::new("Cancel run"))
                .clicked()
        {
            actions.push(IndexAction::Cancel(r.id.as_str().to_owned()));
        }
    });
    for d in r
        .diagnostics
        .0
        .iter()
        .filter(|d| !matches!(d.severity, Severity::Info))
        .take(6)
    {
        let tone = if matches!(d.severity, Severity::Error) {
            Tone::Bad
        } else {
            Tone::Attention
        };
        chip(ui, format!("{}: {}", d.code.0, d.message.0), tone);
    }
}

/// The index facts of one repository (its Overview facts on the Repositories screen).
pub fn index_block(
    ui: &mut Ui,
    indexing: &IndexingScreen,
    r: &RepositoryRecord,
    enabled: bool,
    actions: &mut Vec<IndexAction>,
) {
    let id = r.id.as_str().to_owned();
    ui.add_space(8.0);
    ui.label(RichText::new("Index").strong());
    match indexing.status.get(&id) {
        None => {
            if widgets::secondary_button(ui, "Load index status").clicked() {
                actions.push(IndexAction::Status(id.clone()));
            }
        }
        Some(StatusState::Loading) => widgets::caption(ui, "Loading index status…"),
        Some(StatusState::Failed(e)) => {
            chip(ui, e.clone(), Tone::Bad);
            if widgets::secondary_button(ui, "Retry index status").clicked() {
                actions.push(IndexAction::Status(id.clone()));
            }
        }
        Some(StatusState::Ready(s)) => {
            if let Some(f) = &s.freshness {
                ui.horizontal_wrapped(|ui| {
                    let (label, tone) = freshness_label(&f.state);
                    chip(ui, label, tone);
                    let coverage = match s.coverage.state {
                        CoverageState::Complete => ("Complete coverage", Tone::Good),
                        CoverageState::Partial => ("Partial coverage", Tone::Attention),
                        CoverageState::Unavailable => ("No coverage", Tone::Neutral),
                    };
                    chip(ui, coverage.0, coverage.1);
                });
                widgets::caption(
                    ui,
                    format!(
                        "Indexed {} · HEAD {}{}",
                        f.indexed_commit
                            .as_ref()
                            .map_or("—".to_owned(), |c| short_commit(&c.0)),
                        f.head_commit
                            .as_ref()
                            .map_or("—".to_owned(), |c| short_commit(&c.0)),
                        f.head_ref
                            .as_ref()
                            .map_or(String::new(), |r| format!(" ({})", r.0)),
                    ),
                );
                if !f.reasons.0.is_empty() {
                    let reasons: Vec<&str> = f.reasons.0.iter().map(|r| r.0.as_str()).collect();
                    widgets::caption(ui, format!("Stale: {}", reasons.join(", ")));
                }
            }
            if !s.coverage.gaps.is_empty() {
                let gaps: Vec<&str> = s.coverage.gaps.iter().map(|g| g.as_str()).collect();
                widgets::caption(ui, format!("Gaps: {}", gaps.join(", ")));
            }
            if let Some(langs) = &s.languages {
                for l in langs.0.iter().filter(|l| l.files.get() > 0).take(24) {
                    let mode = match l.mode {
                        LanguageCoverageMode::Structural => "structural",
                        LanguageCoverageMode::TextFallback => "text only",
                        LanguageCoverageMode::NotSelected => "not selected",
                    };
                    widgets::caption(
                        ui,
                        format!(
                            "{} · {mode} · {} files ({} parsed, {} text, {} with errors){}",
                            l.name.0,
                            l.files.get(),
                            l.structural_files.get(),
                            l.text_files.get(),
                            l.parse_error_files.get(),
                            l.grammar
                                .as_ref()
                                .map_or(String::new(), |g| format!(" · {}", g.0)),
                        ),
                    );
                }
            }
            if let Some(packs) = &s.semantic_packs {
                for p in &packs.0 {
                    let state = match p.state {
                        SemanticPackState::NotInstalled => "not installed",
                        SemanticPackState::Unavailable => "unavailable",
                        SemanticPackState::Enabled => "enabled",
                        SemanticPackState::Applied => "applied",
                        SemanticPackState::Disabled => "disabled",
                    };
                    widgets::caption(ui, format!("Semantic pack {}: {state}", p.pack_id.as_str()));
                }
            }
            if let Some(overlays) = &s.overlays {
                for o in &overlays.0 {
                    ui.horizontal_wrapped(|ui| {
                        let (label, tone) = overlay_label(&o.state);
                        chip(ui, label, tone);
                        widgets::caption(
                            ui,
                            format!(
                                "Overlay {} · {}{}",
                                // A ref overlay has no worktree: its commit names it.
                                o.worktree_id.as_ref().map_or_else(
                                    || o.head_commit.as_ref().map_or("ref", |c| c.0.as_str()),
                                    |w| w.as_str()
                                ),
                                o.head_ref
                                    .as_ref()
                                    .map_or("detached".to_owned(), |r| r.0.clone()),
                                o.reason
                                    .as_ref()
                                    .map_or(String::new(), |r| format!(" · {}", r.0)),
                            ),
                        );
                        if let Some(worktree) = &o.worktree_id
                            && !matches!(o.state, OverlayState::Unavailable)
                            && ui
                                .add_enabled(enabled, egui::Button::new("Refresh overlay"))
                                .clicked()
                        {
                            actions.push(IndexAction::Refresh {
                                repository: id.clone(),
                                worktree: worktree.as_str().to_owned(),
                            });
                        }
                        if !matches!(o.state, OverlayState::Unavailable)
                            && ui
                                .add_enabled(enabled, egui::Button::new("Retire overlay"))
                                .clicked()
                        {
                            actions.push(IndexAction::Retire {
                                overlay: o.overlay_id.as_str().to_owned(),
                                revision: o.revision.get().to_string(),
                            });
                        }
                    });
                }
            }
            if let Some(run) = &s.last_run {
                widgets::caption(ui, "Latest run");
                run_line(ui, run, enabled, actions);
            }
        }
    }
    ui.horizontal(|ui| {
        if ui
            .add_enabled(enabled, egui::Button::new("Index now"))
            .clicked()
        {
            actions.push(IndexAction::Index {
                repository: id.clone(),
                rebuild: false,
            });
        }
        if ui
            .add_enabled(enabled, egui::Button::new("Rebuild index"))
            .clicked()
        {
            actions.push(IndexAction::Index {
                repository: id.clone(),
                rebuild: true,
            });
        }
    });
}

/// What is indexed, in one line.
fn sources_summary(form: &SourcesForm) -> String {
    let count = |text: &str| {
        text.split([',', '\n'])
            .filter(|l| !l.trim().is_empty())
            .count()
    };
    let some = |n: usize, one: &str, many: &str| match n {
        1 => format!("1 {one}"),
        _ => format!("{n} {many}"),
    };
    let languages = match count(&form.languages) {
        0 => "Every language".to_owned(),
        n => some(n, "language", "languages"),
    };
    let mut parts = vec![languages];
    match count(&form.packages) {
        0 => {}
        n => parts.push(some(n, "semantic pack", "semantic packs")),
    }
    parts.push(some(count(&form.excludes), "exclusion", "exclusions"));
    if let Ok(n) = LARGEST_FILE.value(&form.largest) {
        parts.push(format!("files up to {}", LARGEST_FILE.show(n)));
    }
    parts.join(" · ")
}

/// The section's source configuration and discovery, as rows below others when `divided`. The
/// Indexing screen saves the sources itself (`own_save`); Settings saves them with everything
/// else.
pub fn sources_rows(
    ui: &mut Ui,
    indexing: &mut IndexingScreen,
    divided: bool,
    enabled: bool,
    own_save: bool,
    actions: &mut Vec<IndexAction>,
) {
    let edit = indexing.sources.as_ref();
    let problem = edit.and_then(|e| e.problem().map(str::to_owned));
    let alert = match (&indexing.sources_error, &problem) {
        (Some(e), _) => Some((e.clone(), Tone::Bad)),
        (None, Some(p)) => Some((p.clone(), Tone::Attention)),
        (None, None) => None,
    };
    let caption = edit.map_or_else(
        || "Not loaded yet.".to_owned(),
        |e| sources_summary(&e.draft),
    );
    let mut open = indexing.sources_open;
    let mut show = false;
    let row = widgets::Row {
        title: "Indexing sources",
        caption: &caption,
        divided,
        alert: alert.as_ref().map(|(text, tone)| (text.as_str(), *tone)),
        ..Default::default()
    };
    row.show(
        ui,
        Some(&mut open),
        &mut (&mut *indexing, &mut *actions),
        |ui, (ix, actions)| {
            if let Some(edit) = &ix.sources {
                show = widgets::named_button(ui, true, "Edit", "Edit indexing sources");
                edit_chip(ui, edit);
            } else if widgets::named_button(ui, enabled, "Load", "Load indexing sources") {
                actions.push(IndexAction::LoadSources);
            }
        },
        |ui, (ix, actions)| {
            if let Some(edit) = &mut ix.sources {
                sources_form(ui, edit, enabled, own_save, actions);
            }
        },
    );
    indexing.sources_open = open || show;
    let found = indexing
        .discovered
        .as_deref()
        .unwrap_or("Looks under the repository base directory, and each project's own.");
    let row = widgets::Row {
        title: "Find repositories",
        caption: found,
        divided: true,
        ..Default::default()
    };
    row.show(
        ui,
        None,
        &mut (),
        |ui, _| {
            if widgets::named_button(ui, enabled, "Discover", "Discover repositories") {
                actions.push(IndexAction::Discover);
            }
        },
        |_, _| {},
    );
}

fn sources_form(
    ui: &mut Ui,
    edit: &mut Edit<SourcesForm>,
    enabled: bool,
    own_save: bool,
    actions: &mut Vec<IndexAction>,
) {
    let form = &mut edit.draft;
    for (label, hint, buffer, rows) in [
        (
            "Structural languages",
            "Empty reads every language with a grammar.",
            &mut form.languages,
            1,
        ),
        (
            "Semantic packs",
            "Installed packs that add semantic facts.",
            &mut form.packages,
            1,
        ),
        (
            "Exclusions",
            "One per line: a glob over repository paths, repository:<name> or group:<directory>.",
            &mut form.excludes,
            4,
        ),
    ] {
        ui.label(label);
        widgets::caption(ui, hint);
        let edit = if rows > 1 {
            egui::TextEdit::multiline(buffer).desired_rows(rows)
        } else {
            egui::TextEdit::singleline(buffer)
        };
        let id = egui::Id::unique(("indexing-sources", label));
        let r = ui.add(edit.id(id).desired_width(480.0));
        widgets::named(r, egui::Role::TextInput, label);
    }
    let largest = "Largest file";
    ui.label(largest);
    let id = egui::Id::unique("indexing-largest-file");
    units::editor(ui, id, LARGEST_FILE, &mut form.largest, largest);
    widgets::facts(ui, [("Section revision", edit.revision().to_owned())]);
    let idle = enabled && !edit.is_pending();
    ui.horizontal(|ui| {
        if own_save {
            let b = egui::Button::new("Save indexing sources");
            if ui.add_enabled(idle && edit.is_dirty(), b).clicked() {
                actions.push(IndexAction::SaveSources);
            }
        }
        if edit.is_dirty() {
            let name = "Discard changes to the indexing sources";
            if widgets::named_button(ui, idle, "Discard changes", name) {
                actions.push(IndexAction::DiscardSources);
            }
        } else if widgets::secondary_button(ui, "Reload sources").clicked() {
            actions.push(IndexAction::LoadSources);
        }
    });
}

impl IndexingScreen {
    /// The Indexing screen: runs (stage, progress, failures) with the section's sources, and
    /// the runs' diagnostics. Returns the shown subview.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        offline: Option<String>,
        tab: usize,
        actions: &mut Vec<IndexAction>,
    ) -> usize {
        let screen = Route::Indexing.screen();
        let online = offline.is_none();
        let ix = self;
        let (_, t) = widgets::pane(
            ui,
            Header {
                title: screen.title,
                summary: screen.summary,
                tabs: screen.subviews,
                tab,
            },
            actions,
            |ui, actions| {
                if widgets::secondary_button(ui, "Refresh").clicked() {
                    actions.push(IndexAction::Runs);
                }
            },
            |ui, actions, tab| {
                if let Some(reason) = &offline {
                    widgets::state_block(
                        ui,
                        &ViewState::Offline {
                            reason: reason.clone(),
                        },
                    );
                    return;
                }
                if let Some((tone, text)) = &ix.message {
                    chip(ui, text.clone(), *tone);
                }
                egui::ScrollArea::vertical()
                    .id_salt("indexing-screen")
                    .show(ui, |ui| {
                        if tab == 0 {
                            widgets::section_title(ui, "Sources", "");
                            ui.add_space(4.0);
                            widgets::row_group(ui, |ui| {
                                sources_rows(ui, ix, false, online, true, actions);
                            });
                            ui.add_space(12.0);
                            widgets::section_title(ui, "Runs", "");
                            let (mut reload, mut more) = (false, false);
                            let shown = paged::gate(
                                ui,
                                &Ok(()),
                                &ix.runs,
                                "index runs",
                                &mut reload,
                                &mut more,
                            );
                            if reload {
                                actions.push(IndexAction::Runs);
                            }
                            if shown && ix.runs.items.is_empty() {
                                widgets::state_block(
                                    ui,
                                    &ViewState::Empty {
                                        title: "No index runs".into(),
                                        body: "Index a repository from the Repositories screen."
                                            .into(),
                                    },
                                );
                            }
                            for r in &ix.runs.items {
                                ui.separator();
                                widgets::caption(
                                    ui,
                                    r.repository_ids
                                        .0
                                        .iter()
                                        .map(|i| i.as_str())
                                        .collect::<Vec<_>>()
                                        .join(", "),
                                );
                                run_line(ui, r, online, actions);
                            }
                            if shown {
                                paged::load_more_control(ui, &ix.runs, &mut more);
                            }
                            if more {
                                actions.push(IndexAction::MoreRuns);
                            }
                        } else {
                            // Logs: every diagnostic the runs report (the full channel is in
                            // Diagnostics, component `indexing.repository`).
                            for r in &ix.runs.items {
                                for d in &r.diagnostics.0 {
                                    widgets::caption(
                                        ui,
                                        format!(
                                            "{} · {:?} · {}: {}",
                                            r.id.as_str(),
                                            d.severity,
                                            d.code.0,
                                            d.message.0
                                        ),
                                    );
                                }
                            }
                        }
                    });
            },
        );
        t
    }
}
