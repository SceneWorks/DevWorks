//! Drive optimization through the native owner API with real SQLite, a real skill
//! directory, approved suite revisions and a scripted provider transport.
#[cfg(all(
    feature = "local-inference",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "localruntime.rs"]
mod localruntime;
#[path = "optimization_decisions.rs"]
mod optimization_decisions;
#[cfg(all(
    feature = "local-inference",
    target_os = "macos",
    target_arch = "aarch64"
))]
#[path = "optimization_live.rs"]
mod optimization_live;
#[path = "optimization_policy_comparison.rs"]
mod optimization_policy_comparison;

use super::*;
#[path = "adapter_interaction_tests.rs"]
mod adapter_interaction_tests;
#[path = "optimized_training_imports.rs"]
mod optimized_training_imports;
#[path = "../common/sampler_tokenizer.rs"]
mod sampler_tokenizer;
use devworks_adapters::fs::skills::NativeSkillFiles;
use devworks_adapters::index::NativeSourceTree;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::protocol::provider::Digest;
use devworks_core::services::artifacts::{host::HostArtifactPublication, version_ref};
use devworks_core::services::evals::comparison::rsi::{Limits, Resource};
use devworks_core::services::instructions::SkillRoots;
use devworks_engine::Runtime;
use devworks_engine::evals::rollout_capture::CoreLlmPromptVerifier;
use devworks_engine::evals::runs::optimization::{Command, Request};
use devworks_engine::runtime::InstructionComposition;

const SKILL: &str = "---\nname: inspect\ndescription: Inspect a task\n---\nRead the task carefully before answering.";
const SKILL_READ_CAPABILITY: &str = "devworks-query/skills.read";
const PROPOSE: &str = r#"[{"hypothesis":"Make the answer direct","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nAnswer directly."},{"hypothesis":"Pause for context","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nCheck context before answering."}]"#;
const REFINE: &str = r#"[{"hypothesis":"Improve precision","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nAnswer precisely."},{"hypothesis":"Use a summary","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nSummarize the task."}]"#;
const FAIL: &str = r#"{"answer":"incorrect"}"#;

fn project() -> ProjectId {
    ProjectId(id("project-a"))
}

fn fixture() -> Fx {
    fixture_with_image(Digest::try_from("e".repeat(64)).unwrap())
}

fn fixture_with_image(image: Digest) -> Fx {
    let h = Harness::new();
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(image);
    let store = Arc::new(SqliteStore::open(config).unwrap());
    seed(&h);
    let mut f = Fx::over(h, store);
    f.user = f.user.clone().with_lineage(Some(project()), None, None);
    seed_paid_model(&f);
    let folder = f.h.root.join("skills/inspect");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("SKILL.md"), SKILL).unwrap();
    f
}

fn ports(f: &Fx, wire: Arc<dyn StreamingHttp>) -> Composition {
    let mut ports = native_suite_ports(f, wire);
    let harness = f.h.root.join("skills");
    ports.config.instructions = Some(InstructionComposition {
        source: Arc::new(NativeSourceTree::new()),
        files: Arc::new(NativeSkillFiles::new(&harness)),
        roots: SkillRoots {
            shared: None,
            harness,
        },
        suites: None,
    });
    ports
}

const SPLIT_CASES: &[(&str, &str, &str)] = &[
    (
        "train-case",
        "cases/train/debugging/trace.json",
        "TRAIN_PUBLIC Find the failing branch.",
    ),
    (
        "validation-case",
        "cases/validation/debugging/check.json",
        "VALIDATION_PUBLIC Identify the failed check.",
    ),
    (
        "sealed-case",
        "cases/sealed/debugging/test.json",
        "SEALED_PUBLIC Explain the failing test.",
    ),
    (
        "second-sealed",
        "cases/sealed/debugging/log.json",
        "SEALED_SECOND Explain the log.",
    ),
];

fn split_suite(f: &Fx, private_skill: Option<&Id>, separate_graders: bool) {
    split_suite_with_cases(f, private_skill, separate_graders, SPLIT_CASES);
}

fn split_suite_with_cases(
    f: &Fx,
    private_skill: Option<&Id>,
    separate_graders: bool,
    cases: &[(&str, &str, &str)],
) {
    named_split_suite_with_cases(
        f,
        private_skill,
        separate_graders,
        "paid-suite",
        None,
        cases,
    );
}

fn named_split_suite(
    f: &Fx,
    private_skill: Option<&Id>,
    separate_graders: bool,
    suite: &str,
    sealed_lineage: Option<&str>,
) {
    named_split_suite_with_cases(
        f,
        private_skill,
        separate_graders,
        suite,
        sealed_lineage,
        SPLIT_CASES,
    );
}

fn named_split_suite_with_cases(
    f: &Fx,
    private_skill: Option<&Id>,
    separate_graders: bool,
    suite: &str,
    sealed_lineage: Option<&str>,
    cases: &[(&str, &str, &str)],
) {
    configured_split_suite(
        f,
        private_skill,
        separate_graders,
        suite,
        sealed_lineage,
        cases,
        if suite == optimization_policy_comparison::SUITE {
            optimization_policy_comparison::configure_case
        } else {
            |_, _| {}
        },
    );
}

fn configured_split_suite(
    f: &Fx,
    private_skill: Option<&Id>,
    separate_graders: bool,
    suite: &str,
    sealed_lineage: Option<&str>,
    cases: &[(&str, &str, &str)],
    configure: fn(&str, &mut Value),
) {
    let mut resources = Vec::new();
    let mut projects = json!({});
    let held_out = if suite == "paid-suite" {
        "held-out".to_owned()
    } else {
        format!("{suite}-held-out")
    };
    for &(name, path, task) in cases {
        let mut case = json!({"task":task,"source":name,"capturedAtMs":T0,"readOnly":true,
            "files":{},"checksPass":true,"reviewApproved":true,"grade":{"expectedAnswer":"complete",
                "acceptedAnswers":["GRADER_PRIVATE_REFERENCE"]}});
        if name == "sealed-case"
            && let Some(skill) = private_skill
        {
            case["grade"]["privateResources"] = json!([devworks_engine::trials::Resource::Skill(
                skill.as_str().to_owned()
            )]);
        }
        let mut path = path.to_owned();
        let mut name = name.to_owned();
        if suite != "paid-suite" {
            name = format!("{suite}-{name}");
            case["task"] = json!(format!("{suite} {task}"));
            case["source"] = json!(name);
            case["files"] = json!({"task.txt":name});
            let (parent, file) = path.rsplit_once('/').unwrap();
            let file = if file == "test.json" {
                sealed_lineage.map(|lineage| format!("{lineage}.json"))
            } else {
                None
            }
            .unwrap_or_else(|| format!("{suite}-{file}"));
            path = format!("{parent}/{file}");
        }
        configure(&path, &mut case);
        let frozen = FrozenTrial::freeze(serde_json::from_value(case.clone()).unwrap()).unwrap();
        let check = if separate_graders && !path.starts_with("cases/train/") {
            held_out.as_str()
        } else {
            "finish"
        };
        let resource = seed_text_in(f, &name, None, &case.to_string(), true);
        resources.push(
            json!({"path":path,"artifact":resource,"sha256":resource["sha256"],
            "byteCount":resource["byteLength"],"executable":false}),
        );
        projects[path] = json!({"project":"project-a","caseIdentity":frozen.case_identity(),
            "snapshot":frozen.identity(),"fixture":frozen.fixture_digest(),"checkId":check,
            "scorerDigest":frozen.measurement_digest(&id(check))});
    }
    let mut source = json!({"checks":[{"id":"finish","ruleRef":"EVAL-10","measurement":"Proxy",
        "predicate":{"kind":"ToolSucceeded","operation":SKILL_READ_CAPABILITY}}],
        "measures":[{"kind":"Skill","name":"inspect"}],"exceptions":[],
        "comparison":{"targetMetric":"finish","metrics":[{"checkId":"finish",
          "direction":"higher_is_better","method":"difference_in_mean_run_pass_rates","uncertainty":"hoeffding",
          "confidence":0.95,"minimumEffect":0.1,"minimumSample":1,"minimumCoverage":1.0,"provisional":false}],
          "caseProjects":projects}});
    if separate_graders {
        let mut check = source["checks"][0].clone();
        check["id"] = json!(held_out);
        source["checks"].as_array_mut().unwrap().push(check);
        let metrics = source["comparison"]["metrics"].as_array_mut().unwrap();
        let mut metric = metrics[0].clone();
        metric["checkId"] = json!(held_out);
        metrics.push(metric);
    }
    let (document, title) = if suite == "paid-suite" {
        (
            "optimization-suite-doc".to_owned(),
            "# Review task outcomes".to_owned(),
        )
    } else {
        (
            format!("{suite}-doc"),
            format!("# Review task outcomes for {suite}"),
        )
    };
    let doc = seed_text_in(f, &document, None, &title, true);
    insert_named_suite(f, suite, doc, source, resources);
}

fn evidence(f: &Fx, app: &Runtime, bytes: &[u8], provenance: Value) -> Value {
    evidence_for(f, app, bytes, provenance, ActorId(id("host")))
}

