//! Matched policy comparisons using the production router with a scripted transport.
use super::*;
use devworks_core::providers::context_policy::ContextPolicy;
use devworks_core::services::evals::applicability;
use devworks_engine::evals::runs::optimization::PolicyComparisonRequest;

const SUITE: &str = "five-policies";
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
        "Identify the parser change.",
    ),
    (
        "find-timeout",
        "cases/sealed/debugging/timeout.json",
        "Locate the source of the timeout.",
    ),
    (
        "review-lock",
        "cases/sealed/review/lock.json",
        "Check whether the lock is released.",
    ),
    (
        "plan-migration",
        "cases/sealed/planning/migration.json",
        "Plan the schema migration.",
    ),
    (
        "verify-release",
        "cases/sealed/delivery/release.json",
        "Verify the release receipt.",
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

// Read the skill before choosing an answer. One deliberately adverse case exercises
// a critical loss. The guarded arms bind two equivalent evidence reads in one reply.
pub(super) fn fixture_reply(prompt: &Value) -> Option<Value> {
    let task = prompt["scenario"]["task"].as_str()?.strip_prefix(SUITE)?;
    let steps = prompt["transcript"].as_array()?;
    let guarded = prompt["scenario"]["guardedActions"].is_string();
    Some(match steps.as_slice() {
        [] => return None, // SkillWire resolves the advertised skill identifier.
        [skill] => {
            let content = &skill["observation"]["result"]["value"]["content"];
            assert!(content["artifactId"].is_string(), "{skill}");
            let read = json!({"operation":"artifacts.read","arguments":{"query":{"kind":"Read",
                "artifactId":content["artifactId"],"versionId":content["versionId"]},"limit":1}});
            if !guarded {
                return Some(read);
            }
            let plan = json!({"steps":[{"tool":"artifacts.read"},
                {"tool":"artifacts.read","when":{"kind":"completed","after":0}}]});
            json!({"guarded":format!("DEVWORKS_GUARDED_V1 {plan}"),"actions":[read,read]})
        }
        [_, read] if !guarded => read["action"].clone(),
        [_, last, ..] => {
            let observed = &last["observation"];
            let result = if guarded {
                let results = observed["guardedResults"].as_array().unwrap();
                assert_eq!(results.len(), 2, "{observed}");
                assert_eq!(results[1]["preplanned"], true);
                &results[0]["observation"]
            } else {
                observed
            };
            let content = result["result"]["value"]["content"].as_str().unwrap();
            let improved = content.ends_with("Answer directly.");
            let passes = if task.contains("uncertain effect") {
                !improved
            } else {
                improved && !(guarded && task.contains("release receipt"))
            };
            serde_json::from_str(if passes { FINISH } else { FAIL }).unwrap()
        }
    })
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
        let mut req = request(&f, &app);
        req.generations = 1;
        req.max_tokens = 256;
        let source = req.source.clone();
        let run = start(&f, &app, req).await;
        let advance = || Command::Advance {
            project: project(),
            run: run.clone(),
        };
        let trained = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(trained["history"][0]["retained"], 0, "{trained}");
        let selected = app.optimize(&f.user, advance()).await.unwrap();
        let winner = &selected["history"][1]["Selection"]["winner"];
        assert_eq!(
            winner["replacement"].as_str().unwrap().lines().last(),
            Some("Answer directly.")
        );
        let sealed = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(sealed["status"], "inconclusive", "{sealed}");

        named_split_suite_with_cases(&f, None, true, SUITE, None, CASES);
        let request = PolicyComparisonRequest {
            project: project(),
            run: run.clone(),
            suite: id(SUITE),
            revision: Revision::new(1).unwrap(),
            context: ContextPolicy {
                stable_cache_prefixes: true,
                ..Default::default()
            },
            limit_micro_usd: if local_free { 0 } else { 1_000_000 },
        };
        app.optimize(
            &f.user,
            Command::EstimatePolicyComparison(Box::new(request.clone())),
        )
        .await
        .unwrap();
        let command = || Command::ComparePolicies(Box::new(request.clone()));
        let before = wire.calls.lock().unwrap().len();
        let view = app.optimize(&f.user, command()).await.unwrap();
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
            let implementing = *workflow != "recovery";
            assert_eq!(contrast["B-A"]["wins"], usize::from(implementing));
            assert_eq!(
                contrast["B-A"]["criticalLosses"],
                usize::from(!implementing)
            );
            assert_eq!(contrast["C-B"]["ties"], 1);
            assert_eq!(
                contrast["D-C"]["losses"],
                usize::from(*workflow == "delivery")
            );
            assert_eq!(contrast["E-A"]["ties"], 1);
            assert_eq!(contrast["D-C"]["resourceDelta"]["mean"], -1.);
            assert_eq!(contrast["E-A"]["resourceDelta"]["mean"], -1.);
        }
        assert_eq!(report["contrasts"]["B-A"]["qualityPairs"], 7);
        assert_eq!(report["contrasts"]["B-A"]["criticalLosses"], 1);
        assert_eq!(report["contrasts"]["D-C"]["losses"], 1);

        let prices = report["economics"]["cases"].as_array().unwrap();
        assert_eq!(prices.len(), workflows.len());
        for row in prices {
            let arms = row["arms"].as_array().unwrap();
            assert_eq!(arms.len(), 5, "{row}");
            for (arm, calls) in arms.iter().zip([4, 4, 4, 3, 3]) {
                assert_eq!(arm["attributionComplete"], true, "{arm}");
                assert_eq!(arm["totals"]["calls"], calls, "{arm}");
                assert_eq!(arm["totals"]["tools"], 3, "{arm}");
                assert_eq!(
                    arm["totals"]["pricedMicroUsd"],
                    if local_free { 0 } else { 128 * calls },
                    "{arm}"
                );
            }
        }
        let after = wire.calls.lock().unwrap().len();
        assert_eq!(after - before, workflows.len() * 18);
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
        let replay = app.optimize(&f.user, command()).await.unwrap();
        assert_eq!(replay["policyComparison"], *report);
        let mut retuned = request.clone();
        retuned.context.deltas = true;
        let refused = app
            .optimize(&f.user, Command::ComparePolicies(Box::new(retuned)))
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
