//! Paired sealed-split comparison of a frozen base model and a frozen candidate adapter
//! on DevWorks harness cases (DW-477 / DW-F23 E5).
//!
//! Guarantees:
//! - **Sealed-only enforcement**: unconditionally refuses `DatasetSplit::Training` and
//!   `DatasetSplit::Development` in preregistrations and arm observations, emitting sanitized
//!   content-addressed refusal audits.
//! - **Frozen symmetric arms**: refuses mutable weights, identical arms, and any execution
//!   asymmetry (tools, turn/token/wall-time budgets, thinking mode, role peers, sampling
//!   parameters, or prespecified infrastructure retry caps).
//! - **Preregistered analysis & single-use sealed splits**: binds a canonical RFC 8785 (JCS)
//!   SHA-256 `preregistration_digest` before scoring, checks the durable spent-sealed-split
//!   ledger in `eval_evidence`, and refuses retuned candidates attempting to reuse an already
//!   spent sealed split manifest digest (requiring a fresh sealed split digest instead).
//! - **Exact task-lineage & seed pairing**: matches every planned sealed case 1:1 across base
//!   and adapter arms by `(case_id, case_identity, lineage_id)` and exact matched seed sets.
//! - **Model budget exhaustion vs infrastructure loss**: counts `ModelBudgetExhausted` as a real
//!   model failure inside the evaluable denominator, while tracking `InfrastructureUnavailable`
//!   separately in the `unavailable` denominator with symmetric retry-cap enforcement.
//! - **Deterministic uncertainty intervals & qualification gates**: computes deterministic
//!   Wilson score intervals for arm rates and seeded paired-bootstrap percentile intervals (with
//!   degenerate zero-variance Wilson continuity guard) for paired deltas across correctness,
//!   per-workflow subgroups, broker refusals, early completion, and separately measured
//!   efficiency (wall time, total tokens, turns used).
//! - **Cross-build & externally-merged parity gate**: binds precise base/adapter/build/runtime/
//!   split/harness digests and forces `NonQualifying` (`MissingOrFailedBuildParity`) whenever
//!   the evaluated build differs from the offered native build or uses an externally merged
//!   checkpoint without valid in-band parity evidence.

use crate::{
    authority::redact::Redactor,
    fingerprint::canonical_digest,
    jcs,
    ports::storage::{
        ACTIVE, ARCHIVED, DELETED, EvalEvidence, EvalRead, ProjectFilter, ProjectPosition,
        ProjectRead, ReadSnapshot, StorageError, WriteTransaction,
    },
    protocol::{Id, ProjectId, Revision, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub use super::rollout_capture::{
    BaseModelFamily, DatasetSplit, is_valid_digest_ref, is_valid_sha256_hex, sha256_digest_ref,
};
pub use super::task_qualification::{InfraErrorClass, TrialOutcome, TrialOutcomeKind};
use super::training_pilot::{PilotProvenanceManifest, assert_redaction_clean};

/// Schema version for preregistered sealed comparison specifications.
pub const SEALED_COMPARISON_PREREGISTRATION_SCHEMA_VERSION: &str =
    "devworks.sealed_comparison_preregistration.v1";
/// Schema version for sealed comparison decision reports.
pub const SEALED_COMPARISON_REPORT_SCHEMA_VERSION: &str = "devworks.sealed_comparison_report.v1";
/// Schema version for spent-sealed-split ledger entries preventing retuned reuse.
pub const SEALED_COMPARISON_SPENT_SPLIT_SCHEMA_VERSION: &str =
    "devworks.sealed_comparison_spent_split.v1";
/// Schema version for sanitized sealed comparison refusal audits.
pub const SEALED_COMPARISON_REFUSAL_SCHEMA_VERSION: &str = "devworks.sealed_comparison_refusal.v1";

/// Storage key under `eval_evidence` for the preregistered analysis plan.
pub const SEALED_COMPARISON_PREREGISTRATION_EVIDENCE_KEY: &str =
    "sealed_comparison/preregistration";
/// Storage key under `eval_evidence` for the sealed comparison decision report.
pub const SEALED_COMPARISON_REPORT_EVIDENCE_KEY: &str = "sealed_comparison/report";
/// Storage key prefix under `eval_evidence` for the spent-sealed-split ledger.
pub const SEALED_COMPARISON_SPENT_SPLIT_EVIDENCE_PREFIX: &str = "sealed_comparison/spent_split";
/// Fixed ledger `run_id` under `eval_evidence` storing one immutable row per spent sealed split.
pub const SEALED_COMPARISON_SPENT_SPLIT_LEDGER_RUN_ID: &str =
    "sealed-comparison-spent-split-ledger";
/// Storage key prefix under `eval_evidence` for content-addressed refusal audits.
pub const SEALED_COMPARISON_REFUSAL_EVIDENCE_PREFIX: &str = "sealed_comparison/refusal";

const MAX_SHORT_LABEL_BYTES: usize = 256;
const MAX_REASON_BYTES: usize = 512;
const MAX_TOOLS_PER_ARM: usize = 256;
const MAX_ROLE_PEERS: usize = 64;
const MAX_PLANNED_CASES: usize = 4_096;
const MAX_SEEDS_PER_CASE: usize = 64;
const MIN_BOOTSTRAP_RESAMPLES: u32 = 100;
const MAX_BOOTSTRAP_RESAMPLES: u32 = 50_000;

/// Fixed `Id` used as `run_id` for the spent-sealed-split ledger in `eval_evidence`.
pub fn spent_split_ledger_run_id() -> Id {
    Id::try_from(SEALED_COMPARISON_SPENT_SPLIT_LEDGER_RUN_ID.to_owned())
        .expect("static spent-split ledger run_id is a valid Id")
}

/// Content-addressed `eval_evidence` key for a spent sealed split manifest digest.
pub fn spent_split_evidence_key(
    sealed_split_manifest_digest: &str,
) -> Result<String, SealedComparisonError> {
    let hex = extract_digest_hex(sealed_split_manifest_digest).ok_or_else(|| {
        SealedComparisonError::InvalidDigest {
            field: "sealed_split_manifest_digest".into(),
            value: sealed_split_manifest_digest.to_owned(),
        }
    })?;
    Ok(format!(
        "{SEALED_COMPARISON_SPENT_SPLIT_EVIDENCE_PREFIX}/{hex}"
    ))
}

/// Content-addressed `eval_evidence` key for a sealed comparison refusal audit.
pub fn sealed_comparison_refusal_evidence_key(audit_digest: &Digest) -> String {
    format!(
        "{SEALED_COMPARISON_REFUSAL_EVIDENCE_PREFIX}/{}",
        audit_digest.as_str()
    )
}

fn extract_digest_hex(value: &str) -> Option<&str> {
    if let Some(hex) = value.strip_prefix("sha256:") {
        is_valid_sha256_hex(hex).then_some(hex)
    } else if is_valid_sha256_hex(value) {
        Some(value)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Error taxonomy
// ---------------------------------------------------------------------------

/// Fail-closed validation, refusal, symmetry, pairing, and integrity errors for DW-477.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealedComparisonError {
    UnsupportedSchemaVersion {
        expected: String,
        found: String,
    },
    MissingRequiredField(String),
    InvalidField {
        field: String,
        reason: String,
    },
    InvalidDigest {
        field: String,
        value: String,
    },
    NonSealedSplitForbidden {
        split: DatasetSplit,
        context: String,
    },
    ArmNotFrozen {
        arm: ComparisonArmKind,
    },
    ArmKindMismatch {
        expected: ComparisonArmKind,
        found: ComparisonArmKind,
    },
    IdenticalArms,
    ArmAsymmetry {
        mismatches: Vec<String>,
    },
    PreregistrationDigestMismatch {
        expected: String,
        found: String,
    },
    SealedSplitAlreadySpent {
        sealed_split_manifest_digest: String,
        prior_comparison_id: Option<String>,
        prior_preregistration_digest: Option<String>,
        prior_adapter_digest: Option<String>,
    },
    UnpairedOrMismatchedLineage {
        detail: String,
    },
    SeedOrAttemptMismatch {
        case_id: String,
        detail: String,
    },
    DuplicateCaseOrSeed {
        detail: String,
    },
    RetryCapExceeded {
        arm: ComparisonArmKind,
        case_id: String,
        seed: u64,
        retries_used: u8,
        max_infra_retries: u8,
    },
    ContaminatedTrialDetected {
        arm: ComparisonArmKind,
        case_id: String,
        seed: u64,
    },
    SecretDetected,
    CanonicalizationFailed(String),
    IntegrityViolation(String),
}

impl SealedComparisonError {
    /// Stable machine-readable refusal reason code for persisted refusal audits.
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
            Self::MissingRequiredField(_) => "missing_required_field",
            Self::InvalidField { .. } => "invalid_field",
            Self::InvalidDigest { .. } => "invalid_digest",
            Self::NonSealedSplitForbidden { .. } => "non_sealed_split_forbidden",
            Self::ArmNotFrozen { .. } => "arm_not_frozen",
            Self::ArmKindMismatch { .. } => "arm_kind_mismatch",
            Self::IdenticalArms => "identical_arms",
            Self::ArmAsymmetry { .. } => "arm_asymmetry",
            Self::PreregistrationDigestMismatch { .. } => "preregistration_digest_mismatch",
            Self::SealedSplitAlreadySpent { .. } => "sealed_split_already_spent",
            Self::UnpairedOrMismatchedLineage { .. } => "unpaired_or_mismatched_lineage",
            Self::SeedOrAttemptMismatch { .. } => "seed_or_attempt_mismatch",
            Self::DuplicateCaseOrSeed { .. } => "duplicate_case_or_seed",
            Self::RetryCapExceeded { .. } => "retry_cap_exceeded",
            Self::ContaminatedTrialDetected { .. } => "contaminated_trial_detected",
            Self::SecretDetected => "secret_detected",
            Self::CanonicalizationFailed(_) => "canonicalization_failed",
            Self::IntegrityViolation(_) => "integrity_violation",
        }
    }
}

impl fmt::Display for SealedComparisonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchemaVersion { expected, found } => {
                write!(
                    f,
                    "unsupported schema version `{found}` (expected `{expected}`)"
                )
            }
            Self::MissingRequiredField(field) => write!(f, "missing required field `{field}`"),
            Self::InvalidField { field, reason } => write!(f, "invalid field `{field}`: {reason}"),
            Self::InvalidDigest { field, value } => {
                write!(f, "invalid SHA-256 digest in `{field}`: `{value}`")
            }
            Self::NonSealedSplitForbidden { split, context } => write!(
                f,
                "sealed comparison requires `sealed_final` split, found `{}` in {context}",
                split.as_str()
            ),
            Self::ArmNotFrozen { arm } => {
                write!(
                    f,
                    "comparison arm `{}` must be frozen (immutable)",
                    arm.as_str()
                )
            }
            Self::ArmKindMismatch { expected, found } => write!(
                f,
                "arm kind mismatch: expected `{}`, found `{}`",
                expected.as_str(),
                found.as_str()
            ),
            Self::IdenticalArms => {
                write!(
                    f,
                    "base and adapter arms reference the exact same checkpoint digest"
                )
            }
            Self::ArmAsymmetry { mismatches } => {
                write!(f, "symmetric arm violation: {}", mismatches.join("; "))
            }
            Self::PreregistrationDigestMismatch { expected, found } => write!(
                f,
                "preregistration digest mismatch: expected `{expected}`, found `{found}`"
            ),
            Self::SealedSplitAlreadySpent {
                sealed_split_manifest_digest,
                prior_comparison_id,
                prior_preregistration_digest,
                prior_adapter_digest,
            } => match (
                prior_comparison_id,
                prior_preregistration_digest,
                prior_adapter_digest,
            ) {
                (Some(cmp_id), Some(prereg_digest), Some(adapter_digest)) => write!(
                    f,
                    "sealed split `{sealed_split_manifest_digest}` was already spent by comparison \
                     `{cmp_id}` (preregistration `{prereg_digest}`, adapter `{adapter_digest}`); \
                     retuned candidates require a fresh sealed split"
                ),
                _ => write!(
                    f,
                    "sealed split `{sealed_split_manifest_digest}` was already spent in another \
                     project scope; retuned candidates require a fresh sealed split"
                ),
            },
            Self::UnpairedOrMismatchedLineage { detail } => {
                write!(f, "unpaired or mismatched task lineage: {detail}")
            }
            Self::SeedOrAttemptMismatch { case_id, detail } => {
                write!(f, "seed/attempt mismatch on case `{case_id}`: {detail}")
            }
            Self::DuplicateCaseOrSeed { detail } => {
                write!(f, "duplicate case or seed detected: {detail}")
            }
            Self::RetryCapExceeded {
                arm,
                case_id,
                seed,
                retries_used,
                max_infra_retries,
            } => write!(
                f,
                "arm `{}` case `{case_id}` seed {seed} used {retries_used} infra retries \
                 exceeding symmetric cap {max_infra_retries}",
                arm.as_str()
            ),
            Self::ContaminatedTrialDetected { arm, case_id, seed } => write!(
                f,
                "contaminated trial detected in arm `{}` case `{case_id}` seed {seed}",
                arm.as_str()
            ),
            Self::SecretDetected => write!(f, "secret detected by redactor scan"),
            Self::CanonicalizationFailed(msg) => write!(f, "canonicalization failed: {msg}"),
            Self::IntegrityViolation(msg) => write!(f, "integrity violation: {msg}"),
        }
    }
}

impl std::error::Error for SealedComparisonError {}

// ---------------------------------------------------------------------------
// Bindings, build tiers, and parity contracts (AC3)
// ---------------------------------------------------------------------------

/// Build/quantization tier bound in sealed comparison reports and parity evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildQuantizationTier {
    Q4,
    Q8,
    Bf16,
}

impl BuildQuantizationTier {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Q4 => "q4",
            Self::Q8 => "q8",
            Self::Bf16 => "bf16",
        }
    }
}

/// Frozen base model provenance binding (AC3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BaseModelBinding {
    pub family: BaseModelFamily,
    pub repo_id: String,
    pub revision: String,
    /// Exact 64-char lowercase hex SHA-256 of the pinned base `config.json`.
    pub config_sha256: String,
}

impl BaseModelBinding {
    /// Construct a [`BaseModelBinding`] directly from a verified DW-476 [`PilotProvenanceManifest`].
    pub fn from_pilot_provenance(
        provenance: &PilotProvenanceManifest,
    ) -> Result<Self, SealedComparisonError> {
        provenance
            .verify_digest()
            .map_err(|e| SealedComparisonError::IntegrityViolation(e.to_string()))?;
        let binding = Self {
            family: provenance.model.base.family,
            repo_id: provenance.model.base.repo_id.clone(),
            revision: provenance.model.base.revision.clone(),
            config_sha256: provenance.model.base.config_sha256.clone(),
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        if self.family == BaseModelFamily::Glimmer
            && !super::training_pilot::is_glimmer_base(
                &self.repo_id,
                &self.revision,
                &self.config_sha256,
            )
        {
            return Err(SealedComparisonError::IntegrityViolation(
                "unrecognized Glimmer base".into(),
            ));
        }
        validate_bounded_str("base_model.repo_id", &self.repo_id, MAX_SHORT_LABEL_BYTES)?;
        validate_bounded_str("base_model.revision", &self.revision, MAX_SHORT_LABEL_BYTES)?;
        if !is_valid_sha256_hex(&self.config_sha256) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "base_model.config_sha256".into(),
                value: self.config_sha256.clone(),
            });
        }
        Ok(())
    }
}

/// Exact runtime build, quantization tier, and backend binding (AC3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeBuildBinding {
    pub quantization_tier: BuildQuantizationTier,
    pub runtime_tag: String,
    pub backend: String,
    /// True when evaluation ran against an externally merged standalone checkpoint instead of
    /// native adapter loading on the offered runtime.
    pub externally_merged: bool,
}

impl RuntimeBuildBinding {
    pub fn validate(&self, prefix: &str) -> Result<(), SealedComparisonError> {
        validate_bounded_str(
            &format!("{prefix}.runtime_tag"),
            &self.runtime_tag,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_bounded_str(
            &format!("{prefix}.backend"),
            &self.backend,
            MAX_SHORT_LABEL_BYTES,
        )?;
        Ok(())
    }
}

/// Exact candidate adapter digest and optional DW-476 pilot provenance binding (AC3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AdapterBinding {
    pub adapter_id: String,
    /// Exact `sha256:<64-hex>` digest of the frozen PEFT adapter artifact.
    pub adapter_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peft_config_digest: Option<String>,
    /// Optional `sha256:<64-hex>` digest of the DW-476 [`PilotProvenanceManifest`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pilot_provenance_digest: Option<String>,
}

impl AdapterBinding {
    /// Construct an [`AdapterBinding`] directly from a verified DW-476 [`PilotProvenanceManifest`].
    pub fn from_pilot_provenance(
        provenance: &PilotProvenanceManifest,
        adapter_id: impl Into<String>,
    ) -> Result<Self, SealedComparisonError> {
        provenance
            .verify_digest()
            .map_err(|e| SealedComparisonError::IntegrityViolation(e.to_string()))?;
        let receipt = provenance
            .model
            .selected_peft_receipt
            .as_ref()
            .ok_or_else(|| {
                SealedComparisonError::MissingRequiredField(
                    "pilot_provenance.model.selected_peft_receipt".into(),
                )
            })?;
        let peft_config_digest = if receipt.config_sha256.starts_with("sha256:") {
            receipt.config_sha256.clone()
        } else {
            format!("sha256:{}", receipt.config_sha256)
        };
        let binding = Self {
            adapter_id: adapter_id.into(),
            adapter_digest: receipt.adapter_digest.clone(),
            peft_config_digest: Some(peft_config_digest),
            pilot_provenance_digest: Some(provenance.provenance_digest.clone()),
        };
        binding.validate()?;
        Ok(binding)
    }

    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        validate_bounded_str(
            "adapter.adapter_id",
            &self.adapter_id,
            MAX_SHORT_LABEL_BYTES,
        )?;
        if !is_valid_digest_ref(&self.adapter_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "adapter.adapter_digest".into(),
                value: self.adapter_digest.clone(),
            });
        }
        if let Some(ref peft_cfg) = self.peft_config_digest
            && !is_valid_digest_ref(peft_cfg)
        {
            return Err(SealedComparisonError::InvalidDigest {
                field: "adapter.peft_config_digest".into(),
                value: peft_cfg.clone(),
            });
        }
        if let Some(ref prov) = self.pilot_provenance_digest
            && !is_valid_digest_ref(prov)
        {
            return Err(SealedComparisonError::InvalidDigest {
                field: "adapter.pilot_provenance_digest".into(),
                value: prov.clone(),
            });
        }
        Ok(())
    }
}

/// Complete provenance bindings anchored into the preregistration and decision report (AC3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedComparisonBindings {
    pub base_model: BaseModelBinding,
    pub adapter: AdapterBinding,
    /// Exact build/quantization/backend on which the sealed comparison executed.
    pub evaluated_build: RuntimeBuildBinding,
    /// Exact native build/quantization/backend offered for deployment.
    pub offered_build: RuntimeBuildBinding,
    /// Exact `sha256:<64-hex>` digest of the sealed evaluation split manifest.
    pub sealed_split_manifest_digest: String,
    /// Exact DevWorks harness revision (git commit or immutable version tag).
    pub harness_revision: String,
    pub suite_id: Id,
    pub suite_revision: Revision,
    pub grader_digest: Digest,
}

impl SealedComparisonBindings {
    /// Returns `true` whenever cross-build or externally-merged parity evidence is required before
    /// qualifying the adapter for `offered_build`.
    pub fn requires_build_parity(&self) -> bool {
        self.evaluated_build != self.offered_build || self.evaluated_build.externally_merged
    }

    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        self.base_model.validate()?;
        self.adapter.validate()?;
        self.evaluated_build.validate("bindings.evaluated_build")?;
        self.offered_build.validate("bindings.offered_build")?;
        if self.offered_build.externally_merged {
            return Err(SealedComparisonError::InvalidField {
                field: "bindings.offered_build.externally_merged".into(),
                reason: "offered native build cannot be marked externally_merged".into(),
            });
        }
        if !is_valid_digest_ref(&self.sealed_split_manifest_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "bindings.sealed_split_manifest_digest".into(),
                value: self.sealed_split_manifest_digest.clone(),
            });
        }
        validate_bounded_str(
            "bindings.harness_revision",
            &self.harness_revision,
            MAX_SHORT_LABEL_BYTES,
        )?;
        Ok(())
    }
}

