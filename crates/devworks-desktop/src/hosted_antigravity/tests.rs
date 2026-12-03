use super::*;

fn decision(tool: Value) -> DecisionRequest {
    DecisionRequest {
        ticket: "provider-callback".into(),
        session_id: "provider-session".into(),
        turn_id: "provider-turn".into(),
        generation: "hosted-turn".into(),
        method: "session/request_permission".into(),
        params: json!({
            "toolCall": tool,
            "options":[{"kind":"allow_once", "optionId":"once"},
                       {"kind":"reject_once", "optionId":"deny"}],
        }),
    }
}

fn tool(kind: &str, name: &str, args: Value) -> Value {
    json!({"kind":kind,"name":name,"args":args,"rawInput":args,"toolCallId":"native-tool"})
}

#[test]
fn consent_covers_the_exact_sandboxed_command_only() {
    let temp = tempfile::tempdir().unwrap();
    let worktree = temp.path().canonicalize().unwrap();
    let mut terminal = tool("execute", "run_command", json!({"CommandLine":"pwd"}));
    let mut d = decision(terminal.clone());
    assert_eq!(approved_option(&d, &worktree).as_deref(), Some("once"));
    d.params["options"][0]["kind"] = json!("allow_always");
    assert!(approved_option(&d, &worktree).is_none());
    terminal["rawInput"]["CommandLine"] = json!("other command");
    assert!(approved_option(&decision(terminal), &worktree).is_none());
    for bypass in [json!(true), json!("false"), Value::Null] {
        let terminal = tool(
            "execute",
            "run_command",
            json!({"CommandLine":"pwd", "BypassSandbox":bypass}),
        );
        assert!(approved_option(&decision(terminal), &worktree).is_none());
    }
}

#[test]
fn consent_covers_only_an_exact_project_edit_without_indirection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let worktree = root.join("worktree");
    std::fs::create_dir(&worktree).unwrap();
    let outside = root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("protected.txt"), "outside fixture").unwrap();
    std::os::unix::fs::symlink(&outside, worktree.join("linked")).unwrap();
    std::os::unix::fs::symlink(outside.join("protected.txt"), worktree.join("linked.txt")).unwrap();
    std::fs::hard_link(
        outside.join("protected.txt"),
        worktree.join("hardlinked.txt"),
    )
    .unwrap();
    let write = |path: &str, location: &str| {
        let mut request = tool(
            "edit",
            "write_file",
            json!({"Path":path, "Content":"example", "Overwrite":false}),
        );
        request["locations"] = json!([{"path":location}]);
        decision(request)
    };
    assert!(approved_option(&write("allowed.txt", "allowed.txt"), &worktree).is_some());
    for path in [
        "linked.txt",
        "hardlinked.txt",
        "linked/protected.txt",
        "../outside/protected.txt",
        ".git/config",
        ".agents/hooks.json",
        ".agent/hooks.json",
        "_agents/hooks.json",
        "_agent/hooks.json",
        ".gemini/settings.json",
    ] {
        assert!(approved_option(&write(path, path), &worktree).is_none());
    }
    assert!(approved_option(&write("allowed.txt", "other.txt"), &worktree).is_none());
}