fn evidence_for(f: &Fx, app: &Runtime, bytes: &[u8], provenance: Value, owner: ActorId) -> Value {
    let artifacts = app.artifacts().clone();
    let staged = artifacts
        .stage_host_bytes(&*f.store, bytes, json!({"kind":"fixture"}))
        .unwrap()
        .unwrap();
    let commit = staged.clone();
    let version = f.tx(move |_, tx| {
        artifacts.commit_host_bytes_in_scope(
            tx,
            &commit,
            HostArtifactPublication {
                title: "Recorded tool evidence",
                media_type: "application/json",
                provenance,
                scope: ArtifactScope::Project(project()),
                owner,
            },
        )
    });
    app.artifacts().settle_host_bytes(&*f.store, &staged, true);
    json!(version_ref(&version))
}

fn large_tool_result(f: &Fx, app: &Runtime, root: &str) {
    let session = f.session(root);
    let attempt = id(&format!("{root}-attempt"));
    let key = json!({"attemptId":attempt,"nativeCallId":"graph-call","ordinal":"0"});
    let args = evidence(
        f,
        app,
        b"{}",
        json!({"kind":"ProviderEvidence","sessionId":session,"attemptId":attempt}),
    );
    let output = evidence(
        f,
        app,
        &vec![b' '; 65536],
        json!({"kind":"ToolResult","sessionId":session,"call":key}),
    );
    f.tx(move |_,tx|{
        let mut row=tx.sessions().session(&session)?.unwrap();
        let sequence=row.next_sequence;
        let capability="devworks-analysis/graph_cluster";
        let mut call=StoredToolCall{session_id:session.clone(),attempt_id:attempt,native_call_id:"graph-call".into(),
            ordinal:0,capability_id:capability.into(),call_sequence:sequence,response_sequence:None,outcome:None,operation_id:None};
        let request=json!({"call":key,"capabilityId":capability,"inputSchema":{"schemaId":"test/query",
            "revision":"1","sha256":"a".repeat(64)},"arguments":args,"nativeItem":args});
        for (offset,kind,body) in [
            (0,"ToolCallRecorded",json!({"kind":"ToolCallRecorded","toolCall":request})),
            (1,"ToolResponseRecorded",json!({"kind":"ToolResponseRecorded","call":key,
                "outcome":{"kind":"Completed","artifacts":[output]}})),
        ] {
            tx.sessions().insert_entry(&StoredEntry{session_id:session.clone(),sequence:sequence+offset,
                entry_id:id(&format!("entry-{}-{offset}",session.as_str())),batch_id:id("batch"),
                context_epoch:row.context_epoch,actor:row.agent_id.clone(),kind:kind.into(),created_at_ms:T0,body})?;
        }
        tx.sessions().insert_tool_call(&call)?;
        call.response_sequence=Some(sequence+1);
        call.outcome=Some("Completed".into());
        tx.sessions().record_response(&call)?;
        row.next_sequence+=2;
        row.closed_at_ms=Some(T0+1);
        row.closed_by=Some(ActorId(id("user-a")));
        row.revision+=1;
        tx.sessions().update_session(&row)
    });
}

fn request(f: &Fx, app: &Runtime) -> Request {
    request_with_skill_visibility(f, app, false)
}

fn approve_installed_skill(
    f: &Fx,
    app: &Runtime,
) -> devworks_core::services::instructions::EffectiveSkill {
    app.instructions().unwrap().sync().unwrap();
    // A folder discovered on disk first becomes a draft. Seed its approved revision
    // before any optimization command, retaining the real captured artifacts.
    f.tx(|_, tx| {
        let mut skill = tx
            .instructions()
            .instruction_items(
                &InstructionFilter {
                    kind: Some(InstructionKind::Skill),
                    scopes: vec![ConfigScope::Workspace],
                    name: Some("inspect".into()),
                },
                None,
                1,
            )?
            .pop()
            .unwrap();
        tx.instructions().set_instruction_revision_state(
            &skill.id,
            skill.latest_revision,
            InstructionRevisionState::Draft,
            InstructionRevisionState::Approved,
            None,
            Some(T0),
        )?;
        skill.active_revision = Some(skill.latest_revision);
        skill.materialized_digest = skill.observed_digest.clone();
        skill.version += 1;
        tx.instructions().update_instruction_item(&skill)
    });
    let active = app.effective_skills().unwrap();
    let skill = active.skills.iter().find(|s| s.name == "inspect").unwrap();
    skill.clone()
}

fn request_with_skill_visibility(f: &Fx, app: &Runtime, private_skill: bool) -> Request {
    configured_request(f, app, private_skill, false)
}
fn configured_request(
    f: &Fx,
    app: &Runtime,
    private_skill: bool,
    separate_graders: bool,
) -> Request {
    let skill = approve_installed_skill(f, app);
    split_suite(
        f,
        private_skill.then_some(&skill.instruction_id),
        separate_graders,
    );
    request_for_installed_skill(f, app, skill.instruction_id)
}

fn request_for_installed_skill(f: &Fx, app: &Runtime, source: Id) -> Request {
    for root in ["root-f", "root-i"] {
        large_tool_result(f, app, root);
    }
    let opportunity = app
        .eval_opportunities(&f.user, &project())
        .unwrap()
        .into_iter()
        .find(|row| row.capability == "devworks-analysis/graph_cluster" && row.distinct_tasks == 2)
        .expect("two terminal tasks nominate the expensive graph result");
    Request {
        project: project(),
        opportunity: opportunity.id,
        policy: Default::default(),
        suite: id("paid-suite"),
        revision: Revision::new(1).unwrap(),
        model: id("watch-model"),
        subject: serde_json::from_value(json!({"kind":"Skill","name":"inspect"})).unwrap(),
        source,
        max_tokens: 512,
        generations: 2,
        minutes: 30,
        limit_micro_usd: 1_000_000,
        limits: Limits {
            resource: Resource::Calls,
            max_resource: 8,
            max_mean_increase: 1.0,
            min_saving: 1.0,
            min_quality_gain: 0.1,
            quality_noninferiority: 0.1,
            subgroup_noninferiority: 0.1,
            confidence: 0.95,
            min_pairs: 2,
        },
    }
}

async fn estimate(f: &Fx, app: &Runtime, req: &Request) -> Digest {
    let quote = app
        .optimize(&f.user, Command::Estimate(Box::new(req.clone())))
        .await
        .unwrap();
    assert!(quote["maxCalls"].as_u64().unwrap() > 0, "{quote}");
    assert!(quote["estimatedMicroUsd"].as_i64().unwrap() >= 0, "{quote}");
    serde_json::from_value(quote["estimate"].clone()).unwrap()
}

async fn start(f: &Fx, app: &Runtime, req: Request) -> Id {
    let estimate = estimate(f, app, &req).await;
    let started = app
        .optimize(
            &f.user,
            Command::Start {
                request: Box::new(req),
                estimate,
            },
        )
        .await
        .unwrap();
    assert_eq!(started["status"], "running", "{started}");
    serde_json::from_value(started["run"].clone()).unwrap()
}

async fn inspect(f: &Fx, app: &Runtime, run: &Id) -> Value {
    app.optimize(
        &f.user,
        Command::Inspect {
            project: project(),
            run: run.clone(),
        },
    )
    .await
    .unwrap()
}

#[test]
fn optimization_cancellation_is_durable_and_foreign_callers_cannot_operate_on_a_run() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = JobWire::new(vec![]);
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request(&f, &app);
        let original_quote = estimate(&f, &app, &req).await;
        let start_command = |estimate| Command::Start {
            request: Box::new(req.clone()),
            estimate,
        };
        let started = app
            .optimize(&f.user, start_command(original_quote.clone()))
            .await
            .unwrap();
        let run: Id = serde_json::from_value(started["run"].clone()).unwrap();
        let before = inspect(&f, &app, &run).await;
        let foreign = f
            .user
            .clone()
            .with_lineage(Some(ProjectId(id("project-b"))), None, None);
        for actor in [&foreign, &f.agent] {
            for command in [
                Command::Inspect {
                    project: project(),
                    run: run.clone(),
                },
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
                Command::Cancel {
                    project: project(),
                    run: run.clone(),
                },
                Command::Latest(project()),
            ] {
                assert!(matches!(
                    app.optimize(actor, command).await,
                    Err(StorageError::ScopeDenied)
                ));
            }
        }
        assert_eq!(inspect(&f, &app, &run).await, before);
        app.optimize(
            &f.user,
            Command::Cancel {
                project: project(),
                run: run.clone(),
            },
        )
        .await
        .unwrap();
        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let stopped = inspect(&f, &app, &run).await;
        assert_eq!(stopped["status"], "cancelled", "{stopped}");
        let _ = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await;
        assert_eq!(inspect(&f, &app, &run).await, stopped);
        assert_eq!(stopped["usage"]["totals"]["attempts"], "0");
        f.h.advance(1000);
        let replay = app
            .optimize(&f.user, start_command(original_quote.clone()))
            .await
            .unwrap();
        assert_eq!(replay, stopped);
        let fresh_quote = estimate(&f, &app, &req).await;
        assert_ne!(fresh_quote, original_quote);
        let fresh = app
            .optimize(&f.user, start_command(fresh_quote))
            .await
            .unwrap();
        assert_eq!(fresh["status"], "running", "{fresh}");
        assert_ne!(fresh["run"], started["run"]);
        assert_eq!(
            fresh["deadlineMs"].as_i64().unwrap(),
            started["deadlineMs"].as_i64().unwrap() + 1000
        );
        assert_eq!(inspect(&f, &app, &run).await, stopped);
        assert!(wire.requests().is_empty());
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}

