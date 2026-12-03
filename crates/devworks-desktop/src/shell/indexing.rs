//! Repository indexing requests and replies: index status, runs, the section's sources and
//! discovery. Every change is the same `indexing.*` command an agent submits.
use crate::backend::{Reply, TaskOutput};
use crate::indexing_ops::IndexingSlot;
pub use crate::indexing_screen::{
    IndexAction, IndexingScreen, LARGEST_FILE, SourcesForm, StatusState, index_block,
    run_state_label, sources_rows,
};
use crate::memory::RouteMemory;
use crate::ops::{self, Failure};
use crate::paged::Applied;
use crate::project_purge::Live;
use crate::route::Route;
use crate::screen::{Cx, Screen, ScreenContext, ScreenId, controller};
use crate::widgets::Tone;
use devworks_core::ports::storage::ProjectPurgeClientScope;
use eframe::egui::Ui;
use serde_json::json;

controller!(IndexingCtl, indexing: IndexingScreen);

impl Screen for IndexingScreen {
    type Slot = IndexingSlot;
    const ID: ScreenId = ScreenId::Indexing;
    fn load(&mut self, cx: &mut Cx, _route: Route) {
        let mut ctl = IndexingCtl { indexing: self, cx };
        if ctl.indexing.sources.is_none() {
            ctl.load_index_sources(false);
        }
        ctl.act(vec![IndexAction::Runs]);
    }
    fn refresh(&mut self, _cx: &mut Cx, _route: Route) {}
    fn apply(&mut self, cx: &mut Cx, slot: IndexingSlot, reply: Reply) {
        if let Some((slot, reply)) =
            (IndexingCtl { indexing: self, cx }).apply_indexing(slot, reply)
        {
            cx.unhandled(&slot, reply);
        }
    }
    fn ui(&mut self, cx: &mut Cx, _route: Route, ui: &mut Ui) {
        IndexingCtl { indexing: self, cx }.indexing_screen(ui);
    }
    fn purge_live(&self, out: &mut Live) {
        if let Some(f) = &self.sources
            && let Some(p) = &f.project
        {
            out.projects.entry(p.clone()).or_insert_with(|| json!({}))["indexSources"] = json!({
                "languages": f.languages,
                "packages": f.packages,
                "excludes": f.excludes,
                "max": f.largest.draft(LARGEST_FILE.measure)
            });
        }
    }
    fn remove_purged(&mut self, scope: &ProjectPurgeClientScope) {
        let p = scope.project_id.0.as_str();
        if self
            .sources
            .as_ref()
            .is_some_and(|f| f.project.as_deref() == Some(p))
        {
            self.sources = None;
            self.message = None;
        }
        self.runs = Default::default();
    }
    fn context(&self, _route: Route, mem: &RouteMemory) -> ScreenContext {
        ScreenContext {
            tab: mem.tab,
            selection: mem.selection.clone(),
        }
    }
}

impl IndexingScreen {
    /// Runs indexing actions another screen (Repositories, Settings) asked for.
    pub(crate) fn act(&mut self, cx: &mut Cx, actions: Vec<IndexAction>) {
        IndexingCtl { indexing: self, cx }.act(actions);
    }
}

