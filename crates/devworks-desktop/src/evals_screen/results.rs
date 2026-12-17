use super::economics;
use crate::{decisions_screen::json_view, widgets};
use devworks_core::protocol::{Id, Revision, provider::Digest, records::*};
use eframe::egui;
use std::collections::BTreeSet;

pub(super) fn outcome_label(outcome: &EvalOutcome) -> &'static str {
    match outcome {
        EvalOutcome::Passed => "Passed",
        EvalOutcome::Failed => "Failed",
        EvalOutcome::Unclear => "Unclear",
        EvalOutcome::NotApplicable => "Not applicable",
        EvalOutcome::EvidenceUnavailable => "Evidence unavailable",
        EvalOutcome::GraderError => "Grader error",
        EvalOutcome::Cancelled => "Cancelled",
        EvalOutcome::BudgetExhausted => "Budget exhausted",
    }
}

pub(super) fn coverage_label(coverage: &EvalCoverage) -> String {
    let rate = coverage
        .pass_rate
        .as_ref()
        .map_or("No pass rate".into(), |rate| {
            format!("{:.1}% passed", rate.get() * 100.0)
        });
    format!(
        "{rate} · {} graded of {} eligible · {} passed · {} failed",
        coverage.graded.get(),
        coverage.eligible.get(),
        coverage.passed.get(),
        coverage.failed.get()
    )
}

struct Summary<'a> {
    id: &'a Id,
    suite: &'a EvalSuiteSnapshot,
    created_at_ms: i64,
    digest: &'a Digest,
    outcome: &'a EvalOutcome,
    coverage: &'a EvalCoverage,
    source: &'static str,
}

impl<'a> From<&'a EvalSuiteResult> for Summary<'a> {
    fn from(result: &'a EvalSuiteResult) -> Self {
        match result {
            EvalSuiteResult::RecordedSession { report } => Self {
                id: &report.id,
                suite: &report.suite,
                created_at_ms: report.created_at_ms.get(),
                digest: &report.measurement_digest,
                outcome: &report.outcome,
                coverage: &report.coverage,
                source: "Session",
            },
            EvalSuiteResult::RecordedMcpCommand { report } => Self {
                id: &report.id,
                suite: &report.suite,
                created_at_ms: report.created_at_ms.get(),
                digest: &report.measurement_digest,
                outcome: &report.outcome,
                coverage: &report.coverage,
                source: "MCP command",
            },
        }
    }
}

pub(super) fn trend(ui: &mut egui::Ui, results: &[EvalSuiteResult]) {
    if results.is_empty() {
        return;
    }
    ui.heading("Latest results by revision");
    ui.label("Latest loaded report for each measurement. Read coverage and source before comparing revisions.");
    let mut seen = BTreeSet::new();
    for summary in results.iter().map(Summary::from) {
        if !seen.insert((
            summary.suite.revision.get(),
            summary.source,
            summary.digest.as_str(),
        )) {
            continue;
        }
        ui.push_id(summary.id.as_str(), |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!(
                    "Revision {} · {} · {}",
                    summary.suite.revision.as_str(),
                    summary.source,
                    outcome_label(summary.outcome)
                ));
                ui.label(coverage_label(summary.coverage));
                if let Some(rate) = &summary.coverage.pass_rate {
                    ui.add(egui::ProgressBar::new(rate.get() as f32).desired_width(100.0));
                }
            });
            ui.label(format!(
                "{} · measurement {}",
                widgets::local_time(summary.created_at_ms),
                summary.digest.as_str()
            ));
        });
    }
}

pub(super) enum EvidenceAction {
    OpenSession(Id),
    ReadTaskEconomics(Id),
    AcceptException {
        suite: Id,
        expected: Revision,
        check: Id,
        matched: EvalStepSource,
    },
}

pub(super) fn report(
    ui: &mut egui::Ui,
    result: &EvalSuiteResult,
    suite: &EvalSuiteRecord,
    current: &EvalSuiteRecord,
    related: Option<&EvalSuiteExceptionOverlay>,
    economics: &economics::Details,
    online: bool,
) -> Option<EvidenceAction> {
    let summary = Summary::from(result);
    let mut action = None;
    ui.push_id(summary.id.as_str(), |ui| {
        ui.collapsing(
            format!(
                "{} · revision {} · {} · {}",
                widgets::local_time(summary.created_at_ms),
                summary.suite.revision.as_str(),
                summary.source,
                outcome_label(summary.outcome),
            ),
            |ui| {
                ui.label(coverage_label(summary.coverage));
                ui.label(format!("Report {}", summary.id.as_str()));
                json_view(ui, "Measurement used for this report", summary.suite);
                for reason in &summary.coverage.ungraded_reasons.0 {
                    ui.label(format!(
                        "{} · {}",
                        outcome_label(&reason.outcome),
                        reason.count.get()
                    ));
                }
                match result {
                    EvalSuiteResult::RecordedSession { report } => {
                        ui.label(format!(
                            "Recorded session {} · revision {} · transcript through entry {}",
                            report.session_id.as_str(),
                            report.session_revision.as_str(),
                            report.session_sequence.get()
                        ));
                        if ui.button("Open recorded session").clicked() {
                            action = Some(EvidenceAction::OpenSession(report.session_id.clone()));
                        }
                        if let Some(selected) = economics.ui(ui, &report.id, online) {
                            action = Some(selected);
                        }
                        for run in &report.runs.0 {
                            for (i, row) in run.instances.0.iter().enumerate() {
                                ui.push_id(i, |ui| {
                                    instance(
                                        ui,
                                        row,
                                        &report.suite,
                                        suite,
                                        current,
                                        related,
                                        &mut action,
                                    );
                                });
                            }
                        }
                    }
                    EvalSuiteResult::RecordedMcpCommand { report } => {
                        ui.label(format!(
                            "Incoming MCP command {} · event {}",
                            report.source.command_id.as_str(),
                            report.source.event_id.as_str()
                        ));
                        json_view(ui, "Recorded command identity", &report.source);
                        for (i, row) in report.run.instances.0.iter().enumerate() {
                            ui.push_id(i, |ui| {
                                instance(
                                    ui,
                                    row,
                                    &report.suite,
                                    suite,
                                    current,
                                    related,
                                    &mut action,
                                );
                            });
                        }
                    }
                }
            },
        );
    });
    action
}

