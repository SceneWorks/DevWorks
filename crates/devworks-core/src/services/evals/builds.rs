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
    pub baseline: ReleaseImage,
    pub candidate: ReleaseImage,
}

/// The host binds exact arm identities to a verified release selection or signed import.
#[derive(Clone)]
pub struct AuthorizedPair {
    pair: ReleasePair,
    identity: Digest,
    pub preparation:Option<String>,
    staged_release:Option<super::trial::StagedBuild>,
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
            crate::framing::parse(signed).map_err(|_| "invalid build authorization")?,
        )
        .map_err(|_| "invalid build authorization")?;
        Self::checked(pair, expected.clone())
    }

    /// Bind a verified, current stage to the kernel-measured baseline and the two
    /// exact project-visible artifact references selected for this evaluation.
    pub fn from_verified_update(
        update: &crate::services::update::BuildEvaluationCandidate,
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
        let identity = crate::fingerprint::sha256_hex(&serde_json::to_vec(&(
            "verified-update-build-trial-v1",
            proposal,
            &update.preparation,
            &update.stage.manifest_digest,
            &pair,
        )).map_err(|_|"invalid package identity")?).try_into().map_err(|_|"invalid package identity")?;
        let mut selection = Self::checked(pair, identity)?;
        selection.preparation = Some(update.preparation.clone());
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
            || pair.operating_system != std::env::consts::OS
            || pair.architecture != std::env::consts::ARCH
            || pair.worker_protocol != 1
            || pair.baseline.revision.content == pair.candidate.revision.content
            || [&pair.baseline, &pair.candidate].iter().any(|pin| {
                !crate::fingerprint::is_lower_hex(&pin.source_commit, 40)
                    || pin.revision.revision.get() != 1
                    || pin.media_type.is_empty()
                    || pin.media_type.len() > 128
                    || !(1..=1_073_741_824).contains(&pin.byte_length)
            })
        {
            return Err("incompatible build authorization");
        }
        Ok(Self {pair,identity,preparation:None,staged_release:None})
    }

    pub(crate) fn image(&self, role: BuildArm) -> &ReleaseImage {
        match role {
            BuildArm::Baseline => &self.pair.baseline,
            BuildArm::Candidate => &self.pair.candidate,
        }
    }
    pub(crate) fn project(&self) -> &ProjectId {
        &self.pair.project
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
            staged_release:self.staged_release.clone(),
            role,
            authorization: self.identity.clone(),
            source_commit: pin.source_commit.clone(),
            artifact,
            worker_protocol: self.pair.worker_protocol,
        })
    }
    pub fn revision(&self, role: BuildArm) -> SubjectRevision {
        self.image(role).revision.clone()
    }
}
