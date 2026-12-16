use super::EvalsSlot;
use crate::{backend::TaskOutput, decisions_screen::json_view, screen::Cx, theme};
use devworks_core::{
    protocol::{Id, ProjectId},
    services::evals::opportunities::Opportunity,
};
use eframe::egui::{self, Ui};

#[derive(Default)]
pub(super) struct Panel {
    generation: u64,
    loading: bool,
    rows: Option<Result<Vec<Opportunity>, String>>,
}

impl Panel {
    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.loading = false;
        self.rows = None;
    }

    pub(super) fn apply(&mut self, generation: u64, result: Result<TaskOutput, String>) {
        if generation != self.generation || !self.loading {
            return;
        }
        self.loading = false;
        self.rows = Some(result.and_then(|output| match output {
            TaskOutput::EvalOpportunities(rows) => Ok(rows),
            _ => Err("Unexpected response to the opportunity search.".into()),
        }));
    }

    pub(super) fn ui(&mut self, cx: &mut Cx, ui: &mut Ui, project: &ProjectId) -> Option<Id> {
        let mut selected = None;
        ui.collapsing("Improvement opportunities", |ui| {
            let online = !self.loading && cx.online().is_ok();
            if ui.add_enabled(online, egui::Button::new("Find recurring work")).clicked() {
                self.clear();
                let project = project.clone();
                let slot = EvalsSlot::ReadOpportunities(self.generation);
                self.loading = cx.task(slot, "Finding recurring work", move |backend| {
                    backend.eval_opportunities(&project).map(TaskOutput::EvalOpportunities)
                });
                if !self.loading {
                    self.rows = Some(Err("The opportunity reader is unavailable.".into()));
                }
            }
            if self.loading {
                ui.spinner();
            }
            match self.rows.as_ref() {
                Some(Err(error)) => { ui.colored_label(theme::RED, error); }
                Some(Ok(rows)) if rows.is_empty() => {
                    ui.label("No qualifying pattern across two distinct tasks in this project.");
                }
                Some(Ok(rows)) => {
                    ui.label("These hypotheses need matched trials to establish savings. Associated model costs can overlap across opportunities.");
                    for row in rows {
                        if show_opportunity(cx, ui, row) { selected = Some(row.id.clone()); }
                    }
                }
                None => {}
            }
        });
        selected
    }
}

fn show_opportunity(cx: &mut Cx, ui: &mut Ui, row: &Opportunity) -> bool {
    let title = format!(
        "{} · {} · {} of {} tasks",
        row.pattern.label(),
        row.capability,
        row.distinct_tasks,
        row.eligible_tasks
    );
    egui::CollapsingHeader::new(title)
        .id_salt(row.id.as_str())
        .show(ui, |ui| {
            if let Some(feedback) = &row.production_feedback {
                ui.label(format!("Production comparison included {} baseline tasks and {} tasks using the approved revision.", feedback.baseline_tasks, feedback.candidate_tasks));
                json_view(ui, "Production comparison scope", &serde_json::json!(feedback));
                return ui.button("Configure optimization for this opportunity").clicked();
            }
            ui.label(format!(
                "{} occurrences · {} of {} model attempts priced",
                row.evidence.len(),
                row.priced_attempts,
                row.physical_attempts
            ));
            if row.costs_by_basis.is_empty() {
                ui.label("Associated attempt cost unavailable");
            }
            for (basis, price) in &row.costs_by_basis {
                ui.label(format!(
                    "{} · ${}.{:06}",
                    super::economics::cost_basis_label(basis),
                    price / 1_000_000,
                    price % 1_000_000
                ));
            }
            ui.label(format!(
                "Recorded result bytes · {}",
                row.observed_result_bytes
            ));
            if let Some(window) = row.observed_window_ms {
                ui.label(format!("Observed task window · {} ms", window));
            }
            ui.label(format!("Opportunity ID · {}", row.id.as_str()));
            let selected = ui
                .button("Configure optimization for this opportunity")
                .clicked();
            for evidence in &row.evidence {
                let grades: Vec<_> = evidence
                    .grades
                    .iter()
                    .map(|(_, grade)| grade.as_str())
                    .collect();
                let outcome = if grades.is_empty() {
                    evidence.outcome.clone()
                } else {
                    grades.join(", ")
                };
                let title = format!(
                    "Task {} · {} · call {}",
                    evidence.task.as_str(),
                    outcome,
                    evidence.sequence
                );
                egui::CollapsingHeader::new(title)
                    .id_salt(evidence.call_entry.as_str())
                    .show(ui, |ui| {
                        json_view(ui, "Recorded evidence", &serde_json::json!(evidence));
                        if ui.button("Open source session").clicked() {
                            cx.open_session(evidence.session.as_str().into());
                        }
                    });
            }
            selected
        })
        .body_returned
        == Some(true)
}
