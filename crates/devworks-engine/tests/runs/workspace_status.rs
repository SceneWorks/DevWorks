use super::workspace_reply::{open_home, send_workspace, wait_for_replies, workspace_ports};
use super::*;
use devworks_core::ports::files::FileFault;
use devworks_core::protocol::provider::ArtifactRef;
use devworks_core::providers::context::{ContentBlock, ProviderContext, ResultBlock};
use devworks_engine::WorkspaceReplyStatus;

fn response(delta: Value, finish: &str) -> Result<Box<dyn HttpStream>, TransportError> {
    let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    Ok(Box::new(AgentStream {
        head: ResponseHead {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
        },
        body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
    }))
}

fn submitted_tool(payload: &Value, call: &str) -> Option<Value> {
    payload["messages"].as_array()?.iter().find_map(|message| {
        (message["role"] == "tool" && message["tool_call_id"] == call)
            .then(|| serde_json::from_str(message["content"].as_str().unwrap()).unwrap())
    })
}

#[derive(Default)]
struct StatusWire {
    requests: Mutex<Vec<Value>>,
    answer: Mutex<Option<String>>,
}

impl StreamingHttp for StatusWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let index = {
            let mut requests = self.requests.lock().unwrap();
            let index = requests.len();
            requests.push(payload.clone());
            index
        };
        if index == 0 {
            let tool = |index, call, name, arguments: Value| {
                assert!(
                    payload["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["function"]["name"] == name),
                    "missing {name} in {}",
                    payload["tools"]
                );
                json!({"index":index,"id":call,"type":"function",
                    "function":{"name":name,"arguments":arguments.to_string()}})
            };
            return response(
                json!({"tool_calls":[
                    tool(0, "issue-read", "issues_get_query", json!({
                        "workId":"root-i","detailLevel":"Summary"
                    })),
                    tool(1, "issue-edit", "issues_edit_command", json!({
                        "workId":"root-i","expectedRevision":"1","changes":{"title":"Observed issue"}
                    })),
                    tool(2, "issue-missing", "issues_get_query", json!({
                        "workId":"no-such-item","detailLevel":"Summary"
                    }))
                ]}),
                "tool_calls",
            );
        }
        if index == 1 {
            let read = submitted_tool(&payload, "issue-read").unwrap();
            let edit = submitted_tool(&payload, "issue-edit").unwrap();
            let missing = submitted_tool(&payload, "issue-missing").unwrap();
            let observed = &read["coordinatorEvidence"];
            let attempted = &edit["coordinatorEvidence"];
            assert_eq!(
                observed["observation"]["outcomeKind"], "ObservedResult",
                "{read}"
            );
            assert_eq!(
                attempted["observation"]["outcomeKind"], "ToolAttempt",
                "{edit}"
            );
            assert_eq!(edit["receipt"]["decision"]["kind"], "Applied");
            assert_eq!(missing["is_error"], true, "{missing}");
            let failure: Value =
                serde_json::from_str(missing["content"].as_str().unwrap()).unwrap();
            assert_eq!(failure["kind"], "Failed");
            assert!(failure.get("coordinatorEvidence").is_none());
            let describe = |work: &Value, evidence: &Value| {
                format!(
                    "{} for work {} at {} ms in session {}, response {}, artifact {} version {}.",
                    evidence["observation"]["outcomeKind"].as_str().unwrap(),
                    work["id"].as_str().unwrap(),
                    evidence["observation"]["observedAtMs"].as_str().unwrap(),
                    evidence["sessionId"].as_str().unwrap(),
                    evidence["transcriptSequence"].as_str().unwrap(),
                    evidence["resultArtifact"]["artifactId"].as_str().unwrap(),
                    evidence["resultArtifact"]["versionId"].as_str().unwrap(),
                )
            };
            let answer = format!(
                "{} Read stamp {}. {}",
                describe(&read["result"]["value"], observed),
                read["stamp"]["sequence"].as_str().unwrap(),
                describe(&edit["receipt"]["decision"]["result"]["value"], attempted),
            );
            *self.answer.lock().unwrap() = Some(answer.clone());
            return response(json!({"content":answer}), "stop");
        }
        response(json!({"content":"Next reply"}), "stop")
    }
}

