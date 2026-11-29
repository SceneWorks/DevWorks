//! Exercise the trusted parent against real immutable artifacts, SQLite, Git and a scripted
//! provider. The diagnostic channel deliberately cannot qualify its results for approval.
use super::*;
use devworks_core::{
    fingerprint::sha256_hex,
    ports::storage::ArtifactScope,
    protocol::{
        ProjectId,
        provider::{ArtifactRef, Digest},
    },
    services::{
        artifacts::evidence::Evidence,
        evals::trial::{BuildArm, load_step},
    },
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
    runtime().block_on(exercise_pair(None));
}

#[test]
#[ignore = "requires the two immutable native Ubuntu qualification artifacts"]
fn native_build_pair_runs_through_trial_and_comparison_owners() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("DEVWORKS_TRIAL_QUALIFICATION").expect("qualification artifact directory"),
    );
    runtime().block_on(exercise_pair(Some(&dir)));
}

async fn exercise_pair(native: Option<&std::path::Path>) {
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
                Evidence {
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
    let images = [artifact(&baseline), artifact(&candidate)];
    assert_ne!(images[0].sha256, images[1].sha256);
    drop(baseline);
    let pin = |image: &ArtifactRef, commit: &str| ReleaseImage {
        source_commit: commit.to_owned(),
        revision: SubjectRevision {
            revision: Revision::new(1).unwrap(),
            content: image.sha256.clone(),
        },
        byte_length: image.byte_length.get() as u64,
        media_type: image.media_type.clone(),
    };
    let grant = ReleasePair {
        schema: "devworks-build-trial-pair/v1".into(),
        repository: "SceneWorks/DevWorks".into(),
        project: project.clone(),
        subject: id("devworks-app"),
        operating_system: std::env::consts::OS.into(),
        architecture: std::env::consts::ARCH.into(),
        worker_protocol: 1,
        baseline: pin(&images[0], &baseline_source),
        candidate: pin(&images[1], &candidate_source),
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
    let case = FrozenTrial::freeze(TrialCase {
        source: "hidden-canary-source".into(),
        captured_at_ms: 100,
        task: "Inspect the public fixture.".into(),
        files: Default::default(),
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
    use devworks_core::services::evals::comparison::*;
    let measurement = MeasurementRevision {
        suite_id: id("development-suite"),
        suite_revision: Revision::new(1).unwrap(),
        suite_content: sum(b"development-suite-1"),
        cases: case.case_identity(),
        fixtures: case.fixture_digest(),
        grader: case.measurement_digest(&id("completion")),
        judge: None,
        accepted_exceptions: sum(b"[]"),
        session_evaluator: sum(b"development native evaluation"),
        mcp_evaluator: None,
    };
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
        build_update_stage::select(&f, &workspace, &candidate, &grant, &proposal);
    let update_authority = AuthorizedPair::from_verified_update(
        &selected,
        &images[0].sha256,
        &proposal,
        project.clone(),
        &images,
    )
    .unwrap();
    assert!(
        AuthorizedPair::from_verified_update(
            &selected,
            &images[1].sha256,
            &proposal,
            project.clone(),
            &images
        )
        .is_err()
    );
    assert!(updater.pending_approval().unwrap().is_none());
    drop(candidate);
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
        use devworks_core::protocol::{
            records::{EvalSubjectKind, EvalSubjectRef},
            support::{BoundedText, Probability},
        };
        let check = id("completion");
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
            target_metric: check.clone(),
            metrics: vec![MetricDefinition {
                check_id: check,
                source: MetricSource::RecordedCheck,
                direction: MetricDirection::HigherIsBetter,
                method: MetricMethod::DifferenceInMeanRunPassRates,
                uncertainty: UncertaintyMethod::Hoeffding,
                confidence: Probability::new(0.95).unwrap(),
                minimum_effect: Probability::new(0.1).unwrap(),
                minimum_sample: 2,
                minimum_coverage: Probability::new(1.).unwrap(),
                provisional: false,
                require_held_out_cases: false,
            }],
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
                definition,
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
        let fields = &receipts[0];
        for arm in &receipts {
            assert_eq!(
                arm.proposal_preparation.as_ref(),
                Some(&selected.preparation)
            );
            assert_eq!(arm.verified_subject.as_ref().unwrap().name.0, "DevWorks");
        }
        let subject = SubjectComparison {
            subject: selected.change.subject.clone(),
            source_id: selected.change.source_id.clone(),
            baseline: selected.change.baseline.clone().unwrap(),
            candidate: selected.change.candidate.clone(),
        };
        let definition = PairedContrastDefinition {
            subject,
            snapshot: fields.snapshot.clone(),
            fixture: Some(fields.fixture.clone()),
            settings: fields.settings.clone(),
        };
        let supervisor = devworks_engine::evals::EvalSupervisor::new(
            f.store.clone(),
            Arc::new(devworks_core::services::evals::EvalService::new(
                f.h.ids.clone(),
                f.h.clock(),
            )),
            vec![],
        );
        supervisor
            .record_proposal_contrast(
                &workspace,
                ConfigScope::Workspace,
                selected.change.clone(),
                selected.preparation.clone(),
                project.clone(),
                definition,
                vec![receipts[0].id.clone()],
                vec![receipts[1].id.clone()],
                vec![],
            )
            .await
            .unwrap();
        let review = updater
            .review(&workspace, &proposal)
            .unwrap()
            .evaluation
            .unwrap();
        assert_eq!(review["subjects"][0]["label"], "unvalidated");
        assert!(review["subjects"][0]["pairedContrast"]["evidenceDigest"].is_string());
        assert!(updater.pending_approval().unwrap().is_none());
        for arm in &receipts {
            println!(
                "native build receipt {}",
                serde_json::to_string(arm).unwrap()
            );
        }
        assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(), 4);
        return;
    }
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
