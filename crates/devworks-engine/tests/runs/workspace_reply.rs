use super::*;
use devworks_core::protocol::{Counter, OperationState};
use devworks_core::services::sessions::workspace_reply::{CAPABILITY, ReplyIntent};

struct WorkspaceEntropy;
impl devworks_core::ports::http::Entropy for WorkspaceEntropy {
    fn fill(&self, bytes: &mut [u8]) {
        bytes.fill(11);
    }
}

pub(super) fn workspace_ports(f: &Fx, wire: Arc<dyn StreamingHttp>) -> Composition {
    let mut ports = composition(f, None, Arc::new(FakePower::default()));
    // Leave offline Help generation to its own tests. Its bulk writes can obscure the
    // workspace reply journal's progress on the restart test's synchronous test disk.
    ports.use_cases.register(
        "help.generate_capability_docs",
        None,
        Some(Arc::new(UnusedHelpGeneration)),
    );
    ports.application = devworks_engine::ApplicationComposition {
        connections: Some(devworks_engine::ConnectionPorts {
            http: Arc::new(devworks_core::ports::http::NoNetwork),
            secrets: Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
            entropy: Arc::new(WorkspaceEntropy),
            endpoints: None,
        }),
        router: Some(Default::default()),
        sessions: Some(devworks_engine::SessionPorts {
            coordinator: Some(ActorId(id("workspace-coordinator"))),
        }),
        ..Default::default()
    };
    ports.config.providers =
        Some(devworks_engine::providers::driver::ProviderComposition::new(wire));
    ports
}

pub(super) fn open_home(f: &Fx, app: &devworks_engine::Runtime) -> Id {
    open_home_with_key(f, app, "native-home")
}

fn open_home_with_key(f: &Fx, app: &devworks_engine::Runtime, key: &str) -> Id {
    let open = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":1,"requestKey":key,
        "body":{"kind":"sessions.start","scope":{"kind":"Workspace"},"title":"Home"}});
    let session = applied(
        &app.command(&f.user, "sessions.start", open.to_string().as_bytes())
            .unwrap(),
    );
    id(session["id"].as_str().unwrap())
}

#[test]
fn a_protected_home_refusal_settles_and_the_owner_can_send_the_next_turn() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let calls = Arc::new(AtomicUsize::new(0));
    let ports = workspace_ports(&f, Arc::new(AgentWire(calls.clone())));
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        let s = session.clone();
        let owner = devworks_core::context::HostIngress::new(&*f.store).context(
            f.user.principal().clone(), PrincipalKind::Human, id("review-protected-home"),
            id("desktop-ui"), f.user.restore_epoch().clone(), f.user.policy_revision().clone());
        let actor = owner.principal().clone();
        f.tx(move |_, tx| {
            tx.decisions().bind_notification_user(&actor)?;
            let model = "a".repeat(64);
            let now = tx.now_ms();
            tx.router().put_session_pin(&StoredPin {
                session_id:s, pin_id:id("initial-local-home"), revision:1,
                model_id:id(&model), connection_id:id("embedded-local"), upstream_model_id:Some(model.clone()),
                endpoint_profile:Some("EmbeddedLocal".into()),identity_origin:"Resolved".into(),
                intent:json!({"kind":"Model","modelId":model}).to_string(), requested_effort:"Default".into(),
                effective_effort:"Default".into(), required_capabilities:vec![], replaced_pin_id:None,
                reason:"Initial".into(), updated_at_ms:now,
            },None).map(|_|())
        });
        let pick = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":45,"requestKey":f.key(),
            "body":{"kind":"router.pin","sessionId":session,"expectedPinRevision":"1","intent":{"kind":"Model","modelId":"watch-model"},"effort":"Default"}});
        applied(&app.command(&owner,"router.pin",pick.to_string().as_bytes()).unwrap());
        for (i,action) in ["Reject","Stale","Expire","Approve"].into_iter().enumerate() {
            send_workspace(&f,&app,&session,&f.key(),action,"watch-model");
            let pending = tokio::time::timeout(Duration::from_secs(15),async {
                loop {
                    let rows=read(&*f.store,|r|r.decisions().list_approval_sources(&ApprovalSourceFilter{
                        scope:ConfigScope::Workspace,state:Some("Pending".into())},None,8));
                    if let Some(proposal) = rows.iter().find_map(|row|read(&*f.store,|r|r.decisions().approval(&row.id)))
                        {break proposal;}
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("Home must request owner disclosure approval");
            assert_eq!(calls.load(Ordering::SeqCst),0);
            match action {
                "Stale" => {
                    let s=session.clone();
                    f.tx(move |_,tx| {
                        let mut session=tx.sessions().session(&s)?.unwrap();
                        tx.sessions().insert_entry(&StoredEntry{session_id:s,sequence:session.next_sequence,
                            entry_id:id("later-owner-entry"),batch_id:id("later-owner-batch"),context_epoch:session.context_epoch,
                            actor:ActorId(id("user-a")),kind:"UserMessage".into(),created_at_ms:1,
                            body:json!({"kind":"UserMessage","content":[{"kind":"Text","text":"Added owner input"}]})})?;
                        session.revision+=1;session.next_sequence+=1; tx.sessions().update_session(&session)
                    });
                }
                "Expire" => {
                    f.tx(move |_,tx| {
                        let mut row=pending;let prior=row.revision;row.revision+=1;row.state="Expired".into();
                        tx.decisions().put_approval(&row,Some(prior))
                    });
                }
                decision => {
                    let frame=json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":f.key(),
                        "body":{"kind":"approvals.record_human_decision","proposalId":pending.id,"expectedRevision":pending.revision.to_string(),
                        "contentDigest":pending.content_digest,"decision":decision,"rationale":"Reviewed this exact Home request."}});
                    applied(&app.record_human_decision(&owner,frame.to_string().as_bytes()).unwrap());
                }
            }
            let settled=tokio::time::timeout(Duration::from_secs(15),async {
                loop {
                    let ops=read(&*f.store,|r|r.operations().operations_for_capability(CAPABILITY,&[OperationState::ObservedComplete],None,10));
                    if ops.len()==i+1 {break ops;}
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }).await.expect("Home reply must settle on this boot");
            let refused = settled.iter().filter(|op|op.latest_attempt().unwrap().observations.iter()
                .any(|v|v["replySettlement"]["kind"]=="WorkspaceReplyUnavailable")).count();
            assert_eq!(refused,(i+1).min(3));
        }
        assert_eq!(calls.load(Ordering::SeqCst),1);
        app.shutdown().await;
    });
}

