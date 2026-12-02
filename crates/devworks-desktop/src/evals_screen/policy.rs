use super::{EvalsSlot, message, ops};
use crate::{
    backend::{Reply, is_unknown},
    frame,
    jobs_screen::field,
    ops as common,
    screen::Cx,
};
use devworks_core::{
    operations::evals,
    protocol::{
        AssignmentId, Counter, Id, ProjectId, Revision,
        records::{EvalSuiteRecord, EvalSuiteRunPolicy},
        results::OperationResult,
    },
};
use eframe::egui::{self, Ui};

#[derive(Default)]
pub(super) struct PolicyPanel {
    target: Option<(ProjectId, Id)>,
    generation: u64,
    revision: Option<Revision>,
    enabled: bool,
    auto_run_proposals: bool,
    model: String,
    repetitions: String,
    max_tokens: String,
    limit: String,
    managed_assignment: String,
    notice: Option<Result<String, String>>,
}

impl PolicyPanel {
    pub(super) fn clear(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            repetitions: "1".into(),
            max_tokens: "1024".into(),
            ..Self::default()
        };
    }

    fn read(&self, cx: &mut Cx, project: &ProjectId, suite: &Id) {
        let slot = EvalsSlot::ReadPolicy(self.generation);
        if cx.pending(&slot) {
            return;
        }
        let input = evals::Input::SuiteRunPolicy(evals::SuiteRunPolicyInput {
            project_id: project.clone(),
            suite_id: suite.clone(),
        });
        cx.query_in(
            Some(project.clone()),
            slot,
            "Reading suite policy",
            input.operation(),
            |backend| ops::request(backend, input),
        );
    }

    fn fill(&mut self, value: EvalSuiteRunPolicy) {
        self.enabled = value.enabled;
        self.auto_run_proposals = value.auto_run_proposals;
        self.model = value.model_id.as_str().to_owned();
        self.repetitions = value.repetitions.get().to_string();
        self.max_tokens = value.max_tokens.get().to_string();
        self.limit = value.limit_micro_usd.get().to_string();
        self.managed_assignment = value
            .managed_assignment_id
            .map_or_else(String::new, |id| id.0.as_str().to_owned());
    }

    pub(super) fn apply(&mut self, slot: EvalsSlot, reply: Reply) {
        match (slot, reply) {
            (EvalsSlot::ReadPolicy(generation), Reply::Query(reply))
                if generation == self.generation =>
            {
                match common::query_result(reply).and_then(|(result, _)| match result {
                    OperationResult::EvalsSuiteRunPolicy { value } => Ok(value),
                    other => Err(common::unexpected("evals.suite_run_policy", &other)),
                }) {
                    Ok(status) => {
                        self.revision = Some(status.revision);
                        if let Some(policy) = status.policy {
                            self.fill(policy);
                        }
                    }
                    Err(error) => self.notice = Some(Err(error.describe())),
                }
            }
            (EvalsSlot::SavePolicy(generation), Reply::Command(reply))
                if generation == self.generation =>
            {
                if is_unknown(&reply) {
                    self.notice = Some(Err(
                        "The save is unconfirmed. Use Confirm outcomes to check the exact request."
                            .into(),
                    ));
                    return;
                }
                self.notice = Some(
                    common::command_result(reply)
                        .and_then(|result| match result {
                            OperationResult::EvalsConfigureSuiteRuns { value } => Ok(value),
                            other => Err(common::unexpected("evals.configure_suite_runs", &other)),
                        })
                        .map(|policy| {
                            self.revision = Some(policy.revision.clone());
                            self.fill(policy);
                            "Suite policy saved.".into()
                        })
                        .map_err(|error| error.describe()),
                );
            }
            _ => {}
        }
    }

    fn input(&self, project: &ProjectId, suite: &Id) -> Option<evals::Input> {
        let count = |text: &str| Counter::new(text.trim().parse().ok()?).ok();
        let assignment = self.managed_assignment.trim();
        let managed_assignment_id = if assignment.is_empty() {
            None
        } else {
            Some(AssignmentId(frame::id(assignment)?))
        };
        Some(evals::Input::ConfigureSuiteRuns(
            evals::ConfigureSuiteRunsInput {
                project_id: project.clone(),
                suite_id: suite.clone(),
                expected_revision: self.revision.clone()?,
                enabled: self.enabled,
                auto_run_proposals: self.auto_run_proposals,
                model_id: frame::id(self.model.trim())?,
                repetitions: count(&self.repetitions).filter(|value| value.get() > 0)?,
                max_tokens: count(&self.max_tokens).filter(|value| value.get() > 0)?,
                limit_micro_usd: count(&self.limit)?,
                managed_assignment_id,
            },
        ))
    }

    pub(super) fn ui(
        &mut self,
        cx: &mut Cx,
        ui: &mut Ui,
        project: &ProjectId,
        suite: &EvalSuiteRecord,
    ) {
        let target = (project.clone(), suite.id.clone());
        if self.target.as_ref() != Some(&target) {
            self.clear();
            self.target = Some(target);
        }
        ui.collapsing("Suite run policy", |ui| {
            if self.revision.is_none() && self.notice.is_none() {
                self.read(cx, project, &suite.id);
            }
            if cx.pending(&EvalsSlot::ReadPolicy(self.generation)) {
                ui.spinner();
            }
            if let Some(revision) = &self.revision {
                ui.label(format!("Policy revision {}", revision.get()));
                if cx.catalog.is_empty() {
                    cx.load_router_catalog();
                }
                egui::ComboBox::from_id_salt("suite-policy-model")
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
                ui.checkbox(&mut self.enabled, "Enable this suite policy");
                ui.checkbox(
                    &mut self.auto_run_proposals,
                    "Evaluate new matching proposals",
                );
                field(ui, &mut self.repetitions, "Repetitions", false);
                field(ui, &mut self.max_tokens, "Max output tokens", false);
                field(ui, &mut self.limit, "Spend limit in microdollars", false);
                field(
                    ui,
                    &mut self.managed_assignment,
                    "Managed Auto assignment ID (optional)",
                    false,
                );
                let input = self.input(project, &suite.id);
                let slot = EvalsSlot::SavePolicy(self.generation);
                let active =
                    suite.approved && suite.active_revision.as_ref() == Some(&suite.revision);
                if ui
                    .add_enabled(
                        active && input.is_some() && !cx.waiting(&slot),
                        egui::Button::new("Save suite policy"),
                    )
                    .clicked()
                    && let Some(input) = input
                    && cx.command_in(
                        Some(project.clone()),
                        slot,
                        "Saving suite policy",
                        input.operation(),
                        |backend| ops::request(backend, input),
                    )
                {
                    self.notice = None;
                }
            }
            if ui.button("Reload policy").clicked() {
                self.notice = None;
                self.read(cx, project, &suite.id);
            }
            message(ui, &self.notice);
        });
        if ui.button("Open Jobs to schedule this suite").clicked() {
            cx.navigate(crate::route::Route::Jobs);
        }
    }
}
