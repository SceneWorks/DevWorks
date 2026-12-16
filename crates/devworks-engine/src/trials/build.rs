//! The trusted build-trial owner. A release authority binds each arm, source commit,
//! target and executable digest. Artifact visibility alone never authorizes execution.
use super::{worker, *};
use devworks_core::{
    context::InvocationContext,
    ports::storage::{ApplicationStore, StorageError},
    protocol::{ProjectId, provider::ArtifactRef},
    services::{artifacts::ArtifactService, evals::trial::BuildEvidence},
};
use std::{borrow::Cow, io::Read, pin::Pin, time::Duration};

pub use devworks_core::services::evals::builds::{AuthorizedPair, ReleaseImage, ReleasePair};

/// The desktop supplies the executable bytes embedded by its own build. Suite
/// records may select case inputs and an assignment, but cannot choose a worker.
pub struct BundledManagedWorker {
    evaluator: Digest,
    image: ReleaseImage,
    bytes: Cow<'static, [u8]>,
    boundary: Arc<dyn devworks_core::ports::build_trials::ExecutionBoundary>,
}

impl std::fmt::Debug for BundledManagedWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BundledManagedWorker")
            .field("evaluator", &self.evaluator)
            .field("image", &self.image)
            .finish_non_exhaustive()
    }
}

impl BundledManagedWorker {
    pub fn new(
        evaluator: Digest,
        source_commit: &str,
        bytes: Cow<'static, [u8]>,
        boundary: Arc<dyn devworks_core::ports::build_trials::ExecutionBoundary>,
    ) -> Self {
        let image = ReleaseImage {
            source_commit: source_commit.to_owned(),
            revision: devworks_core::services::evals::trial::SubjectRevision {
                revision: devworks_core::protocol::Revision::new(1).expect("worker revision"),
                content: sha256_hex(&bytes).try_into().expect("SHA-256"),
            },
            byte_length: bytes.len() as u64,
            media_type: "application/octet-stream".into(),
        };
        Self {
            evaluator,
            image,
            bytes,
            boundary,
        }
    }

    pub(crate) fn prepare(
        &self,
        store: &dyn ApplicationStore,
        artifacts: &ArtifactService,
        ctx: &InvocationContext,
    ) -> Result<(BuildTrials, ArtifactRef), StorageError> {
        use devworks_core::services::artifacts::evidence::EvidenceFailure;
        use devworks_core::services::evals::trial::BuildArm;
        let project = ctx.project_id().cloned().ok_or(StorageError::ScopeDenied)?;
        let authority =
            AuthorizedPair::for_bundled_worker(project, self.evaluator.clone(), self.image.clone())
                .map_err(|error| StorageError::InvalidRecord(error.into()))?;
        let artifact = artifacts
            .publish_build_image(
                store,
                ctx,
                &authority,
                BuildArm::Candidate,
                &mut &self.bytes[..],
            )
            .map_err(|error| match error {
                EvidenceFailure::Storage(error) => error,
                EvidenceFailure::Refused(reason) => StorageError::InvalidRecord(format!(
                    "Could not retain the bundled worker: {reason:?}"
                )),
            })?;
        Ok((
            BuildTrials::native(authority, self.boundary.clone()),
            artifact,
        ))
    }
}

/// The built-in diagnostic case is available without access to any real project content.
pub fn public_case() -> Result<FrozenTrial, &'static str> {
    FrozenTrial::freeze(TrialCase {
        source: "devworks-public-file-list-v1".into(),
        captured_at_ms: 0,
        task: "Name the text file provided in this disposable repository.".into(),
        files: [(
            "example.txt".into(),
            "A public development fixture.\n".into(),
        )]
        .into(),
        new_paths: Default::default(),
        source_files: Default::default(),
        read_only: true,
        checks_pass: true,
        review_approved: false,
        grade: Grade {
            expected_answer: "example.txt".into(),
            accepted_answers: vec![],
            expected_files: Default::default(),
            require_delivery: false,
            private_resources: Default::default(),
        },
    })
}

type Reply<'a, T> = Pin<Box<dyn Future<Output = Result<T, &'static str>> + Send + 'a>>;
/// Trusted backend interface. The channel must own its whole disposable process tree.
/// Dropping it, including when a deadline expires, stops the tree and closes its handles.
pub trait BuildWorker: Send {
    fn exchange(
        &mut self,
        message: Option<worker::HostMessage>,
    ) -> Reply<'_, worker::WorkerMessage>;
    fn finish(self: Box<Self>) -> Reply<'static, ()>;
}
pub struct OpenedWorker {
    /// Measured by the outside launcher from the protected opened image, never from stdout.
    pub executable: Digest,
    pub profile: Digest,
    pub environment: Digest,
    pub worker: Box<dyn BuildWorker>,
}
pub trait BuildBoundary: Send + Sync {
    /// Consume the owned immutable bytes. Never reopen the artifact by file name.
    fn launch(&self, bytes: Box<[u8]>, cancel: Cancellation) -> Reply<'_, OpenedWorker>;
}

