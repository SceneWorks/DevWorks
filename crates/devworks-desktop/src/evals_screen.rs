//! Desktop projection of the shared eval operations and their revision-bound evidence.
mod economics;
mod opportunities;
mod ops;
mod optimization;
mod policy;
mod results;
mod runs;

use crate::{
    backend::{Reply, TaskOutput, is_unknown, screen_slot},
    decisions_screen::json_view,
    frame,
    help_screen::SuiteHelp,
    memory::RouteMemory,
    ops as common,
    paged::{Fetch, Page, Paged},
    route::Route,
    screen::{Cx, Effect, Screen, ScreenContext, ScreenId},
    theme,
};
use devworks_core::{
    operations::evals,
    ports::storage::ProjectPurgeClientScope,
    protocol::{
        Id, ProjectId, Revision, provider::ArtifactRef, records::*, results::OperationResult,
    },
};
use eframe::egui::{self, Ui};
use std::path::PathBuf;

/// Render the exact estimate returned by the owning proposal operation and
/// collect the operator's spending limit for its judge votes.
pub(crate) struct DirectJudgeReview<T> {
    pub(crate) request: T,
    estimate: EvalSuiteRunEstimate,
    limit: String,
}

impl<T> DirectJudgeReview<T> {
    pub(crate) fn new(request: T, estimate: EvalSuiteRunEstimate) -> Self {
        let limit = estimate
            .estimated_micro_usd
            .as_ref()
            .map(|cost| cost.get().to_string())
            .unwrap_or_default();
        Self {
            request,
            estimate,
            limit,
        }
    }

    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
    ) -> Option<devworks_engine::evals::rubric::DirectJudgeApproval> {
        ui.label(format!(
            "{} trial runs · {} judge votes",
            self.estimate.expected_trials.get(),
            self.estimate.expected_votes.get()
        ));
        let Some(cost) = self
            .estimate
            .estimated_micro_usd
            .as_ref()
            .filter(|_| self.estimate.monetary_complete)
        else {
            ui.label(
                "Judge prices are incomplete. Refresh the estimate after pricing is available.",
            );
            return None;
        };
        ui.label(format!(
            "Estimated judge cost ${:.6}",
            cost.get() as f64 / 1_000_000.0
        ));
        ui.horizontal(|ui| {
            let label = ui.label("Judge spending limit in USD millionths");
            ui.text_edit_singleline(&mut self.limit)
                .labelled_by(label.id);
        });
        let limit_micro_usd = self
            .limit
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|amount| *amount >= 0)?;
        Some(devworks_engine::evals::rubric::DirectJudgeApproval {
            fingerprint: self.estimate.fingerprint.clone(),
            limit_micro_usd,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum EvalsSlot {
    Suites(u64),
    Suite(u64),
    History(u64),
    Results(u64),
    ReadTaskEconomics(u64, Id),
    ReadOpportunities(u64),
    Optimization(u64),
    Asset(u64),
    Estimate(u64),
    StartRun(ProjectId),
    ReadRun(u64, Id),
    RunHistory(u64),
    ReadRunEvidence(u64, Id, Id),
    ReadRunEconomics(u64),
    ReadPolicy(u64),
    SavePolicy(u64),
    Write(Option<ProjectId>),
    PrepareDocument,
    SaveDocument,
}
screen_slot!(EvalsSlot, Evals);

struct Draft {
    target: Option<EvalSuiteRecord>,
    definition: String,
    document: String,
}

struct Exception {
    suite: Id,
    check: Id,
    matched: EvalStepSource,
    expected: Revision,
    reason: String,
}

#[derive(Default)]
pub struct EvalsScreen {
    project: Option<ProjectId>,
    suites: Paged<EvalSuiteRecord>,
    history: Paged<EvalSuiteRecord>,
    results: Paged<EvalSuiteResult>,
    economics: economics::Details,
    opportunities: opportunities::Panel,
    optimizer: optimization::Panel,
    related_exceptions: Option<EvalSuiteExceptionOverlay>,
    selected: Option<Id>,
    retained_id: String,
    retained_lookup: bool,
    revision: Option<Revision>,
    record: Option<EvalSuiteRecord>,
    suite_loading: bool,
    revision_only: bool,
    generation: u64,
    evidence_generation: u64,
    notice: Option<Result<String, String>>,
    asset: Option<(String, Option<Result<String, String>>)>,
    draft: Option<Draft>,
    staged: Option<PathBuf>,
    evidence_source: String,
    mcp: bool,
    exception: Option<Exception>,
    runs: runs::Runs,
    policy: policy::PolicyPanel,
}

fn message(ui: &mut Ui, result: &Option<Result<String, String>>) {
    match result {
        Some(Ok(notice)) => {
            ui.label(notice);
        }
        Some(Err(error)) => {
            ui.colored_label(theme::RED, error);
        }
        None => {}
    }
}

fn state<T>(ui: &mut Ui, page: &Paged<T>, empty: &str) {
    if page.loading() {
        ui.spinner();
    }
    if let Some(error) = &page.error {
        ui.colored_label(theme::RED, error);
    } else if page.loaded && page.items.is_empty() {
        ui.label(empty);
    }
}

fn refresh_page<T>(page: &mut Paged<T>, more: bool) -> Option<Fetch> {
    if more {
        page.more_page()
    } else {
        Some(page.reload())
    }
}

impl Screen for EvalsScreen {
    type Slot = EvalsSlot;
    const ID: ScreenId = ScreenId::Evals;

    fn load(&mut self, cx: &mut Cx, _: Route) {
        let project = cx.selected_project().and_then(frame::id).map(ProjectId);
        if self.project != project {
            self.clear_scope();
            self.project = project;
        }
        if !self.suites.loaded && !self.suites.loading() {
            self.load_suites(cx, false);
        }
    }

    fn refresh(&mut self, cx: &mut Cx, _: Route) {
        self.load(cx, Route::Evals);
        self.runs.refresh(cx, self.project.as_ref());
    }

    fn remove_purged(&mut self, scope: &ProjectPurgeClientScope) {
        if self.project.as_ref() == Some(&scope.project_id) {
            self.clear_scope();
        }
    }

    fn context(&self, _: Route, mem: &RouteMemory) -> ScreenContext {
        ScreenContext {
            tab: mem.tab,
            selection: self.selected.as_ref().map(|id| id.as_str().to_owned()),
        }
    }

    fn apply(&mut self, cx: &mut Cx, slot: EvalsSlot, reply: Reply) {
        match (slot, reply) {
            (EvalsSlot::Optimization(ticket), Reply::Task(result)) => {
                self.optimizer.apply(ticket, result);
            }
            (EvalsSlot::ReadOpportunities(generation), Reply::Task(result)) => {
                self.opportunities.apply(generation, result);
            }
            (slot @ (EvalsSlot::ReadPolicy(_) | EvalsSlot::SavePolicy(_)), reply) => {
                self.policy.apply(slot, reply);
            }
            (
                slot @ (EvalsSlot::Estimate(_)
                | EvalsSlot::StartRun(_)
                | EvalsSlot::ReadRun(..)
                | EvalsSlot::RunHistory(_)
                | EvalsSlot::ReadRunEvidence(..)
                | EvalsSlot::ReadRunEconomics(_)),
                reply,
            ) => {
                self.runs.apply(cx, self.project.as_ref(), slot, reply);
            }
            (EvalsSlot::Suites(generation), Reply::Query(q)) => {
                let page = common::query_result(q).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuites { value } => Ok(suite_page(value)),
                    other => Err(common::unexpected("evals.suites", &other)),
                });
                self.suites
                    .apply(generation, page.map_err(|e| e.describe()));
            }
            (EvalsSlot::History(generation), Reply::Query(q)) => {
                let page = common::query_result(q).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteHistory { value } => Ok(suite_page(value)),
                    other => Err(common::unexpected("evals.suite_history", &other)),
                });
                let applied = self
                    .history
                    .apply(generation, page.map_err(|e| e.describe()));
                if self.retained_lookup
                    && self.record.is_none()
                    && matches!(applied, crate::paged::Applied::Replaced)
                {
                    if let Some(row) = self.history.items.first() {
                        self.select(cx, row.id.clone(), Some(row.revision.clone()));
                    } else {
                        self.notice = Some(Err("No visible revisions for that suite ID.".into()));
                    }
                } else if self.retained_lookup && matches!(applied, crate::paged::Applied::Failed) {
                    self.notice = self.history.error.clone().map(Err);
                }
            }
            (EvalsSlot::Suite(generation), Reply::Query(q)) if self.generation == generation => {
                self.suite_loading = false;
                match common::query_result(q).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuite { value } => Ok(value),
                    other => Err(common::unexpected("evals.suite", &other)),
                }) {
                    Ok(suite) => {
                        self.record = Some(suite);
                        if self.revision_only {
                            self.load_results(cx, false);
                        }
                    }
                    Err(e) => self.notice = Some(Err(e.describe())),
                }
            }
            (EvalsSlot::Results(generation), Reply::Query(q)) => {
                let mut related = None;
                let page = common::query_result(q).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteResults { value } => {
                        related = value.related_exceptions;
                        Ok(Page::new(value.items.0, value.next_cursor.map(|c| c.0)))
                    }
                    other => Err(common::unexpected("evals.suite_results", &other)),
                });
                let applied = self
                    .results
                    .apply(generation, page.map_err(|e| e.describe()));
                if matches!(
                    applied,
                    crate::paged::Applied::Replaced | crate::paged::Applied::Appended
                ) {
                    self.related_exceptions = related;
                }
            }
            (EvalsSlot::ReadTaskEconomics(generation, report), Reply::Task(result)) => {
                self.economics.apply(generation, &report, result);
            }
            (EvalsSlot::Asset(generation), Reply::Task(result)) => {
                if generation == self.evidence_generation
                    && let Some((_, body)) = self.asset.as_mut()
                {
                    *body = Some(result.and_then(|value| match value {
                        TaskOutput::DocumentSource(Some(text)) => Ok(text),
                        _ => Err("The evidence response did not match the request.".into()),
                    }));
                }
            }
            (EvalsSlot::Write(project), Reply::Command(outcome)) => {
                if project != self.project {
                    return;
                }
                if is_unknown(&outcome) {
                    self.notice = Some(Err(
                        "The outcome is unknown. Use Confirm outcomes to retry the exact request."
                            .into(),
                    ));
                    return;
                }
                match common::command_result(outcome) {
                    Ok(
                        OperationResult::EvalsGrade { .. }
                        | OperationResult::EvalsGradeMcpCommand { .. },
                    ) => {
                        self.notice = Some(Ok("Saved the recorded evaluation.".into()));
                        self.load_results(cx, false);
                    }
                    Ok(
                        OperationResult::EvalsDraftSuite { value }
                        | OperationResult::EvalsActivateSuite { value },
                    ) => {
                        self.notice = Some(Ok(format!(
                            "Saved suite revision {}.",
                            value.revision.as_str()
                        )));
                        self.draft = None;
                        self.exception = None;
                        self.load_suites(cx, false);
                        self.select(cx, value.id, None);
                    }
                    Ok(OperationResult::EvalsAcceptException { value }) => {
                        self.notice = Some(Ok(format!(
                            "Accepted exception in suite revision {}.",
                            value.revision.as_str()
                        )));
                        self.exception = None;
                        self.load_suites(cx, false);
                        if self.selected.as_ref() == Some(&value.id) {
                            self.select(cx, value.id, None);
                        } else {
                            self.load_results(cx, false);
                        }
                    }
                    Ok(OperationResult::EvalsProposeSuite { value }) => {
                        cx.navigate(Route::Approvals);
                        cx.effects
                            .push(Effect::InspectApproval(value.id.as_str().to_owned()));
                    }
                    Ok(other) => {
                        self.notice =
                            Some(Err(common::unexpected("evals command", &other).describe()))
                    }
                    Err(e) => self.notice = Some(Err(e.describe())),
                }
            }
            (EvalsSlot::PrepareDocument, Reply::Task(result)) => match result {
                Ok(TaskOutput::Instruction(crate::instructions_ops::TaskResult::Prepared {
                    frame,
                    staged,
                })) => {
                    self.staged = Some(staged);
                    if !cx.command(
                        EvalsSlot::SaveDocument,
                        "Storing suite documentation",
                        "artifacts.save",
                        move |_| frame,
                    ) {
                        self.notice = Some(Err("Could not submit the document save.".into()));
                    }
                }
                Err(e) => self.notice = Some(Err(e)),
                Ok(_) => {
                    self.notice = Some(Err(
                        "The prepared document did not match the request.".into()
                    ))
                }
            },
            (EvalsSlot::SaveDocument, Reply::Command(outcome)) => {
                if is_unknown(&outcome) {
                    self.notice = Some(Err(
                        "The document save is unconfirmed. Use Confirm outcomes to retry it."
                            .into(),
                    ));
                    return;
                }
                if let Some(path) = self.staged.take()
                    && let Some(b) = cx.backend()
                {
                    crate::attachments::remove_owned(&path, &b.scratch_dir());
                }
                match common::saved_artifact(outcome) {
                    Ok(value) => {
                        cx.effects.push(Effect::ArtifactsChanged);
                        if let Some(draft) = &mut self.draft {
                            let inserted = (|| -> Result<(), String> {
                                let mut definition: serde_json::Value =
                                    serde_json::from_str(&draft.definition)
                                        .map_err(|e| e.to_string())?;
                                let members = definition
                                    .as_object_mut()
                                    .ok_or("The suite definition must be a JSON object.")?;
                                members.insert(
                                    "documentation".into(),
                                    serde_json::to_value(&value.artifact)
                                        .map_err(|e| e.to_string())?,
                                );
                                draft.definition = serde_json::to_string_pretty(&definition)
                                    .map_err(|e| e.to_string())?;
                                Ok(())
                            })();
                            self.notice =
                                Some(inserted.map(|()| "Suite documentation attached.".into()));
                        }
                    }
                    Err(e) => self.notice = Some(Err(e.describe())),
                }
            }
            (EvalsSlot::Suite(_), Reply::Query(_)) => {}
            (slot, reply) => cx.unhandled(&slot, reply),
        }
    }

    fn ui(&mut self, cx: &mut Cx, _: Route, ui: &mut Ui) {
        self.load(cx, Route::Evals);
        let online = cx.online().is_ok();
        ui.horizontal_wrapped(|ui| {
            ui.heading("Evals");
            if ui
                .add_enabled(online, egui::Button::new("Refresh evaluations"))
                .clicked()
            {
                self.notice = None;
                self.load_suites(cx, false);
                if let Some(id) = &self.selected {
                    self.select(cx, id.clone(), self.revision.clone());
                }
            }
            if ui
                .add_enabled(
                    online && self.draft.is_none(),
                    egui::Button::new("New suite"),
                )
                .clicked()
            {
                self.edit(None);
            }
        });
        if let Err(reason) = cx.online() {
            ui.colored_label(theme::AMBER, reason);
        }
        message(ui, &self.notice);
        egui::ScrollArea::vertical()
            .id_salt("evals-content")
            .show(ui, |ui| {
                if self.draft.is_some() {
                    self.draft_ui(cx, ui);
                    ui.separator();
                }
                if let Some(project) = &self.project {
                    if let Some(id) = self.opportunities.ui(cx, ui, project) {
                        self.optimizer.nominate(id);
                    }
                    self.optimizer
                        .ui(cx, ui, project, &self.suites.items, self.record.as_ref());
                }
                self.suites_ui(cx, ui);
                if self.suite_loading {
                    ui.spinner();
                }
                if let Some(suite) = self.record.clone() {
                    ui.separator();
                    self.suite_ui(cx, ui, &suite);
                }
            });
    }
}