#[test]
fn audited_receipt_is_consumed_once_and_revoked_on_stop() {
    let (stop_tx, stop) = watch::channel(false);
    let authority = Authority::new("hosted-turn".into());
    authority.begin_turn(stop, Instant::now() + Duration::from_secs(30));
    let d = decision(tool("execute", "run_command", json!({"CommandLine":"pwd"})));
    let p = Id::new("proposal").unwrap();
    let a = HumanAnswer::Permission {
        option_id: "once".into(),
    };
    let receipt = || Receipt {
        proposal: p.clone(),
        decision: d.clone(),
        option: "once".into(),
        request: None,
    };
    authority.receipt.locked().replace(receipt());
    let mut changed = d.clone();
    changed.params["toolCall"]["rawInput"]["CommandLine"] = json!("other command");
    assert!(authority.take_receipt(&p, &changed, &a).is_none());
    assert!(authority.take_receipt(&p, &d, &a).is_some());
    assert!(authority.take_receipt(&p, &d, &a).is_none());
    authority.receipt.locked().replace(receipt());
    authority.idle();
    stop_tx.send_replace(true);
    assert_eq!(
        authority.current_generation().as_deref(),
        Some("hosted-turn")
    );
    assert!(authority.take_receipt(&p, &d, &a).is_none());
    assert!(!authority.authorize_prompt("hosted-turn"));

    let (next_stop_tx, next_stop) = watch::channel(false);
    authority.begin_turn(next_stop, Instant::now() + Duration::from_secs(30));
    let mut next = d.clone();
    next.turn_id = "next-provider-turn".into();
    authority.receipt.locked().replace(Receipt {
        decision: next.clone(),
        ..receipt()
    });
    assert!(authority.take_receipt(&p, &d, &a).is_none());
    assert!(authority.take_receipt(&p, &next, &a).is_some());
    next_stop_tx.send_replace(true);
    assert!(authority.current_generation().is_none());
}

#[test]
fn a_cancelled_original_keeps_successful_steering_in_both_response_orders() {
    for original_first in [true, false] {
        let mut results = PromptResults::default();
        if original_first {
            results.original = Some(Ok(TurnStop::Cancelled));
            assert_eq!(results.take_finished(true), None);
            results.steering_completed = true;
        } else {
            results.steering_completed = true;
            assert_eq!(results.take_finished(false), None);
            results.original = Some(Ok(TurnStop::Cancelled));
        }
        let stop = results.take_finished(false).unwrap().unwrap();
        assert!(
            matches!(turn_end(stop, "Steered reply".into(), HostedAgentPurpose::Chat, false),
                HostedTurnEnd::Completed(text) if text == "Steered reply")
        );
    }

    let mut refused = PromptResults {
        original: Some(Ok(TurnStop::Cancelled)),
        ..PromptResults::default()
    };
    assert_eq!(refused.take_finished(false), Some(Ok(TurnStop::Cancelled)));
}

#[test]
fn vendor_end_turn_after_denial_cannot_complete_an_auto_child() {
    assert!(matches!(
        turn_end(
            TurnStop::EndTurn,
            "Reply".into(),
            HostedAgentPurpose::Delegation,
            true
        ),
        HostedTurnEnd::Denied(_)
    ));
    assert!(
        matches!(turn_end(TurnStop::EndTurn, "Reply".into(), HostedAgentPurpose::Chat, false), HostedTurnEnd::Completed(text) if text == "Reply")
    );
}

#[test]
fn vendor_end_turn_without_prose_completes_chat_but_not_a_delegated_task() {
    for response in ["", "   "] {
        assert!(
            matches!(turn_end(TurnStop::EndTurn, response.into(), HostedAgentPurpose::Chat, false),
            HostedTurnEnd::Completed(text) if text == "Antigravity completed the turn without a text reply.")
        );
        assert!(matches!(
            turn_end(
                TurnStop::EndTurn,
                response.into(),
                HostedAgentPurpose::Delegation,
                false
            ),
            HostedTurnEnd::Unresolved(_)
        ));
    }
    assert!(quota_fault(&RuntimeFault::TurnInterrupted {
        cause: Box::new(RuntimeFault::QuotaLimited)
    }));
    assert!(!quota_fault(&RuntimeFault::SubscriptionUnverified));
}

#[test]
fn optional_edit_display_metadata_does_not_change_the_exact_scope() {
    let temp = tempfile::tempdir().unwrap();
    let worktree = temp.path().canonicalize().unwrap();
    let edit = |path: &str| {
        decision(tool(
            "edit",
            "write_file",
            json!({"Path":path, "Content":"example"}),
        ))
    };
    assert!(approved_option(&edit("./allowed.txt"), &worktree).is_some());
    assert!(approved_option(&edit("./../outside.txt"), &worktree).is_none());
    let mut disagree = edit("./allowed.txt");
    disagree.params["toolCall"]["locations"] = json!([{"path":"different.txt"}]);
    assert!(approved_option(&disagree, &worktree).is_none());
}
