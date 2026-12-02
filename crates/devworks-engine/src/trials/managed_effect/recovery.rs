use super::*;

/// Native attempts belonging to one exact case, proposal, arm and private store. A host
/// may replay a receipt after restart. Only a reservation proven never dispatched can resume.
#[derive(Debug, Clone, Serialize)]
pub enum ManagedRecovery {
    BeforeSend {
        reference: ManagedEffectRef,
        request: Id,
    },
    ReceiptOnly {
        reference: ManagedEffectRef,
        result: Box<ManagedResult>,
    },
    Uncertain {
        reference: ManagedEffectRef,
        request: Id,
        attempt: Id,
    },
}

pub(super) fn claim_part(n: u16) -> String {
    if n == 0 {
        "claim".into()
    } else {
        format!("claim/{n}")
    }
}
pub(super) fn physical(request: &Id, n: u16) -> Id {
    if n == 0 {
        request.clone()
    } else {
        opaque("managed-reservation", &(request, n))
    }
}
struct Reservation {
    number: u16,
    reference: Option<ManagedEffectRef>,
    attempt: Option<StoredInferenceAttempt>,
}
pub(super) fn latest_reference(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    request: &Id,
) -> Result<Option<ManagedEffectRef>, StorageError> {
    Ok(latest(profile, tx, request)?.reference)
}
fn latest(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    request: &Id,
) -> Result<Reservation, StorageError> {
    let key = profile.key();
    let mut number = 0u16;
    let mut prior_ref = None;
    loop {
        let part = claim_part(number);
        let Some(row) = tx.evals().eval_evidence(
            &key.project,
            &key.campaign,
            &format!("managed/effect/{}/{part}", request.as_str()),
        )?
        else {
            return Ok(Reservation {
                number,
                reference: prior_ref,
                attempt: None,
            });
        };
        let reference: ManagedEffectRef = decoded(row["effect"].clone())?;
        if let Some(previous) = prior_ref.as_ref().filter(|r| *r != &reference) {
            let alias = tx
                .evals()
                .eval_evidence(
                    &key.project,
                    &key.campaign,
                    &format!("managed/effect/{}/replacement/{number}", request.as_str()),
                )?
                .ok_or(StorageError::ScopeDenied)?;
            if alias["from"] != json!(previous)
                || alias["to"] != json!(reference)
                || alias["input"] != row["input"]
                || alias["profile"] != json!(key)
            {
                return Err(StorageError::ScopeDenied);
            }
        }
        if row["profile"] != json!(key) || row["child"] != json!(profile.store().info().store_id) {
            return Err(StorageError::ScopeDenied);
        }
        let id: Id = decoded(row["attempt"].clone())?;
        let attempt = tx
            .usage()
            .inference_attempt(&id)?
            .ok_or(StorageError::ScopeDenied)?;
        let admission = accounting::snapshot(&attempt)?;
        if admission.admission_key != physical(request, number)
            || attempt.request_id != admission.admission_key
            || row["request"] != json!(attempt.request_id)
        {
            return Err(StorageError::ScopeDenied);
        }
        if attempt.state == AttemptState::CancelledBeforeDispatch
            && (tx.store().boot_id.as_ref() != Some(&admission.admitted_boot_id)
                || tx.evals().eval_evidence(
                    &key.project,
                    &key.campaign,
                    &format!("managed/effect/{}/released/{number}", request.as_str()),
                )? == Some(json!(attempt.attempt_id)))
        {
            if tx.evals().eval_evidence(
                &key.project,
                &key.campaign,
                &format!("managed/effect/{}/dispatch", request.as_str()),
            )? == Some(json!(attempt.attempt_id))
            {
                return Err(StorageError::ScopeDenied);
            }
            prior_ref = Some(reference);
            number = number
                .checked_add(1)
                .ok_or_else(|| invalid("managed pre-dispatch recovery limit"))?;
            continue;
        }
        if attempt.state == AttemptState::Admitted
            && tx.store().boot_id.as_ref() != Some(&admission.admitted_boot_id)
        {
            // Native usage recovery first proves the former host is gone and releases its reserve.
            return Err(StorageError::Busy);
        }
        return Ok(Reservation {
            number,
            reference: Some(reference),
            attempt: Some(attempt),
        });
    }
}

