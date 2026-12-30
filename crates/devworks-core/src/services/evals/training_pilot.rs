//! Bounded Qwen4-35B-A3B / Qwen3.8-27B GRPO LoRA training pilot contracts, baseline probing,
//! deterministic batch construction, atomic committed resume validation, clean PEFT export,
//! provenance manifests, and `eval_evidence` persistence (DW-476 / DW-F23 E4).
//!
//! Wire and artifact schemas align strictly with `SceneWorks/inference` (`SW-F383`):
//! - `devworks.rollout_interchange.v1` (input rollout episodes from DW-475)
//! - `sceneworks.llm_lora_job.v1` (pinned native training job specification)
//! - `sceneworks.llm_lora_resume.v1` (disjoint atomic committed resume directory with
//!   `resume_state.json`, `optimizer_state.safetensors`, `policy_state.json`, `complete.json`)
//! - PEFT 0.22 pure adapter output (`adapter_config.json` + `adapter_model.safetensors` ONLY)
//!
//! Fail-closed guarantees:
//! - Refuses `DatasetSplit::SealedFinal` unconditionally across configs, train/dev bundles,
//!   baseline probes, dry-run batch builds, and candidate evaluations, emitting sanitized
//!   content-addressed refusal audits.
//! - Enforces default Qwen4-35B-A3B bf16 projection policy (attention + Gated DeltaNet + shared
//!   expert) while refusing any attempt to adapt frozen families (routed experts, router,
//!   lookup table, residual mixing, sparse attention index, MTP head, vision encoder,
//!   embeddings/lm_head). Accepts Qwen3.8-27B bf16 with the exact same configuration schema.
//! - Enforces pre-dispatch `max_gpu_seconds`, `max_steps`, and `max_spend_usd` caps before
//!   dispatch and before every step.
//! - Resumes ONLY from verified `CheckpointStatus::Committed` resume bundles whose `complete.json`
//!   SHA-256 manifest, `checkpoint_digest`, `job_identity_digest`, base/template/dataset/policy
//!   identities, and PEFT adapter binding match exactly.
//! - Stops cleanly without weight mutation or bogus checkpoint publication when zero eligible
//!   (`usable`) groups exist, recording exact `flat`/`invalid`/`unavailable` rejection counts
//!   and explicit missing acceptance evidence.

use crate::{
    authority::redact::Redactor,
    fingerprint::{canonical_digest, sha256_hex},
    jcs,
    ports::storage::{EvalEvidence, EvalRead, StorageError, WriteTransaction},
    protocol::{Id, ProjectId, provider::Digest},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

pub use super::rollout_capture::{
    BaseModelFamily, DataPermissionBinding, DatasetSplit, EpisodeOutcomeKind, PolicyIdentity,
    ROLLOUT_INTERCHANGE_SCHEMA_VERSION, RewardRecord, RolloutDestination, RolloutEpisode,
    RolloutFinishReason, RolloutInterchangeBundle, RolloutTurn, SamplingSupport,
    SamplingSupportKind, TaskIdentity, TemplateIdentity, ToolReceiptRef, is_valid_digest_ref,
    is_valid_sha256_hex, sha256_digest_ref,
};

/// Schema version for bounded training pilot run configurations.
pub const TRAINING_PILOT_CONFIG_SCHEMA_VERSION: &str = "devworks.training_pilot_config.v1";
/// Schema version for baseline group probe reports (`usable`/`flat`/`invalid`/`unavailable`).
pub const TRAINING_PILOT_PROBE_SCHEMA_VERSION: &str = "devworks.training_pilot_probe.v1";
/// Schema version for deterministic dry-run / materialized GRPO training batches.
pub const TRAINING_PILOT_BATCH_SCHEMA_VERSION: &str = "devworks.grpo_training_batch.v1";
/// Schema version for bounded pilot run receipts persisted in `eval_evidence`.
pub const TRAINING_PILOT_RECEIPT_SCHEMA_VERSION: &str = "devworks.training_pilot_receipt.v1";
/// Schema version for complete checkpoint provenance manifests.
pub const TRAINING_PILOT_PROVENANCE_SCHEMA_VERSION: &str = "devworks.training_pilot_provenance.v1";
/// Schema version for sanitized pilot refusal audits.
pub const TRAINING_PILOT_REFUSAL_SCHEMA_VERSION: &str = "devworks.training_pilot_refusal.v1";

/// Exact `SceneWorks/inference` (`SW-F383`) native training job schema version.
pub const NATIVE_TRAINING_JOB_SCHEMA_VERSION: &str = "sceneworks.llm_lora_job.v1";
/// Exact `SceneWorks/inference` (`SW-F383`) atomic committed resume schema version.
pub const NATIVE_RESUME_STATE_SCHEMA_VERSION: &str = "sceneworks.llm_lora_resume.v1";
/// Pinned `SceneWorks/inference` deterministic RNG stream version.
pub const TRAINING_RNG_STREAM_VERSION: &str = "sceneworks.training_rng.splitmix64.v1";

/// Pinned official HuggingFace repository for Qwen4-35B-A3B bf16.
pub const QWEN4_OFFICIAL_BASE_REPO: &str = "Qwen/Qwen4-35B-A3B";
/// Pinned official immutable commit for Qwen4-35B-A3B bf16.
pub const QWEN4_OFFICIAL_BASE_REVISION: &str = "849378c8db0d4537b7c6731738147378729d8920";
/// Pinned SHA-256 of `config.json` in `Qwen/Qwen4-35B-A3B@849378c8db0d4537b7c6731738147378729d8920`.
pub const QWEN4_OFFICIAL_BASE_CONFIG_SHA256: &str =
    "14f1a7430d1af641c545ad54bff3c0541994dc5a8061cd58245ff6f484a0b1ba";

/// Pinned official HuggingFace repository for Qwen3.8-27B bf16.
pub const QWEN38_OFFICIAL_BASE_REPO: &str = "Qwen/Qwen3.8-27B";
/// Pinned official immutable commit for Qwen3.8-27B bf16.
pub const QWEN38_OFFICIAL_BASE_REVISION: &str = "1d4bf0f2ff6012fd82039f2fa52739d0dd7c60c0";
/// Pinned SHA-256 of `config.json` in `Qwen/Qwen3.8-27B@1d4bf0f2ff6012fd82039f2fa52739d0dd7c60c0`.
pub const QWEN38_OFFICIAL_BASE_CONFIG_SHA256: &str =
    "191e0af232104ed8b65258cf3fb2b842e288008baca7633c11b82a1ac7203aab";

/// Publisher projection names from the pinned layer schedule. The GDP layers
/// also use wq and wo, so bare suffixes would select an additional 32 layers.
pub const NANO_PILOT_TARGET_MODULES: [&str; 16] = [
    "layers.5.attention.wq",
    "layers.5.attention.wo",
    "layers.12.attention.wq",
    "layers.12.attention.wo",
    "layers.21.attention.wq",
    "layers.21.attention.wo",
    "layers.30.attention.wq",
    "layers.30.attention.wo",
    "layers.39.attention.wq",
    "layers.39.attention.wo",
    "layers.48.attention.wq",
    "layers.48.attention.wo",
    "layers.57.attention.wq",
    "layers.57.attention.wo",
    "layers.64.attention.wq",
    "layers.64.attention.wo",
];

pub const NANO_PILOT_FROZEN_MODULE_FAMILIES: &[&str] = &[
    "vision_encoder",
    "mtp_layers",
    "router",
    "embeddings",
    "lm_head",
];

/// Default base rollout attempts per training case required by DW-476.
pub const DEFAULT_BASE_ATTEMPTS_PER_CASE: usize = 4;

/// Symmetric log-ratio clamp shared with `SceneWorks/inference` GRPO math.
pub const GRPO_LOG_RATIO_CLAMP: f64 = 20.0;

/// Exact PEFT 0.22 filenames permitted inside an exported PEFT adapter directory.
pub const PEFT_ADAPTER_CONFIG_FILENAME: &str = "adapter_config.json";
pub const PEFT_ADAPTER_WEIGHTS_FILENAME: &str = "adapter_model.safetensors";

/// Exact filenames inside a committed `sceneworks.llm_lora_resume.v1` directory.
pub const RESUME_STATE_FILENAME: &str = "resume_state.json";
pub const RESUME_OPTIMIZER_FILENAME: &str = "optimizer_state.safetensors";
pub const RESUME_POLICY_FILENAME: &str = "policy_state.json";
pub const RESUME_COMPLETE_FILENAME: &str = "complete.json";

/// Upper bound on parsed `.safetensors` JSON headers (64 MiB).
pub const MAX_SAFETENSORS_HEADER_BYTES: usize = 64 * 1024 * 1024;

/// Default trainable projections for the bounded Qwen4-35B-A3B bf16 pilot:
/// attention (`self_attn.*`), Gated DeltaNet (`linear_attn.*`), and shared expert
/// (`mlp.shared_expert.*`).
pub const QWEN4_PILOT_TARGET_MODULES: [&str; 12] = [
    "self_attn.q_proj",
    "self_attn.k_proj",
    "self_attn.v_proj",
    "self_attn.o_proj",
    "linear_attn.in_proj_qkv",
    "linear_attn.in_proj_z",
    "linear_attn.in_proj_a",
    "linear_attn.in_proj_b",
    "linear_attn.out_proj",
    "mlp.shared_expert.gate_proj",
    "mlp.shared_expert.up_proj",
    "mlp.shared_expert.down_proj",
];

/// Default trainable projections for Qwen3.8-27B bf16 using the same pilot schema:
/// attention (`self_attn.*`), Gated DeltaNet (`linear_attn.*`), and dense MLP (`mlp.*`).
pub const QWEN38_PILOT_TARGET_MODULES: [&str; 12] = [
    "self_attn.q_proj",
    "self_attn.k_proj",
    "self_attn.v_proj",
    "self_attn.o_proj",
    "linear_attn.in_proj_qkv",
    "linear_attn.in_proj_z",
    "linear_attn.in_proj_a",
    "linear_attn.in_proj_b",
    "linear_attn.out_proj",
    "mlp.gate_proj",
    "mlp.up_proj",
    "mlp.down_proj",
];

/// Architectural module families explicitly kept frozen during the bounded Qwen4-35B-A3B pilot.
pub const QWEN4_PILOT_FROZEN_MODULE_FAMILIES: [&str; 8] = [
    "routed_experts",
    "router",
    "lookup_table",
    "residual_mixing",
    "sparse_attention_index",
    "mtp_head",
    "vision_encoder",
    "embeddings_and_lm_head",
];

/// Architectural module families explicitly kept frozen during Qwen3.8-27B dry-run/pilot runs.
pub const QWEN38_PILOT_FROZEN_MODULE_FAMILIES: [&str; 2] =
    ["vision_encoder", "embeddings_and_lm_head"];

/// Storage keys under `eval_evidence` (no SQLite migration required).
pub const TRAINING_PILOT_PROBE_EVIDENCE_KEY: &str = "training_pilot/probe";
pub const TRAINING_PILOT_RECEIPT_EVIDENCE_KEY: &str = "training_pilot/receipt";
pub const TRAINING_PILOT_PROVENANCE_EVIDENCE_KEY: &str = "training_pilot/provenance";
pub const TRAINING_PILOT_REFUSAL_EVIDENCE_PREFIX: &str = "training_pilot/refusal";

/// Content-addressed storage key for a pilot refusal audit record.
pub fn pilot_refusal_evidence_key(audit_digest: &Digest) -> String {
    format!(
        "{TRAINING_PILOT_REFUSAL_EVIDENCE_PREFIX}/{}",
        audit_digest.as_str()
    )
}

static STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

// ---------------------------------------------------------------------------
// Error taxonomy
// ---------------------------------------------------------------------------

/// Fail-closed validation, refusal, checkpoint, and PEFT errors for DW-476.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrainingPilotError {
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
    SealedFinalSplitForbidden,
    InvalidSplitAssignment {
        field: String,
        found: DatasetSplit,
    },
    SplitContamination(String),
    UnauthorizedPermissions(String),
    SecretDetected,
    InvalidBaseSpec(String),
    UnsupportedOrFrozenTarget {
        target: String,
        reason: String,
    },
    InvalidLoraSpec(String),
    InvalidResourceCaps(String),
    PreDispatchCapExceeded {
        cap: String,
        reason: String,
    },
    OverlappingArtifactDirectories {
        peft_dir: String,
        resume_dir: String,
    },
    IncompleteResumeState {
        path: String,
        reason: String,
    },
    NonCommittedResumeStatus {
        path: String,
        status: CheckpointStatus,
    },
    CorruptResumeState {
        path: String,
        reason: String,
    },
    SymlinkNotAllowed(String),
    ResumeIdentityConflict {
        field: String,
        expected: String,
        found: String,
    },
    PeftVerificationFailed(String),
    FrozenBaseMutated {
        before: String,
        after: String,
    },
    UnexpectedTensorMutation(String),
    CanonicalizationFailed(String),
    IntegrityViolation(String),
    Io {
        path: String,
        reason: String,
    },
}

impl TrainingPilotError {
    /// Stable machine-readable refusal reason code for persisted refusal audits.
    pub fn reason_code(&self) -> &'static str {
        match self {
            Self::UnsupportedSchemaVersion { .. } => "unsupported_schema_version",
            Self::MissingRequiredField(_) => "missing_required_field",
            Self::InvalidField { .. } => "invalid_field",
            Self::InvalidDigest { .. } => "invalid_digest",
            Self::SealedFinalSplitForbidden => "sealed_final_split_forbidden",
            Self::InvalidSplitAssignment { .. } => "invalid_split_assignment",
            Self::SplitContamination(_) => "split_contamination",
            Self::UnauthorizedPermissions(_) => "unauthorized_permissions",
            Self::SecretDetected => "secret_detected",
            Self::InvalidBaseSpec(_) => "invalid_base_spec",
            Self::UnsupportedOrFrozenTarget { .. } => "unsupported_or_frozen_target",
            Self::InvalidLoraSpec(_) => "invalid_lora_spec",
            Self::InvalidResourceCaps(_) => "invalid_resource_caps",
            Self::PreDispatchCapExceeded { .. } => "pre_dispatch_cap_exceeded",
            Self::OverlappingArtifactDirectories { .. } => "overlapping_artifact_directories",
            Self::IncompleteResumeState { .. } => "incomplete_resume_state",
            Self::NonCommittedResumeStatus { .. } => "non_committed_resume_status",
            Self::CorruptResumeState { .. } => "corrupt_resume_state",
            Self::SymlinkNotAllowed(_) => "symlink_not_allowed",
            Self::ResumeIdentityConflict { .. } => "resume_identity_conflict",
            Self::PeftVerificationFailed(_) => "peft_verification_failed",
            Self::FrozenBaseMutated { .. } => "frozen_base_mutated",
            Self::UnexpectedTensorMutation(_) => "unexpected_tensor_mutation",
            Self::CanonicalizationFailed(_) => "canonicalization_failed",
            Self::IntegrityViolation(_) => "integrity_violation",
            Self::Io { .. } => "io_error",
        }
    }
}

impl fmt::Display for TrainingPilotError {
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
            Self::SealedFinalSplitForbidden => {
                write!(
                    f,
                    "dataset split `sealed_final` is strictly forbidden in training pilots"
                )
            }
            Self::InvalidSplitAssignment { field, found } => write!(
                f,
                "invalid split assignment for `{field}`: `{}`",
                found.as_str()
            ),
            Self::SplitContamination(msg) => write!(f, "split contamination detected: {msg}"),
            Self::UnauthorizedPermissions(msg) => write!(f, "unauthorized training data: {msg}"),
            Self::SecretDetected => write!(f, "secret detected by redactor scan"),
            Self::InvalidBaseSpec(msg) => write!(f, "invalid base model specification: {msg}"),
            Self::UnsupportedOrFrozenTarget { target, reason } => {
                write!(f, "unsupported or frozen LoRA target `{target}`: {reason}")
            }
            Self::InvalidLoraSpec(msg) => write!(f, "invalid LoRA specification: {msg}"),
            Self::InvalidResourceCaps(msg) => write!(f, "invalid resource caps: {msg}"),
            Self::PreDispatchCapExceeded { cap, reason } => {
                write!(f, "pre-dispatch cap `{cap}` exceeded: {reason}")
            }
            Self::OverlappingArtifactDirectories {
                peft_dir,
                resume_dir,
            } => write!(
                f,
                "resume directory `{resume_dir}` overlaps PEFT directory `{peft_dir}`"
            ),
            Self::IncompleteResumeState { path, reason } => {
                write!(f, "incomplete resume state at `{path}`: {reason}")
            }
            Self::NonCommittedResumeStatus { path, status } => write!(
                f,
                "refusing resume from non-committed status `{status:?}` at `{path}`"
            ),
            Self::CorruptResumeState { path, reason } => {
                write!(f, "corrupt resume state at `{path}`: {reason}")
            }
            Self::SymlinkNotAllowed(path) => {
                write!(f, "symlink refused inside artifact directory `{path}`")
            }
            Self::ResumeIdentityConflict {
                field,
                expected,
                found,
            } => write!(
                f,
                "resume identity conflict on `{field}`: expected `{expected}`, found `{found}`"
            ),
            Self::PeftVerificationFailed(msg) => write!(f, "PEFT verification failed: {msg}"),
            Self::FrozenBaseMutated { before, after } => write!(
                f,
                "frozen base weights mutated: before `{before}` != after `{after}`"
            ),
            Self::UnexpectedTensorMutation(name) => {
                write!(
                    f,
                    "unexpected tensor mutation outside declared LoRA targets: `{name}`"
                )
            }
            Self::CanonicalizationFailed(msg) => write!(f, "canonicalization failed: {msg}"),
            Self::IntegrityViolation(msg) => write!(f, "integrity violation: {msg}"),
            Self::Io { path, reason } => write!(f, "I/O error at `{path}`: {reason}"),
        }
    }
}

impl std::error::Error for TrainingPilotError {}

// ---------------------------------------------------------------------------
// Base model, LoRA, toolchain, optimizer, sampler, grouping, and caps configs
// ---------------------------------------------------------------------------

/// Training objective aligned with `sceneworks.llm_lora_job.v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrainingObjectiveKind {
    SupervisedLora,
    Grpo,
}

/// Pinned base model specification aligned with `SW-F383` (`TrainingBaseSpec`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingBaseSpec {
    pub family: BaseModelFamily,
    pub repo_id: String,
    pub revision: String,
    pub config_sha256: String,
    /// Storage precision of the pinned training base.
    pub build_dtype: String,
    /// Opt-in flag for non-official synthetic/fixture bases during unit/dry-run validation.
    #[serde(default)]
    pub proof_base: bool,
}

impl TrainingBaseSpec {
    /// Pinned official `Qwen/Qwen4-35B-A3B` bf16 base model specification.
    pub fn official_qwen4() -> Self {
        Self {
            family: BaseModelFamily::Qwen4Moe,
            repo_id: QWEN4_OFFICIAL_BASE_REPO.to_owned(),
            revision: QWEN4_OFFICIAL_BASE_REVISION.to_owned(),
            config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.to_owned(),
            build_dtype: "bf16".to_owned(),
            proof_base: false,
        }
    }

    /// Pinned official `Qwen/Qwen3.8-27B` bf16 base model specification.
    pub fn official_qwen38() -> Self {
        Self {
            family: BaseModelFamily::Qwen38Dense,
            repo_id: QWEN38_OFFICIAL_BASE_REPO.to_owned(),
            revision: QWEN38_OFFICIAL_BASE_REVISION.to_owned(),
            config_sha256: QWEN38_OFFICIAL_BASE_CONFIG_SHA256.to_owned(),
            build_dtype: "bf16".to_owned(),
            proof_base: false,
        }
    }

    pub fn official_nemo_chonk_nano() -> Self {
        use super::rollout_capture::nano;
        Self {
            family: BaseModelFamily::NemoChonkNano,
            repo_id: nano::REPO.into(),
            revision: nano::REVISION.into(),
            config_sha256: nano::CONFIG_SHA256.into(),
            build_dtype: "mxfp4_mxfp8".into(),
            proof_base: false,
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        if self.family == BaseModelFamily::NemoChonkNano {
            if *self != Self::official_nemo_chonk_nano() {
                return Err(TrainingPilotError::InvalidBaseSpec(
                    "expected the official mixed-precision Nano checkpoint".into(),
                ));
            }
            return Ok(());
        }
        if self.build_dtype.trim() != "bf16" {
            return Err(TrainingPilotError::InvalidBaseSpec(format!(
                "native LoRA training requires build_dtype `bf16`, got `{}`",
                self.build_dtype
            )));
        }
        let repo = require_non_empty("base.repo_id", &self.repo_id)?;
        let rev = require_non_empty("base.revision", &self.revision)?;
        let cfg_sha = require_sha256_hex("base.config_sha256", &self.config_sha256)?;
        if !self.proof_base {
            let (expected_repo, expected_rev, expected_cfg) = match self.family {
                BaseModelFamily::Qwen4Moe => (
                    QWEN4_OFFICIAL_BASE_REPO,
                    QWEN4_OFFICIAL_BASE_REVISION,
                    QWEN4_OFFICIAL_BASE_CONFIG_SHA256,
                ),
                BaseModelFamily::NemoChonkNano => unreachable!("validated above"),
                BaseModelFamily::Qwen38Dense => (
                    QWEN38_OFFICIAL_BASE_REPO,
                    QWEN38_OFFICIAL_BASE_REVISION,
                    QWEN38_OFFICIAL_BASE_CONFIG_SHA256,
                ),
            };
            if !repo.eq_ignore_ascii_case(expected_repo) {
                return Err(TrainingPilotError::InvalidBaseSpec(format!(
                    "{} base repo `{repo}` != pinned official `{expected_repo}`",
                    self.family.as_str()
                )));
            }
            if rev != expected_rev {
                return Err(TrainingPilotError::InvalidBaseSpec(format!(
                    "{} base revision `{rev}` != pinned official `{expected_rev}`",
                    self.family.as_str()
                )));
            }
            if cfg_sha != expected_cfg {
                return Err(TrainingPilotError::InvalidBaseSpec(format!(
                    "{} base config_sha256 `{cfg_sha}` != pinned official `{expected_cfg}`",
                    self.family.as_str()
                )));
            }
        }
        Ok(())
    }

    pub fn canonical(&self) -> Result<Self, TrainingPilotError> {
        self.validate()?;
        Ok(Self {
            family: self.family,
            repo_id: self.repo_id.trim().to_owned(),
            revision: self.revision.trim().to_owned(),
            config_sha256: self.config_sha256.trim().to_owned(),
            build_dtype: self.build_dtype.trim().to_owned(),
            proof_base: self.proof_base,
        })
    }
}

/// LoRA configuration aligned with `sceneworks.llm_lora_job.v1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoraTrainingSpec {
    pub rank: u32,
    pub alpha: f64,
    pub use_rslora: bool,
    #[serde(default)]
    pub target_modules: Vec<String>,
    #[serde(default)]
    pub target_parameters: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rank_pattern: BTreeMap<String, u32>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub alpha_pattern: BTreeMap<String, f64>,
    pub init_seed: u64,
}

impl LoraTrainingSpec {
    /// Default pilot LoRA target projection set for `family`.
    ///
    /// - Qwen4-35B-A3B: attention, Gated DeltaNet, and shared expert projections; routed experts
    ///   and all non-LoRA architectural modules remain frozen (`target_parameters` empty).
    /// - Qwen3.8-27B: attention, Gated DeltaNet, and dense MLP projections.
    /// - Nano: sparse-attention query and output projections on the eight pinned layers.
    pub fn default_for_family(
        family: BaseModelFamily,
        rank: u32,
        alpha: f64,
        init_seed: u64,
    ) -> Self {
        let targets: &[&str] = match family {
            BaseModelFamily::Qwen4Moe => &QWEN4_PILOT_TARGET_MODULES,
            BaseModelFamily::Qwen38Dense => &QWEN38_PILOT_TARGET_MODULES,
            BaseModelFamily::NemoChonkNano => &NANO_PILOT_TARGET_MODULES,
        };
        Self {
            rank,
            alpha,
            use_rslora: false,
            target_modules: targets.iter().map(|s| (*s).to_owned()).collect(),
            target_parameters: Vec::new(),
            rank_pattern: BTreeMap::new(),
            alpha_pattern: BTreeMap::new(),
            init_seed,
        }
    }

