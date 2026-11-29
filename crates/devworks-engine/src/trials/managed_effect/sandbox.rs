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
pub(super) fn with_scenario(
    mut material: ProviderContext,
    public_prompt: String,
) -> ProviderContext {
    material.messages.push(Message {
        role: MessageRole::User,
        content: vec![ContentBlock::Text {
            text: public_prompt,
            cache: None,
        }],
    });
    material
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
        let row_key = format!(
            "managed/effect/{}/sandbox",
            Effect::request(&profile, &stage).as_str()
        );
        let result = ManagedEffectRef::Conversation {
            local_session: local_session.clone(),
            pin_id: pin.pin_id.clone(),
            turn,
        };
        let (actor, phase) = profile.current_task_context().await?;
        let context = with_scenario(actor, self.prompt.clone());
        let prompt = self.prompt.clone();
        let parent = profile.parent_store().clone();
        store::write(&parent, WriteOptions::host_state(), move |tx| {
            profile.authorize_task_context(tx, &phase)?;
            profile.authorize_measurement(tx)?;
            let key = profile.key();
            let manifest = saved_manifest(tx.evals(), &key.project, &key.campaign)?
                .ok_or(StorageError::ScopeDenied)?;
            if manifest.owner != *profile.parent_person().principal()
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
