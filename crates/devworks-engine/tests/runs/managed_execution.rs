//! Drive the signed task boundary, private assignment, native pool/decision and actual sandbox.
use super::*;
use devworks_core::{
    fingerprint::sha256_hex,
    services::evals::trial::{BuildArm, SubjectRevision},
};
use devworks_engine::trials::{
    build::{
        AuthorizedPair, BuildBoundary, BuildTrials, BuildWorker, OpenedWorker, ReleaseImage,
        ReleasePair,
    },
    native::{NativeTrials, managed_assignment::ManagedProfile, managed_effect::ManagedRecovery},
    worker::{HostMessage, WorkerMessage},
};
use ed25519_dalek::{Signer, SigningKey};
use std::{future::Future, pin::Pin};

type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, &'static str>> + Send + 'a>>;
fn sum(bytes: &[u8]) -> Digest {
    sha256_hex(bytes).try_into().unwrap()
}
struct Boundary(Arc<std::sync::atomic::AtomicBool>);
struct Channel(u8);
impl BuildBoundary for Boundary {
    fn launch(&self, bytes: Box<[u8]>, _: Cancellation) -> Reply<'_, OpenedWorker> {
        Box::pin(async move {
            if self.0.load(std::sync::atomic::Ordering::Relaxed) {
                return Err("unsupported test executable confinement");
            }
            Ok(OpenedWorker {
                executable: sum(&bytes),
                profile: sum(b"test profile"),
                environment: sum(b"enforced test environment"),
                worker: Box::new(Channel(1)),
            })
        })
    }
}
impl BuildWorker for Channel {
    fn exchange(&mut self, m: Option<HostMessage>) -> Reply<'_, WorkerMessage> {
        Box::pin(async move {
            match m {
                None => Ok(WorkerMessage::Ready { protocol: 1 }),
                Some(HostMessage::Start { scenario }) => {
                    assert!(!json!(scenario).to_string().contains("native answer"));
                    Ok(WorkerMessage::Generate {
                        turn: 1,
                        prompt: json!(scenario).to_string(),
                    })
                }
                Some(HostMessage::ProviderReply { text }) => Ok(WorkerMessage::Action {
                    turn: self.0,
                    action: serde_json::from_str(&text).map_err(|_| "unexpected agent action")?,
                }),
                Some(HostMessage::Observation { observation }) => {
                    assert_eq!(observation["name"], "process.execute");
                    self.0 += 1;
                    Ok(WorkerMessage::Generate {
                        turn: self.0,
                        prompt: format!("second public prompt {observation}"),
                    })
                }
                _ => Err("unexpected task protocol"),
            }
        })
    }
    fn finish(self: Box<Self>) -> Reply<'static, ()> {
        Box::pin(async { Ok(()) })
    }
}
fn signed_task(
    f: &Fx,
    app: &devworks_engine::Runtime,
    human: &InvocationContext,
    case: &FrozenTrial,
    unsupported: Arc<std::sync::atomic::AtomicBool>,
) -> (
    BuildTrials,
    devworks_core::services::evals::trial::BuildEvidence,
) {
    let project = human.project_id().unwrap();
    let image = |b: &[u8], commit: &str| ReleaseImage {
        source_commit: commit.repeat(40),
        revision: SubjectRevision {
            revision: Revision::new(1).unwrap(),
            content: sum(b),
        },
        byte_length: b.len() as u64,
        media_type: "application/octet-stream".into(),
    };
    let grant = ReleasePair {
        schema: "devworks-build-trial-pair/v1".into(),
        repository: "SceneWorks/DevWorks".into(),
        project: project.clone(),
        subject: id("devworks-app"),
        operating_system: std::env::consts::OS.into(),
        architecture: std::env::consts::ARCH.into(),
        worker_protocol: 1,
        public_cases: vec![case.case_identity()],
        baseline: image(b"graded task", "a"),
        candidate: image(b"other task", "b"),
    };
    let signer = SigningKey::from_bytes(&[41; 32]);
    let bytes = serde_json::to_vec(&grant).unwrap();
    let auth = AuthorizedPair::verify(
        signer.verifying_key().as_bytes(),
        &sum(&bytes),
        &bytes,
        &signer.sign(&bytes).to_bytes(),
    )
    .unwrap();
    let reference = app
        .artifacts()
        .publish_build_image(
            &*f.store,
            human,
            &auth,
            BuildArm::Baseline,
            &mut &b"graded task"[..],
        )
        .unwrap();
    let evidence = auth
        .bind(project, &grant.subject, BuildArm::Baseline, reference)
        .unwrap();
    let builds = BuildTrials::scripted(auth, sum(b"test profile"), Arc::new(Boundary(unsupported)));
    (builds, evidence)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn verify(
    scenario: Scenario,
    f: &Fx,
    app: Arc<devworks_engine::Runtime>,
    owner: Arc<NativeTrials>,
    profile: Arc<ManagedProfile>,
    human: &InvocationContext,
    case: &FrozenTrial,
    wire: &AutoWire,
    profiles: &devworks_engine::trials::native::managed_assignment::ManagedAssignments,
    source_assignment: &devworks_core::protocol::AssignmentId,
) {
    let unsupported = Arc::new(std::sync::atomic::AtomicBool::new(
        scenario == Scenario::ExecuteHigh,
    ));
    let (builds, evidence) = signed_task(f, &app, human, case, unsupported.clone());
    let owner = Arc::try_unwrap(owner).ok().unwrap().with_builds(builds);
    if scenario == Scenario::ExecuteHigh {
        let (denied, effects, observed) = owner
            .scripted_managed_execution(app.clone(), profile.clone(), case, &evidence)
            .await
            .unwrap();
        assert_eq!(
            denied.unavailable.as_deref(),
            Some("unsupported test executable confinement")
        );
        assert!(effects.is_empty() && observed["launch"].is_null() && observed["pin"].is_null());
        assert!(wire.requests.lock().unwrap().is_empty());
        unsupported.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    let (run, stages, route) = owner
        .scripted_managed_execution(app.clone(), profile.clone(), case, &evidence)
        .await
        .unwrap();
    if scenario == Scenario::ExecutePlanDenied {
        assert_eq!(
            run.unavailable.as_deref(),
            Some("managed transcript delivery unavailable"),
            "{run:?}"
        );
        assert_eq!(stages.len(), 2);
        assert!(
            run.steps
                .last()
                .and_then(|s| s.inference.as_ref())
                .is_some()
        );
        let last = run
            .steps
            .last()
            .unwrap()
            .inference
            .as_ref()
            .unwrap()
            .attempt
            .clone();
        let recorded = read(profile.store().as_ref(), |s| {
            s.sessions().tool_call(
                profile.actor().session_id().unwrap(),
                &last,
                "read-exact-source",
            )
        })
        .unwrap();
        assert_eq!(recorded.outcome.as_deref(), Some("Failed"));
        assert!(
            wire.requests
                .lock()
                .unwrap()
                .iter()
                .all(|r| !r.to_string().contains("captured_rebuild_contract"))
        );
        app.shutdown().await;
        return;
    }
    let plan = matches!(scenario, Scenario::ExecutePlan | Scenario::ExecutePlanAuto);
    assert_eq!(run.passed, Some(!plan), "{run:?}, {route}, {stages:?}");
    assert_eq!(run.steps.len(), if plan { 1 } else { 2 });
    if plan {
        assert_eq!(
            run.steps[0].action,
            json!({"needsSource":false,"findings":[]})
        );
    }
    assert_eq!(route["launch"]["executable"], json!(sum(b"graded task")));
    assert_eq!(route["tier"], "High");
    let receipts = stages
        .iter()
        .map(|stage| match stage {
            ManagedRecovery::ReceiptOnly { result, .. } => result,
            _ => panic!("unsettled {stage:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        receipts
            .iter()
            .filter(|r| matches!(r.effect, ManagedEffectRef::Conversation { .. }))
            .count(),
        if plan { 3 } else { 2 }
    );
    if scenario == Scenario::ExecuteTypedUnpriced {
        assert!(
            receipts
                .iter()
                .any(|r| matches!(r.effect, ManagedEffectRef::SystemOne { .. })
                    && !r.monetary_complete
                    && r.priced_micro_usd.is_none())
        );
    } else {
        assert!(
            receipts
                .iter()
                .all(|r| r.monetary_complete && r.priced_micro_usd.is_some()),
            "{receipts:?}"
        );
    }
    match scenario {
        Scenario::ExecutePlan | Scenario::ExecutePlanAuto => {
            if scenario == Scenario::ExecutePlanAuto {
                assert_eq!(route["decision"]["classifier"], "Low");
                assert!(matches!(receipts[0].effect, ManagedEffectRef::Low { .. }));
                assert_eq!(receipts.len(), 4);
            } else {
                assert!(route["decision"].is_null());
                assert_eq!(receipts.len(), 3);
            }
            let turns = wire.requests.lock().unwrap();
            assert!(
                turns
                    .last()
                    .unwrap()
                    .to_string()
                    .contains("captured_rebuild_contract")
            );
        }
        Scenario::ExecuteHigh => {
            assert!(route["decision"].is_null());
            assert_eq!(receipts.len(), 2)
        }
        Scenario::ExecuteTyped | Scenario::ExecuteTypedUnpriced => {
            assert_eq!(route["decision"]["classifier"], "SystemOne")
        }
        Scenario::ExecuteLow => {
            assert_eq!(route["decision"]["classifier"], "Low");
            assert!(receipts.len() >= 3)
        }
        _ => unreachable!(),
    }
    let sends = wire.requests.lock().unwrap().len();
    let (again, duplicate, observed) = owner
        .scripted_managed_execution(app.clone(), profile.clone(), case, &evidence)
        .await
        .unwrap();
    assert_eq!(json!(again), json!(run));
    assert_eq!(json!(duplicate), json!(stages));
    assert_eq!(observed, route);
    assert_eq!(wire.requests.lock().unwrap().len(), sends);
    assert!(
        read(&*f.store, |s| s
            .router()
            .session_pin(profile.actor().session_id().unwrap()))
        .is_none()
    );
    let original = profile.store().info();
    let k = profile.key().clone();
    drop(profile);
    let reopened = Arc::new(
        profiles
            .open(
                human,
                k.campaign.clone(),
                k.proposal.clone(),
                source_assignment.clone(),
                case,
                id("check"),
                k.arm,
                k.repetition,
            )
            .await
            .unwrap(),
    );
    assert_eq!(reopened.store().info().store_id, original.store_id);
    assert_ne!(reopened.store().info().boot_id, original.boot_id);
    assert!(reopened.revalidate().await.is_err());
    let (replayed, restored, observed) = owner
        .scripted_managed_execution(app.clone(), reopened, case, &evidence)
        .await
        .unwrap();
    assert_eq!(json!(replayed), json!(run));
    assert_eq!(json!(restored), json!(stages));
    assert_eq!(observed, route);
    assert_eq!(wire.requests.lock().unwrap().len(), sends);
    app.shutdown().await;
}

pub(crate) async fn execute_code_reviewer(
    f: &Fx,
    app: Arc<devworks_engine::Runtime>,
    human: &InvocationContext,
    case: &FrozenTrial,
    proposal: Id,
    assignment: devworks_core::protocol::AssignmentId,
) {
    use devworks_engine::trials::native::{SubjectField, TrialArm, campaign};
    let git = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join(if cfg!(windows) { "git.exe" } else { "git" }))
        .find(|p| p.is_file())
        .unwrap();
    let (builds, task) = signed_task(f, &app, human, case, Arc::default());
    let native = app
        .trial_executor(
            git,
            Arc::new(devworks_adapters::git_transport::NativeGitTransportFiles),
        )
        .unwrap()
        .with_builds(builds);
    let measurement = approved_suite(f, case);
    for policy in [Arm::Baseline, Arm::Candidate] {
        let arm = TrialArm {
            id: id(match policy {
                Arm::Baseline => "code-review-policy-baseline",
                Arm::Candidate => "code-review-policy-candidate",
            }),
            subject: proposal.clone(),
            revision: Revision::new(1).unwrap(),
            subject_field: SubjectField::Model,
            instructions: String::new(),
            model: id("watch-model"),
            max_tokens: 8192,
            temperature: None,
            check_id: id("check"),
            measurement_binding: Some(measurement.clone()),
        };
        let campaign_id = campaign(human, &arm.id);
        native
            .begin_managed(human, arm, case, 1, policy)
            .await
            .unwrap();
        let profiles = native.managed_assignments(
            Arc::new(SqliteManagedProfiles::new(
                f.h.root.clone(),
                f.h.clock(),
                f.h.ids.clone(),
            )),
            f.h.ids.clone(),
        );
        let profile = Arc::new(
            profiles
                .open(
                    human,
                    campaign_id,
                    proposal.clone(),
                    assignment.clone(),
                    case,
                    id("check"),
                    policy,
                    1,
                )
                .await
                .unwrap(),
        );
        let (run, ledger, route) = native
            .scripted_managed_execution(app.clone(), profile.clone(), case, &task)
            .await
            .unwrap();
        assert_eq!(run.passed, Some(false), "{run:?} {ledger:?}");
        assert_eq!(run.steps.len(), 1);
        assert_eq!(run.steps[0].action, json!({"findings":[]}));
        assert_eq!(route["tier"], "High");
        let mut rows = ledger.iter().map(|entry| match entry {
            ManagedRecovery::ReceiptOnly { result, .. } => result,
            other => panic!("expected a settled review effect: {other:?}"),
        });
        match policy {
            Arm::Baseline => assert!(route["decision"].is_null()),
            Arm::Candidate => {
                assert_eq!(route["decision"]["classifier"], "Low");
                assert!(matches!(
                    rows.next().unwrap().effect,
                    ManagedEffectRef::Low { .. }
                ));
            }
        }
        let result = rows.next().unwrap();
        assert!(rows.next().is_none());
        assert!(matches!(
            result.effect,
            ManagedEffectRef::Conversation { .. }
        ));
        assert_eq!(
            run.steps[0].inference.as_ref().unwrap().attempt,
            result.attempt
        );
    }
}
