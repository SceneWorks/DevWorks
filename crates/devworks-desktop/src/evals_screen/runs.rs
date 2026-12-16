use super::{EvalsSlot, economics::Detail, message, ops, refresh_page, results, state};
use crate::{
    backend::{Reply, TaskOutput, is_unknown},
    decisions_screen::json_view,
    frame, ops as common,
    paged::{Page, Paged},
    route::Route,
    screen::{Cx, Effect},
};
use devworks_core::{
    operations::evals,
    protocol::{
        CommandReply, Counter, Id, ProjectId, Revision,
        records::{
            EvalSuiteEvidenceKind, EvalSuiteRecord, EvalSuiteRun, EvalSuiteRunEstimate,
            EvalSuiteRunEvidence, EvalSuiteRunHistoryItem, EvalSuiteRunState, EvalSuiteRunTrigger,
        },
        results::{DomainDecision, OperationResult},
    },
};
use eframe::egui::{self, Ui};

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunRequest {
    project: ProjectId,
    suite: Id,
    revision: Revision,
    model: Id,
    repetitions: Counter,
    max_tokens: Counter,
    limit: Option<Counter>,
}

struct Evidence {
    input: evals::SuiteRunEvidenceInput,
    result: Option<Result<EvalSuiteRunEvidence, String>>,
    economics: Option<Detail>,
}

impl Evidence {
    fn economics_ui(&mut self, cx: &mut Cx, ui: &mut Ui, generation: u64) {
        let label = match self.input.evidence_kind {
            EvalSuiteEvidenceKind::Trial => "Trial quality and cost",
            EvalSuiteEvidenceKind::Rubric => "Rubric judging cost",
            EvalSuiteEvidenceKind::RecordedSession => return,
        };
        match &self.economics {
            Some(Detail::Loading) => {
                ui.spinner();
                return;
            }
            Some(Detail::Loaded(value)) => {
                json_view(ui, label, value);
                return;
            }
            Some(Detail::Failed(error)) => {
                ui.colored_label(crate::theme::RED, error);
            }
            None => {}
        }
        if ui
            .add_enabled(
                cx.online().is_ok(),
                egui::Button::new(format!("Show {label}")),
            )
            .clicked()
        {
            let input = self.input.clone();
            let submitted = cx.task(
                EvalsSlot::ReadRunEconomics(generation),
                "Reading suite run costs",
                move |b| {
                    b.eval_run_economics(input)
                        .map(TaskOutput::EvalTaskEconomics)
                },
            );
            self.economics = Some(if submitted {
                Detail::Loading
            } else {
                Detail::Failed("The suite run cost reader is unavailable.".into())
            });
        }
    }
}

pub(super) struct Runs {
    model: String,
    repetitions: String,
    max_tokens: String,
    limit: String,
    generation: u64,
    estimate: Option<(RunRequest, EvalSuiteRunEstimate)>,
    pending_estimate: Option<RunRequest>,
    history: Paged<EvalSuiteRunHistoryItem>,
    history_key: Option<(ProjectId, Id, Option<Revision>)>,
    run_id: String,
    open_inspect: bool,
    run: Option<EvalSuiteRun>,
    evidence: Option<Evidence>,
    evidence_generation: u64,
    notice: Option<Result<String, String>>,
}

impl Default for Runs {
    fn default() -> Self {
        Self {
            model: String::new(),
            repetitions: "1".into(),
            max_tokens: "1024".into(),
            limit: String::new(),
            generation: 0,
            estimate: None,
            pending_estimate: None,
            history: Paged::default(),
            history_key: None,
            run_id: String::new(),
            open_inspect: false,
            run: None,
            evidence: None,
            evidence_generation: 0,
            notice: None,
        }
    }
}

fn counter(text: &str) -> Option<Counter> {
    Counter::new(text.trim().parse().ok()?).ok()
}

