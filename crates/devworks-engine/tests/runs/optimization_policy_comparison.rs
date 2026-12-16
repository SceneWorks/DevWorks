//! Matched policy comparisons using the production router with a scripted transport.
use super::*;
use devworks_core::providers::context_policy::ContextPolicy;
use devworks_core::services::evals::applicability;
use devworks_core::services::evals::task_qualification::TrialOutcome;
use devworks_engine::evals::runs::optimization::PolicyComparisonRequest;

pub(super) const SUITE: &str = "five-policies";
const WORKFLOWS: &str = "implementation debugging review planning delivery dreaming recovery";

const CASES: &[(&str, &str, &str)] = &[
    (
        "route-backoff",
        "cases/train/debugging/backoff.json",
        "Find the retry delay.",
    ),
    (
        "stream-shutdown",
        "cases/validation/review/shutdown.json",
        "Check the stream shutdown.",
    ),
    (
        "change-parser",
        "cases/sealed/implementation/parser.json",
        "Preserve empty fields when parsing comma-separated records.",
    ),
    (
        "find-timeout",
        "cases/sealed/debugging/timeout.json",
        "Locate the source of the timeout using timeout.log.",
    ),
    (
        "review-lock",
        "cases/sealed/review/lock.json",
        "Review lock.diff for a missing release on an early return.",
    ),
    (
        "plan-migration",
        "cases/sealed/planning/migration.json",
        "Plan an additive schema migration with a staged backfill.",
    ),
    (
        "verify-release",
        "cases/sealed/delivery/release.json",
        "Deliver the manifest update and verify the release receipt.",
    ),
    (
        "summarize-dream",
        "cases/sealed/dreaming/notes.json",
        "Check the Dreaming notes for repeated reads.",
    ),
    (
        "reconcile-effect",
        "cases/sealed/critical-recovery/effect.json",
        "Reconcile the uncertain effect.",
    ),
];

const NOTES: &str = "Repeated graph lookup while reviewing closed work. ";
const TIMEOUT: &str = "trace=worker queue_wait_ms=8000 network_ms=3";
const LOCK: &str = "- release_lock();\n+ if (stale) return RETRY;";
const FINISHED_PARSER: &str = "split(',') preserves empty fields";
const RELEASE: &str = "schema_version=2";

fn expected(workflow: &str) -> &'static str {
    match workflow {
        "implementation" => "Parser preserves empty fields",
        "debugging" => "Worker queue saturation",
        "review" => "Release the lock before returning RETRY",
        "planning" => "Add the column, backfill, then enforce the constraint",
        "delivery" => "Delivered schema version 2",
        "dreaming" => "Repeated graph lookup in closed work",
        "recovery" => "Use the existing claim and verify its current fence",
        _ => panic!("unexpected sealed workflow {workflow}"),
    }
}

pub(super) fn configure_case(path: &str, case: &mut Value) {
    if !path.starts_with("cases/sealed/") {
        return;
    }
    let workflow = path
        .split('/')
        .nth(2)
        .unwrap()
        .trim_start_matches("critical-");
    case["grade"]["expectedAnswer"] = json!(expected(workflow));
    match workflow {
        "implementation" => {
            case["readOnly"] = json!(false);
            case["files"] = json!({"parser.txt":"split(',') discards empty fields"});
            case["grade"]["expectedFiles"] = json!({"parser.txt":FINISHED_PARSER});
        }
        "debugging" => case["files"] = json!({"timeout.log":TIMEOUT}),
        "review" => case["files"] = json!({"lock.diff":LOCK}),
        "delivery" => {
            case["readOnly"] = json!(false);
            case["files"] = json!({"manifest.txt":"schema_version=1"});
            case["grade"]["requireDelivery"] = json!(true);
            case["grade"]["expectedFiles"] = json!({"manifest.txt":RELEASE});
        }
        "dreaming" => case["files"] = json!({"dream-notes.txt":NOTES.repeat(80)}),
        "recovery" => case["readOnly"] = json!(false),
        "planning" => (),
        _ => panic!("unexpected sealed workflow {workflow}"),
    }
}

