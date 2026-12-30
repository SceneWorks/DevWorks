//! Engine orchestration for bounded Qwen4-35B-A3B / Qwen3.8-27B GRPO LoRA training pilots
//! (DW-476 / DW-F23 E4).
//!
//! Responsibilities:
//! - Enforce caller and per-project scope against the coherent `ApplicationStore` on both read
//!   and write transactions (closing TOCTOU windows before persistence).
//! - Unconditionally refuse `DatasetSplit::SealedFinal` in configs, train bundles, dev bundles,
//!   baseline probes, dry-run batch builds, and candidate evaluations, persisting ONLY a
//!   sanitized content-addressed `PilotRefusalAudit` in `eval_evidence`.
//! - Enforce pre-dispatch caps (`max_gpu_seconds`, `max_steps`, `max_spend_usd`) before dispatch
//!   and before every step.
//! - Enforce committed-only resume (`sceneworks.llm_lora_resume.v1`) bound to exact job, base,
//!   template, dataset, policy, and PEFT adapter digests.
//! - Drive grouped updates through [`TrainingPilotBackend`] (with a deterministic pure-Rust
//!   in-process executor [`DeterministicPilotBackend`] for contract/math proofs and
//!   [`NativeInferenceProcessBackend`] bridging the pinned `SceneWorks/inference` native trainer),
//!   verifying frozen-base immutability, target-only adapter mutations, dev-split candidate
//!   selection, clean PEFT 0.22 export (`adapter_config.json` + `adapter_model.safetensors` ONLY),
//!   and complete provenance manifests persisted to disk and `eval_evidence`.
//! - Stop cleanly without mutating weights or publishing a bogus checkpoint when zero eligible
//!   (`usable`) groups exist, recording exact `flat`/`invalid`/`unavailable` rejection counts and
//!   explicit missing acceptance evidence.

#[cfg(feature = "nano-proof")]
pub mod nano;
mod staging;
use super::{
    EvalSupervisor,
    rollout_capture::optimized::{self, ImportBinding},
    scope,
};
use crate::store;
use devworks_core::{
    authority::redact::Redactor,
    context::InvocationContext,
    fingerprint::{canonical_digest, sha256_hex},
    jcs,
    ports::storage::{StorageError, WriteOptions},
    protocol::{Id, ProjectId, provider::Digest},
    services::evals::{
        rollout_capture::{RolloutCaptureError, validate_rollout_bundle},
        training_pilot::{
            self, BaseModelFamily, BaselineProbeAndBatch, BaselineProbeReport,
            CommittedResumeReceipt, DataProvenance, DatasetSplit, DevCandidateEvaluation,
            GrpoBatchGroup, GrpoTrainingBatch, ModelProvenance, PEFT_ADAPTER_CONFIG_FILENAME,
            PEFT_ADAPTER_WEIGHTS_FILENAME, PilotProvenanceManifest, PilotRefusalAudit,
            PilotRunConfig, PilotRunReceipt, PilotRunStatus, PilotStepRecord, PolicyIdentity,
            PolicyResumeState, RightsProvenance, RngResumeState, RolloutInterchangeBundle,
            SafetensorsDType, SafetensorsWriteEntry, TRAINING_PILOT_PROVENANCE_SCHEMA_VERSION,
            TRAINING_PILOT_RECEIPT_SCHEMA_VERSION, TRAINING_RNG_STREAM_VERSION, TaskProvenance,
            TrainingMetricsSnapshot, TrainingPilotError, TrainingProvenance,
            assert_redaction_clean, clipped_surrogate_token_objective, encode_safetensors,
            ensure_disjoint_artifact_dirs, inspect_safetensors_header, is_valid_digest_ref,
            parse_optional_layer_target, probe_and_build_grpo_batch,
            read_and_validate_committed_resume, reject_parent_dir_components,
            verify_peft_checkpoint_dir, verify_single_adapter_tensor_key,
            write_committed_resume_bundle, write_peft_checkpoint,
        },
    },
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use staging::PilotStage;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fs::{self, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

static ENGINE_STAGING_NONCE: AtomicU64 = AtomicU64::new(1);

/// Error returned by engine-level training pilot orchestration.
#[derive(Clone, Debug)]
pub enum EngineTrainingPilotError {
    Storage(StorageError),
    Pilot(TrainingPilotError),
    Backend(String),
}

impl From<StorageError> for EngineTrainingPilotError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}

impl From<TrainingPilotError> for EngineTrainingPilotError {
    fn from(value: TrainingPilotError) -> Self {
        Self::Pilot(value)
    }
}

impl fmt::Display for EngineTrainingPilotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(e) => write!(f, "storage error: {e}"),
            Self::Pilot(e) => write!(f, "{e}"),
            Self::Backend(msg) => write!(f, "training pilot backend error: {msg}"),
        }
    }
}

impl std::error::Error for EngineTrainingPilotError {}

/// Disjoint pair of committed PEFT and resume artifact directories used for resume verification.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeArtifactPaths {
    pub peft_dir: PathBuf,
    pub resume_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_checkpoint_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_policy_version: Option<String>,
}

/// Request passed to [`TrainingPilotBackend::execute_grouped_step`].
#[derive(Clone, Debug)]
pub struct GroupedStepRequest {
    pub config: PilotRunConfig,
    pub step: u32,
    pub optimizer_step: u32,
    pub behavior_policy_version: String,
    pub post_step_policy_version: String,
    pub group: GrpoBatchGroup,
    pub peft_output_dir: PathBuf,
    pub resume_output_dir: PathBuf,
    pub resume_from: Option<ResumeArtifactPaths>,
    pub accepted_groups_so_far: u64,
    pub rejected_groups_so_far: u64,
    pub flat_reward_groups_so_far: u64,
    pub rng_draw_counter: u64,
    pub consumed_gpu_seconds_so_far: u64,
    pub consumed_spend_usd_so_far: f64,
    pub remaining_gpu_seconds: u64,
    pub remaining_spend_usd: f64,
}

/// Output returned by [`TrainingPilotBackend::execute_grouped_step`].
#[derive(Clone, Debug)]
pub struct GroupedStepOutput {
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
    pub peft_receipt: training_pilot::PeftCheckpointReceipt,
    pub resume_receipt: CommittedResumeReceipt,
    pub rng_draw_counter_after: u64,
}

/// Request passed to [`TrainingPilotBackend::evaluate_dev_candidate`].
#[derive(Clone, Debug)]
pub struct DevEvaluationRequest {
    pub config: PilotRunConfig,
    pub step: u32,
    pub peft_receipt: training_pilot::PeftCheckpointReceipt,
    pub dev_bundle: RolloutInterchangeBundle,
}

/// Backend executor abstraction separating DevWorks pilot governance from the native trainer.
pub trait TrainingPilotBackend: Send + Sync {
    fn backend_id(&self) -> &str;
    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError>;
    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError>;
    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError>;
}

/// Full result returned by [`EvalSupervisor::run_bounded_training_pilot`].
#[derive(Clone, Debug, PartialEq)]
pub struct BoundedPilotExecution {
    pub probe: BaselineProbeReport,
    pub receipt: PilotRunReceipt,
    pub provenance: PilotProvenanceManifest,
    pub selected_peft_dir: Option<PathBuf>,
    pub provenance_manifest_path: PathBuf,
}

/// Input bundle passed to [`EvalSupervisor::run_bounded_training_pilot`].
#[derive(Clone, Debug)]
pub struct BoundedPilotRequest {
    pub run_id: Id,
    pub source_projects: Vec<ProjectId>,
    pub config: PilotRunConfig,
    pub expected_policy: PolicyIdentity,
    pub train_bundles: Vec<RolloutInterchangeBundle>,
    pub dev_bundle: RolloutInterchangeBundle,
    pub artifact_root: PathBuf,
    pub resume_from: Option<ResumeArtifactPaths>,
}

// ---------------------------------------------------------------------------
// Deterministic in-process contract & math backend (zero neural-network compute)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct DeterministicAdapterState {
    weights: BTreeMap<String, Vec<f32>>,
    adamw_m: BTreeMap<String, Vec<f32>>,
    adamw_v: BTreeMap<String, Vec<f32>>,
    initialized_for_targets: Vec<String>,
}

impl DeterministicAdapterState {
    fn new() -> Self {
        Self {
            weights: BTreeMap::new(),
            adamw_m: BTreeMap::new(),
            adamw_v: BTreeMap::new(),
            initialized_for_targets: Vec::new(),
        }
    }

    fn ensure_initialized(&mut self, config: &PilotRunConfig) {
        let targets = config.lora.normalized().target_modules;
        if self.initialized_for_targets == targets && !self.weights.is_empty() {
            return;
        }
        self.weights.clear();
        self.adamw_m.clear();
        self.adamw_v.clear();
        let rank = config.lora.rank.min(4) as usize;
        let dim = 4usize;
        let elem_count = rank * dim;
        for (idx, target) in targets.iter().enumerate() {
            let prefix = match parse_optional_layer_target(target) {
                Some((layer, suffix)) => {
                    format!("base_model.model.model.language_model.layers.{layer}.{suffix}")
                }
                None => format!("base_model.model.model.language_model.layers.0.{target}"),
            };
            let a_key = format!("{prefix}.lora_A.weight");
            let b_key = format!("{prefix}.lora_B.weight");
            // Deterministic Kaiming-like initialization for A and zero init for B (standard LoRA).
            let a_vals: Vec<f32> = (0..elem_count)
                .map(|j| {
                    let h = ((config.lora.init_seed
                        ^ ((idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))
                        ^ ((j as u64 + 1).wrapping_mul(0xBF58_476D_1CE4_E5B9)))
                        % 1000) as f32;
                    (h / 1000.0 - 0.5) * 0.04
                })
                .collect();
            let b_vals = vec![0.0f32; elem_count];
            self.weights.insert(a_key.clone(), a_vals);
            self.weights.insert(b_key.clone(), b_vals);
            self.adamw_m.insert(a_key.clone(), vec![0.0f32; elem_count]);
            self.adamw_m.insert(b_key.clone(), vec![0.0f32; elem_count]);
            self.adamw_v.insert(a_key, vec![0.0f32; elem_count]);
            self.adamw_v.insert(b_key, vec![0.0f32; elem_count]);
        }
        self.initialized_for_targets = targets;
    }

    fn restore_from_artifacts(
        &mut self,
        peft_dir: &Path,
        resume_dir: &Path,
    ) -> Result<(), TrainingPilotError> {
        let weights_path = peft_dir.join(PEFT_ADAPTER_WEIGHTS_FILENAME);
        let opt_path = resume_dir.join(training_pilot::RESUME_OPTIMIZER_FILENAME);
        let loaded_weights = read_f32_safetensors(&weights_path)?;
        let loaded_opt = read_f32_safetensors(&opt_path)?;
        self.weights = loaded_weights;
        self.adamw_m.clear();
        self.adamw_v.clear();
        for (k, vals) in loaded_opt {
            if let Some(base_k) = k.strip_prefix("m.") {
                self.adamw_m.insert(base_k.to_owned(), vals);
            } else if let Some(base_k) = k.strip_prefix("v.") {
                self.adamw_v.insert(base_k.to_owned(), vals);
            }
        }
        Ok(())
    }
}

