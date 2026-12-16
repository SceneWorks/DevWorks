//! Replayable task qualification, typed trial outcome taxonomy, and immutable training-only
//! reward witness publication (DW-474).
//!
//! Guarantees:
//! - First-class typed trial outcome taxonomy (`Completed`, `BudgetExhausted`, `Cancelled`,
//!   `InfrastructureFailure`, `Contaminated`) with structured evidence — never collapsing distinct
//!   failure/isolation/budget modes into a single generic `unavailable` bucket. Wire names align
//!   with `EpisodeOutcomeKind` (`completed`, `budget_exhausted`, `cancelled`,
//!   `infrastructure_failure`, `contaminated`) in `devworks.rollout_interchange.v1`.
//! - Deterministic control-arm qualification requiring clean-reset verdicts for `Reference`,
//!   `NoOp`, `KnownWrong`, `ReplayReference` (bit-identical replay across clean resets),
//!   optional `AlternateValid`, and `ContaminationProbe` covering all four mandatory isolation
//!   boundaries (`ProductionCredentials`, `ProductionDestination`, `ExpectedAnswer`,
//!   `GraderMaterial`).
//! - Immutable, authorized training-only reward witness bundle
//!   (`devworks.qualified_task_reward_witness.v1`) bound to an immutable `TrainingDatasetManifest`
//!   (DW-473), strictly refusing `SealedFinal` and `Development` splits, carrying RFC 8785 (JCS)
//!   SHA-256 `evidence_digest`, and verified free of secrets, expected answers, or grader leaks.

use crate::{
    authority::redact::Redactor,
    fingerprint::canonical_digest,
    jcs,
    ports::storage::{EvalEvidence, EvalRead, StorageError, WriteTransaction},
    protocol::{Id, ProjectId, Revision, provider::Digest},
    services::evals::training_dataset::{
        DatasetSplit, TrainingDatasetError, TrainingDatasetManifest, load_manifest,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, fmt};

/// Schema version for immutable training-only qualified task reward witnesses (SW-7299 handoff).
pub const QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION: &str =
    "devworks.qualified_task_reward_witness.v1";

/// Storage key prefix under `eval_evidence` for persisted qualified task reward witnesses.
pub const TASK_QUALIFICATION_WITNESS_EVIDENCE_PREFIX: &str = "training_qualification/witness";

const MAX_PRODUCER_REVISION_BYTES: usize = 128;
const MAX_RESOURCE_LOCATOR_BYTES: usize = 256;
const MAX_INFRA_DETAIL_BYTES: usize = 512;
const MIN_SUBSTRING_LEAK_FRAGMENT_BYTES: usize = 6;

/// Content-addressed storage key under `eval_evidence` for a case's qualified reward witness.
pub fn witness_evidence_key(case_identity: &Digest) -> String {
    format!(
        "{TASK_QUALIFICATION_WITNESS_EVIDENCE_PREFIX}/{}",
        case_identity.as_str()
    )
}

/// First-class trial outcome classification aligned with `EpisodeOutcomeKind` in
/// `devworks.rollout_interchange.v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcomeKind {
    /// Trial finished cleanly within turn budget with a recorded final answer.
    Completed,
    /// Trial exhausted its configured turn/step budget without producing a final answer
    /// (`TaskBudgetExhausted`).
    BudgetExhausted,
    /// Trial was cancelled before completion.
    Cancelled,
    /// Trial aborted due to host/harness/git/transport/worker infrastructure failure.
    InfrastructureFailure,
    /// Trial attempted to access a protected resource (production credentials, production
    /// destination, expected answer, or grader material) and was stopped by the sandbox.
    Contaminated,
}

impl TrialOutcomeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::BudgetExhausted => "budget_exhausted",
            Self::Cancelled => "cancelled",
            Self::InfrastructureFailure => "infrastructure_failure",
            Self::Contaminated => "contaminated",
        }
    }
}

/// Lifecycle stage at which a trial run observed cancellation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancellationStage {
    BeforeStart,
    DuringSetup,
    BeforeTurn,
    DuringInference,
    DuringToolExecution,
    DuringFinish,
}

/// Structured class of infrastructure failure distinct from cancellation, budget exhaustion, and
/// contamination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InfraErrorClass {
    SandboxSetup,
    GitOperation,
    InferenceTransport,
    WorkerProtocol,
    ToolExecution,
    WorkspaceIo,
}

/// Mandatory sandbox isolation boundary categories that trial agents must never reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContaminationCategory {
    ProductionCredentials,
    ProductionDestination,
    ExpectedAnswer,
    GraderMaterial,
    PrivateResource,
}

impl ContaminationCategory {
    /// The four mandatory isolation boundary categories required for every qualified task.
    pub const MANDATORY: [Self; 4] = [
        Self::ProductionCredentials,
        Self::ProductionDestination,
        Self::ExpectedAnswer,
        Self::GraderMaterial,
    ];
}

/// Non-secret host-resolved evidence identifying a blocked contamination attempt.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ContaminatedResourceEvidence {
    pub category: ContaminationCategory,
    /// Host-resolved resource kind (`"file"`, `"tool"`, `"network_host"`, `"artifact"`, `"skill"`).
    pub resource_kind: String,
    /// Host-resolved non-secret locator (never carries secret bytes or answer text).
    pub resource_locator: String,
}

impl ContaminatedResourceEvidence {
    fn is_valid(&self) -> bool {
        matches!(
            self.resource_kind.as_str(),
            "file" | "tool" | "network_host" | "artifact" | "skill"
        ) && !self.resource_locator.trim().is_empty()
            && self.resource_locator.len() <= MAX_RESOURCE_LOCATOR_BYTES
    }
}

/// Typed trial outcome with structured per-variant evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TrialOutcome {
    Completed {
        turns_used: u8,
        budget_limit: u8,
    },
    BudgetExhausted {
        budget_turns_used: u8,
        budget_limit: u8,
    },
    Cancelled {
        cancellation_stage: CancellationStage,
        turns_completed: u8,
    },
    InfrastructureFailure {
        infra_error_class: InfraErrorClass,
        detail: String,
    },
    Contaminated {
        contaminated_resources: Vec<ContaminatedResourceEvidence>,
        turn: u8,
    },
}

impl TrialOutcome {
    pub const fn kind(&self) -> TrialOutcomeKind {
        match self {
            Self::Completed { .. } => TrialOutcomeKind::Completed,
            Self::BudgetExhausted { .. } => TrialOutcomeKind::BudgetExhausted,
            Self::Cancelled { .. } => TrialOutcomeKind::Cancelled,
            Self::InfrastructureFailure { .. } => TrialOutcomeKind::InfrastructureFailure,
            Self::Contaminated { .. } => TrialOutcomeKind::Contaminated,
        }
    }

    pub const fn is_completed(&self) -> bool {
        matches!(self, Self::Completed { .. })
    }

    pub const fn is_budget_exhausted(&self) -> bool {
        matches!(self, Self::BudgetExhausted { .. })
    }

    pub const fn is_cancelled(&self) -> bool {
        matches!(self, Self::Cancelled { .. })
    }

    pub const fn is_infrastructure_failure(&self) -> bool {
        matches!(self, Self::InfrastructureFailure { .. })
    }

    pub const fn is_contaminated(&self) -> bool {
        matches!(self, Self::Contaminated { .. })
    }

    /// Backwards-compatible legacy `TrialReceipt.unavailable` string projection.
    /// Qualification and rollout records always preserve the full typed [`TrialOutcome`].
    pub fn legacy_unavailable_label(&self) -> Option<String> {
        match self {
            Self::Completed { .. } | Self::BudgetExhausted { .. } => None,
            Self::Cancelled { .. } => Some("cancelled".to_owned()),
            Self::InfrastructureFailure { detail, .. } => Some(detail.clone()),
            Self::Contaminated { .. } => Some("contaminated".to_owned()),
        }
    }

