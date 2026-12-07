//! Native host, SQLite, approval replay and the shared desktop effect consumer. The scripted
//! platform records input instead of touching the user's real screen, focus or keyboard.
mod common;
use common::*;
use devworks_core::ports::desktop::{
    AccessibilityNode, AccessibilitySnapshot, DesktopAvailability, DesktopCapabilities,
    DesktopFault, DesktopPlatform,
};
use devworks_core::ports::storage::{ReadOptions, read_snapshot};
use devworks_core::protocol::records::{DesktopInput, DesktopRecord, ItemState};
use devworks_core::protocol::results::{DomainDecision, OperationCompletion, OperationResult};
use devworks_core::protocol::{CommandReply, OperationState};
use devworks_desktop::backend::Backend;
use devworks_desktop::frame::fixture::command_input;
use devworks_desktop::{decision_ops as dops, ops};
use egui_kittest::kittest::Queryable;
use image::{DynamicImage, ImageFormat, RgbaImage};
use serde_json::json;
use std::io::Cursor;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn opted_in_agent_capture_still_requires_current_consent() {
    use devworks_core::authority::service::bind_principal;
    use devworks_core::context::{HostIngress, PrincipalKind};
    use devworks_core::ports::storage::{
        ConfigScope, NewPrincipalBinding, WriteOptions, run_write,
    };
    use devworks_core::protocol::results::DomainQueryReply;
    use devworks_core::protocol::{ActorId, Counter, Id, Revision};

    let _case = native_runtime_case();
    let root = Root::new("desktop-agent-capture");
    let platform = Arc::new(ScriptedDesktop::default());
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(platform.clone());
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let desktop = inspect(&*backend);
    let store = engine.host().runtime().store().clone();
    let human = engine.host().user().clone();
    let worker = ActorId(Id::new("capture-worker").unwrap());
    let worker_for_write = worker.clone();
    let schema = devworks_core::settings::catalog::descriptor("tools.overrides")
        .unwrap()
        .schema_ref();
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        tx.actors()
            .register(&worker_for_write, PrincipalKind::Agent, "capture worker")?;
        bind_principal(
            tx,
            &human,
            NewPrincipalBinding {
                actor: worker_for_write.clone(),
                kind: PrincipalKind::Agent,
                role: Some(devworks_core::settings::catalog::AgentRole::Worker),
                project_id: None,
                tool_families: None,
                bound_by: human.principal().clone(),
            },
            None,
        )
        .map_err(|error| {
            devworks_core::ports::storage::StorageError::InvalidRecord(format!("{error:?}"))
        })?;
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({"values":{"tools.overrides":{"schema":schema,
                "value":{"devworks/desktop.capture":true}}}}),
        )?;
        Ok(())
    })
    .unwrap();
    let agent = HostIngress::new(&*store).context(
        worker,
        PrincipalKind::Agent,
        Id::new("capture-invocation").unwrap(),
        Id::new("capture-ingress").unwrap(),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let raw = devworks_desktop::frame::fixture::query(
        &*backend,
        "desktop.capture",
        json!({"desktopId":desktop.desktop_id,"expectedRevision":desktop.revision}),
    );
    assert!(matches!(
        engine
            .host()
            .runtime()
            .query(&agent, "desktop.capture", &raw),
        Ok(DomainQueryReply::Rejected { .. })
    ));
    assert_eq!(*platform.captures.lock().unwrap(), 0);
}

struct ScriptedDesktop {
    input: Mutex<Vec<DesktopInput>>,
    captures: Mutex<usize>,
    pointer_available: AtomicBool,
    /// While set, an input waits in `inject` (its dispatch stays in flight).
    hold_input: AtomicBool,
    /// An input is inside `inject`.
    injecting: AtomicBool,
}
impl Default for ScriptedDesktop {
    fn default() -> Self {
        Self {
            input: Mutex::default(),
            captures: Mutex::default(),
            pointer_available: AtomicBool::new(false),
            hold_input: AtomicBool::new(false),
            injecting: AtomicBool::new(false),
        }
    }
}
impl DesktopPlatform for ScriptedDesktop {
    fn capabilities(&self) -> DesktopCapabilities {
        DesktopCapabilities {
            target: "test-scripted".into(),
            capture: DesktopAvailability::Available,
            input: if self.pointer_available.load(Ordering::SeqCst) {
                DesktopAvailability::Available
            } else {
                DesktopAvailability::Unsupported("pointer-not-available")
            },
            accessibility: DesktopAvailability::Available,
        }
    }
    fn capture_png(&self) -> Result<Vec<u8>, DesktopFault> {
        *self.captures.lock().unwrap() += 1;
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::new(2, 2))
            .write_to(&mut png, ImageFormat::Png)
            .map_err(|_| DesktopFault::NativeFailure)?;
        Ok(png.into_inner())
    }
    fn inject(&self, action: &DesktopInput) -> Result<(), DesktopFault> {
        self.injecting.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(60);
        while self.hold_input.load(Ordering::SeqCst) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        self.input.lock().unwrap().push(action.clone());
        self.injecting.store(false, Ordering::SeqCst);
        Ok(())
    }
    fn accessibility_snapshot(&self) -> Result<AccessibilitySnapshot, DesktopFault> {
        Ok(AccessibilitySnapshot {
            platform: "scripted".into(),
            nodes: vec![AccessibilityNode {
                target_id: "test:button".into(),
                parent_id: None,
                role: "button".into(),
                name: "Continue".into(),
                description: None,
                enabled: true,
                actions: vec!["press".into()],
            }],
            truncated: false,
        })
    }
}