/// Preregistered parity limits enforced whenever `evaluated_build != offered_build` or
/// `evaluated_build.externally_merged == true` (AC3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuildParityGateSpec {
    pub min_parity_samples: u32,
    pub max_pass_rate_delta: f64,
    pub max_output_divergence: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_logit_delta: Option<f64>,
}

impl BuildParityGateSpec {
    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        if self.min_parity_samples == 0 {
            return Err(SealedComparisonError::InvalidField {
                field: "parity_gate.min_parity_samples".into(),
                reason: "must be >= 1".into(),
            });
        }
        validate_unit_interval("parity_gate.max_pass_rate_delta", self.max_pass_rate_delta)?;
        validate_unit_interval(
            "parity_gate.max_output_divergence",
            self.max_output_divergence,
        )?;
        if let Some(max_logit) = self.max_logit_delta {
            validate_non_negative_finite("parity_gate.max_logit_delta", max_logit)?;
        }
        Ok(())
    }
}

/// Measured cross-build / externally-merged parity evidence on the exact offered native build (AC3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuildParityEvidence {
    pub offered_build: RuntimeBuildBinding,
    pub evaluated_build: RuntimeBuildBinding,
    pub base_model: BaseModelBinding,
    /// Exact `sha256:<64-hex>` digest of the frozen base checkpoint evaluated for parity.
    pub base_checkpoint_digest: String,
    pub adapter_digest: String,
    /// Exact DevWorks harness revision used for the parity run.
    pub harness_revision: String,
    /// Exact immutable grader digest used for the parity run.
    pub grader_digest: Digest,
    pub sample_count: u32,
    /// Absolute pass-rate delta between evaluated build and offered native build (`0.0..=1.0`).
    pub measured_pass_rate_delta: f64,
    /// Output/token divergence fraction between evaluated build and offered native build (`0.0..=1.0`).
    pub measured_output_divergence: f64,
    /// Optional measured maximum logit/logprob delta (`>= 0.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measured_max_logit_delta: Option<f64>,
    /// Content digest (`sha256:<64-hex>`) of the recorded parity probe artifact.
    pub parity_evidence_digest: String,
}

impl BuildParityEvidence {
    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        self.offered_build
            .validate("parity_evidence.offered_build")?;
        self.evaluated_build
            .validate("parity_evidence.evaluated_build")?;
        self.base_model.validate()?;
        if !is_valid_digest_ref(&self.base_checkpoint_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "parity_evidence.base_checkpoint_digest".into(),
                value: self.base_checkpoint_digest.clone(),
            });
        }
        if !is_valid_digest_ref(&self.adapter_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "parity_evidence.adapter_digest".into(),
                value: self.adapter_digest.clone(),
            });
        }
        validate_bounded_str(
            "parity_evidence.harness_revision",
            &self.harness_revision,
            MAX_SHORT_LABEL_BYTES,
        )?;
        validate_unit_interval(
            "parity_evidence.measured_pass_rate_delta",
            self.measured_pass_rate_delta,
        )?;
        validate_unit_interval(
            "parity_evidence.measured_output_divergence",
            self.measured_output_divergence,
        )?;
        if let Some(logit) = self.measured_max_logit_delta {
            validate_non_negative_finite("parity_evidence.measured_max_logit_delta", logit)?;
        }
        if !is_valid_digest_ref(&self.parity_evidence_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: "parity_evidence.parity_evidence_digest".into(),
                value: self.parity_evidence_digest.clone(),
            });
        }
        Ok(())
    }
}

/// Evaluation outcome of the cross-build / externally-merged parity gate.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BuildParityAssessment {
    pub parity_required: bool,
    pub parity_present: bool,
    pub parity_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<BuildParityEvidence>,
    pub failure_reasons: Vec<String>,
}

// ---------------------------------------------------------------------------
// Frozen symmetric arm contracts
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonArmKind {
    Base,
    Adapter,
}

impl ComparisonArmKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Adapter => "adapter",
        }
    }
}

/// Thinking/reasoning mode configuration; must match identically across both arms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum ThinkingMode {
    Disabled,
    Enabled { max_thinking_tokens: u32 },
}

/// Symmetric execution controls enforced identically on base and adapter arms.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArmExecutionSpec {
    /// Sorted unique tool identifiers exposed to the model.
    pub tools: Vec<String>,
    pub max_turns: u16,
    pub max_output_tokens: u32,
    pub wall_time_budget_ms: u64,
    pub thinking_mode: ThinkingMode,
    /// Role name -> pinned peer model/revision identifier.
    pub role_peers: BTreeMap<String, String>,
    /// Symmetric prespecified infrastructure retry cap per attempt.
    pub max_infra_retries: u8,
    pub temperature: f64,
    pub top_p: f64,
}

impl ArmExecutionSpec {
    pub fn validate(&self, prefix: &str) -> Result<(), SealedComparisonError> {
        if self.tools.len() > MAX_TOOLS_PER_ARM {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.tools"),
                reason: format!("exceeds maximum of {MAX_TOOLS_PER_ARM} tools"),
            });
        }
        let mut seen_tools = BTreeSet::new();
        for tool in &self.tools {
            validate_bounded_str(&format!("{prefix}.tools[]"), tool, MAX_SHORT_LABEL_BYTES)?;
            if !seen_tools.insert(tool.as_str()) {
                return Err(SealedComparisonError::InvalidField {
                    field: format!("{prefix}.tools"),
                    reason: format!("duplicate tool `{tool}`"),
                });
            }
        }
        if self.max_turns == 0 {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.max_turns"),
                reason: "must be >= 1".into(),
            });
        }
        if self.max_output_tokens == 0 {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.max_output_tokens"),
                reason: "must be >= 1".into(),
            });
        }
        if self.wall_time_budget_ms == 0 {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.wall_time_budget_ms"),
                reason: "must be >= 1".into(),
            });
        }
        if let ThinkingMode::Enabled {
            max_thinking_tokens: 0,
        } = self.thinking_mode
        {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.thinking_mode.max_thinking_tokens"),
                reason: "must be >= 1 when thinking mode is enabled".into(),
            });
        }
        if self.role_peers.len() > MAX_ROLE_PEERS {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.role_peers"),
                reason: format!("exceeds maximum of {MAX_ROLE_PEERS} role peers"),
            });
        }
        for (role, peer) in &self.role_peers {
            validate_bounded_str(
                &format!("{prefix}.role_peers.key"),
                role,
                MAX_SHORT_LABEL_BYTES,
            )?;
            validate_bounded_str(
                &format!("{prefix}.role_peers[{role}]"),
                peer,
                MAX_SHORT_LABEL_BYTES,
            )?;
        }
        validate_non_negative_finite(&format!("{prefix}.temperature"), self.temperature)?;
        if !self.top_p.is_finite() || self.top_p <= 0.0 || self.top_p > 1.0 {
            return Err(SealedComparisonError::InvalidField {
                field: format!("{prefix}.top_p"),
                reason: "must be finite in (0.0, 1.0]".into(),
            });
        }
        Ok(())
    }

    /// Compare two execution specs and return exact human-readable mismatch labels.
    pub fn diff_asymmetry(&self, other: &Self) -> Vec<String> {
        let mut mismatches = Vec::new();
        let self_tools: BTreeSet<&str> = self.tools.iter().map(String::as_str).collect();
        let other_tools: BTreeSet<&str> = other.tools.iter().map(String::as_str).collect();
        if self_tools != other_tools {
            mismatches.push("tools".into());
        }
        if self.max_turns != other.max_turns {
            mismatches.push(format!(
                "max_turns (base={}, adapter={})",
                self.max_turns, other.max_turns
            ));
        }
        if self.max_output_tokens != other.max_output_tokens {
            mismatches.push(format!(
                "max_output_tokens (base={}, adapter={})",
                self.max_output_tokens, other.max_output_tokens
            ));
        }
        if self.wall_time_budget_ms != other.wall_time_budget_ms {
            mismatches.push(format!(
                "wall_time_budget_ms (base={}, adapter={})",
                self.wall_time_budget_ms, other.wall_time_budget_ms
            ));
        }
        if self.thinking_mode != other.thinking_mode {
            mismatches.push("thinking_mode".into());
        }
        if self.role_peers != other.role_peers {
            mismatches.push("role_peers".into());
        }
        if self.max_infra_retries != other.max_infra_retries {
            mismatches.push(format!(
                "max_infra_retries (base={}, adapter={})",
                self.max_infra_retries, other.max_infra_retries
            ));
        }
        if (self.temperature - other.temperature).abs() > 0.0 {
            mismatches.push(format!(
                "temperature (base={}, adapter={})",
                self.temperature, other.temperature
            ));
        }
        if (self.top_p - other.top_p).abs() > 0.0 {
            mismatches.push(format!(
                "top_p (base={}, adapter={})",
                self.top_p, other.top_p
            ));
        }
        mismatches
    }
}

/// Frozen arm declaration (base or adapter).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FrozenArmConfig {
    pub arm_kind: ComparisonArmKind,
    /// Immutable `sha256:<64-hex>` checkpoint digest (base or adapter).
    pub frozen_checkpoint_digest: String,
    /// Must be `false`; mutable arms are refused.
    pub mutable_weights: bool,
    pub execution: ArmExecutionSpec,
}

impl FrozenArmConfig {
    pub fn validate(&self, expected_kind: ComparisonArmKind) -> Result<(), SealedComparisonError> {
        if self.arm_kind != expected_kind {
            return Err(SealedComparisonError::ArmKindMismatch {
                expected: expected_kind,
                found: self.arm_kind,
            });
        }
        if self.mutable_weights {
            return Err(SealedComparisonError::ArmNotFrozen { arm: self.arm_kind });
        }
        if !is_valid_digest_ref(&self.frozen_checkpoint_digest) {
            return Err(SealedComparisonError::InvalidDigest {
                field: format!("{}_arm.frozen_checkpoint_digest", expected_kind.as_str()),
                value: self.frozen_checkpoint_digest.clone(),
            });
        }
        self.execution
            .validate(&format!("{}_arm.execution", expected_kind.as_str()))
    }
}

// ---------------------------------------------------------------------------
// Planned sealed cases, workflows, thresholds, and preregistration (AC1, AC2)
// ---------------------------------------------------------------------------

/// DevWorks harness workflow category evaluated independently for regressions (AC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowKind {
    Chat,
    Coding,
    Review,
    ToolUse,
    Debugging,
    Planning,
}

impl WorkflowKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Coding => "coding",
            Self::Review => "review",
            Self::ToolUse => "tool_use",
            Self::Debugging => "debugging",
            Self::Planning => "planning",
        }
    }
}

/// One planned sealed case paired 1:1 across base and adapter arms by `(case_id, case_identity, lineage_id)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedCaseSpec {
    pub case_id: Id,
    pub case_identity: Digest,
    pub lineage_id: Id,
    pub project_id: ProjectId,
    pub workflow: WorkflowKind,
    /// Must be `DatasetSplit::SealedFinal`.
    pub split: DatasetSplit,
    /// Matched seed set required on both arms for this case.
    pub required_seeds: Vec<u64>,
}

/// Efficiency metric tracked separately with paired delta and confidence interval (AC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EfficiencyMetricKind {
    WallTimeMs,
    TotalTokens,
    TurnsUsed,
}

impl EfficiencyMetricKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WallTimeMs => "wall_time_ms",
            Self::TotalTokens => "total_tokens",
            Self::TurnsUsed => "turns_used",
        }
    }
}

/// Preregistered efficiency gain rule (for noninferiority+efficiency qualification) and optional
/// per-metric efficiency regression guards (AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EfficiencyGateSpec {
    pub primary_metric: EfficiencyMetricKind,
    /// Minimum relative reduction `(base - adapter) / base` lower CI bound required to qualify via
    /// the noninferiority + efficiency gain path (e.g., `0.10` = 10% reduction).
    pub min_relative_reduction: f64,
    /// Optional maximum allowed relative regression (increase) in wall time (e.g., `0.25` = +25%).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wall_time_regression: Option<f64>,
    /// Optional maximum allowed relative regression (increase) in total tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_token_regression: Option<f64>,
    /// Optional maximum allowed relative regression (increase) in turns used.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns_regression: Option<f64>,
}

impl EfficiencyGateSpec {
    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        if !self.min_relative_reduction.is_finite()
            || self.min_relative_reduction <= 0.0
            || self.min_relative_reduction >= 1.0
        {
            return Err(SealedComparisonError::InvalidField {
                field: "efficiency_gate.min_relative_reduction".into(),
                reason: "must be finite in (0.0, 1.0)".into(),
            });
        }
        if let Some(v) = self.max_wall_time_regression {
            validate_non_negative_finite("efficiency_gate.max_wall_time_regression", v)?;
        }
        if let Some(v) = self.max_token_regression {
            validate_non_negative_finite("efficiency_gate.max_token_regression", v)?;
        }
        if let Some(v) = self.max_turns_regression {
            validate_non_negative_finite("efficiency_gate.max_turns_regression", v)?;
        }
        Ok(())
    }
}

/// Preregistered statistical, coverage, effect, and regression bands (AC1, AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PreregisteredThresholds {
    /// Two-sided confidence level in `(0.5, 1.0)` (typically `0.95`).
    pub confidence_level: f64,
    /// Deterministic paired bootstrap resample count (`100..=50_000`, typically `2_000`).
    pub bootstrap_resamples: u32,
    /// Minimum number of paired evaluable cases required.
    pub min_paired_cases: u32,
    /// Minimum paired coverage fraction (`evaluable / planned`) in `(0.0, 1.0]`.
    pub min_coverage: f64,
    /// Maximum allowed infrastructure unavailability fraction in `[0.0, 1.0)`.
    pub max_unavailable_rate: f64,
    /// Minimum correctness lift (`adapter - base` lower CI bound) for path (a) qualification.
    pub min_correctness_lift: f64,
    /// Noninferiority margin (`adapter - base` lower CI bound >= `-noninferiority_margin`) for
    /// path (b) qualification with efficiency gain.
    pub noninferiority_margin: f64,
    /// Maximum allowed per-workflow correctness drop (`delta < -max_workflow_regression` fails).
    pub max_workflow_regression: f64,
    /// Maximum allowed broker refusal rate increase (`adapter - base > threshold` fails).
    pub max_broker_refusal_regression: f64,
    /// Maximum allowed early-completion rate increase (`adapter - base > threshold` fails).
    pub max_early_completion_regression: f64,
}

impl PreregisteredThresholds {
    pub fn validate(&self) -> Result<(), SealedComparisonError> {
        if !self.confidence_level.is_finite()
            || self.confidence_level <= 0.5
            || self.confidence_level >= 1.0
        {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.confidence_level".into(),
                reason: "must be finite in (0.5, 1.0)".into(),
            });
        }
        if !(MIN_BOOTSTRAP_RESAMPLES..=MAX_BOOTSTRAP_RESAMPLES).contains(&self.bootstrap_resamples)
        {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.bootstrap_resamples".into(),
                reason: format!("must be in {MIN_BOOTSTRAP_RESAMPLES}..={MAX_BOOTSTRAP_RESAMPLES}"),
            });
        }
        if self.min_paired_cases == 0 {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.min_paired_cases".into(),
                reason: "must be >= 1".into(),
            });
        }
        if !self.min_coverage.is_finite() || self.min_coverage <= 0.0 || self.min_coverage > 1.0 {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.min_coverage".into(),
                reason: "must be finite in (0.0, 1.0]".into(),
            });
        }
        if !self.max_unavailable_rate.is_finite()
            || self.max_unavailable_rate < 0.0
            || self.max_unavailable_rate >= 1.0
        {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.max_unavailable_rate".into(),
                reason: "must be finite in [0.0, 1.0)".into(),
            });
        }
        if !self.min_correctness_lift.is_finite()
            || self.min_correctness_lift <= 0.0
            || self.min_correctness_lift > 1.0
        {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.min_correctness_lift".into(),
                reason: "must be finite in (0.0, 1.0]".into(),
            });
        }
        if !self.noninferiority_margin.is_finite()
            || self.noninferiority_margin < 0.0
            || self.noninferiority_margin > 0.5
        {
            return Err(SealedComparisonError::InvalidField {
                field: "thresholds.noninferiority_margin".into(),
                reason: "must be finite in [0.0, 0.5]".into(),
            });
        }
        validate_unit_interval(
            "thresholds.max_workflow_regression",
            self.max_workflow_regression,
        )?;
        validate_unit_interval(
            "thresholds.max_broker_refusal_regression",
            self.max_broker_refusal_regression,
        )?;
        validate_unit_interval(
            "thresholds.max_early_completion_regression",
            self.max_early_completion_regression,
        )?;
        Ok(())
    }
}

/// Immutable preregistered analysis plan committed BEFORE scoring sealed observations.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedComparisonPreregistration {
    pub schema_version: String,
    pub preregistration_digest: String,
    pub comparison_id: String,
    pub bindings: SealedComparisonBindings,
    pub base_arm: FrozenArmConfig,
    pub adapter_arm: FrozenArmConfig,
    pub planned_cases: Vec<SealedCaseSpec>,
    pub thresholds: PreregisteredThresholds,
    pub efficiency_gate: EfficiencyGateSpec,
    pub parity_gate: BuildParityGateSpec,
}

impl SealedComparisonPreregistration {
    /// Construct, canonicalize (sorting tools, planned cases, and seed lists), validate, and
    /// seal the preregistration with its deterministic RFC 8785 (JCS) SHA-256 digest.
    #[allow(clippy::too_many_arguments)]
    pub fn build(
        comparison_id: impl Into<String>,
        bindings: SealedComparisonBindings,
        mut base_arm: FrozenArmConfig,
        mut adapter_arm: FrozenArmConfig,
        mut planned_cases: Vec<SealedCaseSpec>,
        thresholds: PreregisteredThresholds,
        efficiency_gate: EfficiencyGateSpec,
        parity_gate: BuildParityGateSpec,
        redactor: &Redactor,
    ) -> Result<Self, SealedComparisonError> {
        base_arm.execution.tools.sort();
        adapter_arm.execution.tools.sort();
        for case in &mut planned_cases {
            case.required_seeds.sort_unstable();
        }
        planned_cases.sort_by(|a, b| {
            a.case_id
                .as_str()
                .cmp(b.case_id.as_str())
                .then_with(|| a.case_identity.as_str().cmp(b.case_identity.as_str()))
                .then_with(|| a.lineage_id.as_str().cmp(b.lineage_id.as_str()))
        });
        let mut reg = Self {
            schema_version: SEALED_COMPARISON_PREREGISTRATION_SCHEMA_VERSION.to_owned(),
            preregistration_digest: String::new(),
            comparison_id: comparison_id.into(),
            bindings,
            base_arm,
            adapter_arm,
            planned_cases,
            thresholds,
            efficiency_gate,
            parity_gate,
        };
        reg.validate_without_digest(redactor)?;
        reg.preregistration_digest = reg.compute_digest()?;
        Ok(reg)
    }