/// Deterministic, pure-Rust in-process pilot backend for contract, GRPO surrogate math,
/// AdamW state, frozen-base invariance, clean PEFT 0.22 export, and atomic committed resume proofs.
pub struct DeterministicPilotBackend {
    backend_id: String,
    frozen_base_tensors: BTreeMap<String, Vec<f32>>,
    adapter_state: Mutex<DeterministicAdapterState>,
    step_gpu_seconds_override: Option<u64>,
    dev_score_overrides: BTreeMap<u32, (f64, f64)>,
}

impl DeterministicPilotBackend {
    pub fn new(family: BaseModelFamily) -> Self {
        let mut frozen = BTreeMap::new();
        // Explicit immutable frozen base tensors representing every frozen architectural module.
        let frozen_keys: &[&str] = match family {
            BaseModelFamily::Qwen4Moe => &[
                "model.language_model.embed_tokens.weight",
                "model.language_model.layers.0.mlp.experts.gate_up_proj",
                "model.language_model.layers.0.mlp.experts.down_proj",
                "model.language_model.layers.0.mlp.gate.weight",
                "model.language_model.layers.0.ngram_embedding.weight",
                "model.language_model.layers.0.post_attn_hyper_connection.weight",
                "model.language_model.layers.0.self_attn.indexer.weight",
                "mtp.layers.0.proj.weight",
                "model.visual.patch_embed.proj.weight",
                "lm_head.weight",
            ],
            BaseModelFamily::NemoChonkNano => &[
                "tok_embeddings.weight",
                "norm.weight",
                "output.weight",
            ],
            BaseModelFamily::Qwen38Dense => &[
                "model.language_model.embed_tokens.weight",
                "model.visual.patch_embed.proj.weight",
                "lm_head.weight",
            ],
        };
        for (i, key) in frozen_keys.iter().enumerate() {
            let vals = vec![(i as f32 + 1.0) * 0.125; 8];
            frozen.insert((*key).to_owned(), vals);
        }
        Self {
            backend_id: "deterministic-contract-pilot-backend".to_owned(),
            frozen_base_tensors: frozen,
            adapter_state: Mutex::new(DeterministicAdapterState::new()),
            step_gpu_seconds_override: None,
            dev_score_overrides: BTreeMap::new(),
        }
    }

    pub fn with_step_gpu_seconds(mut self, seconds: u64) -> Self {
        self.step_gpu_seconds_override = Some(seconds);
        self
    }

    /// Override deterministic `(mean_dev_score, pass_rate)` returned for a candidate `step` during
    /// dev-split selection tests.
    pub fn with_dev_score_override(
        mut self,
        step: u32,
        mean_dev_score: f64,
        pass_rate: f64,
    ) -> Self {
        self.dev_score_overrides
            .insert(step, (mean_dev_score, pass_rate));
        self
    }

    /// Snapshot current adapter weights for assertions in tests.
    pub fn adapter_weights_snapshot(&self) -> BTreeMap<String, Vec<f32>> {
        self.adapter_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .weights
            .clone()
    }

    fn compute_frozen_base_digest(&self) -> String {
        let mut bytes = Vec::new();
        for (k, vals) in &self.frozen_base_tensors {
            bytes.extend_from_slice(k.as_bytes());
            bytes.push(0);
            for &v in vals {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
        }
        format!("sha256:{}", sha256_hex(&bytes))
    }
}

impl TrainingPilotBackend for DeterministicPilotBackend {
    fn backend_id(&self) -> &str {
        &self.backend_id
    }

    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
        Ok(self.compute_frozen_base_digest())
    }

    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError> {
        ensure_disjoint_artifact_dirs(&request.peft_output_dir, &request.resume_output_dir)?;
        let frozen_before = self.compute_frozen_base_digest();

        let mut state_guard = self.adapter_state.lock().unwrap_or_else(|e| e.into_inner());
        let state = &mut *state_guard;
        if let Some(resume) = &request.resume_from {
            state.restore_from_artifacts(&resume.peft_dir, &resume.resume_dir)?;
        } else {
            state.ensure_initialized(&request.config);
        }

        // Compute deterministic GRPO clipped-surrogate objective & KL across all trainable tokens.
        let mut policy_loss_sum = 0.0f64;
        let mut kl_sum = 0.0f64;
        let mut total_loss_sum = 0.0f64;
        let mut trainable_tokens = 0u64;
        let mut signal_acc = 0.0f64;
        let rank = request.config.lora.rank.min(4) as usize;
        let dim = 4usize;

        for ep in &request.group.episodes {
            for turn in &ep.turns {
                let prompt_len = turn.prompt_token_ids.len();
                for (tok_idx, (&tok_id, &old_lp_f32)) in turn
                    .sampled_token_ids
                    .iter()
                    .zip(&turn.processed_logprobs)
                    .enumerate()
                {
                    if turn.action_mask.get(prompt_len + tok_idx).copied() != Some(1) {
                        continue;
                    }
                    let old_lp = f64::from(old_lp_f32);
                    // Small deterministic policy shift proportional to step and token parity.
                    let shift = 0.005 * ((tok_id % 7) as f64 - 3.0) / 3.0;
                    let new_lp = (old_lp + shift).min(-1e-6);
                    let ref_lp = old_lp;
                    let obj = clipped_surrogate_token_objective(
                        new_lp,
                        old_lp,
                        ref_lp,
                        ep.advantage,
                        request.config.grpo.clip_eps_low,
                        request.config.grpo.clip_eps_high,
                        request.config.grpo.kl_beta,
                    )?;
                    policy_loss_sum += obj.policy_loss;
                    kl_sum += obj.kl_penalty;
                    total_loss_sum += obj.total_loss;
                    signal_acc += ep.advantage * (1.0 + (tok_id % 13) as f64 * 0.05);
                    trainable_tokens = trainable_tokens.saturating_add(1);
                }
            }
        }
        if trainable_tokens == 0 {
            return Err(TrainingPilotError::IntegrityViolation(
                "GRPO step received zero trainable tokens".into(),
            ));
        }
        let denom = trainable_tokens as f64;
        let policy_loss = policy_loss_sum / denom;
        let kl_penalty = kl_sum / denom;
        let total_loss = total_loss_sum / denom;
        let grad_signal = if signal_acc.abs() < 1e-6 {
            0.01
        } else {
            (signal_acc / denom).clamp(-1.0, 1.0)
        };

        // Apply deterministic AdamW update ONLY to declared adapter tensors.
        let opt = &request.config.optimizer;
        let t = f64::from(request.optimizer_step.max(1));
        let bias_corr1 = 1.0 - opt.beta1.powf(t);
        let bias_corr2 = 1.0 - opt.beta2.powf(t);
        let mut grad_sq_sum = 0.0f64;
        let mut mutated_keys = Vec::new();
        let keys: Vec<String> = state.weights.keys().cloned().collect();

        for (k_idx, key) in keys.iter().enumerate() {
            let weights = state.weights.get_mut(key).ok_or_else(|| {
                TrainingPilotError::IntegrityViolation(format!("missing weight `{key}`"))
            })?;
            let m_vec = state
                .adamw_m
                .entry(key.clone())
                .or_insert_with(|| vec![0.0f32; weights.len()]);
            let v_vec = state
                .adamw_v
                .entry(key.clone())
                .or_insert_with(|| vec![0.0f32; weights.len()]);

            let mut changed = false;
            for j in 0..weights.len() {
                let raw_grad = grad_signal * (1.0 + ((k_idx + j) % 5) as f64 * 0.1) * 0.05;
                let g = raw_grad.clamp(-opt.max_grad_norm, opt.max_grad_norm);
                grad_sq_sum += g * g;
                let m = opt.beta1 * f64::from(m_vec[j]) + (1.0 - opt.beta1) * g;
                let v = opt.beta2 * f64::from(v_vec[j]) + (1.0 - opt.beta2) * g * g;
                m_vec[j] = m as f32;
                v_vec[j] = v as f32;
                let m_hat = m / bias_corr1;
                let v_hat = v / bias_corr2;
                let old_w = f64::from(weights[j]);
                let new_w = old_w * (1.0 - opt.lr * opt.weight_decay)
                    - opt.lr * (m_hat / (v_hat.sqrt() + opt.eps));
                let new_w_f32 = new_w as f32;
                if new_w_f32.to_bits() != weights[j].to_bits() {
                    changed = true;
                }
                weights[j] = new_w_f32;
            }
            if changed {
                mutated_keys.push(key.clone());
            }
        }
        let grad_norm = grad_sq_sum.sqrt();

        // Write pure PEFT 0.22 directory (`adapter_config.json` + `adapter_model.safetensors` ONLY).
        let mut peft_entries = Vec::with_capacity(state.weights.len());
        for (name, vals) in &state.weights {
            let mut bytes = Vec::with_capacity(vals.len() * 4);
            for &v in vals {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            peft_entries.push(SafetensorsWriteEntry {
                name: name.clone(),
                dtype: SafetensorsDType::F32,
                shape: vec![rank, dim],
                bytes,
            });
        }
        let peft_receipt = write_peft_checkpoint(
            &request.peft_output_dir,
            &request.config.base,
            &request.config.lora,
            &peft_entries,
        )?;

        // Write disjoint atomic committed resume bundle (`sceneworks.llm_lora_resume.v1`).
        let mut opt_entries = Vec::with_capacity(state.adamw_m.len() + state.adamw_v.len());
        for (k, vals) in &state.adamw_m {
            let mut bytes = Vec::with_capacity(vals.len() * 4);
            for &v in vals {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            opt_entries.push(SafetensorsWriteEntry {
                name: format!("m.{k}"),
                dtype: SafetensorsDType::F32,
                shape: vec![rank, dim],
                bytes,
            });
        }
        for (k, vals) in &state.adamw_v {
            let mut bytes = Vec::with_capacity(vals.len() * 4);
            for &v in vals {
                bytes.extend_from_slice(&v.to_le_bytes());
            }
            opt_entries.push(SafetensorsWriteEntry {
                name: format!("v.{k}"),
                dtype: SafetensorsDType::F32,
                shape: vec![rank, dim],
                bytes,
            });
        }
        let mut opt_meta = BTreeMap::new();
        opt_meta.insert(
            "optimizer_version".to_owned(),
            request.config.optimizer.optimizer_version.clone(),
        );
        let opt_bytes = encode_safetensors(&opt_entries, &opt_meta)?;

        let rng_draw_counter_after = request.rng_draw_counter.saturating_add(trainable_tokens);
        let policy_state = PolicyResumeState {
            policy_version: request.post_step_policy_version.clone(),
            accepted_groups: request.accepted_groups_so_far.saturating_add(1),
            rejected_groups: request.rejected_groups_so_far,
            flat_reward_groups: request.flat_reward_groups_so_far,
            last_committed_group_ids: vec![request.group.group_id.clone()],
            last_committed_episode_ids: request
                .group
                .episodes
                .iter()
                .map(|e| e.episode_id.clone())
                .collect(),
        };
        let rng_state = RngResumeState {
            seed: request.config.seed,
            step_cursor: u64::from(request.step),
            draw_counter: rng_draw_counter_after,
            stream_version: TRAINING_RNG_STREAM_VERSION.to_owned(),
        };
        let metrics = TrainingMetricsSnapshot {
            loss: total_loss,
            mean_reward: Some(request.group.mean_reward),
            kl_divergence: Some(kl_penalty),
            grad_norm,
            tokens_processed: trainable_tokens,
        };
        let step_gpu_seconds = self
            .step_gpu_seconds_override
            .unwrap_or(request.config.caps.estimated_gpu_seconds_per_step);
        let step_spend_usd = request
            .config
            .caps
            .estimated_spend_for_gpu_seconds(step_gpu_seconds);
        let cumulative_gpu_seconds = request
            .consumed_gpu_seconds_so_far
            .saturating_add(step_gpu_seconds);
        let cumulative_spend_usd = request.consumed_spend_usd_so_far + step_spend_usd;
        let resume_receipt = write_committed_resume_bundle(
            &request.resume_output_dir,
            &request.peft_output_dir,
            &request.config,
            &peft_receipt,
            request.step,
            request.optimizer_step,
            cumulative_gpu_seconds,
            cumulative_spend_usd,
            &policy_state,
            &rng_state,
            &metrics,
            &opt_bytes,
        )?;

        let frozen_after = self.compute_frozen_base_digest();

        Ok(GroupedStepOutput {
            policy_loss,
            kl_penalty,
            total_loss,
            grad_norm,
            trainable_tokens,
            mutated_tensor_keys: mutated_keys,
            frozen_base_digest_before: frozen_before,
            frozen_base_digest_after: frozen_after,
            step_gpu_seconds,
            step_spend_usd,
            peft_receipt,
            resume_receipt,
            rng_draw_counter_after,
        })
    }

    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
        if request.dev_bundle.split.is_sealed() {
            return Err(TrainingPilotError::SealedFinalSplitForbidden);
        }
        if request.dev_bundle.split != DatasetSplit::Development {
            return Err(TrainingPilotError::InvalidSplitAssignment {
                field: "dev_bundle.split".into(),
                found: request.dev_bundle.split,
            });
        }
        let evaluated = request.dev_bundle.episodes.len() as u64;
        if evaluated == 0 {
            return Err(TrainingPilotError::InvalidField {
                field: "dev_bundle.episodes".into(),
                reason: "development bundle must contain at least one episode".into(),
            });
        }

        let (mean_dev_score, pass_rate) =
            if let Some(&(score, pass)) = self.dev_score_overrides.get(&request.step) {
                (score, pass)
            } else {
                let base_mean = request
                    .dev_bundle
                    .episodes
                    .iter()
                    .map(|e| e.reward.score)
                    .sum::<f64>()
                    / evaluated as f64;
                let base_pass = request
                    .dev_bundle
                    .episodes
                    .iter()
                    .filter(|e| e.reward.passed)
                    .count() as f64
                    / evaluated as f64;
                // Deterministic adapter-digest-conditioned tie-breaker bounded in [0, 0.05].
                let digest_byte = u8::from_str_radix(
                    request
                        .peft_receipt
                        .adapter_digest
                        .strip_prefix("sha256:")
                        .unwrap_or("00")
                        .get(0..2)
                        .unwrap_or("00"),
                    16,
                )
                .unwrap_or(0);
                let delta = f64::from(digest_byte) / 255.0 * 0.05;
                ((base_mean + delta).min(1.0), base_pass)
            };

        let eval_payload = json!({
            "step": request.step,
            "split": request.dev_bundle.split,
            "dev_dataset_manifest_digest": request.config.dev_dataset_manifest_digest,
            "dev_bundle_fixture_digest": request.dev_bundle.fixture_digest,
            "adapter_digest": request.peft_receipt.adapter_digest,
            "mean_dev_score": mean_dev_score,
            "pass_rate": pass_rate,
            "evaluated_episodes": evaluated,
        });
        let eval_hex = canonical_digest(&eval_payload)
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
        Ok(DevCandidateEvaluation {
            step: request.step,
            split: DatasetSplit::Development,
            dev_dataset_manifest_digest: request.config.dev_dataset_manifest_digest.clone(),
            dev_bundle_fixture_digest: request.dev_bundle.fixture_digest.clone(),
            adapter_digest: request.peft_receipt.adapter_digest.clone(),
            mean_dev_score,
            pass_rate,
            evaluated_episodes: evaluated,
            evaluation_digest: format!("sha256:{eval_hex}"),
        })
    }
}

// ---------------------------------------------------------------------------
// Native `SceneWorks/inference` subprocess bridge backend
// ---------------------------------------------------------------------------

/// Structured JSON output expected from a pinned native `SceneWorks/inference` trainer binary.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NativeStepProcessResponse {
    policy_loss: f64,
    kl_penalty: f64,
    total_loss: f64,
    grad_norm: f64,
    trainable_tokens: u64,
    mutated_tensor_keys: Vec<String>,
    frozen_base_digest_before: String,
    frozen_base_digest_after: String,
    step_gpu_seconds: u64,
    step_spend_usd: f64,
    peft_receipt: training_pilot::PeftCheckpointReceipt,
    resume_receipt: CommittedResumeReceipt,
    rng_draw_counter_after: u64,
}