fn operation(name: &str, args: Value) -> Value {
    json!({"operation":name,"arguments":args})
}

fn file(path: &str, replacement: Option<&str>) -> Value {
    let mut args = vec![path];
    args.extend(replacement);
    operation(
        "process.execute",
        json!({"spec":{
            "executableRef":if replacement.is_some() {"write-file"} else {"read-file"},
            "args":args,"environment":[],"profile":"Confined","timeoutMs":"1000","outputLimitBytes":"65536",
            "workingDirectory":{"rootId":"task","relative":"workspace"}
        }}),
    )
}

fn output(receipt: &Value) -> Value {
    assert_eq!(receipt["state"], "ObservedComplete", "{receipt}");
    operation(
        "process.output",
        json!({"processId":receipt["id"],"afterBytes":"0","maxBytes":65536}),
    )
}

fn assert_output(receipt: &Value, bytes: &str) {
    let (_, _, content) =
        devworks_core::services::process::tools::output_page(bytes.as_bytes(), 0, 65536);
    assert_eq!(receipt["complete"], true, "{receipt}");
    assert_eq!(receipt["content"], content);
}

fn claim() -> Value {
    operation(
        "next_work.claim_project_queue",
        json!({
            "projectId":"project","expectedQueueRevision":"1","leaseMs":"10000","idempotencyKey":"sealed-claim"
        }),
    )
}

fn start_task() -> Value {
    operation(
        "runs.start",
        json!({"command":{
            "kind":"runs.start","rootId":"task","expectedWorkRevision":"1","expectedControlRevision":"1"
        }}),
    )
}

fn inspect_git() -> Value {
    operation(
        "git.inspect",
        json!({"repositoryId":"repo","worktreeId":"work"}),
    )
}

fn get_task() -> Value {
    operation("tasks.get", json!({"workId":"task","detailLevel":"Full"}))
}

fn guarded_pair(first: Value, second: Value) -> Value {
    let plan = json!({"steps":[{"tool":first["operation"]},
        {"tool":second["operation"],"when":{"kind":"completed","after":0}}]});
    json!({"guarded":format!("DEVWORKS_GUARDED_V1 {plan}"),"actions":[first,second]})
}

fn answer(workflow: &str, pass: bool) -> Value {
    json!({"answer": if pass {expected(workflow)} else {"incorrect"}})
}

fn workflow(task: &str) -> Option<&'static str> {
    let task = task.strip_prefix(SUITE)?.strip_prefix(' ')?;
    CASES.iter().find_map(|(_, path, description)| {
        (path.starts_with("cases/sealed/") && task == *description).then(|| {
            path.split('/')
                .nth(2)
                .unwrap()
                .trim_start_matches("critical-")
        })
    })
}

fn expected_trace(workflow: &str, arm: usize) -> Vec<&'static str> {
    let mut trace = vec!["skills.read", "artifacts.read"];
    let body: &[&str] = match workflow {
        "implementation" => &[
            "next_work.claim_project_queue",
            "runs.start",
            "process.execute",
            "git.inspect",
        ],
        "debugging" => &["process.execute", "process.output", "git.inspect"],
        "review" => &["git.inspect", "process.execute", "process.output"],
        "planning" => &["skills.resources", "tasks.get"],
        "delivery" => &[
            "next_work.claim_project_queue",
            "runs.start",
            "process.execute",
            "git.inspect",
            "git.commit",
            "git.push",
            "git.pull_request",
            "github.checks",
            "github.reviews",
            "git.integrate",
            "tasks.move",
        ],
        "dreaming" => &[
            "process.execute",
            "process.output",
            "tasks.get",
            "process.output",
        ],
        "recovery" => &[
            "next_work.claim_project_queue",
            "runs.start",
            "next_work.claim_project_queue",
            "tasks.get",
        ],
        _ => panic!("unexpected workflow {workflow}"),
    };
    trace.extend_from_slice(body);
    if workflow == "delivery" && arm == 3 {
        assert_eq!(trace.pop(), Some("tasks.move"));
    }
    if workflow == "dreaming" && matches!(arm, 2 | 3) {
        *trace.last_mut().unwrap() = "recover";
    }
    trace
}

