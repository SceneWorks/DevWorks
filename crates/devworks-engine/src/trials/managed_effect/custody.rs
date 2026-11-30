//! Parent authority, admission and publication transactions for exactly one native reservation.
use super::*;

impl Effect {
    pub(super) fn private_delivery(
        &self,
        operation: &OperationId,
        now: Option<i64>,
    ) -> Result<Digest, StorageError> {
        snapshot(
            self.profile.store().as_ref(),
            &ReadOptions::default(),
            |s| {
                let op = s
                    .operations()
                    .operation(operation)?
                    .ok_or(StorageError::ScopeDenied)?;
                let intent: DecisionIntent = decoded(op.payload.clone())?;
                let a = op.latest_attempt().ok_or(StorageError::ScopeDenied)?;
                let q = s
                    .queue()
                    .entry(&intent.delivery_id)?
                    .ok_or(StorageError::ScopeDenied)?;
                if op.capability != devworks_core::services::router::decisions::OPERATION
                    || op.state != devworks_core::protocol::OperationState::Dispatching
                    || a.state != op.state
                    || s.stamp().boot_id.as_ref() != Some(&a.boot_id)
                    || q.operation_id.as_ref() != Some(operation)
                    || q.state != devworks_core::ports::storage::QueueState::Claimed
                    || q.owner.is_none()
                    || q.cancel_requested
                    || q.consumer != devworks_core::services::router::decisions::CONSUMER
                    || a.binding.owner_generation != Some(q.generation)
                    || now.is_some_and(|now| q.lease_until_ms.is_none_or(|until| until <= now))
                {
                    return Err(StorageError::ScopeDenied);
                }
                Ok(digest(&(
                    operation,
                    &a.id,
                    a.attempt_no,
                    &a.boot_id,
                    &q.id,
                    &q.owner,
                    q.generation,
                    q.cancellation_epoch,
                )))
            },
        )
    }
    fn authorize(&self, tx: &mut dyn WriteTransaction) -> Result<(), StorageError> {
        if let Some(phase) = &self.task_phase {
            self.profile.authorize_outbound_task(tx, phase)?;
            self.profile.authorize_measurement(tx)?;
        } else {
            self.profile.authorize_dispatch(tx)?;
            self.profile.authorize_measurement(tx)?;
        }
        if let ManagedEffectRef::SystemOne {
            local_operation, ..
        } = &self.effect
            && self.decision_delivery.as_ref()
                != Some(&self.private_delivery(local_operation, Some(tx.now_ms()))?)
        {
            return Err(StorageError::ScopeDenied);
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
            "transcript":self.transcript,"session":self.profile.actor().session_id(),"assignment":self.profile.actor().assignment_id(),"delivery":self.decision_delivery,"input":self.input,"producer":self.profile.assignment_producer(),"routing":self.profile.routing_digest(),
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
        let native = if matches!(self.effect, ManagedEffectRef::SystemOne { .. }) {
            None
        } else {
            Some(crate::providers::driver::NativeProviders::attempt_result(
                tx.history(),
                &attempt,
            )?)
        };
        super::settlement::publish(
            &self.profile,
            tx,
            &self.request,
            &self.effect,
            &claim,
            &attempt,
            Some(response),
            native,
        )
    }
}

impl AttemptCustody for Effect {
    fn before_send(
        &self,
        tx: &mut dyn WriteTransaction,
        attempt: &StoredInferenceAttempt,
    ) -> Result<(), StorageError> {
        self.authorize(tx)?;
        let current = tx
            .usage()
            .inference_attempt(&attempt.attempt_id)?
            .ok_or(StorageError::ScopeDenied)?;
        if let Some(suite) = &self.suite_custody {
            suite.before_send(tx, &current)?;
        }
        let dispatch = self.row(tx.evals(), "dispatch")?;
        if current.state == AttemptState::Admitted {
            // The usage watchdog can see a live reservation before its dispatch write.
            if dispatch.is_some()
                || recovery::current_reservation(self, tx, true)? != self.reservation
                || self.row(tx.evals(), &recovery::claim_part(self.reservation))?
                    != Some(self.claim_body(&current)?)
            {
                return Err(StorageError::ScopeDenied);
            }
        } else if dispatch != Some(json!(current.attempt_id)) {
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
        if let Some(suite) = &self.suite_custody {
            suite.claim(tx, attempt)?;
        }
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
        if let Some(suite) = &self.suite_custody {
            suite.dispatch(tx, attempt)?;
        }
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
