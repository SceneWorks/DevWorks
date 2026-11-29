//! The trusted build-trial owner. A release authority binds each arm, source commit,
//! target and executable digest. Artifact visibility alone never authorizes execution.
use super::{worker, *};
use devworks_core::{
    context::InvocationContext,
    ports::storage::{ApplicationStore, StorageError},
    protocol::{ProjectId, provider::ArtifactRef},
    services::{
        artifacts::ArtifactService,
        evals::trial::{BuildArm, BuildEvidence, SubjectRevision},
    },
};
use ed25519_dalek::{Signature, VerifyingKey};
use std::{io::Read, pin::Pin, time::Duration};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseImage {
    pub source_commit: String,
    pub revision: SubjectRevision,
    pub byte_length: u64,
    pub media_type: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleasePair {
    pub schema: String,
    pub repository: String,
    pub project: ProjectId,
    pub subject: Id,
    pub operating_system: String,
    pub architecture: String,
    pub worker_protocol: u8,
    pub baseline: ReleaseImage,
    pub candidate: ReleaseImage,
}

/// The host binds exact arm identities to a verified release selection or signed import.
#[derive(Clone)]
pub struct AuthorizedPair {
    pair: ReleasePair,
    identity: Digest,
    pub(super) preparation: Option<String>,
    staged_release: Option<devworks_core::services::evals::trial::StagedBuild>,
}
impl AuthorizedPair {
    pub fn verify(
        key: &[u8; 32],
        expected: &Digest,
        signed: &[u8],
        signature: &[u8; 64],
    ) -> Result<Self, &'static str> {
        if signed.len() > 16 * 1024 || expected.as_str() != sha256_hex(signed) {
            return Err("build authorization digest mismatch");
        }
        let key = VerifyingKey::from_bytes(key).map_err(|_| "unknown build authority")?;
        key.verify_strict(signed, &Signature::from_bytes(signature))
            .map_err(|_| "invalid build authority signature")?;
        let pair: ReleasePair = serde_json::from_value(
            devworks_core::framing::parse(signed).map_err(|_| "invalid build authorization")?,
        )
        .map_err(|_| "invalid build authorization")?;
        Self::checked(pair, expected.clone())
    }

    /// Bind a verified, current stage to the kernel-measured baseline and the two
    /// exact project-visible artifact references selected for this evaluation.
    pub fn from_verified_update(
        update: &devworks_core::services::update::BuildEvaluationCandidate,
        running_image: &Digest,
        proposal: &Id,
        project: ProjectId,
        images: &[ArtifactRef; 2],
    ) -> Result<Self, &'static str> {
        let old = update
            .change
            .baseline
            .as_ref()
            .ok_or("installed build unavailable")?;
        let stage = &update.stage.manifest;
        if &old.content != running_image
            || images[0].sha256 != old.content
            || images[1].sha256 != update.change.candidate.content
            || images[1].byte_length.get() as u64 != stage.entrypoint().content.bytes
            || stage.entrypoint().content.sha256 != update.change.candidate.content.as_str()
        {
            return Err("selected images differ from the running app or signed stage");
        }
        let pin =
            |reference: &ArtifactRef, revision: SubjectRevision, source: String| ReleaseImage {
                source_commit: source,
                revision,
                byte_length: reference.byte_length.get() as u64,
                media_type: reference.media_type.clone(),
            };
        let pair = ReleasePair {
            schema: "devworks-build-trial-pair/v1".into(),
            repository: stage.product.clone(),
            project,
            subject: update.change.source_id.clone(),
            operating_system: std::env::consts::OS.into(),
            architecture: std::env::consts::ARCH.into(),
            worker_protocol: 1,
            baseline: pin(&images[0], old.clone(), update.baseline_build.clone()),
            candidate: pin(
                &images[1],
                update.change.candidate.clone(),
                stage.build.clone(),
            ),
        };
        let identity = digest(&(
            "verified-update-build-trial-v1",
            proposal,
            &update.preparation,
            &update.stage.manifest_digest,
            &pair,
        ));
        let mut selection = Self::checked(pair, identity)?;
        selection.preparation = Some(update.preparation.clone());
        selection.staged_release = Some(
            devworks_core::services::evals::trial::StagedBuild::from_stage(&update.stage)
                .ok_or("invalid signed package identity")?,
        );
        Ok(selection)
    }

    fn checked(pair: ReleasePair, identity: Digest) -> Result<Self, &'static str> {
        if pair.schema != "devworks-build-trial-pair/v1"
            || pair.repository != "SceneWorks/DevWorks"
            || pair.subject.as_str() != "devworks-app"
            || pair.operating_system != std::env::consts::OS
            || pair.architecture != std::env::consts::ARCH
            || pair.worker_protocol != 1
            || pair.baseline.revision.content == pair.candidate.revision.content
            || [&pair.baseline, &pair.candidate].iter().any(|pin| {
                !devworks_core::fingerprint::is_lower_hex(&pin.source_commit, 40)
                    || pin.revision.revision.get() != 1
                    || pin.media_type.is_empty()
                    || pin.media_type.len() > 128
                    || !(1..=1_073_741_824).contains(&pin.byte_length)
            })
        {
            return Err("incompatible build authorization");
        }
        Ok(Self {
            pair,
            identity,
            preparation: None,
            staged_release: None,
        })
    }

    fn image(&self, role: BuildArm) -> &ReleaseImage {
        match role {
            BuildArm::Baseline => &self.pair.baseline,
            BuildArm::Candidate => &self.pair.candidate,
        }
    }
    pub(super) fn bind(
        &self,
        project: &ProjectId,
        subject: &Id,
        role: BuildArm,
        artifact: ArtifactRef,
    ) -> Result<BuildEvidence, StorageError> {
        let pin = self.image(role);
        if project != &self.pair.project
            || subject != &self.pair.subject
            || pin.revision.content != artifact.sha256
            || artifact.byte_length.get() as u64 != pin.byte_length
            || artifact.media_type != pin.media_type
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(BuildEvidence {
            staged_release: self.staged_release.clone(),
            role,
            authorization: self.identity.clone(),
            source_commit: pin.source_commit.clone(),
            artifact,
            worker_protocol: self.pair.worker_protocol,
        })
    }
    pub(super) fn revision(&self, role: BuildArm) -> SubjectRevision {
        self.image(role).revision.clone()
    }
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

pub struct BuildTrials {
    pub(super) authority: AuthorizedPair,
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
    Local(worker::Conversation),
    Worker {
        channel: Box<dyn BuildWorker>,
        next: Option<worker::HostMessage>,
    },
}
impl Conversation {
    pub fn new(scenario: worker::PublicScenario, channel: Option<Box<dyn BuildWorker>>) -> Self {
        match channel {
            None => Self::Local(worker::Conversation::new(scenario)),
            Some(channel) => Self::Worker {
                channel,
                next: Some(worker::HostMessage::Start { scenario }),
            },
        }
    }
    pub async fn prompt(
        &mut self,
        turn: u8,
        cancel: &Cancellation,
    ) -> Result<String, &'static str> {
        match self {
            Self::Local(local) => local.prompt(),
            Self::Worker { channel, next } => {
                match bounded(cancel, channel.exchange(next.take())).await? {
                    worker::WorkerMessage::Generate {
                        turn: actual,
                        prompt,
                    } if actual == turn && !prompt.is_empty() && prompt.len() <= 512 * 1024 => {
                        Ok(prompt)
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
            Self::Local(_) => Ok(worker::provider_action(text)),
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
    pub fn observe(&mut self, action: Value, observation: Value) {
        match self {
            Self::Local(local) => local.observe(action, observation),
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