fn at_revision(frame: Vec<u8>, revision: u64) -> Vec<u8> {
    let mut frame: serde_json::Value = serde_json::from_slice(&frame).unwrap();
    frame["schemaRevision"] = json!(revision);
    serde_json::to_vec(&frame).unwrap()
}

fn inspect(backend: &dyn Backend) -> DesktopRecord {
    let (result, _) = ops::query_result(backend.query(
        "desktop.inspect",
        &devworks_desktop::frame::fixture::query(backend, "desktop.inspect", json!({})),
    ))
    .expect("desktop inspect");
    let OperationResult::DesktopInspect { value } = result else {
        panic!("wrong desktop result: {result:?}");
    };
    value
}

fn decision(reply: CommandReply<DomainDecision>) -> DomainDecision {
    match reply {
        CommandReply::Recorded { receipt, .. } => receipt.decision,
        other => panic!("expected recorded command: {other:?}"),
    }
}

#[test]
fn control_requires_human_ok_and_live_fenced_consent() {
    let _case = native_runtime_case();
    let root = Root::new("desktop-control");
    let platform = Arc::new(ScriptedDesktop::default());
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(platform.clone());
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let before = inspect(&*backend);
    assert!(matches!(before.state, ItemState::Disabled));
    assert!(before.lease_id.is_none());
    let request = json!({"desktopId":before.desktop_id,"expectedRevision":before.revision,
        "reason":"Test the local UI", "leaseMs":"30000"});
    let refused = decision(
        backend
            .command(
                "desktop.request_control",
                &devworks_desktop::frame::fixture::command(
                    &*backend,
                    "desktop.request_control",
                    request.clone(),
                ),
            )
            .expect("direct takeover reply"),
    );
    assert!(matches!(refused, DomainDecision::Refused { fault }
        if fault.code == devworks_core::protocol::DomainErrorCode::ApprovalRequired));
    assert!(platform.input.lock().unwrap().is_empty());

    let decoded = devworks_core::services::approvals::requests::decode(
        "desktop.request_control",
        1,
        &request,
        true,
    )
    .expect("selected saved operation");
    let proposal = dops::decided(backend.command(
        "approvals.propose",
        &dops::command(&*backend, command_input("approvals.propose", json!({
                "scope":{"kind":"Workspace"},"operationKind":"desktop.request_control",
                "target":{"id":before.desktop_id,"revision":before.revision},
                "contentDigest":decoded.fingerprint.as_str(),"summary":"Request desktop control",
                "payload":{"kind":"SavedOperation","schemaRevision":"1","input":request}
            }))),
    ))
    .expect("staged exact proposal");
    assert!(platform.input.lock().unwrap().is_empty());
    dops::decided(backend.human_decision(
        &dops::command(
            &*backend,
            command_input(
                "approvals.record_human_decision",
                json!({
                    "proposalId":proposal.id,"expectedRevision":proposal.revision,
                    "contentDigest":proposal.content_digest,"decision":"Approve",
                    "rationale":"OK: test desktop takeover"
                }),
            ),
        ),
        backend.control_epoch(),
    ))
    .expect("trusted Human OK");

    let deadline = Instant::now() + Duration::from_secs(15);
    let held = loop {
        let record = inspect(&*backend);
        if matches!(record.state, ItemState::Enabled)
            && record.consent_id.as_ref() == Some(&proposal.id)
        {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "approved desktop control did not resume: {record:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let lease_id = held.lease_id.clone().expect("held lease");
    // The lease was granted while only accessibility control was available.
    platform.pointer_available.store(true, Ordering::SeqCst);
    let second_request = json!({"desktopId":held.desktop_id,"expectedRevision":held.revision,
        "reason":"Second takeover while automation can inject input", "leaseMs":"30000"});
    let decoded = devworks_core::services::approvals::requests::decode(
        "desktop.request_control",
        1,
        &second_request,
        true,
    )
    .expect("second saved operation");
    let second = dops::decided(backend.command(
        "approvals.propose",
        &dops::command(
            &*backend,
            command_input(
                "approvals.propose",
                json!({
                    "scope":{"kind":"Workspace"},"operationKind":"desktop.request_control",
                    "target":{"id":held.desktop_id,"revision":held.revision},
                    "contentDigest":decoded.fingerprint.as_str(),"summary":"Second desktop control",
                    "payload":{"kind":"SavedOperation","schemaRevision":"1","input":second_request}
                }),
            ),
        ),
    ))
    .expect("second proposal");
    assert!(
        dops::decided(backend.human_decision(
            &dops::command(
                &*backend,
                command_input(
                    "approvals.record_human_decision",
                    json!({
                        "proposalId":second.id,"expectedRevision":second.revision,
                        "contentDigest":second.content_digest,"decision":"Approve",
                        "rationale":"Synthetic event must not grant trusted approval"
                    })
                )
            ),
            backend.control_epoch()
        ))
        .is_err(),
        "automation must not mint a trusted Human decision"
    );
    let lease = read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        |snapshot| snapshot.resources().lease(&lease_id),
    )
    .expect("lease read")
    .expect("lease row");
    let renewal = decision(
        backend
            .command(
                "resources.renew",
                &devworks_desktop::frame::fixture::command(
                    &*backend,
                    "resources.renew",
                    json!({
                        "leaseId":lease_id,"expectedFence":lease.fence.to_string(),"leaseMs":"60000"
                    }),
                ),
            )
            .expect("generic renewal reply"),
    );
    assert!(matches!(renewal, DomainDecision::Refused { fault }
        if fault.code == devworks_core::protocol::DomainErrorCode::PermissionDenied));
    let action = json!({"desktopId":held.desktop_id,"leaseId":lease_id,"expectedFence":lease.fence.to_string(),
        "consentId":proposal.id,"expectedDesktopRevision":held.revision,
        "action":{"kind":"Text","text":"hello"}});
    let operation = match decision(
        backend
            .command(
                "desktop.input",
                &devworks_desktop::frame::fixture::command(
                    &*backend,
                    "desktop.input",
                    action.clone(),
                ),
            )
            .expect("input reply"),
    ) {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted input: {other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let row = read_snapshot(
            &**engine.host().runtime().store(),
            &ReadOptions::default(),
            |snapshot| snapshot.operations().operation(&operation),
        )
        .expect("input operation read")
        .expect("input operation");
        if row.state == OperationState::ObservedComplete {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "input did not complete: {:?}",
            row.state
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(platform.input.lock().unwrap().len(), 1);
    assert!(matches!(
        backend
            .desktop_completion(&operation)
            .expect("scoped completion"),
        Some(OperationCompletion::Succeeded {
            result: OperationResult::DesktopInput { .. },
            ..
        })
    ));
    let (target_inspection, _) = ops::query_result(backend.query(
        "desktop.inspect",
        &at_revision(
            devworks_desktop::frame::fixture::query(&*backend, "desktop.inspect", json!({})),
            3,
        ),
    ))
    .expect("revision-three accessibility inspection");
    let OperationResult::DesktopInspect {
        value: target_inspection,
    } = target_inspection
    else {
        panic!("wrong accessibility inspection result");
    };
    let tree = target_inspection
        .accessibility
        .expect("native accessibility tree");
    assert_eq!(tree.nodes.0[0].target_id.0, "test:button");
    let target_action = json!({"desktopId":held.desktop_id,"leaseId":lease_id,
        "expectedFence":lease.fence.to_string(),"consentId":proposal.id,
        "expectedDesktopRevision":held.revision,
        "action":{"kind":"Target","targetId":"test:button",
            "snapshotRevision":tree.revision.0,
            "action":{"kind":"Invoke","action":"press"}}});
    let target_operation = match decision(
        backend
            .command(
                "desktop.input",
                &at_revision(
                    devworks_desktop::frame::fixture::command(
                        &*backend,
                        "desktop.input",
                        target_action,
                    ),
                    3,
                ),
            )
            .expect("target input reply"),
    ) {
        DomainDecision::Accepted { operation_id } => operation_id,
        other => panic!("expected accepted target input: {other:?}"),
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while !matches!(
        backend
            .desktop_completion(&target_operation)
            .expect("target completion"),
        Some(OperationCompletion::Succeeded { .. })
    ) {
        assert!(Instant::now() < deadline, "target input did not complete");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(platform.input.lock().unwrap().len(), 2);
    let released = decision(backend.command("desktop.release_control",
        &devworks_desktop::frame::fixture::command(&*backend,"desktop.release_control",json!({
            "desktopId":held.desktop_id,"leaseId":lease_id,"expectedFence":lease.fence.to_string()
        }))).expect("release reply"));
    assert!(matches!(
        released,
        DomainDecision::Applied {
            result: OperationResult::DesktopReleaseControl { .. }
        }
    ));
    assert!(matches!(inspect(&*backend).state, ItemState::Disabled));
    let mut acquire: serde_json::Value =
        serde_json::from_slice(&devworks_desktop::frame::fixture::command(
            &*backend,
            "resources.acquire",
            json!({
                "resourceId":"desktop","expectedRevision":"1","units":1,
                "leaseMs":"30000","purpose":format!("desktop-consent:{}", proposal.id.as_str())
            }),
        ))
        .expect("resource frame");
    acquire["schemaRevision"] = json!(2);
    let reused = decision(
        backend
            .command("resources.acquire", &serde_json::to_vec(&acquire).unwrap())
            .expect("generic reacquire reply"),
    );
    assert!(matches!(reused, DomainDecision::Refused { fault }
        if fault.code == devworks_core::protocol::DomainErrorCode::PermissionDenied));
    let stale = decision(
        backend
            .command(
                "desktop.input",
                &devworks_desktop::frame::fixture::command(&*backend, "desktop.input", action),
            )
            .expect("stale input reply"),
    );
    assert!(matches!(stale, DomainDecision::Refused { .. }));
    assert_eq!(platform.input.lock().unwrap().len(), 2);

    let after = inspect(&*backend);
    let (capture, _) = ops::query_result(backend.query(
        "desktop.capture",
        &devworks_desktop::frame::fixture::query(
            &*backend,
            "desktop.capture",
            json!({
                "desktopId":after.desktop_id,"expectedRevision":after.revision
            }),
        ),
    ))
    .expect("captured image evidence");
    assert!(matches!(capture, OperationResult::DesktopCapture { value }
        if value.image.media_type == "image/png" && value.desktop.desktop_id == after.desktop_id));
    assert_eq!(*platform.captures.lock().unwrap(), 1);
    assert!(
        ops::query_result(backend.query(
            "desktop.capture",
            &devworks_desktop::frame::fixture::query(
                &*backend,
                "desktop.capture",
                json!({
                    "desktopId":after.desktop_id,"expectedRevision":before.revision
                })
            ),
        ))
        .is_err()
    );
    assert_eq!(*platform.captures.lock().unwrap(), 1);
}

/// Grants desktop control through the reviewed takeover; the held record and its lease fence.
fn hold_control(
    backend: &Arc<dyn Backend>,
    engine: &devworks_desktop::host::Engine,
) -> (DesktopRecord, i64) {
    let before = inspect(&**backend);
    let request = json!({"desktopId":before.desktop_id,"expectedRevision":before.revision,
        "reason":"Test the local UI", "leaseMs":"30000"});
    let decoded = devworks_core::services::approvals::requests::decode(
        "desktop.request_control",
        1,
        &request,
        true,
    )
    .expect("selected saved operation");
    let proposal = dops::decided(backend.command(
        "approvals.propose",
        &dops::command(&**backend, command_input("approvals.propose", json!({
                "scope":{"kind":"Workspace"},"operationKind":"desktop.request_control",
                "target":{"id":before.desktop_id,"revision":before.revision},
                "contentDigest":decoded.fingerprint.as_str(),"summary":"Request desktop control",
                "payload":{"kind":"SavedOperation","schemaRevision":"1","input":request}
            }))),
    ))
    .expect("staged exact proposal");
    dops::decided(backend.human_decision(
        &dops::command(
            &**backend,
            command_input(
                "approvals.record_human_decision",
                json!({
                    "proposalId":proposal.id,"expectedRevision":proposal.revision,
                    "contentDigest":proposal.content_digest,"decision":"Approve",
                    "rationale":"OK: test desktop takeover"
                }),
            ),
        ),
        backend.control_epoch(),
    ))
    .expect("trusted Human OK");
    let deadline = Instant::now() + Duration::from_secs(15);
    let held = loop {
        let record = inspect(&**backend);
        if matches!(record.state, ItemState::Enabled) && record.lease_id.is_some() {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "approved desktop control did not resume"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    let lease_id = held.lease_id.clone().unwrap();
    let fence = read_snapshot(
        &**engine.host().runtime().store(),
        &ReadOptions::default(),
        |snapshot| snapshot.resources().lease(&lease_id),
    )
    .expect("lease read")
    .expect("lease row")
    .fence;
    (held, fence)
}

fn release_control(backend: &Arc<dyn Backend>, held: &DesktopRecord, fence: i64) {
    let frame = devworks_desktop::frame::fixture::command(
        &**backend,
        "desktop.release_control",
        json!({"desktopId":held.desktop_id,"leaseId":held.lease_id,
            "expectedFence":fence.to_string()}),
    );
    let released = decision(
        backend
            .command("desktop.release_control", &frame)
            .expect("release reply"),
    );
    assert!(matches!(
        released,
        DomainDecision::Applied {
            result: OperationResult::DesktopReleaseControl { .. }
        }
    ));
}

#[test]
fn home_reply_options_require_a_quiet_original_send_but_an_exact_receipt_can_replay() {
    let _case = native_runtime_case();
    let root = Root::new("home-reply-input-provenance");
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(Arc::new(ScriptedDesktop::default()));
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let frame = json!({
        "mode": "Command", "protocol": "1.0-draft.1", "requestKey": "start-home-for-options",
        "body": {"kind":"sessions.start", "title":"Home", "scope":{"kind":"Workspace"}}
    })
    .to_string();
    let session =
        match ops::command_result(backend.command("sessions.start", frame.as_bytes())).unwrap() {
            OperationResult::SessionsStart { value } => value,
            other => panic!("{other:?}"),
        };
    let frame = json!({
        "protocol":"1.0-draft.1", "schemaRevision":46, "requestKey":"quiet-home-send",
        "sessionId":session.id, "expectedSessionRevision":session.revision,
        "content":[{"kind":"Text", "text":"Use the reply schema."}],
        "replyOutputSchema":devworks_core::providers::chat_reply::reference(),
    })
    .to_string();
    let frame = frame.as_bytes();
    assert!(ops::command_result(backend.command("sessions.append_message", frame)).is_err());

    let before = backend.control_epoch();
    let (held, fence) = hold_control(&backend, &engine);
    let during = backend.control_epoch();
    assert!(during.held());
    assert!(ops::command_result(backend.append_home_reply(frame, during)).is_err());
    release_control(&backend, &held, fence);
    assert!(!backend.control_epoch().held());
    assert!(ops::command_result(backend.append_home_reply(frame, during)).is_err());
    assert!(ops::command_result(backend.append_home_reply(frame, before)).is_err());
    assert!(matches!(
        backend.append_home_reply(frame, backend.control_epoch()).unwrap(),
        CommandReply::Recorded { replayed: false, receipt, .. }
           if matches!(receipt.decision, DomainDecision::Applied { .. })
    ));

    let (_held, _fence) = hold_control(&backend, &engine);
    assert!(matches!(
        backend.command("sessions.append_message", frame).unwrap(),
        CommandReply::Recorded { replayed: true, .. }
    ));
}

#[test]
fn home_reply_options_keep_the_first_send_epoch_when_chat_creation_is_delayed() {
    use devworks_desktop::chat::SEND_LABEL;
    use eframe::egui::accesskit::Role;

    let _case = native_runtime_case();
    let root = Root::new("home-reply-delayed-start");
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(Arc::new(ScriptedDesktop::default()));
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let gate = Gate::holding_replies("sessions.start");
    let mut ui = harness(
        shell_with(
            Ok(gate.over(backend.clone())),
            &root,
            Script::default(),
            None,
        ),
        1440.0,
        900.0,
    );
    settle(&mut ui);
    assert!(ui.state().chat.selected_session().is_none());
    let draft = ui.state_mut().chat.draft_mut();
    draft.text = "Use the reply schema.".into();
    draft.structured_reply = true;
    settle(&mut ui);

    gate.close();
    ui.get_by_role_and_label(Role::Button, SEND_LABEL).click();
    step_until(
        &mut ui,
        "first chat creation waits at the reply gate",
        |_| gate.has_waiter(),
    );
    let (held, fence) = hold_control(&backend, &engine);
    release_control(&backend, &held, fence);
    gate.open();
    settle(&mut ui);

    assert!(ui.state().chat.selected_session().is_some());
    assert_eq!(
        ui.state().chat.draft().unwrap().text,
        "Use the reply schema."
    );
    assert!(ui.state().chat.draft().unwrap().structured_reply);
    click(&mut ui, Role::Button, SEND_LABEL);
    assert!(ui.state().chat.draft().unwrap().is_empty());
}

// A desktop-control holder can queue native accessibility actions on the confirmation and
// release control before the worker runs them. The confirmation is judged by the control state
// when the click was received, so the deletion is refused; a click received with nobody holding
// control (and none granted since) still deletes.
#[cfg(unix)]
#[test]
fn a_deletion_clicked_while_control_was_held_is_refused_even_after_release() {
    let _case = native_runtime_case();
    let root = Root::new("control-input-provenance");
    let platform = Arc::new(ScriptedDesktop::default());
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(platform.clone());
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let checkout = root.dir("checkout");
    std::fs::create_dir_all(checkout.join(".git/objects")).unwrap();
    std::fs::write(checkout.join("src.txt"), b"source").unwrap();
    let repository = devworks_core::ports::storage::StoredRepository {
        id: devworks_core::protocol::Id::new("repo-a").unwrap(),
        location: checkout.display().to_string(),
        name: "engine".into(),
        remote_url: None,
        primary: true,
        lifecycle: "Active".into(),
        languages: vec![],
        revision: 1,
        registered_at_ms: 1,
    };
    devworks_core::ports::storage::run_write(
        &**engine.host().runtime().store(),
        devworks_core::ports::storage::WriteOptions::fixture(),
        move |tx| tx.projects().insert_repository(&repository),
    )
    .unwrap();
    let id = devworks_core::protocol::Id::new("repo-a").unwrap();
    let reviewed = backend.repository_deletion_preview(&id).expect("preview");

    // The click is received while an agent holds control; control is released before the
    // worker runs the deletion.
    let (held, fence) = hold_control(&backend, &engine);
    let received = backend.control_epoch();
    assert!(received.held());
    release_control(&backend, &held, fence);
    assert!(!backend.control_epoch().held());
    let refused = backend.delete_repository(&reviewed, received);
    assert!(refused.is_err(), "{refused:?}");
    assert!(checkout.join("src.txt").exists(), "nothing was deleted");

    // A human-only approval received under the same control is refused the same way.
    let record = inspect(&*backend);
    let request = json!({"desktopId":record.desktop_id,"expectedRevision":record.revision,
        "reason":"Another takeover", "leaseMs":"30000"});
    let decoded = devworks_core::services::approvals::requests::decode(
        "desktop.request_control",
        1,
        &request,
        true,
    )
    .expect("selected saved operation");
    let pending = dops::decided(backend.command(
        "approvals.propose",
        &dops::command(
            &*backend,
            command_input(
                "approvals.propose",
                json!({
                    "scope":{"kind":"Workspace"},"operationKind":"desktop.request_control",
                    "target":{"id":record.desktop_id,"revision":record.revision},
                    "contentDigest":decoded.fingerprint.as_str(),"summary":"Another takeover",
                    "payload":{"kind":"SavedOperation","schemaRevision":"1","input":request}
                }),
            ),
        ),
    ))
    .expect("staged proposal");
    let reject = |received| {
        backend.human_decision(
            &dops::command(
                &*backend,
                command_input(
                    "approvals.record_human_decision",
                    json!({
                        "proposalId":pending.id,"expectedRevision":pending.revision,
                        "contentDigest":pending.content_digest,"decision":"Reject",
                        "rationale":"Not now"
                    }),
                ),
            ),
            received,
        )
    };
    assert!(
        dops::decided(reject(received)).is_err(),
        "a decision received under control is not a trusted Human decision"
    );

    // Received now, with nobody holding control and none granted since: the person's click.
    let quiet = backend.control_epoch();
    let deleted = backend.delete_repository(&reviewed, quiet);
    assert!(deleted.is_ok(), "{deleted:?}");
    assert!(!checkout.exists(), "the confirmed folder is deleted");
    assert!(dops::decided(reject(backend.control_epoch())).is_ok());
}

#[test]
fn a_control_grant_between_receipt_and_action_refuses_the_confirmation() {
    use devworks_core::services::desktop::ControlEpoch;
    let _case = native_runtime_case();
    let root = Root::new("control-input-grant");
    let platform = Arc::new(ScriptedDesktop::default());
    let mut configuration = config(&root.0);
    configuration.desktop_platform = Some(platform.clone());
    let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
    let backend = engine.backend();
    let received = backend.control_epoch();
    assert!(!received.held());
    let runtime = engine.host().runtime();
    assert!(runtime.control_quiet_since(received));
    // Control granted and released after the click was received: not provably the person's.
    let (held, fence) = hold_control(&backend, &engine);
    release_control(&backend, &held, fence);
    assert!(!runtime.control_quiet_since(received));
    assert!(runtime.control_quiet_since(backend.control_epoch()));
    assert!(!runtime.control_quiet_since(ControlEpoch::UNKNOWN));
}

/// An agent principal selected for desktop control and input, as a bound worker.
fn desktop_agent(
    engine: &devworks_desktop::host::Engine,
) -> devworks_core::context::InvocationContext {
    use devworks_core::authority::service::bind_principal;
    use devworks_core::context::{HostIngress, PrincipalKind};
    use devworks_core::ports::storage::{
        ConfigScope, NewPrincipalBinding, WriteOptions, run_write,
    };
    use devworks_core::protocol::{ActorId, Counter, Id, Revision};
    let store = engine.host().runtime().store().clone();
    let human = engine.host().user().clone();
    let worker = ActorId(Id::new("desktop-worker").unwrap());
    let registered = worker.clone();
    let schema = devworks_core::settings::catalog::descriptor("tools.overrides")
        .unwrap()
        .schema_ref();
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        tx.actors()
            .register(&registered, PrincipalKind::Agent, "desktop worker")?;
        bind_principal(
            tx,
            &human,
            NewPrincipalBinding {
                actor: registered.clone(),
                kind: PrincipalKind::Agent,
                role: Some(devworks_core::settings::catalog::AgentRole::Worker),
                project_id: None,
                tool_families: None,
                bound_by: human.principal().clone(),
            },
            None,
        )
        .map_err(|error| {
            devworks_core::ports::storage::StorageError::InvalidRecord(format!("{error:?}"))
        })?;
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({"values":{"tools.overrides":{"schema":schema,
                "value":{"devworks/desktop.request_control":true,"devworks/desktop.input":true}}}}),
        )?;
        Ok(())
    })
    .unwrap();
    HostIngress::new(&*store).context(
        worker,
        PrincipalKind::Agent,
        Id::new("desktop-worker-invocation").unwrap(),
        Id::new("desktop-worker-ingress").unwrap(),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    )
}

/// An agent holding desktop control that a person approved, on a runtime with a scripted
/// desktop whose pointer input is available.
struct AgentControl {
    root: Root,
    platform: Arc<ScriptedDesktop>,
    engine: devworks_desktop::host::Engine,
    agent: devworks_core::context::InvocationContext,
    desktop: DesktopRecord,
    approval: devworks_core::protocol::Id,
    lease_id: devworks_core::protocol::Id,
    fence: i64,
}

impl AgentControl {
    fn new(name: &str) -> Self {
        let root = Root::new(name);
        let platform = Arc::new(ScriptedDesktop::default());
        platform.pointer_available.store(true, Ordering::SeqCst);
        let mut configuration = config(&root.0);
        configuration.desktop_platform = Some(platform.clone());
        let engine = devworks_desktop::host::Engine::start(configuration).expect("runtime boot");
        let backend = engine.backend();
        let runtime = engine.host().runtime().clone();
        let agent = desktop_agent(&engine);
        // The agent asks for control; the request is staged for a person, who approves it.
        let before = inspect(&*backend);
        let request = json!({"desktopId":before.desktop_id,"expectedRevision":before.revision,
            "reason":"Test the local UI", "leaseMs":"30000"});
        let decoded = devworks_core::services::approvals::requests::decode(
            "desktop.request_control",
            1,
            &request,
            true,
        )
        .expect("selected saved operation");
        let held = runtime
            .approvals()
            .stage_held(
                &**runtime.store(),
                &agent,
                "desktop.request_control",
                1,
                &request,
                decoded.fingerprint.as_str(),
            )
            .unwrap_or_else(|e| panic!("the agent's request was not staged: {e:?}"));
        let proposal = read_snapshot(&**runtime.store(), &ReadOptions::default(), |s| {
            s.decisions().approval(&held.approval_id)
        })
        .unwrap()
        .expect("staged approval");
        dops::decided(backend.human_decision(
            &dops::command(
                &*backend,
                command_input(
                    "approvals.record_human_decision",
                    json!({
                        "proposalId":held.approval_id,
                        "expectedRevision":proposal.revision.to_string(),
                        "contentDigest":proposal.content_digest,"decision":"Approve",
                        "rationale":"OK: the agent may test the UI"
                    }),
                ),
            ),
            backend.control_epoch(),
        ))
        .expect("trusted Human OK");
        let deadline = Instant::now() + Duration::from_secs(15);
        let desktop = loop {
            let record = inspect(&*backend);
            if matches!(record.state, ItemState::Enabled) && record.lease_id.is_some() {
                break record;
            }
            assert!(
                Instant::now() < deadline,
                "approved desktop control did not resume: {record:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        };
        let lease_id = desktop.lease_id.clone().unwrap();
        let mut control = Self {
            root,
            platform,
            engine,
            agent,
            desktop,
            approval: held.approval_id,
            lease_id,
            fence: 0,
        };
        let granted = control.lease();
        assert_eq!(granted.owner, *control.agent.principal());
        control.fence = granted.fence;
        control
    }
    fn lease(&self) -> devworks_core::ports::storage::StoredLease {
        read_snapshot(
            &**self.engine.host().runtime().store(),
            &ReadOptions::default(),
            |s| s.resources().lease(&self.lease_id),
        )
        .unwrap()
        .expect("lease row")
    }
    /// The agent's `desktop.input` under its lease at the desktop `revision`.
    fn input(&self, revision: &devworks_core::protocol::Revision) -> DomainDecision {
        let backend = self.engine.backend();
        let frame = devworks_desktop::frame::fixture::command(
            &*backend,
            "desktop.input",
            json!({"desktopId":self.desktop.desktop_id,"leaseId":self.lease_id,
                "expectedFence":self.fence.to_string(),"consentId":self.approval,
                "expectedDesktopRevision":revision,"action":{"kind":"Text","text":"hello"}}),
        );
        decision(
            self.engine
                .host()
                .runtime()
                .command(&self.agent, "desktop.input", &frame)
                .expect("input reply"),
        )
    }
}

#[test]
fn a_person_takes_desktop_control_back_from_an_agent_on_the_resources_screen() {
    use devworks_core::ports::storage::LeasePhase;
    use devworks_desktop::route::Route;
    use eframe::egui::accesskit::Role;
    let _case = native_runtime_case();
    let c = AgentControl::new("desktop-take-back");
    let (engine, root, backend) = (&c.engine, &c.root, c.engine.backend());
    assert!(
        matches!(
            c.input(&c.desktop.revision),
            DomainDecision::Accepted { .. }
        ),
        "the agent can send input while it holds control"
    );
    // The input has run, so nothing of the agent's is in flight when control is taken back.
    let deadline = Instant::now() + Duration::from_secs(10);
    while c.platform.input.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the input never ran");
        std::thread::sleep(Duration::from_millis(10));
    }

    // The Resources screen shows who holds control and the desktop's permission state.
    let mut h = harness(shell(engine, root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    h.state_mut().navigate(Route::Resources);
    settle(&mut h);
    assert!(has_text(&h, "desktop-worker holds desktop control."));
    assert!(has_text(&h, "Permissions: "));

    // Take back control ends the agent's lease.
    click(&mut h, Role::Button, "Take back control");
    step_until(&mut h, "the agent's lease ended", |_| {
        c.lease().phase == LeasePhase::Released
    });
    settle(&mut h);
    assert!(has_text(&h, "Nobody holds desktop control."));
    assert!(
        h.query_by_role_and_label(Role::Button, "Take back control")
            .is_none()
    );

    // The agent can no longer send input under that lease.
    let after = inspect(&*backend);
    assert!(after.lease_id.is_none());
    assert!(matches!(
        c.input(&after.revision),
        DomainDecision::Refused { .. }
    ));
}

#[test]
fn taking_control_back_while_the_agents_input_runs_shows_control_being_released() {
    use devworks_core::ports::storage::LeasePhase;
    use devworks_desktop::route::Route;
    use eframe::egui::accesskit::Role;
    let _case = native_runtime_case();
    let c = AgentControl::new("desktop-take-back-running");
    // The agent's input is still being injected when the person takes control back.
    c.platform.hold_input.store(true, Ordering::SeqCst);
    assert!(matches!(
        c.input(&c.desktop.revision),
        DomainDecision::Accepted { .. }
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while !c.platform.injecting.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the input never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    let mut h = harness(shell(&c.engine, &c.root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    h.state_mut().navigate(Route::Resources);
    settle(&mut h);
    click(&mut h, Role::Button, "Take back control");
    step_until(&mut h, "the agent's lease is being released", |_| {
        c.lease().phase == LeasePhase::Releasing
    });
    settle(&mut h);
    assert!(has_text(
        &h,
        "Desktop control is being released from desktop-worker."
    ));
    assert!(
        h.query_by_role_and_label(Role::Button, "Take back control")
            .is_none(),
        "no second take-back is offered while control is being released"
    );
    c.platform.hold_input.store(false, Ordering::SeqCst);
}