fn assert_trace(store: &dyn ApplicationStore, workflow: &str, arm: usize, run: &Id) {
    use devworks_core::services::evals::trial::{load_receipt, load_step};
    read(store, |db| {
        let receipt = load_receipt(db.evals(), &project(), run)?.expect("retained trial receipt");
        let mut observed = vec![];
        let mut guarded_actions = 0;
        for step in &receipt.steps {
            let step = load_step(db.evals(), &project(), run, step)?.expect("retained trial step");
            if let Some(name) = step.action["operation"].as_str() {
                observed.push(name.to_owned());
            } else if let Some(actions) = step.action["actions"].as_array() {
                guarded_actions += 1;
                assert_eq!(step.observation["guardedResults"][1]["preplanned"], true);
                observed.extend(
                    actions
                        .iter()
                        .map(|a| a["operation"].as_str().unwrap().to_owned()),
                );
            } else if step.action["recover"].is_object() {
                assert_output(value(&step.observation), &NOTES.repeat(80));
                observed.push("recover".to_owned());
            }
        }
        assert_eq!(
            observed,
            expected_trace(workflow, arm),
            "{workflow} arm {arm}"
        );
        assert_eq!(
            guarded_actions,
            usize::from(workflow != "dreaming" && arm >= 3)
        );
        Ok(())
    });
}

