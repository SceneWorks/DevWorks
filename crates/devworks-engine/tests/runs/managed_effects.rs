#[path = "managed_execution.rs"]
mod execution;
#[path = "managed_pair.rs"]
mod managed_pair;
use super::auto_routing::{AutoWire, seed_auto, systemone_ports};
use super::*;
use devworks_adapters::storage::sqlite::{
    SqliteConfig, SqliteStore, managed_profiles::SqliteManagedProfiles,
};
use devworks_core::{
    protocol::provider::Digest,
    services::evals::managed_profile::{Arm, ManagedEffectRef, restart::RestartRequest},
};
use devworks_engine::trials::{
    FrozenTrial, Grade, TrialCase,
    native::{managed_assignment::ManagedProfile, managed_effect::ManagedResponse},
};
pub(super) use execution::execute_code_reviewer;
use std::{future::Future, pin::Pin};

#[test]
fn managed_classifier_dispatch_and_replay_share_the_native_parent_charge() {
    exercise(Scenario::Low);
}

#[test]
fn managed_systemone_uses_its_private_pool_and_one_parent_attempt_per_candidate() {
    exercise(Scenario::SystemOne);
}

#[test]
fn managed_typed_acceptance_without_a_published_result_refuses_another_send() {
    exercise(Scenario::LostTypedResult);
}

#[test]
fn disabled_managed_policy_uses_its_native_high_pin_without_classifier_traffic() {
    exercise(Scenario::Disabled);
}

#[test]
fn cancellation_after_a_provider_opens_keeps_the_attempt_and_refuses_fallback() {
    exercise(Scenario::Cancel);
}
#[test]
fn a_revoked_suite_with_an_accepted_request_keeps_only_its_charge() {
    exercise(Scenario::Revoke);
}

