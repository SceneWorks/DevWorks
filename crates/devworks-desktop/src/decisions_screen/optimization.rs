//! Exact optimization decisions and subsequent monitoring share a project-scoped review.
use super::{Action, eval_summary, json_view};
use crate::{backend::TaskOutput, decision_ops::DecisionsSlot, screen::Cx, theme};
use devworks_core::protocol::{Id, ProjectId, provider::Digest};
use devworks_engine::evals::runs::optimization::{Command, ReviewAction};
use eframe::egui::{self, Ui};
use serde_json::Value;

pub(crate) const TAB: usize = 3;

#[derive(Default)]
pub(crate) struct Reviews {
    ticket: u64,
    project: Option<ProjectId>,
    loading: bool,
    rows: Vec<Value>,
    selected: Option<Value>,
    requested_run: Option<Id>,
    reason: String,
    accept_override: bool,
    error: Option<String>,
}

impl Reviews {
    pub(crate) fn reset(&mut self) {
        *self = Self {
            ticket: self.ticket.wrapping_add(1),
            ..Self::default()
        };
    }

    pub(crate) fn purge_live(&self, out: &mut crate::project_purge::Live) {
        if !self.reason.is_empty()
            && let Some(project) = &self.project
        {
            out.projects
                .entry(project.0.as_str().into())
                .or_insert_with(|| serde_json::json!({}))["optimizationDecision"] = serde_json::json!({"run":self.selected.as_ref().and_then(|r| r.get("run")),"reason":self.reason,"override":self.accept_override});
        }
    }

    pub(crate) fn remove_project(&mut self, project: &ProjectId) {
        if self.project.as_ref() == Some(project) {
            self.reset();
        }
    }

    pub(crate) fn open(&mut self, project: ProjectId, run: Option<Id>) {
        self.reset();
        self.project = Some(project);
        self.requested_run = run;
    }

    pub(crate) fn load(&mut self, cx: &mut Cx, project: Option<&str>) {
        let project = project.and_then(crate::frame::id).map(ProjectId);
        if self.project != project {
            self.reset();
            self.project = project.clone();
        }
        if !self.loading
            && let Some(project) = project
        {
            self.send(cx, Command::Reviews(project));
        }
    }

    pub(crate) fn send(&mut self, cx: &mut Cx, cmd: Command) {
        let Some(project) = self.project.clone() else {
            return;
        };
        self.ticket = self.ticket.wrapping_add(1);
        self.loading = cx.online().is_ok()
            && cx.client.as_deref_mut().is_some_and(|client| {
                let epoch = client.control_epoch();
                client.task(
                    DecisionsSlot::OptimizationReview(self.ticket).into(),
                    "Reading optimization decision",
                    move |b| {
                        b.optimize(&project, cmd, epoch)
                            .map(TaskOutput::Optimization)
                    },
                )
            });
        if !self.loading {
            self.rows.clear();
            self.error = Some("The optimization review worker is unavailable.".into());
        }
    }

    pub(crate) fn apply(&mut self, ticket: u64, result: Result<TaskOutput, String>) {
        if self.ticket != ticket || !self.loading {
            return;
        }
        self.loading = false;
        let result = result.and_then(|out| {
            let TaskOutput::Optimization(value) = out else {
                return Err("Unexpected optimization review response.".into());
            };
            let project = self
                .project
                .as_ref()
                .ok_or("No review project selected.")?
                .0
                .as_str();
            let valid = |row: &Value| {
                row["project"].as_str() == Some(project)
                    && row["run"].as_str().and_then(crate::frame::id).is_some()
            };
            match value {
                Value::Array(rows) if rows.iter().all(valid) => {
                    self.rows = rows;
                    if let Some(run) = self.requested_run.take() {
                        let row = self
                            .rows
                            .iter()
                            .find(|r| r["run"] == run.as_str())
                            .cloned()
                            .ok_or("This optimization review is unavailable.")?;
                        self.select(row);
                    }
                }
                row if valid(&row) => {
                    self.rows.retain(|other| other["run"] != row["run"]);
                    self.rows.insert(0, row.clone());
                    self.select(row);
                }
                _ => return Err("Invalid optimization review response.".into()),
            }
            Ok(())
        });
        if result.is_err() {
            self.rows.clear();
        }
        self.error = result.err();
    }

    fn select(&mut self, row: Value) {
        self.selected = Some(row);
        self.reason.clear();
        self.accept_override = false;
    }

