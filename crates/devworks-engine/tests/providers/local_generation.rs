use super::*;
use devworks_core::protocol::support::RevisionDimension;
use devworks_core::providers::{effort::NativeEffort, local};
use std::{sync::mpsc, time::Duration};

struct LoadGate {
    entered: Arc<tokio::sync::Notify>,
    release: mpsc::Receiver<()>,
    fail_retirement: bool,
}

#[derive(Clone)]
struct LocalFixture {
    runs: Arc<Mutex<Vec<Observed>>>,
    finish: ScriptFinish,
    qwen38: bool,
    cancel_at_sync: Arc<Mutex<Option<Cancellation>>>,
    loads: Arc<AtomicUsize>,
    synchronized: Arc<AtomicBool>,
    arm_final_gate: Option<Arc<AtomicBool>>,
    load_gate: Arc<Mutex<Option<LoadGate>>>,
}

#[derive(Clone, Copy)]
enum ScriptFinish {
    Tool,
    Answer,
    Cancel,
    CancelAtSynchronization,
    ToolWithoutContinuation,
    SyncFail,
    Fail,
    ParallelCalls,
}

#[derive(Debug, PartialEq)]
struct Observed {
    deadline_ms: u32,
    effort: Option<NativeEffort>,
    images: usize,
    tool_result: bool,
    reasoning_replayed: bool,
    schema: bool,
}
impl LocalFixture {
    fn new(finish: ScriptFinish, qwen38: bool) -> Self {
        Self {
            runs: Arc::new(Mutex::new(Vec::new())),
            finish,
            qwen38,
            cancel_at_sync: Arc::new(Mutex::new(None)),
            loads: Arc::new(AtomicUsize::new(0)),
            synchronized: Arc::new(AtomicBool::new(false)),
            arm_final_gate: None,
            load_gate: Default::default(),
        }
    }
}
impl local::Runtime for LocalFixture {
    fn profile(&self, model: &Id) -> Result<local::Profile, StorageError> {
        Ok(local::Profile {
            snapshot: model.as_str().into(),
            context_tokens: 10000,
            efforts: vec![
                "Low".into(),
                if self.qwen38 {
                    "Medium".into()
                } else {
                    "High".into()
                },
                "XHigh".into(),
            ],
            images: true,
            tools: true,
            thinking: true,
            structured_output: true,
        })
    }

    fn publication(&self, _: &str) -> Result<u64, local::Fault> {
        Ok(0)
    }

    fn load(
        &self,
        snapshot: &str,
        cancellation: &Cancellation,
    ) -> Result<local::LoadedSnapshot, local::Fault> {
        assert_eq!(snapshot, "a".repeat(64));
        self.loads.fetch_add(1, Ordering::SeqCst);
        if let Some(armed) = &self.arm_final_gate {
            armed.store(true, Ordering::SeqCst);
        }
        let gate = self.load_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            cancellation.cancel();
            gate.entered.notify_one();
            gate.release.recv_timeout(Duration::from_secs(10)).unwrap();
            return Err(if gate.fail_retirement {
                local::Fault {
                    code: "LocalSynchronizationFailed",
                    detail: "fixture device fence failed during cancelled cold load".into(),
                }
            } else {
                local::Fault {
                    code: "LocalCancelled",
                    detail: "fixture cold load retired after cancellation".into(),
                }
            });
        }
        Ok(local::LoadedSnapshot {
            publication: 0,
            model: Box::new(self.clone()),
        })
    }
}
impl local::Loaded for LocalFixture {
    fn generate(
        &self,
        request: &local::Request,
        cancellation: &Cancellation,
        event: &mut dyn FnMut(local::Delta),
    ) -> Result<local::Output, local::Fault> {
        let tool_result = request.messages.iter().any(|message| {
            matches!(message.role, local::Role::Tool) && !message.content.is_empty()
        });
        self.runs.lock().unwrap().push(Observed {
            deadline_ms: request.deadline_ms,
            effort: request.effort,
            images: request.messages.iter().flat_map(|message| &message.content)
                .filter(|content| matches!(content, local::Content::Image { bytes, .. } if bytes == b"fixture image"))
                .count(),
            tool_result,
            schema: request.schema.is_some(),
            reasoning_replayed: request.messages.iter().any(|message| message.thinking.as_deref() == Some("separate")),
        });
        let mut usage = local::Usage {
            prompt_tokens: Some(19),
            generated_tokens: Some(4),
            prefix_hit_tokens: (!matches!(self.finish, ScriptFinish::SyncFail))
                .then_some(if tool_result { 5 } else { 0 }),
        };
        event(local::Delta::Reasoning("separate".into()));
        event(local::Delta::Text("visible".into()));
        if matches!(self.finish, ScriptFinish::SyncFail) {
            event(local::Delta::Usage(local::Usage {
                prompt_tokens: usage.prompt_tokens.take(),
                ..Default::default()
            }));
        }
        let calls = || local::ToolCall {
            name: "get_session".into(),
            arguments: serde_json::from_value(json!({"sessionId":"session"})).unwrap(),
        };
        match self.finish {
            ScriptFinish::Cancel => {
                cancellation.cancel();
                event(local::Delta::Text("late".into()));
                Ok(local::Output {
                    finish: local::Finish::Cancelled,
                    tools: vec![calls()],
                    reasoning: None,
                    usage,
                })
            }
            ScriptFinish::Fail => {
                event(local::Delta::Usage(local::Usage {
                    generated_tokens: Some(4),
                    ..Default::default()
                }));
                Err(local::Fault {
                    code: "LocalSnapshotUnreadable",
                    detail: "Fixture read failure.".into(),
                })
            }
            ScriptFinish::ParallelCalls => Ok(local::Output {
                finish: local::Finish::Stop,
                tools: vec![calls(), calls()],
                reasoning: None,
                usage,
            }),
            ScriptFinish::CancelAtSynchronization => {
                *self.cancel_at_sync.lock().unwrap() = Some(cancellation.clone());
                Ok(local::Output {
                    finish: local::Finish::Stop,
                    tools: vec![calls()],
                    reasoning: None,
                    usage,
                })
            }
            ScriptFinish::Answer
            | ScriptFinish::Tool
            | ScriptFinish::ToolWithoutContinuation
            | ScriptFinish::SyncFail => Ok(local::Output {
                finish: local::Finish::Stop,
                tools: if tool_result
                    || request.tools.is_empty()
                    || matches!(self.finish, ScriptFinish::Answer)
                {
                    Vec::new()
                } else {
                    vec![calls()]
                },
                reasoning: (!matches!(self.finish, ScriptFinish::ToolWithoutContinuation))
                    .then(|| "separate".into()),
                usage,
            }),
        }
    }

