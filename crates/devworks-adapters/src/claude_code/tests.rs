use super::*;
use serde_json::json;
use std::io::Cursor;

fn options() -> ClaudeSessionOptions {
    ClaudeSessionOptions {
        sdk_tools: Vec::new(),
        checkout: None,
        worktree: std::env::temp_dir(),
        model: "haiku".into(),
        session_id: "d089551f-2753-49e5-870e-28fb3ff2651b".into(),
        resume: false,
        tools: vec!["Read".into()],
    }
}

#[test]
fn stop_seals_sdk_admission_and_waits_for_the_external_effect_to_leave_scope() {
    let gate = Arc::new(EffectGate::default());
    let effect = gate.begin().unwrap();
    let stop_gate = gate.clone();
    assert!(!std::thread::spawn(move || stop_gate.seal()).join().unwrap());
    assert!(!effect.still_admitted());
    assert!(matches!(gate.begin(), Err(ClaudeError::Interrupted)));
    drop(effect);
    assert!(gate.seal());
    assert!(matches!(gate.begin(), Err(ClaudeError::Interrupted)));
}
fn native_account(account: serde_json::Value) -> serde_json::Value {
    json!({"type":"control_response","response":{"request_id":"init","subtype":"success","response":{"account":account}}})
}
fn permission(id: &str) -> serde_json::Value {
    json!({"type":"control_request","request_id":id,"request":{"subtype":"can_use_tool",
        "tool_use_id":"tool-A","tool_name":"Read","input":{"file_path":"src/lib.rs"}}})
}
fn permission_id(conversation: &mut Conversation, id: &str) -> u64 {
    let Some(ClaudeEvent::Permission(p)) = conversation.frame(permission(id), &options()).unwrap()
    else {
        panic!("missing permission request");
    };
    p.id
}
#[test]
fn initialized_plan_and_clean_environment_are_separate_from_funding_admission() {
    let paid = json!({"apiProvider":"firstParty","subscriptionType":"Claude Ultra"});
    assert_eq!(
        account_plan(&native_account(paid.clone())),
        Ok("Claude Ultra")
    );
    let signed_out = json!({"apiProvider":"firstParty","tokenSource":"none"});
    assert_eq!(
        account_plan(&native_account(signed_out.clone())),
        Err(ClaudeError::SignInRequired)
    );
    let mut competing = signed_out;
    competing["apiKeySource"] = "ANTHROPIC_API_KEY".into();
    assert_eq!(
        account_plan(&native_account(competing)),
        Err(ClaudeError::UnverifiedFunding)
    );
    for (field, value) in [
        ("apiProvider", "other"),
        ("apiKeySource", "ANTHROPIC_API_KEY"),
        ("tokenSource", "ANTHROPIC_AUTH_TOKEN"),
        ("subscriptionType", "Claude API"),
    ] {
        let mut other = paid.clone();
        other[field] = value.into();
        assert_eq!(
            account_plan(&native_account(other)),
            Err(ClaudeError::UnverifiedFunding)
        );
    }
    let mut spec = ProcessSpec::new(&["claude".into()]).unwrap();
    spec.env.push(("CI".into(), "1".into()));
    assert!(!clean_environment(&spec));
    spec.clear_env = true;
    assert!(clean_environment(&spec));
    for name in [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_PROFILE",
        "HTTPS_PROXY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "NODE_OPTIONS",
        "DYLD_INSERT_LIBRARIES",
    ] {
        spec.env.push((name.into(), "sentinel".into()));
        assert!(!clean_environment(&spec));
        spec.env.pop();
    }
}
#[test]
fn requires_current_subscription_usage_and_explicit_disabled_credits() {
    let usage = json!({"type":"control_response","response":{
        "request_id":"usage-0","subtype":"success","response":{
            "subscription_type":"max","rate_limits_available":true,
            "rate_limits":{"limits":[{"utilization":5}],"model_scoped":[],
                "extra_usage":{"is_enabled":false}}
        }
    }});
    assert_eq!(included_usage(&usage, "usage-0", "Claude Ultra"), Ok(()));
    assert_eq!(
        included_usage(&usage, "usage-1", "Claude Ultra"),
        Err(ClaudeError::UnverifiedFunding)
    );
    assert_eq!(
        included_usage(&usage, "usage-0", "Claude Pro"),
        Err(ClaudeError::UnverifiedFunding)
    );
    let mut enabled = usage.clone();
    let rate = "/response/response/rate_limits";
    enabled.pointer_mut(rate).unwrap()["extra_usage"]["is_enabled"] = true.into();
    assert_eq!(
        included_usage(&enabled, "usage-0", "Claude Ultra"),
        Err(ClaudeError::UsageCreditsEnabled)
    );
    for field in ["extra_usage", "model_scoped", "limits"] {
        let mut missing = usage.clone();
        missing
            .pointer_mut(rate)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove(field);
        assert_eq!(
            included_usage(&missing, "usage-0", "Claude Ultra"),
            Err(ClaudeError::UnverifiedFunding)
        );
    }
}

