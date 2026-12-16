use super::EvalsSlot;
use crate::{backend::TaskOutput, decisions_screen::json_view, screen::Cx, theme};
use devworks_core::{protocol::ProjectId, services::evals::opportunities::Opportunity};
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

    pub(super) fn ui(&mut self, cx: &mut Cx, ui: &mut Ui, project: &ProjectId) {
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
                        show_opportunity(cx, ui, row);
                    }
                }
                None => {}
            }
        });
    }
}

fn show_opportunity(cx: &mut Cx, ui: &mut Ui, row: &Opportunity) {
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
            ui.label(format!(
                "{} occurrences · {} of {} model attempts priced",
                row.evidence.len(),
                row.priced_attempts,
                row.physical_attempts
            ));
            if row.priced_attempts > 0 {
                let bases = row
                    .evidence
                    .iter()
                    .filter_map(|e| e.cost_basis.as_deref())
                    .collect::<std::collections::BTreeSet<_>>();
                let labels = bases
                    .into_iter()
                    .map(super::economics::cost_basis_label)
                    .collect::<Vec<_>>();
                if !labels.is_empty() {
                    ui.label(format!("Cost basis · {}", labels.join(", ")));
                }
                ui.label(format!(
                    "Known associated attempt cost · ${}.{:06}",
                    row.known_attempt_micro_usd / 1_000_000,
                    row.known_attempt_micro_usd % 1_000_000
                ));
            } else {
                ui.label("Associated attempt cost unavailable");
            }
            ui.label(format!(
                "Recorded result bytes · {}",
                row.observed_result_bytes
            ));
            if let Some(window) = row.observed_window_ms {
                ui.label(format!("Observed task window · {} ms", window));
            }
            ui.label(format!("Opportunity ID · {}", row.id.as_str()));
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
        });
}