    fn synchronize(&self) -> Result<(), local::Fault> {
        if matches!(self.finish, ScriptFinish::SyncFail) && self.runs.lock().unwrap().len() == 2 {
            return Err(local::Fault {
                code: "LocalSynchronizationFailed",
                detail: "fixture device fence failed".into(),
            });
        }
        self.synchronized.store(true, Ordering::SeqCst);
        if let Some(cancellation) = self.cancel_at_sync.lock().unwrap().take() {
            cancellation.cancel();
        }
        Ok(())
    }
}

fn composition(f: &Fx) -> (devworks_engine::Composition, LocalFixture) {
    let local = LocalFixture::new(ScriptFinish::Tool, false);
    (tool_runtime_composition(f), local)
}

fn tool(f: &Fx) -> ToolSchema {
    f.driver
        .schemas()
        .builtin(
            "sessions.get",
            devworks_core::registry::Mode::Query,
            devworks_core::registry::SchemaRevision(1),
            "get_session",
        )
        .unwrap()
}

fn invocation(
    f: &Fx,
    request: InferenceRequest,
) -> devworks_engine::providers::driver::NativeInvocation {
    f.native_invocation(
        request,
        PricingContext {
            input_semantics: InputSemantics::Unknown,
            cache_read_possible: false,
            cache_write_possible: false,
            cache_write_ttl_ms: None,
        },
        vec!["Text".into()],
        None,
        None,
        false,
    )
}

fn observed(
    result: &devworks_engine::providers::driver::ProviderInvocation,
    f: &Fx,
) -> devworks_core::services::usage::meter::Quantities {
    let DriveOutcome::Settled(balance) = &result.accounting else {
        panic!("{:?}", result.accounting)
    };
    assert!(balance.local_quiescent);
    assert_eq!(
        balance.classification,
        devworks_core::ports::usage::CostClassification::LocalFree
    );
    assert_eq!(balance.priced_micro_usd, Some(0));
    assert_eq!(
        read(f.store.as_ref(), |s| s.usage().usage_observations(
            &balance.attempt_id,
            None,
            8
        ))
        .len(),
        1
    );
    devworks_core::services::usage::accounting::summary(balance)
        .unwrap()
        .meter
        .quantities
}

fn generation_with_tool_and_output_cap(f: &Fx, tokens: u32) -> InferenceRequest {
    let mut request = f.generation(vec![tool(f)]);
    let InferenceInput::Generation { context, .. } = &mut request.input else {
        unreachable!()
    };
    let (bytes, _) = f
        .artifacts
        .read_exact(f.store.as_ref(), &f.context, context, 64 * 1024)
        .unwrap();
    let mut material: ProviderContext = serde_json::from_slice(&bytes).unwrap();
    material.parameters.max_output_tokens = Some(tokens);
    *context = f.bytes(&serde_json::to_vec(&material).unwrap());
    request
}

#[test]
fn embedded_generation_uses_the_owned_broker_and_replays_its_result() {
    runtime().block_on(async {
        let f = local_session();
        let (mut app, local) = composition(&f);
        app.config.providers = Some(
            ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local.clone())),
        );
        let app = devworks_engine::boot(app).await.unwrap();
        let request = generation_with_tool_and_output_cap(&f, 7);
        let progress = app
            .produce_and_dispatch_native_turn(invocation(&f, request.clone()), None)
            .await
            .unwrap();
        assert_eq!(
            progress.provider.result.outcome,
            Some(AttemptEnd::ToolCallsReady)
        );
        assert_eq!(progress.tool_dispatches.len(), 1);
        assert!(progress.tool_dispatches[0].outcome.is_ok());
        assert_eq!(observed(&progress.provider, &f).cached_read_tokens, Some(0));
        let attempt = progress.provider.result.attempt_id.as_ref().unwrap();
        assert_eq!(
            progress.tool_dispatches[0].call.native_call_id,
            format!("{}-1", attempt.0.as_str())
        );
        assert_eq!(
            progress.provider.result.effective_output_reservation_tokens,
            Some(7)
        );
        let receipts = read(f.store.as_ref(), |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: "provider_result".into(),
                    id: attempt.0.as_str().into(),
                },
                0,
                1,
            )
        });
        assert_eq!(receipts.events[0].kind, "ProviderResultRecorded");
        assert_eq!(receipts.events[0].payload["attemptId"], json!(attempt));
        assert_eq!(
            receipts.events[0].payload["effectiveOutputReservationTokens"],
            json!(7)
        );
        let usage = read(f.store.as_ref(), |s| {
            s.usage().usage_observations(&attempt.0, None, 8)
        });
        assert_eq!(usage[0].attempt_id, attempt.0);
        assert_eq!(usage[0].observation_key, "embedded-local-final");
        let continuation = progress.continuation.unwrap();
        let replay = app
            .produce_and_dispatch_native_turn(invocation(&f, request.clone()), None)
            .await
            .unwrap();
        assert!(matches!(
            replay.provider.accounting,
            DriveOutcome::AlreadyDispatched
        ));
        assert!(replay.tool_dispatches.is_empty());
        assert_eq!(
            replay.provider.result.effective_output_reservation_tokens,
            Some(7)
        );

        let mut next = request;
        next.request_id = id("local-next-request");
        if let InferenceInput::Generation { context, .. } = &mut next.input {
            *context = continuation;
        }
        let mut planned = invocation(&f, next);
        planned.attempt.admission_key = id("local-next-admission");
        let result = app
            .produce_and_dispatch_native_turn(planned, None)
            .await
            .unwrap();
        assert_eq!(result.provider.result.outcome, Some(AttemptEnd::Completed));
        let meter = observed(&result.provider, &f);
        assert_eq!(meter.input_tokens, Some(19));
        assert_eq!(meter.output_tokens, Some(4));
        assert_eq!(meter.cached_read_tokens, Some(5));
        assert_eq!(meter.cache_write_tokens, None);
        assert_eq!(meter.reasoning_tokens, None);
        assert_eq!(
            local.runs.lock().unwrap().as_slice(),
            &[
                Observed {
                    deadline_ms: 2_000,
                    effort: None,
                    images: 0,
                    tool_result: false,
                    reasoning_replayed: false,
                    schema: false
                },
                Observed {
                    deadline_ms: 2_000,
                    effort: None,
                    images: 0,
                    tool_result: true,
                    reasoning_replayed: true,
                    schema: false
                },
            ]
        );
        assert_eq!(local.loads.load(Ordering::SeqCst), 1);
        assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        assert!(app.shutdown().await.local_accelerator_closed);
    });
}

