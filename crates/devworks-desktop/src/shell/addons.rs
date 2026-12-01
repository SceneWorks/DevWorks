//! Add-ons requests and replies: the `addons.*` use cases agent tools reach, the bundle
//! download or file save that precedes an install, and the runtime and index discovery behind
//! the screen. Every lifecycle change is one framed command with its exact frame kept.
use crate::addons::{self as a, AddonsAction, AddonsScreen};
use crate::addons_ops::AddonsSlot;
use crate::attachments;
use crate::backend::{Reply, TaskOutput, Unresolved, is_unknown};
use crate::memory::RouteMemory;
use crate::ops;
use crate::paged::{Applied, Fetch, Page};
use crate::route::Route;
use crate::screen::{Cx, Screen, ScreenContext, ScreenId, controller};
use devworks_core::protocol::results::OperationResult;
use eframe::egui::Ui;

controller!(AddonsCtl, addons: AddonsScreen);

impl Screen for AddonsScreen {
    type Slot = AddonsSlot;
    const ID: ScreenId = ScreenId::AddOns;
    fn load(&mut self, cx: &mut Cx, _route: Route) {
        let mut ctl = AddonsCtl { addons: self, cx };
        ctl.load_addons();
        ctl.discover();
    }
    fn refresh(&mut self, _cx: &mut Cx, _route: Route) {}
    fn apply(&mut self, cx: &mut Cx, slot: AddonsSlot, reply: Reply) {
        if let Some((slot, reply)) = (AddonsCtl { addons: self, cx }).apply_addons(slot, reply) {
            cx.unhandled(&slot, reply);
        }
    }
    fn ui(&mut self, cx: &mut Cx, _route: Route, ui: &mut Ui) {
        let online = cx.online().map_err(str::to_owned);
        let mut actions = Vec::new();
        AddonsScreen::ui(
            self,
            ui,
            online.as_ref().map(|_| ()).map_err(String::as_str),
            &mut actions,
        );
        AddonsCtl { addons: self, cx }.addons_actions(actions);
    }
    fn restore_in_flight(&mut self, _slot: &AddonsSlot, _u: &Unresolved) {
        self.busy = true;
    }
    fn context(&self, _route: Route, mem: &RouteMemory) -> ScreenContext {
        ScreenContext {
            tab: mem.tab,
            selection: self.selected.clone(),
        }
    }
}

