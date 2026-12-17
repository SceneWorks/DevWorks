#[path = "optimization_tests.rs"]
mod optimization_tests;

use super::*;
use devworks_core::protocol::results::DomainDecision;
use devworks_core::services::evals::runs;
use devworks_core::services::jobs::{argument_schema, capability_id};
use devworks_engine::trials::{FrozenTrial, TrialCase};

const REVISION: u32 = 41;
const FINISH: &str = r#"{"answer":"complete"}"#;

fn seed_suite(f: &Fx, rubric_target: bool) {
    let source = json!({
        "source":"Scripted suite case",
        "capturedAtMs":T0,
        "task":"Report the expected one-word answer.",
        "files":{},
        "readOnly":true,
        "checksPass":true,
        "reviewApproved":true,
        "grade":{"expectedAnswer":"complete"}
    });
    let case: TrialCase = serde_json::from_value(source.clone()).unwrap();
    let frozen = FrozenTrial::freeze(case).unwrap();
    let resource = seed_text_in(f, "suite-case-artifact", None, &source.to_string(), true);
    let doc = seed_text_in(f, "suite-doc-artifact", None, "# Suite", true);
    let mut suite_source = json!({
        "checks":[{"id":"finish","ruleRef":"EVAL-10","measurement":"Proxy",
            "predicate":{"kind":"ToolSucceeded","operation":"skills.read"}}],
        "measures":[{"kind":"Role","name":"worker"}],
        "exceptions":[],
        "comparison":{
            "targetMetric":"finish",
            "metrics":[{"checkId":"finish","direction":"higher_is_better",
                "method":"difference_in_mean_run_pass_rates","uncertainty":"hoeffding",
                "confidence":0.95,"minimumEffect":0.1,"minimumSample":1,"minimumCoverage":1.0,"provisional":false}],
            "caseProjects":{"cases/finish.json":{"project":"project-b",
                "caseIdentity":frozen.case_identity(),"snapshot":frozen.identity(),"fixture":frozen.fixture_digest(),
                "checkId":"finish","scorerDigest":frozen.measurement_digest(&id("finish"))}}
        }
    });
    let mut resources = vec![json!({
        "path":"cases/finish.json","artifact":resource,
        "sha256":resource["sha256"],"byteCount":resource["byteLength"],"executable":false
    })];
    if rubric_target {
        let rubric = json!({
            "id":"quality","revision":"1","rule_reference":"EVAL-10","measurement":"Proxy",
            "instructions":"Check whether each output gives the expected one-word answer.",
            "judge":{"model":"watch-model","max_tokens":128,"temperature":null,"votes":3}
        });
        let rubric = seed_text_in(f, "suite-rubric-artifact", None, &rubric.to_string(), true);
        resources.push(json!({
            "path":"rubrics/quality.json","artifact":rubric,"sha256":rubric["sha256"],
            "byteCount":rubric["byteLength"],"executable":false
        }));
        let comparison = &mut suite_source["comparison"];
        comparison["targetMetric"] = json!("quality");
        let mut metric = comparison["metrics"][0].clone();
        metric["checkId"] = json!("quality");
        // This fixture casts live scripted ballots, with no prior human calibration.
        metric["source"] = json!({"kind":"calibrated_rubric","configuration":"d".repeat(64)});
        comparison["metrics"].as_array_mut().unwrap().push(metric);
    }
    insert_approved_suite(f, doc, suite_source, resources);
}

fn insert_approved_suite(f: &Fx, doc: Value, suite_source: Value, resources: Vec<Value>) {
    insert_named_suite(f, "paid-suite", doc, suite_source, resources);
}