fn local_session() -> Fx {
    let f = Fx::new("EmbeddedLocal", Script::sse(""), false);
    commit_local_pin(&f, f.model.clone(), id("connection"));
    f
}

fn commit_local_pin(f: &Fx, model: Id, connection: Id) {
    run_write(f.store.as_ref(), WriteOptions::fixture(), move |tx| {
        tx.router()
            .put_session_pin(
                &StoredPin {
                    session_id: id("session"),
                    pin_id: id("committed-local"),
                    revision: 1,
                    model_id: model.clone(),
                    connection_id: connection,
                    upstream_model_id: Some(model.as_str().into()),
                    endpoint_profile: Some("EmbeddedLocal".into()),
                    identity_origin: "Resolved".into(),
                    intent: json!({"kind":"Model","modelId":model}).to_string(),
                    requested_effort: "Default".into(),
                    effective_effort: "Default".into(),
                    required_capabilities: vec![],
                    replaced_pin_id: None,
                    reason: "Initial".into(),
                    updated_at_ms: T0,
                },
                None,
            )
            .map(|_| ())
    })
    .unwrap();
}

fn select_remote_fixture(f: &Fx, user: &InvocationContext) {
    let authority = devworks_core::authority::HostAuthority {
        store: f.store.as_ref(),
        clock: f.h.clock.as_ref(),
        protected_branches: &[],
    };
    let gateway = devworks_core::gateway::Gateway {
        authority: &authority,
        store: f.store.as_ref(),
        ids: f.h.ids.as_ref(),
    };
    let frame = json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":45,
        "requestKey":"select-external","body":{"kind":"router.pin","sessionId":"session",
        "expectedPinRevision":"1","intent":{"kind":"Model","modelId":f.model},"effort":"Default"}});
    let reply = UseCases::new()
        .with_router(Arc::new(InferenceRouter::new(
            f.h.ids.clone(),
            f.h.clock(),
            f.connections.clone(),
        )))
        .command(
            &gateway,
            user,
            "router.pin",
            &serde_json::to_vec(&frame).unwrap(),
        )
        .unwrap();
    assert!(
        matches!(reply, devworks_core::protocol::CommandReply::Recorded{ref receipt,..}
        if matches!(receipt.decision,devworks_core::protocol::results::DomainDecision::Applied{..})),
        "{reply:?}"
    );
    let route = read(f.store.as_ref(), |r| {
        r.router().protected_routes(&id("session"))
    })
    .remove(0);
    assert!(route.local_pin.is_some());
    assert!(route.destination.is_none());
}

#[test]
fn a_new_local_pin_fences_the_first_tool_effect_after_tool_calls_ready() {
    runtime().block_on(async {
        let mut f = local_session();
        let (app, local) = composition(&f);
        let app = devworks_engine::boot(app).await.unwrap();
        f.driver = NativeProviders::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.connections.clone(),
            f.usage.clone(),
            f.driver.schemas().clone(),
            ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local.clone())),
        );
        let result = f.produce(f.generation(vec![tool(&f)])).await.unwrap();
        assert_eq!(result.result.outcome, Some(AttemptEnd::ToolCallsReady));
        run_write(f.store.as_ref(), WriteOptions::fixture(), |tx| {
            let mut pin = tx.router().session_pin(&id("session"))?.unwrap();
            pin.replaced_pin_id = Some(pin.pin_id);
            pin.pin_id = id("later-selection");
            pin.revision = 2;
            pin.reason = "SelectionChanged".into();
            tx.router().put_session_pin(&pin, Some(1)).map(|_| ())
        })
        .unwrap();
        let calls = app
            .dispatch_pending_tool_calls(&f.context, &id("session"))
            .unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].outcome.is_ok());
        assert!(
            f.transcript()
                .iter()
                .any(|entry| entry.kind == "ToolResponseRecorded"
                    && entry.body["outcome"]["kind"] == "CancelledBeforeDispatch")
        );
        assert!(
            !f.transcript()
                .iter()
                .any(|entry| entry.kind == "ToolDispatchStarted")
        );
        assert!(
            f.transcript()
                .iter()
                .any(|entry| entry.kind == "ToolCallRecorded")
        );
        assert_eq!(local.runs.lock().unwrap().len(), 1);
        app.shutdown().await;
    });
}

#[test]
fn embedded_conversation_without_a_committed_pin_never_loads_the_worker() {
    runtime().block_on(async {
        let mut f = Fx::new("EmbeddedLocal", Script::sse(""), false);
        let local = LocalFixture::new(ScriptFinish::ToolWithoutContinuation, false);
        f.driver = NativeProviders::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.connections.clone(),
            f.usage.clone(),
            f.driver.schemas().clone(),
            ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local.clone())),
        );
        let result = f.produce(f.generation(vec![])).await;
        assert!(matches!(result, Err(StorageError::ScopeDenied))
            || matches!(result, Ok(ref result) if result.result.outcome == Some(AttemptEnd::Failed)));
        assert_eq!(local.loads.load(Ordering::SeqCst), 0);
        assert!(local.runs.lock().unwrap().is_empty());
    });
}