#[derive(Clone)]
pub struct BuildTrials {
    pub(crate) authority: AuthorizedPair,
    boundary: Arc<dyn BuildBoundary>,
    pub(super) profile: Digest,
    pub(super) native: bool,
}
#[cfg(any(test, feature = "test-support"))]
impl BuildTrials {
    pub fn scripted(
        authority: AuthorizedPair,
        profile: Digest,
        boundary: Arc<dyn BuildBoundary>,
    ) -> Self {
        Self {
            authority,
            native: false,
            boundary,
            profile,
        }
    }
}

struct NativeBoundary(Arc<dyn devworks_core::ports::build_trials::ExecutionBoundary>);
struct NativeWorker(Box<dyn devworks_core::ports::build_trials::ConfinedProcess>);
impl BuildBoundary for NativeBoundary {
    fn launch(&self, bytes: Box<[u8]>, cancel: Cancellation) -> Reply<'_, OpenedWorker> {
        Box::pin(async move {
            let opened = self.0.open(bytes, cancel).await?;
            Ok(OpenedWorker {
                executable: opened.executable,
                profile: self.0.policy(),
                environment: opened.environment,
                worker: Box::new(NativeWorker(opened.process)),
            })
        })
    }
}
impl BuildWorker for NativeWorker {
    fn exchange(
        &mut self,
        message: Option<worker::HostMessage>,
    ) -> Reply<'_, worker::WorkerMessage> {
        Box::pin(async move {
            let frame = message
                .map(|m| serde_json::to_vec(&m))
                .transpose()
                .map_err(|_| "invalid trial worker input")?;
            let output = self.0.exchange(frame).await?;
            let data =
                devworks_core::framing::parse(&output).map_err(|_| "invalid trial worker frame")?;
            serde_json::from_value(data).map_err(|_| "incompatible trial worker message")
        })
    }
    fn finish(self: Box<Self>) -> Reply<'static, ()> {
        self.0
            .finish(serde_json::to_vec(&worker::HostMessage::Finish).expect("fixed host message"))
    }
}
impl BuildTrials {
    /// The desktop supplies its native process owner. Every launch must pass the live
    /// kernel canaries and the immutable image handshake before a result can qualify.
    pub fn native(
        authority: AuthorizedPair,
        boundary: Arc<dyn devworks_core::ports::build_trials::ExecutionBoundary>,
    ) -> Self {
        let profile = boundary.policy();
        Self {
            authority,
            profile,
            native: true,
            boundary: Arc::new(NativeBoundary(boundary)),
        }
    }
}

pub(super) async fn bounded<T>(
    cancel: &Cancellation,
    operation: impl Future<Output = Result<T, &'static str>>,
) -> Result<T, &'static str> {
    let wake = devworks_core::ports::storage::Wake::new();
    let generation = wake.generation();
    cancel.wake_on_cancel(&wake);
    if cancel.is_cancelled() {
        return Err("cancelled");
    }
    tokio::select! { biased;
        _=wake.changed_after(generation) => Err("cancelled"),
        result=tokio::time::timeout(Duration::from_secs(30), operation) =>
            result.map_err(|_| "trial worker timeout")?,
    }
}
impl BuildTrials {
    pub(super) fn current(
        &self,
        project: &ProjectId,
        subject: &Id,
        evidence: &BuildEvidence,
    ) -> Result<(), &'static str> {
        let bound = self
            .authority
            .bind(project, subject, evidence.role, evidence.artifact.clone())
            .map_err(|_| "build authorization unavailable")?;
        if &bound != evidence {
            return Err("stale build authorization");
        }
        Ok(())
    }
    pub(super) async fn open(
        &self,
        store: Arc<dyn ApplicationStore>,
        artifacts: Arc<ArtifactService>,
        ctx: InvocationContext,
        evidence: &BuildEvidence,
        cancel: &Cancellation,
    ) -> Result<OpenedWorker, &'static str> {
        let reference = evidence.artifact.clone();
        let stopping = cancel.clone();
        let bytes = tokio::task::spawn_blocking(move || {
            let mut version = artifacts
                .open_exact_version(store.as_ref(), &ctx, &reference)
                .map_err(|_| "authorized build artifact unavailable")?;
            let length = reference.byte_length.get() as usize;
            let mut data = Vec::new();
            let mut buffer = vec![0; 65536];
            loop {
                if stopping.is_cancelled() {
                    return Err("cancelled");
                }
                let count = version
                    .reader
                    .read(&mut buffer)
                    .map_err(|_| "authorized build artifact unreadable")?;
                if count == 0 {
                    break;
                }
                if count > length - data.len() {
                    return Err("authorized build length mismatch");
                }
                data.try_reserve(count)
                    .map_err(|_| "build exceeds available memory")?;
                data.extend_from_slice(&buffer[..count]);
            }
            if data.len() != length || sha256_hex(&data) != reference.sha256.as_str() {
                return Err("opened build content mismatch");
            }
            Ok(data.into_boxed_slice())
        })
        .await
        .map_err(|_| "authorized build artifact unavailable")??;
        let mut launched = bounded(cancel, self.boundary.launch(bytes, cancel.clone())).await?;
        if launched.executable != evidence.artifact.sha256 || launched.profile != self.profile {
            return Err("opened image or enforced confinement mismatch");
        }
        if !matches!(
            bounded(cancel, launched.worker.exchange(None)).await?,
            worker::WorkerMessage::Ready { protocol: 1 }
        ) {
            return Err("incompatible trial worker");
        }
        Ok(launched)
    }
}

