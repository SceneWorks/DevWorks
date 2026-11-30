//! The Current tab reads the same native lists as Approvals, work, Agents and notifications.
use super::ChatAction;
use crate::backend::Backend;
use crate::decision_ops;
use crate::ops::{self, Failure};
use crate::widgets::{self, ViewState};
use crate::work_ops::{self, Family};
use devworks_core::protocol::data::DataScope;
use devworks_core::protocol::records::{LifeState, ProjectRecord};
use devworks_core::services::work::workflow::{IN_PROGRESS, IN_REVIEW};
use eframe::egui::Ui;
use std::collections::{HashMap, HashSet};

type Rows = Result<Vec<Row>, String>;
// The list operations accept 128 status IDs in a single request.
const STATUS_IDS_PER_QUERY: usize = 128;

pub struct Summary {
    needs_you: Rows,
    working: Rows,
    completed: Rows,
}

struct Row {
    project: String,
    title: String,
    action: ChatAction,
}

pub(crate) fn load(backend: &dyn Backend) -> Result<Summary, String> {
    let projects = pages(|cursor| {
        ops::projects(backend.query("projects.list", &ops::projects_list(backend, None, cursor)))
            .map(|page| (page.items, page.next))
    })?;
    let names: HashMap<&str, &str> = projects
        .iter()
        .map(|project| (project.id.0.as_str(), project.name.0.as_str()))
        .collect();

    Ok(Summary {
        needs_you: approvals(backend, &names),
        working: working(backend, &projects),
        completed: completions(backend, &names),
    })
}

fn pages<T>(
    mut read: impl FnMut(Option<&str>) -> Result<(Vec<T>, Option<String>), Failure>,
) -> Result<Vec<T>, String> {
    let mut rows = Vec::new();
    let mut cursor = None;
    let mut seen = HashSet::new();
    loop {
        let (items, next) = read(cursor.as_deref()).map_err(|error| error.describe())?;
        rows.extend(items);
        let Some(next) = next else { return Ok(rows) };
        if !seen.insert(next.clone()) {
            return Err("The list repeated a continuation cursor. Try again.".into());
        }
        cursor = Some(next);
    }
}

fn approvals(backend: &dyn Backend, names: &HashMap<&str, &str>) -> Rows {
    let approvals = pages(|cursor| {
        decision_ops::approvals(backend.query(
            "approvals.list",
            &decision_ops::query(
                backend,
                decision_ops::approvals_list(None, Some("Pending"), cursor),
            ),
        ))
    })?;
    let mut seen = HashSet::new();
    Ok(approvals
        .into_iter()
        .filter_map(|approval| {
            let project = match approval.scope? {
                DataScope::Workspace => "Workspace",
                DataScope::Project { project_id } => names.get(project_id.0.as_str()).copied()?,
            };
            let id = approval.id.as_str().to_owned();
            seen.insert(id.clone()).then(|| Row {
                project: project.to_owned(),
                title: approval.summary.0,
                action: ChatAction::OpenCurrentApproval(id),
            })
        })
        .collect())
}

