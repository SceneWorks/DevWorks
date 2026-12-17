use super::*;
use devworks_core::{
    authority::redact::Redactor,
    providers::local,
    services::{
        evals::{
            sealed_comparison::*,
            training_pilot::{
                PEFT_ADAPTER_CONFIG_FILENAME, PEFT_ADAPTER_WEIGHTS_FILENAME,
                QWEN4_OFFICIAL_BASE_REPO, QWEN4_OFFICIAL_BASE_REVISION, canonical_adapter_digest,
            },
        },
        router::qualified_adapter::*,
    },
};
use devworks_engine::{
    evals::runs::optimization::InteractionRequest,
    providers::qualified_adapter::{
        AdapterRuntimeManager, BaseRuntimeConfig, FsAdapterArtifactVerifier, InstalledAdapterPaths,
    },
};
use std::path::PathBuf;

#[path = "../common/embedded_adapter.rs"]
mod embedded_adapter;
use embedded_adapter::*;

fn install_embedded_base(f: &Fx) -> Id {
    let snapshot = id(&"a".repeat(64));
    let base = snapshot.clone();
    f.tx(move |_, tx| {
        let mut connection = tx.router().connection(&id("watch-connection"))?.unwrap();
        connection.id = id("connection");
        connection.profile = "EmbeddedLocal".into();
        connection.endpoint = "embedded-local".into();
        connection.local_free = true;
        connection.revision = 1;
        connection.discovered = Some(vec![DiscoveredModel {
            id: base.as_str().to_owned(),
            context_tokens: Some(10_000),
        }]);
        tx.router().put_connection(&connection, None)?;
        let mut row = tx.router().route_model(&id("watch-model"))?.unwrap();
        row.id = base.clone();
        row.upstream_model_id = base.as_str().into();
        row.endpoint_profile = connection.profile;
        row.connection_id = Some(connection.id);
        row.efforts = vec!["Low".into(), "High".into(), "XHigh".into()];
        row.context_tokens = Some(10_000);
        row.image_input = true;
        tx.router().put_route_model(&row, None)?;
        tx.router().put_local_snapshot(&StoredLocalSnapshot {
            identity: base.as_str().into(),
            enabled: true,
            state: LocalSnapshotState::Ready,
            pin: json!({}),
            capabilities: json!({}),
            publication: 0,
        })
    });
    snapshot
}

fn interaction_ports(
    f: &Fx,
    disk: &DiskAdapterFixture,
    route: &QualifiedAdapterRouteRecord,
    native: &ScriptedEmbeddedAdapterRuntime,
    build: InstalledBuildIdentity,
) -> Composition {
    let verifier = FsAdapterArtifactVerifier::new();
    verifier.register(
        &route.route_model_id,
        InstalledAdapterPaths {
            base_config_path: disk.base_config_path.clone(),
            peft_dir: disk.peft_dir.clone(),
        },
    );
    let manager = AdapterRuntimeManager::new(2, build, verifier);
    manager.register_base_route(BaseRuntimeConfig {
        base_route_model_id: route.base_route_model_id.clone(),
        base_model: route.base_model.clone(),
        runtime_tag: route.runtime_tag.clone(),
        backend: route.backend.clone(),
        build_tier: route.build_tier,
        base_weights_digest: format!("sha256:{}", route.base_route_model_id.as_str()),
    });
    let mut ports = ports(f, Arc::new(SkillWire::default()));
    ports.config.providers = ports.config.providers.take().map(|providers| {
        providers
            .with_local_runtime(Arc::new(native.clone()))
            .with_adapter_runtime(manager)
    });
    ports
}

