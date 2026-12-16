use super::{EvalsSlot, results::EvidenceAction};
use crate::{backend::TaskOutput, decisions_screen::json_view, frame, theme};
use devworks_core::{ports::usage::CostClassification, protocol::Id};
use eframe::egui::{self, Ui};
use serde_json::Value;
use std::{collections::HashMap, fmt::Display};

pub(super) enum Detail {
    Loading,
    Loaded(Value),
    Failed(String),
}

impl Detail {
    pub(super) fn from_result(result: Result<TaskOutput, String>) -> Self {
        match result {
            Ok(TaskOutput::EvalTaskEconomics(value)) => Self::Loaded(value),
            Ok(_) => Self::Failed("The cost response did not match the request.".into()),
            Err(error) => Self::Failed(error),
        }
    }
}

/// Each report has its own detail pane within the current results scope.
#[derive(Default)]
pub(super) struct Details {
    generation: u64,
    by_report: HashMap<Id, Detail>,
}

impl Details {
    pub(super) fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.by_report.clear();
    }

    pub(super) fn request(&mut self, report: Id, submit: impl FnOnce(EvalsSlot) -> bool) {
        if matches!(
            self.by_report.get(&report),
            Some(Detail::Loading | Detail::Loaded(_))
        ) {
            return;
        }
        let slot = EvalsSlot::ReadTaskEconomics(self.generation, report.clone());
        let detail = if submit(slot) {
            Detail::Loading
        } else {
            Detail::Failed("The whole-task report reader is unavailable.".into())
        };
        self.by_report.insert(report, detail);
    }

    pub(super) fn apply(
        &mut self,
        generation: u64,
        report: &Id,
        result: Result<TaskOutput, String>,
    ) {
        if generation != self.generation
            || !matches!(self.by_report.get(report), Some(Detail::Loading))
        {
            return;
        }
        self.by_report
            .insert(report.clone(), Detail::from_result(result));
    }

    pub(super) fn ui(&self, ui: &mut Ui, report: &Id, online: bool) -> Option<EvidenceAction> {
        match self.by_report.get(report) {
            Some(Detail::Loading) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Reading whole-task quality and cost");
                });
                None
            }
            Some(Detail::Loaded(value)) => {
                egui::CollapsingHeader::new("Whole-task quality and cost")
                    .default_open(true)
                    .show(ui, |ui| show(ui, value))
                    .body_returned
                    .flatten()
            }
            detail => {
                let label = if let Some(Detail::Failed(error)) = detail {
                    ui.colored_label(theme::RED, error);
                    "Retry whole-task report"
                } else {
                    "Show whole-task quality and cost"
                };
                ui.add_enabled(online, egui::Button::new(label))
                    .clicked()
                    .then(|| EvidenceAction::ReadTaskEconomics(report.clone()))
            }
        }
    }
}

fn field(ui: &mut Ui, label: &str, value: Option<impl Display>) {
    if let Some(value) = value {
        ui.label(format!("{label} · {value}"));
    } else {
        ui.label(format!("{label} · Unavailable"));
    }
}

fn usd(value: &Value) -> Option<String> {
    let micro = value.as_u64()?;
    Some(format!("${}.{:06}", micro / 1_000_000, micro % 1_000_000))
}

fn cost_label(value: &Value) -> Option<&str> {
    Some(cost_basis_label(value.as_str()?))
}

pub(super) fn cost_basis_label(value: &str) -> &str {
    match CostClassification::parse(value) {
        Some(CostClassification::ReportedCharge) => "Reported charge",
        Some(CostClassification::ConfiguredEstimate) => "Estimate from configured rates",
        Some(CostClassification::OfficialEstimate) => "Estimate from official rates",
        Some(CostClassification::SubscriptionApiEquivalent) => "Estimated API equivalent",
        Some(CostClassification::LocalFree) => "Local, no provider charge",
        Some(CostClassification::Untracked) => "Untracked",
        None => value,
    }
}

