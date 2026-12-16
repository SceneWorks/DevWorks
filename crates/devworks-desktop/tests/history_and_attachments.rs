//! Chat History date grouping from durable session times (UI-03), attachment previews restored
//! from stored artifacts after a restart, and attachments removed while their save is in flight
//! (UI-09) — over the real runtime, headless.
mod common;

use common::*;
use devworks_core::ports::storage::{StoredSession, WriteOptions, run_write};
use devworks_core::protocol::Id;
use devworks_core::protocol::records::SessionRecord;
use devworks_desktop::backend::Backend;
use devworks_desktop::chat::{
    self, ATTACH_LABEL, AttachState, Chat, ChatAction, DateGroup, date_group,
};
use devworks_desktop::memory::{DraftMemory, Memory, SidebarTab};
use devworks_desktop::ops;
use eframe::egui::{self, accesskit::Role};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

fn zoned(s: &str) -> jiff::Zoned {
    s.parse().unwrap()
}
fn ms(z: &jiff::Zoned) -> i64 {
    z.timestamp().as_millisecond()
}

#[test]
fn date_groups_follow_the_local_calendar_day() {
    // A fixed offset: no time-zone database is needed on CI.
    let now = zoned("2026-11-03T09:00:00-05:00[-05:00]");
    let at = |s: &str| Some(ms(&zoned(s)));
    assert_eq!(
        date_group(&now, at("2026-11-03T00:05:00-05:00[-05:00]")),
        DateGroup::Today
    );
    // 23:30 the previous evening locally is yesterday although it is "today" in UTC.
    assert_eq!(
        date_group(&now, at("2026-11-02T23:30:00-05:00[-05:00]")),
        DateGroup::Yesterday
    );
    assert_eq!(
        date_group(&now, at("2026-10-28T12:00:00-05:00[-05:00]")),
        DateGroup::Previous7Days
    );
    assert_eq!(
        date_group(&now, at("2026-10-10T12:00:00-05:00[-05:00]")),
        DateGroup::Previous30Days
    );
    assert_eq!(
        date_group(&now, at("2026-08-15T12:00:00-05:00[-05:00]")),
        DateGroup::Month {
            year: 2026,
            month: 8
        }
    );
    assert_eq!(
        DateGroup::Month {
            year: 2025,
            month: 12
        }
        .label(),
        "December 2025"
    );
    assert_eq!(
        date_group(&now, at("2026-11-04T08:00:00-05:00[-05:00]")),
        DateGroup::Today
    );
    assert_eq!(date_group(&now, None), DateGroup::Undated);
}

fn record(id: &str, title: &str, last: Option<i64>) -> SessionRecord {
    let mut v = json!({"id": id, "revision": "1", "title": title, "contextEpoch": "0",
        "closed": false});
    if let Some(t) = last {
        v["createdAtMs"] = json!(t.to_string());
        v["lastActivityMs"] = json!(t.to_string());
    }
    serde_json::from_value(v).unwrap()
}

