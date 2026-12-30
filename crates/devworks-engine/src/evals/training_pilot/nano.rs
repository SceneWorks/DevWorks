//! Local admission of a complete scored group. The ordinary step batch drops
//! permission and tool receipts and cannot authorize native Nano training.
use super::*;
use core_llm::training as native;
use devworks_core::services::evals::rollout_capture::{DataPermissionBinding, RolloutDestination};
use serde_json::Value;
use std::process::Stdio;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The producer sends this through a private pipe after scoring live draws.
/// Persisted evidence is never an input to the permission authority.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub manifest: String,
    pub bundle_digest: String,
    pub job_digest: String,
    pub policy: PolicyIdentity,
    pub permissions: DataPermissionBinding,
}

impl Approval {
    /// Check the DevWorks seal before native admission. The authority binds
    /// exactly one local permission grant to this manifest and scored group.
    pub fn validate(
        &self,
        job: &training_pilot::NativeTrainingJobSpec,
        bundle: &RolloutInterchangeBundle,
    ) -> Result<Value> {
        validate_rollout_bundle(bundle, &Redactor::new())?;
        if job.base != training_pilot::TrainingBaseSpec::official_nemo_chonk_nano()
            || job.identity_digest()? != self.job_digest
            || self.manifest != job.dataset_digest
            || self.permissions != bundle.permissions
            || self.permissions.destination != RolloutDestination::LocalNativeTraining
            || self.permissions.external_use_approved
            || bundle.split != DatasetSplit::Training
            || bundle.producer_revision != job.producer_revision
            || bundle.episodes.iter().any(|e| e.policy != self.policy)
        {
            return Err("unexpected job, producer, policy or permission".into());
        }
        job.lora.validate_for_pilot(job.base.family)?;
        let spec: native::NativeTrainingJobSpec =
            serde_json::from_value(serde_json::to_value(job)?)?;
        let group: native::RolloutInterchangeBundle =
            serde_json::from_value(serde_json::to_value(bundle)?)?;
        if spec.identity_digest()? != self.job_digest
            || spec
                .grpo
                .as_ref()
                .is_none_or(|g| g.group_size != group.episodes.len())
        {
            return Err("native job, base or group size mismatch".into());
        }
        let policy = serde_json::from_value(serde_json::to_value(&self.policy)?)?;
        let permissions: native::DataPermissionBinding =
            serde_json::from_value(serde_json::to_value(&self.permissions)?)?;
        let manifest = self.manifest.clone();
        let digest = self.bundle_digest.clone();
        let authority = native::TrustedRolloutPermissionAuthority::new(move |m, d| {
            Ok((m == manifest && d == digest).then(|| permissions.clone()))
        });
        let (validated, eligibility) =
            native::validate_grpo_job_and_bundle(&spec, &group, &policy, &authority)?;
        let attempts: Vec<_> = group
            .episodes
            .iter()
            .flat_map(|e| e.turns.iter().map(|t| &t.attempt_id))
            .collect();
        Ok(json!({
            "job_digest": self.job_digest, "bundle_digest": validated.bundle_digest,
            "dataset_manifest_digest": validated.dataset_manifest_digest,
            "permission_digest": self.permissions.permission_digest,
            "policy": self.policy, "group_id": group.episodes[0].group_id,
            "attempts": attempts,"trainable_tokens": validated.trainable_token_count,
            "flat_reward": matches!(eligibility, native::GrpoGroupEligibility::FlatReward{..}),
        }))
    }
}

impl NativeInferenceProcessBackend {
    /// Admission only. Compare the active consumer's entire response, including
    /// its policy and draw attempts, to the independently computed receipt.
    pub fn transport_nano_group(
        &self,
        out: &Path,
        job: &training_pilot::NativeTrainingJobSpec,
        bundle: &RolloutInterchangeBundle,
        approval: &Approval,
    ) -> Result<serde_json::Value> {
        let expected = approval.validate(job, bundle)?;
        if job.base.config_sha256 != self.base_digest {
            return Err("backend base digest mismatch".into());
        }
        let job_path = out.join("job.json");
        let group_path = out.join("rollout.json");
        serde_json::to_writer(File::create_new(&job_path)?, job)?;
        // Widen f32 log probabilities exactly for consumers that parse f64 before JCS.
        serde_json::to_writer(
            File::create_new(&group_path)?,
            &serde_json::to_value(bundle)?,
        )?;
        let mut child = Command::new(&self.executable)
            .args(&self.extra_args)
            .arg("--job-spec")
            .arg(job_path)
            .arg("--group-input")
            .arg(group_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let write =
            serde_json::to_writer(child.stdin.take().ok_or("missing approval pipe")?, approval);
        let output = child.wait_with_output()?;
        write?;
        if !output.status.success() || serde_json::from_slice::<Value>(&output.stdout)? != expected
        {
            return Err("native consumer refused admission or returned a stale receipt".into());
        }
        Ok(expected)
    }
}
