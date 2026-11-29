use super::managed_assignment::ManagedRestartEffects;
use super::*;
use devworks_core::ports::storage::ConfigScope;
use devworks_core::{
    context::InvocationContext, protocol::provider::TranscriptBody,
    services::evals::managed_profile::restart::RestartRequest,
};

/// Account for every physical reservation, including proven-unsent reservations replaced by
/// boot recovery. Later provider reconciliation cannot silently spend an older restart grant.
fn journal(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    stages: &[ManagedRecovery],
) -> Result<Value, StorageError> {
    let k = profile.key();
    let mut claims = Vec::new();
    for stage in stages {
        let request = match stage {
            ManagedRecovery::BeforeSend { request, .. }
            | ManagedRecovery::Uncertain { request, .. } => request,
            ManagedRecovery::ReceiptOnly { result, .. } => &result.request,
        };
        for n in 0..=u16::MAX {
            let key = format!(
                "managed/effect/{}/{}",
                request.as_str(),
                recovery::claim_part(n)
            );
            let Some(row) = tx.evals().eval_evidence(&k.project, &k.campaign, &key)? else {
                break;
            };
            let attempt: Id = decoded(row["attempt"].clone())?;
            let a = tx
                .usage()
                .inference_attempt(&attempt)?
                .ok_or(StorageError::ScopeDenied)?;
            let record = accounting::snapshot(&a)?;
            claims.push(json!({
                "request": request, "attempt": a.attempt_id, "physical": record.admission_key,
                "boot": record.admitted_boot_id, "reference": row["effect"], "input": row["input"],
                "state": a.state.as_str()
            }));
        }
    }
    Ok(json!({"profile":k,"stages":stages,"reservations":claims}))
}
pub(super) fn unsent(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
) -> Result<ManagedRestartEffects, StorageError> {
    let stages = profile.effect_recovery(tx)?;
    if stages
        .iter()
        .any(|s| !matches!(s, ManagedRecovery::BeforeSend { .. }))
    {
        return Err(StorageError::ScopeDenied);
    }
    Ok(ManagedRestartEffects::unsent(&journal(
        profile, tx, &stages,
    )?))
}
fn ack_key(request: &Id) -> String {
    format!("eval.managed.classifier-rejection.{}", request.as_str())
}
fn delivered(profile: &ManagedProfile, result: &ManagedResult) -> Result<bool, StorageError> {
    let session = profile
        .actor()
        .session_id()
        .ok_or(StorageError::ScopeDenied)?;
    snapshot(
        profile.store().as_ref(),
        &ReadOptions::default(),
        |s| match &result.response {
            ManagedResponse::Unusable { .. } => Ok(s
                .configuration()
                .current(&ConfigScope::Workspace, &ack_key(&result.request))?
                .map(|v| v.body)
                == Some(
                    json!({"attempt":result.attempt,"session":session,"result":digest(result)}),
                )),
            ManagedResponse::Tier { tier } => {
                let Some(route) = s.router().auto_route(session)? else {
                    return Ok(false);
                };
                let Some(value) = route.decision else {
                    return Ok(false);
                };
                let a: Assignment = decoded(value)?;
                Ok(a.request_id == result.request
                    && a.model_id == result.model
                    && json!(a.tier) == json!(tier))
            }
            ManagedResponse::Turn { .. } | ManagedResponse::Text { .. } => {
                let Some(start) = &result.transcript else {
                    return Ok(false);
                };
                let mut proof = super::transcript::Delivery::new(&result.response)?;
                let current = s
                    .sessions()
                    .session(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let mut seq = start.after_sequence;
                while seq < current.last_durable_sequence() {
                    let page = s.sessions().entries(session, seq, 500)?;
                    if page.is_empty() {
                        return Err(StorageError::ScopeDenied);
                    }
                    for entry in page {
                        if entry.sequence != seq + 1 {
                            return Err(StorageError::ScopeDenied);
                        }
                        seq = entry.sequence;
                        if entry.context_epoch != start.binding.context_epoch.get() {
                            return Ok(false);
                        }
                        if !matches!(
                            entry.kind.as_str(),
                            "AssistantAttempt"
                                | "ToolCallRecorded"
                                | "ToolResponseRecorded"
                                | "NativeItem"
                        ) {
                            continue;
                        }
                        let body = decoded::<TranscriptBody>(entry.body)?;
                        let native_ok =
                            if let TranscriptBody::NativeItem { binding, artifact } = &body {
                                let Some(v) = s.artifacts().version(&artifact.version_id)? else {
                                    return Ok(false);
                                };
                                v.live()
                                    && v.artifact_id == artifact.artifact_id
                                    && v.blob_digest == artifact.sha256.as_str()
                                    && v.byte_count == artifact.byte_length.get()
                                    && v.media_type == artifact.media_type
                                    && *binding == start.binding
                                    && super::transcript::attributed_native(
                                        &v.source,
                                        &profile.store().info().host_actor,
                                        &result.request,
                                        &result.attempt,
                                        session,
                                        binding,
                                    )
                            } else {
                                false
                            };
                        if !proof.observe(&body, &result.request, &result.attempt, native_ok)? {
                            return Ok(false);
                        }
                        if proof.complete() {
                            return Ok(true);
                        }
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        },
    )
}
fn continue_effects(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
) -> Result<ManagedRestartEffects, StorageError> {
    // The Human restart owner has verified the exact native hold. Retire only active
    // reservations which native accounting and this profile both prove never dispatched.
    for stage in profile.effect_recovery(tx)? {
        let ManagedRecovery::BeforeSend { request, .. } = stage else {
            continue;
        };
        let key = profile.key();
        for n in 0..=u16::MAX {
            let prefix = format!("managed/effect/{}", request.as_str());
            let Some(row) = tx.evals().eval_evidence(
                &key.project,
                &key.campaign,
                &format!("{prefix}/{}", recovery::claim_part(n)),
            )?
            else {
                break;
            };
            let id: Id = decoded(row["attempt"].clone())?;
            let a = tx
                .usage()
                .inference_attempt(&id)?
                .ok_or(StorageError::ScopeDenied)?;
            if a.state == AttemptState::Admitted {
                if tx
                    .evals()
                    .eval_evidence(&key.project, &key.campaign, &format!("{prefix}/dispatch"))?
                    .is_some()
                {
                    return Err(StorageError::ScopeDenied);
                }
                accounting::cancel_admitted(
                    tx,
                    &id,
                    "superseded by verified private assignment restart before dispatch",
                )?;
                put(
                    tx,
                    &key.project,
                    &key.campaign,
                    format!("{prefix}/released/{n}"),
                    json!(id),
                )?;
            }
        }
    }
    let stages = profile.effect_recovery(tx)?;
    if stages
        .iter()
        .all(|s| matches!(s, ManagedRecovery::BeforeSend { .. }))
    {
        return unsent(profile, tx);
    }
    for stage in &stages {
        match stage {
            ManagedRecovery::Uncertain { .. } => return Err(StorageError::ScopeDenied),
            ManagedRecovery::ReceiptOnly { result, .. } if !delivered(profile, result)? => {
                return Err(StorageError::ScopeDenied);
            }
            _ => {}
        }
    }
    Ok(ManagedRestartEffects::continuing_session(&journal(
        profile, tx, &stages,
    )?))
}
impl ManagedProfile {
    pub async fn continue_managed_before_send(
        self: &Arc<Self>,
        person: &InvocationContext,
        request: &RestartRequest,
    ) -> Result<ManagedProfile, StorageError> {
        self.continue_with_journal(person, request, continue_effects)
            .await
    }
}
impl NativeTrials {
    /// An unusable classifier has no assistant transcript item. Record exactly which
    /// published parent receipt the private classifier consumed before advancing its plan.
    pub async fn acknowledge_classifier_rejection(
        &self,
        profile: Arc<ManagedProfile>,
        reference: &ManagedEffectRef,
    ) -> Result<(), StorageError> {
        if matches!(reference, ManagedEffectRef::Conversation { .. }) {
            return Err(StorageError::ScopeDenied);
        }
        let row = self
            .managed_receipt(profile.clone(), reference.clone())
            .await?
            .ok_or(StorageError::ScopeDenied)?;
        if !matches!(row.response, ManagedResponse::Unusable { .. }) {
            return Err(StorageError::ScopeDenied);
        }
        let session = profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone();
        store::write(profile.store(), WriteOptions::host_state(), move |tx| {
            let key = ack_key(&row.request);
            let body = json!({"attempt":row.attempt,"session":session,"result":digest(&row)});
            match tx.configuration().current(&ConfigScope::Workspace, &key)? {
                Some(v) if v.body == body => Ok(()),
                Some(_) => Err(StorageError::ScopeDenied),
                None => {
                    tx.configuration().append_revision(
                        &ConfigScope::Workspace,
                        &key,
                        1,
                        1,
                        body,
                    )?;
                    Ok(())
                }
            }
        })
        .await
    }
}
