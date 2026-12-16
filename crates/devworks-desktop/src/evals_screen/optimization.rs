//! Project-scoped optimization controls. Only the runtime can estimate, spend or advance a run.
use super::EvalsSlot;
use crate::{backend::TaskOutput, decisions_screen::json_view, frame, screen::Cx, theme};
use devworks_core::{
    protocol::{
        Id, ProjectId, Revision,
        provider::Digest,
        records::{EvalSubjectKind, EvalSuiteRecord},
    },
    services::evals::comparison::rsi::{Limits, Resource},
};
use devworks_engine::evals::runs::optimization::{Command, Request};
use eframe::egui::{self, Ui};
use serde_json::Value;

struct Draft {
    opportunity: Id,
    suite: Option<(Id, Revision)>,
    subject: Option<usize>,
    source: String,
    model: String,
    generations: u8,
    minutes: u32,
    max_tokens: u32,
    spend: i64,
    limits: Limits,
    policy: devworks_core::services::evals::policy::Policy,
}

impl Draft {
    fn new(opportunity: Id) -> Self {
        Self {
            opportunity,
            suite: None,
            subject: None,
            source: String::new(),
            model: String::new(),
            generations: 2,
            minutes: 30,
            max_tokens: 1024,
            spend: 0,
            policy: Default::default(),
            limits: Limits {
                resource: Resource::Calls,
                max_resource: 100,
                max_mean_increase: 0.0,
                min_saving: 1.0,
                min_quality_gain: 0.05,
                quality_noninferiority: 0.0,
                subgroup_noninferiority: 0.0,
                confidence: 0.95,
                min_pairs: 2,
            },
        }
    }

    fn form(
        &mut self,
        cx: &mut Cx,
        ui: &mut Ui,
        project: &ProjectId,
        suites: &[EvalSuiteRecord],
        selected: Option<&EvalSuiteRecord>,
    ) -> Option<Request> {
        ui.label(format!(
            "Nominated opportunity · {}",
            self.opportunity.as_str()
        ));
        let eligible = || {
            suites
                .iter()
                .chain(selected.filter(|r| {
                    !suites
                        .iter()
                        .any(|s| s.id == r.id && s.revision == r.revision)
                }))
                .filter(|s| s.approved && s.active_revision.as_ref() == Some(&s.revision))
        };
        let title =
            |s: &EvalSuiteRecord| format!("{} · revision {}", s.name.0, s.revision.as_str());
        let selected_suite = |s: &&EvalSuiteRecord| {
            self.suite
                .as_ref()
                .is_some_and(|(id, rev)| s.id == *id && s.revision == *rev)
        };
        let current = eligible().find(selected_suite);
        egui::ComboBox::from_label("Active approved suite")
            .selected_text(current.map_or_else(|| "Select a revision".into(), title))
            .show_ui(ui, |ui| {
                for suite in eligible() {
                    if ui
                        .selectable_value(
                            &mut self.suite,
                            Some((suite.id.clone(), suite.revision.clone())),
                            title(suite),
                        )
                        .changed()
                    {
                        self.subject = None;
                        self.source.clear();
                    }
                }
            });
        let suite = eligible().find(|s| {
            self.suite
                .as_ref()
                .is_some_and(|(id, rev)| s.id == *id && s.revision == *rev)
        });
        if let Some(suite) = suite {
            let subject = |index: usize| suite.measures.0.get(index);
            let label = |s: &devworks_core::protocol::records::EvalSubjectRef| {
                format!("{:?} · {}", s.kind, s.name.0)
            };
            egui::ComboBox::from_label("Measured subject")
                .selected_text(
                    self.subject
                        .and_then(subject)
                        .map_or_else(|| "Select a subject".into(), label),
                )
                .show_ui(ui, |ui| {
                    for (index, s) in suite.measures.0.iter().enumerate().filter(|(_, s)| {
                        matches!(
                            s.kind,
                            EvalSubjectKind::Skill
                                | EvalSubjectKind::Role
                                | EvalSubjectKind::Convention
                                | EvalSubjectKind::LessonRule
                                | EvalSubjectKind::Build
                        )
                    }) {
                        if ui
                            .selectable_value(&mut self.subject, Some(index), label(s))
                            .changed()
                        {
                            self.source.clear();
                        }
                    }
                });
            let build = self
                .subject
                .and_then(subject)
                .is_some_and(|s| matches!(s.kind, EvalSubjectKind::Build));
            field(
                ui,
                if build {
                    "Approved managed update proposal ID"
                } else {
                    "Installed instruction ID"
                },
                &mut self.source,
            );
        }

        if cx.catalog.is_empty() {
            cx.load_router_catalog();
        }
        egui::ComboBox::from_label("Actor model")
            .selected_text(
                cx.catalog
                    .iter()
                    .find(|m| m.id.as_str() == self.model)
                    .map_or("Select a routed model", |m| m.display_name.0.as_str()),
            )
            .show_ui(ui, |ui| {
                for model in cx.catalog.iter().filter(|m| m.enabled) {
                    ui.selectable_value(
                        &mut self.model,
                        model.id.as_str().to_owned(),
                        &model.display_name.0,
                    );
                }
            });
        field(ui, "Routed model ID", &mut self.model);

        ui.horizontal_wrapped(|ui| {
            number(ui, "Generations", &mut self.generations);
            number(ui, "Time limit (minutes)", &mut self.minutes);
            number(ui, "Max output tokens", &mut self.max_tokens);
            number(ui, "Spending limit (USD millionths)", &mut self.spend);
        });
        ui.collapsing("Compare execution policies", |ui| {
            ui.label("Select strategies to test individually and together with the active instructions. Leave all off to propose text changes or test a managed build.");
            for (name,enabled) in self.policy.options() {ui.checkbox(enabled,name);}
        });
        ui.collapsing("Qualification criteria", |ui| {
            criteria(ui, &mut self.limits)
        });
        let suite = suite?;
        Some(Request {
            project: project.clone(),
            opportunity: self.opportunity.clone(),
            suite: suite.id.clone(),
            revision: suite.revision.clone(),
            model: frame::id(self.model.trim())?,
            subject: suite.measures.0.get(self.subject?)?.clone(),
            source: frame::id(self.source.trim())?,
            max_tokens: self.max_tokens,
            generations: self.generations,
            minutes: self.minutes,
            limit_micro_usd: self.spend,
            limits: self.limits.clone(),
            policy: self.policy,
        })
    }
}

