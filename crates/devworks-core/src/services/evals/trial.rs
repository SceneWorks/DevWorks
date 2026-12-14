//! Read-only projections of immutable isolated trial evidence. Only the trusted evaluation
//! executor records these rows. A reader must establish the human's project scope first.
//! A trial run and its steps have their own identities, independent of chat transcripts.
use crate::{
    ports::storage::{EvalRead, StorageError},
    protocol::{ActorId, AssignmentId, Id, ProjectId, Revision, StoreId, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which effective setting contains the single named subject under test. Other settings
/// still participate in matching. Instructions carry the actual rendered role/skill text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TrialSubjectField {
    Instructions,
    Model,
    ProposalMaterial,
    Build,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SubjectRevision {
    pub revision: Revision,
    pub content: Digest,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BuildArm {
    Baseline,
    Candidate,
}

/// The update owner's signed package, including its complete file inventory and
/// migration/launch metadata, and the entrypoint the separate process owner measures.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StagedBuild {
    pub manifest: Digest,
    pub archive: Digest,
    pub executable: Digest,
}
impl StagedBuild {
    pub fn from_stage(stage: &crate::ports::update::StagedRelease) -> Option<Self> {
        let file = stage
            .manifest
            .files
            .iter()
            .find(|f| f.executable && f.path == stage.manifest.owner.entrypoint())?;
        Some(Self {
            manifest: stage.manifest_digest.clone().try_into().ok()?,
            archive: stage.manifest.archive.sha256.clone().try_into().ok()?,
            executable: file.content.sha256.clone().try_into().ok()?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuildEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_release: Option<StagedBuild>,
    pub role: BuildArm,
    pub authorization: Digest,
    pub source_commit: String,
    pub artifact: crate::protocol::provider::ArtifactRef,
    pub worker_protocol: u8,
}

/// The durable native routing experiment. The ordinary trial steps remain the scoring
/// inputs. This receipt binds the private assignment and every parent-accounted stage.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedTrialEvidence {
    pub profile: super::managed_profile::ProfileKey,
    pub proposal_binding: Digest,
    pub source: Digest,
    pub routing: Digest,
    pub assignment_producer: Digest,
    pub evaluation_producer: Digest,
    pub task: BuildEvidence,
    pub task_environment: Digest,
    pub source_assignment: AssignmentId,
    pub source_state: Digest,
    pub child_store: StoreId,
    pub child_assignment: AssignmentId,
    pub child_session: Id,
    pub pin: Id,
    pub tier: crate::protocol::records::TierName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier: Option<crate::services::router::auto_routing::Assignment>,
    pub policy_enabled: bool,
    pub effects: Vec<ManagedTrialEffect>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedTrialEffect {
    pub effect: super::managed_profile::ManagedEffectRef,
    pub request: Id,
    pub attempt: Id,
    pub receipt_digest: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialSettings {
    pub models: Digest,
    pub tools: Digest,
    pub budgets: Digest,
    pub environment: Digest,
    pub other: Digest,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialConfiguration {
    pub requested_model: Id,
    pub effective_models: Vec<Id>,
    pub instructions_digest: Digest,
    pub max_output_tokens: u32,
    pub max_turns: u8,
    pub temperature: Option<f64>,
    pub read_only: bool,
    pub git_version: Option<String>,
    pub operating_system: String,
    pub architecture: String,
}
/// Proof recorded by the skill catalog broker for the measured subject.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TrialSkillEvidence {
    Absent,
    Read { instruction_id: Id },
    Unread { instruction_id: Id },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialReceipt {
    pub id: Id,
    pub project: ProjectId,
    pub owner: ActorId,
    pub repetition: u16,
    pub subject: Id,
    pub subject_field: TrialSubjectField,
    /// Set by an executor that resolved and exercised the actual subject owner. Historical
    /// raw instruction/model experiments remain readable without this attestation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_subject: Option<crate::protocol::records::EvalSubjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_preparation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill_evidence: Option<TrialSkillEvidence>,
    pub subject_revision: SubjectRevision,
    pub snapshot: Digest,
    pub fixture: Digest,
    pub settings: TrialSettings,
    pub configuration: TrialConfiguration,
    pub isolation_verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed: Option<ManagedTrialEvidence>,
    pub check_id: Id,
    pub measurement: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_binding: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_identity: Option<Digest>,
    pub score: Option<f64>,
    pub passed: Option<bool>,
    pub unavailable: Option<String>,
    /// Typed trial outcome preserved from the executing harness (`Completed`, `BudgetExhausted`,
    /// `Cancelled`, `InfrastructureFailure`, `Contaminated`). Absent only on legacy receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<super::task_qualification::TrialOutcome>,
    pub detection_limit: String,
    pub steps: Vec<Id>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialStepEvidence {
    pub id: Id,
    pub run: Id,
    pub turn: u8,
    pub action: Value,
    pub observation: Value,
    pub resolved: Vec<Value>,
    pub inference: Option<TrialInferenceEvidence>,
}
impl TrialStepEvidence {
    /// Only the final assistant answer. Tool arguments, outcomes, and grading evidence
    /// are not interchangeable with the answer being judged.
    pub fn visible_output(&self) -> Option<&str> {
        if self.observation.get("finished")?.as_bool()? && self.action.as_object()?.len() == 1 {
            self.action.get("answer")?.as_str()
        } else {
            None
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrialInferenceEvidence {
    pub request: Id,
    pub attempt: Id,
    pub model: Id,
    pub upstream: String,
    pub reported_model: Option<String>,
    pub connection: Id,
    pub account_revision: Revision,
    pub endpoint_profile: String,
    pub effective_effort: Option<String>,
}

pub fn load_receipt(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
) -> Result<Option<TrialReceipt>, StorageError> {
    let result: Option<TrialReceipt> =
        crate::services::evals::rubric::recorded(read, project, run, "trial/receipt")?;
    if result
        .as_ref()
        .is_some_and(|r| &r.project != project || &r.id != run)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(result)
}
pub fn load_step(
    read: &dyn EvalRead,
    project: &ProjectId,
    run: &Id,
    step: &Id,
) -> Result<Option<TrialStepEvidence>, StorageError> {
    let result: Option<TrialStepEvidence> = crate::services::evals::rubric::recorded(
        read,
        project,
        run,
        &format!("trial/step/{}", step.as_str()),
    )?;
    if result
        .as_ref()
        .is_some_and(|r| &r.run != run || &r.id != step)
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(result)
}
