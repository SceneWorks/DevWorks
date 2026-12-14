//! Host-only text previews. These are neither transcript entries nor provider-native state.
//! Only the owned sink publishes them; finalized transcripts remain the replay authority.
use devworks_core::locks::LockExt;
use devworks_core::{
    ports::storage::{Cancellation, CancellationRegistration, StorageError},
    protocol::{AttemptId, Id},
};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

const MAX_TURNS: usize = 128;
const MAX_TEXT_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct LiveTurn {
    pub session_id: Id,
    pub attempt_id: AttemptId,
    pub context_epoch: i64,
    pub revision: u64,
    pub text: String,
    pub reasoning: String,
    /// Hide the preview only once the matching canonical transcript has reached this position.
    pub finalized_through: Option<i64>,
}

impl LiveTurn {
    fn bytes(&self) -> usize {
        self.text.len() + self.reasoning.len()
    }
}

/// Identity of a finalized preview already shown by an authorized host. Contains no text.
#[derive(Debug)]
pub struct PreviewHandover {
    session_id: Id,
    attempt_id: AttemptId,
    context_epoch: i64,
    through: i64,
}

impl PreviewHandover {
    pub fn from_turn(turn: &LiveTurn) -> Option<Self> {
        Some(Self {
            session_id: turn.session_id.clone(),
            attempt_id: turn.attempt_id.clone(),
            context_epoch: turn.context_epoch,
            through: turn.finalized_through?,
        })
    }

    pub fn matches_scope(&self, session: &Id, epoch: i64) -> bool {
        self.session_id == *session && self.context_epoch == epoch
    }

    pub fn matches(&self, turn: &LiveTurn) -> bool {
        self.matches_scope(&turn.session_id, turn.context_epoch)
            && self.attempt_id == turn.attempt_id
            && turn.finalized_through == Some(self.through)
    }
}

#[derive(Debug)]
pub struct PreviewRead {
    pub revision: u64,
    pub outcome: PreviewOutcome,
}

#[derive(Debug)]
pub enum PreviewOutcome {
    Current(Option<LiveTurn>),
    Denied,
    Failed {
        error: StorageError,
        handover: Option<PreviewHandover>,
    },
}

impl PreviewOutcome {
    pub fn into_result(self) -> Result<Option<LiveTurn>, StorageError> {
        match self {
            Self::Current(turn) => Ok(turn),
            Self::Denied => Ok(None),
            Self::Failed { error, .. } => Err(error),
        }
    }
}