    /// Validate LoRA hyperparameters and enforce pilot frozen-module boundaries.
    pub fn validate_for_pilot(&self, family: BaseModelFamily) -> Result<(), TrainingPilotError> {
        if self.rank == 0 {
            return Err(TrainingPilotError::InvalidLoraSpec(
                "lora.rank must be >= 1".into(),
            ));
        }
        if !self.alpha.is_finite() || self.alpha <= 0.0 {
            return Err(TrainingPilotError::InvalidLoraSpec(format!(
                "lora.alpha ({}) must be finite and > 0",
                self.alpha
            )));
        }
        if self.target_modules.is_empty() {
            return Err(TrainingPilotError::InvalidLoraSpec(
                "lora.target_modules must not be empty".into(),
            ));
        }
        // In the bounded DW-476 pilot, routed experts (`target_parameters`) stay strictly frozen.
        if let Some(first_param) = self.target_parameters.first() {
            return Err(TrainingPilotError::UnsupportedOrFrozenTarget {
                target: first_param.clone(),
                reason:
                    "routed experts (`target_parameters`) must remain frozen in the bounded pilot"
                        .into(),
            });
        }
        let mut seen_rank = BTreeSet::new();
        for (k, &r) in &self.rank_pattern {
            let trimmed = k.trim();
            if trimmed.is_empty() || r == 0 {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "invalid rank_pattern entry `{k}` = {r}"
                )));
            }
            if !seen_rank.insert(trimmed.to_owned()) {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "duplicate rank_pattern key `{trimmed}`"
                )));
            }
        }
        let mut seen_alpha = BTreeSet::new();
        for (k, &a) in &self.alpha_pattern {
            let trimmed = k.trim();
            if trimmed.is_empty() || !a.is_finite() || a <= 0.0 {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "invalid alpha_pattern entry `{k}` = {a}"
                )));
            }
            if !seen_alpha.insert(trimmed.to_owned()) {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "duplicate alpha_pattern key `{trimmed}`"
                )));
            }
        }

        let admitted: &[&str] = match family {
            BaseModelFamily::Qwen4Moe => &QWEN4_PILOT_TARGET_MODULES,
            BaseModelFamily::Qwen38Dense => &QWEN38_PILOT_TARGET_MODULES,
            BaseModelFamily::NemoChonkNano => &NANO_PILOT_TARGET_MODULES,
        };
        if family == BaseModelFamily::NemoChonkNano
            && self
                .rank_pattern
                .keys()
                .chain(self.alpha_pattern.keys())
                .any(|key| !self.target_modules.contains(key))
        {
            return Err(TrainingPilotError::InvalidLoraSpec(
                "Nano rank and alpha overrides require an exact selected projection".into(),
            ));
        }
        let mut seen = BTreeSet::new();
        for raw in &self.target_modules {
            let name = raw.trim();
            if name.is_empty() {
                return Err(TrainingPilotError::InvalidLoraSpec(
                    "lora.target_modules contains an empty entry".into(),
                ));
            }
            if !seen.insert(name.to_owned()) {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "duplicate lora.target_modules entry `{name}`"
                )));
            }
            if let Some(reason) = forbidden_frozen_target_reason(name) {
                return Err(TrainingPilotError::UnsupportedOrFrozenTarget {
                    target: name.to_owned(),
                    reason: reason.to_owned(),
                });
            }
            let suffix = if family == BaseModelFamily::NemoChonkNano {
                name
            } else {
                strip_optional_layer_prefix(name).unwrap_or(name)
            };
            if !admitted.contains(&suffix) {
                return Err(TrainingPilotError::UnsupportedOrFrozenTarget {
                    target: name.to_owned(),
                    reason: format!(
                        "projection `{name}` is not in the admitted {} pilot target set",
                        family.as_str()
                    ),
                });
            }
        }
        Ok(())
    }

    pub fn normalized(&self) -> Self {
        Self {
            rank: self.rank,
            alpha: self.alpha,
            use_rslora: self.use_rslora,
            target_modules: self
                .target_modules
                .iter()
                .map(|s| s.trim().to_owned())
                .collect(),
            target_parameters: self
                .target_parameters
                .iter()
                .map(|s| s.trim().to_owned())
                .collect(),
            rank_pattern: self
                .rank_pattern
                .iter()
                .map(|(k, &v)| (k.trim().to_owned(), v))
                .collect(),
            alpha_pattern: self
                .alpha_pattern
                .iter()
                .map(|(k, &v)| (k.trim().to_owned(), v))
                .collect(),
            init_seed: self.init_seed,
        }
    }
}

/// Explain explicitly why architectural / frozen modules are refused as LoRA targets.
pub fn forbidden_frozen_target_reason(name: &str) -> Option<&'static str> {
    if name.contains("mlp.experts") || name.contains("experts.") {
        return Some("routed experts (`mlp.experts.*`) are frozen in the bounded pilot");
    }
    if name == "mlp.gate"
        || name.ends_with(".mlp.gate")
        || name == "gate"
        || name.ends_with(".router")
        || name == "router"
    {
        return Some("MoE router (`mlp.gate`) is frozen and not an admitted LoRA target");
    }
    if name.contains("ngram_embedding") || name.contains("ple_") || name.contains("lookup") {
        return Some(
            "lookup table (`ngram_embedding`/`ple_*`) is frozen and not an admitted LoRA target",
        );
    }
    if name.contains("hyper_connection") || name.contains("residual_mix") {
        return Some(
            "residual mixing (`*_hyper_connection`) is frozen and not an admitted LoRA target",
        );
    }
    if name.contains("indexer") {
        return Some(
            "sparse attention index (`*indexer*`) is frozen and not an admitted LoRA target",
        );
    }
    if name.starts_with("mtp.") || name.contains(".mtp.") || name == "mtp" {
        return Some("MTP head (`mtp.*`) is frozen and not an admitted LoRA target");
    }
    if name.starts_with("model.visual") || name.starts_with("visual.") || name.contains(".visual.")
    {
        return Some("vision encoder (`model.visual.*`) is frozen and not an admitted LoRA target");
    }
    if name.contains("embed_tokens") || name.contains("lm_head") {
        return Some("token embeddings / lm_head are frozen and not admitted LoRA targets");
    }
    None
}

pub fn parse_optional_layer_target(name: &str) -> Option<(&str, &str)> {
    let rest = name
        .strip_prefix("model.language_model.layers.")
        .or_else(|| name.strip_prefix("model.layers."))
        .or_else(|| name.strip_prefix("layers."))?;
    let (digits, suffix) = rest.split_once('.')?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((digits, suffix))
}

fn strip_optional_layer_prefix(name: &str) -> Option<&str> {
    parse_optional_layer_target(name).map(|(_, suffix)| suffix)
}

/// Pinned training/export toolchain identity recorded in pilot configs and provenance.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotToolchainSpec {
    pub backend_id: String,
    pub backend_revision: String,
    pub interchange_schema_version: String,
    pub job_schema_version: String,
    pub resume_schema_version: String,
    pub peft_format_version: String,
}

impl PilotToolchainSpec {
    pub fn pinned_default() -> Self {
        Self {
            backend_id: "sceneworks-inference-native".to_owned(),
            backend_revision: "runtime-2026.12.1".to_owned(),
            interchange_schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
            job_schema_version: NATIVE_TRAINING_JOB_SCHEMA_VERSION.to_owned(),
            resume_schema_version: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
            peft_format_version: "peft-0.22".to_owned(),
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        require_non_empty("toolchain.backend_id", &self.backend_id)?;
        require_non_empty("toolchain.backend_revision", &self.backend_revision)?;
        require_non_empty("toolchain.peft_format_version", &self.peft_format_version)?;
        if self.interchange_schema_version != ROLLOUT_INTERCHANGE_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
                found: self.interchange_schema_version.clone(),
            });
        }
        if self.job_schema_version != NATIVE_TRAINING_JOB_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: NATIVE_TRAINING_JOB_SCHEMA_VERSION.to_owned(),
                found: self.job_schema_version.clone(),
            });
        }
        if self.resume_schema_version != NATIVE_RESUME_STATE_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
                found: self.resume_schema_version.clone(),
            });
        }
        Ok(())
    }
}

/// Explicit optimizer hyperparameters and version convention.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OptimizerSpec {
    pub optimizer_name: String,
    pub optimizer_version: String,
    pub lr: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub eps: f64,
    pub weight_decay: f64,
    pub max_grad_norm: f64,
    pub grad_accum_steps: u32,
}

impl OptimizerSpec {
    pub fn default_adamw() -> Self {
        Self {
            optimizer_name: "adamw".to_owned(),
            optimizer_version: "adamw-fp32-v1".to_owned(),
            lr: 1e-5,
            beta1: 0.9,
            beta2: 0.999,
            eps: 1e-8,
            weight_decay: 0.01,
            max_grad_norm: 1.0,
            grad_accum_steps: 1,
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        require_non_empty("optimizer.optimizer_name", &self.optimizer_name)?;
        require_non_empty("optimizer.optimizer_version", &self.optimizer_version)?;
        if !self.lr.is_finite() || self.lr <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.lr".into(),
                reason: format!("must be finite and > 0, got {}", self.lr),
            });
        }
        if !self.beta1.is_finite() || !(0.0..1.0).contains(&self.beta1) {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.beta1".into(),
                reason: format!("must be in [0, 1), got {}", self.beta1),
            });
        }
        if !self.beta2.is_finite() || !(0.0..1.0).contains(&self.beta2) {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.beta2".into(),
                reason: format!("must be in [0, 1), got {}", self.beta2),
            });
        }
        if !self.eps.is_finite() || self.eps <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.eps".into(),
                reason: format!("must be finite and > 0, got {}", self.eps),
            });
        }
        if !self.weight_decay.is_finite() || self.weight_decay < 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.weight_decay".into(),
                reason: format!("must be finite and >= 0, got {}", self.weight_decay),
            });
        }
        if !self.max_grad_norm.is_finite() || self.max_grad_norm <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.max_grad_norm".into(),
                reason: format!("must be finite and > 0, got {}", self.max_grad_norm),
            });
        }
        if self.grad_accum_steps == 0 {
            return Err(TrainingPilotError::InvalidField {
                field: "optimizer.grad_accum_steps".into(),
                reason: "must be >= 1".into(),
            });
        }
        Ok(())
    }
}

/// Explicit sampler version and support convention pinned for the pilot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamplerConventionSpec {
    pub sampler_version: String,
    pub support: SamplingSupport,
}

impl SamplerConventionSpec {
    pub fn default_stochastic() -> Self {
        Self {
            sampler_version: "core-llm-sampler-v1".to_owned(),
            support: SamplingSupport {
                support_kind: SamplingSupportKind::TopKTopPFiltered,
                temperature: 0.75,
                top_p: 0.9375,
                top_k: 40,
                presence_penalty: 0.0,
                presence_penalty_generated_only: true,
                repetition_penalty: 1.0,
                repetition_context: 64,
                constraint_digest: None,
            },
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        require_non_empty("sampler.sampler_version", &self.sampler_version)?;
        self.support
            .validate()
            .map_err(|e| TrainingPilotError::InvalidField {
                field: "sampler.support".into(),
                reason: e.to_string(),
            })?;
        Ok(())
    }
}

/// Explicit rollout grouping convention pinned for the pilot (default: 4 base attempts per case).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupingConventionSpec {
    pub attempts_per_case: usize,
    pub min_group_size: usize,
    #[serde(default)]
    pub allow_budget_exhausted: bool,
    pub reward_std_eps: f64,
    pub grouping_key: String,
}

impl GroupingConventionSpec {
    pub fn default_pilot() -> Self {
        Self {
            attempts_per_case: DEFAULT_BASE_ATTEMPTS_PER_CASE,
            min_group_size: DEFAULT_BASE_ATTEMPTS_PER_CASE,
            allow_budget_exhausted: false,
            reward_std_eps: 1e-8,
            grouping_key: "group_id+task_id+case_identity+policy_version".to_owned(),
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        if self.attempts_per_case < 2 {
            return Err(TrainingPilotError::InvalidField {
                field: "grouping.attempts_per_case".into(),
                reason: format!("must be >= 2, got {}", self.attempts_per_case),
            });
        }
        if self.min_group_size < 2 || self.min_group_size > self.attempts_per_case {
            return Err(TrainingPilotError::InvalidField {
                field: "grouping.min_group_size".into(),
                reason: format!(
                    "must be in [2, {}], got {}",
                    self.attempts_per_case, self.min_group_size
                ),
            });
        }
        if !self.reward_std_eps.is_finite() || self.reward_std_eps <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "grouping.reward_std_eps".into(),
                reason: format!("must be finite and > 0, got {}", self.reward_std_eps),
            });
        }
        require_non_empty("grouping.grouping_key", &self.grouping_key)?;
        Ok(())
    }
}

/// GRPO objective hyperparameters aligned with `sceneworks.llm_lora_job.v1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpoSpec {
    pub group_size: usize,
    pub clip_eps_low: f64,
    pub clip_eps_high: f64,
    pub kl_beta: f64,
    pub reward_std_eps: f64,
    #[serde(default)]
    pub allow_budget_exhausted: bool,
}

impl GrpoSpec {
    pub fn default_pilot() -> Self {
        Self {
            group_size: DEFAULT_BASE_ATTEMPTS_PER_CASE,
            clip_eps_low: 0.2,
            clip_eps_high: 0.2,
            kl_beta: 0.01,
            reward_std_eps: 1e-8,
            allow_budget_exhausted: false,
        }
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        if self.group_size < 2 {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.group_size".into(),
                reason: format!("must be >= 2, got {}", self.group_size),
            });
        }
        if !self.clip_eps_low.is_finite() || self.clip_eps_low <= 0.0 || self.clip_eps_low >= 1.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.clip_eps_low".into(),
                reason: format!("must be finite and in (0, 1), got {}", self.clip_eps_low),
            });
        }
        if !self.clip_eps_high.is_finite() || self.clip_eps_high <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.clip_eps_high".into(),
                reason: format!("must be finite and > 0, got {}", self.clip_eps_high),
            });
        }
        if !self.kl_beta.is_finite() || self.kl_beta < 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.kl_beta".into(),
                reason: format!("must be finite and >= 0, got {}", self.kl_beta),
            });
        }
        if !self.reward_std_eps.is_finite() || self.reward_std_eps <= 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.reward_std_eps".into(),
                reason: format!("must be finite and > 0, got {}", self.reward_std_eps),
            });
        }
        Ok(())
    }
}

/// Pre-dispatch and per-step resource caps for bounded pilot execution.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotResourceCaps {
    pub max_gpu_seconds: u64,
    pub max_steps: u32,
    pub max_spend_usd: f64,
    pub estimated_gpu_seconds_per_step: u64,
    pub estimated_usd_per_gpu_hour: f64,
    pub memory_budget_bytes: u64,
}

impl PilotResourceCaps {
    pub fn default_bounded() -> Self {
        Self {
            max_gpu_seconds: 1800,
            max_steps: 4,
            max_spend_usd: 25.0,
            estimated_gpu_seconds_per_step: 120,
            estimated_usd_per_gpu_hour: 4.5,
            memory_budget_bytes: 80 * 1024 * 1024 * 1024,
        }
    }

    pub fn estimated_spend_for_gpu_seconds(&self, gpu_seconds: u64) -> f64 {
        (gpu_seconds as f64 / 3600.0) * self.estimated_usd_per_gpu_hour
    }

    pub fn validate(&self) -> Result<(), TrainingPilotError> {
        if self.max_gpu_seconds == 0 {
            return Err(TrainingPilotError::InvalidResourceCaps(
                "max_gpu_seconds must be > 0".into(),
            ));
        }
        if self.max_steps == 0 {
            return Err(TrainingPilotError::InvalidResourceCaps(
                "max_steps must be >= 1".into(),
            ));
        }
        if !self.max_spend_usd.is_finite() || self.max_spend_usd <= 0.0 {
            return Err(TrainingPilotError::InvalidResourceCaps(format!(
                "max_spend_usd ({}) must be finite and > 0",
                self.max_spend_usd
            )));
        }
        if self.estimated_gpu_seconds_per_step == 0 {
            return Err(TrainingPilotError::InvalidResourceCaps(
                "estimated_gpu_seconds_per_step must be > 0".into(),
            ));
        }
        if !self.estimated_usd_per_gpu_hour.is_finite() || self.estimated_usd_per_gpu_hour < 0.0 {
            return Err(TrainingPilotError::InvalidResourceCaps(format!(
                "estimated_usd_per_gpu_hour ({}) must be finite and >= 0",
                self.estimated_usd_per_gpu_hour
            )));
        }
        if self.memory_budget_bytes == 0 {
            return Err(TrainingPilotError::InvalidResourceCaps(
                "memory_budget_bytes must be > 0".into(),
            ));
        }
        if self.estimated_gpu_seconds_per_step > self.max_gpu_seconds {
            return Err(TrainingPilotError::PreDispatchCapExceeded {
                cap: "max_gpu_seconds".into(),
                reason: format!(
                    "minimum single-step estimate ({}s) exceeds max_gpu_seconds ({}s)",
                    self.estimated_gpu_seconds_per_step, self.max_gpu_seconds
                ),
            });
        }
        let one_step_spend =
            self.estimated_spend_for_gpu_seconds(self.estimated_gpu_seconds_per_step);
        if one_step_spend > self.max_spend_usd {
            return Err(TrainingPilotError::PreDispatchCapExceeded {
                cap: "max_spend_usd".into(),
                reason: format!(
                    "minimum single-step spend estimate (${one_step_spend:.4}) exceeds max_spend_usd (${:.4})",
                    self.max_spend_usd
                ),
            });
        }
        Ok(())
    }

    /// Enforce caps before dispatching a step (fails closed when any cap would be breached).
    pub fn check_pre_dispatch(
        &self,
        completed_steps: u32,
        consumed_gpu_seconds: u64,
        consumed_spend_usd: f64,
    ) -> Result<(), TrainingPilotError> {
        self.validate()?;
        if completed_steps >= self.max_steps {
            return Err(TrainingPilotError::PreDispatchCapExceeded {
                cap: "max_steps".into(),
                reason: format!(
                    "completed_steps ({completed_steps}) already reached max_steps ({})",
                    self.max_steps
                ),
            });
        }
        if consumed_gpu_seconds.saturating_add(self.estimated_gpu_seconds_per_step)
            > self.max_gpu_seconds
        {
            return Err(TrainingPilotError::PreDispatchCapExceeded {
                cap: "max_gpu_seconds".into(),
                reason: format!(
                    "consumed ({consumed_gpu_seconds}s) + next step estimate ({}s) exceeds max_gpu_seconds ({}s)",
                    self.estimated_gpu_seconds_per_step, self.max_gpu_seconds
                ),
            });
        }
        if !consumed_spend_usd.is_finite() || consumed_spend_usd < 0.0 {
            return Err(TrainingPilotError::InvalidResourceCaps(format!(
                "consumed_spend_usd ({consumed_spend_usd}) must be finite and >= 0"
            )));
        }
        let next_spend = consumed_spend_usd
            + self.estimated_spend_for_gpu_seconds(self.estimated_gpu_seconds_per_step);
        if next_spend > self.max_spend_usd {
            return Err(TrainingPilotError::PreDispatchCapExceeded {
                cap: "max_spend_usd".into(),
                reason: format!(
                    "projected spend (${next_spend:.4}) exceeds max_spend_usd (${:.4})",
                    self.max_spend_usd
                ),
            });
        }
        Ok(())
    }
}

/// Complete bounded pilot configuration (`devworks.training_pilot_config.v1`).
///
/// The base model is an explicit input (`base`); the exact same configuration schema accepts
/// both `Qwen/Qwen4-35B-A3B` (`qwen4_moe`) and `Qwen/Qwen3.8-27B` (`qwen38_dense`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotRunConfig {
    pub schema_version: String,
    pub pilot_id: String,
    pub job_id: String,
    pub producer_revision: String,
    pub base: TrainingBaseSpec,
    pub template: TemplateIdentity,
    pub train_split: DatasetSplit,
    pub dev_split: DatasetSplit,
    pub train_dataset_manifest_digest: String,
    pub dev_dataset_manifest_digest: String,
    pub lora: LoraTrainingSpec,
    pub frozen_module_families: Vec<String>,
    pub toolchain: PilotToolchainSpec,
    pub optimizer: OptimizerSpec,
    pub sampler: SamplerConventionSpec,
    pub grouping: GroupingConventionSpec,
    pub grpo: GrpoSpec,
    pub caps: PilotResourceCaps,
    pub seed: u64,
    pub max_seq_len: usize,
    pub initial_policy_version: String,
}

impl PilotRunConfig {
    /// Construct the default bounded pilot configuration for `Qwen/Qwen4-35B-A3B` bf16.
    pub fn default_qwen4(
        pilot_id: impl Into<String>,
        job_id: impl Into<String>,
        producer_revision: impl Into<String>,
        template: TemplateIdentity,
        train_dataset_manifest_digest: impl Into<String>,
        dev_dataset_manifest_digest: impl Into<String>,
        initial_policy_version: impl Into<String>,
    ) -> Self {
        Self::for_base_model(
            pilot_id,
            job_id,
            producer_revision,
            TrainingBaseSpec::official_qwen4(),
            template,
            train_dataset_manifest_digest,
            dev_dataset_manifest_digest,
            initial_policy_version,
        )
    }

    /// Construct a bounded pilot configuration for any supported base model (`Qwen4-35B-A3B` or
    /// `Qwen3.8-27B`) using the exact same run configuration schema.
    #[allow(clippy::too_many_arguments)]
    pub fn for_base_model(
        pilot_id: impl Into<String>,
        job_id: impl Into<String>,
        producer_revision: impl Into<String>,
        base: TrainingBaseSpec,
        template: TemplateIdentity,
        train_dataset_manifest_digest: impl Into<String>,
        dev_dataset_manifest_digest: impl Into<String>,
        initial_policy_version: impl Into<String>,
    ) -> Self {
        let family = base.family;
        let frozen_families: &[&str] = match family {
            BaseModelFamily::Qwen4Moe => &QWEN4_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::Qwen38Dense => &QWEN38_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::NemoChonkNano => NANO_PILOT_FROZEN_MODULE_FAMILIES,
        };
        Self {
            schema_version: TRAINING_PILOT_CONFIG_SCHEMA_VERSION.to_owned(),
            pilot_id: pilot_id.into(),
            job_id: job_id.into(),
            producer_revision: producer_revision.into(),
            base,
            template,
            train_split: DatasetSplit::Training,
            dev_split: DatasetSplit::Development,
            train_dataset_manifest_digest: train_dataset_manifest_digest.into(),
            dev_dataset_manifest_digest: dev_dataset_manifest_digest.into(),
            lora: LoraTrainingSpec::default_for_family(family, 16, 32.0, 20261214),
            frozen_module_families: frozen_families.iter().map(|s| (*s).to_owned()).collect(),
            toolchain: PilotToolchainSpec::pinned_default(),
            optimizer: OptimizerSpec::default_adamw(),
            sampler: SamplerConventionSpec::default_stochastic(),
            grouping: GroupingConventionSpec::default_pilot(),
            grpo: GrpoSpec::default_pilot(),
            caps: PilotResourceCaps::default_bounded(),
            seed: 20261214,
            max_seq_len: 8192,
            initial_policy_version: initial_policy_version.into(),
        }
    }