#[test]
fn protected_native_provider_cancels_before_open_without_a_human_decision() {
    runtime().block_on(async {
        let f = Fx::new("CompatibleChat", Script::sse(""), false);
        let user = principal(f.store.as_ref(), "reviewer", PrincipalKind::Human);
        let actor = user.principal().clone();
        run_write(f.store.as_ref(), WriteOptions::fixture(), move |tx| {
            tx.decisions().bind_notification_user(&actor)
        })
        .unwrap();
        commit_local_pin(&f, id(&"f".repeat(64)), id("embedded-local"));
        assert!(matches!(
            f.produce(f.generation(vec![])).await.unwrap().accounting,
            DriveOutcome::Refused(_)
        ));
        select_remote_fixture(&f, &user);
        let mut request = f.generation(vec![]);
        request.options.deadline_ms = 400;
        assert!(matches!(
            f.produce(request).await.unwrap().accounting,
            DriveOutcome::Refused(_)
        ));
        assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        let expired = read(f.store.as_ref(), |r| {
            r.decisions().list_approval_sources(
                &ApprovalSourceFilter {
                    scope: ConfigScope::Workspace,
                    state: Some("Expired".into()),
                },
                None,
                4,
            )
        });
        assert_eq!(expired.len(), 1);
        let row = read(f.store.as_ref(), |r| r.decisions().approval(&expired[0].id)).unwrap();
        assert_eq!(
            row.operation_kind,
            devworks_core::services::approvals::disclosure::OPERATION
        );
        assert_eq!(
            row.payload["reviewed"]["destination"]["provider"]["connection"],
            "connection"
        );
    });
}

#[test]
fn protected_native_provider_opens_once_after_the_desktop_owner_approves() {
    runtime().block_on(async {
        let wire="data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"settled\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
        let f=Fx::new("CompatibleChat",Script::sse(wire),false);
        let app=devworks_engine::boot(tool_runtime_composition(&f)).await.unwrap();
        let human=principal(f.store.as_ref(),"reviewer",PrincipalKind::Human);
        let actor=human.principal().clone();
        run_write(f.store.as_ref(),WriteOptions::fixture(),move|tx|tx.decisions().bind_notification_user(&actor)).unwrap();
        let owner=devworks_core::context::HostIngress::new(f.store.as_ref()).context(
            human.principal().clone(),PrincipalKind::Human,id("desktop-review"),id("desktop-ui"),
            Counter::new(f.store.info().restore_epoch).unwrap(),Revision::new(1).unwrap());
        commit_local_pin(&f,id(&"f".repeat(64)),id("embedded-local"));
        select_remote_fixture(&f,&owner);
        let mut request=f.generation(vec![]);
        request.options.deadline_ms=15_000;
        let (sent,())=tokio::join!(f.produce(request),async {
            let decision=tokio::time::timeout(std::time::Duration::from_secs(10),async {
                loop {
                    let rows=read(f.store.as_ref(),|r|r.decisions().list_approval_sources(
                        &ApprovalSourceFilter{scope:ConfigScope::Workspace,state:Some("Pending".into())},None,4));
                    if let Some(row)=rows.first() {
                        break read(f.store.as_ref(),|r|r.decisions().approval(&row.id)).unwrap();
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
            }).await.expect("protected provider must stage a desktop review");
            assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
            let frame=json!({"mode":"Command","protocol":"1.0-draft.1","schemaRevision":3,"requestKey":"approve-disclosure",
                "body":{"kind":"approvals.record_human_decision","proposalId":decision.id,"expectedRevision":decision.revision.to_string(),
                "contentDigest":decision.content_digest,"decision":"Approve","rationale":"Release this exact session input to the selected provider."}});
            let review=app.record_human_decision(&owner,&serde_json::to_vec(&frame).unwrap()).unwrap();
            assert!(matches!(review,devworks_core::protocol::CommandReply::Recorded{ref receipt,..}
                if matches!(receipt.decision, devworks_core::protocol::results::DomainDecision::Applied{..})), "{review:?}");
        });
        assert_eq!(sent.unwrap().result.outcome,Some(AttemptEnd::Completed));
        assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(),1);
        let route=read(f.store.as_ref(),|r|r.router().protected_routes(&id("session"))).remove(0);
        assert_eq!(route.destination.unwrap()["provider"]["connection"],"connection");
        app.shutdown().await;
    });
}

#[test]
fn embedded_generation_fences_tools_and_keeps_only_observed_usage_on_failure_or_cancel() {
    runtime().block_on(async {
        for (finish, expected, prefix) in [
            (ScriptFinish::Cancel, AttemptEnd::Cancelled, Some(0)),
            (
                ScriptFinish::CancelAtSynchronization,
                AttemptEnd::Cancelled,
                Some(0),
            ),
            (ScriptFinish::Fail, AttemptEnd::Failed, None),
            (ScriptFinish::ParallelCalls, AttemptEnd::Failed, Some(0)),
        ] {
            let mut f = local_session();
            let local = LocalFixture::new(finish, false);
            f.driver = NativeProviders::new(
                f.store.clone(),
                f.artifacts.clone(),
                f.connections.clone(),
                f.usage.clone(),
                f.driver.schemas().clone(),
                ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local)),
            );
            let result = f.produce(f.generation(vec![tool(&f)])).await.unwrap();
            assert_eq!(result.result.outcome, Some(expected));
            assert_eq!(
                read(f.store.as_ref(), |r| r
                    .router()
                    .protected_routes(&id("session")))
                .len(),
                1
            );
            let meter = observed(&result, &f);
            assert_eq!(meter.output_tokens, Some(4));
            assert_eq!(meter.cached_read_tokens, prefix);
            assert!(
                !f.transcript()
                    .iter()
                    .any(|row| row.kind == "ToolCallRecorded")
            );
            assert!(
                !f.transcript()
                    .iter()
                    .any(|row| row.body.to_string().contains("late"))
            );
            assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        }
    });
}

