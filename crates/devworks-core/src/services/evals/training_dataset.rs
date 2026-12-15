//! Freeze approved evaluation cases into deterministic, immutable training datasets (DW-473).
//!
//! Guarantees:
//! - Deterministic RFC 8785 (JCS) canonical JSON serialization and SHA-256 manifest digest:
//!   rebuilding from identical approved cases (regardless of input ordering) produces byte-identical
//!   output and the exact same manifest digest.
//! - Strict split isolation across `training`, `development`, and `sealed_final` for both cases
//!   and graders. Related task lineages/genealogies (including transitive parent/root links and
//!   project-lineage groups) are refused if they cross splits. `sealed_final` payloads are never
//!   exported into training or development bundles.
//! - Fine-grained collection, retention, and training permission enforcement across source data,
//!   fixture provenance, resolved prompts, broker output, sampled tokens, rewards, and derived
//!   artifacts, plus separate explicit approvals for external training destinations and public
//!   distribution (distinct from local internal training permission).
//! - Secret scanning and quarantine via [`Redactor`]: seeded secrets, credential shapes, sensitive
//!   keys, and denied project output are refused/quarantined before persistence or export, leaving
//!   only sanitized exclusion/quarantine audit records with optional SHA-256 fingerprints and zero
//!   leaked payload or secret bytes.

use crate::{
    authority::redact::Redactor,
    fingerprint::{canonical_digest, canonical_digest_or_text, sha256_hex},
    jcs,
    ports::storage::{EvalEvidence, EvalRead, StorageError, WriteTransaction},
    protocol::{ActorId, Id, ProjectId, Revision, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

/// Schema revision for frozen training dataset manifests and split exports.
pub const TRAINING_DATASET_SCHEMA_VERSION: &str = "devworks.training_dataset.v1";

/// Storage key under `eval_evidence` for the immutable dataset manifest.
pub const TRAINING_DATASET_MANIFEST_EVIDENCE_KEY: &str = "training_dataset/manifest";

/// Storage key under `eval_evidence` for the sanitized quarantine/exclusion audit record attached
/// to a frozen dataset (`refused == false`).
pub const TRAINING_DATASET_QUARANTINE_EVIDENCE_KEY: &str = "training_dataset/quarantine";

/// Storage key prefix under `eval_evidence` for standalone content-addressed refusal audit records
/// (`refused == true`), keyed by `audit_digest` so repeat refusals never collide and frozen
/// datasets can never be poisoned by later refused requests.
pub const TRAINING_DATASET_REFUSAL_EVIDENCE_PREFIX: &str = "training_dataset/refusal";

/// Storage key prefix under `eval_evidence` for exportable split bundles (`training`, `development`).
/// `sealed_final` payloads are never persisted under this prefix.
pub const TRAINING_DATASET_SPLIT_EVIDENCE_PREFIX: &str = "training_dataset/split";

/// Content-addressed storage key for a standalone refusal audit record.
pub fn refusal_evidence_key(audit_digest: &Digest) -> String {
    format!(
        "{TRAINING_DATASET_REFUSAL_EVIDENCE_PREFIX}/{}",
        audit_digest.as_str()
    )
}

const MAX_TARGET_IDENTIFIER_BYTES: usize = 256;
const MAX_COMMIT_BYTES: usize = 128;
const MAX_HARNESS_VERSION_BYTES: usize = 128;

/// Dataset split partition. `Training`, `Development`, and `SealedFinal` are strictly disjoint
/// in both cases and graders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetSplit {
    Training,
    Development,
    SealedFinal,
}

impl DatasetSplit {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Training => "training",
            Self::Development => "development",
            Self::SealedFinal => "sealed_final",
        }
    }

    pub const fn is_sealed(self) -> bool {
        matches!(self, Self::SealedFinal)
    }

    pub const fn is_exportable_for_training(self) -> bool {
        matches!(self, Self::Training | Self::Development)
    }

    /// Storage evidence key for exportable splits; returns `None` for `SealedFinal`.
    pub fn split_evidence_key(self) -> Option<String> {
        self.is_exportable_for_training()
            .then(|| format!("{TRAINING_DATASET_SPLIT_EVIDENCE_PREFIX}/{}", self.as_str()))
    }
}

/// Target destination class for a frozen dataset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DatasetDestination {
    /// Local internal model training on host-controlled infrastructure.
    LocalTraining,
    /// External training destination (requires separate explicit approval).
    ExternalTraining,
    /// Public distribution or publication (requires separate explicit approval).
    PublicDistribution,
}

impl DatasetDestination {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalTraining => "local_training",
            Self::ExternalTraining => "external_training",
            Self::PublicDistribution => "public_distribution",
        }
    }
}

/// Explicit, review-bound approval for external training or public distribution.
/// Local internal training permission never satisfies these destinations.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExplicitDestinationApproval {
    pub approval_id: Id,
    pub approver: ActorId,
    pub destination: DatasetDestination,
    /// Non-secret identifier of the approved external destination or public release target.
    pub target_identifier: String,
    /// SHA-256 digest binding this approval to the governing policy or review artifact.
    pub policy_digest: Digest,
}

impl ExplicitDestinationApproval {
    fn is_valid_for(&self, expected: DatasetDestination, redactor: &Redactor) -> bool {
        let target = self.target_identifier.trim();
        self.destination == expected
            && !target.is_empty()
            && self.target_identifier.len() <= MAX_TARGET_IDENTIFIER_BYTES
            && !text_has_secret(&self.target_identifier, redactor)
            && !text_has_secret(self.approval_id.as_str(), redactor)
            && !text_has_secret(self.approver.0.as_str(), redactor)
    }
}

/// Collection, retention, and training permission flags for a single data surface.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PurposePermissions {
    pub collection: bool,
    pub retention: bool,
    pub training: bool,
}

impl PurposePermissions {
    pub const ALL: Self = Self {
        collection: true,
        retention: true,
        training: true,
    };

    pub const NONE: Self = Self {
        collection: false,
        retention: false,
        training: false,
    };

    pub const fn is_fully_approved(self) -> bool {
        self.collection && self.retention && self.training
    }
}

/// Fine-grained purpose and destination permissions covering every eval and derived surface
/// (DW-F23 E1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DataPermissions {
    /// Whether the originating project permits inclusion in dataset freezes.
    pub project_approved: bool,
    /// Core task prompt and source fixture data.
    pub source_data: PurposePermissions,
    /// Fixture provenance metadata (origin, capture revision, source lineage).
    pub fixture_provenance: PurposePermissions,
    /// Fully resolved prompts rendered for the run.
    pub resolved_prompts: PurposePermissions,
    /// Broker output (tool/skill/MCP broker responses).
    pub broker_output: PurposePermissions,
    /// Sampled tokens, completions, and logprobs.
    pub sampled_tokens: PurposePermissions,
    /// Grader scores and reward signals.
    pub rewards: PurposePermissions,
    /// Derived artifacts (trajectories, patches, distilled traces, summaries).
    pub derived_artifacts: PurposePermissions,
    /// Explicitly permitted destinations for this case.
    pub allowed_destinations: BTreeSet<DatasetDestination>,
    /// Separate explicit approval required when exporting to `ExternalTraining`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_training_approval: Option<ExplicitDestinationApproval>,
    /// Separate explicit approval required when exporting to `PublicDistribution`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_distribution_approval: Option<ExplicitDestinationApproval>,
}

impl DataPermissions {
    /// Convenience constructor granting full collection/retention/training permissions for
    /// local internal training only (no external or public approval).
    pub fn approved_local_training() -> Self {
        Self {
            project_approved: true,
            source_data: PurposePermissions::ALL,
            fixture_provenance: PurposePermissions::ALL,
            resolved_prompts: PurposePermissions::ALL,
            broker_output: PurposePermissions::ALL,
            sampled_tokens: PurposePermissions::ALL,
            rewards: PurposePermissions::ALL,
            derived_artifacts: PurposePermissions::ALL,
            allowed_destinations: BTreeSet::from([DatasetDestination::LocalTraining]),
            external_training_approval: None,
            public_distribution_approval: None,
        }
    }
}

/// Task genealogy and lineage grouping used to prevent related tasks from crossing splits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TaskLineage {
    pub project_id: ProjectId,
    pub lineage_id: Id,
    pub task_id: Id,
    pub root_task_id: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<Id>,
    pub genealogy_group: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_lineage_group: Option<Id>,
}

/// Frozen suite, case, grader, fixture, and run identities pinned in the manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenEvalIdentities {
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub suite_content_digest: Digest,
    pub case_id: Id,
    pub case_identity: Digest,
    pub case_snapshot_digest: Digest,
    pub grader_id: Id,
    pub grader_digest: Digest,
    pub fixture_digest: Digest,
    pub fixture_provenance_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement_binding: Option<Digest>,
}

/// Frozen repository and work state identity captured with the case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RepositoryWorkState {
    pub repository_id: Id,
    pub base_commit: String,
    pub repository_state_digest: Digest,
    pub work_state_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_root_id: Option<Id>,
}

/// Frozen harness, role, and tool schema identity captured with the case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HarnessIdentity {
    pub harness_id: Id,
    pub harness_version: String,
    pub harness_digest: Digest,
    pub role_id: Id,
    pub role_digest: Digest,
    pub tool_schema_digest: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_identity: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_digest: Option<Digest>,
}

/// Source and derived data surfaces carried by a candidate evaluation case.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CaseDataSurfaces {
    /// Core frozen task prompt and public fixture material.
    pub source_payload: Value,
    /// Fixture provenance record (origin, capture revision, source metadata).
    pub fixture_provenance: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_prompts: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_tokens: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewards: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_artifacts: Option<Value>,
}

/// One candidate frozen eval case submitted to the training dataset freeze pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatasetCaseCandidate {
    pub split: DatasetSplit,
    pub lineage: TaskLineage,
    pub identities: FrozenEvalIdentities,
    pub repository_work_state: RepositoryWorkState,
    pub harness: HarnessIdentity,
    pub permissions: DataPermissions,
    pub surfaces: CaseDataSurfaces,
}

/// How the freeze pipeline handles individual candidate permission/secret violations.
///
/// Cross-split overlaps (lineage/genealogy/case/grader) and missing dataset-level external/public
/// approvals are ALWAYS refused regardless of policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalPolicy {
    /// Any candidate violation fails the entire freeze/export and returns the sanitized audit.
    FailClosed,
    /// Ineligible candidates (denied project, secret detected, unapproved source/derived/destination)
    /// are quarantined into `manifest.exclusions` without entering splits or exports; clean
    /// approved candidates proceed.
    QuarantineIneligible,
}

/// Input specification for freezing approved eval cases into a deterministic training dataset.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatasetFreezeRequest {
    pub dataset_id: Id,
    pub destination: DatasetDestination,
    /// Separate dataset-level approval required for `DatasetDestination::ExternalTraining`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_training_approval: Option<ExplicitDestinationApproval>,
    /// Separate dataset-level approval required for `DatasetDestination::PublicDistribution`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_distribution_approval: Option<ExplicitDestinationApproval>,
    /// When true, cases from the same `project_id` cannot appear in different splits.
    #[serde(default)]
    pub enforce_project_disjoint_splits: bool,
    /// Optional explicit allowlist of projects permitted in this freeze. Any candidate whose
    /// `lineage.project_id` is absent from this set is refused with `DeniedProjectAccess`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_projects: Option<BTreeSet<String>>,
    pub refusal_policy: RefusalPolicy,
    pub candidates: Vec<DatasetCaseCandidate>,
}

/// Sanitized reason a candidate or export was excluded or quarantined.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExclusionReason {
    CrossSplitLineageOverlap,
    CrossSplitCaseOverlap,
    CrossSplitGraderOverlap,
    UnapprovedSourceData,
    UnapprovedDerivedData,
    UnapprovedDestination,
    ExternalUseUnapproved,
    PublicDistributionUnapproved,
    DeniedProjectAccess,
    SecretDetected,
    InvalidCaseMetadata,
}

/// Sanitized audit entry recording why a candidate was excluded or quarantined.
/// Never carries any denied payload text or secret bytes — at most a SHA-256 digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExclusionRecord {
    pub case_id: Id,
    pub project_id: ProjectId,
    pub requested_split: DatasetSplit,
    pub reason: ExclusionReason,
    /// Static surface label (e.g. `"source_payload"`, `"resolved_prompts"`, `"destination"`).
    pub surface: String,
    /// Optional SHA-256 digest of the rejected content, computed without leaking payload bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejected_content_digest: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_id: Option<Id>,
}