    /// Clone this exact run configuration with a different base model input (e.g., swapping
    /// `Qwen/Qwen4-35B-A3B` to `Qwen/Qwen3.8-27B` while preserving caps, optimizer, sampler,
    /// grouping, GRPO, split, and LoRA rank/alpha settings).
    pub fn with_base_model(
        &self,
        base: TrainingBaseSpec,
        template: TemplateIdentity,
        initial_policy_version: impl Into<String>,
    ) -> Self {
        let family = base.family;
        let frozen_families: &[&str] = match family {
            BaseModelFamily::Qwen4Moe => &QWEN4_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::Qwen38Dense => &QWEN38_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::NemoChonkNano => NANO_PILOT_FROZEN_MODULE_FAMILIES,
        };
        let mut lora = LoraTrainingSpec::default_for_family(
            family,
            self.lora.rank,
            self.lora.alpha,
            self.lora.init_seed,
        );
        lora.use_rslora = self.lora.use_rslora;
        let mut cloned = self.clone();
        cloned.base = base;
        cloned.template = template;
        cloned.lora = lora;
        cloned.frozen_module_families = frozen_families.iter().map(|s| (*s).to_owned()).collect();
        cloned.initial_policy_version = initial_policy_version.into();
        cloned
    }

    /// Fail-closed validation of the entire bounded pilot configuration.
    pub fn validate(&self, redactor: &Redactor) -> Result<(), TrainingPilotError> {
        if self.schema_version != TRAINING_PILOT_CONFIG_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: TRAINING_PILOT_CONFIG_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        require_non_empty("pilot_id", &self.pilot_id)?;
        require_non_empty("job_id", &self.job_id)?;
        require_non_empty("producer_revision", &self.producer_revision)?;
        require_non_empty("initial_policy_version", &self.initial_policy_version)?;

        if self.train_split.is_sealed() || self.dev_split.is_sealed() {
            return Err(TrainingPilotError::SealedFinalSplitForbidden);
        }
        if self.train_split != DatasetSplit::Training {
            return Err(TrainingPilotError::InvalidSplitAssignment {
                field: "train_split".into(),
                found: self.train_split,
            });
        }
        if self.dev_split != DatasetSplit::Development {
            return Err(TrainingPilotError::InvalidSplitAssignment {
                field: "dev_split".into(),
                found: self.dev_split,
            });
        }

        // Both manifest digests must be valid sha256 digest refs. They MAY be equal when
        // training and development partitions come from a single `freeze_training_dataset`
        // manifest; split identity (`Training` vs `Development`, never `SealedFinal`) and
        // case/lineage/fixture disjointness are enforced on the loaded bundles.
        require_digest_ref(
            "train_dataset_manifest_digest",
            &self.train_dataset_manifest_digest,
        )?;
        require_digest_ref(
            "dev_dataset_manifest_digest",
            &self.dev_dataset_manifest_digest,
        )?;

        self.base.validate()?;
        validate_template_identity(self.base.family, &self.template)?;
        self.lora.validate_for_pilot(self.base.family)?;

        // Verify mandatory frozen module families are explicitly declared.
        let declared_frozen: BTreeSet<&str> = self
            .frozen_module_families
            .iter()
            .map(String::as_str)
            .collect();
        let required_frozen: &[&str] = match self.base.family {
            BaseModelFamily::Qwen4Moe => &QWEN4_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::Qwen38Dense => &QWEN38_PILOT_FROZEN_MODULE_FAMILIES,
            BaseModelFamily::NemoChonkNano => NANO_PILOT_FROZEN_MODULE_FAMILIES,
        };
        for req in required_frozen {
            if !declared_frozen.contains(req) {
                return Err(TrainingPilotError::InvalidLoraSpec(format!(
                    "frozen_module_families must explicitly pin `{req}`"
                )));
            }
        }

        self.toolchain.validate()?;
        self.optimizer.validate()?;
        self.sampler.validate()?;
        self.grouping.validate()?;
        self.grpo.validate()?;
        if self.grpo.group_size != self.grouping.min_group_size {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.group_size".into(),
                reason: format!(
                    "grpo.group_size ({}) must match grouping.min_group_size ({})",
                    self.grpo.group_size, self.grouping.min_group_size
                ),
            });
        }
        if self.grpo.allow_budget_exhausted != self.grouping.allow_budget_exhausted {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.allow_budget_exhausted".into(),
                reason: "must match grouping.allow_budget_exhausted".into(),
            });
        }
        if self.grpo.reward_std_eps.to_bits() != self.grouping.reward_std_eps.to_bits() {
            return Err(TrainingPilotError::InvalidField {
                field: "grpo.reward_std_eps".into(),
                reason: "must match grouping.reward_std_eps".into(),
            });
        }
        self.caps.validate()?;
        if self.max_seq_len < 2 {
            return Err(TrainingPilotError::InvalidField {
                field: "max_seq_len".into(),
                reason: format!("must be >= 2, got {}", self.max_seq_len),
            });
        }

        let canonical = self.canonical_json()?;
        assert_redaction_clean(&canonical, redactor)?;
        Ok(())
    }

    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    /// Emit the exact `sceneworks.llm_lora_job.v1` native training job specification compatible
    /// with `SceneWorks/inference` (`SW-F383`).
    pub fn to_native_training_job_spec(&self) -> Result<NativeTrainingJobSpec, TrainingPilotError> {
        self.base.validate()?;
        validate_template_identity(self.base.family, &self.template)?;
        self.lora.validate_for_pilot(self.base.family)?;
        self.optimizer.validate()?;
        self.grpo.validate()?;
        self.caps.validate()?;
        Ok(NativeTrainingJobSpec {
            schema_version: NATIVE_TRAINING_JOB_SCHEMA_VERSION.to_owned(),
            job_id: self.job_id.trim().to_owned(),
            objective: TrainingObjectiveKind::Grpo,
            base: self.base.canonical()?,
            lora: self.lora.normalized(),
            template: self.template.clone(),
            dataset_digest: require_digest_ref(
                "train_dataset_manifest_digest",
                &self.train_dataset_manifest_digest,
            )?,
            interchange_schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
            producer_revision: self.producer_revision.trim().to_owned(),
            optimizer: NativeOptimizerSpec {
                lr: self.optimizer.lr,
                beta1: self.optimizer.beta1,
                beta2: self.optimizer.beta2,
                eps: self.optimizer.eps,
                weight_decay: self.optimizer.weight_decay,
                max_grad_norm: self.optimizer.max_grad_norm,
                grad_accum_steps: self.optimizer.grad_accum_steps,
            },
            grpo: Some(self.grpo.clone()),
            seed: self.seed,
            max_steps: self.caps.max_steps,
            max_seq_len: self.max_seq_len,
            memory_budget_bytes: self.caps.memory_budget_bytes,
        })
    }

    /// Deterministic `sha256:<hex>` job identity digest aligned with `SW-F383`.
    pub fn job_identity_digest(&self) -> Result<String, TrainingPilotError> {
        self.to_native_training_job_spec()?.identity_digest()
    }
}

/// Wire-exact `OptimizerSpec` inside `sceneworks.llm_lora_job.v1`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeOptimizerSpec {
    pub lr: f64,
    pub beta1: f64,
    pub beta2: f64,
    pub eps: f64,
    pub weight_decay: f64,
    pub max_grad_norm: f64,
    pub grad_accum_steps: u32,
}

/// Wire-exact `sceneworks.llm_lora_job.v1` job specification shared with `SceneWorks/inference`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeTrainingJobSpec {
    pub schema_version: String,
    pub job_id: String,
    pub objective: TrainingObjectiveKind,
    pub base: TrainingBaseSpec,
    pub lora: LoraTrainingSpec,
    pub template: TemplateIdentity,
    pub dataset_digest: String,
    pub interchange_schema_version: String,
    pub producer_revision: String,
    pub optimizer: NativeOptimizerSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grpo: Option<GrpoSpec>,
    pub seed: u64,
    pub max_steps: u32,
    pub max_seq_len: usize,
    pub memory_budget_bytes: u64,
}

impl NativeTrainingJobSpec {
    /// Deterministic `sha256:<hex>` job identity digest over IEEE-754 float bit representations,
    /// matching `core_llm::training::job::NativeTrainingJobSpec::identity_digest`.
    pub fn identity_digest(&self) -> Result<String, TrainingPilotError> {
        if self.schema_version != NATIVE_TRAINING_JOB_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: NATIVE_TRAINING_JOB_SCHEMA_VERSION.to_owned(),
                found: self.schema_version.clone(),
            });
        }
        #[derive(Serialize)]
        struct CanonicalLora {
            rank: u32,
            alpha_bits: u64,
            use_rslora: bool,
            target_modules: Vec<String>,
            target_parameters: Vec<String>,
            rank_pattern: BTreeMap<String, u32>,
            alpha_pattern_bits: BTreeMap<String, u64>,
            init_seed: u64,
        }
        #[derive(Serialize)]
        struct CanonicalOptimizer {
            lr_bits: u64,
            beta1_bits: u64,
            beta2_bits: u64,
            eps_bits: u64,
            weight_decay_bits: u64,
            max_grad_norm_bits: u64,
            grad_accum_steps: u32,
        }
        #[derive(Serialize)]
        struct CanonicalGrpo {
            group_size: usize,
            clip_eps_low_bits: u64,
            clip_eps_high_bits: u64,
            kl_beta_bits: u64,
            reward_std_eps_bits: u64,
            allow_budget_exhausted: bool,
        }
        #[derive(Serialize)]
        struct CanonicalJob<'a> {
            schema_version: &'a str,
            job_id: &'a str,
            objective: TrainingObjectiveKind,
            base: TrainingBaseSpec,
            lora: CanonicalLora,
            template: &'a TemplateIdentity,
            dataset_digest: String,
            interchange_schema_version: &'a str,
            producer_revision: &'a str,
            optimizer: CanonicalOptimizer,
            grpo: Option<CanonicalGrpo>,
            seed: u64,
            max_steps: u32,
            max_seq_len: usize,
            memory_budget_bytes: u64,
        }

        // The publisher spelling stays on the wire and in checkpoint bindings.
        // The native trainer lowercases model IDs only in the digest preimage.
        let mut base = self.base.canonical()?;
        if base.family == BaseModelFamily::NemoChonkNano {
            base.repo_id.make_ascii_lowercase();
        }
        let canonical = CanonicalJob {
            schema_version: &self.schema_version,
            job_id: self.job_id.trim(),
            objective: self.objective,
            base,
            lora: CanonicalLora {
                rank: self.lora.rank,
                alpha_bits: canonical_f64_bits(self.lora.alpha),
                use_rslora: self.lora.use_rslora,
                target_modules: self
                    .lora
                    .target_modules
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .collect(),
                target_parameters: self
                    .lora
                    .target_parameters
                    .iter()
                    .map(|s| s.trim().to_owned())
                    .collect(),
                rank_pattern: self
                    .lora
                    .rank_pattern
                    .iter()
                    .map(|(k, &v)| (k.trim().to_owned(), v))
                    .collect(),
                alpha_pattern_bits: self
                    .lora
                    .alpha_pattern
                    .iter()
                    .map(|(k, &v)| (k.trim().to_owned(), canonical_f64_bits(v)))
                    .collect(),
                init_seed: self.lora.init_seed,
            },
            template: &self.template,
            dataset_digest: require_digest_ref("dataset_digest", &self.dataset_digest)?,
            interchange_schema_version: &self.interchange_schema_version,
            producer_revision: self.producer_revision.trim(),
            optimizer: CanonicalOptimizer {
                lr_bits: canonical_f64_bits(self.optimizer.lr),
                beta1_bits: canonical_f64_bits(self.optimizer.beta1),
                beta2_bits: canonical_f64_bits(self.optimizer.beta2),
                eps_bits: canonical_f64_bits(self.optimizer.eps),
                weight_decay_bits: canonical_f64_bits(self.optimizer.weight_decay),
                max_grad_norm_bits: canonical_f64_bits(self.optimizer.max_grad_norm),
                grad_accum_steps: self.optimizer.grad_accum_steps,
            },
            grpo: self.grpo.as_ref().map(|g| CanonicalGrpo {
                group_size: g.group_size,
                clip_eps_low_bits: canonical_f64_bits(g.clip_eps_low),
                clip_eps_high_bits: canonical_f64_bits(g.clip_eps_high),
                kl_beta_bits: canonical_f64_bits(g.kl_beta),
                reward_std_eps_bits: canonical_f64_bits(g.reward_std_eps),
                allow_budget_exhausted: g.allow_budget_exhausted,
            }),
            seed: self.seed,
            max_steps: self.max_steps,
            max_seq_len: self.max_seq_len,
            memory_budget_bytes: self.memory_budget_bytes,
        };
        let bytes = serde_json::to_vec(&canonical)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        let mut hasher = Sha256::new();
        hasher.update(b"sceneworks.llm_lora_job.v1.identity\n");
        hasher.update(&bytes);
        Ok(format!("sha256:{}", sha256_finalize_hex(hasher)))
    }
}

fn canonical_f64_bits(v: f64) -> u64 {
    if v == 0.0 {
        0.0f64.to_bits()
    } else {
        v.to_bits()
    }
}

// ---------------------------------------------------------------------------
// Baseline probe & 4-way group classification (AC1 & AC3)
// ---------------------------------------------------------------------------

/// Four-way baseline probe group classification required by DW-476 AC1 and AC3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineGroupClass {
    Usable,
    Flat,
    Invalid,
    Unavailable,
}

impl BaselineGroupClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usable => "usable",
            Self::Flat => "flat",
            Self::Invalid => "invalid",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Summary counts across all classified rollout groups.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineGroupCounts {
    pub total: u64,
    pub usable: u64,
    pub flat: u64,
    pub invalid: u64,
    pub unavailable: u64,
}

/// Per-group baseline classification record with bound task/policy identity and exact evidence.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineGroupRecord {
    pub group_id: String,
    pub classification: BaselineGroupClass,
    pub reason_code: String,
    pub reason_detail: String,
    pub episode_count: usize,
    pub episode_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_reward: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub std_reward: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub advantages: Vec<f64>,
    pub trainable_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampling_evidence_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_evidence_digests: Vec<String>,
}

/// Complete baseline probe report (`devworks.training_pilot_probe.v1`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaselineProbeReport {
    pub schema_version: String,
    pub probe_digest: String,
    pub pilot_id: String,
    pub job_identity_digest: String,
    pub base_family: BaseModelFamily,
    pub base_model_repo: String,
    pub base_model_revision: String,
    pub expected_policy_version: String,
    pub split: DatasetSplit,
    pub bundle_fixture_digests: Vec<String>,
    pub counts: BaselineGroupCounts,
    pub rejection_breakdown: BTreeMap<String, u64>,
    pub groups: Vec<BaselineGroupRecord>,
    pub missing_acceptance_evidence: Vec<String>,
}

impl BaselineProbeReport {
    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, TrainingPilotError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("probe_digest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), TrainingPilotError> {
        let expected = self.compute_digest()?;
        if self.probe_digest != expected {
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "baseline probe digest mismatch: expected `{expected}`, found `{}`",
                self.probe_digest
            )));
        }
        Ok(())
    }
}

/// Deterministic GRPO training batch materialized from usable groups without launching training
/// (AC1: works identically for both `Qwen/Qwen4-35B-A3B` and `Qwen/Qwen3.8-27B`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpoBatchTurn {
    pub turn_index: u32,
    pub context_epoch: u32,
    pub attempt_id: String,
    pub prompt_token_ids: Vec<u32>,
    pub sampled_token_ids: Vec<u32>,
    pub processed_logprobs: Vec<f32>,
    pub action_mask: Vec<u8>,
    pub sampling_support: SamplingSupport,
    pub trainable_token_count: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpoBatchEpisode {
    pub episode_id: String,
    pub attempt_id: String,
    pub retry_index: u32,
    pub reward_score: f64,
    pub reward_passed: bool,
    pub reward_evidence_digest: String,
    pub advantage: f64,
    pub turns: Vec<GrpoBatchTurn>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpoBatchGroup {
    pub group_id: String,
    pub task: TaskIdentity,
    pub policy: PolicyIdentity,
    pub mean_reward: f64,
    pub std_reward: f64,
    pub advantages: Vec<f64>,
    pub episodes: Vec<GrpoBatchEpisode>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrpoTrainingBatch {
    pub schema_version: String,
    pub batch_digest: String,
    pub pilot_id: String,
    pub job_identity_digest: String,
    pub base: TrainingBaseSpec,
    pub template: TemplateIdentity,
    pub split: DatasetSplit,
    pub target_modules: Vec<String>,
    pub frozen_module_families: Vec<String>,
    pub groups: Vec<GrpoBatchGroup>,
    pub total_groups: u64,
    pub total_episodes: u64,
    pub total_turns: u64,
    pub total_trainable_tokens: u64,
}

impl GrpoTrainingBatch {
    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, TrainingPilotError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("batch_digest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }
}

/// Output of probing baseline rollout bundles and building the deterministic GRPO batch.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BaselineProbeAndBatch {
    pub probe: BaselineProbeReport,
    pub batch: GrpoTrainingBatch,
}

/// Overflow-safe rescaled group reward statistics matching `SceneWorks/inference` GRPO math.
#[derive(Clone, Debug, PartialEq)]
pub enum GroupAdvantageStats {
    Usable {
        advantages: Vec<f64>,
        mean_reward: f64,
        std_reward: f64,
    },
    Flat {
        mean_reward: f64,
    },
}

pub fn compute_group_advantages(
    rewards: &[f64],
    std_eps: f64,
) -> Result<GroupAdvantageStats, TrainingPilotError> {
    if rewards.len() < 2 {
        return Err(TrainingPilotError::InvalidField {
            field: "rewards".into(),
            reason: format!("requires >= 2 rewards, got {}", rewards.len()),
        });
    }
    if !std_eps.is_finite() || std_eps <= 0.0 {
        return Err(TrainingPilotError::InvalidField {
            field: "reward_std_eps".into(),
            reason: format!("must be finite and > 0, got {std_eps}"),
        });
    }
    for (idx, &r) in rewards.iter().enumerate() {
        if !r.is_finite() {
            return Err(TrainingPilotError::InvalidField {
                field: format!("rewards[{idx}]"),
                reason: format!("must be finite, got {r}"),
            });
        }
    }
    let scale = rewards.iter().map(|r| r.abs()).fold(0.0_f64, f64::max);
    if scale == 0.0 {
        return Ok(GroupAdvantageStats::Flat { mean_reward: 0.0 });
    }
    let n = rewards.len() as f64;
    let scaled: Vec<f64> = rewards.iter().map(|&r| r / scale).collect();
    let scaled_mean = scaled.iter().sum::<f64>() / n;
    let mean_reward = scaled_mean * scale;
    let scaled_var = scaled
        .iter()
        .map(|&s| {
            let d = s - scaled_mean;
            d * d
        })
        .sum::<f64>()
        / n;
    let std_reward = scaled_var.sqrt() * scale;
    if !mean_reward.is_finite() || !std_reward.is_finite() {
        return Err(TrainingPilotError::InvalidField {
            field: "rewards".into(),
            reason: "group reward statistics overflowed".into(),
        });
    }
    if std_reward <= std_eps {
        return Ok(GroupAdvantageStats::Flat { mean_reward });
    }
    let advantages: Vec<f64> = rewards
        .iter()
        .map(|&r| (r - mean_reward) / std_reward)
        .collect();
    if advantages.iter().any(|a| !a.is_finite()) {
        return Err(TrainingPilotError::InvalidField {
            field: "advantages".into(),
            reason: "computed non-finite GRPO advantage".into(),
        });
    }
    Ok(GroupAdvantageStats::Usable {
        advantages,
        mean_reward,
        std_reward,
    })
}

/// Pure token-level GRPO clipped surrogate objective + KL penalty matching `SW-F383`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GrpoTokenObjective {
    pub ratio: f64,
    pub clipped_ratio: f64,
    pub policy_loss: f64,
    pub kl_penalty: f64,
    pub total_loss: f64,
    pub was_clipped: bool,
}

pub fn clipped_surrogate_token_objective(
    new_logprob: f64,
    old_logprob: f64,
    ref_logprob: f64,
    advantage: f64,
    clip_eps_low: f64,
    clip_eps_high: f64,
    kl_beta: f64,
) -> Result<GrpoTokenObjective, TrainingPilotError> {
    for (name, val) in [
        ("new_logprob", new_logprob),
        ("old_logprob", old_logprob),
        ("ref_logprob", ref_logprob),
    ] {
        if !val.is_finite() || val > 0.0 {
            return Err(TrainingPilotError::InvalidField {
                field: name.into(),
                reason: format!("must be finite and <= 0.0, got {val}"),
            });
        }
    }
    if !advantage.is_finite() {
        return Err(TrainingPilotError::InvalidField {
            field: "advantage".into(),
            reason: format!("must be finite, got {advantage}"),
        });
    }
    if !clip_eps_low.is_finite() || clip_eps_low <= 0.0 || clip_eps_low >= 1.0 {
        return Err(TrainingPilotError::InvalidField {
            field: "clip_eps_low".into(),
            reason: format!("must be finite and in (0, 1), got {clip_eps_low}"),
        });
    }
    if !clip_eps_high.is_finite() || clip_eps_high <= 0.0 {
        return Err(TrainingPilotError::InvalidField {
            field: "clip_eps_high".into(),
            reason: format!("must be finite and > 0, got {clip_eps_high}"),
        });
    }
    if !kl_beta.is_finite() || kl_beta < 0.0 {
        return Err(TrainingPilotError::InvalidField {
            field: "kl_beta".into(),
            reason: format!("must be finite and >= 0, got {kl_beta}"),
        });
    }
    let log_ratio = (new_logprob - old_logprob).clamp(-GRPO_LOG_RATIO_CLAMP, GRPO_LOG_RATIO_CLAMP);
    let ratio = log_ratio.exp();
    let low = 1.0 - clip_eps_low;
    let high = 1.0 + clip_eps_high;
    let clipped_ratio = ratio.clamp(low, high);
    let unclipped_obj = ratio * advantage;
    let clipped_obj = clipped_ratio * advantage;
    let chosen_obj = unclipped_obj.min(clipped_obj);
    let was_clipped = (ratio < low && advantage < 0.0) || (ratio > high && advantage > 0.0);
    let policy_loss = -chosen_obj;
    let kl_log_ratio =
        (ref_logprob - new_logprob).clamp(-GRPO_LOG_RATIO_CLAMP, GRPO_LOG_RATIO_CLAMP);
    let kl_approx = (kl_log_ratio.exp() - kl_log_ratio - 1.0).max(0.0);
    let kl_penalty = kl_beta * kl_approx;
    let total_loss = policy_loss + kl_penalty;
    Ok(GrpoTokenObjective {
        ratio,
        clipped_ratio,
        policy_loss,
        kl_penalty,
        total_loss,
        was_clipped,
    })
}

/// Run the baseline probe on one or more scored rollout bundles and construct a deterministic
/// GRPO training batch from all `Usable` groups (without launching training).
///
/// Fails closed at bundle level on `SealedFinal`, wrong split, unauthorized permissions, or
/// secrets; classifies every rollout group into `usable`, `flat`, `invalid`, or `unavailable`
/// with exact reason codes and explicit missing acceptance evidence when `usable == 0`.
pub fn probe_and_build_grpo_batch(
    config: &PilotRunConfig,
    bundles: &[RolloutInterchangeBundle],
    expected_policy: &PolicyIdentity,
    redactor: &Redactor,
) -> Result<BaselineProbeAndBatch, TrainingPilotError> {
    config.validate(redactor)?;
    validate_expected_policy_against_config(config, expected_policy)?;

    let job_identity_digest = config.job_identity_digest()?;
    let mut bundle_fixture_digests = Vec::with_capacity(bundles.len());
    let mut grouped_episodes: BTreeMap<String, Vec<(&RolloutEpisode, bool)>> = BTreeMap::new();
    let mut seen_identities = super::rollout_capture::RolloutIdentityTracker::default();

    for bundle in bundles {
        if bundle.schema_version != ROLLOUT_INTERCHANGE_SCHEMA_VERSION {
            return Err(TrainingPilotError::UnsupportedSchemaVersion {
                expected: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
                found: bundle.schema_version.clone(),
            });
        }
        if bundle.split.is_sealed() {
            return Err(TrainingPilotError::SealedFinalSplitForbidden);
        }
        if bundle.split != config.train_split {
            return Err(TrainingPilotError::InvalidSplitAssignment {
                field: "rollout_bundle.split".into(),
                found: bundle.split,
            });
        }
        if bundle.dataset_manifest_digest != config.train_dataset_manifest_digest {
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "rollout bundle dataset_manifest_digest `{}` != config train_dataset_manifest_digest `{}`",
                bundle.dataset_manifest_digest, config.train_dataset_manifest_digest
            )));
        }
        validate_bundle_permissions(&bundle.permissions)?;
        let bundle_json = bundle
            .canonical_json()
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        assert_redaction_clean(&bundle_json, redactor)?;

        let fixture_ok = bundle.verify_fixture_digest().is_ok();
        bundle_fixture_digests.push(bundle.fixture_digest.clone());
        for episode in &bundle.episodes {
            seen_identities
                .record_episode_and_turn_identities(episode)
                .map_err(|err| {
                    TrainingPilotError::IntegrityViolation(format!(
                        "training rollout bundle identity validation failed: {err}"
                    ))
                })?;
            let gid = if episode.group_id.trim().is_empty() {
                "<missing_group_id>".to_owned()
            } else {
                episode.group_id.trim().to_owned()
            };
            grouped_episodes
                .entry(gid)
                .or_default()
                .push((episode, fixture_ok));
        }
    }

    bundle_fixture_digests.sort();
    bundle_fixture_digests.dedup();

    let mut counts = BaselineGroupCounts::default();
    let mut rejection_breakdown: BTreeMap<String, u64> = BTreeMap::new();
    let mut group_records = Vec::with_capacity(grouped_episodes.len());
    let mut batch_groups = Vec::new();
    let mut total_episodes = 0u64;
    let mut total_turns = 0u64;
    let mut total_trainable_tokens = 0u64;

    for (group_id, mut entries) in grouped_episodes {
        entries.sort_by(|(a, _), (b, _)| {
            a.retry_index
                .cmp(&b.retry_index)
                .then_with(|| a.episode_id.cmp(&b.episode_id))
        });

        let classification = classify_group(&group_id, &entries, config, expected_policy);
        counts.total = counts.total.saturating_add(1);
        match classification.record.classification {
            BaselineGroupClass::Usable => counts.usable = counts.usable.saturating_add(1),
            BaselineGroupClass::Flat => {
                counts.flat = counts.flat.saturating_add(1);
                *rejection_breakdown
                    .entry(classification.record.reason_code.clone())
                    .or_insert(0) += 1;
            }
            BaselineGroupClass::Invalid => {
                counts.invalid = counts.invalid.saturating_add(1);
                *rejection_breakdown
                    .entry(classification.record.reason_code.clone())
                    .or_insert(0) += 1;
            }
            BaselineGroupClass::Unavailable => {
                counts.unavailable = counts.unavailable.saturating_add(1);
                *rejection_breakdown
                    .entry(classification.record.reason_code.clone())
                    .or_insert(0) += 1;
            }
        }
        if let Some(bg) = classification.batch_group {
            total_episodes = total_episodes.saturating_add(bg.episodes.len() as u64);
            for ep in &bg.episodes {
                total_turns = total_turns.saturating_add(ep.turns.len() as u64);
                for turn in &ep.turns {
                    total_trainable_tokens =
                        total_trainable_tokens.saturating_add(turn.trainable_token_count);
                }
            }
            batch_groups.push(bg);
        }
        group_records.push(classification.record);
    }

    let missing_acceptance_evidence =
        build_missing_acceptance_evidence(config, &counts, &rejection_breakdown);

    let mut probe = BaselineProbeReport {
        schema_version: TRAINING_PILOT_PROBE_SCHEMA_VERSION.to_owned(),
        probe_digest: String::new(),
        pilot_id: config.pilot_id.clone(),
        job_identity_digest: job_identity_digest.clone(),
        base_family: config.base.family,
        base_model_repo: config.base.repo_id.clone(),
        base_model_revision: config.base.revision.clone(),
        expected_policy_version: expected_policy.policy_version.clone(),
        split: config.train_split,
        bundle_fixture_digests,
        counts,
        rejection_breakdown,
        groups: group_records,
        missing_acceptance_evidence,
    };
    probe.probe_digest = probe.compute_digest()?;

    let mut batch = GrpoTrainingBatch {
        schema_version: TRAINING_PILOT_BATCH_SCHEMA_VERSION.to_owned(),
        batch_digest: String::new(),
        pilot_id: config.pilot_id.clone(),
        job_identity_digest,
        base: config.base.canonical()?,
        template: config.template.clone(),
        split: config.train_split,
        target_modules: config.lora.normalized().target_modules,
        frozen_module_families: config.frozen_module_families.clone(),
        total_groups: batch_groups.len() as u64,
        groups: batch_groups,
        total_episodes,
        total_turns,
        total_trainable_tokens,
    };
    batch.batch_digest = batch.compute_digest()?;

    Ok(BaselineProbeAndBatch { probe, batch })
}

