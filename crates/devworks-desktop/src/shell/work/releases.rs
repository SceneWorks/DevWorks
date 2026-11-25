use super::*;
use devworks_core::operations::{releases, settings};
use devworks_core::protocol::data::{
    DataScope, GitOid, ObjectFormat, PublicationAction, ReleaseCommandRequest,
};
use devworks_core::protocol::provider::ArtifactRef;
use devworks_core::protocol::records::{ArtifactRecord, ReleaseRecord, SettingEntry};
use devworks_core::protocol::results::{DomainDecision, OperationResult};
use devworks_core::protocol::{CommandReply, OperationState, RequestKey, RootId};
use devworks_core::services::releases::BuildArtifactRequest;

#[derive(Default)]
pub(crate) struct ReleasePane {
    artifacts: Vec<ArtifactRecord>,
    next: Option<String>,
    selected: Option<Id>,
    captured: Option<ArtifactRef>,
    build_work: String,
    build_artifact: String,
    version: String,
    repository: String,
    head: String,
    deploy: bool,
    environment: String,
    policy: Option<SettingEntry>,
    prepared: Option<ReleaseRecord>,
    busy: bool,
    error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) enum ReleaseAction {
    Artifacts(String, Option<String>),
    Capture(String, Id, GitOid, RootId, u64),
    Policy(String, Id, bool),
    Submit(String, Box<ReleaseCommandRequest>),
    Inspect(String, Id),
}

