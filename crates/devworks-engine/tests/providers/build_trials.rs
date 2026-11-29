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
        evals::trial::{BuildArm, SubjectRevision, load_step},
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
    runtime().block_on(exercise_pair());
}

async fn exercise_pair() {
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
    let images = [artifact(b"baseline bytes"), artifact(b"candidate bytes")];
    let pin = |image: &ArtifactRef, commit: &str| ReleaseImage {
        source_commit: commit.repeat(40),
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
        baseline: pin(&images[0], "a"),
        candidate: pin(&images[1], "b"),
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
        executor().with_scripted_builds(BuildTrials::scripted(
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
        measurement_binding: Some(sum(b"pinned suite")),
    };
    let srv = service(false);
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
    assert!(
        service(true)
            .repetition(&owner, &ids[0], 1, Cancellation::new())
            .await
            .is_err()
    );
    assert_eq!(f.http.lock().unwrap().requests.lock().unwrap().len(), 0);
    f.http.lock().unwrap().repeat_body=Some(format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[{"index":0,"delta":{"content":r#"{"answer":"echo"}"#},"finish_reason":"stop"}]})).into_bytes());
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
        assert_eq!(recorded.authorization, sum(&signed));
        assert_eq!(receipt.steps.len(), 2);
        assert_eq!(receipt.passed, None);
        assert!(!receipt.isolation_verified);
        assert_eq!(
            receipt.unavailable.as_deref(),
            Some("scripted build boundary")
        );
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
    let mut changed = grant;
    changed.candidate.source_commit = "c".repeat(40);
    let changed = serde_json::to_vec(&changed).unwrap();
    let changed_auth = verify(&sum(&changed), &changed, &key.sign(&changed).to_bytes()).unwrap();
    let changed_service = executor().with_scripted_builds(BuildTrials::scripted(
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
