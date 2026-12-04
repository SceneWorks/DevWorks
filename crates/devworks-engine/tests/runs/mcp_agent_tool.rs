//! A native agent turn calls a human-selected tool of an in-process MCP server. The provider
//! request offers the tool, the runtime journals and dispatches the call through the real
//! native client, and the server's answer reaches the next provider request as tool-result
//! content. Provider bytes are scripted; no model runs.
use super::*;
use devworks_adapters::mcp::NativeMcpClients;
use devworks_core::ports::mcp::{McpEndpoint, RemoteCatalog, RemoteTool};
use devworks_core::ports::provider_http::{
    HttpStream, ResponseHead, StreamCloser, StreamLimits, StreamingHttp, TransportError,
};
use devworks_core::protocol::records::RouteIntent;
use devworks_core::settings::model as settings;
use std::sync::OnceLock;

const ANSWER: &str = "echo-server saw ticket DW-45";

/// Each call returns one text block naming the `ticket` argument it received. A call for the
/// ticket `BROKEN` fails with a protocol error instead, and one for `SLOW` answers only after
/// the client's 15 s call deadline, which leaves its outcome unknown.
#[derive(Default)]
struct EchoServer {
    gate: Option<Arc<(tokio::sync::Notify, tokio::sync::Notify)>>,
}
impl rmcp::ServerHandler for EchoServer {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
    }

    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let ticket = request
            .arguments
            .as_ref()
            .and_then(|arguments| arguments.get("ticket"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_owned();
        if ticket == "BROKEN" {
            return Err(rmcp::ErrorData::internal_error(
                "echo-server cannot read BROKEN",
                None,
            ));
        }
        if ticket == "SLOW" {
            tokio::time::sleep(std::time::Duration::from_secs(17)).await;
        }
        if let Some(gate) = &self.gate {
            gate.0.notify_one();
            gate.1.notified().await;
        }
        Ok(rmcp::model::CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![rmcp::model::ContentBlock::text(format!(
                "echo-server saw ticket {ticket}"
            ))]),
        ))
    }
}

/// The first request gets one call to `tool` per `(call id, ticket)` in `calls`, all in the same
/// response; every later request gets a final answer. Each request body is kept for inspection.
struct ToolWire {
    tool: Mutex<String>,
    calls: Vec<(&'static str, &'static str)>,
    bodies: Mutex<Vec<Value>>,
    call_in_later_window: bool,
}
struct Body(Option<Vec<u8>>);
struct Close;
impl StreamCloser for Close {
    fn close(&self) -> Result<(), TransportError> {
        Ok(())
    }
}
impl HttpStream for Body {
    fn closer(&self) -> Arc<dyn StreamCloser> {
        Arc::new(Close)
    }
    fn head(&self) -> &ResponseHead {
        static HEAD: OnceLock<ResponseHead> = OnceLock::new();
        HEAD.get_or_init(|| ResponseHead {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
        })
    }
    fn read(&mut self, buffer: &mut [u8], _: &Cancellation) -> Result<usize, TransportError> {
        let Some(mut body) = self.0.take() else {
            return Ok(0);
        };
        let n = body.len().min(buffer.len());
        buffer[..n].copy_from_slice(&body[..n]);
        if n < body.len() {
            self.0 = Some(body.split_off(n));
        }
        Ok(n)
    }
    fn close(&mut self) -> Result<(), TransportError> {
        Ok(())
    }
}
impl StreamingHttp for ToolWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap_or(b"null"))
            .unwrap_or(Value::Null);
        let mut bodies = self.bodies.lock().unwrap();
        let tool = if self.call_in_later_window {
            (bodies.len() == 1).then(|| {
                body["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|tool| tool["function"]["name"].as_str())
                    .find(|name| name.starts_with("mcp_"))
                    .expect("later window offers a selected remote tool")
                    .to_owned()
            })
        } else {
            bodies.is_empty().then(|| self.tool.lock().unwrap().clone())
        };
        bodies.push(body);
        let wire = if let Some(tool) = tool {
            let calls: String = self
                .calls
                .iter()
                .enumerate()
                .map(|(index, (call_id, ticket))| {
                    let call = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
                        "index":index,"id":call_id,"type":"function","function":{"name":tool,
                        "arguments":json!({"ticket":ticket}).to_string()}}]},
                        "finish_reason":null}]});
                    format!("data: {call}\n\n")
                })
                .collect();
            format!(
                "{calls}data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\
                 \"finish_reason\":\"tool_calls\"}}]}}\n\ndata: [DONE]\n\n"
            )
        } else {
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\
             \"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
                .to_owned()
        };
        Ok(Box::new(Body(Some(wire.into_bytes()))))
    }
}