    pub fn canonical_json(&self) -> Result<String, SealedComparisonError> {
        let val = serde_json::to_value(self)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, SealedComparisonError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("preregistrationDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), SealedComparisonError> {
        let expected = self.compute_digest()?;
        if self.preregistration_digest != expected {
            return Err(SealedComparisonError::PreregistrationDigestMismatch {
                expected,
                found: self.preregistration_digest.clone(),
            });
        }
        Ok(())
    }

    pub fn validate(&self, redactor: &Redactor) -> Result<(), SealedComparisonError> {
        self.validate_without_digest(redactor)?;
        self.verify_digest()
    }

    fn validate_without_digest(&self, redactor: &Redactor) -> Result<(), SealedComparisonError> {
        if self.schema_version != SEALED_COMPARISON_PREREGISTRATION_SCHEMA_VERSION {
            return Err(SealedComparisonError::UnsupportedSchemaVersion {
                expected: SEALED_COMPARISON_PREREGISTRATION_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        validate_bounded_str("comparison_id", &self.comparison_id, MAX_SHORT_LABEL_BYTES)?;
        self.bindings.validate()?;
        self.base_arm.validate(ComparisonArmKind::Base)?;
        self.adapter_arm.validate(ComparisonArmKind::Adapter)?;
        if self.base_arm.frozen_checkpoint_digest == self.adapter_arm.frozen_checkpoint_digest {
            return Err(SealedComparisonError::IdenticalArms);
        }
        if self.adapter_arm.frozen_checkpoint_digest != self.bindings.adapter.adapter_digest {
            return Err(SealedComparisonError::InvalidField {
                field: "adapter_arm.frozen_checkpoint_digest".into(),
                reason: "must equal bindings.adapter.adapter_digest".into(),
            });
        }
        let mismatches = self
            .base_arm
            .execution
            .diff_asymmetry(&self.adapter_arm.execution);
        if !mismatches.is_empty() {
            return Err(SealedComparisonError::ArmAsymmetry { mismatches });
        }

        self.thresholds.validate()?;
        self.efficiency_gate.validate()?;
        self.parity_gate.validate()?;

        if self.planned_cases.is_empty() {
            return Err(SealedComparisonError::MissingRequiredField(
                "planned_cases".into(),
            ));
        }
        if self.planned_cases.len() > MAX_PLANNED_CASES {
            return Err(SealedComparisonError::InvalidField {
                field: "planned_cases".into(),
                reason: format!("exceeds maximum of {MAX_PLANNED_CASES} planned cases"),
            });
        }
        let mut seen_case_ids = BTreeSet::new();
        let mut seen_case_identities = BTreeSet::new();
        let mut seen_lineage_ids = BTreeSet::new();
        for case in &self.planned_cases {
            if !case.split.is_sealed() {
                return Err(SealedComparisonError::NonSealedSplitForbidden {
                    split: case.split,
                    context: format!("planned_cases[{}]", case.case_id.as_str()),
                });
            }
            if !seen_case_ids.insert(case.case_id.as_str()) {
                return Err(SealedComparisonError::DuplicateCaseOrSeed {
                    detail: format!("duplicate planned case_id `{}`", case.case_id.as_str()),
                });
            }
            if !seen_case_identities.insert(case.case_identity.as_str()) {
                return Err(SealedComparisonError::DuplicateCaseOrSeed {
                    detail: format!(
                        "duplicate planned case_identity `{}` on case `{}`",
                        case.case_identity.as_str(),
                        case.case_id.as_str()
                    ),
                });
            }
            if !seen_lineage_ids.insert(case.lineage_id.as_str()) {
                return Err(SealedComparisonError::DuplicateCaseOrSeed {
                    detail: format!(
                        "duplicate planned lineage_id `{}` on case `{}`; every planned sealed \
                         case must belong to an independent task lineage",
                        case.lineage_id.as_str(),
                        case.case_id.as_str()
                    ),
                });
            }
            if case.required_seeds.is_empty() || case.required_seeds.len() > MAX_SEEDS_PER_CASE {
                return Err(SealedComparisonError::InvalidField {
                    field: format!("planned_cases[{}].required_seeds", case.case_id.as_str()),
                    reason: format!("must contain 1..={MAX_SEEDS_PER_CASE} distinct seeds"),
                });
            }
            let mut seen_seeds = BTreeSet::new();
            for &seed in &case.required_seeds {
                if !seen_seeds.insert(seed) {
                    return Err(SealedComparisonError::DuplicateCaseOrSeed {
                        detail: format!(
                            "duplicate required seed {seed} on case `{}`",
                            case.case_id.as_str()
                        ),
                    });
                }
            }
        }

        // Redaction check over canonical payload (excluding empty digest during build).
        let canonical = self.canonical_json()?;
        assert_redaction_clean(&canonical, redactor)
            .map_err(|_| SealedComparisonError::SecretDetected)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Arm attempt observations & ModelBudgetExhausted vs InfrastructureUnavailable (AC1)
// ---------------------------------------------------------------------------

/// Typed attempt outcome strictly separating real model failures (`Failed`, `ModelBudgetExhausted`)
/// from infrastructure loss (`InfrastructureUnavailable`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum SealedAttemptOutcome {
    /// Model completed and passed the immutable grader.
    Passed { turns_used: u16, budget_limit: u16 },
    /// Model completed within budget and failed the immutable grader.
    Failed {
        turns_used: u16,
        budget_limit: u16,
        reason: String,
    },
    /// Model exhausted turn/token/wall-time budget without solving the case.
    /// Counted as a REAL MODEL FAILURE inside the evaluable denominator (never hidden in `unavailable`).
    ModelBudgetExhausted {
        turns_used: u16,
        budget_limit: u16,
        tokens_used: u64,
        wall_time_ms: u64,
    },
    /// Infrastructure/host/transport failure outside model behavior.
    /// Counted in the `unavailable` denominator with symmetric retry-cap tracking.
    InfrastructureUnavailable {
        infra_error_class: InfraErrorClass,
        infra_retries_used: u8,
        detail: String,
    },
}

impl SealedAttemptOutcome {
    /// Bridge a DW-474 [`TrialOutcome`] + grader verdict into a [`SealedAttemptOutcome`].
    /// Refuses `TrialOutcome::Contaminated` unconditionally.
    #[allow(clippy::too_many_arguments)]
    pub fn from_trial_outcome(
        arm: ComparisonArmKind,
        case_id: &Id,
        seed: u64,
        outcome: &TrialOutcome,
        grader_passed: Option<bool>,
        failure_reason: Option<String>,
        tokens_used: u64,
        wall_time_ms: u64,
        infra_retries_used: u8,
    ) -> Result<Self, SealedComparisonError> {
        match outcome {
            TrialOutcome::Completed {
                turns_used,
                budget_limit,
            } => match grader_passed {
                Some(true) => Ok(Self::Passed {
                    turns_used: u16::from(*turns_used),
                    budget_limit: u16::from(*budget_limit),
                }),
                Some(false) => Ok(Self::Failed {
                    turns_used: u16::from(*turns_used),
                    budget_limit: u16::from(*budget_limit),
                    reason: failure_reason.unwrap_or_else(|| "grader_failed".into()),
                }),
                None => Err(SealedComparisonError::InvalidField {
                    field: format!("attempts[{}][{seed}].grader_passed", case_id.as_str()),
                    reason: "completed trial requires an explicit grader verdict".into(),
                }),
            },
            TrialOutcome::BudgetExhausted {
                budget_turns_used,
                budget_limit,
            } => Ok(Self::ModelBudgetExhausted {
                turns_used: u16::from(*budget_turns_used),
                budget_limit: u16::from(*budget_limit),
                tokens_used,
                wall_time_ms,
            }),
            TrialOutcome::InfrastructureFailure {
                infra_error_class,
                detail,
            } => Ok(Self::InfrastructureUnavailable {
                infra_error_class: *infra_error_class,
                infra_retries_used,
                detail: detail.clone(),
            }),
            TrialOutcome::Cancelled {
                cancellation_stage, ..
            } => Ok(Self::InfrastructureUnavailable {
                infra_error_class: InfraErrorClass::WorkerProtocol,
                infra_retries_used,
                detail: format!("cancelled:{cancellation_stage:?}"),
            }),
            TrialOutcome::Contaminated { .. } => {
                Err(SealedComparisonError::ContaminatedTrialDetected {
                    arm,
                    case_id: case_id.as_str().to_owned(),
                    seed,
                })
            }
        }
    }

    pub const fn is_evaluable(&self) -> bool {
        matches!(
            self,
            Self::Passed { .. } | Self::Failed { .. } | Self::ModelBudgetExhausted { .. }
        )
    }

    pub const fn is_passed(&self) -> bool {
        matches!(self, Self::Passed { .. })
    }

    pub const fn is_failed(&self) -> bool {
        matches!(
            self,
            Self::Failed { .. } | Self::ModelBudgetExhausted { .. }
        )
    }

    pub const fn is_model_budget_exhausted(&self) -> bool {
        matches!(self, Self::ModelBudgetExhausted { .. })
    }

    pub const fn is_infrastructure_unavailable(&self) -> bool {
        matches!(self, Self::InfrastructureUnavailable { .. })
    }
}

/// One recorded attempt for a single `(arm, case, seed)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedAttemptObservation {
    pub seed: u64,
    pub outcome: SealedAttemptOutcome,
    /// Total infrastructure retries consumed on this attempt (must be `<= max_infra_retries`).
    pub infra_retries_used: u8,
    /// True if the DevWorks broker refused a disallowed/malformed tool, skill, or MCP request.
    pub broker_refusal: bool,
    /// True if the model stopped prematurely / produced an incomplete turn before finishing.
    pub early_completion: bool,
    pub wall_time_ms: u64,
    pub total_tokens: u64,
    pub turns_used: u16,
}

/// Recorded observations for one case on one arm (`Base` or `Adapter`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArmCaseObservation {
    pub arm: ComparisonArmKind,
    pub case_id: Id,
    pub case_identity: Digest,
    pub lineage_id: Id,
    pub project_id: ProjectId,
    pub workflow: WorkflowKind,
    /// Must be `DatasetSplit::SealedFinal`.
    pub split: DatasetSplit,
    pub attempts: Vec<SealedAttemptObservation>,
}

// ---------------------------------------------------------------------------
// Denominators, intervals, metrics, and decision report (AC1, AC2, AC3)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UncertaintyIntervalMethod {
    WilsonScore,
    PairedBootstrapPercentile,
    PairedBootstrapWithZeroVarianceWilsonGuard,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConfidenceInterval {
    pub lower: f64,
    pub upper: f64,
    pub confidence_level: f64,
    pub method: UncertaintyIntervalMethod,
}

/// Per-arm denominators keeping `ModelBudgetExhausted` inside `failed_attempts` and
/// `InfrastructureUnavailable` strictly separate in `unavailable_attempts` (AC1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ArmDenominators {
    pub planned_cases: u32,
    pub planned_attempts: u32,
    pub evaluable_attempts: u32,
    pub passed_attempts: u32,
    pub failed_attempts: u32,
    pub model_budget_exhausted_attempts: u32,
    pub unavailable_attempts: u32,
    pub total_infra_retries_used: u64,
    pub evaluable_cases: u32,
    pub unavailable_cases: u32,
    pub coverage_rate: f64,
    pub unavailable_rate: f64,
}

/// Paired denominators across matched `(case_identity, lineage_id, seed)` pairs (AC1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairedDenominators {
    pub planned_cases: u32,
    pub paired_evaluable_cases: u32,
    pub paired_unavailable_cases: u32,
    pub planned_seed_pairs: u32,
    pub evaluable_seed_pairs: u32,
    pub unavailable_seed_pairs: u32,
    pub both_passed_pairs: u32,
    pub adapter_only_passed_pairs: u32,
    pub base_only_passed_pairs: u32,
    pub both_failed_pairs: u32,
    pub case_coverage_rate: f64,
    pub seed_pair_coverage_rate: f64,
    pub effective_coverage_rate: f64,
    pub unavailable_pair_rate: f64,
}

/// Paired rate comparison (used for overall correctness, per-workflow correctness, broker
/// refusals, and early completion).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RateComparison {
    pub paired_cases: u32,
    pub base_rate: f64,
    pub base_ci: ConfidenceInterval,
    pub adapter_rate: f64,
    pub adapter_ci: ConfidenceInterval,
    /// `adapter_rate - base_rate`.
    pub delta: f64,
    pub delta_ci: ConfidenceInterval,
}

/// Per-workflow correctness & regression assessment (AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct WorkflowComparison {
    pub workflow: WorkflowKind,
    pub planned_cases: u32,
    pub paired_evaluable_cases: u32,
    pub paired_unavailable_cases: u32,
    pub correctness: RateComparison,
    pub regression_band_passed: bool,
}

/// Separately measured efficiency summary for one efficiency dimension (AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EfficiencyMetricSummary {
    pub metric: EfficiencyMetricKind,
    pub paired_cases: u32,
    pub base_mean: f64,
    pub adapter_mean: f64,
    /// `adapter_mean - base_mean` (negative means faster / fewer tokens / fewer turns).
    pub absolute_delta: f64,
    /// `(base_total - adapter_total) / base_total` (positive means improvement / savings).
    /// When `base_total <= 0.0 && adapter_total > 0.0`, saturates to `-1.0` (finite JSON-safe)
    /// and sets `unbounded_regression = true`.
    pub relative_reduction: f64,
    pub relative_reduction_ci: ConfidenceInterval,
    /// True when `base_total <= 0.0 && adapter_total > 0.0` (infinite relative increase);
    /// unconditionally trips any configured efficiency regression guard for this metric.
    pub unbounded_regression: bool,
}

/// Combined efficiency section covering wall time, tokens, and turns separately (AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EfficiencySummary {
    pub wall_time_ms: EfficiencyMetricSummary,
    pub total_tokens: EfficiencyMetricSummary,
    pub turns_used: EfficiencyMetricSummary,
    pub primary_metric: EfficiencyMetricKind,
    pub meets_gain_threshold: bool,
    pub regression_guards_passed: bool,
}

impl EfficiencySummary {
    pub fn primary(&self) -> &EfficiencyMetricSummary {
        match self.primary_metric {
            EfficiencyMetricKind::WallTimeMs => &self.wall_time_ms,
            EfficiencyMetricKind::TotalTokens => &self.total_tokens,
            EfficiencyMetricKind::TurnsUsed => &self.turns_used,
        }
    }
}

/// Per-case task-lineage pairing audit record preserved inside the decision report (AC1).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PairedCaseRecord {
    pub case_id: Id,
    pub case_identity: Digest,
    pub lineage_id: Id,
    pub project_id: ProjectId,
    pub workflow: WorkflowKind,
    pub matched_seeds: Vec<u64>,
    pub evaluable_seed_count: u32,
    pub unavailable_seed_count: u32,
    pub base_pass_rate: Option<f64>,
    pub adapter_pass_rate: Option<f64>,
    pub correctness_delta: Option<f64>,
    pub base_budget_exhausted_attempts: u32,
    pub adapter_budget_exhausted_attempts: u32,
    pub base_unavailable_attempts: u32,
    pub adapter_unavailable_attempts: u32,
    pub base_infra_retries: u64,
    pub adapter_infra_retries: u64,
    pub base_broker_refusal_rate: Option<f64>,
    pub adapter_broker_refusal_rate: Option<f64>,
    pub base_early_completion_rate: Option<f64>,
    pub adapter_early_completion_rate: Option<f64>,
}

/// Honest three-way qualification verdict (AC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualificationDecision {
    Qualified,
    NonQualifying,
    Inconclusive,
}

/// Which preregistered qualification criterion was satisfied when `decision == Qualified` (AC2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualificationPath {
    MeaningfulCorrectnessLift,
    NoninferiorityWithEfficiencyGain,
    Both,
}

/// Exact gate failure recorded whenever a sealed comparison does not qualify (AC2, AC3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum QualificationGateFailure {
    InsufficientPairedSample {
        paired_evaluable: u32,
        required: u32,
    },
    InsufficientCoverage {
        coverage: f64,
        required: f64,
    },
    InsufficientWorkflowCoverage {
        workflow: WorkflowKind,
        paired_evaluable: u32,
        planned: u32,
    },
    ExcessiveInfrastructureLoss {
        surface: String,
        unavailable_rate: f64,
        max_allowed: f64,
    },
    WorkflowRegression {
        workflow: WorkflowKind,
        delta: f64,
        max_allowed_regression: f64,
    },
    BrokerRefusalRegression {
        delta: f64,
        max_allowed_regression: f64,
    },
    EarlyCompletionRegression {
        delta: f64,
        max_allowed_regression: f64,
    },
    EfficiencyRegressionGuardTripped {
        metric: EfficiencyMetricKind,
        relative_reduction: f64,
        max_allowed_regression: f64,
    },
    MissingOrFailedBuildParity {
        reasons: Vec<String>,
    },
    ConfidenceIntervalStraddlesBand {
        correctness_delta: f64,
        correctness_ci_lower: f64,
        correctness_ci_upper: f64,
    },
    FailedLiftAndNoninferiority {
        correctness_delta: f64,
        correctness_ci_lower: f64,
        correctness_ci_upper: f64,
        min_correctness_lift: f64,
        noninferiority_margin: f64,
        efficiency_gain_met: bool,
    },
}

/// Complete durable decision report for a paired sealed comparison (AC1, AC2, AC3).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedComparisonReport {
    pub schema_version: String,
    pub report_digest: String,
    pub comparison_id: String,
    pub preregistration_digest: String,
    pub bindings: SealedComparisonBindings,
    pub thresholds: PreregisteredThresholds,
    pub efficiency_gate: EfficiencyGateSpec,
    pub parity_gate: BuildParityGateSpec,
    pub base_denominators: ArmDenominators,
    pub adapter_denominators: ArmDenominators,
    pub paired_denominators: PairedDenominators,
    pub correctness: RateComparison,
    pub workflows: Vec<WorkflowComparison>,
    pub broker_refusals: RateComparison,
    pub early_completion: RateComparison,
    pub efficiency: EfficiencySummary,
    pub build_parity: BuildParityAssessment,
    pub paired_cases: Vec<PairedCaseRecord>,
    pub decision: QualificationDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification_path: Option<QualificationPath>,
    pub failed_gates: Vec<QualificationGateFailure>,
}

impl SealedComparisonReport {
    pub fn canonical_json(&self) -> Result<String, SealedComparisonError> {
        let val = serde_json::to_value(self)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, SealedComparisonError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("reportDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), SealedComparisonError> {
        let expected = self.compute_digest()?;
        if self.report_digest != expected {
            return Err(SealedComparisonError::IntegrityViolation(format!(
                "sealed comparison report digest mismatch: expected `{expected}`, found `{}`",
                self.report_digest
            )));
        }
        Ok(())
    }
}

/// Immutable ledger record proving a sealed split manifest digest has been spent (AC3).
/// Any retuned candidate or subsequent comparison MUST use a fresh sealed split digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SpentSealedSplitRecord {
    pub schema_version: String,
    pub ledger_digest: String,
    pub sealed_split_manifest_digest: String,
    pub comparison_id: String,
    pub run_id: Id,
    pub preregistration_digest: String,
    pub report_digest: String,
    pub adapter_digest: String,
    pub base_model_repo: String,
    pub base_model_revision: String,
    pub source_projects: Vec<ProjectId>,
}

impl SpentSealedSplitRecord {
    pub fn from_report(
        run_id: Id,
        mut source_projects: Vec<ProjectId>,
        report: &SealedComparisonReport,
    ) -> Result<Self, SealedComparisonError> {
        report.verify_digest()?;
        source_projects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        source_projects.dedup();
        let mut rec = Self {
            schema_version: SEALED_COMPARISON_SPENT_SPLIT_SCHEMA_VERSION.to_owned(),
            ledger_digest: String::new(),
            sealed_split_manifest_digest: report.bindings.sealed_split_manifest_digest.clone(),
            comparison_id: report.comparison_id.clone(),
            run_id,
            preregistration_digest: report.preregistration_digest.clone(),
            report_digest: report.report_digest.clone(),
            adapter_digest: report.bindings.adapter.adapter_digest.clone(),
            base_model_repo: report.bindings.base_model.repo_id.clone(),
            base_model_revision: report.bindings.base_model.revision.clone(),
            source_projects,
        };
        rec.ledger_digest = rec.compute_digest()?;
        Ok(rec)
    }

    pub fn compute_digest(&self) -> Result<String, SealedComparisonError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("ledgerDigest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), SealedComparisonError> {
        let expected = self.compute_digest()?;
        if self.ledger_digest != expected {
            return Err(SealedComparisonError::IntegrityViolation(format!(
                "spent sealed split ledger digest mismatch: expected `{expected}`, found `{}`",
                self.ledger_digest
            )));
        }
        Ok(())
    }
}

/// Result of checking the store-wide spent-sealed-split ledger.
///
/// Distinguishes matches inside the caller's authorized project scope (where prior comparison
/// metadata can be surfaced) from matches in other projects (where the split is still refused
/// while redacting cross-project metadata to preserve strict project isolation).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpentSealedSplitMatch {
    InScope(Box<SpentSealedSplitRecord>),
    CrossProjectRedacted {
        sealed_split_manifest_digest: String,
    },
}

impl SpentSealedSplitMatch {
    pub fn into_error(self) -> SealedComparisonError {
        match self {
            Self::InScope(prior) => SealedComparisonError::SealedSplitAlreadySpent {
                sealed_split_manifest_digest: prior.sealed_split_manifest_digest,
                prior_comparison_id: Some(prior.comparison_id),
                prior_preregistration_digest: Some(prior.preregistration_digest),
                prior_adapter_digest: Some(prior.adapter_digest),
            },
            Self::CrossProjectRedacted {
                sealed_split_manifest_digest,
            } => SealedComparisonError::SealedSplitAlreadySpent {
                sealed_split_manifest_digest,
                prior_comparison_id: None,
                prior_preregistration_digest: None,
                prior_adapter_digest: None,
            },
        }
    }

    pub fn to_error(&self) -> SealedComparisonError {
        self.clone().into_error()
    }
}

/// Sanitized content-addressed refusal audit persisted when a sealed comparison is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SealedComparisonRefusalAudit {
    pub schema_version: String,
    pub run_id: Id,
    pub comparison_id: String,
    pub source_projects: Vec<ProjectId>,
    pub reason_code: String,
    pub reason_summary: String,
    pub audit_digest: Digest,
}