#[test]
fn session_binding_and_model_are_fixed_at_launch_and_resume() {
    let mut opts = options();
    let args = opts.args().unwrap();
    assert!(
        args.windows(2)
            .any(|a| a == ["--session-id", &opts.session_id])
    );
    assert!(
        args.windows(2)
            .any(|a| a == ["--permission-prompt-tool", "stdio"])
    );
    assert!(args.windows(2).any(|a| a == ["--model", "haiku"]));
    opts.resume = true;
    assert!(
        opts.args()
            .unwrap()
            .windows(2)
            .any(|a| a == ["--resume", &opts.session_id])
    );
    opts.tools.push("--all".into());
    assert_eq!(opts.args(), Err(ClaudeError::InvalidOptions));
}
#[test]
fn permission_responses_bind_the_exact_input_once_and_cancel_stales_the_handle() {
    let mut c = Conversation::default();
    c.active_message = Some("prompt1".into());
    let id = permission_id(&mut c, "p1");
    let reply = c.permission_reply(id, true).unwrap();
    assert_eq!(reply["response"]["request_id"], "p1");
    assert_eq!(
        reply["response"]["response"],
        json!({"behavior":"allow","updatedInput":{"file_path":"src/lib.rs"}})
    );
    assert_eq!(
        c.permission_reply(id, true),
        Err(ClaudeError::StalePermission)
    );
    assert_eq!(
        c.frame(permission("p1"), &options()),
        Err(ClaudeError::Protocol)
    );
    let id = permission_id(&mut c, "p2");
    assert_eq!(
        c.frame(
            json!({"type":"control_cancel_request","request_id":"p2"}),
            &options()
        )
        .unwrap(),
        Some(ClaudeEvent::PermissionCancelled(id))
    );
    assert_eq!(
        c.permission_reply(id, false),
        Err(ClaudeError::StalePermission)
    );
    let id = permission_id(&mut c, "p3");
    let reply = c.permission_reply(id, false).unwrap();
    assert_eq!(reply["response"]["response"]["behavior"], "deny");
    assert!(reply["response"]["response"].get("updatedInput").is_none());
}
#[test]
fn top_level_text_rate_information_and_terminal_estimates_do_not_repeat() {
    let mut c = Conversation::default();
    c.active_message = Some("prompt1".into());
    let opts = options();
    let delta = json!({"type":"stream_event","session_id":opts.session_id,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"hello"}}});
    assert_eq!(
        c.frame(delta.clone(), &opts).unwrap(),
        Some(ClaudeEvent::TextDelta("hello".into()))
    );
    let mut nested = delta.clone();
    nested["parent_tool_use_id"] = "child".into();
    assert_eq!(c.frame(nested, &opts).unwrap(), None);
    let rate = json!({"type":"rate_limit_event","rate_limit_info":{"status":"allowed","overageStatus":"rejected","isUsingOverage":false}});
    assert_eq!(
        c.frame(rate, &opts).unwrap(),
        Some(ClaudeEvent::RateLimit(ClaudeRateLimit {
            status: Some("allowed".into()),
            overage_status: Some("rejected".into()),
            is_using_overage: Some(false)
        }))
    );
    let result = json!({"type":"result","uuid":"result1","user_message_uuid":"prompt1","session_id":opts.session_id,"is_error":false,"subtype":"success","result":"hello","usage":{"output_tokens":8},"total_cost_usd":0.000136});
    let Some(ClaudeEvent::Result(r)) = c.frame(result.clone(), &opts).unwrap() else {
        panic!()
    };
    assert_eq!(r.usage.output_tokens, Some(8));
    assert_eq!(r.usage.input_tokens, None);
    assert_eq!(r.usage.estimated_conversation_cost_usd, Some(0.000136));
    c.active_message = Some("prompt1".into());
    assert_eq!(c.frame(result, &opts).unwrap(), None);
    assert!(c.active_message.is_some());
    let mut foreign = delta;
    foreign["session_id"] = "foreign".into();
    assert_eq!(c.frame(foreign, &opts), Err(ClaudeError::Protocol));
}
#[test]
fn frames_refuse_truncation_or_oversize_and_interrupt_requires_matching_ack() {
    assert_eq!(
        transport::read_frame(&mut Cursor::new(b"{}")),
        Err(ClaudeError::Protocol)
    );
    let huge = vec![b'x'; devworks_core::framing::MAX_FRAME_BYTES + 1];
    assert_eq!(
        transport::read_frame(&mut Cursor::new(huge)),
        Err(ClaudeError::Protocol)
    );
    let mut c = Conversation::default();
    let request = c.interrupt().unwrap();
    let bad =
        json!({"type":"control_response","response":{"subtype":"success","request_id":"other"}});
    assert_eq!(c.frame(bad, &options()), Err(ClaudeError::Protocol));
    let ack = json!({"type":"control_response","response":{"subtype":"success","request_id": request["request_id"]}});
    assert_eq!(
        c.frame(ack, &options()).unwrap(),
        Some(ClaudeEvent::InterruptAcknowledged)
    );
}

#[test]
fn stale_user_receipts_and_permissions_after_interrupt_cannot_complete_active_work() {
    let mut c = Conversation::default();
    c.active_message = Some("current".into());
    let request = c.interrupt().unwrap();
    let ack = json!({"type":"control_response","response":{"subtype":"success","request_id":request["request_id"]}});
    assert_eq!(
        c.frame(ack, &options()),
        Ok(Some(ClaudeEvent::InterruptAcknowledged))
    );
    assert_eq!(
        c.frame(permission("late"), &options()),
        Err(ClaudeError::Protocol)
    );
    let mut result = json!({"type":"result","uuid":"result","user_message_uuid":"stale","session_id":options().session_id,
        "is_error":false,"subtype":"success","result":"settled"});
    assert_eq!(
        c.frame(result.clone(), &options()),
        Err(ClaudeError::Protocol)
    );
    result["user_message_uuid"] = "current".into();
    let Some(ClaudeEvent::Result(result)) = c.frame(result, &options()).unwrap() else {
        panic!()
    };
    assert!(result.is_error);
}
