use super::{Arm, ManagedEffectRef};
use crate::fingerprint::canonical_digest;
use crate::ports::storage::{ArtifactRead, ArtifactState, ReadSnapshot, StorageError};
use crate::protocol::{ProjectId, provider::Digest, records::TierName};
use crate::services::evals::trial::{BuildEvidence, ManagedTrialEvidence, TrialReceipt};
use crate::services::router::auto_routing::{ClassifierKind, RUBRIC_VERSION};
use serde_json::json;
use std::collections::HashSet;

pub(crate) fn task_is_current(
    artifacts: &dyn ArtifactRead,
    project: &ProjectId,
    task: &BuildEvidence,
) -> Result<bool, StorageError> {
    let reference = &task.artifact;
    Ok(task.worker_protocol == 1
        && crate::fingerprint::is_lower_hex(&task.source_commit, 40)
        && artifacts
            .artifact(&reference.artifact_id)?
            .is_some_and(|artifact| {
                artifact.state == ArtifactState::Live
                    && artifact.current_version_id.as_ref() == Some(&reference.version_id)
            })
        && artifacts
            .build_trial_version(
                project,
                reference.sha256.as_str(),
                task.authorization.as_str(),
            )?
            .is_some_and(|version| {
                version.id == reference.version_id
                    && version.artifact_id == reference.artifact_id
                    && version.blob_digest == reference.sha256.as_str()
                    && version.byte_count == reference.byte_length.get()
                    && version.media_type == reference.media_type
            }))
}

pub(crate) fn matched_pair(
    read: &dyn ReadSnapshot,
    baseline: &TrialReceipt,
    candidate: &TrialReceipt,
) -> Result<bool, StorageError> {
    let (Some(base), Some(cand)) = (&baseline.managed, &candidate.managed) else {
        return Ok(false);
    };
    let mut candidate_key = cand.profile.clone();
    candidate_key.arm = Arm::Baseline;
    if base.profile.arm != Arm::Baseline
        || cand.profile.arm != Arm::Candidate
        || base.profile != candidate_key
        || base.proposal_binding != cand.proposal_binding
        || base.child_store == cand.child_store
        || base.policy_enabled == cand.policy_enabled
        || base.source != cand.source
        || base.source_assignment != cand.source_assignment
        || base.source_state != cand.source_state
        || base.routing != cand.routing
        || base.assignment_producer != cand.assignment_producer
        || base.evaluation_producer != cand.evaluation_producer
        || base.task != cand.task
        || base.task_environment != cand.task_environment
    {
        return Ok(false);
    }
    let image = read.running_image();
    Ok(
        task_is_current(read.artifacts(), &baseline.project, &base.task)?
            && paid_trial(read, baseline, base, image.as_ref())?
            && paid_trial(read, candidate, cand, image.as_ref())?,
    )
}

fn paid_trial(
    read: &dyn ReadSnapshot,
    receipt: &TrialReceipt,
    managed: &ManagedTrialEvidence,
    image: Option<&Digest>,
) -> Result<bool, StorageError> {
    let key = &managed.profile;
    if !receipt.isolation_verified
        || image != Some(&managed.evaluation_producer)
        || image != Some(&managed.assignment_producer)
        || managed.task.artifact.sha256 == managed.evaluation_producer
        || key.parent_store != read.stamp().store_id
        || key.restore_epoch.get() != read.stamp().restore_epoch
        || key.project != receipt.project
        || key.repetition != receipt.repetition
        || key.snapshot != receipt.snapshot
        || receipt.case_identity.as_ref() != Some(&key.case_identity)
        || receipt.proposal_preparation.as_deref() != Some(key.preparation.as_str())
        || canonical_digest(&json!(managed.policy_enabled))
            .ok()
            .as_deref()
            != Some(receipt.subject_revision.content.as_str())
        || managed.effects.is_empty()
        || managed.effects.len() > 512
        || (!managed.policy_enabled && !matches!(managed.tier, TierName::High))
        || managed.policy_enabled != managed.classifier.is_some()
        || managed.classifier.as_ref().is_some_and(|decision| {
            decision.rubric_version != RUBRIC_VERSION
                || !crate::fingerprint::is_lower_hex(&decision.input_digest, 64)
        })
        || read.evals().eval_evidence(
            &key.project,
            &key.campaign,
            &format!("managed/profile/{}", key.digest()?.as_str()),
        )? != Some(json!(managed.child_store))
    {
        return Ok(false);
    }
    let mut classified = false;
    let mut conversation = false;
    let mut requests = HashSet::new();
    let mut attempts = HashSet::new();
    for stage in &managed.effects {
        if !requests.insert(&stage.request) || !attempts.insert(&stage.attempt) {
            return Ok(false);
        }
        let Some(result) = read.evals().eval_evidence(
            &key.project,
            &key.campaign,
            &format!("managed/effect/{}/result", stage.request.as_str()),
        )?
        else {
            return Ok(false);
        };
        if canonical_digest(&result).ok().as_deref() != Some(stage.receipt_digest.as_str())
            || result["profile"] != json!(key)
            || result["request"] != json!(stage.request)
            || result["attempt"] != json!(stage.attempt)
            || result["effect"] != json!(stage.effect)
            || result["source"] != json!(managed.source)
            || result["routing"] != json!(managed.routing)
            || result["producer"] != json!(managed.assignment_producer)
            || result["child"] != json!(managed.child_store)
            || result["monetaryComplete"] != true
            || !result["pricedMicroUsd"]
                .as_i64()
                .is_some_and(|amount| amount >= 0)
        {
            return Ok(false);
        }
        let response = &result["response"];
        match (&stage.effect, response["outcome"].as_str()) {
            (
                ManagedEffectRef::Conversation {
                    local_session,
                    pin_id,
                    ..
                },
                Some("text" | "turn"),
            ) if local_session == &managed.child_session && pin_id == &managed.pin => {
                conversation = true;
            }
            (ManagedEffectRef::SystemOne { .. } | ManagedEffectRef::Low { .. }, Some("tier"))
                if !classified
                    && response["tier"] == json!(managed.tier)
                    && managed.classifier.as_ref().is_some_and(|decision| {
                        decision.request_id == stage.request
                            && response["tier"] == json!(decision.tier)
                            && result["model"] == json!(decision.model_id)
                            && matches!(
                                (&decision.classifier, &stage.effect),
                                (
                                    ClassifierKind::SystemOne,
                                    ManagedEffectRef::SystemOne { .. }
                                ) | (ClassifierKind::Low, ManagedEffectRef::Low { .. })
                            )
                    }) =>
            {
                classified = true;
            }
            (
                ManagedEffectRef::SystemOne { .. } | ManagedEffectRef::Low { .. },
                Some("unusable"),
            ) if managed.policy_enabled => {}
            _ => return Ok(false),
        }
    }
    Ok(conversation && (classified || !managed.policy_enabled))
}