fn dollars(value: &Counter) -> String {
    let micros = value.get();
    format!("${}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

fn estimate(ui: &mut Ui, estimate: &EvalSuiteRunEstimate) {
    ui.label(format!(
        "{} trial attempts · {} rubric votes · {} recorded runs",
        estimate.expected_trials.get(),
        estimate.expected_votes.get(),
        estimate.expected_recorded_runs.get()
    ));
    let cost = estimate
        .estimated_micro_usd
        .as_ref()
        .map_or("Cost estimate unavailable".to_owned(), |value| {
            format!("Estimated cost {}", dollars(value))
        });
    ui.label(cost);
    if !estimate.monetary_complete {
        ui.label("Some usage has no price.");
    }
}

impl Runs {
    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.estimate = None;
        self.pending_estimate = None;
        self.history.reset();
        self.history_key = None;
        self.run_id.clear();
        self.open_inspect = false;
        self.run = None;
        self.evidence = None;
        self.notice = None;
    }

    fn request(&self, project: &ProjectId, suite: &EvalSuiteRecord) -> Option<RunRequest> {
        let limit = if self.limit.trim().is_empty() {
            None
        } else {
            Some(counter(&self.limit)?)
        };
        Some(RunRequest {
            project: project.clone(),
            suite: suite.id.clone(),
            revision: suite.revision.clone(),
            model: frame::id(self.model.trim())?,
            repetitions: counter(&self.repetitions).filter(|n| n.get() > 0)?,
            max_tokens: counter(&self.max_tokens).filter(|n| n.get() > 0)?,
            limit,
        })
    }

    pub(super) fn ui(
        &mut self,
        cx: &mut Cx,
        ui: &mut Ui,
        project: Option<&ProjectId>,
        suite: &EvalSuiteRecord,
        can_run: bool,
        revision_only: bool,
    ) {
        let Some(project) = project else {
            return;
        };
        let revision = revision_only.then(|| suite.revision.clone());
        let key = (project.clone(), suite.id.clone(), revision);
        if self.history_key.as_ref() != Some(&key) {
            self.history.reset();
            self.history_key = Some(key);
            self.load_history(cx, false);
        }
        if can_run {
            self.launch_ui(cx, ui, project, suite);
        }
        ui.collapsing("Suite run history", |ui| {
            state(ui, &self.history, "No paid suite runs in this scope.");
            let mut selected = None;
            for run in &self.history.items {
                ui.push_id(run.id.as_str(), |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .link(format!(
                                "{} · revision {} · {:?}",
                                crate::widgets::local_time(run.created_at_ms.get()),
                                run.suite_revision.as_str(),
                                run.state
                            ))
                            .clicked()
                        {
                            selected = Some(run.id.clone());
                        }
                        ui.label(format!(
                            "{} passed · {} failed · {} unavailable · {} expected trials",
                            run.trial_passed.get(),
                            run.trial_failed.get(),
                            run.trial_unavailable.get(),
                            run.expected_trials.get()
                        ));
                        let graded = run
                            .trial_passed
                            .get()
                            .saturating_add(run.trial_failed.get());
                        if graded > 0 {
                            ui.add(
                                egui::ProgressBar::new(
                                    run.trial_passed.get() as f32 / graded as f32,
                                )
                                .desired_width(110.0),
                            );
                        }
                    });
                    ui.label(format!(
                        "{} rubric runs · {} recorded reports",
                        run.rubric_runs.get(),
                        run.recorded_reports.get()
                    ));
                });
            }
            if let Some(id) = selected {
                self.run_id = id.as_str().to_owned();
                self.open_inspect = true;
                self.read(cx, project);
            }
            if self.history.more() && ui.button("Older suite runs").clicked() {
                self.load_history(cx, true);
            }
            if !self.history.loading() && ui.button("Refresh suite run history").clicked() {
                self.load_history(cx, false);
            }
        });
        self.inspect_ui(cx, ui, project);
        message(ui, &self.notice);
    }

    fn launch_ui(
        &mut self,
        cx: &mut Cx,
        ui: &mut Ui,
        project: &ProjectId,
        suite: &EvalSuiteRecord,
    ) {
        ui.collapsing("Run suite on demand", |ui| {
            if cx.catalog.is_empty() {
                cx.load_router_catalog();
            }
            egui::ComboBox::from_id_salt("suite-run-model")
                .selected_text(
                    cx.catalog
                        .iter()
                        .find(|model| model.id.as_str() == self.model)
                        .map_or("Select a model", |model| model.display_name.0.as_str()),
                )
                .show_ui(ui, |ui| {
                    for model in cx.catalog.iter().filter(|model| model.enabled) {
                        ui.selectable_value(
                            &mut self.model,
                            model.id.as_str().to_owned(),
                            &model.display_name.0,
                        );
                    }
                });
            ui.horizontal_wrapped(|ui| {
                field(ui, &mut self.repetitions, "Repetitions");
                field(ui, &mut self.max_tokens, "Max output tokens");
                field(ui, &mut self.limit, "Spend limit in microdollars");
            });
            let requested = self.request(project, suite);
            let can_launch =
                suite.approved && suite.active_revision.as_ref() == Some(&suite.revision);
            if !can_launch {
                ui.label("Choose the active, approved revision to start a run.");
            }
            if ui
                .add_enabled(
                    can_launch && requested.is_some() && self.pending_estimate.is_none(),
                    egui::Button::new("Get run estimate"),
                )
                .clicked()
                && let Some(request) = requested.clone()
            {
                self.estimate = None;
                self.notice = None;
                let input = evals::Input::SuiteRunEstimate(evals::SuiteRunEstimateInput {
                    project_id: request.project.clone(),
                    suite_id: request.suite.clone(),
                    suite_revision: request.revision.clone(),
                    model_id: request.model.clone(),
                    repetitions: request.repetitions.clone(),
                    max_tokens: request.max_tokens.clone(),
                    limit_micro_usd: request.limit.clone(),
                });
                if cx.query_in(
                    Some(project.clone()),
                    EvalsSlot::Estimate(self.generation),
                    "Estimating suite run",
                    input.operation(),
                    |b| ops::request(b, input),
                ) {
                    self.pending_estimate = Some(request);
                }
            }
            if self.pending_estimate.is_some() {
                ui.spinner();
            }
            if let Some((bound, estimated)) = &self.estimate
                && requested.as_ref() == Some(bound)
                && can_launch
            {
                estimate(ui, estimated);
                let slot = EvalsSlot::StartRun(project.clone());
                if ui
                    .add_enabled(
                        !cx.waiting(&slot),
                        egui::Button::new("Start this suite run"),
                    )
                    .clicked()
                {
                    let input = evals::Input::StartSuiteRun(evals::StartSuiteRunInput {
                        project_id: bound.project.clone(),
                        suite_id: bound.suite.clone(),
                        suite_revision: bound.revision.clone(),
                        model_id: bound.model.clone(),
                        repetitions: bound.repetitions.clone(),
                        max_tokens: bound.max_tokens.clone(),
                        limit_micro_usd: bound.limit.clone(),
                        expected_estimate: estimated.fingerprint.clone(),
                    });
                    if cx.command_in(
                        Some(project.clone()),
                        slot,
                        "Starting suite run",
                        input.operation(),
                        |b| ops::request(b, input),
                    ) {
                        self.estimate = None;
                        self.notice = None;
                    }
                }
            }
        });
    }

    fn inspect_ui(&mut self, cx: &mut Cx, ui: &mut Ui, project: &ProjectId) {
        let open = self.open_inspect.then_some(true);
        self.open_inspect = false;
        egui::CollapsingHeader::new("Inspect suite run")
            .open(open)
            .show(ui, |ui| {
                field(ui, &mut self.run_id, "Suite run ID");
                if ui
                    .add_enabled(
                        frame::id(self.run_id.trim()).is_some(),
                        egui::Button::new("Read run status"),
                    )
                    .clicked()
                {
                    self.read(cx, project);
                }
                if let Some(run) = self
                    .run
                    .as_ref()
                    .filter(|run| run.id.as_str() == self.run_id.trim())
                {
                    let run_id = run.id.clone();
                    if let Some((kind, evidence_id)) = draw_run(ui, cx, run) {
                        self.read_evidence(cx, project, run_id.clone(), kind, evidence_id);
                    }
                    if let Some(evidence) =
                        self.evidence.as_mut().filter(|e| e.input.run_id == run_id)
                    {
                        ui.group(|ui| {
                            ui.heading("Run evidence");
                            match &evidence.result {
                                None => {
                                    ui.spinner();
                                }
                                Some(Err(error)) => {
                                    ui.colored_label(crate::theme::RED, error);
                                }
                                Some(Ok(result)) => {
                                    draw_evidence(ui, cx, result);
                                    evidence.economics_ui(cx, ui, self.evidence_generation);
                                }
                            }
                        });
                    }
                }
            });
    }

    fn load_history(&mut self, cx: &mut Cx, more: bool) {
        let Some((project, suite, revision)) = self.history_key.clone() else {
            return;
        };
        let Some(fetch) = refresh_page(&mut self.history, more) else {
            return;
        };
        let slot = EvalsSlot::RunHistory(fetch.generation);
        let page = frame::page(4, fetch.cursor.as_deref()).expect("bounded paid history page");
        let input = evals::Input::SuiteRunHistory(evals::SuiteRunHistoryInput {
            project_id: project.clone(),
            suite_id: suite,
            suite_revision: revision,
            page,
        });
        if !cx.query_in(
            Some(project),
            slot,
            "Reading paid suite run history",
            input.operation(),
            |b| ops::request(b, input),
        ) {
            self.history.abandon(fetch.generation);
        }
    }

    pub(super) fn refresh(&mut self, cx: &mut Cx, project: Option<&ProjectId>) {
        if let Some(project) = project
            && self.run.as_ref().is_some_and(|run| {
                matches!(
                    run.state,
                    EvalSuiteRunState::Queued | EvalSuiteRunState::Running
                ) && run.id.as_str() == self.run_id.trim()
            })
        {
            self.read(cx, project);
        }
    }

    fn read(&mut self, cx: &mut Cx, project: &ProjectId) {
        let Some(id) = frame::id(self.run_id.trim()) else {
            return;
        };
        if self.run.as_ref().is_some_and(|run| run.id != id) {
            self.run = None;
            self.evidence = None;
        }
        let slot = EvalsSlot::ReadRun(self.generation, id.clone());
        if cx.pending(&slot) {
            return;
        }
        let input = evals::Input::SuiteRun(evals::SuiteRunInput {
            project_id: project.clone(),
            run_id: id,
        });
        cx.query_in(
            Some(project.clone()),
            slot,
            "Reading suite run",
            input.operation(),
            |b| ops::request(b, input),
        );
    }

    fn read_evidence(
        &mut self,
        cx: &mut Cx,
        project: &ProjectId,
        run_id: Id,
        evidence_kind: EvalSuiteEvidenceKind,
        evidence_id: Id,
    ) {
        let slot = EvalsSlot::ReadRunEvidence(self.generation, run_id.clone(), evidence_id.clone());
        if cx.pending(&slot) {
            return;
        }
        let input = evals::SuiteRunEvidenceInput {
            project_id: project.clone(),
            run_id,
            evidence_kind,
            evidence_id,
            instance_index: None,
        };
        let query = evals::Input::SuiteRunEvidence(input.clone());
        if cx.query_in(
            Some(project.clone()),
            slot,
            "Reading suite run evidence",
            query.operation(),
            |b| ops::request(b, query),
        ) {
            self.evidence_generation = self.evidence_generation.wrapping_add(1);
            self.evidence = Some(Evidence {
                input,
                result: None,
                economics: None,
            });
        }
    }

    pub(super) fn apply(
        &mut self,
        cx: &mut Cx,
        project: Option<&ProjectId>,
        slot: EvalsSlot,
        reply: Reply,
    ) {
        match (slot, reply) {
            (EvalsSlot::RunHistory(generation), Reply::Query(reply)) => {
                let page = common::query_result(reply).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteRunHistory { value } => {
                        Ok(Page::new(value.items.0, value.next_cursor.map(|c| c.0)))
                    }
                    other => Err(common::unexpected("evals.suite_run_history", &other)),
                });
                self.history
                    .apply(generation, page.map_err(|error| error.describe()));
            }
            (EvalsSlot::Estimate(generation), Reply::Query(reply))
                if generation == self.generation =>
            {
                let Some(request) = self.pending_estimate.take() else {
                    return;
                };
                match common::query_result(reply).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteRunEstimate { value } => Ok(value),
                    other => Err(common::unexpected("evals.suite_run_estimate", &other)),
                }) {
                    Ok(value) => self.estimate = Some((request, value)),
                    Err(error) => self.notice = Some(Err(error.describe())),
                }
            }
            (EvalsSlot::StartRun(scope), Reply::Command(reply)) if project == Some(&scope) => {
                if is_unknown(&reply) {
                    self.notice = Some(Err("The start is unconfirmed. Use Confirm outcomes to retry the exact request.".into()));
                } else if let Ok(CommandReply::Recorded { receipt, .. }) = &reply
                    && let DomainDecision::Accepted { operation_id } = &receipt.decision
                {
                    self.run_id = operation_id.0.as_str().to_owned();
                    self.open_inspect = true;
                    self.notice = Some(Ok(format!("Suite run queued · {}", self.run_id)));
                    self.read(cx, &scope);
                    self.load_history(cx, false);
                } else if let Err(error) = common::command_result(reply) {
                    self.notice = Some(Err(error.describe()));
                }
            }
            (EvalsSlot::ReadRun(generation, id), Reply::Query(reply))
                if generation == self.generation && id.as_str() == self.run_id.trim() =>
            {
                match common::query_result(reply).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteRun { value } => Ok(value),
                    other => Err(common::unexpected("evals.suite_run", &other)),
                }) {
                    Ok(run)
                        if run.id.as_str() == self.run_id.trim()
                            && Some(&run.project_id) == project =>
                    {
                        self.run = Some(run)
                    }
                    Ok(_) => (),
                    Err(error) => self.notice = Some(Err(error.describe())),
                }
            }
            (EvalsSlot::ReadRunEvidence(generation, run, id), Reply::Query(reply))
                if generation == self.generation =>
            {
                if let Some(evidence) = self
                    .evidence
                    .as_mut()
                    .filter(|r| r.input.run_id == run && r.input.evidence_id == id)
                {
                    evidence.result = Some(
                        common::query_result(reply)
                            .and_then(|(result, _)| match result {
                                OperationResult::EvalsSuiteRunEvidence { value } => Ok(value),
                                other => {
                                    Err(common::unexpected("evals.suite_run_evidence", &other))
                                }
                            })
                            .map_err(|error| error.describe()),
                    );
                }
            }
            (EvalsSlot::ReadRunEconomics(generation), Reply::Task(result))
                if generation == self.evidence_generation =>
            {
                if let Some(evidence) = self.evidence.as_mut()
                    && matches!(evidence.economics, Some(Detail::Loading))
                {
                    evidence.economics = Some(Detail::from_result(result));
                }
            }
            _ => (),
        }
    }
}