fn insert_named_suite(f: &Fx, name: &str, doc: Value, suite_source: Value, resources: Vec<Value>) {
    let root = f.h.root.to_string_lossy().into_owned();
    let source_path = f.h.root.join(name).to_string_lossy().into_owned();
    let (title, digest) = if name == "paid-suite" {
        ("Paid fixture".to_owned(), "a".repeat(64))
    } else {
        (name.to_owned(), doc["sha256"].as_str().unwrap().to_owned())
    };
    let suite = id(name);
    f.tx(move |_, tx| {
        let mut item = StoredInstructionItem {
            id: suite.clone(),
            kind: InstructionKind::Suite,
            name: title,
            scope: ConfigScope::Workspace,
            origin: InstructionOrigin::Harness,
            root_path: Some(root),
            source_path: Some(source_path),
            latest_revision: 0,
            active_revision: None,
            enabled: true,
            materialized_digest: None,
            observed_digest: None,
            present: true,
            version: 1,
            created_at_ms: T0,
            updated_at_ms: T0,
            confined_project: None,
        };
        tx.instructions().insert_instruction_item(&item)?;
        tx.instructions()
            .insert_instruction_revision(&StoredInstructionRevision {
                instruction_id: suite,
                revision: 1,
                content: doc,
                content_digest: digest,
                state: InstructionRevisionState::Approved,
                author: ActorId(id("user-a")),
                origin: json!({"kind":"HumanSaved","suite":suite_source}),
                resources: json!(resources),
                applicability: vec![],
                approval_id: None,
                created_at_ms: T0,
                decided_at_ms: Some(T0),
                confined_project: None,
            })?;
        item.latest_revision = 1;
        item.active_revision = Some(1);
        item.version = 2;
        tx.instructions().update_instruction_item(&item)
    });
}

fn native_suite_ports(f: &Fx, wire: Arc<dyn StreamingHttp>) -> Composition {
    let mut ports = job_ports(f, wire);
    // The scripted provider reports uncached input separately from output.
    ports
        .config
        .providers
        .as_mut()
        .unwrap()
        .usage_semantics
        .insert(
            "watch-model".into(),
            devworks_core::services::usage::meter::InputSemantics::Disjoint,
        );
    ports.process_host = Arc::new(devworks_adapters::process::NativeProcessHost);
    ports.git = Some(devworks_engine::git::GitComposition {
        config: devworks_core::services::git::GitConfig {
            filesystem: Some(Arc::new(devworks_adapters::fs::NativeFilesystem::new())),
            transport: Some(Arc::new(
                devworks_adapters::git_transport::NativeGitTransportFiles,
            )),
            ..Default::default()
        },
        github_http: None,
    });
    ports
}

fn query(f: &Fx, app: &devworks_engine::Runtime, operation: &str, mut body: Value) -> Value {
    body["kind"] = json!(operation);
    let frame = json!({"protocol":PROTOCOL,"mode":"Query","queryId":"eval-query","schemaRevision":REVISION,"body":body});
    let reply = serde_json::to_value(
        app.query(&f.user, operation, frame.to_string().as_bytes())
            .unwrap(),
    )
    .unwrap();
    assert!(reply["result"]["value"].is_object(), "{reply}");
    reply["result"]["value"].clone()
}

async fn wait_eval(f: &Fx, app: &devworks_engine::Runtime, run: &Id) -> Value {
    within("suite terminal result", wait_suite_terminal(f, app, run)).await
}