fn field(ui: &mut Ui, title: &str, value: &mut String) {
    ui.horizontal(|ui| {
        let label = ui.label(title);
        ui.text_edit_singleline(value).labelled_by(label.id);
    });
}

fn number<T: egui::emath::Numeric>(ui: &mut Ui, title: &str, value: &mut T) {
    let label = ui.label(title);
    ui.add(egui::DragValue::new(value).speed(if T::INTEGRAL { 1.0 } else { 0.01 }))
        .labelled_by(label.id);
}

fn criteria(ui: &mut Ui, limits: &mut Limits) {
    use Resource::*;
    let label = |resource| match resource {
        Calls => "Model calls",
        Tokens => "Tokens",
        ElapsedMs => "Elapsed milliseconds",
        LocalInferenceMs => "Local inference milliseconds",
        PricedMicroUsd => "Priced USD millionths",
    };
    let current = label(limits.resource);
    egui::ComboBox::from_label("Measured resource")
        .selected_text(current)
        .show_ui(ui, |ui| {
            for resource in [Calls, Tokens, ElapsedMs, LocalInferenceMs, PricedMicroUsd] {
                if ui
                    .selectable_label(current == label(resource), label(resource))
                    .clicked()
                {
                    limits.resource = resource;
                }
            }
        });
    egui::Grid::new("qualification-limits")
        .num_columns(2)
        .show(ui, |ui| {
            number(ui, "Maximum resource per task", &mut limits.max_resource);
            ui.end_row();
            number(ui, "Maximum mean increase", &mut limits.max_mean_increase);
            ui.end_row();
            number(ui, "Minimum resource saving", &mut limits.min_saving);
            ui.end_row();
            number(
                ui,
                "Minimum quality gain (fraction)",
                &mut limits.min_quality_gain,
            );
            ui.end_row();
            number(
                ui,
                "Allowed quality loss (fraction)",
                &mut limits.quality_noninferiority,
            );
            ui.end_row();
            number(
                ui,
                "Allowed subgroup loss (fraction)",
                &mut limits.subgroup_noninferiority,
            );
            ui.end_row();
            number(ui, "Confidence level", &mut limits.confidence);
            ui.end_row();
            number(ui, "Minimum paired cases", &mut limits.min_pairs);
            ui.end_row();
        });
}