    pub(crate) fn list(&mut self, ui: &mut Ui) {
        if let Some(error) = &self.error {
            ui.colored_label(theme::RED, error);
        }
        if self.loading {
            ui.spinner();
        }
        if self.project.is_none() {
            ui.label("Select a project to review optimizations.");
        } else if self.rows.is_empty() && !self.loading && self.error.is_none() {
            ui.label("No optimization proposals in this project.");
        }
        let mut chosen = None;
        for row in &self.rows {
            let run = row["run"].as_str().unwrap_or_default();
            let status = row["status"].as_str().unwrap_or("unknown");
            if ui
                .selectable_label(
                    self.selected.as_ref().is_some_and(|s| s["run"] == run),
                    format!("{run} · {status}"),
                )
                .clicked()
            {
                chosen = Some(row.clone());
            }
        }
        if let Some(row) = chosen {
            self.select(row);
        }
    }

    fn command(&self, action: ReviewAction) -> Option<Command> {
        let row = self.selected.as_ref()?;
        let reason = self.reason.trim();
        if reason.is_empty() || reason.len() > 4096 || !self.current(row) {
            return None;
        }
        let override_required = row
            .pointer("/review/overrideRequired")
            .and_then(Value::as_bool);
        let allowed = match &action {
            ReviewAction::Approve => {
                row["status"] == "pending"
                    && row["canApprove"] == true
                    && override_required.is_some_and(|required| !required || self.accept_override)
            }
            ReviewAction::Reject => row["status"] == "pending",
            ReviewAction::Rollback => row["status"] == "active" && row["canRollback"] == true,
        };
        allowed.then_some(())?;
        let accept_override = matches!(&action, ReviewAction::Approve)
            && override_required == Some(true)
            && self.accept_override;
        Some(Command::Decide {
            project: self.project.clone()?,
            run: crate::frame::id(row["run"].as_str()?)?,
            binding: Digest::try_from(row["binding"].as_str()?.to_owned()).ok()?,
            action,
            reason: reason.to_owned(),
            accept_override,
        })
    }

    fn current(&self, row: &Value) -> bool {
        self.rows.iter().any(|r| {
            r["run"] == row["run"]
                && r["binding"] == row["binding"]
                && r["status"] == row["status"]
                && r["canApprove"] == row["canApprove"]
                && r["canRollback"] == row["canRollback"]
        })
    }