fn field(ui: &mut Ui, value: &mut String, label: &str) {
    ui.label(label);
    ui.add(egui::TextEdit::singleline(value).desired_width(130.0))
        .widget_info(|| egui::WidgetInfo::labeled(egui::Role::TextInput, true, label));
}

fn draw_run(ui: &mut Ui, cx: &mut Cx, run: &EvalSuiteRun) -> Option<(EvalSuiteEvidenceKind, Id)> {
    ui.label(format!(
        "{} · suite revision {} · {:?}",
        run.id.as_str(),
        run.suite_revision.as_str(),
        run.state
    ));
    match &run.trigger {
        EvalSuiteRunTrigger::OnDemand {} => {
            ui.label("On demand");
        }
        EvalSuiteRunTrigger::Proposal {
            proposal_id,
            proposal_revision,
        } => {
            if ui
                .button(format!(
                    "Proposal {} · revision {}",
                    proposal_id.as_str(),
                    proposal_revision.as_str()
                ))
                .clicked()
            {
                cx.navigate(Route::Approvals);
                cx.effects
                    .push(Effect::InspectApproval(proposal_id.as_str().to_owned()));
            }
        }
        EvalSuiteRunTrigger::Scheduled { job_run_id } => {
            if ui
                .button(format!("Scheduled job run {}", job_run_id.as_str()))
                .clicked()
            {
                cx.effects
                    .push(Effect::OpenJobs(run.project_id.0.as_str().to_owned()));
            }
        }
    }
    estimate(ui, &run.estimate);
    ui.label(format!(
        "{} attempts · {} spent · {} reserved · {} reported · {} estimated",
        run.usage.attempts.get(),
        dollars(&run.usage.spent_micro_usd),
        dollars(&run.usage.reserved_micro_usd),
        dollars(&run.usage.reported_micro_usd),
        dollars(&run.usage.estimated_micro_usd)
    ));
    if let Some(limit) = &run.limit_micro_usd {
        ui.label(format!("Spending limit {}", dollars(limit)));
    }
    if run.usage.monetary_incomplete_attempts.get() > 0 || run.usage.unknown_tail_attempts.get() > 0
    {
        ui.label(format!(
            "{} attempts missing a price · {} attempts with incomplete usage",
            run.usage.monetary_incomplete_attempts.get(),
            run.usage.unknown_tail_attempts.get()
        ));
    }
    if let Some(detail) = &run.detail {
        ui.label(&detail.0);
    }
    let mut read = None;
    for (label, kind, ids) in [
        (
            "Recorded reports",
            EvalSuiteEvidenceKind::RecordedSession,
            &run.recorded_report_ids.0,
        ),
        (
            "Trial receipts",
            EvalSuiteEvidenceKind::Trial,
            &run.trial_ids.0,
        ),
        (
            "Rubric runs",
            EvalSuiteEvidenceKind::Rubric,
            &run.rubric_run_ids.0,
        ),
    ] {
        if !ids.is_empty() {
            ui.collapsing(label, |ui| {
                for id in ids {
                    if ui.link(id.as_str()).clicked() {
                        read = Some((kind.clone(), id.clone()));
                    }
                }
            });
        }
    }
    read
}