enum Pending {
    Estimate(Box<Request>),
    Start,
    Inspect,
    Advance,
    Compare,
    Cancel,
}

struct Estimate {
    request: Box<Request>,
    digest: Digest,
    details: Value,
}

#[derive(Default)]
pub(super) struct Panel {
    ticket: u64,
    pending: Option<Pending>,
    draft: Option<Draft>,
    estimate: Option<Estimate>,
    run_id: String,
    comparison_suite: Option<(Id, Revision)>,
    adapter_id: String,
    training_trial: String,
    sample_dir: Option<std::path::PathBuf>,
    sample_index: u32,
    sample_spend: i64,
    run: Option<Value>,
    error: Option<String>,
    empty: bool,
}

impl Panel {
    pub(super) fn clear(&mut self) {
        *self = Self {
            ticket: self.ticket.wrapping_add(1),
            ..Self::default()
        };
    }

    pub(super) fn nominate(&mut self, id: Id) {
        if matches!(self.pending, Some(Pending::Estimate(_))) {
            self.ticket = self.ticket.wrapping_add(1);
            self.pending = None;
        }
        self.draft = Some(Draft::new(id));
        self.estimate = None;
    }

    pub(super) fn apply(&mut self, ticket: u64, result: Result<TaskOutput, String>) {
        if ticket != self.ticket {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        let run_operation = !matches!(pending, Pending::Estimate(_));
        let received = result
            .and_then(|out| match out {
                TaskOutput::Optimization(value) => Ok(value),
                _ => Err("Unexpected response to optimization.".into()),
            })
            .and_then(|value| {
                if let Pending::Estimate(request) = pending {
                    let digest = serde_json::from_value(value["estimate"].clone())
                        .map_err(|_| "The estimate has no valid fingerprint.".to_owned())?;
                    self.estimate = Some(Estimate {
                        request,
                        digest,
                        details: value,
                    });
                } else if matches!(pending, Pending::Inspect) && value.is_null() {
                    self.run = None;
                    self.empty = true;
                } else {
                    let run = value["run"].as_str().and_then(frame::id).ok_or(
                        "The runtime returned no valid run ID. Inspect the latest optimization.",
                    )?;
                    self.run_id = run.as_str().to_owned();
                    self.run = Some(value);
                }
                Ok(())
            });
        self.error = received.err();
        if self.error.is_some() && run_operation {
            // A failed reply can arrive after durable progress. Require a fresh inspection.
            self.run = None;
        }
    }

    fn send(&mut self, cx: &mut Cx, project: &ProjectId, pending: Pending, command: Command) {
        self.ticket = self.ticket.wrapping_add(1);
        self.error = None;
        self.empty = false;
        let slot = EvalsSlot::Optimization(self.ticket);
        let project = project.clone();
        let submitted = cx.online().is_ok()
            && cx.client.as_deref_mut().is_some_and(|client| {
                let received = client.control_epoch();
                let network = matches!(&command, Command::Sample(_) | Command::CompareAdapter(_));
                let task = move |backend: &dyn crate::backend::Backend| {
                    backend
                        .optimize(&project, command, received)
                        .map(TaskOutput::Optimization)
                };
                if matches!(pending, Pending::Advance) || network {
                    client.network_task(slot.into(), "Advancing optimization", task)
                } else {
                    client.task(slot.into(), "Optimization", task)
                }
            });
        if submitted {
            self.pending = Some(pending);
        } else {
            self.pending = None;
            self.run = None;
            self.error = Some(
                "The optimization worker is unavailable. Inspect the run before continuing.".into(),
            );
        }
    }

    pub(super) fn ui(
        &mut self,
        cx: &mut Cx,
        ui: &mut Ui,
        project: &ProjectId,
        suites: &[EvalSuiteRecord],
        selected: Option<&EvalSuiteRecord>,
    ) {
        let idle = self.pending.is_none() && cx.online().is_ok();
        if let Some(draft) = &mut self.draft {
            ui.heading("Configure optimization");
            if let Some(estimate) = &self.estimate {
                let details = &estimate.details;
                ui.label(format!(
                    "Maximum calls · {}    Estimated cost (USD millionths) · {}    Spending limit · {}",
                    details["maxCalls"], details.get("estimatedMicroUsd").filter(|cost| !cost.is_null()).map_or_else(|| "Unknown".to_owned(), Value::to_string), estimate.request.limit_micro_usd
                ));
                json_view(ui, "Exact request", &estimate.request);
                json_view(ui, "Estimate and case coverage", details);
                if ui
                    .add_enabled(idle, egui::Button::new("Authorize spending and start"))
                    .clicked()
                {
                    let estimate = self.estimate.take().unwrap();
                    self.run = None;
                    self.run_id.clear();
                    self.draft = None;
                    self.send(
                        cx,
                        project,
                        Pending::Start,
                        Command::Start {
                            request: estimate.request,
                            estimate: estimate.digest,
                        },
                    );
                } else if ui
                    .add_enabled(idle, egui::Button::new("Edit settings"))
                    .clicked()
                {
                    self.estimate = None;
                }
            } else {
                let request = ui
                    .add_enabled_ui(idle, |ui| draft.form(cx, ui, project, suites, selected))
                    .inner;
                if ui
                    .add_enabled(
                        idle && request.is_some(),
                        egui::Button::new("Estimate calls and spend"),
                    )
                    .clicked()
                    && let Some(request) = request
                {
                    self.send(
                        cx,
                        project,
                        Pending::Estimate(Box::new(request.clone())),
                        Command::Estimate(Box::new(request)),
                    );
                }
            }
        }
        ui.heading("Optimization runs");
        if ui.button("Open optimization reviews").clicked() {
            let run = self
                .run
                .as_ref()
                .and_then(|v| v["run"].as_str())
                .and_then(frame::id);
            cx.effects
                .push(crate::screen::Effect::OpenOptimizationReview(
                    project.clone(),
                    run,
                ));
        }
        ui.horizontal_wrapped(|ui| {
            let label = ui.label("Run ID");
            if ui
                .add_enabled(idle, egui::TextEdit::singleline(&mut self.run_id))
                .labelled_by(label.id)
                .changed()
            {
                self.run = None;
                self.empty = false;
            }
            let run = frame::id(self.run_id.trim());
            if ui
                .add_enabled(idle && run.is_some(), egui::Button::new("Inspect run"))
                .clicked()
                && let Some(run) = run
            {
                self.run = None;
                self.send(
                    cx,
                    project,
                    Pending::Inspect,
                    Command::Inspect {
                        project: project.clone(),
                        run,
                    },
                );
            } else if ui
                .add_enabled(idle, egui::Button::new("Inspect latest optimization"))
                .clicked()
            {
                self.run = None;
                self.run_id.clear();
                self.send(
                    cx,
                    project,
                    Pending::Inspect,
                    Command::Latest(project.clone()),
                );
            }
        });
        if let Some(value) = &self.run {
            ui.label(format!(
                "Run {} · {} · generation {}",
                self.run_id,
                value["status"].as_str().unwrap_or("Unknown"),
                value["generation"]
            ));
            for (key, label) in [
                ("history", "Generations and trial evidence"),
                ("usage", "Usage and cost"),
                ("report", "Qualification result"),
                ("scope", "Applicability"),
                ("request", "Authorized settings"),
            ] {
                if let Some(details) = value.get(key) {
                    json_view(ui, label, details);
                }
            }
            json_view(ui, "Full run record", value);
            let running = value["status"] == "running";
            if let Some(result) = value.get("adapterComparison").filter(|r| !r.is_null()) {
                json_view(ui, "Harness and adapter comparison", result);
            }
            if !running && let Some(run) = frame::id(&self.run_id) {
                let mut compare = None;
                let diagnostic = value["status"] != "qualified";
                ui.collapsing("Compare harness and adapter effects",|ui|{
                    ui.label("Use a separate sealed suite and a qualified, opt-in local adapter. Each case runs on the original and candidate harness with both the frozen base and the adapter. This comparison cannot change the active route.");
                    if diagnostic {
                        ui.label("Diagnostic only. No harness qualified. The comparison cannot support a claim of improvement.");
                    }
                    let choices=||suites.iter().chain(selected).filter(|s|s.approved && s.active_revision.as_ref()==Some(&s.revision) && value["request"]["suite"]!=s.id.as_str());
                    let label=|s:&EvalSuiteRecord|format!("{} · revision {}",s.name.0,s.revision.as_str());
                    let suite=choices().find(|s|self.comparison_suite.as_ref().is_some_and(|(id,rev)|*id==s.id && *rev==s.revision));
                    egui::ComboBox::from_label("Independent suite")
                        .selected_text(suite.map_or_else(||"Choose a fresh revision".to_owned(),label))
                        .show_ui(ui,|ui|{
                            for s in choices(){
                                ui.selectable_value(&mut self.comparison_suite,Some((s.id.clone(),s.revision.clone())),label(s));
                            }
                        });
                    field(ui,"Qualified adapter route ID",&mut self.adapter_id);
                    let adapter=frame::id(self.adapter_id.trim());
                    let label=if diagnostic {"Run isolated diagnostic"} else {"Run four matched conditions"};
                    if ui.add_enabled(idle && adapter.is_some() && suite.is_some(),egui::Button::new(label)).clicked()
                        && let (Some((suite,revision)),Some(adapter))=(self.comparison_suite.clone(),adapter) {
                        compare=Some(devworks_engine::evals::runs::optimization::InteractionRequest{
                            project:project.clone(),run:run.clone(),suite,revision,adapter,diagnostic});
                    }
                });
                if let Some(request) = compare {
                    self.send(
                        cx,
                        project,
                        Pending::Compare,
                        Command::CompareAdapter(Box::new(request)),
                    );
                    return;
                }
                if matches!(self.pending, Some(Pending::Compare))
                    && ui.button("Cancel adapter comparison").clicked()
                {
                    self.send(
                        cx,
                        project,
                        Pending::Cancel,
                        Command::CancelComparison {
                            project: project.clone(),
                            run,
                        },
                    );
                    return;
                }
            }
            if let Some(result) = value.get("trainingDecision") {
                json_view(ui, "Local training handoff", result);
                if result["status"] == "Qualified for fresh capture"
                    && let Some(dataset) = result["dataset"].as_str().and_then(frame::id)
                    && let Some(run) = frame::id(&self.run_id)
                {
                    ui.label("Use this run’s approved route to draw a scored training example. Choose a local sampler snapshot with policy.json, config.json and tokenizer.json. The same draw number reuses a completed capture. A new number can incur a new charge.");
                    if ui
                        .add_enabled(idle, egui::Button::new("Choose sampler snapshot"))
                        .clicked()
                    {
                        self.sample_dir = cx.dialogs.pick_folder(None);
                    }
                    if let Some(dir) = &self.sample_dir {
                        ui.label(dir.display().to_string());
                        ui.horizontal(|ui| {
                            ui.label("Draw number");
                            ui.add(egui::DragValue::new(&mut self.sample_index));
                            ui.label("Maximum cost in micro-USD");
                            ui.add(
                                egui::DragValue::new(&mut self.sample_spend).range(0..=i64::MAX),
                            );
                        });
                        if ui
                            .add_enabled(idle, egui::Button::new("Capture fresh scored example"))
                            .clicked()
                        {
                            let sample =
                                devworks_engine::evals::runs::optimization::SampleRequest {
                                    project: project.clone(),
                                    run,
                                    dataset,
                                    snapshot: dir.clone(),
                                    retry_index: self.sample_index,
                                    limit_micro_usd: self.sample_spend,
                                };
                            self.send(
                                cx,
                                project,
                                Pending::Inspect,
                                Command::Sample(Box::new(sample)),
                            );
                            return;
                        }
                    }
                }
            }
            let mut decision = None;
            ui.collapsing("Local training permissions", |ui| {
                ui.label("Choose a successful candidate trial from the training history. Approval permits local collection, retention and training on its public fixture, redacted actions, scores and fresh sampler output.");
                let choices = successful_training_trials(value);
                egui::ComboBox::from_label("Training trial")
                    .selected_text(if self.training_trial.is_empty() { "Select a trial" } else { self.training_trial.as_str() })
                    .show_ui(ui, |ui| {
                        for &trial in &choices {
                            ui.selectable_value(&mut self.training_trial, trial.to_owned(), trial);
                        }
                    });
                let valid = choices.contains(&self.training_trial.as_str());
                ui.horizontal(|ui| {
                    if ui.add_enabled(idle && valid, egui::Button::new("Approve example and verify replay")).clicked() {decision = Some(true);}
                    if ui.add_enabled(idle && valid, egui::Button::new("Refuse or revoke example")).clicked() {decision = Some(false);}
                });
            });
            if let (Some(approve), Some(trial), Some(run)) = (
                decision,
                frame::id(self.training_trial.trim()),
                frame::id(&self.run_id),
            ) {
                self.send(
                    cx,
                    project,
                    Pending::Inspect,
                    Command::Training {
                        project: project.clone(),
                        run,
                        trial,
                        approve,
                    },
                );
            } else if running && let Some(run) = frame::id(&self.run_id) {
                if ui
                    .add_enabled(idle, egui::Button::new("Resume one optimization step"))
                    .clicked()
                {
                    self.send(
                        cx,
                        project,
                        Pending::Advance,
                        Command::Advance {
                            project: project.clone(),
                            run,
                        },
                    );
                } else if ui
                    .add_enabled(
                        cx.online().is_ok()
                            && (self.pending.is_none()
                                || matches!(self.pending, Some(Pending::Advance))),
                        egui::Button::new("Cancel optimization"),
                    )
                    .clicked()
                {
                    self.send(
                        cx,
                        project,
                        Pending::Cancel,
                        Command::Cancel {
                            project: project.clone(),
                            run,
                        },
                    );
                }
            }
        }
        if self.empty {
            ui.label("No optimization runs in this project.");
        }
        if self.pending.is_some() {
            ui.spinner();
        }
        if let Some(error) = &self.error {
            ui.colored_label(theme::RED, error);
        }
    }
}

fn successful_training_trials(run: &Value) -> Vec<&str> {
    let mut choices = Vec::new();
    for generation in run["history"].as_array().into_iter().flatten() {
        let Some(scores) = generation["scores"].as_array() else {
            continue;
        };
        for score in scores.iter().skip(1) {
            let (Some(trials), Some(passed)) =
                (score["trials"].as_array(), score["passed"].as_array())
            else {
                continue;
            };
            for (trial, pass) in trials.iter().zip(passed) {
                if pass.as_bool() == Some(true)
                    && let Some(id) = trial.as_str()
                {
                    choices.push(id);
                }
            }
        }
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn reply(run: &str, status: &str) -> Result<TaskOutput, String> {
        Ok(TaskOutput::Optimization(json!({"run":run,"status":status})))
    }

    #[test]
    fn late_advance_cannot_replace_cancellation_or_another_projects_run() {
        let mut panel = Panel {
            ticket: 7,
            pending: Some(Pending::Cancel),
            ..Panel::default()
        };
        panel.apply(7, reply("first", "cancelled"));
        panel.apply(6, reply("first", "running"));
        assert_eq!(panel.run.as_ref().unwrap()["status"], "cancelled");

        panel.clear();
        panel.pending = Some(Pending::Inspect);
        panel.apply(7, reply("first", "running"));
        assert!(panel.run.is_none());
        panel.apply(panel.ticket, reply("second", "running"));
        assert_eq!(panel.run_id, "second");
    }

    #[test]
    fn failed_advance_requires_inspection_before_resuming() {
        let mut panel = Panel {
            pending: Some(Pending::Inspect),
            ..Panel::default()
        };
        panel.apply(0, reply("ongoing", "running"));
        panel.pending = Some(Pending::Advance);
        panel.apply(0, Err("reply lost".into()));
        assert!(panel.run.is_none());
        assert_eq!(panel.run_id, "ongoing");
        assert_eq!(panel.error.as_deref(), Some("reply lost"));
    }

    #[test]
    fn latest_distinguishes_empty_history_from_read_failure() {
        let mut panel = Panel {
            pending: Some(Pending::Inspect),
            ..Panel::default()
        };
        panel.apply(0, Ok(TaskOutput::Optimization(Value::Null)));
        assert!(panel.error.is_none());
        assert!(panel.empty);
    }
}
