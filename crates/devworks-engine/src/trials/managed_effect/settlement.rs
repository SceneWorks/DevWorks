use super::*;
fn native_response(
    profile: &ManagedProfile,
    result: crate::providers::sink::ProviderResult,
    attempt: &StoredInferenceAttempt,
    reference: &ManagedEffectRef,
) -> Result<Option<ManagedResponse>, StorageError> {
    if matches!(reference, ManagedEffectRef::SystemOne { .. }) {
        return Ok(None);
    }
    if result.outcome.is_none() {
        return Ok(None);
    }
    if result.attempt_id.as_ref().map(|id| &id.0) != Some(&attempt.attempt_id) {
        return Err(StorageError::ScopeDenied);
    }
    let classifier = matches!(reference, ManagedEffectRef::Low { .. });
    use devworks_core::services::usage::accounting::AttemptEnd;
    Ok(Some(match (result.outcome, result.result_artifact) {
        (Some(AttemptEnd::Completed | AttemptEnd::ToolCallsReady), Some(output)) => {
            let binding = result.binding.ok_or(StorageError::ScopeDenied)?;
            if binding.model_id != attempt.catalog_model_id
                || binding.connection_id != attempt.connection_id
            {
                return Err(StorageError::ScopeDenied);
            }
            if output.media_type == crate::providers::managed_turn::MEDIA_TYPE && !classifier {
                let (bytes, _) = profile
                    .parent_artifacts()
                    .read_exact(
                        profile.parent_store().as_ref(),
                        profile.parent_person(),
                        &output,
                        crate::providers::managed_turn::MAX_BYTES as u64,
                    )
                    .map_err(|_| StorageError::ScopeDenied)?;
                let turn =
                    serde_json::from_slice(&bytes).map_err(|_| invalid("managed provider turn"))?;
                ManagedResponse::Turn { turn }
            } else {
                let limit = if classifier { 1024 } else { 1024 * 1024 };
                match profile.parent_artifacts().read_exact(
                    profile.parent_store().as_ref(),
                    profile.parent_person(),
                    &output,
                    limit,
                ) {
                    Ok((bytes, _)) => match String::from_utf8(bytes) {
                        Ok(text) if classifier => {
                            devworks_core::services::router::auto_routing::parse_tier(text.trim())
                                .map_or(ManagedResponse::Unusable { retry_at_ms: None }, |tier| {
                                    ManagedResponse::Tier { tier }
                                })
                        }
                        Ok(text) => ManagedResponse::Text { text },
                        Err(_) => ManagedResponse::Unusable { retry_at_ms: None },
                    },
                    Err(
                        devworks_core::services::artifacts::lifecycle::ExactReadRefusal::TooLarge {
                            ..
                        },
                    ) => ManagedResponse::Unusable { retry_at_ms: None },
                    Err(_) => return Err(StorageError::ViewUnavailable),
                }
            }
        }
        (None | Some(AttemptEnd::UnknownTail), _) => ManagedResponse::Uncertain,
        (Some(AttemptEnd::Cancelled), _) => ManagedResponse::Cancelled,
        _ => ManagedResponse::Unusable {
            retry_at_ms: result.retry_at_ms,
        },
    }))
}

