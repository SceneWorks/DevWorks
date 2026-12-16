//! Scripted provider bytes travel through the native agent, broker, approval and SQLite.
use super::*;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::protocol::records::{RouteIntent, TierName};
use devworks_core::services::evals::applicability as scope;

struct GuardWire {
    arguments: Mutex<Option<Value>>,
}
impl StreamingHttp for GuardWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let req: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let tools = req["tools"].as_array();
        let offered =
            |name: &str| tools.is_some_and(|ts| ts.iter().any(|t| t["function"]["name"] == name));
        let inspect = "desktop_inspect_query";
        let control = "desktop_request_control_command";
        let args = if offered(inspect) && offered(control) {
            self.arguments.lock().unwrap().take()
        } else {
            None
        };
        let (delta, finish) = if let Some(args) = args {
            assert!(
                req["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|m| m["role"] == "system"
                        && m["content"].to_string().contains("DEVWORKS_GUARDED_V1")),
                "guard instructions must reach the actual provider"
            );
            let mut steps = Vec::new();
            let mut calls = Vec::new();
            for (i, (tool, after)) in [
                (inspect, None),
                (control, Some(0)),
                (control, Some(0)),
                (inspect, Some(0)),
                (control, Some(3)),
                (control, Some(0)),
                (control, Some(0)),
                (control, Some(0)),
            ]
            .into_iter()
            .enumerate()
            {
                let mut step = json!({"tool":tool});
                if let Some(after) = after {
                    step["when"] = json!({"kind":"completed","after":after});
                }
                steps.push(step);
                let arguments = if tool == inspect {
                    json!({})
                } else {
                    args.clone()
                };
                calls.push(
                    json!({"index":i, "id":format!("guarded-{i}"),"type":"function",
                    "function":{"name":tool,"arguments":arguments.to_string()}}),
                );
            }
            let plan = json!({"steps":steps});
            (
                json!({"content":format!("DEVWORKS_GUARDED_V1 {plan}"),"tool_calls":calls}),
                "tool_calls",
            )
        } else {
            (json!({"content":"finished"}), "stop")
        };
        let first = json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]});
        let end = json!({"choices":[{"index":0,"delta":{},"finish_reason":finish}]});
        Ok(Box::new(approval_wait::Body(Some(
            format!("data: {first}\n\ndata: {end}\n\ndata: [DONE]\n\n").into_bytes(),
        ))))
    }
}
fn approved_agent(fx: &Fx, ctx: &InvocationContext) {
    let ctx = ctx.clone();
    fx.tx(move |_, tx| {
        use devworks_core::services::evals::policy::Policy;
        let tool_schema = devworks_core::settings::catalog::descriptor("tools.overrides")
            .unwrap()
            .schema_ref();
        let tier_schema = devworks_core::settings::catalog::descriptor("routing.tierMid.members")
            .unwrap()
            .schema_ref();
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            2,
            1,
            json!({"values":{"routing.tierMid.members":{"schema":tier_schema,"value":["approval-wait-model"]},"tools.overrides":{"schema":tool_schema,"value":{
                "devworks/desktop.request_control":true, "devworks/desktop.inspect":true
            }}}}),
        )?;
        let mut pin = tx.router().session_pin(ctx.session_id().unwrap())?.unwrap();
        let mut model = tx.router().route_model(&pin.model_id)?.unwrap();
        let previous = model.revision;
        model.context_tokens = Some(524_288);
        model.revision += 1;
        tx.router().put_route_model(&model, Some(previous))?;
        pin.intent = serde_json::to_string(&RouteIntent::Tier {
            tier: TierName::Mid,
        })
        .unwrap();
        pin.revision += 1;
        tx.router().put_session_pin(&pin, Some(1))?;
        let project = ctx.project_id().unwrap().clone();
        let decision = scope::assignment_decision_in(tx, &ctx, None)?
            .expect("the active assignment has a current native turn");
        let groups = vec![decision.context];
        let policy = Policy {
            guarded: true,
            ..Default::default()
        };
        let approval = scope::ApprovedRevision {
            run: id("guarded-campaign"),
            candidate: None,
            build: tx.running_image().unwrap(),
            scope: scope::FrozenScope { groups },
            route: scope::RouteBinding {
                model: pin.model_id,
                model_revision: model.revision,
                connection: pin.connection_id,
                connection_revision: 1,
                account_revision: 1,
            },
            baseline: Policy::baseline(),
            treatment: scope::Treatment::Policy(json!(policy)),
        };
        scope::append(tx, &project, &Policy::source(), 0, Some(&approval))?;
        Ok(())
    });
}

