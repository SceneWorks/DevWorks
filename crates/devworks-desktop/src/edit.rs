//! An unsaved edit of one stored record, saved with its own command: the models, the indexing
//! sources and the incoming MCP listener in Settings. An edit keeps the values and the revision
//! it started from, so a read never replaces it and a save never overwrites a change the person
//! has not seen.
use serde::{Deserialize, Serialize};

/// A record made of fields that are edited one by one.
pub trait Fields: Clone + PartialEq {
    /// This edit of `base`, over what is `stored` now: the fields the person changed keep their
    /// new value, the others follow the stored one.
    fn rebased(&self, base: &Self, stored: &Self) -> Self;
}
/// One field of [`Fields::rebased`].
pub fn pick<T: Clone + PartialEq>(draft: &T, base: &T, stored: &T) -> T {
    if draft == base { stored } else { draft }.clone()
}

/// What the part says after its stored value turned out to have changed.
pub const CHANGED: &str = "This changed elsewhere while you edited it. What you did not edit now shows the stored value; \
     save again to keep your change.";

/// What a part says while the outcome of its save is open.
pub const UNCONFIRMED: &str =
    "Not yet confirmed whether this was saved. Use Confirm outcomes to check again.";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(bound(serialize = "T: Serialize", deserialize = "T: Deserialize<'de>"))]
pub struct Edit<T> {
    /// The stored values, and their revision, that the edit started from.
    base: T,
    revision: String,
    pub draft: T,
    /// What was sent and is not yet known to be saved or refused.
    #[serde(default)]
    submitted: Option<T>,
    /// Why the last save did not save it.
    #[serde(default)]
    problem: Option<String>,
    /// The store refused the revision: the next read shows what changed.
    #[serde(default)]
    refused: bool,
    /// What was read last, when the edit does not follow it.
    #[serde(skip)]
    latest: Option<(T, String)>,
    /// What an earlier run sent, until it is known whether its command is still open.
    #[serde(skip)]
    sent: Option<T>,
}