#[test]
fn the_native_workspace_coordinator_replies_to_a_saved_home_message() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let calls = Arc::new(AtomicUsize::new(0));
    let ports = workspace_ports(&f, Arc::new(AgentWire(calls.clone())));
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session_id = open_home(&f, &app);
        let command = json!({"protocol":PROTOCOL,"schemaRevision":3,"requestKey":"home-message","sessionId":session_id,
            "expectedSessionRevision":"1","content":[{"kind":"Text","text":"Reply in this Home chat."}],
            "replyRoute":{"intent":{"kind":"Model","modelId":"watch-model"},"effort":"Default"}
        }).to_string();
        applied(&app.command(&f.user, "sessions.append_message", command.as_bytes()).unwrap());
        within("a native workspace reply", async {
            loop {
                let completed = read(&*f.store, |r| r.operations().operations_for_capability(
                    CAPABILITY, &[OperationState::ObservedComplete], None, 10,
                ));
                if let Some(reply) = completed.first() {
                    let attempt = reply.latest_attempt().unwrap();
                    assert!(attempt.observations.iter().any(|v| v["replySettlement"]["kind"] == "WorkspaceReplyCompleted"),
                        "{:?}", attempt.observations);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await;
        let entries = read(&*f.store, |r| r.sessions().entries(&session_id, 0, 30));
        assert!(entries.iter().any(|entry| entry.kind == "AssistantAttempt"
            && entry.body["visibleText"] == "done"), "{entries:?}");
        assert!(replayed(&app.command(&f.user, "sessions.append_message", command.as_bytes()).unwrap()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        app.shutdown().await;
    });
}

#[test]
fn workspace_chat_can_create_and_propose_a_devworks_skill_for_human_installation() {
    const NAME: &str = "verify-release-notes";
    const DRAFT_TOOL: &str = "skills_draft_command";
    const PROPOSE_TOOL: &str = "skills_propose_command";
    const ORIGINAL: &str = "---\nname: verify-release-notes\ndescription: Check release notes against the shipped changes.\n---\n# Verify release notes\nCheck each item against the commit history.";
    const EDIT: &str = "# Verify release notes\nReview the release notes against the tag.";
    const RATIONALE: &str = "Keep release-note verification repeatable.";

    #[derive(Default)]
    struct SkillWire {
        calls: AtomicUsize,
        pending: Mutex<Vec<Value>>,
    }
    impl StreamingHttp for SkillWire {
        fn open(
            &self,
            request: &HttpRequest,
            _: &StreamLimits,
            _: &Cancellation,
        ) -> Result<Box<dyn HttpStream>, TransportError> {
            let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
            let messages = payload["messages"].as_array().unwrap();
            let result = |id| {
                let output = messages
                    .iter()
                    .find(|message| message["role"] == "tool" && message["tool_call_id"] == id)
                    .expect("prior tool result");
                let output: Value =
                    serde_json::from_str(output["content"].as_str().unwrap()).unwrap();
                assert_eq!(output["receipt"]["decision"]["kind"], "Applied", "{output}");
                output["receipt"]["decision"]["result"]["value"].clone()
            };
            let tool_call = |id, name, args: Value| {
                assert!(
                    payload["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| { tool["function"]["name"] == name }),
                    "missing {name} from the offered tool window"
                );
                (
                    json!({"tool_calls":[{"index":0,"id":id,"type":"function",
                    "function":{"name":name,"arguments":args.to_string()}}]}),
                    "tool_calls",
                )
            };
            let draft = |id, text, previous: Option<Value>| {
                let mut args = json!({"name":NAME,"scope":{"kind":"Workspace"},
                    "contentText":text,"rationale":RATIONALE});
                if let Some(previous) = previous {
                    args["instructionId"] = previous["targetId"].clone();
                    args["expectedRevision"] = previous["targetRevision"].clone();
                }
                tool_call(id, DRAFT_TOOL, args)
            };
            let propose = |call, id, revision| {
                let record = result(id);
                assert_eq!(record["state"], "Draft");
                assert_eq!(record["revision"], revision);
                assert_eq!(record["approved"], false);
                let digest = record["applicability"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|label| label.as_str()?.strip_prefix("digest:"))
                    .unwrap();
                tool_call(
                    call,
                    PROPOSE_TOOL,
                    json!({"instructionId":record["id"],
                    "expectedRevision":record["revision"],"contentDigest":digest}),
                )
            };
            let (delta, finish) = match self.calls.fetch_add(1, Ordering::SeqCst) {
                0 => {
                    assert!(
                        payload["tools"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|tool| { tool["function"]["name"] == PROPOSE_TOOL }),
                        "the first tool window should contain both skill commands"
                    );
                    draft("draft-skill", ORIGINAL, None)
                }
                1 => propose("propose-skill", "draft-skill", "1"),
                2 => {
                    self.pending.lock().unwrap().push(result("propose-skill"));
                    (
                        json!({"content":"Review the new skill in Approvals."}),
                        "stop",
                    )
                }
                3 => {
                    assert!(
                        messages.iter().any(|message| {
                            message["role"] == "system"
                                && message["content"]
                                    .to_string()
                                    .contains("verify-release-notes (skills-harness, revision 1")
                        }),
                        "the next reply should receive the approved skill"
                    );
                    let previous = self.pending.lock().unwrap()[0].clone();
                    draft("draft-edit", EDIT, Some(previous))
                }
                4 => propose("propose-edit", "draft-edit", "2"),
                5 => {
                    self.pending.lock().unwrap().push(result("propose-edit"));
                    (json!({"content":"Review the edit in Approvals."}), "stop")
                }
                _ => panic!("unexpected workspace request"),
            };
            let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
            Ok(Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
            }))
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let harness = f.h.root.join("devworks-skills");
    let shared = f.h.root.join("shared-skills");
    std::fs::create_dir_all(&shared).unwrap();
    let path = harness.join(NAME).join("SKILL.md");
    let wire = Arc::new(SkillWire::default());
    let mut ports = workspace_ports(&f, wire.clone());
    ports.config.instructions = Some(devworks_engine::runtime::InstructionComposition {
        source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
        files: Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(
            &harness,
        )),
        roots: devworks_core::services::instructions::SkillRoots {
            shared: Some(shared.clone()),
            harness,
        },
        suites: None,
    });
    runtime().block_on(async {
        use devworks_core::protocol::results::OperationResult;
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        let decide = |proposal: &Value, revision: i64, verdict: &str| {
            assert_eq!(proposal["state"], "Pending");
            let inspect = json!({"mode":"Query","protocol":PROTOCOL,"schemaRevision":3,
                "queryId":f.key(),"body":{"kind":"approvals.inspect","proposalId":proposal["id"]}});
            let DomainQueryReply::Result {
                result: OperationResult::ApprovalsInspect { value },
                ..
            } = app
                .query(&f.user, "approvals.inspect", inspect.to_string().as_bytes())
                .unwrap()
            else {
                panic!("expected exact skill review")
            };
            let detail = json!(value);
            let review = &detail["reviewedContent"];
            assert_eq!(review["revision"], revision);
            assert_eq!(review["author"], "workspace-coordinator");
            assert_eq!(review["origin"]["provenance"]["sessionId"], json!(session));
            assert_eq!(review["origin"]["rationale"], RATIONALE);
            let evaluation = &review["evaluation"];
            let reason = devworks_core::services::evals::adoption::decision_reason(
                evaluation,
                "Reviewed the exact revision",
                evaluation["overrideRequired"] == true,
            )
            .unwrap();
            let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,
                "requestKey":f.key(),"body":{"kind":"approvals.record_human_decision",
                "proposalId":proposal["id"],"expectedRevision":proposal["revision"],
                "contentDigest":proposal["contentDigest"],"decision":verdict,"rationale":reason}});
            applied(
                &app.record_human_decision(&f.user, frame.to_string().as_bytes())
                    .unwrap(),
            );
        };
        send_workspace(
            &f,
            &app,
            &session,
            "author-skill",
            "Create the release notes skill.",
            "watch-model",
        );
        wait_for_replies(&f, 1).await;
        assert!(!path.exists());
        assert!(app.effective_skills().unwrap().skills.is_empty());
        decide(&wire.pending.lock().unwrap()[0], 1, "Approve");
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ORIGINAL);
        assert_eq!(app.effective_skills().unwrap().skills[0].revision, 1);

        send_workspace(
            &f,
            &app,
            &session,
            "edit-skill",
            "Update the release notes skill.",
            "watch-model",
        );
        wait_for_replies(&f, 2).await;
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ORIGINAL);
        let proposed = wire.pending.lock().unwrap()[1].clone();
        decide(&proposed, 2, "Reject");
        app.approval_resumes().tick().await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), ORIGINAL);
        assert_eq!(std::fs::read_dir(shared).unwrap().count(), 0);
        let history = json!({"mode":"Query","protocol":PROTOCOL,"schemaRevision":8,
            "queryId":f.key(),"body":{"kind":"skills.history",
            "instructionId":proposed["targetId"],"page":{"limit":10}}});
        let DomainQueryReply::Result {
            result: OperationResult::SkillsHistory { value },
            ..
        } = app
            .query(&f.user, "skills.history", history.to_string().as_bytes())
            .unwrap()
        else {
            panic!("expected skill history")
        };
        let revisions = json!(value);
        let rejected = &revisions["items"][0];
        assert_eq!(rejected["revision"], "2");
        assert_eq!(rejected["approvalOutcome"], "Rejected");
        assert_eq!(rejected["author"], "workspace-coordinator");
        assert_eq!(rejected["sessionId"], json!(session));
        assert_eq!(rejected["rationale"], RATIONALE);
        assert_eq!(revisions["items"][1]["approvalOutcome"], "Approved");
        app.shutdown().await;
    });
}

