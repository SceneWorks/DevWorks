use super::*;

/// Public scenario and admitted tool history from the real sandbox, after the child selected
/// its local pin. The child receives no write access to this campaign evidence.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SandboxWitness {
    pub(super) profile: Digest,
    pub(super) input: Digest,
    pub(super) pin: Id,
    pub(super) session: Id,
    pub(super) turn: u16,
    pub(super) source: Digest,
    pub(super) producer: Digest,
    pub(super) public_prompt: String,
    pub(super) max_tokens: u32,
}

/// Host-owned public turn and the immutable evidence key required at transport.
pub struct ManagedSandboxTurn {
    pub reference: ManagedEffectRef,
    pub context: ProviderContext,
}
impl TrialTurn {
    pub async fn attest_managed(
        &self,
        profile: Arc<ManagedProfile>,
    ) -> Result<ManagedSandboxTurn, StorageError> {
        let key = profile.key();
        if self.campaign != key.campaign
            || self.case_identity != key.case_identity
            || self.snapshot != key.snapshot
            || self.repetition != key.repetition
            || !(1..=MAX_TURNS).contains(&self.turn)
            || self.prompt.len() > 512 * 1024
        {
            return Err(StorageError::ScopeDenied);
        }
        profile.revalidate().await?;
        let local_session = profile
            .actor()
            .session_id()
            .ok_or(StorageError::ScopeDenied)?
            .clone();
        let pin = read_snapshot(profile.store().as_ref(), &ReadOptions::default(), |read| {
            read.router()
                .session_pin(&local_session)?
                .ok_or(StorageError::ScopeDenied)
        })?;
        let turn = u16::from(self.turn);
        let stage = Stage::Conversation(turn);
        let result = ManagedEffectRef::Conversation {
            local_session: local_session.clone(),
            pin_id: pin.pin_id.clone(),
            turn,
        };
        let row_key = format!(
            "managed/effect/{}/sandbox/{}",
            Effect::request(&profile, &stage).as_str(),
            digest(&result).as_str()
        );
        let (outbound, phase) = Box::pin(profile.outbound_sandbox_task(
            super::managed_assignment::ManagedSandboxInput {
                campaign: &self.campaign,
                case_identity: &self.case_identity,
                snapshot: &self.snapshot,
                repetition: self.repetition,
                turn: self.turn,
                prompt: &self.prompt,
            },
        ))
        .await?;
        if outbound.pin != pin.pin_id {
            return Err(StorageError::ScopeDenied);
        }
        let context = outbound.context;
        let capacity = outbound.response_headroom;
        let prompt = self.prompt.clone();
        let parent = profile.parent_store().clone();
        store::write(&parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_outbound_task(tx, &phase)?;
            profile.authorize_measurement(tx)?;
            let key = profile.key();
            let manifest = saved_manifest(tx.evals(), &key.project, &key.campaign)?
                .ok_or(StorageError::ScopeDenied)?;
            if capacity > i64::from(manifest.arm.max_tokens)
                || manifest.owner != *profile.parent_person().principal()
                || manifest.snapshot != key.snapshot
                || manifest.project != key.project
                || key.repetition > manifest.repetitions
                || !(1..=crate::agent_turns::output_headroom(None) as u32)
                    .contains(&manifest.arm.max_tokens)
            {
                return Err(StorageError::ScopeDenied);
            }
            let body = json!(SandboxWitness {
                profile: key.digest()?,
                input: phase,
                pin: pin.pin_id,
                session: local_session,
                turn,
                source: profile.source_digest().clone(),
                producer: profile.assignment_producer().clone(),
                public_prompt: prompt,
                max_tokens: manifest.arm.max_tokens
            });
            match read_evidence(tx.evals(), &key.project, &key.campaign, &row_key)? {
                Some(prior) if prior == body => Ok(()),
                Some(_) => Err(StorageError::ScopeDenied),
                None => write_evidence(tx, &key.project, &key.campaign, row_key, body),
            }
        })
        .await?;
        Ok(ManagedSandboxTurn {
            reference: result,
            context,
        })
    }
}

impl TrialTurn {
    /// Bind the actual signed worker turn before consuming a previous native phase or sending
    /// the next one. Reviewer source phases can require several provider requests per worker turn.
    pub(in crate::trials) async fn managed_reference(
        &self,
        trials: &NativeTrials,
        profile: Arc<ManagedProfile>,
        public_turn: u8,
    ) -> Result<ManagedEffectRef, StorageError> {
        let key = profile.key();
        if self.campaign != key.campaign
            || self.case_identity != key.case_identity
            || self.snapshot != key.snapshot
            || self.repetition != key.repetition
            || public_turn == 0
            || public_turn > self.turn
            || self.turn > MAX_TURNS
        {
            return Err(StorageError::ScopeDenied);
        }
        let request = Effect::request(&profile, &Stage::Conversation(self.turn.into()));
        let tag = format!("managed/worker-turn/{}", request.as_str());
        let witness = json!({"profile":key.digest()?,"turn":public_turn,"request":self.request_id,"prompt":digest(&self.prompt)});
        let p = profile.clone();
        let saved = store::write(&trials.store, WriteOptions::host_state(), move |tx| {
            p.authorize_effect(tx)?;
            let k = p.key();
            match read_evidence(tx.evals(), &k.project, &k.campaign, &tag)? {
                None => write_evidence(tx, &k.project, &k.campaign, tag, witness)?,
                Some(body) if body == witness => {}
                Some(_) => return Err(StorageError::ScopeDenied),
            }
            let prefix = format!("managed/effect/{}", request.as_str());
            Ok(read_evidence(
                tx.evals(),
                &k.project,
                &k.campaign,
                &format!("{prefix}/claim"),
            )?
            .and_then(|v| v.get("effect").cloned()))
        })
        .await?;
        if let Some(saved) = saved {
            let reference: ManagedEffectRef = decoded(saved)?;
            if matches!(&reference,ManagedEffectRef::Conversation{local_session,turn,..} if Some(local_session)==profile.actor().session_id() && *turn==u16::from(self.turn))
            {
                return Ok(reference);
            }
            return Err(StorageError::ScopeDenied);
        }
        Ok(self.attest_managed(profile).await?.reference)
    }
}
