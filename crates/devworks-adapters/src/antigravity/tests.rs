use super::*;
#[cfg(unix)]
use crate::process::stdio::OwnedStdio;
use devworks_core::framing::MAX_FRAME_BYTES;
#[cfg(unix)]
use devworks_core::protocol::Id;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

#[cfg(unix)]
#[derive(Default)]
struct Authority {
    revoked: AtomicBool,
    unverified_cache: AtomicBool,
    holds_saved_session: bool,
    funding: Mutex<Option<SubscriptionAccess>>,
    revoke_on_funding_check: bool,
    prompt_gate: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
}
#[cfg(unix)]
impl SessionAuthority for Authority {
    fn current_generation(&self) -> Option<String> {
        (!self.revoked.load(Ordering::SeqCst)).then(|| "generation-1".into())
    }
    fn authorize_prompt(&self, generation: &str) -> bool {
        self.current_generation().as_deref() == Some(generation)
            && self.prompt_gate.as_ref().is_none_or(|gate| gate())
    }
    fn resume_binding(&self) -> Option<String> {
        Some("account-project-chat".into())
    }
    fn owns_retained(&self, session: &RetainedSession) -> bool {
        self.holds_saved_session && session.id() == "fixture-session"
    }
    fn has_verified_personal_cache(&self, generation: &str) -> bool {
        !self.unverified_cache.load(Ordering::SeqCst)
            && self.current_generation().as_deref() == Some(generation)
    }
    fn subscription_access(&self, generation: &str, session_id: &str) -> SubscriptionAccess {
        if self.current_generation().as_deref() != Some(generation)
            || !matches!(session_id, "s" | "fixture-session")
        {
            return SubscriptionAccess::Unverified;
        }
        if self.revoke_on_funding_check {
            self.revoked.store(true, Ordering::SeqCst);
        }
        self.funding
            .lock()
            .unwrap()
            .unwrap_or(SubscriptionAccess::VerifiedPaidPlan)
    }
    fn consume_personal_sign_in(&self, receipt: &Id, generation: &str) -> bool {
        receipt.as_str() == "human-sign-in"
            && self.current_generation().as_deref() == Some(generation)
    }
    fn consume_human_decision(
        &self,
        receipt: &Id,
        request: &DecisionRequest,
        _answer: &HumanAnswer,
    ) -> bool {
        receipt.as_str() == "authorized-human"
            && self.current_generation().as_ref() == Some(&request.generation)
    }
}

fn advertised() -> Value {
    json!({
        "protocolVersion": 1, "agentCapabilities": {"loadSession": true},
        "agentInfo": {"name":"Antigravity ACP Server", "version":"1.2.3"},
        "authMethods": [
            {"id":"gemini-api-key","name":"Key"},
            {"id":"oauth-business","name":"Business"},
            {"id":"oauth-personal","name":"Personal"}
        ]
    })
}