impl SealedComparisonRefusalAudit {
    pub fn build(
        run_id: Id,
        comparison_id: impl Into<String>,
        mut source_projects: Vec<ProjectId>,
        reason_code: impl Into<String>,
        reason_summary: impl Into<String>,
        redactor: &Redactor,
    ) -> Result<Self, SealedComparisonError> {
        source_projects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        source_projects.dedup();
        let comparison_id = redactor.redact_text(&comparison_id.into());
        let reason_code = redactor.redact_text(&reason_code.into());
        let reason_summary = redactor.redact_text(&reason_summary.into());
        let payload = json!({
            "schemaVersion": SEALED_COMPARISON_REFUSAL_SCHEMA_VERSION,
            "runId": run_id,
            "comparisonId": comparison_id,
            "sourceProjects": source_projects,
            "reasonCode": reason_code,
            "reasonSummary": reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        let audit_digest = Digest::try_from(hex)
            .map_err(|e| SealedComparisonError::IntegrityViolation(e.to_owned()))?;
        Ok(Self {
            schema_version: SEALED_COMPARISON_REFUSAL_SCHEMA_VERSION.to_owned(),
            run_id,
            comparison_id,
            source_projects,
            reason_code,
            reason_summary,
            audit_digest,
        })
    }

    pub fn verify_digest(&self) -> Result<(), SealedComparisonError> {
        let payload = json!({
            "schemaVersion": self.schema_version,
            "runId": self.run_id,
            "comparisonId": self.comparison_id,
            "sourceProjects": self.source_projects,
            "reasonCode": self.reason_code,
            "reasonSummary": self.reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        if self.audit_digest.as_str() != hex {
            return Err(SealedComparisonError::IntegrityViolation(
                "sealed comparison refusal audit digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Core evaluation algorithm (pure, deterministic, fail-closed)
// ---------------------------------------------------------------------------

/// Evaluate paired base and adapter observations against a preregistered sealed comparison plan.
///
/// Enforces:
/// 1. Preregistration validity and exact `expected_preregistration_digest` match.
/// 2. Single-use sealed split enforcement (`spent_split_ledger_entry` must be `None`).
/// 3. Sealed-only observations, zero secrets, symmetric retry caps, exact 1:1 task-lineage
///    pairing, and matched seed sets.
/// 4. Strict separation of `ModelBudgetExhausted` (real model failure) from
///    `InfrastructureUnavailable` (infrastructure loss).
/// 5. Deterministic paired intervals across correctness, per-workflow regressions, broker
///    refusals, early completion, separately measured efficiency, and build parity.
pub fn evaluate_sealed_comparison(
    preregistration: &SealedComparisonPreregistration,
    expected_preregistration_digest: &str,
    base_observations: &[ArmCaseObservation],
    adapter_observations: &[ArmCaseObservation],
    parity_evidence: Option<&BuildParityEvidence>,
    spent_split_ledger_entry: Option<&SpentSealedSplitMatch>,
    redactor: &Redactor,
) -> Result<SealedComparisonReport, SealedComparisonError> {
    preregistration.validate(redactor)?;
    if preregistration.preregistration_digest != expected_preregistration_digest {
        return Err(SealedComparisonError::PreregistrationDigestMismatch {
            expected: expected_preregistration_digest.to_owned(),
            found: preregistration.preregistration_digest.clone(),
        });
    }

    if let Some(prior) = spent_split_ledger_entry {
        return Err(prior.to_error());
    }

    let max_infra_retries = preregistration.base_arm.execution.max_infra_retries;
    let max_turns = preregistration.base_arm.execution.max_turns;
    let wall_time_budget_ms = preregistration.base_arm.execution.wall_time_budget_ms;
    let base_map = index_and_validate_arm_observations(
        ComparisonArmKind::Base,
        base_observations,
        max_infra_retries,
        max_turns,
        wall_time_budget_ms,
        redactor,
    )?;
    let adapter_map = index_and_validate_arm_observations(
        ComparisonArmKind::Adapter,
        adapter_observations,
        max_infra_retries,
        max_turns,
        wall_time_budget_ms,
        redactor,
    )?;

    // Enforce exact 1:1 case set equality with preregistration.
    let planned_ids: BTreeSet<&str> = preregistration
        .planned_cases
        .iter()
        .map(|c| c.case_id.as_str())
        .collect();
    for case_id in base_map.keys() {
        if !planned_ids.contains(case_id.as_str()) {
            return Err(SealedComparisonError::UnpairedOrMismatchedLineage {
                detail: format!("base arm includes unplanned case `{case_id}`"),
            });
        }
    }
    for case_id in adapter_map.keys() {
        if !planned_ids.contains(case_id.as_str()) {
            return Err(SealedComparisonError::UnpairedOrMismatchedLineage {
                detail: format!("adapter arm includes unplanned case `{case_id}`"),
            });
        }
    }

    let mut base_denom = ArmDenomAccum::default();
    let mut adapter_denom = ArmDenomAccum::default();
    let mut paired_denom = PairedDenomAccum::default();

    let mut paired_cases = Vec::with_capacity(preregistration.planned_cases.len());

    // Paired evaluable case-level observations for statistical intervals.
    let mut overall_correctness_pairs: Vec<(f64, f64)> = Vec::new();
    let mut overall_broker_pairs: Vec<(f64, f64)> = Vec::new();
    let mut overall_early_pairs: Vec<(f64, f64)> = Vec::new();
    let mut overall_wall_pairs: Vec<(f64, f64)> = Vec::new();
    let mut overall_token_pairs: Vec<(f64, f64)> = Vec::new();
    let mut overall_turn_pairs: Vec<(f64, f64)> = Vec::new();

    // Per-workflow accumulators.
    let mut workflow_planned: BTreeMap<WorkflowKind, u32> = BTreeMap::new();
    let mut workflow_unavail: BTreeMap<WorkflowKind, u32> = BTreeMap::new();
    let mut workflow_pairs: BTreeMap<WorkflowKind, Vec<(f64, f64)>> = BTreeMap::new();

    for planned in &preregistration.planned_cases {
        *workflow_planned.entry(planned.workflow).or_insert(0) += 1;
        workflow_pairs.entry(planned.workflow).or_default();

        let base_obs = base_map.get(planned.case_id.as_str()).ok_or_else(|| {
            SealedComparisonError::UnpairedOrMismatchedLineage {
                detail: format!(
                    "missing base arm observation for case `{}`",
                    planned.case_id.as_str()
                ),
            }
        })?;
        let adapter_obs = adapter_map.get(planned.case_id.as_str()).ok_or_else(|| {
            SealedComparisonError::UnpairedOrMismatchedLineage {
                detail: format!(
                    "missing adapter arm observation for case `{}`",
                    planned.case_id.as_str()
                ),
            }
        })?;

        verify_case_binding(planned, base_obs)?;
        verify_case_binding(planned, adapter_obs)?;

        let base_seeds = map_attempts_by_seed(planned, base_obs)?;
        let adapter_seeds = map_attempts_by_seed(planned, adapter_obs)?;

        base_denom.planned_cases += 1;
        adapter_denom.planned_cases += 1;
        paired_denom.planned_cases += 1;

        let mut case_base_eval = 0u32;
        let mut case_adapter_eval = 0u32;
        let mut case_base_budget = 0u32;
        let mut case_adapter_budget = 0u32;
        let mut case_base_unavail = 0u32;
        let mut case_adapter_unavail = 0u32;
        let mut case_base_retries = 0u64;
        let mut case_adapter_retries = 0u64;

        let mut matched_eval_seeds = 0u32;
        let mut matched_unavail_seeds = 0u32;

        let mut b_pass_sum = 0.0f64;
        let mut a_pass_sum = 0.0f64;
        let mut b_broker_sum = 0.0f64;
        let mut a_broker_sum = 0.0f64;
        let mut b_early_sum = 0.0f64;
        let mut a_early_sum = 0.0f64;
        let mut b_wall_sum = 0.0f64;
        let mut a_wall_sum = 0.0f64;
        let mut b_tok_sum = 0.0f64;
        let mut a_tok_sum = 0.0f64;
        let mut b_turn_sum = 0.0f64;
        let mut a_turn_sum = 0.0f64;

        for &seed in &planned.required_seeds {
            let b_att = base_seeds[&seed];
            let a_att = adapter_seeds[&seed];

            base_denom.record_attempt(b_att);
            adapter_denom.record_attempt(a_att);
            paired_denom.planned_seed_pairs += 1;

            if b_att.outcome.is_evaluable() {
                case_base_eval += 1;
            }
            if a_att.outcome.is_evaluable() {
                case_adapter_eval += 1;
            }
            if b_att.outcome.is_model_budget_exhausted() {
                case_base_budget += 1;
            }
            if a_att.outcome.is_model_budget_exhausted() {
                case_adapter_budget += 1;
            }
            if b_att.outcome.is_infrastructure_unavailable() {
                case_base_unavail += 1;
            }
            if a_att.outcome.is_infrastructure_unavailable() {
                case_adapter_unavail += 1;
            }
            case_base_retries += u64::from(b_att.infra_retries_used);
            case_adapter_retries += u64::from(a_att.infra_retries_used);

            if b_att.outcome.is_evaluable() && a_att.outcome.is_evaluable() {
                matched_eval_seeds += 1;
                paired_denom.evaluable_seed_pairs += 1;
                let bp = b_att.outcome.is_passed();
                let ap = a_att.outcome.is_passed();
                match (bp, ap) {
                    (true, true) => paired_denom.both_passed_pairs += 1,
                    (false, true) => paired_denom.adapter_only_passed_pairs += 1,
                    (true, false) => paired_denom.base_only_passed_pairs += 1,
                    (false, false) => paired_denom.both_failed_pairs += 1,
                }
                b_pass_sum += f64::from(u8::from(bp));
                a_pass_sum += f64::from(u8::from(ap));
                b_broker_sum += f64::from(u8::from(b_att.broker_refusal));
                a_broker_sum += f64::from(u8::from(a_att.broker_refusal));
                b_early_sum += f64::from(u8::from(b_att.early_completion));
                a_early_sum += f64::from(u8::from(a_att.early_completion));
                b_wall_sum += b_att.wall_time_ms as f64;
                a_wall_sum += a_att.wall_time_ms as f64;
                b_tok_sum += b_att.total_tokens as f64;
                a_tok_sum += a_att.total_tokens as f64;
                b_turn_sum += f64::from(b_att.turns_used);
                a_turn_sum += f64::from(a_att.turns_used);
            } else {
                matched_unavail_seeds += 1;
                paired_denom.unavailable_seed_pairs += 1;
            }
        }

        if case_base_eval > 0 {
            base_denom.evaluable_cases += 1;
        } else {
            base_denom.unavailable_cases += 1;
        }
        if case_adapter_eval > 0 {
            adapter_denom.evaluable_cases += 1;
        } else {
            adapter_denom.unavailable_cases += 1;
        }

        let (
            base_pass_rate,
            adapter_pass_rate,
            correctness_delta,
            base_broker_rate,
            adapter_broker_rate,
            base_early_rate,
            adapter_early_rate,
        ) = if matched_eval_seeds > 0 {
            paired_denom.paired_evaluable_cases += 1;
            let n = f64::from(matched_eval_seeds);
            let bp = b_pass_sum / n;
            let ap = a_pass_sum / n;
            let bb = b_broker_sum / n;
            let ab = a_broker_sum / n;
            let be = b_early_sum / n;
            let ae = a_early_sum / n;
            let bw = b_wall_sum / n;
            let aw = a_wall_sum / n;
            let bt = b_tok_sum / n;
            let at = a_tok_sum / n;
            let btu = b_turn_sum / n;
            let atu = a_turn_sum / n;

            overall_correctness_pairs.push((bp, ap));
            overall_broker_pairs.push((bb, ab));
            overall_early_pairs.push((be, ae));
            overall_wall_pairs.push((bw, aw));
            overall_token_pairs.push((bt, at));
            overall_turn_pairs.push((btu, atu));
            workflow_pairs
                .entry(planned.workflow)
                .or_default()
                .push((bp, ap));

            (
                Some(bp),
                Some(ap),
                Some(ap - bp),
                Some(bb),
                Some(ab),
                Some(be),
                Some(ae),
            )
        } else {
            paired_denom.paired_unavailable_cases += 1;
            *workflow_unavail.entry(planned.workflow).or_insert(0) += 1;
            (None, None, None, None, None, None, None)
        };

        paired_cases.push(PairedCaseRecord {
            case_id: planned.case_id.clone(),
            case_identity: planned.case_identity.clone(),
            lineage_id: planned.lineage_id.clone(),
            project_id: planned.project_id.clone(),
            workflow: planned.workflow,
            matched_seeds: planned.required_seeds.clone(),
            evaluable_seed_count: matched_eval_seeds,
            unavailable_seed_count: matched_unavail_seeds,
            base_pass_rate,
            adapter_pass_rate,
            correctness_delta,
            base_budget_exhausted_attempts: case_base_budget,
            adapter_budget_exhausted_attempts: case_adapter_budget,
            base_unavailable_attempts: case_base_unavail,
            adapter_unavailable_attempts: case_adapter_unavail,
            base_infra_retries: case_base_retries,
            adapter_infra_retries: case_adapter_retries,
            base_broker_refusal_rate: base_broker_rate,
            adapter_broker_refusal_rate: adapter_broker_rate,
            base_early_completion_rate: base_early_rate,
            adapter_early_completion_rate: adapter_early_rate,
        });
    }

    let base_denominators = base_denom.finish();
    let adapter_denominators = adapter_denom.finish();
    let paired_denominators = paired_denom.finish();

    let conf = preregistration.thresholds.confidence_level;
    let resamples = preregistration.thresholds.bootstrap_resamples;
    let seed_base = &preregistration.preregistration_digest;

    let correctness = compute_rate_comparison(
        &overall_correctness_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "correctness"),
    );
    let broker_refusals = compute_rate_comparison(
        &overall_broker_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "broker_refusals"),
    );
    let early_completion = compute_rate_comparison(
        &overall_early_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "early_completion"),
    );

    let mut workflows = Vec::with_capacity(workflow_planned.len());
    for (&wf, &planned_count) in &workflow_planned {
        let pairs = &workflow_pairs[&wf];
        let wf_corr = compute_rate_comparison(
            pairs,
            conf,
            resamples,
            derive_rng_seed(seed_base, &format!("workflow:{}", wf.as_str())),
        );
        let regression_band_passed = if planned_count > 0 && pairs.is_empty() {
            false
        } else {
            pairs.is_empty() || wf_corr.delta >= -preregistration.thresholds.max_workflow_regression
        };
        workflows.push(WorkflowComparison {
            workflow: wf,
            planned_cases: planned_count,
            paired_evaluable_cases: pairs.len() as u32,
            paired_unavailable_cases: *workflow_unavail.get(&wf).unwrap_or(&0),
            correctness: wf_corr,
            regression_band_passed,
        });
    }

    let wall_summary = compute_efficiency_summary(
        EfficiencyMetricKind::WallTimeMs,
        &overall_wall_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "efficiency:wall_time_ms"),
    );
    let token_summary = compute_efficiency_summary(
        EfficiencyMetricKind::TotalTokens,
        &overall_token_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "efficiency:total_tokens"),
    );
    let turn_summary = compute_efficiency_summary(
        EfficiencyMetricKind::TurnsUsed,
        &overall_turn_pairs,
        conf,
        resamples,
        derive_rng_seed(seed_base, "efficiency:turns_used"),
    );

    let mut efficiency_regression_failures = Vec::new();
    if let Some(limit) = preregistration.efficiency_gate.max_wall_time_regression
        && wall_summary.paired_cases > 0
        && (wall_summary.unbounded_regression || wall_summary.relative_reduction < -limit)
    {
        efficiency_regression_failures.push(
            QualificationGateFailure::EfficiencyRegressionGuardTripped {
                metric: EfficiencyMetricKind::WallTimeMs,
                relative_reduction: wall_summary.relative_reduction,
                max_allowed_regression: limit,
            },
        );
    }
    if let Some(limit) = preregistration.efficiency_gate.max_token_regression
        && token_summary.paired_cases > 0
        && (token_summary.unbounded_regression || token_summary.relative_reduction < -limit)
    {
        efficiency_regression_failures.push(
            QualificationGateFailure::EfficiencyRegressionGuardTripped {
                metric: EfficiencyMetricKind::TotalTokens,
                relative_reduction: token_summary.relative_reduction,
                max_allowed_regression: limit,
            },
        );
    }
    if let Some(limit) = preregistration.efficiency_gate.max_turns_regression
        && turn_summary.paired_cases > 0
        && (turn_summary.unbounded_regression || turn_summary.relative_reduction < -limit)
    {
        efficiency_regression_failures.push(
            QualificationGateFailure::EfficiencyRegressionGuardTripped {
                metric: EfficiencyMetricKind::TurnsUsed,
                relative_reduction: turn_summary.relative_reduction,
                max_allowed_regression: limit,
            },
        );
    }

    let primary_metric = preregistration.efficiency_gate.primary_metric;
    let primary_eff = match primary_metric {
        EfficiencyMetricKind::WallTimeMs => &wall_summary,
        EfficiencyMetricKind::TotalTokens => &token_summary,
        EfficiencyMetricKind::TurnsUsed => &turn_summary,
    };
    let meets_gain_threshold = primary_eff.paired_cases > 0
        && !primary_eff.unbounded_regression
        && primary_eff.relative_reduction_ci.lower
            >= preregistration.efficiency_gate.min_relative_reduction;

    let efficiency = EfficiencySummary {
        wall_time_ms: wall_summary,
        total_tokens: token_summary,
        turns_used: turn_summary,
        primary_metric,
        meets_gain_threshold,
        regression_guards_passed: efficiency_regression_failures.is_empty(),
    };

    // Build parity assessment (AC3).
    let build_parity = evaluate_build_parity(
        &preregistration.bindings,
        &preregistration.base_arm.frozen_checkpoint_digest,
        &preregistration.parity_gate,
        parity_evidence,
        redactor,
    )?;

    // Deterministic qualification rule (AC2 + AC3).
    let (decision, qualification_path, failed_gates) = decide_qualification(
        &preregistration.thresholds,
        &preregistration.efficiency_gate,
        &base_denominators,
        &adapter_denominators,
        &paired_denominators,
        &correctness,
        &workflows,
        &broker_refusals,
        &early_completion,
        &efficiency,
        efficiency_regression_failures,
        &build_parity,
    );

    let mut report = SealedComparisonReport {
        schema_version: SEALED_COMPARISON_REPORT_SCHEMA_VERSION.to_owned(),
        report_digest: String::new(),
        comparison_id: preregistration.comparison_id.clone(),
        preregistration_digest: preregistration.preregistration_digest.clone(),
        bindings: preregistration.bindings.clone(),
        thresholds: preregistration.thresholds.clone(),
        efficiency_gate: preregistration.efficiency_gate.clone(),
        parity_gate: preregistration.parity_gate.clone(),
        base_denominators,
        adapter_denominators,
        paired_denominators,
        correctness,
        workflows,
        broker_refusals,
        early_completion,
        efficiency,
        build_parity,
        paired_cases,
        decision,
        qualification_path,
        failed_gates,
    };
    let canonical = report.canonical_json()?;
    assert_redaction_clean(&canonical, redactor)
        .map_err(|_| SealedComparisonError::SecretDetected)?;
    report.report_digest = report.compute_digest()?;
    Ok(report)
}

#[allow(clippy::too_many_arguments)]
fn decide_qualification(
    thresholds: &PreregisteredThresholds,
    efficiency_gate: &EfficiencyGateSpec,
    base_denom: &ArmDenominators,
    adapter_denom: &ArmDenominators,
    paired_denom: &PairedDenominators,
    correctness: &RateComparison,
    workflows: &[WorkflowComparison],
    broker_refusals: &RateComparison,
    early_completion: &RateComparison,
    efficiency: &EfficiencySummary,
    efficiency_regression_failures: Vec<QualificationGateFailure>,
    build_parity: &BuildParityAssessment,
) -> (
    QualificationDecision,
    Option<QualificationPath>,
    Vec<QualificationGateFailure>,
) {
    let mut hard_failures: Vec<QualificationGateFailure> = Vec::new();
    let mut coverage_failures: Vec<QualificationGateFailure> = Vec::new();

    // 1. Coverage, sample sufficiency, and infrastructure loss checks.
    if paired_denom.paired_evaluable_cases < thresholds.min_paired_cases {
        coverage_failures.push(QualificationGateFailure::InsufficientPairedSample {
            paired_evaluable: paired_denom.paired_evaluable_cases,
            required: thresholds.min_paired_cases,
        });
    }
    if paired_denom.effective_coverage_rate < thresholds.min_coverage {
        coverage_failures.push(QualificationGateFailure::InsufficientCoverage {
            coverage: paired_denom.effective_coverage_rate,
            required: thresholds.min_coverage,
        });
    }
    if base_denom.unavailable_rate > thresholds.max_unavailable_rate {
        coverage_failures.push(QualificationGateFailure::ExcessiveInfrastructureLoss {
            surface: "base_arm".into(),
            unavailable_rate: base_denom.unavailable_rate,
            max_allowed: thresholds.max_unavailable_rate,
        });
    }
    if adapter_denom.unavailable_rate > thresholds.max_unavailable_rate {
        coverage_failures.push(QualificationGateFailure::ExcessiveInfrastructureLoss {
            surface: "adapter_arm".into(),
            unavailable_rate: adapter_denom.unavailable_rate,
            max_allowed: thresholds.max_unavailable_rate,
        });
    }
    if paired_denom.unavailable_pair_rate > thresholds.max_unavailable_rate {
        coverage_failures.push(QualificationGateFailure::ExcessiveInfrastructureLoss {
            surface: "paired_seed_pairs".into(),
            unavailable_rate: paired_denom.unavailable_pair_rate,
            max_allowed: thresholds.max_unavailable_rate,
        });
    }

    // 2. Per-workflow, broker refusal, early completion, efficiency regression, and parity gates.
    for wf in workflows {
        if wf.planned_cases > 0 && wf.paired_evaluable_cases == 0 {
            coverage_failures.push(QualificationGateFailure::InsufficientWorkflowCoverage {
                workflow: wf.workflow,
                paired_evaluable: 0,
                planned: wf.planned_cases,
            });
        } else if !wf.regression_band_passed {
            hard_failures.push(QualificationGateFailure::WorkflowRegression {
                workflow: wf.workflow,
                delta: wf.correctness.delta,
                max_allowed_regression: thresholds.max_workflow_regression,
            });
        }
    }
    if paired_denom.paired_evaluable_cases > 0
        && broker_refusals.delta > thresholds.max_broker_refusal_regression
    {
        hard_failures.push(QualificationGateFailure::BrokerRefusalRegression {
            delta: broker_refusals.delta,
            max_allowed_regression: thresholds.max_broker_refusal_regression,
        });
    }
    if paired_denom.paired_evaluable_cases > 0
        && early_completion.delta > thresholds.max_early_completion_regression
    {
        hard_failures.push(QualificationGateFailure::EarlyCompletionRegression {
            delta: early_completion.delta,
            max_allowed_regression: thresholds.max_early_completion_regression,
        });
    }
    hard_failures.extend(efficiency_regression_failures);

    if build_parity.parity_required && !build_parity.parity_passed {
        hard_failures.push(QualificationGateFailure::MissingOrFailedBuildParity {
            reasons: build_parity.failure_reasons.clone(),
        });
    }

    // If coverage/sample/infra checks failed, return Inconclusive (also surfacing any hard gate
    // findings so nothing is hidden).
    if !coverage_failures.is_empty() {
        let mut all = coverage_failures;
        all.extend(hard_failures);
        return (QualificationDecision::Inconclusive, None, all);
    }

    // If any regression, guard, or cross-build parity gate failed, return NonQualifying.
    if !hard_failures.is_empty() {
        return (QualificationDecision::NonQualifying, None, hard_failures);
    }

    // 3. Preregistered qualification criteria (AC2):
    //    (a) Meaningful correctness lift: lower CI >= min_correctness_lift
    //    (b) Preregistered noninferiority with efficiency gain:
    //        lower CI >= -noninferiority_margin AND efficiency lower CI >= min_relative_reduction
    let lift_qualified = correctness.delta_ci.lower >= thresholds.min_correctness_lift;
    let noninferiority_eff_qualified = correctness.delta_ci.lower
        >= -thresholds.noninferiority_margin
        && efficiency.meets_gain_threshold;

    match (lift_qualified, noninferiority_eff_qualified) {
        (true, true) => (
            QualificationDecision::Qualified,
            Some(QualificationPath::Both),
            Vec::new(),
        ),
        (true, false) => (
            QualificationDecision::Qualified,
            Some(QualificationPath::MeaningfulCorrectnessLift),
            Vec::new(),
        ),
        (false, true) => (
            QualificationDecision::Qualified,
            Some(QualificationPath::NoninferiorityWithEfficiencyGain),
            Vec::new(),
        ),
        (false, false) => {
            // Distinguish honest Inconclusive (CI still straddles a qualifying band) from
            // NonQualifying (CI rules out both qualifying paths).
            let primary_eff_upper = efficiency.primary().relative_reduction_ci.upper;
            let lift_still_plausible =
                correctness.delta_ci.upper >= thresholds.min_correctness_lift;
            let noninf_eff_still_plausible = correctness.delta_ci.upper
                >= -thresholds.noninferiority_margin
                && primary_eff_upper >= efficiency_gate.min_relative_reduction;

            if lift_still_plausible || noninf_eff_still_plausible {
                (
                    QualificationDecision::Inconclusive,
                    None,
                    vec![QualificationGateFailure::ConfidenceIntervalStraddlesBand {
                        correctness_delta: correctness.delta,
                        correctness_ci_lower: correctness.delta_ci.lower,
                        correctness_ci_upper: correctness.delta_ci.upper,
                    }],
                )
            } else {
                (
                    QualificationDecision::NonQualifying,
                    None,
                    vec![QualificationGateFailure::FailedLiftAndNoninferiority {
                        correctness_delta: correctness.delta,
                        correctness_ci_lower: correctness.delta_ci.lower,
                        correctness_ci_upper: correctness.delta_ci.upper,
                        min_correctness_lift: thresholds.min_correctness_lift,
                        noninferiority_margin: thresholds.noninferiority_margin,
                        efficiency_gain_met: efficiency.meets_gain_threshold,
                    }],
                )
            }
        }
    }
}

fn evaluate_build_parity(
    bindings: &SealedComparisonBindings,
    base_checkpoint_digest: &str,
    gate: &BuildParityGateSpec,
    evidence: Option<&BuildParityEvidence>,
    redactor: &Redactor,
) -> Result<BuildParityAssessment, SealedComparisonError> {
    let parity_required = bindings.requires_build_parity();
    let Some(ev) = evidence else {
        if !parity_required {
            return Ok(BuildParityAssessment {
                parity_required: false,
                parity_present: false,
                parity_passed: true,
                evidence: None,
                failure_reasons: Vec::new(),
            });
        }
        return Ok(BuildParityAssessment {
            parity_required: true,
            parity_present: false,
            parity_passed: false,
            evidence: None,
            failure_reasons: vec![
                "cross-build or externally-merged sealed evaluation requires explicit parity \
                 evidence on the exact offered native build"
                    .into(),
            ],
        });
    };

    ev.validate()?;
    let ev_val = serde_json::to_value(ev)
        .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
    let ev_json = jcs::canonicalize(&ev_val)
        .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
    assert_redaction_clean(&ev_json, redactor)
        .map_err(|_| SealedComparisonError::SecretDetected)?;

    let mut reasons = Vec::new();
    if ev.offered_build != bindings.offered_build {
        reasons.push("parity evidence offered_build does not match bindings.offered_build".into());
    }
    if ev.offered_build.externally_merged {
        reasons.push("parity evidence offered_build cannot be externally_merged".into());
    }
    if ev.evaluated_build != bindings.evaluated_build {
        reasons
            .push("parity evidence evaluated_build does not match bindings.evaluated_build".into());
    }
    if ev.base_model != bindings.base_model {
        reasons.push("parity evidence base_model does not match bindings.base_model".into());
    }
    if ev.base_checkpoint_digest != base_checkpoint_digest {
        reasons.push(
            "parity evidence base_checkpoint_digest does not match base_arm.frozen_checkpoint_digest"
                .into(),
        );
    }
    if ev.adapter_digest != bindings.adapter.adapter_digest {
        reasons.push("parity evidence adapter_digest does not match bindings.adapter".into());
    }
    if ev.harness_revision != bindings.harness_revision {
        reasons.push(
            "parity evidence harness_revision does not match bindings.harness_revision".into(),
        );
    }
    if ev.grader_digest != bindings.grader_digest {
        reasons.push("parity evidence grader_digest does not match bindings.grader_digest".into());
    }
    if ev.sample_count < gate.min_parity_samples {
        reasons.push(format!(
            "parity sample_count {} is below required minimum {}",
            ev.sample_count, gate.min_parity_samples
        ));
    }
    if ev.measured_pass_rate_delta > gate.max_pass_rate_delta {
        reasons.push(format!(
            "measured_pass_rate_delta {:.6} exceeds predeclared limit {:.6}",
            ev.measured_pass_rate_delta, gate.max_pass_rate_delta
        ));
    }
    if ev.measured_output_divergence > gate.max_output_divergence {
        reasons.push(format!(
            "measured_output_divergence {:.6} exceeds predeclared limit {:.6}",
            ev.measured_output_divergence, gate.max_output_divergence
        ));
    }
    if let Some(max_logit) = gate.max_logit_delta {
        match ev.measured_max_logit_delta {
            Some(measured) if measured <= max_logit => {}
            Some(measured) => reasons.push(format!(
                "measured_max_logit_delta {measured:.6} exceeds predeclared limit {max_logit:.6}"
            )),
            None => reasons.push(
                "predeclared max_logit_delta limit requires measured_max_logit_delta in parity evidence"
                    .into(),
            ),
        }
    }

    Ok(BuildParityAssessment {
        parity_required,
        parity_present: true,
        parity_passed: reasons.is_empty(),
        evidence: Some(ev.clone()),
        failure_reasons: reasons,
    })
}

// ---------------------------------------------------------------------------
// Observation validation & pairing helpers
// ---------------------------------------------------------------------------

fn index_and_validate_arm_observations<'a>(
    expected_arm: ComparisonArmKind,
    observations: &'a [ArmCaseObservation],
    max_infra_retries: u8,
    max_turns: u16,
    wall_time_budget_ms: u64,
    redactor: &Redactor,
) -> Result<BTreeMap<String, &'a ArmCaseObservation>, SealedComparisonError> {
    let mut map = BTreeMap::new();
    for obs in observations {
        if obs.arm != expected_arm {
            return Err(SealedComparisonError::ArmKindMismatch {
                expected: expected_arm,
                found: obs.arm,
            });
        }
        if !obs.split.is_sealed() {
            return Err(SealedComparisonError::NonSealedSplitForbidden {
                split: obs.split,
                context: format!(
                    "{}_observations[{}]",
                    expected_arm.as_str(),
                    obs.case_id.as_str()
                ),
            });
        }
        if obs.attempts.is_empty() || obs.attempts.len() > MAX_SEEDS_PER_CASE {
            return Err(SealedComparisonError::SeedOrAttemptMismatch {
                case_id: obs.case_id.as_str().to_owned(),
                detail: format!("attempts length must be in 1..={MAX_SEEDS_PER_CASE}"),
            });
        }
        for att in &obs.attempts {
            if att.infra_retries_used > max_infra_retries {
                return Err(SealedComparisonError::RetryCapExceeded {
                    arm: expected_arm,
                    case_id: obs.case_id.as_str().to_owned(),
                    seed: att.seed,
                    retries_used: att.infra_retries_used,
                    max_infra_retries,
                });
            }
            match &att.outcome {
                SealedAttemptOutcome::Passed {
                    turns_used,
                    budget_limit,
                } => {
                    if *budget_limit != max_turns {
                        return Err(SealedComparisonError::ArmAsymmetry {
                            mismatches: vec![format!(
                                "{}_observations[{}][{}].budget_limit (observed={}, preregistered_max_turns={})",
                                expected_arm.as_str(),
                                obs.case_id.as_str(),
                                att.seed,
                                budget_limit,
                                max_turns
                            )],
                        });
                    }
                    if *turns_used == 0
                        || *turns_used > *budget_limit
                        || *turns_used != att.turns_used
                    {
                        return Err(SealedComparisonError::InvalidField {
                            field: format!(
                                "attempts[{}][{}].outcome",
                                obs.case_id.as_str(),
                                att.seed
                            ),
                            reason:
                                "passed outcome turns_used/budget_limit inconsistent with attempt"
                                    .into(),
                        });
                    }
                    if att.wall_time_ms > wall_time_budget_ms {
                        return Err(SealedComparisonError::ArmAsymmetry {
                            mismatches: vec![format!(
                                "{}_observations[{}][{}].wall_time_ms (observed={}, preregistered_wall_time_budget_ms={})",
                                expected_arm.as_str(),
                                obs.case_id.as_str(),
                                att.seed,
                                att.wall_time_ms,
                                wall_time_budget_ms
                            )],
                        });
                    }
                }
                SealedAttemptOutcome::Failed {
                    turns_used,
                    budget_limit,
                    reason,
                } => {
                    validate_bounded_str("attempt.outcome.reason", reason, MAX_REASON_BYTES)?;
                    if *budget_limit != max_turns {
                        return Err(SealedComparisonError::ArmAsymmetry {
                            mismatches: vec![format!(
                                "{}_observations[{}][{}].budget_limit (observed={}, preregistered_max_turns={})",
                                expected_arm.as_str(),
                                obs.case_id.as_str(),
                                att.seed,
                                budget_limit,
                                max_turns
                            )],
                        });
                    }
                    if *turns_used == 0
                        || *turns_used > *budget_limit
                        || *turns_used != att.turns_used
                    {
                        return Err(SealedComparisonError::InvalidField {
                            field: format!(
                                "attempts[{}][{}].outcome",
                                obs.case_id.as_str(),
                                att.seed
                            ),
                            reason:
                                "failed outcome turns_used/budget_limit inconsistent with attempt"
                                    .into(),
                        });
                    }
                }
                SealedAttemptOutcome::ModelBudgetExhausted {
                    turns_used,
                    budget_limit,
                    tokens_used,
                    wall_time_ms,
                } => {
                    if *budget_limit != max_turns {
                        return Err(SealedComparisonError::ArmAsymmetry {
                            mismatches: vec![format!(
                                "{}_observations[{}][{}].budget_limit (observed={}, preregistered_max_turns={})",
                                expected_arm.as_str(),
                                obs.case_id.as_str(),
                                att.seed,
                                budget_limit,
                                max_turns
                            )],
                        });
                    }
                    if *turns_used == 0
                        || *turns_used > *budget_limit
                        || *turns_used != att.turns_used
                        || *tokens_used != att.total_tokens
                        || *wall_time_ms != att.wall_time_ms
                    {
                        return Err(SealedComparisonError::InvalidField {
                            field: format!(
                                "attempts[{}][{}].outcome",
                                obs.case_id.as_str(),
                                att.seed
                            ),
                            reason: "model_budget_exhausted telemetry inconsistent with attempt"
                                .into(),
                        });
                    }
                }
                SealedAttemptOutcome::InfrastructureUnavailable {
                    infra_retries_used,
                    detail,
                    ..
                } => {
                    validate_bounded_str("attempt.outcome.detail", detail, MAX_REASON_BYTES)?;
                    if *infra_retries_used > max_infra_retries {
                        return Err(SealedComparisonError::RetryCapExceeded {
                            arm: expected_arm,
                            case_id: obs.case_id.as_str().to_owned(),
                            seed: att.seed,
                            retries_used: *infra_retries_used,
                            max_infra_retries,
                        });
                    }
                    if *infra_retries_used != att.infra_retries_used {
                        return Err(SealedComparisonError::InvalidField {
                            field: format!(
                                "attempts[{}][{}].infra_retries_used",
                                obs.case_id.as_str(),
                                att.seed
                            ),
                            reason:
                                "outcome.infra_retries_used must match attempt.infra_retries_used"
                                    .into(),
                        });
                    }
                }
            }
        }

        let obs_val = serde_json::to_value(obs)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        let obs_json = jcs::canonicalize(&obs_val)
            .map_err(|e| SealedComparisonError::CanonicalizationFailed(e.to_string()))?;
        assert_redaction_clean(&obs_json, redactor)
            .map_err(|_| SealedComparisonError::SecretDetected)?;

        if map.insert(obs.case_id.as_str().to_owned(), obs).is_some() {
            return Err(SealedComparisonError::DuplicateCaseOrSeed {
                detail: format!(
                    "duplicate {} observation for case `{}`",
                    expected_arm.as_str(),
                    obs.case_id.as_str()
                ),
            });
        }
    }
    Ok(map)
}

fn verify_case_binding(
    planned: &SealedCaseSpec,
    obs: &ArmCaseObservation,
) -> Result<(), SealedComparisonError> {
    if obs.case_identity != planned.case_identity
        || obs.lineage_id != planned.lineage_id
        || obs.project_id != planned.project_id
        || obs.workflow != planned.workflow
    {
        return Err(SealedComparisonError::UnpairedOrMismatchedLineage {
            detail: format!(
                "arm `{}` case `{}` mismatches preregistered lineage/identity/project/workflow",
                obs.arm.as_str(),
                planned.case_id.as_str()
            ),
        });
    }
    Ok(())
}

fn map_attempts_by_seed<'a>(
    planned: &SealedCaseSpec,
    obs: &'a ArmCaseObservation,
) -> Result<BTreeMap<u64, &'a SealedAttemptObservation>, SealedComparisonError> {
    let mut by_seed = BTreeMap::new();
    for att in &obs.attempts {
        if by_seed.insert(att.seed, att).is_some() {
            return Err(SealedComparisonError::DuplicateCaseOrSeed {
                detail: format!(
                    "duplicate seed {} in arm `{}` case `{}`",
                    att.seed,
                    obs.arm.as_str(),
                    planned.case_id.as_str()
                ),
            });
        }
    }
    let expected_seeds: BTreeSet<u64> = planned.required_seeds.iter().copied().collect();
    let found_seeds: BTreeSet<u64> = by_seed.keys().copied().collect();
    if expected_seeds != found_seeds {
        return Err(SealedComparisonError::SeedOrAttemptMismatch {
            case_id: planned.case_id.as_str().to_owned(),
            detail: format!(
                "arm `{}` seed set {found_seeds:?} does not match preregistered seeds {expected_seeds:?}",
                obs.arm.as_str()
            ),
        });
    }
    Ok(by_seed)
}