impl AddonsCtl<'_, '_> {
    /// Loads the whole catalog, following its pages (see the `AddonsList` reply).
    fn load_addons(&mut self) {
        self.addons.catalog.error = None;
        let fetch = self.addons.catalog.reload_up_to(a::CATALOG_PAGES);
        self.send_catalog(fetch);
    }
    fn send_catalog(&mut self, fetch: Fetch) {
        self.cx.paged(
            &mut self.addons.catalog,
            fetch,
            AddonsSlot::AddonsList,
            "Loading add-ons",
            "addons.catalog",
            a::catalog_frame,
        );
    }
    /// Checks the runtimes and refreshes the package indexes.
    fn discover(&mut self) {
        if let Some(c) = self.client.as_deref_mut() {
            c.network_task(
                AddonsSlot::AddonsDiscovery.into(),
                "Checking runtimes and package indexes",
                |b| b.refresh_packages().map(|()| TaskOutput::Refreshed),
            );
        }
    }
    /// Loads a package's logs from the start, following their pages to the end.
    fn load_addon_logs(&mut self, package: String) {
        let fetch = self
            .addons
            .logs
            .entry(package.clone())
            // Only the newest entries are kept, as each page arrives.
            .or_insert_with(|| crate::paged::Paged::default().keeping_last(a::LOGS_KEPT))
            .reload_all();
        self.send_logs(package, fetch);
    }
    fn send_logs(&mut self, package: String, fetch: Fetch) {
        let p = package.clone();
        if let Some(log) = self.addons.logs.get_mut(&package) {
            self.cx.paged(
                log,
                fetch,
                AddonsSlot::AddonsLogs(package),
                "Loading add-on logs",
                "addons.logs",
                move |b, cursor| a::logs_frame(b, &p, cursor),
            );
        }
    }
    fn load_invocation(&mut self) {
        if let Some(invocation) = &self.addons.invocation {
            let operation = invocation.operation_id.clone();
            let slot = AddonsSlot::Invocation(operation.clone());
            if !self.cx.pending(&slot) {
                self.cx.query(
                    slot,
                    "Reading package action status",
                    "addons.invocation",
                    move |backend| a::invocation_frame(backend, operation),
                );
            }
        }
    }
    fn addons_actions(&mut self, actions: Vec<AddonsAction>) {
        for action in actions {
            let registry = self.addons.registry_revision;
            let lifecycle = match action {
                AddonsAction::Refresh => {
                    self.load_addons();
                    None
                }
                AddonsAction::Discover => {
                    self.discover();
                    None
                }
                AddonsAction::InstallOffer {
                    package,
                    digest,
                    update,
                } => {
                    if let Some(c) = self.client.as_deref_mut() {
                        self.addons.busy = c.network_task(
                            AddonsSlot::AddonsSave {
                                update: update.then_some(package.clone()),
                                registry,
                                download: None,
                            }
                            .into(),
                            "Downloading the add-on",
                            move |b| {
                                let path = b.fetch_index_bundle(&package, &digest)?;
                                a::prepare_downloaded_install(b, path)
                            },
                        );
                    }
                    None
                }
                AddonsAction::Select(id) => {
                    self.addons.selected = Some(id);
                    None
                }
                AddonsAction::LoadViews { package, digest } => {
                    if let Some(client) = self.client.as_deref_mut() {
                        client.task(
                            AddonsSlot::PackageViews(package.clone()).into(),
                            "Loading package views",
                            move |b| {
                                let views = b.package_views(&package, &digest)?;
                                let images = a::views::prepare_images(b, &views);
                                Ok(TaskOutput::PackageViews { views, images })
                            },
                        );
                    }
                    None
                }
                AddonsAction::RefreshView {
                    package,
                    digest,
                    view,
                    form,
                } => {
                    if self.cx.client.is_some() {
                        let request = self.addons.package_views.request_data(&view);
                        let client = self.cx.client.as_deref_mut().expect("connected client");
                        let completed_view = view.clone();
                        if !client.network_task(
                            AddonsSlot::PackageViewData {
                                package: package.clone(),
                                digest: digest.clone(),
                                view: view.clone(),
                                request,
                            }
                            .into(),
                            "Loading package view data",
                            move |b| {
                                b.load_package_view_data(&package, &digest, &view, &form)
                                    .map(TaskOutput::PackageViewData)
                            },
                        ) {
                            self.addons
                                .package_views
                                .finish_data(&completed_view, request);
                        }
                    }
                    None
                }
                AddonsAction::ViewAction {
                    package,
                    digest,
                    view,
                    action,
                    form,
                } => {
                    if let Some(client) = self.client.as_deref_mut() {
                        self.addons.busy = client.task(
                            AddonsSlot::PrepareViewAction.into(),
                            "Preparing package action",
                            move |b| {
                                let input = b.prepare_package_view_action(
                                    &package, &digest, &view, &action, &form,
                                )?;
                                let frame = a::invoke_view_action_frame(
                                    b, &package, &digest, &action, input,
                                );
                                Ok(TaskOutput::Prepared { frame })
                            },
                        );
                    }
                    None
                }
                AddonsAction::RefreshInvocation => {
                    self.load_invocation();
                    None
                }
                AddonsAction::Logs(id) => {
                    self.load_addon_logs(id);
                    None
                }
                AddonsAction::ReadContent {
                    package,
                    digest,
                    contribution,
                } => {
                    self.addons.busy = self.command(
                        AddonsSlot::ReadContent,
                        "Opening package content",
                        "addons.read_content",
                        move |backend| {
                            a::read_content_frame(backend, &package, &digest, &contribution)
                        },
                    );
                    None
                }
                AddonsAction::OpenIndexing => {
                    self.navigate(Route::Indexing);
                    None
                }
                AddonsAction::InstallFromFile(update) => {
                    if let Some(path) = self.cx.dialogs.pick_package()
                        && let Some(c) = self.cx.client.as_deref_mut()
                    {
                        self.addons.busy = c.task(
                            AddonsSlot::AddonsSave {
                                update,
                                registry,
                                download: None,
                            }
                            .into(),
                            "Preparing the add-on",
                            move |b| a::prepare_install_from_file(b, &path),
                        );
                    }
                    None
                }
                AddonsAction::Approve {
                    package,
                    bundle,
                    update,
                } => Some(a::install_command(
                    bundle,
                    update.then_some(package.as_str()),
                    registry,
                )),
                AddonsAction::Enable(p) => Some(a::enable_command(&p, registry)),
                AddonsAction::Disable(p) => Some(a::disable_command(&p, registry)),
                AddonsAction::Uninstall(p) => Some(a::uninstall_command(&p, registry)),
                AddonsAction::Rollback {
                    package,
                    target,
                    generation,
                } => Some(a::rollback_command(&package, &target, registry, generation)),
                AddonsAction::TrustPublisher {
                    package,
                    revision,
                    trust,
                } => {
                    self.addons.busy = true;
                    self.command(
                        AddonsSlot::AddonsCommand,
                        "Saving publisher trust",
                        "addons.configure",
                        move |b| a::trust_frame(b, &package, revision, trust),
                    );
                    None
                }
                AddonsAction::Configure {
                    package,
                    revision,
                    schema,
                    value,
                } => {
                    self.addons.busy = true;
                    self.command(
                        AddonsSlot::AddonsCommand,
                        "Saving the add-on configuration",
                        "addons.configure",
                        move |b| a::configure_frame(b, &package, revision, schema, value),
                    );
                    None
                }
                AddonsAction::ProjectEnablement {
                    package,
                    revision,
                    disabled,
                } => {
                    self.addons.busy = true;
                    self.command(
                        AddonsSlot::AddonsCommand,
                        "Saving project enablement",
                        "addons.configure",
                        move |b| a::project_frame(b, &package, revision, &disabled),
                    );
                    None
                }
            };
            match lifecycle {
                Some(Some(command)) => {
                    self.addons.busy = true;
                    self.command(
                        AddonsSlot::AddonsCommand,
                        "Updating the add-on",
                        a::operation(&command),
                        move |b| a::lifecycle_frame(b, command),
                    );
                }
                Some(None) => {
                    self.addons.notice = Some("The add-on request is not valid.".into());
                }
                None => {}
            }
        }
    }