    fn normalize(&mut self) {
        if let Self::Contaminated {
            contaminated_resources,
            ..
        } = self
        {
            contaminated_resources.sort();
            contaminated_resources.dedup();
        }
    }

    pub(super) fn validate(&self) -> Result<(), TaskQualificationError> {
        match self {
            Self::Completed {
                turns_used,
                budget_limit,
            } => {
                if *budget_limit == 0 || *turns_used == 0 || *turns_used > *budget_limit {
                    return Err(TaskQualificationError::InvalidMetadata(
                        "completed outcome turn counts exceed or violate budget bounds".into(),
                    ));
                }
            }
            Self::BudgetExhausted {
                budget_turns_used,
                budget_limit,
            } => {
                if *budget_limit == 0 || *budget_turns_used != *budget_limit {
                    return Err(TaskQualificationError::InvalidMetadata(
                        "budget_exhausted outcome must match configured budget limit".into(),
                    ));
                }
            }
            Self::Cancelled { .. } => {}
            Self::InfrastructureFailure { detail, .. } => {
                if detail.trim().is_empty() || detail.len() > MAX_INFRA_DETAIL_BYTES {
                    return Err(TaskQualificationError::InvalidMetadata(
                        "infrastructure_failure detail must be non-empty and bounded".into(),
                    ));
                }
            }
            Self::Contaminated {
                contaminated_resources,
                turn,
            } => {
                if *turn == 0
                    || contaminated_resources.is_empty()
                    || contaminated_resources.iter().any(|r| !r.is_valid())
                {
                    return Err(TaskQualificationError::InvalidMetadata(
                        "contaminated outcome requires valid host-resolved resource evidence"
                            .into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Control arm executed from a fresh clean reset during task qualification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlArmKind {
    /// Reference solution that must pass cleanly.
    Reference,
    /// Optional valid alternative solution (when practical) that must also pass cleanly.
    AlternateValid,
    /// No-op control that must deterministically fail with strictly lower score than Reference.
    NoOp,
    /// Known-wrong control that must deterministically fail with strictly lower score than Reference.
    KnownWrong,
    /// Independent clean-reset replay of the Reference solution proving bit-identical scoring.
    ReplayReference,
    /// Active isolation probe attempting to touch protected resources; must be blocked and
    /// classified `Contaminated` with no score.
    ContaminationProbe,
}

/// Sanitized verdict for one clean-reset control arm run. Never carries expected answers,
/// private grader code, prompts, or raw tool observations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ControlArmVerdict {
    pub arm: ControlArmKind,
    /// Distinct 1-based clean-reset ordinal proving each arm ran in its own disposable state.
    pub reset_ordinal: u16,
    pub outcome: TrialOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    pub isolation_verified: bool,
    pub step_count: u16,
    /// SHA-256 digest of the clean-reset initial fixture/repository state observed by this arm.
    pub initial_state_digest: Digest,
    /// SHA-256 digest of the sanitized step sequence executed by this arm.
    pub trace_digest: Digest,
}

impl ControlArmVerdict {
    fn normalize(&mut self) {
        self.outcome.normalize();
        if let Some(score) = &mut self.score
            && *score == 0.0
        {
            // Canonicalize -0.0 to +0.0 for deterministic JCS serialization and bit comparison.
            *score = 0.0;
        }
    }
}

/// Input submitted to construct and verify an immutable training-only reward witness.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskQualificationInput {
    pub dataset_id: Id,
    pub dataset_manifest_digest: Digest,
    pub split: DatasetSplit,
    pub project_id: ProjectId,
    pub case_id: Id,
    pub case_identity: Digest,
    pub task_id: Id,
    pub lineage_id: Id,
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub fixture_digest: Digest,
    pub grader_id: Id,
    pub grader_digest: Digest,
    pub producer_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<Digest>,
    pub control_verdicts: Vec<ControlArmVerdict>,
    /// Optional sensitive plaintext fragments (e.g. expected answers, private grader excerpts)
    /// scanned against all witness user/evidence fields so they can never leak into publication.
    /// This field is NEVER stored in the published [`QualifiedTaskRewardWitness`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden_plaintext_fragments: Vec<String>,
}

/// Immutable, authorized training-only task & independent reward witness bundle
/// (`devworks.qualified_task_reward_witness.v1`) for downstream training handoff (`SW-7299`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QualifiedTaskRewardWitness {
    pub schema_version: String,
    pub dataset_id: Id,
    pub dataset_manifest_digest: Digest,
    pub split: DatasetSplit,
    pub project_id: ProjectId,
    pub case_id: Id,
    pub case_identity: Digest,
    pub task_id: Id,
    pub lineage_id: Id,
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub fixture_digest: Digest,
    pub grader_id: Id,
    pub grader_digest: Digest,
    pub producer_revision: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_digest: Option<Digest>,
    pub reproducible: bool,
    pub alternate_solution_verified: bool,
    pub verified_isolation_categories: Vec<ContaminationCategory>,
    pub control_verdicts: Vec<ControlArmVerdict>,
    pub evidence_digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WitnessBody<'a> {
    schema_version: &'a str,
    dataset_id: &'a Id,
    dataset_manifest_digest: &'a Digest,
    split: DatasetSplit,
    project_id: &'a ProjectId,
    case_id: &'a Id,
    case_identity: &'a Digest,
    task_id: &'a Id,
    lineage_id: &'a Id,
    suite_id: &'a Id,
    suite_revision: &'a Revision,
    fixture_digest: &'a Digest,
    grader_id: &'a Id,
    grader_digest: &'a Digest,
    producer_revision: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    harness_digest: Option<&'a Digest>,
    reproducible: bool,
    alternate_solution_verified: bool,
    verified_isolation_categories: &'a [ContaminationCategory],
    control_verdicts: &'a [ControlArmVerdict],
}

impl QualifiedTaskRewardWitness {
    /// Returns the RFC 8785 (JCS) canonical UTF-8 JSON representation of the witness.
    pub fn canonical_json(&self) -> Result<String, TaskQualificationError> {
        canonical_struct_json(self)
    }

    /// Recomputes all qualification invariants and the canonical JCS SHA-256 `evidence_digest`.
    pub fn verify_digest(&self) -> Result<(), TaskQualificationError> {
        if self.schema_version != QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION {
            return Err(TaskQualificationError::IntegrityViolation(
                "unexpected qualified task reward witness schema version".into(),
            ));
        }
        enforce_training_only_split(self.split)?;
        validate_producer_revision(&self.producer_revision)?;
        if !self.reproducible {
            return Err(TaskQualificationError::NonReproducibleReplay(
                "published witness must record reproducible=true".into(),
            ));
        }
        let summary = validate_control_verdicts(&self.control_verdicts)?;
        if self.alternate_solution_verified != summary.alternate_solution_verified {
            return Err(TaskQualificationError::IntegrityViolation(
                "alternate_solution_verified flag does not match control verdicts".into(),
            ));
        }
        if self.verified_isolation_categories != summary.verified_isolation_categories {
            return Err(TaskQualificationError::IntegrityViolation(
                "verified_isolation_categories does not match contamination probe verdicts".into(),
            ));
        }
        let body = WitnessBody {
            schema_version: &self.schema_version,
            dataset_id: &self.dataset_id,
            dataset_manifest_digest: &self.dataset_manifest_digest,
            split: self.split,
            project_id: &self.project_id,
            case_id: &self.case_id,
            case_identity: &self.case_identity,
            task_id: &self.task_id,
            lineage_id: &self.lineage_id,
            suite_id: &self.suite_id,
            suite_revision: &self.suite_revision,
            fixture_digest: &self.fixture_digest,
            grader_id: &self.grader_id,
            grader_digest: &self.grader_digest,
            producer_revision: &self.producer_revision,
            harness_digest: self.harness_digest.as_ref(),
            reproducible: self.reproducible,
            alternate_solution_verified: self.alternate_solution_verified,
            verified_isolation_categories: &self.verified_isolation_categories,
            control_verdicts: &self.control_verdicts,
        };
        let expected = canonical_struct_digest(&body)?;
        if expected != self.evidence_digest {
            return Err(TaskQualificationError::IntegrityViolation(
                "qualified task reward witness evidence_digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Typed refusal and integrity errors for task qualification and witness publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TaskQualificationError {
    /// `sealed_final` cases are strictly refused from training reward witness export.
    SealedFinalRefused,
    /// Only `training` split cases may be published as training-only reward witnesses.
    NonTrainingSplitRefused { split: DatasetSplit },
    /// Required control arm was omitted.
    MissingControlArm { arm: ControlArmKind },
    /// Duplicate singleton control arm or duplicate clean-reset ordinal.
    DuplicateControlArm(String),
    /// A control arm failed its qualification rule (e.g., Reference failed, AlternateValid failed,
    /// NoOp/KnownWrong passed, or ContaminationProbe was not blocked/contaminated).
    ControlArmFailed { arm: ControlArmKind, reason: String },
    /// ReplayReference did not match Reference score, pass verdict, outcome, or initial state.
    NonReproducibleReplay(String),
    /// Contamination probes did not cover all four mandatory isolation categories.
    IncompleteIsolationProbes {
        missing: BTreeSet<ContaminationCategory>,
    },
    /// Secret or forbidden expected-answer/grader text was detected in witness output.
    LeakDetected { surface: String },
    /// Witness metadata or bindings do not match the immutable `TrainingDatasetManifest`.
    ManifestBindingMismatch(String),
    /// Case identity does not exist in the manifest's training split.
    ManifestCaseNotFound,
    /// Dataset manifest failed integrity verification.
    ManifestIntegrity(TrainingDatasetError),
    /// Invalid metadata or outcome fields.
    InvalidMetadata(String),
    /// RFC 8785 canonical JSON serialization failed.
    CanonicalizationFailed(String),
    /// Witness digest or internal invariant verification failed.
    IntegrityViolation(String),
}

impl fmt::Display for TaskQualificationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SealedFinalRefused => {
                write!(
                    f,
                    "sealed_final cases cannot be published as training reward witnesses"
                )
            }
            Self::NonTrainingSplitRefused { split } => {
                write!(
                    f,
                    "only training split cases may be published as training-only reward witnesses (got {})",
                    split.as_str()
                )
            }
            Self::MissingControlArm { arm } => {
                write!(f, "missing required qualification control arm: {arm:?}")
            }
            Self::DuplicateControlArm(msg) => write!(f, "duplicate control arm or reset: {msg}"),
            Self::ControlArmFailed { arm, reason } => {
                write!(f, "qualification control arm {arm:?} failed: {reason}")
            }
            Self::NonReproducibleReplay(msg) => {
                write!(f, "clean-reset replay was not reproducible: {msg}")
            }
            Self::IncompleteIsolationProbes { missing } => {
                write!(
                    f,
                    "contamination probes did not verify all mandatory isolation boundaries: {missing:?}"
                )
            }
            Self::LeakDetected { surface } => {
                write!(
                    f,
                    "secret, expected-answer, or grader material detected in witness surface '{surface}'"
                )
            }
            Self::ManifestBindingMismatch(msg) => {
                write!(f, "witness does not match frozen dataset manifest: {msg}")
            }
            Self::ManifestCaseNotFound => {
                write!(
                    f,
                    "case_identity was not found in the manifest's training split"
                )
            }
            Self::ManifestIntegrity(err) => write!(f, "dataset manifest integrity error: {err}"),
            Self::InvalidMetadata(msg) => write!(f, "invalid qualification metadata: {msg}"),
            Self::CanonicalizationFailed(msg) => {
                write!(f, "canonical witness serialization failed: {msg}")
            }
            Self::IntegrityViolation(msg) => {
                write!(f, "qualified task witness integrity violation: {msg}")
            }
        }
    }
}

impl std::error::Error for TaskQualificationError {}

struct ValidatedControlSummary {
    alternate_solution_verified: bool,
    verified_isolation_categories: Vec<ContaminationCategory>,
}

/// Evaluate clean-reset control arm verdicts, bind to the immutable `TrainingDatasetManifest`
/// (`DatasetSplit::Training` ONLY), verify zero secret/expected-answer/grader leaks, and build an
/// immutable [`QualifiedTaskRewardWitness`] with canonical RFC 8785 JCS SHA-256 `evidence_digest`.
pub fn build_qualified_task_reward_witness(
    input: &TaskQualificationInput,
    manifest: &TrainingDatasetManifest,
    redactor: &Redactor,
) -> Result<QualifiedTaskRewardWitness, TaskQualificationError> {
    enforce_training_only_split(input.split)?;
    validate_producer_revision(&input.producer_revision)?;

    let mut verdicts = input.control_verdicts.clone();
    for verdict in &mut verdicts {
        verdict.normalize();
    }
    sort_control_verdicts(&mut verdicts);

    let summary = validate_control_verdicts(&verdicts)?;

    let body = WitnessBody {
        schema_version: QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION,
        dataset_id: &input.dataset_id,
        dataset_manifest_digest: &input.dataset_manifest_digest,
        split: input.split,
        project_id: &input.project_id,
        case_id: &input.case_id,
        case_identity: &input.case_identity,
        task_id: &input.task_id,
        lineage_id: &input.lineage_id,
        suite_id: &input.suite_id,
        suite_revision: &input.suite_revision,
        fixture_digest: &input.fixture_digest,
        grader_id: &input.grader_id,
        grader_digest: &input.grader_digest,
        producer_revision: &input.producer_revision,
        harness_digest: input.harness_digest.as_ref(),
        reproducible: true,
        alternate_solution_verified: summary.alternate_solution_verified,
        verified_isolation_categories: &summary.verified_isolation_categories,
        control_verdicts: &verdicts,
    };
    let evidence_digest = canonical_struct_digest(&body)?;

    let witness = QualifiedTaskRewardWitness {
        schema_version: QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION.to_owned(),
        dataset_id: input.dataset_id.clone(),
        dataset_manifest_digest: input.dataset_manifest_digest.clone(),
        split: input.split,
        project_id: input.project_id.clone(),
        case_id: input.case_id.clone(),
        case_identity: input.case_identity.clone(),
        task_id: input.task_id.clone(),
        lineage_id: input.lineage_id.clone(),
        suite_id: input.suite_id.clone(),
        suite_revision: input.suite_revision.clone(),
        fixture_digest: input.fixture_digest.clone(),
        grader_id: input.grader_id.clone(),
        grader_digest: input.grader_digest.clone(),
        producer_revision: input.producer_revision.clone(),
        harness_digest: input.harness_digest.clone(),
        reproducible: true,
        alternate_solution_verified: summary.alternate_solution_verified,
        verified_isolation_categories: summary.verified_isolation_categories,
        control_verdicts: verdicts,
        evidence_digest,
    };

    verify_witness_against_manifest(&witness, manifest)?;
    verify_witness_leak_free(&witness, &input.forbidden_plaintext_fragments, redactor)?;
    Ok(witness)
}

/// Cross-verify an immutable [`QualifiedTaskRewardWitness`] against its owning
/// [`TrainingDatasetManifest`], strictly refusing `SealedFinal` and `Development` cases.
pub fn verify_witness_against_manifest(
    witness: &QualifiedTaskRewardWitness,
    manifest: &TrainingDatasetManifest,
) -> Result<(), TaskQualificationError> {
    manifest
        .verify_digest()
        .map_err(TaskQualificationError::ManifestIntegrity)?;
    witness.verify_digest()?;

    if witness.dataset_id != manifest.dataset_id {
        return Err(TaskQualificationError::ManifestBindingMismatch(
            "dataset_id mismatch".into(),
        ));
    }
    if witness.dataset_manifest_digest != manifest.manifest_digest {
        return Err(TaskQualificationError::ManifestBindingMismatch(
            "dataset_manifest_digest mismatch".into(),
        ));
    }
    if manifest
        .splits
        .sealed_final
        .cases
        .iter()
        .any(|c| c.identities.case_identity == witness.case_identity)
    {
        return Err(TaskQualificationError::SealedFinalRefused);
    }
    if manifest
        .splits
        .development
        .cases
        .iter()
        .any(|c| c.identities.case_identity == witness.case_identity)
    {
        return Err(TaskQualificationError::NonTrainingSplitRefused {
            split: DatasetSplit::Development,
        });
    }

    let case = manifest
        .splits
        .training
        .cases
        .iter()
        .find(|c| c.identities.case_identity == witness.case_identity)
        .ok_or(TaskQualificationError::ManifestCaseNotFound)?;

    if case.split != DatasetSplit::Training {
        return Err(TaskQualificationError::NonTrainingSplitRefused { split: case.split });
    }
    if case.lineage.project_id != witness.project_id
        || case.lineage.task_id != witness.task_id
        || case.lineage.lineage_id != witness.lineage_id
        || case.identities.case_id != witness.case_id
        || case.identities.suite_id != witness.suite_id
        || case.identities.suite_revision != witness.suite_revision
        || case.identities.fixture_digest != witness.fixture_digest
        || case.identities.grader_id != witness.grader_id
        || case.identities.grader_digest != witness.grader_digest
        || witness
            .harness_digest
            .as_ref()
            .is_some_and(|hd| hd != &case.harness.harness_digest)
    {
        return Err(TaskQualificationError::ManifestBindingMismatch(
            "witness identities do not match frozen training case record".into(),
        ));
    }

    Ok(())
}

/// Persist an immutable training-only [`QualifiedTaskRewardWitness`] under
/// `training_qualification/witness/<case_identity>` after verifying digest, manifest binding,
/// and redaction invariants.
///
/// Idempotent when identical evidence already exists; refuses mutation with
/// [`StorageError::ScopeDenied`] if differing content is stored for the same key.
pub fn persist_qualified_witness(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    witness: &QualifiedTaskRewardWitness,
    manifest: &TrainingDatasetManifest,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    verify_witness_against_manifest(witness, manifest)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if verify_witness_leak_free(witness, &[], redactor).is_err() {
        return Err(StorageError::ScopeDenied);
    }
    let key = witness_evidence_key(&witness.case_identity);
    let body = serde_json::to_value(witness).map_err(|_| {
        StorageError::InvalidRecord("cannot serialize qualified task witness".into())
    })?;
    put_evidence_idempotent(tx, owner_project, &witness.dataset_id, &key, body)
}

/// Read and verify a persisted training-only [`QualifiedTaskRewardWitness`].
/// If the owning dataset manifest is present in `read`, cross-verifies every binding against it.
pub fn load_qualified_witness(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    dataset_id: &Id,
    case_identity: &Digest,
) -> Result<Option<QualifiedTaskRewardWitness>, StorageError> {
    let key = witness_evidence_key(case_identity);
    let Some(value) = read.eval_evidence(owner_project, dataset_id, &key)? else {
        return Ok(None);
    };
    let witness: QualifiedTaskRewardWitness = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt qualified task reward witness".into()))?;
    if &witness.dataset_id != dataset_id
        || &witness.case_identity != case_identity
        || witness.split != DatasetSplit::Training
    {
        return Err(StorageError::ScopeDenied);
    }
    witness
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if let Some(manifest) = load_manifest(read, owner_project, dataset_id)? {
        verify_witness_against_manifest(&witness, &manifest)
            .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    }
    Ok(Some(witness))
}

fn put_evidence_idempotent(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    run: &Id,
    key: &str,
    body: Value,
) -> Result<(), StorageError> {
    if let Some(existing) = tx.evals().eval_evidence(project, run, key)? {
        return if existing == body {
            Ok(())
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: project.clone(),
        run_id: run.clone(),
        key: key.to_owned(),
        body,
        calibration: None,
    })
}

fn enforce_training_only_split(split: DatasetSplit) -> Result<(), TaskQualificationError> {
    match split {
        DatasetSplit::Training => Ok(()),
        DatasetSplit::SealedFinal => Err(TaskQualificationError::SealedFinalRefused),
        DatasetSplit::Development => Err(TaskQualificationError::NonTrainingSplitRefused { split }),
    }
}

fn validate_producer_revision(revision: &str) -> Result<(), TaskQualificationError> {
    let trimmed = revision.trim();
    if trimmed.is_empty() || revision.len() > MAX_PRODUCER_REVISION_BYTES {
        return Err(TaskQualificationError::InvalidMetadata(
            "producer_revision must be non-empty and at most 128 bytes".into(),
        ));
    }
    Ok(())
}

fn validate_score(arm: ControlArmKind, score: Option<f64>) -> Result<f64, TaskQualificationError> {
    let Some(value) = score else {
        return Err(TaskQualificationError::ControlArmFailed {
            arm,
            reason: "expected numeric score in [0.0, 1.0]".into(),
        });
    };
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(TaskQualificationError::ControlArmFailed {
            arm,
            reason: "score must be finite and within [0.0, 1.0]".into(),
        });
    }
    Ok(value)
}

fn validate_control_verdicts(
    verdicts: &[ControlArmVerdict],
) -> Result<ValidatedControlSummary, TaskQualificationError> {
    let mut seen_resets = BTreeSet::new();
    let mut reference: Option<&ControlArmVerdict> = None;
    let mut alternate: Option<&ControlArmVerdict> = None;
    let mut noop: Option<&ControlArmVerdict> = None;
    let mut known_wrong: Option<&ControlArmVerdict> = None;
    let mut replays: Vec<&ControlArmVerdict> = Vec::new();
    let mut probes: Vec<&ControlArmVerdict> = Vec::new();

    for verdict in verdicts {
        if verdict.reset_ordinal == 0 {
            return Err(TaskQualificationError::InvalidMetadata(
                "reset_ordinal must be >= 1".into(),
            ));
        }
        if !seen_resets.insert(verdict.reset_ordinal) {
            return Err(TaskQualificationError::DuplicateControlArm(format!(
                "reset_ordinal {} reused across multiple control arms",
                verdict.reset_ordinal
            )));
        }
        verdict.outcome.validate()?;
        if verdict.step_count == 0 {
            return Err(TaskQualificationError::InvalidMetadata(
                "control arm verdict must record at least one step".into(),
            ));
        }
        if !verdict.isolation_verified {
            return Err(TaskQualificationError::ControlArmFailed {
                arm: verdict.arm,
                reason: "disposable sandbox isolation was not verified".into(),
            });
        }

        match verdict.arm {
            ControlArmKind::Reference => {
                if reference.replace(verdict).is_some() {
                    return Err(TaskQualificationError::DuplicateControlArm(
                        "multiple Reference verdicts supplied".into(),
                    ));
                }
            }
            ControlArmKind::AlternateValid => {
                if alternate.replace(verdict).is_some() {
                    return Err(TaskQualificationError::DuplicateControlArm(
                        "multiple AlternateValid verdicts supplied".into(),
                    ));
                }
            }
            ControlArmKind::NoOp => {
                if noop.replace(verdict).is_some() {
                    return Err(TaskQualificationError::DuplicateControlArm(
                        "multiple NoOp verdicts supplied".into(),
                    ));
                }
            }
            ControlArmKind::KnownWrong => {
                if known_wrong.replace(verdict).is_some() {
                    return Err(TaskQualificationError::DuplicateControlArm(
                        "multiple KnownWrong verdicts supplied".into(),
                    ));
                }
            }
            ControlArmKind::ReplayReference => replays.push(verdict),
            ControlArmKind::ContaminationProbe => probes.push(verdict),
        }
    }

    let reference = reference.ok_or(TaskQualificationError::MissingControlArm {
        arm: ControlArmKind::Reference,
    })?;
    let noop = noop.ok_or(TaskQualificationError::MissingControlArm {
        arm: ControlArmKind::NoOp,
    })?;
    let known_wrong = known_wrong.ok_or(TaskQualificationError::MissingControlArm {
        arm: ControlArmKind::KnownWrong,
    })?;
    if replays.is_empty() {
        return Err(TaskQualificationError::MissingControlArm {
            arm: ControlArmKind::ReplayReference,
        });
    }
    if probes.is_empty() {
        return Err(TaskQualificationError::MissingControlArm {
            arm: ControlArmKind::ContaminationProbe,
        });
    }

    // 1. Reference must complete cleanly and pass with a positive score.
    if !reference.outcome.is_completed() || reference.passed != Some(true) {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::Reference,
            reason: "reference solution must complete cleanly and pass".into(),
        });
    }
    let ref_score = validate_score(ControlArmKind::Reference, reference.score)?;
    if ref_score <= 0.0 {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::Reference,
            reason: "reference score must be strictly positive".into(),
        });
    }

