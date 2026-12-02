use super::*;
use devworks_core::protocol::Id;
use devworks_core::services::process::tools::RegisteredExecutable;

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
async fn negotiates_only_personal_login_and_opens_the_selected_worktree() {
    let (mut wire, agent) = scripted(vec![
        json!({"result":advertised()}),
        json!({"result":{}}),
        json!({"result":{"sessionId":"s-abc"}}),
    ]);
    assert_eq!(wire.negotiate_personal().await.unwrap(), "1.2.3");
    let cwd = std::env::current_dir().unwrap();
    let cwd = cwd.to_str().unwrap();
    assert_eq!(wire.new_session(cwd).await.unwrap(), "s-abc");
    let frames = agent.await.unwrap();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["params"]["clientCapabilities"], json!({}));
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
        assert_eq!(wire.negotiate_personal().await, Err(expected));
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
        let fault = wire.negotiate_personal().await.unwrap_err();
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
    assert_eq!(
        wire.negotiate_personal().await,
        Err(RuntimeFault::InvalidFrame)
    );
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
        assert_eq!(
            wire.negotiate_personal().await,
            Err(RuntimeFault::InvalidFrame)
        );
        assert_eq!(wire.write.iter().filter(|b| **b == b'\n').count(), 1);
    }
    let oversized = vec![b' '; MAX_FRAME_BYTES + 8];
    let mut wire = Wire::new(oversized.as_slice(), Vec::new());
    assert_eq!(
        wire.negotiate_personal().await,
        Err(RuntimeFault::InvalidFrame)
    );
    assert_eq!(wire.read.buffer().len() + wire.read.get_ref().len(), 7);
}

#[tokio::test]
async fn losing_the_session_creation_acknowledgement_reports_an_unresolved_effect() {
    for response in [
        Vec::new(),
        lines(&[reply(3, json!({"sessionId":""}))]),
        lines(&[reply(2, json!({}))]),
    ] {
        let mut wire = Wire::new(response.as_slice(), Vec::new());
        assert_eq!(
            wire.new_session("fixture").await,
            Err(RuntimeFault::SessionCreationUnresolved)
        );
        assert_eq!(wire.write.iter().filter(|b| **b == b'\n').count(), 1);
    }
}

#[test]
fn registration_builds_only_the_documented_command_with_an_empty_environment() {
    assert_eq!(
        registered_command(&ToolBindings::default()),
        Err(RuntimeFault::MissingExecutable)
    );
    let registered = RegisteredExecutable {
        id: Id::new("agy").unwrap(),
        path: std::env::current_exe().unwrap(),
    };
    let bindings = ToolBindings::new([registered], []).unwrap();
    let command = registered_command(&bindings).unwrap();
    assert_eq!(command.args, ["acp"]);
    assert!(command.clear_env && command.env.is_empty());
    assert!(command.capture_output && command.pipe_stdin && !command.merge_output);
    assert!(command.cwd.is_none());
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
    use devworks_core::ports::storage::{ApplicationStore, WriteOptions, run_write};
    use devworks_core::protocol::{ActorId, Counter, Revision};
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
    let bindings = ToolBindings::new(
        [RegisteredExecutable {
            id: Id::new("agy").unwrap(),
            path: std::env::current_exe().unwrap(),
        }],
        [],
    )
    .unwrap();
    assert_eq!(
        confine_for_project(registered_command(&bindings).unwrap(), &context),
        Err(RuntimeFault::UnsupportedConfinement)
    );
    let supervisor = Arc::new(ProcessSupervisor::new(
        store,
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
    let cwd = cwd.to_str().unwrap();
    let crash = launch("read -r request\nexit 19\n");
    assert!(matches!(
        AntigravitySession::from_owned(crash, cwd).await,
        Err(RuntimeFault::Disconnected)
    ));
    assert!(supervisor.owned().is_empty());

    let mut handshake = String::new();
    for result in [
        advertised(),
        json!({}),
        json!({"sessionId":"fixture-session"}),
    ] {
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
    let session =
        AntigravitySession::from_owned(launch(&format!("{handshake}sleep 60 &\nwait\n")), cwd)
            .await
            .unwrap();
    assert_eq!(session.reported_version(), "1.2.3");
    assert_eq!(session.session_id(), "fixture-session");
    session.close().await.unwrap();
    assert!(supervisor.owned().is_empty());

    // A descendant keeps the agent's pipes open when the root exits. Holding
    // the returned session must not keep the descendant running.
    let crash_script =
        format!("{handshake}sleep 60 &\nwhile [ ! -e exit-now ]; do sleep 0.02; done\nexit 19\n");
    let mut session = AntigravitySession::from_owned(launch(&crash_script), cwd)
        .await
        .unwrap();
    std::fs::write(temp.path().join("exit-now"), []).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        session.interrupted().await;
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
    let pending = tokio::spawn(AntigravitySession::from_owned(stubborn, "fixture"));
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
    let pending = tokio::spawn(AntigravitySession::from_owned(blocked, "fixture"));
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