pub(crate) async fn wait_suite_terminal(f: &Fx, app: &devworks_engine::Runtime, run: &Id) -> Value {
    loop {
        let current = query(
            f,
            app,
            runs::READ,
            json!({"projectId":"project-a","runId":run}),
        );
        if !matches!(current["state"].as_str(), Some("Queued" | "Running")) {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

fn stage_role_proposal(
    f: &Fx,
    app: &devworks_engine::Runtime,
    request_key: &str,
    new_text: &str,
) -> Value {
    let role = AgentRole::Worker;
    let key = role.instructions_key();
    let entries = json!([{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key)
            .unwrap().schema_ref(),"value":new_text}}]);
    let content = devworks_core::fingerprint::canonical_digest(&entries).unwrap();
    let layer = read(&*f.store, |r| {
        devworks_core::settings::model::current_layer(r.configuration(), &ConfigScope::Workspace)
    });
    let proposal = job_command(
        f,
        app,
        "approvals.propose",
        request_key,
        3,
        json!({
            "scope":{"kind":"Workspace"},"operationKind":"settings.configure",
            "target":{"id":"workspace","revision":layer.revision.to_string()},"contentDigest":content,
            "summary":"Review worker instructions","payload":{"kind":"Settings","entries":entries}
        }),
    );
    proposal["id"].clone()
}

pub(crate) async fn wait_proposal_run(f: &Fx, proposal_id: &Value, expected_trials: &str) -> Id {
    within("proposal run estimate persisted", async {
        loop {
            let expected = proposal_id.clone();
            let event = read(&*f.store, |r| {
                Ok(r.history()
                    .page(&EventFilter::All, 0, 500)?
                    .events
                    .into_iter()
                    .find(|event| {
                        event.kind == "EvalSuiteRunEstimated"
                            && event.payload["trigger"]["proposalId"] == expected
                    }))
            });
            if let Some(event) = event {
                assert_eq!(event.payload["estimate"]["expectedTrials"], expected_trials);
                break id(event.payload["runId"].as_str().unwrap());
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
}

#[test]
fn suite_run_pauses_at_the_cap_and_schedule_reports_the_same_cost_without_a_cap() {
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_paid_model(&f);
    seed_suite(&f, false);
    let mut quoted_price = read(&*f.store, |read| {
        read.usage().price_override(&id("watch-model"))
    })
    .unwrap();
    let release_end = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let release_paid = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let wire = JobWire::new(vec![
        Answer::PaidWithheldEnd(r#"{"answer":"outside acceptance"}"#, release_end.clone()),
        Answer::Paid(FINISH),
        Answer::Paid(FINISH),
        Answer::Paid(FINISH),
        Answer::PaidAfter(FINISH, release_paid.clone()),
        Answer::Refuse,
        Answer::Block,
        Answer::Paid(FINISH),
    ]);
    runtime().block_on(async {
        let app = boot(native_suite_ports(&f, wire.clone())).await.unwrap();
        let args = json!({"projectId":"project-a","suiteId":"paid-suite","suiteRevision":"1",
            "modelId":"watch-model","repetitions":"2","maxTokens":"128"});
        let mut estimate_args = args.clone();
        estimate_args["limitMicroUsd"] = json!("128");
        let estimate = query(&f, &app, runs::ESTIMATE, estimate_args.clone());
        assert_eq!(estimate["expectedTrials"], "2", "{estimate}");
        assert_eq!(estimate["monetaryComplete"], true, "{estimate}");
        assert!(wire.requests().is_empty());
        estimate_args["expectedEstimate"] = estimate["fingerprint"].clone();
        estimate_args["kind"] = json!(runs::START);
        let command = json!({"protocol":PROTOCOL,"mode":"Command","requestKey":"suite-test",
            "schemaRevision":REVISION,"body":estimate_args});
        let run = match app
            .command(&f.user, runs::START, command.to_string().as_bytes())
            .unwrap()
        {
            CommandReply::Recorded { receipt, .. } => match receipt.decision {
                DomainDecision::Accepted { operation_id } => operation_id.0,
                other => panic!("suite command decision {other:?}"),
            },
            other => panic!("suite command reply {other:?}"),
        };
        let manual_run_id = run.clone();
        within("in-flight trial has reported usage at the cap", async {
            while query(&f, &app, runs::READ, json!({"projectId":"project-a","runId":run}))
                ["usage"]["estimatedMicroUsd"] != "128"
            {
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }).await;
        let cancellation = app.accounting().tick().await.unwrap();
        release_end.store(true, Ordering::SeqCst);
        let manual = wait_eval(&f, &app, &run).await;
        assert_eq!(manual["state"], "Paused", "{manual}, {cancellation:?}, {:?}", wire.requests());
        assert_eq!(cancellation.cancelled, 0, "{cancellation:?}");
        assert_eq!(manual["usage"]["attempts"], "1", "{manual}");
        assert_eq!(manual["usage"]["estimatedMicroUsd"], "128", "{manual}");
        assert_eq!(manual["usage"]["monetaryIncompleteAttempts"], "0", "{manual}");
        assert_eq!(manual["trialIds"].as_array().unwrap().len(), 1, "{manual}");
        let evidence = query(
            &f, &app, "evals.suite_run_evidence",
            json!({"projectId":"project-a","runId":manual_run_id,"evidenceKind":"Trial","evidenceId":manual["trialIds"][0]}),
        );
        assert_eq!(evidence["kind"], "Trial", "{evidence}");
        assert_eq!(evidence["outcome"], "failed", "{evidence}");
        assert_eq!(evidence["checkId"], "finish", "{evidence}");
        assert_eq!(evidence["score"], 0.0, "{evidence}");
        assert!(!evidence["stepIds"].as_array().unwrap().is_empty());
        assert!(!evidence.to_string().contains("outside acceptance"), "{evidence}");


        let costs = app.evals().trial_economics(&f.user, serde_json::from_value(json!({
            "projectId":"project-a","runId":manual_run_id,"evidenceKind":"Trial","evidenceId":manual["trialIds"][0]
        })).unwrap()).await.unwrap();
        assert_eq!(costs["totals"]["calls"], 1, "{costs}");
        assert_eq!(costs["totals"]["pricedMicroUsd"], 128, "{costs}");
        assert!(costs["totals"]["elapsedMs"].is_u64(), "{costs}");
        assert!(costs["economics"]["costPerSuccessMicroUsd"].is_null());
        assert!(!costs.to_string().contains("outside acceptance"));

        let schema = argument_schema(
            runs::SCHEDULE,
            devworks_core::registry::SchemaRevision(REVISION),
        )
        .unwrap();
        let job = job_command(
            &f,
            &app,
            "jobs.create",
            "suite-job",
            3,
            json!({
                "scope":{"kind":"Project","projectId":"project-a"},"title":"Run suite periodically",
                "schedule":{"kind":"Interval","seconds":"3600"},"enabled":true,
                "definition":{"kind":"Native","capabilityId":capability_id(runs::SCHEDULE),
                    "arguments":{"schema":schema,"value":args}}
            }),
        );
        let job = id(job["id"].as_str().unwrap());
        f.h.advance(3_600_000 + 1_000);
        let run = within("scheduled suite occurrence", async {
            loop {
                let _ = app.scheduler().tick().await;
                if let Some(run) = read(&*f.store, |r| Ok(r.jobs().job_runs(&job, None, 1)?.pop()))
                {
                    break run.id;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await;
        let first_occurrence = run.clone();
        let finished = wait_run(&f, &app, &run, terminal).await;
        assert_eq!(finished.status, "Succeeded", "{finished:?}");
        let scheduled = wait_eval(&f, &app, &finished.inner_operation_id.unwrap().0).await;
        assert_eq!(scheduled["state"], "Complete", "{scheduled}");
        let history = query(
            &f, &app, "evals.suite_run_history",
            json!({"projectId":"project-a","suiteId":"paid-suite","suiteRevision":"1","page":{"limit":1}}),
        );
        assert_eq!(history["items"][0]["id"], scheduled["id"], "{history}");
        assert_eq!(history["items"][0]["trialPassed"], "2", "{history}");
        let older = query(
            &f, &app, "evals.suite_run_history",
            json!({"projectId":"project-a","suiteId":"paid-suite","suiteRevision":"1","page":{"limit":1,"cursor":history["nextCursor"]}}),
        );
        assert_eq!(older["items"][0]["id"], manual["id"], "{older}");
        assert_eq!(older["items"][0]["trialFailed"], "1", "{older}");
        assert_eq!(older["items"][0]["expectedTrials"], "2", "{older}");
        assert!(!older["hasMore"].as_bool().unwrap());
        assert_eq!(query(&f, &app, "evals.suite_run_history",
                json!({"projectId":"project-a","suiteId":"paid-suite","suiteRevision":"2","page":{"limit":1}}))["items"], json!([]));
        let foreign = json!({
            "protocol":PROTOCOL, "mode":"Query", "queryId":"foreign-suite-evidence", "schemaRevision":REVISION,
            "body":{"kind":"evals.suite_run_evidence","projectId":"project-a","runId":manual_run_id,
                "evidenceKind":"Trial","evidenceId":scheduled["trialIds"][0]},
        });
        assert_ne!(manual["trialIds"][0], scheduled["trialIds"][0]);
        let foreign = app.query(&f.user, "evals.suite_run_evidence", foreign.to_string().as_bytes()).unwrap();
        assert!(matches!(foreign, devworks_core::protocol::results::DomainQueryReply::Rejected { fault, .. }
            if fault.code == devworks_core::protocol::DomainErrorCode::NotFound));

        assert_eq!(
            scheduled["trigger"],
            json!({"kind":"Scheduled","jobRunId":run})
        );
        assert_eq!(
            scheduled["usage"]["estimatedMicroUsd"], "256",
            "{scheduled}"
        );
        assert!(scheduled.get("limitMicroUsd").is_none(), "{scheduled}");
        let attempts = read(&*f.store, |r| {
            r.usage().inference_attempts(
                &UsageAttemptFilter {
                    job_run_id: Some(run),
                    ..Default::default()
                },
                None,
                10,
            )
        });
        assert_eq!(attempts.len(), 2);
        assert_eq!(wire.requests().len(), 3);
        let policy_query = json!({"projectId":"project-a","suiteId":"paid-suite"});
        assert_eq!(query(&f, &app, runs::POLICY, policy_query.clone()), json!({"revision":"1"}));
        let policy = job_command(&f, &app, runs::CONFIGURE, "proposal-suite-policy", REVISION, json!({
            "projectId":"project-a","suiteId":"paid-suite","expectedRevision":"1","enabled":true,
            "autoRunProposals":true,"modelId":"watch-model","repetitions":"1","maxTokens":"128","limitMicroUsd":"128"
        }));
        assert_eq!(policy["revision"], "2");
        assert_eq!(query(&f, &app, runs::POLICY, policy_query), json!({"revision":"2","policy":policy}));
        let proposal_id = stage_role_proposal(&f, &app, "suite-settings-proposal",
            "Review the approved case fixture and then report the answer.");
        let linked_run = wait_proposal_run(&f, &proposal_id, "2").await;
        let proposed = wait_eval(&f, &app, &linked_run).await;
        assert_eq!(proposed["state"], "Paused", "{proposed}");
        assert_eq!(proposed["trigger"]["proposalId"], proposal_id);
        assert_eq!(proposed["usage"]["estimatedMicroUsd"], "128", "{proposed}");
        assert_eq!(wire.requests().len(), 4);

        job_command(&f, &app, runs::CONFIGURE, "proposal-untracked-policy", REVISION, json!({
            "projectId":"project-a","suiteId":"paid-suite","expectedRevision":"2","enabled":true,
            "autoRunProposals":true,"modelId":"watch-model","repetitions":"1","maxTokens":"128","limitMicroUsd":"256"
        }));
        let proposal_id = stage_role_proposal(&f, &app, "suite-settings-untracked",
            "Use the approved fixture, review its content, and report the answer.");
        let run = wait_proposal_run(&f, &proposal_id, "2").await;
        within("priced proposal baseline sent", async {
            while wire.requests().len() < 5 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await;
        let started = query(&f, &app, runs::READ, json!({"projectId":"project-a","runId":run}));
        assert_eq!(started["estimate"]["monetaryComplete"], true);
        f.tx(|_, tx| tx.usage().put_price_override(&StoredPriceOverride {
            model_id: id("watch-model"), revision: 3, mode: "Clear".into(), tariffs: Vec::new(),
            updated_by: ActorId(id("user-a")), updated_at_ms: T0,
        }, 2));
        release_paid.store(true, Ordering::SeqCst);
        let paused = wait_eval(&f, &app, &run).await;
        assert_eq!(paused["state"], "Paused", "{paused}");
        assert!(paused["detail"].as_str().unwrap().contains("complete price"), "{paused}");
        assert_eq!(paused["usage"]["attempts"], "1", "{paused}");
        assert_eq!(paused["usage"]["estimatedMicroUsd"], "128", "{paused}");
        assert_eq!(paused["usage"]["reservedMicroUsd"], "0", "{paused}");
        assert_eq!(wire.requests().len(), 5);

        job_command(&f, &app, runs::CONFIGURE, "proposal-missing-model-policy", REVISION, json!({
            "projectId":"project-a","suiteId":"paid-suite","expectedRevision":"3","enabled":true,
            "autoRunProposals":true,"modelId":"missing-model","repetitions":"1","maxTokens":"128","limitMicroUsd":"256"
        }));
        let proposal_id = stage_role_proposal(&f, &app, "suite-settings-missing",
            "Review this suite fixture using the proposed instruction without a current model.");
        let run = wait_proposal_run(&f, &proposal_id, "2").await;
        let unavailable = wait_eval(&f, &app, &run).await;
        assert_eq!(unavailable["state"], "Unavailable", "{unavailable}");
        assert_eq!(unavailable["trigger"]["proposalId"], proposal_id);
        assert_eq!(unavailable["usage"]["attempts"], "0");
        assert!(unavailable["detail"].as_str().unwrap().contains("model is unavailable"), "{unavailable}");
        assert_eq!(wire.requests().len(), 5);

        let mut args = json!({"projectId":"project-a","suiteId":"paid-suite","suiteRevision":"1",
            "modelId":"watch-model","repetitions":"1","maxTokens":"128"});
        let estimate = query(&f, &app, runs::ESTIMATE, args.clone());
        args["expectedEstimate"] = estimate["fingerprint"].clone();
        args["kind"] = json!(runs::START);
        let frame = json!({"protocol":PROTOCOL,"mode":"Command","requestKey":"suite-refusal",
            "schemaRevision":REVISION,"body":args});
        let run = match app.command(&f.user, runs::START, frame.to_string().as_bytes()).unwrap() {
            CommandReply::Recorded { receipt, .. } => match receipt.decision {
                DomainDecision::Accepted { operation_id } => operation_id.0,
                other => panic!("suite refusal fixture command decision {other:?}"),
            },
            other => panic!("suite refusal fixture command reply {other:?}"),
        };
        let refused = wait_eval(&f, &app, &run).await;
        assert_eq!(refused["state"], "Unavailable", "{refused}");
        assert_eq!(refused["trialIds"].as_array().unwrap().len(), 1, "{refused}");
        assert!(refused["detail"].as_str().unwrap().contains("0 of 1"), "{refused}");
        assert_eq!(wire.requests().len(), 6);

        f.h.advance(3_600_000 + 1_000);
        let active = within("a second scheduled suite occurrence sends one request", async {
            loop {
                let _ = app.scheduler().tick().await;
                if wire.requests().len() == 7
                    && let Some(run) = read(&*f.store, |r| Ok(r.jobs().job_runs(&job, None, 1)?.pop()))
                    && run.id != first_occurrence
                    && run.inner_operation_id.is_some()
                {
                    break run;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }).await;
        let frame = json!({"protocol":PROTOCOL,"mode":"Command","requestKey":"suite-job-cancel",
            "schemaRevision":2,"body":{"kind":"jobs.cancel","jobId":active.job_id,"runId":active.id,
            "expectedRevision":active.revision.to_string()}});
        assert!(matches!(
            decision(&app.command(&f.user, "jobs.cancel", frame.to_string().as_bytes()).unwrap()),
            DomainDecision::Accepted { .. }
        ));
        let stopped = wait_run(&f, &app, &active.id, terminal).await;
        assert_eq!(stopped.status, "Cancelled", "{stopped:?}");
        let cancelled = wait_eval(&f, &app, &active.inner_operation_id.unwrap().0).await;
        assert_eq!(cancelled["state"], "Cancelled", "{cancelled}");
        assert_eq!(cancelled["trigger"]["jobRunId"], active.id.as_str());
        assert_eq!(cancelled["usage"]["attempts"], "1", "{cancelled}");
        assert_eq!(cancelled["usage"]["reservedMicroUsd"], "0", "{cancelled}");
        assert_eq!(wire.requests().len(), 7);

        quoted_price.revision = 4;
        f.tx(move |_, tx| tx.usage().put_price_override(&quoted_price, 3));
        job_command(&f, &app, runs::CONFIGURE, "suite-agent-policy", REVISION, json!({
            "projectId":"project-a","suiteId":"paid-suite","expectedRevision":"4","enabled":true,
            "autoRunProposals":false,"modelId":"watch-model","repetitions":"1","maxTokens":"128",
            "limitMicroUsd":"128"
        }));
        let actor = f.agent.clone().with_lineage(Some(ProjectId(id("project-a"))), None, None);
        let mut request = json!({"kind":runs::ESTIMATE,"projectId":"project-a","suiteId":"paid-suite",
            "suiteRevision":"1","modelId":"watch-model","repetitions":"1","maxTokens":"128",
            "limitMicroUsd":"128"});
        let frame = json!({"protocol":PROTOCOL,"mode":"Query","schemaRevision":REVISION,
            "queryId":"suite-agent-estimate","body":request});
        let quote = serde_json::to_value(app.query(
            &actor, runs::ESTIMATE, frame.to_string().as_bytes()
        ).unwrap()).unwrap();
        assert_eq!(quote["result"]["value"]["expectedTrials"], "1", "{quote}");
        request["kind"] = json!(runs::START);
        request["expectedEstimate"] = quote["result"]["value"]["fingerprint"].clone();
        let frame = json!({"protocol":PROTOCOL,"mode":"Command","schemaRevision":REVISION,
            "requestKey":"suite-agent-start","body":request});
        let started = app.command(&actor, runs::START, frame.to_string().as_bytes()).unwrap();
        let DomainDecision::Accepted { operation_id } = decision(&started) else {
            panic!("The agent's approved suite was rejected: {started:?}");
        };
        let completed = wait_eval(&f, &app, &operation_id.0).await;
        assert_eq!(completed["state"], "Complete", "{completed}");
        assert_eq!(completed["usage"]["attempts"], "1", "{completed}");
        assert_eq!(completed["usage"]["estimatedMicroUsd"], "128", "{completed}");
        assert_eq!(wire.requests().len(), 8);
        app.shutdown().await;
    });
}

#[test]
fn proposal_trial_receipts_bind_the_case_check_separately_from_the_rubric_target() {
    const BALLOT: &str = r#"[{"verdict":"pass","reason":"Contains the requested answer."},{"verdict":"pass","reason":"Contains the requested answer."}]"#;
    let _native_case = native_runtime_case();
    let f = Fx::new();
    seed_local_route(&f);
    seed_suite(&f, true);
    let wire = JobWire::new(vec![
        Answer::Text(FINISH),
        Answer::Text(FINISH),
        Answer::Text(BALLOT),
        Answer::Text(BALLOT),
        Answer::Text(BALLOT),
    ]);
    runtime().block_on(async {
        let app = boot(native_suite_ports(&f, wire.clone())).await.unwrap();
        job_command(
            &f, &app, runs::CONFIGURE, "mixed-check-suite-policy", REVISION, json!({
                "projectId":"project-a","suiteId":"paid-suite","expectedRevision":"1","enabled":true,
                "autoRunProposals":true,"modelId":"watch-model","repetitions":"1",
                "maxTokens":"128","limitMicroUsd":"4096"
            }),
        );
        let proposal = stage_role_proposal(
            &f, &app, "mixed-check-suite-proposal", "Return the answer using the approved fixture.",
        );
        let run = wait_proposal_run(&f, &proposal, "2").await;
        let operation = read(&*f.store, |db| db.operations().operation(&OperationId(run.clone())))
            .unwrap();
        assert!(operation.payload.get("proposalSeed").is_some());
        let completed = wait_eval(&f, &app, &run).await;
        assert_eq!(completed["state"], "Complete", "{completed}");
        assert_eq!(completed["trialIds"].as_array().unwrap().len(), 2, "{completed}");
        assert_eq!(completed["rubricRunIds"].as_array().unwrap().len(), 1, "{completed}");
        assert_eq!(wire.requests().len(), 5);
        for trial in completed["trialIds"].as_array().unwrap() {
            let receipt = query(
                &f, &app, "evals.suite_run_evidence",
                json!({"projectId":"project-a","runId":run,"evidenceKind":"Trial","evidenceId":trial}),
            );
            assert_eq!(receipt["checkId"], "finish", "{receipt}");
            assert_eq!(receipt["outcome"], "passed", "{receipt}");
        }

        let judges = app.evals().trial_economics(&f.user, serde_json::from_value(json!({
            "projectId":"project-a","runId":run,"evidenceKind":"Rubric","evidenceId":completed["rubricRunIds"][0]
        })).unwrap()).await.unwrap();
        assert_eq!(judges["totals"]["calls"], 3, "{judges}");
        assert!(judges["economics"]["actorMicroUsd"].is_null());
        assert!(judges["economics"]["optimizationMicroUsd"].is_null());
        assert_eq!(judges["rubric"]["instances"][0]["votes"].as_array().unwrap().len(),3);
        assert_eq!(judges["totals"]["priceBasis"], "LocalFree", "{judges}");
        assert_eq!(judges["economics"]["judgingMicroUsd"], 0, "{judges}");
        assert!(judges["attempts"].as_array().unwrap().iter().all(|a| a["expense"]=="judge" && a["isLocal"]==true));
        assert!(judges["totals"]["inputTokens"].is_null());

        let inspect = json!({
            "protocol":PROTOCOL,"mode":"Query","queryId":"mixed-check-suite-review",
            "schemaRevision":3,"body":{"kind":"approvals.inspect","proposalId":proposal}
        });
        let review = serde_json::to_value(
            app.query(&f.user, "approvals.inspect", inspect.to_string().as_bytes()).unwrap()
        ).unwrap();
        let comparison = &review["result"]["value"]["reviewedContent"]["evaluation"]["subjects"][0]["suites"][0]["comparison"];
        assert_eq!(comparison["targetMetric"], "quality", "{review}");
        let deterministic = comparison["metrics"].as_array().unwrap().iter()
            .find(|metric| metric["metric"] == "finish").unwrap();
        assert_eq!(deterministic["baselineRuns"], 1, "{comparison}");
        assert_eq!(deterministic["candidateRuns"], 1, "{comparison}");
        assert_eq!(deterministic["baselineCoverage"]["graded"], "1", "{comparison}");
        assert_eq!(deterministic["candidateCoverage"]["graded"], "1", "{comparison}");
        app.shutdown().await;
    });
}