#[test]
fn workspace_coordinator_uses_discovered_codex_tools_and_routes_without_a_model_selection() {
    use devworks_core::ports::http::{HttpError, HttpResponse, HttpTransport};
    use devworks_core::ports::secrets::{Secret, SecretKey, SecretStore, SessionSecrets};
    use devworks_core::providers::profiles::account_digest;
    use devworks_core::services::router::connections::{
        auth::{Credential, Tokens},
        discovered_model_id,
    };
    use std::sync::atomic::AtomicBool;

    const PROFILE: &str = "CodexSubscriptionResponses";
    const ENDPOINT: &str = "https://chatgpt.com/backend-api/codex";
    const NEWEST: &str = "gpt-6.2-sol";
    const OLDER: &str = "gpt-6.1-sol";
    const TOOL: &str = "issues_get_query";
    const CALL: &str = "codex-issue-read";

    #[derive(Default)]
    struct Codex {
        reports_tools: AtomicBool,
        models_sent: Mutex<Vec<String>>,
    }
    impl HttpTransport for Codex {
        fn send(&self, request: &HttpRequest) -> Result<HttpResponse, HttpError> {
            assert!(request.url.starts_with(&format!("{ENDPOINT}/models?")));
            let mut newest = json!({"slug":NEWEST,"context_window":128000});
            if self.reports_tools.load(Ordering::SeqCst) {
                newest["tool_mode"] = json!("code_mode_only");
            }
            Ok(HttpResponse {
                status: 200,
                body: json!({"models":[newest,{"slug":OLDER,"context_window":128000}]})
                    .to_string()
                    .into_bytes(),
            })
        }
    }
    impl StreamingHttp for Codex {
        fn open(
            &self,
            request: &HttpRequest,
            _: &StreamLimits,
            _: &Cancellation,
        ) -> Result<Box<dyn HttpStream>, TransportError> {
            assert_eq!(request.url, format!("{ENDPOINT}/responses"));
            let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
            let values = |name: &str| {
                request
                    .headers
                    .iter()
                    .filter(|(header, _)| header.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value.as_str())
                    .collect::<Vec<_>>()
            };
            assert_eq!(values("Content-Type"), ["application/json"]);
            assert_eq!(
                values("session_id"),
                [payload["prompt_cache_key"].as_str().unwrap()]
            );
            let model = payload["model"].as_str().unwrap();
            self.models_sent.lock().unwrap().push(model.to_owned());
            let input = payload["input"].as_array().unwrap();
            let tool_output = input
                .iter()
                .find(|item| item["type"] == "function_call_output" && item["call_id"] == CALL);
            let item = if let Some(output) = tool_output {
                assert!(output["output"].as_str().unwrap().contains("root-i"));
                json!({"type":"message","id":"codex-answer","role":"assistant",
                    "content":[{"type":"output_text","text":"Codex tool round trip complete"}]})
            } else {
                let tools = payload["tools"].as_array().unwrap();
                assert!(tools.iter().all(|tool| tool["strict"] == false));
                assert!(tools.iter().any(|tool| {
                    tool["name"] == TOOL
                        && tool["type"] == "function"
                        && tool["parameters"].is_object()
                }));
                json!({"type":"function_call","id":"codex-call-item","call_id":CALL,"name":TOOL,
                    "arguments":"{\"workId\":\"root-i\",\"detailLevel\":\"Summary\"}",
                    "status":"completed"})
            };
            let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
            let metadata = json!({"type":"response.metadata","response_id":"codex-reply",
                "sequence_number":2,"metadata":{}});
            let completed = json!({"type":"response.completed","response":{"model":model,
                "status":"completed","output":[item],"usage":{"input_tokens":1,"output_tokens":1}}});
            Ok(Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(
                    format!("data: {done}\n\ndata: {metadata}\n\ndata: {completed}\n\n")
                        .into_bytes(),
                ),
            }))
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    let secrets = Arc::new(SessionSecrets::new());
    let key = id("codex-fixture-secret");
    let expiry = i64::MAX / 2;
    secrets
        .put(
            &SecretKey::new(f.store.info().store_id.0.as_str(), key.clone()),
            &Credential::OAuth(Tokens {
                access: Secret::new("fixture-access"),
                refresh: Secret::new("fixture-refresh"),
                expires_at_ms: expiry,
                account: Some("fixture-account".into()),
            })
            .to_secret(),
        )
        .unwrap();
    let connection = id("codex-fixture");
    let connection_id = connection.clone();
    f.tx(move |_, tx| {
        let now = tx.now_ms();
        let restore_epoch = tx.store().restore_epoch;
        tx.router().put_connection(
            &StoredConnection {
                id: connection_id,
                name: "Fixture Codex".into(),
                profile: PROFILE.into(),
                endpoint: ENDPOINT.into(),
                enabled: true,
                local_free: false,
                open_router: None,
                credential_ref: Some(key),
                credential_revision: 1,
                credential_epoch: Some(restore_epoch),
                lifecycle: "Connected".into(),
                state_reason: None,
                account_revision: 1,
                refresh_operation_id: None,
                account_digest: Some(account_digest("fixture-account")),
                access_expires_at_ms: Some(expiry),
                risk: None,
                discovered: None,
                discovered_at_ms: None,
                healthy: Some(true),
                checked_at_ms: Some(now),
                revision: 1,
                created_at_ms: now,
                updated_at_ms: now,
            },
            None,
        )?;
        Ok(())
    });

    let wire = Arc::new(Codex::default());
    let mut ports = workspace_ports(&f, wire.clone());
    let connections = ports.application.connections.as_mut().unwrap();
    connections.http = wire.clone();
    connections.secrets = secrets;
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let refresh = |key| {
            let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":2,
                "requestKey":key,"body":{"kind":"router.configure","action":{
                    "kind":"SignIn","connectionId":connection,"action":"Inspect"}}});
            applied(
                &app.command(&f.user, "router.configure", frame.to_string().as_bytes())
                    .unwrap(),
            );
        };
        refresh("codex-inventory-old");
        let discovered = discovered_model_id(PROFILE, &connection, NEWEST);
        let tools = || {
            read(&*f.store, |r| r.router().route_model(&discovered))
                .unwrap()
                .tools
        };
        assert!(!tools());

        let send = |key: &str, intent: Option<Value>| {
            let session = open_home_with_key(&f, &app, &format!("open-{key}"));
            let mut frame = json!({"protocol":PROTOCOL,"schemaRevision":3,"requestKey":key,
                "sessionId":session,"expectedSessionRevision":"1",
                "content":[{"kind":"Text","text":"Read the fixture issue."}]});
            if let Some(intent) = intent {
                frame["replyRoute"] = json!({"intent":intent,"effort":"Default"});
            }
            applied(
                &app.command(
                    &f.user,
                    "sessions.append_message",
                    frame.to_string().as_bytes(),
                )
                .unwrap(),
            );
            session
        };
        let fallback = send("codex-default-fallback", None);
        wait_for_replies(&f, 1).await;
        assert_eq!(*wire.models_sent.lock().unwrap(), [OLDER, OLDER]);

        wire.reports_tools.store(true, Ordering::SeqCst);
        refresh("codex-inventory-with-tools");
        assert!(tools(), "refresh must repair the existing row");
        let mut sessions = vec![fallback];
        for (index, (key, intent)) in [
            ("codex-default", json!({"kind":"Tier","tier":"High"})),
            (
                "codex-latest",
                json!({"kind":"Model","modelId":"sol-latest"}),
            ),
            ("codex-exact", json!({"kind":"Model","modelId":discovered})),
        ]
        .into_iter()
        .enumerate()
        {
            sessions.push(send(key, Some(intent)));
            wait_for_replies(&f, index + 2).await;
        }
        assert_eq!(
            *wire.models_sent.lock().unwrap(),
            [OLDER, OLDER, NEWEST, NEWEST, NEWEST, NEWEST, NEWEST, NEWEST]
        );
        for session in sessions {
            let entries = read(&*f.store, |r| r.sessions().entries(&session, 0, 30));
            assert!(entries.iter().any(|entry| entry.kind == "AssistantAttempt"
                && entry.body["visibleText"] == "Codex tool round trip complete"));
        }
        app.shutdown().await;
    });
}