/// Bridge to an external pinned `SceneWorks/inference` native training CLI binary using
/// `sceneworks.llm_lora_job.v1` and `devworks.rollout_interchange.v1` JSON handoff files.
pub struct NativeInferenceProcessBackend {
    backend_id: String,
    executable: PathBuf,
    extra_args: Vec<String>,
    base_digest: String,
}

impl NativeInferenceProcessBackend {
    // The legacy command materializes a batch and cannot carry local grants.
    fn require_group_permissions(config: &PilotRunConfig) -> Result<(), TrainingPilotError> {
        if config.base.family == BaseModelFamily::NemoChonkNano {
            return Err(TrainingPilotError::IntegrityViolation(
                "Nano requires the complete authorized scored rollout".into(),
            ));
        }
        Ok(())
    }

    pub fn new(
        backend_id: impl Into<String>,
        executable: PathBuf,
        extra_args: Vec<String>,
        base_digest: impl Into<String>,
    ) -> Self {
        Self {
            backend_id: backend_id.into(),
            executable,
            extra_args,
            base_digest: base_digest.into(),
        }
    }
}

impl TrainingPilotBackend for NativeInferenceProcessBackend {
    fn backend_id(&self) -> &str {
        &self.backend_id
    }

    fn frozen_base_digest(&self) -> Result<String, TrainingPilotError> {
        Ok(self.base_digest.clone())
    }

    fn execute_grouped_step(
        &self,
        request: &GroupedStepRequest,
    ) -> Result<GroupedStepOutput, TrainingPilotError> {
        Self::require_group_permissions(&request.config)?;
        ensure_disjoint_artifact_dirs(&request.peft_output_dir, &request.resume_output_dir)?;
        let parent = request
            .resume_output_dir
            .parent()
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent).map_err(|e| TrainingPilotError::Io {
            path: parent.display().to_string(),
            reason: e.to_string(),
        })?;
        let job_spec = request.config.to_native_training_job_spec()?;
        let job_path = parent.join(format!("step-{}-job.json", request.step));
        let group_path = parent.join(format!("step-{}-group.json", request.step));
        let out_path = parent.join(format!("step-{}-response.json", request.step));
        remove_stale_file(&out_path)?;
        fs::write(
            &job_path,
            jcs::canonicalize(
                &serde_json::to_value(&job_spec)
                    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
            )
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
        )
        .map_err(|e| TrainingPilotError::Io {
            path: job_path.display().to_string(),
            reason: e.to_string(),
        })?;
        fs::write(
            &group_path,
            jcs::canonicalize(
                &serde_json::to_value(&request.group)
                    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
            )
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
        )
        .map_err(|e| TrainingPilotError::Io {
            path: group_path.display().to_string(),
            reason: e.to_string(),
        })?;

        let mut cmd = Command::new(&self.executable);
        cmd.args(&self.extra_args)
            .arg("--job-spec")
            .arg(&job_path)
            .arg("--group-input")
            .arg(&group_path)
            .arg("--peft-output-dir")
            .arg(&request.peft_output_dir)
            .arg("--resume-output-dir")
            .arg(&request.resume_output_dir)
            .arg("--response-out")
            .arg(&out_path)
            .arg("--step")
            .arg(request.step.to_string())
            .arg("--optimizer-step")
            .arg(request.optimizer_step.to_string())
            .arg("--behavior-policy-version")
            .arg(&request.behavior_policy_version)
            .arg("--post-step-policy-version")
            .arg(&request.post_step_policy_version)
            .arg("--rng-draw-counter")
            .arg(request.rng_draw_counter.to_string())
            .arg("--accepted-groups-so-far")
            .arg(request.accepted_groups_so_far.to_string())
            .arg("--rejected-groups-so-far")
            .arg(request.rejected_groups_so_far.to_string())
            .arg("--flat-reward-groups-so-far")
            .arg(request.flat_reward_groups_so_far.to_string())
            .arg("--consumed-gpu-seconds-so-far")
            .arg(request.consumed_gpu_seconds_so_far.to_string())
            .arg("--consumed-spend-usd-so-far")
            .arg(format!("{:.6}", request.consumed_spend_usd_so_far.max(0.0)))
            .arg("--max-gpu-seconds")
            .arg(request.remaining_gpu_seconds.to_string())
            .arg("--max-spend-usd")
            .arg(format!("{:.6}", request.remaining_spend_usd.max(0.0)));
        if let Some(resume) = &request.resume_from {
            cmd.arg("--resume-peft-dir")
                .arg(&resume.peft_dir)
                .arg("--resume-state-dir")
                .arg(&resume.resume_dir);
        }