#[test]
fn embedded_generation_qualifies_effort_thinking_schema_and_authorized_image_material() {
    runtime().block_on(async {
        for (qwen38, requested, disable, expected) in [
            (false, "Medium", false, None),
            (true, "High", false, None),
            (false, "High", false, Some(NativeEffort::High)),
            (true, "Medium", false, Some(NativeEffort::Medium)),
            (false, "XHigh", true, Some(NativeEffort::None)),
            (false, "none", false, Some(NativeEffort::None)),
        ] {
            let mut f = local_session();
            if qwen38 {
                let model = f.model.clone();
                write(f.store.as_ref(), move |tx| {
                    let mut current = tx.router().route_model(&model)?.unwrap();
                    current.efforts[1] = "Medium".into();
                    tx.router()
                        .put_route_model(&current, Some(current.revision))?;
                    Ok(())
                })
                .unwrap();
            }
            let local = Arc::new(LocalFixture::new(ScriptFinish::Answer, qwen38));
            f.driver = NativeProviders::new(
                f.store.clone(),
                f.artifacts.clone(),
                f.connections.clone(),
                f.usage.clone(),
                f.driver.schemas().clone(),
                ProviderComposition::new(f.http.clone()).with_local_runtime(local.clone()),
            );
            let mut request = f.generation(vec![]);
            request.options.effort = Some(EffortOption {
                value: id(requested),
                required: true,
            });
            request.options.output_schema =
                Some(devworks_core::providers::systemone::result_reference());
            let InferenceInput::Generation {
                context,
                requires_images,
                ..
            } = &mut request.input
            else {
                unreachable!()
            };
            let (bytes, _) = f
                .artifacts
                .read_exact(f.store.as_ref(), &f.context, context, 1024 * 1024)
                .unwrap();
            let mut material: ProviderContext = serde_json::from_slice(&bytes).unwrap();
            if disable {
                material.parameters.thinking =
                    Some(devworks_core::providers::context::Thinking::Disabled);
            }
            let staged = f
                .artifacts
                .stage_host_bytes(f.store.as_ref(), b"fixture image", json!({"fixture":true}))
                .unwrap()
                .unwrap();
            let file = staged.clone();
            let service = f.artifacts.clone();
            let image = write(f.store.as_ref(), move |tx| {
                service.commit_host_bytes(
                    tx,
                    &file,
                    "Fixture image",
                    "image/png",
                    json!({"fixture":true}),
                )
            })
            .unwrap();
            f.artifacts
                .settle_host_bytes(f.store.as_ref(), &staged, true);
            material.messages[0].content.push(ContentBlock::Image {
                artifact: version_ref(&image),
                detail: None,
                cache: None,
            });
            *context = f.bytes(&serde_json::to_vec(&material).unwrap());
            *requires_images = true;
            let result = f.produce(request).await;
            if let Some(effort) = expected {
                let result = result.unwrap();
                assert_eq!(result.result.outcome, Some(AttemptEnd::Completed));
                if effort == NativeEffort::None {
                    assert!(!f.transcript().iter().any(|row| row.kind == "NativeItem"));
                }
                assert_eq!(
                    local.runs.lock().unwrap().as_slice(),
                    &[Observed {
                        deadline_ms: 2_000,
                        effort: Some(effort),
                        images: 1,
                        tool_result: false,
                        reasoning_replayed: false,
                        schema: true,
                    }]
                );
            } else {
                assert!(matches!(result, Err(error) if error.to_string().contains("effort")));
                assert!(local.runs.lock().unwrap().is_empty());
            }
            assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        }
    });
}

enum StoreHook {
    CancelBeforeStart(Cancellation),
    CancelAtTerminal(Cancellation),
    ReplaceSnapshotAtFinalGate(Arc<AtomicBool>),
    RefuseFinalGate {
        armed: Arc<AtomicBool>,
        error: Mutex<Option<StorageError>>,
    },
}

struct BoundaryStore {
    inner: Arc<dyn ApplicationStore>,
    hook: StoreHook,
    fired: AtomicBool,
}

impl ApplicationStore for BoundaryStore {
    fn info(&self) -> StoreInfo {
        self.inner.info()
    }

    fn submit_write(
        &self,
        options: WriteOptions,
        job: Box<dyn WriteJob>,
    ) -> Result<(), StorageError> {
        if let StoreHook::RefuseFinalGate { armed, error } = &self.hook
            && armed.swap(false, Ordering::SeqCst)
            && let Some(error) = error.lock().unwrap().take()
        {
            self.fired.store(true, Ordering::SeqCst);
            return Err(error);
        }
        if let StoreHook::ReplaceSnapshotAtFinalGate(armed) = &self.hook
            && armed.swap(false, Ordering::SeqCst)
        {
            // Commit another publication before handing the final gate to the real writer.
            write(self.inner.as_ref(), |tx| {
                let mut snapshot = tx.router().local_snapshots()?.pop().unwrap();
                snapshot.publication += 1;
                tx.router().put_local_snapshot(&snapshot)
            })?;
            self.fired.store(true, Ordering::SeqCst);
        }
        if let StoreHook::CancelAtTerminal(cancellation) = &self.hook
            && !self.fired.load(Ordering::SeqCst)
        {
            let observed = read_snapshot(self.inner.as_ref(), &ReadOptions::default(), |read| {
                let Some(attempt) = read
                    .usage()
                    .inference_attempts(&UsageAttemptFilter::default(), None, 1)?
                    .into_iter()
                    .next()
                else {
                    return Ok(false);
                };
                Ok(!read
                    .usage()
                    .usage_observations(&attempt.attempt_id, None, 1)?
                    .is_empty())
            })?;
            if observed && !self.fired.swap(true, Ordering::SeqCst) {
                cancellation.cancel();
            }
        }
        self.inner.submit_write(options, job)
    }

    fn read(
        &self,
        options: &ReadOptions,
        work: &mut dyn FnMut(&dyn ReadSnapshot) -> Result<(), StorageError>,
    ) -> Result<(), StorageError> {
        self.inner.read(options, &mut |snapshot| {
            if let StoreHook::CancelBeforeStart(cancellation) = &self.hook
                && !self.fired.load(Ordering::SeqCst)
                && snapshot
                    .usage()
                    .inference_attempts(&UsageAttemptFilter::default(), None, 1)?
                    .iter()
                    .any(|attempt| attempt.state == AttemptState::Dispatched)
                && !self.fired.swap(true, Ordering::SeqCst)
            {
                cancellation.cancel();
            }
            work(snapshot)
        })
    }
}