pub(super) fn published(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    request: &Id,
    reference: &ManagedEffectRef,
) -> Result<Option<ManagedResult>, StorageError> {
    let prior = latest(profile, tx, request)?;
    let Some(a) = prior.attempt else {
        return Ok(None);
    };
    if prior.reference.as_ref() != Some(reference) {
        return Err(StorageError::ScopeDenied);
    }
    if a.state != AttemptState::Settled || matches!(reference, ManagedEffectRef::SystemOne { .. }) {
        return Ok(None);
    }
    let k = profile.key();
    let prefix = format!("managed/effect/{}", request.as_str());
    if tx
        .evals()
        .eval_evidence(&k.project, &k.campaign, &format!("{prefix}/dispatch"))?
        != Some(json!(a.attempt_id))
    {
        return Ok(None);
    }
    let native = crate::providers::driver::NativeProviders::attempt_result(tx.history(), &a)?;
    if native.outcome.is_none() {
        return Ok(None);
    }
    let claim = tx
        .evals()
        .eval_evidence(
            &k.project,
            &k.campaign,
            &format!("{prefix}/{}", claim_part(prior.number)),
        )?
        .ok_or(StorageError::ScopeDenied)?;
    settlement::publish(
        profile,
        tx,
        request,
        reference,
        &claim,
        &a,
        None,
        Some(native),
    )
    .map(Some)
}
pub(super) fn current_reservation(
    effect: &Effect,
    tx: &mut dyn WriteTransaction,
    record: bool,
) -> Result<u16, StorageError> {
    let profile = &effect.profile;
    let reference = &effect.effect;
    let request = &effect.request;
    let input = &effect.input;
    let prior = latest(profile, tx, request)?;
    if prior.attempt.is_none()
        && tx
            .evals()
            .eval_evidence(
                &profile.key().project,
                &profile.key().campaign,
                &format!("managed/effect/{}/dispatch", request.as_str()),
            )?
            .is_some()
    {
        return Err(StorageError::ScopeDenied);
    }
    if prior
        .attempt
        .as_ref()
        .is_some_and(|a| a.state == AttemptState::CancelledBeforeDispatch)
    {
        return Err(StorageError::ScopeDenied);
    }
    if let Some(previous) = prior.reference.as_ref().filter(|r| *r != reference) {
        if prior.attempt.is_some() || prior.number == 0 {
            return Err(StorageError::ScopeDenied);
        }
        let lineage = profile
            .restart_lineage(tx)?
            .ok_or(StorageError::ScopeDenied)?;
        if lineage.previous_session == lineage.session
            || profile.actor().session_id() != Some(&lineage.session)
            || continuation::unsent(profile, tx)?.digest() != &lineage.journal
        {
            return Err(StorageError::ScopeDenied);
        }
        let same_choice = match (previous, reference) {
            (
                ManagedEffectRef::SystemOne {
                    candidate_id: a,
                    candidate_revision: ar,
                    ..
                },
                ManagedEffectRef::SystemOne {
                    candidate_id: b,
                    candidate_revision: br,
                    ..
                },
            ) => a == b && ar == br,
            (
                ManagedEffectRef::Low {
                    local_session: old,
                    candidate_id: a,
                    candidate_revision: ar,
                    ordinal: ao,
                },
                ManagedEffectRef::Low {
                    local_session: new,
                    candidate_id: b,
                    candidate_revision: br,
                    ordinal: bo,
                },
            ) => {
                *old == lineage.previous_session
                    && *new == lineage.session
                    && a == b
                    && ar == br
                    && ao == bo
            }
            (
                ManagedEffectRef::Conversation {
                    local_session: old,
                    turn: a,
                    ..
                },
                ManagedEffectRef::Conversation {
                    local_session: new,
                    turn: b,
                    ..
                },
            ) => *old == lineage.previous_session && *new == lineage.session && a == b,
            _ => false,
        };
        let k = profile.key();
        let old = tx
            .evals()
            .eval_evidence(
                &k.project,
                &k.campaign,
                &format!(
                    "managed/effect/{}/{}",
                    request.as_str(),
                    claim_part(prior.number - 1)
                ),
            )?
            .ok_or(StorageError::ScopeDenied)?;
        if !same_choice
            || (!matches!(reference, ManagedEffectRef::Conversation { .. })
                && old["input"] != json!(input))
            || old["model"] != json!(effect.model)
            || old["connection"] != json!(effect.connection)
            || old["producer"] != json!(profile.assignment_producer())
            || old["source"] != json!(profile.source_digest())
            || old["routing"] != json!(profile.routing_digest())
        {
            return Err(StorageError::ScopeDenied);
        }
        if record {
            put(
                tx,
                &k.project,
                &k.campaign,
                format!(
                    "managed/effect/{}/replacement/{}",
                    request.as_str(),
                    prior.number
                ),
                json!({
                    "profile": k, "priorInput": old["input"], "input": input, "from": previous, "to": reference,
                    "authorization": lineage.authorization, "journal": lineage.journal,
                    "oldAssignment": lineage.previous_assignment, "assignment": lineage.assignment
                }),
            )?;
        }
    }
    Ok(prior.number)
}