impl IndexingCtl<'_, '_> {
    fn send_runs(&mut self, fetch: crate::paged::Fetch, label: &str) {
        let project = self.selected_project().map(str::to_owned);
        self.cx.paged(
            &mut self.indexing.runs,
            fetch,
            IndexingSlot::IndexRuns("*".into()),
            label,
            "indexing.runs",
            move |b, cursor| ops::index_runs(b, project.as_deref(), None, cursor),
        );
    }
    fn act(&mut self, actions: Vec<IndexAction>) {
        for a in actions {
            match a {
                IndexAction::Status(r) => {
                    self.indexing.status.insert(r.clone(), StatusState::Loading);
                    self.query(
                        IndexingSlot::IndexStatus(r.clone()),
                        "Reading index status",
                        "indexing.status",
                        move |b| ops::index_status(b, &r),
                    );
                }
                IndexAction::Runs => {
                    // Route entry, the Refresh button and a finished command all re-read the
                    // runs: the pages shown stay.
                    // Another project's runs start over, not as many pages as the last had.
                    let project = self.selected_project().map(str::to_owned);
                    if self.indexing.runs_project.as_ref() != Some(&project) {
                        self.indexing.runs.reset();
                        self.indexing.runs_project = Some(project);
                    }
                    let fetch = self.indexing.runs.reread();
                    self.send_runs(fetch, "Loading index runs");
                }
                IndexAction::MoreRuns => {
                    if let Some(fetch) = self.indexing.runs.more_page() {
                        self.send_runs(fetch, "Loading more index runs");
                    }
                }
                IndexAction::Index {
                    repository,
                    rebuild,
                } => {
                    let revision = self.section_revision();
                    let op = if rebuild {
                        "indexing.reindex"
                    } else {
                        "indexing.index"
                    };
                    let r = repository.clone();
                    self.command(
                        IndexingSlot::IndexCommand(repository),
                        if rebuild {
                            "Rebuilding an index"
                        } else {
                            "Indexing a repository"
                        },
                        op,
                        move |b| ops::index_repository(b, &r, rebuild, revision),
                    );
                }
                IndexAction::Refresh {
                    repository,
                    worktree,
                } => {
                    let revision = self.section_revision();
                    let r = repository.clone();
                    self.command(
                        IndexingSlot::IndexCommand(repository),
                        "Refreshing an overlay",
                        "indexing.refresh_overlay",
                        move |b| ops::refresh_overlay(b, &r, &worktree, revision),
                    );
                }
                IndexAction::Cancel(run) => {
                    let r = run.clone();
                    self.command(
                        IndexingSlot::IndexCancel(run),
                        "Cancelling an index run",
                        "indexing.cancel",
                        move |b| ops::cancel_index_run(b, &r),
                    );
                }
                IndexAction::Retire { overlay, revision } => {
                    let o = overlay.clone();
                    self.command(
                        IndexingSlot::IndexRetire(overlay),
                        "Retiring an overlay",
                        "indexing.retire_view",
                        move |b| ops::retire_view(b, &o, &revision),
                    );
                }
                IndexAction::LoadSources => self.load_index_sources(false),
                IndexAction::SaveSources => {
                    let Some(form) = self.indexing.sources.clone() else {
                        continue;
                    };
                    let max = match LARGEST_FILE.value(&form.largest) {
                        Ok(max) => max,
                        Err(why) => {
                            self.indexing.sources_error = Some(format!("Largest file: {why}"));
                            continue;
                        }
                    };
                    self.indexing.sources_error = None;
                    self.command(
                        IndexingSlot::IndexSourcesSave,
                        "Saving indexing sources",
                        "indexing.configure_sources",
                        move |b| {
                            ops::configure_sources(
                                b,
                                form.project.as_deref(),
                                form.revision,
                                &lines(&form.languages),
                                &lines(&form.packages),
                                &lines(&form.excludes),
                                max,
                            )
                        },
                    );
                }
                IndexAction::Discover => {
                    self.indexing.discovered = Some("Scanning…".into());
                    self.query(
                        IndexingSlot::IndexDiscover,
                        "Discovering repositories",
                        "indexing.discover",
                        ops::discover,
                    );
                }
            }
        }
    }

    /// The workspace section's configuration revision (what `expectedSourceRevision` names).
    fn section_revision(&self) -> i64 {
        self.indexing.sources.as_ref().map_or(1, |f| f.revision)
    }

    /// Reads the workspace section's sources off the frame thread; a newer read supersedes an
    /// older one, so the form shows the latest configuration. With `keep_edits` (the re-read
    /// after a save), the reply does not replace a form edited since the read was submitted.
    fn load_index_sources(&mut self, keep_edits: bool) {
        self.indexing.sources_at_read = keep_edits.then(|| self.indexing.sources.clone());
        self.task(
            IndexingSlot::IndexSources,
            "Reading indexing sources",
            |b| b.index_sources(None).map(TaskOutput::IndexSources),
        );
    }

    fn apply_index_sources(&mut self, result: Result<TaskOutput, String>) {
        let edited = self
            .indexing
            .sources_at_read
            .take()
            .is_some_and(|at| at != self.indexing.sources);
        match result {
            // Typed since the read was submitted: the edits stay (their revision is current).
            Ok(TaskOutput::IndexSources(_)) if edited => {}
            Ok(TaskOutput::IndexSources(c)) => {
                self.indexing.sources = Some(SourcesForm {
                    project: None,
                    revision: c.revision,
                    languages: c.structural_languages.join(", "),
                    packages: c.semantic_packages.join(", "),
                    excludes: c.exclude_patterns.join("\n"),
                    largest: LARGEST_FILE.entry(c.max_file_bytes),
                });
                self.indexing.sources_error = None;
            }
            Ok(_) => self.indexing.sources_error = Some("Unexpected reply".into()),
            Err(e) => self.indexing.sources_error = Some(e),
        }
    }

