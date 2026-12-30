//! Evidence admitted by the private Nano training bridge.
use super::*;

pub const RENDERER_ID: &str = "nemochonk_tekken_v15";
pub const REPO: &str = "mistralai/NemoChonk-Nano-95B-A7B-Preview";
pub const REVISION: &str = "001e8a39c5a0559a4da5683056bcc5547f0a2a18";
pub const CONFIG_SHA256: &str = "71eac6d54e6636845b090254b840e7950992e0be5ff4a0fe0ef5e8fa03b4a297";
pub const TOKENIZER_SHA256: &str =
    "27aeaa4a09f008272de4fb4636d39e11822ac0fe6b6c7431344a191d8f1bb70c";

/// Tekken v15 stores the control vocabulary and the message rendering
/// contract together. Both identities must match the same pinned file.
pub fn template() -> TemplateIdentity {
    TemplateIdentity {
        tokenizer_sha256: TOKENIZER_SHA256.into(),
        chat_template_sha256: TOKENIZER_SHA256.into(),
        renderer_id: RENDERER_ID.into(),
        renderer_revision: TOKENIZER_SHA256.into(),
    }
}

pub fn validate_policy(policy: &PolicyIdentity) -> Result<(), RolloutCaptureError> {
    let policy_matches = match &policy.adapter_digest {
        None => policy.policy_version == "base",
        Some(digest) => {
            is_valid_digest_ref(digest)
                && policy
                    .policy_version
                    .strip_prefix("base-step-")
                    .and_then(|s| s.parse::<u32>().ok())
                    .is_some_and(|step| {
                        step > 0 && policy.policy_version == format!("base-step-{step}")
                    })
        }
    };
    if policy.base_family != BaseModelFamily::NemoChonkNano
        || policy.base_model_repo != REPO
        || policy.base_model_revision != REVISION
        || policy.base_config_sha256 != CONFIG_SHA256
        || policy.template != template()
        || !policy_matches
    {
        return Err(RolloutCaptureError::IntegrityViolation(
            "unrecognized Nano snapshot, tokenizer or adapter policy".into(),
        ));
    }
    Ok(())
}

/// Recheck the native turn after converting through the public interchange.
pub fn verify_turn(policy: &PolicyIdentity, turn: &RolloutTurn) -> Result<(), RolloutCaptureError> {
    validate_policy(policy)?;
    validate_rollout_turn(turn, &policy.policy_version)?;
    validate_tokens(turn)
}

/// v1 carries IDs only. Image draws require a separate ordered media witness
/// and cannot be replayed by the text trainer from placeholder IDs alone.
pub(super) fn validate_tokens(turn: &RolloutTurn) -> Result<(), RolloutCaptureError> {
    let mut ids = turn.prompt_token_ids.iter().chain(&turn.sampled_token_ids);
    if turn.prompt_token_ids.first() != Some(&1)
        || ids.any(|&id| matches!(id, 10 | 12 | 13 | 24 | 25 | 262144..))
        || turn.action_mask.len() > 1_048_576
        || turn.sampled_token_ids.last() != Some(&2)
        || turn.sampled_token_ids.contains(&1)
        || turn.prompt_token_ids.iter().skip(1).any(|id| *id == 1)
        || turn
            .sampled_token_ids
            .iter()
            .rev()
            .skip(1)
            .any(|id| *id == 2)
        || turn.action_mask[turn.prompt_token_ids.len()..].contains(&0)
    {
        return Err(RolloutCaptureError::IntegrityViolation(
            "unbound media, invalid tokens or partial Nano sample".into(),
        ));
    }
    turn.sampling_support.validate_native().map_err(|e| {
        RolloutCaptureError::InvalidSamplingSupport {
            turn_index: turn.turn_index,
            reason: e.to_string(),
        }
    })
}

/// Check the fresh group against the producer's independently authorized scope.
/// The process owner supplies this scope before dispatch and consumes the group
/// ID exactly once at checkpoint commit.
pub struct DrawGrant<'a> {
    pub group_id: &'a str,
    pub dataset_manifest_digest: &'a str,
    pub permissions: &'a DataPermissionBinding,
    pub task: &'a TaskIdentity,
    pub policy: &'a PolicyIdentity,
    pub sampling: &'a SamplingSupport,
    pub group_size: usize,
}

impl DrawGrant<'_> {
    pub fn verify(&self, bundle: &RolloutInterchangeBundle) -> Result<(), RolloutCaptureError> {
        validate_rollout_bundle(bundle, &Redactor::new())?;
        if bundle.dataset_manifest_digest != self.dataset_manifest_digest
            || &bundle.permissions != self.permissions
        {
            return Err(RolloutCaptureError::UnauthorizedPermissions(
                "Nano training grant or manifest changed".into(),
            ));
        }
        if self.policy.base_family != BaseModelFamily::NemoChonkNano
            || self.group_size < 2
            || self.sampling.temperature <= 0.
            || self.sampling.top_k == 1
            || self.sampling.constraint_digest.is_some()
            || bundle.episodes.len() != self.group_size
            || bundle.episodes.iter().enumerate().any(|(index, episode)| {
                episode.group_id != self.group_id
                    || episode.retry_index as usize != index
                    || &episode.task != self.task
                    || &episode.policy != self.policy
                    || episode
                        .turns
                        .iter()
                        .any(|turn| &turn.sampling_support != self.sampling)
            })
        {
            return Err(RolloutCaptureError::IntegrityViolation(
                "unexpected Nano group, case, policy or sampling support".into(),
            ));
        }
        Ok(())
    }
}