impl ManagedProfile {
    pub fn effect_recovery(
        &self,
        tx: &mut dyn WriteTransaction,
    ) -> Result<Vec<ManagedRecovery>, StorageError> {
        self.authorize_effect(tx)?;
        let key = self.key();
        let marker = tx.evals().eval_evidence(
            &key.project,
            &key.campaign,
            &format!("managed/attempts/{}", key.digest()?.as_str()),
        )?;
        if marker.is_some()
            && marker != Some(json!({"profile":key,"child":self.store().info().store_id}))
        {
            return Err(StorageError::ScopeDenied);
        }
        let mut effects = Vec::new();
        for classifier in [true, false] {
            let start = if classifier { 0 } else { 1 };
            let end = if classifier {
                u16::MAX
            } else {
                u16::from(MAX_TURNS)
            };
            // Predecessors must have definitive receipts before a later stage can claim.
            for n in start..=end {
                let stage = if classifier {
                    Stage::Classifier(n)
                } else {
                    Stage::Conversation(n)
                };
                let request = Effect::request(self, &stage);
                let prior = latest(self, tx, &request)?;
                let Some(reference) = prior.reference else {
                    break;
                };
                let prefix = format!("managed/effect/{}", request.as_str());
                let receipt = read_evidence(
                    tx.evals(),
                    &key.project,
                    &key.campaign,
                    &format!("{prefix}/result"),
                )?;
                let receipt = match receipt {
                    Some(row) => Some(row),
                    None => published(self, tx, &request, &reference)?.map(|r| json!(r)),
                };
                let dispatched = tx.evals().eval_evidence(
                    &key.project,
                    &key.campaign,
                    &format!("{prefix}/dispatch"),
                )?;
                let state = match (receipt, prior.attempt, dispatched) {
                    (Some(body), Some(a), Some(d)) => {
                        let result: ManagedResult = decoded(body)?;
                        if result.profile != *key
                            || result.request != request
                            || result.attempt != a.attempt_id
                            || result.effect != reference
                            || d != json!(a.attempt_id)
                        {
                            return Err(StorageError::ScopeDenied);
                        }
                        match result.response {
                            ManagedResponse::Uncertain => ManagedRecovery::Uncertain {
                                reference,
                                request,
                                attempt: a.attempt_id,
                            },
                            _ => ManagedRecovery::ReceiptOnly {
                                reference,
                                result: Box::new(result),
                            },
                        }
                    }
                    (None, None, None) => ManagedRecovery::BeforeSend { reference, request },
                    (None, Some(a), None) if a.state == AttemptState::Admitted => {
                        ManagedRecovery::BeforeSend { reference, request }
                    }
                    (None, Some(a), Some(d)) if d == json!(a.attempt_id) => {
                        if a.state == AttemptState::Dispatched
                            && tx.store().boot_id.as_ref()
                                == Some(&accounting::snapshot(&a)?.admitted_boot_id)
                        {
                            return Err(StorageError::Busy);
                        }
                        ManagedRecovery::Uncertain {
                            reference,
                            request,
                            attempt: a.attempt_id,
                        }
                    }
                    _ => return Err(StorageError::ScopeDenied),
                };
                effects.push(state);
            }
        }
        if marker.is_some() == effects.is_empty() {
            return Err(StorageError::ScopeDenied);
        }
        Ok(effects)
    }
}