struct GroupClassificationOutput {
    record: BaselineGroupRecord,
    batch_group: Option<GrpoBatchGroup>,
}

fn classify_group(
    group_id: &str,
    entries: &[(&RolloutEpisode, bool)],
    config: &PilotRunConfig,
    expected_policy: &PolicyIdentity,
) -> GroupClassificationOutput {
    let episode_ids: Vec<String> = entries
        .iter()
        .map(|(ep, _)| ep.episode_id.clone())
        .collect();
    let first = entries.first().map(|(ep, _)| *ep);
    let task_id = first.map(|ep| ep.task.task_id.clone());
    let case_identity = first.map(|ep| ep.task.case_identity.clone());
    let policy_version = first.map(|ep| ep.policy.policy_version.clone());

    let make_rejected =
        |class: BaselineGroupClass, code: &str, detail: String, mean_reward: Option<f64>| {
            GroupClassificationOutput {
                record: BaselineGroupRecord {
                    group_id: group_id.to_owned(),
                    classification: class,
                    reason_code: code.to_owned(),
                    reason_detail: detail,
                    episode_count: entries.len(),
                    episode_ids: episode_ids.clone(),
                    task_id: task_id.clone(),
                    case_identity: case_identity.clone(),
                    policy_version: policy_version.clone(),
                    mean_reward,
                    std_reward: mean_reward.map(|_| 0.0),
                    advantages: Vec::new(),
                    trainable_tokens: 0,
                    sampling_evidence_digest: None,
                    reward_evidence_digests: Vec::new(),
                },
                batch_group: None,
            }
        };

    if group_id == "<missing_group_id>" {
        return make_rejected(
            BaselineGroupClass::Invalid,
            "missing_group_id",
            "episode group_id is empty".into(),
            None,
        );
    }

    if entries.iter().any(|(_, fixture_ok)| !fixture_ok) {
        return make_rejected(
            BaselineGroupClass::Invalid,
            "bundle_fixture_digest_mismatch",
            "rollout bundle fixture_digest failed verification".into(),
            None,
        );
    }

    // Pass 1: Hard integrity / identity / contamination / trajectory validity checks -> `Invalid`.
    let mut seen_episode_ids = BTreeSet::new();
    let mut seen_attempt_ids = BTreeSet::new();
    let mut seen_retries = BTreeSet::new();
    let Some(first_ep) = first else {
        return make_rejected(
            BaselineGroupClass::Unavailable,
            "empty_group",
            "no episodes in group".into(),
            None,
        );
    };

    for &(ep, _) in entries {
        if ep.episode_id.trim().is_empty() || ep.attempt_id.trim().is_empty() {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "missing_episode_identity",
                "episode_id or attempt_id is empty".into(),
                None,
            );
        }
        if !seen_episode_ids.insert(ep.episode_id.as_str())
            || !seen_attempt_ids.insert(ep.attempt_id.as_str())
            || !seen_retries.insert(ep.retry_index)
        {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "duplicate_identity",
                format!("duplicate episode_id, attempt_id, or retry_index in group `{group_id}`"),
                None,
            );
        }
        if ep.reward.outcome_kind == EpisodeOutcomeKind::Contaminated {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "contaminated_episode",
                format!("episode `{}` was contaminated", ep.episode_id),
                None,
            );
        }
        if let Err(reason) = validate_episode_task_and_grader(ep) {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "invalid_task_or_grader_identity",
                reason,
                None,
            );
        }
        if ep.task != first_ep.task {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "mixed_task_identity",
                format!(
                    "episode `{}` task `{}`/`{}` differs from group task `{}`/`{}`",
                    ep.episode_id,
                    ep.task.task_id,
                    ep.task.case_identity,
                    first_ep.task.task_id,
                    first_ep.task.case_identity
                ),
                None,
            );
        }
        if ep.policy != *expected_policy || ep.policy != first_ep.policy {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "policy_identity_mismatch",
                format!(
                    "episode `{}` policy `{}` does not match expected immutable policy `{}`",
                    ep.episode_id, ep.policy.policy_version, expected_policy.policy_version
                ),
                None,
            );
        }
        if !ep.reward.score.is_finite() {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "non_finite_reward",
                format!("episode `{}` has non-finite reward score", ep.episode_id),
                None,
            );
        }
        // Only classify non-reproducible as Invalid when episode wasn't operationally unavailable
        // (cancelled / infra failure / budget exhausted may naturally have reproducible=false).
        if matches!(ep.reward.outcome_kind, EpisodeOutcomeKind::Completed)
            && !ep.reward.reproducible
        {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "unreproducible_reward",
                format!(
                    "completed episode `{}` has reproducible=false",
                    ep.episode_id
                ),
                None,
            );
        }
    }

    // Pass 2: Operational availability checks -> `Unavailable`.
    for &(ep, _) in entries {
        match ep.reward.outcome_kind {
            EpisodeOutcomeKind::Completed => {}
            EpisodeOutcomeKind::BudgetExhausted if config.grouping.allow_budget_exhausted => {
                if !ep.reward.reproducible {
                    return make_rejected(
                        BaselineGroupClass::Invalid,
                        "unreproducible_reward",
                        format!(
                            "budget_exhausted episode `{}` has reproducible=false",
                            ep.episode_id
                        ),
                        None,
                    );
                }
            }
            EpisodeOutcomeKind::BudgetExhausted => {
                return make_rejected(
                    BaselineGroupClass::Unavailable,
                    "budget_exhausted",
                    format!(
                        "episode `{}` exhausted turn budget (allow_budget_exhausted=false)",
                        ep.episode_id
                    ),
                    None,
                );
            }
            EpisodeOutcomeKind::Cancelled => {
                return make_rejected(
                    BaselineGroupClass::Unavailable,
                    "cancelled_episode",
                    format!(
                        "episode `{}` was cancelled before completion",
                        ep.episode_id
                    ),
                    None,
                );
            }
            EpisodeOutcomeKind::InfrastructureFailure => {
                return make_rejected(
                    BaselineGroupClass::Unavailable,
                    "infrastructure_failure",
                    format!(
                        "episode `{}` aborted due to infrastructure failure",
                        ep.episode_id
                    ),
                    None,
                );
            }
            EpisodeOutcomeKind::Contaminated => {
                return make_rejected(
                    BaselineGroupClass::Invalid,
                    "contaminated_episode",
                    format!("episode `{}` was contaminated", ep.episode_id),
                    None,
                );
            }
        }
        for turn in &ep.turns {
            if turn.finish_reason == RolloutFinishReason::Cancelled {
                return make_rejected(
                    BaselineGroupClass::Unavailable,
                    "cancelled_turn",
                    format!(
                        "episode `{}` turn {} finished with cancelled",
                        ep.episode_id, turn.turn_index
                    ),
                    None,
                );
            }
        }
    }

    // Pass 3: Detailed trajectory, token, logprob, mask, and sampling support integrity -> `Invalid`.
    let mut sampling_evidence = Vec::new();
    let mut reward_evidence_digests = Vec::new();
    let mut group_trainable_tokens = 0u64;
    let mut rewards = Vec::with_capacity(entries.len());

    for &(ep, _) in entries {
        if ep.turns.is_empty() {
            return make_rejected(
                BaselineGroupClass::Invalid,
                "empty_turns",
                format!("episode `{}` has zero turns", ep.episode_id),
                None,
            );
        }
        let mut prev_turn_index: Option<u32> = None;
        let mut prev_epoch: Option<u32> = None;
        for turn in &ep.turns {
            if let Some(prev) = prev_turn_index
                && turn.turn_index <= prev
            {
                return make_rejected(
                    BaselineGroupClass::Invalid,
                    "non_monotonic_turn_index",
                    format!("episode `{}` has non-monotonic turn_index", ep.episode_id),
                    None,
                );
            }
            if let Some(prev_e) = prev_epoch
                && turn.context_epoch < prev_e
            {
                return make_rejected(
                    BaselineGroupClass::Invalid,
                    "regressed_context_epoch",
                    format!("episode `{}` regressed context_epoch", ep.episode_id),
                    None,
                );
            }
            prev_turn_index = Some(turn.turn_index);
            prev_epoch = Some(turn.context_epoch);

            if !seen_attempt_ids.insert(turn.attempt_id.as_str()) {
                return make_rejected(
                    BaselineGroupClass::Invalid,
                    "duplicate_attempt_id",
                    format!("duplicate turn attempt_id `{}`", turn.attempt_id),
                    None,
                );
            }
            match validate_turn_for_pilot(turn, &expected_policy.policy_version, config.max_seq_len)
            {
                Ok(trainable) => {
                    group_trainable_tokens = group_trainable_tokens.saturating_add(trainable);
                }
                Err(reason) => {
                    return make_rejected(
                        BaselineGroupClass::Invalid,
                        "invalid_trajectory_or_sampling",
                        format!(
                            "episode `{}` turn {}: {reason}",
                            ep.episode_id, turn.turn_index
                        ),
                        None,
                    );
                }
            }
            sampling_evidence.push(json!({
                "attempt_id": turn.attempt_id,
                "turn_index": turn.turn_index,
                "sampling_support": turn.sampling_support,
                "sampled_len": turn.sampled_token_ids.len(),
            }));
        }
        reward_evidence_digests.push(ep.reward.evidence_digest.clone());
        rewards.push(ep.reward.score);
    }

    // Pass 4: Minimum group size check -> `Unavailable` when valid episodes exist but too few.
    if entries.len() < config.grouping.min_group_size {
        return make_rejected(
            BaselineGroupClass::Unavailable,
            "insufficient_group_size",
            format!(
                "group has {} valid attempt(s), below required min_group_size {}",
                entries.len(),
                config.grouping.min_group_size
            ),
            None,
        );
    }

    let sampling_evidence_digest = canonical_digest(&Value::Array(sampling_evidence))
        .ok()
        .map(|h| format!("sha256:{h}"));

    // Pass 5: Reward variance / GRPO advantage normalization -> `Flat` vs `Usable`.
    match compute_group_advantages(&rewards, config.grouping.reward_std_eps) {
        Ok(GroupAdvantageStats::Flat { mean_reward }) => GroupClassificationOutput {
            record: BaselineGroupRecord {
                group_id: group_id.to_owned(),
                classification: BaselineGroupClass::Flat,
                reason_code: "flat_reward_variance".to_owned(),
                reason_detail: format!(
                    "all {} attempts achieved effectively identical reward (mean={mean_reward:.6})",
                    entries.len()
                ),
                episode_count: entries.len(),
                episode_ids,
                task_id,
                case_identity,
                policy_version,
                mean_reward: Some(mean_reward),
                std_reward: Some(0.0),
                advantages: Vec::new(),
                trainable_tokens: group_trainable_tokens,
                sampling_evidence_digest,
                reward_evidence_digests,
            },
            batch_group: None,
        },
        Ok(GroupAdvantageStats::Usable {
            advantages,
            mean_reward,
            std_reward,
        }) => {
            let batch_episodes: Vec<GrpoBatchEpisode> = entries
                .iter()
                .zip(advantages.iter().copied())
                .map(|(&(ep, _), adv)| {
                    let turns = ep
                        .turns
                        .iter()
                        .map(|t| {
                            let prompt_len = t.prompt_token_ids.len();
                            let trainable = t
                                .action_mask
                                .get(prompt_len..)
                                .unwrap_or(&[])
                                .iter()
                                .filter(|&&b| b == 1)
                                .count() as u64;
                            GrpoBatchTurn {
                                turn_index: t.turn_index,
                                context_epoch: t.context_epoch,
                                attempt_id: t.attempt_id.clone(),
                                prompt_token_ids: t.prompt_token_ids.clone(),
                                sampled_token_ids: t.sampled_token_ids.clone(),
                                processed_logprobs: t.processed_logprobs.clone(),
                                action_mask: t.action_mask.clone(),
                                sampling_support: t.sampling_support.clone(),
                                trainable_token_count: trainable,
                            }
                        })
                        .collect();
                    GrpoBatchEpisode {
                        episode_id: ep.episode_id.clone(),
                        attempt_id: ep.attempt_id.clone(),
                        retry_index: ep.retry_index,
                        reward_score: ep.reward.score,
                        reward_passed: ep.reward.passed,
                        reward_evidence_digest: ep.reward.evidence_digest.clone(),
                        advantage: adv,
                        turns,
                    }
                })
                .collect();
            let batch_group = GrpoBatchGroup {
                group_id: group_id.to_owned(),
                task: first_ep.task.clone(),
                policy: first_ep.policy.clone(),
                mean_reward,
                std_reward,
                advantages: advantages.clone(),
                episodes: batch_episodes,
            };
            GroupClassificationOutput {
                record: BaselineGroupRecord {
                    group_id: group_id.to_owned(),
                    classification: BaselineGroupClass::Usable,
                    reason_code: "eligible".to_owned(),
                    reason_detail: format!(
                        "usable GRPO group ({} attempts, mean={mean_reward:.4}, std={std_reward:.4})",
                        entries.len()
                    ),
                    episode_count: entries.len(),
                    episode_ids,
                    task_id,
                    case_identity,
                    policy_version,
                    mean_reward: Some(mean_reward),
                    std_reward: Some(std_reward),
                    advantages,
                    trainable_tokens: group_trainable_tokens,
                    sampling_evidence_digest,
                    reward_evidence_digests,
                },
                batch_group: Some(batch_group),
            }
        }
        Err(err) => make_rejected(
            BaselineGroupClass::Invalid,
            "advantage_computation_failed",
            err.to_string(),
            None,
        ),
    }
}

fn build_missing_acceptance_evidence(
    config: &PilotRunConfig,
    counts: &BaselineGroupCounts,
    rejection_breakdown: &BTreeMap<String, u64>,
) -> Vec<String> {
    if counts.usable > 0 {
        return Vec::new();
    }
    let mut missing = vec![format!(
        "at least 1 usable training group with >= {} completed reproducible attempts bound to one task and one immutable behavior policy with non-zero reward variance (std > {:e})",
        config.grouping.min_group_size, config.grouping.reward_std_eps
    )];
    if counts.total == 0 {
        missing.push(
            "fresh scored training-split rollout interchange bundles containing candidate task groups"
                .to_owned(),
        );
    }
    if counts.flat > 0 {
        missing.push(format!(
            "reward contrast across attempts: {} candidate group(s) were flat (zero reward variance)",
            counts.flat
        ));
    }
    if counts.invalid > 0 {
        let reasons: Vec<String> = rejection_breakdown
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "flat_reward_variance"
                        | "infrastructure_failure"
                        | "cancelled_episode"
                        | "cancelled_turn"
                        | "budget_exhausted"
                        | "insufficient_group_size"
                        | "empty_group"
                )
            })
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        missing.push(format!(
            "remediation of {} invalid group(s) ({})",
            counts.invalid,
            reasons.join(", ")
        ));
    }
    if counts.unavailable > 0 {
        missing.push(format!(
            "complete operational rollout coverage: {} group(s) were unavailable due to infra/cancellation/budget/insufficient attempts",
            counts.unavailable
        ));
    }
    missing
}

// ---------------------------------------------------------------------------
// Pure-Rust safetensors encoder/inspector & clean PEFT 0.22 checkpoint I/O (AC2)
// ---------------------------------------------------------------------------

/// Supported safetensors element dtypes aligned with `core_llm::adapter::SafetensorsDType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SafetensorsDType {
    F32,
    BF16,
    F16,
}

impl SafetensorsDType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::F32 => "F32",
            Self::BF16 => "BF16",
            Self::F16 => "F16",
        }
    }

    pub const fn byte_size(self) -> u64 {
        match self {
            Self::F32 => 4,
            Self::BF16 | Self::F16 => 2,
        }
    }

    pub fn parse(raw: &str) -> Result<Self, TrainingPilotError> {
        match raw {
            "F32" => Ok(Self::F32),
            "BF16" => Ok(Self::BF16),
            "F16" => Ok(Self::F16),
            other => Err(TrainingPilotError::PeftVerificationFailed(format!(
                "unsupported safetensors dtype `{other}`"
            ))),
        }
    }
}

/// One tensor entry for pure-Rust deterministic `.safetensors` serialization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SafetensorsWriteEntry {
    pub name: String,
    pub dtype: SafetensorsDType,
    pub shape: Vec<usize>,
    pub bytes: Vec<u8>,
}

/// Parsed tensor metadata from a `.safetensors` header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetensorsTensorMeta {
    pub dtype: SafetensorsDType,
    pub shape: Vec<usize>,
    pub data_offsets: [u64; 2],
}

/// Header-only representation of a `.safetensors` file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetensorsHeader {
    pub header_len: u64,
    pub file_len: u64,
    pub metadata: BTreeMap<String, String>,
    pub tensors: BTreeMap<String, SafetensorsTensorMeta>,
}