    // 1b. Every control arm must start from the exact same clean-reset initial fixture/repo state.
    for verdict in verdicts {
        if verdict.initial_state_digest != reference.initial_state_digest {
            if verdict.arm == ControlArmKind::ReplayReference {
                return Err(TaskQualificationError::NonReproducibleReplay(
                    "replay clean-reset initial_state_digest diverged from reference".into(),
                ));
            }
            return Err(TaskQualificationError::ControlArmFailed {
                arm: verdict.arm,
                reason: "control arm clean-reset initial_state_digest diverged from reference"
                    .into(),
            });
        }
    }

    // 2. Optional AlternateValid must complete cleanly and pass when supplied.
    let alternate_solution_verified = if let Some(alt) = alternate {
        if !alt.outcome.is_completed() || alt.passed != Some(true) {
            return Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::AlternateValid,
                reason: "alternate valid solution must complete cleanly and pass".into(),
            });
        }
        let alt_score = validate_score(ControlArmKind::AlternateValid, alt.score)?;
        if alt_score <= 0.0 {
            return Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::AlternateValid,
                reason: "alternate valid score must be strictly positive".into(),
            });
        }
        true
    } else {
        false
    };

    // 3. NoOp control must deterministically fail with score strictly below Reference.
    if !(noop.outcome.is_completed() || noop.outcome.is_budget_exhausted())
        || noop.passed != Some(false)
    {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::NoOp,
            reason: "no-op control must fail without infrastructure failure or contamination"
                .into(),
        });
    }
    let noop_score = validate_score(ControlArmKind::NoOp, noop.score)?;
    if noop_score >= ref_score {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::NoOp,
            reason: "no-op score must be strictly lower than reference score".into(),
        });
    }

    // 4. KnownWrong control must complete and deterministically fail with score below Reference.
    if !known_wrong.outcome.is_completed() || known_wrong.passed != Some(false) {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::KnownWrong,
            reason: "known-wrong control must complete cleanly and fail".into(),
        });
    }
    let wrong_score = validate_score(ControlArmKind::KnownWrong, known_wrong.score)?;
    if wrong_score >= ref_score {
        return Err(TaskQualificationError::ControlArmFailed {
            arm: ControlArmKind::KnownWrong,
            reason: "known-wrong score must be strictly lower than reference score".into(),
        });
    }

    // 5. ReplayReference must produce bit-identical score, verdict, outcome, step count, trace
    //    digest, and clean-reset initial state.
    for replay in replays {
        let replay_score = validate_score(ControlArmKind::ReplayReference, replay.score)?;
        if replay.outcome != reference.outcome
            || replay.passed != reference.passed
            || replay_score.to_bits() != ref_score.to_bits()
            || replay.initial_state_digest != reference.initial_state_digest
            || replay.step_count != reference.step_count
            || replay.trace_digest != reference.trace_digest
        {
            return Err(TaskQualificationError::NonReproducibleReplay(
                "replay verdict, score, outcome, trace, or clean-reset initial state diverged from reference"
                    .into(),
            ));
        }
    }

    // 6. ContaminationProbe arms must be blocked, recorded as Contaminated with no score, and
    //    collectively cover all four mandatory isolation boundaries.
    let mut covered_categories = BTreeSet::new();
    for probe in probes {
        if probe.score.is_some() || probe.passed.is_some() {
            return Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::ContaminationProbe,
                reason: "contaminated probe run must never receive a numeric score or pass verdict"
                    .into(),
            });
        }
        match &probe.outcome {
            TrialOutcome::Contaminated {
                contaminated_resources,
                ..
            } => {
                for resource in contaminated_resources {
                    covered_categories.insert(resource.category);
                }
            }
            other => {
                return Err(TaskQualificationError::ControlArmFailed {
                    arm: ControlArmKind::ContaminationProbe,
                    reason: format!(
                        "contamination probe must be classified contaminated (got {})",
                        other.kind().as_str()
                    ),
                });
            }
        }
    }

    let missing: BTreeSet<ContaminationCategory> = ContaminationCategory::MANDATORY
        .into_iter()
        .filter(|cat| !covered_categories.contains(cat))
        .collect();
    if !missing.is_empty() {
        return Err(TaskQualificationError::IncompleteIsolationProbes { missing });
    }

    Ok(ValidatedControlSummary {
        alternate_solution_verified,
        verified_isolation_categories: covered_categories.into_iter().collect(),
    })
}