/// Standalone sanitized quarantine audit record persisted even when a freeze is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct QuarantineAuditRecord {
    pub schema_version: String,
    pub dataset_id: Id,
    pub destination: DatasetDestination,
    pub refused: bool,
    pub exclusions: Vec<ExclusionRecord>,
    pub audit_digest: Digest,
}

impl QuarantineAuditRecord {
    pub fn new(
        dataset_id: Id,
        destination: DatasetDestination,
        refused: bool,
        mut exclusions: Vec<ExclusionRecord>,
    ) -> Result<Self, TrainingDatasetError> {
        sort_and_dedup_exclusions(&mut exclusions);
        let body = QuarantineAuditBody {
            schema_version: TRAINING_DATASET_SCHEMA_VERSION,
            dataset_id: &dataset_id,
            destination,
            refused,
            exclusions: &exclusions,
        };
        let audit_digest = canonical_struct_digest(&body)?;
        Ok(Self {
            schema_version: TRAINING_DATASET_SCHEMA_VERSION.to_owned(),
            dataset_id,
            destination,
            refused,
            exclusions,
            audit_digest,
        })
    }

    pub fn canonical_json(&self) -> Result<String, TrainingDatasetError> {
        canonical_struct_json(self)
    }

    pub fn verify_digest(&self) -> Result<(), TrainingDatasetError> {
        if self.schema_version != TRAINING_DATASET_SCHEMA_VERSION {
            return Err(TrainingDatasetError::IntegrityViolation(
                "unexpected training dataset schema version".into(),
            ));
        }
        let body = QuarantineAuditBody {
            schema_version: &self.schema_version,
            dataset_id: &self.dataset_id,
            destination: self.destination,
            refused: self.refused,
            exclusions: &self.exclusions,
        };
        let expected = canonical_struct_digest(&body)?;
        if expected != self.audit_digest {
            return Err(TrainingDatasetError::IntegrityViolation(
                "quarantine audit digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct QuarantineAuditBody<'a> {
    schema_version: &'a str,
    dataset_id: &'a Id,
    destination: DatasetDestination,
    refused: bool,
    exclusions: &'a [ExclusionRecord],
}

/// SHA-256 digests of every data surface frozen for a case.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SurfaceDigests {
    pub source_payload: Digest,
    pub fixture_provenance: Digest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_prompts: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker_output: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_tokens: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rewards: Option<Digest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub derived_artifacts: Option<Digest>,
}

/// Immutable per-case manifest entry (digests and provenance only; no raw payloads).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenDatasetCaseRecord {
    pub split: DatasetSplit,
    pub lineage: TaskLineage,
    pub identities: FrozenEvalIdentities,
    pub repository_work_state: RepositoryWorkState,
    pub harness: HarnessIdentity,
    pub permissions: DataPermissions,
    pub surface_digests: SurfaceDigests,
    pub record_digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FrozenCaseRecordBody<'a> {
    split: DatasetSplit,
    lineage: &'a TaskLineage,
    identities: &'a FrozenEvalIdentities,
    repository_work_state: &'a RepositoryWorkState,
    harness: &'a HarnessIdentity,
    permissions: &'a DataPermissions,
    surface_digests: &'a SurfaceDigests,
}

/// Immutable per-split grader inventory entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenGraderRecord {
    pub split: DatasetSplit,
    pub grader_id: Id,
    pub grader_digest: Digest,
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub case_ids: Vec<Id>,
}

/// Immutable inventory of one dataset split (`training`, `development`, or `sealed_final`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatasetSplitInventory {
    pub split: DatasetSplit,
    pub sealed: bool,
    pub cases: Vec<FrozenDatasetCaseRecord>,
    pub graders: Vec<FrozenGraderRecord>,
    pub lineage_groups: Vec<Id>,
    pub cases_digest: Digest,
    pub graders_digest: Digest,
    pub split_digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SplitInventoryBody<'a> {
    split: DatasetSplit,
    sealed: bool,
    cases: &'a [FrozenDatasetCaseRecord],
    graders: &'a [FrozenGraderRecord],
    lineage_groups: &'a [Id],
    cases_digest: &'a Digest,
    graders_digest: &'a Digest,
}

/// Strictly separated `training`, `development`, and `sealed_final` inventories.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DatasetSplits {
    pub training: DatasetSplitInventory,
    pub development: DatasetSplitInventory,
    pub sealed_final: DatasetSplitInventory,
}

/// Immutable, deterministic frozen training dataset manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrainingDatasetManifest {
    pub schema_version: String,
    pub dataset_id: Id,
    pub destination: DatasetDestination,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_training_approval: Option<ExplicitDestinationApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_distribution_approval: Option<ExplicitDestinationApproval>,
    pub enforce_project_disjoint_splits: bool,
    pub splits: DatasetSplits,
    pub exclusions: Vec<ExclusionRecord>,
    pub manifest_digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManifestBody<'a> {
    schema_version: &'a str,
    dataset_id: &'a Id,
    destination: DatasetDestination,
    #[serde(skip_serializing_if = "Option::is_none")]
    external_training_approval: Option<&'a ExplicitDestinationApproval>,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_distribution_approval: Option<&'a ExplicitDestinationApproval>,
    enforce_project_disjoint_splits: bool,
    splits: &'a DatasetSplits,
    exclusions: &'a [ExclusionRecord],
}

impl TrainingDatasetManifest {
    /// Returns the RFC 8785 (JCS) canonical UTF-8 JSON representation of the manifest.
    pub fn canonical_json(&self) -> Result<String, TrainingDatasetError> {
        canonical_struct_json(self)
    }