        let output = cmd.output().map_err(|e| TrainingPilotError::Io {
            path: self.executable.display().to_string(),
            reason: e.to_string(),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "native inference backend exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let resp_bytes = fs::read(&out_path).map_err(|e| TrainingPilotError::Io {
            path: out_path.display().to_string(),
            reason: e.to_string(),
        })?;
        let resp: NativeStepProcessResponse = serde_json::from_slice(&resp_bytes).map_err(|e| {
            TrainingPilotError::IntegrityViolation(format!(
                "invalid native trainer response JSON: {e}"
            ))
        })?;
        Ok(GroupedStepOutput {
            policy_loss: resp.policy_loss,
            kl_penalty: resp.kl_penalty,
            total_loss: resp.total_loss,
            grad_norm: resp.grad_norm,
            trainable_tokens: resp.trainable_tokens,
            mutated_tensor_keys: resp.mutated_tensor_keys,
            frozen_base_digest_before: resp.frozen_base_digest_before,
            frozen_base_digest_after: resp.frozen_base_digest_after,
            step_gpu_seconds: resp.step_gpu_seconds,
            step_spend_usd: resp.step_spend_usd,
            peft_receipt: resp.peft_receipt,
            resume_receipt: resp.resume_receipt,
            rng_draw_counter_after: resp.rng_draw_counter_after,
        })
    }

    fn evaluate_dev_candidate(
        &self,
        request: &DevEvaluationRequest,
    ) -> Result<DevCandidateEvaluation, TrainingPilotError> {
        Self::require_group_permissions(&request.config)?;
        if request.dev_bundle.split.is_sealed() {
            return Err(TrainingPilotError::SealedFinalSplitForbidden);
        }
        if request.dev_bundle.split != DatasetSplit::Development {
            return Err(TrainingPilotError::InvalidSplitAssignment {
                field: "dev_bundle.split".into(),
                found: request.dev_bundle.split,
            });
        }
        if request.dev_bundle.episodes.is_empty() {
            return Err(TrainingPilotError::InvalidField {
                field: "dev_bundle.episodes".into(),
                reason: "development bundle must contain at least one episode".into(),
            });
        }
        let peft_dir = PathBuf::from(&request.peft_receipt.peft_dir);
        reject_parent_dir_components(&peft_dir, "peft_receipt.peft_dir")?;
        let work_parent = peft_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(work_parent).map_err(|e| TrainingPilotError::Io {
            path: work_parent.display().to_string(),
            reason: e.to_string(),
        })?;
        let job_spec = request.config.to_native_training_job_spec()?;
        let job_path = work_parent.join(format!("step-{}-dev-eval-job.json", request.step));
        let dev_bundle_path =
            work_parent.join(format!("step-{}-dev-eval-bundle.json", request.step));
        let out_path = work_parent.join(format!("step-{}-dev-eval-response.json", request.step));
        remove_stale_file(&out_path)?;

        fs::write(
            &job_path,
            jcs::canonicalize(
                &serde_json::to_value(&job_spec)
                    .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
            )
            .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
        )
        .map_err(|e| TrainingPilotError::Io {
            path: job_path.display().to_string(),
            reason: e.to_string(),
        })?;
        fs::write(
            &dev_bundle_path,
            request
                .dev_bundle
                .canonical_json()
                .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?,
        )
        .map_err(|e| TrainingPilotError::Io {
            path: dev_bundle_path.display().to_string(),
            reason: e.to_string(),
        })?;

        let mut cmd = Command::new(&self.executable);
        cmd.args(&self.extra_args)
            .arg("dev-eval")
            .arg("--job-spec")
            .arg(&job_path)
            .arg("--peft-dir")
            .arg(&peft_dir)
            .arg("--dev-bundle")
            .arg(&dev_bundle_path)
            .arg("--step")
            .arg(request.step.to_string())
            .arg("--output-json")
            .arg(&out_path);

        let output = cmd.output().map_err(|e| TrainingPilotError::Io {
            path: self.executable.display().to_string(),
            reason: e.to_string(),
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(TrainingPilotError::IntegrityViolation(format!(
                "native inference backend dev-eval exited with {}: {}",
                output.status,
                stderr.trim()
            )));
        }
        let resp_bytes = fs::read(&out_path).map_err(|e| TrainingPilotError::Io {
            path: out_path.display().to_string(),
            reason: e.to_string(),
        })?;
        let eval: DevCandidateEvaluation = serde_json::from_slice(&resp_bytes).map_err(|e| {
            TrainingPilotError::IntegrityViolation(format!(
                "invalid native trainer dev-eval response JSON: {e}"
            ))
        })?;
        validate_dev_candidate_evaluation(
            &eval,
            &request.config,
            request.step,
            &request.peft_receipt.adapter_digest,
            &request.dev_bundle,
        )?;
        Ok(eval)
    }
}

// ---------------------------------------------------------------------------
// EvalSupervisor orchestration & durable `eval_evidence` persistence
// ---------------------------------------------------------------------------

impl EvalSupervisor {
    /// Enforce caller & project scope, classify rollout groups into `usable`/`flat`/`invalid`/
    /// `unavailable`, persist the verified [`BaselineProbeReport`] (or refusal audit on refusal)
    /// into `eval_evidence`, and return both the probe report and deterministic GRPO batch.
    #[allow(clippy::too_many_arguments)]
    pub async fn probe_training_pilot_baseline(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
        source_projects: Vec<ProjectId>,
        config: PilotRunConfig,
        expected_policy: PolicyIdentity,
        bundles: Vec<RolloutInterchangeBundle>,
        redactor: Redactor,
    ) -> Result<BaselineProbeAndBatch, EngineTrainingPilotError> {
        self.verify_pilot_scope(
            ctx,
            &owner_project,
            &source_projects,
            &run_id,
            &config.pilot_id,
            &redactor,
            bundle_digests(&bundles),
        )
        .await?;

        let bindings = bundle_digests(&bundles);
        match probe_and_build_grpo_batch(&config, &bundles, &expected_policy, &redactor) {
            Ok(result) => {
                let write_ctx = ctx.clone();
                let persist_owner = owner_project.clone();
                let persist_run = run_id.clone();
                let persist_projects = source_projects.clone();
                let persist_probe = result.probe.clone();
                let persist_redactor = redactor.clone();
                store::write(&self.store, WriteOptions::host_state(), move |tx| {
                    scope::authorize_tx(tx, &write_ctx)?;
                    scope::project_tx(tx, &write_ctx, &persist_owner)?;
                    for p in &persist_projects {
                        scope::project_tx(tx, &write_ctx, p)?;
                    }
                    optimized::verify_imports_tx(tx, &write_ctx, &persist_projects, &bindings)?;
                    training_pilot::persist_pilot_probe(
                        tx,
                        &persist_owner,
                        &persist_run,
                        &persist_projects,
                        &persist_probe,
                        &persist_redactor,
                    )
                })
                .await?;
                Ok(result)
            }
            Err(err) => {
                self.persist_refusal_audit(
                    ctx,
                    &owner_project,
                    &run_id,
                    &config.pilot_id,
                    &source_projects,
                    err.reason_code(),
                    &err.to_string(),
                    &redactor,
                )
                .await?;
                Err(EngineTrainingPilotError::Pilot(err))
            }
        }
    }