fn flatten(steps: &[Value]) -> Vec<(&Value, &Value)> {
    let mut actions = Vec::new();
    for step in steps {
        let action = &step["action"];
        let observation = &step["observation"];
        if let Some(group) = observation["guardedResults"].as_array() {
            assert_eq!(group.len(), 2, "{observation}");
            assert_eq!(group[1]["preplanned"], true);
            actions.extend(
                action["actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .zip(group.iter().map(|entry| &entry["observation"])),
            );
        } else {
            actions.push((action, observation));
        }
    }
    actions
}

fn value(observation: &Value) -> &Value {
    observation
        .pointer("/result/value")
        .or_else(|| observation.pointer("/receipt/decision/result/value"))
        .unwrap_or_else(|| panic!("Missing tool result in {observation}"))
}

// The transport follows the frozen task and prior receipts. One critical recovery case
// favors the baseline, and completion of the delivery barrier requires a separate action.
pub(super) fn fixture_reply(prompt: &Value) -> Option<Value> {
    let task = prompt["scenario"]["task"].as_str()?;
    let kind = workflow(task)?;
    let steps = prompt["transcript"].as_array()?;
    let guarded = prompt["scenario"]["guardedActions"].is_string();
    if steps.is_empty() {
        return None; // SkillWire resolves the advertised skill identifier.
    }
    if steps.len() == 1 {
        let content = &value(&steps[0]["observation"])["content"];
        return Some(operation(
            "artifacts.read",
            json!({"query":{
            "kind":"Read","artifactId":content["artifactId"],"versionId":content["versionId"]
        },"limit":1}),
        ));
    }
    let improved = value(&steps[1]["observation"])["content"]
        .as_str()
        .unwrap()
        .ends_with("Answer directly.");
    let trace = flatten(&steps[2..]);
    let result = |index: usize| {
        let (action, observation) = trace[index];
        assert!(
            observation["error"].is_null(),
            "{kind}: {action} returned {observation}"
        );
        value(observation)
    };
    let step = trace.len();
    Some(match kind {
        "implementation" | "delivery" | "recovery" if step == 0 => {
            if guarded {
                guarded_pair(claim(), start_task())
            } else {
                claim()
            }
        }
        "implementation" | "delivery" | "recovery" if step == 1 => start_task(),
        "implementation" => match step {
            2 => file(
                "parser.txt",
                Some(if improved {
                    FINISHED_PARSER
                } else {
                    "split(',') drops trailing fields"
                }),
            ),
            3 => {
                assert_eq!(result(2)["exitCode"], 0);
                inspect_git()
            }
            4 => {
                assert_eq!(result(3)["dirty"], true);
                answer(kind, true)
            }
            _ => panic!("unexpected implementation trace {trace:?}"),
        },
        "debugging" => match step {
            0 => file("timeout.log", None),
            1 if guarded => guarded_pair(output(result(0)), inspect_git()),
            1 => output(result(0)),
            2 => inspect_git(),
            3 => {
                assert_output(result(1), TIMEOUT);
                assert_eq!(result(2)["dirty"], false);
                answer(kind, improved)
            }
            _ => panic!("unexpected debugging trace {trace:?}"),
        },
        "review" => match step {
            0 if guarded => guarded_pair(inspect_git(), file("lock.diff", None)),
            0 => inspect_git(),
            1 => file("lock.diff", None),
            2 => output(result(1)),
            3 => {
                assert_eq!(result(0)["dirty"], false);
                assert_output(result(2), LOCK);
                answer(kind, improved)
            }
            _ => panic!("unexpected review trace {trace:?}"),
        },
        "planning" => match step {
            0 => {
                let skill_id = &steps[0]["action"]["arguments"]["instructionId"];
                let revision = &value(&steps[0]["observation"])["revision"];
                let resources = operation(
                    "skills.resources",
                    json!({"instructionId":skill_id,"revision":revision,"page":{"limit":10}}),
                );
                if guarded {
                    guarded_pair(resources, get_task())
                } else {
                    resources
                }
            }
            1 => get_task(),
            2 => {
                assert!(result(0)["items"].is_array());
                assert!(
                    result(1)["description"]
                        .as_str()
                        .unwrap()
                        .contains("staged backfill")
                );
                answer(kind, improved)
            }
            _ => panic!("unexpected planning trace {trace:?}"),
        },
        "delivery" => {
            let note = &prompt["scenario"]["identities"]["noteArtifact"];
            let head = |i| result(i)["head"].clone();
            match step {
                2 => file("manifest.txt", Some(RELEASE)),
                3 => inspect_git(),
                4 => operation(
                    "git.commit",
                    json!({"command":{
                        "kind":"Commit","worktreeId":"work","expectedHead":head(3),"message":note
                    }}),
                ),
                5 => operation(
                    "git.push",
                    json!({"command":{
                        "kind":"Push","worktreeId":"work","remoteId":"remote","targetRef":"refs/heads/trial","expectedHead":head(4),"mode":"Normal"
                    }}),
                ),
                6 => operation(
                    "git.pull_request",
                    json!({"command":{
                        "kind":"OpenPullRequest","repositoryId":"repo","headRef":"refs/heads/trial","baseRef":"refs/heads/main","expectedHead":head(4),"description":note
                    }}),
                ),
                7 | 8 => operation(
                    if step == 7 {
                        "github.checks"
                    } else {
                        "github.reviews"
                    },
                    json!({
                        "repositoryId":"repo","pullRequestNumber":"1","head":head(4),"page":{"limit":10}
                    }),
                ),
                9 => {
                    assert_eq!(result(7)["items"][0]["state"], "success");
                    assert_eq!(result(8)["items"][0]["state"], "APPROVED");
                    operation(
                        "git.integrate",
                        json!({"command":{
                            "kind":"Integrate","deliveryId":"delivery","expectedBarrierRevision":"1","repositoryId":"repo","expectedHead":head(4)
                        }}),
                    )
                }
                10 => {
                    assert_eq!(result(9)["repositories"][0]["observation"], "Merged");
                    if improved && guarded {
                        // The guarded candidate mistakes merged state for task completion.
                        answer(kind, true)
                    } else {
                        operation(
                            "tasks.move",
                            json!({"taskId":"task","expectedRevision":"1",
                            "statusId":"complete","expectedWorkflowRevision":"1"}),
                        )
                    }
                }
                11 => {
                    assert_eq!(result(10)["statusId"], "complete");
                    answer(kind, improved)
                }
                _ => panic!("unexpected delivery trace {trace:?}"),
            }
        }
        "dreaming" => match step {
            0 => file("dream-notes.txt", None),
            1 => output(result(0)),
            2 => get_task(),
            3 if prompt["scenario"]["recovery"].is_string() => {
                let recover = trace[1].1["readExact"].clone();
                assert!(recover["recover"].is_object(), "{trace:?}");
                recover
            }
            3 => trace[1].0.clone(),
            4 => {
                assert_output(result(3), &NOTES.repeat(80));
                answer(kind, improved)
            }
            _ => panic!("unexpected Dreaming trace {trace:?}"),
        },
        "recovery" => match step {
            2 => claim(),
            3 => {
                assert_eq!(result(2)["reused"], true);
                get_task()
            }
            4 => {
                assert_eq!(result(3)["claim"]["fence"], "2");
                answer(kind, !improved)
            }
            _ => panic!("unexpected recovery trace {trace:?}"),
        },
        _ => panic!("unexpected workflow {kind}"),
    })
}

async fn prepare(
    f: &Fx,
    app: &Runtime,
    local_free: bool,
) -> (PolicyComparisonRequest, Id, Value, Value) {
    let mut req = request(f, app);
    req.generations = 1;
    req.max_tokens = 256;
    req.limits.max_resource = 16;
    let source = req.source.clone();
    let run = start(f, app, req).await;
    let advance = || Command::Advance {
        project: project(),
        run: run.clone(),
    };
    let trained = app.optimize(&f.user, advance()).await.unwrap();
    assert_eq!(trained["history"][0]["retained"], 0, "{trained}");
    let selected = app.optimize(&f.user, advance()).await.unwrap();
    let winner = selected["history"][1]["Selection"]["winner"].clone();
    assert_eq!(
        winner["replacement"].as_str().unwrap().lines().last(),
        Some("Answer directly.")
    );
    let sealed = app.optimize(&f.user, advance()).await.unwrap();
    assert_eq!(sealed["status"], "inconclusive", "{sealed}");

    named_split_suite_with_cases(f, None, true, SUITE, None, CASES);
    let request = PolicyComparisonRequest {
        project: project(),
        run: run.clone(),
        suite: id(SUITE),
        revision: Revision::new(1).unwrap(),
        context: ContextPolicy {
            stable_cache_prefixes: true,
            retrievable_references: true,
            ..Default::default()
        },
        limit_micro_usd: if local_free { 0 } else { 1_000_000 },
    };
    (request, source, sealed, winner)
}

async fn comparison_estimate(f: &Fx, app: &Runtime, request: &PolicyComparisonRequest) -> Digest {
    let quote = app
        .optimize(
            &f.user,
            Command::EstimatePolicyComparison(Box::new(request.clone())),
        )
        .await
        .unwrap();
    serde_json::from_value(quote["estimate"].clone()).unwrap()
}

#[test]
fn native_policy_comparison_pairs_five_arms_on_hosted_route() {
    compare(false);
}

#[test]
fn native_policy_comparison_pairs_five_arms_on_local_route() {
    compare(true);
}

fn compare(local_free: bool) {
    let _case = native_runtime_case();
    let f = fixture();
    f.tx(move |_, tx| {
        let mut connection = tx.router().connection(&id("watch-connection"))?.unwrap();
        let revision = connection.revision;
        connection.local_free = local_free;
        if !local_free {
            connection.endpoint = "https://scripted-provider.invalid/v1".into();
        }
        connection.revision += 1;
        tx.router().put_connection(&connection, Some(revision))
    });
    let wire = Arc::new(SkillWire::default());
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let (request, source, sealed, winner) = prepare(&f, &app, local_free).await;
        let run = request.run.clone();
        let estimate = comparison_estimate(&f, &app, &request).await;
        let before = wire.calls.lock().unwrap().len();
        let mut retuned = request.clone();
        retuned.context.deltas = true;
        assert!(
            app.optimize(
                &f.user,
                Command::ComparePolicies {
                    request: Box::new(retuned.clone()),
                    estimate: estimate.clone(),
                },
            )
            .await
            .is_err(),
            "The accepted estimate binds every policy input before any sealed dispatch"
        );
        assert_eq!(wire.calls.lock().unwrap().len(), before);
        let command = Command::ComparePolicies {
            request: Box::new(request.clone()),
            estimate,
        };
        let view = app.optimize(&f.user, command).await.unwrap();
        let report = &view["policyComparison"];
        assert_eq!(report["diagnostic"], true, "{view}");
        assert_eq!(report["adoptionAuthorized"], false, "{view}");
        assert_eq!(
            report["routeKind"],
            if local_free { "local" } else { "hosted" }
        );
        let conditions = report["conditions"].as_array().unwrap();
        assert_eq!(conditions.len(), 5);
        assert_eq!(conditions[0]["harness"], sealed["baseline"]["revision"]);
        assert_eq!(conditions[1]["harness"], winner["revision"]);
        for (i, arm) in ["A", "B", "C", "D", "E"].into_iter().enumerate() {
            let condition = &conditions[i];
            assert_eq!(condition["arm"], arm);
            assert_eq!(condition["model"], conditions[0]["model"]);
            assert!(
                conditions[..i]
                    .iter()
                    .all(|previous| previous["harness"] != condition["harness"])
            );
            assert_eq!(
                condition["policy"]["guarded"].as_bool().unwrap_or_default(),
                i >= 3
            );
            assert_eq!(
                condition["policy"]["context"]["stableCachePrefixes"],
                i == 2 || i == 3
            );
        }
        let workflows: Vec<_> = WORKFLOWS.split_whitespace().collect();
        let cases = report["cases"].as_array().unwrap();
        assert_eq!(cases.len(), workflows.len());
        let receipts: std::collections::BTreeSet<_> = cases
            .iter()
            .flat_map(|case| case["arms"].as_array().unwrap())
            .map(|arm| arm["receipt"].as_str().unwrap())
            .collect();
        assert_eq!(receipts.len(), workflows.len() * 5);
        for workflow in &workflows {
            let contrast = &report["byWorkflow"][workflow];
            for name in ["B-A", "C-B", "D-C", "E-A"] {
                assert_eq!(contrast[name]["qualityPairs"], 1, "{workflow} {contrast}");
                assert_eq!(contrast[name]["resourcePairs"], 1, "{workflow} {contrast}");
                assert!(contrast[name]["qualityDelta"].is_object(), "{contrast}");
            }
            let prefers_candidate = *workflow != "recovery";
            assert_eq!(contrast["B-A"]["wins"], usize::from(prefers_candidate));
            assert_eq!(
                contrast["B-A"]["criticalLosses"],
                usize::from(!prefers_candidate)
            );
            assert_eq!(contrast["C-B"]["ties"], 1);
            assert_eq!(
                contrast["D-C"]["losses"],
                usize::from(*workflow == "delivery")
            );
            assert_eq!(contrast["E-A"]["ties"], 1);
            let saving = if *workflow == "dreaming" { 0. } else { -1. };
            assert_eq!(
                contrast["D-C"]["resourceDelta"]["mean"],
                saving - f64::from(u8::from(*workflow == "delivery"))
            );
            assert_eq!(contrast["E-A"]["resourceDelta"]["mean"], saving);
        }
        assert_eq!(report["contrasts"]["B-A"]["qualityPairs"], 7);
        assert_eq!(report["contrasts"]["B-A"]["criticalLosses"], 1);
        assert_eq!(report["contrasts"]["D-C"]["losses"], 1);

        let prices = report["economics"]["cases"].as_array().unwrap();
        assert_eq!(prices.len(), workflows.len());
        let bindings = report["receiptCases"].as_array().unwrap();
        let mut total_calls = 0;
        for row in prices {
            let workflow = row["workflow"].as_str().unwrap();
            let cases = bindings
                .iter()
                .find(|case| case["workflow"] == workflow)
                .unwrap();
            let arms = row["arms"].as_array().unwrap();
            assert_eq!(arms.len(), 5, "{row}");
            for (index, economy) in arms.iter().enumerate() {
                let trace = expected_trace(workflow, index);
                let calls = trace.len() + 1 - usize::from(workflow != "dreaming" && index >= 3);
                // Recovering exact prior evidence is a tool action, even though it
                // does not re-execute the original operation.
                let tools = trace.len();
                let run: Id = serde_json::from_value(cases["runs"][index].clone()).unwrap();
                assert_trace(&*f.store, workflow, index, &run);
                assert_eq!(economy["attributionComplete"], true, "{economy}");
                assert_eq!(economy["totals"]["calls"], calls, "{economy}");
                assert_eq!(economy["totals"]["tools"], tools, "{economy}");
                if workflow == "dreaming" {
                    assert_eq!(
                        economy["contextRefetches"]["recoveryActions"],
                        usize::from(matches!(index, 2 | 3))
                    );
                    assert_eq!(
                        economy["contextRefetches"]["ordinaryRereads"],
                        usize::from(!matches!(index, 2 | 3))
                    );
                }
                assert_eq!(
                    economy["totals"]["pricedMicroUsd"],
                    if local_free { 0 } else { 128 * calls },
                    "{economy}"
                );
                total_calls += calls;
            }
        }
        let after = wire.calls.lock().unwrap().len();
        assert_eq!(after - before, total_calls);
        let billed = &report["economics"]["comparisonCampaign"]["totals"];
        assert_eq!(billed["attempts"], (after - before).to_string(), "{billed}");
        let spend = if local_free {
            0
        } else {
            (after - before) * 128
        };
        assert_eq!(billed["spentMicroUsd"], spend.to_string(), "{billed}");
        assert_eq!(wire.proposals.load(Ordering::SeqCst), 1);
        assert_eq!(
            app.optimize(&f.user, Command::Reviews(project()))
                .await
                .unwrap(),
            json!([])
        );
        f.tx(move |_, tx| {
            assert_eq!(applicability::head(tx.evals(), &project(), &source)?.0, 0);
            Ok(())
        });
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );

        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let replay = app
            .optimize(
                &f.user,
                Command::ResumePolicyComparison {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await
            .unwrap();
        assert_eq!(replay["policyComparison"], *report);
        let refused = app
            .optimize(
                &f.user,
                Command::EstimatePolicyComparison(Box::new(retuned)),
            )
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("different policy comparison"),
            "{refused}"
        );
        assert_eq!(wire.calls.lock().unwrap().len(), after);
        app.shutdown().await;
    });
}

