//! Temporary DW-611 qualification trace. It never records prompt or response content.
use devworks_core::locks::LockExt;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MAX_ATTEMPTS: usize = 8;
static TRACE: OnceLock<Option<Mutex<Capture>>> = OnceLock::new();

#[derive(Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    NativeAnswer,
    NativeReasoning,
    AnswerQueued,
    ReasoningQueued,
    ReasoningDisabled,
    AnswerQueueRejected,
    ReasoningQueueRejected,
    NativeReturned,
    LiveSink,
    IntermediateSink,
    OtherSink,
    SinkAnswer,
    SinkReasoning,
    NoLiveSession,
    PublicationRejected,
    AnswerPublished,
    ReasoningPublished,
    Finalized,
    Discarded,
    ReadRequested,
    RegistryEmpty,
    RegistryAuthorized,
    RegistryDenied,
    RegistryFailed,
    DesktopSessionDenied,
    DesktopSessionFailed,
    DesktopScopeDenied,
    DesktopStale,
    DesktopEmpty,
    DesktopDenied,
    DesktopFailed,
    DesktopAppliedAnswer,
    DesktopAppliedReasoning,
    DesktopAppliedBoth,
    DesktopNotApplied,
    DesktopReconciled,
    RowNotReady,
    RowCulled,
    RowLaidOut,
    RowAnswerVisible,
    RowReasoningVisible,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct Details {
    pub requested: Option<u64>,
    pub revision: Option<u64>,
    pub channels: Option<[bool; 2]>, // answer, reasoning
    pub visible: Option<[bool; 2]>,
    pub finalized: Option<bool>,
    pub home: Option<bool>,
}

impl Details {
    pub fn turn(turn: &super::live::LiveTurn) -> Self {
        Self {
            revision: Some(turn.revision),
            channels: Some([!turn.text.is_empty(), !turn.reasoning.is_empty()]),
            finalized: Some(turn.finalized_through.is_some()),
            ..Self::default()
        }
    }
}

#[derive(Serialize)]
struct Stamp {
    wall_ms: Option<u128>,
    process_ms: u128,
}

impl Stamp {
    fn now(origin: Instant) -> Self {
        Self {
            wall_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_millis()),
            process_ms: origin.elapsed().as_millis(),
        }
    }
}

#[derive(Serialize)]
struct Sample {
    time: Stamp,
    attempt: Option<String>,
    details: Details,
}

#[derive(Serialize)]
struct Series {
    count: u64,
    first: Sample,
    last: Option<Sample>,
}

type Events = BTreeMap<Event, Series>;

fn record(events: &mut Events, event: Event, sample: Sample) {
    use std::collections::btree_map::Entry;
    match events.entry(event) {
        Entry::Vacant(entry) => {
            entry.insert(Series {
                count: 1,
                first: sample,
                last: None,
            });
        }
        Entry::Occupied(mut entry) => {
            let series = entry.get_mut();
            series.count = series.count.saturating_add(1);
            series.last = Some(sample);
        }
    }
}

#[derive(Serialize)]
struct Attempt {
    id: String,
    session: String,
    registered: Stamp,
    events: Events,
}

#[derive(Serialize)]
struct Capture {
    #[serde(skip)]
    origin: Instant,
    started: Stamp,
    attempts: Vec<Attempt>,
    sessions: BTreeMap<String, Events>,
    rejected_registrations: u64,
}

impl Capture {
    fn new() -> Self {
        let origin = Instant::now();
        Self {
            origin,
            started: Stamp::now(origin),
            attempts: Vec::new(),
            sessions: BTreeMap::new(),
            rejected_registrations: 0,
        }
    }

    fn register(&mut self, session: &str, attempt: &str) {
        if self.attempts.iter().any(|item| item.id == attempt) {
            return;
        }
        if self.attempts.len() == MAX_ATTEMPTS {
            self.rejected_registrations = self.rejected_registrations.saturating_add(1);
            return;
        }
        self.sessions.entry(session.to_owned()).or_default();
        self.attempts.push(Attempt {
            id: attempt.to_owned(),
            session: session.to_owned(),
            registered: Stamp::now(self.origin),
            events: Events::new(),
        });
    }
}

