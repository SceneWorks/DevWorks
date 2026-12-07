use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use devworks_adapters::local_inference::catalog::{Model, Snapshot};
use devworks_adapters::local_inference::snapshots::{
    Acquisition, MemoryCapacity, SnapshotRow, Status,
};
use devworks_core::ports::storage::{Cancellation, LocalSnapshotState};
use devworks_core::protocol::helpers::ControlEpoch;
use eframe::egui::{self, Ui};

use super::SettingsAction;
use crate::backend::{Client, Reply, TaskOutput};
use crate::settings_ops::SettingsSlot;

pub enum Request {
    Read,
    Check(String),
    Acquire(String, Acquisition),
    Enable(String, bool),
}

#[derive(Clone, Debug)]
pub enum Action {
    Refresh,
    Check(String),
    Download(String),
    Import(String),
    Enable(String, bool),
    Cancel,
}

/// Capture desktop control at the click. The modal picker can keep the request open
/// while the control holder changes or releases its lease.
pub(crate) fn prepare_request(
    action: Action,
    capture: impl FnOnce() -> ControlEpoch,
    pick_folder: impl FnOnce() -> Option<PathBuf>,
) -> Option<(Request, ControlEpoch)> {
    let received = capture();
    let request = match action {
        Action::Refresh => Request::Read,
        Action::Check(identity) => Request::Check(identity),
        Action::Download(identity) => Request::Acquire(identity, Acquisition::Download),
        Action::Import(identity) => Request::Acquire(identity, Acquisition::Import(pick_folder()?)),
        Action::Enable(identity, enabled) => Request::Enable(identity, enabled),
        Action::Cancel => return None,
    };
    Some((request, received))
}

pub enum View {
    Unsupported,
    Available {
        rows: Vec<SnapshotRow>,
        directory: PathBuf,
        capacity: MemoryCapacity,
        message: Option<String>,
    },
}

struct Work {
    identity: Option<String>,
    checking: bool,
    cancellation: Cancellation,
    progress: Arc<AtomicU64>,
}

#[derive(Default)]
pub struct Panel {
    view: Option<View>,
    work: Option<Work>,
    error: Option<String>,
}

impl Panel {
    pub(crate) fn needs_read(&self) -> bool {
        self.view.is_none() && self.work.is_none() && self.error.is_none()
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.work.is_some()
    }

    pub(crate) fn cancel(&self) {
        if let Some(work) = &self.work {
            work.cancellation.cancel();
        }
    }

    pub(crate) fn start(&mut self, client: &mut Client, request: Request, received: ControlEpoch) {
        let checking = matches!(request, Request::Check(_));
        let identity = match &request {
            Request::Acquire(identity, _) => Some(identity.clone()),
            _ => None,
        };
        let label = match &request {
            Request::Read => "Loading local model registrations",
            Request::Check(_) => "Verifying local model files",
            Request::Acquire(_, Acquisition::Download) => "Downloading a local model",
            Request::Acquire(_, Acquisition::Import(_)) => "Importing a local model",
            Request::Enable(_, _) => "Changing local model availability",
        };
        let cancellation = Cancellation::new();
        let progress = Arc::new(AtomicU64::new(0));
        let token = cancellation.clone();
        let counter = progress.clone();
        if client.network_task(SettingsSlot::LocalSnapshots.into(), label, move |backend| {
            backend
                .local_snapshot_settings(request, token, counter, received)
                .map(TaskOutput::LocalSnapshots)
        }) {
            self.error = None;
            self.work = Some(Work {
                identity,
                checking,
                cancellation,
                progress,
            });
        } else {
            self.error = Some("DevWorks could not start the local model request.".into());
        }
    }

    pub(crate) fn apply(&mut self, reply: Reply) {
        self.work = None;
        match reply {
            Reply::Task(Ok(TaskOutput::LocalSnapshots(view))) => self.view = Some(view),
            Reply::Task(Err(error)) => self.error = Some(error),
            _ => self.error = Some("The local model request returned an unexpected reply.".into()),
        }
    }

