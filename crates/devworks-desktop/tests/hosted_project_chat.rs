//! The real desktop shell, runtime, queue and transcript with a scripted hosted-agent port.
//! No vendor executable, provider request or subscription qualification is involved.
mod common;

use common::*;
use devworks_core::protocol::records::HostedAgentSelection;
use devworks_core::protocol::{Id, ProjectId};
use devworks_core::services::sessions::hosted::{HostedAgentCatalog, HostedAgentPurpose};
use devworks_desktop::backend::Backend;
use devworks_desktop::chat::{ATTACH_LABEL, HOSTED_COMPOSER_LABEL, SEND_LABEL};
use devworks_desktop::host::Engine;
use devworks_desktop::memory::Memory;
use devworks_desktop::ops;
use devworks_desktop::routing::ROUTE_LABEL;
use devworks_desktop::shell::Shell;
use devworks_engine::hosted_agent::{
    HostedAgentConnector, HostedEvent, HostedTurn, HostedTurnEnd, HostedTurnFuture,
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
        let HostedAgentSelection::ClaudeCode { model } = &turn.selection else {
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
    assert!(!has_text(&h, "Project Chat"));
    assert!(!has_text(&h, HOSTED_COMPOSER_LABEL));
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
