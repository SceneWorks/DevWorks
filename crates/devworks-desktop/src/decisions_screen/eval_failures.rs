use super::Action;
use devworks_core::{
    protocol::{
        Id, ProjectId,
        provider::Digest,
        records::{EvalSubjectKind, EvalSubjectRef},
        support::BoundedText,
    },
    services::evals::failure_review::{Assessment, CandidateDraft},
};
use devworks_engine::evals::failures::ImprovementDrafts;
use eframe::egui;
use serde_json::Value;

#[derive(Default)]
pub(crate) struct ReviewEditor {
    rationales: [String; 2],
    pub confirmed: [Option<Id>; 2],
    general_name: String,
    general_role: bool,
    project_name: String,
    project_rule: bool,
    edits: [String; 2],
    reasons: [String; 2],
    runs: [String; 2],
    error: Option<String>,
}
impl ReviewEditor {
    pub(crate) fn draw(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        detail: &Value,
        actions: &mut Vec<Action>,
    ) {
        ui.heading("Review recurring failures");
        if let Some(rule) = detail["rule"].as_str() {
            ui.label(rule);
        }
        if let Some(samples) = detail["inspected"].as_array() {
            for (index, sample) in samples.iter().take(2).enumerate() {
                ui.group(|ui| {
                    ui.label(format!("Sample {}", index + 1));
                    ui.monospace(
                        serde_json::to_string_pretty(&sample["selection"]).unwrap_or_default(),
                    );
                    ui.collapsing("Rule and recorded evidence", |ui| {
                        ui.monospace(
                            serde_json::to_string_pretty(&sample["predicate"]).unwrap_or_default(),
                        );
                        ui.monospace(
                            serde_json::to_string_pretty(&sample["source"]).unwrap_or_default(),
                        );
                    });
                    ui.label("Assessment rationale");
                    ui.text_edit_multiline(&mut self.rationales[index]);
                    for (label, assessment) in [
                        ("Confirm observed behavior", Assessment::ObservedBehavior),
                        ("Record grader defect", Assessment::GraderDefect),
                        ("Record uncertainty", Assessment::Unclear),
                    ] {
                        if ui
                            .add_enabled(
                                !self.rationales[index].trim().is_empty(),
                                egui::Button::new(label),
                            )
                            .clicked()
                            && let Ok(digest) =
                                serde_json::from_value::<Digest>(sample["fingerprint"].clone())
                        {
                            actions.push(Action::AssessFailure(
                                id.into(),
                                index,
                                digest,
                                assessment,
                                self.rationales[index].clone(),
                            ));
                        }
                    }
                });
            }
        }
        let [Some(a), Some(b)] = &self.confirmed else {
            return;
        };
        ui.heading("Draft improvements");
        for index in 0..2 {
            ui.group(|ui| {
                if index == 0 {
                    ui.label("General instruction");
                    ui.checkbox(&mut self.general_role, "Role instruction");
                    ui.text_edit_singleline(&mut self.general_name);
                } else {
                    ui.label("Project convention or lesson");
                    ui.checkbox(&mut self.project_rule, "Lesson rule");
                    ui.text_edit_singleline(&mut self.project_name);
                }
                ui.label("Proposed edit");
                ui.text_edit_multiline(&mut self.edits[index]);
                ui.label("Why this scope fits");
                ui.text_edit_multiline(&mut self.reasons[index]);
                ui.label("Validation runs (one project ID and run ID per line)");
                ui.text_edit_multiline(&mut self.runs[index]);
            });
        }
        if let Some(error) = &self.error {
            ui.label(error);
        }
        if ui.button("Create both proposals").clicked() {
            let build = || -> Result<ImprovementDrafts, String> {
                let draft = |kind: EvalSubjectKind, name: &str, index: usize| CandidateDraft {
                    subject: EvalSubjectRef {
                        kind,
                        name: BoundedText(name.trim().into()),
                    },
                    source_id: None,
                    candidate: None,
                    edit: self.edits[index].clone(),
                    rationale: self.reasons[index].clone(),
                };
                let runs = |s: &str| -> Result<Vec<(ProjectId, Id)>, String> {
                    s.lines()
                        .filter(|l| !l.trim().is_empty())
                        .map(|l| {
                            let pair: Vec<_> = l.split_whitespace().collect();
                            let [project, run] = pair.as_slice() else {
                                return Err("Each line needs a project ID and a run ID.".into());
                            };
                            Ok((ProjectId(Id::new(*project)?), Id::new(*run)?))
                        })
                        .collect()
                };
                Ok(ImprovementDrafts {
                    project: serde_json::from_value(detail["project"].clone())
                        .map_err(|_| "Unknown source project")?,
                    reviews: vec![a.clone(), b.clone()],
                    general: draft(
                        if self.general_role {
                            EvalSubjectKind::Role
                        } else {
                            EvalSubjectKind::Skill
                        },
                        &self.general_name,
                        0,
                    ),
                    local: draft(
                        if self.project_rule {
                            EvalSubjectKind::LessonRule
                        } else {
                            EvalSubjectKind::Convention
                        },
                        &self.project_name,
                        1,
                    ),
                    general_validation: runs(&self.runs[0])?,
                    local_validation: runs(&self.runs[1])?,
                })
            };
            match build() {
                Ok(drafts) => actions.push(Action::DraftImprovements(id.into(), Box::new(drafts))),
                Err(e) => self.error = Some(e),
            }
        }
    }
}