async fn run_ordinary_suite(f: &Fx, app: &Runtime, suite: &str, model: &Id) -> Value {
    let mut args = json!({"projectId":project(),"suiteId":suite,"suiteRevision":"1",
        "modelId":model,"repetitions":"1","maxTokens":"512","limitMicroUsd":"1"});
    let estimate = query(f, app, runs::ESTIMATE, args.clone());
    args["expectedEstimate"] = estimate["fingerprint"].clone();
    args["kind"] = json!(runs::START);
    let frame = json!({"protocol":PROTOCOL,"mode":"Command","requestKey":format!("ordinary-{suite}"),
        "schemaRevision":REVISION,"body":args});
    let run = match app
        .command(&f.user, runs::START, frame.to_string().as_bytes())
        .unwrap()
    {
        CommandReply::Recorded { receipt, .. } => match receipt.decision {
            DomainDecision::Accepted { operation_id } => operation_id.0,
            other => panic!("suite decision {other:?}"),
        },
        other => panic!("suite command reply {other:?}"),
    };
    wait_eval(f, app, &run).await
}

#[test]
fn adapter_interaction_requires_qualified_routes_fresh_lineages_and_explicit_diagnostics() {
    exercise_interaction(false);
}

#[test]
fn adapter_interaction_refuses_to_publish_when_an_adapted_arm_cannot_run() {
    exercise_interaction(true);
}