fn reply(id: u64, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn lines(frames: &[Value]) -> Vec<u8> {
    let mut out = Vec::new();
    for frame in frames {
        serde_json::to_writer(&mut out, frame).unwrap();
        out.push(b'\n');
    }
    out
}

// Respond to the actual request only after receiving it. The client and agent
// have independent pipes, so a queued message may precede the next request.
fn scripted(
    mut responses: Vec<Value>,
) -> (
    Wire<DuplexStream, DuplexStream>,
    tokio::task::JoinHandle<Vec<Value>>,
) {
    let (client_out, agent_in) = tokio::io::duplex(8192);
    let (client_in, mut agent_out) = tokio::io::duplex(8192);
    let agent = tokio::spawn(async move {
        let mut lines = BufReader::new(agent_in).lines();
        let mut requests = Vec::new();
        for response in &mut responses {
            let line = lines.next_line().await.unwrap().expect("request");
            let request: Value = serde_json::from_str(&line).unwrap();
            response["jsonrpc"] = json!("2.0");
            response["id"] = request["id"].clone();
            requests.push(request);
            let mut message = serde_json::to_vec(response).unwrap();
            message.push(b'\n');
            agent_out.write_all(&message).await.unwrap();
        }
        requests
    });
    (Wire::new(client_in, client_out), agent)
}

#[tokio::test]
async fn native_chat_requests_questions_in_ordinary_text() {
    let (mut wire, agent) = scripted(vec![json!({"result":advertised()})]);
    wire.initialize_with_forms(false, false).await.unwrap();
    let requests = agent.await.unwrap();
    assert_eq!(
        requests[0]["params"]["clientCapabilities"],
        json!({"session":{"configOptions":{"boolean":{}}}})
    );
}

#[test]
fn hosted_command_updates_exclude_background_commands_and_honor_withdrawal() {
    let mut info = SessionInfo::new("s".into(), "1".into(), json!({}), &json!({})).unwrap();
    assert!(info.hosted_commands.is_none());
    info.apply_update(
        &json!({"sessionUpdate":"available_commands_update", "availableCommands":[
            {"name":"plan"}, {"name":"schedule"}, {"name":"plan"}, {"name":"grill-me"}
        ]}),
    )
    .unwrap();
    assert_eq!(
        info.hosted_commands.as_ref().unwrap(),
        &["plan", "grill-me"]
    );
    info.apply_update(
        &json!({"sessionUpdate":"available_commands_update", "availableCommands":[]}),
    )
    .unwrap();
    assert!(info.hosted_commands.unwrap().is_empty());
}

#[tokio::test]
async fn negotiates_only_personal_login_and_opens_the_selected_worktree() {
    let (mut wire, agent) = scripted(vec![
        json!({"result":advertised()}),
        json!({"result":{}}),
        json!({"result":{"sessionId":"s-abc"}}),
    ]);
    let (version, caps) = wire.initialize(true).await.unwrap();
    assert_eq!(version, "1.2.3");
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.to_str().unwrap();
    assert_eq!(
        wire.open_session(&SessionTarget::New, cwd, version, caps, None)
            .await
            .unwrap()
            .0
            .id,
        "s-abc"
    );
    let frames = agent.await.unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(
        frames[0]["params"]["clientCapabilities"],
        json!({"elicitation":{"form":{}},"session":{"configOptions":{"boolean":{}}}})
    );
    assert_eq!(frames[0]["params"]["clientInfo"]["name"], "DevWorks");
    assert_eq!(frames[1]["method"], "authenticate");
    assert_eq!(frames[1]["params"], json!({"methodId":"oauth-personal"}));
    assert_eq!(frames[2]["method"], "session/new");
    assert_eq!(frames[2]["params"], json!({"cwd":cwd,"mcpServers":[]}));
    assert!(frames.iter().all(|f| f["id"].as_str().unwrap().len() == 32));
    assert_ne!(frames[0]["id"], frames[1]["id"]);
    assert_ne!(frames[1]["id"], frames[2]["id"]);
}

#[tokio::test]
async fn unsupported_versions_and_auth_methods_never_send_credentials_or_create_sessions() {
    let mut wrong_version = advertised();
    wrong_version["protocolVersion"] = json!(2);
    let mut wrong_agent = advertised();
    wrong_agent["agentInfo"]["name"] = json!("another agent");
    let mut api_only = advertised();
    api_only["authMethods"] = json!([{"id":"gemini-api-key","name":"Key"}]);
    let mut terminal = advertised();
    terminal["authMethods"] = json!([{"type":"terminal","id":"oauth-personal","args":["--login"]}]);
    let mut ambiguous = advertised();
    ambiguous["authMethods"] = json!([
        {"id":"oauth-personal","name":"Personal"},
        {"id":"oauth-personal","type":"terminal","args":["--login"]}
    ]);
    for (init, expected) in [
        (wrong_version, RuntimeFault::IncompatibleRuntime),
        (wrong_agent, RuntimeFault::IncompatibleRuntime),
        (api_only, RuntimeFault::PersonalLoginUnavailable),
        (ambiguous, RuntimeFault::PersonalLoginUnavailable),
        (terminal, RuntimeFault::PersonalLoginUnavailable),
    ] {
        let (mut wire, agent) = scripted(vec![json!({"result":init})]);
        assert_eq!(wire.initialize(true).await, Err(expected));
        assert_eq!(agent.await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn authentication_and_unknown_provider_failures_discard_raw_diagnostics() {
    for (code, expected) in [
        (-32000, RuntimeFault::SignedOut),
        (-32099, RuntimeFault::ProviderError(-32099)),
    ] {
        let (mut wire, agent) = scripted(vec![
            json!({"result":advertised()}),
            json!({"error":{"code":code,"message":"sensitive provider text","data":{"reason":"private"}}}),
        ]);
        let fault = wire.initialize(true).await.unwrap_err();
        assert_eq!(fault, expected);
        assert_eq!(agent.await.unwrap().len(), 2);
        assert!(!format!("{fault:?} {}", fault.guidance()).contains("private"));
    }
}

#[tokio::test]
async fn preloaded_successes_cannot_authenticate_or_create_a_session() {
    let bytes = lines(&[
        reply(1, advertised()),
        reply(2, json!({})),
        reply(3, json!({"sessionId":"forged"})),
    ]);
    let mut wire = Wire::new(bytes.as_slice(), Vec::new());
    assert_eq!(wire.initialize(true).await, Err(RuntimeFault::InvalidFrame));
    assert_eq!(wire.write.iter().filter(|b| **b == b'\n').count(), 1);
}

#[test]
fn an_unverified_stop_retains_the_unresolved_session_creation() {
    let failure = Monitor::settlement(Some(RuntimeFault::SessionCreationUnresolved), false);
    assert_eq!(
        failure,
        Err(RuntimeFault::StopUnverified {
            cause: Some(Box::new(RuntimeFault::SessionCreationUnresolved))
        })
    );
}

#[tokio::test]
async fn malformed_stale_or_unsolicited_frames_cannot_trigger_a_host_operation() {
    let crafted = [
        br#"{"jsonrpc":"2.0","id":1,"id":2,"result":{}}"#.as_slice(),
        br#"{"jsonrpc":"2.0","id":2,"result":{}}"#,
        br#"{"jsonrpc":"2.0","id":1,"result":{},"error":{"code":-32000,"message":"x"}}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"session/request_permission","params":{}}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"fs/write_text_file","params":{}}"#,
        br#"{"jsonrpc":"2.0","id":1,"method":"terminal/create","params":{}}"#,
    ];
    for payload in crafted {
        let mut frame = payload.to_vec();
        frame.push(b'\n');
        let mut wire = Wire::new(frame.as_slice(), Vec::new());
        assert_eq!(wire.initialize(true).await, Err(RuntimeFault::InvalidFrame));
        assert_eq!(wire.write.iter().filter(|b| **b == b'\n').count(), 1);
    }
    let oversized = vec![b' '; MAX_FRAME_BYTES + 8];
    let mut wire = Wire::new(oversized.as_slice(), Vec::new());
    assert_eq!(wire.initialize(true).await, Err(RuntimeFault::InvalidFrame));
}

#[tokio::test]
async fn losing_the_session_creation_acknowledgement_reports_an_unresolved_effect() {
    for response in [
        Vec::new(),
        lines(&[reply(3, json!({"sessionId":""}))]),
        lines(&[reply(2, json!({}))]),
    ] {
        let mut wire = Wire::new(response.as_slice(), Vec::new());
        assert!(matches!(
            wire.open_session(
                &SessionTarget::New,
                "fixture",
                "1.2.3".into(),
                json!({}),
                None
            )
            .await,
            Err(RuntimeFault::SessionCreationUnresolved)
        ));
        assert_eq!(wire.write.iter().filter(|b| **b == b'\n').count(), 1);
    }
}

/// A local script exercises real stdio, child ownership and shutdown without a
/// Google account, entitlements, network request, or an installed vendor CLI.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn owned_stdio_reports_startup_crash_and_settles_on_close_and_host_shutdown() {
    use crate::fs::NativeFilesystem;
    use crate::process::NativeProcessHost;
    use crate::storage::sqlite::{SqliteConfig, SqliteStore};
    use devworks_core::authority::destructive::ProtectedRoots;
    use devworks_core::context::{HostIngress, PrincipalKind};
    use devworks_core::ports::process::ProcessSpec;
    use devworks_core::ports::storage::{ApplicationStore, WriteOptions, run_write};
    use devworks_core::protocol::{ActorId, Counter, Revision};
    use devworks_core::services::process::{LaunchPolicy, LaunchRequest, ProcessSupervisor};
    use devworks_core::services::resources::ResourceService;
    use devworks_test_support::{FixedClock, TestIds};

    let temp = tempfile::tempdir().unwrap();
    let clock = Arc::new(FixedClock);
    let ids = Arc::new(TestIds::new());
    let actor = ActorId(Id::new("test-user").unwrap());
    let store = Arc::new(
        SqliteStore::open(SqliteConfig::new(
            temp.path().join("data"),
            clock.clone(),
            ids.clone(),
            ActorId(Id::new("host").unwrap()),
        ))
        .unwrap(),
    );
    let registered_actor = actor.clone();
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        tx.actors()
            .register(&registered_actor, PrincipalKind::Human, "test user")
    })
    .unwrap();
    let context = HostIngress::new(&*store).context(
        actor,
        PrincipalKind::Human,
        Id::new("invocation").unwrap(),
        Id::new("fixture").unwrap(),
        Counter::new(store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    );
    let supervisor = Arc::new(ProcessSupervisor::new(
        store.clone(),
        Arc::new(NativeProcessHost),
        Arc::new(ResourceService::new(ids, clock)),
    ));
    let cwd = temp.path().canonicalize().unwrap();
    let server_path = cwd.join("fixture.sh");
    let launch = |script: &str| {
        std::fs::write(&server_path, script).unwrap();
        let mut spec =
            ProcessSpec::new(&["/bin/sh".into(), server_path.to_str().unwrap().into()]).unwrap();
        spec.clear_env = true;
        spec.capture_output = true;
        spec.pipe_stdin = true;
        spec.cwd = Some(cwd.clone());
        let policy = LaunchPolicy {
            fs: &NativeFilesystem::default(),
            roots: &ProtectedRoots::new(vec![], vec![], None),
            protected_branches: &[],
        };
        let proc = supervisor
            .launch(
                &context,
                LaunchRequest {
                    spec,
                    operation_id: None,
                    lease: None,
                    approved_hold: true,
                },
                &policy,
            )
            .unwrap();
        OwnedStdio::new(supervisor.clone(), proc)
    };
    let (events, mut receiver) = mpsc::channel(32);
    let scoped_open = |owner, options, authority: Arc<Authority>| {
        AntigravitySession::open(
            ScopedAntigravityLaunch::fixture(owner, cwd.clone(), authority),
            options,
            events.clone(),
        )
    };
    let open = |owner| {
        scoped_open(
            owner,
            SessionOpen::default(),
            Arc::new(Authority::default()),
        )
    };
    let crash = launch("read -r request\nexit 19\n");
    assert!(matches!(open(crash).await, Err(RuntimeFault::Disconnected)));
    assert!(supervisor.owned().is_empty());

    let mut handshake = String::new();
    for result in [advertised(), json!({"sessionId":"fixture-session"})] {
        handshake.push_str(
            r#"read -r request || exit 2
id=${request#*\"id\":\"}
id=${id%%\"*}
"#,
        );
        handshake.push_str(&format!(
            r#"printf '{{"jsonrpc":"2.0","id":"%s","result":%s}}\n' "$id" '{result}'
"#
        ));
    }
    let session = open(launch(&format!("{handshake}sleep 60 &\nwait\n")))
        .await
        .unwrap();
    assert_eq!(session.reported_version(), "1.2.3");
    assert_eq!(session.session_id(), "fixture-session");
    let saved = session.retained().unwrap().clone();
    session.close().await.unwrap();
    assert!(supervisor.owned().is_empty());

    // Drive genuine concurrent UI and agent traffic through the public session,
    // including a human-reviewed action and the vendor's negotiated close method.
    let mut cap = advertised();
    cap["agentCapabilities"]["sessionCapabilities"] = json!({"close":{},"resume":{}});
    let mut script = String::new();
    let step = |method: &str, before: &str, result: Value| {
        format!(
            r#"read -r request || exit 2
case "$request" in *'"method":"{method}"'*) ;; *) exit 7 ;; esac
id=${{request#*\"id\":\"}}
id=${{id%%\"*}}
{before}
printf '{{"jsonrpc":"2.0","id":"%s","result":%s}}\n' "$id" '{result}'
"#
        )
    };
    let hold = "while :; do sleep 1; done";
    let bind = |script: &str| launch(&format!("{script}{hold}\n"));
    let cached = Authority::default();
    cached.unverified_cache.store(true, Ordering::SeqCst);
    let selected = scoped_open(bind(&handshake), SessionOpen::default(), Arc::new(cached))
        .await
        .unwrap();
    assert_eq!(
        selected.info().personal_access,
        PersonalAccess::UnreportedCache
    );
    assert_eq!(
        selected
            .prompt(vec![json!({"type":"text","text":"fixture"})])
            .await,
        Err(RuntimeFault::PersonalAccountUnverified)
    );
    assert!(selected.retained().is_none());
    selected.close().await.unwrap();

    let owner = Arc::new(Authority::default());
    let scoped = scoped_open(bind(&handshake), SessionOpen::default(), owner.clone())
        .await
        .unwrap();
    assert_eq!(
        scoped.info().personal_access,
        PersonalAccess::VerifiedPersonalCache
    );
    for (funding, error) in [
        (
            SubscriptionAccess::Unverified,
            RuntimeFault::SubscriptionUnverified,
        ),
        (SubscriptionAccess::QuotaLimited, RuntimeFault::QuotaLimited),
        (
            SubscriptionAccess::VerifiedPaidPlan,
            RuntimeFault::ModelsUnavailable,
        ),
    ] {
        *owner.funding.lock().unwrap() = Some(funding);
        assert_eq!(
            scoped
                .prompt(vec![json!({"type":"text","text":"fixture"})])
                .await,
            Err(error)
        );
    }
    scoped.close().await.unwrap();

    let models = json!({"availableModels":[{"modelId":"gemini-allowed"}]});
    let scoped = scoped_open(
        bind(&format!(
            "{}{}",
            step("initialize", "", advertised()),
            step("session/new", "", json!({"sessionId":"s","models":models}))
        )),
        SessionOpen::default(),
        Arc::new(Authority {
            revoke_on_funding_check: true,
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            scoped.prompt(vec![json!({"type":"text","text":"must stay local"})]),
        )
        .await
        .unwrap(),
        Err(RuntimeFault::StaleScope)
    );
    assert_eq!(scoped.close().await, Err(RuntimeFault::StaleScope));
    // The ACP transport must honor the final prompt gate even with a current session
    // and a verified paid subscription. The peer records any unexpected prompt.
    let marker = cwd.join("unapproved-prompt");
    let protected_script = format!(
        "{}{}read -r unexpected && case \"$unexpected\" in *session/prompt*) touch '{}' ;; esac\n",
        step("initialize", "", advertised()),
        step("session/new", "", json!({"sessionId":"s","models":models})),
        marker.display()
    );
    let session_id = Id::new("local-session").unwrap();
    let local_ctx = context.clone().with_session(session_id.clone());
    run_write(&*store, WriteOptions::fixture(), move |tx| {
        use devworks_core::ports::storage::{StoredPin, StoredSession};
        let model = Id::new("a".repeat(64)).unwrap();
        let agent = ActorId(Id::new("local-agent").unwrap());
        tx.actors()
            .register(&agent, PrincipalKind::Agent, "Local agent")?;
        tx.sessions().insert_session(&StoredSession {
            id: session_id.clone(),
            conversation_id: session_id.clone(),
            agent_id: agent.clone(),
            project_id: None,
            root_id: None,
            title: "Protected".into(),
            context_epoch: 0,
            revision: 1,
            created_by: agent,
            created_at_ms: 1,
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        })?;
        tx.router().put_session_pin(
            &StoredPin {
                session_id,
                pin_id: Id::new("local").unwrap(),
                revision: 1,
                model_id: model.clone(),
                connection_id: Id::new("embedded-local").unwrap(),
                intent: json!({"kind":"Model","modelId":model}).to_string(),
                requested_effort: "Default".into(),
                effective_effort: "Default".into(),
                required_capabilities: vec![],
                replaced_pin_id: None,
                reason: "Initial".into(),
                updated_at_ms: 1,
                upstream_model_id: Some(model.as_str().into()),
                endpoint_profile: Some("EmbeddedLocal".into()),
                identity_origin: "Resolved".into(),
            },
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let db = store.clone();
    let protected = scoped_open(
        bind(&protected_script),
        SessionOpen::default(),
        Arc::new(Authority {
            prompt_gate: Some(Arc::new(move || {
                let ctx = local_ctx.clone();
                run_write(&*db, WriteOptions::observed(), move |tx| {
                    devworks_core::services::approvals::disclosure::hosted_prompt(tx, &ctx, None)
                })
                .is_ok()
            })),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        protected
            .prompt(vec![json!({"type":"text","text":"protected assignment"})])
            .await,
        Err(RuntimeFault::StaleScope)
    );
    let _ = protected.close().await;
    assert!(!marker.exists());
    // A syntactically valid handle passed by an unrelated owner cannot reopen
    // history, even with the identical cwd, provider version and account label.
    let blocked = scoped_open(
        bind(&step("initialize", "", advertised())),
        SessionOpen {
            target: SessionTarget::Load(saved.clone()),
            ..SessionOpen::default()
        },
        Arc::new(Authority::default()),
    )
    .await;
    assert!(matches!(blocked, Err(RuntimeFault::StaleScope)));
    for target in [
        SessionTarget::Load(saved.clone()),
        SessionTarget::Resume(saved),
    ] {
        let owner = Authority {
            holds_saved_session: true,
            ..Default::default()
        };
        owner.unverified_cache.store(true, Ordering::SeqCst);
        let result = scoped_open(
            bind(""),
            SessionOpen {
                target,
                ..Default::default()
            },
            Arc::new(owner),
        )
        .await;
        assert!(matches!(
            result,
            Err(RuntimeFault::PersonalAccountUnverified)
        ));
    }
    let sign_in = |receipt| SessionOpen {
        authentication: Authentication::PersonalBrowser {
            receipt: Id::new(receipt).unwrap(),
        },
        ..SessionOpen::default()
    };
    assert!(matches!(
        scoped_open(
            bind(""),
            sign_in("wrong-receipt"),
            Arc::new(Authority::default())
        )
        .await,
        Err(RuntimeFault::StaleScope)
    ));
    let mut browser = step("initialize", "", advertised());
    browser.push_str(&step("authenticate", "", json!({})));
    browser.push_str(&step("session/new", "", json!({"sessionId":"s-personal"})));
    let selected = scoped_open(
        bind(&browser),
        sign_in("human-sign-in"),
        Arc::new(Authority::default()),
    )
    .await
    .unwrap();
    assert_eq!(
        selected.info().personal_access,
        PersonalAccess::ExplicitPersonalSignIn
    );
    selected.close().await.unwrap();

    for (acknowledged_init, expected) in [
        (false, RuntimeFault::StaleScope),
        (true, RuntimeFault::SessionCreationUnresolvedStaleScope),
    ] {
        let owner = Arc::new(Authority::default());
        let mut paused = String::new();
        let method = if acknowledged_init {
            paused.push_str(&step("initialize", "", advertised()));
            "session/new"
        } else {
            "initialize"
        };
        let marker = if acknowledged_init {
            "awaiting-new"
        } else {
            "awaiting-initialize"
        };
        paused.push_str(&format!(
            r#"read -r request || exit 2
case "$request" in *'"method":"{method}"'*) ;; *) exit 7 ;; esac
touch {marker}
read -r next
"#
        ));
        let opening = tokio::spawn(scoped_open(
            launch(&paused),
            SessionOpen::default(),
            owner.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !cwd.join(marker).exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        owner.revoked.store(true, Ordering::SeqCst);
        let result = tokio::time::timeout(Duration::from_secs(3), opening)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.err(), Some(expected));
        assert!(supervisor.owned().is_empty());
    }

    let mut backpressured = step("initialize", "", advertised());
    let updates = r#"i=0
while [ "$i" -lt 40 ]; do
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"replayed"}}}}'
  i=$((i + 1))
done"#;
    backpressured.push_str(&step("session/new", updates, json!({"sessionId":"s"})));
    let session = open(bind(&backpressured)).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while receiver.len() != 32 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("replay filled the consumer queue");
    tokio::time::timeout(Duration::from_secs(2), session.close())
        .await
        .expect("close is independent of replay backpressure")
        .unwrap();
    assert!(supervisor.owned().is_empty());
    while receiver.try_recv().is_ok() {}

    let mut unowned_close = step("initialize", "", cap.clone());
    unowned_close.push_str(&step("session/new", "", json!({"sessionId":"s"})));
    unowned_close.push_str(
        r#"read -r request || exit 2
id=${request#*\"id\":\"}
id=${id%%\"*}
(sleep 0.15; printf '{"jsonrpc":"2.0","id":"%s","result":{}}\n' "$id"; sleep 60) &
exit 19
"#,
    );
    let session = open(launch(&unowned_close)).await.unwrap();
    assert_eq!(
        session.close().await,
        Err(RuntimeFault::SessionClosureUnresolved)
    );
    assert!(supervisor.owned().is_empty());

    script.push_str(&step("initialize", "", cap));
    script.push_str(&step("session/new","",json!({"sessionId":"s","models":models,"configOptions":[
        {"id":"model","category":"model","type":"select","options":[{"value":"gemini-allowed"}],"currentValue":"gemini-allowed"}
    ]})));
    script.push_str(&step(
        "session/set_config_option",
        "",
        json!({"configOptions":[
            {"id":"model","type":"select","options":[{"value":"gemini-allowed"}],"currentValue":"gemini-allowed"}
        ]}),
    ));
    let activity = r#"printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fixture chunk"}}}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"p","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"edit-1"},"options":[{"optionId":"yes","kind":"allow_once","name":"Allow once"}]}}'
read -r answer || exit 5
case "$answer" in *'"optionId":"yes"'*) ;; *) exit 6 ;; esac"#;
    script.push_str(&step(
        "session/prompt",
        activity,
        json!({"stopReason":"end_turn","usage":{"inputTokens":3}}),
    ));
    script.push_str(&step("session/close", "", json!({})));
    script.push_str("read -r end\n");
    let owner = Arc::new(Authority::default());
    let session = scoped_open(launch(&script), SessionOpen::default(), owner.clone())
        .await
        .unwrap();
    assert_eq!(session.retained().unwrap().id(), "s");
    assert_eq!(
        session
            .set_option("model".into(), json!("not-advertised"))
            .await,
        Err(RuntimeFault::InvalidInput)
    );
    session
        .set_option("model".into(), json!("gemini-allowed"))
        .await
        .unwrap();
    *owner.funding.lock().unwrap() = Some(SubscriptionAccess::QuotaLimited);
    assert_eq!(
        session
            .prompt(vec![json!({"type":"text","text":"blocked before wire"})])
            .await,
        Err(RuntimeFault::QuotaLimited)
    );
    *owner.funding.lock().unwrap() = Some(SubscriptionAccess::VerifiedPaidPlan);
    let (result,())=tokio::time::timeout(Duration::from_secs(8),async {
        tokio::join!(session.prompt(vec![json!({"type":"text","text":"fixture"})]),async {
            assert!(matches!(receiver.recv().await,Some(SessionEvent::Update(u)) if u["content"]["text"]=="fixture chunk"));
            let Some(SessionEvent::Decision(request))=receiver.recv().await else{panic!("missing decision")};
            session.decide(request.ticket,Id::new("authorized-human").unwrap(),HumanAnswer::Permission{option_id:"yes".into()}).await.unwrap();
        })
    }).await.unwrap();
    assert_eq!(result.unwrap().usage, Some(json!({"inputTokens":3})));
    session.close().await.unwrap();
    assert!(supervisor.owned().is_empty());

    let mut interrupted_script = step("initialize", "", advertised());
    interrupted_script.push_str(&step(
        "session/new",
        "",
        json!({"sessionId":"s","models":models}),
    ));
    interrupted_script.push_str(r#"read -r prompt || exit 2
sleep 60 &
printf '%s\n' '{"jsonrpc":"2.0","id":"pending","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"work"},"options":[{"optionId":"once","kind":"allow_once","name":"Allow"}]}}'
while [ ! -e crash-active ]; do sleep 0.02; done
exit 19
"#);
    let session = open(launch(&interrupted_script)).await.unwrap();
    {
        let prompt = session.prompt(vec![json!({"type":"text","text":"fixture"})]);
        tokio::pin!(prompt);
        let request = tokio::select! {
            _ = &mut prompt => panic!("turn settled before the permission request"),
            event = receiver.recv() => match event {
                Some(SessionEvent::Decision(request)) => request,
                _ => panic!("missing permission"),
            },
        };
        std::fs::write(cwd.join("crash-active"), []).unwrap();
        let fault = RuntimeFault::TurnInterrupted {
            cause: Box::new(RuntimeFault::Disconnected),
        };
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(8), prompt)
                .await
                .unwrap(),
            Err(fault.clone())
        );
        assert_eq!(session.interrupted().await, Err(fault.clone()));
        assert!(
            matches!(receiver.recv().await, Some(SessionEvent::DecisionCancelled(t)) if t == request.ticket)
        );
        assert_eq!(
            session
                .decide(
                    request.ticket,
                    Id::new("authorized-human").unwrap(),
                    HumanAnswer::Permission {
                        option_id: "once".into()
                    }
                )
                .await,
            Err(fault)
        );
    }
    assert!(supervisor.owned().is_empty());

    // A descendant keeps the agent's pipes open when the root exits. Holding
    // the returned session must not keep the descendant running.
    let crash_script =
        format!("{handshake}sleep 60 &\nwhile [ ! -e exit-now ]; do sleep 0.02; done\nexit 19\n");
    let session = open(launch(&crash_script)).await.unwrap();
    std::fs::write(temp.path().join("exit-now"), []).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        assert_eq!(session.interrupted().await, Err(RuntimeFault::Disconnected));
        while !supervisor.owned().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("root crash settles descendants with the session still held");
    assert_eq!(session.close().await, Err(RuntimeFault::Disconnected));

    // Ignoring TERM forces the native stop grace period to elapse. Aborting a
    // pending handshake on this single async worker must leave that wait to
    // the monitor. Unrelated work resumes while the child is still owned.
    let stubborn =
        launch("trap '' TERM\nread -r request\ntouch ready\nwhile :; do sleep 3; done\n");
    let pending = tokio::spawn(open(stubborn));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !temp.path().join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    pending.abort();
    tokio::spawn(async { tokio::task::yield_now().await })
        .await
        .unwrap();
    assert!(pending.await.is_err());
    assert!(
        !supervisor.owned().is_empty(),
        "the async worker waited for native cleanup"
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        while !supervisor.owned().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let blocked = launch("read -r request\nread -r next_request\n");
    let pending = tokio::spawn(open(blocked));
    tokio::task::yield_now().await;
    let report = supervisor.shutdown(Duration::from_millis(50), Duration::from_secs(3));
    assert!(
        report
            .into_result()
            .unwrap()
            .iter()
            .all(|(_, s)| matches!(s, StopOutcome::Reaped { .. }))
    );
    assert!(matches!(
        pending.await.unwrap(),
        Err(RuntimeFault::Disconnected)
    ));
    assert!(supervisor.owned().is_empty());
}

#[test]
fn a_withdrawn_model_selector_does_not_fall_back_to_an_old_model_list() {
    let mut info = SessionInfo::new(
        "s".into(),
        "1".into(),
        json!({}),
        &json!({
            "models":{"availableModels":[{"modelId":"gemini-a"}]},
            "configOptions":[{"id":"model","category":"model","type":"select",
                              "options":[{"value":"gemini-a"}]}]
        }),
    )
    .unwrap();
    assert!(info.reports_models());
    info.apply_update(&json!({
        "sessionUpdate":"config_option_update",
        "configOptions":[{"id":"model","category":"model","type":"select","options":[]}]
    }))
    .unwrap();
    assert!(!info.reports_models());
    info.update_config_options(vec![]);
    assert!(!info.reports_models());
}

#[test]
fn paid_personal_plan_requires_the_runtime_tier_and_retains_no_account_data() {
    let info = |tier| {
        SessionInfo::new(
            "s".into(),
            "1.5.22".into(),
            json!({}),
            &json!({"_meta":{"antigravity":{"tier":tier}}}),
        )
        .unwrap()
    };
    let paid =
        info(json!({"id":"g1-ultra-tier", "name":"Google AI Ultra", "upgradeUri":"ignored"}));
    assert_eq!(paid.personal_plan, Some(PersonalPlan::GoogleAiUltra));
    assert_eq!(paid.personal_access, PersonalAccess::UnreportedCache);
    assert_eq!(
        info(json!({"id":"g1-pro-tier", "name":"Google AI Pro"})).personal_plan,
        Some(PersonalPlan::GoogleAiPro)
    );
    assert_eq!(
        info(json!({"id":"free-tier", "name":"Google AI Ultra"})).personal_plan,
        None
    );
    assert_eq!(info(json!({"id":"g1-pro-tier"})).personal_plan, None);
}

#[test]
fn hosted_mode_and_config_options_cannot_enable_automatic_tool_approval() {
    let mut info = SessionInfo::new(
        "s".into(),
        "1.5.22".into(),
        json!({}),
        &json!({
            "modes":{"currentModeId":"default", "availableModes":[{"id":"default"}, {"id":"auto"}]},
            "configOptions":[
                {"id":"mode", "type":"select", "options":[{"value":"auto"}]},
                {"id":"thought_level", "type":"select", "options":[{"value":"low"}]}
            ]
        }),
    )
    .unwrap();
    assert!(info.hosted_mode_is_safe());
    assert!(info.reports_sandbox_availability());
    assert!(info.allows_option("thought_level", &json!("low")));
    assert!(!info.allows_option("mode", &json!("auto")));
    assert_eq!(
        info.apply_update(&json!({"sessionUpdate":"current_mode_update", "currentModeId":"auto"})),
        Err(RuntimeFault::UnsupportedConfinement)
    );
    info.modes.as_mut().unwrap()["currentModeId"] = json!("auto");
    assert!(!info.hosted_mode_is_safe());
    info.modes.as_mut().unwrap()["availableModes"] = json!([{"id":"default"}]);
    assert!(!info.reports_sandbox_availability());
}

#[tokio::test]
async fn cached_start_uses_account_model_options_and_never_opens_a_browser_on_signed_out() {
    for signed_in in [true, false] {
        let result = if signed_in {
            json!({"result":{"sessionId":"s","configOptions":[{
            "id":"model","category":"model","type":"select","currentValue":"gemini-a",
            "options":[{"value":"gemini-a","name":"Gemini A"}]}]}})
        } else {
            json!({"error":{"code":-32000,"message":"Authentication required"}})
        };
        let (mut wire, server) = scripted(vec![json!({"result":advertised()}), result]);
        let (version, caps) = wire.initialize(false).await.unwrap();
        let open = wire
            .open_session(&SessionTarget::New, "fixture", version, caps, None)
            .await;
        if signed_in {
            let (info, _) = open.unwrap();
            assert!(info.allows_option("model", &json!("gemini-a")));
            assert!(!info.allows_option("model", &json!("guessed-model")));
        } else {
            assert!(matches!(open, Err(RuntimeFault::SignedOut)));
        }
        let seen = server.await.unwrap();
        assert_eq!(
            seen.iter()
                .map(|f| f["method"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["initialize", "session/new"]
        );
    }
}

#[tokio::test]
async fn retained_session_requires_the_same_runtime_worktree_and_host_account_binding() {
    let caps = json!({"loadSession":true,"sessionCapabilities":{"resume":{}}});
    let info = SessionInfo::new(
        "saved-session".into(),
        "1.2.3".into(),
        caps.clone(),
        &json!({}),
    )
    .unwrap();
    let saved = info.retained("authorized-dir", "authenticated-chat-1".into());
    for (target, method) in [
        (SessionTarget::Load(saved.clone()), "session/load"),
        (SessionTarget::Resume(saved.clone()), "session/resume"),
    ] {
        let (mut wire, server) = scripted(vec![json!({"result":{"configOptions":[]}})]);
        let (restored, _) = wire
            .open_session(
                &target,
                "authorized-dir",
                "1.2.3".into(),
                caps.clone(),
                Some("authenticated-chat-1"),
            )
            .await
            .unwrap();
        assert_eq!(restored.id, "saved-session");
        assert_eq!(server.await.unwrap()[0]["method"], method);
        for (cwd, version, account) in [
            ("outside", "1.2.3", Some("authenticated-chat-1")),
            ("authorized-dir", "other", Some("authenticated-chat-1")),
            ("authorized-dir", "1.2.3", None),
            ("authorized-dir", "1.2.3", Some("another-account")),
        ] {
            let mut wire = Wire::new(&[][..], Vec::new());
            assert!(matches!(
                wire.open_session(&target, cwd, version.into(), caps.clone(), account)
                    .await,
                Err(RuntimeFault::StaleScope)
            ));
            assert!(wire.write.is_empty());
        }
    }
}

#[test]
fn provider_quota_diagnostics_require_an_explicit_typed_violation() {
    let detail = json!({"@type":"type.googleapis.com/google.rpc.QuotaFailure","violations":[{"subject":"private-account"}]});
    for (data, expected) in [
        (
            json!({"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[detail]}}),
            RuntimeFault::QuotaLimited,
        ),
        (
            json!({"code":8,"details":[detail]}),
            RuntimeFault::QuotaLimited,
        ),
        (
            json!({"code":429,"status":"RESOURCE_EXHAUSTED"}),
            RuntimeFault::ProviderError(-32603),
        ),
        (
            json!({"message":"quota exceeded for private-account"}),
            RuntimeFault::ProviderError(-32603),
        ),
    ] {
        let response = json!({"jsonrpc":"2.0","id":"id","error":{"code":-32603,"message":"private-account","data":data}});
        let fault = wire::response(response, "id").unwrap_err();
        assert_eq!(fault, expected);
        assert!(!fault.guidance().contains("private-account"));
    }
}

#[tokio::test]
async fn session_load_replays_updates_only_for_the_bound_session_after_acknowledgement() {
    let caps = json!({"loadSession":true});
    let info = SessionInfo::new("saved".into(), "1".into(), caps.clone(), &json!({})).unwrap();
    let saved = info.retained("worktree", "chat".into());
    for replay_id in ["saved", "wrong"] {
        let (client, server) = tokio::io::duplex(8192);
        let (read, write) = tokio::io::split(client);
        let (server_read, mut server_write) = tokio::io::split(server);
        let server = tokio::spawn(async move {
            let line = BufReader::new(server_read)
                .lines()
                .next_line()
                .await
                .unwrap()
                .unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "session/load");
            let update = json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":replay_id,
                "update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"saved reply"}}}});
            let result = json!({"jsonrpc":"2.0","id":request["id"],"result":{}});
            server_write
                .write_all(&lines(&[update, result]))
                .await
                .unwrap();
        });
        let mut wire = Wire::new(read, write);
        let result = wire
            .open_session(
                &SessionTarget::Load(saved.clone()),
                "worktree",
                "1".into(),
                caps.clone(),
                Some("chat"),
            )
            .await;
        server.await.unwrap();
        if replay_id == "saved" {
            let (restored, history) = result.unwrap();
            assert_eq!(restored.id, "saved");
            assert_eq!(history.len(), 1);
            assert_eq!(history[0]["content"]["text"], "saved reply");
        } else {
            assert!(matches!(result, Err(RuntimeFault::StaleScope)));
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod live;