#[test]
fn workspace_anthropic_reply_sends_compatible_tools_and_distinguishes_provider_refusals() {
    use devworks_core::ports::secrets::{Secret, SecretKey, SecretStore, SessionSecrets};
    use devworks_core::services::router::connections::auth::Credential;
    use devworks_engine::WorkspaceReplyStatus;

    #[derive(Default)]
    struct Wire(AtomicUsize);
    impl StreamingHttp for Wire {
        fn open(
            &self,
            request: &HttpRequest,
            _: &StreamLimits,
            _: &Cancellation,
        ) -> Result<Box<dyn HttpStream>, TransportError> {
            assert!(request.url.ends_with("/v1/messages"));
            let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
            let tools = payload["tools"].as_array().unwrap();
            assert!(!tools.is_empty());
            for tool in tools {
                let schema = &tool["input_schema"];
                for keyword in ["oneOf", "allOf", "anyOf"] {
                    assert!(
                        schema.get(keyword).is_none(),
                        "{} leaked {keyword}",
                        tool["name"]
                    );
                }
            }
            assert!(tools.iter().any(|tool| {
                tool["input_schema"]["description"]
                    .as_str()
                    .is_some_and(|text| text.contains("Input variant rules"))
            }));
            let call = self.0.fetch_add(1, Ordering::SeqCst);
            let (status, content_type, response) = if call == 0 {
                let events = [
                    json!({"type":"message_start","message":{"id":"msg_fixture","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":0}}}),
                    json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                    json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A reply from Claude"}}),
                    json!({"type":"content_block_stop","index":0}),
                    json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
                    json!({"type":"message_stop"}),
                ];
                let response = events
                    .iter()
                    .map(|event| format!("data: {event}\n\n"))
                    .collect::<String>();
                (200, "text/event-stream", response)
            } else if call == 1 {
                (
                    400,
                    "application/json",
                    json!({"type":"error","error":{"type":"invalid_request_error",
                    "message":"The request is invalid."}})
                    .to_string(),
                )
            } else {
                (
                    400,
                    "application/json",
                    json!({"type":"error","error":{"type":"invalid_request_error",
                    "message":"Your credit balance is too low to access the Anthropic API."}})
                    .to_string(),
                )
            };
            Ok(Box::new(AgentStream {
                head: ResponseHead {
                    status,
                    headers: vec![("content-type".into(), content_type.into())],
                },
                body: Some(response.into_bytes()),
            }))
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let key = id("mock-anthropic-key");
    let secrets = Arc::new(SessionSecrets::new());
    secrets
        .put(
            &SecretKey::new(f.store.info().store_id.0.as_str(), key.clone()),
            &Credential::ApiKey(Secret::new("fixture-only")).to_secret(),
        )
        .unwrap();
    f.tx(move |_, tx| {
        let mut connection = tx.router().connection(&id("watch-connection"))?.unwrap();
        connection.id = id("anthropic-connection");
        connection.profile = "AnthropicMessages".into();
        connection.endpoint = "https://api.anthropic.com".into();
        connection.credential_ref = Some(key);
        connection.credential_revision = 1;
        connection.credential_epoch = Some(tx.store().restore_epoch);
        connection.checked_at_ms = Some(tx.now_ms());
        tx.router().put_connection(&connection, None)?;
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        model.id = id("anthropic-model");
        model.endpoint_profile = connection.profile;
        model.upstream_model_id = "claude-opus-5-5".into();
        model.connection_id = Some(connection.id);
        model.context_tokens = Some(128_000);
        tx.router().put_route_model(&model, None)
    });
    let wire = Arc::new(Wire::default());
    let mut ports = workspace_ports(&f, wire.clone());
    ports.application.connections.as_mut().unwrap().secrets = secrets;
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        send_workspace(
            &f,
            &app,
            &session,
            "anthropic-reply",
            "Hello",
            "anthropic-model",
        );
        wait_for_replies(&f, 1).await;
        assert!(
            read(&*f.store, |r| r.sessions().entries(&session, 0, 30))
                .iter()
                .any(|entry| entry.body["visibleText"] == "A reply from Claude")
        );
        send_workspace(
            &f,
            &app,
            &session,
            "provider-refusal",
            "Hello",
            "anthropic-model",
        );
        within(
            "workspace coordinator reports the provider rejection",
            async {
                while app.workspace_reply_status(&f.user, &session).unwrap()
                    != Some(WorkspaceReplyStatus::ProviderRejected)
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            },
        )
        .await;
        send_workspace(
            &f,
            &app,
            &session,
            "billing-limit",
            "Hello",
            "anthropic-model",
        );
        within("workspace coordinator reports the billing limit", async {
            loop {
                match app.workspace_reply_status(&f.user, &session).unwrap() {
                    Some(WorkspaceReplyStatus::BillingLimit) => break,
                    Some(WorkspaceReplyStatus::Unavailable) => {
                        panic!("lost the provider billing reason")
                    }
                    _ => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await;
        assert_eq!(wire.0.load(Ordering::SeqCst), 3);
        assert!(read(&*f.store, |r| r.router().cooldowns()).is_empty());
        app.shutdown().await;
    });
}

pub(super) async fn wait_for_replies(f: &Fx, n: usize) {
    within("native workspace replies settle", async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let complete = read(&*f.store, |r| {
                r.operations().operations_for_capability(
                    CAPABILITY,
                    &[OperationState::ObservedComplete],
                    None,
                    10,
                )
            });
            if complete.len() == n {
                assert!(
                    complete.iter().all(|reply| reply
                        .latest_attempt()
                        .unwrap()
                        .observations
                        .iter()
                        .any(|value| {
                            value["replySettlement"]["kind"] == "WorkspaceReplyCompleted"
                                || value["reconciliation"]["evidence"]["kind"]
                                    == "WorkspaceReplyCompleted"
                        })),
                    "{complete:?}"
                );
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                let pending = read(&*f.store, |r| r.operations().operations_for_capability(
                    CAPABILITY, &[OperationState::OutcomeUnknown, OperationState::RetryPending,
                    OperationState::Dispatching, OperationState::IntentRecorded, OperationState::Failed],
                    None, 10,
                ));
                let queue = read(&*f.store, |r| r.queue().status(
                    devworks_core::services::sessions::workspace_reply::CONSUMER));
                panic!("workspace replies stalled: {pending:?}; finished: {complete:?}; queue: {queue:?}");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

pub(super) fn send_workspace(
    f: &Fx,
    app: &devworks_engine::Runtime,
    session: &Id,
    key: &str,
    text: &str,
    model: &str,
) {
    let current = read(&*f.store, |r| r.sessions().session(session)).unwrap();
    let frame = json!({"protocol":PROTOCOL,"schemaRevision":3,"requestKey":key,
        "sessionId":session,"expectedSessionRevision":current.revision.to_string(),
        "content":[{"kind":"Text","text":text}],
        "replyRoute":{"intent":{"kind":"Model","modelId":model},"effort":"Default"}
    });
    applied(
        &app.command(
            &f.user,
            "sessions.append_message",
            frame.to_string().as_bytes(),
        )
        .unwrap(),
    );
}

#[test]
fn a_workspace_reply_offers_and_finishes_every_selected_tool_window() {
    use devworks_core::ports::mcp::{
        McpEndpoint, McpRemote, McpRemoteFault, RemoteCatalog, RemoteTool,
    };
    use std::collections::HashSet;

    #[derive(Default)]
    struct LaterWindowTool(std::sync::atomic::AtomicUsize);
    impl McpRemote for LaterWindowTool {
        fn connect(&self, _: &InvocationContext, _: &McpEndpoint) -> Result<(), McpRemoteFault> {
            Ok(())
        }
        fn discover(&self, _: &Id) -> Result<RemoteCatalog, McpRemoteFault> {
            Err(McpRemoteFault::Unreachable)
        }
        fn call_tool(&self, _: &Id, name: &str, args: Value) -> Result<Value, McpRemoteFault> {
            assert!(name.starts_with("fixture_"));
            assert_eq!(args, json!({}));
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(json!({"content":[{"type":"text","text":"later window tool succeeded"}]}))
        }
        fn read_resource(&self, _: &Id, _: &str) -> Result<Value, McpRemoteFault> {
            Err(McpRemoteFault::Unreachable)
        }
        fn get_prompt(&self, _: &Id, _: &str, _: Value) -> Result<Value, McpRemoteFault> {
            Err(McpRemoteFault::Unreachable)
        }
        fn disconnect(&self, _: &Id) -> Result<(), McpRemoteFault> {
            Ok(())
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    f.tx(|_, tx| {
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        model.context_tokens = Some(128_000);
        tx.router().put_route_model(&model, Some(model.revision))
    });
    let wire = Arc::new(WorkspaceWire {
        later_window_call_at: Some(3),
        ..WorkspaceWire::answers_only()
    });
    let remote = Arc::new(LaterWindowTool::default());
    let factory_remote = remote.clone();
    let mut ports = workspace_ports(&f, wire.clone());
    ports.application.mcp = true;
    ports.config.mcp = Some(devworks_engine::runtime::McpComposition {
        validator: Arc::new(devworks_adapters::packages::JsonSchemaValidator),
        factory: Arc::new(move |_, _| factory_remote.clone()),
    });
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let catalog = app.mcp_service().unwrap().clone();
        let mut selected = HashSet::new();
        for server in 0..3 {
            let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":8,
                "requestKey":format!("workspace-tool-server-{server}"),
                "body":{"kind":"mcp.configure","scope":{"kind":"Workspace"},
                    "name":format!("Fixture server {server}"),
                    "transport":{"kind":"Http","endpoint":format!("http://127.0.0.1:{}/mcp", 31_000 + server)}}});
            let configured = applied(&app.command(
                &f.user, "mcp.configure", frame.to_string().as_bytes(),
            ).unwrap());
            let server = id(configured["id"].as_str().unwrap());
            let catalog = catalog.clone();
            let ids = f.tx(move |_, tx| {
                let configured = catalog.publish_remote_catalog(
                    tx,
                    &ConfigScope::Workspace,
                    &server,
                    &Revision::new(1).unwrap(),
                    RemoteCatalog {
                        tools: (0..90).map(|n| RemoteTool {
                            name: format!("fixture_{n}"),
                            description: "Read a fixture".into(),
                            input_schema: json!({"type":"object","properties":{}}),
                            output_schema: None,
                            read_only_hint: true,
                            title: None,
                            destructive_hint: None,
                        }).collect(),
                        resources: vec![],
                        prompts: vec![],
                    },
                )?;
                assert_eq!(configured.selected_tool_ids.0.len(), 90);
                Ok(configured.selected_tool_ids.0)
            });
            selected.extend(ids.iter().map(|id| {
                let digest = id.as_str().strip_prefix("mcp-").unwrap();
                format!("mcp_{}", &digest[..60])
            }));
        }
        let session = open_home(&f, &app);
        send_workspace(&f, &app, &session, "windowed-home", "Check the selected tools", "watch-model");
        wait_for_replies(&f, 1).await;
        let entries = read(&*f.store, |snapshot| snapshot.sessions().entries(&session, 0, 100));
        let answers: Vec<_> = entries.iter().filter(|entry| entry.kind == "AssistantAttempt")
            .map(|entry| &entry.body["visibleText"]).collect();
        assert_eq!(answers, [&json!("First answer")]);
        let (offered, selection) = read(&*f.store, |snapshot| {
            catalog.selected_tool_materials_with_fence(&f.user, snapshot)
        });
        let deselected = {
            let requests = wire.requests.lock().unwrap();
            let [first, second] = requests.as_slice() else {
                panic!("expected two tool windows, found {}", requests.len());
            };
            let aliases = |request: &Value| {
                request["tools"].as_array().unwrap().iter().map(|tool| {
                    tool["function"]["name"].as_str().unwrap().to_owned()
                }).collect::<HashSet<_>>()
            };
            let first_tools = aliases(first);
            let second_tools = aliases(second);
            assert_eq!(first_tools.len(), 256);
            assert!(first_tools.is_disjoint(&second_tools));
            assert_eq!(selected.len(), 270);
            assert!(!selected.is_disjoint(&second_tools));
            assert!(selected.iter().all(|name| first_tools.contains(name) || second_tools.contains(name)));
            assert!(first.to_string().contains("successive windows"));
            assert!(second.to_string().contains("Check the selected tools"));
            offered.iter().find(|tool| second_tools.contains(&tool.alias.wire_name)).unwrap()
        };
        let current = selection.clone();
        f.tx(move |_, tx| current.check(tx.configuration()));
        // Commit a real selection change between the catalog read and send admission.
        let remaining = offered.iter()
            .filter(|tool| tool.server_id == deselected.server_id
                && tool.capability_id != deselected.capability_id)
            .map(|tool| &tool.capability_id)
            .collect::<Vec<_>>();
        let change = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":8,
            "requestKey":"deselect-later-window-tool",
            "body":{"kind":"mcp.select_tools","scope":{"kind":"Workspace"},
                "serverId":deselected.server_id,"expectedRevision":deselected.server_revision,
                "expectedCatalogRevision":deselected.catalog_revision,"toolIds":remaining}});
        applied(&app.command(&f.user, "mcp.select_tools", change.to_string().as_bytes()).unwrap());
        let admission = f.tx(move |_, tx| Ok(selection.check(tx.configuration())));
        assert!(matches!(admission, Err(StorageError::ScopeDenied)));
        let (current, refreshed) = read(&*f.store, |snapshot| {
            catalog.selected_tool_materials_with_fence(&f.user, snapshot)
        });
        assert_eq!(current.len(), 269);
        assert!(current.iter().all(|tool| tool.capability_id != deselected.capability_id));
        f.tx(move |_, tx| refreshed.check(tx.configuration()));

        send_workspace(&f, &app, &session, "later-window-tool", "Read a fixture tool", "watch-model");
        wait_for_replies(&f, 2).await;
        let entries = read(&*f.store, |snapshot| snapshot.sessions().entries(&session, 0, 100));
        assert_eq!(remote.0.load(Ordering::SeqCst), 1, "{entries:?}");
        {
            let requests = wire.requests.lock().unwrap();
            let [_, _, _, _, followup, final_window] = requests.as_slice() else {
                panic!("expected two windows before and after the later tool call");
            };
            for request in [followup, final_window] {
                assert!(request.to_string().contains("later window tool succeeded"));
            }
        }
        assert_eq!(entries.iter().filter(|entry| entry.kind == "AssistantAttempt").count(), 2);
        app.shutdown().await;
    });
}

#[test]
fn a_workspace_reply_reuses_the_session_after_an_explicit_model_change() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    f.tx(|_, tx| {
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        model.id = id("second-workspace-model");
        model.upstream_model_id = "second-fixture-model".into();
        model.position = 2;
        tx.router().put_route_model(&model, None)?;
        Ok(())
    });
    let wire = Arc::new(WorkspaceWire::answers_only());
    runtime().block_on(async {
        let app = boot(workspace_ports(&f, wire.clone())).await.unwrap();
        let session = open_home(&f, &app);
        send_workspace(&f, &app, &session, "start-workspace-model", "The first context", "watch-model");
        wait_for_replies(&f, 1).await;
        let pin = read(&*f.store, |r| r.router().session_pin(&session)).unwrap();
        let change = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":1,"requestKey":"repin-workspace",
            "body":{"kind":"router.pin","sessionId":session,"expectedPinRevision":pin.revision.to_string(),
                "intent":{"kind":"Model","modelId":"second-workspace-model"},"effort":"Default"}});
        applied(&app.command(&f.user, "router.pin", change.to_string().as_bytes()).unwrap());
        send_workspace(&f, &app, &session, "changed-workspace-model", "The second context", "second-workspace-model");
        wait_for_replies(&f, 2).await;
        {
            let requests = wire.requests.lock().unwrap();
            let [before, after] = requests.as_slice() else { panic!("expected exactly two provider calls") };
            assert_eq!(before["model"], "fixture-model");
            assert_eq!(after["model"], "second-fixture-model");
            assert!(after.to_string().contains("The first context"));
            assert!(after.to_string().contains("The second context"));
        }
        assert_eq!(read(&*f.store, |r| r.sessions().session(&session)).unwrap().context_epoch, 1);
        app.shutdown().await;
    });
}