pub(crate) fn view(
    ui: &mut Ui,
    project: &str,
    pane: &mut ReleasePane,
    open: bool,
    actions: &mut Vec<Action>,
) {
    ui.heading("Delivery");
    if ui
        .add_enabled(
            open && !pane.busy,
            egui::Button::new("Load release artifacts"),
        )
        .clicked()
    {
        actions.push(Action::Release(ReleaseAction::Artifacts(
            project.into(),
            None,
        )));
    }
    if pane.next.is_some()
        && ui
            .add_enabled(open && !pane.busy, egui::Button::new("Load more artifacts"))
            .clicked()
    {
        actions.push(Action::Release(ReleaseAction::Artifacts(
            project.into(),
            pane.next.clone(),
        )));
    }
    let selected_before = pane.selected.clone();
    let mut changed = false;
    ui.add_enabled_ui(!pane.busy, |ui| {
        let chosen = pane
            .artifacts
            .iter()
            .find(|row| Some(&row.artifact.version_id) == pane.selected.as_ref());
        egui::ComboBox::from_id_salt(("release-artifact", project))
            .selected_text(chosen.map_or_else(
                || {
                    if pane.captured.is_some() {
                        "Captured GitHub Actions artifact"
                    } else {
                        "Select a release artifact"
                    }
                },
                |row| row.name.0.as_str(),
            ))
            .show_ui(ui, |ui| {
                for artifact in &pane.artifacts {
                    changed |= ui
                        .selectable_value(
                            &mut pane.selected,
                            Some(artifact.artifact.version_id.clone()),
                            &artifact.name.0,
                        )
                        .changed();
                }
            });
        if pane.selected != selected_before {
            pane.captured = None;
            let observed = pane
                .artifacts
                .iter()
                .find(|row| Some(&row.artifact.version_id) == pane.selected.as_ref())
                .and_then(|row| row.tested_repository.as_ref());
            pane.repository =
                observed.map_or_else(String::new, |row| row.repository_id.as_str().into());
            pane.head = observed.map_or_else(String::new, |row| row.head.hex.clone());
        }
        changed |= ui
            .add(egui::TextEdit::singleline(&mut pane.repository).hint_text("Repository ID"))
            .changed();
        changed |= ui
            .add(egui::TextEdit::singleline(&mut pane.head).hint_text("Git commit SHA"))
            .changed();
        ui.collapsing("Capture a GitHub Actions artifact", |ui| {
            ui.add(egui::TextEdit::singleline(&mut pane.build_work).hint_text("Completed work ID"));
            ui.add(
                egui::TextEdit::singleline(&mut pane.build_artifact)
                    .hint_text("GitHub Actions artifact ID"),
            );
            let fields = Id::new(pane.repository.trim())
                .ok()
                .zip(Id::new(pane.build_work.trim()).ok())
                .zip(
                    pane.build_artifact
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .filter(|id| *id > 0),
                );
            if ui
                .add_enabled(
                    open && fields.is_some() && pane.head.trim().len() == 40,
                    egui::Button::new("Capture archive"),
                )
                .clicked()
                && let Some(((repository, work), artifact)) = fields
            {
                let revision = GitOid {
                    format: ObjectFormat::Sha1,
                    hex: pane.head.trim().to_owned(),
                };
                actions.push(Action::Release(ReleaseAction::Capture(
                    project.into(),
                    repository,
                    revision,
                    RootId(work),
                    artifact,
                )));
            }
        });
        changed |= ui
            .add(egui::TextEdit::singleline(&mut pane.version).hint_text("Release version"))
            .changed();
        ui.horizontal(|ui| {
            changed |= ui
                .radio_value(&mut pane.deploy, false, "GitHub release")
                .changed();
            changed |= ui
                .radio_value(&mut pane.deploy, true, "Deployment")
                .changed();
        });
        if pane.deploy {
            changed |= ui
                .add(
                    egui::TextEdit::singleline(&mut pane.environment)
                        .hint_text("GitHub environment"),
                )
                .changed();
        }
    });
    if changed {
        pane.policy = None;
        pane.prepared = None;
        pane.error = None;
    }
    if let Some(error) = &pane.error {
        ui.colored_label(ui.visuals().error_fg_color, error);
    }
    if pane.busy {
        ui.spinner();
    }
    let artifact = pane.captured.as_ref().or_else(|| {
        pane.artifacts
            .iter()
            .find(|row| Some(&row.artifact.version_id) == pane.selected.as_ref())
            .map(|row| &row.artifact)
    });
    let Some(artifact) = artifact else {
        return;
    };
    let repository = Id::new(pane.repository.trim()).ok();
    let destination = if pane.deploy {
        Id::new(pane.environment.trim()).ok()
    } else {
        repository.clone()
    };
    let Some(repository) = repository else {
        return;
    };
    let Some(policy) = &pane.policy else {
        if ui
            .add_enabled(
                open && !pane.busy,
                egui::Button::new("Read delivery policy"),
            )
            .clicked()
        {
            actions.push(Action::Release(ReleaseAction::Policy(
                project.into(),
                repository.clone(),
                pane.deploy,
            )));
        }
        return;
    };
    let choice = policy.value.value.0.as_str().unwrap_or("Unavailable");
    let origin = match &policy.source_scope {
        _ if policy.source_repository_id.is_some() => "repository",
        DataScope::Project { .. } => "project",
        DataScope::Workspace => "workspace",
    };
    ui.label(format!(
        "{} · {origin}",
        if choice == "AskMe" { "Ask me" } else { choice }
    ));
    if let Some(record) = &pane.prepared {
        let state = if pane.deploy {
            record.deployment_state
        } else {
            record.state
        };
        ui.label(match state {
            OperationState::ObservedComplete => "Complete",
            OperationState::Failed => "Failed",
            OperationState::OutcomeUnknown => "Awaiting provider verification",
            OperationState::CancelledBeforeDispatch => "Cancelled",
            OperationState::Dispatching
            | OperationState::Preflighted
            | OperationState::RetryPending => "In progress",
            OperationState::IntentRecorded => "Prepared",
            OperationState::NeedsInput => "Needs input",
        });
        if let Some(url) = &record.release_url {
            ui.hyperlink_to("Open GitHub release", &url.0);
        }
        if ui
            .add_enabled(open && !pane.busy, egui::Button::new("Refresh status"))
            .clicked()
        {
            actions.push(Action::Release(ReleaseAction::Inspect(
                project.into(),
                record.id.clone(),
            )));
        }
    }
    let Some(destination_id) = destination else {
        return;
    };
    let action = match (&pane.prepared, pane.deploy) {
        (None, _) => PublicationAction::Prepare,
        (Some(_), true) => PublicationAction::Deploy,
        (Some(_), false) => PublicationAction::Publish,
    };
    let name = match action {
        PublicationAction::Prepare => "Prepare",
        PublicationAction::Publish => "Publish release",
        PublicationAction::Deploy => "Deploy",
    };
    let request = ReleaseCommandRequest {
        protocol: frame::protocol(),
        request_key: RequestKey(Id::new("pending-ui").expect("constant")),
        action,
        repository_id: repository,
        expected_revision: GitOid {
            format: ObjectFormat::Sha1,
            hex: pane.head.trim().to_owned(),
        },
        version: pane.version.trim().to_owned(),
        destination_id,
        artifact: artifact.clone(),
        expected_policy_revision: policy.revision.clone(),
    };
    let can_submit = pane.prepared.as_ref().is_none_or(|record| {
        let state = if pane.deploy {
            record.deployment_state
        } else {
            record.state
        };
        matches!(
            state,
            OperationState::IntentRecorded
                | OperationState::Failed
                | OperationState::CancelledBeforeDispatch
        )
    });
    if ui
        .add_enabled(
            open && !pane.busy
                && can_submit
                && (pane.prepared.is_none() || choice != "Disabled")
                && request.validate().is_ok(),
            egui::Button::new(name),
        )
        .clicked()
    {
        actions.push(Action::Release(ReleaseAction::Submit(
            project.into(),
            Box::new(request),
        )));
    }
}