    /// Recomputes all split digests and the top-level `manifest_digest` and verifies integrity.
    pub fn verify_digest(&self) -> Result<(), TrainingDatasetError> {
        if self.schema_version != TRAINING_DATASET_SCHEMA_VERSION {
            return Err(TrainingDatasetError::IntegrityViolation(
                "unexpected training dataset schema version".into(),
            ));
        }
        if self.splits.training.split != DatasetSplit::Training
            || self.splits.training.sealed
            || self.splits.development.split != DatasetSplit::Development
            || self.splits.development.sealed
            || self.splits.sealed_final.split != DatasetSplit::SealedFinal
            || !self.splits.sealed_final.sealed
        {
            return Err(TrainingDatasetError::IntegrityViolation(
                "split seal or identity invariant violated".into(),
            ));
        }
        for inventory in [
            &self.splits.training,
            &self.splits.development,
            &self.splits.sealed_final,
        ] {
            verify_split_inventory_digest(inventory)?;
        }
        let body = ManifestBody {
            schema_version: &self.schema_version,
            dataset_id: &self.dataset_id,
            destination: self.destination,
            external_training_approval: self.external_training_approval.as_ref(),
            public_distribution_approval: self.public_distribution_approval.as_ref(),
            enforce_project_disjoint_splits: self.enforce_project_disjoint_splits,
            splits: &self.splits,
            exclusions: &self.exclusions,
        };
        let expected = canonical_struct_digest(&body)?;
        if expected != self.manifest_digest {
            return Err(TrainingDatasetError::IntegrityViolation(
                "manifest digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// One approved case with its frozen metadata and clean surfaces inside a split export.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ExportedDatasetCase {
    pub record: FrozenDatasetCaseRecord,
    pub surfaces: CaseDataSurfaces,
}

/// Exportable bundle for `training` or `development` splits. `sealed_final` is never exported.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrainingSplitExport {
    pub schema_version: String,
    pub dataset_id: Id,
    pub manifest_digest: Digest,
    pub destination: DatasetDestination,
    pub split: DatasetSplit,
    pub cases: Vec<ExportedDatasetCase>,
    pub graders: Vec<FrozenGraderRecord>,
    pub export_digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SplitExportBody<'a> {
    schema_version: &'a str,
    dataset_id: &'a Id,
    manifest_digest: &'a Digest,
    destination: DatasetDestination,
    split: DatasetSplit,
    cases: &'a [ExportedDatasetCase],
    graders: &'a [FrozenGraderRecord],
}

impl TrainingSplitExport {
    pub fn canonical_json(&self) -> Result<String, TrainingDatasetError> {
        canonical_struct_json(self)
    }

    pub fn verify_digest(&self) -> Result<(), TrainingDatasetError> {
        if self.schema_version != TRAINING_DATASET_SCHEMA_VERSION {
            return Err(TrainingDatasetError::IntegrityViolation(
                "unexpected split export schema version".into(),
            ));
        }
        if self.split.is_sealed() {
            return Err(TrainingDatasetError::SealedSplitExportRefused);
        }
        for exported in &self.cases {
            if exported.record.split != self.split {
                return Err(TrainingDatasetError::IntegrityViolation(
                    "exported case split mismatch".into(),
                ));
            }
            let expected_surfaces = compute_surface_digests(&exported.surfaces)?;
            if expected_surfaces != exported.record.surface_digests {
                return Err(TrainingDatasetError::IntegrityViolation(
                    "exported case surface digests mismatch".into(),
                ));
            }
            verify_case_record_digest(&exported.record)?;
        }
        let body = SplitExportBody {
            schema_version: &self.schema_version,
            dataset_id: &self.dataset_id,
            manifest_digest: &self.manifest_digest,
            destination: self.destination,
            split: self.split,
            cases: &self.cases,
            graders: &self.graders,
        };
        let expected = canonical_struct_digest(&body)?;
        if expected != self.export_digest {
            return Err(TrainingDatasetError::IntegrityViolation(
                "split export digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

/// Result of freezing approved eval cases: immutable manifest + exportable `training` and
/// `development` split bundles. `sealed_final` remains manifest-digest-only and is never exported.
#[derive(Clone, Debug, PartialEq)]
pub struct FrozenTrainingDataset {
    pub manifest: TrainingDatasetManifest,
    pub training_export: TrainingSplitExport,
    pub development_export: TrainingSplitExport,
    pub quarantine_audit: QuarantineAuditRecord,
}

impl FrozenTrainingDataset {
    /// Returns the export bundle for `training` or `development`; refuses `sealed_final`.
    pub fn export_split(
        &self,
        split: DatasetSplit,
    ) -> Result<&TrainingSplitExport, TrainingDatasetError> {
        match split {
            DatasetSplit::Training => Ok(&self.training_export),
            DatasetSplit::Development => Ok(&self.development_export),
            DatasetSplit::SealedFinal => Err(TrainingDatasetError::SealedSplitExportRefused),
        }
    }
}

/// Typed refusal or integrity error from the training dataset freeze/export pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrainingDatasetError {
    /// Dataset-level external training approval is missing or invalid.
    ExternalUseUnapproved { audit: Box<QuarantineAuditRecord> },
    /// Dataset-level public distribution approval is missing or invalid.
    PublicDistributionUnapproved { audit: Box<QuarantineAuditRecord> },
    /// One or more candidates failed admission, secret scanning, permission checks, or split
    /// disjointness. Carries the sanitized quarantine audit record (zero leaked payload bytes).
    Refused {
        reasons: BTreeSet<ExclusionReason>,
        audit: Box<QuarantineAuditRecord>,
    },
    /// No eligible cases remained after quarantine.
    NoEligibleCases { audit: Box<QuarantineAuditRecord> },
    /// Attempted to export the `sealed_final` split into a training/development bundle.
    SealedSplitExportRefused,
    /// Defense-in-depth redaction invariant detected a secret in generated output or identifier.
    RedactionInvariantViolated,
    /// Canonical JSON (RFC 8785) serialization failed.
    CanonicalizationFailed(String),
    /// Manifest or export digest verification failed.
    IntegrityViolation(String),
}

impl TrainingDatasetError {
    /// Returns the sanitized quarantine audit record associated with a refusal, if present.
    pub fn quarantine_audit(&self) -> Option<&QuarantineAuditRecord> {
        match self {
            Self::ExternalUseUnapproved { audit }
            | Self::PublicDistributionUnapproved { audit }
            | Self::Refused { audit, .. }
            | Self::NoEligibleCases { audit } => Some(audit),
            Self::SealedSplitExportRefused
            | Self::RedactionInvariantViolated
            | Self::CanonicalizationFailed(_)
            | Self::IntegrityViolation(_) => None,
        }
    }
}

impl fmt::Display for TrainingDatasetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExternalUseUnapproved { .. } => {
                write!(
                    f,
                    "external training destination requires separate explicit approval"
                )
            }
            Self::PublicDistributionUnapproved { .. } => {
                write!(
                    f,
                    "public distribution destination requires separate explicit approval"
                )
            }
            Self::Refused { reasons, .. } => {
                let labels: Vec<&str> = reasons.iter().map(reason_label).collect();
                write!(f, "training dataset freeze refused: {}", labels.join(", "))
            }
            Self::NoEligibleCases { .. } => {
                write!(
                    f,
                    "no approved evaluation cases eligible for dataset freeze"
                )
            }
            Self::SealedSplitExportRefused => {
                write!(
                    f,
                    "sealed_final split cannot be exported into training or development bundles"
                )
            }
            Self::RedactionInvariantViolated => {
                write!(
                    f,
                    "redaction invariant violated: secret material detected in dataset output"
                )
            }
            Self::CanonicalizationFailed(msg) => {
                write!(f, "canonical dataset serialization failed: {msg}")
            }
            Self::IntegrityViolation(msg) => {
                write!(f, "training dataset integrity violation: {msg}")
            }
        }
    }
}

impl std::error::Error for TrainingDatasetError {}

fn reason_label(reason: &ExclusionReason) -> &'static str {
    match reason {
        ExclusionReason::CrossSplitLineageOverlap => "cross_split_lineage_overlap",
        ExclusionReason::CrossSplitCaseOverlap => "cross_split_case_overlap",
        ExclusionReason::CrossSplitGraderOverlap => "cross_split_grader_overlap",
        ExclusionReason::UnapprovedSourceData => "unapproved_source_data",
        ExclusionReason::UnapprovedDerivedData => "unapproved_derived_data",
        ExclusionReason::UnapprovedDestination => "unapproved_destination",
        ExclusionReason::ExternalUseUnapproved => "external_use_unapproved",
        ExclusionReason::PublicDistributionUnapproved => "public_distribution_unapproved",
        ExclusionReason::DeniedProjectAccess => "denied_project_access",
        ExclusionReason::SecretDetected => "secret_detected",
        ExclusionReason::InvalidCaseMetadata => "invalid_case_metadata",
    }
}

/// Freeze candidate evaluation cases into a deterministic, immutable training dataset manifest
/// and clean split export bundles (`training` and `development`; `sealed_final` stays sealed).
pub fn freeze_training_dataset(
    request: &DatasetFreezeRequest,
    redactor: &Redactor,
) -> Result<FrozenTrainingDataset, TrainingDatasetError> {
    if text_has_secret(request.dataset_id.as_str(), redactor) {
        return Err(TrainingDatasetError::RedactionInvariantViolated);
    }

    // 1. Enforce dataset-level destination approvals (distinct from local internal training).
    validate_dataset_destination_approval(request, redactor)?;

    // 2. Evaluate each candidate independently: metadata, project access, secrets, purpose
    //    permissions, and case-level destination approvals.
    let mut exclusions = Vec::new();
    let mut admitted: Vec<(&DatasetCaseCandidate, FrozenDatasetCaseRecord)> = Vec::new();

    for candidate in &request.candidates {
        // Ensure non-secret identifiers themselves cannot carry a registered secret into audit rows.
        if identifiers_have_secret(candidate, redactor) {
            return Err(TrainingDatasetError::RedactionInvariantViolated);
        }

        let mut case_exclusions = evaluate_candidate(request, candidate, redactor)?;
        if !case_exclusions.is_empty() {
            exclusions.append(&mut case_exclusions);
            continue;
        }

        let record = build_frozen_case_record(candidate)?;
        admitted.push((candidate, record));
    }

    // 3. Check duplicate cases within the same split and strict disjointness across splits
    //    (cases, graders, and connected task lineage/genealogy/project-lineage groups).
    let mut overlap_exclusions =
        check_split_disjointness(&admitted, request.enforce_project_disjoint_splits);
    let has_split_overlap = !overlap_exclusions.is_empty();
    exclusions.append(&mut overlap_exclusions);

    sort_and_dedup_exclusions(&mut exclusions);

    // Verify no secret leaked into exclusion records before returning or persisting anything.
    let audit_if_refused = QuarantineAuditRecord::new(
        request.dataset_id.clone(),
        request.destination,
        true,
        exclusions.clone(),
    )?;
    assert_canonical_redaction_clean(&audit_if_refused.canonical_json()?, redactor)?;

    if has_split_overlap
        || (request.refusal_policy == RefusalPolicy::FailClosed && !exclusions.is_empty())
    {
        let reasons: BTreeSet<ExclusionReason> = exclusions.iter().map(|e| e.reason).collect();
        return Err(TrainingDatasetError::Refused {
            reasons,
            audit: Box::new(audit_if_refused),
        });
    }

    if admitted.is_empty() {
        return Err(TrainingDatasetError::NoEligibleCases {
            audit: Box::new(audit_if_refused),
        });
    }

    // 4. Partition admitted cases into strictly separated split inventories with deterministic order.
    let mut training_cases = Vec::new();
    let mut development_cases = Vec::new();
    let mut sealed_final_cases = Vec::new();

    for (candidate, record) in admitted {
        match record.split {
            DatasetSplit::Training => training_cases.push((candidate, record)),
            DatasetSplit::Development => development_cases.push((candidate, record)),
            DatasetSplit::SealedFinal => sealed_final_cases.push((candidate, record)),
        }
    }

    let training_inventory = build_split_inventory(
        DatasetSplit::Training,
        training_cases.iter().map(|(_, r)| r.clone()).collect(),
    )?;
    let development_inventory = build_split_inventory(
        DatasetSplit::Development,
        development_cases.iter().map(|(_, r)| r.clone()).collect(),
    )?;
    let sealed_final_inventory = build_split_inventory(
        DatasetSplit::SealedFinal,
        sealed_final_cases.iter().map(|(_, r)| r.clone()).collect(),
    )?;

    let splits = DatasetSplits {
        training: training_inventory,
        development: development_inventory,
        sealed_final: sealed_final_inventory,
    };

    let external_approval = (request.destination == DatasetDestination::ExternalTraining)
        .then(|| request.external_training_approval.clone())
        .flatten();
    let public_approval = (request.destination == DatasetDestination::PublicDistribution)
        .then(|| request.public_distribution_approval.clone())
        .flatten();

    let manifest_body = ManifestBody {
        schema_version: TRAINING_DATASET_SCHEMA_VERSION,
        dataset_id: &request.dataset_id,
        destination: request.destination,
        external_training_approval: external_approval.as_ref(),
        public_distribution_approval: public_approval.as_ref(),
        enforce_project_disjoint_splits: request.enforce_project_disjoint_splits,
        splits: &splits,
        exclusions: &exclusions,
    };
    let manifest_digest = canonical_struct_digest(&manifest_body)?;

    let manifest = TrainingDatasetManifest {
        schema_version: TRAINING_DATASET_SCHEMA_VERSION.to_owned(),
        dataset_id: request.dataset_id.clone(),
        destination: request.destination,
        external_training_approval: external_approval,
        public_distribution_approval: public_approval,
        enforce_project_disjoint_splits: request.enforce_project_disjoint_splits,
        splits,
        exclusions: exclusions.clone(),
        manifest_digest: manifest_digest.clone(),
    };

    // 5. Build export bundles for `training` and `development` ONLY (never `sealed_final`).
    let training_export = build_split_export(
        &request.dataset_id,
        &manifest_digest,
        request.destination,
        DatasetSplit::Training,
        training_cases,
        &manifest.splits.training.graders,
    )?;
    let development_export = build_split_export(
        &request.dataset_id,
        &manifest_digest,
        request.destination,
        DatasetSplit::Development,
        development_cases,
        &manifest.splits.development.graders,
    )?;

    let quarantine_audit = QuarantineAuditRecord::new(
        request.dataset_id.clone(),
        request.destination,
        false,
        exclusions,
    )?;

    // 6. Defense-in-depth redaction gate over every serialized output before returning.
    assert_canonical_redaction_clean(&manifest.canonical_json()?, redactor)?;
    assert_canonical_redaction_clean(&training_export.canonical_json()?, redactor)?;
    assert_canonical_redaction_clean(&development_export.canonical_json()?, redactor)?;
    assert_canonical_redaction_clean(&quarantine_audit.canonical_json()?, redactor)?;

    Ok(FrozenTrainingDataset {
        manifest,
        training_export,
        development_export,
        quarantine_audit,
    })
}

/// Verify cross-component integrity across a [`FrozenTrainingDataset`] (manifest, training and
/// development split exports, and attached quarantine audit).
pub fn verify_frozen_dataset_consistency(
    frozen: &FrozenTrainingDataset,
) -> Result<(), TrainingDatasetError> {
    frozen.manifest.verify_digest()?;
    frozen.training_export.verify_digest()?;
    frozen.development_export.verify_digest()?;
    frozen.quarantine_audit.verify_digest()?;

    if frozen.training_export.split != DatasetSplit::Training
        || frozen.development_export.split != DatasetSplit::Development
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split export kind mismatch".into(),
        ));
    }
    let dataset_id = &frozen.manifest.dataset_id;
    let destination = frozen.manifest.destination;
    if &frozen.training_export.dataset_id != dataset_id
        || &frozen.development_export.dataset_id != dataset_id
        || &frozen.quarantine_audit.dataset_id != dataset_id
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "dataset_id mismatch across frozen dataset components".into(),
        ));
    }
    if frozen.training_export.destination != destination
        || frozen.development_export.destination != destination
        || frozen.quarantine_audit.destination != destination
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "destination mismatch across frozen dataset components".into(),
        ));
    }
    if frozen.training_export.manifest_digest != frozen.manifest.manifest_digest
        || frozen.development_export.manifest_digest != frozen.manifest.manifest_digest
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split export manifest_digest mismatch".into(),
        ));
    }
    if frozen.quarantine_audit.refused
        || frozen.quarantine_audit.exclusions != frozen.manifest.exclusions
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "quarantine audit does not match frozen manifest exclusions".into(),
        ));
    }
    if frozen.training_export.graders != frozen.manifest.splits.training.graders
        || frozen.development_export.graders != frozen.manifest.splits.development.graders
    {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split export graders do not match manifest".into(),
        ));
    }
    for (export, inventory) in [
        (&frozen.training_export, &frozen.manifest.splits.training),
        (
            &frozen.development_export,
            &frozen.manifest.splits.development,
        ),
    ] {
        if export.cases.len() != inventory.cases.len()
            || export
                .cases
                .iter()
                .zip(&inventory.cases)
                .any(|(exported, expected)| &exported.record != expected)
        {
            return Err(TrainingDatasetError::IntegrityViolation(
                "split export cases do not match manifest inventory".into(),
            ));
        }
    }
    Ok(())
}

/// Persist an approved frozen training dataset (manifest, exportable `training`/`development`
/// splits, and quarantine audit when non-empty) via `EvalRepository::insert_eval_evidence`.
///
/// Idempotent when identical evidence already exists; refuses mutation if differing content is
/// already stored for the same `(project, dataset_id, key)`. Never persists `sealed_final`
/// payloads, denied project outputs, or secrets.
pub fn persist_frozen_dataset(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    frozen: &FrozenTrainingDataset,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    verify_frozen_dataset_consistency(frozen)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

    let manifest_canonical = frozen
        .manifest
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let training_canonical = frozen
        .training_export
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let dev_canonical = frozen
        .development_export
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let audit_canonical = frozen
        .quarantine_audit
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

    for text in [
        &manifest_canonical,
        &training_canonical,
        &dev_canonical,
        &audit_canonical,
    ] {
        if assert_canonical_redaction_clean(text, redactor).is_err() {
            return Err(StorageError::ScopeDenied);
        }
    }

    let dataset_id = &frozen.manifest.dataset_id;
    put_evidence_idempotent(
        tx,
        project,
        dataset_id,
        TRAINING_DATASET_MANIFEST_EVIDENCE_KEY,
        serde_json::to_value(&frozen.manifest)
            .map_err(|_| StorageError::InvalidRecord("cannot serialize dataset manifest".into()))?,
    )?;
    if let Some(train_key) = DatasetSplit::Training.split_evidence_key() {
        put_evidence_idempotent(
            tx,
            project,
            dataset_id,
            &train_key,
            serde_json::to_value(&frozen.training_export).map_err(|_| {
                StorageError::InvalidRecord("cannot serialize training split export".into())
            })?,
        )?;
    }
    if let Some(dev_key) = DatasetSplit::Development.split_evidence_key() {
        put_evidence_idempotent(
            tx,
            project,
            dataset_id,
            &dev_key,
            serde_json::to_value(&frozen.development_export).map_err(|_| {
                StorageError::InvalidRecord("cannot serialize development split export".into())
            })?,
        )?;
    }
    if !frozen.quarantine_audit.exclusions.is_empty() {
        put_evidence_idempotent(
            tx,
            project,
            dataset_id,
            TRAINING_DATASET_QUARANTINE_EVIDENCE_KEY,
            serde_json::to_value(&frozen.quarantine_audit).map_err(|_| {
                StorageError::InvalidRecord("cannot serialize quarantine audit".into())
            })?,
        )?;
    }
    Ok(())
}

