//! Drive optimization through the native owner API with real SQLite, a real skill
//! directory, approved suite revisions and a scripted provider transport.
use super::*;
use devworks_adapters::fs::skills::NativeSkillFiles;
use devworks_adapters::index::NativeSourceTree;
use devworks_adapters::storage::sqlite::{SqliteConfig, SqliteStore};
use devworks_core::protocol::provider::Digest;
use devworks_core::services::artifacts::{host::HostArtifactPublication, version_ref};
use devworks_core::services::evals::comparison::rsi::{Limits, Resource};
use devworks_core::services::instructions::SkillRoots;
use devworks_engine::Runtime;
use devworks_engine::evals::runs::optimization::{Command, Request};
use devworks_engine::runtime::InstructionComposition;

const SKILL: &str = "---\nname: inspect\ndescription: Inspect a task\n---\nRead the task carefully before answering.";
const PROPOSE: &str = r#"[{"hypothesis":"Make the answer direct","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nAnswer directly."},{"hypothesis":"Pause for context","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nCheck context before answering."}]"#;
const REFINE: &str = r#"[{"hypothesis":"Improve precision","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nAnswer precisely."},{"hypothesis":"Use a summary","replacement":"---\nname: inspect\ndescription: Inspect a task\n---\nSummarize the task."}]"#;
const FAIL: &str = r#"{"answer":"incorrect"}"#;

fn project() -> ProjectId {
    ProjectId(id("project-a"))
}

fn fixture() -> Fx {
    let h = Harness::new();
    let mut config = SqliteConfig::new(
        h.root.clone(),
        h.clock(),
        h.ids.clone(),
        ActorId(id("host")),
    );
    config.running_image = Some(Digest::try_from("e".repeat(64)).unwrap());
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

fn split_suite(f: &Fx, private_skill: Option<&Id>) {
    let mut resources = Vec::new();
    let mut projects = json!({});
    for (name, path, task) in [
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
    ] {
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
        let frozen = FrozenTrial::freeze(serde_json::from_value(case.clone()).unwrap()).unwrap();
        let resource = seed_text_in(f, name, None, &case.to_string(), true);
        resources.push(
            json!({"path":path,"artifact":resource,"sha256":resource["sha256"],
            "byteCount":resource["byteLength"],"executable":false}),
        );
        projects[path] = json!({"project":"project-a","caseIdentity":frozen.case_identity(),
            "snapshot":frozen.identity(),"fixture":frozen.fixture_digest(),"checkId":"finish",
            "scorerDigest":frozen.measurement_digest(&id("finish"))});
    }
    let source = json!({"checks":[{"id":"finish","ruleRef":"EVAL-10","measurement":"Proxy",
        "predicate":{"kind":"ToolSucceeded","operation":"skills.read"}}],
        "measures":[{"kind":"Skill","name":"inspect"}],"exceptions":[],
        "comparison":{"targetMetric":"finish","metrics":[{"checkId":"finish",
          "direction":"higher_is_better","method":"difference_in_mean_run_pass_rates","uncertainty":"hoeffding",
          "confidence":0.95,"minimumEffect":0.1,"minimumSample":1,"minimumCoverage":1.0,"provisional":false}],
          "caseProjects":projects}});
    let doc = seed_text_in(
        f,
        "optimization-suite-doc",
        None,
        "# Review task outcomes",
        true,
    );
    insert_approved_suite(f, doc, source, resources);
}

fn evidence(f: &Fx, app: &Runtime, bytes: &[u8], provenance: Value) -> Value {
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
                owner: ActorId(id("host")),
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

fn request_with_skill_visibility(f: &Fx, app: &Runtime, private_skill: bool) -> Request {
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
    split_suite(f, private_skill.then_some(&skill.instruction_id));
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
        suite: id("paid-suite"),
        revision: Revision::new(1).unwrap(),
        model: id("watch-model"),
        subject: serde_json::from_value(json!({"kind":"Skill","name":"inspect"})).unwrap(),
        source: skill.instruction_id.clone(),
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
    assert!(quote["estimatedMicroUsd"].as_i64().unwrap() > 0, "{quote}");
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
    proposals: AtomicUsize,
    stop_after_first_generation: bool,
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
        let text = messages.last().unwrap()["content"].as_str().unwrap();
        let prompt: Value = serde_json::from_str(text).unwrap_or(Value::Null);
        let reply = if let Some(transcript) = prompt["transcript"].as_array() {
            match transcript.as_slice(){
                []=>{
                    let system=messages[0]["content"].as_str().unwrap();
                    let line=system.lines().find(|s|s.starts_with("- inspect (")).unwrap();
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
                0 => PROPOSE.to_owned(),
                1 if self.stop_after_first_generation => "[]".to_owned(),
                1 => REFINE.to_owned(),
                _ => panic!("unexpected proposer request"),
            }
        };
        self.calls.lock().unwrap().push(payload);
        let frame = json!({"choices":[{"index":0,"delta":{"content":reply},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":100,"completion_tokens":128,"total_tokens":228}});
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
        let revision = ApprovedRevision {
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