impl<T: Fields> Edit<T> {
    pub fn new(stored: T, revision: String) -> Self {
        Self {
            draft: stored.clone(),
            base: stored,
            revision,
            submitted: None,
            problem: None,
            refused: false,
            latest: None,
            sent: None,
        }
    }
    /// The edit an earlier run remembered. A command that run left open is confirmed with
    /// [`Edit::in_flight`]; without one, nothing was sent.
    pub fn restored(mut self) -> Self {
        self.sent = self.submitted.take();
        if self.sent.is_some() {
            // What it said was about that command.
            self.problem = None;
        }
        self
    }
    /// The command an earlier run sent for this edit is still open.
    pub fn in_flight(&mut self) {
        self.submitted = Some(self.sent.take().unwrap_or_else(|| self.draft.clone()));
        self.unconfirmed();
    }
    /// The outcome of the save is not known: the original command is still to be confirmed.
    pub fn unconfirmed(&mut self) {
        if self.is_pending() {
            self.problem = Some(UNCONFIRMED.to_owned());
        }
    }
    /// Why it is not saved, while there is something to save.
    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref().filter(|_| self.is_unsaved())
    }
    pub fn revision(&self) -> &str {
        &self.revision
    }
    /// The revision stored now, as far as it was read. It can be newer than the edit's.
    pub fn stored_revision(&self) -> &str {
        self.latest.as_ref().map_or(&self.revision, |(_, r)| r)
    }
    pub fn is_dirty(&self) -> bool {
        self.draft != self.base
    }
    /// Its outcome is open: it is not sent again, nor discarded.
    pub fn is_pending(&self) -> bool {
        self.submitted.is_some()
    }
    /// A save, or its outcome, is outstanding.
    pub fn is_unsaved(&self) -> bool {
        self.is_dirty() || self.is_pending()
    }

    /// Takes a read of the stored record.
    pub fn read(&mut self, stored: T, revision: String) {
        self.latest = None;
        if self.is_pending() {
            // The outcome of the save decides; the read that follows it is taken then.
            self.latest = Some((stored, revision));
        } else if !self.is_dirty() {
            self.draft = stored.clone();
            self.base = stored;
            self.revision = revision;
            self.refused = false;
            self.problem = None;
        } else if self.refused {
            self.rebase(stored, revision);
        } else if stored == self.base {
            // Only something the edit does not show moved.
            self.revision = revision;
        } else {
            self.latest = Some((stored, revision));
        }
    }

    fn rebase(&mut self, stored: T, revision: String) {
        self.draft = self.draft.rebased(&self.base, &stored);
        self.base = stored;
        self.revision = revision;
        self.refused = false;
        self.latest = None;
        self.problem = self.is_dirty().then(|| CHANGED.to_owned());
    }

    /// Takes the draft to send. `None` when it must not be sent: the stored value is already
    /// known to have changed, which the part now says.
    pub fn submit(&mut self) -> Option<&T> {
        if self.is_pending() || !self.is_dirty() {
            return None;
        }
        if let Some((stored, revision)) = self.latest.take() {
            self.rebase(stored, revision);
            return None;
        }
        self.problem = None;
        self.submitted = Some(self.draft.clone());
        Some(&self.draft)
    }

    /// The save committed: what was sent is stored. Anything typed since stays an edit of it.
    pub fn saved(&mut self, revision: Option<String>) {
        let Some(submitted) = self.submitted.take() else {
            return;
        };
        self.base = submitted;
        if let Some(revision) = revision {
            self.revision = revision;
        }
        self.problem = None;
        // A read from before the outcome was known may be older than the save.
        self.latest = None;
    }

    /// The save was refused, because the stored record moved when `conflict`.
    pub fn refused(&mut self, why: String, conflict: bool) {
        self.submitted = None;
        self.problem = Some(why);
        self.refused = conflict;
        if let Some((stored, revision)) = self.latest.take() {
            self.read(stored, revision);
        }
    }

    /// A part that cannot be sent as it is.
    pub fn invalid(&mut self, why: String) {
        self.problem = Some(why);
    }

    /// One of these reasons no longer holds.
    pub fn settled(&mut self, reasons: &[&str]) {
        if self.problem().is_some_and(|p| reasons.contains(&p)) {
            self.problem = None;
        }
    }

    /// Back to the stored values, unless the outcome of a save is open.
    pub fn discard(&mut self) {
        if self.is_pending() {
            return;
        }
        if let Some((stored, revision)) = self.latest.take() {
            self.base = stored;
            self.revision = revision;
        }
        self.draft = self.base.clone();
        self.problem = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Pair(i32, i32);
    impl Fields for Pair {
        fn rebased(&self, base: &Self, stored: &Self) -> Self {
            Self(
                pick(&self.0, &base.0, &stored.0),
                pick(&self.1, &base.1, &stored.1),
            )
        }
    }
    fn edit(draft: Pair) -> Edit<Pair> {
        let mut e = Edit::new(Pair(1, 1), "1".into());
        e.draft = draft;
        e
    }

    #[test]
    fn an_untouched_record_follows_every_read() {
        let mut e = edit(Pair(1, 1));
        e.read(Pair(2, 2), "2".into());
        assert_eq!((e.draft.clone(), e.revision()), (Pair(2, 2), "2"));
        assert!(!e.is_unsaved());
        assert!(e.submit().is_none());
    }

    #[test]
    fn a_read_never_replaces_an_edit_and_a_save_says_what_changed() {
        let mut e = edit(Pair(5, 1));
        // Only the revision moved: the save names the new one.
        e.read(Pair(1, 1), "2".into());
        assert_eq!((e.draft.clone(), e.revision()), (Pair(5, 1), "2"));
        // A field moved: the edit keeps the revision it has seen, and the first save says so.
        e.read(Pair(1, 9), "3".into());
        assert_eq!((e.draft.clone(), e.revision()), (Pair(5, 1), "2"));
        assert!(e.submit().is_none());
        assert_eq!(e.problem(), Some(CHANGED));
        assert_eq!((e.draft.clone(), e.revision()), (Pair(5, 9), "3"));
        // Repeated, it changes only the field the person edited.
        assert_eq!(e.submit(), Some(&Pair(5, 9)));
        e.saved(Some("4".into()));
        assert!(!e.is_unsaved() && e.problem().is_none());
        assert_eq!(e.revision(), "4");
    }

    #[test]
    fn a_revision_the_store_refuses_is_read_before_the_next_save() {
        let mut e = edit(Pair(5, 1));
        assert!(e.submit().is_some());
        e.refused("The revision changed.".into(), true);
        assert_eq!(e.problem(), Some("The revision changed."));
        e.read(Pair(7, 8), "2".into());
        assert_eq!(e.problem(), Some(CHANGED));
        assert_eq!((e.draft.clone(), e.revision()), (Pair(5, 8), "2"));
        // The stored value is now what the person wanted: nothing is left to save.
        let mut e = edit(Pair(5, 1));
        e.submit();
        e.refused("The revision changed.".into(), true);
        e.read(Pair(5, 1), "2".into());
        assert!(!e.is_unsaved() && e.problem().is_none());
    }

    #[test]
    fn what_is_typed_while_a_save_runs_stays_an_edit() {
        let mut e = edit(Pair(5, 1));
        e.submit();
        e.draft = Pair(5, 6);
        assert!(e.submit().is_none(), "one save at a time");
        e.read(Pair(1, 1), "1".into());
        e.saved(Some("2".into()));
        assert!(e.is_dirty());
        assert_eq!(e.submit(), Some(&Pair(5, 6)));
    }

    #[test]
    fn an_open_outcome_is_neither_discarded_nor_sent_again_and_survives_a_restart() {
        let mut e = edit(Pair(5, 1));
        e.submit();
        e.unconfirmed();
        e.discard();
        assert_eq!(e.draft, Pair(5, 1));
        let saved = serde_json::to_value(&e).unwrap();
        let restored = || {
            serde_json::from_value::<Edit<Pair>>(saved.clone())
                .unwrap()
                .restored()
        };
        // Without an open command it was never sent, and there is nothing to confirm.
        assert_eq!(restored().problem(), None);
        assert!(restored().submit().is_some());
        let mut e = restored();
        e.in_flight();
        assert!(e.is_pending() && e.submit().is_none());
        e.refused("No.".into(), false);
        assert!(e.is_dirty());
        e.discard();
        assert!(!e.is_unsaved() && e.problem().is_none());
        assert_eq!(e.draft, Pair(1, 1));
    }

    #[test]
    fn an_edit_taken_back_says_nothing_any_more() {
        let mut e = edit(Pair(5, 1));
        e.invalid("Not a number.".into());
        assert_eq!(e.problem(), Some("Not a number."));
        e.draft = Pair(1, 1);
        assert_eq!(e.problem(), None);
        e.read(Pair(1, 1), "1".into());
        e.draft = Pair(6, 1);
        assert_eq!(e.problem(), None);
    }

    #[test]
    fn an_edit_knows_the_stored_revision_it_has_not_taken() {
        let mut e = edit(Pair(5, 1));
        e.read(Pair(1, 9), "3".into());
        assert_eq!((e.revision(), e.stored_revision()), ("1", "3"));
    }

    #[test]
    fn a_discarded_edit_shows_what_is_stored_now() {
        let mut e = edit(Pair(5, 1));
        e.read(Pair(3, 3), "2".into());
        e.discard();
        assert_eq!((e.draft.clone(), e.revision()), (Pair(3, 3), "2"));
        assert!(!e.is_unsaved());
    }
}
