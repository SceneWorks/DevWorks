//! The real desktop shell, runtime, queue and transcript with a scripted hosted-agent port.
//! No vendor executable, provider request or subscription qualification is involved.
mod common;

use common::*;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::sessions::hosted::{
    HostedAgentCatalog, HostedAgentPurpose, HostedChatAttachmentCapabilities,
};
use devworks_desktop::backend::Backend;
use devworks_desktop::chat::{ATTACH_LABEL, HOSTED_COMPOSER_LABEL, SEND_LABEL};
use devworks_desktop::host::Engine;
use devworks_desktop::memory::Memory;
use devworks_desktop::ops;
use devworks_desktop::routing::ROUTE_LABEL;
use devworks_desktop::shell::Shell;
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedSteering, HostedTurn, HostedTurnEnd, HostedTurnFuture,
};
use eframe::egui::accesskit::Role;
use egui_kittest::kittest::{NodeT, Queryable};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct ChatScript {
    project: Mutex<Option<ProjectId>>,
    calls: Mutex<Vec<(String, String, bool)>>,
    first: Arc<tokio::sync::Notify>,
    late_delta: Arc<AtomicBool>,
    settle_stop: Arc<tokio::sync::Notify>,
}

impl HostedAgentCatalog for ChatScript {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        if matches!(purpose, HostedAgentPurpose::Chat)
            && self.project.lock().unwrap().as_ref() == Some(project)
        {
            vec![HostedAgentSelection::ClaudeCode {
                model: Id::new("chat-fixture").unwrap(),
                worktree: Some(Id::new("fixture-checkout").unwrap()),
                worktree_revision: Some(devworks_core::protocol::Revision::new(1).unwrap()),
            }]
        } else {
            Vec::new()
        }
    }
}

impl HostedAgentConnector for ChatScript {
    fn run(
        &self,
        ctx: devworks_core::context::InvocationContext,
        turn: HostedTurn,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        assert_eq!(self.project.lock().unwrap().as_ref(), ctx.project_id());
        let HostedAgentSelection::ClaudeCode { model, .. } = &turn.selection else {
            panic!("unexpected hosted provider in scripted Chat fixture");
        };
        assert_eq!(model.as_str(), "chat-fixture");
        let number = {
            let mut calls = self.calls.lock().unwrap();
            calls.push((turn.native_session_id, turn.prompt, turn.resume));
            calls.len()
        };
        let first = self.first.clone();
        let late_delta = self.late_delta.clone();
        let settle_stop = self.settle_stop.clone();
        Box::pin(async move {
            match number {
                1 => {
                    turn.events
                        .record(HostedEvent::TextDelta("Streamed first reply".into()))
                        .await
                        .unwrap();
                    tokio::select! {
                        () = first.notified() => HostedTurnEnd::Completed("Saved first reply".into()),
                        _ = stop.wait_for(|requested| *requested) => HostedTurnEnd::Interrupted("Stopped".into()),
                    }
                }
                2 => {
                    turn.events
                        .record(HostedEvent::TextDelta("Partial second reply".into()))
                        .await
                        .unwrap();
                    let _ = stop.wait_for(|requested| *requested).await;
                    turn.events
                        .record(HostedEvent::TextDelta(
                            "Late text after durable stop".into(),
                        ))
                        .await
                        .unwrap();
                    late_delta.store(true, Ordering::SeqCst);
                    let _ =
                        tokio::time::timeout(Duration::from_secs(20), settle_stop.notified()).await;
                    HostedTurnEnd::Interrupted("Stopped".into())
                }
                3 => HostedTurnEnd::Completed("Saved resumed reply".into()),
                4 => {
                    turn.events
                        .record(HostedEvent::TextDelta("Uncertain fourth reply".into()))
                        .await
                        .unwrap();
                    let _ = stop.wait_for(|requested| *requested).await;
                    HostedTurnEnd::Unresolved("Process settlement could not be verified.".into())
                }
                _ => panic!("a held chat admitted an extra prompt"),
            }
        })
    }
}