    /// Validate a pilot configuration (supporting both `Qwen/Qwen4-35B-A3B` and `Qwen/Qwen3.8-27B`
    /// with the exact same schema) and construct one deterministic GRPO training batch from
    /// recorded rollout fixtures WITHOUT launching a training run or mutating weights (AC1).
    #[allow(clippy::too_many_arguments)]
    pub async fn build_training_pilot_dry_run_batch(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        source_projects: Vec<ProjectId>,
        config: PilotRunConfig,
        expected_policy: PolicyIdentity,
        bundles: Vec<RolloutInterchangeBundle>,
        redactor: Redactor,
    ) -> Result<GrpoTrainingBatch, EngineTrainingPilotError> {
        let digests = bundle_digests(&bundles);
        let auth_ctx = ctx.clone();
        let auth_owner = owner_project.clone();
        let auth_projects = source_projects.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &auth_ctx)?;
            scope::project(snapshot, &auth_ctx, &auth_owner)?;
            for p in &auth_projects {
                scope::project(snapshot, &auth_ctx, p)?;
            }
            super::rollout_capture::optimized::verify_imports(
                snapshot,
                &auth_ctx,
                &auth_projects,
                &digests,
            )
        })
        .await?;
        let res = probe_and_build_grpo_batch(&config, &bundles, &expected_policy, &redactor)?;
        Ok(res.batch)
    }

    /// Execute one bounded Qwen4-35B-A3B (or Qwen3.8-27B) GRPO LoRA pilot end-to-end (AC1–AC3).
    ///
    /// - Refuses `SealedFinal` splits, invalid/exceeded pre-dispatch caps, frozen-target edits,
    ///   unauthorized permissions, secrets, split contamination, or invalid/uncommitted/mismatched
    ///   resume state before dispatching any step (persisting ONLY a sanitized refusal audit).
    /// - Stops cleanly with zero weight mutations and no bogus checkpoint when zero usable groups
    ///   exist, recording exact rejection counts (`flat`, `invalid`, `unavailable` + reason codes)
    ///   and explicit `missing_acceptance_evidence`.
    /// - Executes bounded grouped updates, verifies frozen-base invariance and target-only tensor
    ///   mutations, evaluates candidates strictly on `DatasetSplit::Development`, exports a clean
    ///   PEFT 0.22 checkpoint (`adapter_config.json` + `adapter_model.safetensors` ONLY), writes a
    ///   complete provenance manifest, and persists probe, receipt, and provenance into
    ///   `eval_evidence`.
    pub async fn run_bounded_training_pilot(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        request: BoundedPilotRequest,
        backend: Arc<dyn TrainingPilotBackend>,
        redactor: Redactor,
    ) -> Result<BoundedPilotExecution, EngineTrainingPilotError> {
        let bindings = bundle_digests(
            request
                .train_bundles
                .iter()
                .chain(std::iter::once(&request.dev_bundle)),
        );
        let guarded = self
            .verify_pilot_scope(
                ctx,
                &owner_project,
                &request.source_projects,
                &request.run_id,
                &request.config.pilot_id,
                &redactor,
                bindings.clone(),
            )
            .await?;
        let mut exec_request = request.clone();
        let exec_redactor = redactor.clone();
        let store = self.store.clone();
        let actor = ctx.clone();
        let owner = owner_project.clone();
        let input_bindings = bindings.clone();
        let run_result = tokio::task::spawn_blocking(move || {
            let destination = exec_request.artifact_root.clone();
            let stage = if guarded {
                Some(PilotStage::new(&destination)?)
            } else {
                None
            };
            if let Some(staged) = &stage {
                exec_request.artifact_root = staged.root.clone();
            }
            let check = || {
                devworks_core::ports::storage::read_snapshot(&*store, &Default::default(), |s| {
                    scope::authorize(s, &actor)?;
                    scope::project(s, &actor, &owner)?;
                    for p in &exec_request.source_projects {
                        scope::project(s, &actor, p)?;
                    }
                    optimized::verify_imports(
                        s,
                        &actor,
                        &exec_request.source_projects,
                        &input_bindings,
                    )
                    .map(|_| ())
                })
                .map_err(|_| {
                    TrainingPilotError::UnauthorizedPermissions(
                        "pilot source authorization changed".into(),
                    )
                })
            };
            let result = Self::execute_pilot_inner(
                &exec_request,
                backend.as_ref(),
                &exec_redactor,
                &destination,
                &check,
            )?;
            Ok::<_, TrainingPilotError>((result, stage))
        })
        .await
        .map_err(|e| {
            EngineTrainingPilotError::Backend(format!("blocking pilot execution task failed: {e}"))
        })?;
        match run_result {
            Ok((execution, stage)) => {
                let write_ctx = ctx.clone();
                let persist_owner = owner_project.clone();
                let persist_run = request.run_id.clone();
                let persist_projects = request.source_projects.clone();
                let persist_probe = execution.probe.clone();
                let persist_receipt = execution.receipt.clone();
                let persist_prov = execution.provenance.clone();
                let persist_redactor = redactor.clone();
                store::write_then(
                    &self.store,
                    WriteOptions::host_state(),
                    move |tx| {
                        scope::authorize_tx(tx, &write_ctx)?;
                        scope::project_tx(tx, &write_ctx, &persist_owner)?;
                        for p in &persist_projects {
                            scope::project_tx(tx, &write_ctx, p)?;
                        }
                        optimized::verify_imports_tx(tx, &write_ctx, &persist_projects, &bindings)?;
                        training_pilot::persist_pilot_probe(
                            tx,
                            &persist_owner,
                            &persist_run,
                            &persist_projects,
                            &persist_probe,
                            &persist_redactor,
                        )?;
                        training_pilot::persist_pilot_receipt(
                            tx,
                            &persist_owner,
                            &persist_run,
                            &persist_projects,
                            &persist_receipt,
                            &persist_redactor,
                        )?;
                        training_pilot::persist_pilot_provenance(
                            tx,
                            &persist_owner,
                            &persist_run,
                            &persist_projects,
                            &persist_prov,
                            &persist_redactor,
                        )?;
                        stage.map(|s| s.publish(&persist_prov)).transpose()
                    },
                    |guard| {
                        if let Some(guard) = guard {
                            guard.commit();
                        }
                    },
                )
                .await?;
                Ok(execution)
            }
            Err(err) => {
                self.persist_refusal_audit(
                    ctx,
                    &owner_project,
                    &request.run_id,
                    &request.config.pilot_id,
                    &request.source_projects,
                    err.reason_code(),
                    &err.to_string(),
                    &redactor,
                )
                .await?;
                Err(EngineTrainingPilotError::Pilot(err))
            }
        }
    }

    fn execute_pilot_inner(
        request: &BoundedPilotRequest,
        backend: &dyn TrainingPilotBackend,
        redactor: &Redactor,
        destination: &Path,
        check: &dyn Fn() -> Result<(), TrainingPilotError>,
    ) -> Result<BoundedPilotExecution, TrainingPilotError> {
        let config = &request.config;
        config.validate(redactor)?;

        // Fail closed on dev bundle split (`SealedFinal` forbidden; must be `Development`),
        // permissions, integrity, and redaction BEFORE any baseline probe or dispatch.
        validate_dev_bundle(config, &request.dev_bundle, redactor)?;

        // Fail closed on train/dev case or lineage overlap (split contamination).
        check_train_dev_disjoint(&request.train_bundles, &request.dev_bundle)?;

        // Validate committed resume state and policy-version parity BEFORE dispatch.
        check()?;
        let validated_resume = match &request.resume_from {
            Some(resume_paths) => {
                if let Some(explicit_pv) = &resume_paths.expected_policy_version
                    && explicit_pv != &request.expected_policy.policy_version
                {
                    return Err(TrainingPilotError::ResumeIdentityConflict {
                        field: "expected_policy_version".into(),
                        expected: request.expected_policy.policy_version.clone(),
                        found: explicit_pv.clone(),
                    });
                }
                let effective_expected_pv = resume_paths
                    .expected_policy_version
                    .as_deref()
                    .or(Some(request.expected_policy.policy_version.as_str()));
                let validated = read_and_validate_committed_resume(
                    &resume_paths.resume_dir,
                    &resume_paths.peft_dir,
                    config,
                    resume_paths.expected_checkpoint_digest.as_deref(),
                    effective_expected_pv,
                )?;
                Some(validated)
            }
            None => {
                if request.expected_policy.policy_version != config.initial_policy_version {
                    return Err(TrainingPilotError::InvalidField {
                        field: "expected_policy.policy_version".into(),
                        reason: format!(
                            "fresh pilot run expected_policy.policy_version `{}` != config.initial_policy_version `{}`",
                            request.expected_policy.policy_version, config.initial_policy_version
                        ),
                    });
                }
                None
            }
        };

        let starting_step = validated_resume.as_ref().map_or(0, |r| r.state.step);
        let starting_opt_step = validated_resume
            .as_ref()
            .map_or(0, |r| r.state.optimizer_step);
        let starting_consumed_gpu_seconds = validated_resume
            .as_ref()
            .map_or(0, |r| r.state.consumed_gpu_seconds);
        let starting_consumed_spend_usd = validated_resume
            .as_ref()
            .map_or(0.0, |r| r.state.consumed_spend_usd);
        let active_policy_version = validated_resume.as_ref().map_or_else(
            || request.expected_policy.policy_version.clone(),
            |r| r.state.policy_version.clone(),
        );
        let mut rng_draw_counter = validated_resume
            .as_ref()
            .map_or(0, |r| r.state.rng_state.draw_counter);
        let mut accepted_groups_so_far = validated_resume
            .as_ref()
            .map_or(0, |r| r.policy_state.accepted_groups);
        let resumed_from_checkpoint_digest = validated_resume
            .as_ref()
            .map(|r| r.manifest.checkpoint_digest.clone());

        // Check pre-dispatch caps BEFORE any step dispatch using restored cumulative usage.
        config.caps.check_pre_dispatch(
            starting_step,
            starting_consumed_gpu_seconds,
            starting_consumed_spend_usd,
        )?;

        // Run baseline probe & build deterministic GRPO batch from usable groups.
        let mut expected_policy = request.expected_policy.clone();
        expected_policy.policy_version = active_policy_version.clone();
        let probe_and_batch =
            probe_and_build_grpo_batch(config, &request.train_bundles, &expected_policy, redactor)?;
        let probe = probe_and_batch.probe;
        let batch = probe_and_batch.batch;

        let frozen_before = backend.frozen_base_digest()?;
        fs::create_dir_all(&request.artifact_root).map_err(|e| TrainingPilotError::Io {
            path: request.artifact_root.display().to_string(),
            reason: e.to_string(),
        })?;

        let (task_prov, data_prov, rights_prov) = collect_provenance_sections(
            config,
            &request.train_bundles,
            &request.dev_bundle,
            &batch,
        );

        // AC3: Zero eligible (`usable`) groups -> stop cleanly with zero weight mutation and
        // no bogus checkpoint, recording exact rejection counts and missing acceptance evidence.
        if probe.counts.usable == 0 {
            let frozen_after = backend.frozen_base_digest()?;
            if frozen_after != frozen_before {
                return Err(TrainingPilotError::FrozenBaseMutated {
                    before: frozen_before,
                    after: frozen_after,
                });
            }
            let status = PilotRunStatus::StoppedNoEligibleGroups;
            let mut provenance = PilotProvenanceManifest {
                schema_version: TRAINING_PILOT_PROVENANCE_SCHEMA_VERSION.to_owned(),
                provenance_digest: String::new(),
                pilot_id: config.pilot_id.clone(),
                status: status.clone(),
                model: ModelProvenance {
                    base: config.base.canonical()?,
                    frozen_base_digest_before: frozen_before,
                    frozen_base_digest_after: frozen_after,
                    frozen_base_unchanged: true,
                    adapter_mutated: false,
                    adapter_target_modules: config.lora.normalized().target_modules,
                    frozen_module_families: config.frozen_module_families.clone(),
                    selected_peft_receipt: None,
                },
                tokenizer: config.template.clone(),
                task: task_prov,
                data: data_prov,
                training: TrainingProvenance {
                    job_identity_digest: probe.job_identity_digest.clone(),
                    toolchain: config.toolchain.clone(),
                    optimizer: config.optimizer.clone(),
                    sampler: config.sampler.clone(),
                    grouping: config.grouping.clone(),
                    grpo: config.grpo.clone(),
                    seed: config.seed,
                    caps: config.caps.clone(),
                    consumed_gpu_seconds: starting_consumed_gpu_seconds,
                    consumed_spend_usd: starting_consumed_spend_usd,
                    steps_completed: starting_step,
                    step_ledger: Vec::new(),
                    dev_evaluations: Vec::new(),
                    selected_candidate_step: None,
                    resumed_from_checkpoint_digest,
                    final_resume_receipt: None,
                },
                rights: rights_prov,
            };
            provenance.provenance_digest = provenance.compute_digest()?;
            let provenance_path = request.artifact_root.join("provenance_manifest.json");
            check()?;
            write_provenance_file(&provenance_path, &provenance, redactor)?;

            let mut receipt = PilotRunReceipt {
                schema_version: TRAINING_PILOT_RECEIPT_SCHEMA_VERSION.to_owned(),
                receipt_digest: String::new(),
                pilot_id: config.pilot_id.clone(),
                job_identity_digest: probe.job_identity_digest.clone(),
                status,
                base_family: config.base.family,
                base_model_repo: config.base.repo_id.clone(),
                base_model_revision: config.base.revision.clone(),
                probe_digest: probe.probe_digest.clone(),
                provenance_digest: provenance.provenance_digest.clone(),
                baseline_counts: probe.counts,
                rejection_breakdown: probe.rejection_breakdown.clone(),
                missing_acceptance_evidence: probe.missing_acceptance_evidence.clone(),
                steps_completed: starting_step,
                consumed_gpu_seconds: starting_consumed_gpu_seconds,
                consumed_spend_usd: starting_consumed_spend_usd,
                adapter_mutated: false,
                frozen_base_unchanged: true,
                selected_peft_receipt: None,
                final_resume_receipt: None,
            };
            receipt.receipt_digest = receipt.compute_digest()?;

            return Ok(BoundedPilotExecution {
                probe,
                receipt,
                provenance,
                selected_peft_dir: None,
                provenance_manifest_path: destination.join("provenance_manifest.json"),
            });
        }

        // AC2: Execute bounded grouped updates, enforcing caps before every step, verifying
        // frozen-base invariance, target-only adapter mutation, atomic committed resume, and
        // dev-split candidate evaluation.
        let allowed_targets = config.lora.normalized().target_modules;
        let mut step_ledger = Vec::new();
        let mut dev_evaluations = Vec::new();
        let mut consumed_gpu_seconds = starting_consumed_gpu_seconds;
        let mut consumed_spend_usd = starting_consumed_spend_usd;
        let mut current_step = starting_step;
        let mut current_opt_step = starting_opt_step;
        let mut current_resume = request.resume_from.clone();
        let mut final_resume_receipt: Option<CommittedResumeReceipt> = None;
        let mut cap_stop: Option<(String, String)> = None;

        for group in &batch.groups {
            if let Err(TrainingPilotError::PreDispatchCapExceeded { cap, reason }) = config
                .caps
                .check_pre_dispatch(current_step, consumed_gpu_seconds, consumed_spend_usd)
            {
                cap_stop = Some((cap, reason));
                break;
            }
            let next_step = current_step.saturating_add(1);
            let next_opt_step = current_opt_step.saturating_add(1);
            let post_step_policy_version = format!(
                "{}-step-{next_opt_step}",
                config.initial_policy_version.trim()
            );
            let peft_dir = request
                .artifact_root
                .join("candidates")
                .join(format!("step-{next_step:04}"))
                .join("peft");
            let resume_dir = request
                .artifact_root
                .join("resume")
                .join(format!("step-{next_step:04}"));
            ensure_disjoint_artifact_dirs(&peft_dir, &resume_dir)?;

            let remaining_gpu_seconds = config
                .caps
                .max_gpu_seconds
                .saturating_sub(consumed_gpu_seconds);
            let remaining_spend_usd = (config.caps.max_spend_usd - consumed_spend_usd).max(0.0);

            check()?;
            let step_output = backend.execute_grouped_step(&GroupedStepRequest {
                config: config.clone(),
                step: next_step,
                optimizer_step: next_opt_step,
                behavior_policy_version: group.policy.policy_version.clone(),
                post_step_policy_version: post_step_policy_version.clone(),
                group: group.clone(),
                peft_output_dir: peft_dir.clone(),
                resume_output_dir: resume_dir.clone(),
                resume_from: current_resume.clone(),
                accepted_groups_so_far,
                rejected_groups_so_far: probe
                    .counts
                    .invalid
                    .saturating_add(probe.counts.unavailable),
                flat_reward_groups_so_far: probe.counts.flat,
                rng_draw_counter,
                consumed_gpu_seconds_so_far: consumed_gpu_seconds,
                consumed_spend_usd_so_far: consumed_spend_usd,
                remaining_gpu_seconds,
                remaining_spend_usd,
            });
            check()?;
            let step_output = step_output?;

            // Validate backend-reported numeric outputs before trusting them.
            if !step_output.policy_loss.is_finite()
                || !step_output.kl_penalty.is_finite()
                || step_output.kl_penalty < 0.0
                || !step_output.total_loss.is_finite()
                || !step_output.grad_norm.is_finite()
                || step_output.grad_norm < 0.0
                || !step_output.step_spend_usd.is_finite()
                || step_output.step_spend_usd < 0.0
                || step_output.trainable_tokens == 0
            {
                return Err(TrainingPilotError::IntegrityViolation(format!(
                    "step {next_step} returned invalid backend metrics (policy_loss={}, kl_penalty={}, total_loss={}, grad_norm={}, step_spend_usd={}, trainable_tokens={})",
                    step_output.policy_loss,
                    step_output.kl_penalty,
                    step_output.total_loss,
                    step_output.grad_norm,
                    step_output.step_spend_usd,
                    step_output.trainable_tokens,
                )));
            }

            // Enforce frozen-base immutability.
            if step_output.frozen_base_digest_before != frozen_before
                || step_output.frozen_base_digest_after != frozen_before
            {
                return Err(TrainingPilotError::FrozenBaseMutated {
                    before: frozen_before,
                    after: step_output.frozen_base_digest_after,
                });
            }
            // Enforce that ONLY intended adapter tensors mutated (and at least one did).
            if step_output.mutated_tensor_keys.is_empty() {
                return Err(TrainingPilotError::IntegrityViolation(format!(
                    "usable GRPO step {next_step} produced zero adapter tensor mutations"
                )));
            }
            for key in &step_output.mutated_tensor_keys {
                verify_single_adapter_tensor_key(config.base.family, &allowed_targets, key)?;
            }

            // Independently verify the exported PEFT directory is clean (ONLY adapter_config.json +
            // adapter_model.safetensors, zero optimizer state, matching adapter_digest).
            let mut verified_peft = verify_peft_checkpoint_dir(
                &peft_dir,
                &config.base,
                &config.lora,
                Some(&step_output.peft_receipt),
            )?;

            // Independently verify the committed resume bundle is atomic and consistent.
            let verified_resume = read_and_validate_committed_resume(
                &resume_dir,
                &peft_dir,
                config,
                Some(&step_output.resume_receipt.checkpoint_digest),
                Some(&post_step_policy_version),
            )?;
            if verified_resume.state.step != next_step {
                return Err(TrainingPilotError::ResumeIdentityConflict {
                    field: "step".into(),
                    expected: next_step.to_string(),
                    found: verified_resume.state.step.to_string(),
                });
            }
            if verified_resume.state.optimizer_step != next_opt_step {
                return Err(TrainingPilotError::ResumeIdentityConflict {
                    field: "optimizer_step".into(),
                    expected: next_opt_step.to_string(),
                    found: verified_resume.state.optimizer_step.to_string(),
                });
            }
            let expected_cumulative_gpu_seconds =
                consumed_gpu_seconds.saturating_add(step_output.step_gpu_seconds);
            if verified_resume.state.consumed_gpu_seconds != expected_cumulative_gpu_seconds {
                return Err(TrainingPilotError::ResumeIdentityConflict {
                    field: "consumed_gpu_seconds".into(),
                    expected: expected_cumulative_gpu_seconds.to_string(),
                    found: verified_resume.state.consumed_gpu_seconds.to_string(),
                });
            }
            let expected_cumulative_spend_usd = consumed_spend_usd + step_output.step_spend_usd;
            let spend_tol = 1e-6 * (1.0 + expected_cumulative_spend_usd.abs());
            if (verified_resume.state.consumed_spend_usd - expected_cumulative_spend_usd).abs()
                > spend_tol
            {
                return Err(TrainingPilotError::ResumeIdentityConflict {
                    field: "consumed_spend_usd".into(),
                    expected: format!("{expected_cumulative_spend_usd:.6}"),
                    found: format!("{:.6}", verified_resume.state.consumed_spend_usd),
                });
            }
            // Derive persisted CommittedResumeReceipt strictly from verified on-disk state.
            let mut verified_resume_receipt = CommittedResumeReceipt {
                resume_dir: verified_resume.resume_dir.display().to_string(),
                checkpoint_digest: verified_resume.manifest.checkpoint_digest.clone(),
                job_identity_digest: verified_resume.state.job_identity_digest.clone(),
                adapter_digest: verified_peft.adapter_digest.clone(),
                step: verified_resume.state.step,
                optimizer_step: verified_resume.state.optimizer_step,
            };

            // Evaluate candidate strictly on the `development` split (never `sealed_final`).
            check()?;
            let dev_eval = backend.evaluate_dev_candidate(&DevEvaluationRequest {
                config: config.clone(),
                step: next_step,
                peft_receipt: verified_peft.clone(),
                dev_bundle: request.dev_bundle.clone(),
            })?;
            validate_dev_candidate_evaluation(
                &dev_eval,
                config,
                next_step,
                &verified_peft.adapter_digest,
                &request.dev_bundle,
            )?;

            consumed_gpu_seconds =
                consumed_gpu_seconds.saturating_add(step_output.step_gpu_seconds);
            consumed_spend_usd += step_output.step_spend_usd;
            current_step = next_step;
            current_opt_step = next_opt_step;
            accepted_groups_so_far = accepted_groups_so_far.saturating_add(1);
            rng_draw_counter = step_output.rng_draw_counter_after;
            check()?;
            let step_dir = format!("step-{next_step:04}");
            verified_peft.peft_dir = destination
                .join("candidates")
                .join(&step_dir)
                .join("peft")
                .display()
                .to_string();
            verified_resume_receipt.resume_dir = destination
                .join("resume")
                .join(step_dir)
                .display()
                .to_string();
            final_resume_receipt = Some(verified_resume_receipt.clone());
            current_resume = Some(ResumeArtifactPaths {
                peft_dir: peft_dir.clone(),
                resume_dir: resume_dir.clone(),
                expected_checkpoint_digest: Some(verified_resume.manifest.checkpoint_digest),
                expected_policy_version: Some(post_step_policy_version.clone()),
            });

            step_ledger.push(PilotStepRecord {
                step: next_step,
                optimizer_step: next_opt_step,
                group_id: group.group_id.clone(),
                episode_ids: group
                    .episodes
                    .iter()
                    .map(|e| e.episode_id.clone())
                    .collect(),
                behavior_policy_version: group.policy.policy_version.clone(),
                post_step_policy_version,
                mean_reward: group.mean_reward,
                std_reward: group.std_reward,
                policy_loss: step_output.policy_loss,
                kl_penalty: step_output.kl_penalty,
                total_loss: step_output.total_loss,
                grad_norm: step_output.grad_norm,
                trainable_tokens: step_output.trainable_tokens,
                mutated_tensor_keys: step_output.mutated_tensor_keys,
                frozen_base_digest_before: step_output.frozen_base_digest_before,
                frozen_base_digest_after: step_output.frozen_base_digest_after,
                step_gpu_seconds: step_output.step_gpu_seconds,
                step_spend_usd: step_output.step_spend_usd,
                peft_receipt: verified_peft,
                resume_receipt: verified_resume_receipt,
            });
            dev_evaluations.push(dev_eval);

            // Detect post-step GPU/spend cap breach accurately even on the final group.
            if consumed_gpu_seconds > config.caps.max_gpu_seconds {
                cap_stop = Some((
                    "max_gpu_seconds".into(),
                    format!(
                        "consumed_gpu_seconds ({consumed_gpu_seconds}s) exceeded max_gpu_seconds ({}s)",
                        config.caps.max_gpu_seconds
                    ),
                ));
                break;
            }
            if consumed_spend_usd > config.caps.max_spend_usd {
                cap_stop = Some((
                    "max_spend_usd".into(),
                    format!(
                        "consumed_spend_usd (${consumed_spend_usd:.4}) exceeded max_spend_usd (${:.4})",
                        config.caps.max_spend_usd
                    ),
                ));
                break;
            }
        }

        let frozen_after = backend.frozen_base_digest()?;
        if frozen_after != frozen_before {
            return Err(TrainingPilotError::FrozenBaseMutated {
                before: frozen_before,
                after: frozen_after,
            });
        }

        // Select best candidate checkpoint on the development split (highest mean_dev_score,
        // tie-breaking by pass_rate then lowest step).
        let best_eval = select_best_dev_candidate(&dev_evaluations);
        let (selected_candidate_step, selected_peft_dir, selected_peft_receipt) =
            if let Some(best) = best_eval {
                let best_step_rec = step_ledger
                    .iter()
                    .find(|s| s.step == best.step)
                    .ok_or_else(|| {
                        TrainingPilotError::IntegrityViolation(format!(
                            "selected dev candidate step {} not found in step_ledger",
                            best.step
                        ))
                    })?;
                check()?;
                let src_dir = request
                    .artifact_root
                    .join("candidates")
                    .join(format!("step-{:04}", best.step))
                    .join("peft");
                let dst_dir = request.artifact_root.join("selected_peft");
                copy_verified_peft_dir(&src_dir, &dst_dir)?;
                let mut verified_selected = verify_peft_checkpoint_dir(
                    &dst_dir,
                    &config.base,
                    &config.lora,
                    Some(&best_step_rec.peft_receipt),
                )?;
                let published = destination.join("selected_peft");
                verified_selected.peft_dir = published.display().to_string();
                (Some(best.step), Some(published), Some(verified_selected))
            } else {
                (None, None, None)
            };

        let status = match cap_stop {
            Some((cap, reason)) => PilotRunStatus::StoppedCapExhausted { cap, reason },
            None => PilotRunStatus::CompletedWithCheckpoint,
        };
        let adapter_mutated = !step_ledger.is_empty();

        let mut provenance = PilotProvenanceManifest {
            schema_version: TRAINING_PILOT_PROVENANCE_SCHEMA_VERSION.to_owned(),
            provenance_digest: String::new(),
            pilot_id: config.pilot_id.clone(),
            status: status.clone(),
            model: ModelProvenance {
                base: config.base.canonical()?,
                frozen_base_digest_before: frozen_before,
                frozen_base_digest_after: frozen_after,
                frozen_base_unchanged: true,
                adapter_mutated,
                adapter_target_modules: allowed_targets,
                frozen_module_families: config.frozen_module_families.clone(),
                selected_peft_receipt: selected_peft_receipt.clone(),
            },
            tokenizer: config.template.clone(),
            task: task_prov,
            data: data_prov,
            training: TrainingProvenance {
                job_identity_digest: probe.job_identity_digest.clone(),
                toolchain: config.toolchain.clone(),
                optimizer: config.optimizer.clone(),
                sampler: config.sampler.clone(),
                grouping: config.grouping.clone(),
                grpo: config.grpo.clone(),
                seed: config.seed,
                caps: config.caps.clone(),
                consumed_gpu_seconds,
                consumed_spend_usd,
                steps_completed: current_step,
                step_ledger,
                dev_evaluations,
                selected_candidate_step,
                resumed_from_checkpoint_digest,
                final_resume_receipt: final_resume_receipt.clone(),
            },
            rights: rights_prov,
        };
        provenance.provenance_digest = provenance.compute_digest()?;
        let provenance_path = request.artifact_root.join("provenance_manifest.json");
        check()?;
        write_provenance_file(&provenance_path, &provenance, redactor)?;

        let mut receipt = PilotRunReceipt {
            schema_version: TRAINING_PILOT_RECEIPT_SCHEMA_VERSION.to_owned(),
            receipt_digest: String::new(),
            pilot_id: config.pilot_id.clone(),
            job_identity_digest: probe.job_identity_digest.clone(),
            status,
            base_family: config.base.family,
            base_model_repo: config.base.repo_id.clone(),
            base_model_revision: config.base.revision.clone(),
            probe_digest: probe.probe_digest.clone(),
            provenance_digest: provenance.provenance_digest.clone(),
            baseline_counts: probe.counts,
            rejection_breakdown: probe.rejection_breakdown.clone(),
            missing_acceptance_evidence: probe.missing_acceptance_evidence.clone(),
            steps_completed: current_step,
            consumed_gpu_seconds,
            consumed_spend_usd,
            adapter_mutated,
            frozen_base_unchanged: true,
            selected_peft_receipt,
            final_resume_receipt,
        };
        receipt.receipt_digest = receipt.compute_digest()?;

        Ok(BoundedPilotExecution {
            probe,
            receipt,
            provenance,
            selected_peft_dir,
            provenance_manifest_path: destination.join("provenance_manifest.json"),
        })
    }

    pub async fn load_training_pilot_probe(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
    ) -> Result<Option<BaselineProbeReport>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) =
                training_pilot::load_pilot_probe(snapshot.evals(), &owner_project, &run_id)?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec.probe))
        })
        .await
    }

    pub async fn load_training_pilot_receipt(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
    ) -> Result<Option<PilotRunReceipt>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) =
                training_pilot::load_pilot_receipt(snapshot.evals(), &owner_project, &run_id)?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec.receipt))
        })
        .await
    }

    pub async fn load_training_pilot_provenance(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
    ) -> Result<Option<PilotProvenanceManifest>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(rec) =
                training_pilot::load_pilot_provenance(snapshot.evals(), &owner_project, &run_id)?
            else {
                return Ok(None);
            };
            for p in &rec.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(rec.provenance))
        })
        .await
    }

    pub async fn load_training_pilot_refusal(
        &self,
        ctx: &InvocationContext,
        owner_project: ProjectId,
        run_id: Id,
        audit_digest: Digest,
    ) -> Result<Option<PilotRefusalAudit>, StorageError> {
        let ctx = ctx.clone();
        store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &ctx)?;
            scope::project(snapshot, &ctx, &owner_project)?;
            let Some(audit) = training_pilot::load_pilot_refusal(
                snapshot.evals(),
                &owner_project,
                &run_id,
                &audit_digest,
            )?
            else {
                return Ok(None);
            };
            for p in &audit.source_projects {
                scope::project(snapshot, &ctx, p)?;
            }
            Ok(Some(audit))
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn verify_pilot_scope(
        &self,
        ctx: &InvocationContext,
        owner_project: &ProjectId,
        source_projects: &[ProjectId],
        run_id: &Id,
        pilot_id: &str,
        redactor: &Redactor,
        digests: Vec<ImportBinding>,
    ) -> Result<bool, EngineTrainingPilotError> {
        if source_projects.is_empty() {
            return Err(EngineTrainingPilotError::Pilot(
                TrainingPilotError::MissingRequiredField("source_projects".into()),
            ));
        }
        let auth_ctx = ctx.clone();
        let auth_owner = owner_project.clone();
        let check_projects = source_projects.to_vec();
        let granted = store::read(&self.store, move |snapshot| {
            scope::authorize(snapshot, &auth_ctx)?;
            scope::project(snapshot, &auth_ctx, &auth_owner)?;
            for p in &check_projects {
                match scope::project(snapshot, &auth_ctx, p) {
                    Ok(()) => {}
                    Err(StorageError::ScopeDenied) => return Ok(None),
                    Err(other) => return Err(other),
                }
            }
            let guarded =
                optimized::verify_imports(snapshot, &auth_ctx, &check_projects, &digests)?;
            Ok(Some(guarded))
        })
        .await?;

        if let Some(guarded) = granted {
            return Ok(guarded);
        }
        self.persist_refusal_audit(
            ctx,
            owner_project,
            run_id,
            pilot_id,
            source_projects,
            "source_project_denied",
            "one or more training pilot source projects are denied or archived",
            redactor,
        )
        .await?;
        Err(EngineTrainingPilotError::Storage(StorageError::ScopeDenied))
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_refusal_audit(
        &self,
        ctx: &InvocationContext,
        owner_project: &ProjectId,
        run_id: &Id,
        pilot_id: &str,
        source_projects: &[ProjectId],
        reason_code: &str,
        reason_summary: &str,
        redactor: &Redactor,
    ) -> Result<(), EngineTrainingPilotError> {
        let audit = PilotRefusalAudit::build(
            run_id.clone(),
            pilot_id,
            source_projects.to_vec(),
            reason_code,
            reason_summary,
            redactor,
        )?;
        let write_ctx = ctx.clone();
        let persist_owner = owner_project.clone();
        let persist_redactor = redactor.clone();
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            scope::authorize_tx(tx, &write_ctx)?;
            scope::project_tx(tx, &write_ctx, &persist_owner)?;
            training_pilot::persist_pilot_refusal(tx, &persist_owner, &audit, &persist_redactor)?;
            Ok(())
        })
        .await?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn bundle_digests<'a>(
    bundles: impl IntoIterator<Item = &'a RolloutInterchangeBundle>,
) -> Vec<ImportBinding> {
    bundles.into_iter().map(ImportBinding::from).collect()
}

