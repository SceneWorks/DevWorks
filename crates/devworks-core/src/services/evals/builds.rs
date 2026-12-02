//! Host-scoped release selection shared by artifact admission and native execution.
use super::trial::{BuildArm, BuildEvidence, SubjectRevision};
use crate::{
    fingerprint::sha256_hex,
    ports::storage::StorageError,
    protocol::{
        Id, ProjectId,
        provider::{ArtifactRef, Digest},
    },
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};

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
    /// Case identities the signing authority explicitly releases as public synthetic input.
    #[serde(default)]
    pub public_cases: Vec<Digest>,
    pub baseline: ReleaseImage,
    pub candidate: ReleaseImage,
}

/// The host binds exact arm identities to a verified release selection or signed import.
#[derive(Clone)]
pub struct AuthorizedPair {
    selection: Selection,
    identity: Digest,
    proposal: Option<(super::adoption::Change, String)>,
    staged_release: Option<super::trial::StagedBuild>,
}

#[derive(Clone)]
enum Selection {
    Release(ReleasePair),
    BundledWorker {
        project: ProjectId,
        image: ReleaseImage,
        evaluator: Digest,
    },
}

impl AuthorizedPair {
    /// Pin the desktop-owned worker. The managed trial owner separately authorizes
    /// the exact proposal, assignment and case before releasing any inputs.
    pub fn for_bundled_worker(
        project: ProjectId,
        evaluator: Digest,
        image: ReleaseImage,
    ) -> Result<Self, &'static str> {
        if evaluator == image.revision.content || !Self::valid_image(&image) {
            return Err("incompatible bundled trial worker");
        }
        let identity = crate::fingerprint::canonical_digest(&serde_json::json!([
            "bundled-managed-worker-v1",
            project,
            evaluator,
            image
        ]))
        .map_err(|_| "invalid bundled worker identity")?
        .try_into()
        .map_err(|_| "invalid bundled worker identity")?;
        Ok(Self {
            selection: Selection::BundledWorker {
                project,
                image,
                evaluator,
            },
            identity,
            proposal: None,
            staged_release: None,
        })
    }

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
            crate::framing::parse(signed).map_err(|_| "invalid build authorization")?,
        )
        .map_err(|_| "invalid build authorization")?;
        if pair.public_cases.is_empty() || pair.public_cases.len() > 128 {
            return Err("the signed selection must release its public build fixtures");
        }
        Self::checked(pair, expected.clone())
    }

    /// Bind a verified, current stage to the kernel-measured baseline and the two
    /// lengths of the opened installed image and signed candidate entrypoint.
    pub fn from_verified_update(
        update: &crate::services::update::BuildEvaluationCandidate,
        running_image: &Digest,
        proposal: &Id,
        project: ProjectId,
        installed_length: u64,
    ) -> Result<Self, &'static str> {
        let old = update
            .change
            .baseline
            .as_ref()
            .ok_or("installed build unavailable")?;
        let stage = &update.stage.manifest;
        if &old.content != running_image
            || stage.entrypoint().content.sha256 != update.change.candidate.content.as_str()
        {
            return Err("selected images differ from the running app or signed stage");
        }
        let pin = |byte_length: u64, revision: SubjectRevision, source: String| ReleaseImage {
            source_commit: source,
            revision,
            byte_length,
            media_type: "application/octet-stream".into(),
        };
        let pair = ReleasePair {
            schema: "devworks-build-trial-pair/v1".into(),
            repository: stage.product.clone(),
            project,
            subject: update.change.source_id.clone(),
            operating_system: crate::ports::build_trials::HOST_OS.into(),
            architecture: crate::ports::build_trials::HOST_ARCH.into(),
            worker_protocol: 1,
            public_cases: Vec::new(),
            baseline: pin(installed_length, old.clone(), update.baseline_build.clone()),
            candidate: pin(
                stage.entrypoint().content.bytes,
                update.change.candidate.clone(),
                stage.build.clone(),
            ),
        };
        let identity = crate::fingerprint::sha256_hex(
            &serde_json::to_vec(&(
                "verified-update-build-trial-v1",
                proposal,
                &update.preparation,
                &update.stage.manifest_digest,
                &pair,
            ))
            .map_err(|_| "invalid package identity")?,
        )
        .try_into()
        .map_err(|_| "invalid package identity")?;
        let mut selection = Self::checked(pair, identity)?;
        selection.proposal = Some((update.change.clone(), update.preparation.clone()));
        selection.staged_release = Some(
            crate::services::evals::trial::StagedBuild::from_stage(&update.stage)
                .ok_or("invalid signed package identity")?,
        );
        Ok(selection)
    }

    fn checked(pair: ReleasePair, identity: Digest) -> Result<Self, &'static str> {
        if pair.schema != "devworks-build-trial-pair/v1"
            || pair.repository != "SceneWorks/DevWorks"
            || pair.subject.as_str() != "devworks-app"
            || pair.operating_system != crate::ports::build_trials::HOST_OS
            || pair.architecture != crate::ports::build_trials::HOST_ARCH
            || pair.worker_protocol != 1
            || pair.baseline.revision.content == pair.candidate.revision.content
            || !Self::valid_image(&pair.baseline)
            || !Self::valid_image(&pair.candidate)
        {
            return Err("incompatible build authorization");
        }
        Ok(Self {
            selection: Selection::Release(pair),
            identity,
            proposal: None,
            staged_release: None,
        })
    }

    fn valid_image(pin: &ReleaseImage) -> bool {
        crate::fingerprint::is_lower_hex(&pin.source_commit, 40)
            && pin.revision.revision.get() == 1
            && !pin.media_type.is_empty()
            && pin.media_type.len() <= 128
            && (1..=1_073_741_824).contains(&pin.byte_length)
    }

    pub(crate) fn image(&self, role: BuildArm) -> Option<&ReleaseImage> {
        match (&self.selection, role) {
            (Selection::Release(pair), BuildArm::Baseline) => Some(&pair.baseline),
            (Selection::Release(pair), BuildArm::Candidate) => Some(&pair.candidate),
            (Selection::BundledWorker { image, .. }, BuildArm::Candidate) => Some(image),
            (Selection::BundledWorker { .. }, BuildArm::Baseline) => None,
        }
    }
    pub(crate) fn project(&self) -> &ProjectId {
        match &self.selection {
            Selection::Release(pair) => &pair.project,
            Selection::BundledWorker { project, .. } => project,
        }
    }
    pub(crate) fn bundled_evaluator(&self) -> Option<&Digest> {
        match &self.selection {
            Selection::BundledWorker { evaluator, .. } => Some(evaluator),
            Selection::Release(_) => None,
        }
    }
    pub(crate) fn commitment(&self) -> &Digest {
        &self.identity
    }
    pub fn bind(
        &self,
        project: &ProjectId,
        subject: &Id,
        role: BuildArm,
        artifact: ArtifactRef,
    ) -> Result<BuildEvidence, StorageError> {
        let pin = self.image(role).ok_or(StorageError::ScopeDenied)?;
        if project != self.project()
            || subject.as_str() != "devworks-app"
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
            worker_protocol: 1,
        })
    }
    pub fn proposal(&self) -> Option<&(super::adoption::Change, String)> {
        self.proposal.as_ref()
    }
    pub fn permits_public_case(&self, identity: &Digest) -> bool {
        matches!(&self.selection, Selection::Release(pair) if pair.public_cases.contains(identity))
    }
    pub fn permits_managed_case(&self, evaluator: &Digest, identity: &Digest) -> bool {
        self.bundled_evaluator() == Some(evaluator) || self.permits_public_case(identity)
    }
    pub fn revision(&self, role: BuildArm) -> Result<SubjectRevision, StorageError> {
        self.image(role)
            .map(|image| image.revision.clone())
            .ok_or(StorageError::ScopeDenied)
    }
}