fn image_store(h: &Harness) -> Arc<SqliteStore> {
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.relax_durability_for_tests();
    config.running_image = Some("a".repeat(64).try_into().unwrap());
    Arc::new(SqliteStore::open(config).unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_native_read_stages_exact_approval_and_holds_its_dependent_action() {
    guarded_agent(Scenario::Approval).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_later_effect_stops_after_a_denied_sibling_with_the_same_prerequisite() {
    guarded_agent(Scenario::Denial).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_applied_receipt_settles_after_revocation_without_repeating_its_effect() {
    guarded_agent(Scenario::AppliedRecovery).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Approval,
    Denial,
    AppliedRecovery,
}

/// The scripted destination records a durable side effect in the same real gateway transaction
/// as its Applied receipt. Its transcript response is deliberately lost.
struct AppliedControl(devworks_core::protocol::records::DesktopRecord);
impl devworks_core::ports::CommandHandler for AppliedControl {
    fn decide(
        &self,
        ctx: &InvocationContext,
        _: &devworks_core::gateway::AdmittedCommand,
        tx: &mut dyn WriteTransaction,
    ) -> Result<devworks_core::ports::Decided, devworks_core::ports::HandlerFailure> {
        tx.history().append(NewEvent {
            id: devworks_core::protocol::EventId(id("committed-guarded-effect")),
            actor: ctx.principal().clone(),
            project_id: ctx.project_id().cloned(),
            root_id: ctx.root_id().cloned(),
            operation_id: None,
            aggregate_kind: "guarded_fixture_effect".into(),
            aggregate_id: "effect".into(),
            aggregate_revision: 1,
            kind: "FixtureEffectApplied".into(),
            payload: json!({}),
        })?;
        Ok(devworks_core::ports::Decided {
            decision: DomainDecision::Applied {
                result: devworks_core::protocol::results::OperationResult::DesktopRequestControl {
                    value: self.0.clone(),
                },
            },
            operation_id: None,
        })
    }
}

struct DenyControl(Arc<AtomicUsize>);
impl devworks_core::ports::AuthorityPort for DenyControl {
    fn authorize(
        &self,
        ctx: &InvocationContext,
        request: &devworks_core::ports::AuthorityRequest<'_>,
    ) -> Result<devworks_core::ports::Authorization, devworks_core::ports::AuthorityDenial> {
        if request.descriptor.name == "desktop.request_control" {
            self.0.fetch_add(1, Ordering::SeqCst);
            return Err(devworks_core::ports::AuthorityDenial::PermissionDenied);
        }
        devworks_core::ports::AuthorityPort::authorize(&Authority, ctx, request)
    }
}

async fn guarded_agent(scenario: Scenario) {
    let _permit = native_runtime_case();
    let h = Harness::new();
    drop(h.open()); // seed the shared migrated fixture before binding an image to this boot
    let store = image_store(&h);
    seed(&h);
    let fx = Fx::over(h, store);
    let wire = Arc::new(GuardWire {
        arguments: Mutex::new(None),
    });
    let denials = Arc::new(AtomicUsize::new(0));
    let (app, ctx, primary, args) = if scenario == Scenario::Denial {
        approval_wait::takeover_authority(&fx, wire.clone(), Arc::new(DenyControl(denials.clone())))
            .await
    } else {
        approval_wait::takeover_with(&fx, wire.clone()).await
    };
    let owner = ctx.clone();
    fx.tx(move |service, tx| {
        let (exec, epoch) = owner.activation().unwrap();
        service
            .begin_turn(
                tx,
                owner.session_id().unwrap(),
                owner.assignment_id().unwrap(),
                exec,
                epoch,
            )?
            .map_err(|e| StorageError::InvalidRecord(format!("turn: {e:?}")))
    });
    approved_agent(&fx, &ctx);
    *wire.arguments.lock().unwrap() = Some(args.clone());
    use devworks_core::ports::IdKind;
    use devworks_core::protocol::provider::{InferenceInput, ToolOutcome, TranscriptBody};
    use devworks_core::services::sessions::{
        transcript::{BatchOutcome, SessionBatch, SessionWriter},
        turn,
    };
    let session = ctx.session_id().unwrap().clone();
    let pin = read(&*fx.store, |r| r.router().session_pin(&session)).unwrap();
    let route = devworks_core::services::router::choice_of(&pin).unwrap();
    let engine = app.turn_engine();
    let (head, binding) =
        devworks_engine::agent_turns::publish_first_context(engine, &ctx, &primary, &route)
            .unwrap();
    let mut invocation =
        devworks_engine::agent_turns::plan_generation(engine, &ctx, &route, &binding, &head)
            .unwrap();
    let providers = app.providers().unwrap();
    // Offer the two currently selected broker tools together, independent of unrelated
    // catalog growth and window ordering.
    let InferenceInput::Generation { tools, .. } = &mut invocation.request.input else {
        panic!("generation");
    };
    *tools = providers
        .schemas()
        .selected_agent_tools(&ctx)
        .unwrap()
        .into_iter()
        .filter(|a| {
            matches!(
                a.wire_name.as_str(),
                "desktop_inspect_query" | "desktop_request_control_command"
            )
        })
        .collect();
    assert_eq!(tools.len(), 2);
    let produced = providers
        .produce_cancellable(invocation, None)
        .await
        .unwrap();
    assert_eq!(
        produced.result.outcome,
        Some(devworks_core::services::usage::accounting::AttemptEnd::ToolCallsReady),
        "accounting {:?}, faults {:?}",
        produced.accounting,
        produced.result.faults
    );
    let mut calls = read(&*fx.store, |r| r.sessions().entries(&session, 0, 500))
        .into_iter()
        .filter_map(
            |e| match serde_json::from_value::<TranscriptBody>(e.body).ok()? {
                TranscriptBody::ToolCallRecorded { tool_call } => Some(tool_call.call),
                _ => None,
            },
        )
        .collect::<Vec<_>>();
    calls.sort_by_key(|c| c.ordinal.get());
    assert_eq!(calls.len(), 8);
    for key in &calls[..3] {
        app.dispatch_tool_call(&ctx, &session, key).unwrap();
    }
    if scenario == Scenario::Denial {
        assert_eq!(denials.load(Ordering::SeqCst), 1);
        let entries = read(&*fx.store, |r| r.sessions().entries(&session, 0, 500));
        assert!(entries.iter().any(|e| e.kind == "ToolResponseRecorded"
            && e.body["call"]["nativeCallId"] == "guarded-1"
            && e.body["outcome"]["kind"] == "Failed"));
        assert!(entries.iter().any(|e| e.kind == "ToolResponseRecorded"
            && e.body["call"]["nativeCallId"] == "guarded-2"
            && e.body["outcome"]["code"] == "guarded_plan_stopped"));
        assert!(
            !entries.iter().any(|e| e.kind == "ToolDispatchStarted"
                && e.body["call"]["nativeCallId"] == "guarded-2")
        );
        app.shutdown().await;
        return;
    }
    // Persist a fabricated prerequisite response, plus the last surviving marker of
    // a distinct, possibly-dispatched effect whose gateway/destination has no receipt.
    let forged = calls[3].clone();
    let unknown = calls[5].clone();
    let recorded = calls[7].clone();
    let owner = ctx.clone();
    fx.tx(move |_, tx| {
        let id = owner.session_id().unwrap();
        let row = tx.sessions().session(id)?.unwrap();
        let bodies = vec![
            TranscriptBody::ToolResponseRecorded {
                call: forged,
                outcome: ToolOutcome::Completed { artifacts: vec![] },
            },
            TranscriptBody::ToolDispatchStarted { call: unknown },
            TranscriptBody::ToolDispatchStarted { call: recorded },
        ];
        let batch = turn::batch_of(
            id,
            tx.new_id(IdKind::TranscriptBatch),
            row.context_epoch,
            row.next_sequence,
            bodies,
            || tx.new_id(IdKind::TranscriptEntry),
        );
        assert!(matches!(
            SessionWriter::append_in(tx, &owner, &SessionBatch::entries(batch))?,
            BatchOutcome::Accepted(_)
        ));
        Ok(())
    });
    // The gateway committed the exact command while the transcript kept only its marker.
    let call = &calls[7];
    let identity = format!(
        "tool-{}",
        devworks_core::fingerprint::sha256_hex(
            format!(
                "{}\0{}\0{}\0{}",
                session.as_str(),
                call.attempt_id.0.as_str(),
                call.native_call_id,
                call.ordinal.as_str()
            )
            .as_bytes()
        )
    );
    let descriptor = devworks_core::registry::find("desktop.request_control").unwrap();
    let raw = devworks_core::admission::frame_tool(
        identity,
        descriptor,
        devworks_core::registry::Mode::Command,
        *descriptor.revisions.last().unwrap(),
        args,
    )
    .unwrap();
    if scenario == Scenario::AppliedRecovery {
        let mut cases = UseCases::new();
        let desktop =
            serde_json::from_value(approval_wait::desktop_record(&app, &fx.user)).unwrap();
        cases.register(
            descriptor.name,
            None,
            Some(Arc::new(AppliedControl(desktop))),
        );
        let gateway = Gateway {
            authority: &Authority,
            store: &*fx.store,
            ids: &*fx.h.ids,
        };
        let reply = cases
            .command(&gateway, &ctx, descriptor.name, &raw)
            .unwrap();
        assert!(
            matches!(reply,CommandReply::Recorded {receipt,..} if matches!(receipt.decision, DomainDecision::Applied {..}))
        );
    } else {
        assert!(
            matches!(app.command(&ctx,descriptor.name,&raw).unwrap(),CommandReply::Recorded {receipt,..} if matches!(&receipt.decision,DomainDecision::Refused{fault} if fault.code == DomainErrorCode::ApprovalRequired))
        );
    }
    app.dispatch_tool_call(&ctx, &session, &calls[4]).unwrap();
    app.cancel_tool_call_before_dispatch(&ctx, &session, &calls[6])
        .unwrap();
    assert!(app.dispatch_tool_call(&ctx, &session, &calls[6]).is_err());
    let evidence = |i: usize| {
        let key = devworks_core::fingerprint::sha256_hex(
            json!(["guardedToolReceipt", session, calls[i]])
                .to_string()
                .as_bytes(),
        );
        read(&*fx.store, |s| {
            s.history()
                .event(&devworks_core::protocol::EventId(id(&key)))
        })
        .unwrap()
    };
    let first = evidence(0);
    let effect = evidence(1);
    assert_eq!(effect.payload["prerequisiteReceipt"], json!(first.id));
    assert_eq!(effect.payload["decision"], first.payload["decision"]);
    assert_eq!(effect.payload["avoidedModelDecision"], true);
    let missing = app
        .dispatch_tool_call(&ctx, &session, &calls[5])
        .unwrap_err();
    assert!(
        format!("{missing}").contains("Human reconciliation"),
        "{missing}"
    );
    let project = ctx.project_id().unwrap().clone();
    fx.tx(move |_, tx| {
        scope::append(
            tx,
            &project,
            &devworks_core::services::evals::policy::Policy::source(),
            1,
            None,
        )
    });
    app.dispatch_tool_call(&ctx, &session, &calls[7]).unwrap();
    assert!(app.dispatch_tool_call(&ctx, &session, &calls[7]).is_err());
    // Lose the running host after the dispatch marker and before a gateway receipt.
    drop(app);
    let (h, store) = fx.into_parts();
    drop(store);
    h.wait_released();
    let store = image_store(&h);
    let fx = Fx::over(h, store);
    let app = approval_wait::runtime_with(&fx, Arc::new(Authority), wire, |_| {}).await;
    for _ in 0..2 {
        let err = app
            .dispatch_tool_call(&ctx, &session, &calls[5])
            .unwrap_err();
        assert!(format!("{err}").contains("Human reconciliation"), "{err}");
    }
    let holds = read(&*fx.store, |r| {
        devworks_core::services::runs::active_blockers(
            r.runs(),
            &BlockerFilter::Assignment(ctx.assignment_id().unwrap().clone()),
        )
    });
    assert_eq!(
        holds
            .iter()
            .filter(|h| h.cause == HoldCause::Reconciliation)
            .count(),
        1
    );
    let entries = read(&*fx.store, |s| {
        s.sessions().entries(ctx.session_id().unwrap(), 0, 500)
    });
    let result = |id: &str| {
        entries
            .iter()
            .find(|r| r.kind == "ToolResponseRecorded" && r.body["call"]["nativeCallId"] == id)
            .unwrap_or_else(|| panic!("missing native tool response for {id}"))
    };
    assert_eq!(result("guarded-0").body["outcome"]["kind"], "Completed");
    if scenario == Scenario::AppliedRecovery {
        assert_eq!(result("guarded-7").body["outcome"]["kind"], "Completed");
        assert!(
            read(&*fx.store, |r| r.history().event(
                &devworks_core::protocol::EventId(id("committed-guarded-effect"))
            ))
            .is_some()
        );
    } else {
        assert_eq!(
            result("guarded-7").body["outcome"]["code"],
            "domain_ApprovalRequired"
        );
    }
    assert_eq!(
        entries
            .iter()
            .filter(|r| r.kind == "ToolDispatchStarted"
                && r.body["call"]["nativeCallId"] == "guarded-7")
            .count(),
        1
    );
    assert_eq!(
        entries
            .iter()
            .filter(|r| r.kind == "ToolResponseRecorded"
                && r.body["call"]["nativeCallId"] == "guarded-7")
            .count(),
        1
    );
    let (approval, _) = approval_wait::answered(&fx, &ctx, "guarded-1");
    assert!(read(&*fx.store, |s| s.decisions().approval(&approval)).is_some());
    assert_eq!(
        result("guarded-2").body["outcome"]["code"],
        "guarded_plan_stopped"
    );
    assert!(
        !entries
            .iter()
            .any(|r| r.kind == "ToolDispatchStarted"
                && r.body["call"]["nativeCallId"] == "guarded-2")
    );
    assert_eq!(
        result("guarded-4").body["outcome"]["code"],
        "guarded_prerequisite_unverified"
    );
    assert_eq!(
        result("guarded-6").body["outcome"]["kind"],
        "CancelledBeforeDispatch"
    );
    assert_eq!(
        entries
            .iter()
            .filter(|r| r.kind == "ToolDispatchStarted"
                && r.body["call"]["nativeCallId"] == "guarded-5")
            .count(),
        1
    );
    assert!(
        !entries
            .iter()
            .any(|r| r.kind == "ToolResponseRecorded"
                && r.body["call"]["nativeCallId"] == "guarded-5")
    );
    app.shutdown().await;
}

struct DreamInstructions {
    received: Arc<Mutex<Vec<bool>>>,
}

impl StreamingHttp for DreamInstructions {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let req: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        if req["tools"].as_array().is_some_and(|t| {
            t.iter()
                .any(|a| a["function"]["name"] == "dream_work_trail")
        }) {
            let guarded = req["messages"].as_array().unwrap().iter().any(|m| {
                m["role"] == "system" && m["content"].to_string().contains("DEVWORKS_GUARDED_V1")
            });
            self.received.lock().unwrap().push(guarded);
        }
        dreaming::DreamWire(Arc::new(AtomicUsize::new(0))).open(request, limits, cancel)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn guarded_dreaming_prompt_reaches_the_approved_low_model_and_skips_explicit_overrides() {
    let _permit = native_runtime_case();
    let h = Harness::new();
    drop(h.open());
    let store = image_store(&h);
    seed(&h);
    let fx = Fx::over(h, store);
    seed_local_route(&fx);
    let received = Arc::new(Mutex::new(Vec::new()));
    let wire = Arc::new(DreamInstructions {
        received: received.clone(),
    });
    fx.tx(|_, tx| {
        let schema = devworks_core::settings::catalog::descriptor("routing.tierLow.members")
            .unwrap()
            .schema_ref();
        tx.configuration().append_revision(
            &ConfigScope::Workspace,
            "settings",
            1,
            1,
            json!({"values":{"routing.tierLow.members":{"schema":schema,"value":["watch-model"]}}}),
        )?;
        Ok(())
    });
    let app = boot(dreaming::dream_ports(&fx, wire)).await.unwrap();
    for (label, model_override) in [("project-a", false), ("project-b", true)] {
        let project = ProjectId(id(label));
        let location = KnowledgeScope::Project(project.clone());
        fx.tx(move |_, tx| {
            use devworks_core::services::evals::policy::Policy;
            let decision = scope::DecisionContext {
                project: project.clone(),
                model: id("watch-model"),
                family: id("dreaming"),
                phase: id("dreaming"),
                role: id("dreaming"),
            };
            let approval = scope::ApprovedRevision {
                run: id("dreaming-campaign"),
                candidate: None,
                build: tx.running_image().unwrap(),
                baseline: Policy::baseline(),
                scope: scope::FrozenScope {
                    groups: vec![decision],
                },
                route: scope::RouteBinding {
                    model: id("watch-model"),
                    model_revision: 1,
                    connection: id("watch-connection"),
                    connection_revision: 1,
                    account_revision: 1,
                },
                treatment: scope::Treatment::Policy(json!(Policy {
                    guarded: true,
                    ..Default::default()
                })),
            };
            scope::append(tx, &project, &Policy::source(), 0, Some(&approval))?;
            tx.dreaming()?.set_dream_policy(
                &KnowledgeScope::Project(project.clone()),
                1,
                &DreamPolicy {
                    model_id: model_override.then(|| id("watch-model")),
                    ..Default::default()
                },
            )?;
            tx.history().append(NewEvent {
                id: devworks_core::protocol::EventId(id(&format!("guard-dream-{label}"))),
                actor: ActorId(id("user-a")),
                project_id: Some(project),
                root_id: None,
                operation_id: None,
                aggregate_kind: "feature".into(),
                aggregate_id: if model_override { "root-b" } else { "root-f" }.into(),
                aggregate_revision: 1,
                kind: "PlanReviewSettled".into(),
                payload: json!({"fixture":"review evidence"}),
            })?;
            Ok(())
        });
        assert!(
            serde_json::to_value(dreaming::run(&app, &fx, label, 2))
                .unwrap()
                .to_string()
                .contains("Accepted")
        );
        let finished = dreaming::settled(&fx, &location, 1).await;
        assert_eq!(
            finished.phase,
            DreamPhase::Completed,
            "{}",
            finished.report.as_ref().unwrap_or(&Value::Null)
        );
        // Completion clears the recovery checkpoint. The physical send witness survives.
        let attempt = id(finished.report.as_ref().unwrap()["attemptId"]
            .as_str()
            .unwrap());
        let sent = read(&*fx.store, |r| {
            r.evals().eval_evidence(
                location.project().unwrap(),
                &attempt,
                devworks_core::services::evals::policy::SENT,
            )
        });
        assert_eq!(sent.is_some(), !model_override);
    }
    assert_eq!(*received.lock().unwrap(), [true, false]);
    app.shutdown().await;
}