fn project(backend: &dyn Backend, title: &str) -> ProjectId {
    ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(backend, title, "", &[]),
    ))
    .unwrap()
    .id
}

fn wait_for(
    h: &mut egui_kittest::Harness<'_, Shell>,
    description: &str,
    ready: impl Fn(&egui_kittest::Harness<'_, Shell>) -> bool,
) {
    let deadline = Instant::now() + SETTLE_BOUND;
    loop {
        h.step();
        if ready(h) {
            return;
        }
        assert!(Instant::now() < deadline, "did not see {description}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn send(h: &mut egui_kittest::Harness<'_, Shell>, prompt: &str) {
    h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
        .type_text(prompt);
    h.step();
    h.get_by_role_and_label(Role::Button, SEND_LABEL)
        .click_accesskit();
}

#[test]
fn project_chat_selects_the_exact_hosted_model_streams_stops_resumes_and_keeps_history() {
    let _case = native_runtime_case();
    let root = Root::new("hosted-project-chat");
    let script = Arc::new(ChatScript::default());
    let mut cfg = config(&root.0);
    cfg.hosted_agents_fixture = Some(script.clone());
    let engine = Engine::start(cfg).unwrap();
    let backend = engine.backend();
    let offered = project(backend.as_ref(), "Offered project");
    let other = project(backend.as_ref(), "Unqualified project");
    *script.project.lock().unwrap() = Some(offered.clone());
    Memory {
        selected_project: Some(offered.0.as_str().into()),
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 1000.0);
    settle(&mut h);
    assert!(has_text(&h, "Project Chat"));
    h.get_by_role_and_label(Role::Button, "Project Chat")
        .click_accesskit();
    h.step();
    h.step();
    h.get_by_role_and_label(Role::Button, "New Claude Code chat · chat-fixture")
        .click_accesskit();
    wait_for(&mut h, "a started Claude Code conversation", |h| {
        h.state()
            .chat
            .selected_session()
            .is_some_and(|s| s.project_id.as_ref() == Some(&offered))
            && has_text(h, "Message project agent")
            && !h
                .get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
                .accesskit_node()
                .is_disabled()
    });
    let session = h.state().chat.selected_session().unwrap().id.clone();
    assert!(!has_text(&h, ROUTE_LABEL));
    assert!(!has_text(&h, ATTACH_LABEL));
    assert!(script.calls.lock().unwrap().is_empty());

    send(&mut h, "first prompt");
    wait_for(&mut h, "the live text", |h| {
        has_text(h, "Streamed first reply")
    });
    let draft_transcript = ops::transcript_page(backend.query(
        "sessions.transcript",
        &ops::transcript(backend.as_ref(), session.as_str(), None),
    ))
    .unwrap();
    assert_eq!(draft_transcript.entries.len(), 1);
    let earlier_stop = backend
        .hosted_chat_state(&session)
        .unwrap()
        .unwrap()
        .stop
        .unwrap();
    script.first.notify_one();
    wait_for(&mut h, "the canonical first reply", |h| {
        has_text(h, "Saved first reply")
    });
    wait_for(&mut h, "an idle composer", |h| {
        !h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
            .accesskit_node()
            .is_disabled()
    });
    assert!(!has_text(&h, "Streamed first reply"));

    send(&mut h, "stop this reply");
    wait_for(&mut h, "the second partial reply and stop action", |h| {
        has_text(h, "Partial second reply") && has_text(h, "Stop reply")
    });
    assert!(
        backend
            .stop_hosted_chat(&earlier_stop, backend.control_epoch())
            .is_err()
    );
    h.get_by_role_and_label(Role::Button, "Stop reply")
        .click_accesskit();
    wait_for(
        &mut h,
        "the stopped connector's late event and hidden preview",
        |h| script.late_delta.load(Ordering::SeqCst) && !has_text(h, "Partial second reply"),
    );
    assert!(backend.text_preview(&session).unwrap().is_none());
    assert!(!has_text(&h, "Late text after durable stop"));
    script.settle_stop.notify_one();
    wait_for(&mut h, "durable cancellation", |h| {
        has_text(h, "Project agent reply cancelled.")
    });
    wait_for(&mut h, "the stopped preview to be cleared", |h| {
        !has_text(h, "Partial second reply")
    });
    assert_eq!(h.state().chat.selected_session().unwrap().id, session);

    send(&mut h, "resume on this session");
    wait_for(&mut h, "the resumed reply", |h| {
        has_text(h, "Saved resumed reply")
    });
    {
        let calls = script.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert!(calls.iter().all(|call| call.0 == calls[0].0));
        assert_eq!(
            calls
                .iter()
                .map(|call| (&*call.1, call.2))
                .collect::<Vec<_>>(),
            [
                ("first prompt", false),
                ("stop this reply", true),
                ("resume on this session", true)
            ]
        );
    }

    wait_for(&mut h, "the idle resumed conversation", |h| {
        !h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
            .accesskit_node()
            .is_disabled()
    });
    send(&mut h, "request a stop with an uncertain outcome");
    wait_for(&mut h, "the fourth partial reply", |h| {
        has_text(h, "Uncertain fourth reply") && has_text(h, "Stop reply")
    });
    h.get_by_role_and_label(Role::Button, "Stop reply")
        .click_accesskit();
    wait_for(&mut h, "a visible hold", |h| {
        has_text(h, "The project agent reply needs reconciliation")
    });
    assert!(
        h.get_by_role_and_label(Role::Button, SEND_LABEL)
            .accesskit_node()
            .is_disabled()
    );
    assert_eq!(script.calls.lock().unwrap().len(), 4);

    h.state_mut().select_project(Some(other.0.as_str().into()));
    settle(&mut h);
    assert!(has_text(&h, "Project Chat"));
    assert!(!has_text(&h, HOSTED_COMPOSER_LABEL));
    h.get_by_role_and_label(Role::Button, "Project Chat")
        .click_accesskit();
    wait_for(&mut h, "the project Chat menu", |h| {
        h.query_by_role_and_label(Role::Button, "Manage CLI accounts")
            .is_some()
    });
    assert!(!has_text(&h, "New Claude Code chat"));
    assert!(!has_text(&h, "Claude Code · chat-fixture"));
    h.get_by_role_and_label(Role::Button, "Manage CLI accounts")
        .click_accesskit();
    settle(&mut h);
    assert!(has_text(&h, "CLI accounts"));
    drop(h);
    drop(backend);
    engine.shutdown();

    Memory {
        selected_project: Some(offered.0.as_str().into()),
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let engine = start(&root);
    let history_gate = Gate::new("hosted_chat_history");
    history_gate.fail_next_query();
    let mut h = harness(
        shell_with(
            Ok(history_gate.over(engine.backend())),
            &root,
            Script::default(),
            None,
        ),
        1440.0,
        1000.0,
    );
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Project Chat")
        .click_accesskit();
    h.step();
    h.step();
    h.get_by_role_and_label(Role::Button, "Retry project Chat history")
        .click_accesskit();
    settle(&mut h);
    assert_eq!(history_gate.calls(), 2);
    if !has_text(&h, "Claude Code · chat-fixture") {
        h.get_by_role_and_label(Role::Button, "Project Chat")
            .click_accesskit();
        h.step();
        h.step();
    }
    assert!(!has_text(&h, "New Claude Code chat"));
    h.get_by_label("Claude Code · chat-fixture")
        .click_accesskit();
    wait_for(
        &mut h,
        "the saved chat and unreconciled stop after restart",
        |h| {
            has_text(h, "Saved resumed reply")
                && has_text(h, "The project agent reply needs reconciliation")
        },
    );
    assert!(
        !engine
            .backend()
            .hosted_chat_state(&session)
            .unwrap()
            .unwrap()
            .available
    );
    assert_eq!(h.state().chat.selected_session().unwrap().id, session);
    assert!(!has_text(&h, ROUTE_LABEL));
    drop(h);

    // Keep the durable transcript visible while the hosted state read fails. A project switch
    // must lose that selection from its independently known scope.
    Memory {
        selected_project: Some(offered.0.as_str().into()),
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let state_gate = Gate::new("hosted_chat_state").refusing_queries();
    let mut h = harness(
        shell_with(
            Ok(state_gate.over(engine.backend())),
            &root,
            Script::default(),
            None,
        ),
        1440.0,
        1000.0,
    );
    settle(&mut h);
    h.get_by_role_and_label(Role::Button, "Project Chat")
        .click_accesskit();
    h.step();
    h.step();
    h.get_by_label("Claude Code · chat-fixture")
        .click_accesskit();
    wait_for(
        &mut h,
        "the existing transcript and a failed hosted state lookup",
        |h| state_gate.calls() > 0 && has_text(h, "Saved resumed reply"),
    );
    assert_eq!(
        h.state().memory().linked_hosted_project.as_deref(),
        Some(offered.0.as_str())
    );
    h.state_mut().select_project(Some(other.0.as_str().into()));
    h.step();
    assert!(!has_text(&h, "Saved resumed reply"));
    assert!(h.state().chat.selected.as_deref() != Some(session.as_str()));
    drop(h);
    engine.shutdown();
}

type CapturedAntigravityPrompt = (HostedAgentSelection, String, Vec<u8>);

#[derive(Default)]
struct AntigravityChat {
    project: Mutex<Option<ProjectId>>,
    received: Arc<Mutex<Vec<CapturedAntigravityPrompt>>>,
    active: Arc<Mutex<Option<(ProjectId, Id, Id)>>>,
    steer: Arc<Mutex<Option<HostedSteering>>>,
    steer_ready: Arc<tokio::sync::Notify>,
}

impl std::fmt::Debug for AntigravityChat {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AntigravityChat")
    }
}

impl HostedAgentCatalog for AntigravityChat {
    fn offers(
        &self,
        project: &ProjectId,
        purpose: HostedAgentPurpose,
    ) -> Vec<HostedAgentSelection> {
        if purpose == HostedAgentPurpose::Chat
            && self.project.lock().unwrap().as_ref() == Some(project)
        {
            vec![HostedAgentSelection::Antigravity {
                model: Id::new("gemini-fixture").unwrap(),
                thinking: Some(Id::new("high").unwrap()),
                worktree: Some(Id::new("owned-gemini-checkout").unwrap()),
                worktree_revision: Some(devworks_core::protocol::Revision::new(9).unwrap()),
            }]
        } else {
            Vec::new()
        }
    }
    fn chat_attachment_capabilities(
        &self,
        _project: &ProjectId,
        _selection: &HostedAgentSelection,
        _session: &Id,
        _retained: Option<&devworks_core::ports::storage::StoredHostedNativeSession>,
    ) -> HostedChatAttachmentCapabilities {
        HostedChatAttachmentCapabilities {
            image: false,
            embedded_context: true,
        }
    }
}

impl HostedAgentConnector for AntigravityChat {
    fn can_steer_chat(&self, project: &ProjectId, session: &Id, turn: &Id) -> bool {
        self.active
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(p, s, t)| p == project && s == session && t == turn)
    }

    fn steer_chat(
        &self,
        project: &ProjectId,
        session: &Id,
        turn: &Id,
        message: HostedSteering,
    ) -> Result<(), devworks_core::ports::storage::StorageError> {
        if !self.can_steer_chat(project, session, turn) {
            return Err(devworks_core::ports::storage::StorageError::ScopeDenied);
        }
        self.steer.lock().unwrap().replace(message);
        self.steer_ready.notify_one();
        Ok(())
    }

    fn run(
        &self,
        ctx: devworks_core::context::InvocationContext,
        turn: HostedTurn,
        mut stop: tokio::sync::watch::Receiver<bool>,
    ) -> HostedTurnFuture {
        assert_eq!(self.project.lock().unwrap().as_ref(), ctx.project_id());
        let received = self.received.clone();
        let active = self.active.clone();
        let input = self.steer.clone();
        let steer_ready = self.steer_ready.clone();
        Box::pin(async move {
            let [attachment] = turn.attachments.as_slice() else {
                panic!("the exact project attachment did not reach the hosted runtime");
            };
            assert_eq!(attachment.reference.media_type, "text/plain");
            received
                .lock()
                .unwrap()
                .push((turn.selection, turn.prompt, attachment.bytes.clone()));
            turn.events
                .bind_native_session("hosted-chat-fixture", serde_json::json!({"reattach":false}))
                .await
                .unwrap();
            turn.events
                .record(HostedEvent::SessionUpdate(serde_json::json!({
                    "sessionUpdate":"tool_call_update", "title":"Checked the project attachment",
                    "toolCallId":"fixture-action", "status":"completed", "content":[{
                        "type":"diff","path":"receipt.txt","oldText":"draft","newText":"ready"
                    }]
                })))
                .await
                .unwrap();
            *active.lock().unwrap() = Some((
                ctx.project_id().unwrap().clone(),
                ctx.session_id().unwrap().clone(),
                turn.id.clone(),
            ));
            tokio::select! {
                () = steer_ready.notified() => {},
                _ = stop.wait_for(|stopped| *stopped) => {
                    active.lock().unwrap().take();
                    return HostedTurnEnd::Interrupted("Stopped".into());
                }
            }
            active.lock().unwrap().take();
            let instruction = input.lock().unwrap().take().unwrap();
            turn.events.append_steering(instruction).await.unwrap();
            HostedTurnEnd::Completed("Saved Antigravity reply".into())
        })
    }
}

#[test]
fn project_chat_keeps_antigravity_model_thinking_scope_and_verified_attachment() {
    let _case = native_runtime_case();
    let root = Root::new("antigravity-project-chat");
    let connector = Arc::new(AntigravityChat::default());
    let mut cfg = config(&root.0);
    cfg.hosted_agents_fixture = Some(connector.clone());
    let engine = Engine::start(cfg).unwrap();
    let backend = engine.backend();
    let project = project(backend.as_ref(), "Gemini project");
    *connector.project.lock().unwrap() = Some(project.clone());
    Memory {
        selected_project: Some(project.0.as_str().into()),
        ..Memory::default()
    }
    .save(&root.memory())
    .unwrap();
    let attachment = root.file("notes.txt", b"owned project content");
    let dialogs = Script::default();
    dialogs.files.lock().unwrap().push(vec![attachment]);
    let mut h = harness(shell(&engine, &root, dialogs), 1440.0, 1000.0);
    h.get_by_role_and_label(Role::Button, "Project Chat")
        .click_accesskit();
    wait_for(&mut h, "exact hosted model and thinking choice", |h| {
        h.query_by_label("New Antigravity chat · gemini-fixture · high")
            .is_some()
    });
    h.get_by_role_and_label(Role::Button, "New Antigravity chat · gemini-fixture · high")
        .click_accesskit();
    wait_for(&mut h, "the hosted project composer", |h| {
        h.state()
            .chat
            .selected_session()
            .is_some_and(|session| session.project_id.as_ref() == Some(&project))
            && h.query_by_label(ATTACH_LABEL)
                .is_some_and(|node| !node.accesskit_node().is_disabled())
    });
    let selected = h.state().chat.selected_session().unwrap().clone();
    let foreign_project = ops::project_changed(backend.command(
        "projects.create",
        &ops::project_create(backend.as_ref(), "Another project", "", &[]),
    ))
    .unwrap()
    .id;
    let secret = b"a different project's artifact";
    let foreign_path = root.file("other-project.txt", secret);
    let foreign_upload = backend
        .mint_project_upload(&foreign_project, &foreign_path)
        .unwrap();
    let foreign = ops::saved_artifact(backend.command(
        "artifacts.save",
        &ops::save_project_artifact(
            backend.as_ref(),
            foreign_project.0.as_str(),
            foreign_upload.as_str(),
            "other-project.txt",
            "text/plain",
            &devworks_core::fingerprint::sha256_hex(secret),
            secret.len() as u64,
        ),
    ))
    .unwrap();
    let invalid = ops::append_message(
        backend.as_ref(),
        selected.id.as_str(),
        selected.revision.get(),
        "Inspect the linked file",
        &[foreign.artifact],
    );
    let invalid_result = ops::appended(backend.command("sessions.append_message", &invalid));
    assert!(
        matches!(&invalid_result, Err(ops::Failure::Refused(fault))
            if fault.code == devworks_core::protocol::DomainErrorCode::PermissionDenied),
        "cross-project attachment admission returned {invalid_result:?}"
    );
    let image_bytes = b"image fixture bytes";
    let image_path = root.file("unsupported.png", image_bytes);
    let image_ticket = backend.mint_project_upload(&project, &image_path).unwrap();
    let image = ops::saved_artifact(backend.command(
        "artifacts.save",
        &ops::save_project_artifact(
            backend.as_ref(),
            project.0.as_str(),
            image_ticket.as_str(),
            "unsupported.png",
            "image/png",
            &devworks_core::fingerprint::sha256_hex(image_bytes),
            image_bytes.len() as u64,
        ),
    ))
    .unwrap();
    let state = backend.hosted_chat_state(&selected.id).unwrap().unwrap();
    assert!(state.attachment_capabilities.embedded_context && !state.attachment_capabilities.image);
    let unsupported = ops::append_message(
        backend.as_ref(),
        selected.id.as_str(),
        selected.revision.get(),
        "Inspect the image",
        &[image.artifact],
    );
    let unsupported_result =
        ops::appended(backend.command("sessions.append_message", &unsupported));
    assert!(
        matches!(&unsupported_result, Err(ops::Failure::Refused(fault))
            if fault.code == devworks_core::protocol::DomainErrorCode::UnsupportedCapability),
        "unadvertised image admission returned {unsupported_result:?}"
    );
    let scheduled = ops::append_message(
        backend.as_ref(),
        selected.id.as_str(),
        selected.revision.get(),
        "/schedule later",
        &[],
    );
    let scheduled_result = ops::appended(backend.command("sessions.append_message", &scheduled));
    assert!(
        matches!(&scheduled_result, Err(ops::Failure::Refused(fault))
            if fault.code == devworks_core::protocol::DomainErrorCode::UnsupportedCapability),
        "background command admission returned {scheduled_result:?}"
    );
    assert!(connector.received.lock().unwrap().is_empty());
    h.get_by_role_and_label(Role::Button, ATTACH_LABEL)
        .click_accesskit();
    wait_for(&mut h, "the verified project attachment", |h| {
        h.state()
            .chat
            .draft()
            .is_some_and(|draft| draft.stored().len() == 1)
    });
    send(&mut h, "Check this attachment");
    wait_for(&mut h, "steering the same active reply", |h| {
        has_text(h, "Send now")
            && !h
                .get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
                .accesskit_node()
                .is_disabled()
    });
    h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
        .focus();
    h.step();
    h.get_by_role_and_label(Role::TextInput, HOSTED_COMPOSER_LABEL)
        .type_text("Follow the original scope");
    h.step();
    h.get_by_role_and_label(Role::Button, "Send now")
        .click_accesskit();
    wait_for(
        &mut h,
        "the persisted reply, steering, and tool activity",
        |h| {
            has_text(h, "Saved Antigravity reply")
                && has_text(h, "Project agent activity")
                && has_text(h, "Follow the original scope")
                && h.state()
                    .chat
                    .draft()
                    .is_some_and(|draft| draft.text.is_empty())
        },
    );
    let received = connector.received.lock().unwrap();
    let [(selection, prompt, bytes)] = received.as_slice() else {
        panic!("the connector must receive exactly one user prompt");
    };
    assert_eq!(selection.model().as_str(), "gemini-fixture");
    assert_eq!(selection.thinking().unwrap().as_str(), "high");
    assert_eq!(
        selection.chat_checkout().unwrap().0.as_str(),
        "owned-gemini-checkout"
    );
    assert_eq!(selection.chat_checkout().unwrap().1.get(), 9);
    assert_eq!(prompt, "Check this attachment");
    assert_eq!(bytes, b"owned project content");
}