fn validate_dev_bundle(
    config: &PilotRunConfig,
    dev_bundle: &RolloutInterchangeBundle,
    redactor: &Redactor,
) -> Result<(), TrainingPilotError> {
    if dev_bundle.schema_version != training_pilot::ROLLOUT_INTERCHANGE_SCHEMA_VERSION {
        return Err(TrainingPilotError::UnsupportedSchemaVersion {
            expected: training_pilot::ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
            found: dev_bundle.schema_version.clone(),
        });
    }
    if dev_bundle.split.is_sealed() {
        return Err(TrainingPilotError::SealedFinalSplitForbidden);
    }
    if dev_bundle.split != DatasetSplit::Development {
        return Err(TrainingPilotError::InvalidSplitAssignment {
            field: "dev_bundle.split".into(),
            found: dev_bundle.split,
        });
    }
    validate_rollout_bundle(dev_bundle, redactor).map_err(|err| match err {
        RolloutCaptureError::UnsupportedSchemaVersion(found) => {
            TrainingPilotError::UnsupportedSchemaVersion {
                expected: training_pilot::ROLLOUT_INTERCHANGE_SCHEMA_VERSION.to_owned(),
                found,
            }
        }
        RolloutCaptureError::SealedSplitForbidden => TrainingPilotError::SealedFinalSplitForbidden,
        RolloutCaptureError::UnauthorizedPermissions(reason) => {
            TrainingPilotError::UnauthorizedPermissions(reason)
        }
        RolloutCaptureError::SecretDetected => TrainingPilotError::SecretDetected,
        RolloutCaptureError::CanonicalizationFailed(msg) => {
            TrainingPilotError::CanonicalizationFailed(msg)
        }
        RolloutCaptureError::MissingRequiredField(field) => {
            TrainingPilotError::MissingRequiredField(field)
        }
        RolloutCaptureError::InvalidDigest(val) => TrainingPilotError::InvalidDigest {
            field: "dev_bundle".into(),
            value: val,
        },
        RolloutCaptureError::FixtureDigestMismatch { .. }
        | RolloutCaptureError::IntegrityViolation(_) => {
            TrainingPilotError::IntegrityViolation(err.to_string())
        }
        other => TrainingPilotError::InvalidField {
            field: "dev_bundle".into(),
            reason: other.to_string(),
        },
    })?;
    if dev_bundle.dataset_manifest_digest != config.dev_dataset_manifest_digest {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_bundle dataset_manifest_digest `{}` != config dev_dataset_manifest_digest `{}`",
            dev_bundle.dataset_manifest_digest, config.dev_dataset_manifest_digest
        )));
    }
    Ok(())
}