/// Persist ONLY the sanitized, content-addressed refusal audit record for a refused dataset
/// freeze under `training_dataset/refusal/<audit_digest>`.
///
/// Never writes to `training_dataset/manifest`, `training_dataset/quarantine`, or split keys,
/// so clean frozen datasets cannot be poisoned by later refused requests and repeat refusals
/// with differing exclusions never collide. Never stores denied project payloads or secret bytes.
pub fn persist_quarantine_audit(
    tx: &mut dyn WriteTransaction,
    project: &ProjectId,
    audit: &QuarantineAuditRecord,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if !audit.refused {
        return Err(StorageError::InvalidRecord(
            "standalone refusal audit must have refused=true".into(),
        ));
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let canonical = audit
        .canonical_json()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if assert_canonical_redaction_clean(&canonical, redactor).is_err() {
        return Err(StorageError::ScopeDenied);
    }
    let key = refusal_evidence_key(&audit.audit_digest);
    put_evidence_idempotent(
        tx,
        project,
        &audit.dataset_id,
        &key,
        serde_json::to_value(audit)
            .map_err(|_| StorageError::InvalidRecord("cannot serialize refusal audit".into()))?,
    )
}

/// Read and verify a stored immutable training dataset manifest.
pub fn load_manifest(
    read: &dyn EvalRead,
    project: &ProjectId,
    dataset_id: &Id,
) -> Result<Option<TrainingDatasetManifest>, StorageError> {
    let Some(value) =
        read.eval_evidence(project, dataset_id, TRAINING_DATASET_MANIFEST_EVIDENCE_KEY)?
    else {
        return Ok(None);
    };
    let manifest: TrainingDatasetManifest = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt training dataset manifest".into()))?;
    if &manifest.dataset_id != dataset_id {
        return Err(StorageError::ScopeDenied);
    }
    manifest
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(manifest))
}

/// Read and verify the sanitized quarantine audit record attached to a frozen dataset.
pub fn load_quarantine_audit(
    read: &dyn EvalRead,
    project: &ProjectId,
    dataset_id: &Id,
) -> Result<Option<QuarantineAuditRecord>, StorageError> {
    let Some(value) = read.eval_evidence(
        project,
        dataset_id,
        TRAINING_DATASET_QUARANTINE_EVIDENCE_KEY,
    )?
    else {
        return Ok(None);
    };
    let audit: QuarantineAuditRecord = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt quarantine audit record".into()))?;
    if &audit.dataset_id != dataset_id || audit.refused {
        return Err(StorageError::ScopeDenied);
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(audit))
}

/// Read and verify a content-addressed standalone refusal audit record by its `audit_digest`.
pub fn load_refusal_audit(
    read: &dyn EvalRead,
    project: &ProjectId,
    dataset_id: &Id,
    audit_digest: &Digest,
) -> Result<Option<QuarantineAuditRecord>, StorageError> {
    let key = refusal_evidence_key(audit_digest);
    let Some(value) = read.eval_evidence(project, dataset_id, &key)? else {
        return Ok(None);
    };
    let audit: QuarantineAuditRecord = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt refusal audit record".into()))?;
    if &audit.dataset_id != dataset_id || !audit.refused || &audit.audit_digest != audit_digest {
        return Err(StorageError::ScopeDenied);
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(audit))
}

/// Read and verify an exportable split bundle (`training` or `development`).
/// Refuses `DatasetSplit::SealedFinal` with `StorageError::ScopeDenied`.
pub fn load_split_export(
    read: &dyn EvalRead,
    project: &ProjectId,
    dataset_id: &Id,
    split: DatasetSplit,
) -> Result<Option<TrainingSplitExport>, StorageError> {
    let Some(key) = split.split_evidence_key() else {
        return Err(StorageError::ScopeDenied);
    };
    let Some(value) = read.eval_evidence(project, dataset_id, &key)? else {
        return Ok(None);
    };
    let export: TrainingSplitExport = serde_json::from_value(value)
        .map_err(|_| StorageError::InvalidRecord("corrupt training split export".into()))?;
    if &export.dataset_id != dataset_id || export.split != split {
        return Err(StorageError::ScopeDenied);
    }
    export
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(export))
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

fn validate_dataset_destination_approval(
    request: &DatasetFreezeRequest,
    redactor: &Redactor,
) -> Result<(), TrainingDatasetError> {
    match request.destination {
        DatasetDestination::LocalTraining => Ok(()),
        DatasetDestination::ExternalTraining => {
            let valid = request
                .external_training_approval
                .as_ref()
                .is_some_and(|a| a.is_valid_for(DatasetDestination::ExternalTraining, redactor));
            if valid {
                Ok(())
            } else {
                let exclusions = destination_exclusions(
                    request,
                    ExclusionReason::ExternalUseUnapproved,
                    redactor,
                )?;
                let audit = QuarantineAuditRecord::new(
                    request.dataset_id.clone(),
                    request.destination,
                    true,
                    exclusions,
                )?;
                assert_canonical_redaction_clean(&audit.canonical_json()?, redactor)?;
                Err(TrainingDatasetError::ExternalUseUnapproved {
                    audit: Box::new(audit),
                })
            }
        }
        DatasetDestination::PublicDistribution => {
            let valid = request
                .public_distribution_approval
                .as_ref()
                .is_some_and(|a| a.is_valid_for(DatasetDestination::PublicDistribution, redactor));
            if valid {
                Ok(())
            } else {
                let exclusions = destination_exclusions(
                    request,
                    ExclusionReason::PublicDistributionUnapproved,
                    redactor,
                )?;
                let audit = QuarantineAuditRecord::new(
                    request.dataset_id.clone(),
                    request.destination,
                    true,
                    exclusions,
                )?;
                assert_canonical_redaction_clean(&audit.canonical_json()?, redactor)?;
                Err(TrainingDatasetError::PublicDistributionUnapproved {
                    audit: Box::new(audit),
                })
            }
        }
    }
}

fn destination_exclusions(
    request: &DatasetFreezeRequest,
    reason: ExclusionReason,
    redactor: &Redactor,
) -> Result<Vec<ExclusionRecord>, TrainingDatasetError> {
    let mut out = Vec::with_capacity(request.candidates.len());
    for candidate in &request.candidates {
        if identifiers_have_secret(candidate, redactor) {
            return Err(TrainingDatasetError::RedactionInvariantViolated);
        }
        out.push(ExclusionRecord {
            case_id: candidate.identities.case_id.clone(),
            project_id: candidate.lineage.project_id.clone(),
            requested_split: candidate.split,
            reason,
            surface: "destination".to_owned(),
            rejected_content_digest: None,
            lineage_id: Some(candidate.lineage.lineage_id.clone()),
        });
    }
    sort_and_dedup_exclusions(&mut out);
    Ok(out)
}

fn evaluate_candidate(
    request: &DatasetFreezeRequest,
    candidate: &DatasetCaseCandidate,
    redactor: &Redactor,
) -> Result<Vec<ExclusionRecord>, TrainingDatasetError> {
    let mut exclusions = Vec::new();
    let case_id = &candidate.identities.case_id;
    let project_id = &candidate.lineage.project_id;
    let split = candidate.split;
    let lineage_id = Some(candidate.lineage.lineage_id.clone());

    let push_exclusion = |list: &mut Vec<ExclusionRecord>,
                          reason: ExclusionReason,
                          surface: &str,
                          rejected_digest: Option<Digest>| {
        list.push(ExclusionRecord {
            case_id: case_id.clone(),
            project_id: project_id.clone(),
            requested_split: split,
            reason,
            surface: surface.to_owned(),
            rejected_content_digest: rejected_digest,
            lineage_id: lineage_id.clone(),
        });
    };

    // A. Basic non-empty metadata validation.
    let commit = candidate.repository_work_state.base_commit.trim();
    let harness_ver = candidate.harness.harness_version.trim();
    if commit.is_empty()
        || candidate.repository_work_state.base_commit.len() > MAX_COMMIT_BYTES
        || harness_ver.is_empty()
        || candidate.harness.harness_version.len() > MAX_HARNESS_VERSION_BYTES
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::InvalidCaseMetadata,
            "metadata",
            None,
        );
    }

    // B. Project access check (permission flag + optional project allowlist).
    let project_in_allowlist = request
        .allowed_projects
        .as_ref()
        .is_none_or(|allowed| allowed.contains(project_id.0.as_str()));
    if !candidate.permissions.project_approved || !project_in_allowlist {
        let rejected_digest = value_fingerprint(
            &serde_json::to_value(&candidate.surfaces)
                .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?,
        );
        push_exclusion(
            &mut exclusions,
            ExclusionReason::DeniedProjectAccess,
            "project_access",
            Some(rejected_digest),
        );
    }

    // C. Secret scanning via `Redactor` across all candidate surfaces and free-text fields.
    scan_candidate_secrets(candidate, redactor, &mut exclusions);

    // D. Source & derived data purpose permissions (collection, retention, training).
    if !candidate.permissions.source_data.is_fully_approved() {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedSourceData,
            "source_payload",
            Some(value_fingerprint(&candidate.surfaces.source_payload)),
        );
    }
    if !candidate.permissions.fixture_provenance.is_fully_approved() {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedSourceData,
            "fixture_provenance",
            Some(value_fingerprint(&candidate.surfaces.fixture_provenance)),
        );
    }
    if let Some(ref resolved) = candidate.surfaces.resolved_prompts
        && !candidate.permissions.resolved_prompts.is_fully_approved()
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedSourceData,
            "resolved_prompts",
            Some(value_fingerprint(resolved)),
        );
    }
    if let Some(ref broker) = candidate.surfaces.broker_output
        && !candidate.permissions.broker_output.is_fully_approved()
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedSourceData,
            "broker_output",
            Some(value_fingerprint(broker)),
        );
    }
    if let Some(ref tokens) = candidate.surfaces.sampled_tokens
        && !candidate.permissions.sampled_tokens.is_fully_approved()
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedDerivedData,
            "sampled_tokens",
            Some(value_fingerprint(tokens)),
        );
    }
    if let Some(ref rewards) = candidate.surfaces.rewards
        && !candidate.permissions.rewards.is_fully_approved()
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedDerivedData,
            "rewards",
            Some(value_fingerprint(rewards)),
        );
    }
    if let Some(ref derived) = candidate.surfaces.derived_artifacts
        && !candidate.permissions.derived_artifacts.is_fully_approved()
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedDerivedData,
            "derived_artifacts",
            Some(value_fingerprint(derived)),
        );
    }

    // E. Case-level destination permission & separate explicit external/public approval.
    if !candidate
        .permissions
        .allowed_destinations
        .contains(&request.destination)
    {
        push_exclusion(
            &mut exclusions,
            ExclusionReason::UnapprovedDestination,
            "destination",
            None,
        );
    }
    match request.destination {
        DatasetDestination::LocalTraining => {}
        DatasetDestination::ExternalTraining => {
            let approved = request
                .external_training_approval
                .as_ref()
                .zip(candidate.permissions.external_training_approval.as_ref())
                .is_some_and(|(req_approval, case_approval)| {
                    case_approval.is_valid_for(DatasetDestination::ExternalTraining, redactor)
                        && case_approval.target_identifier == req_approval.target_identifier
                        && case_approval.policy_digest == req_approval.policy_digest
                });
            if !approved {
                push_exclusion(
                    &mut exclusions,
                    ExclusionReason::ExternalUseUnapproved,
                    "destination",
                    None,
                );
            }
        }
        DatasetDestination::PublicDistribution => {
            let approved = request
                .public_distribution_approval
                .as_ref()
                .zip(candidate.permissions.public_distribution_approval.as_ref())
                .is_some_and(|(req_approval, case_approval)| {
                    case_approval.is_valid_for(DatasetDestination::PublicDistribution, redactor)
                        && case_approval.target_identifier == req_approval.target_identifier
                        && case_approval.policy_digest == req_approval.policy_digest
                });
            if !approved {
                push_exclusion(
                    &mut exclusions,
                    ExclusionReason::PublicDistributionUnapproved,
                    "destination",
                    None,
                );
            }
        }
    }

    Ok(exclusions)
}