#[test]
fn private_boot_restart_retires_the_unsent_reservation_before_one_native_send() {
    exercise(Scenario::Restart);
}
#[test]
fn native_tool_proposal_is_returned_without_dispatch_on_the_parent() {
    exercise(Scenario::ToolReply);
}
#[test]
fn restart_delivers_a_settled_classifier_receipt_before_advancing_the_same_session() {
    exercise(Scenario::ReceiptRestart);
}
#[test]
fn a_replacement_plan_reviewer_reclaims_only_a_proven_unsent_task_turn() {
    exercise(Scenario::PlanRestart);
}
#[test]
fn final_result_recovers_from_parent_artifact_after_private_reopen() {
    exercise(Scenario::FinalRestart);
}
#[test]
fn the_final_receipt_api_replays_without_a_live_private_lease_or_journal_scan() {
    exercise(Scenario::FinalReceiptFirst);
}
#[test]
fn detached_duplicate_cannot_replace_a_definitive_native_result() {
    exercise(Scenario::Detached);
}
#[test]
fn revoking_a_suite_closes_an_open_managed_stream() {
    exercise(Scenario::ActiveRevocation);
}
#[test]
fn rate_limit_preserves_retry_time_without_changing_parent_health() {
    exercise(Scenario::Limited);
}
#[test]
fn authorization_rejection_preserves_parent_connection_health() {
    exercise(Scenario::Rejected);
}
#[test]
fn a_reported_model_must_agree_with_the_admitted_model() {
    exercise(Scenario::Mismatch);
}
#[test]
fn the_admitted_reported_model_keeps_its_qualified_result() {
    exercise(Scenario::Same);
}
#[test]
fn cancelling_the_claimed_private_systemone_delivery_prevents_transport() {
    exercise(Scenario::QueueCancel);
}
use std::sync::atomic::{AtomicBool, Ordering};
#[derive(Default)]
struct Gate {
    reading: AtomicBool,
    released: AtomicBool,
    closed: AtomicBool,
}
impl StreamCloser for Gate {
    fn close(&self) -> Result<(), TransportError> {
        self.closed.store(true, Ordering::SeqCst);
        Ok(())
    }
}
struct GateStream {
    inner: Box<dyn HttpStream>,
    gate: Arc<Gate>,
}
impl HttpStream for GateStream {
    fn closer(&self) -> Arc<dyn StreamCloser> {
        self.gate.clone()
    }
    fn close(&mut self) -> Result<(), TransportError> {
        self.gate.close()?;
        self.inner.close()
    }
    fn head(&self) -> &ResponseHead {
        self.inner.head()
    }
    fn read(&mut self, buffer: &mut [u8], cancel: &Cancellation) -> Result<usize, TransportError> {
        self.gate.reading.store(true, Ordering::SeqCst);
        let start = std::time::Instant::now();
        while !self.gate.released.load(Ordering::SeqCst)
            && !cancel.is_cancelled()
            && !self.gate.closed.load(Ordering::SeqCst)
        {
            assert!(
                start.elapsed() < std::time::Duration::from_secs(12),
                "active cancellation did not reach the owned stream"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        if cancel.is_cancelled() || self.gate.closed.load(Ordering::SeqCst) {
            return Err(TransportError {
                kind: devworks_core::ports::provider_http::TransportFailure::Cancelled,
                phase: devworks_core::ports::provider_http::SendPhase::AfterSend,
            });
        }
        self.inner.read(buffer, cancel)
    }
}
async fn wait_open(gate: &Gate) {
    tokio::time::timeout(std::time::Duration::from_secs(8), async {
        while !gate.reading.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
struct ObservedWire {
    scenario: Scenario,
    gate: Arc<Gate>,
    inner: Arc<AutoWire>,
    tool: bool,
    callback: Box<dyn Fn(&Cancellation) + Send + Sync>,
}
impl StreamingHttp for ObservedWire {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let mut stream = self.inner.open(request, limits, cancel)?;
        if matches!(
            self.scenario,
            Scenario::ExecuteHigh
                | Scenario::ExecuteLow
                | Scenario::ExecuteTyped
                | Scenario::ExecuteTypedUnpriced
        ) {
            let request: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let model = request["model"].as_str().unwrap();
            if !model.starts_with("decision-") && model != "low-a-upstream" && model != "gpt-6-luna"
            {
                let text = if request.to_string().contains("second public prompt") {
                    r#"{"answer":"native answer"}"#
                } else {
                    r#"{"describe":"process.execute"}"#
                };
                let frame = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":15,"completion_tokens":6}});
                stream = Box::new(AgentStream {
                    head: ResponseHead {
                        status: 200,
                        headers: vec![("content-type".into(), "text/event-stream".into())],
                    },
                    body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
                });
            }
        }
        if matches!(
            self.scenario,
            Scenario::ExecutePlan | Scenario::ExecutePlanAuto | Scenario::ExecutePlanDenied
        ) {
            let request: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let frame = if request["model"] == "low-a-upstream" {
                json!({"choices":[{"index":0,"delta":{"content":"High"},"finish_reason":"stop"}]})
            } else if request.to_string().contains("captured_rebuild_contract") {
                json!({"choices":[{"index":0,"delta":{"content":r#"{"needsSource":false,"findings":[]}"#},"finish_reason":"stop"}]})
            } else if request["tools"].as_array().is_some_and(|t| !t.is_empty()) {
                let args = json!({"scope":{"kind":"Project","projectId":"project-a"},"view":{"kind":"Exact","viewIds":["review-view-1"]},"query":{"kind":"Source","selection":{"kind":"File","repositoryId":"review-repository","path":if self.scenario==Scenario::ExecutePlanDenied{"internal.rs"}else{"lib.rs"},"startLine":"1","endLine":"1"}},"limits":{"maxResults":10,"maxVisited":10000,"deadlineMs":5000}});
                json!({"choices":[{"index":0,"delta":{"reasoning_content":"inspect the authorized source","tool_calls":[{"index":0,"id":"read-exact-source","type":"function","function":{"name":"code_source_query","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
            } else {
                json!({"choices":[{"index":0,"delta":{"content":r#"{"needsSource":true,"findings":[]}"#},"finish_reason":"stop"}]})
            };
            let mut frame = frame;
            frame["usage"] = json!({"prompt_tokens":15,"completion_tokens":6});
            stream = Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
            });
        }
        if self.tool {
            let value: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let available = value["tools"].as_array().unwrap();
            let name = available
                .iter()
                .filter_map(|t| t.pointer("/function/name").and_then(Value::as_str))
                .find(|n| n.contains("list"))
                .unwrap_or_else(|| available[0]["function"]["name"].as_str().unwrap());
            let frame = json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"private-read","type":"function","function":{"name":name,"arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":15,"completion_tokens":2}});
            stream = Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
            });
        }
        if matches!(
            self.scenario,
            Scenario::Detached | Scenario::ActiveRevocation
        ) {
            stream = Box::new(GateStream {
                inner: stream,
                gate: self.gate.clone(),
            });
        }
        if matches!(self.scenario, Scenario::Limited | Scenario::Rejected) {
            let status = if self.scenario == Scenario::Limited {
                429
            } else {
                403
            };
            stream = Box::new(AgentStream {
                head: ResponseHead {
                    status,
                    headers: vec![
                        ("retry-after".into(), "30".into()),
                        ("content-type".into(), "application/json".into()),
                    ],
                },
                body: Some(br#"{"error":{"message":"scripted rejection"}}"#.to_vec()),
            });
        }
        if matches!(self.scenario, Scenario::Same | Scenario::Mismatch) {
            let model = if self.scenario == Scenario::Same {
                "fixture-model"
            } else {
                "different-model"
            };
            let frame = json!({"model":model,"choices":[{"index":0,"delta":{"content":"completed turn"},"finish_reason":"stop"}],"usage":{"prompt_tokens":15,"completion_tokens":2}});
            stream = Box::new(AgentStream {
                head: ResponseHead {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
                body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
            });
        }
        (self.callback)(cancel);
        Ok(stream)
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    ExecuteHigh,
    ExecutePlan,
    ExecutePlanAuto,
    ExecutePlanDenied,
    ExecuteLow,
    ExecuteTyped,
    ExecuteTypedUnpriced,
    Low,
    SystemOne,
    LostTypedResult,
    Disabled,
    Cancel,
    Revoke,
    Restart,
    ToolReply,
    ReceiptRestart,
    PlanRestart,
    FinalRestart,
    FinalReceiptFirst,
    Detached,
    ActiveRevocation,
    Limited,
    Rejected,
    Mismatch,
    Same,
    QueueCancel,
}

#[test]
fn managed_execution_high_drives_the_signed_task_and_replays_the_private_transcript() {
    exercise(Scenario::ExecuteHigh)
}
#[test]
fn managed_execution_low_charges_each_real_classifier_and_keeps_the_child_pin() {
    exercise(Scenario::ExecuteLow)
}
#[test]
fn managed_execution_systemone_drives_typed_decision_and_uses_the_child_pin() {
    exercise(Scenario::ExecuteTyped)
}

#[test]
fn managed_execution_retains_unpriced_systemone_charge() {
    exercise(Scenario::ExecuteTypedUnpriced)
}
#[test]
fn managed_execution_plan_reviewer_consumes_real_source_and_exact_tool_reply() {
    exercise(Scenario::ExecutePlan)
}
#[test]
fn managed_execution_enabled_plan_reviewer_keeps_one_classifier_across_the_source_redirect() {
    exercise(Scenario::ExecutePlanAuto)
}
#[test]
fn managed_execution_denied_reviewer_source_records_the_actual_failed_call() {
    exercise(Scenario::ExecutePlanDenied)
}

fn exercise(scenario: Scenario) {
    let typed = matches!(
        scenario,
        Scenario::SystemOne
            | Scenario::LostTypedResult
            | Scenario::QueueCancel
            | Scenario::ExecuteTyped
            | Scenario::ExecuteTypedUnpriced
    );
    let _serial = native_runtime_case();
    let h = Harness::new();
    let mut cfg = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    cfg.running_image = Some(Digest::try_from("d".repeat(64)).unwrap());
    let store = Arc::new(SqliteStore::open(cfg).unwrap());
    seed(&h);
    let f = Fx::over(h, store);
    seed_auto(&f, false);
    if typed {
        super::auto_routing::seed_systemone(&f);
        if scenario == Scenario::ExecuteTyped {
            super::auto_routing::price_decisions(&f)
        }
    }
    let wire = Arc::new(AutoWire::default());
    let parent = f.store.clone();
    let gate = Arc::new(Gate::default());
    let observed = ObservedWire {
        scenario,
        gate: gate.clone(),
        inner: wire.clone(),
        tool: scenario == Scenario::ToolReply,
        callback: Box::new(move |cancel| match scenario {
            Scenario::Cancel => cancel.cancel(),
            Scenario::Revoke => write(parent.as_ref(), |tx| {
                let mut suite = tx
                    .instructions()
                    .instruction_item(&id("managed-suite"))?
                    .unwrap();
                suite.version += 1;
                suite.enabled = false;
                tx.instructions().update_instruction_item(&suite)
            })
            .unwrap(),
            _ => {}
        }),
    };
    let mut ports = systemone_ports(&f, Arc::new(observed));
    ports.process_host = Arc::new(devworks_adapters::process::NativeProcessHost);
    if matches!(
        scenario,
        Scenario::ToolReply
            | Scenario::PlanRestart
            | Scenario::ExecutePlan
            | Scenario::ExecutePlanAuto
            | Scenario::ExecutePlanDenied
    ) {
        super::plan_review_tests::enable_source_index(&mut ports);
    }
    runtime().block_on(Box::pin(run_case(scenario, f, ports, wire, gate)));
}

// The scenario driver polls several restart attempts. Construct their futures out of line
// so the debug poll frame does not reserve a large temporary for each restart site.
fn continue_managed<'a>(
    profile: &'a Arc<ManagedProfile>,
    human: &'a InvocationContext,
    restart: &'a RestartRequest,
) -> Pin<Box<impl Future<Output = Result<Arc<ManagedProfile>, StorageError>> + 'a>> {
    Box::pin(async move {
        profile
            .continue_managed_before_send(human, restart)
            .await
            .map(Arc::new)
    })
}

async fn run_case(
    scenario: Scenario,
    f: Fx,
    ports: Composition,
    wire: Arc<AutoWire>,
    gate: Arc<Gate>,
) {
    let typed = matches!(
        scenario,
        Scenario::SystemOne
            | Scenario::LostTypedResult
            | Scenario::QueueCancel
            | Scenario::ExecuteTyped
            | Scenario::ExecuteTypedUnpriced
    );
    let interrupted = scenario == Scenario::LostTypedResult;
    let baseline = matches!(
        scenario,
        Scenario::ExecuteHigh
            | Scenario::ExecutePlan
            | Scenario::ExecutePlanDenied
            | Scenario::Disabled
            | Scenario::ToolReply
            | Scenario::PlanRestart
            | Scenario::FinalRestart
            | Scenario::FinalReceiptFirst
            | Scenario::Detached
            | Scenario::Same
            | Scenario::Mismatch
    );
    let app = boot(ports).await.unwrap();
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
        .find(|p| p.is_file())
        .unwrap();
    let owner = Arc::new(
        app.trial_executor(
            git,
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        )
        .unwrap(),
    );
    let human = f
        .user
        .clone()
        .with_lineage(Some(ProjectId(id("project-a"))), None, None);
    f.tx(|_,tx|{
            let key="routing.managedAuto";
            let scope=ConfigScope::Workspace;
            let base=tx.configuration().current(&scope,"settings")?.map_or(1,|h|h.revision);
            tx.configuration().stage(NewProposal{id:id("managed-proposal"),scope,namespace:"settings".into(),base_revision:base,author:ActorId(id("agent-a")),
                body:json!({"entries":[{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key).unwrap().schema_ref(),"value":true}}]})})?;
            Ok(())
        });
    let (plan, primary, case) = if matches!(
        scenario,
        Scenario::ToolReply
            | Scenario::PlanRestart
            | Scenario::ExecutePlan
            | Scenario::ExecutePlanAuto
            | Scenario::ExecutePlanDenied
    ) {
        let host = principal(&*f.store, "host", PrincipalKind::Host);
        let (actor, case, _, _) = super::managed_profiles::plan_source_case(
            &f,
            app.artifacts(),
            &host,
            &human,
            &app,
            false,
        );
        (true, actor, case)
    } else {
        applied(&f.start(&f.user, "root-i", 1, 1));
        let activation = f.launch("managed-source");
        let agents = AgentService::new(f.h.ids.clone(), f.service.clone());
        let host = principal(&*f.store, "host", PrincipalKind::Host);
        let primary = f.tx(move |_, tx| {
            Ok(agents
                .materialize_primary(tx, &host, &activation.id, activation.owner_epoch)
                .unwrap())
        });
        let scope = read(&*f.store, |s| {
            s.runs().agent_assignment_context(&primary.assignment_id)
        })
        .unwrap();
        let ordinary = FrozenTrial::freeze(TrialCase {
            source: "recorded assignment".into(),
            captured_at_ms: 1,
            task: scope.brief,
            files: Default::default(),
            source_files: Default::default(),
            new_paths: Default::default(),
            read_only: true,
            checks_pass: true,
            review_approved: false,
            grade: Grade {
                expected_answer: if matches!(
                    scenario,
                    Scenario::ExecuteHigh
                        | Scenario::ExecuteLow
                        | Scenario::ExecuteTyped
                        | Scenario::ExecuteTypedUnpriced
                ) {
                    "native answer"
                } else {
                    "private grading answer"
                }
                .into(),
                accepted_answers: vec![],
                expected_files: Default::default(),
                require_delivery: false,
                private_resources: Default::default(),
            },
        })
        .unwrap();
        (false, primary, ordinary)
    };
    let measurement = approved_suite(&f, &case);
    use devworks_engine::trials::native::{SubjectField, TrialArm, campaign};
    let arm = TrialArm {
        id: id("managed-arm"),
        subject: id("managed-proposal"),
        revision: Revision::new(1).unwrap(),
        subject_field: SubjectField::Model,
        instructions: String::new(),
        model: id("watch-model"),
        max_tokens: 8192,
        temperature: None,
        check_id: id("check"),
        measurement_binding: Some(measurement),
    };
    let campaign = campaign(&human, &arm.id);
    owner
        .begin_managed(
            &human,
            arm,
            &case,
            1,
            if baseline {
                Arm::Baseline
            } else {
                Arm::Candidate
            },
        )
        .await
        .unwrap();
    let profiles = owner.managed_assignments(
        Arc::new(SqliteManagedProfiles::new(
            f.h.root.clone(),
            f.h.clock(),
            f.h.ids.clone(),
        )),
        f.h.ids.clone(),
    );
    // The scenario driver awaits this large native future at several independent points.
    // Box each open so the debug test driver does not reserve repeated inline copies.
    let profile = Arc::new(
        Box::pin(profiles.open(
            &human,
            campaign.clone(),
            id("managed-proposal"),
            primary.assignment_id.clone(),
            &case,
            id("check"),
            if baseline {
                Arm::Baseline
            } else {
                Arm::Candidate
            },
            1,
        ))
        .await
        .unwrap(),
    );
    profile
        .revalidate()
        .await
        .expect("active parent and private assignment");
    let _ = profile
        .classifier_context()
        .await
        .expect("frozen native classifier material");
    write(profile.store().as_ref(), {
        let actor = profile.actor().clone();
        move |tx| devworks_core::services::router::auto_routing::current_authority(tx, &actor)
    })
    .expect("private native authority");
    if matches!(
        scenario,
        Scenario::ExecuteHigh
            | Scenario::ExecuteLow
            | Scenario::ExecuteTyped
            | Scenario::ExecuteTypedUnpriced
            | Scenario::ExecutePlan
            | Scenario::ExecutePlanAuto
            | Scenario::ExecutePlanDenied
    ) {
        if matches!(
            scenario,
            Scenario::ExecutePlan | Scenario::ExecutePlanAuto | Scenario::ExecutePlanDenied
        ) {
            super::managed_profiles::allow_plan_source(&f, &primary.assignment_id);
        }
        execution::verify(
            scenario,
            &f,
            Arc::new(app),
            owner,
            profile,
            &human,
            &case,
            &wire,
            &profiles,
            &primary.assignment_id,
        )
        .await;
        return;
    }
    let ctrl = ControlService::new(f.h.ids.clone());
    write(profile.store().as_ref(), {
        let actor = profile.actor().clone();
        move |tx| {
            let assignment = tx
                .runs()
                .assignment(actor.assignment_id().unwrap())?
                .unwrap();
            let activation = tx
                .runs()
                .activation(assignment.execution_id.as_ref().unwrap())?
                .unwrap();
            ctrl.begin_turn(
                tx,
                &assignment.session_id,
                &assignment.id,
                &activation.id,
                activation.owner_epoch,
            )?
            .map_err(|_| StorageError::ScopeDenied)
        }
    })
    .expect("real private native turn");
    if baseline {
        assert!(matches!(
            profile.enqueue_classifier(&Cancellation::new()).await,
            Err(StorageError::ScopeDenied)
        ));
        if plan {
            super::managed_profiles::pin_reviewer(&profile);
            if scenario == Scenario::PlanRestart {
                use devworks_engine::trials::native::managed_effect::{
                    ManagedInterruption, ManagedRecovery,
                };
                owner.interrupt_managed_once(ManagedInterruption::BeforeDispatch);
                assert!(
                    owner
                        .scripted_managed_first_turn(profile.clone(), &case)
                        .await
                        .is_err()
                );
                let stages = write(f.store.as_ref(), {
                    let p = profile.clone();
                    move |tx| p.effect_recovery(tx)
                })
                .unwrap();
                let [
                    ManagedRecovery::BeforeSend {
                        reference: old_ref,
                        request: original,
                    },
                ] = stages.as_slice()
                else {
                    panic!("actual unsent plan turn expected")
                };
                let original = original.clone();
                let initial_session = profile.actor().session_id().unwrap().clone();
                drop(profile);
                let reopened = Arc::new(
                    Box::pin(profiles.open(
                        &human,
                        campaign.clone(),
                        id("managed-proposal"),
                        primary.assignment_id.clone(),
                        &case,
                        id("check"),
                        Arm::Baseline,
                        1,
                    ))
                    .await
                    .unwrap(),
                );
                let restart = reopened.restart_request().await.unwrap();
                let resumed = continue_managed(&reopened, &human, &restart).await.unwrap();
                assert_ne!(resumed.actor().session_id(), Some(&initial_session));
                super::managed_profiles::pin_reviewer(&resumed);
                let (new_ref, result) = owner
                    .scripted_managed_first_turn(resumed.clone(), &case)
                    .await
                    .unwrap();
                assert_ne!(&new_ref, old_ref);
                assert_eq!(result.request, original);
                assert!(is_completed_turn(&result.response));
                assert!(
                    owner
                        .managed_effect(resumed, old_ref.clone(), Cancellation::new())
                        .await
                        .is_err()
                );
                assert_eq!(wire.requests.lock().unwrap().len(), 1);
                app.shutdown().await;
                return;
            }
            super::managed_profiles::allow_plan_source(&f, &primary.assignment_id);
            let (initial, _) = Box::pin(profile.outbound_task(0)).await.unwrap();
            super::managed_profiles::record_report(&profile, &initial, true);
            profile.enable_plan_sources().await.unwrap();
        } else {
            pin(&f, &profile, json!({"kind":"Tier","tier":"High"}));
        }
        if matches!(
            scenario,
            Scenario::FinalRestart | Scenario::FinalReceiptFirst | Scenario::Detached
        ) {
            let session = profile.actor().session_id().unwrap().clone();
            let pin = read(profile.store().as_ref(), |s| {
                s.router().session_pin(&session)
            })
            .unwrap();
            let reference = ManagedEffectRef::Conversation {
                local_session: session,
                pin_id: pin.pin_id,
                turn: 1,
            };
            if scenario == Scenario::Detached {
                let waiter = tokio::spawn({
                    let owner = owner.clone();
                    let case = case.clone();
                    let p = profile.clone();
                    async move { owner.scripted_managed_first_turn(p, &case).await }
                });
                wait_open(&gate).await;
                waiter.abort();
                assert!(waiter.await.is_err());
                let (entered, release) = owner.pause_dispatched_replay();
                let duplicate = tokio::spawn({
                    let p = profile.clone();
                    let r = reference.clone();
                    let o = owner.clone();
                    async move { o.managed_effect(p, r, Cancellation::new()).await }
                });
                let attempt = tokio::time::timeout(std::time::Duration::from_secs(6), entered)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    !read(&*f.store, |s| s.usage().attempt_balance(&attempt))
                        .unwrap()
                        .local_quiescent
                );
                gate.released.store(true, Ordering::SeqCst);
                tokio::time::timeout(std::time::Duration::from_secs(6), async {
                    while !read(&*f.store, |s| s.usage().attempt_balance(&attempt))
                        .unwrap()
                        .local_quiescent
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                release.send(()).unwrap();
                let duplicate = duplicate.await.unwrap().unwrap();
                assert!(is_completed_turn(&duplicate.response));
                let row = tokio::time::timeout(std::time::Duration::from_secs(6), async {
                    loop {
                        match owner
                            .managed_effect(profile.clone(), reference.clone(), Cancellation::new())
                            .await
                        {
                            Ok(value) => break value,
                            Err(StorageError::Busy) => {
                                tokio::time::sleep(std::time::Duration::from_millis(10)).await
                            }
                            Err(error) => panic!("detached settlement: {error:?}"),
                        }
                    }
                })
                .await
                .unwrap();
                assert!(is_completed_turn(&row.response));
                assert!(
                    read(&*f.store, |s| s.usage().attempt_balance(&row.attempt))
                        .unwrap()
                        .local_quiescent
                );
                assert_eq!(wire.requests.lock().unwrap().len(), 1);
                app.shutdown().await;
                return;
            } else {
                owner.interrupt_managed_once(devworks_engine::trials::native::managed_effect::ManagedInterruption::BeforeResult);
                assert!(matches!(
                    owner
                        .scripted_managed_first_turn(profile.clone(), &case)
                        .await,
                    Err(StorageError::CommitUnknown)
                ));
            }
            drop(profile);
            let reopened = Arc::new(
                Box::pin(profiles.open(
                    &human,
                    campaign.clone(),
                    id("managed-proposal"),
                    primary.assignment_id.clone(),
                    &case,
                    id("check"),
                    Arm::Baseline,
                    1,
                ))
                .await
                .unwrap(),
            );
            if scenario == Scenario::FinalReceiptFirst {
                let result = owner
                    .managed_effect(reopened.clone(), reference.clone(), Cancellation::new())
                    .await
                    .unwrap();
                assert!(is_completed_turn(&result.response));
            }
            let states = write(f.store.as_ref(), {
                let p = reopened.clone();
                move |tx| p.effect_recovery(tx)
            })
            .unwrap();
            let [
                devworks_engine::trials::native::managed_effect::ManagedRecovery::ReceiptOnly {
                    result,
                    ..
                },
            ] = states.as_slice()
            else {
                panic!("settled native generation must recover without a current private lease");
            };
            assert!(is_completed_turn(&result.response));
            let replay = owner
                .managed_effect(reopened, reference, Cancellation::new())
                .await
                .unwrap();
            assert_eq!(json!(replay), json!(result));
            assert!(
                read(&*f.store, |s| s.usage().attempt_balance(&replay.attempt))
                    .unwrap()
                    .local_quiescent
            );
            assert_eq!(wire.requests.lock().unwrap().len(), 1);
            app.shutdown().await;
            return;
        }
        let (reference, result) = owner
            .scripted_managed_first_turn(profile.clone(), &case)
            .await
            .unwrap();
        if matches!(scenario, Scenario::Mismatch | Scenario::Same) {
            if scenario == Scenario::Mismatch {
                assert!(matches!(result.response, ManagedResponse::Disqualified));
                assert_eq!(result.reported_upstream.as_deref(), Some("different-model"));
            } else {
                assert!(is_completed_turn(&result.response));
                assert_eq!(result.reported_upstream, result.upstream);
            }
            assert!(
                read(&*f.store, |s| s.usage().attempt_balance(&result.attempt))
                    .unwrap()
                    .local_quiescent
            );
            assert_eq!(wire.requests.lock().unwrap().len(), 1);
            app.shutdown().await;
            return;
        }
        if scenario == Scenario::ToolReply {
            assert!(
                matches!(&result.response,ManagedResponse::Turn{turn} if turn.frames.iter().any(|f|matches!(f,devworks_engine::providers::managed_turn::ManagedFrame::ToolCall{native_call_id,arguments_raw,..} if native_call_id=="private-read"&&arguments_raw=="{}")))
            );
            assert!(
                read(&*f.store, |s| s
                    .router()
                    .session_pin(profile.actor().session_id().unwrap()))
                .is_none()
            );
        } else {
            assert!(is_completed_turn(&result.response));
        }
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        assert_eq!(
            json!(
                owner
                    .managed_effect(profile.clone(), reference, Cancellation::new())
                    .await
                    .unwrap()
            ),
            json!(result)
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        assert!(read(&*f.store, |s| s.router().decision_pool_cursor()).is_none());
        app.shutdown().await;
        return;
    }
    let source = profile
        .capture_classifier(&Cancellation::new())
        .await
        .unwrap();
    let session = profile.actor().session_id().unwrap().clone();
    let refs = if typed {
        let operation = profile
            .enqueue_classifier(&Cancellation::new())
            .await
            .unwrap()
            .unwrap();
        write(profile.store().as_ref(), {
            let id = operation.clone();
            move |tx| {
                let mut ready = tx.queue().claim_ready(&ClaimRequest {
                    consumer: devworks_core::services::router::decisions::CONSUMER.into(),
                    owner: super::id("private-decision-dispatcher"),
                    lease_ms: 30000,
                    limit: 1,
                })?;
                let entry = ready.pop().unwrap();
                assert_eq!(entry.operation_id.as_ref(), Some(&id));
                let op = tx.operations().operation(&id)?.unwrap();
                let a = tx.operations().begin_attempt(
                    &id,
                    op.revision,
                    AttemptBinding {
                        owner_generation: Some(entry.generation),
                        ..Default::default()
                    },
                )?;
                tx.operations().transition(
                    &id,
                    op.revision + 1,
                    Some(&a.fence()),
                    devworks_core::protocol::OperationState::Dispatching,
                    None,
                )
            }
        })
        .unwrap();
        owner
            .allocate_managed_classifier(profile.clone(), operation)
            .await
            .unwrap()
    } else {
        let allocator = profile.local_router();
        let selected = write(profile.store().as_ref(), {
            let local = session.clone();
            move |tx| {
                allocator
                    .auto_low_candidates(
                        tx,
                        &local,
                        &[format!(
                            "context:{}",
                            source.material.byte_length.get() + 16
                        )],
                        false,
                        &[],
                    )?
                    .map_err(|_| StorageError::ScopeDenied)
            }
        })
        .unwrap();
        selected
            .into_iter()
            .map(|c| ManagedEffectRef::Low {
                local_session: session.clone(),
                candidate_id: c.model_id,
                candidate_revision: Revision::new(c.model_revision).unwrap(),
                ordinal: c.ordinal,
            })
            .collect()
    };
    let ref_for = |i: usize| refs[i].clone();
    let recover = || {
        write(f.store.as_ref(), {
            let profile = profile.clone();
            move |tx| profile.effect_recovery(tx)
        })
        .unwrap()
    };
    use devworks_engine::trials::native::managed_effect::ManagedRecovery;
    assert!(
        owner
            .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
            .await
            .is_err()
    );
    assert_eq!(wire.requests.lock().unwrap().len(), 0);
    use devworks_engine::trials::native::managed_effect::ManagedInterruption;
    if scenario == Scenario::QueueCancel {
        let ManagedEffectRef::SystemOne {
            local_operation, ..
        } = ref_for(0)
        else {
            panic!("expected SystemOne");
        };
        write(profile.store().as_ref(), move |tx| {
            let op = tx.operations().operation(&local_operation)?.unwrap();
            let intent: devworks_core::services::router::decisions::DecisionIntent =
                serde_json::from_value(op.payload).unwrap();
            let q = tx.queue().cancel(&intent.delivery_id)?;
            assert!(q.cancel_requested);
            Ok(())
        })
        .unwrap();
        assert!(
            owner
                .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
                .await
                .is_err()
        );
        assert!(wire.requests.lock().unwrap().is_empty());
        assert!(
            write(f.store.as_ref(), {
                let p = profile.clone();
                move |tx| p.effect_recovery(tx)
            })
            .unwrap()
            .is_empty()
        );
        app.shutdown().await;
        return;
    }
    if matches!(scenario, Scenario::Limited | Scenario::Rejected) {
        let before = read(&*f.store, |s| {
            Ok((
                s.router().connection(&id("watch-connection"))?,
                s.router().cooldowns()?,
            ))
        });
        let result = owner
            .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
            .await
            .unwrap();
        let ManagedResponse::Unusable { retry_at_ms } = result.response else {
            panic!("expected explicit rejection");
        };
        if scenario == Scenario::Limited {
            assert!(retry_at_ms.is_some());
        }
        let after = read(&*f.store, |s| {
            Ok((
                s.router().connection(&id("watch-connection"))?,
                s.router().cooldowns()?,
            ))
        });
        assert_eq!(before, after);
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        return;
    }
    if scenario == Scenario::ActiveRevocation {
        let run = tokio::spawn({
            let o = owner.clone();
            let p = profile.clone();
            let r = ref_for(0);
            async move { o.managed_effect(p, r, Cancellation::new()).await }
        });
        wait_open(&gate).await;
        f.tx(|_, tx| {
            let mut suite = tx
                .instructions()
                .instruction_item(&id("managed-suite"))?
                .unwrap();
            suite.version += 1;
            suite.enabled = false;
            tx.instructions().update_instruction_item(&suite)
        });
        let result = run.await.unwrap().unwrap();
        assert!(matches!(
            result.response,
            ManagedResponse::Uncertain | ManagedResponse::Disqualified
        ));
        let balance = read(&*f.store, |s| s.usage().attempt_balance(&result.attempt)).unwrap();
        assert!(balance.local_quiescent && balance.unknown_tail);
        assert!(gate.closed.load(Ordering::SeqCst));
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        assert!(
            owner
                .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
                .await
                .is_err()
        );
        app.shutdown().await;
        return;
    }
    if matches!(scenario, Scenario::Revoke | Scenario::Cancel) {
        let result = owner
            .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
            .await
            .unwrap();
        match scenario {
            Scenario::Revoke => assert!(matches!(
                result.response,
                ManagedResponse::Disqualified | ManagedResponse::Uncertain
            )),
            _ => assert!(matches!(
                result.response,
                ManagedResponse::Cancelled | ManagedResponse::Uncertain
            )),
        }
        assert!(
            owner
                .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
                .await
                .is_err()
        );
        assert!(read(&*f.store, |s| s.usage().attempt_balance(&result.attempt)).is_some());
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        return;
    }
    if interrupted {
        owner.interrupt_managed_once(ManagedInterruption::BeforeResult);
        assert!(matches!(
            owner
                .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
                .await,
            Err(StorageError::CommitUnknown)
        ));
        let prior = owner
            .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
            .await
            .unwrap();
        assert!(matches!(prior.response, ManagedResponse::Uncertain));
        assert!(
            matches!(&recover()[..],[ManagedRecovery::Uncertain{attempt,reference,..}] if *attempt==prior.attempt && *reference==ref_for(0))
        );
        assert!(
            owner
                .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
                .await
                .is_err()
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        assert!(read(&*f.store, |s| s.usage().attempt_balance(&prior.attempt)).is_some());
        drop(profile);
        let reopened = Arc::new(
            Box::pin(profiles.open(
                &human,
                campaign.clone(),
                id("managed-proposal"),
                primary.assignment_id.clone(),
                &case,
                id("check"),
                Arm::Candidate,
                1,
            ))
            .await
            .unwrap(),
        );
        let restart = reopened.restart_request().await.unwrap();
        assert!(continue_managed(&reopened, &human, &restart).await.is_err());
        assert_eq!(
            json!(
                owner
                    .managed_effect(reopened, ref_for(0), Cancellation::new())
                    .await
                    .unwrap()
            ),
            json!(prior)
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        return;
    }
    if !typed {
        owner.interrupt_managed_once(ManagedInterruption::BeforeDispatch);
        assert!(matches!(
            owner
                .managed_effect(profile.clone(), ref_for(0), Cancellation::new())
                .await,
            Err(StorageError::Busy)
        ));
        Box::pin(owner.check_managed_unsent_reservation(profile.clone(), ref_for(0)))
            .await
            .expect("a watchdog poll must retain the exact unsent claim");
        assert!(wire.requests.lock().unwrap().is_empty());
        assert!(
            matches!(&recover()[..],[ManagedRecovery::BeforeSend{reference,..}] if *reference==ref_for(0))
        );
    }
    if scenario == Scenario::Restart {
        let old = profile.store().info().boot_id;
        let before = recover();
        let ManagedRecovery::BeforeSend { request, .. } = &before[0] else {
            panic!("expected prepared reservation")
        };
        let request = request.clone();
        let original = read(&*f.store, |s| {
            let route = s.router().route_request(&request)?.unwrap();
            Ok(s.operations()
                .operation(&route.operation_id)?
                .unwrap()
                .latest_attempt()
                .unwrap()
                .id
                .0
                .clone())
        });
        drop(profile);
        let reopened = Arc::new(
            Box::pin(profiles.open(
                &human,
                campaign,
                id("managed-proposal"),
                primary.assignment_id.clone(),
                &case,
                id("check"),
                Arm::Candidate,
                1,
            ))
            .await
            .unwrap(),
        );
        assert_ne!(reopened.store().info().boot_id, old);
        let restart = reopened.restart_request().await.unwrap();
        assert!(
            reopened
                .continue_before_first_effect(&human, &restart)
                .await
                .is_err()
        );
        let resumed = continue_managed(&reopened, &human, &restart).await.unwrap();
        let first = owner
            .managed_effect(resumed.clone(), ref_for(0), Cancellation::new())
            .await
            .unwrap();
        assert!(matches!(first.response, ManagedResponse::Unusable { .. }));
        assert_ne!(first.attempt, original);
        let old_balance = read(&*f.store, |s| s.usage().attempt_balance(&original)).unwrap();
        assert_eq!(old_balance.priced_micro_usd, Some(0));
        assert_eq!(
            json!(
                owner
                    .managed_effect(resumed, ref_for(0), Cancellation::new())
                    .await
                    .unwrap()
            ),
            json!(first)
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 1);
        app.shutdown().await;
        return;
    }
    let (a, duplicate) = tokio::join!(
        owner.managed_effect(profile.clone(), ref_for(0), Cancellation::new()),
        owner.managed_effect(profile.clone(), ref_for(0), Cancellation::new())
    );
    let a = a.unwrap();
    assert_eq!(json!(a), json!(duplicate.unwrap()));
    assert!(matches!(a.response, ManagedResponse::Unusable { .. }));
    if scenario == Scenario::ReceiptRestart {
        drop(profile);
        let reopened = Arc::new(
            Box::pin(profiles.open(
                &human,
                campaign.clone(),
                id("managed-proposal"),
                primary.assignment_id.clone(),
                &case,
                id("check"),
                Arm::Candidate,
                1,
            ))
            .await
            .unwrap(),
        );
        let restart = reopened.restart_request().await.unwrap();
        assert!(continue_managed(&reopened, &human, &restart).await.is_err());
        assert_eq!(
            json!(
                owner
                    .managed_effect(reopened.clone(), ref_for(0), Cancellation::new())
                    .await
                    .unwrap()
            ),
            json!(a)
        );
        owner
            .acknowledge_classifier_rejection(reopened.clone(), &ref_for(0))
            .await
            .unwrap();
        let resumed = continue_managed(&reopened, &human, &restart).await.unwrap();
        let b = owner
            .managed_effect(resumed.clone(), ref_for(1), Cancellation::new())
            .await
            .unwrap();
        assert!(matches!(b.response, ManagedResponse::Tier { .. }));
        assert_eq!(
            json!(
                owner
                    .managed_effect(resumed, ref_for(0), Cancellation::new())
                    .await
                    .unwrap()
            ),
            json!(a)
        );
        assert_eq!(wire.requests.lock().unwrap().len(), 2);
        app.shutdown().await;
        return;
    }
    owner.interrupt_managed_once(ManagedInterruption::BeforeAcknowledgement);
    assert!(matches!(
        owner
            .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
            .await,
        Err(StorageError::CommitUnknown)
    ));
    let b = owner
        .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
        .await
        .unwrap();
    assert!(matches!(&b.response,ManagedResponse::Tier{tier} if json!(tier)=="High"));
    let replay = owner
        .managed_effect(profile.clone(), ref_for(1), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(json!(b), json!(replay));
    assert_ne!(a.attempt, b.attempt);
    let requests = wire.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 2);
    assert!(
        !json!(requests)
            .to_string()
            .contains("private grading answer")
    );
    assert!(json!(requests).to_string().contains("Assigned role"));
    assert_eq!(read(&*f.store, |s| s.router().session_pin(&session)), None);
    if typed {
        assert!(read(&*f.store, |s| s.router().decision_pool_cursor()).is_none());
        assert!(
            read(profile.store().as_ref(), |s| s
                .router()
                .decision_pool_cursor())
            .is_some()
        );
    }
    let public_reference = ManagedEffectRef::Conversation {
        local_session: session.clone(),
        pin_id: id("forged"),
        turn: 1,
    };
    assert!(
        owner
            .managed_effect(profile.clone(), public_reference, Cancellation::new())
            .await
            .is_err()
    );
    write(profile.store().as_ref(), {
        let session = session.clone();
        let src = read(profile.store().as_ref(), |s| {
            s.router().auto_route(&session)
        })
        .unwrap()
        .source;
        let decision = devworks_core::services::router::auto_routing::Assignment {
            tier: devworks_core::protocol::records::TierName::High,
            rubric_version: devworks_core::services::router::auto_routing::RUBRIC_VERSION,
            input_digest: src["material"]["sha256"].as_str().unwrap().into(),
            classifier: if typed {
                devworks_core::services::router::auto_routing::ClassifierKind::SystemOne
            } else {
                devworks_core::services::router::auto_routing::ClassifierKind::Low
            },
            model_id: b.model.clone(),
            request_id: b.request.clone(),
        };
        move |tx| tx.router().finish_auto_route(&session, &json!(decision))
    })
    .unwrap();
    pin(&f, &profile, json!({"kind":"DevWorksAuto"}));
    let (reference, final_result) = owner
        .scripted_managed_first_turn(profile.clone(), &case)
        .await
        .unwrap();
    assert!(is_completed_turn(&final_result.response));
    let again = owner
        .managed_effect(profile.clone(), reference.clone(), Cancellation::new())
        .await
        .unwrap();
    assert_eq!(json!(again), json!(final_result));
    assert_eq!(wire.requests.lock().unwrap().len(), 3);
    let final_wire = wire.requests.lock().unwrap().last().unwrap().to_string();
    assert!(final_wire.contains("scenario"));
    assert!(!final_wire.contains("private grading answer"));
    let recovered = recover();
    assert_eq!(recovered.len(), 3);
    assert!(
        matches!(&recovered[2], ManagedRecovery::ReceiptOnly{result,..} if result.attempt==final_result.attempt)
    );
    f.tx(|_, tx| {
        let mut suite = tx
            .instructions()
            .instruction_item(&id("managed-suite"))?
            .unwrap();
        suite.version += 1;
        suite.enabled = false;
        tx.instructions().update_instruction_item(&suite)
    });
    let stale = owner
        .managed_effect(profile.clone(), reference, Cancellation::new())
        .await
        .unwrap();
    assert!(matches!(stale.response, ManagedResponse::Disqualified));
    assert_eq!(wire.requests.lock().unwrap().len(), 3);
    app.shutdown().await;
}

fn pin(
    f: &Fx,
    profile: &devworks_engine::trials::native::managed_assignment::ManagedProfile,
    intent: Value,
) {
    let session = profile.actor().session_id().unwrap();
    let clock = f.h.clock();
    let auth = HostAuthority {
        store: profile.store().as_ref(),
        clock: clock.as_ref(),
        protected_branches: &[],
    };
    let gateway = Gateway {
        authority: &auth,
        store: profile.store().as_ref(),
        ids: f.h.ids.as_ref(),
    };
    let local = UseCases::new().with_router(Arc::new(profile.local_router()));
    let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":"managed-local-pin","body":{
          "kind":"router.route","sessionId":session,"expectedContextEpoch":"0","expectedPinRevision":"0",
          "intent":intent,"effort":"Default","requiredCapabilities":[]}});
    applied(
        &local
            .command(
                &gateway,
                profile.actor(),
                "router.route",
                frame.to_string().as_bytes(),
            )
            .unwrap(),
    );
}

fn approved_suite(f: &Fx, case: &FrozenTrial) -> Digest {
    approved_suite_cases(f, std::slice::from_ref(case), "project-a")
}

fn approved_suite_cases(f: &Fx, cases: &[FrozenTrial], origin: &str) -> Digest {
    approved_suite_cases_with_artifacts(f, cases, origin, Vec::new(), true, None)
}

fn approved_suite_cases_with_artifacts(
    f: &Fx,
    cases: &[FrozenTrial],
    origin: &str,
    artifacts: Vec<Value>,
    share_with_worker: bool,
    rubric: Option<Value>,
) -> Digest {
    use devworks_core::services::evals::measurement;
    let mut catalog = serde_json::Map::new();
    let mut resources = cases
        .iter()
        .enumerate()
        .map(|(index, case)| {
            let path = format!("cases/managed-{index}.jsonl");
            catalog.insert(path.clone(), json!({
            "project": origin, "caseIdentity": case.case_identity(), "snapshot": case.identity(),
            "fixture": case.fixture_digest(), "checkId": "check",
            "scorerDigest": case.measurement_digest(&id("check")),
            "shareWithBuildWorkers": share_with_worker || index == 0
        }));
            let mut resource = json!({"path": path, "sha256": case.identity()});
            if let Some(artifact) = artifacts.get(index) {
                resource["artifact"] = artifact.clone();
            }
            resource
        })
        .collect::<Vec<_>>();
    if let Some(rubric) = rubric {
        resources.push(json!({
            "path":"rubrics/assignment-fence.json","sha256":rubric["sha256"],"artifact":rubric
        }));
    }
    f.tx(move|_,tx|{
        let mut item=StoredInstructionItem {
            id:id("managed-suite"),kind:InstructionKind::Suite,name:"Managed suite".into(),scope:ConfigScope::Workspace,
            origin:InstructionOrigin::Harness,root_path:Some("evals".into()),source_path:Some("evals/managed".into()),
            latest_revision:0,active_revision:None,enabled:true,materialized_digest:None,observed_digest:None,
            present:true,version:1,created_at_ms:1,updated_at_ms:1,confined_project:None,
        };
        tx.instructions().insert_instruction_item(&item)?;
        let revision=StoredInstructionRevision{instruction_id:item.id.clone(),revision:1,content:json!({}),content_digest:"b".repeat(64),
            state:InstructionRevisionState::Approved,author:tx.store().host_actor.clone(),origin:json!({"suite":{
             "checks":[{"id":"check","ruleRef":"managed outcome","measurement":"Proxy","predicate":{"kind":"TranscriptContains","entryKind":"UserMessage","text":"first"}}],
             "measures":[{"kind":"Routing","name":"routing.managedAuto"}],"exceptions":[],
             "comparison":{"targetMetric":"check","metrics":[{"checkId":"check","direction":"higher_is_better","method":"difference_in_mean_run_pass_rates",
             "uncertainty":"hoeffding","confidence":0.95,"minimumEffect":0.05,"minimumSample":1,"minimumCoverage":1.0,"provisional":false}],
             "caseProjects":catalog}
            }}),resources:json!(resources),applicability:vec![],approval_id:None,
            created_at_ms:1,decided_at_ms:Some(1),confined_project:None};
        tx.instructions().insert_instruction_revision(&revision)?;
        item.latest_revision=1;
        item.active_revision=Some(1);
        item.version+=1;
        tx.instructions().update_instruction_item(&item)?;
        measurement::resolve(&item,&revision)?.unwrap().measurement.binding()
    })
}

fn is_completed_turn(response: &ManagedResponse) -> bool {
    match response {
        ManagedResponse::Text { text } => text == "completed turn",
        ManagedResponse::Turn { turn } => {
            turn.frames
                .iter()
                .filter_map(|f| {
                    if let devworks_engine::providers::managed_turn::ManagedFrame::Text {
                        text,
                        ..
                    } = f
                    {
                        Some(text.as_str())
                    } else {
                        None
                    }
                })
                .collect::<String>()
                == "completed turn"
        }
        _ => false,
    }
}