fn show(ui: &mut Ui, value: &Value) -> Option<EvidenceAction> {
    field(ui, "Task", value["taskId"].as_str());
    let totals = &value["totals"];
    ui.horizontal_wrapped(|ui| {
        for (label, key) in [
            ("Model calls", "calls"),
            ("Priced model calls", "pricedCalls"),
            ("Tool calls", "tools"),
            ("Input tokens", "inputTokens"),
            ("Output tokens", "outputTokens"),
            ("Cache read tokens", "cacheReadTokens"),
            ("Cache write tokens", "cacheWriteTokens"),
        ] {
            field(ui, label, totals[key].as_u64());
        }
    });
    ui.horizontal_wrapped(|ui| {
        field(
            ui,
            "Elapsed time",
            totals["elapsedMs"].as_u64().map(seconds),
        );
        field(
            ui,
            "Local inference time",
            totals["localInferenceMs"].as_u64().map(seconds),
        );
    });
    let economics = &value["economics"];
    field(
        ui,
        "Total priced cost (USD)",
        usd(&totals["pricedMicroUsd"]),
    );
    field(ui, "Cost basis", cost_label(&totals["priceBasis"]));
    for (label, key) in [
        ("Task execution cost (USD)", "actorMicroUsd"),
        ("Recovery cost (USD)", "recoveryMicroUsd"),
        ("Optimization expense (USD)", "optimizationMicroUsd"),
        ("Judging expense (USD)", "judgingMicroUsd"),
    ] {
        field(ui, label, usd(&economics[key]));
    }
    let cost_per_success = usd(&economics["costPerSuccessMicroUsd"]).or_else(|| {
        matches!(
            value["outcome"].as_str(),
            Some("failed" | "budget_exhausted")
        )
        .then(|| "Unavailable (zero successes)".into())
    });
    field(ui, "Cost per success (USD)", cost_per_success);
    field(
        ui,
        "Estimated break-even tasks",
        economics["breakEvenTasks"].as_f64(),
    );
    field(
        ui,
        "Estimated break-even days",
        economics["breakEvenDays"].as_f64(),
    );
    if let Some(gaps) = value["gaps"].as_array().filter(|gaps| !gaps.is_empty()) {
        ui.strong("Coverage gaps");
        for gap in gaps.iter().filter_map(Value::as_str) {
            ui.label(gap);
        }
    }
    json_view(ui, "Recorded report coverage", &value["coverage"]);
    json_view(ui, "Whole-task totals", totals);
    json_view(ui, "Cost breakdown", economics);

    let mut action = None;
    if let Some(attempts) = value["attempts"].as_array() {
        ui.collapsing(format!("Physical attempts ({})", attempts.len()), |ui| {
            for (index, attempt) in attempts.iter().enumerate() {
                ui.push_id(index, |ui| {
                    let purpose = attempt["purpose"].as_str().unwrap_or("Model call");
                    let id = attempt["attemptId"].as_str().unwrap_or("Unknown attempt");
                    let state = attempt["state"].as_str().unwrap_or("Unknown state");
                    ui.collapsing(format!("{purpose} · {state} · {id}"), |ui| {
                        field(ui, "Model", attempt["modelId"].as_str());
                        field(ui, "Role", attempt["role"].as_str());
                        field(
                            ui,
                            "Cost classification",
                            cost_label(&attempt["costClassification"]),
                        );
                        let label = if attempt["monetaryComplete"].as_bool() == Some(false) {
                            "Partial priced attempt cost (USD)"
                        } else {
                            "Priced attempt cost (USD)"
                        };
                        field(ui, label, usd(&attempt["pricedMicroUsd"]));
                        if let Some(session) = attempt["sessionId"].as_str().and_then(frame::id)
                            && ui.button("Open attempt session").clicked()
                        {
                            action = Some(EvidenceAction::OpenSession(session));
                        }
                        json_view(ui, "Recorded attempt evidence", attempt);
                    });
                });
            }
        });
    }
    action
}

fn seconds(ms: u64) -> String {
    format!("{}.{:03} s", ms / 1000, ms % 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_retries_after_error_and_ignores_reply_for_replaced_results() {
        let mut details = Details::default();
        let report = frame::id("session-report").unwrap();
        details.request(report.clone(), |slot| {
            assert_eq!(slot, EvalsSlot::ReadTaskEconomics(0, report.clone()));
            true
        });
        details.request(report.clone(), |_| panic!("duplicate request"));
        details.apply(0, &report, Err("offline".into()));
        assert!(matches!(
            details.by_report.get(&report),
            Some(Detail::Failed(error)) if error == "offline"
        ));

        details.request(report.clone(), |_| true);
        details.clear();
        details.request(report.clone(), |slot| {
            assert_eq!(slot, EvalsSlot::ReadTaskEconomics(1, report.clone()));
            true
        });
        details.apply(0, &report, Err("stale".into()));
        assert!(matches!(
            details.by_report.get(&report),
            Some(Detail::Loading)
        ));

        let value = json!({"taskId": "root-session", "attempts": [{"attemptId": "a"}]});
        details.apply(1, &report, Ok(TaskOutput::EvalTaskEconomics(value.clone())));
        assert!(matches!(
            details.by_report.get(&report),
            Some(Detail::Loaded(loaded)) if loaded == &value
        ));
    }

    #[test]
    fn money_preserves_zero_and_missing_costs() {
        assert_eq!(usd(&json!(0)).as_deref(), Some("$0.000000"));
        assert_eq!(usd(&json!(1_200_001)).as_deref(), Some("$1.200001"));
        assert_eq!(usd(&Value::Null), None);
    }
}