pub(crate) enum PreviewDelta<'a> {
    Answer(&'a str),
    Reasoning(&'a str),
}

#[derive(Default)]
pub(crate) struct LiveTurns {
    turns: Mutex<BTreeMap<String, LiveTurn>>,
    // Revisions are unique across attempts within this registry.
    changes: watch::Sender<u64>,
}
impl LiveTurns {
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    pub fn revision(&self, session: &str) -> u64 {
        self.turns
            .locked()
            .get(session)
            .map_or(0, |turn| turn.revision)
    }
    pub fn clear(&self) {
        let mut turns = self.turns.locked();
        if !turns.is_empty() {
            turns.clear();
            self.changes.send_modify(|revision| *revision += 1);
        }
    }
    #[cfg(test)]
    fn snapshot(&self, session: &Id) -> Option<LiveTurn> {
        self.capture(session).1
    }

    pub fn capture(&self, session: &Id) -> (u64, Option<LiveTurn>) {
        let turns = self.turns.locked();
        let current = turns.get(session.as_str());
        let revision = current.map_or(0, |turn| turn.revision);
        let candidate = current
            .filter(|turn| !turn.text.is_empty() || !turn.reasoning.is_empty())
            .cloned();
        (revision, candidate)
    }
    pub fn text(
        &self,
        session: &Id,
        attempt: &AttemptId,
        epoch: i64,
        text: &str,
    ) -> Result<(), StorageError> {
        self.append(session, attempt, epoch, PreviewDelta::Answer(text))
    }

    pub fn append(
        &self,
        session: &Id,
        attempt: &AttemptId,
        epoch: i64,
        delta: PreviewDelta<'_>,
    ) -> Result<(), StorageError> {
        let text = match delta {
            PreviewDelta::Answer(text) | PreviewDelta::Reasoning(text) => text,
        };
        if text.is_empty() {
            return Ok(());
        }
        let mut turns = self.turns.locked();
        if let Some(turn) = turns.get(session.as_str())
            && ((turn.attempt_id != *attempt && turn.finalized_through.is_none())
                || (turn.attempt_id == *attempt
                    && (turn.context_epoch != epoch || turn.finalized_through.is_some())))
        {
            return Err(StorageError::ScopeDenied);
        }
        let prior_bytes = turns
            .get(session.as_str())
            .filter(|turn| turn.attempt_id == *attempt)
            .map_or(0, LiveTurn::bytes);
        if prior_bytes.saturating_add(text.len()) > MAX_TEXT_BYTES {
            return Err(StorageError::InvalidRecord(
                "live text exceeds provider response bound".into(),
            ));
        }
        if !turns.contains_key(session.as_str()) && turns.len() >= MAX_TURNS {
            let old = turns
                .iter()
                .find(|(_, turn)| turn.finalized_through.is_some())
                .map(|(id, _)| id.clone());
            if let Some(old) = old {
                turns.remove(&old);
            } else {
                return Err(StorageError::InvalidRecord("live turn capacity".into()));
            }
        }
        while turns
            .values()
            .map(LiveTurn::bytes)
            .sum::<usize>()
            .saturating_add(text.len())
            > MAX_TOTAL_BYTES
        {
            let old = turns
                .iter()
                .find(|(_, turn)| turn.finalized_through.is_some())
                .map(|(id, _)| id.clone());
            if let Some(old) = old {
                turns.remove(&old);
            } else {
                return Err(StorageError::InvalidRecord("live text capacity".into()));
            }
        }
        let turn = turns
            .entry(session.as_str().to_owned())
            .or_insert_with(|| LiveTurn {
                session_id: session.clone(),
                attempt_id: attempt.clone(),
                context_epoch: epoch,
                revision: 0,
                text: String::new(),
                reasoning: String::new(),
                finalized_through: None,
            });
        if turn.attempt_id != *attempt {
            *turn = LiveTurn {
                session_id: session.clone(),
                attempt_id: attempt.clone(),
                context_epoch: epoch,
                revision: 0,
                text: String::new(),
                reasoning: String::new(),
                finalized_through: None,
            };
        }
        if turn.context_epoch != epoch || turn.finalized_through.is_some() {
            return Err(StorageError::ScopeDenied);
        }
        use super::preview_trace::{self, Details, Event};
        let event = match delta {
            PreviewDelta::Answer(text) => {
                turn.text.push_str(text);
                Event::AnswerPublished
            }
            PreviewDelta::Reasoning(text) => {
                turn.reasoning.push_str(text);
                Event::ReasoningPublished
            }
        };
        self.changes.send_modify(|revision| {
            *revision += 1;
            turn.revision = *revision;
        });
        preview_trace::attempt(
            attempt.0.as_str(),
            event,
            Details {
                revision: Some(turn.revision),
                ..Details::default()
            },
        );
        Ok(())
    }
    pub fn watch_reasoning_cancellation(
        self: &Arc<Self>,
        session: &Id,
        attempt: &AttemptId,
        cancellation: &Cancellation,
    ) -> CancellationRegistration {
        let live = self.clone();
        let session = session.clone();
        let attempt = attempt.clone();
        cancellation.on_cancel(move || live.clear_reasoning(&session, &attempt))
    }

    fn clear_reasoning(&self, session: &Id, attempt: &AttemptId) {
        let mut turns = self.turns.locked();
        if let Some(turn) = turns.get_mut(session.as_str())
            && turn.attempt_id == *attempt
            && !turn.reasoning.is_empty()
        {
            // Keep ownership during physical close even when no answer has arrived.
            turn.reasoning = String::new();
            self.changes.send_modify(|revision| {
                *revision += 1;
                turn.revision = *revision;
            });
        }
    }

    pub fn finalize(&self, session: &Id, attempt: &AttemptId, sequence: i64) {
        let mut turns = self.turns.locked();
        if let Some(turn) = turns.get_mut(session.as_str())
            && turn.attempt_id == *attempt
        {
            turn.reasoning = String::new();
            turn.finalized_through = Some(sequence);
            self.changes.send_modify(|revision| {
                *revision += 1;
                turn.revision = *revision;
            });
            use super::preview_trace::{self, Details, Event};
            preview_trace::attempt(
                attempt.0.as_str(),
                Event::Finalized,
                Details {
                    revision: Some(turn.revision),
                    ..Details::default()
                },
            );
        }
    }
    pub fn discard(&self, session: &Id, attempt: &AttemptId) {
        self.discard_matching(session, |turn| {
            turn.attempt_id == *attempt && turn.finalized_through.is_none()
        });
    }

    /// Evict only the snapshot the host found unauthorized. It may have changed during the read.
    pub fn discard_snapshot(&self, snapshot: &LiveTurn) {
        self.discard_matching(&snapshot.session_id, |turn| {
            turn.revision == snapshot.revision
        });
    }

    fn discard_matching(&self, session: &Id, matches: impl FnOnce(&LiveTurn) -> bool) {
        let mut turns = self.turns.locked();
        if turns.get(session.as_str()).is_some_and(matches)
            && let Some(removed) = turns.remove(session.as_str())
        {
            self.changes.send_modify(|revision| *revision += 1);
            use super::preview_trace::{self, Details, Event};
            preview_trace::attempt(
                removed.attempt_id.0.as_str(),
                Event::Discarded,
                Details {
                    revision: Some(removed.revision),
                    ..Details::default()
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn id(value: &str) -> Id {
        Id::new(value).unwrap()
    }
    #[test]
    fn change_notifications_coalesce_chunks_and_cover_removal() {
        let live = LiveTurns::default();
        let mut changes = live.subscribe();
        let session = id("session");
        let other = id("other");
        let attempt = AttemptId(id("attempt"));
        assert!(!changes.has_changed().unwrap());
        live.append(
            &session,
            &attempt,
            0,
            PreviewDelta::Reasoning("first thought"),
        )
        .unwrap();
        assert!(changes.has_changed().unwrap());
        let first = *changes.borrow_and_update();
        assert_eq!(live.revision(session.as_str()), first);

        live.text(&session, &attempt, 0, "first").unwrap();
        live.append(&session, &attempt, 0, PreviewDelta::Reasoning(" continued"))
            .unwrap();
        live.text(&session, &attempt, 0, " second").unwrap();
        assert!(changes.has_changed().unwrap());
        let latest = *changes.borrow_and_update();
        assert_eq!(live.revision(session.as_str()), latest);
        let both = live.snapshot(&session).unwrap();
        assert_eq!(both.text, "first second");
        assert_eq!(both.reasoning, "first thought continued");
        assert!(!changes.has_changed().unwrap());

        live.text(&other, &attempt, 0, "other").unwrap();
        assert_eq!(live.revision(session.as_str()), latest);
        changes.borrow_and_update();
        live.finalize(&other, &attempt, 1);
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        live.discard(&session, &attempt);
        assert!(changes.has_changed().unwrap());
        assert_eq!(live.revision(session.as_str()), 0);
        changes.borrow_and_update();
        live.clear();
        assert!(changes.has_changed().unwrap());
        assert_eq!(live.revision(other.as_str()), 0);
    }
    #[test]
    fn previews_are_owned_bounded_and_late_clear_cannot_remove_the_next_turn() {
        let live = LiveTurns::default();
        let session = id("session");
        let first = AttemptId(id("first"));
        let next = AttemptId(id("next"));
        live.text(&session, &first, 7, "visible").unwrap();
        assert!(
            live.append(
                &session,
                &first,
                7,
                PreviewDelta::Reasoning(&"x".repeat(MAX_TEXT_BYTES)),
            )
            .is_err()
        );
        assert_eq!(
            live.snapshot(&session).unwrap().text,
            "visible",
            "capacity refusal preserves the accepted partial preview"
        );
        assert!(live.text(&session, &next, 7, "foreign").is_err());
        assert!(
            live.append(
                &session,
                &first,
                8,
                PreviewDelta::Reasoning("foreign epoch")
            )
            .is_err()
        );
        assert_eq!(live.snapshot(&session).unwrap().text, "visible");
        live.finalize(&session, &first, 11);
        assert!(live.text(&session, &first, 7, "late").is_err());
        assert!(
            live.append(&session, &first, 7, PreviewDelta::Reasoning("late"))
                .is_err()
        );
        live.text(&session, &next, 8, "next").unwrap();
        live.append(&session, &next, 8, PreviewDelta::Reasoning("next thought"))
            .unwrap();
        live.clear_reasoning(&session, &first);
        live.discard(&session, &first);
        live.finalize(&session, &first, 99);
        assert!(live.text(&session, &first, 7, "superseded").is_err());
        let current = live.snapshot(&session).unwrap();
        assert_eq!(current.attempt_id, next);
        assert_eq!(current.text, "next");
        assert_eq!(current.reasoning, "next thought");
        assert!(current.finalized_through.is_none());
        live.discard(&session, &next);
        assert!(live.snapshot(&session).is_none());
        assert!(
            live.text(&session, &next, 8, &"x".repeat(MAX_TEXT_BYTES + 1))
                .is_err()
        );
        assert!(live.snapshot(&session).is_none());
        for n in 0..MAX_TURNS {
            live.text(&id(&format!("s{n}")), &first, 0, "x").unwrap();
        }
        assert!(live.text(&session, &next, 8, "x").is_err());
        assert!(live.snapshot(&session).is_none());
    }

    #[test]
    fn authorization_denial_discards_only_the_examined_snapshot() {
        let live = LiveTurns::default();
        let session = id("session");
        let first = AttemptId(id("first"));
        let next = AttemptId(id("next"));
        live.text(&session, &first, 7, "partial").unwrap();
        let partial = live.snapshot(&session).unwrap();
        live.finalize(&session, &first, 11);
        live.discard_snapshot(&partial);
        let finalized = live.snapshot(&session).unwrap();
        assert_eq!(finalized.finalized_through, Some(11));

        live.text(&session, &next, 8, "successor").unwrap();
        live.discard_snapshot(&finalized);
        let successor = live.snapshot(&session).unwrap();
        assert_eq!(successor.attempt_id, next);
        live.discard_snapshot(&successor);
        assert!(live.snapshot(&session).is_none());
    }

    #[test]
    fn reasoning_and_answer_share_the_registry_byte_limit() {
        let live = LiveTurns::default();
        let session = id("session");
        let other = id("other");
        let next = id("next");
        let attempt = AttemptId(id("attempt"));
        let full = "x".repeat(MAX_TEXT_BYTES);
        live.text(&session, &attempt, 0, &full).unwrap();
        live.append(&other, &attempt, 0, PreviewDelta::Reasoning(&full))
            .unwrap();
        assert!(live.text(&next, &attempt, 0, "full").is_err());

        live.finalize(&other, &attempt, 1);
        assert!(live.snapshot(&other).is_none());
        live.text(&next, &attempt, 0, "room after finalization")
            .unwrap();
    }
}