fn boundary_driver(f: &mut Fx, local: LocalFixture, hook: StoreHook) -> Arc<BoundaryStore> {
    let store = Arc::new(BoundaryStore {
        inner: f.store.clone(),
        hook,
        fired: AtomicBool::new(false),
    });
    f.driver = NativeProviders::new(
        store.clone(),
        f.artifacts.clone(),
        f.connections.clone(),
        f.usage.clone(),
        f.driver.schemas().clone(),
        ProviderComposition::new(f.http.clone()).with_local_runtime(Arc::new(local)),
    );
    store
}

#[test]
fn embedded_cancellation_after_dispatch_survives_terminal_receipt_replay() {
    runtime().block_on(async {
        for before_start in [true, false] {
            let mut f = local_session();
            let local = LocalFixture::new(ScriptFinish::ToolWithoutContinuation, false);
            let token = Cancellation::new();
            let hook = if before_start {
                StoreHook::CancelBeforeStart(token.clone())
            } else {
                StoreHook::CancelAtTerminal(token.clone())
            };
            let store = boundary_driver(&mut f, local.clone(), hook);
            let request = f.generation(vec![tool(&f)]);
            let result = f
                .driver
                .produce_cancellable(invocation(&f, request.clone()), Some(token))
                .await
                .unwrap();
            assert!(store.fired.load(Ordering::SeqCst));
            assert_eq!(
                local.loads.load(Ordering::SeqCst),
                usize::from(!before_start)
            );
            assert_eq!(result.result.outcome, Some(AttemptEnd::Cancelled));
            let DriveOutcome::Settled(balance) = result.accounting else {
                panic!("cancelled attempt was not settled")
            };
            assert!(balance.local_quiescent && !balance.unknown_tail);
            let summary = devworks_core::services::usage::accounting::summary(&balance).unwrap();
            assert_eq!(
                summary.meter.quantities.output_tokens,
                (!before_start).then_some(4)
            );
            let rows = f.transcript();
            assert!(
                !rows
                    .iter()
                    .any(|row| matches!(row.kind.as_str(), "ToolCallRecorded" | "NativeItem"))
            );
            assert!(
                rows.iter().any(|row| {
                    row.body["interrupted"] == true
                        && row.body["visibleText"] == if before_start { "" } else { "visible" }
                }),
                "{rows:?}"
            );
            let replay = f.produce(request).await.unwrap();
            assert!(matches!(replay.accounting, DriveOutcome::AlreadyDispatched));
            assert_eq!(replay.result.outcome, Some(AttemptEnd::Cancelled));
            assert_eq!(replay.result.attempt_id, result.result.attempt_id);
        }
    });
}

#[test]
fn embedded_final_gate_preserves_typed_error_after_synchronizing_and_settling() {
    runtime().block_on(async {
        for conflict in [false, true] {
            let mut f = local_session();
            let mut local = LocalFixture::new(ScriptFinish::Tool, false);
            let armed = Arc::new(AtomicBool::new(false));
            local.arm_final_gate = Some(armed.clone());
            let error = if conflict {
                StorageError::conflict(
                    RevisionDimension::Configuration,
                    "session_route_pin",
                    id("session"),
                    Revision::new(1).unwrap(),
                    Revision::new(2).unwrap(),
                )
            } else {
                StorageError::ScopeDenied
            };
            let store = boundary_driver(
                &mut f,
                local.clone(),
                StoreHook::RefuseFinalGate {
                    armed,
                    error: Mutex::new(Some(error)),
                },
            );
            let request = f.generation(vec![tool(&f)]);
            match f.produce(request.clone()).await {
                Err(StorageError::RevisionConflict(conflict_record)) if conflict => {
                    assert_eq!(conflict_record.target_kind, "session_route_pin");
                    assert_eq!(conflict_record.target_id, id("session"));
                    assert_eq!(conflict_record.current.get(), 2);
                }
                Err(StorageError::ScopeDenied) if !conflict => {}
                Err(error) => panic!("wrong final gate error: {error:?}"),
                Ok(_) => panic!("gate refusal was hidden"),
            }
            assert!(store.fired.load(Ordering::SeqCst));
            assert!(local.synchronized.load(Ordering::SeqCst));
            assert!(local.runs.lock().unwrap().is_empty());
            assert!(
                !f.transcript()
                    .iter()
                    .any(|row| row.kind == "ToolCallRecorded")
            );
            let attempts = read(f.store.as_ref(), |read| {
                read.usage()
                    .inference_attempts(&UsageAttemptFilter::default(), None, 10)
            });
            assert_eq!(attempts.len(), 1);
            let balance = read(f.store.as_ref(), |read| {
                read.usage().attempt_balance(&attempts[0].attempt_id)
            })
            .unwrap();
            assert!(balance.local_quiescent && !balance.unknown_tail);
            let replay = f.produce(request).await.unwrap();
            assert!(matches!(replay.accounting, DriveOutcome::AlreadyDispatched));
            assert_eq!(replay.result.outcome, Some(AttemptEnd::Failed));
        }
    });
}

#[test]
fn exact_snapshot_publication_is_checked_by_the_final_writer() {
    runtime().block_on(async {
        let mut f = local_session();
        let mut local = LocalFixture::new(ScriptFinish::Tool, false);
        let armed = Arc::new(AtomicBool::new(false));
        local.arm_final_gate = Some(armed.clone());
        let store = boundary_driver(
            &mut f,
            local.clone(),
            StoreHook::ReplaceSnapshotAtFinalGate(armed),
        );
        let result = f.produce(f.generation(vec![tool(&f)])).await;
        let error = result
            .err()
            .expect("writer should refuse the stale resident");
        assert!(
            error.to_string().contains("LocalSnapshotChanged"),
            "{error}"
        );
        assert!(store.fired.load(Ordering::SeqCst));
        assert!(local.synchronized.load(Ordering::SeqCst));
        assert!(local.runs.lock().unwrap().is_empty());
        assert!(
            !f.transcript()
                .iter()
                .any(|row| row.kind == "ToolCallRecorded")
        );
    });
}