#[test]
fn chat_history_groups_conversations_by_last_activity_newest_first() {
    let now = jiff::Zoned::now();
    let days = |n: i64| ms(&now.checked_sub(jiff::Span::new().days(n)).unwrap());
    let mut chat = Chat::new();
    chat.tab = SidebarTab::History;
    chat.sessions.loaded = true;
    chat.sessions.items = vec![
        record("s-old", "Old plan", Some(days(120))),
        record("s-today", "Morning triage", Some(ms(&now))),
        record("s-yesterday", "Release notes", Some(days(1))),
        record("s-week", "Flaky test", Some(days(4))),
    ];
    let mut h = Harness::builder()
        .with_size(egui::vec2(360.0, 700.0))
        .build_ui_state(
            |ui, chat: &mut Chat| {
                let mut actions: Vec<ChatAction> = Vec::new();
                chat::sidebar(ui, chat, Ok(()), &mut actions, &mut |_, _| {});
            },
            chat,
        );
    h.run();
    let top = |label: &str| h.get_by_label(label).rect().top();
    let order = [
        top("Today"),
        top("Morning triage"),
        top("Yesterday"),
        top("Release notes"),
        top("Previous 7 days"),
        top("Flaky test"),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    let old = jiff::Timestamp::from_millisecond(days(120))
        .unwrap()
        .to_zoned(now.time_zone().clone());
    let month = DateGroup::Month {
        year: old.year(),
        month: old.month(),
    }
    .label();
    assert!(top(&month) > top("Flaky test") && top("Old plan") > top(&month));
}

#[test]
fn the_runtime_reports_session_times_and_new_conversations_appear_under_today() {
    let root = Root::new("history-today");
    let engine = start(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    let s = h.state().chat.selected_session().cloned().unwrap();
    assert!(
        s.created_at_ms.is_some() && s.last_activity_ms.is_some(),
        "{s:?}"
    );
    click(&mut h, Role::Button, "Chat History");
    let today = h.get_by_label("Today").rect();
    assert!(
        h.get_by_role_and_label(Role::Button, "Conversation 1")
            .rect()
            .top()
            > today.top()
    );
}

#[test]
fn home_json_reply_choice_survives_draft_restore_and_is_cleared_after_send() {
    let root = Root::new("restore-json-reply-draft");
    let engine = start(&root);
    {
        let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
        settle(&mut h);
        click(&mut h, Role::CheckBox, "JSON reply");
        assert!(h.state().chat.draft().unwrap().structured_reply);
        h.state_mut().request_close();
        step_until(&mut h, "structured draft saved", |_| {
            Memory::load(&root.memory())
                .drafts
                .values()
                .any(|draft| draft.structured_reply)
        });
    }
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    assert!(h.state().chat.draft().unwrap().structured_reply);
    click(&mut h, Role::Button, "New Chat");
    let draft = h.state_mut().chat.draft_mut();
    assert!(
        draft.structured_reply,
        "the first conversation inherits its draft choice"
    );
    draft.text = "Summarize this.".into();
    draft.settle_sent(&draft.submission());
    assert!(draft.is_empty());
    assert!(!draft.structured_reply);
}

#[test]
fn home_thinking_off_is_hidden_without_a_capable_model_and_a_stale_choice_can_be_cleared() {
    let root = Root::new("thinking-off-draft");
    let engine = start(&root);
    let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
    settle(&mut h);
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Thinking off")
            .is_none()
    );

    let draft = h.state_mut().chat.draft_mut();
    draft.text = "Keep the draft.".into();
    draft.thinking_off_model = Some(Id::new("previous-embedded-model").unwrap());
    settle(&mut h);
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Thinking off")
            .is_none()
    );
    click(&mut h, Role::Button, "Clear Thinking off");
    assert!(h.state().chat.draft().unwrap().thinking_off_model.is_none());
    assert_eq!(h.state().chat.draft().unwrap().text, "Keep the draft.");
    assert!(
        h.query_by_role_and_label(Role::CheckBox, "Thinking off")
            .is_none()
    );
}

#[test]
fn saved_github_triage_selection_does_not_reopen_as_a_conversation() {
    let root = Root::new("restore-triage");
    let engine = start(&root);
    let ordinary = {
        let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
        settle(&mut h);
        click(&mut h, Role::Button, "New Chat");
        h.state().chat.selected_session().unwrap().id.clone()
    };

    let digest = "a".repeat(64);
    let triage = Id::new(format!("github-triage-session-{digest}")).unwrap();
    let store = engine.host().runtime().store();
    let host = store.info().host_actor;
    let session = triage.clone();
    run_write(&**store, WriteOptions::fixture(), move |tx| {
        let now = tx.now_ms();
        tx.sessions().insert_session(&StoredSession {
            id: session,
            conversation_id: Id::new(format!("github-triage-conversation-{digest}")).unwrap(),
            agent_id: host.clone(),
            project_id: None,
            root_id: None,
            title: "GitHub issue triage".into(),
            context_epoch: 0,
            revision: 1,
            created_by: host,
            created_at_ms: now,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })
    })
    .unwrap();

    let triage = triage.as_str().to_owned();
    for linked in [None, Some(triage.clone())] {
        let mut memory = Memory {
            selected_session: Some(triage.clone()),
            linked_session: linked,
            sidebar_tab: SidebarTab::History,
            ..Memory::default()
        };
        memory.drafts.insert(
            triage.clone(),
            DraftMemory {
                text: "Unsent text".into(),
                ..DraftMemory::default()
            },
        );
        memory.save(&root.memory()).unwrap();

        let mut h = harness(shell(&engine, &root, Script::default()), 1440.0, 900.0);
        settle(&mut h);
        assert_eq!(h.state().chat.selected_session().unwrap().id, ordinary);
        assert!(
            h.query_by_role_and_label(Role::Button, "GitHub issue triage")
                .is_none()
        );
        assert_eq!(h.state().chat.drafts[&triage].text, "Unsent text");
    }
}