struct Entropy;
impl devworks_core::ports::http::Entropy for Entropy {
    fn fill(&self, bytes: &mut [u8]) {
        bytes.fill(5);
    }
}

fn decision(
    app: &devworks_engine::Runtime,
    ctx: &InvocationContext,
    op: &str,
    mut body: Value,
) -> Value {
    body["kind"] = json!(op);
    let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":8,
        "requestKey":format!("agent-mcp-{}", op.replace(['.', '_'], "-")),"body":body});
    match app.command(ctx, op, frame.to_string().as_bytes()) {
        Ok(CommandReply::Recorded { receipt, .. })
            if matches!(receipt.decision, DomainDecision::Applied { .. }) =>
        {
            serde_json::to_value(receipt.decision).unwrap()
        }
        other => panic!("{op} was not applied: {other:?}"),
    }
}

/// What one agent turn sent to the provider and recorded for its session.
struct Turn {
    alias: String,
    bodies: Vec<Value>,
    /// The session's linked operations: capability, state and payload.
    operations: Vec<(String, OperationState, Value)>,
    /// How many dispatch attempts each linked operation has, in the same order.
    attempts: Vec<usize>,
    /// The bodies of the session's `ToolResponseRecorded` entries.
    responses: Vec<Value>,
    session_id: Value,
}