#[test]
fn optimization_exhausts_time_and_spend_without_sending_another_request() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = JobWire::new(vec![Answer::Paid(PROPOSE), Answer::Paid(PROPOSE)]);
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request(&f, &app);
        let quote = app
            .optimize(&f.user, Command::Estimate(Box::new(req.clone())))
            .await
            .unwrap();
        let mut limited = req.clone();
        limited.max_tokens = 128;
        limited.limit_micro_usd = 128;
        // A quote binds both the spending limit and token cap.
        assert!(
            app.optimize(
                &f.user,
                Command::Start {
                    request: Box::new(limited.clone()),
                    estimate: serde_json::from_value(quote["estimate"].clone()).unwrap()
                }
            )
            .await
            .is_err()
        );
        assert!(
            app.optimize(&f.user, Command::Latest(project()))
                .await
                .unwrap()
                .is_null()
        );
        for (sent, limit) in [(1, 128), (2, 129)] {
            limited.limit_micro_usd = limit;
            let run = start(&f, &app, limited.clone()).await;
            let advance = || Command::Advance {
                project: project(),
                run: run.clone(),
            };
            let stopped = app.optimize(&f.user, advance()).await.unwrap();
            assert_eq!(stopped["status"], "stopped", "{stopped}");
            assert_eq!(
                stopped["usage"]["totals"]["spentMicroUsd"], "128",
                "{stopped}"
            );
            assert_eq!(
                stopped["usage"]["totals"]["reservedMicroUsd"], "0",
                "{stopped}"
            );
            if limit == 129 {
                let reason = stopped["history"][0]["Stop"].as_str().unwrap();
                assert!(
                    reason.contains("budget") || reason.contains("Spending"),
                    "{reason}"
                );
            }
            let replay = app.optimize(&f.user, advance()).await.unwrap();
            assert_eq!(replay, stopped);
            assert_eq!(wire.requests().len(), sent);
        }
        let timed = start(&f, &app, req).await;
        f.h.advance(31 * 60 * 1000);
        let expired = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: timed,
                },
            )
            .await
            .unwrap();
        assert_eq!(expired["status"], "stopped", "{expired}");
        assert_eq!(expired["usage"]["totals"]["attempts"], "0", "{expired}");
        assert_eq!(wire.requests().len(), 2);
        app.shutdown().await;
    });
}

#[test]
fn a_grader_reference_in_a_trial_cannot_support_an_optimization_revision() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = JobWire::new(vec![
        Answer::Paid(PROPOSE),
        Answer::Paid(
            r#"{"operation":"artifacts.read","arguments":{"query":{"kind":"Read","artifactId":"grader-material","versionId":"v1"},"limit":1}}"#,
        ),
    ]);
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request(&f, &app);
        let run = start(&f, &app, req).await;
        let result = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await;
        let current = inspect(&f, &app, &run).await;
        assert_eq!(
            current["status"], "stopped",
            "advance={result:?}, observed={current}"
        );
        assert_eq!(current["generation"], 0, "{current}");
        assert!(current["report"].is_null());
        assert!(
            current["history"]
                .as_array()
                .unwrap()
                .iter()
                .all(|s| s.get("retained").is_none())
        );
        assert_eq!(
            wire.requests().len(),
            2,
            "advance={result:?}, observed={current}"
        );
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        assert_eq!(inspect(&f, &app, &run).await, current);
        let resumed = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run,
                },
            )
            .await
            .unwrap();
        assert_eq!(resumed, current);
        assert_eq!(wire.requests().len(), 2);
        app.shutdown().await;
    });
}

#[test]
fn optimization_refuses_to_preview_a_skill_protected_by_the_approved_suite() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = JobWire::new(vec![]);
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request_with_skill_visibility(&f, &app, true);
        let refused = app
            .optimize(&f.user, Command::Estimate(Box::new(req)))
            .await;
        assert!(refused.is_err(), "{refused:?}");
        assert!(
            app.optimize(&f.user, Command::Latest(project()))
                .await
                .unwrap()
                .is_null()
        );
        assert!(wire.requests().is_empty());
        app.shutdown().await;
    });
}

/// Every native arm reads the skill record and follows its exact artifact reference.
/// The scripted answer depends on the bytes the isolated agent actually receives.
#[derive(Default)]
struct SkillWire {
    calls: Mutex<Vec<Value>>,
    verifier: Mutex<Option<Arc<CoreLlmPromptVerifier>>>,
    proposals: AtomicUsize,
    stop_after_first_generation: bool,
    sensitive_proposal: bool,
}
const SAMPLER_CONFIG: &str = r#"{"vision_config":{"temporal_patch_size":2}}"#;
fn scripted_policy(
    verifier: &CoreLlmPromptVerifier,
) -> devworks_core::services::evals::rollout_capture::PolicyIdentity {
    use devworks_core::services::evals::rollout_capture::{BaseModelFamily, PolicyIdentity};
    PolicyIdentity {
        policy_version: "scripted-sampler".into(),
        base_family: BaseModelFamily::Qwen4Moe,
        base_model_repo: "fixture-model".into(),
        base_model_revision: "fixture-revision".into(),
        base_config_sha256: devworks_core::fingerprint::sha256_hex(SAMPLER_CONFIG.as_bytes()),
        adapter_digest: None,
        template: verifier.template_identity().clone(),
    }
}
impl SkillWire {
    fn reply(&self, messages: &[Value]) -> String {
        let text = messages.last().unwrap()["content"].as_str().unwrap();
        let prompt: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        if let Some(transcript) = prompt["transcript"].as_array() {
            if let Some(reply) = optimization_policy_comparison::fixture_reply(&prompt) {
                return reply.to_string();
            }
            match transcript.as_slice(){
                []=>{
                    let line = messages.iter().filter_map(|message| message["content"].as_str())
                        .flat_map(str::lines).find(|s|s.starts_with("- inspect ("))
                        .expect("trial instructions advertise the installed skill");
                    let skill=line.rsplit_once(", id ").unwrap().1.strip_suffix(')').unwrap();
                    json!({"operation":"skills.read","arguments":{"instructionId":skill}})
                }
                [read]=>{
                    let content=&read["observation"]["result"]["value"]["content"];
                    assert!(content["artifactId"].is_string(),"{read}");
                    json!({"operation":"artifacts.read","arguments":{"query":{"kind":"Read",
                        "artifactId":content["artifactId"],"versionId":content["versionId"]},"limit":1}})
                }
                [_,read]=>{
                    let content=read["observation"]["result"]["value"]["content"].as_str().unwrap();
                    if content.ends_with("Answer directly.") || content.ends_with("Answer precisely."){
                        serde_json::from_str(FINISH).unwrap()
                    }else{
                        serde_json::from_str(FAIL).unwrap()
                    }
                }
                _=>panic!("unexpected trial turn"),
            }.to_string()
        } else {
            match self.proposals.fetch_add(1, Ordering::SeqCst) {
                0 if self.sensitive_proposal => PROPOSE.replace(
                    "Answer directly.",
                    "-----BEGIN PRIVATE KEY----- Secret example. Answer directly.",
                ),
                0 => PROPOSE.to_owned(),
                1 if self.stop_after_first_generation => "[]".to_owned(),
                1 => REFINE.to_owned(),
                _ => panic!("unexpected proposer request"),
            }
        }
    }
}

impl StreamingHttp for SkillWire {
    fn open(
        &self,
        request: &HttpRequest,
        _: &StreamLimits,
        _: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let payload: Value = serde_json::from_slice(request.body.as_ref().unwrap()).unwrap();
        let messages = payload["messages"].as_array().unwrap();
        let reply = self.reply(messages);
        let mut frame = json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":100,"completion_tokens":128,"total_tokens":228}});
        if let Some(verifier) = self.verifier.lock().unwrap().as_ref() {
            let turns = messages
                .iter()
                .map(|m| {
                    if m["role"] == "system" {
                        core_llm::Message::system(m["content"].as_str().unwrap())
                    } else {
                        core_llm::Message::user(m["content"].as_str().unwrap())
                    }
                })
                .collect::<Vec<_>>();
            let ids = verifier
                .render_prompt_token_ids(&turns, &core_llm::RenderOptions::generation())
                .unwrap();
            let sampled = verifier.tokenizer().encode(&reply, false).unwrap();
            let policy =
                devworks_core::fingerprint::canonical_digest(&json!(scripted_policy(verifier)))
                    .unwrap();
            frame["vllm_sampler"] = json!({"policy_version":"scripted-sampler","policy_identity_sha256":format!("sha256:{policy}"),"sampling_support":{"support_kind":"greedy","temperature":0.0,"top_p":1.0,"top_k":0,"presence_penalty":0.0,"presence_penalty_generated_only":false,"repetition_penalty":1.0,"repetition_context":0}});
            frame["prompt_token_ids"] = json!(ids);
            frame["choices"][0]["processed_logprobs"] = json!(vec![0.0; sampled.len()]);
            frame["choices"][0]["token_ids"] = json!(sampled);
        }
        self.calls.lock().unwrap().push(payload);
        Ok(Box::new(AgentStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
        }))
    }
}

