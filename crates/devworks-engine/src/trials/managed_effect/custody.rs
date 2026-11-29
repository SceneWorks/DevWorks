//! Parent authority, admission and publication transactions for exactly one native reservation.
use super::*;

impl Effect {
    fn authorize(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if let Some(phase) = &self.task_phase {
            self.profile.authorize_outbound_task(tx, phase)?;
            self.profile.authorize_measurement(tx)?;
        } else {
            self.profile.authorize_dispatch(tx)?;
            self.profile.authorize_measurement(tx)?;
        }
        let k = self.profile.key();
        let previous = match self.stage {
            Stage::Classifier(0) | Stage::Conversation(1) => None,
            Stage::Classifier(i) => Some(Stage::Classifier(i - 1)),
            Stage::Conversation(i) => Some(Stage::Conversation(
                i.checked_sub(1).ok_or(StorageError::ScopeDenied)?,
            )),
        };
        if let Some(previous) = previous {
            let previous_id = Self::request(&self.profile, &previous);
            let row = read_evidence(
                tx.evals(),
                &k.project,
                &k.campaign,
                &format!("managed/effect/{}/result", previous_id.as_str()),
            )?
            .ok_or(StorageError::ScopeDenied)?;
            let result: ManagedResult =
                serde_json::from_value(row).map_err(|_| invalid("managed trial result"))?;
            match (&self.stage, result.response) {
                (Stage::Classifier(_), ManagedResponse::Unusable { .. })
                | (
                    Stage::Conversation(_),
                    ManagedResponse::Text { .. } | ManagedResponse::Turn { .. },
                ) => {}
                _ => return Err(StorageError::ScopeDenied),
            }
        }
        Ok(())
    }
    fn claim_body(&self, a: &StoredInferenceAttempt) -> Result<Value, StorageError> {
        let s = accounting::snapshot(a)?;
        if a.request_id != self.native_request
            || s.admission_key != self.native_request
            || a.project_id.as_ref() != Some(&self.profile.key().project)
            || a.catalog_model_id != self.model
            || a.connection_id != self.connection
            || a.actor_id != *self.profile.parent_person().principal()
        {
            return Err(StorageError::ScopeDenied);
        }
        Ok(
            json!({"profile":self.profile.key(),"attempt":a.attempt_id,"request":a.request_id,"effect":self.effect,
            "child": self.profile.store().info().store_id,"source":self.profile.source_digest(),
            "input":self.input,"producer":self.profile.assignment_producer(),"routing":self.profile.routing_digest(),
            "model":a.catalog_model_id,"connection":a.connection_id,"snapshot":s}),
        )
    }
    /// Actual provider accounting has already settled independently of permission to qualify a pair.
    pub(super) fn finish(
        &self,
        tx: &mut dyn WriteTransaction,
        response: ManagedResponse,
    ) -> Result<ManagedResult, StorageError> {
        if let Some(row) = self.row(tx.evals(), "result")? {
            return serde_json::from_value(row).map_err(|_| invalid("managed effect receipt"));
        }
        let claim = self
            .row(tx.evals(), &recovery::claim_part(self.reservation))?
            .ok_or(StorageError::ScopeDenied)?;
        let id: Id = serde_json::from_value(claim["attempt"].clone())
            .map_err(|_| invalid("managed effect claim"))?;
        let attempt = tx
            .usage()
            .inference_attempt(&id)?
            .ok_or(StorageError::ScopeDenied)?;
        if claim != self.claim_body(&attempt)?
            || self.row(tx.evals(), "dispatch")? != Some(json!(id))
        {
            return Err(StorageError::ScopeDenied);
        }
        let balance = tx
            .usage()
            .attempt_balance(&id)?
            .ok_or(StorageError::ViewUnavailable)?;
        let response = match attempt.state {
            AttemptState::UnknownTail => ManagedResponse::Uncertain,
            AttemptState::Dispatched
                if matches!(response, ManagedResponse::Uncertain)
                    && tx.store().boot_id.as_ref()
                        != Some(&accounting::snapshot(&attempt)?.admitted_boot_id) =>
            {
                ManagedResponse::Uncertain
            }
            AttemptState::Settled if balance.local_quiescent && !balance.unknown_tail => {
                match self.profile.authorize_effect(tx) {
                    Ok(()) => response,
                    Err(StorageError::ScopeDenied) => ManagedResponse::Disqualified,
                    Err(error) => return Err(error),
                }
            }
            _ => return Err(StorageError::Busy),
        };
        let account = self
            .profile
            .selection()
            .connection_generation(&self.connection)
            .ok_or(StorageError::ScopeDenied)?;
        let result = ManagedResult {
            profile: self.profile.key().clone(),
            effect: self.effect.clone(),
            input: self.input.clone(),
            producer: self.profile.assignment_producer().clone(),
            source: self.profile.source_digest().clone(),
            routing: self.profile.routing_digest().clone(),
            endpoint_profile: attempt.endpoint_profile.clone(),
            upstream: accounting::snapshot(&attempt)?.quoted_provider_model_id,
            reported_upstream: attempt.provider_model_id.clone(),
            child: self.profile.store().info().store_id,
            session: self
                .profile
                .actor()
                .session_id()
                .ok_or(StorageError::ScopeDenied)?
                .clone(),
            assignment: self
                .profile
                .actor()
                .assignment_id()
                .ok_or(StorageError::ScopeDenied)?
                .clone(),
            model_revision: match &self.effect {
                ManagedEffectRef::SystemOne {
                    candidate_revision, ..
                }
                | ManagedEffectRef::Low {
                    candidate_revision, ..
                } => candidate_revision.get(),
                ManagedEffectRef::Conversation { .. } => self
                    .profile
                    .selection()
                    .model_revision(&self.model)
                    .ok_or(StorageError::ScopeDenied)?,
            },
            credential_revision: account.credential,
            account_revision: account.account,
            request: self.request.clone(),
            attempt: id,
            model: self.model.clone(),
            connection: self.connection.clone(),
            response,
            priced_micro_usd: balance.priced_micro_usd,
            reserved_micro_usd: balance.reserved_micro_usd,
            monetary_complete: balance.monetary_complete,
        };
        self.put(tx, "result", json!(result))?;
        Ok(result)
    }
}