fn structured_workspace_ports(f: &Fx, wire: Arc<WorkspaceWire>) -> Composition {
    use devworks_core::protocol::provider::{EndpointProfile, NativeBinding};
    use devworks_core::providers::capabilities::{Capabilities, Support};
    let mut ports = workspace_ports(f, wire);
    let mut capabilities = Capabilities::unknown(NativeBinding {
        connection_id: id("watch-connection"),
        account_revision: Revision::new(1).unwrap(),
        endpoint_profile: EndpointProfile::CompatibleChat,
        model_id: id("watch-model"),
        context_epoch: Counter::new(0).unwrap(),
    });
    capabilities.structured_output = Support::Supported;
    ports
        .config
        .providers
        .as_mut()
        .unwrap()
        .capabilities
        .push(capabilities);
    ports
}

fn direct_desktop_owner(f: &Fx) -> InvocationContext {
    devworks_core::context::HostIngress::new(&*f.store).context(
        f.user.principal().clone(),
        PrincipalKind::Human,
        id("app-owner-input"),
        id("desktop-ui"),
        Counter::new(f.store.info().restore_epoch).unwrap(),
        Revision::new(1).unwrap(),
    )
}

fn structured_message(f: &Fx, session: &Id, key: &str) -> Value {
    let current = read(&*f.store, |r| r.sessions().session(session)).unwrap();
    json!({"protocol":PROTOCOL,"schemaRevision":46,"requestKey":key,
        "sessionId":session,"expectedSessionRevision":current.revision.to_string(),
        "content":[{"kind":"Text","text":"Give a structured answer."}],
        "replyRoute":{"intent":{"kind":"Model","modelId":"watch-model"},"effort":"Default"},
        "replyOutputSchema":devworks_core::providers::chat_reply::reference()})
}