fn suite_page(page: EvalSuitePage) -> Page<EvalSuiteRecord> {
    Page::new(page.items.0, page.next_cursor.map(|c| c.0))
}

impl EvalsScreen {
    fn clear_scope(&mut self) {
        self.opportunities.clear();
        self.optimizer.clear();
        self.suites.reset();
        self.history.reset();
        self.results.reset();
        self.economics.clear();
        self.selected = None;
        self.related_exceptions = None;
        self.retained_lookup = false;
        self.revision = None;
        self.record = None;
        self.suite_loading = false;
        self.generation = self.generation.wrapping_add(1);
        self.evidence_generation = self.evidence_generation.wrapping_add(1);
        self.asset = None;
        self.exception = None;
        self.revision_only = false;
        self.runs.clear();
        self.policy.clear();
        self.mcp = false;
        self.evidence_source.clear();
        self.notice = None;
    }

    fn load_suites(&mut self, cx: &mut Cx, more: bool) {
        let Some(fetch) = refresh_page(&mut self.suites, more) else {
            return;
        };
        let slot = EvalsSlot::Suites(fetch.generation);
        if !cx.query_in(
            self.project.clone(),
            slot,
            "Loading eval suites",
            "evals.suites",
            |b| ops::suites(b, fetch.cursor.as_deref()),
        ) {
            self.suites.abandon(fetch.generation);
        }
    }