fn scan_candidate_secrets(
    candidate: &DatasetCaseCandidate,
    redactor: &Redactor,
    exclusions: &mut Vec<ExclusionRecord>,
) {
    let mut record_secret = |surface: &str, rejected_digest: Digest| {
        exclusions.push(ExclusionRecord {
            case_id: candidate.identities.case_id.clone(),
            project_id: candidate.lineage.project_id.clone(),
            requested_split: candidate.split,
            reason: ExclusionReason::SecretDetected,
            surface: surface.to_owned(),
            rejected_content_digest: Some(rejected_digest),
            lineage_id: Some(candidate.lineage.lineage_id.clone()),
        });
    };

    let check_value = |surface: &str, value: &Value, record: &mut dyn FnMut(&str, Digest)| {
        if value_has_secret(value, redactor) {
            record(surface, value_fingerprint(value));
        }
    };

    check_value(
        "source_payload",
        &candidate.surfaces.source_payload,
        &mut record_secret,
    );
    check_value(
        "fixture_provenance",
        &candidate.surfaces.fixture_provenance,
        &mut record_secret,
    );
    if let Some(ref v) = candidate.surfaces.resolved_prompts {
        check_value("resolved_prompts", v, &mut record_secret);
    }
    if let Some(ref v) = candidate.surfaces.broker_output {
        check_value("broker_output", v, &mut record_secret);
    }
    if let Some(ref v) = candidate.surfaces.sampled_tokens {
        check_value("sampled_tokens", v, &mut record_secret);
    }
    if let Some(ref v) = candidate.surfaces.rewards {
        check_value("rewards", v, &mut record_secret);
    }
    if let Some(ref v) = candidate.surfaces.derived_artifacts {
        check_value("derived_artifacts", v, &mut record_secret);
    }

    if text_has_secret(&candidate.repository_work_state.base_commit, redactor) {
        record_secret(
            "repository_work_state",
            text_fingerprint(&candidate.repository_work_state.base_commit),
        );
    }
    if text_has_secret(&candidate.harness.harness_version, redactor) {
        record_secret(
            "harness",
            text_fingerprint(&candidate.harness.harness_version),
        );
    }
    for approval in [
        candidate.permissions.external_training_approval.as_ref(),
        candidate.permissions.public_distribution_approval.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        for text in [
            approval.target_identifier.as_str(),
            approval.approval_id.as_str(),
            approval.approver.0.as_str(),
        ] {
            if text_has_secret(text, redactor) {
                record_secret("destination_approval", text_fingerprint(text));
            }
        }
    }
}

fn identifiers_have_secret(candidate: &DatasetCaseCandidate, redactor: &Redactor) -> bool {
    let mut ids: Vec<&str> = vec![
        candidate.lineage.project_id.0.as_str(),
        candidate.lineage.lineage_id.as_str(),
        candidate.lineage.task_id.as_str(),
        candidate.lineage.root_task_id.as_str(),
        candidate.lineage.genealogy_group.as_str(),
        candidate.identities.suite_id.as_str(),
        candidate.identities.case_id.as_str(),
        candidate.identities.grader_id.as_str(),
        candidate.repository_work_state.repository_id.as_str(),
        candidate.harness.harness_id.as_str(),
        candidate.harness.role_id.as_str(),
    ];
    if let Some(ref id) = candidate.lineage.parent_task_id {
        ids.push(id.as_str());
    }
    if let Some(ref id) = candidate.lineage.project_lineage_group {
        ids.push(id.as_str());
    }
    if let Some(ref id) = candidate.identities.run_id {
        ids.push(id.as_str());
    }
    if let Some(ref id) = candidate.repository_work_state.work_root_id {
        ids.push(id.as_str());
    }
    if let Some(ref id) = candidate.harness.model_identity {
        ids.push(id.as_str());
    }
    for approval in [
        candidate.permissions.external_training_approval.as_ref(),
        candidate.permissions.public_distribution_approval.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        ids.push(approval.approval_id.as_str());
        ids.push(approval.approver.0.as_str());
    }
    ids.into_iter().any(|s| text_has_secret(s, redactor))
}

fn check_split_disjointness<'a>(
    admitted: &'a [(&'a DatasetCaseCandidate, FrozenDatasetCaseRecord)],
    enforce_project_disjoint_splits: bool,
) -> Vec<ExclusionRecord> {
    let mut exclusions = Vec::new();
    let n = admitted.len();
    if n == 0 {
        return exclusions;
    }

    // 1. Detect duplicate case_id or case_identity (within same split -> InvalidCaseMetadata;
    //    across splits -> CrossSplitCaseOverlap).
    let mut seen_case_ids: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut seen_case_identities: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (idx, (_, record)) in admitted.iter().enumerate() {
        seen_case_ids
            .entry(record.identities.case_id.as_str())
            .or_default()
            .push(idx);
        seen_case_identities
            .entry(record.identities.case_identity.as_str())
            .or_default()
            .push(idx);
    }
    for indices in seen_case_ids.values().chain(seen_case_identities.values()) {
        if indices.len() < 2 {
            continue;
        }
        let splits: BTreeSet<DatasetSplit> = indices.iter().map(|&i| admitted[i].1.split).collect();
        let reason = if splits.len() > 1 {
            ExclusionReason::CrossSplitCaseOverlap
        } else {
            ExclusionReason::InvalidCaseMetadata
        };
        for &i in indices {
            let record = &admitted[i].1;
            exclusions.push(ExclusionRecord {
                case_id: record.identities.case_id.clone(),
                project_id: record.lineage.project_id.clone(),
                requested_split: record.split,
                reason,
                surface: "case_identity".to_owned(),
                rejected_content_digest: Some(record.identities.case_identity.clone()),
                lineage_id: Some(record.lineage.lineage_id.clone()),
            });
        }
    }

    // 2. Detect grader_id or grader_digest crossing splits (same-split sharing is permitted).
    let mut grader_id_splits: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    let mut grader_digest_splits: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
    for (idx, (_, record)) in admitted.iter().enumerate() {
        grader_id_splits
            .entry(record.identities.grader_id.as_str())
            .or_default()
            .push(idx);
        grader_digest_splits
            .entry(record.identities.grader_digest.as_str())
            .or_default()
            .push(idx);
    }
    for indices in grader_id_splits
        .values()
        .chain(grader_digest_splits.values())
    {
        let splits: BTreeSet<DatasetSplit> = indices.iter().map(|&i| admitted[i].1.split).collect();
        if splits.len() > 1 {
            for &i in indices {
                let record = &admitted[i].1;
                exclusions.push(ExclusionRecord {
                    case_id: record.identities.case_id.clone(),
                    project_id: record.lineage.project_id.clone(),
                    requested_split: record.split,
                    reason: ExclusionReason::CrossSplitGraderOverlap,
                    surface: "grader".to_owned(),
                    rejected_content_digest: Some(record.identities.grader_digest.clone()),
                    lineage_id: Some(record.lineage.lineage_id.clone()),
                });
            }
        }
    }

    // 3. Connected-component genealogy/lineage overlap detection across splits.
    //    Connects cases sharing lineage_id, genealogy_group, task_id/root_task_id/parent_task_id
    //    ancestry edges, project_lineage_group, or (when configured) project_id.
    let mut dsu = DisjointSet::new(n);
    let mut key_owner: BTreeMap<(&'static str, &'a str), usize> = BTreeMap::new();
    let mut connect = |idx: usize, ns: &'static str, value: &'a str| {
        if let Some(&other) = key_owner.get(&(ns, value)) {
            dsu.union(idx, other);
        } else {
            key_owner.insert((ns, value), idx);
        }
    };

    for (idx, (_, record)) in admitted.iter().enumerate() {
        let lin = &record.lineage;
        connect(idx, "lineage", lin.lineage_id.as_str());
        connect(idx, "genealogy", lin.genealogy_group.as_str());
        connect(idx, "task", lin.task_id.as_str());
        connect(idx, "task", lin.root_task_id.as_str());
        if let Some(ref parent) = lin.parent_task_id {
            connect(idx, "task", parent.as_str());
        }
        if let Some(ref group) = lin.project_lineage_group {
            connect(idx, "project_lineage", group.as_str());
        }
        if enforce_project_disjoint_splits {
            connect(idx, "project", lin.project_id.0.as_str());
        }
    }

    let mut components: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for idx in 0..n {
        let root = dsu.find(idx);
        components.entry(root).or_default().push(idx);
    }
    for indices in components.values() {
        let splits: BTreeSet<DatasetSplit> = indices.iter().map(|&i| admitted[i].1.split).collect();
        if splits.len() > 1 {
            for &i in indices {
                let record = &admitted[i].1;
                exclusions.push(ExclusionRecord {
                    case_id: record.identities.case_id.clone(),
                    project_id: record.lineage.project_id.clone(),
                    requested_split: record.split,
                    reason: ExclusionReason::CrossSplitLineageOverlap,
                    surface: "lineage".to_owned(),
                    rejected_content_digest: Some(record.record_digest.clone()),
                    lineage_id: Some(record.lineage.lineage_id.clone()),
                });
            }
        }
    }

    exclusions
}

struct DisjointSet {
    parent: Vec<usize>,
}

impl DisjointSet {
    fn new(len: usize) -> Self {
        Self {
            parent: (0..len).collect(),
        }
    }

    fn find(&mut self, mut x: usize) -> usize {
        while self.parent[x] != x {
            self.parent[x] = self.parent[self.parent[x]];
            x = self.parent[x];
        }
        x
    }

    fn union(&mut self, a: usize, b: usize) {
        let ra = self.find(a);
        let rb = self.find(b);
        if ra != rb {
            self.parent[rb] = ra;
        }
    }
}

fn compute_surface_digests(
    surfaces: &CaseDataSurfaces,
) -> Result<SurfaceDigests, TrainingDatasetError> {
    Ok(SurfaceDigests {
        source_payload: canonical_value_digest(&surfaces.source_payload)?,
        fixture_provenance: canonical_value_digest(&surfaces.fixture_provenance)?,
        resolved_prompts: surfaces
            .resolved_prompts
            .as_ref()
            .map(canonical_value_digest)
            .transpose()?,
        broker_output: surfaces
            .broker_output
            .as_ref()
            .map(canonical_value_digest)
            .transpose()?,
        sampled_tokens: surfaces
            .sampled_tokens
            .as_ref()
            .map(canonical_value_digest)
            .transpose()?,
        rewards: surfaces
            .rewards
            .as_ref()
            .map(canonical_value_digest)
            .transpose()?,
        derived_artifacts: surfaces
            .derived_artifacts
            .as_ref()
            .map(canonical_value_digest)
            .transpose()?,
    })
}

fn verify_case_record_digest(case: &FrozenDatasetCaseRecord) -> Result<(), TrainingDatasetError> {
    let body = FrozenCaseRecordBody {
        split: case.split,
        lineage: &case.lineage,
        identities: &case.identities,
        repository_work_state: &case.repository_work_state,
        harness: &case.harness,
        permissions: &case.permissions,
        surface_digests: &case.surface_digests,
    };
    if canonical_struct_digest(&body)? != case.record_digest {
        return Err(TrainingDatasetError::IntegrityViolation(
            "case record digest mismatch".into(),
        ));
    }
    Ok(())
}

fn build_frozen_case_record(
    candidate: &DatasetCaseCandidate,
) -> Result<FrozenDatasetCaseRecord, TrainingDatasetError> {
    let surface_digests = compute_surface_digests(&candidate.surfaces)?;

    let body = FrozenCaseRecordBody {
        split: candidate.split,
        lineage: &candidate.lineage,
        identities: &candidate.identities,
        repository_work_state: &candidate.repository_work_state,
        harness: &candidate.harness,
        permissions: &candidate.permissions,
        surface_digests: &surface_digests,
    };
    let record_digest = canonical_struct_digest(&body)?;

    Ok(FrozenDatasetCaseRecord {
        split: candidate.split,
        lineage: candidate.lineage.clone(),
        identities: candidate.identities.clone(),
        repository_work_state: candidate.repository_work_state.clone(),
        harness: candidate.harness.clone(),
        permissions: candidate.permissions.clone(),
        surface_digests,
        record_digest,
    })
}