#[test]
fn a_structured_home_reply_requires_direct_owner_input_and_the_exact_schema() {
    use devworks_core::protocol::results::{DomainCommandReply, DomainDecision};
    use devworks_core::services::navigation::NavigationContextService;
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let wire = Arc::new(WorkspaceWire::default());
    *wire.release_first.0.lock().unwrap() = true;
    let mut ports = structured_workspace_ports(&f, wire.clone());
    ports.use_cases.register(
        "ui.current_screen",
        Some(Arc::new(NavigationContextService::default())),
        None,
    );
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        let owner = direct_desktop_owner(&f);
        let frame = structured_message(&f, &session, "structured-home");
        let received = app.desktop_control_epoch();
        let not_applied = |outcome| {
            !matches!(outcome, Ok(DomainCommandReply::Recorded { receipt, .. })
                if matches!(receipt.decision, DomainDecision::Applied { .. }))
        };
        assert!(not_applied(app.command(
            &f.user,
            "sessions.append_message",
            frame.to_string().as_bytes()
        )));
        assert!(not_applied(app.command(
            &owner,
            "sessions.append_message",
            frame.to_string().as_bytes()
        )));
        assert!(not_applied(app.append_home_reply_received(
            &f.user,
            frame.to_string().as_bytes(),
            received,
        )));
        let decoded = devworks_core::admission::decode(
            devworks_core::admission::Selection {
                operation: "sessions.append_message",
                mode: devworks_core::registry::Mode::Command,
            },
            frame.to_string().as_bytes(),
        )
        .unwrap();
        let devworks_core::admission::CallerKey::Command(key) = &decoded.key else {
            unreachable!();
        };
        let bound = devworks_core::context::HostIngress::new(&*f.store)
            .home_reply_options_context(&owner, key, &decoded.fingerprint, received)
            .unwrap();
        let mut changed = frame.clone();
        changed["requestKey"] = json!("different-home-frame");
        assert!(not_applied(app.command(
            &bound,
            "sessions.append_message",
            changed.to_string().as_bytes(),
        )));
        changed["content"][0]["text"] = json!("Different contents");
        changed["requestKey"] = frame["requestKey"].clone();
        assert!(not_applied(app.command(
            &bound,
            "sessions.append_message",
            changed.to_string().as_bytes(),
        )));
        let mut old = frame.clone();
        old["schemaRevision"] = json!(33);
        assert!(not_applied(app.command(
            &owner,
            "sessions.append_message",
            old.to_string().as_bytes()
        )));
        let mut substituted = frame.clone();
        substituted["replyOutputSchema"]["revision"] = json!("2");
        substituted["requestKey"] = json!("unsupported-reply-schema");
        assert!(not_applied(app.append_home_reply_received(
            &owner,
            substituted.to_string().as_bytes(),
            received,
        )));
        assert!(wire.requests.lock().unwrap().is_empty());

        applied(
            &app.append_home_reply_received(
                &owner,
                frame.to_string().as_bytes(),
                app.desktop_control_epoch(),
            )
            .unwrap(),
        );
        wait_for_replies(&f, 1).await;
        assert!(replayed(
            &app.command(
                &owner,
                "sessions.append_message",
                frame.to_string().as_bytes()
            )
            .unwrap()
        ));
        {
            let requests = wire.requests.lock().unwrap();
            assert_eq!(requests.len(), 2, "tool and continuation only");
            assert_eq!(*wire.deadlines.lock().unwrap(), [120_000, 120_000]);
            for request in requests.iter() {
                assert_eq!(
                    request["response_format"]["json_schema"]["schema"],
                    devworks_core::providers::chat_reply::document()
                );
            }
            assert!(
                requests[1]["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|message| {
                        message["role"] == "tool"
                            && message["tool_call_id"] == "current-screen-native"
                    })
            );
        }
        app.shutdown().await;
    });
}