fn validate_dev_candidate_evaluation(
    eval: &DevCandidateEvaluation,
    config: &PilotRunConfig,
    expected_step: u32,
    expected_adapter_digest: &str,
    dev_bundle: &RolloutInterchangeBundle,
) -> Result<(), TrainingPilotError> {
    if eval.split.is_sealed() {
        return Err(TrainingPilotError::SealedFinalSplitForbidden);
    }
    if eval.split != DatasetSplit::Development {
        return Err(TrainingPilotError::InvalidSplitAssignment {
            field: "dev_evaluation.split".into(),
            found: eval.split,
        });
    }
    if eval.step != expected_step {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.step ({}) != expected step ({expected_step})",
            eval.step
        )));
    }
    if eval.adapter_digest != expected_adapter_digest {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.adapter_digest `{}` != verified PEFT adapter_digest `{expected_adapter_digest}`",
            eval.adapter_digest
        )));
    }
    if eval.dev_dataset_manifest_digest != config.dev_dataset_manifest_digest {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.dev_dataset_manifest_digest `{}` != config `{}`",
            eval.dev_dataset_manifest_digest, config.dev_dataset_manifest_digest
        )));
    }
    if eval.dev_bundle_fixture_digest != dev_bundle.fixture_digest {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.dev_bundle_fixture_digest `{}` != dev_bundle `{}`",
            eval.dev_bundle_fixture_digest, dev_bundle.fixture_digest
        )));
    }
    if eval.evaluated_episodes == 0 {
        return Err(TrainingPilotError::IntegrityViolation(
            "dev_evaluation.evaluated_episodes must be > 0".into(),
        ));
    }
    if !eval.mean_dev_score.is_finite() {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.mean_dev_score ({}) must be finite",
            eval.mean_dev_score
        )));
    }
    if !eval.pass_rate.is_finite() || !(0.0..=1.0).contains(&eval.pass_rate) {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.pass_rate ({}) must be finite and in [0.0, 1.0]",
            eval.pass_rate
        )));
    }
    if !is_valid_digest_ref(&eval.evaluation_digest) {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.evaluation_digest `{}` is not a valid sha256 digest ref",
            eval.evaluation_digest
        )));
    }
    let expected_payload = json!({
        "step": eval.step,
        "split": eval.split,
        "dev_dataset_manifest_digest": eval.dev_dataset_manifest_digest,
        "dev_bundle_fixture_digest": eval.dev_bundle_fixture_digest,
        "adapter_digest": eval.adapter_digest,
        "mean_dev_score": eval.mean_dev_score,
        "pass_rate": eval.pass_rate,
        "evaluated_episodes": eval.evaluated_episodes,
    });
    let expected_hex = canonical_digest(&expected_payload)
        .map_err(|e| TrainingPilotError::CanonicalizationFailed(e.to_string()))?;
    let expected_digest = format!("sha256:{expected_hex}");
    if eval.evaluation_digest != expected_digest {
        return Err(TrainingPilotError::IntegrityViolation(format!(
            "dev_evaluation.evaluation_digest `{}` != computed `{expected_digest}`",
            eval.evaluation_digest
        )));
    }
    Ok(())
}

fn check_train_dev_disjoint(
    train_bundles: &[RolloutInterchangeBundle],
    dev_bundle: &RolloutInterchangeBundle,
) -> Result<(), TrainingPilotError> {
    let mut train_cases = BTreeSet::new();
    let mut train_lineages = BTreeSet::new();
    for b in train_bundles {
        if b.fixture_digest == dev_bundle.fixture_digest {
            return Err(TrainingPilotError::SplitContamination(format!(
                "training and development bundles share fixture_digest `{}`",
                dev_bundle.fixture_digest
            )));
        }
        for ep in &b.episodes {
            train_cases.insert(ep.task.case_identity.as_str());
            train_lineages.insert(ep.task.lineage_id.as_str());
        }
    }
    for ep in &dev_bundle.episodes {
        if train_cases.contains(ep.task.case_identity.as_str()) {
            return Err(TrainingPilotError::SplitContamination(format!(
                "case_identity `{}` appears in both training and development splits",
                ep.task.case_identity
            )));
        }
        if train_lineages.contains(ep.task.lineage_id.as_str()) {
            return Err(TrainingPilotError::SplitContamination(format!(
                "lineage_id `{}` appears in both training and development splits",
                ep.task.lineage_id
            )));
        }
    }
    Ok(())
}