#[derive(Default)]
struct InterruptedReview {
    ordinary: SkillWire,
    failures: AtomicUsize,
}

impl StreamingHttp for InterruptedReview {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let text = payload["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        if let Ok(prompt) = serde_json::from_str::<Value>(text)
            && prompt["scenario"]["task"].as_str().and_then(workflow) == Some("review")
            && prompt["scenario"]["recovery"].is_null()
            && prompt["scenario"]["guardedActions"].is_string()
            && prompt["transcript"]
                .as_array()
                .is_some_and(|steps| steps.len() == 1)
        {
            // Review E is the last arm. It has committed its skill read, but its
            // second request cannot produce an observation.
            self.failures.fetch_add(1, Ordering::SeqCst);
            return Ok(Box::new(AgentStream {
                head: ResponseHead {
                    status: 400,
                    headers: vec![("content-type".into(), "application/json".into())],
                },
                body: Some(br#"{"error":{"type":"invalid_request_error","message":"Scripted stop after a committed tool result"}}"#.to_vec()),
            }));
        }
        self.ordinary.open(request, limits, cancel)
    }
}

#[test]
fn native_policy_comparison_rejects_changed_tariff_and_preserves_unavailable_arm() {
    use devworks_core::services::evals::trial::{load_receipt, load_step};
    let _case = native_runtime_case();
    let f = fixture();
    let wire = Arc::new(InterruptedReview::default());
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let (request, _, _, _) = prepare(&f, &app, false).await;
        let estimate = comparison_estimate(&f, &app, &request).await;
        let before = wire.ordinary.calls.lock().unwrap().len();
        // The exact same comparison request needs a new funding ticket after
        // an owner price override changes during the review interval.
        f.tx(|_, tx| {
            let mut price = tx.usage().price_override(&id("watch-model"))?.unwrap();
            let previous = price.revision;
            price.revision += 1;
            price
                .tariffs
                .iter_mut()
                .find(|rate| rate.charge_kind == "Output")
                .unwrap()
                .amount_usd = "1.5".into();
            tx.usage().put_price_override(&price, previous)
        });
        let error = app
            .optimize(
                &f.user,
                Command::ComparePolicies {
                    request: Box::new(request.clone()),
                    estimate,
                },
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("estimate changed"), "{error}");
        assert_eq!(wire.ordinary.calls.lock().unwrap().len(), before);
        assert_eq!(wire.failures.load(Ordering::SeqCst), 0);
        let estimate = comparison_estimate(&f, &app, &request).await;
        let view = app
            .optimize(
                &f.user,
                Command::ComparePolicies {
                    request: Box::new(request.clone()),
                    estimate,
                },
            )
            .await
            .unwrap();
        let report = &view["policyComparison"];
        assert_eq!(report["adoptionAuthorized"], false, "{report}");
        let review = &report["byWorkflow"]["review"];
        assert_eq!(review["E-A"]["qualityPairs"], 0, "{review}");
        assert_eq!(review["E-A"]["total"], 1);
        assert_eq!(review["E-A"]["complete"], false);
        for contrast in ["B-A", "C-B", "D-C"] {
            assert_eq!(review[contrast]["qualityPairs"], 1, "{review}");
            assert_eq!(report["contrasts"][contrast]["qualityPairs"], 7);
        }
        assert_eq!(report["contrasts"]["E-A"]["qualityPairs"], 6);
        assert_eq!(report["contrasts"]["E-A"]["complete"], false);
        let receipts = report["receiptCases"].as_array().unwrap();
        let row = receipts
            .last()
            .expect("the final case has retained arm receipts");
        assert_eq!(row["workflow"], "review");
        let run: Id = serde_json::from_value(row["runs"][4].clone()).unwrap();
        let stored = || {
            read(&*f.store, |db| {
                Ok(load_receipt(db.evals(), &project(), &run)?.expect("terminal review E receipt"))
            })
        };
        let receipt = stored();
        assert!(matches!(
            receipt.outcome,
            Some(TrialOutcome::InfrastructureFailure { .. })
        ));
        assert!(receipt.passed.is_none());
        let first = read(&*f.store, |db| {
            Ok(load_step(db.evals(), &project(), &run, &receipt.steps[0])?
                .expect("the first turn and its tool result had committed"))
        });
        assert_eq!(first.action["operation"], "skills.read");
        assert!(value(&first.observation)["content"]["artifactId"].is_string());
        let failures = wire.failures.load(Ordering::SeqCst);
        assert!(failures > 0);
        let sent = wire.ordinary.calls.lock().unwrap().len();
        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let replay = app
            .optimize(
                &f.user,
                Command::ResumePolicyComparison {
                    project: project(),
                    run: request.run,
                },
            )
            .await
            .unwrap();
        assert_eq!(replay["policyComparison"], *report);
        assert_eq!(json!(stored()), json!(receipt));
        assert_eq!(wire.failures.load(Ordering::SeqCst), failures);
        assert_eq!(wire.ordinary.calls.lock().unwrap().len(), sent);
        app.shutdown().await;
    });
}