#[test]
fn optimization_policy_trials_measure_unchanged_instructions_without_a_text_proposal() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = Arc::new(SkillWire::default());
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let mut req = request(&f, &app);
        req.policy.context.stable_cache_prefixes = true;
        req.policy.context.deltas = true;
        let run = start(&f, &app, req).await;
        let view = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run,
                },
            )
            .await
            .unwrap();
        assert_eq!(view["status"], "unchanged", "{view}");
        assert_eq!(wire.proposals.load(Ordering::SeqCst), 0);
        let history = &view["history"][0];
        let treatments = history["alternatives"].as_array().unwrap();
        assert_eq!(treatments.len(), 3);
        let scores = history["scores"].as_array().unwrap();
        assert_eq!(scores.len(), 4);
        let calls = wire.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 12);
        for (i, score) in scores.iter().enumerate() {
            let evidence = &score["economics"][0];
            assert_eq!(evidence["totals"]["calls"], 3, "{evidence}");
            let strategy = if i == 0 {
                None
            } else {
                Some(&treatments[i - 1])
            };
            let prefix =
                strategy.is_some_and(|v| v["policy"]["context"]["stableCachePrefixes"] == true);
            let prompt: Value = serde_json::from_str(
                calls[3 * i]["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
            assert!(prompt.get("protocol").is_none());
            if prefix && strategy.unwrap()["policy"]["context"]["deltas"] == false {
                // A cache treatment changes provider metadata only. Compare
                // every physical message, including subsequent tool results.
                for turn in 0..3 {
                    assert_eq!(calls[3 * i + turn]["messages"], calls[turn]["messages"]);
                }
            }
            if let Some(variant) = strategy {
                assert!(variant["replacement"].is_null());
                assert_eq!(
                    evidence["contextDelivery"][0]["delivery"]["policy"],
                    variant["policy"]["context"]
                );
                assert_ne!(variant["revision"], view["baseline"]["revision"]);
            }
        }
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}

#[test]
fn optimization_validates_the_retained_revision_when_the_proposer_returns_no_more_edits() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = Arc::new(SkillWire {
        stop_after_first_generation: true,
        ..Default::default()
    });
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request(&f, &app);
        let run = start(&f, &app, req).await;
        let advance = || Command::Advance {
            project: project(),
            run: run.clone(),
        };
        let first = app.optimize(&f.user, advance()).await.unwrap();
        let training = &first["history"][0];
        assert_eq!(training["retained"], 0, "{first}");
        let winner = &training["alternatives"][0];
        let selected = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(selected["status"], "running", "{selected}");
        assert_eq!(selected["generation"], 1, "{selected}");
        let selection = &selected["history"][1]["Selection"];
        assert_eq!(&selection["winner"], winner, "{selected}");
        assert_eq!(selection["scores"].as_array().unwrap().len(), 2);
        let calls = wire.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 17, "training, final proposer, and validation");
        for call in &calls[11..] {
            assert!(call.to_string().contains("VALIDATION_PUBLIC"));
        }
        assert_eq!(wire.proposals.load(Ordering::SeqCst), 2);
        assert!(selected["report"].is_null());
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}

#[test]
fn optimization_resumes_the_retained_skill_after_reboot_and_keeps_holdouts_out_of_proposals() {
    let _case = native_runtime_case();
    let f = fixture();
    let wire = Arc::new(SkillWire::default());
    runtime().block_on(async {
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = request(&f, &app);
        let source = req.source.clone();
        let run = start(&f, &app, req).await;
        let advance = || Command::Advance {
            project: project(),
            run: run.clone(),
        };
        // Crash the final generation write after inference and native trial receipts commit.
        let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        db.execute_batch(
            "CREATE TRIGGER interrupt_generation BEFORE INSERT ON eval_evidence
            WHEN NEW.evidence_key = 'optimization/step-v1/0'
            BEGIN SELECT RAISE(ABORT, 'interrupted generation write'); END;",
        )
        .unwrap();
        let failure = app.optimize(&f.user, advance()).await.unwrap_err();
        let interrupted = inspect(&f, &app, &run).await;
        assert_eq!(interrupted["generation"], 0, "{interrupted}");
        assert_eq!(
            wire.calls.lock().unwrap().len(),
            10,
            "advance={failure:?}, observed={interrupted}"
        );
        assert_eq!(
            interrupted["usage"]["totals"]["attempts"], "10",
            "{interrupted}"
        );
        db.execute_batch("DROP TRIGGER interrupt_generation")
            .unwrap();
        drop(db);
        app.shutdown().await;
        drop(app);
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        assert_eq!(inspect(&f, &app, &run).await, interrupted);
        let first = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(first["usage"], interrupted["usage"]);
        assert_eq!(first["history"].as_array().unwrap().len(), 1, "{first}");
        let generation = &first["history"][0];
        assert_eq!(
            generation["alternatives"].as_array().unwrap().len(),
            2,
            "{generation}"
        );
        assert_eq!(
            generation["scores"].as_array().unwrap().len(),
            3,
            "{generation}"
        );
        assert_eq!(
            wire.calls.lock().unwrap().len(),
            10,
            "replay must not send again"
        );
        let second = app.optimize(&f.user, advance()).await.unwrap();
        let history = second["history"].as_array().unwrap();
        assert_eq!(history.len(), 2, "{second}");
        assert_eq!(history[0], generation.clone());
        assert_eq!(
            history[1]["parent"]["replacement"],
            generation["alternatives"][0]["replacement"]
        );
        assert!(history[1]["retained"].is_null(), "{second}");
        let calls = wire.calls.lock().unwrap().clone();
        assert_eq!(calls.len(), 20, "{second}");
        for index in [0, 10] {
            let prompt = calls[index].to_string();
            for private in [
                "GRADER_PRIVATE_REFERENCE",
                "VALIDATION_PUBLIC",
                "SEALED_PUBLIC",
                "SEALED_SECOND",
            ] {
                assert!(!prompt.contains(private), "proposer saw {private}");
            }
        }
        assert!(
            !calls
                .iter()
                .any(|call| call.to_string().contains("GRADER_PRIVATE_REFERENCE"))
        );
        assert_eq!(second["usage"]["totals"]["attempts"], "20", "{second}");
        assert_eq!(
            second["usage"]["totals"]["spentMicroUsd"], "2560",
            "{second}"
        );
        let selection = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(selection["status"], "running", "{selection}");
        assert!(selection["report"].is_null());
        let after_validation = wire.calls.lock().unwrap().len();
        assert_eq!(
            after_validation - 20,
            6,
            "validation uses the baseline and retained skill"
        );
        let sealed = app.optimize(&f.user, advance()).await.unwrap();
        assert_eq!(sealed["status"], "inconclusive", "{sealed}");
        assert!(sealed["report"].is_object(), "{sealed}");
        let total_calls = wire.calls.lock().unwrap().len();
        assert_eq!(
            total_calls - after_validation,
            2 * 3 * 3,
            "two cases × three arms × three turns"
        );
        assert_eq!(
            sealed["usage"]["totals"]["spentMicroUsd"],
            (total_calls * 128).to_string()
        );
        let _ = app.optimize(&f.user, advance()).await;
        assert_eq!(wire.calls.lock().unwrap().len(), total_calls);
        let active = app
            .effective_skills()
            .unwrap()
            .skills
            .into_iter()
            .find(|skill| skill.instruction_id == source)
            .unwrap();
        assert_eq!(active.revision, 1);
        assert_eq!(
            std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(),
            SKILL
        );
        app.shutdown().await;
    });
}

#[test]
fn optimization_applicability_requires_active_approval_and_matching_current_inputs() {
    use devworks_core::services::evals::applicability::*;
    let _case = native_runtime_case();
    let f = fixture();
    f.tx(|_,tx| {
        let source = id("scoped-procedure");
        let conn = tx.router().connection(&id("watch-connection"))?.unwrap();
        let model = tx.router().route_model(&id("watch-model"))?.unwrap();
        let ctx = DecisionContext { project:project(), model:model.id.clone(), family:id("issue"), phase:id("implementation"), role:id("worker") };
        let baseline = Digest::try_from("a".repeat(64)).unwrap();
        let revision = ApprovedRevision {candidate:None,
            run:id("confirmed-run"),scope:FrozenScope {groups:vec![ctx.clone()]}, build:tx.running_image().unwrap(),
            baseline:baseline.clone(), treatment:Treatment::Text("reviewed".into()),
            route: RouteBinding {model:model.id.clone(), model_revision:model.revision, connection:conn.id.clone(), connection_revision:conn.revision,account_revision:conn.account_revision}
        };
        assert!(resolve_in(tx,&source,Some(&ctx),&conn.id,&baseline,false)?.is_none());
        append(tx,&project(),&source,0,Some(&revision))?;
        assert!(matches!(resolve_in(tx,&source,Some(&ctx),&conn.id,&baseline,false)?,Some(Treatment::Text(t)) if t=="reviewed"));
        assert!(resolve_in(tx,&source,None,&conn.id,&baseline,false)?.is_none());
        assert!(resolve_in(tx,&source,Some(&ctx),&conn.id,&baseline,true)?.is_none());
        for different in [
            DecisionContext {project:ProjectId(id("held-out")),..ctx.clone()},
            DecisionContext {model:id("unknown"),..ctx.clone()},
            DecisionContext {role:id("codeReviewer"),..ctx.clone()},
            DecisionContext {phase:id("planning"),..ctx.clone()},
            DecisionContext {family:id("feature"),..ctx.clone()},
        ] {
            assert!(resolve_in(tx,&source,Some(&different),&conn.id,&baseline,false)?.is_none());
        }
        let other = Digest::try_from("b".repeat(64)).unwrap();
        assert!(resolve_in(tx,&source,Some(&ctx),&conn.id,&other,false)?.is_none());
        let mut drift = revision.clone();
        drift.route.model_revision += 1;
        append(tx,&project(),&source,1,Some(&drift))?;
        assert!(resolve_in(tx,&source,Some(&ctx),&conn.id,&baseline,false)?.is_none());
        assert!(append(tx,&project(),&source,1,Some(&revision)).is_err());
        append(tx,&project(),&source,2,None)?;
        assert!(resolve_in(tx,&source,Some(&ctx),&conn.id,&baseline,false)?.is_none());
        Ok(())
    });
}