#[derive(Default)]
struct ArmDenomAccum {
    planned_cases: u32,
    planned_attempts: u32,
    evaluable_attempts: u32,
    passed_attempts: u32,
    failed_attempts: u32,
    model_budget_exhausted_attempts: u32,
    unavailable_attempts: u32,
    total_infra_retries_used: u64,
    evaluable_cases: u32,
    unavailable_cases: u32,
}

impl ArmDenomAccum {
    fn record_attempt(&mut self, att: &SealedAttemptObservation) {
        self.planned_attempts += 1;
        self.total_infra_retries_used += u64::from(att.infra_retries_used);
        match &att.outcome {
            SealedAttemptOutcome::Passed { .. } => {
                self.evaluable_attempts += 1;
                self.passed_attempts += 1;
            }
            SealedAttemptOutcome::Failed { .. } => {
                self.evaluable_attempts += 1;
                self.failed_attempts += 1;
            }
            SealedAttemptOutcome::ModelBudgetExhausted { .. } => {
                self.evaluable_attempts += 1;
                self.failed_attempts += 1;
                self.model_budget_exhausted_attempts += 1;
            }
            SealedAttemptOutcome::InfrastructureUnavailable { .. } => {
                self.unavailable_attempts += 1;
            }
        }
    }

    fn finish(self) -> ArmDenominators {
        let denom = f64::from(self.planned_attempts);
        let (coverage_rate, unavailable_rate) = if self.planned_attempts > 0 {
            (
                f64::from(self.evaluable_attempts) / denom,
                f64::from(self.unavailable_attempts) / denom,
            )
        } else {
            (0.0, 0.0)
        };
        ArmDenominators {
            planned_cases: self.planned_cases,
            planned_attempts: self.planned_attempts,
            evaluable_attempts: self.evaluable_attempts,
            passed_attempts: self.passed_attempts,
            failed_attempts: self.failed_attempts,
            model_budget_exhausted_attempts: self.model_budget_exhausted_attempts,
            unavailable_attempts: self.unavailable_attempts,
            total_infra_retries_used: self.total_infra_retries_used,
            evaluable_cases: self.evaluable_cases,
            unavailable_cases: self.unavailable_cases,
            coverage_rate,
            unavailable_rate,
        }
    }
}

#[derive(Default)]
struct PairedDenomAccum {
    planned_cases: u32,
    paired_evaluable_cases: u32,
    paired_unavailable_cases: u32,
    planned_seed_pairs: u32,
    evaluable_seed_pairs: u32,
    unavailable_seed_pairs: u32,
    both_passed_pairs: u32,
    adapter_only_passed_pairs: u32,
    base_only_passed_pairs: u32,
    both_failed_pairs: u32,
}