impl AttemptCustody for Effect {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if self.row(tx.evals(), "dispatch")? != Some(json!(attempt.attempt_id)) {
            return Err(StorageError::ScopeDenied);
        }
        Ok(())
    }

    fn claim(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if recovery::current_reservation(self, tx, true)? != self.reservation {
            return Err(StorageError::ScopeDenied);
        }
        self.put(
            tx,
            &recovery::claim_part(self.reservation),
            self.claim_body(attempt)?,
        )?;
        let key = self.profile.key();
        let prefix = format!("managed/attempts/{}", key.digest()?.as_str());
        let witness = json!({"profile":key,"child":self.profile.store().info().store_id});
        match tx
            .evals()
            .eval_evidence(&key.project, &key.campaign, &prefix)?
        {
            Some(row) if row == witness => {}
            Some(_) => return Err(StorageError::ScopeDenied),
            None => put(tx, &key.project, &key.campaign, prefix, witness)?,
        }
        let reverse = NativeTrials::managed_reference_key(&self.profile, &self.effect);
        match read_evidence(tx.evals(), &key.project, &key.campaign, &reverse)? {
            Some(id) if id == json!(self.request) => Ok(()),
            Some(_) => Err(StorageError::ScopeDenied),
            None => put(
                tx,
                &key.project,
                &key.campaign,
                reverse,
                json!(self.request),
            ),
        }
    }
    fn dispatch(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        if self.row(tx.evals(), &recovery::claim_part(self.reservation))?
            != Some(self.claim_body(attempt)?)
            || self.row(tx.evals(), "dispatch")?.is_some()
        {
            return Err(StorageError::ScopeDenied);
        }
        #[cfg(feature = "test-support")]
        self.interruption
            .check(ManagedInterruption::BeforeDispatch)?;
        self.put(tx, "dispatch", json!(attempt.attempt_id))
    }
}