/// Deterministic pure-Rust `.safetensors` encoder (zero tensor-library dependencies).
pub fn encode_safetensors(
    entries: &[SafetensorsWriteEntry],
    metadata: &BTreeMap<String, String>,
) -> Result<Vec<u8>, TrainingPilotError> {
    let mut ordered: BTreeMap<&str, &SafetensorsWriteEntry> = BTreeMap::new();
    for entry in entries {
        if entry.name.trim().is_empty() || entry.name == "__metadata__" {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "invalid safetensors tensor key `{}`",
                entry.name
            )));
        }
        if ordered.insert(entry.name.as_str(), entry).is_some() {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "duplicate safetensors tensor key `{}`",
                entry.name
            )));
        }
    }

    let mut header_map = Map::new();
    if !metadata.is_empty() {
        let mut meta_obj = Map::new();
        for (k, v) in metadata {
            meta_obj.insert(k.clone(), Value::String(v.clone()));
        }
        header_map.insert("__metadata__".to_owned(), Value::Object(meta_obj));
    }

    let mut cursor = 0u64;
    let mut total_payload = 0usize;
    for (&name, entry) in &ordered {
        let mut elem_count = 1u64;
        for &dim in &entry.shape {
            elem_count = elem_count.checked_mul(dim as u64).ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!(
                    "shape overflow for tensor `{name}`"
                ))
            })?;
        }
        let expected_bytes = elem_count
            .checked_mul(entry.dtype.byte_size())
            .ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!(
                    "byte size overflow for tensor `{name}`"
                ))
            })?;
        if entry.bytes.len() as u64 != expected_bytes {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "tensor `{name}` byte length {} != expected {expected_bytes}",
                entry.bytes.len()
            )));
        }
        let start = cursor;
        let end = cursor.checked_add(expected_bytes).ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed("safetensors data offset overflow".into())
        })?;
        cursor = end;
        total_payload = total_payload
            .checked_add(entry.bytes.len())
            .ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed("safetensors payload overflow".into())
            })?;
        header_map.insert(
            name.to_owned(),
            json!({
                "dtype": entry.dtype.as_str(),
                "shape": entry.shape,
                "data_offsets": [start, end],
            }),
        );
    }

    let header_bytes = jcs::canonicalize(&Value::Object(header_map))
        .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?
        .into_bytes();
    let mut out = Vec::with_capacity(8 + header_bytes.len() + total_payload);
    out.extend_from_slice(&(header_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(&header_bytes);
    for entry in ordered.values() {
        out.extend_from_slice(&entry.bytes);
    }
    Ok(out)
}

/// Inspect and validate a `.safetensors` file header without loading tensor payload bytes.
pub fn inspect_safetensors_header(path: &Path) -> Result<SafetensorsHeader, TrainingPilotError> {
    let mut file = File::open(path).map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    let file_len = file
        .metadata()
        .map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?
        .len();
    if file_len < 8 {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "safetensors file `{}` is shorter than 8 bytes",
            path.display()
        )));
    }
    let mut len_buf = [0u8; 8];
    file.read_exact(&mut len_buf)
        .map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
    let header_len = u64::from_le_bytes(len_buf);
    if header_len == 0 || header_len as usize > MAX_SAFETENSORS_HEADER_BYTES {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "invalid safetensors header_len {header_len}"
        )));
    }
    let data_start = 8u64.checked_add(header_len).ok_or_else(|| {
        TrainingPilotError::PeftVerificationFailed("safetensors header_len overflow".into())
    })?;
    if data_start > file_len {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "safetensors header extends past EOF".into(),
        ));
    }
    let data_len = file_len - data_start;
    let mut header_bytes = vec![0u8; header_len as usize];
    file.read_exact(&mut header_bytes)
        .map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
    let root: Value = serde_json::from_slice(&header_bytes).map_err(|e| {
        TrainingPilotError::PeftVerificationFailed(format!("invalid safetensors header JSON: {e}"))
    })?;
    let obj = root.as_object().ok_or_else(|| {
        TrainingPilotError::PeftVerificationFailed("safetensors header is not a JSON object".into())
    })?;

    let mut metadata = BTreeMap::new();
    let mut tensors = BTreeMap::new();
    for (key, val) in obj {
        if key == "__metadata__" {
            let meta_obj = val.as_object().ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(
                    "safetensors __metadata__ is not an object".into(),
                )
            })?;
            for (mk, mv) in meta_obj {
                let s = mv.as_str().ok_or_else(|| {
                    TrainingPilotError::PeftVerificationFailed(format!(
                        "safetensors metadata `{mk}` is not a string"
                    ))
                })?;
                metadata.insert(mk.clone(), s.to_owned());
            }
            continue;
        }
        let t_obj = val.as_object().ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!(
                "safetensors tensor `{key}` entry is not an object"
            ))
        })?;
        let dtype_str = t_obj.get("dtype").and_then(Value::as_str).ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!("tensor `{key}` missing dtype"))
        })?;
        let dtype = SafetensorsDType::parse(dtype_str)?;
        let shape_arr = t_obj
            .get("shape")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!("tensor `{key}` missing shape"))
            })?;
        let mut shape = Vec::with_capacity(shape_arr.len());
        let mut elem_count = 1u64;
        for d in shape_arr {
            let dim = d.as_u64().ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!(
                    "tensor `{key}` has invalid shape dim"
                ))
            })?;
            shape.push(dim as usize);
            elem_count = elem_count.checked_mul(dim).ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!("tensor `{key}` shape overflow"))
            })?;
        }
        let offsets_arr = t_obj
            .get("data_offsets")
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .ok_or_else(|| {
                TrainingPilotError::PeftVerificationFailed(format!(
                    "tensor `{key}` missing 2-element data_offsets"
                ))
            })?;
        let start = offsets_arr[0].as_u64().ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!(
                "tensor `{key}` invalid start offset"
            ))
        })?;
        let end = offsets_arr[1].as_u64().ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!("tensor `{key}` invalid end offset"))
        })?;
        if end < start || end > data_len {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "tensor `{key}` offsets [{start}, {end}] exceed data section ({data_len})"
            )));
        }
        let expected_bytes = elem_count.checked_mul(dtype.byte_size()).ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!("tensor `{key}` byte size overflow"))
        })?;
        if end - start != expected_bytes {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "tensor `{key}` span {} != expected {expected_bytes}",
                end - start
            )));
        }
        tensors.insert(
            key.clone(),
            SafetensorsTensorMeta {
                dtype,
                shape,
                data_offsets: [start, end],
            },
        );
    }

    Ok(SafetensorsHeader {
        header_len,
        file_len,
        metadata,
        tensors,
    })
}

/// Content-addressed receipt for an exported PEFT 0.22 checkpoint directory.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeftCheckpointReceipt {
    pub peft_dir: String,
    pub config_sha256: String,
    pub weights_sha256: String,
    pub adapter_digest: String,
    pub tensor_count: usize,
}

/// Canonical PEFT adapter digest matching `core_llm::adapter::canonical_adapter_digest`.
pub fn canonical_adapter_digest(config_sha256: &str, weights_sha256: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!("config_sha256={config_sha256}\nweights_sha256={weights_sha256}\n").as_bytes(),
    );
    format!("sha256:{}", sha256_finalize_hex(hasher))
}

/// Atomically write a pure PEFT 0.22 adapter checkpoint containing ONLY `adapter_config.json`
/// and `adapter_model.safetensors` (strictly zero optimizer, RNG, or resume metadata).
pub fn write_peft_checkpoint(
    peft_dir: &Path,
    base: &TrainingBaseSpec,
    lora: &LoraTrainingSpec,
    entries: &[SafetensorsWriteEntry],
) -> Result<PeftCheckpointReceipt, TrainingPilotError> {
    let parent = validated_output_parent(peft_dir, "peft_dir")?;
    base.validate()?;
    lora.validate_for_pilot(base.family)?;
    let normalized_lora = lora.normalized();

    match fs::symlink_metadata(peft_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TrainingPilotError::SymlinkNotAllowed(
                peft_dir.display().to_string(),
            ));
        }
        Ok(_) => {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "refusing to overwrite existing PEFT directory `{}`",
                peft_dir.display()
            )));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: peft_dir.display().to_string(),
                reason: e.to_string(),
            });
        }
    }
    if entries.is_empty() {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "PEFT checkpoint requires at least one adapter tensor".into(),
        ));
    }
    verify_adapter_tensor_keys(base.family, &normalized_lora.target_modules, entries)?;

    let adapter_config = json!({
        "peft_type": "LORA",
        "task_type": "CAUSAL_LM",
        "base_model_name_or_path": base.repo_id,
        "revision": base.revision,
        "r": normalized_lora.rank,
        "lora_alpha": normalized_lora.alpha,
        "use_rslora": normalized_lora.use_rslora,
        "bias": "none",
        "target_modules": normalized_lora.target_modules,
        "target_parameters": normalized_lora.target_parameters,
        "rank_pattern": normalized_lora.rank_pattern,
        "alpha_pattern": normalized_lora.alpha_pattern,
    });
    let config_bytes = jcs::canonicalize(&adapter_config)
        .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?
        .into_bytes();

    let mut st_meta = BTreeMap::new();
    st_meta.insert("format".to_owned(), "pt".to_owned());
    let weights_bytes = encode_safetensors(entries, &st_meta)?;

    let config_sha256 = sha256_hex(&config_bytes);
    let weights_sha256 = sha256_hex(&weights_bytes);
    let adapter_digest = canonical_adapter_digest(&config_sha256, &weights_sha256);

    fs::create_dir_all(parent).map_err(|e| TrainingPilotError::Io {
        path: parent.display().to_string(),
        reason: e.to_string(),
    })?;
    let staging = unique_staging_dir(parent, ".peft-staging");
    fs::create_dir(&staging).map_err(|e| TrainingPilotError::Io {
        path: staging.display().to_string(),
        reason: e.to_string(),
    })?;

    let write_res = (|| -> Result<(), TrainingPilotError> {
        write_and_sync_file(&staging.join(PEFT_ADAPTER_CONFIG_FILENAME), &config_bytes)?;
        write_and_sync_file(&staging.join(PEFT_ADAPTER_WEIGHTS_FILENAME), &weights_bytes)?;
        sync_dir(&staging)?;
        fs::rename(&staging, peft_dir).map_err(|e| TrainingPilotError::Io {
            path: peft_dir.display().to_string(),
            reason: e.to_string(),
        })?;
        sync_dir(parent)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    Ok(PeftCheckpointReceipt {
        peft_dir: peft_dir.display().to_string(),
        config_sha256,
        weights_sha256,
        adapter_digest,
        tensor_count: entries.len(),
    })
}

/// Fail-closed verification that a PEFT directory contains ONLY `adapter_config.json` and
/// `adapter_model.safetensors`, contains zero symlinks or optimizer state files, matches the
/// configured base & target projections, and matches its expected canonical `adapter_digest`.
pub fn verify_peft_checkpoint_dir(
    peft_dir: &Path,
    base: &TrainingBaseSpec,
    lora: &LoraTrainingSpec,
    expected_receipt: Option<&PeftCheckpointReceipt>,
) -> Result<PeftCheckpointReceipt, TrainingPilotError> {
    reject_parent_dir_components(peft_dir, "peft_dir")?;
    base.validate()?;
    lora.validate_for_pilot(base.family)?;
    let normalized_lora = lora.normalized();

    let dir_meta = match fs::symlink_metadata(peft_dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "PEFT directory `{}` does not exist",
                peft_dir.display()
            )));
        }
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: peft_dir.display().to_string(),
                reason: e.to_string(),
            });
        }
    };
    if dir_meta.file_type().is_symlink() {
        return Err(TrainingPilotError::SymlinkNotAllowed(
            peft_dir.display().to_string(),
        ));
    }
    if !dir_meta.file_type().is_dir() {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "PEFT path `{}` is not a directory",
            peft_dir.display()
        )));
    }

    let mut found_files = BTreeSet::new();
    for entry in fs::read_dir(peft_dir).map_err(|e| TrainingPilotError::Io {
        path: peft_dir.display().to_string(),
        reason: e.to_string(),
    })? {
        let entry = entry.map_err(|e| TrainingPilotError::Io {
            path: peft_dir.display().to_string(),
            reason: e.to_string(),
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        if meta.file_type().is_symlink() {
            return Err(TrainingPilotError::SymlinkNotAllowed(
                path.display().to_string(),
            ));
        }
        if !meta.file_type().is_file() {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "PEFT entry `{}` must be a regular file",
                path.display()
            )));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name != PEFT_ADAPTER_CONFIG_FILENAME && name != PEFT_ADAPTER_WEIGHTS_FILENAME {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "unexpected file `{name}` in PEFT directory (optimizer/resume state must stay strictly separated)"
            )));
        }
        found_files.insert(name);
    }
    if found_files.len() != 2 {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "PEFT directory must contain exactly `{PEFT_ADAPTER_CONFIG_FILENAME}` and `{PEFT_ADAPTER_WEIGHTS_FILENAME}`"
        )));
    }

    let cfg_path = peft_dir.join(PEFT_ADAPTER_CONFIG_FILENAME);
    let weights_path = peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME);
    let cfg_bytes = fs::read(&cfg_path).map_err(|e| TrainingPilotError::Io {
        path: cfg_path.display().to_string(),
        reason: e.to_string(),
    })?;
    let cfg_val: Value = serde_json::from_slice(&cfg_bytes).map_err(|e| {
        TrainingPilotError::PeftVerificationFailed(format!("invalid adapter_config.json: {e}"))
    })?;
    if cfg_val.get("peft_type").and_then(Value::as_str) != Some("LORA") {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "adapter_config.json peft_type must be `LORA`".into(),
        ));
    }
    let cfg_base = cfg_val
        .get("base_model_name_or_path")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !cfg_base.eq_ignore_ascii_case(base.repo_id.trim()) {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "adapter_config.json base_model_name_or_path `{cfg_base}` != expected `{}`",
            base.repo_id
        )));
    }
    let cfg_rev = cfg_val
        .get("revision")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if cfg_rev != base.revision.trim() {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "adapter_config.json revision `{cfg_rev}` != expected `{}`",
            base.revision
        )));
    }
    if cfg_val.get("r").and_then(Value::as_u64) != Some(u64::from(normalized_lora.rank)) {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "adapter_config.json r must equal configured rank {}",
            normalized_lora.rank
        )));
    }
    let cfg_alpha = cfg_val.get("lora_alpha").and_then(Value::as_f64);
    if !cfg_alpha.is_some_and(|a| {
        a.is_finite() && canonical_f64_bits(a) == canonical_f64_bits(normalized_lora.alpha)
    }) {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "adapter_config.json lora_alpha must equal configured alpha {}",
            normalized_lora.alpha
        )));
    }
    if cfg_val.get("use_rslora").and_then(Value::as_bool) != Some(normalized_lora.use_rslora) {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "adapter_config.json use_rslora must equal configured {}",
            normalized_lora.use_rslora
        )));
    }
    if let Some(tp_val) = cfg_val.get("target_parameters")
        && !tp_val.is_null()
    {
        let Some(tp_arr) = tp_val.as_array() else {
            return Err(TrainingPilotError::PeftVerificationFailed(
                "adapter_config.json target_parameters must be an empty array or absent".into(),
            ));
        };
        if let Some(first_param) = tp_arr.first() {
            return Err(TrainingPilotError::UnsupportedOrFrozenTarget {
                target: first_param
                    .as_str()
                    .map_or_else(|| first_param.to_string(), str::to_owned),
                reason:
                    "adapter_config.json target_parameters must remain empty in the bounded pilot"
                        .into(),
            });
        }
    }
    let Some(cfg_modules_arr) = cfg_val.get("target_modules").and_then(Value::as_array) else {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "adapter_config.json target_modules must be an array of strings".into(),
        ));
    };
    let mut cfg_modules_set = BTreeSet::new();
    for item in cfg_modules_arr {
        let Some(s) = item.as_str() else {
            return Err(TrainingPilotError::PeftVerificationFailed(
                "adapter_config.json target_modules entries must be strings".into(),
            ));
        };
        let trimmed = s.trim().to_owned();
        if trimmed.is_empty() || !cfg_modules_set.insert(trimmed) {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "adapter_config.json target_modules contains empty or duplicate entry `{s}`"
            )));
        }
    }
    let expected_modules_set: BTreeSet<String> =
        normalized_lora.target_modules.iter().cloned().collect();
    if cfg_modules_set != expected_modules_set {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "adapter_config.json target_modules does not match configured lora.target_modules"
                .into(),
        ));
    }

    let header = inspect_safetensors_header(&weights_path)?;
    for meta_key in header.metadata.keys() {
        let lower = meta_key.to_ascii_lowercase();
        if lower.contains("optimizer")
            || lower.contains("resume")
            || lower.contains("adam")
            || lower.contains("rng")
            || lower.contains("policy_state")
            || lower.contains("checkpoint")
        {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "adapter_model.safetensors __metadata__ contains forbidden optimizer/resume key `{meta_key}`"
            )));
        }
    }
    if header.tensors.is_empty() {
        return Err(TrainingPilotError::PeftVerificationFailed(
            "adapter_model.safetensors contains zero tensors".into(),
        ));
    }
    if base.family == BaseModelFamily::NemoChonkNano {
        verify_nano_projection_shapes(&normalized_lora, &header)?;
    }
    let allowed_targets = normalized_lora.target_modules;
    for key in header.tensors.keys() {
        verify_single_adapter_tensor_key(base.family, &allowed_targets, key)?;
    }

    let config_sha256 = sha256_hex(&cfg_bytes);
    let weights_sha256 = sha256_file_hex(&weights_path)?;
    let adapter_digest = canonical_adapter_digest(&config_sha256, &weights_sha256);

    if let Some(exp) = expected_receipt
        && (exp.config_sha256 != config_sha256
            || exp.weights_sha256 != weights_sha256
            || exp.adapter_digest != adapter_digest)
    {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "PEFT adapter digest mismatch: expected `{}`, found `{adapter_digest}`",
            exp.adapter_digest
        )));
    }

    Ok(PeftCheckpointReceipt {
        peft_dir: peft_dir.display().to_string(),
        config_sha256,
        weights_sha256,
        adapter_digest,
        tensor_count: header.tensors.len(),
    })
}

/// The pinned snapshot stores 16 x 256 query channels and a 3072-wide
/// hidden state. PEFT exports a logical pair per target irrespective of
/// the immutable trunk's packed storage.
fn verify_nano_projection_shapes(
    lora: &LoraTrainingSpec,
    header: &SafetensorsHeader,
) -> Result<(), TrainingPilotError> {
    for name in &lora.target_modules {
        let (input, output) = if name.ends_with(".wq") {
            (3072, 4096)
        } else {
            (4096, 3072)
        };
        let rank = *lora.rank_pattern.get(name).unwrap_or(&lora.rank) as usize;
        for (projection, shape) in [("A", [rank, input]), ("B", [output, rank])] {
            let key = format!("base_model.model.{name}.lora_{projection}.weight");
            if header
                .tensors
                .get(&key)
                .is_none_or(|meta| meta.shape != shape)
            {
                return Err(TrainingPilotError::PeftVerificationFailed(
                    "missing or mismatched Nano projection tensor".into(),
                ));
            }
        }
    }
    Ok(())
}

fn verify_adapter_tensor_keys(
    family: BaseModelFamily,
    allowed_targets: &[String],
    entries: &[SafetensorsWriteEntry],
) -> Result<(), TrainingPilotError> {
    for entry in entries {
        verify_single_adapter_tensor_key(family, allowed_targets, &entry.name)?;
    }
    Ok(())
}