#[allow(
    clippy::too_many_arguments,
    reason = "Publish the exact claimed effect and retain separate billing evidence"
)]
pub(super) fn publish(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    request: &Id,
    reference: &ManagedEffectRef,
    claim: &Value,
    attempt: &StoredInferenceAttempt,
    hint: Option<ManagedResponse>,
    native: Option<crate::providers::sink::ProviderResult>,
) -> Result<ManagedResult, StorageError> {
    let id = attempt.attempt_id.clone();
    let bound = accounting::snapshot(attempt)?;
    if claim["profile"] != json!(profile.key())
        || claim["child"] != json!(profile.store().info().store_id)
        || claim["effect"] != json!(reference)
        || claim["session"] != json!(profile.actor().session_id())
        || claim["assignment"] != json!(profile.actor().assignment_id())
        || claim["attempt"] != json!(id)
        || claim["request"] != json!(attempt.request_id)
        || claim["model"] != json!(attempt.catalog_model_id)
        || claim["connection"] != json!(attempt.connection_id)
        || claim["snapshot"] != json!(bound)
        || claim["source"] != json!(profile.source_digest())
        || claim["producer"] != json!(profile.assignment_producer())
        || claim["routing"] != json!(profile.routing_digest())
    {
        return Err(StorageError::ScopeDenied);
    }
    let balance = tx
        .usage()
        .attempt_balance(&id)?
        .ok_or(StorageError::ViewUnavailable)?;
    let identity_matches = match (&bound.quoted_provider_model_id, &attempt.provider_model_id) {
        (_, None) => true,
        (Some(expected), Some(reported)) if expected == reported => true,
        (Some(expected), Some(reported)) => {
            let connection = tx
                .router()
                .connection(&attempt.connection_id)?
                .ok_or(StorageError::ScopeDenied)?;
            let canonical = |value: &str| {
                devworks_core::services::prices::official_price_source(&connection, value)
                    .map(|(provider, model)| (provider, model.to_owned()))
            };
            canonical(expected).is_some_and(|original| Some(original) == canonical(reported))
        }
        _ => false,
    };
    let response = match attempt.state {
        AttemptState::UnknownTail => ManagedResponse::Uncertain,
        AttemptState::Dispatched
            if matches!(hint, Some(ManagedResponse::Uncertain))
                && tx.store().boot_id.as_ref()
                    != Some(&accounting::snapshot(attempt)?.admitted_boot_id) =>
        {
            ManagedResponse::Uncertain
        }
        AttemptState::Settled if balance.local_quiescent && !balance.unknown_tail => {
            let authority = profile.authorize_effect(tx).and_then(|()| {
                devworks_core::services::approvals::disclosure::validate_publication(
                    tx.router(),
                    attempt.session_id.as_ref(),
                    &attempt.attempt_id,
                )
            });
            match authority {
                Ok(()) if identity_matches => match hint {
                    Some(ManagedResponse::Cancelled) => ManagedResponse::Cancelled,
                    other => match native {
                        Some(native) => {
                            native_response(profile, native, attempt, reference)?.or(other)
                        }
                        None => other,
                    }
                    .unwrap_or(ManagedResponse::Uncertain),
                },
                Ok(()) => ManagedResponse::Disqualified,
                Err(StorageError::ScopeDenied) => ManagedResponse::Disqualified,
                Err(error) => return Err(error),
            }
        }
        _ => return Err(StorageError::Busy),
    };
    let account = profile
        .selection()
        .connection_generation(&attempt.connection_id)
        .ok_or(StorageError::ScopeDenied)?;
    let result = ManagedResult {
        transcript: decoded(claim["transcript"].clone())?,
        profile: profile.key().clone(),
        effect: reference.clone(),
        input: decoded(claim["input"].clone())?,
        producer: profile.assignment_producer().clone(),
        source: profile.source_digest().clone(),
        routing: profile.routing_digest().clone(),
        endpoint_profile: attempt.endpoint_profile.clone(),
        upstream: accounting::snapshot(attempt)?.quoted_provider_model_id,
        reported_upstream: attempt.provider_model_id.clone(),
        child: profile.store().info().store_id,
        session: profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone(),
        assignment: profile
            .actor()
            .assignment_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone(),
        model_revision: match reference {
            ManagedEffectRef::SystemOne {
                candidate_revision, ..
            }
            | ManagedEffectRef::Low {
                candidate_revision, ..
            } => candidate_revision.get(),
            ManagedEffectRef::Conversation { .. } => profile
                .selection()
                .model_revision(&attempt.catalog_model_id)
                .ok_or(StorageError::ScopeDenied)?,
        },
        credential_revision: account.credential,
        account_revision: account.account,
        request: request.clone(),
        attempt: id,
        model: attempt.catalog_model_id.clone(),
        connection: attempt.connection_id.clone(),
        response,
        priced_micro_usd: balance.priced_micro_usd,
        reserved_micro_usd: balance.reserved_micro_usd,
        monetary_complete: balance.monetary_complete,
    };
    write_evidence(
        tx,
        &profile.key().project,
        &profile.key().campaign,
        format!("managed/effect/{}/result", request.as_str()),
        json!(result),
    )?;
    Ok(result)
}