fn active() -> Option<&'static Mutex<Capture>> {
    TRACE
        .get_or_init(|| {
            matches!(
                std::env::var("DEVWORKS_QUALIFY_LOCAL_PREVIEW").as_deref(),
                Ok("1")
            )
            .then(|| Mutex::new(Capture::new()))
        })
        .as_ref()
}

pub fn enabled() -> bool {
    active().is_some()
}

pub(super) fn register(session: &str, attempt: &str) {
    if let Some(trace) = active() {
        trace.locked().register(session, attempt);
    }
}

pub(super) fn attempt(id: &str, event: Event, details: Details) {
    if let Some(trace) = active() {
        let mut trace = trace.locked();
        let origin = trace.origin;
        if let Some(item) = trace.attempts.iter_mut().find(|item| item.id == id) {
            record(
                &mut item.events,
                event,
                Sample {
                    time: Stamp::now(origin),
                    attempt: None,
                    details,
                },
            );
        }
    }
}

pub fn session(id: &str, attempt: Option<&str>, event: Event, details: Details) {
    if let Some(trace) = active() {
        let mut trace = trace.locked();
        let origin = trace.origin;
        // Record only sessions with a registered local workspace reply. Other attempts
        // cannot add identities to the trace even when they use the selected session.
        let attempt = attempt.filter(|attempt_id| {
            trace
                .attempts
                .iter()
                .any(|item| item.id == *attempt_id && item.session == id)
        });
        if let Some(events) = trace.sessions.get_mut(id) {
            record(
                events,
                event,
                Sample {
                    time: Stamp::now(origin),
                    attempt: attempt.map(str::to_owned),
                    details,
                },
            );
        }
    }
}

/// A started record without a matching terminal summary leaves the run unresolved.
pub fn begin() {
    if let Some(trace) = active() {
        let trace = trace.locked();
        let marker = serde_json::json!({ "pid": std::process::id(), "started": &trace.started });
        eprintln!("dw611-preview-start {marker}");
    }
}

/// Called once after the desktop event loop returns. No per-token or per-frame log I/O.
pub fn finish() {
    if let Some(trace) = active() {
        let trace = trace.locked();
        let summary = serde_json::json!({
            "pid": std::process::id(),
            "ended": Stamp::now(trace.origin),
            "retention": "first_last_per_event_and_total_count",
            "attempt_limit": MAX_ATTEMPTS,
            "capture": &*trace,
        });
        eprintln!("dw611-preview {summary}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_registrations_and_reports_aggregated_observations() {
        let mut capture = Capture::new();
        for index in 0..=MAX_ATTEMPTS {
            capture.register("session", &format!("attempt-{index}"));
        }
        capture.register("session", "attempt-0");
        assert_eq!(capture.attempts.len(), MAX_ATTEMPTS);
        assert_eq!(capture.rejected_registrations, 1);
        for revision in 1..=10 {
            record(
                &mut capture.attempts[0].events,
                Event::AnswerPublished,
                Sample {
                    time: Stamp::now(capture.origin),
                    attempt: None,
                    details: Details {
                        revision: Some(revision),
                        ..Details::default()
                    },
                },
            );
        }
        let series = &capture.attempts[0].events[&Event::AnswerPublished];
        assert_eq!(series.count, 10);
        assert_eq!(series.first.details.revision, Some(1));
        assert_eq!(series.last.as_ref().unwrap().details.revision, Some(10));
        let serialized = serde_json::to_value(&capture).unwrap();
        assert_eq!(
            serialized["attempts"][0]["events"]["answer_published"]["count"],
            10
        );
        assert_eq!(serialized["rejected_registrations"], 1);
    }
}