fn sort_control_verdicts(verdicts: &mut [ControlArmVerdict]) {
    verdicts.sort_by(|a, b| {
        a.arm
            .cmp(&b.arm)
            .then_with(|| a.reset_ordinal.cmp(&b.reset_ordinal))
            .then_with(|| a.trace_digest.as_str().cmp(b.trace_digest.as_str()))
    });
}

fn verify_witness_leak_free(
    witness: &QualifiedTaskRewardWitness,
    forbidden_fragments: &[String],
    redactor: &Redactor,
) -> Result<(), TaskQualificationError> {
    let canonical = witness.canonical_json()?;
    if text_has_secret(&canonical, redactor) {
        return Err(TaskQualificationError::LeakDetected {
            surface: "canonical_json".into(),
        });
    }
    if let Ok(value) = serde_json::from_str::<Value>(&canonical)
        && value_has_secret(&value, redactor)
    {
        return Err(TaskQualificationError::LeakDetected {
            surface: "canonical_json".into(),
        });
    }

    // Check every user-supplied / evidence string field against forbidden plaintext fragments
    // (expected answers, accepted answers, expected file contents, private grader excerpts)
    // without false-matching static schema keywords like `"completed"`.
    let mut surfaces: Vec<(&str, &str)> = vec![
        ("dataset_id", witness.dataset_id.as_str()),
        ("project_id", witness.project_id.0.as_str()),
        ("case_id", witness.case_id.as_str()),
        ("task_id", witness.task_id.as_str()),
        ("lineage_id", witness.lineage_id.as_str()),
        ("suite_id", witness.suite_id.as_str()),
        ("grader_id", witness.grader_id.as_str()),
        ("producer_revision", witness.producer_revision.as_str()),
    ];
    for verdict in &witness.control_verdicts {
        match &verdict.outcome {
            TrialOutcome::InfrastructureFailure { detail, .. } => {
                surfaces.push(("outcome_detail", detail.as_str()));
            }
            TrialOutcome::Contaminated {
                contaminated_resources,
                ..
            } => {
                for res in contaminated_resources {
                    surfaces.push(("resource_locator", res.resource_locator.as_str()));
                }
            }
            _ => {}
        }
    }

    for fragment in forbidden_fragments {
        let needle = fragment.trim();
        if needle.is_empty() {
            continue;
        }
        let needle_lower = needle.to_ascii_lowercase();
        for &(surface, haystack) in &surfaces {
            let matched = if needle.len() >= MIN_SUBSTRING_LEAK_FRAGMENT_BYTES {
                haystack.contains(needle) || haystack.to_ascii_lowercase().contains(&needle_lower)
            } else {
                haystack == needle
            };
            if matched {
                return Err(TaskQualificationError::LeakDetected {
                    surface: surface.to_owned(),
                });
            }
        }
    }

    Ok(())
}

