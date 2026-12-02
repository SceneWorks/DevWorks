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
            let bound = Box::pin(turn.attest_managed(self.profile.clone())).await?;
            let response = Box::pin(self.owner.managed_effect(
                self.profile.clone(),
                bound.reference.clone(),
                cancel,
            ))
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
        let result = run_one_with_worker(
            &key.campaign,
            case,
            key.repetition,
            self.workspace.clone(),
            &observer,
            &Cancellation::new(),
            None,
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

type ReplayPause = (
    tokio::sync::oneshot::Sender<Id>,
    tokio::sync::oneshot::Receiver<()>,
);
#[derive(Default)]
pub(in crate::trials::native) struct Interruptions {
    next: std::sync::Mutex<Option<ManagedInterruption>>,
    replay: std::sync::Mutex<Option<ReplayPause>>,
}
impl Interruptions {
    pub(super) fn check(&self, at: ManagedInterruption) -> Result<(), StorageError> {
        let mut next = self.next.locked();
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
        *self.managed_interruptions.next.locked() = Some(at);
    }
}

impl NativeTrials {
    /// Exercise the same custody callback the usage watchdog invokes between claim and dispatch.
    pub async fn check_managed_unsent_reservation(
        &self,
        profile: Arc<ManagedProfile>,
        reference: ManagedEffectRef,
    ) -> Result<(), StorageError> {
        let effect = Box::pin(self.resolve_managed(profile, reference))
            .await?
            .effect;
        let effect = Arc::into_inner(effect).ok_or(StorageError::Busy)?;
        store::write(&self.store, WriteOptions::host_state(), move |tx| {
            let mut effect = effect;
            effect.reservation = recovery::current_reservation(&effect, tx, false)?;
            effect.native_request = recovery::physical(&effect.request, effect.reservation);
            let claim = effect
                .row(tx.evals(), &recovery::claim_part(effect.reservation))?
                .ok_or(StorageError::ScopeDenied)?;
            let id: Id = decoded(claim["attempt"].clone())?;
            let attempt = tx
                .usage()
                .inference_attempt(&id)?
                .ok_or(StorageError::ScopeDenied)?;
            if attempt.state != AttemptState::Admitted {
                return Err(StorageError::ScopeDenied);
            }
            effect.before_send(tx, &attempt)
        })
        .await
    }

    pub fn pause_dispatched_replay(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<Id>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (notify, entered) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        *self.managed_interruptions.replay.locked() = Some((notify, wait));
        (entered, release)
    }
    pub(super) async fn observe_dispatched_replay(
        &self,
        effect: &Effect,
    ) -> Result<(), StorageError> {
        let latch = self.managed_interruptions.replay.locked().take();
        if let Some((notify, wait)) = latch {
            let attempt: Id = snapshot(self.store.as_ref(), &ReadOptions::default(), |s| {
                decoded(
                    effect
                        .row(s.evals(), "dispatch")?
                        .ok_or(StorageError::ScopeDenied)?,
                )
            })?;
            notify.send(attempt).map_err(|_| StorageError::Cancelled)?;
            wait.await.map_err(|_| StorageError::Cancelled)?;
        }
        Ok(())
    }
}
