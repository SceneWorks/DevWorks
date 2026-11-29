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
struct Boundary;
struct Channel(u8);
impl BuildBoundary for Boundary {
    fn launch(&self, bytes: Box<[u8]>, _: Cancellation) -> Reply<'_, OpenedWorker> {
        Box::pin(async move {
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
pub(super) async fn verify(
    scenario: Scenario,
    f: &Fx,
    app: Arc<devworks_engine::Runtime>,
    owner: Arc<NativeTrials>,
    profile: Arc<ManagedProfile>,
    human: &InvocationContext,
    case: &FrozenTrial,
    wire: &AutoWire,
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
    let owner = Arc::try_unwrap(owner)
        .ok()
        .unwrap()
        .with_builds(BuildTrials::scripted(
            auth,
            sum(b"test profile"),
            Arc::new(Boundary),
        ));
    let (run, stages, route) = owner
        .scripted_managed_execution(app.clone(), profile.clone(), case, &evidence)
        .await
        .unwrap();
    assert_eq!(
        run.passed,
        Some(scenario != Scenario::ExecutePlan),
        "{run:?}, {route}, {stages:?}"
    );
    assert_eq!(
        run.steps.len(),
        if scenario == Scenario::ExecutePlan {
            1
        } else {
            2
        }
    );
    if scenario == Scenario::ExecutePlan {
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
        if scenario == Scenario::ExecutePlan {
            3
        } else {
            2
        }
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
        Scenario::ExecutePlan => {
            assert!(route["decision"].is_null());
            assert_eq!(receipts.len(), 3);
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
    app.shutdown().await;
}