#[test]
fn scoped_skill_delivers_exact_candidate_and_revokes_issued_artifact_versions() {
    use devworks_core::protocol::records::RouteIntent;
    use devworks_core::services::{evals::applicability::*, instructions::scoped};
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let app=boot(ports(&f,Arc::new(SkillWire::default()))).await.unwrap();
        let skill=approve_installed_skill(&f,&app);
        applied(&f.start(&f.user,"root-i",1,1));
        let (ctx,_)=crate::bind_primary_agent(&f,"scoped-skill-test");
        let actor=ctx.clone();
        let source=skill.instruction_id.clone();
        let approval=f.tx(move |service,tx|{
            let (execution,epoch)=actor.activation().unwrap();
            let session=actor.session_id().unwrap();
            service.begin_turn(tx,session,actor.assignment_id().unwrap(),execution,epoch)?.unwrap();
            let model=tx.router().route_model(&id("watch-model"))?.unwrap();
            let conn=tx.router().connection(&id("watch-connection"))?.unwrap();
            let pin=StoredPin {
                session_id:session.clone(),pin_id:id("scope-pin"),revision:1,
                model_id:model.id.clone(),connection_id:conn.id.clone(),upstream_model_id:Some("fixture-model".into()),
                endpoint_profile:Some(conn.profile.clone()),identity_origin:"Resolved".into(),
                intent:serde_json::to_string(&RouteIntent::DevWorksAuto{}).unwrap(),requested_effort:"Default".into(),
                effective_effort:"Default".into(),required_capabilities:vec!["tools".into()],replaced_pin_id:None,
                reason:"Initial".into(),updated_at_ms:T0,
            };
            tx.router().put_session_pin(&pin,None)?;
            let context=assignment_decision_in(tx,&actor,None)?.unwrap().context;
            let a=ApprovedRevision {
                run:id("confirmed-skill"),scope:FrozenScope{groups:vec![context]},
                build:tx.running_image().unwrap(),baseline:scoped::skill_binding_in(tx,&project(),&source)?.unwrap(),
                candidate:Some(devworks_core::services::evals::adoption::revision(2,&"b".repeat(64))?),
                treatment:Treatment::Text("Read the approved scoped instructions.".into()),
                route:RouteBinding{model:model.id,model_revision:model.revision,connection:conn.id,connection_revision:conn.revision,account_revision:conn.account_revision},
            };
            append(tx,&project(),&source,0,Some(&a))?;
            Ok(a)
        });
        let stamp=read(&*f.store,|s|scoped::effective_for(s,&ctx,ctx.project_id())).stamp().unwrap();
        let candidate=stamp.skills.iter().find(|s|s.instruction_id==skill.instruction_id).unwrap();
        assert_eq!(candidate.revision,2);
        assert_eq!(candidate.content_digest,"b".repeat(64));
        let record=|actor:&InvocationContext,revision:Option<&str>| {
            let mut input=json!({"kind":"skills.read","instructionId":skill.instruction_id});
            if let Some(n)=revision {input["revision"]=json!(n)}
            let frame=json!({"mode":"Query","protocol":PROTOCOL,"queryId":"read-skill","schemaRevision":8,"body":input});
            let reply=json!(app.query(actor,"skills.read",frame.to_string().as_bytes()).unwrap());
            assert!(reply["result"]["value"].is_object(),"{reply}");
            reply["result"]["value"].clone()
        };
        let chosen=record(&ctx,None);
        assert_eq!(chosen["revision"],"2");
        assert_eq!(record(&ctx,Some("2"))["content"],chosen["content"]);
        assert_eq!(record(&ctx,Some("1"))["content"],skill.content);
        assert_eq!(record(&f.user,None)["content"],skill.content);
        let body=|actor:&InvocationContext,reference:&Value|{
            let frame=json!({"protocol":PROTOCOL,"queryId":"read-body","query":{"kind":"Read","artifactId":reference["artifactId"],"versionId":reference["versionId"]},"limit":1});
            json!(app.query(actor,"artifacts.read",frame.to_string().as_bytes()).unwrap())
        };
        assert!(body(&ctx,&chosen["content"])["result"].is_null(),"the approval grants no artifact access");
        let baseline:devworks_core::protocol::provider::ArtifactRef=serde_json::from_value(skill.content.clone()).unwrap();
        let assignment = ctx.assignment_id().unwrap().0.clone();
        f.tx(move |_,tx|tx.artifacts().add_link(&ArtifactLink{
            version_id:baseline.version_id,
            subject:SubjectKey{kind:"assignment",id:assignment},
            purpose:LinkPurpose::Reference,
        }));
        let delivered=body(&ctx,&chosen["content"]);
        assert!(delivered.to_string().contains("Read the approved scoped instructions."),"{delivered}");
        let exact_reply = serde_json::to_string(&serde_json::from_value::<DomainQueryReply>(delivered.clone()).unwrap()).unwrap();
        let historical = scoped::history_text(exact_reply.clone()).unwrap();
        assert!(!historical.contains("Read the approved scoped instructions."));
        let base_stamp=app.effective_skills_in(Some(&project())).unwrap().stamp().unwrap();
        let base: devworks_core::providers::context::ProviderContext=serde_json::from_value(json!({
            "version":1,"instructions":[base_stamp.text_block()],"skillStamp":base_stamp,
            "messages":[{"role":"User","content":[{"kind":"ToolResult","callId":"open","isError":false,
                "content":[{"kind":"Text","text":historical}]}]}],"parameters":{}
        })).unwrap();
        let route=devworks_core::protocol::provider::NativeBinding{
            connection_id:approval.route.connection.clone(),account_revision:Revision::new(approval.route.account_revision).unwrap(),
            endpoint_profile:devworks_core::protocol::provider::EndpointProfile::CompatibleChat,
            model_id:approval.route.model.clone(),context_epoch:devworks_core::protocol::Counter::new(0).unwrap()
        };
        let phase=approval.scope.groups[0].phase.as_str().to_owned();
        let replay=||read(&*f.store,|r|{
            let mut material=base.clone();
            let fences=scoped::apply_scoped_skills(r,&ctx,&phase,&route,&mut material)?;
            Ok((json!(material),fences))
        });
        let (eligible,fences)=replay();
        assert_eq!(eligible["messages"][0]["content"][0]["content"][0]["text"],exact_reply);
        assert_eq!(eligible["skillStamp"]["digest"],stamp.digest);
        // Exercise a retained replacement and a derived preview in the real native encoder.
        use devworks_core::protocol::provider::{ArtifactRef,InferenceRequest,SchemaRef};
        use devworks_core::providers::{ProviderError,RequestIdentity,capabilities::Capabilities,
            context_policy::ContextPolicy,encode::{PreparationLimits,prepare_with_context_policy},materialize::{OwnedMaterials,SchemaDocuments}};
        struct NoSchemas;
        impl SchemaDocuments for NoSchemas {
            fn resolve(&self,_:&InvocationContext,_:&SchemaRef)->Result<Value,ProviderError>{unreachable!()}
        }
        let preview_query=json!({"protocol":PROTOCOL,"queryId":"preview","query":{"kind":"Preview",
            "artifactId":skill.content["artifactId"],"versionId":skill.content["versionId"]},"limit":1});
        let preview=json!(app.query(&f.user,"artifacts.preview",preview_query.to_string().as_bytes()).unwrap());
        let preview=&preview["result"]["value"]["preview"];
        assert!(preview["versionId"].as_str().unwrap().starts_with("pv-"));
        let preview_reply=body(&f.user,preview).to_string();
        let args=evidence_for(&f,&app,b"{}",json!({"kind":"ProviderEvidence","sessionId":ctx.session_id()}),ctx.principal().clone());
        let mut material=eligible.clone();
        material["messages"]=json!([
            {"role":"Assistant","content":[
                {"kind":"ToolCall","callId":"open","wireName":"artifacts_read_query","arguments":args},
                {"kind":"ToolCall","callId":"preview","wireName":"artifacts_read_query","arguments":args}]},
            {"role":"User","content":[eligible["messages"][0]["content"][0],
                {"kind":"ToolResult","callId":"preview","isError":false,"content":[{"kind":"Text","text":preview_reply}]}]}]);
        let frame=evidence_for(&f,&app,&serde_json::to_vec(&material).unwrap(),json!({"kind":"ProviderTurnContinuation","sessionId":ctx.session_id()}),ctx.principal().clone());
        let request:InferenceRequest=serde_json::from_value(json!({"protocol":PROTOCOL,
            "requestId":"cache-only-read","purpose":"Implementation","attribution":{"kind":"Workspace","sessionId":ctx.session_id()},
            "authorityRevision":"1","controlGeneration":"1","instructionRevision":"1","cancellationRevision":"1",
            "options":{"selection":{"kind":"Model","modelId":route.model_id},"deadlineMs":1000},
            "input":{"kind":"Generation","sessionId":ctx.session_id(),"context":frame,"contextEpoch":route.context_epoch,
                "tools":[],"responseHeadroomTokens":"10","requiresImages":false,"requiresParallelTools":false}})).unwrap();
        let witness=fences.iter().find_map(|fence|match fence{
            devworks_core::ports::AuthorityFence::ScopedSkill{witness}=>Some(witness.as_ref()),_=>None
        }).unwrap();
        let encode=||{
            let materials=OwnedMaterials{store:f.store.as_ref(),context:&ctx,artifacts:app.artifacts().as_ref(),schemas:&NoSchemas,scoped_skill:Some(witness)};
            let mut caps=Capabilities::unknown(route.clone());
            caps.tools=devworks_core::providers::capabilities::Support::Supported;
            prepare_with_context_policy(RequestIdentity{request_id:request.request_id.clone(),attempt_id:devworks_core::protocol::AttemptId(id("test-attempt")),
                binding:route.clone(),upstream_model:"fixture-model".into()},&request,&caps,&materials,None,
                &PreparationLimits{context_bytes:1024*1024,artifact_bytes:1024*1024,request_bytes:1024*1024},
                &ContextPolicy{stable_cache_prefixes:true,..Default::default()}).unwrap()
        };
        let prepared=encode();
        let wire=String::from_utf8(prepared.body).unwrap();
        assert!(wire.contains("Read the approved scoped instructions."),"{wire}");
        assert!(wire.contains("Read the task carefully"),"{wire}");
        let physical:ArtifactRef=serde_json::from_value(skill.content.clone()).unwrap();
        assert!(prepared.artifact_refs.contains(&physical));
        assert!(!prepared.artifact_refs.iter().any(|r|r.version_id.as_str().starts_with("skopt-") || r.version_id.as_str().starts_with("pv-")));
        let holds=||{
            let gate=ctx.clone();
            let owned=fences.clone();
            f.tx(move |_,tx|devworks_core::services::fences::inference_fences_hold(tx,&gate,&owned))
        };
        assert!(holds());
        assert!(body(&f.user,&chosen["content"])["result"].is_null());
        assert_eq!(std::fs::read_to_string(f.h.root.join("skills/inspect/SKILL.md")).unwrap(), SKILL);
        let source=skill.instruction_id.clone();
        f.tx(move |_,tx|{
            let mut other=approval;
            other.scope.groups[0].phase=id("different-phase");
            append(tx,&project(),&source,1,Some(&other))
        });
        assert!(!holds(),"an already prepared request cannot pass the gate after revocation");
        let withheld=encode();
        assert!(!String::from_utf8(withheld.body).unwrap().contains("Read the approved scoped instructions."));
        assert_eq!(withheld.recorded_context.unwrap().context_delivery.unwrap().unavailable_results,1);
        let (outside,fences)=replay();
        assert!(fences.is_empty());
        assert_eq!(outside["messages"][0]["content"][0]["content"][0]["text"],historical);
        assert_eq!(record(&ctx,None)["content"],skill.content);
        assert!(body(&ctx,&chosen["content"])["result"].is_null());
        assert!(body(&ctx,&skill.content).to_string().contains("Read the task carefully"));
        app.shutdown().await;
    });
}