impl WorkCtl<'_, '_> {
    pub(super) fn release_action(&mut self, action: ReleaseAction) {
        let (project, sent) = match action {
            ReleaseAction::Artifacts(project, cursor) => {
                let scope = project.clone();
                let sent = self.query(
                    WorkSlot::ReleaseArtifacts(project.clone(), cursor.is_some()),
                    "Loading release artifacts",
                    "artifacts.list",
                    move |backend| ops::project_artifacts(backend, &scope, cursor.as_deref()),
                );
                (project, sent)
            }
            ReleaseAction::Capture(project, repository, revision, work, artifact_id) => {
                let sent = Id::new(&project)
                    .ok()
                    .zip(self.cx.client.as_deref_mut())
                    .is_some_and(|(project_id, client)| {
                        let received = client.control_epoch();
                        let request = BuildArtifactRequest {
                            project: ProjectId(project_id),
                            work,
                            repository,
                            expected_revision: revision,
                            artifact_id,
                        };
                        client.network_task(
                            WorkSlot::ReleaseCapture(project.clone()).into(),
                            "Capturing GitHub Actions archive",
                            move |backend| {
                                backend
                                    .capture_release_build(request, received)
                                    .map(TaskOutput::ReleaseArtifact)
                            },
                        )
                    });
                (project, sent)
            }
            ReleaseAction::Policy(project, repository, deploy) => {
                let scope = project.clone();
                let sent = self.query(
                    WorkSlot::ReleasePolicy(project.clone()),
                    "Reading delivery policy",
                    "settings.read_effective",
                    move |backend| {
                        frame::with(backend, frame::Negotiate::Latest, || {
                            let key = if deploy {
                                "delivery.deployment"
                            } else {
                                "delivery.releasePublishing"
                            };
                            Some(In::Settings(settings::Input::ReadEffective(
                                settings::ReadEffectiveInput {
                                    scope: DataScope::Project {
                                        project_id: ProjectId(frame::id(&scope)?),
                                    },
                                    repository_id: Some(repository),
                                    keys: BoundedList(vec![frame::text(key)?]),
                                    page: frame::page(1, None)?,
                                },
                            )))
                        })
                    },
                );
                (project, sent)
            }
            ReleaseAction::Submit(project, mut request) => {
                let op = match request.action {
                    PublicationAction::Prepare => "releases.prepare",
                    PublicationAction::Publish => "releases.publish",
                    PublicationAction::Deploy => "releases.deploy",
                };
                let sent = self.cx.client.as_deref_mut().is_some_and(|client| {
                    let backend = client.backend();
                    let frame = frame::with(backend.as_ref(), frame::Negotiate::Latest, || {
                        request.request_key = frame::request_key(backend.as_ref())?;
                        let request = *request;
                        Some(In::Releases(match request.action {
                            PublicationAction::Prepare => releases::Input::Prepare(request),
                            PublicationAction::Publish => releases::Input::Publish(request),
                            PublicationAction::Deploy => releases::Input::Deploy(request),
                        }))
                    });
                    let slot = WorkSlot::ReleaseCommand(project.clone()).into();
                    if op == "releases.prepare" {
                        client.command(slot, "Preparing delivery action", op, frame)
                    } else {
                        client.confirm_release(slot, op, frame)
                    }
                });
                (project, sent)
            }
            ReleaseAction::Inspect(project, release_id) => {
                let sent = self.query(
                    WorkSlot::ReleaseInspect(project.clone()),
                    "Reading delivery status",
                    "releases.inspect",
                    move |backend| {
                        frame::build(
                            backend,
                            frame::Negotiate::Latest,
                            Some(In::Releases(releases::Input::Inspect(
                                releases::InspectInput { release_id },
                            ))),
                        )
                    },
                );
                (project, sent)
            }
        };
        if sent {
            self.work.releases.entry(project).or_default().busy = true;
        }
    }

