//! The native Glimmer consumer needs the complete scored v1 bundle. The
//! materialized pilot batch discards permission and tool receipt bindings.
use super::*;
use core_llm::training as native;
use serde_json::Value;
use std::process::Stdio;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// Supplied by the trusted local producer through the child process input.
/// Never deserialize a grant from the dataset or from a training bundle.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approval {
    pub manifest: String,
    pub bundle_digest: String,
    pub job_digest: String,
    pub policy: native::PolicyIdentity,
    pub permissions: native::DataPermissionBinding,
}

impl Approval {
    pub fn validate(
        &self,
        job: &training_pilot::NativeTrainingJobSpec,
        bundle: &RolloutInterchangeBundle,
    ) -> Result<Value> {
        validate_rollout_bundle(bundle, &Redactor::new())?;
        if job.base.family != BaseModelFamily::Glimmer
            || job.identity_digest()? != self.job_digest
            || bundle.permissions.destination
                != training_pilot::RolloutDestination::LocalNativeTraining
        {
            return Err("unexpected job, family or training destination".into());
        }
        job.lora.validate_for_pilot(job.base.family)?;
        let spec: native::NativeTrainingJobSpec =
            serde_json::from_value(serde_json::to_value(job)?)?;
        let rollout: native::RolloutInterchangeBundle =
            serde_json::from_value(serde_json::to_value(bundle)?)?;
        if spec.identity_digest()? != self.job_digest
            || spec.base != native::TrainingBaseSpec::official_glimmer()
            || spec
                .grpo
                .as_ref()
                .is_none_or(|g| g.group_size != rollout.episodes.len())
        {
            return Err("native job, base or group size mismatch".into());
        }
        let (manifest, digest, permissions) = (
            self.manifest.clone(),
            self.bundle_digest.clone(),
            self.permissions.clone(),
        );
        let authority = native::TrustedRolloutPermissionAuthority::new(move |m, d| {
            Ok((m == manifest && d == digest).then(|| permissions.clone()))
        });
        let (validated, eligibility) =
            native::validate_grpo_job_and_bundle(&spec, &rollout, &self.policy, &authority)?;
        let targets = spec.lora.resolve_glimmer_target_specs()?.into_iter().map(|t| json!({
            "layer":t.layer, "projection":t.projection.peft_suffix(), "rank":t.rank, "alpha":t.alpha, "scale":t.scale,
            "in_features":t.in_features, "out_features":t.out_features, "lora_a_key":t.lora_a_key,"lora_b_key":t.lora_b_key
        })).collect::<Vec<_>>();
        let attempts: Vec<_> = rollout
            .episodes
            .iter()
            .flat_map(|ep| ep.turns.iter().map(|t| &t.attempt_id))
            .collect();
        Ok(json!({
            "job_digest":self.job_digest,"bundle_digest":validated.bundle_digest,
            "dataset_manifest_digest":validated.dataset_manifest_digest,"permission_digest":self.permissions.permission_digest,
            "policy":self.policy,"targets":targets,"attempts":attempts,"trainable_tokens":validated.trainable_token_count,
            "flat_reward":matches!(eligibility,native::GrpoGroupEligibility::FlatReward{..}),
        }))
    }
}

impl NativeInferenceProcessBackend {
    /// Admission only. Successful transport cannot imply an optimizer step.
    pub fn transport_glimmer_group(
        &self,
        out: &Path,
        job: &training_pilot::NativeTrainingJobSpec,
        bundle: &RolloutInterchangeBundle,
        approval: &Approval,
    ) -> Result<Value> {
        let expected = approval.validate(job, bundle)?;
        let job_path = out.join("job.json");
        let group_path = out.join("rollout.json");
        serde_json::to_writer(File::create_new(&job_path)?, job)?;
        // Preserve exact f32 values in JSON for consumers that read f64 before JCS.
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
            .spawn()?;
        let write =
            serde_json::to_writer(child.stdin.take().ok_or("missing approval pipe")?, approval);
        let output = child.wait_with_output()?;
        write?;
        if !output.status.success() || serde_json::from_slice::<Value>(&output.stdout)? != expected
        {
            return Err(
                "native consumer refused the authorized group or returned a stale receipt".into(),
            );
        }
        Ok(expected)
    }
}