/// Ensure a safetensors tensor key belongs strictly to a declared LoRA target (`lora_A.weight`
/// or `lora_B.weight`) and NEVER targets any frozen architectural family.
pub fn verify_single_adapter_tensor_key(
    family: BaseModelFamily,
    allowed_targets: &[String],
    key: &str,
) -> Result<(), TrainingPilotError> {
    let Some(stem_with_prefix) = key
        .strip_suffix(".lora_A.weight")
        .or_else(|| key.strip_suffix(".lora_B.weight"))
    else {
        return Err(TrainingPilotError::UnexpectedTensorMutation(key.to_owned()));
    };
    if family == BaseModelFamily::NemoChonkNano {
        if let Some(target) = stem_with_prefix.strip_prefix("base_model.model.")
            && NANO_PILOT_TARGET_MODULES.contains(&target)
            && allowed_targets.iter().any(|name| name == target)
        {
            return Ok(());
        }
        return Err(TrainingPilotError::UnexpectedTensorMutation(key.to_owned()));
    }
    let Some(rest) = stem_with_prefix.strip_prefix("base_model.model.model.language_model.layers.")
    else {
        return Err(TrainingPilotError::UnexpectedTensorMutation(key.to_owned()));
    };
    let Some((digits, suffix)) = rest.split_once('.') else {
        return Err(TrainingPilotError::UnexpectedTensorMutation(key.to_owned()));
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(TrainingPilotError::UnexpectedTensorMutation(key.to_owned()));
    }
    if let Some(reason) = forbidden_frozen_target_reason(suffix) {
        return Err(TrainingPilotError::UnsupportedOrFrozenTarget {
            target: key.to_owned(),
            reason: reason.to_owned(),
        });
    }
    let admitted = allowed_targets.iter().any(|t| {
        let trimmed = t.trim();
        match parse_optional_layer_target(trimmed) {
            Some((target_layer, target_suffix)) => {
                target_layer == digits && target_suffix == suffix
            }
            None => trimmed == suffix,
        }
    });
    if !admitted {
        return Err(TrainingPilotError::UnexpectedTensorMutation(format!(
            "`{key}` ({}) is outside declared target_modules",
            family.as_str()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Atomic committed resume state (`sceneworks.llm_lora_resume.v1`) (AC1)
// ---------------------------------------------------------------------------

/// Lifecycle status recorded in `resume_state.json`. Only `Committed` may resume a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointStatus {
    Committed,
    Partial,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RngResumeState {
    pub seed: u64,
    pub step_cursor: u64,
    pub draw_counter: u64,
    pub stream_version: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingMetricsSnapshot {
    pub loss: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mean_reward: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kl_divergence: Option<f64>,
    pub grad_norm: f64,
    pub tokens_processed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeState {
    pub schema_version: String,
    pub status: CheckpointStatus,
    pub job_identity_digest: String,
    pub base: TrainingBaseSpec,
    pub template: TemplateIdentity,
    pub dataset_digest: String,
    pub step: u32,
    pub optimizer_step: u32,
    pub policy_version: String,
    pub adapter_digest: String,
    pub peft_weights_sha256: String,
    pub peft_config_sha256: String,
    pub consumed_gpu_seconds: u64,
    pub consumed_spend_usd: f64,
    pub rng_state: RngResumeState,
    pub metrics: TrainingMetricsSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyResumeState {
    pub policy_version: String,
    pub accepted_groups: u64,
    pub rejected_groups: u64,
    pub flat_reward_groups: u64,
    #[serde(default)]
    pub last_committed_group_ids: Vec<String>,
    #[serde(default)]
    pub last_committed_episode_ids: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestFileEntry {
    pub size_bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResumeManifest {
    pub schema_version: String,
    pub checkpoint_digest: String,
    pub files: BTreeMap<String, ManifestFileEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommittedResumeReceipt {
    pub resume_dir: String,
    pub checkpoint_digest: String,
    pub job_identity_digest: String,
    pub adapter_digest: String,
    pub step: u32,
    pub optimizer_step: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ValidatedResumeBundle {
    pub resume_dir: PathBuf,
    pub manifest: ResumeManifest,
    pub state: ResumeState,
    pub policy_state: PolicyResumeState,
    pub optimizer_header: SafetensorsHeader,
}

/// Deterministic `checkpoint_digest` matching `SW-F383` (`checkpoint::compute_checkpoint_digest`).
pub fn compute_checkpoint_digest(
    schema_version: &str,
    files: &BTreeMap<String, ManifestFileEntry>,
) -> Result<String, TrainingPilotError> {
    let mut hasher = Sha256::new();
    hasher.update(format!("schema_version={schema_version}\n").as_bytes());
    for (name, entry) in files {
        let sha = require_sha256_hex("manifest.files.sha256", &entry.sha256)?;
        hasher.update(format!("{name} {} {sha}\n", entry.size_bytes).as_bytes());
    }
    Ok(format!("sha256:{}", sha256_finalize_hex(hasher)))
}

/// Reject empty paths or any `..` parent-directory traversal component.
pub fn reject_parent_dir_components(path: &Path, field: &str) -> Result<(), TrainingPilotError> {
    if path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()) {
        return Err(TrainingPilotError::InvalidField {
            field: field.to_owned(),
            reason: "artifact path must not be empty".into(),
        });
    }
    if path.components().any(|c| {
        matches!(c, Component::ParentDir) || matches!(c, Component::Normal(p) if p == "..")
    }) {
        return Err(TrainingPilotError::InvalidField {
            field: field.to_owned(),
            reason: format!(
                "path `{}` must not contain parent-directory traversal (`..`)",
                path.display()
            ),
        });
    }
    Ok(())
}

/// Ensure PEFT output and resume state directories are strictly disjoint (neither equals nor
/// nests inside the other, across both absolutized lexical paths and canonicalized existing
/// ancestor paths so relative/absolute and symlinked-parent aliases cannot bypass disjointness).
pub fn ensure_disjoint_artifact_dirs(
    peft_dir: &Path,
    resume_dir: &Path,
) -> Result<(), TrainingPilotError> {
    reject_parent_dir_components(peft_dir, "peft_dir")?;
    reject_parent_dir_components(resume_dir, "resume_dir")?;
    let a_lex = normalize_lexical_path(&absolutize_path(peft_dir)?);
    let b_lex = normalize_lexical_path(&absolutize_path(resume_dir)?);
    if a_lex == b_lex || a_lex.starts_with(&b_lex) || b_lex.starts_with(&a_lex) {
        return Err(TrainingPilotError::OverlappingArtifactDirectories {
            peft_dir: peft_dir.display().to_string(),
            resume_dir: resume_dir.display().to_string(),
        });
    }
    let a_res = resolve_path_for_disjointness(&a_lex);
    let b_res = resolve_path_for_disjointness(&b_lex);
    if a_res == b_res || a_res.starts_with(&b_res) || b_res.starts_with(&a_res) {
        return Err(TrainingPilotError::OverlappingArtifactDirectories {
            peft_dir: peft_dir.display().to_string(),
            resume_dir: resume_dir.display().to_string(),
        });
    }
    Ok(())
}

/// Atomically write a committed `sceneworks.llm_lora_resume.v1` directory disjoint from `peft_dir`.
#[allow(clippy::too_many_arguments)]
pub fn write_committed_resume_bundle(
    resume_dir: &Path,
    peft_dir: &Path,
    config: &PilotRunConfig,
    peft_receipt: &PeftCheckpointReceipt,
    step: u32,
    optimizer_step: u32,
    consumed_gpu_seconds: u64,
    consumed_spend_usd: f64,
    policy_state: &PolicyResumeState,
    rng_state: &RngResumeState,
    metrics: &TrainingMetricsSnapshot,
    optimizer_state_safetensors: &[u8],
) -> Result<CommittedResumeReceipt, TrainingPilotError> {
    ensure_disjoint_artifact_dirs(peft_dir, resume_dir)?;
    let parent = validated_output_parent(resume_dir, "resume_dir")?;
    match fs::symlink_metadata(resume_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TrainingPilotError::SymlinkNotAllowed(
                resume_dir.display().to_string(),
            ));
        }
        Ok(_) => {
            return Err(TrainingPilotError::CorruptResumeState {
                path: resume_dir.display().to_string(),
                reason: "refusing to overwrite existing resume directory".into(),
            });
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: resume_dir.display().to_string(),
                reason: e.to_string(),
            });
        }
    }
    require_non_empty("policy_state.policy_version", &policy_state.policy_version)?;
    require_non_empty("rng_state.stream_version", &rng_state.stream_version)?;
    if !consumed_spend_usd.is_finite() || consumed_spend_usd < 0.0 {
        return Err(TrainingPilotError::InvalidField {
            field: "consumed_spend_usd".into(),
            reason: format!("consumed_spend_usd ({consumed_spend_usd}) must be finite and >= 0.0"),
        });
    }

    let job_identity_digest = config.job_identity_digest()?;
    let state = ResumeState {
        schema_version: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
        status: CheckpointStatus::Committed,
        job_identity_digest: job_identity_digest.clone(),
        base: config.base.canonical()?,
        template: config.template.clone(),
        dataset_digest: require_digest_ref(
            "train_dataset_manifest_digest",
            &config.train_dataset_manifest_digest,
        )?,
        step,
        optimizer_step,
        policy_version: policy_state.policy_version.clone(),
        adapter_digest: peft_receipt.adapter_digest.clone(),
        peft_weights_sha256: peft_receipt.weights_sha256.clone(),
        peft_config_sha256: peft_receipt.config_sha256.clone(),
        consumed_gpu_seconds,
        consumed_spend_usd,
        rng_state: rng_state.clone(),
        metrics: metrics.clone(),
    };

    let state_bytes = jcs::canonicalize(
        &serde_json::to_value(&state)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
    )
    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?
    .into_bytes();

    let policy_bytes = jcs::canonicalize(
        &serde_json::to_value(policy_state)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
    )
    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?
    .into_bytes();

    let mut files = BTreeMap::new();
    files.insert(
        RESUME_STATE_FILENAME.to_owned(),
        ManifestFileEntry {
            size_bytes: state_bytes.len() as u64,
            sha256: sha256_hex(&state_bytes),
        },
    );
    files.insert(
        RESUME_OPTIMIZER_FILENAME.to_owned(),
        ManifestFileEntry {
            size_bytes: optimizer_state_safetensors.len() as u64,
            sha256: sha256_hex(optimizer_state_safetensors),
        },
    );
    files.insert(
        RESUME_POLICY_FILENAME.to_owned(),
        ManifestFileEntry {
            size_bytes: policy_bytes.len() as u64,
            sha256: sha256_hex(&policy_bytes),
        },
    );
    let checkpoint_digest = compute_checkpoint_digest(NATIVE_RESUME_STATE_SCHEMA_VERSION, &files)?;
    let manifest = ResumeManifest {
        schema_version: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
        checkpoint_digest: checkpoint_digest.clone(),
        files,
    };
    let manifest_bytes = jcs::canonicalize(
        &serde_json::to_value(&manifest)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
    )
    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?
    .into_bytes();

    fs::create_dir_all(parent).map_err(|e| TrainingPilotError::Io {
        path: parent.display().to_string(),
        reason: e.to_string(),
    })?;
    let staging = unique_staging_dir(parent, ".resume-staging");
    fs::create_dir(&staging).map_err(|e| TrainingPilotError::Io {
        path: staging.display().to_string(),
        reason: e.to_string(),
    })?;

    let res = (|| -> Result<(), TrainingPilotError> {
        write_and_sync_file(&staging.join(RESUME_STATE_FILENAME), &state_bytes)?;
        write_and_sync_file(
            &staging.join(RESUME_OPTIMIZER_FILENAME),
            optimizer_state_safetensors,
        )?;
        write_and_sync_file(&staging.join(RESUME_POLICY_FILENAME), &policy_bytes)?;
        // Validate optimizer safetensors header before committing `complete.json`.
        let _ = inspect_safetensors_header(&staging.join(RESUME_OPTIMIZER_FILENAME))?;
        write_and_sync_file(&staging.join(RESUME_COMPLETE_FILENAME), &manifest_bytes)?;
        sync_dir(&staging)?;
        fs::rename(&staging, resume_dir).map_err(|e| TrainingPilotError::Io {
            path: resume_dir.display().to_string(),
            reason: e.to_string(),
        })?;
        sync_dir(parent)?;
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }

    Ok(CommittedResumeReceipt {
        resume_dir: resume_dir.display().to_string(),
        checkpoint_digest,
        job_identity_digest,
        adapter_digest: peft_receipt.adapter_digest.clone(),
        step,
        optimizer_step,
    })
}

/// Fail-closed validation of a committed resume bundle (`sceneworks.llm_lora_resume.v1`) bound to
/// `config`, its paired `peft_dir`, and optional pinned `expected_checkpoint_digest` /
/// `expected_policy_version`.
pub fn read_and_validate_committed_resume(
    resume_dir: &Path,
    peft_dir: &Path,
    config: &PilotRunConfig,
    expected_checkpoint_digest: Option<&str>,
    expected_policy_version: Option<&str>,
) -> Result<ValidatedResumeBundle, TrainingPilotError> {
    ensure_disjoint_artifact_dirs(peft_dir, resume_dir)?;
    let path_str = resume_dir.display().to_string();
    let dir_meta = match fs::symlink_metadata(resume_dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(TrainingPilotError::IncompleteResumeState {
                path: path_str,
                reason: "resume directory does not exist".into(),
            });
        }
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: path_str,
                reason: e.to_string(),
            });
        }
    };
    if dir_meta.file_type().is_symlink() {
        return Err(TrainingPilotError::SymlinkNotAllowed(path_str));
    }
    if !dir_meta.file_type().is_dir() {
        return Err(TrainingPilotError::IncompleteResumeState {
            path: path_str,
            reason: "resume path is not a directory".into(),
        });
    }

    let allowed_files: BTreeSet<&str> = [
        RESUME_STATE_FILENAME,
        RESUME_OPTIMIZER_FILENAME,
        RESUME_POLICY_FILENAME,
        RESUME_COMPLETE_FILENAME,
    ]
    .into_iter()
    .collect();
    let mut present_files = BTreeSet::new();
    for entry in fs::read_dir(resume_dir).map_err(|e| TrainingPilotError::Io {
        path: path_str.clone(),
        reason: e.to_string(),
    })? {
        let entry = entry.map_err(|e| TrainingPilotError::Io {
            path: path_str.clone(),
            reason: e.to_string(),
        })?;
        let p = entry.path();
        let entry_meta = fs::symlink_metadata(&p).map_err(|e| TrainingPilotError::Io {
            path: p.display().to_string(),
            reason: e.to_string(),
        })?;
        if entry_meta.file_type().is_symlink() {
            return Err(TrainingPilotError::SymlinkNotAllowed(
                p.display().to_string(),
            ));
        }
        if !entry_meta.file_type().is_file() {
            return Err(TrainingPilotError::CorruptResumeState {
                path: path_str.clone(),
                reason: format!("resume entry `{}` must be a regular file", p.display()),
            });
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !allowed_files.contains(name.as_str()) {
            return Err(TrainingPilotError::CorruptResumeState {
                path: path_str.clone(),
                reason: format!("unexpected file `{name}` inside resume directory"),
            });
        }
        present_files.insert(name);
    }

    if !present_files.contains(RESUME_COMPLETE_FILENAME) {
        return Err(TrainingPilotError::IncompleteResumeState {
            path: path_str,
            reason: format!("missing atomic commit marker `{RESUME_COMPLETE_FILENAME}`"),
        });
    }
    for req in [
        RESUME_STATE_FILENAME,
        RESUME_OPTIMIZER_FILENAME,
        RESUME_POLICY_FILENAME,
    ] {
        if !present_files.contains(req) {
            return Err(TrainingPilotError::IncompleteResumeState {
                path: path_str,
                reason: format!("missing required resume file `{req}`"),
            });
        }
    }

    let manifest_bytes = fs::read(resume_dir.join(RESUME_COMPLETE_FILENAME)).map_err(|e| {
        TrainingPilotError::Io {
            path: resume_dir
                .join(RESUME_COMPLETE_FILENAME)
                .display()
                .to_string(),
            reason: e.to_string(),
        }
    })?;
    let manifest: ResumeManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        TrainingPilotError::CorruptResumeState {
            path: path_str.clone(),
            reason: format!("invalid complete.json: {e}"),
        }
    })?;
    if manifest.schema_version != NATIVE_RESUME_STATE_SCHEMA_VERSION {
        return Err(TrainingPilotError::UnsupportedSchemaVersion {
            expected: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
            found: manifest.schema_version,
        });
    }
    if manifest.files.len() != 3 {
        return Err(TrainingPilotError::CorruptResumeState {
            path: path_str.clone(),
            reason: format!(
                "complete.json must cover exactly 3 data files, found {}",
                manifest.files.len()
            ),
        });
    }
    for req in [
        RESUME_STATE_FILENAME,
        RESUME_OPTIMIZER_FILENAME,
        RESUME_POLICY_FILENAME,
    ] {
        let Some(entry) = manifest.files.get(req) else {
            return Err(TrainingPilotError::CorruptResumeState {
                path: path_str.clone(),
                reason: format!("complete.json missing entry for `{req}`"),
            });
        };
        let file_path = resume_dir.join(req);
        let actual_size = fs::metadata(&file_path)
            .map_err(|e| TrainingPilotError::Io {
                path: file_path.display().to_string(),
                reason: e.to_string(),
            })?
            .len();
        if actual_size != entry.size_bytes {
            return Err(TrainingPilotError::CorruptResumeState {
                path: file_path.display().to_string(),
                reason: format!(
                    "file size mismatch: manifest {}, actual {actual_size}",
                    entry.size_bytes
                ),
            });
        }
        let actual_sha = sha256_file_hex(&file_path)?;
        if actual_sha != entry.sha256 {
            return Err(TrainingPilotError::CorruptResumeState {
                path: file_path.display().to_string(),
                reason: format!(
                    "SHA-256 mismatch: manifest `{}`, actual `{actual_sha}`",
                    entry.sha256
                ),
            });
        }
    }

    let recomputed_digest = compute_checkpoint_digest(&manifest.schema_version, &manifest.files)?;
    if manifest.checkpoint_digest != recomputed_digest {
        return Err(TrainingPilotError::CorruptResumeState {
            path: path_str.clone(),
            reason: format!(
                "checkpoint_digest mismatch: manifest `{}`, computed `{recomputed_digest}`",
                manifest.checkpoint_digest
            ),
        });
    }
    if let Some(expected_cd) = expected_checkpoint_digest
        && manifest.checkpoint_digest != expected_cd
    {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "checkpoint_digest".into(),
            expected: expected_cd.to_owned(),
            found: manifest.checkpoint_digest,
        });
    }

    let state: ResumeState = serde_json::from_slice(
        &fs::read(resume_dir.join(RESUME_STATE_FILENAME)).map_err(|e| TrainingPilotError::Io {
            path: resume_dir.join(RESUME_STATE_FILENAME).display().to_string(),
            reason: e.to_string(),
        })?,
    )
    .map_err(|e| TrainingPilotError::CorruptResumeState {
        path: path_str.clone(),
        reason: format!("invalid resume_state.json: {e}"),
    })?;
    if state.schema_version != NATIVE_RESUME_STATE_SCHEMA_VERSION {
        return Err(TrainingPilotError::UnsupportedSchemaVersion {
            expected: NATIVE_RESUME_STATE_SCHEMA_VERSION.to_owned(),
            found: state.schema_version,
        });
    }
    if state.status != CheckpointStatus::Committed {
        return Err(TrainingPilotError::NonCommittedResumeStatus {
            path: path_str,
            status: state.status,
        });
    }
    if !state.consumed_spend_usd.is_finite() || state.consumed_spend_usd < 0.0 {
        return Err(TrainingPilotError::CorruptResumeState {
            path: path_str,
            reason: format!(
                "invalid consumed_spend_usd ({}) in resume_state.json",
                state.consumed_spend_usd
            ),
        });
    }

    let policy_state: PolicyResumeState = serde_json::from_slice(
        &fs::read(resume_dir.join(RESUME_POLICY_FILENAME)).map_err(|e| TrainingPilotError::Io {
            path: resume_dir
                .join(RESUME_POLICY_FILENAME)
                .display()
                .to_string(),
            reason: e.to_string(),
        })?,
    )
    .map_err(|e| TrainingPilotError::CorruptResumeState {
        path: path_str.clone(),
        reason: format!("invalid policy_state.json: {e}"),
    })?;
    if policy_state.policy_version != state.policy_version {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "policy_version".into(),
            expected: state.policy_version,
            found: policy_state.policy_version,
        });
    }
    if let Some(exp_pv) = expected_policy_version
        && state.policy_version != exp_pv
    {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "policy_version".into(),
            expected: exp_pv.to_owned(),
            found: state.policy_version,
        });
    }

    let expected_job_digest = config.job_identity_digest()?;
    if state.job_identity_digest != expected_job_digest {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "job_identity_digest".into(),
            expected: expected_job_digest,
            found: state.job_identity_digest,
        });
    }
    let expected_base = config.base.canonical()?;
    if state.base != expected_base {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "base".into(),
            expected: format!(
                "{}:{}@{}",
                expected_base.family.as_str(),
                expected_base.repo_id,
                expected_base.revision
            ),
            found: format!(
                "{}:{}@{}",
                state.base.family.as_str(),
                state.base.repo_id,
                state.base.revision
            ),
        });
    }
    if state.template != config.template {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "template".into(),
            expected: config.template.tokenizer_sha256.clone(),
            found: state.template.tokenizer_sha256.clone(),
        });
    }
    let expected_ds = require_digest_ref(
        "train_dataset_manifest_digest",
        &config.train_dataset_manifest_digest,
    )?;
    if state.dataset_digest != expected_ds {
        return Err(TrainingPilotError::ResumeIdentityConflict {
            field: "dataset_digest".into(),
            expected: expected_ds,
            found: state.dataset_digest,
        });
    }

    let optimizer_header = inspect_safetensors_header(&resume_dir.join(RESUME_OPTIMIZER_FILENAME))
        .map_err(|e| TrainingPilotError::CorruptResumeState {
            path: resume_dir
                .join(RESUME_OPTIMIZER_FILENAME)
                .display()
                .to_string(),
            reason: e.to_string(),
        })?;

    // Cross-verify paired PEFT checkpoint directory matches resume_state digests.
    let expected_peft = PeftCheckpointReceipt {
        peft_dir: peft_dir.display().to_string(),
        config_sha256: state.peft_config_sha256.clone(),
        weights_sha256: state.peft_weights_sha256.clone(),
        adapter_digest: state.adapter_digest.clone(),
        tensor_count: 0,
    };
    let _ = verify_peft_checkpoint_dir(peft_dir, &config.base, &config.lora, Some(&expected_peft))?;

    Ok(ValidatedResumeBundle {
        resume_dir: resume_dir.to_path_buf(),
        manifest,
        state,
        policy_state,
        optimizer_header,
    })
}

// ---------------------------------------------------------------------------
// Step ledger, dev-split candidate evaluation, provenance manifest, and receipts (AC2 & AC3)
// ---------------------------------------------------------------------------

/// One executed GRPO optimization step recorded in the provenance ledger.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotStepRecord {
    pub step: u32,
    pub optimizer_step: u32,
    pub group_id: String,
    pub episode_ids: Vec<String>,
    pub behavior_policy_version: String,
    pub post_step_policy_version: String,
    pub mean_reward: f64,
    pub std_reward: f64,
    pub policy_loss: f64,
    pub kl_penalty: f64,
    pub total_loss: f64,
    pub grad_norm: f64,
    pub trainable_tokens: u64,
    pub mutated_tensor_keys: Vec<String>,
    pub frozen_base_digest_before: String,
    pub frozen_base_digest_after: String,
    pub step_gpu_seconds: u64,
    pub step_spend_usd: f64,
    pub peft_receipt: PeftCheckpointReceipt,
    pub resume_receipt: CommittedResumeReceipt,
}

/// Evaluation of one candidate checkpoint on the `development` split (never `sealed_final`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevCandidateEvaluation {
    pub step: u32,
    pub split: DatasetSplit,
    pub dev_dataset_manifest_digest: String,
    pub dev_bundle_fixture_digest: String,
    pub adapter_digest: String,
    pub mean_dev_score: f64,
    pub pass_rate: f64,
    pub evaluated_episodes: u64,
    pub evaluation_digest: String,
}

/// Terminal outcome of a bounded training pilot run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PilotRunStatus {
    CompletedWithCheckpoint,
    StoppedNoEligibleGroups,
    StoppedCapExhausted { cap: String, reason: String },
}

/// Provenance section: model & frozen/adapted tensor guarantees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelProvenance {
    pub base: TrainingBaseSpec,
    pub frozen_base_digest_before: String,
    pub frozen_base_digest_after: String,
    pub frozen_base_unchanged: bool,
    pub adapter_mutated: bool,
    pub adapter_target_modules: Vec<String>,
    pub frozen_module_families: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_peft_receipt: Option<PeftCheckpointReceipt>,
}

/// Provenance section: task, suite, grader, harness, and tool-schema identities.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskProvenance {
    pub task_ids: Vec<String>,
    pub case_identities: Vec<String>,
    pub lineage_ids: Vec<String>,
    pub suite_ids: Vec<String>,
    pub suite_revisions: Vec<String>,
    pub grader_digests: Vec<String>,
    pub fixture_digests: Vec<String>,
    pub harness_revisions: Vec<String>,
    pub tool_schema_digests: Vec<String>,
}

/// Provenance section: train and development splits strictly separated from `sealed_final`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataProvenance {
    pub train_dataset_manifest_digest: String,
    pub dev_dataset_manifest_digest: String,
    pub train_rollout_fixture_digests: Vec<String>,
    pub dev_rollout_fixture_digests: Vec<String>,
    pub splits_used: Vec<DatasetSplit>,
    pub sealed_final_excluded: bool,
}

/// Provenance section: toolchain, optimizer, sampler, grouping, caps, steps, dev selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrainingProvenance {
    pub job_identity_digest: String,
    pub toolchain: PilotToolchainSpec,
    pub optimizer: OptimizerSpec,
    pub sampler: SamplerConventionSpec,
    pub grouping: GroupingConventionSpec,
    pub grpo: GrpoSpec,
    pub seed: u64,
    pub caps: PilotResourceCaps,
    pub consumed_gpu_seconds: u64,
    pub consumed_spend_usd: f64,
    pub steps_completed: u32,
    pub step_ledger: Vec<PilotStepRecord>,
    pub dev_evaluations: Vec<DevCandidateEvaluation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_candidate_step: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resumed_from_checkpoint_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_resume_receipt: Option<CommittedResumeReceipt>,
}

/// Provenance section: data rights, permissions, destinations, and redaction verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RightsProvenance {
    pub permission_digests: Vec<String>,
    pub training_authorized: bool,
    pub derived_data_authorized: bool,
    pub destinations: Vec<RolloutDestination>,
    pub external_use_approved: bool,
    pub denied_or_quarantined: bool,
    pub redaction_verified: bool,
}

/// Complete checkpoint provenance manifest (`devworks.training_pilot_provenance.v1`) covering
/// model, tokenizer, task, data, training, and rights/permissions provenance (AC2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotProvenanceManifest {
    pub schema_version: String,
    pub provenance_digest: String,
    pub pilot_id: String,
    pub status: PilotRunStatus,
    pub model: ModelProvenance,
    pub tokenizer: TemplateIdentity,
    pub task: TaskProvenance,
    pub data: DataProvenance,
    pub training: TrainingProvenance,
    pub rights: RightsProvenance,
}

impl PilotProvenanceManifest {
    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, TrainingPilotError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("provenance_digest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), TrainingPilotError> {
        let expected = self.compute_digest()?;
        if self.provenance_digest != expected {
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "provenance manifest digest mismatch: expected `{expected}`, found `{}`",
                self.provenance_digest
            )));
        }
        Ok(())
    }
}

/// Durable pilot run receipt (`devworks.training_pilot_receipt.v1`) persisted in `eval_evidence`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotRunReceipt {
    pub schema_version: String,
    pub receipt_digest: String,
    pub pilot_id: String,
    pub job_identity_digest: String,
    pub status: PilotRunStatus,
    pub base_family: BaseModelFamily,
    pub base_model_repo: String,
    pub base_model_revision: String,
    pub probe_digest: String,
    pub provenance_digest: String,
    pub baseline_counts: BaselineGroupCounts,
    pub rejection_breakdown: BTreeMap<String, u64>,
    pub missing_acceptance_evidence: Vec<String>,
    pub steps_completed: u32,
    pub consumed_gpu_seconds: u64,
    pub consumed_spend_usd: f64,
    pub adapter_mutated: bool,
    pub frozen_base_unchanged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected_peft_receipt: Option<PeftCheckpointReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_resume_receipt: Option<CommittedResumeReceipt>,
}

impl PilotRunReceipt {
    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    pub fn compute_digest(&self) -> Result<String, TrainingPilotError> {
        let mut val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        if let Value::Object(map) = &mut val {
            map.remove("receipt_digest");
        }
        let hex = canonical_digest(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        Ok(format!("sha256:{hex}"))
    }

    pub fn verify_digest(&self) -> Result<(), TrainingPilotError> {
        let expected = self.compute_digest()?;
        if self.receipt_digest != expected {
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "pilot receipt digest mismatch: expected `{expected}`, found `{}`",
                self.receipt_digest
            )));
        }
        Ok(())
    }
}

/// Sanitized content-addressed refusal audit persisted when a pilot config, split, cap,
/// permission, or resume state is refused.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotRefusalAudit {
    pub schema_version: String,
    pub run_id: Id,
    pub pilot_id: String,
    pub source_projects: Vec<ProjectId>,
    pub reason_code: String,
    pub reason_summary: String,
    pub audit_digest: Digest,
}