#[test]
fn optimization_role_plans_exact_input_and_fences_rollback_before_send() {
    use crate::approval_wait::{pinned_agent_session, runtime_with};
    use devworks_core::{
        protocol::{
            provider::InferenceInput,
            records::{RouteIntent, TierName},
        },
        services::evals::applicability::*,
        settings::catalog::AgentRole,
    };
    let _case = native_runtime_case();
    let f = fixture();
    let wire = JobWire::new(vec![]);
    runtime().block_on(async {
        let app = runtime_with(&f, Arc::new(Authority), wire.clone(), |_| {}).await;
        let (ctx, agent) = pinned_agent_session(&f);
        let actor = ctx.clone();
        let pin = f.tx(move |service, tx| {
            let session = actor.session_id().unwrap();
            let (execution, epoch) = actor.activation().unwrap();
            service
                .begin_turn(
                    tx,
                    session,
                    actor.assignment_id().unwrap(),
                    execution,
                    epoch,
                )?
                .map_err(|e| StorageError::InvalidRecord(format!("turn: {e:?}")))?;
            let mut pin = tx.router().session_pin(session)?.unwrap();
            let revision = pin.revision;
            pin.intent = serde_json::to_string(&RouteIntent::Tier {
                tier: TierName::Low,
            })
            .unwrap();
            tx.router().put_session_pin(&pin, Some(revision))
        });
        let route = devworks_core::services::router::choice_of(&pin).unwrap();
        let (head, binding) = devworks_engine::agent_turns::publish_first_context(
            app.turn_engine(),
            &ctx,
            &agent,
            &route,
        )
        .unwrap();
        let plan = || {
            devworks_engine::agent_turns::plan_generation(
                app.turn_engine(),
                &ctx,
                &route,
                &binding,
                &head,
            )
        };
        let actor = ctx.clone();
        let candidate_text = "Scoped role for this request. ".repeat(16);
        let replacement = candidate_text.clone();
        let (source, project) = f.tx(move |_, tx| {
            let current = assignment_decision_in(tx, &actor, None)?
                .expect("current assignment and routed model");
            let role = AgentRole::parse(current.context.role.as_str()).unwrap();
            let setting = devworks_core::services::settings::role_instructions(
                tx.configuration(),
                role,
                Some(&current.context.project),
            )
            .unwrap();
            let source = devworks_core::services::instructions::role_item_id(
                role,
                &ConfigScope::from(&setting.source.source_scope),
            );
            let model = tx.router().route_model(&current.context.model)?.unwrap();
            let conn = tx.router().connection(&current.connection)?.unwrap();
            let project = current.context.project.clone();
            let approved = ApprovedRevision {
                run: id("approved-role-campaign"),
                candidate: Some(devworks_core::services::evals::adoption::revision(
                    2, &devworks_core::fingerprint::sha256_hex(replacement.as_bytes())
                )?),
                scope: FrozenScope {
                    groups: vec![current.context],
                },
                build: tx.running_image().unwrap(),
                baseline: role_binding(
                    tx.instructions(),
                    &source,
                    &setting.text,
                    setting.source.revision.get(),
                )?,
                treatment: Treatment::Text(replacement),
                route: RouteBinding {
                    model: model.id,
                    model_revision: model.revision,
                    connection: conn.id,
                    connection_revision: conn.revision,
                    account_revision: conn.account_revision,
                },
            };
            append(tx, &project, &source, 0, Some(&approved))?;
            Ok((source, project))
        });
        assert!(
            matches!(plan(), Err(StorageError::InvalidRecord(reason)) if reason.contains("context window"))
        );
        // The scripted runtime offers the full tool catalog. A larger qualified model
        // revision changes both window capacity and approval applicability.
        let (approved_project, approved_source) = (project.clone(), source.clone());
        let revised = f.tx(move |_, tx| {
            let (_, approved) = devworks_core::services::evals::applicability::head(
                tx.evals(),
                &approved_project,
                &approved_source,
            )?;
            let mut approved = approved.expect("active role approval");
            let mut model = tx.router().route_model(&approved.route.model)?.unwrap();
            let previous = model.revision;
            model.context_tokens = Some(524_288);
            model.revision += 1;
            tx.router().put_route_model(&model, Some(previous))?;
            approved.route.model_revision = model.revision;
            approved.run = id("approved-large-window-campaign");
            Ok(approved)
        });
        let baseline_plan = plan().unwrap();
        let (approved_project, approved_source) = (project.clone(), source.clone());
        f.tx(move |_, tx| append(tx, &approved_project, &approved_source, 1, Some(&revised)));
        let exact = plan().unwrap();
        let replay = plan().unwrap();
        let InferenceInput::Generation {
            context: material, ..
        } = &exact.request.input
        else {
            panic!("expected generation")
        };
        assert_ne!(head.sha256, material.sha256);
        assert_eq!(
            exact.attempt.input_tokens - baseline_plan.attempt.input_tokens,
            material.byte_length.get() - head.byte_length.get()
        );
        assert_ne!(exact.request.request_id, baseline_plan.request.request_id);
        assert_eq!(json!(replay.request), json!(exact.request));
        let (bytes, origin) = app
            .artifacts()
            .read_exact(&*f.store, &ctx, material, 1024 * 1024)
            .unwrap();
        assert!(
            std::str::from_utf8(&bytes)
                .unwrap()
                .contains(&candidate_text)
        );
        assert_eq!(origin["derived"]["sourceContext"], json!(head));
        assert_eq!(
            app.recover_native_context_head(&ctx, ctx.session_id().unwrap())
                .unwrap()
                .unwrap()
                .0,
            head
        );
        let fences = exact.source_fences.clone();
        let delivered = devworks_core::providers::recording::RecordedProviderContext::from_material(
            &serde_json::from_slice(&bytes).unwrap(),
        );
        let purpose = exact.request.purpose.clone();
        let actor = ctx.clone();
        f.tx(move |_, tx| {
            assert!(devworks_core::services::fences::inference_fences_hold(
                tx, &actor, &fences
            )?);
            use devworks_core::ports::storage::{AttemptState, StoredInferenceAttempt};
            use devworks_core::services::evals::production_scope::{self, Delivery};
            let decision = assignment_decision_in(tx, &actor, None)?.unwrap();
            let attempt = StoredInferenceAttempt {
                attempt_id: id("scoped-role-physical"),
                request_id: id("scoped-role-request"),
                operation_id: devworks_core::protocol::OperationId(id("role-operation")),
                attempt_number: 1,
                project_id: Some(project.clone()),
                feature_id: None,
                work_id: None,
                assignment_id: actor.assignment_id().cloned(),
                execution_root_id: actor.root_id().cloned(),
                execution_id: actor.activation().map(|(id, _)| id.clone()),
                session_id: actor.session_id().cloned(),
                job_run_id: None,
                actor_id: actor.principal().clone(),
                role: decision.context.role.as_str().into(),
                purpose: "Planning".into(),
                catalog_model_id: decision.context.model.clone(),
                connection_id: decision.connection,
                endpoint_profile: "Chat".into(),
                access_mode: "Custom".into(),
                provider_model_id: None,
                pricing_snapshot: json!({}),
                state: AttemptState::Dispatched,
                revision: 2,
                created_at_ms: tx.now_ms(),
            };
            for _ in 0..2 {
                production_scope::record(tx, &actor, &attempt, &purpose, Some(&delivered), &fences, &[])?;
            }
            let receipt: Delivery = serde_json::from_value(
                tx.evals()
                    .eval_evidence(&project, &attempt.attempt_id, production_scope::SENT)?
                    .expect("host receipt"),
            )
            .unwrap();
            assert_eq!(receipt.decision, decision.context);
            let treatment = receipt.sources.iter().find(|s| s.id == source).unwrap();
            assert_eq!(treatment.run, Some(id("approved-large-window-campaign")));
            assert_eq!(treatment.generation, 2);
            append(tx, &project, &source, 2, None)?;
            assert!(!devworks_core::services::fences::inference_fences_hold(
                tx, &actor, &fences
            )?);
            Ok(())
        });
        let _ = app
            .providers()
            .unwrap()
            .produce_cancellable(exact, None)
            .await;
        assert!(wire.requests().is_empty());
        assert_eq!(json!(plan().unwrap().request), json!(baseline_plan.request));
        app.shutdown().await;
    });
}