async fn connected_echo(
    fx: &Fx,
    mut composed: Composition,
    handler: EchoServer,
    tool_count: usize,
) -> (
    Arc<devworks_engine::Runtime>,
    rmcp::service::RunningService<rmcp::RoleServer, EchoServer>,
    String,
) {
    let clients: Arc<OnceLock<Arc<NativeMcpClients>>> = Arc::default();
    let installed = clients.clone();
    composed.config.mcp = Some(devworks_engine::runtime::McpComposition {
        validator: Arc::new(devworks_adapters::packages::JsonSchemaValidator),
        factory: Arc::new(move |supervisor, handle| {
            let native = Arc::new(NativeMcpClients::new(
                supervisor,
                Default::default(),
                Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
                "agent-mcp".into(),
                Arc::new(NativeFilesystem::new()),
                ProtectedRoots::new(vec![], vec![], None),
                vec![],
                handle,
            ));
            let _ = installed.set(native.clone());
            native
        }),
    });
    let app = Arc::new(boot(composed).await.unwrap());
    let service = app.mcp_service().expect("the engine built the MCP service");

    // A human configures the server; its catalog is published and the human selects
    // its tool for agents.
    let transport = json!({"kind":"Http","endpoint":"http://127.0.0.1:9/mcp"});
    let configured = decision(
        &app,
        &fx.user,
        "mcp.configure",
        json!({"scope":{"kind":"Workspace"},"name":"Echo server","transport":transport}),
    );
    let server_id = configured["result"]["value"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{configured}"))
        .to_owned();
    let (catalog, server) = (service.clone(), id(&server_id));
    fx.tx(move |_, tx| {
        catalog.publish_remote_catalog(
            tx,
            &ConfigScope::Workspace,
            &server,
            &Revision::new(1).unwrap(),
            RemoteCatalog {
                tools: (0..tool_count)
                    .map(|index| RemoteTool {
                        name: if index == 0 {
                            "echo_ticket".into()
                        } else {
                            format!("echo_ticket_{index}")
                        },
                        description: "Echo a ticket key".into(),
                        input_schema: json!({"type":"object",
                        "properties":{"ticket":{"type":"string"}},
                        "required":["ticket"]}),
                        output_schema: None,
                        read_only_hint: true,
                        title: None,
                        destructive_hint: None,
                    })
                    .collect(),
                resources: vec![],
                prompts: vec![],
            },
        )
    });
    let tool_ids = read(&*fx.store, |s| {
        // Each server's catalog is saved in its own namespace.
        let body = s
            .configuration()
            .current(
                &ConfigScope::Workspace,
                &format!("outgoing_mcp/{server_id}"),
            )?
            .unwrap()
            .body;
        Ok(body["capabilities"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|cap| cap["kind"] == "tool")
            .map(|cap| cap["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>())
    });
    let tool_id = tool_ids.first().expect("an echo tool").clone();
    decision(
        &app,
        &fx.user,
        "mcp.select_tools",
        json!({"scope":{"kind":"Workspace"},"serverId":server_id,
            "expectedRevision":"2","expectedCatalogRevision":"2","toolIds":tool_ids}),
    );
    let capability = format!("mcp/{}", tool_id.strip_prefix("mcp-").unwrap());
    fx.tx(move |_, tx| {
        let current = settings::current_layer(tx.configuration(), &ConfigScope::Workspace)?;
        let descriptor = devworks_core::settings::catalog::descriptor(
            devworks_core::settings::catalog::TOOL_OVERRIDES_KEY,
        )
        .unwrap();
        let assignment = serde_json::from_value(json!({"key": descriptor.key,
            "value": {"schema": descriptor.schema_ref(), "value": {(capability): true}}}))
        .unwrap();
        let plan = settings::plan(&current, &[assignment]);
        let body = settings::body(
            &plan,
            &ActorId(id("user-a")),
            tx.now_ms(),
            json!({"kind": "test"}),
        );
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            settings::NAMESPACE,
            current.revision,
            settings::BODY_SCHEMA_VERSION,
            body,
        )
    });

    // The in-process server takes the place of the endpoint's connection.
    let (client_reader, server_writer) = tokio::io::duplex(64 * 1024);
    let (server_reader, client_writer) = tokio::io::duplex(64 * 1024);
    let remote = tokio::spawn(async move {
        rmcp::serve_server(handler, (server_reader, server_writer))
            .await
            .expect("in-process server handshake")
    });
    clients
        .get()
        .expect("boot installed the native MCP client")
        .attach_pipes(
            &McpEndpoint {
                server_id: id(&server_id),
                scope: ConfigScope::Workspace,
                transport: serde_json::from_value(transport).unwrap(),
                sampling: false,
            },
            client_reader,
            client_writer,
        )
        .await
        .expect("attached server");
    let remote = remote.await.unwrap();
    let digest = tool_id.strip_prefix("mcp-").unwrap();
    (app, remote, format!("mcp_{}", &digest[..60]))
}

/// Runs one agent turn whose first provider response calls the selected echo tool once per
/// `(call id, ticket)` of `calls`, and asserts the turn completed.
fn agent_turn(calls: Vec<(&'static str, &'static str)>) -> Turn {
    let _native_case = native_runtime_case();
    let fx = Fx::new();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut composed = composition(&fx, None, Arc::new(FakePower::default()));
            composed.application = devworks_engine::ApplicationComposition {
                connections: Some(devworks_engine::ConnectionPorts {
                    http: Arc::new(devworks_core::ports::http::NoNetwork),
                    secrets: Arc::new(devworks_core::ports::secrets::SessionSecrets::new()),
                    entropy: Arc::new(Entropy),
                    endpoints: None,
                }),
                router: Some(Default::default()),
                mcp: true,
                ..Default::default()
            };
            let wire = Arc::new(ToolWire {
                tool: Mutex::default(),
                calls,
                bodies: Mutex::default(),
                call_in_later_window: false,
            });
            composed.config.providers =
                Some(devworks_engine::providers::driver::ProviderComposition::new(wire.clone()));
            let (app, remote, connected_alias) =
                connected_echo(&fx, composed, EchoServer::default(), 1).await;
            let service = app.mcp_service().expect("the engine built the MCP service");

            // A coordinator agent session pinned to a tool-capable model.
            applied(&fx.start(&fx.user, "root-i", 1, 1));
            let activation = fx.launch("agent-mcp-owner");
            let host = principal(&*fx.store, "agent-mcp-host", PrincipalKind::Host);
            let agents = AgentService::new(fx.h.ids.clone(), fx.service.clone());
            let (execution_id, epoch) = (activation.id.clone(), activation.owner_epoch);
            let primary = fx.tx(move |_, tx| {
                agents
                    .materialize_primary(tx, &host, &execution_id, epoch)
                    .map_err(|error| StorageError::InvalidRecord(format!("primary: {error:?}")))
            });
            let assignment =
                read(&*fx.store, |s| s.runs().assignment(&primary.assignment_id)).unwrap();
            let session =
                read(&*fx.store, |s| s.sessions().session(&assignment.session_id)).unwrap();
            let context = devworks_core::context::HostIngress::new(&*fx.store)
                .context(
                    session.agent_id.clone(),
                    PrincipalKind::Agent,
                    id("agent-mcp-invocation"),
                    id("agent-mcp-ingress"),
                    devworks_core::protocol::Counter::new(fx.store.info().restore_epoch).unwrap(),
                    Revision::new(1).unwrap(),
                )
                .with_session(session.id.clone())
                .with_lineage(
                    session.project_id.clone(),
                    session.root_id.clone(),
                    Some(primary.assignment_id.clone()),
                )
                .with_activation(activation.id.clone(), epoch);
            let pinned = session.id.clone();
            fx.tx(move |_, tx| {
                tx.router().put_connection(
                    &StoredConnection {
                        id: id("agent-mcp-connection"),
                        name: "Fixture".into(),
                        profile: "CompatibleChat".into(),
                        endpoint: "http://localhost:11434/v1".into(),
                        enabled: true,
                        local_free: true,
                        open_router: None,
                        credential_ref: None,
                        credential_revision: 0,
                        credential_epoch: None,
                        lifecycle: "Connected".into(),
                        state_reason: None,
                        account_revision: 1,
                        refresh_operation_id: None,
                        account_digest: None,
                        access_expires_at_ms: None,
                        risk: None,
                        discovered: None,
                        discovered_at_ms: None,
                        healthy: Some(true),
                        checked_at_ms: Some(0),
                        revision: 1,
                        created_at_ms: 0,
                        updated_at_ms: 0,
                    },
                    None,
                )?;
                tx.router().put_route_model(
                    &StoredRouteModel {
                        id: id("agent-mcp-model"),
                        display_name: "Fixture model".into(),
                        endpoint_profile: "CompatibleChat".into(),
                        upstream_model_id: "fixture-model".into(),
                        enabled: true,
                        efforts: vec![],
                        image_input: false,
                        tools: true,
                        context_tokens: Some(16_000),
                        connection_id: Some(id("agent-mcp-connection")),
                        position: 1,
                        revision: 1,
                        updated_at_ms: 0,
                    },
                    None,
                )?;
                tx.router().put_session_pin(
                    &StoredPin {
                        session_id: pinned,
                        pin_id: id("agent-mcp-pin"),
                        revision: 1,
                        model_id: id("agent-mcp-model"),
                        connection_id: id("agent-mcp-connection"),
                        upstream_model_id: Some("fixture-model".into()),
                        endpoint_profile: Some("CompatibleChat".into()),
                        identity_origin: "Resolved".into(),
                        intent: serde_json::to_string(&RouteIntent::Model {
                            model_id: id("agent-mcp-model"),
                        })
                        .unwrap(),
                        requested_effort: "Default".into(),
                        effective_effort: "Default".into(),
                        required_capabilities: vec!["tools".into()],
                        replaced_pin_id: None,
                        reason: "Initial".into(),
                        updated_at_ms: 0,
                    },
                    None,
                )?;
                Ok(())
            });

            // The agent sees the selected tool under its provider alias.
            let alias = read(&*fx.store, |s| service.selected_tool_materials(&context, s))
                .into_iter()
                .find(|material| material.wire_name == "echo_ticket")
                .expect("selected agent tool")
                .alias
                .wire_name;
            assert_eq!(alias, connected_alias);
            *wire.tool.lock().unwrap() = alias.clone();

            // Boot-time Help generation holds the single store writer for several seconds in a
            // debug build, so each turn write can wait behind it; this bound only catches a hang.
            let (_stop_tx, stop) = tokio::sync::watch::channel(false);
            let end = tokio::time::timeout(
                std::time::Duration::from_secs(180),
                NativeAgentTurnExecutor::new(&app).run(context.clone(), primary.clone(), stop),
            )
            .await
            .expect("the agent turn finished within 180 s");
            assert!(
                matches!(
                    end,
                    LaunchEnd::Finished {
                        outcome: ActivationOutcome::Completed,
                        ..
                    }
                ),
                "{end:?}"
            );

            let linked: Vec<_> = read(&*fx.store, |s| {
                s.sessions().linked_operations(&session.id, 10)
            })
            .into_iter()
            .map(|link| {
                read(&*fx.store, |s| {
                    s.operations()
                        .operation(link.operation_id.as_ref().unwrap())
                })
                .unwrap()
            })
            .collect();
            let attempts = linked.iter().map(|op| op.attempts.len()).collect();
            let operations = linked
                .into_iter()
                .map(|op| (op.capability, op.state, op.payload))
                .collect();
            let responses = read(&*fx.store, |s| s.sessions().entries(&session.id, 0, 500))
                .into_iter()
                .filter(|entry| entry.kind == "ToolResponseRecorded")
                .map(|entry| entry.body)
                .collect();
            let turn = Turn {
                alias,
                bodies: wire.bodies.lock().unwrap().clone(),
                operations,
                attempts,
                responses,
                session_id: json!(session.id),
            };

            let _ = remote.cancel().await;
            Arc::try_unwrap(app)
                .ok()
                .expect("runtime has one owner")
                .shutdown()
                .await;
            turn
        })
}

/// The provider message carrying the result of `call_id`.
fn tool_result<'a>(body: &'a Value, call_id: &str) -> &'a Value {
    body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "tool" && message["tool_call_id"] == call_id)
        .unwrap_or_else(|| panic!("no tool result for {call_id}: {body}"))
}

