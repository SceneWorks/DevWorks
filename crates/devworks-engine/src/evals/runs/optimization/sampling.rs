//! Human-initiated draw using local renderer metadata only. The provider must
//! independently attest to the same behavior policy on each sampled turn.
use super::*;
use crate::evals::rollout_capture::CoreLlmPromptVerifier;
use devworks_core::services::evals::rollout_capture::{BaseModelFamily, PolicyIdentity};
use std::{io::Read, path::PathBuf};

pub struct SampleRequest {
    pub project: ProjectId,
    pub run: Id,
    pub dataset: Id,
    pub snapshot: PathBuf,
    pub retry_index: u32,
    pub limit_micro_usd: i64,
}

impl SampleRequest {
    fn prepare(self) -> Result<TrainingSample, StorageError> {
        let invalid = || StorageError::InvalidRecord("Invalid local sampler snapshot".into());
        let read = |name: &str, max: u64| {
            let path = self.snapshot.join(name);
            if !path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() <= max)
            {
                return Err(invalid());
            }
            let mut data = String::new();
            std::fs::File::open(path)
                .map_err(|_| invalid())?
                .take(max + 1)
                .read_to_string(&mut data)
                .map_err(|_| invalid())?;
            if data.len() as u64 > max {
                return Err(invalid());
            }
            Ok(data)
        };
        let policy: PolicyIdentity =
            serde_json::from_str(&read("policy.json", 65536)?).map_err(|_| invalid())?;
        let config = read("config.json", 1 << 20)?;
        if policy.base_config_sha256 != devworks_core::fingerprint::sha256_hex(config.as_bytes()) {
            return Err(invalid());
        }
        let tokenizer = read("tokenizer.json", 128 << 20)?;
        let verifier = match policy.base_family {
            BaseModelFamily::Glimmer => {
                if !devworks_core::services::evals::training_pilot::is_glimmer_base(
                    &policy.base_model_repo,
                    &policy.base_model_revision,
                    &policy.base_config_sha256,
                ) {
                    return Err(invalid());
                }
                CoreLlmPromptVerifier::for_glimmer_json(&tokenizer, &policy.template)
            }
            BaseModelFamily::Qwen4Moe => {
                let metadata: Value = serde_json::from_str(&config).map_err(|_| invalid())?;
                let size = metadata
                    .pointer("/vision_config/temporal_patch_size")
                    .and_then(Value::as_u64)
                    .filter(|n| (1..=128).contains(n))
                    .ok_or_else(invalid)?;
                CoreLlmPromptVerifier::for_qwen4_json(&tokenizer, size as usize)
            }
            BaseModelFamily::Qwen38Dense => CoreLlmPromptVerifier::for_qwen38_json(
                &tokenizer,
                &read("chat_template.jinja", 1 << 20)?,
            ),
        }
        .map_err(|_| invalid())?;
        Ok(TrainingSample {
            dataset: self.dataset,
            project: self.project,
            retry_index: self.retry_index,
            policy,
            verifier: Arc::new(verifier),
            limit_micro_usd: self.limit_micro_usd,
        })
    }
}
impl crate::Runtime {
    pub(super) async fn sample_from_snapshot(
        &self,
        ctx: &InvocationContext,
        request: SampleRequest,
    ) -> Result<Value, StorageError> {
        let w = &self.suite_worker;
        let state = load(w, ctx, &request.project, Some(&request.run))
            .await?
            .ok_or(StorageError::ScopeDenied)?;
        let (actor, project, dataset) = (
            ctx.clone(),
            request.project.clone(),
            request.dataset.clone(),
        );
        let run = store::read(&w.store, move |read| {
            scope::authorize(read, &actor)?;
            scope::project(read, &actor, &project)?;
            training::approval(read.evals(), &actor, &project, &dataset)?
                .map(|a| a.campaign)
                .ok_or(StorageError::ScopeDenied)
        })
        .await?;
        if run != request.run {
            return Err(StorageError::ScopeDenied);
        }
        let lease = Lease::take(&w.optimizations, request.dataset.clone())?;
        let ds = request.dataset.clone();
        let sample = tokio::task::spawn_blocking(move || request.prepare())
            .await
            .map_err(|_| StorageError::ViewUnavailable)??;
        let bundle = self
            .sample_optimized_training_example(ctx, sample, lease.1.clone())
            .await?;
        let mut view = state
            .view(
                w,
                &context(
                    w,
                    ctx,
                    &state.campaign.run,
                    &state.campaign.contract.request.project,
                ),
            )
            .await?;
        view["trainingDecision"] =
            json!({"dataset":ds,"status":"Qualified for fresh capture","bundle":bundle});
        Ok(view)
    }
}