fn select_best_dev_candidate(evals: &[DevCandidateEvaluation]) -> Option<&DevCandidateEvaluation> {
    evals.iter().max_by(|a, b| {
        a.mean_dev_score
            .total_cmp(&b.mean_dev_score)
            .then_with(|| a.pass_rate.total_cmp(&b.pass_rate))
            .then_with(|| b.step.cmp(&a.step))
    })
}

fn copy_verified_peft_dir(src: &Path, dst: &Path) -> Result<(), TrainingPilotError> {
    reject_parent_dir_components(src, "src_peft_dir")?;
    reject_parent_dir_components(dst, "dst_peft_dir")?;

    let src_meta = fs::symlink_metadata(src).map_err(|e| TrainingPilotError::Io {
        path: src.display().to_string(),
        reason: e.to_string(),
    })?;
    if src_meta.file_type().is_symlink() {
        return Err(TrainingPilotError::SymlinkNotAllowed(
            src.display().to_string(),
        ));
    }
    if !src_meta.file_type().is_dir() {
        return Err(TrainingPilotError::PeftVerificationFailed(format!(
            "source PEFT path `{}` is not a directory",
            src.display()
        )));
    }

    let dst_exists = match fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(TrainingPilotError::SymlinkNotAllowed(
                    dst.display().to_string(),
                ));
            }
            if !meta.file_type().is_dir() {
                return Err(TrainingPilotError::PeftVerificationFailed(format!(
                    "destination PEFT path `{}` exists and is not a directory",
                    dst.display()
                )));
            }
            true
        }
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: dst.display().to_string(),
                reason: e.to_string(),
            });
        }
    };

    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| TrainingPilotError::Io {
        path: parent.display().to_string(),
        reason: e.to_string(),
    })?;

    let staging = unique_engine_staging_path(parent, ".selected-peft-staging");
    fs::create_dir(&staging).map_err(|e| TrainingPilotError::Io {
        path: staging.display().to_string(),
        reason: e.to_string(),
    })?;

    let stage_res = (|| -> Result<(), TrainingPilotError> {
        for fname in [PEFT_ADAPTER_CONFIG_FILENAME, PEFT_ADAPTER_WEIGHTS_FILENAME] {
            let src_file = src.join(fname);
            let fmeta = fs::symlink_metadata(&src_file).map_err(|e| TrainingPilotError::Io {
                path: src_file.display().to_string(),
                reason: e.to_string(),
            })?;
            if fmeta.file_type().is_symlink() {
                return Err(TrainingPilotError::SymlinkNotAllowed(
                    src_file.display().to_string(),
                ));
            }
            if !fmeta.file_type().is_file() {
                return Err(TrainingPilotError::PeftVerificationFailed(format!(
                    "source PEFT entry `{}` is not a regular file",
                    src_file.display()
                )));
            }
            let bytes = fs::read(&src_file).map_err(|e| TrainingPilotError::Io {
                path: src_file.display().to_string(),
                reason: e.to_string(),
            })?;
            write_and_sync_file(&staging.join(fname), &bytes)?;
        }
        sync_dir(&staging);
        if dst_exists {
            let backup = unique_engine_staging_path(parent, ".selected-peft-backup");
            fs::rename(dst, &backup).map_err(|e| TrainingPilotError::Io {
                path: dst.display().to_string(),
                reason: e.to_string(),
            })?;
            if let Err(err) = fs::rename(&staging, dst) {
                let _ = fs::rename(&backup, dst);
                return Err(TrainingPilotError::Io {
                    path: dst.display().to_string(),
                    reason: err.to_string(),
                });
            }
            let _ = fs::remove_dir_all(&backup);
        } else {
            fs::rename(&staging, dst).map_err(|e| TrainingPilotError::Io {
                path: dst.display().to_string(),
                reason: e.to_string(),
            })?;
        }
        sync_dir(parent);
        Ok(())
    })();
    if let Err(err) = stage_res {
        let _ = fs::remove_dir_all(&staging);
        return Err(err);
    }
    Ok(())
}

fn write_provenance_file(
    path: &Path,
    provenance: &PilotProvenanceManifest,
    redactor: &Redactor,
) -> Result<(), TrainingPilotError> {
    reject_parent_dir_components(path, "provenance_manifest_path")?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(TrainingPilotError::SymlinkNotAllowed(
                path.display().to_string(),
            ));
        }
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(TrainingPilotError::Io {
                path: path.display().to_string(),
                reason: "provenance manifest path exists and is not a regular file".into(),
            });
        }
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(TrainingPilotError::Io {
                path: path.display().to_string(),
                reason: e.to_string(),
            });
        }
    }
    let canonical = provenance.canonical_json()?;
    assert_redaction_clean(&canonical, redactor)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| TrainingPilotError::Io {
        path: parent.display().to_string(),
        reason: e.to_string(),
    })?;
    let tmp = unique_engine_staging_path(parent, ".provenance-manifest-staging");
    let res = (|| -> Result<(), TrainingPilotError> {
        write_and_sync_file(&tmp, canonical.as_bytes())?;
        fs::rename(&tmp, path).map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        })?;
        sync_dir(parent);
        Ok(())
    })();
    if let Err(err) = res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    Ok(())
}

fn remove_stale_file(path: &Path) -> Result<(), TrainingPilotError> {
    match fs::symlink_metadata(path) {
        Ok(_) => fs::remove_file(path).map_err(|e| TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        }),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(TrainingPilotError::Io {
            path: path.display().to_string(),
            reason: e.to_string(),
        }),
    }
}

fn unique_engine_staging_path(parent: &Path, prefix: &str) -> PathBuf {
    let nonce = ENGINE_STAGING_NONCE.fetch_add(1, Ordering::Relaxed);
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

fn sync_dir(path: &Path) {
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
}

fn collect_provenance_sections(
    config: &PilotRunConfig,
    train_bundles: &[RolloutInterchangeBundle],
    dev_bundle: &RolloutInterchangeBundle,
    batch: &GrpoTrainingBatch,
) -> (TaskProvenance, DataProvenance, RightsProvenance) {
    let mut task_ids = BTreeSet::new();
    let mut case_identities = BTreeSet::new();
    let mut lineage_ids = BTreeSet::new();
    let mut suite_ids = BTreeSet::new();
    let mut suite_revisions = BTreeSet::new();
    let mut grader_digests = BTreeSet::new();
    let mut fixture_digests = BTreeSet::new();
    let mut harness_revisions = BTreeSet::new();
    let mut tool_schema_digests = BTreeSet::new();

    for group in &batch.groups {
        task_ids.insert(group.task.task_id.clone());
        case_identities.insert(group.task.case_identity.clone());
        lineage_ids.insert(group.task.lineage_id.clone());
        suite_ids.insert(group.task.suite_id.clone());
        suite_revisions.insert(group.task.suite_revision.clone());
        grader_digests.insert(group.task.grader_digest.clone());
        fixture_digests.insert(group.task.fixture_digest.clone());
        harness_revisions.insert(group.task.harness_revision.clone());
        tool_schema_digests.insert(group.task.tool_schema_digest.clone());
    }
    for ep in &dev_bundle.episodes {
        task_ids.insert(ep.task.task_id.clone());
        case_identities.insert(ep.task.case_identity.clone());
        lineage_ids.insert(ep.task.lineage_id.clone());
        suite_ids.insert(ep.task.suite_id.clone());
        suite_revisions.insert(ep.task.suite_revision.clone());
        grader_digests.insert(ep.task.grader_digest.clone());
        fixture_digests.insert(ep.task.fixture_digest.clone());
        harness_revisions.insert(ep.task.harness_revision.clone());
        tool_schema_digests.insert(ep.task.tool_schema_digest.clone());
    }

    let mut train_fixtures: Vec<String> = train_bundles
        .iter()
        .map(|b| b.fixture_digest.clone())
        .collect();
    train_fixtures.sort();
    train_fixtures.dedup();

    let mut perm_digests = BTreeSet::new();
    let mut destinations = BTreeSet::new();
    let mut external_approved = true;
    for b in train_bundles.iter().chain(std::iter::once(dev_bundle)) {
        perm_digests.insert(b.permissions.permission_digest.clone());
        destinations.insert(b.permissions.destination);
        external_approved &= b.permissions.external_use_approved;
    }

    (
        TaskProvenance {
            task_ids: task_ids.into_iter().collect(),
            case_identities: case_identities.into_iter().collect(),
            lineage_ids: lineage_ids.into_iter().collect(),
            suite_ids: suite_ids.into_iter().collect(),
            suite_revisions: suite_revisions.into_iter().collect(),
            grader_digests: grader_digests.into_iter().collect(),
            fixture_digests: fixture_digests.into_iter().collect(),
            harness_revisions: harness_revisions.into_iter().collect(),
            tool_schema_digests: tool_schema_digests.into_iter().collect(),
        },
        DataProvenance {
            train_dataset_manifest_digest: config.train_dataset_manifest_digest.clone(),
            dev_dataset_manifest_digest: config.dev_dataset_manifest_digest.clone(),
            train_rollout_fixture_digests: train_fixtures,
            dev_rollout_fixture_digests: vec![dev_bundle.fixture_digest.clone()],
            splits_used: vec![DatasetSplit::Training, DatasetSplit::Development],
            sealed_final_excluded: true,
        },
        RightsProvenance {
            permission_digests: perm_digests.into_iter().collect(),
            training_authorized: true,
            derived_data_authorized: true,
            destinations: destinations.into_iter().collect(),
            external_use_approved: external_approved,
            denied_or_quarantined: false,
            redaction_verified: true,
        },
    )
}

fn read_f32_safetensors(path: &Path) -> Result<BTreeMap<String, Vec<f32>>, TrainingPilotError> {
    let header = inspect_safetensors_header(path)?;
    let raw = fs::read(path).map_err(|e| TrainingPilotError::Io {
        path: path.display().to_string(),
        reason: e.to_string(),
    })?;
    let data_start = 8usize + header.header_len as usize;
    let mut out = BTreeMap::new();
    for (name, meta) in header.tensors {
        if meta.dtype != SafetensorsDType::F32 {
            return Err(TrainingPilotError::PeftVerificationFailed(format!(
                "expected F32 tensor `{name}`, got {}",
                meta.dtype.as_str()
            )));
        }
        let start = data_start + meta.data_offsets[0] as usize;
        let end = data_start + meta.data_offsets[1] as usize;
        let slice = raw.get(start..end).ok_or_else(|| {
            TrainingPilotError::PeftVerificationFailed(format!(
                "safetensors slice out of bounds for `{name}`"
            ))
        })?;
        let mut vals = Vec::with_capacity(slice.len() / 4);
        for &chunk in slice.as_chunks::<4>().0 {
            vals.push(f32::from_le_bytes(chunk));
        }
        out.insert(name, vals);
    }
    Ok(out)
}