#[test]
fn a_workspace_reply_waits_for_the_selected_mcp_result_before_followup() {
    use super::workspace_reply::{open_home, send_workspace, wait_for_replies, workspace_ports};

    let _native_case = native_runtime_case();
    let fx = Fx::new();
    seed_local_route(&fx);
    let wire = Arc::new(ToolWire {
        tool: Mutex::default(),
        calls: vec![("workspace-call", "DW-45")],
        bodies: Mutex::default(),
        call_in_later_window: false,
    });
    let mut ports = workspace_ports(&fx, wire.clone());
    ports.application.mcp = true;
    let gate = Arc::new((tokio::sync::Notify::new(), tokio::sync::Notify::new()));
    runtime().block_on(async {
        let (app, remote, alias) = connected_echo(
            &fx,
            ports,
            EchoServer {
                gate: Some(gate.clone()),
            },
            1,
        )
        .await;
        *wire.tool.lock().unwrap() = alias;
        let session = open_home(&fx, &app);
        send_workspace(
            &fx,
            &app,
            &session,
            "workspace-echo",
            "Use the selected echo tool",
            "watch-model",
        );
        within(
            "the workspace MCP request reaches the remote tool",
            gate.0.notified(),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
        let still_in_flight = wire.bodies.lock().unwrap().len() == 1;
        gate.1.notify_one();
        wait_for_replies(&fx, 1).await;
        {
            let requests = wire.bodies.lock().unwrap();
            assert!(
                still_in_flight,
                "generation continued while the MCP tool was running"
            );
            let [_, followup] = requests.as_slice() else {
                panic!(
                    "expected exactly two provider requests, got {}",
                    requests.len()
                );
            };
            let result = tool_result(followup, "workspace-call");
            assert!(
                result.to_string().contains(ANSWER) || followup.to_string().contains(ANSWER),
                "the follow-up lacked the remote MCP result: {result}"
            );
        }
        let _ = remote.cancel().await;
        app.shutdown().await;
    });
}

#[test]
fn a_workspace_reply_can_call_an_mcp_tool_from_the_later_window() {
    use super::workspace_reply::{open_home, send_workspace, wait_for_replies, workspace_ports};

    let _native_case = native_runtime_case();
    let fx = Fx::new();
    seed_local_route(&fx);
    let wire = Arc::new(ToolWire {
        tool: Mutex::default(),
        calls: vec![("later-window-call", "DW-45")],
        bodies: Mutex::default(),
        call_in_later_window: true,
    });
    let mut ports = workspace_ports(&fx, wire.clone());
    ports.application.mcp = true;
    runtime().block_on(async {
        let (app, remote, _) = connected_echo(&fx, ports, EchoServer::default(), 270).await;
        let session = open_home(&fx, &app);
        send_workspace(
            &fx,
            &app,
            &session,
            "later-window-echo",
            "Use an echo tool",
            "watch-model",
        );
        wait_for_replies(&fx, 1).await;
        {
            let requests = wire.bodies.lock().unwrap();
            let [first, later, followup, _] = requests.as_slice() else {
                panic!("expected both windows to be offered again after the tool result");
            };
            assert_eq!(first["tools"].as_array().unwrap().len(), 256);
            assert_ne!(first["tools"], later["tools"]);
            assert!(
                tool_result(followup, "later-window-call")
                    .to_string()
                    .contains(ANSWER)
            );
        }
        let entries = read(&*fx.store, |s| s.sessions().entries(&session, 0, 100));
        let answers: Vec<_> = entries
            .iter()
            .filter(|entry| entry.kind == "AssistantAttempt")
            .map(|entry| &entry.body["visibleText"])
            .collect();
        assert_eq!(answers, [&json!("done")]);
        let _ = remote.cancel().await;
        app.shutdown().await;
    });
}

#[test]
fn an_agent_turn_calls_a_selected_mcp_tool_and_reads_its_result_in_the_next_request() {
    let turn = agent_turn(vec![("call-mcp", "DW-45")]);

    // Two provider requests: the first offers the tool, the second carries its result.
    assert_eq!(turn.bodies.len(), 2, "{:?}", turn.bodies);
    let offered: Vec<_> = turn.bodies[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(offered.contains(&turn.alias), "{offered:?}");
    let result = tool_result(&turn.bodies[1], "call-mcp");
    assert!(result.to_string().contains(ANSWER), "{result}");

    // The call was journaled as one settled `mcp.tool` operation for this session.
    assert_eq!(turn.operations.len(), 1);
    let (capability, state, payload) = &turn.operations[0];
    assert_eq!(capability, "mcp.tool");
    assert_eq!(*state, OperationState::ObservedComplete);
    assert_eq!(payload["sessionId"], turn.session_id, "{payload:?}");
    assert_eq!(turn.responses.len(), 1);
    assert_eq!(turn.responses[0]["call"]["nativeCallId"], "call-mcp");
}

#[test]
fn a_failing_mcp_tool_call_does_not_block_an_independent_call_in_the_same_turn() {
    let turn = agent_turn(vec![("call-broken", "BROKEN"), ("call-mcp", "DW-45")]);

    // Both calls were answered in the same follow-up request: the failure as a failure, the
    // independent call with the server's result.
    assert_eq!(turn.bodies.len(), 2, "{:?}", turn.bodies);
    let answered = tool_result(&turn.bodies[1], "call-mcp");
    assert!(answered.to_string().contains(ANSWER), "{answered}");
    let broken = tool_result(&turn.bodies[1], "call-broken").to_string();
    assert!(!broken.contains("echo-server saw"), "{broken}");

    // Each call settled as its own `mcp.tool` operation; only the broken one failed.
    let states: Vec<_> = turn
        .operations
        .iter()
        .map(|(capability, state, _)| {
            assert_eq!(capability, "mcp.tool");
            *state
        })
        .collect();
    assert_eq!(states.len(), 2, "{:?}", turn.operations);
    assert!(
        states.contains(&OperationState::ObservedComplete),
        "{states:?}"
    );
    assert!(
        states
            .iter()
            .any(|state| *state != OperationState::ObservedComplete),
        "{states:?}"
    );
    let mut answered_calls: Vec<_> = turn
        .responses
        .iter()
        .map(|body| body["call"]["nativeCallId"].as_str().unwrap().to_owned())
        .collect();
    answered_calls.sort();
    assert_eq!(answered_calls, ["call-broken", "call-mcp"]);
}

#[test]
fn an_mcp_tool_call_with_an_unknown_outcome_does_not_hold_its_turn() {
    let turn = agent_turn(vec![("call-slow", "SLOW"), ("call-mcp", "DW-45")]);

    // The follow-up request carries the answered call's result and says plainly that the other
    // call's outcome is unknown.
    assert_eq!(turn.bodies.len(), 2, "{:?}", turn.bodies);
    let answered = tool_result(&turn.bodies[1], "call-mcp");
    assert!(answered.to_string().contains(ANSWER), "{answered}");
    let unknown = tool_result(&turn.bodies[1], "call-slow").to_string();
    assert!(unknown.contains("outcome is unknown"), "{unknown}");

    // The unknown call stays held for recovery: it was dispatched once and never again.
    let held: Vec<_> = turn
        .operations
        .iter()
        .zip(&turn.attempts)
        .filter(|((_, state, _), _)| *state != OperationState::ObservedComplete)
        .collect();
    assert_eq!(held.len(), 1, "{:?}", turn.operations);
    assert_eq!(held[0].0.1, OperationState::OutcomeUnknown, "{held:?}");
    assert_eq!(*held[0].1, 1, "{held:?}");
}