    /// Applies an indexing reply; returns it back when it is not one.
    fn apply_indexing(
        &mut self,
        slot: IndexingSlot,
        reply: Reply,
    ) -> Option<(IndexingSlot, Reply)> {
        let ix = &mut *self.indexing;
        match (slot, reply) {
            (IndexingSlot::IndexSources, Reply::Task(result)) => {
                self.apply_index_sources(result);
                return None;
            }
            (IndexingSlot::IndexStatus(r), Reply::Query(q)) => {
                let state = match ops::index_status_result(q) {
                    Ok(s) => StatusState::Ready(Box::new(s)),
                    Err(e) => StatusState::Failed(failure_text(e)),
                };
                ix.status.insert(r, state);
            }
            (IndexingSlot::IndexRuns(_), Reply::Query(q)) => {
                let applied = ix
                    .runs
                    .apply_current(ops::index_runs_result(q).map_err(failure_text));
                if let Applied::Continue(fetch) = applied {
                    self.send_runs(fetch, "Loading index runs");
                }
            }
            (IndexingSlot::IndexCommand(r), Reply::Command(c)) => {
                match ops::index_run_result(c) {
                    Ok(run) => {
                        ix.message = Some((
                            Tone::Good,
                            format!("Run {} {}", run.id.as_str(), run_state_label(&run.state).0),
                        ));
                    }
                    Err(e) => ix.message = Some((Tone::Bad, failure_text(e))),
                }
                self.act(vec![IndexAction::Status(r), IndexAction::Runs]);
            }
            (IndexingSlot::IndexCancel(_), Reply::Command(c)) => {
                match ops::index_run_result(c) {
                    Ok(run) => {
                        ix.message = Some((
                            Tone::Neutral,
                            format!("Run {} {}", run.id.as_str(), run.stage.0),
                        ))
                    }
                    Err(e) => ix.message = Some((Tone::Bad, failure_text(e))),
                }
                let repos: Vec<String> = ix.status.keys().cloned().collect();
                let mut next: Vec<IndexAction> =
                    repos.into_iter().map(IndexAction::Status).collect();
                next.push(IndexAction::Runs);
                self.act(next);
            }
            (IndexingSlot::IndexRetire(_), Reply::Command(c)) => {
                match ops::index_mutation_result(c) {
                    Ok(_) => ix.message = Some((Tone::Neutral, "Overlay retired".into())),
                    Err(e) => ix.message = Some((Tone::Bad, failure_text(e))),
                }
                let repos: Vec<String> = ix.status.keys().cloned().collect();
                self.act(repos.into_iter().map(IndexAction::Status).collect());
            }
            (IndexingSlot::IndexSourcesSave, Reply::Command(c)) => {
                match ops::index_mutation_result(c) {
                    Ok(m) => {
                        ix.message = Some((
                            Tone::Good,
                            format!("Indexing sources saved (revision {})", m.revision.get()),
                        ));
                        // The form holds what was saved (and anything typed since).
                        if let Some(form) = &mut ix.sources {
                            form.revision = m.revision.get();
                        }
                    }
                    Err(e) => ix.sources_error = Some(failure_text(e)),
                }
                self.load_index_sources(true);
            }
            (IndexingSlot::IndexDiscover, Reply::Query(q)) => {
                ix.discovered = Some(match ops::discover_result(q) {
                    Ok((items, more)) => format!(
                        "{} repositor{} under the configured base directories{}",
                        items.len(),
                        if items.len() == 1 { "y" } else { "ies" },
                        if more { " (more not shown)" } else { "" }
                    ),
                    Err(e) => failure_text(e),
                });
                self.load_repositories();
            }
            (slot, reply) => return Some((slot, reply)),
        }
        None
    }

    fn indexing_screen(&mut self, ui: &mut Ui) {
        let offline = self.online().err().map(str::to_owned);
        let mut actions: Vec<IndexAction> = Vec::new();
        let mut mem = self.routes.remove(&Route::Indexing).unwrap_or_default();
        mem.tab = self.indexing.ui(ui, offline, mem.tab, &mut actions);
        self.routes.insert(Route::Indexing, mem);
        self.act(actions);
    }
}

fn lines(s: &str) -> Vec<String> {
    s.split(['\n', ','])
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn failure_text(e: Failure) -> String {
    match e {
        Failure::Refused(f) => match f.target_kind {
            Some(k) => format!("{:?} ({})", f.code, k.0),
            None => format!("{:?}", f.code),
        },
        other => format!("{other:?}"),
    }
}