#[test]
fn saturated_dispatch_replays_its_typed_refusal_without_materializing_context() {
    runtime().block_on(async {
        let mut f = local_session();
        let local = Arc::new(LocalFixture::new(ScriptFinish::Answer, false));
        f.driver = NativeProviders::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.connections.clone(),
            f.usage.clone(),
            f.driver.schemas().clone(),
            ProviderComposition::new(f.http.clone()).with_local_runtime(local.clone()),
        );
        let slots = f.driver.hold_fixture_local_slots(3).unwrap();
        let mut request = f.generation(vec![]);
        let InferenceInput::Generation {
            context,
            requires_images,
            ..
        } = &mut request.input
        else {
            unreachable!("fixture is a generation");
        };
        let (bytes, _) = f
            .artifacts
            .read_exact(f.store.as_ref(), &f.context, context, 1024 * 1024)
            .unwrap();
        let mut material: ProviderContext = serde_json::from_slice(&bytes).unwrap();
        // Quote preparation sees a valid context, but materialization would fail to resolve
        // this image. Capacity refusal must end the attempt before that read.
        let mut missing = context.clone();
        missing.version_id = id("missing-image-version");
        missing.media_type = "image/png".into();
        material.messages[0].content.push(ContentBlock::Image {
            artifact: missing,
            detail: None,
            cache: None,
        });
        *requires_images = true;
        *context = f.bytes(&serde_json::to_vec(&material).unwrap());
        let first = f.produce(request.clone()).await.err().unwrap().to_string();
        assert!(first.contains("LocalQueueFull"), "{first}");
        drop(slots);
        let replay = f.produce(request).await.err().unwrap().to_string();
        assert_eq!(first, replay);
        assert_eq!(local.loads.load(Ordering::SeqCst), 0);
        let attempts = read(f.store.as_ref(), |s| {
            s.usage()
                .inference_attempts(&UsageAttemptFilter::default(), None, 10)
        });
        assert_eq!(attempts.len(), 1);
        let receipt = read(f.store.as_ref(), |s| {
            s.history().page(
                &EventFilter::Aggregate {
                    kind: "provider_result".into(),
                    id: attempts[0].attempt_id.as_str().into(),
                },
                0,
                1,
            )
        });
        assert!(
            receipt.events[0]
                .payload
                .get("effectiveOutputReservationTokens")
                .is_none()
        );
    });
}

#[test]
fn native_sync_failure_retains_durable_custody_and_fences_tool_publication() {
    runtime().block_on(async {
        let mut f = local_session();
        let local = Arc::new(LocalFixture::new(ScriptFinish::SyncFail, false));
        f.driver = NativeProviders::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.connections.clone(),
            f.usage.clone(),
            f.driver.schemas().clone(),
            ProviderComposition::new(f.http.clone()).with_local_runtime(local.clone()),
        );
        let mut warm_request = f.generation(vec![]);
        warm_request.request_id = id("warm-before-sync-failure");
        let mut warm = invocation(&f, warm_request);
        warm.attempt.admission_key = id("warm-before-sync-failure-admission");
        assert_eq!(
            f.driver
                .produce_cancellable(warm, None)
                .await
                .unwrap()
                .result
                .outcome,
            Some(AttemptEnd::Completed)
        );
        let previous_transcript = f.transcript();
        let original_request = generation_with_tool_and_output_cap(&f, 7);
        let original = f.produce(original_request.clone()).await.err().unwrap();
        assert!(matches!(
            original,
            StorageError::StorageUnavailable {
                cause: Unavailable::UnsupportedRuntime,
                ..
            }
        ));
        assert!(original.to_string().contains("fixture device fence failed"));
        let attempt = read(f.store.as_ref(), |s| {
            s.usage()
                .inference_attempts(&UsageAttemptFilter::default(), None, 8)
        })
        .into_iter()
        .find(|attempt| attempt.request_id == original_request.request_id)
        .unwrap();
        assert_eq!(attempt.state, AttemptState::Dispatched);
        let balance = read(f.store.as_ref(), |s| {
            s.usage().attempt_balance(&attempt.attempt_id)
        })
        .unwrap();
        assert!(!balance.local_quiescent);
        let summary = devworks_core::services::usage::accounting::summary(&balance).unwrap();
        assert!(summary.custody_recovery_reason.is_some());
        assert_eq!(summary.meter.quantities.input_tokens, Some(19));
        assert_eq!(summary.meter.quantities.output_tokens, Some(4));
        assert_eq!(summary.meter.quantities.cached_read_tokens, None);
        let observations = || {
            read(f.store.as_ref(), |s| {
                s.usage().usage_observations(&attempt.attempt_id, None, 8)
            })
        };
        let before_observations = observations();
        assert_eq!(before_observations.len(), 1);
        assert_eq!(
            before_observations[0].observation_key,
            "embedded-local-final"
        );
        let receipts = || {
            read(f.store.as_ref(), |s| {
                s.history().page(
                    &EventFilter::Aggregate {
                        kind: "provider_result".into(),
                        id: attempt.attempt_id.as_str().into(),
                    },
                    0,
                    8,
                )
            })
            .events
        };
        let before_replay = receipts();
        assert_eq!(before_replay.len(), 1);
        assert_eq!(before_replay[0].kind, "ProviderResultRecorded");
        let payload = &before_replay[0].payload;
        assert_eq!(
            payload["attemptId"],
            json!(AttemptId(attempt.attempt_id.clone()))
        );
        assert_eq!(payload["outcome"], "UnknownTail");
        assert_eq!(payload["effectiveOutputReservationTokens"], 7);
        let replay = f.produce(original_request).await.err().unwrap();
        assert_eq!(replay.to_string(), original.to_string());
        let after_replay = receipts();
        assert_eq!(after_replay.len(), 1);
        assert_eq!(&after_replay[0].payload, payload);
        assert_eq!(observations(), before_observations);
        assert_eq!(f.transcript(), previous_transcript);
        let mut request = f.generation(vec![]);
        request.request_id = id("after-sync-failure");
        let mut refusals = Vec::new();
        for _ in 0..2 {
            let mut next = invocation(&f, request.clone());
            next.attempt.admission_key = id("after-sync-failure-admission");
            refusals.push(
                f.driver
                    .produce_cancellable(next, None)
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
            );
        }
        assert!(
            refusals[0].contains("LocalDeviceQuarantined"),
            "{refusals:?}"
        );
        assert_eq!(refusals[0], refusals[1]);
        assert_eq!(local.loads.load(Ordering::SeqCst), 1);
        assert_eq!(local.runs.lock().unwrap().len(), 2);
    });
}