impl PilotRefusalAudit {
    pub fn build(
        run_id: Id,
        pilot_id: impl Into<String>,
        mut source_projects: Vec<ProjectId>,
        reason_code: impl Into<String>,
        reason_summary: impl Into<String>,
        redactor: &Redactor,
    ) -> Result<Self, TrainingPilotError> {
        source_projects.sort_by(|a, b| a.0.as_str().cmp(b.0.as_str()));
        source_projects.dedup();
        let pilot_id = redactor.redact_text(&pilot_id.into());
        let reason_code = redactor.redact_text(&reason_code.into());
        let reason_summary = redactor.redact_text(&reason_summary.into());
        let payload = json!({
            "schema_version": TRAINING_PILOT_REFUSAL_SCHEMA_VERSION,
            "run_id": run_id,
            "pilot_id": pilot_id,
            "source_projects": source_projects,
            "reason_code": reason_code,
            "reason_summary": reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        let audit_digest = Digest::try_from(hex)
            .map_err(|e| TrainingPilotError::IntegrityViolation(e.to_owned()))?;
        Ok(Self {
            schema_version: TRAINING_PILOT_REFUSAL_SCHEMA_VERSION.to_owned(),
            run_id,
            pilot_id,
            source_projects,
            reason_code,
            reason_summary,
            audit_digest,
        })
    }

    pub fn canonical_json(&self) -> Result<String, TrainingPilotError> {
        let val = serde_json::to_value(self)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        jcs::canonicalize(&val)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))
    }