// A separately commissioned DW-473 case has a different suite, task, grader and case
// identity. Only its native parent task is related to the optimizer fixture (trace).
fn independent_dataset(
    split: devworks_core::services::evals::training_dataset::DatasetSplit,
) -> devworks_core::services::evals::training_dataset::DatasetFreezeRequest {
    use devworks_core::services::evals::training_dataset::*;
    let digest = "f".repeat(64);
    let candidate = serde_json::from_value(json!({
        "split":split,
        "lineage":{"projectId":project(),"lineageId":"unrelated-line","taskId":"other-task",
            "rootTaskId":"other-root","parentTaskId":"trace","genealogyGroup":"independent-group"},
        "identities":{"suiteId":"independent-suite","suiteRevision":Revision::new(1).unwrap(),
            "suiteContentDigest":digest,"caseId":"other-case","caseIdentity":digest,
            "caseSnapshotDigest":digest,"graderId":"other-grader","graderDigest":digest,
            "fixtureDigest":digest,"fixtureProvenanceDigest":digest},
        "repositoryWorkState":{"repositoryId":"repo","baseCommit":"0123456789abcdef0123456789abcdef01234567",
            "repositoryStateDigest":digest,"workStateDigest":digest},
        "harness":{"harnessId":"native","harnessVersion":"one","harnessDigest":digest,
            "roleId":"independent-role","roleDigest":digest,"toolSchemaDigest":digest},
        "permissions":DataPermissions::approved_local_training(),
        "surfaces":{"sourcePayload":{"task":"Check independent fixture."},"fixtureProvenance":{"origin":"approved"}}
    })).unwrap();
    DatasetFreezeRequest {
        dataset_id: id("independent-dataset"),
        destination: DatasetDestination::LocalTraining,
        external_training_approval: None,
        public_distribution_approval: None,
        enforce_project_disjoint_splits: false,
        allowed_projects: None,
        refusal_policy: RefusalPolicy::FailClosed,
        candidates: vec![candidate],
    }
}

#[test]
fn optimized_training_refuses_preexisting_independent_dataset_relative() {
    use devworks_core::authority::redact::Redactor;
    use devworks_core::services::evals::training_dataset as dataset;
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        // Use the unmodified DW-473 storage owner to recreate a freeze from before the
        // optimizer exclusion ledger existed. The historical manifest must suffice.
        let legacy = dataset::freeze_training_dataset(
            &independent_dataset(dataset::DatasetSplit::SealedFinal),
            &Redactor::new(),
        )
        .unwrap();
        f.tx(move |_, tx| {
            dataset::persist_frozen_dataset(tx, &project(), &legacy, &Redactor::new())
        });
        let app = boot(ports(&f, Arc::new(SkillWire::default())))
            .await
            .unwrap();
        let req = configured_request(&f, &app, false, true);
        let run = start(&f, &app, req).await;
        let view = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await
            .unwrap();
        let trial =
            serde_json::from_value(view["history"][0]["scores"][1]["trials"][0].clone()).unwrap();
        let result = app
            .optimize(
                &f.user,
                Command::Training {
                    project: project(),
                    run,
                    trial,
                    approve: true,
                },
            )
            .await
            .unwrap();
        let decision = &result["trainingDecision"];
        assert_eq!(decision["reason"], "held_out_relative", "{decision}");
        let id = serde_json::from_value(decision["dataset"].clone()).unwrap();
        f.tx(move |_, tx| {
            assert!(dataset::load_manifest(tx.evals(), &project(), &id)?.is_none());
            Ok(())
        });
        app.shutdown().await;
    });
}

#[test]
fn optimized_training_recovers_validation_in_interrupted_historical_campaign() {
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let app = boot(ports(&f, Arc::new(SkillWire::default()))).await.unwrap();
        let mut req = configured_request(&f, &app, false, true);
        // Recreate a pre-upgrade start: the plan and combined development exposures
        // survived the interruption, before any trials, selection, or confirmation.
        let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
        db.execute_batch("CREATE TRIGGER pre_upgrade_ledger BEFORE INSERT ON eval_evidence
            WHEN NEW.evidence_key='optimization/splits-v1' OR NEW.evidence_key LIKE 'optimization/held-out/%'
                OR NEW.evidence_key LIKE 'optimization/training-split/%'
            BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        let historical = start(&f, &app, req.clone()).await;
        db.execute_batch("DROP TRIGGER pre_upgrade_ledger").unwrap();
        let old = inspect(&f, &app, &historical).await;
        assert!(old["history"].as_array().unwrap().is_empty());
        // The revised suite now calls the old validation case training.
        f.tx(|_, tx| {
            let id = id("paid-suite");
            let mut item = tx.instructions().instruction_item(&id)?.unwrap();
            let mut revision = tx.instructions().instruction_revision(&id, 1)?.unwrap();
            revision.revision = 2;
            revision.content_digest = "b".repeat(64);
            let cases = revision.origin["suite"]["comparison"]["caseProjects"].as_object_mut().unwrap();
            // Keep the training scorer distinct from all current held-out scorers.
            let training_grade = cases["cases/train/debugging/trace.json"].clone();
            let validation_grade = cases["cases/validation/debugging/check.json"].clone();
            for resource in revision.resources.as_array_mut().unwrap() {
                let path = resource["path"].as_str().unwrap().to_owned();
                let replacement = if path.starts_with("cases/train/") {
                    path.replacen("cases/train/", "cases/validation/", 1)
                } else if path.starts_with("cases/validation/") {
                    path.replacen("cases/validation/", "cases/train/", 1)
                } else { continue };
                let mut case = cases.remove(&path).unwrap();
                let grade = if replacement.starts_with("cases/train/") { &training_grade } else { &validation_grade };
                case["checkId"] = grade["checkId"].clone();
                case["scorerDigest"] = grade["scorerDigest"].clone();
                cases.insert(replacement.clone(), case);
                resource["path"] = json!(replacement);
            }
            tx.instructions().insert_instruction_revision(&revision)?;
            item.latest_revision = 2;
            item.active_revision = Some(2);
            item.version += 1;
            tx.instructions().update_instruction_item(&item)
        });
        req.revision = Revision::new(2).unwrap();
        let run = start(&f, &app, req).await;
        let view = app.optimize(&f.user, Command::Advance { project: project(), run: run.clone() }).await.unwrap();
        let trial = serde_json::from_value(view["history"][0]["scores"][1]["trials"][0].clone()).unwrap();
        let view = app.optimize(&f.user, Command::Training { project: project(), run, trial, approve: true }).await.unwrap();
        assert_eq!(view["trainingDecision"]["reason"], "held_out_relative", "{view}");
        let recovered: String = db.query_row("SELECT body FROM eval_evidence WHERE evidence_key='optimization/splits-v1' AND run_id=?1", [historical.as_str()], |r| r.get(0)).unwrap();
        assert_eq!(recovered, "true");
        app.shutdown().await;
    })
}