fn same_check(checks: &[EvalDeterministicCheck], measured: &EvalSuiteSnapshot, id: &Id) -> bool {
    let find = |checks: &[EvalDeterministicCheck]| {
        checks
            .iter()
            .find(|check| check.id == *id)
            .and_then(|check| serde_json::to_value(check).ok())
    };
    find(&measured.checks.0).is_some_and(|check| find(checks).as_ref() == Some(&check))
}

fn matches_source(a: &EvalStepSource, b: &EvalStepSource) -> bool {
    a.session_id == b.session_id
        && a.sequence == b.sequence
        && a.entry_id == b.entry_id
        && a.kind.0 == b.kind.0
}

#[allow(
    clippy::too_many_arguments,
    reason = "An exact instance links measured and current suite revisions"
)]
fn instance(
    ui: &mut egui::Ui,
    row: &EvalInstanceResult,
    measured: &EvalSuiteSnapshot,
    suite: &EvalSuiteRecord,
    current: &EvalSuiteRecord,
    related: Option<&EvalSuiteExceptionOverlay>,
    action: &mut Option<EvidenceAction>,
) {
    ui.collapsing(
        format!(
            "{} · {}",
            row.check_id.as_str(),
            outcome_label(&row.outcome)
        ),
        |ui| {
            ui.label(&row.detail.0);
            ui.label(coverage_label(&row.coverage));
            json_view(ui, "Recorded revision attribution", &row.revision);
            if let Some(value) = &row.observed_value {
                json_view(ui, "Observed evidence", value);
            }
            let Some(source) = &row.source else {
                return;
            };
            ui.label(format!(
                "{} · entry {} · sequence {}",
                source.kind.0,
                source.entry_id.as_str(),
                source.sequence.get()
            ));
            if !matches!(source.kind.0.as_str(), "IncomingMcpCommand" | "McpCommand")
                && ui.button("Open source session").clicked()
            {
                *action = Some(EvidenceAction::OpenSession(source.session_id.clone()));
            }
            let compatible_overlay = related.filter(|overlay| {
                overlay.source_revision == measured.revision
                    && same_check(&overlay.checks.0, measured, &row.check_id)
            });
            let matches = |exception: &&EvalAcceptedException| {
                exception.check_id == row.check_id
                    && matches_source(&exception.matched_instance, source)
            };
            let from_overlay = compatible_overlay.and_then(|overlay| {
                overlay
                    .exceptions
                    .0
                    .iter()
                    .find(matches)
                    .map(|exception| (&overlay.suite_revision, exception))
            });
            let reviewed = from_overlay.or_else(|| {
                [current, suite].into_iter().find_map(|record| {
                    same_check(&record.checks.0, measured, &row.check_id)
                        .then(|| {
                            record
                                .exceptions
                                .0
                                .iter()
                                .find(matches)
                                .map(|exception| (&record.revision, exception))
                        })
                        .flatten()
                })
            });
            if let Some((revision, exception)) = reviewed {
                ui.label(format!(
                    "Accepted exception · revision {} · {}",
                    revision.as_str(),
                    exception.approver.0.as_str()
                ));
                ui.label(&exception.reason.0);
            } else if matches!(row.outcome, EvalOutcome::Failed) {
                let target = match compatible_overlay {
                    Some(overlay) => Some((&overlay.suite_id, &overlay.latest_revision)),
                    None if related.is_none()
                        && current.active_revision.as_ref() == Some(&current.revision)
                        && same_check(&current.checks.0, measured, &row.check_id) =>
                    {
                        Some((&current.id, &current.latest_revision))
                    }
                    None => None,
                };
                if let Some((suite, expected)) = target
                    && ui.button("Review exception").clicked()
                {
                    *action = Some(EvidenceAction::AcceptException {
                        suite: suite.clone(),
                        expected: expected.clone(),
                        check: row.check_id.clone(),
                        matched: source.clone(),
                    });
                }
            }
        },
    );
}