#[test]
fn workspace_status_replays_the_original_read_time_and_exact_action_evidence() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    f.tx(|_, tx| {
        let mut model = tx.router().route_model(&id("watch-model"))?.unwrap();
        model.context_tokens = Some(128_000);
        tx.router().put_route_model(&model, Some(model.revision))
    });
    let wire = Arc::new(StatusWire::default());
    let rt = runtime();
    let (session, observed_at) = rt.block_on(async {
        let mut ports = workspace_ports(&f, wire.clone());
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
        let observed_at = json!(f.h.clock().now_ms());
        send_workspace(
            &f,
            &app,
            &session,
            "status-first",
            "Read and rename root-i",
            "watch-model",
        );
        within(
            "durable tool responses before resuming the provider",
            async {
                while app.workspace_reply_status(&f.user, &session).unwrap()
                    != Some(WorkspaceReplyStatus::NeedsReconciliation)
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            },
        )
        .await;
        let entries = read(&*f.store, |r| r.sessions().entries(&session, 0, 50));
        assert_eq!(
            entries
                .iter()
                .filter(|e| e.kind == "ToolResponseRecorded")
                .count(),
            3,
            "{entries:?}"
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        (session, observed_at)
    });
    drop(rt);
    let (h, old_store) = f.into_parts();
    drop(old_store);
    h.wait_released();
    h.advance(2_000);
    let store = h.open();
    let f = Fx::over(h, store);
    runtime().block_on(async {
        let app = boot(workspace_ports(&f, wire.clone())).await.unwrap();
        send_workspace(
            &f,
            &app,
            &session,
            "status-after-restart",
            "Check the saved reply",
            "watch-model",
        );
        wait_for_replies(&f, 2).await;
        let requests = wire.requests.lock().unwrap().clone();
        assert_eq!(requests.len(), 3);
        let entries = read(&*f.store, |r| r.sessions().entries(&session, 0, 80));
        let answer = wire.answer.lock().unwrap().clone().unwrap();
        assert!(answer.contains("ObservedResult for work root-i"));
        assert!(answer.contains("ToolAttempt for work root-i"));
        let report = entries
            .iter()
            .find(|e| e.kind == "AssistantAttempt" && e.body["visibleText"] == answer)
            .unwrap();
        // Traverse the host's stored report-to-input link, independently of the visible answer.
        let result = read(&*f.store, |r| {
            r.history().page(
                &EventFilter::Aggregate {
                    kind: "provider_result".into(),
                    id: report.body["attemptId"].as_str().unwrap().into(),
                },
                0,
                1,
            )
        });
        let recorded = &result.events[0];
        assert_eq!(recorded.kind, "ProviderResultRecorded");
        assert_eq!(recorded.payload["outcome"], "Completed");
        assert_eq!(recorded.payload["attemptId"], report.body["attemptId"]);
        let source: ArtifactRef =
            serde_json::from_value(recorded.payload["sourceContext"].clone()).unwrap();
        let (bytes, _) = app
            .artifacts()
            .read_exact(&*f.store, &f.user, &source, 1024 * 1024)
            .unwrap();
        let report_input: ProviderContext = serde_json::from_slice(&bytes).unwrap();
        for call in ["issue-read", "issue-edit"] {
            let output = submitted_tool(&requests[1], call).unwrap();
            let input = report_input
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .find_map(|block| match block {
                    ContentBlock::ToolResult {
                        call_id, content, ..
                    } if call_id == call => match content.as_slice() {
                        [ResultBlock::Text { text }] => {
                            Some(serde_json::from_str::<Value>(text).unwrap())
                        }
                        _ => None,
                    },
                    _ => None,
                })
                .unwrap();
            assert_eq!(input, output, "the exact input sent for the saved report");
            let evidence = &output["coordinatorEvidence"];
            let entry = entries
                .iter()
                .find(|e| {
                    e.kind == "ToolResponseRecorded" && e.body["call"]["nativeCallId"] == call
                })
                .unwrap();
            assert_eq!(evidence["sessionId"], json!(session));
            assert_eq!(evidence["transcriptSequence"], entry.sequence.to_string());
            assert_eq!(
                evidence["resultArtifact"],
                entry.body["outcome"]["artifacts"][0]
            );
            let artifact: ArtifactRef =
                serde_json::from_value(evidence["resultArtifact"].clone()).unwrap();
            let (bytes, provenance) = app
                .artifacts()
                .read_exact(&*f.store, &f.user, &artifact, 1024 * 1024)
                .unwrap();
            let raw: Value = serde_json::from_slice(&bytes).unwrap();
            let mut submitted = output.clone();
            submitted
                .as_object_mut()
                .unwrap()
                .remove("coordinatorEvidence");
            assert_eq!(raw, submitted);
            assert_eq!(
                provenance["derived"]["coordinatorObservation"],
                evidence["observation"]
            );
            assert_eq!(evidence["observation"]["observedAtMs"], observed_at);
            assert_ne!(
                evidence["observation"]["observedAtMs"],
                json!(f.h.clock().now_ms())
            );
        }
        let work = read(&*f.store, |r| r.work().work(&id("root-i"))).unwrap();
        assert_eq!(work.title, "Observed issue");
        assert_eq!(work.revision, 2, "recovery must preserve the single edit");
        app.shutdown().await;
    });
}