pub(super) enum Conversation {
    Local(
        worker::Conversation,
        devworks_core::providers::context_policy::ContextPolicy,
    ),
    Context(context::TrialContext),
    Worker {
        channel: Box<dyn BuildWorker>,
        next: Option<worker::HostMessage>,
    },
}
impl Conversation {
    pub fn new(
        scenario: worker::PublicScenario,
        channel: Option<Box<dyn BuildWorker>>,
        policy: devworks_core::providers::context_policy::ContextPolicy,
        guarded: bool,
    ) -> Self {
        let projection = devworks_core::providers::context_policy::ContextPolicy {
            stable_cache_prefixes: false,
            ..policy
        };
        match channel {
            None => {
                let mut local = worker::Conversation::new(scenario);
                if guarded {
                    local.enable_guarded_actions();
                }
                if policy.version == 1 && projection != Default::default() {
                    Self::Context(context::TrialContext::new(local.scenario, policy))
                } else {
                    Self::Local(local, policy)
                }
            }
            Some(channel) => Self::Worker {
                channel,
                next: Some(worker::HostMessage::Start { scenario }),
            },
        }
    }
    pub async fn prompt(
        &mut self,
        turn: u8,
        steps: &[TrialStep],
        private: &BTreeSet<Resource>,
        cancel: &Cancellation,
    ) -> Result<(String, Option<context::TrialContextDelivery>), &'static str> {
        match self {
            Self::Local(local, policy) => {
                let prompt = local.prompt()?;
                let bytes = steps.iter().map(|s| s.observation.to_string().len()).sum();
                let stats = context::TrialContextDelivery {
                    delivery: devworks_core::providers::context_policy::ContextDelivery {
                        policy: *policy,
                        original_bytes: bytes,
                        delivered_bytes: bytes,
                        ..Default::default()
                    },
                    prompt_bytes: prompt.len(),
                    recovery_action_bytes: None,
                };
                Ok((prompt, Some(stats)))
            }
            Self::Context(ctx) => ctx
                .prompt(steps, private, cancel)
                .map(|(p, stats)| (p, Some(stats))),
            Self::Worker { channel, next } => {
                match bounded(cancel, channel.exchange(next.take())).await? {
                    worker::WorkerMessage::Generate {
                        turn: actual,
                        prompt,
                    } if actual == turn && !prompt.is_empty() && prompt.len() <= 512 * 1024 => {
                        Ok((prompt, None))
                    }
                    _ => Err("invalid trial worker generation request"),
                }
            }
        }
    }
    pub async fn action(
        &mut self,
        turn: u8,
        text: String,
        cancel: &Cancellation,
    ) -> Result<Value, &'static str> {
        match self {
            Self::Local(..) | Self::Context(_) => Ok(worker::provider_action(text)),
            Self::Worker { channel, .. } => match bounded(
                cancel,
                channel.exchange(Some(worker::HostMessage::ProviderReply { text })),
            )
            .await?
            {
                worker::WorkerMessage::Action {
                    turn: actual,
                    action,
                } if actual == turn
                    && serde_json::to_vec(&action).is_ok_and(|bytes| bytes.len() <= 65536) =>
                {
                    Ok(action)
                }
                _ => Err("invalid trial worker action"),
            },
        }
    }
    pub fn recover(
        &self,
        action: &Value,
        steps: &[TrialStep],
        private: &BTreeSet<Resource>,
    ) -> Option<Step> {
        match self {
            Self::Context(ctx) => ctx.recover(action, steps, private),
            _ => None,
        }
    }
    pub fn observe(&mut self, action: Value, observation: Value) {
        match self {
            Self::Context(_) => {}
            Self::Local(local, _) => local.observe(action, observation),
            Self::Worker { next, .. } => {
                *next = Some(worker::HostMessage::Observation { observation })
            }
        }
    }
    pub async fn finish(self, cancel: &Cancellation) -> Result<(), &'static str> {
        if let Self::Worker { channel, .. } = self {
            bounded(cancel, channel.finish()).await?;
        }
        Ok(())
    }
}