// ---------------------------------------------------------------------------------------------
// Previews restored from stored artifacts

#[test]
fn a_restored_image_attachment_gets_its_preview_back_from_the_stored_artifact() {
    let root = Root::new("restore-preview");
    let engine = start(&root);
    let picture = root.file("chart.png", &png());
    let script = Script::default();
    script.files.lock().unwrap().push(vec![picture.clone()]);
    {
        let mut h = harness(shell(&engine, &root, script.clone()), 1440.0, 900.0);
        settle(&mut h);
        click(&mut h, Role::Button, ATTACH_LABEL);
        let a = &h.state().chat.draft().unwrap().attachments[0];
        assert!(matches!(a.state, AttachState::Stored(_)) && a.preview.is_some());
        h.state_mut().on_exit();
    }
    // The picked file is gone: the preview can only come from the artifact store.
    std::fs::remove_file(&picture).unwrap();
    let mut h = harness(shell(&engine, &root, script), 1440.0, 900.0);
    settle(&mut h);
    let draft = h.state().chat.draft().expect("the draft is restored");
    let a = &draft.attachments[0];
    assert_eq!(a.name, "chart.png");
    assert!(matches!(a.state, AttachState::Stored(_)));
    assert!(a.path.is_none());
    assert!(a.preview.is_some(), "{:?}", a.preview_note);
    assert_eq!(a.preview.as_ref().unwrap().size(), [2, 2]);
    assert!(h.query_by_label("Preview of chart.png").is_some());
}

// ---------------------------------------------------------------------------------------------
// Removal while a save is in flight

fn workspace_artifacts(backend: &dyn Backend) -> Vec<String> {
    ops::artifacts(backend.query("artifacts.list", &ops::workspace_artifacts(backend, None)))
        .unwrap()
        .items
        .into_iter()
        .map(|a| a.name.0)
        .collect()
}

#[test]
fn an_attachment_removed_while_it_is_being_stored_does_not_survive() {
    let root = Root::new("remove-in-flight");
    let engine = start(&root);
    let real = engine.backend();
    let gate = Gate::new("artifacts.save");
    let gated = gate.over(real.clone());
    let slow = root.file("slow.txt", b"removed before its save finished");
    let kept = root.file("kept.txt", b"kept");
    let script = Script::default();
    script.files.lock().unwrap().push(vec![kept.clone()]);
    let mut h = harness(
        shell_with(Ok(gated), &root, script.clone(), None),
        1440.0,
        900.0,
    );
    settle(&mut h);
    click(&mut h, Role::Button, "New Chat");
    // A stored attachment removed before sending is deleted too.
    click(&mut h, Role::Button, ATTACH_LABEL);
    assert_eq!(workspace_artifacts(&*real), ["kept.txt"]);
    click(&mut h, Role::Button, "Remove attachment kept.txt");
    assert!(
        workspace_artifacts(&*real).is_empty(),
        "removed after it was stored"
    );

    // Now the save is held in flight while the user removes the attachment.
    gate.close();
    script.files.lock().unwrap().push(vec![slow.clone()]);
    h.get_by_role_and_label(Role::Button, ATTACH_LABEL).click();
    // Held while its save is admitted (the frame is already in the attachment's state).
    step_until(&mut h, "the save was admitted", |s| {
        s.chat.draft().is_some_and(|d| {
            d.attachments
                .iter()
                .any(|a| matches!(a.state, AttachState::Saving(_)))
        })
    });
    // Scrolled into the composer's attachment area (the save stays held, so no settling).
    h.get_by_role_and_label(Role::Button, "Remove attachment slow.txt")
        .scroll_to_me();
    h.run_steps(3);
    h.get_by_role_and_label(Role::Button, "Remove attachment slow.txt")
        .click();
    h.run_steps(2);
    assert!(h.state().chat.draft().unwrap().attachments.is_empty());
    gate.open();
    settle(&mut h);
    assert!(
        workspace_artifacts(&*real).is_empty(),
        "the save that completed after removal was deleted"
    );
    assert!(has_text(&h, "The removed attachment was deleted."));
}