impl PairedDenomAccum {
    fn finish(self) -> PairedDenominators {
        let case_coverage_rate = if self.planned_cases > 0 {
            f64::from(self.paired_evaluable_cases) / f64::from(self.planned_cases)
        } else {
            0.0
        };
        let (seed_pair_coverage_rate, unavailable_pair_rate) = if self.planned_seed_pairs > 0 {
            (
                f64::from(self.evaluable_seed_pairs) / f64::from(self.planned_seed_pairs),
                f64::from(self.unavailable_seed_pairs) / f64::from(self.planned_seed_pairs),
            )
        } else {
            (0.0, 0.0)
        };
        let effective_coverage_rate = case_coverage_rate.min(seed_pair_coverage_rate);
        PairedDenominators {
            planned_cases: self.planned_cases,
            paired_evaluable_cases: self.paired_evaluable_cases,
            paired_unavailable_cases: self.paired_unavailable_cases,
            planned_seed_pairs: self.planned_seed_pairs,
            evaluable_seed_pairs: self.evaluable_seed_pairs,
            unavailable_seed_pairs: self.unavailable_seed_pairs,
            both_passed_pairs: self.both_passed_pairs,
            adapter_only_passed_pairs: self.adapter_only_passed_pairs,
            base_only_passed_pairs: self.base_only_passed_pairs,
            both_failed_pairs: self.both_failed_pairs,
            case_coverage_rate,
            seed_pair_coverage_rate,
            effective_coverage_rate,
            unavailable_pair_rate,
        }
    }
}

// ---------------------------------------------------------------------------
// Deterministic statistics: Wilson score, paired bootstrap, SplitMix64, normal quantile
// ---------------------------------------------------------------------------

fn compute_rate_comparison(
    pairs: &[(f64, f64)],
    confidence_level: f64,
    resamples: u32,
    seed: u64,
) -> RateComparison {
    let n = pairs.len();
    if n == 0 {
        return RateComparison {
            paired_cases: 0,
            base_rate: 0.0,
            base_ci: ConfidenceInterval {
                lower: 0.0,
                upper: 1.0,
                confidence_level,
                method: UncertaintyIntervalMethod::WilsonScore,
            },
            adapter_rate: 0.0,
            adapter_ci: ConfidenceInterval {
                lower: 0.0,
                upper: 1.0,
                confidence_level,
                method: UncertaintyIntervalMethod::WilsonScore,
            },
            delta: 0.0,
            delta_ci: ConfidenceInterval {
                lower: -1.0,
                upper: 1.0,
                confidence_level,
                method: UncertaintyIntervalMethod::PairedBootstrapWithZeroVarianceWilsonGuard,
            },
        };
    }

    let nf = n as f64;
    let base_sum: f64 = pairs.iter().map(|(b, _)| *b).sum();
    let adapter_sum: f64 = pairs.iter().map(|(_, a)| *a).sum();
    let base_rate = base_sum / nf;
    let adapter_rate = adapter_sum / nf;
    let delta = adapter_rate - base_rate;

    let base_ci = wilson_score_interval(base_rate, nf, confidence_level);
    let adapter_ci = wilson_score_interval(adapter_rate, nf, confidence_level);

    let diffs: Vec<f64> = pairs.iter().map(|(b, a)| *a - *b).collect();
    let delta_ci = paired_diff_bootstrap_ci(&diffs, confidence_level, resamples, seed);

    RateComparison {
        paired_cases: n as u32,
        base_rate,
        base_ci,
        adapter_rate,
        adapter_ci,
        delta,
        delta_ci,
    }
}

fn compute_efficiency_summary(
    metric: EfficiencyMetricKind,
    pairs: &[(f64, f64)],
    confidence_level: f64,
    resamples: u32,
    seed: u64,
) -> EfficiencyMetricSummary {
    let n = pairs.len();
    if n == 0 {
        return EfficiencyMetricSummary {
            metric,
            paired_cases: 0,
            base_mean: 0.0,
            adapter_mean: 0.0,
            absolute_delta: 0.0,
            relative_reduction: 0.0,
            relative_reduction_ci: ConfidenceInterval {
                lower: 0.0,
                upper: 0.0,
                confidence_level,
                method: UncertaintyIntervalMethod::PairedBootstrapPercentile,
            },
            unbounded_regression: false,
        };
    }
    let nf = n as f64;
    let base_sum: f64 = pairs.iter().map(|(b, _)| *b).sum();
    let adapter_sum: f64 = pairs.iter().map(|(_, a)| *a).sum();
    let base_mean = base_sum / nf;
    let adapter_mean = adapter_sum / nf;
    let absolute_delta = adapter_mean - base_mean;

    if base_sum <= 0.0 {
        let unbounded_regression = adapter_sum > 0.0;
        let bound = if unbounded_regression { -1.0 } else { 0.0 };
        return EfficiencyMetricSummary {
            metric,
            paired_cases: n as u32,
            base_mean,
            adapter_mean,
            absolute_delta,
            relative_reduction: bound,
            relative_reduction_ci: ConfidenceInterval {
                lower: bound,
                upper: bound,
                confidence_level,
                method: UncertaintyIntervalMethod::PairedBootstrapPercentile,
            },
            unbounded_regression,
        };
    }

    let relative_reduction = (base_sum - adapter_sum) / base_sum;
    let mut rng = SplitMix64::new(seed);
    let mut stats = Vec::with_capacity(resamples as usize);
    for _ in 0..resamples {
        let mut bs = 0.0f64;
        let mut as_ = 0.0f64;
        for _ in 0..n {
            let idx = (rng.next_u64() as usize) % n;
            let (b, a) = pairs[idx];
            bs += b;
            as_ += a;
        }
        let red = if bs > 0.0 {
            (bs - as_) / bs
        } else if as_ > 0.0 {
            -1.0
        } else {
            0.0
        };
        stats.push(red);
    }
    let (lower, upper) = percentile_bounds(&mut stats, confidence_level);
    EfficiencyMetricSummary {
        metric,
        paired_cases: n as u32,
        base_mean,
        adapter_mean,
        absolute_delta,
        relative_reduction,
        relative_reduction_ci: ConfidenceInterval {
            lower,
            upper,
            confidence_level,
            method: UncertaintyIntervalMethod::PairedBootstrapPercentile,
        },
        unbounded_regression: false,
    }
}

/// Wilson score confidence interval for a bounded proportion `p in [0, 1]` over `n > 0` observations.
pub fn wilson_score_interval(p: f64, n: f64, confidence_level: f64) -> ConfidenceInterval {
    if !n.is_finite() || n <= 0.0 || !p.is_finite() || !confidence_level.is_finite() {
        return ConfidenceInterval {
            lower: 0.0,
            upper: 1.0,
            confidence_level: if confidence_level.is_finite() {
                confidence_level.clamp(0.0, 1.0)
            } else {
                0.0
            },
            method: UncertaintyIntervalMethod::WilsonScore,
        };
    }
    let p = p.clamp(0.0, 1.0);
    let conf = confidence_level.clamp(0.0, 1.0);
    let z = standard_normal_quantile(0.5 + 0.5 * conf);
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = (p + z2 / (2.0 * n)) / denom;
    let rad = (p * (1.0 - p) / n + z2 / (4.0 * n * n)).max(0.0).sqrt();
    let half = (z / denom) * rad;
    ConfidenceInterval {
        lower: (center - half).clamp(0.0, 1.0),
        upper: (center + half).clamp(0.0, 1.0),
        confidence_level: conf,
        method: UncertaintyIntervalMethod::WilsonScore,
    }
}

/// Deterministic paired bootstrap percentile CI for bounded paired differences `d_i in [-1, 1]`.
/// When all paired differences are identical (degenerate zero variance), applies the paired
/// Wilson/Tango score half-width `z^2 / (n + z^2)` so tiny or underpowered samples cannot claim
/// zero uncertainty.
fn paired_diff_bootstrap_ci(
    diffs: &[f64],
    confidence_level: f64,
    resamples: u32,
    seed: u64,
) -> ConfidenceInterval {
    let n = diffs.len();
    let nf = n as f64;
    let mean = diffs.iter().sum::<f64>() / nf;
    let all_equal = diffs
        .first()
        .is_some_and(|first| diffs.iter().all(|d| (*d - *first).abs() <= 1e-12));

    if all_equal {
        let z = standard_normal_quantile(0.5 + 0.5 * confidence_level);
        let z2 = z * z;
        let half = z2 / (nf + z2);
        return ConfidenceInterval {
            lower: (mean - half).clamp(-1.0, 1.0),
            upper: (mean + half).clamp(-1.0, 1.0),
            confidence_level,
            method: UncertaintyIntervalMethod::PairedBootstrapWithZeroVarianceWilsonGuard,
        };
    }

    let mut rng = SplitMix64::new(seed);
    let mut means = Vec::with_capacity(resamples as usize);
    for _ in 0..resamples {
        let mut acc = 0.0f64;
        for _ in 0..n {
            let idx = (rng.next_u64() as usize) % n;
            acc += diffs[idx];
        }
        means.push(acc / nf);
    }
    let (lo, hi) = percentile_bounds(&mut means, confidence_level);
    ConfidenceInterval {
        lower: lo.clamp(-1.0, 1.0),
        upper: hi.clamp(-1.0, 1.0),
        confidence_level,
        method: UncertaintyIntervalMethod::PairedBootstrapPercentile,
    }
}

fn percentile_bounds(values: &mut [f64], confidence_level: f64) -> (f64, f64) {
    values.sort_by(|a, b| a.total_cmp(b));
    let n = values.len();
    let alpha = 1.0 - confidence_level;
    let lo_idx = ((alpha / 2.0) * (n as f64)).floor().max(0.0) as usize;
    let hi_idx = (((1.0 - alpha / 2.0) * (n as f64)).ceil().max(1.0) as usize)
        .saturating_sub(1)
        .min(n - 1);
    (values[lo_idx.min(n - 1)], values[hi_idx])
}

fn derive_rng_seed(preregistration_digest: &str, domain_tag: &str) -> u64 {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"devworks.sealed_comparison.bootstrap.v1:");
    hasher.update(preregistration_digest.as_bytes());
    hasher.update(b":");
    hasher.update(domain_tag.as_bytes());
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 has >= 8 bytes"))
}

struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