#[test]
fn an_unsupported_structured_home_route_refuses_without_dispatch_or_holding_the_session() {
    use devworks_engine::WorkspaceReplyStatus;
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let wire = Arc::new(WorkspaceWire::answers_only());
    runtime().block_on(async {
        let app = boot(workspace_ports(&f, wire.clone())).await.unwrap();
        let session = open_home(&f, &app);
        let owner = direct_desktop_owner(&f);
        for (key, option, detail) in [
            (
                "unsupported-structured-home",
                "outputSchema",
                "does not support JSON schema",
            ),
            (
                "thinking-off-on-remote",
                "thinkingOffModel",
                "Thinking off requires the selected embedded model",
            ),
        ] {
            let mut frame = structured_message(&f, &session, key);
            if option == "thinkingOffModel" {
                frame.as_object_mut().unwrap().remove("replyOutputSchema");
                frame["replyThinkingOffModel"] = json!("watch-model");
            }
            applied(
                &app.append_home_reply_received(
                    &owner,
                    frame.to_string().as_bytes(),
                    app.desktop_control_epoch(),
                )
                .unwrap(),
            );
            within("the unsupported reply option is refused", async {
                loop {
                    let refused = read(&*f.store, |r| {
                        r.operations().operations_for_capability(
                            CAPABILITY,
                            &[OperationState::ObservedComplete],
                            None,
                            10,
                        )
                    })
                    .iter()
                    .any(|reply| {
                        reply.payload.get(option).is_some()
                            && reply.latest_attempt().unwrap().observations.iter().any(
                                |observation| {
                                    observation["replySettlement"]["detail"]
                                        .as_str()
                                        .is_some_and(|text| text.contains(detail))
                                },
                            )
                    });
                    if refused {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await;
            assert_eq!(
                app.workspace_reply_status(&owner, &session).unwrap(),
                Some(WorkspaceReplyStatus::Unavailable)
            );
            assert!(wire.requests.lock().unwrap().is_empty());
        }

        send_workspace(
            &f,
            &app,
            &session,
            "ordinary-after-refusal",
            "Reply normally.",
            "watch-model",
        );
        within("the next ordinary Home reply finishes", async {
            loop {
                let completed = read(&*f.store, |r| r.sessions().entries(&session, 0, 30))
                    .iter()
                    .any(|entry| {
                        entry.kind == "AssistantAttempt"
                            && entry.body["visibleText"] == "Second answer"
                    });
                if completed {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
    });
}

#[test]
fn a_settled_workspace_reply_recovers_after_restart_before_context_publication() {
    use devworks_core::ports::files::FileFault;
    use devworks_engine::WorkspaceReplyStatus;
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let wire = Arc::new(WorkspaceWire::answers_only());
    let rt = runtime();
    let session = rt.block_on(async {
        let mut ports = structured_workspace_ports(&f, wire.clone());
        let files = FaultFiles::over(Arc::new(NativeArtifactFiles::new(
            f.h.root.clone(),
            f.h.root.with_extension("cache"),
        )));
        let store = Arc::downgrade(&f.store);
        files.before(FileOp::Publish, move |call| {
            let Some(operation) = call
                .name
                .strip_suffix(".part")
                .and_then(|id| Id::new(id).ok())
            else {
                return Ok(());
            };
            let Some(store) = store.upgrade() else {
                return Ok(());
            };
            let write = read(&*store, |r| {
                r.operations().operation(&OperationId(operation))
            });
            if write.is_some_and(|op| op.payload["source"]["kind"] == "ProviderTurnContinuation") {
                return Err(FileFault::DiskFull);
            }
            Ok(())
        });
        ports.artifacts = ArtifactComposition::new(
            files,
            Arc::new(HostArtifactSources::new(f.h.clock(), f.h.ids.clone())),
            Arc::new(NativeFilesystem::new()),
        );
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        let frame = structured_message(&f, &session, "unpublished-workspace");
        applied(
            &app.append_home_reply_received(
                &direct_desktop_owner(&f),
                frame.to_string().as_bytes(),
                app.desktop_control_epoch(),
            )
            .unwrap(),
        );
        within(
            "the provider result is durable but publication is held",
            async {
                while app.workspace_reply_status(&f.user, &session).unwrap()
                    != Some(WorkspaceReplyStatus::NeedsReconciliation)
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            },
        )
        .await;
        let entries = read(&*f.store, |r| r.sessions().entries(&session, 0, 30));
        assert!(entries.iter().any(|entry| entry.kind == "AssistantAttempt"
            && entry.body["visibleText"] == r#"{"reply":"Structured answer"}"#));
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        session
    });
    drop(rt);
    let (h, old_store) = f.into_parts();
    drop(old_store);
    h.wait_released();
    let store = h.open();
    let f = Fx::over(h, store);
    runtime().block_on(async {
        let app = boot(structured_workspace_ports(&f, wire.clone()))
            .await
            .unwrap();
        send_workspace(
            &f,
            &app,
            &session,
            "after-workspace-restart",
            "The next queued reply",
            "watch-model",
        );
        wait_for_replies(&f, 2).await;
        assert_eq!(
            wire.requests.lock().unwrap().len(),
            2,
            "restart publishes the settled result without re-dispatch"
        );
        assert_eq!(app.workspace_reply_status(&f.user, &session).unwrap(), None);
        assert!(
            app.workspace_reply_status(
                &principal(&*f.store, "another-user", PrincipalKind::Human),
                &session
            )
            .is_err()
        );
        {
            let requests = wire.requests.lock().unwrap();
            assert_eq!(
                requests[0]["response_format"]["json_schema"]["schema"],
                devworks_core::providers::chat_reply::document()
            );
            assert!(
                requests[1].get("response_format").is_none(),
                "next reply is ordinary text"
            );
        }
        app.shutdown().await;
    });
}

#[derive(Default)]
struct WorkspaceWire {
    requests: Mutex<Vec<Value>>,
    deadlines: Mutex<Vec<u64>>,
    release_first: (Mutex<bool>, std::sync::Condvar),
    answer_only: bool,
    later_window_call_at: Option<usize>,
}

impl WorkspaceWire {
    fn answers_only() -> Self {
        Self {
            answer_only: true,
            ..Self::default()
        }
    }
}

impl StreamingHttp for WorkspaceWire {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let structured = payload["response_format"]["type"] == "json_schema";
        let (index, later_tool) = {
            let mut requests = self.requests.lock().unwrap();
            let index = requests.len();
            let later_tool = (self.later_window_call_at == Some(index)).then(|| {
                payload["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .find(|name| {
                        name.strip_prefix("mcp_").is_some_and(|digest| {
                            digest.len() == 60
                                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                        })
                    })
                    .expect("later window has a selected remote tool")
                    .to_owned()
            });
            requests.push(payload);
            self.deadlines.lock().unwrap().push(limits.deadline_ms);
            (index, later_tool)
        };
        let (delta, finish) = if let Some(tool) = later_tool {
            (
                json!({"tool_calls":[{"index":0,"id":"later-window-tool","type":"function",
                "function":{"name":tool,"arguments":"{}"}}]}),
                "tool_calls",
            )
        } else if index == 0 && !self.answer_only {
            let (released, signal) = &self.release_first;
            let (_guard, wait) = signal
                .wait_timeout_while(released.lock().unwrap(), Duration::from_secs(20), |v| !*v)
                .unwrap();
            assert!(
                !wait.timed_out(),
                "the next user message should be saved before the tool call"
            );
            (
                json!({"tool_calls":[{"index":0,"id":"current-screen-native","type":"function",
                "function":{"name":"ui_current_screen_query","arguments":"{}"}}]}),
                "tool_calls",
            )
        } else if structured {
            (
                json!({"content":r#"{"reply":"Structured answer"}"#}),
                "stop",
            )
        } else {
            (
                json!({"content":if index == 1 { "First answer" } else { "Second answer" }}),
                "stop",
            )
        };
        let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
        Ok(Box::new(AgentStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
        }))
    }
}

#[test]
fn a_blocking_workspace_tool_leaves_current_thread_timers_and_shutdown_responsive() {
    use devworks_core::gateway::AdmittedQuery;
    use devworks_core::ports::{QueryAnswer, QueryHandler};
    use devworks_core::protocol::DomainFault;
    use devworks_core::protocol::records::ScreenContext;
    use devworks_core::protocol::support::BoundedList;
    use devworks_core::services::navigation::NavigationContextService;

    #[derive(Default)]
    struct HeldScreen {
        navigation: NavigationContextService,
        started: tokio::sync::Notify,
        release: (Mutex<bool>, Condvar),
        exited: AtomicBool,
    }
    impl QueryHandler for HeldScreen {
        fn query(
            &self,
            ctx: &InvocationContext,
            query: &AdmittedQuery,
            snapshot: &dyn ReadSnapshot,
        ) -> Result<QueryAnswer, DomainFault> {
            self.started.notify_one();
            let (lock, changed) = &self.release;
            let _wait = changed
                .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(8), |release| {
                    !*release
                })
                .unwrap();
            self.exited.store(true, Ordering::SeqCst);
            self.navigation.query(ctx, query, snapshot)
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let wire = Arc::new(WorkspaceWire::default());
    *wire.release_first.0.lock().unwrap() = true;
    let screen = Arc::new(HeldScreen::default());
    let mut ports = workspace_ports(&f, wire.clone());
    ports
        .use_cases
        .register("ui.current_screen", Some(screen.clone()), None);
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        screen.navigation.publish(
            Some((
                session.clone(),
                ScreenContext {
                    screen_id: id("held-screen"),
                    project_id: None,
                    root_id: None,
                    selected_ids: BoundedList(vec![]),
                    help_topic_id: id("held-help"),
                    revision: Revision::new(1).unwrap(),
                },
            )),
            "held-screen",
        );
        send_workspace(
            &f,
            &app,
            &session,
            "held-screen-reply",
            "Read the screen",
            "watch-model",
        );
        within(
            "a synchronous workspace tool starts",
            screen.started.notified(),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            !screen.exited.load(Ordering::SeqCst),
            "the host timer ran only after tool dispatch returned"
        );

        let release = async {
            let cancelling = tokio::time::timeout(Duration::from_secs(5), async {
                while app.shutdown_stage() < ShutdownStage::StoppingWork {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            let exited = screen.exited.load(Ordering::SeqCst);
            *screen.release.0.lock().unwrap() = true;
            screen.release.1.notify_all();
            assert!(
                cancelling.is_ok() && !exited,
                "shutdown could not signal cancellation while tool dispatch was held"
            );
        };
        tokio::join!(app.shutdown(), release);
        assert_eq!(
            wire.requests.lock().unwrap().len(),
            1,
            "shutdown sends no follow-up request"
        );
    });
}

#[test]
fn a_workspace_tool_finishes_before_the_next_saved_message_enters_context() {
    use devworks_core::protocol::records::ScreenContext;
    use devworks_core::protocol::support::BoundedList;
    use devworks_core::services::navigation::NavigationContextService;
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let wire = Arc::new(WorkspaceWire::default());
    let navigation = Arc::new(NavigationContextService::default());
    let mut ports = workspace_ports(&f, wire.clone());
    ports
        .use_cases
        .register("ui.current_screen", Some(navigation.clone()), None);
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session_id = open_home(&f, &app);
        navigation.publish(
            Some((
                session_id.clone(),
                ScreenContext {
                    screen_id: id("fixture-screen"),
                    project_id: None,
                    root_id: None,
                    selected_ids: BoundedList(vec![]),
                    help_topic_id: id("fixture-help"),
                    revision: Revision::new(1).unwrap(),
                },
            )),
            "fixture-screen",
        );
        let send = |key: &str, revision: &str, text: &str| {
            let frame = json!({"protocol":PROTOCOL,"schemaRevision":3,"requestKey":key,
                "sessionId":session_id,"expectedSessionRevision":revision,
                "content":[{"kind":"Text","text":text}],
                "replyRoute":{"intent":{"kind":"Model","modelId":"watch-model"},"effort":"Default"}
            });
            applied(
                &app.command(
                    &f.user,
                    "sessions.append_message",
                    frame.to_string().as_bytes(),
                )
                .unwrap(),
            );
        };
        send("first-home", "1", "First queued message");
        within("the first workspace request reaches the wire", async {
            while wire.requests.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        send("second-home", "2", "Later queued message");
        *wire.release_first.0.lock().unwrap() = true;
        wire.release_first.1.notify_all();
        within("two workspace replies settle", async {
            loop {
                let completed = read(&*f.store, |r| {
                    r.operations().operations_for_capability(
                        CAPABILITY,
                        &[OperationState::ObservedComplete],
                        None,
                        10,
                    )
                });
                if completed.len() == 2 {
                    assert!(
                        completed.iter().all(|op| op
                            .latest_attempt()
                            .unwrap()
                            .observations
                            .iter()
                            .any(|v| v["replySettlement"]["kind"] == "WorkspaceReplyCompleted")),
                        "{completed:?}"
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let requests = wire
            .requests
            .lock()
            .unwrap()
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>();
        let [first, tool_followup, second] = requests.as_slice() else {
            panic!(
                "expected exactly three provider requests, got {}",
                requests.len()
            );
        };
        assert!(first.contains("ui_current_screen_query"));
        assert!(first.contains("First queued message") && !first.contains("Later queued message"));
        assert!(
            tool_followup.contains("fixture-screen")
                && !tool_followup.contains("Later queued message")
        );
        assert!(second.contains("First answer") && second.contains("Later queued message"));
        app.shutdown().await;
    });
}

#[test]
fn a_legacy_home_send_adopts_the_owner_and_records_one_exact_ordered_reply() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    let legacy = id("legacy-workspace-session");
    let actor = f.user.principal().clone();
    let session_id = legacy.clone();
    f.tx(move |_, tx| {
        let session = StoredSession {
            id: session_id,
            conversation_id: id("legacy-workspace-conversation"),
            agent_id: actor.clone(),
            project_id: None,
            root_id: None,
            context_epoch: 0,
            revision: 1,
            title: "Existing Home chat".into(),
            created_by: actor,
            created_at_ms: tx.now_ms(),
            closed_at_ms: None,
            closed_by: None,
            next_sequence: 1,
            checkpoint_sequence: 0,
        };
        tx.sessions().insert_session(&session)
    });
    let owner = ActorId(id("workspace-coordinator"));
    let mut ports = composition(&f, None, Arc::new(FakePower::default()));
    ports.application.sessions = Some(devworks_engine::SessionPorts {
        coordinator: Some(owner.clone()),
    });
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let operation = "sessions.append_message";
        let frame = |key, revision| {
            json!({"protocol": "1.0-draft.1", "requestKey": key, "sessionId": legacy,
                "expectedSessionRevision": revision, "content":[{"kind":"Text","text":"First reply"}]})
        };
        let stale = app.command(
            &f.user, operation, frame("stale-legacy", "2").to_string().as_bytes(),
        ).unwrap();
        assert!(matches!(decision(&stale), DomainDecision::Refused { .. }));
        let still_human = read(&*f.store, |r| r.sessions().session(&legacy)).unwrap();
        assert_eq!(&still_human.agent_id, f.user.principal());

        let mut send = frame("first-legacy-reply", "1");
        send["replyRoute"] = json!({"intent":{"kind":"Tier","tier":"Mid"},"effort":"High"});
        send["schemaRevision"] = json!(2);
        assert!(matches!(
            app.command(&f.user, operation, send.to_string().as_bytes()).unwrap(),
            CommandReply::Rejected { .. }
        ));
        send["schemaRevision"] = json!(3);
        let exact = send.to_string();
        applied(&app.command(&f.user, operation, exact.as_bytes()).unwrap());
        assert!(replayed(&app.command(&f.user, operation, exact.as_bytes()).unwrap()));
        send["replyRoute"]["effort"] = json!("Low");
        assert!(matches!(
            app.command(&f.user, operation, send.to_string().as_bytes()).unwrap(),
            CommandReply::Rejected { code: devworks_core::protocol::Rejection::IdempotencyConflict, .. }
        ));
        read(&*f.store, |r| {
            let adopted = r.sessions().session(&legacy)?.unwrap();
            assert_eq!(adopted.agent_id, owner);
            assert_eq!(&adopted.created_by, f.user.principal());
            assert_eq!(adopted.revision, 2);
            let entries = r.sessions().entries(&legacy, 0, 10)?;
            let [entry] = entries.as_slice() else { panic!("one exact saved message") };
            let intents = r.operations().operations_for_capability(
                CAPABILITY, &[OperationState::IntentRecorded], None, 10,
            )?;
            let [intent] = intents.as_slice() else { panic!("one exact reply intent") };
            let intent: ReplyIntent = serde_json::from_value(intent.payload.clone()).unwrap();
            assert_eq!(intent.user_entry_id, entry.entry_id);
            assert_eq!(intent.user_sequence, entry.sequence);
            assert_eq!(intent.session_id, legacy);
            assert_eq!(intent.agent_id, owner);
            assert_eq!(
                serde_json::to_value(intent.route.unwrap()).unwrap(),
                json!({"intent":{"kind":"Tier","tier":"Mid"},"effort":"High"})
            );
            Ok(())
        });
        app.shutdown().await;
    });
}

#[test]
fn owner_thinking_off_reaches_only_its_exact_embedded_reply_and_preserves_pin_effort() {
    use devworks_core::providers::{effort::NativeEffort, local};

    #[derive(Clone, Default)]
    struct NativeThinking(Arc<Mutex<Vec<Option<NativeEffort>>>>);
    impl local::Runtime for NativeThinking {
        fn profile(&self, model: &Id) -> Result<local::Profile, StorageError> {
            Ok(local::Profile {
                snapshot: model.as_str().into(),
                context_tokens: 16_000,
                efforts: vec!["High".into()],
                images: false,
                tools: true,
                thinking: true,
                structured_output: true,
            })
        }
        fn publication(&self, _: &str) -> Result<u64, local::Fault> {
            Ok(0)
        }
        fn load(&self, _: &str, _: &Cancellation) -> Result<local::LoadedSnapshot, local::Fault> {
            Ok(local::LoadedSnapshot {
                publication: 0,
                model: Box::new(self.clone()),
            })
        }
    }
    impl local::Loaded for NativeThinking {
        fn generate(
            &self,
            request: &local::Request,
            _: &Cancellation,
            event: &mut dyn FnMut(local::Delta),
        ) -> Result<local::Output, local::Fault> {
            assert_eq!(request.deadline_ms, 900_000);
            self.0.lock().unwrap().push(request.effort);
            event(local::Delta::Text("Native answer".into()));
            Ok(local::Output {
                finish: local::Finish::Stop,
                tools: vec![],
                reasoning: None,
                usage: local::Usage::default(),
            })
        }
        fn synchronize(&self) -> Result<(), local::Fault> {
            Ok(())
        }
    }

    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    let model_id = id(&"a".repeat(64));
    let stored_id = model_id.clone();
    f.tx(move |_, tx| {
        let mut connection = tx.router().connection(&id("watch-connection"))?.unwrap();
        connection.id = id("embedded-thinking");
        connection.profile = "EmbeddedLocal".into();
        connection.endpoint = "embedded-local".into();
        tx.router().put_connection(&connection, None)?;
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        model.id = stored_id.clone();
        model.upstream_model_id = stored_id.as_str().into();
        model.endpoint_profile = "EmbeddedLocal".into();
        model.connection_id = Some(connection.id);
        model.efforts = vec!["High".into()];
        tx.router().put_route_model(&model, None)?;
        tx.router().put_local_snapshot(&StoredLocalSnapshot {
            identity: stored_id.as_str().to_owned(),
            enabled: true,
            state: LocalSnapshotState::Ready,
            pin: json!({}),
            capabilities: json!({}),
            publication: 0,
        })
    });
    let wire = Arc::new(WorkspaceWire::answers_only());
    let native = NativeThinking::default();
    let mut ports = workspace_ports(&f, wire.clone());
    ports.config.providers = ports
        .config
        .providers
        .take()
        .map(|providers| providers.with_local_runtime(Arc::new(native.clone())));
    runtime().block_on(async {
        let app = boot(ports).await.unwrap();
        let session = open_home(&f, &app);
        let owner = direct_desktop_owner(&f);
        for off in [true, false] {
            let key = if off { "thinking-off" } else { "keep-high" };
            let mut frame = structured_message(&f, &session, key);
            frame.as_object_mut().unwrap().remove("replyOutputSchema");
            frame["replyRoute"] = json!({"intent":{"kind":"Model","modelId":model_id},"effort":"High"});
            if off {
                frame["replyThinkingOffModel"] = json!(model_id);
                let mut wrong_model = frame.clone();
                wrong_model["replyThinkingOffModel"] = json!("watch-model");
                wrong_model["requestKey"] = json!("wrong-thinking-model");
                assert!(!matches!(
                    app.append_home_reply_received(&owner, wrong_model.to_string().as_bytes(), app.desktop_control_epoch()),
                    Ok(devworks_core::protocol::results::DomainCommandReply::Recorded { receipt, .. })
                    if matches!(receipt.decision, devworks_core::protocol::results::DomainDecision::Applied { .. })
                ));
            }
            applied(&app.append_home_reply_received(&owner, frame.to_string().as_bytes(), app.desktop_control_epoch()).unwrap());
            wait_for_replies(&f, if off { 1 } else { 2 }).await;
            let efforts = std::mem::take(&mut *native.0.lock().unwrap());
            let expected = if off { NativeEffort::None } else { NativeEffort::High };
            assert!(
                !efforts.is_empty() && efforts.iter().all(|effort| *effort == Some(expected)),
                "{key}: expected {expected:?} in every native tool window, observed {efforts:?}"
            );
        }
        assert!(wire.requests.lock().unwrap().is_empty());
        let replies = read(&*f.store, |r| r.operations().operations_for_capability(
            CAPABILITY, &[OperationState::ObservedComplete], None, 10,
        ));
        assert_eq!(replies.iter().filter(|op| op.payload["thinkingOffModel"] == model_id.as_str()).count(), 1);
        app.shutdown().await;
    });
}