fn exercise_interaction(fail_adapted: bool) {
    let _case = native_runtime_case();
    let f = fixture();
    let base = install_embedded_base(&f);
    let disk = create_disk_adapter_fixture(&f.h.root, "interaction");
    let route = admit_embedded_adapter(f.store.as_ref(), &f.user, &base, &disk);
    let script = SkillWire::default();
    let dispatched = Arc::new(Mutex::new(Vec::new()));
    let calls = dispatched.clone();
    let mut native = ScriptedEmbeddedAdapterRuntime::new(base.as_str());
    native.reply = Some(Arc::new(move |request, adapted| {
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|message| {
                let text: String = message
                    .content
                    .iter()
                    .map(|part| match part {
                        local::Content::Text(text) => text.as_str(),
                        local::Content::Image { .. } => panic!("text trial"),
                    })
                    .collect();
                json!({"content":text})
            })
            .collect();
        calls.lock().unwrap().push(adapted);
        let prompt = messages
            .last()
            .and_then(|message| message["content"].as_str());
        if prompt
            .and_then(|content| serde_json::from_str::<Value>(content).ok())
            .is_some_and(|prompt| prompt["transcript"].is_array())
            && !messages.iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|text| text.lines().any(|line| line.starts_with("- inspect (")))
            })
        {
            FINISH.to_owned()
        } else {
            script.reply(&messages)
        }
    }));
    runtime().block_on(async {
        let app = boot(interaction_ports(
            &f,
            &disk,
            &route,
            &native,
            build_live_build(),
        ))
        .await
        .unwrap();
        let mut req = configured_request(&f, &app, false, true);
        req.model = base.clone();
        let quote = app
            .optimize(&f.user, Command::Estimate(Box::new(req.clone())))
            .await
            .unwrap();
        assert_eq!(quote["estimatedMicroUsd"], 0);
        let started = app
            .optimize(
                &f.user,
                Command::Start {
                    request: Box::new(req),
                    estimate: serde_json::from_value(quote["estimate"].clone()).unwrap(),
                },
            )
            .await
            .unwrap();
        let run: Id = serde_json::from_value(started["run"].clone()).unwrap();
        for _ in 0..4 {
            app.optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await
            .unwrap();
        }
        assert_eq!(inspect(&f, &app, &run).await["status"], "inconclusive");
        assert!(native.base_load_count() > 0);
        assert_eq!(native.adapted_load_count(), 0);
        let before = dispatched.lock().unwrap().len();
        named_split_suite(&f, None, true, "fresh", None);
        named_split_suite(&f, None, true, "related", Some("test"));
        named_split_suite(&f, None, true, "d5-related", Some("lineage-00"));
        let compare = |suite: &str, adapter: &Id, diagnostic| {
            Command::CompareAdapter(Box::new(InteractionRequest {
                project: project(),
                run: run.clone(),
                suite: id(suite),
                revision: Revision::new(1).unwrap(),
                adapter: adapter.clone(),
                diagnostic,
            }))
        };
        if fail_adapted {
            native.fail_adapted_mismatch.store(true, Ordering::SeqCst);
            let error = app
                .optimize(&f.user, compare("fresh", &route.route_model_id, true))
                .await
                .unwrap_err();
            assert!(
                format!("{error:?}").contains("A comparison arm has no verified outcome"),
                "{error:?}"
            );
            assert!(native.adapted_load_count() > 0);
            {
                let calls = dispatched.lock().unwrap();
                assert!(calls.len() > before);
                assert!(calls[before..].iter().all(|adapted| !adapted));
            }
            assert!(inspect(&f, &app, &run).await["adapterComparison"].is_null());
            app.shutdown().await;
            return;
        }
        named_split_suite(&f, None, true, "ordinary", None);
        let ordinary = run_ordinary_suite(&f, &app, "ordinary", &base).await;
        assert_eq!(
            ordinary["trialIds"].as_array().unwrap().len(),
            4,
            "{ordinary}"
        );
        let after_ordinary = dispatched.lock().unwrap().len();
        assert!(after_ordinary > before, "{ordinary}");
        let before = after_ordinary;

        // A suite run from before the exposure ledger still binds its exact revision.
        named_split_suite(&f, None, true, "legacy-ordinary", None);
        let prior: Id = serde_json::from_value(ordinary["id"].clone()).unwrap();
        f.tx(move |_, tx| {
            let mut body = tx
                .evals()
                .eval_evidence(&project(), &prior, "suite/run")?
                .unwrap();
            let suite = id("legacy-ordinary");
            let revision = tx.instructions().instruction_revision(&suite, 1)?.unwrap();
            let run = id("legacy-suite-run");
            body["id"] = json!(run);
            body["plan"]["request"]["suiteId"] = json!(suite);
            body["plan"]["content"] = json!(revision.content_digest);
            tx.evals().insert_eval_evidence(&EvalEvidence {
                project_id: project(),
                run_id: run,
                key: "suite/run".into(),
                body,
                calibration: None,
            })
        });
        for (command, reason) in [
            (
                compare("legacy-ordinary", &route.route_model_id, true),
                "exposed by an earlier suite run",
            ),
            (
                compare("ordinary", &route.route_model_id, true),
                "sealed lineage used during development",
            ),
            (
                compare("fresh", &route.route_model_id, false),
                "explicitly isolated diagnostic",
            ),
            (compare("fresh", &base, true), "qualified local adapter"),
            (
                compare("related", &route.route_model_id, true),
                "overlap the parent campaign",
            ),
            (
                compare("d5-related", &route.route_model_id, true),
                "adapter qualification used this sealed case or lineage",
            ),
        ] {
            let error = app.optimize(&f.user, command).await.unwrap_err();
            assert!(format!("{error:?}").contains(reason), "{error:?}");
        }
        assert_eq!(dispatched.lock().unwrap().len(), before);
        app.shutdown().await;
        drop(app);

        let mut changed = build_live_build();
        changed.installed_build_digest = digest_ref('d');
        let app = boot(interaction_ports(&f, &disk, &route, &native, changed))
            .await
            .unwrap();
        let error = app
            .optimize(&f.user, compare("fresh", &route.route_model_id, true))
            .await
            .unwrap_err();
        assert!(
            format!("{error:?}").contains("installed_build_digest"),
            "{error:?}"
        );
        assert_eq!(dispatched.lock().unwrap().len(), before);
        app.shutdown().await;
        drop(app);

        let app = boot(interaction_ports(
            &f,
            &disk,
            &route,
            &native,
            build_live_build(),
        ))
        .await
        .unwrap();
        let view = app
            .optimize(&f.user, compare("fresh", &route.route_model_id, true))
            .await
            .unwrap();
        let report = &view["adapterComparison"];
        assert_eq!(report["diagnostic"], true, "{report}");
        assert_eq!(report["run"], json!(run));
        assert_eq!(report["adoptionAuthorized"], false);
        assert_eq!(report["routes"]["base"], json!(base));
        assert_eq!(report["routes"]["adapter"], json!(route.route_model_id));
        for contrast in [
            "harnessOnBase",
            "adapterOnBaseline",
            "combined",
            "harnessOnAdapter",
            "interaction",
        ] {
            let estimate = &report["contrasts"][contrast];
            assert_eq!(estimate["qualityPairs"], 2, "{estimate}");
            assert_eq!(estimate["resourcePairs"], 2, "{estimate}");
            assert!(estimate["qualityDelta"]["mean"].is_number(), "{estimate}");
            assert!(estimate["resourceDelta"]["mean"].is_number(), "{estimate}");
        }
        let cases = report["receiptCases"].as_array().unwrap();
        assert_eq!(cases.len(), 2);
        let breakdown = report["economics"].as_array().unwrap();
        assert_eq!(breakdown.len(), cases.len());
        for (case, economics) in cases.iter().zip(breakdown) {
            assert_eq!(economics["case"], case["identity"]);
            let arms = economics["arms"].as_array().unwrap();
            assert_eq!(arms.len(), 4);
            for (arm, receipt) in arms.iter().zip(case["runs"].as_array().unwrap()) {
                assert_eq!(&arm["receipt"], receipt);
                assert_eq!(arm["totals"]["calls"], 3);
                assert_eq!(arm["totals"]["inputTokens"], 48);
                assert_eq!(arm["totals"]["outputTokens"], 15);
                assert_eq!(arm["totals"]["priceBasis"], "LocalFree");
                assert_eq!(arm["attributionComplete"], true);
                assert_eq!(arm["economics"]["actorMicroUsd"], 0);
            }
        }
        let mut receipts = std::collections::BTreeSet::new();
        for case in cases {
            let arms = case["runs"].as_array().unwrap();
            assert_eq!(arms.len(), 4);
            let mut revisions = Vec::new();
            for (index, arm) in arms.iter().enumerate() {
                let arm = arm.as_str().unwrap();
                assert!(receipts.insert(arm));
                let receipt = read(&*f.store, |db| {
                    devworks_core::services::evals::trial::load_receipt(
                        db.evals(),
                        &project(),
                        &id(arm),
                    )
                })
                .unwrap();
                let expected_model = if index < 2 {
                    &base
                } else {
                    &route.route_model_id
                };
                assert!(receipt.isolation_verified);
                assert_eq!(
                    receipt.configuration.effective_models.as_slice(),
                    std::slice::from_ref(expected_model)
                );
                assert_eq!(json!(receipt.case_identity), case["identity"]);
                revisions.push(receipt.subject_revision);
            }
            assert_ne!(revisions[0], revisions[1]);
            assert_eq!(revisions[..2], revisions[2..]);
        }
        {
            let calls = dispatched.lock().unwrap();
            assert_eq!(
                calls[before..].iter().filter(|adapted| **adapted).count(),
                12
            );
            assert_eq!(
                calls[before..].iter().filter(|adapted| !**adapted).count(),
                12
            );
        }
        assert!(native.adapted_load_count() > 0);
        let calls = dispatched.lock().unwrap().len();
        let replay = app
            .optimize(&f.user, compare("fresh", &route.route_model_id, true))
            .await
            .unwrap();
        assert_eq!(&replay["adapterComparison"], report);
        assert_eq!(dispatched.lock().unwrap().len(), calls);
        let refused = run_ordinary_suite(&f, &app, "fresh", &base).await;
        assert_eq!(refused["state"], "Unavailable", "{refused}");
        assert!(
            refused["detail"]
                .as_str()
                .unwrap()
                .contains("sealed material"),
            "{refused}"
        );
        assert_eq!(dispatched.lock().unwrap().len(), calls);
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}