fn working(backend: &dyn Backend, projects: &[ProjectRecord]) -> Rows {
    let mut rows = Vec::new();
    for project in projects
        .iter()
        .filter(|p| matches!(p.lifecycle, LifeState::Active))
    {
        let id = project.id.0.as_str();
        let statuses = pages(|cursor| {
            work_ops::workflow_page(backend.query(
                "workflows.list",
                &work_ops::workflow_summary(backend, id, cursor),
            ))
        })?;
        let active: Vec<_> = statuses
            .into_iter()
            .filter(|status| matches!(status.category.0.as_str(), IN_PROGRESS | IN_REVIEW))
            .map(|status| status.id)
            .collect();
        let mut work_titles = HashMap::new();
        for active in active.chunks(STATUS_IDS_PER_QUERY) {
            for (operation, family) in [
                ("features.list", Family::Features),
                ("issues.list", Family::Issues),
            ] {
                for work in pages(|cursor| {
                    work_ops::work_page(backend.query(
                        operation,
                        &work_ops::work_list_by_status(backend, family, id, active, cursor),
                    ))
                })? {
                    if work_titles
                        .insert(work.id.clone(), work.title.0.clone())
                        .is_none()
                    {
                        rows.push(Row {
                            project: project.name.0.clone(),
                            title: work.title.0,
                            action: ChatAction::OpenCurrentWork(work.id.as_str().to_owned()),
                        });
                    }
                }
            }
        }
        let mut seen = HashSet::new();
        for agent in pages(|cursor| {
            ops::agents_page(
                backend.query("agents.list", &ops::agents_list(backend, id, true, cursor)),
            )
            .map(|page| (page.items, page.next))
        })? {
            if !seen.insert(agent.assignment_id.clone()) {
                continue;
            }
            let kind = crate::agents_screen::kind(&agent);
            let state = crate::agents_screen::state_label(&agent.state);
            let mut title = format!("{kind} {} · {state}", agent.role_id.as_str());
            if let Some(work) = work_titles.get(&agent.work_id.0) {
                title = format!("{title} · {work}");
            }
            rows.push(Row {
                project: project.name.0.clone(),
                title,
                action: ChatAction::OpenCurrentAgent {
                    project: id.to_owned(),
                    assignment: agent.assignment_id.0.as_str().to_owned(),
                },
            });
        }
    }
    Ok(rows)
}

fn completions(backend: &dyn Backend, names: &HashMap<&str, &str>) -> Rows {
    // The first page is newest first and includes notices already dismissed from the overlay.
    let (notices, _) = decision_ops::notifications(backend.query(
        "notifications.list",
        &decision_ops::query(backend, decision_ops::completion_list(false, None)),
    ))
    .map_err(|error| error.describe())?;
    Ok(notices
        .into_iter()
        .filter_map(|notice| {
            let project = names.get(notice.project_id?.0.as_str())?;
            Some(Row {
                project: (*project).to_owned(),
                title: notice.title.0,
                action: ChatAction::OpenCurrentWork(notice.root_id?.0.as_str().to_owned()),
            })
        })
        .collect())
}

pub(crate) fn show(
    ui: &mut Ui,
    summary: Option<&Result<Box<Summary>, String>>,
    online: Result<(), &str>,
    actions: &mut Vec<ChatAction>,
) {
    widgets::caption(ui, "Across all projects");
    if let Err(reason) = online {
        widgets::state_block(
            ui,
            &ViewState::Offline {
                reason: reason.to_owned(),
            },
        );
        return;
    }
    let summary = match summary {
        Some(Ok(summary)) => summary,
        Some(Err(error)) => {
            failed(ui, "current work", error, actions);
            return;
        }
        None => {
            widgets::caption(ui, "Loading current work…");
            return;
        }
    };
    for (heading, what, empty, section) in [
        (
            "Needs you",
            "approvals",
            "No decisions or approvals are waiting.",
            &summary.needs_you,
        ),
        (
            "Working",
            "active work",
            "No work is in progress.",
            &summary.working,
        ),
        (
            "Recently completed",
            "recent completions",
            "No verified completions yet.",
            &summary.completed,
        ),
    ] {
        ui.add_space(6.0);
        ui.strong(heading);
        match section {
            Err(error) => failed(ui, what, error, actions),
            Ok(rows) if rows.is_empty() => widgets::caption(ui, empty),
            Ok(rows) => {
                for row in rows {
                    ui.group(|ui| {
                        widgets::caption(ui, &row.project);
                        if ui.link(&row.title).clicked() {
                            actions.push(row.action.clone());
                        }
                    });
                }
            }
        }
    }
}

fn failed(ui: &mut Ui, what: &str, error: &str, actions: &mut Vec<ChatAction>) {
    if widgets::state_block(
        ui,
        &ViewState::Failed {
            what: what.to_owned(),
            error: error.to_owned(),
        },
    ) == widgets::StateAction::Retry
    {
        actions.push(ChatAction::ReloadCurrent);
    }
}
