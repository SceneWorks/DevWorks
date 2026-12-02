//! Exercise the trusted parent against real immutable artifacts, SQLite, Git and a scripted
//! provider. The diagnostic channel deliberately cannot qualify its results for approval.
use super::*;
use devworks_core::{
    fingerprint::sha256_hex,
    ports::storage::ArtifactScope,
    protocol::{ProjectId, provider::Digest},
    services::evals::trial::{BuildArm, load_step},
};
use devworks_engine::trials::{
    FrozenTrial, Grade, TrialCase,
    build::*,
    native::{NativeTrials, SubjectField, TrialArm},
    worker::{HostMessage, WorkerMessage},
};
use ed25519_dalek::{Signer, SigningKey};
use std::{
    future::Future,
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
};

type ChannelResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, &'static str>> + Send + 'a>>;
struct Boundary {
    profile: Digest,
    launches: Arc<AtomicUsize>,
    substitute: bool,
}
struct Channel {
    turn: u8,
}
impl BuildBoundary for Boundary {
    fn launch(&self, bytes: Box<[u8]>, _: Cancellation) -> ChannelResult<'_, OpenedWorker> {
        self.launches.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            Ok(OpenedWorker {
                executable: sum(if self.substitute {
                    b"not the verified image"
                } else {
                    &bytes
                }),
                profile: self.profile.clone(),
                environment: self.profile.clone(),
                worker: Box::new(Channel { turn: 1 }),
            })
        })
    }
}
impl BuildWorker for Channel {
    fn exchange(&mut self, message: Option<HostMessage>) -> ChannelResult<'_, WorkerMessage> {
        Box::pin(async move {
            match message {
                None => Ok(WorkerMessage::Ready { protocol: 1 }),
                Some(HostMessage::Start { scenario }) => {
                    let public = serde_json::to_value(scenario).unwrap();
                    assert_eq!(public["task"], "Inspect the public fixture.");
                    assert!(!public.to_string().contains("hidden-canary"));
                    Ok(WorkerMessage::Generate {
                        turn: 1,
                        prompt: public.to_string(),
                    })
                }
                Some(HostMessage::ProviderReply { text }) => {
                    assert_eq!(text, r#"{"answer":"echo"}"#);
                    let action = if self.turn == 1 {
                        json!({"describe":"process.execute"})
                    } else {
                        json!({"answer":"echo"})
                    };
                    Ok(WorkerMessage::Action {
                        turn: self.turn,
                        action,
                    })
                }
                Some(HostMessage::Observation { observation }) => {
                    assert_eq!(observation["name"], "process.execute");
                    self.turn += 1;
                    Ok(WorkerMessage::Generate {
                        turn: self.turn,
                        prompt: observation.to_string(),
                    })
                }
                Some(HostMessage::Finish) => Err("unexpected message"),
            }
        })
    }
    fn finish(self: Box<Self>) -> ChannelResult<'static, ()> {
        Box::pin(async { Ok(()) })
    }
}
fn sum(bytes: &[u8]) -> Digest {
    sha256_hex(bytes).try_into().unwrap()
}

#[test]
fn build_pair_requires_authorized_visible_images_and_seals_parent_observations_once() {
    runtime().block_on(exercise_pair(None, true));
}

#[test]
fn approved_private_case_is_refused_before_build_launch() {
    runtime().block_on(exercise_pair(None, false));
}

#[test]
fn native_runtime_drives_qualification_process_pipes() {
    // Only Rust's fixed test-harness listing is launched. Candidate binaries require the boundary.
    devworks_engine::runtime::desktop_runtime()
        .unwrap()
        .block_on(async {
            let name = "build_trials::native_runtime_drives_qualification_process_pipes";
            let output = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                tokio::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--list", "--exact", name])
                    .kill_on_drop(true)
                    .output(),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(output.status.success());
            assert!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .lines()
                    .any(|line| line == format!("{name}: test"))
            );
        });
}

#[test]
#[ignore = "requires the two immutable native Ubuntu qualification artifacts"]
fn native_build_pair_runs_through_trial_and_comparison_owners() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("DEVWORKS_TRIAL_QUALIFICATION").expect("qualification artifact directory"),
    );
    devworks_engine::runtime::desktop_runtime()
        .unwrap()
        .block_on(exercise_pair(Some(&dir), true));
}