    pub(crate) fn ui(&self, ui: &mut Ui, online: bool, actions: &mut Vec<SettingsAction>) {
        let mut action = |action| actions.push(SettingsAction::LocalSnapshot(action));
        if let Some(error) = &self.error {
            ui.label(error);
        }
        if let Some(work) = &self.work {
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            ui.horizontal(|ui| {
                ui.label(if work.cancellation.is_cancelled() {
                    "Canceling local model work…"
                } else if work.identity.is_some() {
                    "Installing and verifying snapshot…"
                } else if work.checking {
                    "Checking local model files…"
                } else {
                    "Loading local model status…"
                });
                if (work.identity.is_some() || work.checking)
                    && !work.cancellation.is_cancelled()
                    && ui.button("Cancel").clicked()
                {
                    action(Action::Cancel);
                }
            });
        }
        let Some(view) = &self.view else {
            if online && self.error.is_some() && self.work.is_none() && ui.button("Retry").clicked()
            {
                action(Action::Refresh);
            }
            return;
        };
        let View::Available {
            rows,
            directory,
            capacity,
            message,
        } = view
        else {
            ui.label("This installation has no supported local model runtime.");
            return;
        };
        ui.label(format!("Install location: {}", directory.display()));
        ui.label("Qwen 4 reads its lookup table during generation. Network and slow external drives can reduce performance.");
        if let Some(message) = message {
            ui.label(message);
        }
        let active = online && self.work.is_none();
        let suggested = recommendation(rows, *capacity);
        if suggested.is_none() {
            ui.label(
                if capacity.host_bytes.is_none()
                    || (rows
                        .first()
                        .is_some_and(|r| r.snapshot.estimated_load_floor.device_bytes.is_some())
                        && capacity.device_bytes.is_none())
                {
                    "A memory recommendation needs current hardware capacity."
                } else {
                    "Current available memory is below the estimated load floors."
                },
            );
        }
        if ui
            .add_enabled(active, egui::Button::new("Refresh status"))
            .clicked()
        {
            action(Action::Refresh);
        }
        for row in rows {
            let snapshot = row.snapshot;
            let identity = snapshot.identity.as_str();
            ui.push_id(identity, |ui| {
                ui.separator();
                ui.label(egui::RichText::new(format!("{} {}", snapshot.model.name(), snapshot.build.as_str().to_uppercase())).strong());
                let status = match row.status {
                    Status::NotInstalled => "Not installed",
                    Status::Missing => "Files missing",
                    Status::Invalid => "Files invalid",
                    Status::Ready => "Ready",
                    Status::Disabled => match row.observed {
                        Some(LocalSnapshotState::Missing) => "Disabled · Files missing",
                        Some(LocalSnapshotState::Invalid) => "Disabled · Files invalid",
                        _ => "Disabled",
                    },
                };
                ui.label(if suggested == Some(identity) { format!("{status} · Recommended for current memory") } else { status.to_owned() });
                ui.label(format!("Artifact: {} @ {}", snapshot.artifact.repository, snapshot.artifact.revision));
                ui.label(format!("Original publisher: {} @ {}", snapshot.publisher_source.repository, snapshot.publisher_source.revision));
                ui.label(format!("License: {}", snapshot.license));
                ui.label(format!("Download: {} · Installed files: {}", bytes(snapshot.download_bytes()), bytes(snapshot.installed_bytes())));
                let estimate = snapshot.estimated_load_floor;
                if let Some(device) = estimate.device_bytes {
                    ui.label(format!("Estimated load floor: {} GPU memory and {} system memory", bytes(device), bytes(estimate.host_bytes)));
                } else {
                    ui.label(format!("Estimated load floor: {} unified memory", bytes(estimate.host_bytes)));
                }
                if let Some(observed) = snapshot.memory_qualifications.first() {
                    use devworks_adapters::local_inference::catalog::MemoryScope::*;
                    let scope = match observed.scope {
                        MlxEmulatedHostConversation => "process footprint during a conversation with emulated host capacity",
                        CudaGuardedFreeVramConversation => "dedicated GPU memory during a conversation with guarded free VRAM",
                        MlxResidentConversation => "process footprint during a conversation with the native predictor loaded",
                        CudaResidentConversation => "dedicated GPU memory during a conversation with the native predictor loaded",
                        MlxLoadFootprint => "process footprint during model load",
                        CudaLoadDeviceUsage => "device usage during model load",
                    };
                    ui.label(format!("Measured peak: {} {scope}", bytes(observed.peak_bytes)))
                        .on_hover_text(format!("Published evidence: {}", observed.source.evidence().path));
                }
                if let Some(work) = self.work.as_ref().filter(|w| w.identity.as_deref() == Some(identity)) {
                    let copied = work.progress.load(Ordering::Relaxed);
                    let total = snapshot.installed_bytes();
                    ui.add(egui::ProgressBar::new((copied as f64 / total as f64) as f32).text(format!("{} of {}", bytes(copied), bytes(total))));
                }
                ui.horizontal_wrapped(|ui| {
                    if row.observed != Some(LocalSnapshotState::Ready) {
                        if ui.add_enabled(active, egui::Button::new(if row.enabled.is_some() { "Repair by download" } else { "Download" })).clicked() {
                            action(Action::Download(identity.to_owned()));
                        }
                        if ui.add_enabled(active, egui::Button::new(if row.enabled.is_some() { "Repair by import" } else { "Import folder" })).clicked() {
                            action(Action::Import(identity.to_owned()));
                        }
                    }
                    if row.enabled.is_some()
                        && ui.add_enabled(active, egui::Button::new("Check files")).clicked()
                    {
                        action(Action::Check(identity.to_owned()));
                    }
                    if let Some(enabled) = row.enabled
                        && ui.add_enabled(active, egui::Button::new(if enabled { "Disable" } else { "Enable" })).clicked()
                    {
                        action(Action::Enable(identity.to_owned(), !enabled));
                    }
                });
            });
        }
    }
}

