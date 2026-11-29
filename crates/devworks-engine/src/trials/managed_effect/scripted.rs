//! Exercise the production sandbox's sealed turn without installing the DW-494 executor.
use super::*;
use devworks_core::locks::LockExt;

struct Observer<'a> {
    owner: &'a NativeTrials,
    profile: Arc<ManagedProfile>,
    observed: std::sync::Mutex<Option<Result<(ManagedEffectRef, ManagedResult), StorageError>>>,
}
impl TrialInference for Observer<'_> {
    async fn generate(
        &self,
        turn: TrialTurn,
        cancel: Cancellation,
    ) -> Result<TrialResponse, &'static str> {
        let result = async {
            let bound = turn.attest_managed(self.profile.clone()).await?;
            let actor = self.profile.actor();
            let session = actor.session_id().ok_or(StorageError::ScopeDenied)?;
            let pin = snapshot(
                self.profile.store().as_ref(),
                &ReadOptions::default(),
                |s| {
                    s.router()
                        .session_pin(session)?
                        .ok_or(StorageError::ScopeDenied)
                },
            )?;
            let connection = self
                .profile
                .selection()
                .connection_generation(&pin.connection_id)
                .ok_or(StorageError::ScopeDenied)?;
            let binding = devworks_core::protocol::provider::NativeBinding {
                connection_id: pin.connection_id,
                model_id: pin.model_id,
                account_revision: Revision::new(connection.account)
                    .map_err(|_| StorageError::ScopeDenied)?,
                endpoint_profile: decoded(json!(connection.profile))?,
                context_epoch: devworks_core::protocol::Counter::new(0).unwrap(),
            };
            crate::tool_turn::publish_initial_context(
                self.profile.store().as_ref(),
                self.profile.artifacts(),
                actor,
                session,
                &binding,
                &bound.context,
            )?;
            let response = self
                .owner
                .managed_effect(self.profile.clone(), bound.reference.clone(), cancel)
                .await?;
            Ok((bound.reference, response))
        }
        .await;
        *self.observed.locked() = Some(result);
        Err("one sandbox turn observed")
    }
}
impl NativeTrials {
    pub async fn scripted_managed_first_turn(
        &self,
        profile: Arc<ManagedProfile>,
        case: &FrozenTrial,
    ) -> Result<(ManagedEffectRef, ManagedResult), StorageError> {
        let observer = Observer {
            owner: self,
            profile: profile.clone(),
            observed: Default::default(),
        };
        let key = profile.key();
        let result = run_one(
            &key.campaign,
            case,
            key.repetition,
            self.workspace.clone(),
            &observer,
            &Cancellation::new(),
        )
        .await;
        observer
            .observed
            .into_inner()
            .map_err(|_| StorageError::ViewUnavailable)?
            .unwrap_or_else(|| {
                Err(invalid(
                    result
                        .unavailable
                        .as_deref()
                        .unwrap_or("sandbox observation unavailable"),
                ))
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedInterruption {
    BeforeDispatch,
    BeforeResult,
    BeforeAcknowledgement,
}

#[derive(Default)]
pub(in crate::trials::native) struct Interruptions(std::sync::Mutex<Option<ManagedInterruption>>);
impl Interruptions {
    pub(super) fn check(&self, at: ManagedInterruption) -> Result<(), StorageError> {
        let mut next = self.0.locked();
        if *next != Some(at) {
            return Ok(());
        }
        *next = None;
        Err(if at == ManagedInterruption::BeforeDispatch {
            StorageError::Busy
        } else {
            StorageError::CommitUnknown
        })
    }
}
impl NativeTrials {
    pub fn interrupt_managed_once(&self, at: ManagedInterruption) {
        *self.managed_interruptions.0.locked() = Some(at);
    }
}