fn draw_evidence(ui: &mut Ui, cx: &mut Cx, result: &EvalSuiteRunEvidence) {
    match result {
        EvalSuiteRunEvidence::Trial {
            id,
            check_id,
            repetition,
            outcome,
            score,
            case_digest,
            measurement_digest,
            isolation_verified,
            step_ids,
            detection_limit,
        } => {
            ui.strong(format!(
                "{} · {}",
                results::outcome_label(outcome),
                id.as_str()
            ));
            ui.label(format!(
                "Check {} · repetition {}",
                check_id.as_str(),
                repetition.get()
            ));
            if let Some(score) = score {
                ui.label(format!("Score {:.1}%", score.get() * 100.0));
            }
            ui.label(if *isolation_verified {
                "Isolation verified"
            } else {
                "Isolation evidence unavailable"
            });
            ui.label(&detection_limit.0);
            if let Some(case) = case_digest {
                ui.label(format!("Case {}", case.as_str()));
            }
            ui.label(format!("Measurement {}", measurement_digest.as_str()));
            if !step_ids.0.is_empty() {
                ui.collapsing("Recorded step references", |ui| {
                    for step in &step_ids.0 {
                        ui.monospace(step.as_str());
                    }
                });
            }
        }
        EvalSuiteRunEvidence::Rubric {
            id,
            instance_id,
            rubric_id,
            rubric_revision,
            expected_votes,
            received_votes,
            grader_errors,
            blind,
            gate_eligible,
            outputs,
        } => {
            ui.strong(format!(
                "{} · rubric {} revision {}",
                id.as_str(),
                rubric_id.as_str(),
                rubric_revision.as_str()
            ));
            ui.label(format!(
                "Instance {} · {} of {} votes received · {} grader errors",
                instance_id.as_str(),
                received_votes.get(),
                expected_votes.get(),
                grader_errors.get()
            ));
            ui.label(if *blind {
                "Blind presentation"
            } else {
                "Producer identity was visible"
            });
            ui.label(if *gate_eligible {
                "Eligible as comparison evidence"
            } else {
                "Ineligible as comparison evidence"
            });
            for output in &outputs.0 {
                ui.label(format!(
                    "{} · {} · {} pass · {} fail · {} unclear",
                    output.output_id.as_str(),
                    results::outcome_label(&output.outcome),
                    output.passed.get(),
                    output.failed.get(),
                    output.unclear.get()
                ));
            }
        }
        EvalSuiteRunEvidence::RecordedSession { report } => {
            ui.strong(format!(
                "{} · {}",
                results::outcome_label(&report.outcome),
                report.id.as_str()
            ));
            ui.label(results::coverage_label(&report.coverage));
            if ui.button("Open recorded session").clicked() {
                cx.open_session(report.session_id.as_str().to_owned());
            }
            crate::decisions_screen::json_view(
                ui,
                "Recorded instances and their evidence",
                &report.runs,
            );
        }
    }
}