    fn load_history(&mut self, cx: &mut Cx, more: bool) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        let Some(fetch) = refresh_page(&mut self.history, more) else {
            return;
        };
        let slot = EvalsSlot::History(fetch.generation);
        if !cx.query_in(
            self.project.clone(),
            slot,
            "Loading suite history",
            "evals.suite_history",
            |b| ops::history(b, id, fetch.cursor.as_deref()),
        ) {
            self.history.abandon(fetch.generation);
        }
    }

    fn load_results(&mut self, cx: &mut Cx, more: bool) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        if !more {
            self.economics.clear();
        }
        let Some(fetch) = refresh_page(&mut self.results, more) else {
            return;
        };
        let slot = EvalsSlot::Results(fetch.generation);
        let revision = self
            .revision_only
            .then(|| self.record.as_ref().map(|s| s.revision.clone()))
            .flatten();
        let project = self.project.clone();
        if !cx.query_in(
            project.clone(),
            slot,
            "Loading recorded results",
            "evals.suite_results",
            |b| ops::results(b, project, id, revision, fetch.cursor.as_deref()),
        ) {
            self.results.abandon(fetch.generation);
        }
    }

    fn select(&mut self, cx: &mut Cx, id: Id, revision: Option<Revision>) {
        let changed = self.selected.as_ref() != Some(&id);
        if changed {
            self.selected = Some(id.clone());
            self.history.reset();
            self.results.reset();
            self.related_exceptions = None;
            self.evidence_source.clear();
            self.load_history(cx, false);
        }
        self.record = None;
        self.revision = revision.clone();
        self.asset = None;
        self.exception = None;
        self.generation = self.generation.wrapping_add(1);
        self.evidence_generation = self.evidence_generation.wrapping_add(1);
        self.suite_loading = cx.query_in(
            self.project.clone(),
            EvalsSlot::Suite(self.generation),
            "Loading exact suite revision",
            "evals.suite",
            |b| {
                ops::request(
                    b,
                    evals::Input::Suite(evals::SuiteInput {
                        suite_id: id,
                        revision,
                    }),
                )
            },
        );
        if !self.revision_only {
            self.load_results(cx, false);
        } else {
            self.results.reset();
            self.economics.clear();
        }
    }

    fn write(&mut self, cx: &mut Cx, project: Option<ProjectId>, input: evals::Input) {
        let operation = input.operation();
        if cx.command_in(
            project,
            EvalsSlot::Write(self.project.clone()),
            "Running eval operation",
            operation,
            |b| ops::request(b, input),
        ) {
            self.notice = None;
        }
    }

    fn suites_ui(&mut self, cx: &mut Cx, ui: &mut Ui) {
        ui.heading("Suites");
        if let Some(id) = &self.project {
            let name = cx
                .projects
                .list
                .items
                .iter()
                .find(|p| p.id == *id)
                .map_or(id.0.as_str(), |p| p.name.0.as_str());
            ui.label(format!("Results in {name}"));
        } else {
            ui.label("Workspace results");
        }
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.retained_id)
                    .hint_text("Suite ID")
                    .desired_width(250.0),
            )
            .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Suite ID"));
            let id = frame::id(self.retained_id.trim());
            if ui
                .add_enabled(id.is_some(), egui::Button::new("Open suite history"))
                .clicked()
                && let Some(id) = id
            {
                self.retained_lookup = true;
                self.selected = Some(id);
                self.record = None;
                self.notice = None;
                self.suite_loading = false;
                self.generation = self.generation.wrapping_add(1);
                self.history.reset();
                self.results.reset();
                self.economics.clear();
                self.related_exceptions = None;
                self.load_history(cx, false);
            }
        });
        state(ui, &self.suites, "No eval suites in this scope.");
        let mut pick = None;
        for suite in &self.suites.items {
            ui.push_id(suite.id.as_str(), |ui| {
                if ui
                    .selectable_label(
                        self.selected.as_ref() == Some(&suite.id),
                        format!(
                            "{} · {:?} · revision {}",
                            suite.name.0,
                            suite.origin,
                            suite.revision.as_str()
                        ),
                    )
                    .clicked()
                {
                    pick = Some(suite.id.clone());
                }
            });
        }
        if let Some(id) = pick {
            self.retained_lookup = false;
            self.select(cx, id, None);
        }
        if self.suites.more() && ui.button("More suites").clicked() {
            self.load_suites(cx, true);
        }
    }

    fn suite_ui(&mut self, cx: &mut Cx, ui: &mut Ui, suite: &EvalSuiteRecord) {
        let wait = cx.waiting(&EvalsSlot::Write(self.project.clone()));
        ui.heading(format!(
            "{} · revision {}",
            suite.name.0,
            suite.revision.as_str()
        ));
        ui.add(egui::Label::new(format!("Suite ID {}", suite.id.as_str())).selectable(true));
        ui.label(format!(
            "{:?} · active revision {} · latest revision {}",
            suite.state,
            suite
                .active_revision
                .as_ref()
                .map_or("none", Revision::as_str),
            suite.latest_revision.as_str()
        ));
        if let Some(package) = &suite.package_origin {
            ui.label(format!(
                "Package {} · version {}",
                package.package_id.as_str(),
                package.version.0
            ));
        }
        if let Some(description) = &suite.description {
            ui.label(&description.0);
        }
        if ui.button("Read this revision in Help").clicked() {
            cx.effects.push(Effect::OpenSuiteHelp(Box::new(SuiteHelp {
                name: suite.name.0.clone(),
                revision: suite.revision.clone(),
                artifact: suite.documentation.clone(),
                project: self.project.clone(),
                text: None,
            })));
        }
        if !matches!(suite.origin, EvalSuiteOrigin::Package)
            && ui
                .add_enabled(
                    !wait && self.draft.is_none(),
                    egui::Button::new("Edit suite"),
                )
                .clicked()
        {
            self.edit(Some(suite.clone()));
        }
        if matches!(suite.origin, EvalSuiteOrigin::Package)
            && !self.retained_lookup
            && matches!(suite.state, InstructionState::Draft)
            && ui
                .add_enabled(
                    !wait,
                    egui::Button::new("Propose this package suite for review"),
                )
                .clicked()
        {
            self.write(
                cx,
                self.project.clone(),
                evals::Input::ProposeSuite(evals::ProposeSuiteInput {
                    suite_id: suite.id.clone(),
                    expected_revision: suite.revision.clone(),
                    content_digest: suite.content_digest.clone(),
                }),
            );
        }
        if !self.retained_lookup
            && (suite.approved
                || matches!(
                    suite.origin,
                    EvalSuiteOrigin::Harness | EvalSuiteOrigin::Shared
                ) && matches!(suite.state, InstructionState::Draft))
            && suite.active_revision.as_ref() != Some(&suite.revision)
            && ui
                .add_enabled(!wait, egui::Button::new("Activate this revision"))
                .clicked()
        {
            self.write(
                cx,
                self.project.clone(),
                evals::Input::ActivateSuite(evals::ActivateSuiteInput {
                    suite_id: suite.id.clone(),
                    expected_revision: suite.latest_revision.clone(),
                    target_revision: suite.revision.clone(),
                    proposal_id: None,
                }),
            );
        }
        self.suite_content(cx, ui, suite);
        if let Some((title, asset)) = &self.asset {
            ui.group(|ui| {
                ui.heading(title);
                if asset.is_none() {
                    ui.spinner();
                }
                message(ui, asset);
            });
        }
        let can_run = !matches!(suite.origin, EvalSuiteOrigin::Package)
            || suite.active_revision.as_ref() == Some(&suite.revision);
        if can_run {
            self.recorded_run_ui(cx, ui, suite, wait);
        }
        self.runs.ui(
            cx,
            ui,
            self.project.as_ref(),
            suite,
            can_run,
            self.revision_only,
        );
        if can_run && let Some(project) = &self.project {
            self.policy.ui(cx, ui, project, suite);
        }
        ui.separator();
        ui.heading("Results by revision");
        if ui
            .checkbox(&mut self.revision_only, "Selected revision only")
            .changed()
        {
            self.results.reset();
            self.load_results(cx, false);
        }
        results::trend(ui, &self.results.items);
        state(ui, &self.results, "No recorded results for this selection.");
        let current = self
            .suites
            .items
            .iter()
            .find(|current| current.id == suite.id)
            .unwrap_or(suite);
        let mut action = None;
        for row in &self.results.items {
            if let Some(selected) = results::report(
                ui,
                row,
                suite,
                current,
                self.related_exceptions.as_ref(),
                &self.economics,
                cx.online().is_ok(),
            ) {
                action = Some(selected);
            }
        }
        if let Some(action) = action {
            self.evidence_action(cx, action);
        }
        if self.results.more() && ui.button("Older results").clicked() {
            self.load_results(cx, true);
        }
        if let Some(exception) = &mut self.exception {
            ui.group(|ui| {
                ui.strong(format!(
                    "Accept an exception for {} at entry {}",
                    exception.check.as_str(),
                    exception.matched.entry_id.as_str()
                ));
                let editor = ui.add(
                    egui::TextEdit::multiline(&mut exception.reason)
                        .hint_text("Reason for accepting this exact failure"),
                );
                editor.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::TextInput, !wait, "Exception reason")
                });
            });
            if ui
                .add_enabled(
                    !wait && !exception.reason.trim().is_empty(),
                    egui::Button::new("Accept this exception"),
                )
                .clicked()
            {
                let input = evals::AcceptExceptionInput {
                    suite_id: exception.suite.clone(),
                    expected_revision: exception.expected.clone(),
                    check_id: exception.check.clone(),
                    matched_instance: exception.matched.clone(),
                    reason: devworks_core::protocol::support::BoundedText(
                        exception.reason.trim().to_owned(),
                    ),
                };
                self.write(
                    cx,
                    self.project.clone(),
                    evals::Input::AcceptException(input),
                );
            }
        }
    }

    fn suite_content(&mut self, cx: &mut Cx, ui: &mut Ui, suite: &EvalSuiteRecord) {
        ui.collapsing("Revisions", |ui| {
            state(ui, &self.history, "No other revisions.");
            let mut pick = None;
            for revision in &self.history.items {
                let label = format!(
                    "Revision {} · {:?}",
                    revision.revision.as_str(),
                    revision.state
                );
                if ui
                    .selectable_label(revision.revision == suite.revision, label)
                    .clicked()
                {
                    pick = Some(revision.revision.clone());
                }
            }
            if let Some(revision) = pick {
                self.select(cx, suite.id.clone(), Some(revision));
            }
            if self.history.more() && ui.button("Older revisions").clicked() {
                self.load_history(cx, true);
            }
        });
        ui.collapsing("Cases", |ui| {
            let mut cases = suite
                .resources
                .0
                .iter()
                .filter(|r| matches!(r.part, EvalSuitePart::Case))
                .peekable();
            if cases.peek().is_none() {
                ui.label("This revision has no separate case files.");
            }
            for resource in cases {
                if ui.button(&resource.path.0).clicked() {
                    self.read_asset(cx, &resource.path.0, resource.artifact.clone());
                }
            }
        });
        ui.collapsing("Graders", |ui| {
            for check in &suite.checks.0 {
                ui.push_id(check.id.as_str(), |ui| {
                    json_view(
                        ui,
                        &format!("{} · {}", check.id.as_str(), check.rule_ref.0),
                        check,
                    );
                });
            }
            for resource in &suite.resources.0 {
                if matches!(resource.part, EvalSuitePart::Grader | EvalSuitePart::Rubric)
                    && ui.button(&resource.path.0).clicked()
                {
                    self.read_asset(cx, &resource.path.0, resource.artifact.clone());
                }
            }
        });
        ui.collapsing("Accepted exceptions", |ui| {
            if suite.exceptions.0.is_empty() {
                ui.label("No accepted exceptions in this revision.");
            }
            for exception in &suite.exceptions.0 {
                ui.label(format!(
                    "{} · entry {} · {}",
                    exception.check_id.as_str(),
                    exception.matched_instance.entry_id.as_str(),
                    exception.approver.0.as_str()
                ));
                ui.label(&exception.reason.0);
            }
        });
    }

    fn recorded_run_ui(&mut self, cx: &mut Cx, ui: &mut Ui, suite: &EvalSuiteRecord, wait: bool) {
        ui.collapsing("Grade recorded work", |ui| {
            if self.project.is_some() {
                ui.checkbox(&mut self.mcp, "Incoming MCP command");
            }
            let mcp = self.mcp && self.project.is_some();
            let source_input = ui.add(
                egui::TextEdit::singleline(&mut self.evidence_source).hint_text(if mcp {
                    "MCP command ID from History"
                } else {
                    "Recorded session ID"
                }),
            );
            source_input.widget_info(|| {
                egui::WidgetInfo::labeled(
                    egui::Role::TextInput,
                    !wait,
                    if mcp {
                        "MCP command ID"
                    } else {
                        "Recorded session ID"
                    },
                )
            });
            let source = frame::id(self.evidence_source.trim());
            if ui
                .add_enabled(
                    !wait && source.is_some() && !suite.checks.0.is_empty(),
                    egui::Button::new("Run recorded grading"),
                )
                .clicked()
                && let Some(source) = source
            {
                let snapshot = ops::snapshot(suite);
                let input = match self.project.clone().filter(|_| mcp) {
                    Some(project_id) => {
                        evals::Input::GradeMcpCommand(evals::GradeMcpCommandInput {
                            project_id,
                            command_id: source,
                            suite: snapshot,
                        })
                    }
                    None => evals::Input::Grade(evals::GradeInput {
                        session_id: source,
                        suite: snapshot,
                    }),
                };
                self.write(cx, self.project.clone(), input);
            }
        });
    }

    fn edit(&mut self, suite: Option<EvalSuiteRecord>) {
        self.draft = Some(Draft {
            definition: ops::draft(suite.as_ref()),
            target: suite,
            document: String::new(),
        });
    }

    fn draft_ui(&mut self, cx: &mut Cx, ui: &mut Ui) {
        let write = cx.waiting(&EvalsSlot::Write(self.project.clone()));
        let document =
            cx.pending(&EvalsSlot::PrepareDocument) || cx.waiting(&EvalsSlot::SaveDocument);
        let Some(draft) = &mut self.draft else {
            return;
        };
        ui.heading("Suite editor");
        ui.label("A change saved by a person becomes the active revision.");
        ui.add(
            egui::TextEdit::multiline(&mut draft.definition)
                .code_editor()
                .desired_rows(12)
                .desired_width(f32::INFINITY),
        )
        .widget_info(|| {
            egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Suite definition JSON")
        });
        ui.collapsing("Attach suite documentation", |ui| {
            ui.add(
                egui::TextEdit::multiline(&mut draft.document)
                    .desired_rows(7)
                    .hint_text("Paste SUITE.md here"),
            )
            .widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::TextInput, true, "Suite documentation")
            });
            if ui
                .add_enabled(
                    !document && !write && !draft.document.trim().is_empty(),
                    egui::Button::new("Store and attach SUITE.md"),
                )
                .clicked()
            {
                let doc = draft.document.clone();
                cx.task(
                    EvalsSlot::PrepareDocument,
                    "Preparing suite documentation",
                    move |b| crate::instructions_ops::prepare_save(b, "Suite documentation", &doc),
                );
            }
        });
        let mut save = false;
        let mut cancel = false;
        ui.horizontal(|ui| {
            save = ui
                .add_enabled(
                    !document && !write,
                    egui::Button::new("Save suite revision"),
                )
                .clicked();
            cancel = ui
                .add_enabled(!document && !write, egui::Button::new("Cancel edit"))
                .clicked();
        });
        if save {
            let input = (|| -> Result<_, String> {
                let mut value: serde_json::Value =
                    serde_json::from_str(&draft.definition).map_err(|e| e.to_string())?;
                let members = value
                    .as_object_mut()
                    .ok_or("The suite definition must be a JSON object.")?;
                if let Some(target) = &draft.target {
                    members.insert("suiteId".into(), serde_json::json!(target.id));
                    members.insert(
                        "expectedRevision".into(),
                        serde_json::json!(target.latest_revision),
                    );
                } else {
                    members.remove("suiteId");
                    members.remove("expectedRevision");
                }
                serde_json::from_value::<evals::DraftSuiteInput>(value).map_err(|e| e.to_string())
            })();
            match input {
                Ok(input) => self.write(cx, None, evals::Input::DraftSuite(input)),
                Err(e) => self.notice = Some(Err(e)),
            }
        }
        if cancel {
            self.draft = None;
        }
    }

    fn read_asset(&mut self, cx: &mut Cx, title: &str, artifact: ArtifactRef) {
        self.evidence_generation = self.evidence_generation.wrapping_add(1);
        let project = self.project.clone();
        self.asset = Some((title.to_owned(), None));
        if !cx.task(EvalsSlot::Asset(self.evidence_generation), "Reading suite resource", move |b| {
            if artifact.byte_length.get() > 1024 * 1024 {
                return Err("This resource exceeds the text preview limit. Use Artifacts for the complete version.".into());
            }
            let bytes = common::read_artifact_bytes_in(b, project.as_ref(), &artifact)?;
            String::from_utf8(bytes).map(|text| TaskOutput::DocumentSource(Some(text))).map_err(|_| "This resource is binary. Use Artifacts for the exact version.".into())
        }) {
            self.asset = Some((title.to_owned(), Some(Err("The artifact reader is unavailable.".into()))));
        }
    }

    fn evidence_action(&mut self, cx: &mut Cx, action: results::EvidenceAction) {
        match action {
            results::EvidenceAction::OpenSession(session) => {
                cx.open_session(session.as_str().to_owned())
            }
            results::EvidenceAction::ReadTaskEconomics(report) => {
                let project = self.project.clone();
                self.economics.request(report.clone(), |slot| {
                    cx.task(slot, "Reading whole-task quality and cost", move |b| {
                        b.eval_task_economics(project.as_ref(), report)
                            .map(TaskOutput::EvalTaskEconomics)
                    })
                });
            }
            results::EvidenceAction::AcceptException {
                suite,
                expected,
                check,
                matched,
            } => {
                self.exception = Some(Exception {
                    suite,
                    check,
                    matched,
                    expected,
                    reason: String::new(),
                });
            }
        }
    }
}