async fn exercise_pair(native: Option<&std::path::Path>, release_fixture: bool) {
    let f = Fx::new("CompatibleChat", Script::sse(""), false);
    seed_root(f.store.as_ref(), "work");
    let project = ProjectId(id("project-a"));
    let owner = principal(f.store.as_ref(), "trial-owner", PrincipalKind::Human).with_lineage(
        Some(project.clone()),
        None,
        None,
    );
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
        .find(|p| p.is_file())
        .unwrap();
    let executor = || {
        NativeTrials::new(
            f.store.clone(),
            f.artifacts.clone(),
            f.driver.clone(),
            Arc::new(InferenceRouter::new(
                f.h.ids.clone(),
                f.h.clock(),
                f.connections.clone(),
            )),
            git.clone(),
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
            Arc::new(devworks_adapters::process::NativeProcessHost),
        )
    };
    let artifact = |bytes: &[u8]| {
        f.artifacts
            .publish_evidence(
                f.store.as_ref(),
                devworks_core::services::artifacts::evidence::Evidence {
                    scope: ArtifactScope::Project(project.clone()),
                    producer: owner.principal().clone(),
                    principal_kind: "Human".into(),
                    agent_session: None,
                    root: None,
                    assignment: None,
                    title: "Disposable build bytes".into(),
                    media_type: "application/octet-stream".into(),
                    tags: vec![],
                    source: json!({"kind":"Fixture"}),
                },
                bytes,
                |_, _| Ok(()),
            )
            .unwrap()
            .0
    };
    let input = |role: &str, placeholder: &[u8]| {
        if let Some(root) = native {
            (
                std::fs::read(root.join(role)).unwrap(),
                std::fs::read_to_string(root.join(format!("{role}.commit"))).unwrap(),
            )
        } else {
            (
                placeholder.to_vec(),
                if role == "baseline" {
                    "a".repeat(40)
                } else {
                    "b".repeat(40)
                },
            )
        }
    };
    let (baseline, baseline_source) = input("baseline", b"baseline bytes");
    let (candidate, candidate_source) = input("candidate", b"candidate bytes");
    let pin = |image: &[u8], commit: &str| ReleaseImage {
        source_commit: commit.to_owned(),
        revision: SubjectRevision {
            revision: Revision::new(1).unwrap(),
            content: sum(image),
        },
        byte_length: image.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    let case = FrozenTrial::freeze(TrialCase {
        source: "hidden-canary-source".into(),
        captured_at_ms: 100,
        task: "Inspect the public fixture.".into(),
        files: Default::default(),
        source_files: Default::default(),
        new_paths: Default::default(),
        read_only: true,
        checks_pass: true,
        review_approved: false,
        grade: Grade {
            expected_answer: "hidden-canary-answer".into(),
            accepted_answers: vec![],
            expected_files: Default::default(),
            require_delivery: false,
            private_resources: Default::default(),
        },
    })
    .unwrap();
    let grant = ReleasePair {
        schema: "devworks-build-trial-pair/v1".into(),
        repository: "SceneWorks/DevWorks".into(),
        project: project.clone(),
        subject: id("devworks-app"),
        operating_system: std::env::consts::OS.into(),
        architecture: std::env::consts::ARCH.into(),
        worker_protocol: 1,
        public_cases: vec![case.case_identity()],
        baseline: pin(&baseline, &baseline_source),
        candidate: pin(&candidate, &candidate_source),
    };
    let key = SigningKey::from_bytes(&[7; 32]);
    let signed = serde_json::to_vec(&grant).unwrap();
    let sig = key.sign(&signed).to_bytes();
    let verify = |pin: &Digest, bytes: &[u8], sig: &[u8; 64]| {
        AuthorizedPair::verify(key.verifying_key().as_bytes(), pin, bytes, sig)
    };
    let auth = verify(&sum(&signed), &signed, &sig).unwrap();
    assert!(verify(&sum(b"another authorization"), &signed, &sig).is_err());
    assert!(verify(&sum(&signed), &signed, &[0; 64]).is_err());
    let set_file_limit = |limit: i64| {
        use devworks_core::settings::{
            catalog::{ARTIFACT_MAX_FILE_KEY, descriptor},
            model,
        };
        let author = owner.principal().clone();
        write(&*f.store, move |tx| {
            let scope = ConfigScope::Workspace;
            let current = model::current_layer(tx.configuration(), &scope)?;
            let key = ARTIFACT_MAX_FILE_KEY;
            let schema = descriptor(key).unwrap().schema_ref();
            let value = serde_json::from_value(
                json!({"key":key, "value":{"schema":schema, "value":limit}}),
            )
            .unwrap();
            let plan = model::plan(&current, &[value]);
            let body = model::body(&plan, &author, tx.now_ms(), json!({"kind":"test"}));
            tx.configuration().append_revision(
                &scope,
                model::NAMESPACE,
                current.revision,
                model::BODY_SCHEMA_VERSION,
                body,
            )?;
            Ok(())
        })
        .unwrap()
    };
    let original_limit = read(f.store.as_ref(), |s| {
        Ok(f.artifacts
            .storage_status(s, &ArtifactScope::Project(project.clone()))
            .unwrap()
            .max_file_bytes)
    });
    if native.is_none() {
        set_file_limit(4);
        use devworks_core::services::artifacts::evidence::{Evidence, EvidenceFailure};
        let ordinary = Evidence {
            scope: ArtifactScope::Project(project.clone()),
            producer: owner.principal().clone(),
            principal_kind: "Human".into(),
            agent_session: None,
            root: None,
            assignment: None,
            title: "Ordinary evidence".into(),
            media_type: "application/octet-stream".into(),
            tags: vec![],
            source: json!({"kind":"Test"}),
        };
        assert!(
            matches!(f.artifacts.publish_evidence(&*f.store,ordinary,&baseline,|_,_|Ok(())),
            Err(EvidenceFailure::Refused(fault)) if fault.target_kind == "artifact_file_limit")
        );
    }
    let mut legacy = json!(grant);
    legacy.as_object_mut().unwrap().remove("publicCases");
    let legacy = serde_json::to_vec(&legacy).unwrap();
    assert!(verify(&sum(&legacy), &legacy, &key.sign(&legacy).to_bytes()).is_err());
    let policy = read(f.store.as_ref(), |s| {
        Ok(f.artifacts
            .storage_status(s, &ArtifactScope::Project(project.clone()))
            .unwrap())
    });
    println!(
        "release preflight: ordinary file limit {}; quota {}; baseline {} bytes {} {}; candidate {} bytes {} {}",
        policy.max_file_bytes,
        policy.quota_bytes,
        grant.baseline.byte_length,
        grant.baseline.source_commit,
        grant.baseline.revision.content.as_str(),
        grant.candidate.byte_length,
        grant.candidate.source_commit,
        grant.candidate.revision.content.as_str()
    );
    let publish = |role, mut bytes: &[u8]| {
        f.artifacts
            .publish_build_image(&*f.store, &owner, &auth, role, &mut bytes)
    };
    assert!(publish(BuildArm::Baseline, b"substitution").is_err());
    let images = [
        publish(BuildArm::Baseline, &baseline).unwrap(),
        publish(BuildArm::Candidate, &candidate).unwrap(),
    ];
    if native.is_none() {
        set_file_limit(original_limit);
    }
    if native.is_none() {
        assert_eq!(publish(BuildArm::Baseline, &baseline).unwrap(), images[0]);
        assert!(publish(BuildArm::Baseline, b"wrong bytes").is_err());
    }
    assert_ne!(images[0].sha256, images[1].sha256);

    let launches = Arc::new(AtomicUsize::new(0));
    let service = |substitute| {
        executor().with_builds(BuildTrials::scripted(
            auth.clone(),
            sum(b"test boundary"),
            Arc::new(Boundary {
                profile: sum(b"test boundary"),
                launches: launches.clone(),
                substitute,
            }),
        ))
    };
    use devworks_core::protocol::{
        records::{EvalSubjectKind, EvalSubjectRef},
        support::BoundedText,
    };
    use devworks_core::services::evals::comparison::*;
    let subject = EvalSubjectRef {
        kind: EvalSubjectKind::Build,
        name: BoundedText("DevWorks".into()),
    };
    let suite = build_suite::approved_suite(
        f.store.as_ref(),
        subject.clone(),
        &[(&case, "completion")],
        release_fixture,
        None,
        artifact,
    );
    let measurement = suite.measurement;
    let arm = TrialArm {
        id: id("experiment-a"),
        subject: id("devworks-app"),
        revision: Revision::new(1).unwrap(),
        subject_field: SubjectField::Build,
        instructions: "Use the supplied JSON.".into(),
        model: id("model"),
        max_tokens: 256,
        temperature: None,
        check_id: id("completion"),
        measurement_binding: Some(measurement.binding().unwrap()),
    };
    let workspace = owner.clone().with_lineage(None, None, None);
    let proposal = id("selected-build-proposal");
    let (updater, selected) =
        build_update_stage::select(&f, &workspace, &candidate, &grant, &proposal, false);
    let update_authority = AuthorizedPair::from_verified_update(
        &selected,
        &images[0].sha256,
        &proposal,
        project.clone(),
        grant.baseline.byte_length,
    )
    .unwrap();
    assert!(
        AuthorizedPair::from_verified_update(
            &selected,
            &images[1].sha256,
            &proposal,
            project.clone(),
            grant.baseline.byte_length
        )
        .is_err()
    );
    let mut staged_image = updater.trial_entrypoint(&selected).unwrap();
    let images = [
        f.artifacts
            .publish_build_image(
                &*f.store,
                &owner,
                &update_authority,
                BuildArm::Baseline,
                &mut baseline.as_slice(),
            )
            .unwrap(),
        f.artifacts
            .publish_build_image(
                &*f.store,
                &owner,
                &update_authority,
                BuildArm::Candidate,
                staged_image.as_mut(),
            )
            .unwrap(),
    ];
    drop(baseline);
    assert!(updater.pending_approval().unwrap().is_none());
    let trusted_owner = executor().with_builds(BuildTrials::native(
        update_authority.clone(),
        Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
    ));
    if !release_fixture {
        assert!(
            trusted_owner
                .begin_build_pair(&owner, arm.clone(), images.clone(), &case, 1)
                .await
                .is_err()
        );
        assert!(f.http.lock().unwrap().requests.lock().unwrap().is_empty());
        assert!(updater.pending_approval().unwrap().is_none());
        return;
    }
    let mut unapproved = case.private_snapshot().clone();
    unapproved.grade.expected_answer = "changed grader".into();
    let unapproved = FrozenTrial::freeze(unapproved).unwrap();
    assert!(
        trusted_owner
            .begin_build_pair(&owner, arm.clone(), images.clone(), &unapproved, 1)
            .await
            .is_err()
    );
    let mut changed_check = arm.clone();
    changed_check.check_id = id("outside-approved-check");
    assert!(
        trusted_owner
            .begin_build_pair(&owner, changed_check, images.clone(), &case, 1)
            .await
            .is_err()
    );
    let replacement = || {
        let (updater, other) =
            build_update_stage::select(&f, &workspace, &candidate, &grant, &proposal, true);
        assert_eq!(json!(other.change()), json!(selected.change()));
        assert_eq!(
            other.stage().manifest.archive,
            selected.stage().manifest.archive
        );
        assert_ne!(
            other.stage().manifest_digest,
            selected.stage().manifest_digest
        );
        assert_ne!(other.preparation(), selected.preparation());
        let review = updater
            .review(&workspace, &proposal)
            .unwrap()
            .evaluation
            .unwrap();
        assert_eq!(review["subjects"][0]["label"], "unvalidated");
        assert!(review["subjects"][0]["suites"][0]["comparison"].is_null());
        assert!(updater.pending_approval().unwrap().is_none());
    };
    let srv = if native.is_some() {
        executor().with_builds(BuildTrials::native(
            update_authority,
            Arc::new(devworks_adapters::build_trial::NativeBuildTrialBoundary),
        ))
    } else {
        service(false)
    };
    assert!(
        executor()
            .begin_build_pair(&owner, arm.clone(), images.clone(), &case, 1)
            .await
            .is_err()
    );
    assert!(srv.begin(&owner, arm.clone(), &case, 1).await.is_err());
    assert!(
        srv.begin_build_pair(
            &owner,
            arm.clone(),
            [images[1].clone(), images[0].clone()],
            &case,
            1
        )
        .await
        .is_err()
    );
    let mut missing = images.clone();
    missing[1].version_id = id("unknown-version");
    assert!(
        srv.begin_build_pair(&owner, arm.clone(), missing, &case, 1)
            .await
            .is_err()
    );
    let mut private = case.private_snapshot().clone();
    private.task = "Private project text, never sent to the worker".into();
    let private = FrozenTrial::freeze(private).unwrap();
    assert!(
        srv.begin_build_pair(&owner, arm.clone(), images.clone(), &private, 1)
            .await
            .is_err()
    );
    let ids = srv
        .begin_build_pair(&owner, arm.clone(), images.clone(), &case, 1)
        .await
        .unwrap();
    let mut substituted_controls = arm.clone();
    substituted_controls.id = id("substitution-test");
    let substituted = service(false)
        .begin_build_pair(&owner, substituted_controls, images.clone(), &case, 1)
        .await
        .unwrap();
    let refused = service(true)
        .repetition(&owner, &substituted[0], 1, Cancellation::new())
        .await
        .unwrap();
    assert!(!refused.isolation_verified);
    assert_eq!(
        refused.unavailable.as_deref(),
        Some("opened image or enforced confinement mismatch")
    );
    assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(), 0);
    let reply = |action: &str| {
        format!(
            "data: {}\n\ndata: [DONE]\n\n",
            json!({"choices":[{"index":0,"delta":{"content":action},"finish_reason":"stop"}]})
        )
        .into_bytes()
    };
    if native.is_some() {
        f.http.lock().unwrap().replies =
            [r#"{"describe":"process.execute"}"#, r#"{"answer":"echo"}"#]
                .repeat(2)
                .iter()
                .map(|s| reply(s))
                .collect();
    } else {
        f.http.lock().unwrap().repeat_body = Some(reply(r#"{"answer":"echo"}"#));
    }
    let mut receipts = Vec::new();
    for (i, role) in [BuildArm::Baseline, BuildArm::Candidate]
        .into_iter()
        .enumerate()
    {
        let receipt = srv
            .repetition(&owner, &ids[i], 1, Cancellation::new())
            .await
            .unwrap();
        assert_eq!(receipt.subject_revision.content, images[i].sha256);
        let recorded = receipt.build.as_ref().unwrap();
        assert_eq!(recorded.role, role);
        if native.is_none() {
            assert_eq!(recorded.authorization, sum(&signed));
        }
        if native.is_some() {
            assert!(receipt.isolation_verified, "{:?}", receipt.unavailable);
            assert_eq!(receipt.passed, Some(false));
            assert!(receipt.unavailable.is_none());
        } else {
            assert_eq!(receipt.passed, None);
            assert!(!receipt.isolation_verified);
            assert_eq!(
                receipt.unavailable.as_deref(),
                Some("scripted build boundary")
            );
        }
        assert_eq!(receipt.steps.len(), 2);
        let step = read(f.store.as_ref(), |s| {
            load_step(s.evals(), &project, &receipt.id, &receipt.steps[0])
        })
        .unwrap();
        assert_eq!(step.observation["name"], "process.execute");
        assert_eq!(step.action, json!({"describe":"process.execute"}));
        let attempt = step.inference.unwrap().attempt;
        assert_eq!(
            read(f.store.as_ref(), |s| s.usage().inference_attempt(&attempt))
                .unwrap()
                .request_id,
            step.id
        );
        receipts.push(receipt);
    }
    assert_eq!(receipts[0].settings, receipts[1].settings);
    assert_eq!(receipts[0].snapshot, receipts[1].snapshot);
    assert_ne!(receipts[0].id, receipts[1].id);
    if native.is_some() {
        let definition = ComparisonDefinition {
            subject: SubjectComparison {
                subject: EvalSubjectRef {
                    kind: EvalSubjectKind::Build,
                    name: BoundedText("DevWorks".into()),
                },
                source_id: id("devworks-app"),
                baseline: grant.baseline.revision.clone(),
                candidate: grant.candidate.revision.clone(),
            },
            measurement,
            target_metric: suite.target_metric,
            metrics: suite.metrics,
            design: ComparisonDesign::MatchedTrials {
                settings: receipts[0].settings.clone(),
                cases: vec![FrozenCase {
                    id: id("public-case"),
                    snapshot: receipts[0].snapshot.clone(),
                    fixture: case.fixture_digest(),
                    origin: CaseOrigin::Independent,
                    trial_measurement: Some(case.measurement_digest(&id("completion"))),
                    case_identity: Some(case.case_identity()),
                }],
            },
        };
        let evidence = read(f.store.as_ref(), |s| {
            compare_recorded(
                s,
                definition.clone(),
                &ComparisonCohorts::NativeTrials {
                    project_id: project.clone(),
                    pairs: vec![NativeTrialPair {
                        case_id: id("public-case"),
                        baseline_run: receipts[0].id.clone(),
                        candidate_run: receipts[1].id.clone(),
                    }],
                },
            )
        });
        for arm in [
            &evidence.metrics()[0].baseline,
            &evidence.metrics()[0].candidate,
        ] {
            assert_eq!(arm.coverage.graded.get(), 1);
            assert_eq!(arm.coverage.passed.get(), 0);
        }
        for arm in &receipts {
            assert_eq!(
                arm.proposal_preparation.as_ref(),
                Some(&selected.preparation().to_owned())
            );
            assert_eq!(arm.verified_subject.as_ref().unwrap().name.0, "DevWorks");
        }
        let supervisor = devworks_engine::evals::EvalSupervisor::new(
            f.store.clone(),
            Arc::new(devworks_core::services::evals::EvalService::new(
                f.h.ids.clone(),
                f.h.clock(),
            )),
            vec![],
        );
        supervisor
            .record_proposal_comparison(
                &workspace,
                ConfigScope::Workspace,
                selected.change().clone(),
                selected.preparation().to_owned(),
                project.clone(),
                definition,
                vec![NativeTrialPair {
                    case_id: id("public-case"),
                    baseline_run: receipts[0].id.clone(),
                    candidate_run: receipts[1].id.clone(),
                }],
                vec![],
            )
            .await
            .unwrap();
        let review = updater
            .review(&workspace, &proposal)
            .unwrap()
            .evaluation
            .unwrap();
        // One approved case proves actual execution, but cannot authorize the proposal.
        assert_eq!(review["subjects"][0]["label"], "unvalidated");
        let comparison = &review["subjects"][0]["suites"][0]["comparison"];
        assert!(comparison["evidenceDigest"].is_string(), "{review}");
        assert_eq!(comparison["metrics"][0]["baselineRuns"], 1);
        assert_eq!(comparison["metrics"][0]["candidateRuns"], 1);
        assert!(updater.pending_approval().unwrap().is_none());
        replacement();
        for arm in &receipts {
            println!(
                "native build receipt {}",
                serde_json::to_string(arm).unwrap()
            );
        }
        assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(), 4);
        return;
    }
    replacement();
    let mut changed = grant;
    changed.candidate.source_commit = "c".repeat(40);
    let changed = serde_json::to_vec(&changed).unwrap();
    let changed_auth = verify(&sum(&changed), &changed, &key.sign(&changed).to_bytes()).unwrap();
    let changed_service = executor().with_builds(BuildTrials::scripted(
        changed_auth,
        sum(b"test boundary"),
        Arc::new(Boundary {
            profile: sum(b"test boundary"),
            launches: launches.clone(),
            substitute: false,
        }),
    ));
    assert!(
        changed_service
            .repetition(&owner, &ids[1], 1, Cancellation::new())
            .await
            .is_err()
    );
    let old = service(false)
        .repetition(&owner, &ids[1], 1, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(old.id, receipts[1].id);
    assert_eq!(launches.load(Ordering::Relaxed), 3);
    assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(), 4);
}