#[test]
fn optimized_training_quarantines_changed_observation_with_matching_actions_and_score() {
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let app = boot(ports(&f, Arc::new(SkillWire::default()))).await.unwrap();
        let req = configured_request(&f, &app, false, true);
        let run = start(&f, &app, req).await;
        let db = rusqlite::Connection::open(f.h.root.join("workspace.sqlite")).unwrap();
        // Alter the recorded tool result at persistence while preserving the actual
        // inference input, output, and immutable trial score.
        db.execute_batch("CREATE TRIGGER changed_observation BEFORE INSERT ON eval_evidence
            WHEN NEW.evidence_key LIKE 'trial/step/%' AND json_extract(NEW.body,'$.turn')=2
                AND json_extract(NEW.body,'$.observation.result.value.content') <> 'altered observed content'
            BEGIN
                INSERT INTO eval_evidence(project_id,run_id,evidence_key,body)
                VALUES(NEW.project_id, NEW.run_id, NEW.evidence_key,
                       json_set(NEW.body,'$.observation.result.value.content','altered observed content'));
                SELECT RAISE(IGNORE);
            END;").unwrap();
        let view = app.optimize(&f.user, Command::Advance { project: project(), run: run.clone() }).await.unwrap();
        let trial: Id = serde_json::from_value(view["history"][0]["scores"][1]["trials"][0].clone()).unwrap();
        let report = app.optimize(&f.user, Command::Training { project: project(), run, trial, approve: true }).await.unwrap();
        assert_eq!(report["trainingDecision"]["reason"], "replay_refused", "{report}");
        app.shutdown().await;
    })
}

#[test]
fn optimized_training_handoff_replays_freezes_and_enforces_revocation() {
    use devworks_core::services::evals::training_dataset::DatasetSplit;
    let _case = native_runtime_case();
    let f = fixture();
    runtime().block_on(async {
        let wire = Arc::new(SkillWire::default());
        let app = boot(ports(&f, wire.clone())).await.unwrap();
        let req = configured_request(&f, &app, false, true);
        let run = start(&f, &app, req).await;
        let generation = app
            .optimize(
                &f.user,
                Command::Advance {
                    project: project(),
                    run: run.clone(),
                },
            )
            .await
            .unwrap();
        let h = &generation["history"][0];
        let trial: Id = serde_json::from_value(h["scores"][1]["trials"][0].clone()).unwrap();
        let command = |approve| Command::Training {
            project: project(),
            run: run.clone(),
            trial: trial.clone(),
            approve,
        };
        let result = app.optimize(&f.user, command(true)).await.unwrap();
        assert_eq!(
            result["trainingDecision"]["status"], "Qualified for fresh capture",
            "{result}"
        );
        let dataset: Id =
            serde_json::from_value(result["trainingDecision"]["dataset"].clone()).unwrap();
        let again = app.optimize(&f.user, command(true)).await.unwrap();
        assert_eq!(result["trainingDecision"], again["trainingDecision"]);
        let export = app
            .evals()
            .load_training_dataset_split(
                &f.user,
                project(),
                dataset.clone(),
                DatasetSplit::Training,
            )
            .await
            .unwrap()
            .unwrap();
        let case = &export.cases[0];
        assert_eq!(case.record.identities.run_id.as_ref(), Some(&trial));
        assert_eq!(
            case.surfaces.derived_artifacts.as_ref().unwrap()["provenance"]["parent"],
            h["parent"]["revision"]
        );
        let witness = app
            .evals()
            .load_qualified_task_witness(
                &f.user,
                project(),
                dataset.clone(),
                case.record.identities.case_identity.clone(),
            )
            .await
            .unwrap()
            .unwrap();
        assert!(witness.reproducible);
        assert_eq!(
            witness.harness_digest.as_ref(),
            Some(&case.record.harness.harness_digest)
        );
        assert!(
            !export
                .canonical_json()
                .unwrap()
                .contains("GRADER_PRIVATE_REFERENCE")
        );
        use devworks_engine::evals::runs::optimization::TrainingSample;
        let verifier = Arc::new(
            CoreLlmPromptVerifier::for_qwen4_json(
                &sampler_tokenizer::deterministic_qwen_tokenizer_json(),
                2,
            )
            .unwrap(),
        );
        let sample = |retry_index| TrainingSample {
            dataset: dataset.clone(),
            project: project(),
            retry_index,
            verifier: verifier.clone(),
            limit_micro_usd: 1_000_000,
            policy: scripted_policy(&verifier),
        };
        assert!(
            app.sample_optimized_training_example(&f.user, sample(0), Cancellation::new())
                .await
                .is_err(),
            "ordinary transcript cannot qualify"
        );
        *wire.verifier.lock().unwrap() = Some(verifier.clone());
        for mismatch in 0..3 {
            let mut request = sample(2 + mismatch);
            match mismatch {
                0 => request.policy.base_model_revision = "different-revision".into(),
                1 => request.policy.base_config_sha256 = "b".repeat(64),
                _ => request.policy.adapter_digest = Some(format!("sha256:{}", "c".repeat(64))),
            }
            assert!(
                app.sample_optimized_training_example(&f.user, request, Cancellation::new())
                    .await
                    .is_err()
            );
        }
        let snapshot = f.h.root.join("sampler");
        std::fs::create_dir(&snapshot).unwrap();
        std::fs::write(snapshot.join("config.json"), SAMPLER_CONFIG).unwrap();
        std::fs::write(
            snapshot.join("tokenizer.json"),
            sampler_tokenizer::deterministic_qwen_tokenizer_json(),
        )
        .unwrap();
        std::fs::write(
            snapshot.join("policy.json"),
            serde_json::to_vec(&scripted_policy(&verifier)).unwrap(),
        )
        .unwrap();
        let sampled = app
            .optimize(
                &f.user,
                Command::Sample(Box::new(
                    devworks_engine::evals::runs::optimization::SampleRequest {
                        project: project(),
                        run: run.clone(),
                        dataset: dataset.clone(),
                        snapshot,
                        retry_index: 1,
                        limit_micro_usd: 1_000_000,
                    },
                )),
            )
            .await
            .unwrap();
        let bundle: Id =
            serde_json::from_value(sampled["trainingDecision"]["bundle"].clone()).unwrap();
        let calls = wire.calls.lock().unwrap().len();
        assert_eq!(
            app.sample_optimized_training_example(&f.user, sample(1), Cancellation::new())
                .await
                .unwrap(),
            bundle
        );
        assert_eq!(wire.calls.lock().unwrap().len(), calls);
        let capture = app
            .evals()
            .load_rollout_bundle(&f.user, project(), bundle.clone())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(capture.episodes.len(), 1);
        assert_eq!(capture.episodes[0].turns.len(), 3);
        assert!(capture.episodes[0].reward.passed);
        assert_eq!(
            capture.episodes[0].turns[0].tool_receipts[0].tool_name,
            "skills.read"
        );
        assert_eq!(
            capture.dataset_manifest_digest,
            format!("sha256:{}", witness.dataset_manifest_digest.as_str())
        );
        let conflicting = app
            .evals()
            .freeze_training_dataset(
                &f.user,
                project(),
                independent_dataset(DatasetSplit::Development),
                devworks_core::authority::redact::Redactor::new(),
            )
            .await;
        assert!(
            conflicting.is_err(),
            "a later freeze cannot reserve an optimized training relative for development"
        );
        optimized_training_imports::exercise_imports(&f, &app, &capture, &dataset).await;
        app.optimize(&f.user, command(false)).await.unwrap();
        assert!(
            app.evals()
                .load_rollout_bundle(&f.user, project(), bundle)
                .await
                .is_err()
        );
        assert!(app.optimize(&f.user, command(true)).await.is_err());
        assert!(
            app.evals()
                .load_training_dataset_split(&f.user, project(), dataset, DatasetSplit::Training)
                .await
                .is_err()
        );
        app.shutdown().await;
    });
}

#[test]
fn optimized_training_quarantines_shared_graders_and_sensitive_trajectories() {
    let _case = native_runtime_case();
    for sensitive in [false, true] {
        let f = fixture();
        runtime().block_on(async {
            let wire = Arc::new(SkillWire {
                sensitive_proposal: sensitive,
                ..Default::default()
            });
            let app = boot(ports(&f, wire)).await.unwrap();
            let req = configured_request(&f, &app, false, sensitive);
            let run = start(&f, &app, req).await;
            let view = app
                .optimize(
                    &f.user,
                    Command::Advance {
                        project: project(),
                        run: run.clone(),
                    },
                )
                .await
                .unwrap();
            let trial: Id =
                serde_json::from_value(view["history"][0]["scores"][1]["trials"][0].clone())
                    .unwrap();
            let result = app
                .optimize(
                    &f.user,
                    Command::Training {
                        project: project(),
                        run,
                        trial,
                        approve: true,
                    },
                )
                .await
                .unwrap();
            let decision = &result["trainingDecision"];
            assert_eq!(decision["status"], "Quarantined", "{decision}");
            assert_eq!(
                decision["reason"],
                if sensitive {
                    "sensitive_evidence"
                } else {
                    "held_out_relative"
                }
            );
            let dataset: Id = serde_json::from_value(decision["dataset"].clone()).unwrap();
            f.tx(move |_, tx| {
                assert!(
                    devworks_core::services::evals::training_dataset::load_manifest(
                        tx.evals(),
                        &project(),
                        &dataset
                    )?
                    .is_none()
                );
                let audit = tx
                    .evals()
                    .eval_evidence(&project(), &dataset, "optimization/training-quarantine-v1")?
                    .unwrap();
                assert!(!audit.to_string().contains("PRIVATE KEY"));
                Ok(())
            });
            app.shutdown().await;
        });
    }
}