    fn apply_addons(&mut self, slot: AddonsSlot, reply: Reply) -> Option<(AddonsSlot, Reply)> {
        match (slot, reply) {
            (AddonsSlot::AddonsList, Reply::Query(q)) => match a::catalog(q) {
                Ok((items, registry, next)) => {
                    let page = Page::new(items, next).fenced(registry.to_string());
                    match self.addons.catalog.apply_current(Ok(page)) {
                        // The registry changed between pages: read it again from the start.
                        Applied::Fenced => self.load_addons(),
                        Applied::Continue(fetch) => self.send_catalog(fetch),
                        Applied::Replaced => self.addons.registry_revision = registry,
                        _ => {}
                    }
                }
                Err(e) => {
                    self.addons.catalog.apply_current(Err(e.describe()));
                }
            },
            (AddonsSlot::AddonsLogs(id), Reply::Query(q)) => match a::logs(q) {
                Ok((entries, next)) => {
                    if let Some((p, d)) = self.addons.awaiting.clone()
                        && p == id
                        && let Some(e) = entries.iter().find(|e| e.id.as_str() == d)
                    {
                        self.addons.config_errors.insert(p, e.message.0.clone());
                        self.addons.awaiting = None;
                    }
                    let log = self.addons.logs.get_mut(&id)?;
                    if let Applied::Continue(fetch) =
                        log.apply_current(Ok(Page::new(entries, next)))
                    {
                        self.send_logs(id, fetch)
                    }
                }
                Err(e) => {
                    if let Some(log) = self.addons.logs.get_mut(&id) {
                        log.apply_current(Err(e.describe()));
                    }
                    self.addons.notice = Some(e.describe());
                }
            },
            (AddonsSlot::AddonsCommand, Reply::Command(outcome)) => {
                self.addons.busy = is_unknown(&outcome);
                // A configuration refused by the package's schema names the diagnostic that
                // carries its field errors: fetch it for the form.
                if let Some(package) = a::configured_package(&outcome) {
                    self.addons.config_errors.remove(&package);
                }
                if let Some((package, diagnostic)) = a::configuration_refusal(&outcome) {
                    self.addons.awaiting = Some((package.clone(), diagnostic));
                    self.load_addon_logs(package);
                }
                self.addons.notice = Some(a::describe(outcome));
                self.load_addons();
            }
            (AddonsSlot::PackageViews(package), Reply::Task(result)) => match result {
                Ok(TaskOutput::PackageViews { views, images }) => {
                    self.addons.package_views.load(package, views, images);
                }
                Err(error) => self.addons.notice = Some(error),
                _ => self.addons.notice = Some("Unexpected package view response".into()),
            },
            (
                AddonsSlot::PackageViewData {
                    package,
                    digest,
                    view,
                    request,
                },
                Reply::Task(result),
            ) if self.addons.package_views.finish_data(&view, request) => match result {
                Ok(TaskOutput::PackageViewData(data)) => {
                    self.addons
                        .package_views
                        .update_data(&package, &digest, view, data);
                }
                Err(error) => self.addons.notice = Some(error),
                _ => self.addons.notice = Some("Unexpected package view data".into()),
            },
            (AddonsSlot::PackageViewData { .. }, Reply::Task(_)) => {}
            (AddonsSlot::PrepareViewAction, Reply::Task(result)) => match result {
                Ok(TaskOutput::Prepared { frame }) => {
                    self.addons.busy = self.command(
                        AddonsSlot::InvokeViewAction,
                        "Running package action",
                        "addons.invoke",
                        |_| frame,
                    );
                }
                Err(error) => {
                    self.addons.busy = false;
                    self.addons.notice = Some(error);
                }
                _ => self.addons.busy = false,
            },
            (AddonsSlot::InvokeViewAction, Reply::Command(outcome)) => {
                self.addons.busy = is_unknown(&outcome);
                self.addons.notice = match ops::command_result(outcome) {
                    Ok(OperationResult::AddonsInvoke { value }) => {
                        self.addons.invocation = Some(value);
                        self.addons.invocation_error = None;
                        self.load_invocation();
                        None
                    }
                    Ok(_) => Some("Unexpected package action response".into()),
                    Err(error) => Some(error.describe()),
                };
            }
            (AddonsSlot::Invocation(operation), Reply::Query(outcome)) => {
                if self
                    .addons
                    .invocation
                    .as_ref()
                    .is_some_and(|current| current.operation_id == operation)
                {
                    match ops::query_result(outcome) {
                        Ok((OperationResult::AddonsInvocation { value }, _))
                            if value.operation_id == operation =>
                        {
                            self.addons.invocation = Some(value);
                            self.addons.invocation_error = None;
                        }
                        Ok(_) => {
                            self.addons.invocation_error =
                                Some("Unexpected package action status".into())
                        }
                        Err(error) => self.addons.invocation_error = Some(error.describe()),
                    }
                }
            }
            (AddonsSlot::ReadContent, Reply::Command(outcome)) => {
                self.addons.busy = is_unknown(&outcome);
                match ops::command_result(outcome) {
                    Ok(devworks_core::protocol::results::OperationResult::AddonsReadContent {
                        value,
                    }) => {
                        self.cx
                            .routes
                            .entry(Route::Artifacts)
                            .or_default()
                            .selection = Some(value.artifact.artifact_id.as_str().to_owned());
                        self.navigate(Route::Artifacts);
                    }
                    Ok(_) => {
                        self.addons.notice = Some("Unexpected package content response".into())
                    }
                    Err(error) => self.addons.notice = Some(error.describe()),
                }
            }
            (AddonsSlot::AddonsDiscovery, Reply::Task(t)) => {
                if let Err(e) = t {
                    self.addons.notice = Some(e);
                }
                self.load_addons();
            }
            (
                AddonsSlot::AddonsSave {
                    update, registry, ..
                },
                Reply::Task(Ok(TaskOutput::PackagePrepared { frame, download })),
            ) => {
                if let Some(client) = self.client.as_deref_mut() {
                    client.command(
                        AddonsSlot::AddonsSave {
                            update,
                            registry,
                            download: Some(download.into_path()),
                        }
                        .into(),
                        "Saving the add-on bundle",
                        "artifacts.save",
                        frame,
                    );
                }
            }
            (
                AddonsSlot::AddonsSave {
                    update,
                    registry,
                    download,
                },
                Reply::Task(Ok(TaskOutput::Prepared { frame })),
            ) => {
                if let Some(client) = self.client.as_deref_mut() {
                    client.command(
                        AddonsSlot::AddonsSave {
                            update,
                            registry,
                            download,
                        }
                        .into(),
                        "Saving the add-on bundle",
                        "artifacts.save",
                        frame,
                    );
                }
            }
            (
                AddonsSlot::AddonsSave {
                    update,
                    registry,
                    download,
                },
                Reply::Command(outcome),
            ) => {
                let unknown = is_unknown(&outcome);
                if !unknown && let (Some(path), Some(backend)) = (&download, self.backend()) {
                    attachments::remove_owned(path, &backend.scratch_dir().join("packages"));
                }
                match ops::saved_artifact(outcome) {
                    Ok(saved) => {
                        if let Some(backend) = self.backend() {
                            let (op, frame) = a::install_saved(
                                &*backend,
                                &saved.artifact,
                                update.as_deref(),
                                registry,
                            );
                            if let Some(client) = self.client.as_deref_mut() {
                                client.command(
                                    AddonsSlot::AddonsCommand.into(),
                                    "Installing the add-on",
                                    op,
                                    frame,
                                );
                            }
                        }
                    }
                    Err(e) => {
                        self.addons.busy = unknown;
                        self.addons.notice = Some(e.describe());
                    }
                }
            }
            (AddonsSlot::AddonsSave { .. }, Reply::Task(t)) => {
                self.addons.busy = false;
                self.addons.notice = Some(match t {
                    Err(e) => e,
                    Ok(_) => "unexpected reply".into(),
                });
            }
            other => return Some(other),
        }
        None
    }
}
