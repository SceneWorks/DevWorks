//! Scripted provider bytes travel through the native agent, broker, approval and SQLite.
use super::*;
use devworks_adapters::storage::sqlite::{
    DATABASE_FILE, SqliteConfig, SqliteStore, seed_migrated_store,
};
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
/// Configure the agent's tools and tier route, then approve `policy` for its native turn.
fn approved_agent(
    fx: &Fx,
    ctx: &InvocationContext,
    policy: Option<devworks_core::services::evals::policy::Policy>,
) {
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
        let intent = RouteIntent::Tier {
            tier: TierName::Mid,
        };
        pin.intent = serde_json::to_string(&intent).unwrap();
        pin.revision += 1;
        let pin = tx.router().put_session_pin(&pin, Some(1))?;
        // As the router does, record the tier setting the changed pin selects.
        let session = tx.sessions().session(ctx.session_id().unwrap())?.unwrap();
        devworks_core::services::evals::production::record_pin(tx, &session, &pin, &intent)?;
        let Some(policy) = policy else {
            return Ok(());
        };
        let project = ctx.project_id().unwrap().clone();
        let decision = scope::assignment_decision_in(tx, &ctx, None)?
            .expect("the active assignment has a current native turn");
        let groups = vec![decision.context];
        let approval = scope::ApprovedRevision {
            run: id("guarded-campaign"),
            // As an approved optimization decision does, name the candidate it adopts.
            candidate: Some(devworks_core::services::evals::trial::SubjectRevision {
                revision: Revision::new(1).unwrap(),
                content: devworks_core::fingerprint::sha256_hex(b"guarded policy")
                    .try_into()
                    .unwrap(),
            }),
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

fn image_store(h: &Harness, store_id: &str) -> Arc<SqliteStore> {
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.relax_durability_for_tests();
    config.running_image = Some("a".repeat(64).try_into().unwrap());
    if !h.root.join(DATABASE_FILE).exists() {
        // The in-process dispatch owner keys on store identity. Separate fixtures
        // can generate the same session and call IDs while running in parallel.
        seed_migrated_store(&h.root, store_id, h.now(), &config.app_build);
    }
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

#[tokio::test(flavor = "multi_thread")]
async fn guarded_applied_receipt_settles_after_restart_with_skill_drift() {
    guarded_agent(Scenario::AppliedRecoveryAfterSkillDrift).await;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Approval,
    Denial,
    AppliedRecovery,
    AppliedRecoveryAfterSkillDrift,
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
    let store_id = match scenario {
        Scenario::Approval => "guarded-approval-store",
        Scenario::Denial => "guarded-denial-store",
        Scenario::AppliedRecovery => "guarded-applied-recovery-store",
        Scenario::AppliedRecoveryAfterSkillDrift => "guarded-skill-drift-store",
    };
    let store = image_store(&h, store_id);
    seed(&h);
    let fx = Fx::over(h, store);
    let wire = Arc::new(GuardWire {
        arguments: Mutex::new(None),
    });
    let denials = Arc::new(AtomicUsize::new(0));
    // Compose the host's skill instructions, as boot does, so the turn has skill eligibility.
    let turn_skills = fx.h.root.join("turn-skills");
    std::fs::create_dir_all(&turn_skills).unwrap();
    let skills = |composed: &mut Composition| {
        composed.config.instructions = Some(devworks_engine::runtime::InstructionComposition {
            source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
            files: Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(
                &turn_skills,
            )),
            roots: devworks_core::services::instructions::SkillRoots {
                shared: None,
                harness: turn_skills.clone(),
            },
            suites: None,
        });
    };
    let (app, ctx, primary, args) = if scenario == Scenario::Denial {
        approval_wait::takeover_composed(
            &fx,
            wire.clone(),
            Arc::new(DenyControl(denials.clone())),
            skills,
        )
        .await
    } else {
        approval_wait::takeover_with_composed(&fx, wire.clone(), skills).await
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
    let after_drift = scenario == Scenario::AppliedRecoveryAfterSkillDrift;
    let references = scenario == Scenario::AppliedRecovery || after_drift;
    let mut policy = devworks_core::services::evals::policy::Policy {
        guarded: true,
        ..Default::default()
    };
    policy.context.retrievable_references = references;
    approved_agent(&fx, &ctx, Some(policy));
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
    let sent = read(&*fx.store, |r| {
        r.evals().eval_evidence(
            ctx.project_id().unwrap(),
            &calls[0].attempt_id.0,
            devworks_core::services::evals::policy::SENT,
        )
    })
    .expect("the applied policy reached the provider");
    assert_eq!(sent["policy"]["guarded"], true);
    assert_eq!(
        sent["policy"]["context"]["retrievableReferences"],
        references
    );
    // The guarded instructions are authorized by the policy, not attributed to the role.
    let epoch = read(&*fx.store, |r| r.sessions().session(&session))
        .unwrap()
        .context_epoch;
    let recorded = read(&*fx.store, |r| {
        r.sessions().context_sources(&session, epoch, 0, 100)
    });
    let kinds: Vec<_> = recorded.iter().map(|s| s.kind.as_str()).collect();
    assert!(
        kinds.contains(&"eval.role") && !kinds.contains(&"eval.unresolved"),
        "guarded turn sources: {kinds:?}"
    );
    let policy = recorded
        .iter()
        .find(|s| s.kind == "eval.policy")
        .expect("the applied guarded policy is attributed");
    assert_eq!(
        policy.source_id,
        devworks_core::services::evals::policy::Policy::source()
    );
    assert_eq!(Some(policy.source_revision), sent["revision"].as_i64());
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
    let revision = *descriptor.revisions.last().unwrap();
    let raw = devworks_core::admission::frame_tool(
        identity,
        descriptor,
        devworks_core::registry::Mode::Command,
        revision,
        args.clone(),
    )
    .unwrap();
    if references {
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
    if !after_drift {
        app.dispatch_tool_call(&ctx, &session, &calls[4]).unwrap();
    }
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
    if !after_drift {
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
    }
    // Lose the running host while one effect has no receipt and, in the drift case,
    // the other effect has committed without a transcript response.
    drop(app);
    let (h, store) = fx.into_parts();
    drop(store);
    h.wait_released();
    let store = image_store(&h, store_id);
    let fx = Fx::over(h, store);
    let resumed_dispatches = Arc::new(AtomicUsize::new(0));
    let skill_root = fx.h.root.join("drift-skills");
    if after_drift {
        let folder = skill_root.join("inspect");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("SKILL.md"),
            "---\nname: inspect\ndescription: Inspect a task\n---\nReview the current task.",
        )
        .unwrap();
    }
    let app = approval_wait::runtime_with(
        &fx,
        Arc::new(DenyControl(resumed_dispatches.clone())),
        wire,
        |composed| {
            if after_drift {
                composed.config.desktop = Some(devworks_engine::runtime::DesktopComposition {
                    platform: Arc::new(approval_wait::ScriptedDesktop),
                });
                composed.config.instructions =
                    Some(devworks_engine::runtime::InstructionComposition {
                        source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
                        files: Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(
                            &skill_root,
                        )),
                        roots: devworks_core::services::instructions::SkillRoots {
                            shared: None,
                            harness: skill_root,
                        },
                        suites: None,
                    });
            }
        },
    )
    .await;
    if after_drift {
        approve_installed_skill(&fx, &app);
        let fresh = app
            .dispatch_tool_call(&ctx, &session, &calls[4])
            .unwrap_err();
        assert!(
            matches!(
                &fresh,
                StorageError::StorageUnavailable {
                    cause: Unavailable::UnsupportedRuntime,
                    ..
                }
            ) && fresh
                .to_string()
                .contains("skills changed before provider dispatch"),
            "{fresh}"
        );
        app.dispatch_tool_call(&ctx, &session, &calls[7]).unwrap();
        assert!(app.dispatch_tool_call(&ctx, &session, &calls[7]).is_err());
    }
    for _ in 0..2 {
        let err = app
            .dispatch_tool_call(&ctx, &session, &calls[5])
            .unwrap_err();
        assert!(format!("{err}").contains("Human reconciliation"), "{err}");
    }
    assert_eq!(resumed_dispatches.load(Ordering::SeqCst), 0);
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
    if references {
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
    let approval = read(&*fx.store, |s| s.decisions().approval(&approval)).unwrap();
    let reviewed = devworks_core::services::approvals::requests::decode(
        descriptor.name,
        revision.0,
        &args,
        true,
    )
    .unwrap();
    assert_eq!(approval.state, "Pending");
    assert_eq!(approval.operation_kind, descriptor.name);
    assert_eq!(approval.content_digest, reviewed.fingerprint.as_str());
    assert_eq!(approval.author, *ctx.principal());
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
    if after_drift {
        assert!(!entries.iter().any(|entry| matches!(
            entry.kind.as_str(),
            "ToolDispatchStarted" | "ToolResponseRecorded"
        ) && entry.body["call"]["nativeCallId"]
            == "guarded-4"));
    } else {
        assert_eq!(
            result("guarded-4").body["outcome"]["code"],
            "guarded_prerequisite_unverified"
        );
    }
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

/// The first request makes one ordinary inspect call; every later request finishes, and the
/// third stops the agent's run. Keeps each request's system instructions.
struct ContinuationWire {
    system: Mutex<Vec<String>>,
    stop: tokio::sync::watch::Sender<bool>,
}
impl StreamingHttp for ContinuationWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let req: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let mut seen = self.system.lock().unwrap();
        seen.push(
            req["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "system")
                .map(|m| m["content"].to_string())
                .collect(),
        );
        if seen.len() == 3 {
            self.stop.send_replace(true);
        }
        let (delta, finish) = if seen.len() == 1 {
            let call = json!({"index":0,"id":"inspect-0","type":"function",
                "function":{"name":"desktop_inspect_query","arguments":"{}"}});
            (json!({"tool_calls":[call]}), "tool_calls")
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

#[tokio::test(flavor = "multi_thread")]
async fn guarded_continuation_attributes_the_configured_role_policy_and_tool_sources() {
    guarded_continuation(false, Applied::Guarded).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_lesson_is_not_attributed_to_its_original_rule() {
    guarded_continuation(true, Applied::Guarded).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_applied_context_policy_is_attributed_without_guarded_actions() {
    guarded_continuation(false, Applied::Context).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_turn_without_an_applied_policy_records_no_policy_source() {
    guarded_continuation(false, Applied::None).await;
}

/// The execution policy approved for the continuation's native turn.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Applied {
    Guarded,
    /// Retrievable references only: the delivered context changes, the actions do not.
    Context,
    None,
}

async fn guarded_continuation(replaced: bool, applied: Applied) {
    use devworks_core::services::evals::{adoption, policy::Policy, production_scope};
    let _permit = native_runtime_case();
    let h = Harness::new();
    let store = image_store(
        &h,
        match (replaced, applied) {
            (true, _) => "guarded-replaced-lesson-store",
            (false, Applied::Guarded) => "guarded-continuation-store",
            (false, Applied::Context) => "context-policy-continuation-store",
            (false, Applied::None) => "unapplied-policy-continuation-store",
        },
    );
    seed(&h);
    let fx = Fx::over(h, store);
    let (stop_tx, stop) = tokio::sync::watch::channel(false);
    let wire = Arc::new(ContinuationWire {
        system: Mutex::new(Vec::new()),
        stop: stop_tx,
    });
    let skill_root = fx.h.root.join("continuation-skills");
    let folder = skill_root.join("inspect");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("SKILL.md"),
        "---\nname: inspect\ndescription: Inspect a task\n---\nReview the current task.",
    )
    .unwrap();
    let root = skill_root.clone();
    let (app, ctx, primary, _) =
        approval_wait::takeover_with_composed(&fx, wire.clone(), move |composed| {
            composed.config.instructions = Some(devworks_engine::runtime::InstructionComposition {
                source: Arc::new(devworks_adapters::index::NativeSourceTree::new()),
                files: Arc::new(devworks_adapters::fs::skills::NativeSkillFiles::new(&root)),
                roots: devworks_core::services::instructions::SkillRoots {
                    shared: None,
                    harness: root,
                },
                suites: None,
            });
        })
        .await;
    approve_installed_skill(&fx, &app);
    let lesson = super::lesson_delivery::record_lesson(
        &fx,
        &app,
        ctx.project_id().unwrap().0.as_str(),
        "Inspect before acting.",
        super::lesson_delivery::applying(&[], None),
    );
    // Freeze the approved scope against a current native turn, then leave the turn to the
    // executor.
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
    let policy = Policy {
        guarded: applied == Applied::Guarded,
        context: devworks_core::providers::context_policy::ContextPolicy {
            retrievable_references: applied == Applied::Context,
            ..Default::default()
        },
    };
    approved_agent(&fx, &ctx, (applied != Applied::None).then_some(policy));
    if replaced {
        // An approved scoped replacement keeps the lesson's claim and revision.
        let owner = ctx.clone();
        let claim = lesson.clone();
        fx.tx(move |_, tx| {
            let row = tx.knowledge().knowledge_claim(&claim)?.unwrap();
            let history = tx
                .knowledge()
                .knowledge_history_at(&claim, row.revision)?
                .unwrap();
            let revision = adoption::revision(
                row.revision,
                &adoption::knowledge::rule_content(&history.snapshot),
            )?;
            let d = scope::assignment_decision_in(tx, &owner, None)?.unwrap();
            let model = tx.router().route_model(&d.context.model)?.unwrap();
            let conn = tx.router().connection(&d.connection)?.unwrap();
            let approved = scope::ApprovedRevision {
                candidate: Some(revision.clone()),
                run: id("lesson-replacement"),
                scope: scope::FrozenScope {
                    groups: vec![d.context.clone()],
                },
                build: tx.running_image().unwrap(),
                baseline: adoption::knowledge::delivery_binding(&claim, &revision)?,
                route: scope::RouteBinding {
                    model: model.id,
                    model_revision: model.revision,
                    connection: conn.id,
                    connection_revision: conn.revision,
                    account_revision: conn.account_revision,
                },
                treatment: scope::Treatment::Text("Replaced rule.".into()),
            };
            scope::append(tx, &d.context.project, &claim, 0, Some(&approved))
        });
    }
    let session = ctx.session_id().unwrap().clone();
    let open = session.clone();
    fx.tx(move |_, tx| {
        let turn = tx.runs().session_turn(&open)?.unwrap();
        tx.runs().delete_turn(&open, &turn.turn_id)
    });
    // The session's desktop watcher keeps waking the agent after the continuation; the
    // third request stops the run once both boundaries are recorded.
    tokio::time::timeout(
        Duration::from_secs(180),
        NativeAgentTurnExecutor::new(&app).run(ctx.clone(), primary.clone(), stop),
    )
    .await
    .expect("the turn was not held");
    let seen = wire.system.lock().unwrap().clone();
    assert!(seen.len() >= 2, "{seen:?}");
    for system in &seen {
        assert_eq!(
            system.contains("DEVWORKS_GUARDED_V1"),
            applied == Applied::Guarded,
            "{system}"
        );
        assert_eq!(system.contains("Replaced rule."), replaced, "{system}");
    }
    let entries = read(&*fx.store, |r| r.sessions().entries(&session, 0, 500));
    assert!(entries.iter().any(|e| e.kind == "ToolResponseRecorded"
        && e.body["call"]["nativeCallId"] == "inspect-0"
        && e.body["outcome"]["kind"] == "Completed"));
    // Each provider boundary, including the continuation carrying the tool result, binds the
    // configured role, the delivered skill and lesson, and the selected tools.
    let epoch = read(&*fx.store, |r| r.sessions().session(&session))
        .unwrap()
        .context_epoch;
    let recorded = read(&*fx.store, |r| {
        r.sessions().context_sources(&session, epoch, 0, 200)
    });
    let mut boundaries = std::collections::BTreeMap::<i64, Vec<_>>::new();
    for source in &recorded {
        boundaries.entry(source.sequence).or_default().push(source);
    }
    assert!(boundaries.len() >= 2, "{recorded:?}");
    if replaced {
        // The original rule's content was not delivered, so nothing may claim it was.
        for sources in boundaries.values() {
            let kinds: Vec<_> = sources.iter().map(|s| s.kind.as_str()).collect();
            assert_eq!(kinds, ["eval.unresolved"]);
        }
    } else {
        assert_attributed(&recorded, &boundaries, &lesson, applied, &policy);
    }
    // The send boundary records the approved policy for every attempt.
    let attempts = read(&*fx.store, |r| {
        r.usage().task_attempts(None, &session, None, 50)
    });
    assert!(attempts.len() >= 2);
    for attempt in &attempts {
        let sent = read(&*fx.store, |r| {
            r.evals().eval_evidence(
                ctx.project_id().unwrap(),
                &attempt.attempt_id,
                production_scope::SENT,
            )
        })
        .expect("production delivery evidence");
        let ids: Vec<_> = sent["sources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].clone())
            .collect();
        // An unapplied policy is sent as its baseline, without an approved run.
        let policy = sent["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == json!(Policy::source()))
            .expect("the send boundary binds the execution policy");
        assert_eq!(
            policy["run"].is_null(),
            applied == Applied::None,
            "{policy}"
        );
        if let Some(role) = recorded.iter().find(|s| s.kind == "eval.role") {
            assert!(ids.contains(&json!(role.source_id)), "{ids:?}");
        }
    }
    Arc::try_unwrap(app)
        .ok()
        .expect("runtime has one owner")
        .shutdown()
        .await;
}

/// Each boundary binds the configured role, the delivered skill and lesson, and the tools.
fn assert_attributed(
    recorded: &[devworks_core::ports::storage::StoredContextSource],
    boundaries: &std::collections::BTreeMap<
        i64,
        Vec<&devworks_core::ports::storage::StoredContextSource>,
    >,
    lesson: &Id,
    applied: Applied,
    policy: &devworks_core::services::evals::policy::Policy,
) {
    use devworks_core::services::evals::policy::Policy;
    let digest = devworks_core::fingerprint::canonical_digest(&json!(policy)).unwrap();
    let role = recorded
        .iter()
        .find(|s| s.kind == "eval.role")
        .map(|s| s.source_id.clone())
        .expect("configured role");
    for sources in boundaries.values() {
        let kinds: Vec<_> = sources.iter().map(|s| s.kind.as_str()).collect();
        assert!(!kinds.contains(&"eval.unresolved"), "{kinds:?}");
        assert!(
            sources
                .iter()
                .any(|s| s.kind == "eval.role" && s.source_id == role)
        );
        for kind in ["eval.skill", "eval.tools", "eval.app"] {
            assert!(kinds.contains(&kind), "{kind}: {kinds:?}");
        }
        // Any applied policy is attributed with its approved generation and content digest.
        let policies: Vec<_> = sources.iter().filter(|s| s.kind == "eval.policy").collect();
        if applied == Applied::None {
            assert!(policies.is_empty(), "{kinds:?}");
            assert!(
                !kinds
                    .iter()
                    .any(|k| k.starts_with("eval.digest.eval.policy.")),
                "{kinds:?}"
            );
        } else {
            let [policy] = policies.as_slice() else {
                panic!("one applied policy: {kinds:?}");
            };
            assert_eq!(policy.source_id, Policy::source());
            assert_eq!(policy.source_revision, 1);
            let stamped = format!("eval.digest.eval.policy.{digest}");
            assert!(
                sources.iter().any(|s| s.kind == stamped
                    && s.source_id == Policy::source()
                    && s.source_revision == 1),
                "{kinds:?}"
            );
        }
        assert!(
            sources
                .iter()
                .any(|s| s.kind == "eval.rule" && s.source_id == *lesson),
            "{kinds:?}"
        );
    }
}

const DREAM_REVIEW: &str = "guard-dream-review";
const DREAM_TRAIL: &str = "dream_work_trail";

struct DreamTrailWire {
    guarded: bool,
    references: bool,
    hash: String,
    round: AtomicUsize,
}

impl StreamingHttp for DreamTrailWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let req: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let messages = req["messages"].as_array().unwrap();
        assert_eq!(req["model"], "fixture-model");
        assert_eq!(req["tools"].as_array().unwrap().len(), 15);
        assert_eq!(
            messages.iter().any(|m| m["role"] == "system"
                && m["content"].to_string().contains("DEVWORKS_GUARDED_V1")),
            self.guarded
        );
        let summary = json!({"kind":"review","id":DREAM_REVIEW,"detail":"summary"});
        let full = json!({"kind":"review","id":DREAM_REVIEW,"detail":"full",
            "expected_hash":self.hash});
        let mut mismatch = full.clone();
        mismatch["expected_hash"] = json!("0".repeat(64));
        let call = |index: usize, id: &str, name: &str, args: &Value| {
            json!({"index":index,"id":id,"type":"function",
                "function":{"name":name,"arguments":args.to_string()}})
        };
        let result = |id: &str| {
            let message = messages
                .iter()
                .find(|m| m["role"] == "tool" && m["tool_call_id"] == id)
                .unwrap_or_else(|| panic!("missing Dreaming response for {id}"));
            let frame: Value = serde_json::from_str(message["content"].as_str().unwrap()).unwrap();
            if frame["is_error"] == true {
                let error: Value =
                    serde_json::from_str(frame["content"].as_str().unwrap()).unwrap();
                assert!(error["result"]["error"].is_string(), "{error}");
                error
            } else {
                frame
            }
        };
        let round = self.round.fetch_add(1, Ordering::SeqCst);
        let (delta, finish) = match round {
            0 if self.guarded => {
                let plan = json!({"steps":[{"tool":DREAM_TRAIL},
                    {"tool":DREAM_TRAIL,"when":{"kind":"trailMatch","after":0}},
                    {"tool":DREAM_TRAIL,"when":{"kind":"trailMatch","after":0}}]});
                (
                    json!({"content":format!("DEVWORKS_GUARDED_V1 {plan}"),"tool_calls":[
                        call(0, "summary", DREAM_TRAIL, &summary),
                        call(1, "full", DREAM_TRAIL, &full),
                        call(2, "mismatch", DREAM_TRAIL, &mismatch)
                    ]}),
                    "tool_calls",
                )
            }
            0 => (
                json!({"tool_calls":[call(0, "summary", DREAM_TRAIL, &summary)]}),
                "tool_calls",
            ),
            1 if !self.guarded => {
                assert_eq!(
                    result("summary")["result"]["items"][0]["read"]["arguments"],
                    full
                );
                (
                    json!({"tool_calls":[call(0, "full", DREAM_TRAIL, &full),
                    call(1, "mismatch", DREAM_TRAIL, &mismatch)]}),
                    "tool_calls",
                )
            }
            round if round == if self.guarded { 1 } else { 2 } => {
                let full = result("full");
                let args = if self.references {
                    assert!(full["previouslyDelivered"].is_string(), "{full}");
                    assert_eq!(full["readExact"]["tool"], "dream_read_prior");
                    full["readExact"]["arguments"].clone()
                } else {
                    assert!(
                        full["result"]["items"][0]["content"]["review"].is_string(),
                        "{full}"
                    );
                    json!({"action_index":full["action_index"],"expected_hash":full["expected_hash"]})
                };
                let error = if self.guarded {
                    "GuardedConditionUnmet"
                } else {
                    "WorkEvidenceChanged"
                };
                assert_eq!(result("mismatch")["result"]["error"], error);
                (
                    json!({"tool_calls":[call(0, "refetch", "dream_read_prior", &args)]}),
                    "tool_calls",
                )
            }
            round if round == if self.guarded { 2 } else { 3 } => {
                let recovered = result("refetch");
                assert_eq!(recovered["result"]["historyOnly"], true);
                let exact: Value =
                    serde_json::from_str(recovered["result"]["content"].as_str().unwrap()).unwrap();
                assert_eq!(exact["items"][0]["content_hash"], self.hash);
                assert_eq!(exact["proofs"][0]["id"], DREAM_REVIEW);
                (
                    json!({"content":"The project review was inspected. No changes warranted."}),
                    "stop",
                )
            }
            _ => panic!("unexpected Dreaming round {round}"),
        };
        let reply = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}],
            "usage":{"prompt_tokens":20,"completion_tokens":4}});
        Ok(Box::new(approval_wait::Body(Some(
            format!("data: {reply}\n\ndata: [DONE]\n\n").into_bytes(),
        ))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_dreaming_sweeps_preserve_exact_reads_with_independent_context_and_guards() {
    let _permit = native_runtime_case();
    // Native Dreaming has no separate planning intervention. These cases exercise
    // the independent context and guarded controls used by the policy comparison.
    for (guarded, references, explicit_model) in [
        (false, false, false),
        (false, true, false),
        (true, true, false),
        (true, false, false),
        (true, true, true),
    ] {
        verify_dream_trail(guarded, references, explicit_model).await;
    }
}

async fn verify_dream_trail(guarded: bool, references: bool, explicit_model: bool) {
    use devworks_core::services::evals::policy::{Policy, SENT};

    let h = Harness::new();
    let store = image_store(&h, "guarded-dreaming-store");
    seed(&h);
    let fx = Fx::over(h, store);
    seed_local_route(&fx);
    let review = json!({"review":"Scoped review evidence. ".repeat(125)});
    let encoded = devworks_core::jcs::canonicalize(&review).unwrap();
    let wire = Arc::new(DreamTrailWire {
        guarded: guarded && !explicit_model,
        references: references && !explicit_model,
        hash: devworks_core::fingerprint::sha256_hex(encoded.as_bytes()),
        round: AtomicUsize::new(0),
    });
    let project = ProjectId(id("project-a"));
    let location = KnowledgeScope::Project(project.clone());
    fx.tx(move |_, tx| {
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
        if guarded || references {
            let decision = scope::DecisionContext {
                project: project.clone(),
                model: id("watch-model"),
                family: id("dreaming"),
                phase: id("dreaming"),
                role: id("dreaming"),
            };
            let mut policy = Policy {
                guarded,
                ..Default::default()
            };
            policy.context.retrievable_references = references;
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
                treatment: scope::Treatment::Policy(json!(policy)),
            };
            scope::append(tx, &project, &Policy::source(), 0, Some(&approval))?;
        }
        tx.dreaming()?.set_dream_policy(
            &KnowledgeScope::Project(project.clone()),
            1,
            &DreamPolicy {
                model_id: explicit_model.then(|| id("watch-model")),
                ..Default::default()
            },
        )?;
        tx.history().append(NewEvent {
            id: devworks_core::protocol::EventId(id(DREAM_REVIEW)),
            actor: ActorId(id("user-a")),
            project_id: Some(project),
            root_id: None,
            operation_id: None,
            aggregate_kind: "feature".into(),
            aggregate_id: "root-f".into(),
            aggregate_revision: 1,
            kind: "PlanReviewSettled".into(),
            payload: review,
        })?;
        Ok(())
    });
    let app = boot(dreaming::dream_ports(&fx, wire.clone()))
        .await
        .unwrap();
    let admitted = serde_json::to_value(dreaming::run(&app, &fx, "project-a", 2)).unwrap();
    assert!(admitted.to_string().contains("Accepted"), "{admitted}");
    let finished = dreaming::settled(&fx, &location, 1).await;
    let report = finished.report.as_ref().unwrap();
    assert_eq!(finished.phase, DreamPhase::Completed, "{report}");
    let rounds = if wire.guarded { 3 } else { 4 };
    assert_eq!(wire.round.load(Ordering::SeqCst), rounds);
    assert_eq!(report["inputTokens"], (rounds * 20).to_string());
    assert_eq!(report["outputTokens"], (rounds * 4).to_string());
    assert_eq!(report["usageUncertain"], false);
    let attempt = id(report["attemptId"].as_str().unwrap());
    let sent = read(&*fx.store, |r| {
        r.evals()
            .eval_evidence(location.project().unwrap(), &attempt, SENT)
    });
    assert_eq!(sent.is_some(), wire.guarded || wire.references);
    let mut actions = read(&*fx.store, |r| {
        r.dreaming()?.dream_actions(&finished.id, None, 10)
    });
    actions.sort_by_key(|row| row.position);
    let [summary, exact, mismatch, refetch] = actions.as_slice() else {
        panic!("expected four Dreaming action receipts: {actions:?}");
    };
    assert_eq!(
        summary.action["result"]["items"][0]["content_hash"],
        wire.hash
    );
    assert_eq!(
        exact.action["result"]["proofs"][0]["fingerprint"],
        wire.hash
    );
    assert_eq!(refetch.action["result"]["historyOnly"], true);
    if wire.guarded {
        let initial = &summary.action["guardedDecision"];
        let dependent = &exact.action["guardedDecision"];
        assert!(initial["decision"].is_object(), "{initial}");
        assert_eq!(dependent["decision"], initial["decision"]);
        assert_eq!(dependent["prerequisiteAction"], json!(summary.id));
        assert_eq!(dependent["avoidedModelDecision"], true);
        assert_eq!(
            mismatch.action["guardedDecision"]["avoidedModelDecision"],
            false
        );
        assert_eq!(mismatch.action["result"]["error"], "GuardedConditionUnmet");
    } else {
        assert!(
            actions
                .iter()
                .all(|row| row.action.get("guardedDecision").is_none())
        );
        assert_eq!(mismatch.action["result"]["error"], "WorkEvidenceChanged");
    }
    app.shutdown().await;
}