    pub(crate) fn detail(&mut self, ui: &mut Ui, online: bool, actions: &mut Vec<Action>) {
        let Some(row) = &self.selected else {
            ui.label("Select an optimization to inspect its revisions and evidence.");
            return;
        };
        ui.strong(format!(
            "{} · {}",
            row["run"].as_str().unwrap_or_default(),
            row["status"].as_str().unwrap_or("unknown")
        ));
        if let Some(reason) = row["reason"].as_str().filter(|s| !s.is_empty()) {
            ui.label(reason);
        }
        if let Some(subject) = row["subject"]["name"].as_str() {
            ui.heading(subject);
        }
        if let Some(hypothesis) = row["candidate"]["hypothesis"].as_str() {
            ui.label(hypothesis);
        }
        let report = &row["report"]["original"]["overall"];
        if let (Some(covered), Some(planned), Some(wins), Some(losses)) = (
            report["covered"].as_u64(),
            report["planned"].as_u64(),
            report["wins"].as_u64(),
            report["losses"].as_u64(),
        ) {
            ui.label(format!("Candidate vs. baseline · {covered} of {planned} cases measured · {wins} wins · {losses} losses"));
        }
        let monitor = &row["monitor"];
        if monitor.is_object() {
            if monitor["confounded"] == true {
                ui.label("Confounding prevents a comparable production measurement.");
            }
            if monitor["regressed"] == true {
                ui.strong("Comparable production outcomes regressed");
            }
            for gap in monitor["limitations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                ui.label(gap);
            }
            let coverage = &monitor["coverage"];
            if let (Some(baseline), Some(candidate)) = (
                coverage["baselineTasks"].as_u64(),
                coverage["candidateTasks"].as_u64(),
            ) {
                ui.label(format!(
                    "Production coverage · {baseline} baseline tasks · {candidate} candidate tasks"
                ));
            }
        } else if row["status"] == "active" {
            ui.label("Awaiting production measurements.");
        }
        for (key, label) in [
            ("subject", "Measured subject"),
            ("baseline", "Baseline revision"),
            ("candidate", "Candidate revision"),
            ("scope", "Effective scope"),
            ("limits", "Limits"),
            ("report", "Qualification and case evidence"),
            ("monitor", "Production monitoring"),
            ("binding", "Reviewed fingerprint"),
            ("decision", "Original decision"),
            ("rollback", "Restore decision"),
        ] {
            if let Some(value) = row.get(key).filter(|v| !v.is_null()) {
                json_view(ui, label, value);
            }
        }
        for result in row["review"]["subjects"].as_array().into_iter().flatten() {
            eval_summary(ui, result);
        }
        if !self.current(row) {
            ui.label("The review has changed. Select the current revision to continue.");
            return;
        }
        let enabled = online && !self.loading;
        if row["status"] == "managed" {
            if let Some(id) = row["managedProposal"].as_str().and_then(crate::frame::id)
                && ui
                    .add_enabled(enabled, egui::Button::new("Review managed installation"))
                    .clicked()
            {
                actions.push(Action::ReviewOptimizationUpdate(id));
            }
            return;
        }
        let pending = row["status"] == "pending";
        if !pending && !(row["status"] == "active" && row["canRollback"] == true) {
            return;
        }
        if pending && row["review"]["overrideRequired"] == true {
            ui.checkbox(
                &mut self.accept_override,
                "Override the recorded evaluation for approval",
            );
        }
        let label = ui.label("Decision reason");
        ui.add(egui::TextEdit::multiline(&mut self.reason).char_limit(4096))
            .labelled_by(label.id);
        if self.reason.trim().len() > 4096 {
            ui.label("Shorten the decision reason to 4,096 UTF-8 bytes or fewer.");
        }
        for (action, caption, visible) in [
            (ReviewAction::Approve, "Approve reviewed revision", pending),
            (ReviewAction::Reject, "Reject proposal", pending),
            (
                ReviewAction::Rollback,
                "Confirm restore of reviewed baseline",
                !pending,
            ),
        ] {
            if visible {
                let cmd = self.command(action);
                if ui
                    .add_enabled(enabled && cmd.is_some(), egui::Button::new(caption))
                    .clicked()
                    && let Some(cmd) = cmd
                {
                    actions.push(Action::Optimization(Box::new(cmd)));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn review(status: &str, revision: char) -> Value {
        json!({
            "run":"optimization-1","project":"project-1","status":status,
            "binding":revision.to_string().repeat(64),"review":{"overrideRequired":true},
            "canApprove":status=="pending","canRollback":status=="active"
        })
    }
    fn loaded(row: Value) -> Reviews {
        let mut state = Reviews::default();
        state.open(
            ProjectId(Id::new("project-1").unwrap()),
            Some(Id::new("optimization-1").unwrap()),
        );
        state.loading = true;
        state.apply(state.ticket, Ok(TaskOutput::Optimization(json!([row]))));
        state
    }

    #[test]
    fn pending_decisions_require_reason_and_bind_override_to_approval_only() {
        let mut state = loaded(review("pending", 'a'));
        assert!(state.command(ReviewAction::Reject).is_none());
        state.reason = "é".repeat(2049);
        assert!(state.command(ReviewAction::Reject).is_none());
        state.reason = "Observed behavior is acceptable in this scope".into();
        assert!(state.command(ReviewAction::Approve).is_none());
        state.accept_override = true;
        let Some(Command::Decide {
            binding,
            accept_override,
            ..
        }) = state.command(ReviewAction::Approve)
        else {
            panic!()
        };
        assert_eq!(binding.as_str(), "a".repeat(64));
        assert!(accept_override);
        assert!(matches!(
            state.command(ReviewAction::Reject),
            Some(Command::Decide {
                accept_override: false,
                ..
            })
        ));
        assert!(state.command(ReviewAction::Rollback).is_none());
    }

    #[test]
    fn edited_revision_blocks_restore_and_keeps_the_reviewed_snapshot() {
        let mut state = loaded(review("active", 'a'));
        state.reason = "Comparable production costs regressed".into();
        assert!(state.command(ReviewAction::Rollback).is_some());
        state.loading = true;
        state.apply(
            state.ticket,
            Ok(TaskOutput::Optimization(json!([review("superseded", 'b')]))),
        );
        assert_eq!(state.selected.as_ref().unwrap()["binding"], "a".repeat(64));
        assert!(state.command(ReviewAction::Rollback).is_none());
    }

    #[test]
    fn project_change_discards_drafts_and_inflight_replies() {
        let mut state = loaded(review("pending", 'a'));
        let old = state.ticket;
        state.reason = "Private decision".into();
        state.open(ProjectId(Id::new("project-2").unwrap()), None);
        state.loading = true;
        state.apply(old, Ok(TaskOutput::Optimization(review("active", 'a'))));
        assert!(state.reason.is_empty() && state.rows.is_empty() && state.selected.is_none());
        state.apply(
            state.ticket,
            Ok(TaskOutput::Optimization(json!([review("pending", 'a')]))),
        );
        assert!(state.error.is_some());
        assert!(state.rows.is_empty());
    }
}