#[cfg(feature = "test-support")]
#[test]
fn cancelled_cold_load_quarantines_and_replays_waiters_only_if_retirement_failed() {
    runtime().block_on(async {
        for fail_retirement in [false, true] {
            let mut f = local_session();
            // The cancelled turn can append a terminal entry before the waiter reaches its
            // dispatch check. Use two sessions to exercise the shared worker independently.
            let waiting_session = id("waiting-during-cold-load-session");
            let session_id = waiting_session.clone();
            write(f.store.as_ref(), move |tx| {
                let mut session = tx.sessions().session(&id("session"))?.unwrap();
                session.id = session_id;
                session.conversation_id = id("waiting-during-cold-load-conversation");
                tx.sessions().insert_session(&session)?;
                let mut pin = tx.router().session_pin(&id("session"))?.unwrap();
                pin.session_id = session.id;
                pin.pin_id = id("waiting-during-cold-load-pin");
                tx.router().put_session_pin(&pin, None).map(|_| ())
            })
            .unwrap();
            let local = Arc::new(LocalFixture::new(ScriptFinish::Answer, false));
            let (release, resume) = mpsc::channel();
            let entered = Arc::new(tokio::sync::Notify::new());
            *local.load_gate.lock().unwrap() = Some(LoadGate {
                entered: entered.clone(),
                release: resume,
                fail_retirement,
            });
            f.driver = NativeProviders::new(
                f.store.clone(),
                f.artifacts.clone(),
                f.connections.clone(),
                f.usage.clone(),
                f.driver.schemas().clone(),
                ProviderComposition::new(f.http.clone()).with_local_runtime(local.clone()),
            );
            let mut request = f.generation(vec![tool(&f)]);
            request.options.deadline_ms = 15_000;
            let initial = {
                let driver = f.driver.clone();
                let admitted = invocation(&f, request.clone());
                tokio::spawn(async move { driver.produce_cancellable(admitted, None).await })
            };
            tokio::time::timeout(Duration::from_secs(10), entered.notified())
                .await
                .unwrap();
            let mut waiting = f.generation(vec![]);
            waiting.request_id = id("waiting-during-cold-load");
            waiting.options.deadline_ms = 15_000;
            waiting.attribution = Attribution::Workspace {
                session_id: waiting_session.clone(),
            };
            let InferenceInput::Generation { session_id, .. } = &mut waiting.input else {
                unreachable!();
            };
            *session_id = waiting_session.clone();
            let waiting_invocation = || {
                let mut admitted = invocation(&f, waiting.clone());
                admitted.context = admitted.context.with_session(waiting_session.clone());
                admitted.logical.session_id = Some(waiting_session.clone());
                admitted.attempt.admission_key = id("waiting-during-cold-load-admission");
                admitted
            };
            let mut pending = {
                let driver = f.driver.clone();
                let admitted = waiting_invocation();
                tokio::spawn(async move { driver.produce_cancellable(admitted, None).await })
            };
            tokio::time::timeout(Duration::from_secs(8), async {
                while f.driver.fixture_local_waiters() == 0 {
                    if pending.is_finished() {
                        let error = (&mut pending).await.unwrap().err();
                        panic!("waiting attempt ended before entering the native queue: {error:?}");
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert_eq!(local.loads.load(Ordering::SeqCst), 1);
            assert!(local.runs.lock().unwrap().is_empty());
            release.send(()).unwrap();

            let initial = initial.await.unwrap();
            let pending = pending.await.unwrap();
            if fail_retirement {
                let original = initial.err().unwrap().to_string();
                assert!(
                    original.contains("fixture device fence failed during cancelled cold load")
                );
                assert_eq!(
                    f.driver
                        .produce_cancellable(invocation(&f, request), None)
                        .await
                        .err()
                        .unwrap()
                        .to_string(),
                    original
                );
                let quarantined = pending.err().unwrap().to_string();
                assert!(quarantined.contains("LocalDeviceQuarantined"));
                assert_eq!(
                    f.driver
                        .produce_cancellable(waiting_invocation(), None)
                        .await
                        .err()
                        .unwrap()
                        .to_string(),
                    quarantined
                );
                let attempts = read(f.store.as_ref(), |s| {
                    s.usage()
                        .inference_attempts(&UsageAttemptFilter::default(), None, 8)
                });
                assert_eq!(attempts.len(), 2);
                for attempt in attempts {
                    let balance = read(f.store.as_ref(), |s| {
                        s.usage().attempt_balance(&attempt.attempt_id)
                    })
                    .unwrap();
                    assert_eq!(
                        balance.local_quiescent,
                        attempt.request_id == waiting.request_id
                    );
                }
                for session in [id("session"), waiting_session] {
                    let transcript =
                        read(f.store.as_ref(), |s| s.sessions().entries(&session, 0, 500));
                    assert!(transcript.iter().all(|row| {
                        row.kind != "ToolCallRecorded"
                            && row
                                .body
                                .get("visibleText")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .is_empty()
                    }));
                }
                assert_eq!(local.loads.load(Ordering::SeqCst), 1);
                assert!(local.runs.lock().unwrap().is_empty());
            } else {
                assert_eq!(initial.unwrap().result.outcome, Some(AttemptEnd::Cancelled));
                assert_eq!(pending.unwrap().result.outcome, Some(AttemptEnd::Completed));
                assert_eq!(local.loads.load(Ordering::SeqCst), 2);
                assert_eq!(local.runs.lock().unwrap().len(), 1);
            }
        }
    });
}
