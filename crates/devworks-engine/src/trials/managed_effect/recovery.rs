use super::*;

/// Native attempts belonging to one exact case, proposal, arm and private store. A host
/// may replay a receipt after restart. Only a reservation proven never dispatched can resume.
#[derive(Debug, Clone)]
pub enum ManagedRecovery {
    BeforeSend {
        reference: ManagedEffectRef,
        request: Id,
    },
    ReceiptOnly {
        reference: ManagedEffectRef,
        result: ManagedResult,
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
        if prior_ref.as_ref().is_some_and(|r| r != &reference)
            || row["profile"] != json!(key)
            || row["child"] != json!(profile.store().info().store_id)
        {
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
            && tx.store().boot_id.as_ref() != Some(&admission.admitted_boot_id)
        {
            if tx
                .evals()
                .eval_evidence(
                    &key.project,
                    &key.campaign,
                    &format!("managed/effect/{}/dispatch", request.as_str()),
                )?
                .is_some()
                && tx
                    .evals()
                    .eval_evidence(
                        &key.project,
                        &key.campaign,
                        &format!(
                            "managed/effect/{}/{}",
                            request.as_str(),
                            claim_part(number.checked_add(1).ok_or(StorageError::ScopeDenied)?)
                        ),
                    )?
                    .is_none()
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

pub(super) fn current_reservation(
    profile: &ManagedProfile,
    tx: &mut dyn WriteTransaction,
    request: &Id,
    reference: &ManagedEffectRef,
) -> Result<u16, StorageError> {
    let prior = latest(profile, tx, request)?;
    if prior.reference.as_ref().is_some_and(|r| r != reference)
        || prior
            .attempt
            .is_some_and(|a| a.state == AttemptState::CancelledBeforeDispatch)
    {
        return Err(StorageError::ScopeDenied);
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
                            _ => ManagedRecovery::ReceiptOnly { reference, result },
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