fn build_split_inventory(
    split: DatasetSplit,
    mut cases: Vec<FrozenDatasetCaseRecord>,
) -> Result<DatasetSplitInventory, TrainingDatasetError> {
    cases.sort_by(|a, b| {
        a.identities
            .case_id
            .as_str()
            .cmp(b.identities.case_id.as_str())
            .then_with(|| {
                a.identities
                    .case_identity
                    .as_str()
                    .cmp(b.identities.case_identity.as_str())
            })
    });

    #[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
    struct GraderGroupKey {
        grader_id: String,
        grader_digest: String,
        suite_id: String,
        suite_revision: String,
    }
    struct GraderGroupEntry {
        grader_id: Id,
        grader_digest: Digest,
        suite_id: Id,
        suite_revision: Revision,
        case_ids: BTreeSet<String>,
    }

    // Aggregate per-split grader inventory deterministically.
    let mut grader_groups: BTreeMap<GraderGroupKey, GraderGroupEntry> = BTreeMap::new();
    let mut lineage_group_set: BTreeMap<String, Id> = BTreeMap::new();

    for case in &cases {
        lineage_group_set
            .entry(case.lineage.genealogy_group.as_str().to_owned())
            .or_insert_with(|| case.lineage.genealogy_group.clone());
        let key = GraderGroupKey {
            grader_id: case.identities.grader_id.as_str().to_owned(),
            grader_digest: case.identities.grader_digest.as_str().to_owned(),
            suite_id: case.identities.suite_id.as_str().to_owned(),
            suite_revision: case.identities.suite_revision.as_str().to_owned(),
        };
        let entry = grader_groups
            .entry(key)
            .or_insert_with(|| GraderGroupEntry {
                grader_id: case.identities.grader_id.clone(),
                grader_digest: case.identities.grader_digest.clone(),
                suite_id: case.identities.suite_id.clone(),
                suite_revision: case.identities.suite_revision.clone(),
                case_ids: BTreeSet::new(),
            });
        entry
            .case_ids
            .insert(case.identities.case_id.as_str().to_owned());
    }

    let mut graders = Vec::with_capacity(grader_groups.len());
    for entry in grader_groups.into_values() {
        let case_ids = entry
            .case_ids
            .into_iter()
            .map(|s| Id::new(s).map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned())))
            .collect::<Result<Vec<_>, _>>()?;
        graders.push(FrozenGraderRecord {
            split,
            grader_id: entry.grader_id,
            grader_digest: entry.grader_digest,
            suite_id: entry.suite_id,
            suite_revision: entry.suite_revision,
            case_ids,
        });
    }

    let lineage_groups: Vec<Id> = lineage_group_set.into_values().collect();
    let cases_digest = canonical_struct_digest(&cases)?;
    let graders_digest = canonical_struct_digest(&graders)?;
    let sealed = split.is_sealed();
    let split_body = SplitInventoryBody {
        split,
        sealed,
        cases: &cases,
        graders: &graders,
        lineage_groups: &lineage_groups,
        cases_digest: &cases_digest,
        graders_digest: &graders_digest,
    };
    let split_digest = canonical_struct_digest(&split_body)?;

    Ok(DatasetSplitInventory {
        split,
        sealed,
        cases,
        graders,
        lineage_groups,
        cases_digest,
        graders_digest,
        split_digest,
    })
}

fn verify_split_inventory_digest(
    inventory: &DatasetSplitInventory,
) -> Result<(), TrainingDatasetError> {
    for case in &inventory.cases {
        if case.split != inventory.split {
            return Err(TrainingDatasetError::IntegrityViolation(
                "case split mismatch inside inventory".into(),
            ));
        }
        verify_case_record_digest(case)?;
    }
    if canonical_struct_digest(&inventory.cases)? != inventory.cases_digest {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split cases digest mismatch".into(),
        ));
    }
    if canonical_struct_digest(&inventory.graders)? != inventory.graders_digest {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split graders digest mismatch".into(),
        ));
    }
    let body = SplitInventoryBody {
        split: inventory.split,
        sealed: inventory.sealed,
        cases: &inventory.cases,
        graders: &inventory.graders,
        lineage_groups: &inventory.lineage_groups,
        cases_digest: &inventory.cases_digest,
        graders_digest: &inventory.graders_digest,
    };
    if canonical_struct_digest(&body)? != inventory.split_digest {
        return Err(TrainingDatasetError::IntegrityViolation(
            "split inventory digest mismatch".into(),
        ));
    }
    Ok(())
}

fn build_split_export(
    dataset_id: &Id,
    manifest_digest: &Digest,
    destination: DatasetDestination,
    split: DatasetSplit,
    mut items: Vec<(&DatasetCaseCandidate, FrozenDatasetCaseRecord)>,
    graders: &[FrozenGraderRecord],
) -> Result<TrainingSplitExport, TrainingDatasetError> {
    if split.is_sealed() {
        return Err(TrainingDatasetError::SealedSplitExportRefused);
    }
    items.sort_by(|(_, a), (_, b)| {
        a.identities
            .case_id
            .as_str()
            .cmp(b.identities.case_id.as_str())
            .then_with(|| {
                a.identities
                    .case_identity
                    .as_str()
                    .cmp(b.identities.case_identity.as_str())
            })
    });
    let cases: Vec<ExportedDatasetCase> = items
        .into_iter()
        .map(|(candidate, record)| ExportedDatasetCase {
            record,
            surfaces: candidate.surfaces.clone(),
        })
        .collect();
    let graders = graders.to_vec();
    let body = SplitExportBody {
        schema_version: TRAINING_DATASET_SCHEMA_VERSION,
        dataset_id,
        manifest_digest,
        destination,
        split,
        cases: &cases,
        graders: &graders,
    };
    let export_digest = canonical_struct_digest(&body)?;
    Ok(TrainingSplitExport {
        schema_version: TRAINING_DATASET_SCHEMA_VERSION.to_owned(),
        dataset_id: dataset_id.clone(),
        manifest_digest: manifest_digest.clone(),
        destination,
        split,
        cases,
        graders,
        export_digest,
    })
}

fn sort_and_dedup_exclusions(exclusions: &mut Vec<ExclusionRecord>) {
    exclusions.sort_by(|a, b| {
        a.case_id
            .as_str()
            .cmp(b.case_id.as_str())
            .then_with(|| a.project_id.0.as_str().cmp(b.project_id.0.as_str()))
            .then_with(|| a.requested_split.cmp(&b.requested_split))
            .then_with(|| a.reason.cmp(&b.reason))
            .then_with(|| a.surface.cmp(&b.surface))
            .then_with(|| {
                a.rejected_content_digest
                    .as_ref()
                    .map(Digest::as_str)
                    .cmp(&b.rejected_content_digest.as_ref().map(Digest::as_str))
            })
            .then_with(|| {
                a.lineage_id
                    .as_ref()
                    .map(Id::as_str)
                    .cmp(&b.lineage_id.as_ref().map(Id::as_str))
            })
    });
    exclusions.dedup();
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

fn assert_canonical_redaction_clean(
    canonical_json: &str,
    redactor: &Redactor,
) -> Result<(), TrainingDatasetError> {
    if text_has_secret(canonical_json, redactor) {
        return Err(TrainingDatasetError::RedactionInvariantViolated);
    }
    if let Ok(value) = serde_json::from_str::<Value>(canonical_json)
        && value_has_secret(&value, redactor)
    {
        return Err(TrainingDatasetError::RedactionInvariantViolated);
    }
    Ok(())
}

fn canonical_struct_json<T: Serialize>(value: &T) -> Result<String, TrainingDatasetError> {
    let json_val = serde_json::to_value(value)
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
    jcs::canonicalize(&json_val)
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))
}

fn canonical_struct_digest<T: Serialize>(value: &T) -> Result<Digest, TrainingDatasetError> {
    let json_val = serde_json::to_value(value)
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
    canonical_value_digest(&json_val)
}

fn canonical_value_digest(value: &Value) -> Result<Digest, TrainingDatasetError> {
    let hex = canonical_digest(value)
        .map_err(|e| TrainingDatasetError::CanonicalizationFailed(e.to_string()))?;
    Digest::try_from(hex).map_err(|e| TrainingDatasetError::IntegrityViolation(e.to_owned()))
}

fn value_fingerprint(value: &Value) -> Digest {
    Digest::try_from(canonical_digest_or_text(value)).expect("SHA-256 hex")
}

