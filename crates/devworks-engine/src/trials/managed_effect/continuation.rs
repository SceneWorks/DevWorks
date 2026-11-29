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
                use crate::providers::managed_turn::ManagedFrame;
                use devworks_core::fingerprint::sha256_hex;
                let mut text = String::new();
                let mut calls = std::collections::BTreeMap::new();
                let mut native = Vec::new();
                match &result.response {
                    ManagedResponse::Text { text: body } => text.push_str(body),
                    ManagedResponse::Turn { turn } => {
                        for frame in &turn.frames {
                            match frame {
                                ManagedFrame::Text { text: body, .. } => text.push_str(body),
                                ManagedFrame::ToolCall {
                                    native_call_id,
                                    ordinal,
                                    capability_id,
                                    input_schema,
                                    arguments_raw,
                                    native_item,
                                } => {
                                    let key = (native_call_id.clone(), *ordinal);
                                    let data = (
                                        capability_id,
                                        input_schema,
                                        sha256_hex(arguments_raw.as_bytes()),
                                        sha256_hex(
                                            &serde_json::to_vec(native_item)
                                                .map_err(|_| StorageError::ScopeDenied)?,
                                        ),
                                        false,
                                        false,
                                    );
                                    if calls.insert(key, data).is_some() {
                                        return Ok(false);
                                    }
                                }
                                ManagedFrame::NativeContinuation { item } => {
                                    native.push(sha256_hex(
                                        &serde_json::to_vec(item)
                                            .map_err(|_| StorageError::ScopeDenied)?,
                                    ))
                                }
                            }
                        }
                    }
                    _ => return Ok(false),
                }
                let current = s
                    .sessions()
                    .session(session)?
                    .ok_or(StorageError::ScopeDenied)?;
                let mut seq = 0;
                let mut acknowledged = false;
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
                        if !matches!(
                            entry.kind.as_str(),
                            "AssistantAttempt"
                                | "ToolCallRecorded"
                                | "ToolResponseRecorded"
                                | "NativeItem"
                        ) {
                            continue;
                        }
                        match decoded::<TranscriptBody>(entry.body)? {
                            TranscriptBody::AssistantAttempt {
                                request_id,
                                attempt_id,
                                visible_text,
                                interrupted: false,
                            } if request_id == result.request && attempt_id.0 == result.attempt => {
                                acknowledged = visible_text == text
                            }
                            TranscriptBody::ToolCallRecorded { tool_call }
                                if tool_call.call.attempt_id.0 == result.attempt =>
                            {
                                let key = (
                                    tool_call.call.native_call_id,
                                    tool_call.call.ordinal.get() as u64,
                                );
                                let Some((cap, schema, args, native, seen, _)) =
                                    calls.get_mut(&key)
                                else {
                                    return Ok(false);
                                };
                                if **cap != tool_call.capability_id
                                    || json!(schema) != json!(tool_call.input_schema)
                                    || args.as_str() != tool_call.arguments.sha256.as_str()
                                    || native.as_str() != tool_call.native_item.sha256.as_str()
                                {
                                    return Ok(false);
                                }
                                *seen = true;
                            }
                            TranscriptBody::ToolResponseRecorded { call, .. }
                                if call.attempt_id.0 == result.attempt =>
                            {
                                if let Some((_, _, _, _, true, settled)) =
                                    calls.get_mut(&(call.native_call_id, call.ordinal.get() as u64))
                                {
                                    *settled = true;
                                }
                            }
                            TranscriptBody::NativeItem { artifact, .. } => {
                                if let Some(pos) = native
                                    .iter()
                                    .position(|sha| sha == artifact.sha256.as_str())
                                {
                                    native.remove(pos);
                                }
                            }
                            _ => {}
                        }
                    }
                    if acknowledged && native.is_empty() && calls.values().all(|v| v.4 && v.5) {
                        return Ok(true);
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