    pub(super) fn apply_release(
        &mut self,
        slot: WorkSlot,
        reply: Reply,
    ) -> Option<(WorkSlot, Reply)> {
        let project = match &slot {
            WorkSlot::ReleaseArtifacts(project, _)
            | WorkSlot::ReleaseCapture(project)
            | WorkSlot::ReleasePolicy(project)
            | WorkSlot::ReleaseCommand(project)
            | WorkSlot::ReleaseInspect(project) => project.clone(),
            _ => return Some((slot, reply)),
        };
        let pane = self.work.releases.entry(project).or_default();
        pane.busy = false;
        let outcome = match (slot, reply) {
            (WorkSlot::ReleaseArtifacts(_, more), Reply::Query(reply)) => {
                ops::prompt_artifact_page(reply).map(|(rows, next)| {
                    if !more {
                        pane.artifacts.clear();
                    }
                    pane.artifacts.extend(rows);
                    pane.next = next;
                })
            }
            (WorkSlot::ReleaseCapture(_), Reply::Task(result)) => match result {
                Ok(TaskOutput::ReleaseArtifact(artifact)) => {
                    pane.selected = None;
                    pane.captured = Some(artifact);
                    pane.prepared = None;
                    pane.policy = None;
                    Ok(())
                }
                Err(error) => Err(Failure::Other(error)),
                _ => Err(Failure::Other("Unexpected archive capture result".into())),
            },
            (WorkSlot::ReleasePolicy(_), Reply::Query(reply)) => ops::settings_entries(reply)
                .and_then(|(_, mut entries)| {
                    pane.policy = entries.pop();
                    pane.policy
                        .as_ref()
                        .map(|_| ())
                        .ok_or_else(|| Failure::Other("Delivery policy is unavailable".into()))
                }),
            (WorkSlot::ReleaseCommand(_), Reply::Command(reply)) => {
                if let Ok(CommandReply::Recorded { receipt, .. }) = &reply
                    && matches!(receipt.decision, DomainDecision::Accepted { .. })
                {
                    if let Some(r) = &mut pane.prepared {
                        if pane.deploy {
                            r.deployment_state = OperationState::Dispatching;
                        } else {
                            r.state = OperationState::Dispatching;
                        }
                    }
                    Ok(())
                } else {
                    ops::command_result(reply).and_then(|result| match result {
                        OperationResult::ReleasesPrepare { value }
                        | OperationResult::ReleasesPublish { value }
                        | OperationResult::ReleasesDeploy { value } => {
                            pane.prepared = Some(value);
                            Ok(())
                        }
                        other => Err(ops::unexpected("releases.prepare", &other)),
                    })
                }
            }
            (WorkSlot::ReleaseInspect(_), Reply::Query(reply)) => ops::query_result(reply)
                .and_then(|(result, _)| match result {
                    OperationResult::ReleasesInspect { value } => {
                        pane.prepared = Some(value);
                        Ok(())
                    }
                    other => Err(ops::unexpected("releases.inspect", &other)),
                }),
            (slot, reply) => return Some((slot, reply)),
        };
        pane.error = outcome.err().map(|error| error.describe());
        None
    }
}