fn bytes(bytes: u64) -> String {
    format!(
        "{:.2} GiB ({bytes} bytes)",
        bytes as f64 / (1u64 << 30) as f64
    )
}

fn recommendation(rows: &[SnapshotRow], capacity: MemoryCapacity) -> Option<&str> {
    let host = capacity.host_bytes?;
    let fits = |snapshot: &&Snapshot| {
        let estimate = snapshot.estimated_load_floor;
        host >= estimate.host_bytes
            && estimate
                .device_bytes
                .is_none_or(|required| capacity.device_bytes.is_some_and(|bytes| bytes >= required))
    };
    let find = |model| {
        rows.iter()
            .map(|r| r.snapshot)
            .rev()
            .filter(|s| s.model == model)
            .find(fits)
    };
    find(Model::Qwen4)
        .or_else(|| find(Model::Qwen38))
        .map(|s| s.identity.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn import_uses_the_click_epoch_even_if_control_is_released_in_the_picker() {
        let current = Cell::new(ControlEpoch::UNKNOWN);
        let folder = PathBuf::from("snapshot");
        let (request, received) = prepare_request(
            Action::Import("chosen".into()),
            || current.get(),
            || {
                current.set(ControlEpoch::QUIET);
                Some(folder.clone())
            },
        )
        .unwrap();
        assert!(
            matches!(request, Request::Acquire(id, Acquisition::Import(path)) if id == "chosen" && path == folder)
        );
        assert_eq!(received, ControlEpoch::UNKNOWN);
        assert!(!received.quiet_through(&current.get()));
    }
}
