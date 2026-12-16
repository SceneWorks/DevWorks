//! Runs the paired policy and approval owners with an actual confined build worker.
use super::*;
use devworks_core::{
    protocol::Counter,
    protocol::provider::{ArtifactRef, Digest},
    protocol::support::{BoundedList, BoundedText},
    services::evals::{
        adoption,
        builds::{AuthorizedPair, ReleaseImage, ReleasePair},
        comparison::*,
        measurement,
        trial::{BuildArm, SubjectRevision, TrialReceipt, load_receipt},
    },
};
use devworks_engine::trials::{
    FrozenTrial,
    build::{BuildTrials, BundledManagedWorker},
};
use std::path::Path;

fn sha256(bytes: &[u8]) -> Digest {
    Digest::try_from(devworks_core::fingerprint::sha256_hex(bytes)).unwrap()
}

fn native_task(
    runtime: &devworks_engine::Runtime,
    owner: &InvocationContext,
    project: &ProjectId,
    directory: &Path,
    cases: &[FrozenTrial],
) -> (BuildTrials, ArtifactRef) {
    let baseline = std::fs::read(directory.join("baseline")).unwrap();
    let candidate = std::fs::read(directory.join("candidate")).unwrap();
    let image = |name: &str, bytes: &[u8]| ReleaseImage {
        source_commit: std::fs::read_to_string(directory.join(format!("{name}.commit"))).unwrap(),
        revision: SubjectRevision {
            revision: Revision::new(1).unwrap(),
            content: sha256(bytes),
        },
        byte_length: bytes.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    let pair = ReleasePair {
        schema: "devworks-build-trial-pair/v1".into(),
        repository: "SceneWorks/DevWorks".into(),
        project: project.clone(),
        subject: id("devworks-app"),
        operating_system: std::env::consts::OS.into(),
        architecture: std::env::consts::ARCH.into(),
        worker_protocol: 1,
        public_cases: cases.iter().map(FrozenTrial::case_identity).collect(),
        baseline: image("baseline", &baseline),
        candidate: image("candidate", &candidate),
    };
    let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
    let signed = serde_json::to_vec(&pair).unwrap();
    let signature = ed25519_dalek::Signer::sign(&key, &signed).to_bytes();
    let authority = AuthorizedPair::verify(
        key.verifying_key().as_bytes(),
        &sha256(&signed),
        &signed,
        &signature,
    )
    .unwrap();
    let task = runtime
        .artifacts()
        .publish_build_image(
            runtime.store().as_ref(),
            owner,
            &authority,
            BuildArm::Candidate,
            &mut candidate.as_slice(),
        )
        .unwrap();
    let builds = BuildTrials::native(
        authority,
        Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
    );
    (builds, task)
}

#[derive(Clone, Copy)]
enum AutomaticCase {
    Approved,
    PrivateCase,
    Withdrawn,
    AssignmentWithdrawnWhileJudging,
}

async fn automatic_suite(
    f: &Fx,
    app: &Arc<devworks_engine::Runtime>,
    project: &ProjectId,
    assignment: &AssignmentId,
    cases: &[FrozenTrial],
    wire: &AutoWire,
    scenario: AutomaticCase,
) -> Option<Id> {
    use super::super::scheduled_inference::{job_command, seed_text_in};
    use devworks_core::services::evals::runs;
    let artifacts: Vec<_> = cases
        .iter()
        .zip(["managed-case-a", "managed-case-b"])
        .map(|(case, id)| {
            seed_text_in(
                f,
                id,
                None,
                &serde_json::to_string(case.private_snapshot()).unwrap(),
                true,
            )
        })
        .collect();
    let rubric = matches!(scenario, AutomaticCase::AssignmentWithdrawnWhileJudging).then(|| {
        seed_text_in(
            f,
            "managed-judge",
            None,
            &json!({
                "id":"assignment-fence","revision":"1","rule_reference":"Check the result",
                "measurement":"Proxy","instructions":"Accept a completed answer.",
                    "judge":{"model":"watch-model","max_tokens":128,"temperature":null,"votes":3}
            })
            .to_string(),
            true,
        )
    });
    approved_suite_cases_with_artifacts(
        f,
        cases,
        "held-out-origin",
        artifacts,
        !matches!(scenario, AutomaticCase::PrivateCase),
        rubric,
    );
    job_command(
        f,
        app,
        runs::CONFIGURE,
        "enable-auto-managed-suite",
        41,
        json!({
            "projectId":project,"suiteId":"managed-suite","expectedRevision":"1",
            "enabled":true,"autoRunProposals":true,"modelId":"watch-model","repetitions":"1",
            "maxTokens":"4096","limitMicroUsd":"10000000","managedAssignmentId":assignment
        }),
    );
    let proposal = stage(f, app, &f.agent);
    use super::super::scheduled_inference::suite_runs::{wait_proposal_run, wait_suite_terminal};
    let run = wait_proposal_run(f, &json!(proposal), "4").await;
    // Each arm independently measures and confines the app-bundled worker.
    let output = tokio::time::timeout(Duration::from_secs(180), wait_suite_terminal(f, app, &run))
        .await
        .expect("automatic managed suite did not finish");
    if !matches!(scenario, AutomaticCase::Approved) {
        assert_eq!(output["state"], "Unavailable", "{output}");
        let requests = wire.requests.lock().unwrap();
        match scenario {
            AutomaticCase::PrivateCase => {
                assert!(requests.is_empty());
                assert!(
                    output
                        .to_string()
                        .contains("keeps one or more cases private")
                );
            }
            AutomaticCase::Withdrawn => {
                assert_eq!(
                    requests.len(),
                    1,
                    "No new send may follow suite withdrawal."
                );
            }
            AutomaticCase::AssignmentWithdrawnWhileJudging => {
                assert_eq!(
                    requests.iter().filter(|r| is_rubric_request(r)).count(),
                    1,
                    "Expected the first vote and a refusal of the next one. Run: {output}"
                );
                assert!(is_rubric_request(requests.last().unwrap()));
            }
            AutomaticCase::Approved => unreachable!(),
        }
        drop(requests);
        assert_eq!(
            preview(f, app, &f.user, &proposal)["reviewedContent"]["evaluation"]["overrideRequired"],
            true
        );
        return None;
    }
    assert_eq!(
        output["state"],
        "Complete",
        "{output}; decoded transport requests: {}",
        wire.requests.lock().unwrap().len()
    );
    assert_eq!(output["estimate"]["monetaryComplete"], false, "{output}");
    assert_eq!(output["trialIds"].as_array().unwrap().len(), 4, "{output}");
    assert_eq!(
        output["usage"]["monetaryIncompleteAttempts"], "0",
        "{output}"
    );
    assert_eq!(output["usage"]["untrackedAttempts"], "0", "{output}");
    assert_eq!(output["usage"]["reservedMicroUsd"], "0", "{output}");
    assert!(
        output["usage"]["estimatedMicroUsd"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap()
            > 0,
        "{output}"
    );
    let review = preview(f, app, &f.user, &proposal);
    assert_eq!(
        review["reviewedContent"]["evaluation"]["overrideRequired"], false,
        "{review}"
    );
    let provenance = &review["reviewedContent"]["evaluation"]["subjects"][0]["suites"][0]["comparison"]
        ["managedTrialProvenance"];
    let digest = provenance["taskExecutable"].as_str().unwrap();
    let blob = read(&*f.store, |s| s.artifacts().blob(digest)).unwrap();
    let path = f.h.root.join(blob.relative_path);
    let original = path.with_extension("original-bundled-worker");
    let mut different = std::fs::read(&path).unwrap();
    different[0] ^= 1;
    std::fs::rename(&path, &original).unwrap();
    std::fs::write(&path, different).unwrap();
    let stale = preview(f, app, &f.user, &proposal);
    assert_eq!(
        stale["reviewedContent"]["evaluation"]["overrideRequired"],
        true
    );
    std::fs::rename(&original, &path).unwrap();
    assert_eq!(preview(f, app, &f.user, &proposal), review);
    Some(proposal)
}

fn preview(
    f: &Fx,
    app: &devworks_engine::Runtime,
    owner: &InvocationContext,
    proposal: &Id,
) -> Value {
    let frame = json!({"mode":"Query","protocol":PROTOCOL,"schemaRevision":3,"queryId":f.key(),
        "body":{"kind":"approvals.inspect","proposalId":proposal}});
    let DomainQueryReply::Result {
        result: devworks_core::protocol::results::OperationResult::ApprovalsInspect { value },
        ..
    } = app
        .query(owner, "approvals.inspect", frame.to_string().as_bytes())
        .unwrap()
    else {
        panic!("pending managed approvals must be visible to their Human owner");
    };
    json!(value)
}

async fn attach(
    app: &devworks_engine::Runtime,
    owner: &InvocationContext,
    proposal: &Id,
    project: &ProjectId,
    trials: &[(FrozenTrial, TrialReceipt, TrialReceipt)],
) {
    let (scope, change, suite) = read(app.store().as_ref(), |snapshot| {
        let key = devworks_core::settings::catalog::MANAGED_AUTO_KEY;
        let (scope, change, _) =
            adoption::settings::trial_value(snapshot, owner, proposal, key, true)?;
        let item = snapshot
            .instructions()
            .instruction_item(&id("managed-suite"))?
            .unwrap();
        let revision = snapshot
            .instructions()
            .instruction_revision(&item.id, item.active_revision.unwrap())?
            .unwrap();
        let measured = measurement::resolve(&item, &revision)?.unwrap();
        Ok((scope, change, measured))
    });
    let mut cases = Vec::new();
    let mut pairs = Vec::new();
    for (index, (case, baseline, candidate)) in trials.iter().enumerate() {
        let case_id = id(&format!("managed-case-{index}"));
        cases.push(FrozenCase {
            id: case_id.clone(),
            snapshot: Digest::try_from(case.identity().to_owned()).unwrap(),
            fixture: case.fixture_digest(),
            origin: CaseOrigin::Independent,
            trial_measurement: Some(case.measurement_digest(&id("check"))),
            case_identity: Some(case.case_identity()),
        });
        pairs.push(NativeTrialPair {
            case_id,
            baseline_run: baseline.id.clone(),
            candidate_run: candidate.id.clone(),
        });
    }
    let baseline = &trials[0].1;
    let definition = ComparisonDefinition {
        subject: SubjectComparison {
            subject: change.subject.clone(),
            source_id: change.source_id.clone(),
            baseline: change.baseline.clone().unwrap(),
            candidate: change.candidate.clone(),
        },
        measurement: suite.measurement,
        target_metric: suite.target_metric,
        metrics: suite.metrics,
        design: ComparisonDesign::MatchedTrials {
            settings: baseline.settings.clone(),
            cases,
        },
    };
    let prepared = baseline.proposal_preparation.clone().unwrap();
    app.evals()
        .record_proposal_comparison(
            owner,
            scope,
            change,
            prepared,
            project.clone(),
            definition,
            pairs,
            vec![],
        )
        .await
        .unwrap();
}

struct NativeWire {
    requests: Arc<AutoWire>,
    withdrawal: Arc<Mutex<Option<Withdrawal>>>,
}

enum Withdrawal {
    Suite(Arc<dyn ApplicationStore>),
    AssignmentOnJudge(Arc<dyn ApplicationStore>, AssignmentId),
}

fn is_rubric_request(body: &Value) -> bool {
    body.to_string()
        .contains("Apply the rubric to the anonymous outputs")
}

impl StreamingHttp for NativeWire {
    fn open(
        &self,
        request: &HttpRequest,
        limits: &StreamLimits,
        cancel: &Cancellation,
    ) -> Result<Box<dyn HttpStream>, TransportError> {
        let classifier = self.requests.open(request, limits, cancel)?;
        let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
        let judging = is_rubric_request(&body);
        let withdrawal = self
            .withdrawal
            .lock()
            .unwrap()
            .take_if(|action| judging || matches!(action, Withdrawal::Suite(_)));
        match withdrawal {
            Some(Withdrawal::Suite(store)) => {
                run_write(store.as_ref(), WriteOptions::host_state(), |tx| {
                    let mut suite = tx
                        .instructions()
                        .instruction_item(&id("managed-suite"))?
                        .unwrap();
                    suite.version += 1;
                    suite.enabled = false;
                    tx.instructions().update_instruction_item(&suite)
                })
                .unwrap();
            }
            Some(Withdrawal::AssignmentOnJudge(store, assignment)) => {
                run_write(store.as_ref(), WriteOptions::host_state(), move |tx| {
                    let mut source = tx.runs().assignment(&assignment)?.unwrap();
                    let expected = source.revision;
                    source.state = AssignmentState::Completed;
                    source.slot_held = false;
                    source.revision += 1;
                    tx.runs().update_assignment(&source, expected)
                })
                .unwrap();
            }
            None => {}
        }
        let classifying = body
            .to_string()
            .contains("Return exactly one of Low, Mid, High, Max.");
        let text = match (body["model"].as_str().unwrap(), classifying) {
            (_, _) if judging => {
                r#"[{"verdict":"pass","reason":"Completed"},{"verdict":"pass","reason":"Completed"}]"#
            }
            ("gpt-6-luna", true) => "Low",
            ("fixture-model" | "low-a-upstream" | "gpt-6-luna", false) => {
                assert!(!body.to_string().contains("private expected answer"));
                r#"{"answer":"observed result"}"#
            }
            _ => return Ok(classifier),
        };
        let frame = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":15,"completion_tokens":6}});
        Ok(Box::new(AgentStream {
            head: ResponseHead {
                status: 200,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            body: Some(format!("data: {frame}\n\ndata: [DONE]\n\n").into_bytes()),
        }))
    }
}

fn stage(f: &Fx, app: &devworks_engine::Runtime, agent: &InvocationContext) -> Id {
    let scope = ConfigScope::Workspace;
    let base = read(&*f.store, |s| s.configuration().current(&scope, "settings"))
        .unwrap()
        .revision;
    let key = devworks_core::settings::catalog::MANAGED_AUTO_KEY;
    let entries = json!([{"key":key,"value":{"schema":devworks_core::settings::catalog::descriptor(key)
        .unwrap().schema_ref(),"value":true}}]);
    let content = devworks_core::fingerprint::canonical_digest(&entries).unwrap();
    let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":f.key(),
        "body":{"kind":"approvals.propose","scope":{"kind":"Workspace"},"operationKind":"settings.configure",
            "target":{"id":scope.target_id(),"revision":base.to_string()},"contentDigest":content,
            "summary":"Evaluate the managed Auto policy","payload":{"kind":"Settings","entries":entries}}});
    serde_json::from_value(
        applied(
            &app.command(agent, "approvals.propose", frame.to_string().as_bytes())
                .unwrap(),
        )["id"]
            .clone(),
    )
    .unwrap()
}

fn decide(
    f: &Fx,
    app: &devworks_engine::Runtime,
    owner: &InvocationContext,
    detail: &Value,
    rationale: &str,
) -> DomainCommandReply {
    let frame = json!({"mode":"Command","protocol":PROTOCOL,"schemaRevision":3,"requestKey":f.key(),
        "body":{"kind":"approvals.record_human_decision","proposalId":detail["id"],
            "expectedRevision":detail["revision"],"contentDigest":detail["contentDigest"],
            "decision":"Approve","rationale":rationale}});
    app.record_human_decision(owner, frame.to_string().as_bytes())
        .unwrap()
}

/// Uses the two actual source-built Linux programs created by the native build qualification.
#[test]
#[ignore = "requires the signed native build fixture and an unprivileged Ubuntu process boundary"]
fn native_managed_policy_pair_reaches_the_current_settings_approval() {
    let path = std::env::var_os("DEVWORKS_TRIAL_QUALIFICATION").unwrap();
    let _serial = native_runtime_case();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(Box::pin(async {
        for worker in [false, true] {
            qualify(Path::new(&path), worker, None).await;
        }
        for scenario in [
            AutomaticCase::Approved,
            AutomaticCase::PrivateCase,
            AutomaticCase::Withdrawn,
            AutomaticCase::AssignmentWithdrawnWhileJudging,
        ] {
            qualify(Path::new(&path), false, Some(scenario)).await;
        }
    }));
    println!("native managed primary and delegated pairs reached settings approval");
}

async fn qualify(directory: &Path, worker: bool, automatic: Option<AutomaticCase>) {
    use devworks_engine::trials::native::{SubjectField, TrialArm};
    let into_harness = |f: Fx| f.h;
    let h = Harness::new();
    let evaluator = sha256(&std::fs::read("/proc/self/exe").unwrap()); // dev-host: allow-path kernel identity of the running test executable
    let sqlite_config = |h: &Harness, image: Digest| {
        let mut config = SqliteConfig::new(
            h.root.clone(),
            h.clock(),
            h.ids.clone(),
            ActorId(id("host")),
        );
        config.running_image = Some(image);
        config
    };
    let store = Arc::new(SqliteStore::open(sqlite_config(&h, evaluator.clone())).unwrap());
    seed(&h);
    let f = Fx::over(h, store);
    seed_auto(&f, false);
    super::super::auto_routing::seed_systemone(&f);
    super::super::auto_routing::price_decisions(&f);
    let wire = Arc::new(AutoWire::default());
    let withdrawal = Arc::new(Mutex::new(
        matches!(automatic, Some(AutomaticCase::Withdrawn))
            .then(|| Withdrawal::Suite(f.store.clone())),
    ));
    let mut ports = systemone_ports(
        &f,
        Arc::new(NativeWire {
            requests: wire.clone(),
            withdrawal: withdrawal.clone(),
        }),
    );
    ports.process_host = Arc::new(devworks_adapters::process::NativeProcessHost);
    ports.config.managed_profiles = Some(Arc::new(SqliteManagedProfiles::new(
        f.h.root.clone(),
        f.h.clock(),
        f.h.ids.clone(),
    )));
    if automatic.is_some() {
        let worker = std::fs::read(directory.join("bundled-worker")).unwrap();
        let source = std::fs::read_to_string(directory.join("candidate.commit")).unwrap();
        ports.config.managed_worker = Some(Arc::new(BundledManagedWorker::new(
            evaluator.clone(),
            &source,
            std::borrow::Cow::Owned(worker),
            Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
        )));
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
    }
    let app = Arc::new(boot(ports).await.unwrap());
    app.attach_suite_managed_runtime();
    let project = ProjectId(id("project-a"));
    let owner = f
        .user
        .clone()
        .with_lineage(Some(project.clone()), None, None);
    applied(&f.start(&owner, "root-i", 1, 1));
    let activation = f.launch("managed-source");
    let agents = Arc::new(AgentService::new(f.h.ids.clone(), f.service.clone()));
    let host = principal(&*f.store, "host", PrincipalKind::Host);
    let primary = f.tx({
        let (agents, host, activation) = (agents.clone(), host.clone(), activation.clone());
        move |_, tx| {
            Ok(agents
                .materialize_primary(tx, &host, &activation.id, activation.owner_epoch)
                .unwrap())
        }
    });
    let parent_session = read(&*f.store, |s| {
        let row = s.runs().assignment(&primary.assignment_id)?.unwrap();
        s.sessions().session(&row.session_id)
    })
    .unwrap();
    let agent = devworks_core::context::HostIngress::new(&*f.store)
        .context(
            parent_session.agent_id,
            PrincipalKind::Agent,
            id("proposal-turn"),
            id("agent-turn"),
            Counter::new(f.store.info().restore_epoch).unwrap(),
            Revision::new(1).unwrap(),
        )
        .with_session(parent_session.id)
        .with_lineage(
            Some(project.clone()),
            Some(rid("root-i")),
            Some(primary.assignment_id.clone()),
        )
        .with_activation(activation.id.clone(), activation.owner_epoch);
    let assignment = if worker {
        f.tx({
            let agent = agent.clone();
            move |_, tx| {
                let control = devworks_core::services::runs::control_of(tx.runs(), &rid("root-i"))?;
                let child = agents
                    .delegate(
                        tx,
                        &agent,
                        &devworks_core::operations::agents::DelegateInput {
                            hosted_agent: None,
                            root_id: rid("root-i"),
                            expected_control_revision: Revision::new(control.revision).unwrap(),
                            task_ids: BoundedList(vec![id("root-i")]),
                            role_id: id("worker"),
                            instruction: BoundedText(
                                "Exercise the fallback policy on the recorded task.".into(),
                            ),
                            source_checkpoint_id: None,
                        },
                    )
                    .unwrap();
                Ok(agents
                    .activate_child(
                        tx,
                        &host,
                        &child.assignment_id,
                        &activation.id,
                        activation.owner_epoch,
                    )
                    .unwrap()
                    .unwrap()
                    .assignment_id)
            }
        })
    } else {
        primary.assignment_id
    };
    let source = read(&*f.store, |s| {
        s.runs().agent_assignment_context(&assignment)
    })
    .unwrap();
    let cases = ["stale redirect", "latest redirect"].map(|contents| {
        FrozenTrial::freeze(TrialCase {
            source: "recorded native assignment".into(),
            captured_at_ms: 1,
            task: source.brief.clone(),
            files: [("recorded-state.txt".into(), contents.into())].into(),
            source_files: Default::default(),
            new_paths: Default::default(),
            read_only: true,
            checks_pass: true,
            review_approved: false,
            grade: Grade {
                expected_answer: "private expected answer".into(),
                accepted_answers: vec!["observed result".into()],
                expected_files: Default::default(),
                require_delivery: false,
                private_resources: Default::default(),
            },
        })
        .unwrap()
    });
    if let Some(scenario) = automatic {
        if matches!(scenario, AutomaticCase::AssignmentWithdrawnWhileJudging) {
            *withdrawal.lock().unwrap() = Some(Withdrawal::AssignmentOnJudge(
                f.store.clone(),
                assignment.clone(),
            ));
        }
        let proposal =
            automatic_suite(&f, &app, &project, &assignment, &cases, &wire, scenario).await;
        app.shutdown().await;
        if let Some(proposal) = proposal {
            drop(app);
            let h = into_harness(f);
            h.wait_released();
            let changed = sha256(&std::fs::read(directory.join("candidate")).unwrap());
            assert_ne!(evaluator, changed);
            let store = Arc::new(SqliteStore::open(sqlite_config(&h, changed)).unwrap());
            let f = Fx::over(h, store);
            let app = boot(systemone_ports(&f, wire.clone())).await.unwrap();
            assert_eq!(
                preview(&f, &app, &f.user, &proposal)["reviewedContent"]["evaluation"]["overrideRequired"],
                true
            );
            app.shutdown().await;
        }
        return;
    }
    let (builds, task) = native_task(&app, &owner, &project, directory, &cases);
    let measurement = approved_suite_cases(&f, &cases, "held-out-origin");
    let proposal = stage(&f, &app, &f.agent);
    let untested = preview(&f, &app, &f.user, &proposal);
    assert_eq!(
        untested["reviewedContent"]["evaluation"]["overrideRequired"],
        true
    );
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .unwrap();
    let trials = app
        .managed_trial_executor(
            git,
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        )
        .unwrap()
        .with_builds(builds);
    let mut observed = Vec::new();
    for (index, case) in cases.into_iter().enumerate() {
        let previous_requests = wire.requests.lock().unwrap().len();
        let arms = trials
            .begin_managed_pair(
                &owner,
                TrialArm {
                    id: id(&format!("managed-policy-pair-{index}")),
                    subject: proposal.clone(),
                    revision: Revision::new(1).unwrap(),
                    subject_field: SubjectField::Model,
                    instructions: String::new(),
                    model: id("watch-model"),
                    max_tokens: 8192,
                    temperature: None,
                    check_id: id("check"),
                    measurement_binding: Some(measurement.clone()),
                },
                assignment.clone(),
                (BuildArm::Candidate, task.clone()),
                &case,
                1,
            )
            .await
            .unwrap();
        #[cfg(feature = "test-support")]
        if index == 0 {
            use devworks_engine::trials::native::managed_effect::ManagedInterruption;
            trials.interrupt_managed_once(ManagedInterruption::BeforeDispatch);
        }
        let baseline = trials
            .repetition(&owner, &arms[0], 1, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(
            wire.requests.lock().unwrap().len() - previous_requests,
            1,
            "{baseline:?}"
        );
        #[cfg(feature = "test-support")]
        if index == 0 {
            use devworks_engine::trials::native::managed_effect::ManagedInterruption;
            trials.interrupt_managed_once(ManagedInterruption::BeforeAcknowledgement);
        }
        let candidate_run = || trials.repetition(&owner, &arms[1], 1, Cancellation::new());
        let (candidate, duplicate) = tokio::join!(candidate_run(), candidate_run());
        let candidate = candidate.unwrap();
        assert_eq!(json!(duplicate.unwrap()), json!(candidate));
        for receipt in [&baseline, &candidate] {
            assert!(receipt.isolation_verified, "{receipt:?}");
            assert_eq!(receipt.passed, Some(true));
            let evidence = receipt.managed.as_ref().unwrap();
            assert_eq!(evidence.source_assignment, assignment);
            assert_eq!(evidence.task.artifact, task);
            assert_eq!(evidence.evaluation_producer, evaluator);
            assert_eq!(evidence.assignment_producer, evaluator);
            assert_ne!(evidence.evaluation_producer, task.sha256);
        }
        assert_eq!(baseline.fixture, candidate.fixture);
        assert_eq!(
            baseline.managed.as_ref().unwrap().routing,
            candidate.managed.as_ref().unwrap().routing
        );
        let candidate_evidence = candidate.managed.as_ref().unwrap();
        assert!(baseline.managed.as_ref().unwrap().classifier.is_none());
        assert_eq!(
            json!(candidate_evidence.classifier)["classifier"],
            if worker { "Low" } else { "SystemOne" },
        );
        assert_eq!(
            json!(candidate_evidence.tier),
            if worker { "Low" } else { "High" }
        );
        let requests = wire.requests.lock().unwrap()[previous_requests..]
            .iter()
            .map(|r| r["model"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(candidate_evidence.effects.len(), requests.len() - 1);
        let amounts = read(&*f.store, |s| {
            candidate_evidence
                .effects
                .iter()
                .map(|stage| {
                    let result = s
                        .evals()
                        .eval_evidence(
                            &project,
                            &candidate_evidence.profile.campaign,
                            &format!("managed/effect/{}/result", stage.request.as_str()),
                        )?
                        .unwrap();
                    assert_eq!(result["attempt"], json!(stage.attempt));
                    Ok(result["pricedMicroUsd"].as_i64().unwrap())
                })
                .collect::<Result<Vec<_>, _>>()
        });
        assert!(amounts.iter().sum::<i64>() > 0);
        assert!(
            requests.iter().any(|model| model == "decision-b-upstream"),
            "{requests:?}"
        );
        assert_eq!(
            requests.iter().any(|model| model == "low-a-upstream"),
            worker,
            "{requests:?}"
        );
        let replay = trials
            .repetition(&owner, &arms[1], 1, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(json!(replay), json!(candidate));
        assert_eq!(
            wire.requests.lock().unwrap().len(),
            previous_requests + requests.len()
        );
        observed.push((case, baseline, candidate));
    }
    attach(&app, &f.user, &proposal, &project, &observed).await;
    let reviewed = preview(&f, &app, &f.user, &proposal);
    let review = &reviewed["reviewedContent"]["evaluation"];
    assert_eq!(review["subjects"][0]["label"], "inconclusive", "{reviewed}");
    assert_eq!(review["overrideRequired"], false);
    let provenance = &review["subjects"][0]["suites"][0]["comparison"]["managedTrialProvenance"];
    assert_eq!(provenance["taskExecutable"], json!(task.sha256));
    assert_eq!(provenance["evaluationProducer"], json!(evaluator));
    assert!(!reviewed.to_string().contains("managedProof"));
    let rationale =
        adoption::decision_reason(review, "Approve the observed matched results.", false).unwrap();
    if worker {
        let path = read(&*f.store, |s| s.artifacts().blob(task.sha256.as_str()))
            .map(|blob| f.h.root.join(blob.relative_path))
            .unwrap();
        let hidden = path.with_extension("removed-for-approval-check");
        std::fs::rename(&path, &hidden).unwrap();
        let missing = preview(&f, &app, &f.user, &proposal);
        assert_eq!(
            missing["reviewedContent"]["evaluation"]["overrideRequired"],
            true
        );
        assert!(matches!(
            decision(&decide(&f, &app, &f.user, &reviewed, &rationale)),
            DomainDecision::Refused { .. }
        ));
        std::fs::rename(&hidden, &path).unwrap();
        assert_eq!(preview(&f, &app, &f.user, &proposal), reviewed);
        f.tx(|_, tx| {
            let mut suite = tx
                .instructions()
                .instruction_item(&id("managed-suite"))?
                .unwrap();
            suite.version += 1;
            suite.enabled = false;
            tx.instructions().update_instruction_item(&suite)
        });
        assert!(matches!(
            decision(&decide(&f, &app, &f.user, &reviewed, &rationale)),
            DomainDecision::Refused { .. }
        ));
        let refreshed = preview(&f, &app, &f.user, &proposal);
        let review = &refreshed["reviewedContent"]["evaluation"];
        assert_eq!(review["overrideRequired"], true);
        let override_reason =
            adoption::decision_reason(review, "Explicitly override the stale trial.", true)
                .unwrap();
        applied(&decide(&f, &app, &f.user, &refreshed, &override_reason));
    } else {
        applied(&decide(&f, &app, &f.user, &reviewed, &rationale));
    }
    let approved = preview(&f, &app, &f.user, &proposal);
    assert_eq!(approved["state"], "Approved");
    app.shutdown().await;
    drop(trials);
    drop(app);
    let h = into_harness(f);
    h.wait_released();
    let config = sqlite_config(&h, evaluator);
    let store = SqliteStore::open(config).unwrap();
    let history = read(&store, |snapshot| {
        snapshot
            .decisions()
            .human_decision(ApprovalSource::Settings, &proposal)
    })
    .unwrap();
    assert_eq!(
        history
            .reviewed_snapshot
            .pointer("/reviewedContent/evaluation"),
        approved.pointer("/reviewedContent/evaluation")
    );
    for (_, baseline, candidate) in observed {
        for receipt in [baseline, candidate] {
            let reopened = read(&store, |snapshot| {
                load_receipt(snapshot.evals(), &project, &receipt.id)
            })
            .unwrap();
            assert_eq!(json!(reopened), json!(receipt));
        }
    }
}