/// Acklam rational approximation of the inverse standard normal CDF `Φ⁻¹(p)` for `p in (0, 1)`.
/// Max relative error `< 1.15e-9`.
pub fn standard_normal_quantile(p: f64) -> f64 {
    if !p.is_finite() {
        return 0.0;
    }
    const A: [f64; 6] = [
        -3.969_683_028_665_376e+01,
        2.209_460_984_245_205e+02,
        -2.759_285_104_469_687e+02,
        1.383_577_518_672_69e+02,
        -3.066_479_806_614_716e+01,
        2.506_628_277_459_239e+00,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e+01,
        1.615_858_368_580_409e+02,
        -1.556_989_798_598_866e+02,
        6.680_131_188_771_972e+01,
        -1.328_068_155_288_572e+01,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-03,
        -3.223_964_580_411_365e-01,
        -2.400_758_277_161_838e+00,
        -2.549_732_539_343_734e+00,
        4.374_664_141_464_968e+00,
        2.938_163_982_698_783e+00,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-03,
        3.224_671_290_700_398e-01,
        2.445_134_137_142_996e+00,
        3.754_408_661_907_416e+00,
    ];

    let p = p.clamp(1e-15, 1.0 - 1e-15);
    let p_low = 0.02425;
    let p_high = 1.0 - p_low;

    if p < p_low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= p_high {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

// ---------------------------------------------------------------------------
// Durable `eval_evidence` persistence (zero SQLite schema migrations)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoredSealedPreregistrationRecord {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub preregistration: SealedComparisonPreregistration,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StoredSealedComparisonReportRecord {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub report: SealedComparisonReport,
}

/// Persist a validated preregistration in `eval_evidence`, failing if `source_projects` is empty
/// or if the sealed split digest has already been spent.
pub fn persist_sealed_preregistration(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    source_projects: &[ProjectId],
    preregistration: &SealedComparisonPreregistration,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if source_projects.is_empty() {
        return Err(StorageError::ScopeDenied);
    }
    preregistration
        .validate(redactor)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if find_spent_sealed_split_in_tx(
        tx,
        owner_project,
        source_projects,
        &preregistration.bindings.sealed_split_manifest_digest,
    )?
    .is_some()
    {
        return Err(StorageError::InvalidRecord(
            "sealed split manifest digest has already been spent".into(),
        ));
    }
    reserve_manifest(
        tx,
        owner_project,
        run_id,
        &preregistration.bindings.sealed_split_manifest_digest,
        "adapter",
        &preregistration.preregistration_digest,
    )?;
    let record = StoredSealedPreregistrationRecord {
        run_id: run_id.clone(),
        source_projects: normalize_projects(source_projects),
        preregistration: preregistration.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        SEALED_COMPARISON_PREREGISTRATION_EVIDENCE_KEY,
        &record,
        redactor,
    )
}

/// Reserve a split across adapter and harness confirmations before any sealed observation.
pub(super) fn reserve_manifest(
    tx: &mut dyn WriteTransaction,
    owner: &ProjectId,
    run: &Id,
    split: &str,
    family: &str,
    binding: &str,
) -> Result<(), StorageError> {
    let hex = extract_digest_hex(split)
        .ok_or_else(|| StorageError::InvalidRecord("invalid sealed split digest".into()))?;
    let ledger = spent_split_ledger_run_id();
    let key = format!("sealed/reservation/{hex}");
    let claim = serde_json::json!({"family":family,"run":run,"binding":binding});
    let mut projects = list_all_store_project_ids(tx.projects())?;
    if !projects.contains(owner) {
        projects.push(owner.clone());
    }
    let mut held = false;
    for p in projects {
        if let Some(existing) = tx.evals().eval_evidence(&p, &ledger, &key)? {
            if &p != owner || existing != claim {
                return Err(StorageError::InvalidRecord(
                    "sealed split already reserved".into(),
                ));
            }
            held = true;
        }
    }
    if !held {
        tx.evals().insert_eval_evidence(&EvalEvidence {
            project_id: owner.clone(),
            run_id: ledger,
            key,
            body: claim,
            calibration: None,
        })?;
    }
    Ok(())
}

/// Atomically persist the preregistration (if not yet stored), the sealed comparison report, and
/// the spent-sealed-split ledger markers across `owner_project` and all `source_projects`.
pub fn persist_sealed_comparison_outcome(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    source_projects: &[ProjectId],
    preregistration: &SealedComparisonPreregistration,
    report: &SealedComparisonReport,
    redactor: &Redactor,
) -> Result<SpentSealedSplitRecord, StorageError> {
    if source_projects.is_empty() {
        return Err(StorageError::ScopeDenied);
    }
    preregistration
        .validate(redactor)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    report
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    if report.preregistration_digest != preregistration.preregistration_digest {
        return Err(StorageError::InvalidRecord(
            "report preregistration_digest does not match preregistration".into(),
        ));
    }

    // Re-check spent-split ledger inside the write transaction to close TOCTOU windows.
    if find_spent_sealed_split_in_tx(
        tx,
        owner_project,
        source_projects,
        &preregistration.bindings.sealed_split_manifest_digest,
    )?
    .is_some()
    {
        return Err(StorageError::InvalidRecord(
            "sealed split manifest digest has already been spent".into(),
        ));
    }

    reserve_manifest(
        tx,
        owner_project,
        run_id,
        &preregistration.bindings.sealed_split_manifest_digest,
        "adapter",
        &preregistration.preregistration_digest,
    )?;
    let normalized_projects = normalize_projects(source_projects);

    // Ensure preregistration is persisted (and if already present, matches identically).
    let prereg_record = StoredSealedPreregistrationRecord {
        run_id: run_id.clone(),
        source_projects: normalized_projects.clone(),
        preregistration: preregistration.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        SEALED_COMPARISON_PREREGISTRATION_EVIDENCE_KEY,
        &prereg_record,
        redactor,
    )?;

    // Persist the decision report.
    let report_record = StoredSealedComparisonReportRecord {
        run_id: run_id.clone(),
        source_projects: normalized_projects.clone(),
        report: report.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        SEALED_COMPARISON_REPORT_EVIDENCE_KEY,
        &report_record,
        redactor,
    )?;

    // Mark the sealed split digest as permanently spent across owner + all source projects.
    let spent = SpentSealedSplitRecord::from_report(run_id.clone(), normalized_projects, report)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let ledger_run_id = spent_split_ledger_run_id();
    let ledger_key = spent_split_evidence_key(&spent.sealed_split_manifest_digest)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;

    let mut target_projects = source_projects.to_vec();
    target_projects.push(owner_project.clone());
    for project in normalize_projects(&target_projects) {
        persist_redacted_evidence(tx, &project, &ledger_run_id, &ledger_key, &spent, redactor)?;
    }

    Ok(spent)
}

/// Persist a sanitized content-addressed refusal audit in `eval_evidence`.
pub fn persist_sealed_comparison_refusal(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    audit: &SealedComparisonRefusalAudit,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let key = sealed_comparison_refusal_evidence_key(&audit.audit_digest);
    persist_redacted_evidence(tx, owner_project, &audit.run_id, &key, audit, redactor)
}

pub fn load_sealed_preregistration(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
) -> Result<Option<StoredSealedPreregistrationRecord>, StorageError> {
    let Some(val) = read.eval_evidence(
        owner_project,
        run_id,
        SEALED_COMPARISON_PREREGISTRATION_EVIDENCE_KEY,
    )?
    else {
        return Ok(None);
    };
    let record: StoredSealedPreregistrationRecord = serde_json::from_value(val).map_err(|_| {
        StorageError::InvalidRecord("corrupt sealed comparison preregistration record".into())
    })?;
    if &record.run_id != run_id {
        return Err(StorageError::ScopeDenied);
    }
    record
        .preregistration
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

pub fn load_sealed_comparison_report(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
) -> Result<Option<StoredSealedComparisonReportRecord>, StorageError> {
    let Some(val) =
        read.eval_evidence(owner_project, run_id, SEALED_COMPARISON_REPORT_EVIDENCE_KEY)?
    else {
        return Ok(None);
    };
    let record: StoredSealedComparisonReportRecord = serde_json::from_value(val).map_err(|_| {
        StorageError::InvalidRecord("corrupt sealed comparison report record".into())
    })?;
    if &record.run_id != run_id {
        return Err(StorageError::ScopeDenied);
    }
    record
        .report
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

/// Resolve provenance retained by a legacy route admission, checking the
/// report's content digest before releasing its sealed-case exclusions.
pub fn load_unique_sealed_report(
    read: &dyn EvalRead,
    digest: &str,
) -> Result<SealedComparisonReport, StorageError> {
    let locations = read.sealed_report_locations(digest)?;
    let [(project, run)] = locations.as_slice() else {
        return Err(StorageError::InvalidRecord(
            "The original adapter comparison report is missing or ambiguous".into(),
        ));
    };
    let stored =
        load_sealed_comparison_report(read, project, run)?.ok_or(StorageError::ScopeDenied)?;
    if stored.report.report_digest != digest
        || stored.report.decision != QualificationDecision::Qualified
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(stored.report)
}

pub fn load_spent_sealed_split(
    read: &dyn EvalRead,
    project: &ProjectId,
    sealed_split_manifest_digest: &str,
) -> Result<Option<SpentSealedSplitRecord>, StorageError> {
    let key = spent_split_evidence_key(sealed_split_manifest_digest)
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let ledger_run_id = spent_split_ledger_run_id();
    let Some(val) = read.eval_evidence(project, &ledger_run_id, &key)? else {
        return Ok(None);
    };
    let record: SpentSealedSplitRecord = serde_json::from_value(val)
        .map_err(|_| StorageError::InvalidRecord("corrupt spent sealed split record".into()))?;
    if record.sealed_split_manifest_digest != sealed_split_manifest_digest {
        return Err(StorageError::ScopeDenied);
    }
    record
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

const PROJECT_SCAN_PAGE_SIZE: u16 = 500;

/// Paginate every project ID in the store across all lifecycles (`Active`, `Archived`, `Deleted`).
pub fn list_all_store_project_ids(
    projects: &dyn ProjectRead,
) -> Result<Vec<ProjectId>, StorageError> {
    let filter = ProjectFilter {
        only: None,
        lifecycles: vec![ACTIVE.into(), ARCHIVED.into(), DELETED.into()],
    };
    let mut out = Vec::new();
    let mut after: Option<ProjectPosition> = None;
    loop {
        let page = projects.projects(&filter, after.as_ref(), PROJECT_SCAN_PAGE_SIZE)?;
        let done = page.len() < usize::from(PROJECT_SCAN_PAGE_SIZE);
        if let Some(last) = page.last() {
            after = Some(ProjectPosition {
                created_at_ms: last.created_at_ms,
                id: last.id.clone(),
            });
        }
        out.extend(page.into_iter().map(|p| p.id));
        if done {
            break;
        }
    }
    Ok(out)
}

/// Check `owner_project` and every project in `source_projects` for an existing spent-split marker.
pub fn find_spent_sealed_split_across_projects(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    source_projects: &[ProjectId],
    sealed_split_manifest_digest: &str,
) -> Result<Option<SpentSealedSplitRecord>, StorageError> {
    let mut projects = source_projects.to_vec();
    projects.push(owner_project.clone());
    for project in normalize_projects(&projects) {
        if let Some(spent) = load_spent_sealed_split(read, &project, sealed_split_manifest_digest)?
        {
            return Ok(Some(spent));
        }
    }
    Ok(None)
}

/// Scan the spent-sealed-split ledger across ALL projects in the store (every lifecycle) from a
/// read snapshot, checking `owner_project` and `source_projects` first and returning the project
/// where the ledger row was found alongside the verified record.
pub fn find_spent_sealed_split_in_snapshot(
    snapshot: &dyn ReadSnapshot,
    owner_project: &ProjectId,
    source_projects: &[ProjectId],
    sealed_split_manifest_digest: &str,
) -> Result<Option<(ProjectId, SpentSealedSplitRecord)>, StorageError> {
    let mut checked = BTreeSet::new();
    let mut priority = source_projects.to_vec();
    priority.push(owner_project.clone());
    for project in normalize_projects(&priority) {
        checked.insert(project.0.as_str().to_owned());
        if let Some(spent) =
            load_spent_sealed_split(snapshot.evals(), &project, sealed_split_manifest_digest)?
        {
            return Ok(Some((project, spent)));
        }
    }
    for project in list_all_store_project_ids(snapshot.projects())? {
        if !checked.insert(project.0.as_str().to_owned()) {
            continue;
        }
        if let Some(spent) =
            load_spent_sealed_split(snapshot.evals(), &project, sealed_split_manifest_digest)?
        {
            return Ok(Some((project, spent)));
        }
    }
    Ok(None)
}

/// Scan the spent-sealed-split ledger across ALL projects in the store (every lifecycle) inside a
/// write transaction, checking `owner_project` and `source_projects` first and returning the
/// project where the ledger row was found alongside the verified record.
pub fn find_spent_sealed_split_in_tx(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    source_projects: &[ProjectId],
    sealed_split_manifest_digest: &str,
) -> Result<Option<(ProjectId, SpentSealedSplitRecord)>, StorageError> {
    let mut checked = BTreeSet::new();
    let mut priority = source_projects.to_vec();
    priority.push(owner_project.clone());
    for project in normalize_projects(&priority) {
        checked.insert(project.0.as_str().to_owned());
        if let Some(spent) =
            load_spent_sealed_split(tx.evals(), &project, sealed_split_manifest_digest)?
        {
            return Ok(Some((project, spent)));
        }
    }
    let store_projects = list_all_store_project_ids(tx.projects())?;
    for project in store_projects {
        if !checked.insert(project.0.as_str().to_owned()) {
            continue;
        }
        if let Some(spent) =
            load_spent_sealed_split(tx.evals(), &project, sealed_split_manifest_digest)?
        {
            return Ok(Some((project, spent)));
        }
    }
    Ok(None)
}

pub fn load_sealed_comparison_refusal(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
    audit_digest: &Digest,
) -> Result<Option<SealedComparisonRefusalAudit>, StorageError> {
    let key = sealed_comparison_refusal_evidence_key(audit_digest);
    let Some(val) = read.eval_evidence(owner_project, run_id, &key)? else {
        return Ok(None);
    };
    let audit: SealedComparisonRefusalAudit = serde_json::from_value(val).map_err(|_| {
        StorageError::InvalidRecord("corrupt sealed comparison refusal audit".into())
    })?;
    if &audit.run_id != run_id || &audit.audit_digest != audit_digest {
        return Err(StorageError::ScopeDenied);
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(audit))
}

// ---------------------------------------------------------------------------
// Internal validation & redaction helpers
// ---------------------------------------------------------------------------

fn normalize_projects(source_projects: &[ProjectId]) -> Vec<ProjectId> {
    let mut out = source_projects.to_vec();
    out.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
    out.dedup();
    out
}

fn persist_redacted_evidence<T: Serialize>(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    key: &str,
    record: &T,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    let body = serde_json::to_value(record).map_err(|_| {
        StorageError::InvalidRecord("cannot serialize sealed comparison evidence".into())
    })?;
    let canonical = jcs::canonicalize(&body)
        .map_err(|e| StorageError::InvalidRecord(format!("canonicalization failed: {e}")))?;
    if assert_redaction_clean(&canonical, redactor).is_err() {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(existing) = tx.evals().eval_evidence(owner_project, run_id, key)? {
        return if existing == body {
            Ok(())
        } else {
            Err(StorageError::ScopeDenied)
        };
    }
    tx.evals().insert_eval_evidence(&EvalEvidence {
        project_id: owner_project.clone(),
        run_id: run_id.clone(),
        key: key.to_owned(),
        body,
        calibration: None,
    })
}

fn validate_bounded_str(
    field: &str,
    value: &str,
    max_bytes: usize,
) -> Result<(), SealedComparisonError> {
    if value.trim().is_empty() {
        return Err(SealedComparisonError::MissingRequiredField(field.into()));
    }
    if value.len() > max_bytes {
        return Err(SealedComparisonError::InvalidField {
            field: field.into(),
            reason: format!("exceeds maximum length of {max_bytes} bytes"),
        });
    }
    Ok(())
}

fn validate_unit_interval(field: &str, value: f64) -> Result<(), SealedComparisonError> {
    if !value.is_finite() || !(0.0..=1.0).contains(&value) {
        return Err(SealedComparisonError::InvalidField {
            field: field.into(),
            reason: "must be finite in [0.0, 1.0]".into(),
        });
    }
    Ok(())
}

fn validate_non_negative_finite(field: &str, value: f64) -> Result<(), SealedComparisonError> {
    if !value.is_finite() || value < 0.0 {
        return Err(SealedComparisonError::InvalidField {
            field: field.into(),
            reason: "must be finite and >= 0.0".into(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::evals::training_pilot::{
        QWEN4_OFFICIAL_BASE_CONFIG_SHA256, QWEN4_OFFICIAL_BASE_REPO, QWEN4_OFFICIAL_BASE_REVISION,
    };

    fn id(s: &str) -> Id {
        Id::try_from(s.to_owned()).unwrap()
    }

    fn project(s: &str) -> ProjectId {
        ProjectId(id(s))
    }

    fn digest_from_label(label: &str) -> Digest {
        let hex = crate::fingerprint::sha256_hex(label.as_bytes());
        Digest::try_from(hex).unwrap()
    }

    fn digest_ref(label: &str) -> String {
        sha256_digest_ref(label.as_bytes())
    }

    fn sample_execution() -> ArmExecutionSpec {
        ArmExecutionSpec {
            tools: vec!["file.read".into(), "git.diff".into(), "shell.run".into()],
            max_turns: 16,
            max_output_tokens: 4096,
            wall_time_budget_ms: 120_000,
            thinking_mode: ThinkingMode::Enabled {
                max_thinking_tokens: 2048,
            },
            role_peers: BTreeMap::from([("reviewer".into(), "qwen4-base-frozen".into())]),
            max_infra_retries: 2,
            temperature: 0.2,
            top_p: 0.95,
        }
    }

    fn sample_bindings(
        evaluated_build: RuntimeBuildBinding,
        offered_build: RuntimeBuildBinding,
        split_label: &str,
    ) -> SealedComparisonBindings {
        SealedComparisonBindings {
            base_model: BaseModelBinding {
                family: BaseModelFamily::Qwen4Moe,
                repo_id: QWEN4_OFFICIAL_BASE_REPO.into(),
                revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
                config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.into(),
            },
            adapter: AdapterBinding {
                adapter_id: "qwen4-grpo-pilot-v1".into(),
                adapter_digest: digest_ref("adapter-weights-v1"),
                peft_config_digest: Some(digest_ref("peft-config-v1")),
                pilot_provenance_digest: Some(digest_ref("pilot-provenance-v1")),
            },
            evaluated_build,
            offered_build,
            sealed_split_manifest_digest: digest_ref(split_label),
            harness_revision: "devworks-harness-rev-9f2a1c0".into(),
            suite_id: id("sealed-devworks-suite"),
            suite_revision: Revision::new(3).unwrap(),
            grader_digest: digest_from_label("sealed-grader-v3"),
        }
    }

    fn native_bf16_build() -> RuntimeBuildBinding {
        RuntimeBuildBinding {
            quantization_tier: BuildQuantizationTier::Bf16,
            runtime_tag: "sceneworks-mlx-0.26".into(),
            backend: "mlx".into(),
            externally_merged: false,
        }
    }

    fn sample_planned_cases(count: usize) -> Vec<SealedCaseSpec> {
        let workflows = [
            WorkflowKind::Chat,
            WorkflowKind::Coding,
            WorkflowKind::Review,
            WorkflowKind::ToolUse,
        ];
        (0..count)
            .map(|i| SealedCaseSpec {
                case_id: id(&format!("sealed-case-{i:03}")),
                case_identity: digest_from_label(&format!("case-ident-{i:03}")),
                lineage_id: id(&format!("lineage-{i:03}")),
                project_id: project("proj-sealed"),
                workflow: workflows[i % workflows.len()],
                split: DatasetSplit::SealedFinal,
                required_seeds: vec![101, 202],
            })
            .collect()
    }

    fn sample_preregistration(
        cases: Vec<SealedCaseSpec>,
        evaluated_build: RuntimeBuildBinding,
        offered_build: RuntimeBuildBinding,
    ) -> SealedComparisonPreregistration {
        let bindings = sample_bindings(evaluated_build, offered_build, "sealed-split-v1");
        let exec = sample_execution();
        let base_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Base,
            frozen_checkpoint_digest: digest_ref("base-weights-v1"),
            mutable_weights: false,
            execution: exec.clone(),
        };
        let adapter_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Adapter,
            frozen_checkpoint_digest: bindings.adapter.adapter_digest.clone(),
            mutable_weights: false,
            execution: exec,
        };
        SealedComparisonPreregistration::build(
            "cmp-sealed-001",
            bindings,
            base_arm,
            adapter_arm,
            cases,
            PreregisteredThresholds {
                confidence_level: 0.95,
                bootstrap_resamples: 1_000,
                min_paired_cases: 16,
                min_coverage: 0.90,
                max_unavailable_rate: 0.10,
                min_correctness_lift: 0.05,
                noninferiority_margin: 0.02,
                max_workflow_regression: 0.05,
                max_broker_refusal_regression: 0.03,
                max_early_completion_regression: 0.03,
            },
            EfficiencyGateSpec {
                primary_metric: EfficiencyMetricKind::WallTimeMs,
                min_relative_reduction: 0.15,
                max_wall_time_regression: Some(0.25),
                max_token_regression: Some(0.25),
                max_turns_regression: Some(0.25),
            },
            BuildParityGateSpec {
                min_parity_samples: 20,
                max_pass_rate_delta: 0.02,
                max_output_divergence: 0.05,
                max_logit_delta: Some(0.05),
            },
            &Redactor::default(),
        )
        .unwrap()
    }

    fn make_attempt(
        seed: u64,
        passed: bool,
        wall_time_ms: u64,
        total_tokens: u64,
        turns_used: u16,
    ) -> SealedAttemptObservation {
        SealedAttemptObservation {
            seed,
            outcome: if passed {
                SealedAttemptOutcome::Passed {
                    turns_used,
                    budget_limit: 16,
                }
            } else {
                SealedAttemptOutcome::Failed {
                    turns_used,
                    budget_limit: 16,
                    reason: "assertion_failed".into(),
                }
            },
            infra_retries_used: 0,
            broker_refusal: false,
            early_completion: false,
            wall_time_ms,
            total_tokens,
            turns_used,
        }
    }

    #[test]
    fn normal_quantile_matches_reference_values() {
        assert!((standard_normal_quantile(0.95) - 1.644_853_626_95).abs() < 1e-6);
        assert!((standard_normal_quantile(0.975) - 1.959_963_984_54).abs() < 1e-6);
        assert!((standard_normal_quantile(0.995) - 2.575_829_303_55).abs() < 1e-6);
        assert!((standard_normal_quantile(0.5) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn qualifies_via_meaningful_correctness_lift_and_is_deterministic() {
        let cases = sample_planned_cases(32);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            // Base passes 50% (even indices), Adapter passes 87.5% (all except i % 8 == 7).
            let b_pass = i % 2 == 0;
            let a_pass = i % 8 != 7;
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, b_pass, 1000, 1200, 6))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, a_pass, 950, 1150, 6))
                    .collect(),
            });
        }

        let report1 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        let report2 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();

        assert_eq!(report1, report2);
        assert_eq!(report1.report_digest, report2.report_digest);
        assert_eq!(report1.decision, QualificationDecision::Qualified);
        assert_eq!(
            report1.qualification_path,
            Some(QualificationPath::MeaningfulCorrectnessLift)
        );
        assert!(report1.failed_gates.is_empty());
        assert!(report1.correctness.delta_ci.lower >= 0.05);
        assert!(report1.workflows.iter().all(|w| w.regression_band_passed));
    }

    #[test]
    fn qualifies_via_noninferiority_with_efficiency_gain() {
        // 200 identical-correctness cases with 30% wall-time/token reduction:
        // paired Wilson/Tango zero-variance guard half-width for n=200 is
        // z^2 / (200 + z^2) = 3.8415 / 203.8415 = 0.0188 < 0.02!
        let cases = sample_planned_cases(200);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let pass = i % 5 != 0; // 80% pass on both arms identically
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 2000, 2400, 10))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 1400, 1700, 7))
                    .collect(),
            });
        }

        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(report.decision, QualificationDecision::Qualified);
        assert_eq!(
            report.qualification_path,
            Some(QualificationPath::NoninferiorityWithEfficiencyGain)
        );
        assert!(report.efficiency.meets_gain_threshold);
        assert!(report.efficiency.wall_time_ms.relative_reduction > 0.29);
        assert!(report.correctness.delta.abs() < 1e-12);
        assert!(report.correctness.delta_ci.lower >= -0.02);
    }

    #[test]
    fn model_budget_exhausted_counts_as_real_failure_not_unavailable() {
        let cases = sample_planned_cases(20);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for c in &cases {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, true, 1000, 1000, 5))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| SealedAttemptObservation {
                        seed: s,
                        outcome: SealedAttemptOutcome::ModelBudgetExhausted {
                            turns_used: 16,
                            budget_limit: 16,
                            tokens_used: 4096,
                            wall_time_ms: 120_000,
                        },
                        infra_retries_used: 0,
                        broker_refusal: false,
                        early_completion: false,
                        wall_time_ms: 120_000,
                        total_tokens: 4096,
                        turns_used: 16,
                    })
                    .collect(),
            });
        }

        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        // Coverage is 100% because ModelBudgetExhausted is evaluable, NOT unavailable!
        assert_eq!(report.adapter_denominators.unavailable_attempts, 0);
        assert_eq!(
            report.adapter_denominators.model_budget_exhausted_attempts,
            40
        );
        assert_eq!(report.adapter_denominators.failed_attempts, 40);
        assert_eq!(report.adapter_denominators.evaluable_attempts, 40);
        assert_eq!(report.paired_denominators.effective_coverage_rate, 1.0);
        assert_eq!(report.correctness.adapter_rate, 0.0);
        assert_eq!(report.decision, QualificationDecision::NonQualifying);
    }

    #[test]
    fn refuses_non_sealed_split_and_arm_asymmetry_and_nan_inputs() {
        let mut cases = sample_planned_cases(4);
        cases[0].split = DatasetSplit::Development;
        let bindings = sample_bindings(native_bf16_build(), native_bf16_build(), "split-bad");
        let exec = sample_execution();
        let base_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Base,
            frozen_checkpoint_digest: digest_ref("base"),
            mutable_weights: false,
            execution: exec.clone(),
        };
        let adapter_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Adapter,
            frozen_checkpoint_digest: bindings.adapter.adapter_digest.clone(),
            mutable_weights: false,
            execution: exec.clone(),
        };
        let err = SealedComparisonPreregistration::build(
            "cmp-bad-split",
            bindings.clone(),
            base_arm.clone(),
            adapter_arm.clone(),
            cases,
            PreregisteredThresholds {
                confidence_level: 0.95,
                bootstrap_resamples: 500,
                min_paired_cases: 4,
                min_coverage: 0.9,
                max_unavailable_rate: 0.1,
                min_correctness_lift: 0.05,
                noninferiority_margin: 0.02,
                max_workflow_regression: 0.05,
                max_broker_refusal_regression: 0.03,
                max_early_completion_regression: 0.03,
            },
            EfficiencyGateSpec {
                primary_metric: EfficiencyMetricKind::WallTimeMs,
                min_relative_reduction: 0.10,
                max_wall_time_regression: None,
                max_token_regression: None,
                max_turns_regression: None,
            },
            BuildParityGateSpec {
                min_parity_samples: 10,
                max_pass_rate_delta: 0.02,
                max_output_divergence: 0.05,
                max_logit_delta: None,
            },
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err,
            SealedComparisonError::NonSealedSplitForbidden {
                split: DatasetSplit::Development,
                ..
            }
        ));

        // Arm asymmetry on max_infra_retries and thinking_mode.
        let mut asym_adapter = adapter_arm.clone();
        asym_adapter.execution.max_infra_retries = 5;
        asym_adapter.execution.thinking_mode = ThinkingMode::Disabled;
        let err2 = SealedComparisonPreregistration::build(
            "cmp-asym",
            bindings.clone(),
            base_arm.clone(),
            asym_adapter,
            sample_planned_cases(4),
            PreregisteredThresholds {
                confidence_level: 0.95,
                bootstrap_resamples: 500,
                min_paired_cases: 4,
                min_coverage: 0.9,
                max_unavailable_rate: 0.1,
                min_correctness_lift: 0.05,
                noninferiority_margin: 0.02,
                max_workflow_regression: 0.05,
                max_broker_refusal_regression: 0.03,
                max_early_completion_regression: 0.03,
            },
            EfficiencyGateSpec {
                primary_metric: EfficiencyMetricKind::WallTimeMs,
                min_relative_reduction: 0.10,
                max_wall_time_regression: None,
                max_token_regression: None,
                max_turns_regression: None,
            },
            BuildParityGateSpec {
                min_parity_samples: 10,
                max_pass_rate_delta: 0.02,
                max_output_divergence: 0.05,
                max_logit_delta: None,
            },
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err2, SealedComparisonError::ArmAsymmetry { .. }));

        // NaN threshold rejected.
        let err3 = SealedComparisonPreregistration::build(
            "cmp-nan",
            bindings,
            base_arm,
            adapter_arm,
            sample_planned_cases(4),
            PreregisteredThresholds {
                confidence_level: f64::NAN,
                bootstrap_resamples: 500,
                min_paired_cases: 4,
                min_coverage: 0.9,
                max_unavailable_rate: 0.1,
                min_correctness_lift: 0.05,
                noninferiority_margin: 0.02,
                max_workflow_regression: 0.05,
                max_broker_refusal_regression: 0.03,
                max_early_completion_regression: 0.03,
            },
            EfficiencyGateSpec {
                primary_metric: EfficiencyMetricKind::WallTimeMs,
                min_relative_reduction: 0.10,
                max_wall_time_regression: None,
                max_token_regression: None,
                max_turns_regression: None,
            },
            BuildParityGateSpec {
                min_parity_samples: 10,
                max_pass_rate_delta: 0.02,
                max_output_divergence: 0.05,
                max_logit_delta: None,
            },
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err3, SealedComparisonError::InvalidField { .. }));
    }

    #[test]
    fn nonqualifying_when_ci_rules_out_both_lift_and_efficiency() {
        // 100 paired cases with identical correctness (delta = 0.0, CI [-0.0370, +0.0370] < 0.05)
        // and NO efficiency gain (same latency/tokens/turns -> relative_reduction = 0.0 < 0.15).
        let cases = sample_planned_cases(100);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let pass = i % 5 != 0;
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 1000, 1200, 6))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 1000, 1200, 6))
                    .collect(),
            });
        }
        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(report.decision, QualificationDecision::NonQualifying);
        assert!(report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::FailedLiftAndNoninferiority { .. }
        )));
    }

    #[test]
    fn efficiency_regression_guard_trips_nonqualifying_even_on_correctness_lift() {
        let cases = sample_planned_cases(32);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, i % 2 == 0, 1000, 1000, 5))
                    .collect(),
            });
            // Adapter lifts correctness strongly, but uses 2x wall time (-100% reduction > 25% guard).
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, true, 2000, 1000, 5))
                    .collect(),
            });
        }
        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(report.decision, QualificationDecision::NonQualifying);
        assert!(!report.efficiency.regression_guards_passed);
        assert!(report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::EfficiencyRegressionGuardTripped {
                metric: EfficiencyMetricKind::WallTimeMs,
                ..
            }
        )));
    }

    #[test]
    fn from_trial_outcome_maps_all_variants_and_refuses_contaminated() {
        let case_id = id("case-bridge");
        let passed = SealedAttemptOutcome::from_trial_outcome(
            ComparisonArmKind::Adapter,
            &case_id,
            1,
            &TrialOutcome::Completed {
                turns_used: 4,
                budget_limit: 16,
            },
            Some(true),
            None,
            800,
            900,
            0,
        )
        .unwrap();
        assert!(passed.is_passed() && passed.is_evaluable());

        let budget = SealedAttemptOutcome::from_trial_outcome(
            ComparisonArmKind::Adapter,
            &case_id,
            2,
            &TrialOutcome::BudgetExhausted {
                budget_turns_used: 16,
                budget_limit: 16,
            },
            None,
            None,
            4096,
            120_000,
            0,
        )
        .unwrap();
        assert!(budget.is_model_budget_exhausted() && budget.is_failed() && budget.is_evaluable());
        assert!(!budget.is_infrastructure_unavailable());

        let infra = SealedAttemptOutcome::from_trial_outcome(
            ComparisonArmKind::Adapter,
            &case_id,
            3,
            &TrialOutcome::InfrastructureFailure {
                infra_error_class: InfraErrorClass::InferenceTransport,
                detail: "connection_reset".into(),
            },
            None,
            None,
            0,
            0,
            1,
        )
        .unwrap();
        assert!(infra.is_infrastructure_unavailable() && !infra.is_evaluable());

        let contam = SealedAttemptOutcome::from_trial_outcome(
            ComparisonArmKind::Adapter,
            &case_id,
            4,
            &TrialOutcome::Contaminated {
                contaminated_resources: vec![],
                turn: 1,
            },
            None,
            None,
            0,
            0,
            0,
        )
        .unwrap_err();
        assert!(matches!(
            contam,
            SealedComparisonError::ContaminatedTrialDetected { .. }
        ));
    }

    #[test]
    fn zero_evaluable_planned_workflow_is_inconclusive_even_when_overall_coverage_passes() {
        // 40 cases: 38 across Chat/Coding/ToolUse + 2 in Review.
        // 100% infra loss hits Review (2/40 = 5% unavailable <= 10%, 38/40 = 95% coverage >= 90%).
        let workflows = [
            WorkflowKind::Chat,
            WorkflowKind::Coding,
            WorkflowKind::ToolUse,
        ];
        let cases: Vec<SealedCaseSpec> = (0..40)
            .map(|i| SealedCaseSpec {
                case_id: id(&format!("wf-zero-case-{i:03}")),
                case_identity: digest_from_label(&format!("wf-zero-ident-{i:03}")),
                lineage_id: id(&format!("wf-zero-lineage-{i:03}")),
                project_id: project("proj-sealed"),
                workflow: if i < 2 {
                    WorkflowKind::Review
                } else {
                    workflows[i % workflows.len()]
                },
                split: DatasetSplit::SealedFinal,
                required_seeds: vec![101, 202],
            })
            .collect();
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());

        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, i % 2 == 0, 1000, 1200, 6))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: if c.workflow == WorkflowKind::Review {
                    c.required_seeds
                        .iter()
                        .map(|&s| SealedAttemptObservation {
                            seed: s,
                            outcome: SealedAttemptOutcome::InfrastructureUnavailable {
                                infra_error_class: InfraErrorClass::InferenceTransport,
                                infra_retries_used: 2,
                                detail: "transport_timeout".into(),
                            },
                            infra_retries_used: 2,
                            broker_refusal: false,
                            early_completion: false,
                            wall_time_ms: 0,
                            total_tokens: 0,
                            turns_used: 0,
                        })
                        .collect()
                } else {
                    c.required_seeds
                        .iter()
                        .map(|&s| make_attempt(s, true, 1000, 1200, 6))
                        .collect()
                },
            });
        }

        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();

        assert!(report.paired_denominators.effective_coverage_rate >= 0.90);
        assert!(report.adapter_denominators.unavailable_rate <= 0.10);
        assert_eq!(report.decision, QualificationDecision::Inconclusive);
        assert_eq!(report.qualification_path, None);
        let review_wf = report
            .workflows
            .iter()
            .find(|w| w.workflow == WorkflowKind::Review)
            .expect("review workflow present");
        assert_eq!(review_wf.planned_cases, 2);
        assert_eq!(review_wf.paired_evaluable_cases, 0);
        assert!(!review_wf.regression_band_passed);
        assert!(report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::InsufficientWorkflowCoverage {
                workflow: WorkflowKind::Review,
                paired_evaluable: 0,
                planned: 2,
            }
        )));
        assert!(!report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::WorkflowRegression {
                workflow: WorkflowKind::Review,
                ..
            }
        )));
    }

    #[test]
    fn zero_variance_wilson_guard_matches_exact_tango_radius_and_blocks_underpowered_noninferiority()
     {
        // n = 100 with 0 discordant pairs at 95% CI:
        // half-width MUST equal z^2 / (n + z^2) ≈ 0.03699 > 0.02 noninferiority margin!
        let cases = sample_planned_cases(100);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            let pass = i % 5 != 0;
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 2000, 2400, 10))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, pass, 1400, 1700, 7))
                    .collect(),
            });
        }

        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();

        let z = standard_normal_quantile(0.975);
        let z2 = z * z;
        let expected_half = z2 / (100.0 + z2);
        assert_eq!(
            report.correctness.delta_ci.method,
            UncertaintyIntervalMethod::PairedBootstrapWithZeroVarianceWilsonGuard
        );
        assert!((report.correctness.delta_ci.lower - (-expected_half)).abs() < 1e-12);
        assert!((report.correctness.delta_ci.upper - expected_half).abs() < 1e-12);
        assert!(report.correctness.delta_ci.lower < -0.02);
        assert_eq!(report.decision, QualificationDecision::Inconclusive);
        assert!(report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::ConfidenceIntervalStraddlesBand { .. }
        )));
    }

    #[test]
    fn rejects_duplicate_case_identity_and_duplicate_lineage_id() {
        let bindings = sample_bindings(native_bf16_build(), native_bf16_build(), "split-dup");
        let exec = sample_execution();
        let base_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Base,
            frozen_checkpoint_digest: digest_ref("base-dup"),
            mutable_weights: false,
            execution: exec.clone(),
        };
        let adapter_arm = FrozenArmConfig {
            arm_kind: ComparisonArmKind::Adapter,
            frozen_checkpoint_digest: bindings.adapter.adapter_digest.clone(),
            mutable_weights: false,
            execution: exec,
        };
        let thresholds = PreregisteredThresholds {
            confidence_level: 0.95,
            bootstrap_resamples: 500,
            min_paired_cases: 2,
            min_coverage: 0.9,
            max_unavailable_rate: 0.1,
            min_correctness_lift: 0.05,
            noninferiority_margin: 0.02,
            max_workflow_regression: 0.05,
            max_broker_refusal_regression: 0.03,
            max_early_completion_regression: 0.03,
        };
        let eff_gate = EfficiencyGateSpec {
            primary_metric: EfficiencyMetricKind::WallTimeMs,
            min_relative_reduction: 0.10,
            max_wall_time_regression: None,
            max_token_regression: None,
            max_turns_regression: None,
        };
        let parity_gate = BuildParityGateSpec {
            min_parity_samples: 10,
            max_pass_rate_delta: 0.02,
            max_output_divergence: 0.05,
            max_logit_delta: None,
        };

        // Duplicate case_identity with distinct case_id and distinct lineage_id.
        let mut dup_identity_cases = sample_planned_cases(4);
        dup_identity_cases[1].case_identity = dup_identity_cases[0].case_identity.clone();
        let err_ident = SealedComparisonPreregistration::build(
            "cmp-dup-identity",
            bindings.clone(),
            base_arm.clone(),
            adapter_arm.clone(),
            dup_identity_cases,
            thresholds.clone(),
            eff_gate.clone(),
            parity_gate.clone(),
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err_ident,
            SealedComparisonError::DuplicateCaseOrSeed { .. }
        ));

        // Duplicate lineage_id with distinct case_id and distinct case_identity.
        let mut dup_lineage_cases = sample_planned_cases(4);
        dup_lineage_cases[2].lineage_id = dup_lineage_cases[0].lineage_id.clone();
        let err_lineage = SealedComparisonPreregistration::build(
            "cmp-dup-lineage",
            bindings,
            base_arm,
            adapter_arm,
            dup_lineage_cases,
            thresholds,
            eff_gate,
            parity_gate,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(
            err_lineage,
            SealedComparisonError::DuplicateCaseOrSeed { .. }
        ));
    }

    #[test]
    fn rejects_observed_budget_limit_mismatch_and_zero_turns_used() {
        let cases = sample_planned_cases(4);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());

        let mk_obs = |arm: ComparisonArmKind, att: SealedAttemptObservation| {
            cases
                .iter()
                .map(|c| ArmCaseObservation {
                    arm,
                    case_id: c.case_id.clone(),
                    case_identity: c.case_identity.clone(),
                    lineage_id: c.lineage_id.clone(),
                    project_id: c.project_id.clone(),
                    workflow: c.workflow,
                    split: DatasetSplit::SealedFinal,
                    attempts: c
                        .required_seeds
                        .iter()
                        .map(|&s| {
                            let mut a = att.clone();
                            a.seed = s;
                            a
                        })
                        .collect(),
                })
                .collect::<Vec<_>>()
        };

        let valid_base = mk_obs(
            ComparisonArmKind::Base,
            make_attempt(0, true, 1000, 1200, 5),
        );

        // 1. Passed with mismatched budget_limit (32 != 16).
        let mut bad_passed = make_attempt(0, true, 1000, 1200, 5);
        bad_passed.outcome = SealedAttemptOutcome::Passed {
            turns_used: 5,
            budget_limit: 32,
        };
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, bad_passed),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::ArmAsymmetry { .. }));

        // 2. Failed with mismatched budget_limit (8 != 16).
        let mut bad_failed = make_attempt(0, false, 1000, 1200, 5);
        bad_failed.outcome = SealedAttemptOutcome::Failed {
            turns_used: 5,
            budget_limit: 8,
            reason: "failed".into(),
        };
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, bad_failed),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::ArmAsymmetry { .. }));

        // 3. ModelBudgetExhausted with mismatched budget_limit (24 != 16).
        let bad_budget = SealedAttemptObservation {
            seed: 0,
            outcome: SealedAttemptOutcome::ModelBudgetExhausted {
                turns_used: 16,
                budget_limit: 24,
                tokens_used: 4096,
                wall_time_ms: 120_000,
            },
            infra_retries_used: 0,
            broker_refusal: false,
            early_completion: false,
            wall_time_ms: 120_000,
            total_tokens: 4096,
            turns_used: 16,
        };
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, bad_budget),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::ArmAsymmetry { .. }));

        // 4. Passed with turns_used == 0 rejected.
        let zero_turns_passed = make_attempt(0, true, 1000, 1200, 0);
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, zero_turns_passed),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::InvalidField { .. }));

        // 5. Failed with turns_used == 0 rejected.
        let zero_turns_failed = make_attempt(0, false, 1000, 1200, 0);
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, zero_turns_failed),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::InvalidField { .. }));

        // 6. ModelBudgetExhausted with turns_used == 0 rejected.
        let zero_turns_budget = SealedAttemptObservation {
            seed: 0,
            outcome: SealedAttemptOutcome::ModelBudgetExhausted {
                turns_used: 0,
                budget_limit: 16,
                tokens_used: 4096,
                wall_time_ms: 120_000,
            },
            infra_retries_used: 0,
            broker_refusal: false,
            early_completion: false,
            wall_time_ms: 120_000,
            total_tokens: 4096,
            turns_used: 0,
        };
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &valid_base,
            &mk_obs(ComparisonArmKind::Adapter, zero_turns_budget),
            None,
            None,
            &Redactor::default(),
        )
        .unwrap_err();
        assert!(matches!(err, SealedComparisonError::InvalidField { .. }));
    }

    #[test]
    fn build_parity_rejects_mismatched_base_revision_checkpoint_harness_and_grader() {
        let cases = sample_planned_cases(32);
        let eval_bf16 = native_bf16_build();
        let offered_q4 = RuntimeBuildBinding {
            quantization_tier: BuildQuantizationTier::Q4,
            runtime_tag: "sceneworks-mlx-0.26".into(),
            backend: "mlx".into(),
            externally_merged: false,
        };
        let prereg = sample_preregistration(cases.clone(), eval_bf16.clone(), offered_q4.clone());

        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, i % 2 == 0, 1000, 1200, 6))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, true, 1000, 1200, 6))
                    .collect(),
            });
        }

        let valid_parity = BuildParityEvidence {
            offered_build: offered_q4,
            evaluated_build: eval_bf16,
            base_model: prereg.bindings.base_model.clone(),
            base_checkpoint_digest: prereg.base_arm.frozen_checkpoint_digest.clone(),
            adapter_digest: prereg.bindings.adapter.adapter_digest.clone(),
            harness_revision: prereg.bindings.harness_revision.clone(),
            grader_digest: prereg.bindings.grader_digest.clone(),
            sample_count: 32,
            measured_pass_rate_delta: 0.01,
            measured_output_divergence: 0.02,
            measured_max_logit_delta: Some(0.02),
            parity_evidence_digest: digest_ref("parity-valid"),
        };

        let ok = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            Some(&valid_parity),
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(ok.decision, QualificationDecision::Qualified);
        assert!(ok.build_parity.parity_passed);

        // 1. Mismatched base_model.revision
        let mut bad_rev = valid_parity.clone();
        bad_rev.base_model.revision = "different-base-revision".into();
        let r1 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            Some(&bad_rev),
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(r1.decision, QualificationDecision::NonQualifying);
        assert!(!r1.build_parity.parity_passed);
        assert!(r1.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::MissingOrFailedBuildParity { .. }
        )));

        // 2. Mismatched base_checkpoint_digest
        let mut bad_ckpt = valid_parity.clone();
        bad_ckpt.base_checkpoint_digest = digest_ref("other-base-checkpoint");
        let r2 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            Some(&bad_ckpt),
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(r2.decision, QualificationDecision::NonQualifying);
        assert!(!r2.build_parity.parity_passed);

        // 3. Mismatched harness_revision
        let mut bad_harness = valid_parity.clone();
        bad_harness.harness_revision = "devworks-harness-old-rev".into();
        let r3 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            Some(&bad_harness),
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(r3.decision, QualificationDecision::NonQualifying);
        assert!(!r3.build_parity.parity_passed);

        // 4. Mismatched grader_digest
        let mut bad_grader = valid_parity;
        bad_grader.grader_digest = digest_from_label("different-grader-v99");
        let r4 = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            Some(&bad_grader),
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(r4.decision, QualificationDecision::NonQualifying);
        assert!(!r4.build_parity.parity_passed);
    }

    #[test]
    fn efficiency_regression_guard_trips_on_zero_base_positive_adapter_wall_time() {
        let cases = sample_planned_cases(32);
        let mut prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        // Even with a very loose regression threshold (500%), base=0 -> adapter=10_000 MUST trip!
        prereg.efficiency_gate.max_wall_time_regression = Some(5.0);
        prereg.preregistration_digest = prereg.compute_digest().unwrap();

        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, i % 2 == 0, 0, 1000, 5))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, true, 10_000, 1000, 5))
                    .collect(),
            });
        }

        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .unwrap();
        assert_eq!(report.decision, QualificationDecision::NonQualifying);
        assert!(report.efficiency.wall_time_ms.unbounded_regression);
        assert!(
            report
                .efficiency
                .wall_time_ms
                .relative_reduction
                .is_finite()
        );
        assert!(
            report
                .efficiency
                .wall_time_ms
                .relative_reduction_ci
                .lower
                .is_finite()
        );
        assert!(!report.efficiency.regression_guards_passed);
        assert!(report.failed_gates.iter().any(|g| matches!(
            g,
            QualificationGateFailure::EfficiencyRegressionGuardTripped {
                metric: EfficiencyMetricKind::WallTimeMs,
                ..
            }
        )));
        report.verify_digest().unwrap();
        assert!(report.canonical_json().is_ok());
    }

    #[test]
    fn wilson_score_interval_and_normal_quantile_guard_non_finite_and_invalid_inputs() {
        assert_eq!(standard_normal_quantile(f64::NAN), 0.0);
        assert_eq!(standard_normal_quantile(f64::INFINITY), 0.0);
        assert_eq!(standard_normal_quantile(f64::NEG_INFINITY), 0.0);

        for (p, n, conf) in [
            (0.5, 0.0, 0.95),
            (0.5, -10.0, 0.95),
            (0.5, f64::NAN, 0.95),
            (0.5, f64::INFINITY, 0.95),
            (f64::NAN, 50.0, 0.95),
            (f64::INFINITY, 50.0, 0.95),
            (0.5, 50.0, f64::NAN),
            (0.5, 50.0, f64::INFINITY),
        ] {
            let ci = wilson_score_interval(p, n, conf);
            assert_eq!(ci.lower, 0.0);
            assert_eq!(ci.upper, 1.0);
            assert!(ci.confidence_level.is_finite());
        }
    }

    #[test]
    fn over_budget_wall_time_passed_observation_is_rejected_while_model_budget_exhausted_is_allowed()
     {
        let cases = sample_planned_cases(32);
        let prereg =
            sample_preregistration(cases.clone(), native_bf16_build(), native_bf16_build());
        let budget_ms = prereg.base_arm.execution.wall_time_budget_ms;
        assert_eq!(budget_ms, prereg.adapter_arm.execution.wall_time_budget_ms);

        let mut base_obs = Vec::new();
        let mut adapter_obs = Vec::new();
        for (i, c) in cases.iter().enumerate() {
            base_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Base,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| make_attempt(s, i % 2 == 0, 10_000, 1000, 5))
                    .collect(),
            });
            adapter_obs.push(ArmCaseObservation {
                arm: ComparisonArmKind::Adapter,
                case_id: c.case_id.clone(),
                case_identity: c.case_identity.clone(),
                lineage_id: c.lineage_id.clone(),
                project_id: c.project_id.clone(),
                workflow: c.workflow,
                split: DatasetSplit::SealedFinal,
                attempts: c
                    .required_seeds
                    .iter()
                    .map(|&s| {
                        let wall_ms = if i == 0 { budget_ms + 1 } else { 10_000 };
                        make_attempt(s, true, wall_ms, 1000, 1)
                    })
                    .collect(),
            });
        }

        // Adapter `Passed` observation exceeding `wall_time_budget_ms` MUST fail closed.
        let err = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .expect_err("adapter Passed attempt exceeding wall_time_budget_ms MUST be rejected");
        match err {
            SealedComparisonError::ArmAsymmetry { mismatches } => {
                assert!(
                    mismatches.iter().any(|m| m.contains("wall_time_ms")
                        && m.contains("preregistered_wall_time_budget_ms")),
                    "expected wall_time_ms mismatch, got {mismatches:?}"
                );
            }
            other => panic!("expected ArmAsymmetry for wall-time breach, got {other:?}"),
        }

        // Recording the over-budget attempt honestly as `ModelBudgetExhausted` succeeds and
        // counts it as a model failure in the evaluable denominator.
        for att in &mut adapter_obs[0].attempts {
            att.outcome = SealedAttemptOutcome::ModelBudgetExhausted {
                turns_used: att.turns_used,
                budget_limit: prereg.adapter_arm.execution.max_turns,
                tokens_used: att.total_tokens,
                wall_time_ms: att.wall_time_ms,
            };
        }
        let report = evaluate_sealed_comparison(
            &prereg,
            &prereg.preregistration_digest,
            &base_obs,
            &adapter_obs,
            None,
            None,
            &Redactor::default(),
        )
        .expect("ModelBudgetExhausted at/over wall_time_budget_ms must be accepted");
        assert!(report.adapter_denominators.model_budget_exhausted_attempts > 0);
    }
}