#[derive(Default)]
struct RoleWire {
    prompts: Mutex<Vec<String>>,
    release: (Mutex<bool>, Condvar),
}

impl StreamingHttp for RoleWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let system = payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "system")
            .map(|message| message["content"].as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let first = {
            let mut prompts = self.prompts.lock().unwrap();
            prompts.push(system);
            prompts.len() == 1
        };
        if first {
            let (released, signal) = &self.release;
            let (_guard, timeout) = signal
                .wait_timeout_while(released.lock().unwrap(), Duration::from_secs(20), |v| !*v)
                .unwrap();
            assert!(!timeout.timed_out());
        }
        response(json!({"content":"Saved reply"}), "stop")
    }
}

fn set_home_role(f: &Fx, instructions: Option<&'static str>) {
    let key = AgentRole::WorkspaceCoordinator.instructions_key();
    let schema = devworks_core::settings::catalog::descriptor(key)
        .unwrap()
        .schema_ref();
    f.tx(move |_, tx| {
        let current = tx
            .configuration()
            .current(&ConfigScope::Workspace, "settings")?;
        let mut body = current
            .as_ref()
            .map_or_else(|| json!({"values": {}}), |current| current.body.clone());
        if let Some(text) = instructions {
            body["values"][key] = json!({"schema":schema,"value":text});
        } else {
            body["values"].as_object_mut().unwrap().remove(key);
        }
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            current.map_or(1, |current| current.revision),
            1,
            body,
        )?;
        Ok(())
    });
}

#[test]
fn workspace_status_role_rebinds_at_a_safe_generation_and_honors_an_override_after_restart() {
    const LEGACY: &str = "Coordinate work across projects. Answer status questions and delegate to feature and issue coordinators.";
    const CUSTOM: &str = "Ask before moving any workspace document.";
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    set_home_role(&f, Some(LEGACY));
    let wire = Arc::new(RoleWire::default());
    let rt = runtime();
    let session = rt.block_on(async {
        let app = boot(workspace_ports(&f, wire.clone())).await.unwrap();
        let session = open_home(&f, &app);
        send_workspace(
            &f,
            &app,
            &session,
            "role-first",
            "Use the current role",
            "watch-model",
        );
        within("the first request uses the saved role", async {
            while wire.prompts.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let epoch = read(&*f.store, |r| r.sessions().session(&session))
            .unwrap()
            .context_epoch;
        set_home_role(&f, None);
        assert!(wire.prompts.lock().unwrap()[0].contains(LEGACY));
        {
            let (released, signal) = &wire.release;
            *released.lock().unwrap() = true;
            signal.notify_one();
        }
        wait_for_replies(&f, 1).await;
        send_workspace(
            &f,
            &app,
            &session,
            "role-second",
            "Read the current status",
            "watch-model",
        );
        wait_for_replies(&f, 2).await;
        {
            let prompts = wire.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 2);
            for phrase in [
                "current authoritative work, operation and relevant provider records",
                "State when the records were read or which revision you observed",
                "explain uncertainty when evidence is missing or stale",
                "a planned step, a tool attempt, an observed result and a verified outcome",
                "stable work IDs, sessions and exact artifact versions",
                "Resolve references from reliable context",
                "Ask for clarification only when materially different actions remain possible",
                "routine reversible work within policy without repeated approval prompts",
            ] {
                assert!(
                    prompts[1].contains(phrase),
                    "missing {phrase} in {}",
                    prompts[1]
                );
            }
            assert!(!prompts[1].contains(LEGACY));
        }
        assert!(
            read(&*f.store, |r| r.sessions().session(&session))
                .unwrap()
                .context_epoch
                > epoch
        );
        set_home_role(&f, Some(CUSTOM));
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
        let app = boot(workspace_ports(&f, wire.clone())).await.unwrap();
        send_workspace(
            &f,
            &app,
            &session,
            "role-third",
            "Use my saved role",
            "watch-model",
        );
        wait_for_replies(&f, 3).await;
        {
            let prompts = wire.prompts.lock().unwrap();
            assert_eq!(prompts.len(), 3);
            assert!(prompts[2].contains(CUSTOM));
            assert!(!prompts[2].contains("current authoritative work"));
        }
        app.shutdown().await;
    });
}