    pub fn verify_digest(&self) -> Result<(), TrainingPilotError> {
        let payload = json!({
            "schema_version": self.schema_version,
            "run_id": self.run_id,
            "pilot_id": self.pilot_id,
            "source_projects": self.source_projects,
            "reason_code": self.reason_code,
            "reason_summary": self.reason_summary,
        });
        let hex = canonical_digest(&payload)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        if self.audit_digest.as_str() != hex {
            return Err(TrainingPilotError::IntegrityViolation(
                "pilot refusal audit digest mismatch".into(),
            ));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Durable `eval_evidence` persistence (no SQLite schema migration)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPilotProbeRecord {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub probe: BaselineProbeReport,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPilotReceiptRecord {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub receipt: PilotRunReceipt,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPilotProvenanceRecord {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub provenance: PilotProvenanceManifest,
}

pub fn persist_pilot_probe(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    source_projects: &[ProjectId],
    probe: &BaselineProbeReport,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if source_projects.is_empty() || probe.split.is_sealed() {
        return Err(StorageError::ScopeDenied);
    }
    probe
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let record = StoredPilotProbeRecord {
        run_id: run_id.clone(),
        source_projects: normalize_projects(source_projects),
        probe: probe.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        TRAINING_PILOT_PROBE_EVIDENCE_KEY,
        &record,
        redactor,
    )
}

pub fn persist_pilot_receipt(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    source_projects: &[ProjectId],
    receipt: &PilotRunReceipt,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if source_projects.is_empty() {
        return Err(StorageError::ScopeDenied);
    }
    receipt
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let record = StoredPilotReceiptRecord {
        run_id: run_id.clone(),
        source_projects: normalize_projects(source_projects),
        receipt: receipt.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        TRAINING_PILOT_RECEIPT_EVIDENCE_KEY,
        &record,
        redactor,
    )
}

pub fn persist_pilot_provenance(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    run_id: &Id,
    source_projects: &[ProjectId],
    provenance: &PilotProvenanceManifest,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    if source_projects.is_empty()
        || !provenance.data.sealed_final_excluded
        || provenance.data.splits_used.iter().any(|s| s.is_sealed())
    {
        return Err(StorageError::ScopeDenied);
    }
    provenance
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let record = StoredPilotProvenanceRecord {
        run_id: run_id.clone(),
        source_projects: normalize_projects(source_projects),
        provenance: provenance.clone(),
    };
    persist_redacted_evidence(
        tx,
        owner_project,
        run_id,
        TRAINING_PILOT_PROVENANCE_EVIDENCE_KEY,
        &record,
        redactor,
    )
}

pub fn persist_pilot_refusal(
    tx: &mut dyn WriteTransaction,
    owner_project: &ProjectId,
    audit: &PilotRefusalAudit,
    redactor: &Redactor,
) -> Result<(), StorageError> {
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    let key = pilot_refusal_evidence_key(&audit.audit_digest);
    persist_redacted_evidence(tx, owner_project, &audit.run_id, &key, audit, redactor)
}

pub fn load_pilot_probe(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
) -> Result<Option<StoredPilotProbeRecord>, StorageError> {
    let Some(val) = read.eval_evidence(owner_project, run_id, TRAINING_PILOT_PROBE_EVIDENCE_KEY)?
    else {
        return Ok(None);
    };
    let record: StoredPilotProbeRecord = serde_json::from_value(val)
        .map_err(|_| StorageError::InvalidRecord("corrupt pilot probe record".into()))?;
    if &record.run_id != run_id || record.probe.split.is_sealed() {
        return Err(StorageError::ScopeDenied);
    }
    record
        .probe
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

pub fn load_pilot_receipt(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
) -> Result<Option<StoredPilotReceiptRecord>, StorageError> {
    let Some(val) =
        read.eval_evidence(owner_project, run_id, TRAINING_PILOT_RECEIPT_EVIDENCE_KEY)?
    else {
        return Ok(None);
    };
    let record: StoredPilotReceiptRecord = serde_json::from_value(val)
        .map_err(|_| StorageError::InvalidRecord("corrupt pilot receipt record".into()))?;
    if &record.run_id != run_id {
        return Err(StorageError::ScopeDenied);
    }
    record
        .receipt
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

pub fn load_pilot_provenance(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
) -> Result<Option<StoredPilotProvenanceRecord>, StorageError> {
    let Some(val) = read.eval_evidence(
        owner_project,
        run_id,
        TRAINING_PILOT_PROVENANCE_EVIDENCE_KEY,
    )?
    else {
        return Ok(None);
    };
    let record: StoredPilotProvenanceRecord = serde_json::from_value(val)
        .map_err(|_| StorageError::InvalidRecord("corrupt pilot provenance record".into()))?;
    if &record.run_id != run_id
        || !record.provenance.data.sealed_final_excluded
        || record
            .provenance
            .data
            .splits_used
            .iter()
            .any(|s| s.is_sealed())
    {
        return Err(StorageError::ScopeDenied);
    }
    record
        .provenance
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(record))
}

pub fn load_pilot_refusal(
    read: &dyn EvalRead,
    owner_project: &ProjectId,
    run_id: &Id,
    audit_digest: &Digest,
) -> Result<Option<PilotRefusalAudit>, StorageError> {
    let key = pilot_refusal_evidence_key(audit_digest);
    let Some(val) = read.eval_evidence(owner_project, run_id, &key)? else {
        return Ok(None);
    };
    let audit: PilotRefusalAudit = serde_json::from_value(val)
        .map_err(|_| StorageError::InvalidRecord("corrupt pilot refusal audit".into()))?;
    if &audit.run_id != run_id || &audit.audit_digest != audit_digest {
        return Err(StorageError::ScopeDenied);
    }
    audit
        .verify_digest()
        .map_err(|e| StorageError::InvalidRecord(e.to_string()))?;
    Ok(Some(audit))
}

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
    let body = serde_json::to_value(record)
        .map_err(|_| StorageError::InvalidRecord("cannot serialize pilot evidence".into()))?;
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

// ---------------------------------------------------------------------------
// Internal validation & filesystem helpers
// ---------------------------------------------------------------------------

pub fn assert_redaction_clean(
    canonical_json: &str,
    redactor: &Redactor,
) -> Result<(), TrainingPilotError> {
    if redactor.redact_text(canonical_json) != canonical_json {
        return Err(TrainingPilotError::SecretDetected);
    }
    if let Ok(val) = serde_json::from_str::<Value>(canonical_json)
        && (redactor.redact_json(&val) != val || json_keys_have_secret(&val, redactor))
    {
        return Err(TrainingPilotError::SecretDetected);
    }
    Ok(())
}

fn json_keys_have_secret(value: &Value, redactor: &Redactor) -> bool {
    match value {
        Value::Object(map) => map
            .iter()
            .any(|(k, v)| redactor.redact_text(k) != *k || json_keys_have_secret(v, redactor)),
        Value::Array(items) => items.iter().any(|v| json_keys_have_secret(v, redactor)),
        _ => false,
    }
}

fn require_non_empty<'a>(field: &str, value: &'a str) -> Result<&'a str, TrainingPilotError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(TrainingPilotError::MissingRequiredField(field.to_owned()));
    }
    Ok(trimmed)
}

fn require_sha256_hex(field: &str, value: &str) -> Result<String, TrainingPilotError> {
    let trimmed = value.trim();
    if !is_valid_sha256_hex(trimmed) {
        return Err(TrainingPilotError::InvalidDigest {
            field: field.to_owned(),
            value: value.to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn require_digest_ref(field: &str, value: &str) -> Result<String, TrainingPilotError> {
    let trimmed = value.trim();
    if !is_valid_digest_ref(trimmed) {
        return Err(TrainingPilotError::InvalidDigest {
            field: field.to_owned(),
            value: value.to_owned(),
        });
    }
    Ok(trimmed.to_owned())
}

fn validate_template_identity(
    family: BaseModelFamily,
    template: &TemplateIdentity,
) -> Result<(), TrainingPilotError> {
    if family == BaseModelFamily::NemoChonkNano
        && *template != super::rollout_capture::nano::template()
    {
        return Err(TrainingPilotError::InvalidBaseSpec(
            "Nano renderer identity changed".into(),
        ));
    }
    require_sha256_hex("template.tokenizer_sha256", &template.tokenizer_sha256)?;
    require_sha256_hex(
        "template.chat_template_sha256",
        &template.chat_template_sha256,
    )?;
    require_non_empty("template.renderer_id", &template.renderer_id)?;
    require_non_empty("template.renderer_revision", &template.renderer_revision)?;
    Ok(())
}

fn validate_expected_policy_against_config(
    config: &PilotRunConfig,
    policy: &PolicyIdentity,
) -> Result<(), TrainingPilotError> {
    require_non_empty("expected_policy.policy_version", &policy.policy_version)?;
    if policy.base_family != config.base.family {
        return Err(TrainingPilotError::InvalidBaseSpec(format!(
            "expected policy base_family `{}` != config base family `{}`",
            policy.base_family.as_str(),
            config.base.family.as_str()
        )));
    }
    if !policy
        .base_model_repo
        .eq_ignore_ascii_case(&config.base.repo_id)
        || policy.base_model_revision != config.base.revision
        || policy.base_config_sha256 != config.base.config_sha256
    {
        return Err(TrainingPilotError::InvalidBaseSpec(
            "expected policy base identity does not match pilot config base spec".into(),
        ));
    }
    if policy.template != config.template {
        return Err(TrainingPilotError::InvalidBaseSpec(
            "expected policy template identity does not match pilot config template".into(),
        ));
    }
    Ok(())
}

pub fn validate_bundle_permissions(
    permissions: &DataPermissionBinding,
) -> Result<(), TrainingPilotError> {
    if permissions.denied_or_quarantined {
        return Err(TrainingPilotError::UnauthorizedPermissions(
            "data is marked denied_or_quarantined".into(),
        ));
    }
    if !permissions.training_authorized {
        return Err(TrainingPilotError::UnauthorizedPermissions(
            "training_authorized is false".into(),
        ));
    }
    if !permissions.derived_data_authorized {
        return Err(TrainingPilotError::UnauthorizedPermissions(
            "derived_data_authorized is false".into(),
        ));
    }
    if matches!(
        permissions.destination,
        RolloutDestination::ExternalTraining | RolloutDestination::PublicDistribution
    ) && !permissions.external_use_approved
    {
        return Err(TrainingPilotError::UnauthorizedPermissions(format!(
            "destination `{}` requires external_use_approved=true",
            permissions.destination.as_str()
        )));
    }
    require_digest_ref(
        "permissions.permission_digest",
        &permissions.permission_digest,
    )?;
    Ok(())
}

fn validate_episode_task_and_grader(ep: &RolloutEpisode) -> Result<(), String> {
    if ep.task.task_id.trim().is_empty()
        || ep.task.case_identity.trim().is_empty()
        || ep.task.lineage_id.trim().is_empty()
        || ep.task.suite_id.trim().is_empty()
        || ep.task.suite_revision.trim().is_empty()
        || ep.task.harness_revision.trim().is_empty()
    {
        return Err(format!(
            "episode `{}` missing required task identity fields",
            ep.episode_id
        ));
    }
    for d in [
        &ep.task.grader_digest,
        &ep.task.fixture_digest,
        &ep.task.repo_state_digest,
        &ep.task.role_digest,
        &ep.task.tool_schema_digest,
        &ep.reward.grader_digest,
        &ep.reward.evidence_digest,
    ] {
        if !is_valid_digest_ref(d) {
            return Err(format!(
                "episode `{}` contains invalid digest `{d}`",
                ep.episode_id
            ));
        }
    }
    if ep.reward.grader_digest != ep.task.grader_digest {
        return Err(format!(
            "episode `{}` reward grader_digest != task grader_digest",
            ep.episode_id
        ));
    }
    Ok(())
}

fn validate_turn_for_pilot(
    turn: &RolloutTurn,
    expected_policy_version: &str,
    max_seq_len: usize,
) -> Result<u64, String> {
    if turn.attempt_id.trim().is_empty() {
        return Err("empty turn attempt_id".into());
    }
    if turn.policy_version != expected_policy_version {
        return Err(format!(
            "turn policy_version `{}` != `{expected_policy_version}`",
            turn.policy_version
        ));
    }
    if turn.prompt_token_ids.is_empty() || turn.sampled_token_ids.is_empty() {
        return Err("prompt_token_ids and sampled_token_ids must be non-empty".into());
    }
    let total_len = turn
        .prompt_token_ids
        .len()
        .saturating_add(turn.sampled_token_ids.len());
    if total_len > max_seq_len {
        return Err(format!(
            "turn sequence length {total_len} exceeds max_seq_len {max_seq_len}"
        ));
    }
    if turn.processed_logprobs.len() != turn.sampled_token_ids.len() {
        return Err("processed_logprobs length mismatch".into());
    }
    for &lp in &turn.processed_logprobs {
        if !lp.is_finite() || lp > 0.0 {
            return Err(format!("invalid processed logprob {lp}"));
        }
    }
    if turn.action_mask.len() != total_len {
        return Err("action_mask length mismatch".into());
    }
    if turn.action_mask[..turn.prompt_token_ids.len()]
        .iter()
        .any(|&b| b != 0)
    {
        return Err("prompt/tool-output token marked trainable in action_mask".into());
    }
    let mut trainable = 0u64;
    for &b in &turn.action_mask[turn.prompt_token_ids.len()..] {
        match b {
            0 => {}
            1 => trainable += 1,
            other => return Err(format!("invalid action_mask value {other}")),
        }
    }
    if trainable == 0 {
        return Err("turn has zero trainable tokens".into());
    }
    turn.sampling_support
        .validate()
        .map_err(|e| format!("invalid sampling_support: {e}"))?;
    if turn.finish_reason != RolloutFinishReason::Stop {
        return Err(format!(
            "non-trainable turn finish_reason `{}`",
            turn.finish_reason.as_str()
        ));
    }
    Ok(trainable)
}

fn validated_output_parent<'a>(
    path: &'a Path,
    field: &str,
) -> Result<&'a Path, TrainingPilotError> {
    reject_parent_dir_components(path, field)?;
    Ok(path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new(".")))
}

fn absolutize_path(path: &Path) -> Result<PathBuf, TrainingPilotError> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        let cwd = fs::canonicalize(Path::new(".")).map_err(|e| TrainingPilotError::Io {
            path: ".".into(),
            reason: e.to_string(),
        })?;
        Ok(cwd.join(path))
    }
}

fn resolve_path_for_disjointness(abs_path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(abs_path) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cursor = abs_path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon_parent) = fs::canonicalize(parent) {
            let mut resolved = canon_parent;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return resolved;
        }
        cursor = parent;
    }
    abs_path.to_path_buf()
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn unique_staging_dir(parent: &Path, prefix: &str) -> PathBuf {
    let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
    parent.join(format!("{prefix}-{}-{nonce}", std::process::id()))
}

fn write_and_sync_file(path: &Path, bytes: &[u8]) -> Result<(), TrainingPilotError> {
    let mut f = File::create(path).map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    f.write_all(bytes).map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    f.sync_all().map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), TrainingPilotError> {
    #[cfg(unix)]
    {
        if let Ok(dir) = File::open(path) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn sha256_file_hex(path: &Path) -> Result<String, TrainingPilotError> {
    let mut file = File::open(path).map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(sha256_finalize_hex(hasher))
}

fn sha256_finalize_hex(hasher: Sha256) -> String {
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(seed: &str) -> String {
        sha256_hex(seed.as_bytes())
    }

    fn dref(seed: &str) -> String {
        format!("sha256:{}", hex(seed))
    }

    fn qwen4_template() -> TemplateIdentity {
        TemplateIdentity {
            tokenizer_sha256: hex("qwen4-tok"),
            chat_template_sha256: hex("qwen4-tpl"),
            renderer_id: "core-llm::qwen4::Qwen4ChatTemplate".into(),
            renderer_revision: "runtime-2026.12.1".into(),
        }
    }

    fn qwen38_template() -> TemplateIdentity {
        TemplateIdentity {
            tokenizer_sha256: hex("qwen38-tok"),
            chat_template_sha256: hex("qwen38-tpl"),
            renderer_id: "core-llm::template::JinjaChatTemplate".into(),
            renderer_revision: "runtime-2026.12.1".into(),
        }
    }

    fn sample_episode(
        group_id: &str,
        retry: u32,
        task_id: &str,
        policy: &PolicyIdentity,
        score: f64,
        outcome: EpisodeOutcomeKind,
        reproducible: bool,
    ) -> RolloutEpisode {
        let grader = dref(&format!("grader-{task_id}"));
        RolloutEpisode {
            episode_id: format!("ep-{group_id}-r{retry}"),
            attempt_id: format!("att-ep-{group_id}-r{retry}"),
            group_id: group_id.into(),
            retry_index: retry,
            task: TaskIdentity {
                task_id: task_id.into(),
                case_identity: format!("case-{task_id}"),
                lineage_id: format!("lineage-{task_id}"),
                suite_id: "suite-coding-v1".into(),
                suite_revision: "1".into(),
                grader_digest: grader.clone(),
                fixture_digest: dref(&format!("fix-{task_id}")),
                repo_state_digest: dref(&format!("repo-{task_id}")),
                harness_revision: "devworks-harness-2026.12".into(),
                role_digest: dref("role-v1"),
                tool_schema_digest: dref("tools-v1"),
            },
            policy: policy.clone(),
            turns: vec![RolloutTurn {
                turn_index: 0,
                context_epoch: 0,
                attempt_id: format!("att-{group_id}-r{retry}-t0"),
                policy_version: policy.policy_version.clone(),
                prompt_token_ids: vec![10, 11, 12, 13],
                sampled_token_ids: vec![20, 21],
                processed_logprobs: vec![-0.25, -0.5],
                sampling_support: SamplingSupport {
                    support_kind: SamplingSupportKind::TopKTopPFiltered,
                    temperature: 0.75,
                    top_p: 0.9375,
                    top_k: 40,
                    presence_penalty: 0.0,
                    presence_penalty_generated_only: true,
                    repetition_penalty: 1.0,
                    repetition_context: 64,
                    constraint_digest: None,
                },
                action_mask: vec![0, 0, 0, 0, 1, 1],
                tool_receipts: vec![],
                finish_reason: RolloutFinishReason::Stop,
            }],
            reward: RewardRecord {
                score,
                passed: score >= 1.0,
                grader_digest: grader,
                evidence_digest: dref(&format!("ev-{group_id}-r{retry}-{score}")),
                reproducible,
                outcome_kind: outcome,
            },
        }
    }

    fn build_bundle(
        split: DatasetSplit,
        episodes: Vec<RolloutEpisode>,
    ) -> RolloutInterchangeBundle {
        let mut bundle = RolloutInterchangeBundle {
            schema_version: ROLLOUT_INTERCHANGE_SCHEMA_VERSION.into(),
            producer_repo: "DevWorks".into(),
            producer_revision: "devworks-2026.12".into(),
            dataset_manifest_digest: dref("train-ds"),
            fixture_digest: String::new(),
            split,
            permissions: DataPermissionBinding {
                training_authorized: true,
                derived_data_authorized: true,
                destination: RolloutDestination::LocalNativeTraining,
                external_use_approved: false,
                permission_digest: dref("perm-local"),
                denied_or_quarantined: false,
            },
            episodes,
        };
        bundle.fixture_digest = bundle.compute_fixture_digest().unwrap();
        bundle
    }

    #[test]
    fn nano_digest_uses_the_native_lowercase_job_key_only_after_snapshot_validation() {
        let cfg = PilotRunConfig::for_base_model(
            "nano-pilot",
            "nano-job",
            "revision-1",
            TrainingBaseSpec::official_nemo_chonk_nano(),
            super::super::rollout_capture::nano::template(),
            dref("train"),
            dref("development"),
            "base",
        );
        let mut job = cfg.to_native_training_job_spec().unwrap();
        let digest = job.identity_digest().unwrap();
        assert_eq!(job.base, cfg.base);
        assert_eq!(job.base.repo_id, super::super::rollout_capture::nano::REPO);
        assert_eq!(job.base.canonical().unwrap(), job.base);
        assert_eq!(digest, cfg.job_identity_digest().unwrap());
        // SW-7713 acf8c362 uses normalize_model_id(base.repo_id) in its
        // CanonicalJob. A publisher-case preimage yields a different digest.
        assert_eq!(
            digest,
            "sha256:7a7236accbf107820ecc224bbe5a1b889ee1a73188e901a538e13777ded2c75b"
        );
        job.base.repo_id.make_ascii_lowercase();
        assert!(job.identity_digest().is_err());
        job.base = cfg.base;
        job.base.revision = "wrong-revision".into();
        assert!(job.identity_digest().is_err());

        let mut qwen = PilotRunConfig::default_qwen4(
            "pilot-q4",
            "job-q4",
            "rev-1",
            qwen4_template(),
            dref("train"),
            dref("dev"),
            "base",
        )
        .to_native_training_job_spec()
        .unwrap();
        let legacy = qwen.identity_digest().unwrap();
        qwen.base.repo_id.make_ascii_lowercase();
        assert_ne!(legacy, qwen.identity_digest().unwrap());
    }

    #[test]
    fn nano_binds_mixed_checkpoint_and_layer_qualified_peft_pairs() {
        let mut base = TrainingBaseSpec::official_nemo_chonk_nano();
        base.validate().unwrap();
        base.proof_base = true;
        assert!(base.validate().is_err());
        base.proof_base = false;
        base.build_dtype = "bf16".into();
        assert!(base.validate().is_err());
        let family = BaseModelFamily::NemoChonkNano;
        let mut spec = LoraTrainingSpec::default_for_family(family, 4, 8., 42);
        spec.validate_for_pilot(family).unwrap();
        assert_eq!(spec.target_modules.len(), 16);
        for bad in [
            "attention.wq",
            "layers.0.attention.wq",
            "layers.5.attention.indexer.wk",
            "layers.05.attention.wo",
            "model.layers.5.attention.wq",
            "mtp_layers.0.attention.wo",
        ] {
            let mut invalid = spec.clone();
            invalid.target_modules = vec![bad.into()];
            assert!(invalid.validate_for_pilot(family).is_err());
        }
        spec.target_modules.truncate(2);
        let mut header = SafetensorsHeader {
            header_len: 0,
            file_len: 0,
            metadata: BTreeMap::new(),
            tensors: BTreeMap::new(),
        };
        for (projection, input, output) in [("wq", 3072, 4096), ("wo", 4096, 3072)] {
            for (part, shape) in [("A", vec![4, input]), ("B", vec![output, 4])] {
                let key =
                    format!("base_model.model.layers.5.attention.{projection}.lora_{part}.weight");
                verify_single_adapter_tensor_key(family, &spec.target_modules, &key).unwrap();
                header.tensors.insert(
                    key,
                    SafetensorsTensorMeta {
                        dtype: SafetensorsDType::F32,
                        shape,
                        data_offsets: [0, 0],
                    },
                );
            }
        }
        verify_nano_projection_shapes(&spec, &header).unwrap();
        header.tensors.values_mut().next().unwrap().shape.swap(0, 1);
        assert!(verify_nano_projection_shapes(&spec, &header).is_err());
        header.tensors.pop_first();
        assert!(verify_nano_projection_shapes(&spec, &header).is_err());
    }

    #[test]
    fn qwen4_and_qwen38_share_identical_config_schema_and_refuse_frozen_targets() {
        let redactor = Redactor::default();
        let q4 = PilotRunConfig::default_qwen4(
            "pilot-q4",
            "job-q4",
            "rev-1",
            qwen4_template(),
            dref("train-ds"),
            dref("dev-ds"),
            "qwen4-pol-v1",
        );
        q4.validate(&redactor).unwrap();
        assert_eq!(q4.grouping.attempts_per_case, 4);
        assert_eq!(q4.lora.target_modules.len(), 12);
        assert!(q4.lora.target_parameters.is_empty());

        // Swapping to Qwen3.8 uses the exact same config schema.
        let q38 = q4.with_base_model(
            TrainingBaseSpec::official_qwen38(),
            qwen38_template(),
            "qwen38-pol-v1",
        );
        q38.validate(&redactor).unwrap();
        assert_eq!(q38.base.family, BaseModelFamily::Qwen38Dense);
        assert_eq!(q38.caps, q4.caps);
        assert_eq!(q38.optimizer, q4.optimizer);

        // Frozen Qwen4 architectural families must all be refused.
        for bad_target in [
            "mlp.experts.gate_up_proj",
            "mlp.experts.down_proj",
            "mlp.gate",
            "ngram_embedding",
            "post_attn_hyper_connection",
            "self_attn.indexer",
            "mtp.head",
            "model.visual.blocks.0.attn",
            "embed_tokens",
            "lm_head",
        ] {
            let mut bad = q4.clone();
            bad.lora.target_modules.push(bad_target.to_owned());
            let err = bad.validate(&redactor).unwrap_err();
            assert_eq!(
                err.reason_code(),
                "unsupported_or_frozen_target",
                "target `{bad_target}` should be refused"
            );
        }

        // Routed experts via target_parameters must also be refused in bounded pilot.
        let mut bad_routed = q4.clone();
        bad_routed
            .lora
            .target_parameters
            .push("mlp.experts.down_proj".into());
        assert_eq!(
            bad_routed.validate(&redactor).unwrap_err().reason_code(),
            "unsupported_or_frozen_target"
        );
    }

    #[test]
    fn sealed_final_split_and_invalid_caps_fail_closed() {
        let redactor = Redactor::default();
        let mut cfg = PilotRunConfig::default_qwen4(
            "pilot-sealed",
            "job-sealed",
            "rev-1",
            qwen4_template(),
            dref("train-ds"),
            dref("dev-ds"),
            "qwen4-pol-v1",
        );
        cfg.dev_split = DatasetSplit::SealedFinal;
        assert_eq!(
            cfg.validate(&redactor).unwrap_err(),
            TrainingPilotError::SealedFinalSplitForbidden
        );

        let mut bad_cap = PilotRunConfig::default_qwen4(
            "pilot-cap",
            "job-cap",
            "rev-1",
            qwen4_template(),
            dref("train-ds"),
            dref("dev-ds"),
            "qwen4-pol-v1",
        );
        bad_cap.caps.max_gpu_seconds = 60; // below 120s single-step estimate
        assert_eq!(
            bad_cap.validate(&redactor).unwrap_err().reason_code(),
            "pre_dispatch_cap_exceeded"
        );

        // Shared dataset manifest digest across disjoint Training and Development partitions
        // (as produced by `freeze_training_dataset`) MUST validate cleanly.
        let shared_manifest = dref("frozen-dataset-manifest-shared");
        let shared_cfg = PilotRunConfig::default_qwen4(
            "pilot-shared-manifest",
            "job-shared-manifest",
            "rev-1",
            qwen4_template(),
            shared_manifest.clone(),
            shared_manifest,
            "qwen4-pol-v1",
        );
        shared_cfg.validate(&redactor).unwrap();
    }

    #[test]
    fn baseline_probe_classifies_all_four_buckets_deterministically() {
        let redactor = Redactor::default();
        let cfg = PilotRunConfig::default_qwen4(
            "pilot-probe",
            "job-probe",
            "rev-1",
            qwen4_template(),
            dref("train-ds"),
            dref("dev-ds"),
            "qwen4-pol-v1",
        );
        let policy = PolicyIdentity {
            policy_version: "qwen4-pol-v1".into(),
            base_family: BaseModelFamily::Qwen4Moe,
            base_model_repo: QWEN4_OFFICIAL_BASE_REPO.into(),
            base_model_revision: QWEN4_OFFICIAL_BASE_REVISION.into(),
            base_config_sha256: QWEN4_OFFICIAL_BASE_CONFIG_SHA256.into(),
            adapter_digest: None,
            template: qwen4_template(),
        };

        let mut episodes = Vec::new();
        // 1. Usable group: 4 attempts with pass/fail contrast.
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(sample_episode(
                "grp-usable",
                r,
                "task-usable",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // 2. Flat group: 4 attempts all score 0.0.
        for r in 0..4 {
            episodes.push(sample_episode(
                "grp-flat",
                r,
                "task-flat",
                &policy,
                0.0,
                EpisodeOutcomeKind::Completed,
                true,
            ));
        }
        // 3. Invalid group: unreproducible reward.
        for (r, s) in [(0, 0.0), (1, 1.0), (2, 0.0), (3, 1.0)] {
            episodes.push(sample_episode(
                "grp-invalid",
                r,
                "task-invalid",
                &policy,
                s,
                EpisodeOutcomeKind::Completed,
                r != 2,
            ));
        }
        // 4. Unavailable group: infrastructure failure on attempt 1.
        for (r, s) in [(0, 0.0), (1, 0.0), (2, 1.0), (3, 1.0)] {
            episodes.push(sample_episode(
                "grp-unavail",
                r,
                "task-unavail",
                &policy,
                s,
                if r == 1 {
                    EpisodeOutcomeKind::InfrastructureFailure
                } else {
                    EpisodeOutcomeKind::Completed
                },
                true,
            ));
        }

        let bundle = build_bundle(DatasetSplit::Training, episodes);
        let result = probe_and_build_grpo_batch(&cfg, &[bundle], &policy, &redactor).unwrap();
        assert_eq!(result.probe.counts.total, 4);
        assert_eq!(result.probe.counts.usable, 1);
        assert_eq!(result.probe.counts.flat, 1);
        assert_eq!(result.probe.counts.invalid, 1);
        assert_eq!(result.probe.counts.unavailable, 1);
        assert_eq!(result.batch.total_groups, 1);
        assert_eq!(result.batch.groups[0].group_id, "grp-usable");
        assert!(result.probe.missing_acceptance_evidence.is_empty());
    }

    struct TempTestDir(PathBuf);

    impl TempTestDir {
        fn new(tag: &str) -> Self {
            let nonce = STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("dw476-core-{tag}-{}-{nonce}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempTestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn clipped_surrogate_and_caps_reject_invalid_numeric_inputs_without_panicking() {
        // Invalid clip_eps_low / clip_eps_high / kl_beta / positive logprobs must return Err, never panic.
        assert!(clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, 0.2, 0.01).is_ok());
        for bad in [
            clipped_surrogate_token_objective(0.1, -0.5, -0.5, 1.0, 0.2, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, 0.1, -0.5, 1.0, 0.2, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, 0.1, 1.0, 0.2, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.0, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 1.0, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 1.5, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, f64::NAN, 0.2, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, 0.0, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, -0.5, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, f64::INFINITY, 0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, 0.2, -0.01),
            clipped_surrogate_token_objective(-0.5, -0.5, -0.5, 1.0, 0.2, 0.2, f64::NAN),
        ] {
            assert!(matches!(bad, Err(TrainingPilotError::InvalidField { .. })));
        }

        // Negative or non-finite consumed_spend_usd fails closed in check_pre_dispatch.
        let caps = PilotResourceCaps::default_bounded();
        assert!(matches!(
            caps.check_pre_dispatch(0, 0, -1.0),
            Err(TrainingPilotError::InvalidResourceCaps(_))
        ));
        assert!(matches!(
            caps.check_pre_dispatch(0, 0, f64::NAN),
            Err(TrainingPilotError::InvalidResourceCaps(_))
        ));
        assert!(matches!(
            caps.check_pre_dispatch(0, 0, f64::INFINITY),
            Err(TrainingPilotError::InvalidResourceCaps(_))
        ));
    }

    #[test]
    fn peft_verification_enforces_adapter_config_safetensors_meta_and_path_guards() {
        let tmp = TempTestDir::new("peft-verify");
        let base = TrainingBaseSpec::official_qwen4();
        let lora = LoraTrainingSpec::default_for_family(BaseModelFamily::Qwen4Moe, 16, 32.0, 42);
        let entry = SafetensorsWriteEntry {
            name: "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight"
                .into(),
            dtype: SafetensorsDType::F32,
            shape: vec![2, 2],
            bytes: vec![0u8; 16],
        };
        let peft_dir = tmp.0.join("valid_peft");
        let receipt =
            write_peft_checkpoint(&peft_dir, &base, &lora, std::slice::from_ref(&entry)).unwrap();
        verify_peft_checkpoint_dir(&peft_dir, &base, &lora, Some(&receipt)).unwrap();

        // Parent traversal `..` is refused.
        let traversal = peft_dir.join("..").join("valid_peft");
        assert!(matches!(
            verify_peft_checkpoint_dir(&traversal, &base, &lora, None),
            Err(TrainingPilotError::InvalidField { .. })
        ));
        assert!(matches!(
            ensure_disjoint_artifact_dirs(&traversal, &tmp.0.join("resume")),
            Err(TrainingPilotError::InvalidField { .. })
        ));

        // Relative vs absolute aliasing is caught by ensure_disjoint_artifact_dirs.
        let cwd = std::env::current_dir().unwrap();
        assert!(matches!(
            ensure_disjoint_artifact_dirs(Path::new("rel-peft"), &cwd.join("rel-peft")),
            Err(TrainingPilotError::OverlappingArtifactDirectories { .. })
        ));

        // Helper to copy valid_peft and mutate adapter_config.json or safetensors metadata.
        let copy_peft = |name: &str| -> PathBuf {
            let dst = tmp.0.join(name);
            fs::create_dir_all(&dst).unwrap();
            for f in [PEFT_ADAPTER_CONFIG_FILENAME, PEFT_ADAPTER_WEIGHTS_FILENAME] {
                fs::copy(peft_dir.join(f), dst.join(f)).unwrap();
            }
            dst
        };

        for (case_name, mutator) in [
            (
                "bad-rev",
                Box::new(|v: &mut Value| v["revision"] = json!("wrong-rev"))
                    as Box<dyn Fn(&mut Value)>,
            ),
            ("bad-rank", Box::new(|v: &mut Value| v["r"] = json!(8))),
            (
                "bad-alpha",
                Box::new(|v: &mut Value| v["lora_alpha"] = json!(64.0)),
            ),
            (
                "bad-rslora",
                Box::new(|v: &mut Value| v["use_rslora"] = json!(true)),
            ),
            (
                "bad-target-modules",
                Box::new(|v: &mut Value| v["target_modules"] = json!(["self_attn.q_proj"])),
            ),
        ] {
            let dir = copy_peft(case_name);
            let cfg_path = dir.join(PEFT_ADAPTER_CONFIG_FILENAME);
            let mut val: Value = serde_json::from_slice(&fs::read(&cfg_path).unwrap()).unwrap();
            mutator(&mut val);
            fs::write(&cfg_path, serde_json::to_vec(&val).unwrap()).unwrap();
            assert!(
                matches!(
                    verify_peft_checkpoint_dir(&dir, &base, &lora, None),
                    Err(TrainingPilotError::PeftVerificationFailed(_))
                ),
                "case `{case_name}` must fail PEFT verification"
            );
        }

        // Non-empty target_parameters must fail with UnsupportedOrFrozenTarget.
        let tp_dir = copy_peft("bad-target-params");
        let tp_cfg = tp_dir.join(PEFT_ADAPTER_CONFIG_FILENAME);
        let mut tp_val: Value = serde_json::from_slice(&fs::read(&tp_cfg).unwrap()).unwrap();
        tp_val["target_parameters"] = json!(["mlp.experts.down_proj"]);
        fs::write(&tp_cfg, serde_json::to_vec(&tp_val).unwrap()).unwrap();
        assert!(matches!(
            verify_peft_checkpoint_dir(&tp_dir, &base, &lora, None),
            Err(TrainingPilotError::UnsupportedOrFrozenTarget { .. })
        ));

        // Forbidden optimizer/resume __metadata__ key inside adapter_model.safetensors must fail.
        let meta_dir = copy_peft("bad-st-meta");
        let mut bad_meta = BTreeMap::new();
        bad_meta.insert("format".to_owned(), "pt".to_owned());
        bad_meta.insert("optimizer_version".to_owned(), "adamw-fp32-v1".to_owned());
        let bad_weights = encode_safetensors(&[entry], &bad_meta).unwrap();
        fs::write(meta_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME), bad_weights).unwrap();
        assert!(matches!(
            verify_peft_checkpoint_dir(&meta_dir, &base, &lora, None),
            Err(TrainingPilotError::PeftVerificationFailed(_))
        ));

        // Dangling symlink and symlinked parent aliasing on Unix.
        #[cfg(unix)]
        {
            let dangling = tmp.0.join("dangling_peft");
            std::os::unix::fs::symlink(tmp.0.join("does_not_exist"), &dangling).unwrap();
            assert!(matches!(
                verify_peft_checkpoint_dir(&dangling, &base, &lora, None),
                Err(TrainingPilotError::SymlinkNotAllowed(_))
            ));

            let real_parent = tmp.0.join("real_parent");
            fs::create_dir_all(&real_parent).unwrap();
            let link_parent = tmp.0.join("link_parent");
            std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
            assert!(matches!(
                ensure_disjoint_artifact_dirs(&real_parent.join("out"), &link_parent.join("out")),
                Err(TrainingPilotError::OverlappingArtifactDirectories { .. })
            ));
        }
    }

    #[test]
    fn layer_qualified_lora_targets_reject_other_layer_mutations_and_checkpoints() {
        let tmp = TempTestDir::new("layer-qualified-lora");
        let base = TrainingBaseSpec::official_qwen4();
        let mut lora = LoraTrainingSpec::default_for_family(BaseModelFamily::Qwen4Moe, 8, 16.0, 42);
        lora.target_modules = vec![
            "model.language_model.layers.0.self_attn.q_proj".into(),
            "model.layers.2.self_attn.k_proj".into(),
            "layers.3.self_attn.v_proj".into(),
            "self_attn.o_proj".into(),
        ];
        lora.validate_for_pilot(BaseModelFamily::Qwen4Moe).unwrap();

        let allowed = lora.normalized().target_modules;

        // Exact matching layers and unqualified target across any layer succeed.
        for ok_key in [
            "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight",
            "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_B.weight",
            "base_model.model.model.language_model.layers.2.self_attn.k_proj.lora_A.weight",
            "base_model.model.model.language_model.layers.3.self_attn.v_proj.lora_B.weight",
            "base_model.model.model.language_model.layers.0.self_attn.o_proj.lora_A.weight",
            "base_model.model.model.language_model.layers.7.self_attn.o_proj.lora_B.weight",
        ] {
            verify_single_adapter_tensor_key(BaseModelFamily::Qwen4Moe, &allowed, ok_key)
                .unwrap_or_else(|e| panic!("expected `{ok_key}` to be accepted, got {e}"));
        }

        // Wrong layer index on layer-qualified targets MUST fail closed.
        for bad_key in [
            "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight",
            "base_model.model.model.language_model.layers.10.self_attn.q_proj.lora_B.weight",
            "base_model.model.model.language_model.layers.0.self_attn.k_proj.lora_A.weight",
            "base_model.model.model.language_model.layers.2.self_attn.v_proj.lora_A.weight",
        ] {
            let err =
                verify_single_adapter_tensor_key(BaseModelFamily::Qwen4Moe, &allowed, bad_key)
                    .expect_err(&format!("expected `{bad_key}` to be rejected"));
            assert!(
                matches!(err, TrainingPilotError::UnexpectedTensorMutation(_)),
                "unexpected error for `{bad_key}`: {err:?}"
            );
        }

        // End-to-end PEFT directory verification: layer-0-only config accepts layer-0 checkpoint
        // and strictly rejects a layer-1 checkpoint even with valid adapter_config.json.
        let mut layer0_only_lora = lora.clone();
        layer0_only_lora.target_modules =
            vec!["model.language_model.layers.0.self_attn.q_proj".into()];
        let layer0_entry = SafetensorsWriteEntry {
            name: "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight"
                .into(),
            dtype: SafetensorsDType::F32,
            shape: vec![2, 2],
            bytes: vec![0u8; 16],
        };
        let layer0_dir = tmp.0.join("layer0_peft");
        let receipt = write_peft_checkpoint(
            &layer0_dir,
            &base,
            &layer0_only_lora,
            std::slice::from_ref(&layer0_entry),
        )
        .unwrap();
        verify_peft_checkpoint_dir(&layer0_dir, &base, &layer0_only_lora, Some(&receipt)).unwrap();

        let layer1_entry = SafetensorsWriteEntry {
            name: "base_model.model.model.language_model.layers.1.self_attn.q_proj.lora_A.weight"
                .into(),
            dtype: SafetensorsDType::F32,
            shape: vec![2, 2],
            bytes: vec![0u8; 16],
        };
        let layer1_dir = tmp.0.join("layer1_peft");
        fs::create_dir_all(&layer1_dir).unwrap();
        fs::copy(
            layer0_dir.join(PEFT_ADAPTER_CONFIG_FILENAME),
            layer1_dir.join(PEFT_ADAPTER_CONFIG_FILENAME),
        )
        .unwrap();
        let mut meta = BTreeMap::new();
        meta.insert("format".to_owned(), "pt".to_owned());
        let layer1_weights = encode_safetensors(&[layer1_entry], &meta).unwrap();
        fs::write(
            layer1_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME),
            layer1_weights,
        )
        .unwrap();
        let err = verify_peft_checkpoint_dir(&layer1_dir, &base, &layer0_only_lora, None)
            .expect_err("layer-1 checkpoint under layer-0-only config MUST fail closed");
        assert!(matches!(
            err,
            TrainingPilotError::UnexpectedTensorMutation(_)
        ));
    }

    #[test]
    fn committed_resume_validates_and_restores_cumulative_resource_accounting() {
        let tmp = TempTestDir::new("resume-resource-accounting");
        let cfg = PilotRunConfig::default_qwen4(
            "pilot-resume-acct",
            "job-resume-acct",
            "rev-1",
            qwen4_template(),
            dref("train-ds"),
            dref("dev-ds"),
            "qwen4-35b-a3b-pol-v1",
        );
        let entry = SafetensorsWriteEntry {
            name: "base_model.model.model.language_model.layers.0.self_attn.q_proj.lora_A.weight"
                .into(),
            dtype: SafetensorsDType::F32,
            shape: vec![2, 2],
            bytes: vec![0u8; 16],
        };
        let peft_dir = tmp.0.join("peft");
        let peft_receipt =
            write_peft_checkpoint(&peft_dir, &cfg.base, &cfg.lora, &[entry]).unwrap();
        let opt_bytes = encode_safetensors(
            &[SafetensorsWriteEntry {
                name: "m.w".into(),
                dtype: SafetensorsDType::F32,
                shape: vec![2, 2],
                bytes: vec![0u8; 16],
            }],
            &BTreeMap::new(),
        )
        .unwrap();
        let policy_state = PolicyResumeState {
            policy_version: "qwen4-35b-a3b-pol-v1-step-1".into(),
            accepted_groups: 1,
            rejected_groups: 0,
            flat_reward_groups: 0,
            last_committed_group_ids: vec!["grp-1".into()],
            last_committed_episode_ids: vec!["ep-1".into()],
        };
        let rng_state = RngResumeState {
            seed: cfg.seed,
            step_cursor: 1,
            draw_counter: 16,
            stream_version: TRAINING_RNG_STREAM_VERSION.into(),
        };
        let metrics = TrainingMetricsSnapshot {
            loss: 0.2,
            mean_reward: Some(0.5),
            kl_divergence: Some(0.01),
            grad_norm: 0.5,
            tokens_processed: 16,
        };

        let resume_dir = tmp.0.join("resume_ok");
        write_committed_resume_bundle(
            &resume_dir,
            &peft_dir,
            &cfg,
            &peft_receipt,
            1,
            1,
            120,
            0.35,
            &policy_state,
            &rng_state,
            &metrics,
            &opt_bytes,
        )
        .unwrap();
        let validated = read_and_validate_committed_resume(
            &resume_dir,
            &peft_dir,
            &cfg,
            None,
            Some("qwen4-35b-a3b-pol-v1-step-1"),
        )
        .unwrap();
        assert_eq!(validated.state.consumed_gpu_seconds, 120);
        assert!((validated.state.consumed_spend_usd - 0.35).abs() < 1e-12);

        // Missing consumed_gpu_seconds / consumed_spend_usd (even with re-signed complete.json)
        // MUST fail closed with CorruptResumeState (never default to 0).
        let copy_and_mutate_state = |tag: &str, mutator: &dyn Fn(&mut Value)| -> PathBuf {
            let dst = tmp.0.join(tag);
            fs::create_dir_all(&dst).unwrap();
            for fname in [
                RESUME_STATE_FILENAME,
                RESUME_OPTIMIZER_FILENAME,
                RESUME_POLICY_FILENAME,
                RESUME_COMPLETE_FILENAME,
            ] {
                fs::copy(resume_dir.join(fname), dst.join(fname)).unwrap();
            }
            let mut val: Value =
                serde_json::from_slice(&fs::read(dst.join(RESUME_STATE_FILENAME)).unwrap())
                    .unwrap();
            mutator(&mut val);
            let new_bytes = serde_json::to_vec(&val).unwrap();
            fs::write(dst.join(RESUME_STATE_FILENAME), &new_bytes).unwrap();
            let mut mf: ResumeManifest =
                serde_json::from_slice(&fs::read(dst.join(RESUME_COMPLETE_FILENAME)).unwrap())
                    .unwrap();
            let entry = mf.files.get_mut(RESUME_STATE_FILENAME).unwrap();
            entry.size_bytes = new_bytes.len() as u64;
            entry.sha256 = sha256_hex(&new_bytes);
            mf.checkpoint_digest =
                compute_checkpoint_digest(&mf.schema_version, &mf.files).unwrap();
            fs::write(
                dst.join(RESUME_COMPLETE_FILENAME),
                serde_json::to_vec(&mf).unwrap(),
            )
            .unwrap();
            dst
        };

        let missing_gpu = copy_and_mutate_state("resume_missing_gpu", &|v| {
            v.as_object_mut().unwrap().remove("consumed_gpu_seconds");
        });
        assert!(matches!(
            read_and_validate_committed_resume(&missing_gpu, &peft_dir, &cfg, None, None),
            Err(TrainingPilotError::CorruptResumeState { .. })
        ));

        let missing_spend = copy_and_mutate_state("resume_missing_spend", &|v| {
            v.as_object_mut().unwrap().remove("consumed_spend_usd");
        });
        assert!(matches!(
            read_and_validate_committed_resume(&missing_spend, &peft_dir, &cfg, None, None),
            Err(TrainingPilotError::CorruptResumeState { .. })
        ));

        let neg_spend = copy_and_mutate_state("resume_neg_spend", &|v| {
            v["consumed_spend_usd"] = json!(-0.5);
        });
        assert!(matches!(
            read_and_validate_committed_resume(&neg_spend, &peft_dir, &cfg, None, None),
            Err(TrainingPilotError::CorruptResumeState { .. })
        ));
    }
}