fn text_fingerprint(text: &str) -> Digest {
    Digest::try_from(sha256_hex(text.as_bytes())).expect("SHA-256 hex")
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn approval(destination: DatasetDestination, target: &str) -> ExplicitDestinationApproval {
        ExplicitDestinationApproval {
            approval_id: id("approval-1"),
            approver: ActorId(id("reviewer-alice")),
            destination,
            target_identifier: target.to_owned(),
            policy_digest: digest("policy-v1"),
        }
    }

    fn candidate(
        case_name: &str,
        split: DatasetSplit,
        proj: &str,
        lineage: &str,
        genealogy: &str,
        grader: &str,
    ) -> DatasetCaseCandidate {
        DatasetCaseCandidate {
            split,
            lineage: TaskLineage {
                project_id: project(proj),
                lineage_id: id(lineage),
                task_id: id(&format!("task-{case_name}")),
                root_task_id: id(&format!("root-{genealogy}")),
                parent_task_id: None,
                genealogy_group: id(genealogy),
                project_lineage_group: Some(id(&format!("plg-{genealogy}"))),
            },
            identities: FrozenEvalIdentities {
                suite_id: id("suite-core"),
                suite_revision: Revision::new(3).unwrap(),
                suite_content_digest: digest("suite-core-v3"),
                case_id: id(case_name),
                case_identity: digest(&format!("case-identity-{case_name}")),
                case_snapshot_digest: digest(&format!("case-snapshot-{case_name}")),
                grader_id: id(grader),
                grader_digest: digest(&format!("grader-digest-{grader}")),
                fixture_digest: digest(&format!("fixture-{case_name}")),
                fixture_provenance_digest: digest(&format!("provenance-{case_name}")),
                run_id: Some(id(&format!("run-{case_name}"))),
                run_digest: Some(digest(&format!("run-digest-{case_name}"))),
                measurement_binding: Some(digest(&format!("binding-{grader}"))),
            },
            repository_work_state: RepositoryWorkState {
                repository_id: id("repo-main"),
                base_commit: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                repository_state_digest: digest(&format!("repo-state-{case_name}")),
                work_state_digest: digest(&format!("work-state-{case_name}")),
                work_root_id: Some(id(&format!("work-{case_name}"))),
            },
            harness: HarnessIdentity {
                harness_id: id("devworks-native-trial"),
                harness_version: "1.4.0".to_owned(),
                harness_digest: digest("harness-1.4.0"),
                role_id: id("coder-role"),
                role_digest: digest("role-coder-v2"),
                tool_schema_digest: digest("tools-schema-v5"),
                model_identity: Some(id("local-qwen-32b")),
                environment_digest: Some(digest("env-macos-arm64")),
            },
            permissions: DataPermissions::approved_local_training(),
            surfaces: CaseDataSurfaces {
                source_payload: json!({
                    "task": format!("Fix bug in {case_name}"),
                    "files": {"src/lib.rs": "pub fn ok() -> bool { true }"}
                }),
                fixture_provenance: json!({
                    "origin": "eval-suite-snapshot",
                    "capturedCommit": "0123456789abcdef0123456789abcdef01234567"
                }),
                resolved_prompts: Some(json!({
                    "system": "You are a careful systems engineer.",
                    "user": format!("Solve {case_name}")
                })),
                broker_output: Some(json!({
                    "tool": "git.inspect",
                    "status": "ok"
                })),
                sampled_tokens: Some(json!({
                    "tokenIds": [101, 202, 303],
                    "logprobs": [-0.1, -0.2, -0.05]
                })),
                rewards: Some(json!({
                    "passed": true,
                    "score": 1.0
                })),
                derived_artifacts: Some(json!({
                    "patchSummary": "updated return value"
                })),
            },
        }
    }

    fn base_three_split_candidates() -> Vec<DatasetCaseCandidate> {
        vec![
            candidate(
                "case-train-1",
                DatasetSplit::Training,
                "proj-a",
                "lin-t1",
                "gen-train",
                "grader-train",
            ),
            candidate(
                "case-train-2",
                DatasetSplit::Training,
                "proj-a",
                "lin-t2",
                "gen-train",
                "grader-train",
            ),
            candidate(
                "case-dev-1",
                DatasetSplit::Development,
                "proj-b",
                "lin-d1",
                "gen-dev",
                "grader-dev",
            ),
            candidate(
                "case-sealed-1",
                DatasetSplit::SealedFinal,
                "proj-c",
                "lin-s1",
                "gen-sealed",
                "grader-sealed",
            ),
        ]
    }

    #[test]
    fn ac1_deterministic_manifest_rebuild_and_strict_split_separation() {
        let redactor = Redactor::new();
        let candidates_a = base_three_split_candidates();
        // Reverse order + reordered JSON object keys in surfaces must produce identical output.
        let mut candidates_b = candidates_a.clone();
        candidates_b.reverse();
        candidates_b[0].surfaces.source_payload = json!({
            "files": {"src/lib.rs": "pub fn ok() -> bool { true }"},
            "task": "Fix bug in case-sealed-1"
        });

        let req_a = DatasetFreezeRequest {
            dataset_id: id("dataset-dw473-v1"),
            destination: DatasetDestination::LocalTraining,
            external_training_approval: None,
            public_distribution_approval: None,
            enforce_project_disjoint_splits: true,
            allowed_projects: None,
            refusal_policy: RefusalPolicy::FailClosed,
            candidates: candidates_a,
        };
        let req_b = DatasetFreezeRequest {
            candidates: candidates_b,
            ..req_a.clone()
        };

        let frozen_a = freeze_training_dataset(&req_a, &redactor).expect("freeze a");
        let frozen_b = freeze_training_dataset(&req_b, &redactor).expect("freeze b");

        assert_eq!(
            frozen_a.manifest.schema_version,
            TRAINING_DATASET_SCHEMA_VERSION
        );
        assert_eq!(frozen_a.manifest, frozen_b.manifest);
        assert_eq!(
            frozen_a.manifest.manifest_digest,
            frozen_b.manifest.manifest_digest
        );
        assert_eq!(
            frozen_a.manifest.canonical_json().unwrap(),
            frozen_b.manifest.canonical_json().unwrap()
        );
        assert_eq!(
            frozen_a.training_export.export_digest,
            frozen_b.training_export.export_digest
        );
        assert_eq!(
            frozen_a.development_export.export_digest,
            frozen_b.development_export.export_digest
        );

        // Verify digest integrity checks pass.
        frozen_a.manifest.verify_digest().expect("manifest valid");
        frozen_a
            .training_export
            .verify_digest()
            .expect("training export valid");
        frozen_a
            .development_export
            .verify_digest()
            .expect("dev export valid");

        // Verify split counts, grader inventories, and sealed_final isolation.
        assert_eq!(frozen_a.manifest.splits.training.cases.len(), 2);
        assert_eq!(frozen_a.manifest.splits.training.graders.len(), 1);
        assert_eq!(
            frozen_a.manifest.splits.training.graders[0].case_ids,
            vec![id("case-train-1"), id("case-train-2")]
        );
        assert!(!frozen_a.manifest.splits.training.sealed);

        assert_eq!(frozen_a.manifest.splits.development.cases.len(), 1);
        assert_eq!(frozen_a.manifest.splits.development.graders.len(), 1);
        assert!(!frozen_a.manifest.splits.development.sealed);

        assert_eq!(frozen_a.manifest.splits.sealed_final.cases.len(), 1);
        assert_eq!(frozen_a.manifest.splits.sealed_final.graders.len(), 1);
        assert!(frozen_a.manifest.splits.sealed_final.sealed);

        // SealedFinal cannot be exported into training bundles.
        assert_eq!(
            frozen_a.export_split(DatasetSplit::SealedFinal),
            Err(TrainingDatasetError::SealedSplitExportRefused)
        );
        assert!(frozen_a.export_split(DatasetSplit::Training).is_ok());
        assert!(frozen_a.export_split(DatasetSplit::Development).is_ok());
    }

    #[test]
    fn ac2_refuses_cross_split_lineage_genealogy_project_case_and_grader_overlap() {
        let redactor = Redactor::new();

        // 1. Direct lineage_id / genealogy_group crossing splits.
        let mut c_lineage = base_three_split_candidates();
        c_lineage[2].lineage.genealogy_group = c_lineage[0].lineage.genealogy_group.clone();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-lineage-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::QuarantineIneligible,
                candidates: c_lineage,
            },
            &redactor,
        )
        .expect_err("must refuse genealogy overlap even in quarantine mode");
        match err {
            TrainingDatasetError::Refused { reasons, audit } => {
                assert!(reasons.contains(&ExclusionReason::CrossSplitLineageOverlap));
                assert!(audit.refused);
            }
            other => panic!("unexpected error: {other:?}"),
        }

        // 2. Transitive parent_task_id chain crossing training -> sealed_final.
        let mut c_chain = base_three_split_candidates();
        c_chain[1].lineage.parent_task_id = Some(c_chain[0].lineage.task_id.clone());
        c_chain[3].lineage.parent_task_id = Some(c_chain[1].lineage.task_id.clone());
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-transitive-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_chain,
            },
            &redactor,
        )
        .expect_err("must refuse transitive parent chain crossing splits");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::CrossSplitLineageOverlap)
        ));

        // 3. Project-lineage group crossing splits.
        let mut c_plg = base_three_split_candidates();
        c_plg[3].lineage.project_lineage_group = c_plg[0].lineage.project_lineage_group.clone();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-plg-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_plg,
            },
            &redactor,
        )
        .expect_err("must refuse project lineage group crossing splits");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::CrossSplitLineageOverlap)
        ));

        // 4. Same project crossing splits when enforce_project_disjoint_splits = true.
        let mut c_proj = base_three_split_candidates();
        c_proj[2].lineage.project_id = c_proj[0].lineage.project_id.clone();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-proj-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: true,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_proj,
            },
            &redactor,
        )
        .expect_err("must refuse same project crossing splits when enforced");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::CrossSplitLineageOverlap)
        ));

        // 5. Same grader crossing splits (training vs development).
        let mut c_grader = base_three_split_candidates();
        c_grader[2].identities.grader_digest = c_grader[0].identities.grader_digest.clone();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-grader-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_grader,
            },
            &redactor,
        )
        .expect_err("must refuse shared grader digest across splits");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::CrossSplitGraderOverlap)
        ));

        // 6. Same case identity crossing splits.
        let mut c_case = base_three_split_candidates();
        c_case[3].identities.case_identity = c_case[0].identities.case_identity.clone();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-case-overlap"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_case,
            },
            &redactor,
        )
        .expect_err("must refuse same case identity crossing splits");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::CrossSplitCaseOverlap)
        ));
    }

    #[test]
    fn ac2_refuses_unapproved_source_derived_and_destination_data() {
        let redactor = Redactor::new();

        // Unapproved resolved prompts (source data).
        let mut c_source = base_three_split_candidates();
        c_source[0].permissions.resolved_prompts.training = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-unapproved-source"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_source,
            },
            &redactor,
        )
        .expect_err("must refuse unapproved resolved prompts");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedSourceData)
        ));

        // Unapproved derived artifacts (retention denied).
        let mut c_derived = base_three_split_candidates();
        c_derived[0].permissions.derived_artifacts.retention = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-unapproved-derived"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_derived,
            },
            &redactor,
        )
        .expect_err("must refuse unapproved derived artifacts");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedDerivedData)
        ));

        // Unapproved rewards (collection denied).
        let mut c_rewards = base_three_split_candidates();
        c_rewards[0].permissions.rewards.collection = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-unapproved-rewards"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_rewards,
            },
            &redactor,
        )
        .expect_err("must refuse unapproved rewards");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedDerivedData)
        ));

        // Unapproved destination on candidate.
        let mut c_dest = base_three_split_candidates();
        c_dest[0].permissions.allowed_destinations.clear();
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-unapproved-dest"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: c_dest,
            },
            &redactor,
        )
        .expect_err("must refuse unapproved destination");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedDestination)
        ));
    }

    #[test]
    fn ac3_enforces_separate_explicit_approval_for_external_and_public_destinations() {
        let redactor = Redactor::new();

        // Local training permission does NOT authorize ExternalTraining.
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-ext-unapproved"),
                destination: DatasetDestination::ExternalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: base_three_split_candidates(),
            },
            &redactor,
        )
        .expect_err("external training must fail without explicit approval");
        assert!(matches!(
            err,
            TrainingDatasetError::ExternalUseUnapproved { .. }
        ));

        // External approval alone does NOT authorize PublicDistribution.
        let mut ext_approved_cases = base_three_split_candidates();
        let ext_app = approval(
            DatasetDestination::ExternalTraining,
            "partner-cluster://gpu-pool-1",
        );
        for c in &mut ext_approved_cases {
            c.permissions
                .allowed_destinations
                .insert(DatasetDestination::ExternalTraining);
            c.permissions.external_training_approval = Some(ext_app.clone());
        }
        // ExternalTraining succeeds when both dataset and cases carry explicit external approval.
        let ext_frozen = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-ext-approved"),
                destination: DatasetDestination::ExternalTraining,
                external_training_approval: Some(ext_app.clone()),
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: ext_approved_cases.clone(),
            },
            &redactor,
        )
        .expect("explicitly approved external training must succeed");
        assert_eq!(
            ext_frozen.manifest.destination,
            DatasetDestination::ExternalTraining
        );
        assert!(ext_frozen.manifest.external_training_approval.is_some());
        assert!(ext_frozen.manifest.public_distribution_approval.is_none());

        // Attempting PublicDistribution with only external approval MUST fail.
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-pub-unapproved"),
                destination: DatasetDestination::PublicDistribution,
                external_training_approval: Some(ext_app.clone()),
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: ext_approved_cases.clone(),
            },
            &redactor,
        )
        .expect_err("public distribution must fail without separate public approval");
        assert!(matches!(
            err,
            TrainingDatasetError::PublicDistributionUnapproved { .. }
        ));

        // Granting explicit PublicDistribution approval succeeds.
        let pub_app = approval(
            DatasetDestination::PublicDistribution,
            "public-benchmark-release-2026",
        );
        let mut pub_cases = ext_approved_cases;
        for c in &mut pub_cases {
            c.permissions
                .allowed_destinations
                .insert(DatasetDestination::PublicDistribution);
            c.permissions.public_distribution_approval = Some(pub_app.clone());
        }
        let pub_frozen = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-pub-approved"),
                destination: DatasetDestination::PublicDistribution,
                external_training_approval: None,
                public_distribution_approval: Some(pub_app),
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: pub_cases,
            },
            &redactor,
        )
        .expect("explicitly approved public distribution must succeed");
        assert_eq!(
            pub_frozen.manifest.destination,
            DatasetDestination::PublicDistribution
        );
        assert!(pub_frozen.manifest.public_distribution_approval.is_some());
    }

    #[test]
    fn ac2_ac3_quarantines_denied_project_and_seeded_secrets_with_zero_leakage() {
        let seeded_custom_secret = "DW_SEEDED_CANARY_SECRET_99887766";
        let credential_shaped_secret = "ghp_0123456789abcdefghijklmnopqrstuvwxyz";
        let denied_project_marker = "CONFIDENTIAL_DENIED_PROJECT_OUTPUT_DO_NOT_EXPORT";

        let mut redactor = Redactor::new();
        redactor.register(seeded_custom_secret);

        let mut candidates = base_three_split_candidates();

        // Add a denied-project candidate carrying sensitive private project output.
        let mut denied_case = candidate(
            "case-denied-proj",
            DatasetSplit::Training,
            "proj-denied",
            "lin-denied",
            "gen-denied",
            "grader-denied",
        );
        denied_case.permissions.project_approved = false;
        denied_case.surfaces.broker_output = Some(json!({
            "output": denied_project_marker
        }));
        candidates.push(denied_case);

        // Add a candidate with a seeded custom secret in resolved_prompts and credential-shaped token in derived_artifacts.
        let mut secret_case = candidate(
            "case-seeded-secret",
            DatasetSplit::Training,
            "proj-a",
            "lin-secret",
            "gen-secret",
            "grader-secret",
        );
        secret_case.surfaces.resolved_prompts = Some(json!({
            "prompt": format!("use key {seeded_custom_secret} to connect")
        }));
        secret_case.surfaces.derived_artifacts = Some(json!({
            "trace": format!("curl -H 'Authorization: Bearer {credential_shaped_secret}'")
        }));
        candidates.push(secret_case);

        // Quarantine mode excludes both bad cases, records sanitized reasons + digests, and leaks zero bytes.
        let frozen = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-quarantine-audit"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::QuarantineIneligible,
                candidates: candidates.clone(),
            },
            &redactor,
        )
        .expect("quarantine mode should freeze clean cases and audit bad ones");

        assert_eq!(frozen.manifest.splits.training.cases.len(), 2);
        assert!(
            frozen
                .manifest
                .exclusions
                .iter()
                .any(|e| e.case_id == id("case-denied-proj")
                    && e.reason == ExclusionReason::DeniedProjectAccess
                    && e.rejected_content_digest.is_some())
        );
        assert!(
            frozen
                .manifest
                .exclusions
                .iter()
                .any(|e| e.case_id == id("case-seeded-secret")
                    && e.reason == ExclusionReason::SecretDetected
                    && e.surface == "resolved_prompts"
                    && e.rejected_content_digest.is_some())
        );
        assert!(
            frozen
                .manifest
                .exclusions
                .iter()
                .any(|e| e.case_id == id("case-seeded-secret")
                    && e.reason == ExclusionReason::SecretDetected
                    && e.surface == "derived_artifacts"
                    && e.rejected_content_digest.is_some())
        );

        // Zero leakage check across manifest, both exports, and quarantine audit.
        for serialized in [
            frozen.manifest.canonical_json().unwrap(),
            frozen.training_export.canonical_json().unwrap(),
            frozen.development_export.canonical_json().unwrap(),
            frozen.quarantine_audit.canonical_json().unwrap(),
        ] {
            assert!(!serialized.contains(seeded_custom_secret));
            assert!(!serialized.contains(credential_shaped_secret));
            assert!(!serialized.contains(denied_project_marker));
        }

        // FailClosed mode refuses outright while still carrying sanitized audit with zero leakage.
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-fail-closed-negative"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates,
            },
            &redactor,
        )
        .expect_err("fail-closed mode must refuse denied project and secret cases");
        let audit_json = err
            .quarantine_audit()
            .expect("refusal carries sanitized audit")
            .canonical_json()
            .unwrap();
        assert!(!audit_json.contains(seeded_custom_secret));
        assert!(!audit_json.contains(credential_shaped_secret));
        assert!(!audit_json.contains(denied_project_marker));
    }

    #[test]
    fn dwf23_e1_all_surface_permissions_mismatched_approvals_and_tamper_detection() {
        let redactor = Redactor::new();

        // Check every remaining surface permission gate individually.
        let mut cases = base_three_split_candidates();
        cases[0].permissions.source_data.collection = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-perm-source"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: cases,
            },
            &redactor,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedSourceData)
        ));

        let mut cases = base_three_split_candidates();
        cases[0].permissions.fixture_provenance.retention = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-perm-provenance"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: cases,
            },
            &redactor,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedSourceData)
        ));

        let mut cases = base_three_split_candidates();
        cases[0].permissions.broker_output.training = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-perm-broker"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: cases,
            },
            &redactor,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedSourceData)
        ));

        let mut cases = base_three_split_candidates();
        cases[0].permissions.sampled_tokens.training = false;
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-perm-tokens"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: cases,
            },
            &redactor,
        )
        .unwrap_err();
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::UnapprovedDerivedData)
        ));

        // Mismatched destination inside ExplicitDestinationApproval or blank target must fail.
        let bad_approval = approval(DatasetDestination::LocalTraining, "external-target");
        assert!(matches!(
            freeze_training_dataset(
                &DatasetFreezeRequest {
                    dataset_id: id("ds-bad-ext-approval"),
                    destination: DatasetDestination::ExternalTraining,
                    external_training_approval: Some(bad_approval),
                    public_distribution_approval: None,
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: base_three_split_candidates(),
                },
                &redactor,
            ),
            Err(TrainingDatasetError::ExternalUseUnapproved { .. })
        ));
        let empty_target = approval(DatasetDestination::PublicDistribution, "   ");
        assert!(matches!(
            freeze_training_dataset(
                &DatasetFreezeRequest {
                    dataset_id: id("ds-empty-pub-target"),
                    destination: DatasetDestination::PublicDistribution,
                    external_training_approval: None,
                    public_distribution_approval: Some(empty_target),
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: base_three_split_candidates(),
                },
                &redactor,
            ),
            Err(TrainingDatasetError::PublicDistributionUnapproved { .. })
        ));

        // Tampering with a frozen manifest or export must fail verify_digest().
        let frozen = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-tamper-check"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: base_three_split_candidates(),
            },
            &redactor,
        )
        .unwrap();
        let mut tampered_manifest = frozen.manifest.clone();
        tampered_manifest.splits.sealed_final.sealed = false;
        assert!(matches!(
            tampered_manifest.verify_digest(),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));
        let mut tampered_export = frozen.training_export.clone();
        tampered_export.cases.clear();
        assert!(matches!(
            tampered_export.verify_digest(),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));
    }

    #[test]
    fn review_f3_candidate_external_and_public_approval_must_match_target_and_policy() {
        let redactor = Redactor::new();

        // ExternalTraining: candidate target_identifier mismatch must be refused.
        let req_ext = approval(
            DatasetDestination::ExternalTraining,
            "partner-cluster://pool-a",
        );
        let mut wrong_ext_target = req_ext.clone();
        wrong_ext_target.target_identifier = "partner-cluster://pool-b".into();
        let mut ext_cases = base_three_split_candidates();
        for c in &mut ext_cases {
            c.permissions
                .allowed_destinations
                .insert(DatasetDestination::ExternalTraining);
            c.permissions.external_training_approval = Some(req_ext.clone());
        }
        ext_cases[0].permissions.external_training_approval = Some(wrong_ext_target);
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-ext-target-mismatch"),
                destination: DatasetDestination::ExternalTraining,
                external_training_approval: Some(req_ext.clone()),
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: ext_cases,
            },
            &redactor,
        )
        .expect_err("mismatched external target_identifier must be refused");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::ExternalUseUnapproved)
        ));

        // ExternalTraining: candidate policy_digest mismatch must be refused.
        let mut wrong_ext_policy = req_ext.clone();
        wrong_ext_policy.policy_digest = digest("different-policy-v2");
        let mut ext_cases = base_three_split_candidates();
        for c in &mut ext_cases {
            c.permissions
                .allowed_destinations
                .insert(DatasetDestination::ExternalTraining);
            c.permissions.external_training_approval = Some(req_ext.clone());
        }
        ext_cases[1].permissions.external_training_approval = Some(wrong_ext_policy);
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-ext-policy-mismatch"),
                destination: DatasetDestination::ExternalTraining,
                external_training_approval: Some(req_ext),
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: ext_cases,
            },
            &redactor,
        )
        .expect_err("mismatched external policy_digest must be refused");
        assert!(matches!(
            err,
            TrainingDatasetError::Refused { ref reasons, .. }
            if reasons.contains(&ExclusionReason::ExternalUseUnapproved)
        ));

        // PublicDistribution: mismatched target_identifier & policy_digest must be refused.
        let req_pub = approval(
            DatasetDestination::PublicDistribution,
            "public-release://v1",
        );
        for (tag, mut bad_pub) in [
            ("target", {
                let mut a = req_pub.clone();
                a.target_identifier = "public-release://v2".into();
                a
            }),
            ("policy", {
                let mut a = req_pub.clone();
                a.policy_digest = digest("different-public-policy");
                a
            }),
        ] {
            bad_pub.approval_id = id(&format!("approval-{tag}"));
            let mut pub_cases = base_three_split_candidates();
            for c in &mut pub_cases {
                c.permissions
                    .allowed_destinations
                    .insert(DatasetDestination::PublicDistribution);
                c.permissions.public_distribution_approval = Some(req_pub.clone());
            }
            pub_cases[0].permissions.public_distribution_approval = Some(bad_pub);
            let err = freeze_training_dataset(
                &DatasetFreezeRequest {
                    dataset_id: id(&format!("ds-pub-{tag}-mismatch")),
                    destination: DatasetDestination::PublicDistribution,
                    external_training_approval: None,
                    public_distribution_approval: Some(req_pub.clone()),
                    enforce_project_disjoint_splits: false,
                    allowed_projects: None,
                    refusal_policy: RefusalPolicy::FailClosed,
                    candidates: pub_cases,
                },
                &redactor,
            )
            .expect_err("mismatched public approval must be refused");
            assert!(matches!(
                err,
                TrainingDatasetError::Refused { ref reasons, .. }
                if reasons.contains(&ExclusionReason::PublicDistributionUnapproved)
            ));
        }
    }

    #[test]
    fn review_f4_detects_json_key_seeded_secrets_including_sealed_final_and_approval_ids() {
        let key_secret = "DW_JSON_KEY_SECRET_473";
        let approval_secret = "DW_APPROVAL_SECRET_473";
        let mut redactor = Redactor::new();
        redactor.register(key_secret);
        redactor.register(approval_secret);

        // 1. Seeded secret placed in a JSON object KEY on a sealed_final candidate under QuarantineIneligible.
        let mut candidates = base_three_split_candidates();
        let mut map = serde_json::Map::new();
        map.insert(key_secret.to_owned(), json!("harmless-value"));
        candidates[3].surfaces.source_payload = json!({
            "nested": [Value::Object(map)]
        });
        let frozen = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-json-key-secret"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::QuarantineIneligible,
                candidates,
            },
            &redactor,
        )
        .expect("quarantine mode should exclude sealed_final candidate carrying JSON-key secret");
        assert_eq!(frozen.manifest.splits.sealed_final.cases.len(), 0);
        assert!(frozen.manifest.exclusions.iter().any(|e| {
            e.case_id == id("case-sealed-1")
                && e.reason == ExclusionReason::SecretDetected
                && e.surface == "source_payload"
        }));
        for out in [
            frozen.manifest.canonical_json().unwrap(),
            frozen.training_export.canonical_json().unwrap(),
            frozen.development_export.canonical_json().unwrap(),
            frozen.quarantine_audit.canonical_json().unwrap(),
        ] {
            assert!(!out.contains(key_secret));
        }

        // 2. Secret in candidate approval_id is caught (even under LocalTraining & QuarantineIneligible).
        let mut cases_app_id = base_three_split_candidates();
        let mut bad_app_id = approval(DatasetDestination::ExternalTraining, "cluster://a");
        bad_app_id.approval_id = id(approval_secret);
        cases_app_id[0].permissions.external_training_approval = Some(bad_app_id);
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-secret-approval-id"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::QuarantineIneligible,
                candidates: cases_app_id,
            },
            &redactor,
        )
        .expect_err("secret in approval_id must fail closed");
        assert_eq!(err, TrainingDatasetError::RedactionInvariantViolated);

        // 3. Secret in candidate approver is caught.
        let mut cases_approver = base_three_split_candidates();
        let mut bad_approver = approval(DatasetDestination::PublicDistribution, "public://a");
        bad_approver.approver = ActorId(id(approval_secret));
        cases_approver[0].permissions.public_distribution_approval = Some(bad_approver);
        let err = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-secret-approver"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::QuarantineIneligible,
                candidates: cases_approver,
            },
            &redactor,
        )
        .expect_err("secret in approver must fail closed");
        assert_eq!(err, TrainingDatasetError::RedactionInvariantViolated);
    }

    #[test]
    fn review_f7_cross_component_and_per_case_surface_verification() {
        let redactor = Redactor::new();
        let frozen_a = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-f7-a"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: base_three_split_candidates(),
            },
            &redactor,
        )
        .unwrap();
        let frozen_b = freeze_training_dataset(
            &DatasetFreezeRequest {
                dataset_id: id("ds-f7-b"),
                destination: DatasetDestination::LocalTraining,
                external_training_approval: None,
                public_distribution_approval: None,
                enforce_project_disjoint_splits: false,
                allowed_projects: None,
                refusal_policy: RefusalPolicy::FailClosed,
                candidates: base_three_split_candidates(),
            },
            &redactor,
        )
        .unwrap();

        verify_frozen_dataset_consistency(&frozen_a).expect("valid frozen dataset passes");

        // 1. Tampered surface payload with recomputed export_digest must fail TrainingSplitExport::verify_digest.
        let mut forged_export = frozen_a.training_export.clone();
        forged_export.cases[0].surfaces.source_payload = json!({"task": "TAMPERED"});
        let body = SplitExportBody {
            schema_version: &forged_export.schema_version,
            dataset_id: &forged_export.dataset_id,
            manifest_digest: &forged_export.manifest_digest,
            destination: forged_export.destination,
            split: forged_export.split,
            cases: &forged_export.cases,
            graders: &forged_export.graders,
        };
        forged_export.export_digest = canonical_struct_digest(&body).unwrap();
        assert!(matches!(
            forged_export.verify_digest(),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));

        // 2. Swapped training/development exports fail consistency.
        let mut swapped = frozen_a.clone();
        swapped.training_export = frozen_a.development_export.clone();
        assert!(matches!(
            verify_frozen_dataset_consistency(&swapped),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));

        // 3. Mismatched dataset_id / manifest_digest from another dataset fails consistency.
        let mut cross_ds = frozen_a.clone();
        cross_ds.training_export = frozen_b.training_export.clone();
        assert!(matches!(
            verify_frozen_dataset_consistency(&cross_ds),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));

        // 4. Refused quarantine audit attached to frozen dataset fails consistency.
        let mut refused_audit = frozen_a.clone();
        refused_audit.quarantine_audit = QuarantineAuditRecord::new(
            frozen_a.manifest.dataset_id.clone(),
            frozen_a.manifest.destination,
            true,
            vec![],
        )
        .unwrap();
        assert!(matches!(
            verify_frozen_dataset_consistency(&refused_audit),
            Err(TrainingDatasetError::IntegrityViolation(_))
        ));
    }
}