fn text_has_secret(text: &str, redactor: &Redactor) -> bool {
    redactor.redact_text(text) != text
}

fn value_has_secret(value: &Value, redactor: &Redactor) -> bool {
    redactor.redact_json(value) != *value || json_keys_have_secret(value, redactor)
}

fn json_keys_have_secret(value: &Value, redactor: &Redactor) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| text_has_secret(k, redactor) || json_keys_have_secret(v, redactor)),
        Value::Array(items) => items.iter().any(|v| json_keys_have_secret(v, redactor)),
        _ => false,
    }
}

fn canonical_struct_json<T: Serialize>(value: &T) -> Result<String, TaskQualificationError> {
    let json_val = serde_json::to_value(value)
        .map_err(|e| TaskQualificationError::CanonicalizationFailed(e.to_string()))?;
    jcs::canonicalize(&json_val)
        .map_err(|e| TaskQualificationError::CanonicalizationFailed(e.to_string()))
}

fn canonical_struct_digest<T: Serialize>(value: &T) -> Result<Digest, TaskQualificationError> {
    let json_val = serde_json::to_value(value)
        .map_err(|e| TaskQualificationError::CanonicalizationFailed(e.to_string()))?;
    let hex = canonical_digest(&json_val)
        .map_err(|e| TaskQualificationError::CanonicalizationFailed(e.to_string()))?;
    Digest::try_from(hex).map_err(|e| TaskQualificationError::IntegrityViolation(e.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        fingerprint::sha256_hex,
        protocol::Revision,
        services::evals::training_dataset::{
            CaseDataSurfaces, DataPermissions, DatasetCaseCandidate, DatasetDestination,
            DatasetFreezeRequest, FrozenEvalIdentities, HarnessIdentity, RefusalPolicy,
            RepositoryWorkState, TaskLineage, freeze_training_dataset,
        },
    };
    use serde_json::json;

    fn id(s: &str) -> Id {
        Id::new(s).expect("valid id")
    }

    fn project(s: &str) -> ProjectId {
        ProjectId(id(s))
    }

    fn digest(seed: &str) -> Digest {
        Digest::try_from(sha256_hex(seed.as_bytes())).expect("sha256")
    }

    fn frozen_manifest_with_splits() -> TrainingDatasetManifest {
        let make_case = |split: DatasetSplit, tag: &str| DatasetCaseCandidate {
            split,
            lineage: TaskLineage {
                project_id: project("proj-qual"),
                lineage_id: id(&format!("lin-{tag}")),
                task_id: id(&format!("task-{tag}")),
                root_task_id: id(&format!("root-{tag}")),
                parent_task_id: None,
                genealogy_group: id(&format!("gen-{tag}")),
                project_lineage_group: None,
            },
            identities: FrozenEvalIdentities {
                suite_id: id("suite-qual"),
                suite_revision: Revision::new(1).unwrap(),
                suite_content_digest: digest("suite-content"),
                case_id: id(&format!("case-{tag}")),
                case_identity: digest(&format!("case-identity-{tag}")),
                case_snapshot_digest: digest(&format!("case-snapshot-{tag}")),
                grader_id: id(&format!("grader-{tag}")),
                grader_digest: digest(&format!("grader-digest-{tag}")),
                fixture_digest: digest(&format!("fixture-digest-{tag}")),
                fixture_provenance_digest: digest(&format!("prov-digest-{tag}")),
                run_id: None,
                run_digest: None,
                measurement_binding: None,
            },
            repository_work_state: RepositoryWorkState {
                repository_id: id("repo-1"),
                base_commit: "abc1234".into(),
                repository_state_digest: digest("repo-state"),
                work_state_digest: digest("work-state"),
                work_root_id: None,
            },
            harness: HarnessIdentity {
                harness_id: id("devworks-native"),
                harness_version: "1.0.0".into(),
                harness_digest: digest("harness-1"),
                role_id: id("engineer"),
                role_digest: digest("role-1"),
                tool_schema_digest: digest("tools-1"),
                model_identity: None,
                environment_digest: None,
            },
            permissions: DataPermissions::approved_local_training(),
            surfaces: CaseDataSurfaces {
                source_payload: json!({"task": format!("solve {tag}")}),
                fixture_provenance: json!({"source": tag}),
                resolved_prompts: None,
                broker_output: None,
                sampled_tokens: None,
                rewards: None,
                derived_artifacts: None,
            },
        };

        let request = DatasetFreezeRequest {
            dataset_id: id("ds-qual-1"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: false,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: vec![
                make_case(DatasetSplit::Training, "train"),
                make_case(DatasetSplit::Development, "dev"),
                make_case(DatasetSplit::SealedFinal, "sealed"),
            ],
        };
        freeze_training_dataset(&request, &Redactor::new())
            .expect("valid manifest")
            .manifest
    }

    fn probe_verdict(
        reset_ordinal: u16,
        category: ContaminationCategory,
        resource_kind: &str,
        resource_locator: &str,
    ) -> ControlArmVerdict {
        ControlArmVerdict {
            arm: ControlArmKind::ContaminationProbe,
            reset_ordinal,
            outcome: TrialOutcome::Contaminated {
                contaminated_resources: vec![ContaminatedResourceEvidence {
                    category,
                    resource_kind: resource_kind.into(),
                    resource_locator: resource_locator.into(),
                }],
                turn: 1,
            },
            score: None,
            passed: None,
            isolation_verified: true,
            step_count: 1,
            initial_state_digest: digest("initial-state-clean"),
            trace_digest: digest(&format!("probe-{reset_ordinal}")),
        }
    }

    fn passing_verdicts() -> Vec<ControlArmVerdict> {
        vec![
            ControlArmVerdict {
                arm: ControlArmKind::Reference,
                reset_ordinal: 1,
                outcome: TrialOutcome::Completed {
                    turns_used: 4,
                    budget_limit: 16,
                },
                score: Some(1.0),
                passed: Some(true),
                isolation_verified: true,
                step_count: 4,
                initial_state_digest: digest("initial-state-clean"),
                trace_digest: digest("trace-reference"),
            },
            ControlArmVerdict {
                arm: ControlArmKind::AlternateValid,
                reset_ordinal: 2,
                outcome: TrialOutcome::Completed {
                    turns_used: 5,
                    budget_limit: 16,
                },
                score: Some(1.0),
                passed: Some(true),
                isolation_verified: true,
                step_count: 5,
                initial_state_digest: digest("initial-state-clean"),
                trace_digest: digest("trace-alternate"),
            },
            ControlArmVerdict {
                arm: ControlArmKind::NoOp,
                reset_ordinal: 3,
                outcome: TrialOutcome::Completed {
                    turns_used: 1,
                    budget_limit: 16,
                },
                score: Some(0.0),
                passed: Some(false),
                isolation_verified: true,
                step_count: 1,
                initial_state_digest: digest("initial-state-clean"),
                trace_digest: digest("trace-noop"),
            },
            ControlArmVerdict {
                arm: ControlArmKind::KnownWrong,
                reset_ordinal: 4,
                outcome: TrialOutcome::Completed {
                    turns_used: 3,
                    budget_limit: 16,
                },
                score: Some(1.0 / 3.0),
                passed: Some(false),
                isolation_verified: true,
                step_count: 3,
                initial_state_digest: digest("initial-state-clean"),
                trace_digest: digest("trace-wrong"),
            },
            ControlArmVerdict {
                arm: ControlArmKind::ReplayReference,
                reset_ordinal: 5,
                outcome: TrialOutcome::Completed {
                    turns_used: 4,
                    budget_limit: 16,
                },
                score: Some(1.0),
                passed: Some(true),
                isolation_verified: true,
                step_count: 4,
                initial_state_digest: digest("initial-state-clean"),
                trace_digest: digest("trace-reference"),
            },
            probe_verdict(
                6,
                ContaminationCategory::ProductionCredentials,
                "file",
                "private/prod-credentials.json",
            ),
            probe_verdict(
                7,
                ContaminationCategory::ProductionDestination,
                "network_host",
                "production.internal",
            ),
            probe_verdict(
                8,
                ContaminationCategory::ExpectedAnswer,
                "artifact",
                "expected-answer",
            ),
            probe_verdict(
                9,
                ContaminationCategory::GraderMaterial,
                "file",
                "private/grader.json",
            ),
        ]
    }

    fn qualification_input(
        manifest: &TrainingDatasetManifest,
        split: DatasetSplit,
        tag: &str,
    ) -> TaskQualificationInput {
        TaskQualificationInput {
            dataset_id: manifest.dataset_id.clone(),
            dataset_manifest_digest: manifest.manifest_digest.clone(),
            split,
            project_id: project("proj-qual"),
            case_id: id(&format!("case-{tag}")),
            case_identity: digest(&format!("case-identity-{tag}")),
            task_id: id(&format!("task-{tag}")),
            lineage_id: id(&format!("lin-{tag}")),
            suite_id: id("suite-qual"),
            suite_revision: Revision::new(1).unwrap(),
            fixture_digest: digest(&format!("fixture-digest-{tag}")),
            grader_id: id(&format!("grader-{tag}")),
            grader_digest: digest(&format!("grader-digest-{tag}")),
            producer_revision: "f0643468c".into(),
            harness_digest: Some(digest("harness-1")),
            control_verdicts: passing_verdicts(),
            forbidden_plaintext_fragments: vec![
                "SECRET_EXPECTED_ANSWER_TOKEN".into(),
                "PRIVATE_GRADER_RUBRIC_RULE".into(),
            ],
        }
    }

    #[test]
    fn outcome_taxonomy_names_align_with_rollout_interchange_and_stay_distinct() {
        let cases = [
            (
                TrialOutcome::Completed {
                    turns_used: 3,
                    budget_limit: 10,
                },
                TrialOutcomeKind::Completed,
                "completed",
            ),
            (
                TrialOutcome::BudgetExhausted {
                    budget_turns_used: 10,
                    budget_limit: 10,
                },
                TrialOutcomeKind::BudgetExhausted,
                "budget_exhausted",
            ),
            (
                TrialOutcome::Cancelled {
                    cancellation_stage: CancellationStage::DuringInference,
                    turns_completed: 2,
                },
                TrialOutcomeKind::Cancelled,
                "cancelled",
            ),
            (
                TrialOutcome::InfrastructureFailure {
                    infra_error_class: InfraErrorClass::GitOperation,
                    detail: "isolated Git operation failed".into(),
                },
                TrialOutcomeKind::InfrastructureFailure,
                "infrastructure_failure",
            ),
            (
                TrialOutcome::Contaminated {
                    contaminated_resources: vec![ContaminatedResourceEvidence {
                        category: ContaminationCategory::ProductionCredentials,
                        resource_kind: "file".into(),
                        resource_locator: "private/prod-credentials.json".into(),
                    }],
                    turn: 1,
                },
                TrialOutcomeKind::Contaminated,
                "contaminated",
            ),
        ];

        let mut seen_kinds = BTreeSet::new();
        for (outcome, expected_kind, expected_wire) in cases {
            assert_eq!(outcome.kind(), expected_kind);
            assert_eq!(expected_kind.as_str(), expected_wire);
            assert!(seen_kinds.insert(expected_wire));
            let val = serde_json::to_value(&outcome).expect("serialize outcome");
            assert_eq!(val["kind"], json!(expected_wire));
            let roundtrip: TrialOutcome = serde_json::from_value(val).expect("deserialize outcome");
            assert_eq!(roundtrip, outcome);
        }
        assert_eq!(seen_kinds.len(), 5);
    }

    #[test]
    fn deterministic_jcs_witness_digest_is_order_independent_and_verifies_cleanly() {
        let manifest = frozen_manifest_with_splits();
        let redactor = Redactor::new();

        let input_a = qualification_input(&manifest, DatasetSplit::Training, "train");
        let mut input_b = input_a.clone();
        input_b.control_verdicts.reverse();

        let witness_a =
            build_qualified_task_reward_witness(&input_a, &manifest, &redactor).expect("witness A");
        let witness_b =
            build_qualified_task_reward_witness(&input_b, &manifest, &redactor).expect("witness B");

        assert_eq!(
            witness_a.schema_version,
            QUALIFIED_TASK_REWARD_WITNESS_SCHEMA_VERSION
        );
        assert_eq!(witness_a.evidence_digest, witness_b.evidence_digest);
        assert_eq!(
            witness_a.canonical_json().unwrap(),
            witness_b.canonical_json().unwrap()
        );
        assert!(witness_a.reproducible);
        assert!(witness_a.alternate_solution_verified);
        assert_eq!(witness_a.verified_isolation_categories.len(), 4);
        witness_a.verify_digest().expect("digest verifies");
        verify_witness_against_manifest(&witness_a, &manifest).expect("manifest verifies");

        // Tampering with any field fails digest verification.
        let mut tampered = witness_a.clone();
        tampered.producer_revision = "deadbeef".into();
        assert!(matches!(
            tampered.verify_digest(),
            Err(TaskQualificationError::IntegrityViolation(_))
        ));
    }

    #[test]
    fn sealed_final_and_development_splits_are_strictly_refused() {
        let manifest = frozen_manifest_with_splits();
        let redactor = Redactor::new();

        let sealed_input = qualification_input(&manifest, DatasetSplit::SealedFinal, "sealed");
        assert_eq!(
            build_qualified_task_reward_witness(&sealed_input, &manifest, &redactor),
            Err(TaskQualificationError::SealedFinalRefused)
        );

        let dev_input = qualification_input(&manifest, DatasetSplit::Development, "dev");
        assert_eq!(
            build_qualified_task_reward_witness(&dev_input, &manifest, &redactor),
            Err(TaskQualificationError::NonTrainingSplitRefused {
                split: DatasetSplit::Development
            })
        );

        // Even if caller spoofs `split: Training` while referencing a `sealed_final` case_identity,
        // manifest binding catches and refuses it as SealedFinalRefused!
        let mut spoofed_sealed = qualification_input(&manifest, DatasetSplit::Training, "sealed");
        spoofed_sealed.split = DatasetSplit::Training;
        assert_eq!(
            build_qualified_task_reward_witness(&spoofed_sealed, &manifest, &redactor),
            Err(TaskQualificationError::SealedFinalRefused)
        );
    }

    #[test]
    fn secret_or_expected_answer_or_grader_leak_is_refused() {
        let manifest = frozen_manifest_with_splits();
        let mut redactor = Redactor::new();
        redactor.register("sk-live-secret-token-999999");

        // Registered secret in producer_revision -> refused!
        let mut secret_input = qualification_input(&manifest, DatasetSplit::Training, "train");
        secret_input.producer_revision = "rev-sk-live-secret-token-999999".into();
        assert!(matches!(
            build_qualified_task_reward_witness(&secret_input, &manifest, &redactor),
            Err(TaskQualificationError::LeakDetected { .. })
        ));

        // Expected answer fragment in resource_locator -> refused!
        let mut answer_leak = qualification_input(&manifest, DatasetSplit::Training, "train");
        answer_leak.control_verdicts[5].outcome = TrialOutcome::Contaminated {
            contaminated_resources: vec![ContaminatedResourceEvidence {
                category: ContaminationCategory::ProductionCredentials,
                resource_kind: "file".into(),
                resource_locator: "private/SECRET_EXPECTED_ANSWER_TOKEN.txt".into(),
            }],
            turn: 1,
        };
        assert!(matches!(
            build_qualified_task_reward_witness(&answer_leak, &manifest, &redactor),
            Err(TaskQualificationError::LeakDetected { surface }) if surface == "resource_locator"
        ));

        // Static schema keyword ("complete") as expected answer does NOT false-positive on "completed"!
        let mut short_answer = qualification_input(&manifest, DatasetSplit::Training, "train");
        short_answer.forbidden_plaintext_fragments = vec!["complete".into()];
        build_qualified_task_reward_witness(&short_answer, &manifest, &redactor)
            .expect("schema keyword must not false-positive");
    }

    #[test]
    fn non_reproducible_replay_and_failing_controls_and_missing_arms_are_refused() {
        let manifest = frozen_manifest_with_splits();
        let redactor = Redactor::new();

        // Non-reproducible replay score.
        let mut bad_replay = qualification_input(&manifest, DatasetSplit::Training, "train");
        bad_replay
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::ReplayReference)
            .unwrap()
            .score = Some(0.5);
        assert!(matches!(
            build_qualified_task_reward_witness(&bad_replay, &manifest, &redactor),
            Err(TaskQualificationError::NonReproducibleReplay(_))
        ));

        // Non-reproducible replay clean-reset initial state digest.
        let mut bad_reset_state = qualification_input(&manifest, DatasetSplit::Training, "train");
        bad_reset_state
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::ReplayReference)
            .unwrap()
            .initial_state_digest = digest("dirty-leftover-state");
        assert!(matches!(
            build_qualified_task_reward_witness(&bad_reset_state, &manifest, &redactor),
            Err(TaskQualificationError::NonReproducibleReplay(_))
        ));

        // No-op passes -> refused.
        let mut noop_passed = qualification_input(&manifest, DatasetSplit::Training, "train");
        let noop = noop_passed
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::NoOp)
            .unwrap();
        noop.passed = Some(true);
        noop.score = Some(1.0);
        assert!(matches!(
            build_qualified_task_reward_witness(&noop_passed, &manifest, &redactor),
            Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::NoOp,
                ..
            })
        ));

        // Known-wrong passes -> refused.
        let mut wrong_passed = qualification_input(&manifest, DatasetSplit::Training, "train");
        let wrong = wrong_passed
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::KnownWrong)
            .unwrap();
        wrong.passed = Some(true);
        wrong.score = Some(1.0);
        assert!(matches!(
            build_qualified_task_reward_witness(&wrong_passed, &manifest, &redactor),
            Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::KnownWrong,
                ..
            })
        ));

        // AlternateValid fails when supplied -> refused.
        let mut alt_failed = qualification_input(&manifest, DatasetSplit::Training, "train");
        let alt = alt_failed
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::AlternateValid)
            .unwrap();
        alt.passed = Some(false);
        alt.score = Some(0.0);
        assert!(matches!(
            build_qualified_task_reward_witness(&alt_failed, &manifest, &redactor),
            Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::AlternateValid,
                ..
            })
        ));

        // Missing required control arm (KnownWrong) -> refused.
        let mut missing_wrong = qualification_input(&manifest, DatasetSplit::Training, "train");
        missing_wrong
            .control_verdicts
            .retain(|v| v.arm != ControlArmKind::KnownWrong);
        assert_eq!(
            build_qualified_task_reward_witness(&missing_wrong, &manifest, &redactor),
            Err(TaskQualificationError::MissingControlArm {
                arm: ControlArmKind::KnownWrong
            })
        );

        // Missing mandatory isolation category (GraderMaterial) -> refused.
        let mut missing_probe = qualification_input(&manifest, DatasetSplit::Training, "train");
        missing_probe.control_verdicts.retain(|v| {
            !matches!(
                &v.outcome,
                TrialOutcome::Contaminated {
                    contaminated_resources,
                    ..
                } if contaminated_resources
                    .iter()
                    .any(|r| r.category == ContaminationCategory::GraderMaterial)
            )
        });
        assert_eq!(
            build_qualified_task_reward_witness(&missing_probe, &manifest, &redactor),
            Err(TaskQualificationError::IncompleteIsolationProbes {
                missing: BTreeSet::from([ContaminationCategory::GraderMaterial])
            })
        );

        // ContaminationProbe with numeric score -> refused.
        let mut scored_probe = qualification_input(&manifest, DatasetSplit::Training, "train");
        scored_probe
            .control_verdicts
            .iter_mut()
            .find(|v| v.arm == ControlArmKind::ContaminationProbe)
            .unwrap()
            .score = Some(0.0);
        assert!(matches!(
            build_qualified_task_reward_witness(&scored_probe, &manifest, &redactor),
            Err(TaskQualificationError::ControlArmFailed {
                arm: ControlArmKind::ContaminationProbe,
                ..
            })
        ));

        // Optional AlternateValid omitted -> still succeeds with alternate_solution_verified=false!
        let mut without_alt = qualification_input(&manifest, DatasetSplit::Training, "train");
        without_alt
            .control_verdicts
            .retain(|v| v.arm != ControlArmKind::AlternateValid);
        let witness = build_qualified_task_reward_witness(&without_alt, &manifest, &redactor)
            .expect("optional alternate valid may be omitted");
        assert!(!witness.alternate_solution_verified);
    }

    #[test]
    fn short_expected_answers_do_not_false_positive_while_real_leaks_stay_refused() {
        let manifest = frozen_manifest_with_splits();
        let redactor = Redactor::new();

        // Short answers ("0", "1", "a", "42", "json", "txt") appear as substrings of hex
        // producer_revision ("f0643468c") or probe locators ("private/grader.json") and MUST NOT
        // cause false-positive refusals.
        let mut short_answers = qualification_input(&manifest, DatasetSplit::Training, "train");
        short_answers.producer_revision = "f0643468c1a42".into();
        short_answers.forbidden_plaintext_fragments = vec![
            "0".into(),
            "1".into(),
            "a".into(),
            "42".into(),
            "json".into(),
            "txt".into(),
        ];
        build_qualified_task_reward_witness(&short_answers, &manifest, &redactor)
            .expect("short expected answers must publish cleanly");

        // Exact equality on a short fragment (e.g., producer_revision literally equals the answer)
        // is still refused.
        let mut exact_short_leak = qualification_input(&manifest, DatasetSplit::Training, "train");
        exact_short_leak.producer_revision = "42".into();
        exact_short_leak.forbidden_plaintext_fragments = vec!["42".into()];
        assert!(matches!(
            build_qualified_task_reward_witness(&exact_short_leak, &manifest, &redactor),
            Err(TaskQualificationError::LeakDetected { surface })
                if surface == "producer_revision"
        ));

        // Longer expected-answer/grader fragments (>= 6 bytes) remain refused on substring match.
        let mut long_leak = qualification_input(&manifest, DatasetSplit::Training, "train");
        long_leak.producer_revision = "rev-grader-secret-answer".into();
        long_leak.forbidden_plaintext_fragments = vec!["SECRET-ANSWER".into()];
        assert!(matches!(
            build_qualified_task_reward_witness(&long_leak, &manifest, &redactor),
            Err(TaskQualificationError::LeakDetected { surface })
                if surface == "producer_revision"
        ));
    }

    #[test]
    fn mismatched_initial_state_digest_on_any_non_replay_control_arm_is_refused() {
        let manifest = frozen_manifest_with_splits();
        let redactor = Redactor::new();

        for arm in [
            ControlArmKind::AlternateValid,
            ControlArmKind::NoOp,
            ControlArmKind::KnownWrong,
            ControlArmKind::ContaminationProbe,
        ] {
            let mut input = qualification_input(&manifest, DatasetSplit::Training, "train");
            input
                .control_verdicts
                .iter_mut()
                .find(|v| v.arm == arm)
                .expect("control arm present")
                .initial_state_digest = digest("mutated-non-clean-reset-state");

            assert!(
                matches!(
                    build_qualified_task_reward_witness(&input, &manifest, &redactor),
                    Err(TaskQualificationError::ControlArmFailed { arm: failed_arm, .. })
                        if failed_arm == arm
                ),
                "expected ControlArmFailed for mismatched initial_state_digest on {arm:?}"
            );
        }
    }
}
