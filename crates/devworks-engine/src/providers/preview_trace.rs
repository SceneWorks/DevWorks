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
    AnswerQueueStarted,
    ReasoningQueueStarted,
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
    ReadSubmitStarted,
    ReadSubmitted,
    ReadSubmitRefused,
    RegistryEmpty,
    RegistryAuthorized,
    RegistryDenied,
    RegistryFailed,
    HostSessionDenied,
    HostSessionFailed,
    HostScopeDenied,
    DesktopStale,
    DesktopEmpty,
    DesktopDenied,
    DesktopFailed,
    DesktopAppliedAnswer,
    DesktopAppliedReasoning,
    DesktopAppliedBoth,
    DesktopNotApplied,
    SharedPreviewReconciled,
    RowNotReady,
    RowCulled,
    RowLaidOut,
    AnswerCaptionClipIntersection,
    ReasoningHeaderClipIntersection,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    Home,
    Sidebar,
}

#[derive(Clone, Copy, Serialize)]
pub struct EguiPass {
    pub frame: u64,
    pub pass: u64,
    pub will_discard: bool,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct Details {
    pub requested: Option<u64>,
    pub revision: Option<u64>,
    pub channels: Option<[bool; 2]>,           // answer, reasoning
    pub clip_intersections: Option<[bool; 2]>, // answer caption, reasoning header
    pub finalized_through: Option<i64>,
    pub egui_pass: Option<EguiPass>,
}

impl Details {
    pub fn turn(turn: &super::live::LiveTurn) -> Self {
        Self {
            revision: Some(turn.revision),
            channels: Some([!turn.text.is_empty(), !turn.reasoning.is_empty()]),
            finalized_through: turn.finalized_through,
            ..Self::default()
        }
    }
}

#[derive(Serialize)]
struct Stamp {
    wall_ms: Option<u128>,
    process_ns: u128,
}

impl Stamp {
    fn now(origin: Instant) -> Self {
        Self {
            wall_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .map(|elapsed| elapsed.as_millis()),
            process_ns: origin.elapsed().as_nanos(),
        }
    }
}

/// Pairs Unix wall time with a bracket on this process's monotonic clock.
#[derive(Serialize)]
struct ClockCalibration {
    process_before_ns: u128,
    wall_ms: Option<u128>,
    process_after_ns: u128,
}

impl ClockCalibration {
    fn now(origin: Instant) -> Self {
        let process_before_ns = origin.elapsed().as_nanos();
        let stamp = Stamp::now(origin);
        Self {
            process_before_ns,
            wall_ms: stamp.wall_ms,
            process_after_ns: stamp.process_ns,
        }
    }
}

#[derive(Serialize)]
struct Sample {
    time: Stamp,
    details: Details,
}

#[derive(Serialize)]
struct Series {
    count: u64,
    first: Sample,
    last: Option<Sample>,
}

type Events = BTreeMap<Event, Series>;

#[derive(Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Active,
    Finalized,
}

#[derive(Default, Serialize)]
struct ViewEvents {
    state: Events,
    retained_pass: Events,
    discarded_pass: Events,
}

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
    views: BTreeMap<Surface, BTreeMap<Phase, ViewEvents>>,
}

#[derive(Default, Serialize)]
struct SessionEvents {
    events: Events,
    views: BTreeMap<Surface, Events>,
}

#[derive(Serialize)]
struct Capture {
    #[serde(skip)]
    origin: Instant,
    started: ClockCalibration,
    attempts: Vec<Attempt>,
    unattributed_sessions: BTreeMap<String, SessionEvents>,
    rejected_registrations: u64,
    dropped_pass_rows: u64,
}

impl Capture {
    fn new() -> Self {
        let origin = Instant::now();
        Self {
            origin,
            started: ClockCalibration::now(origin),
            attempts: Vec::new(),
            unattributed_sessions: BTreeMap::new(),
            rejected_registrations: 0,
            dropped_pass_rows: 0,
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
        self.unattributed_sessions
            .entry(session.to_owned())
            .or_default();
        self.attempts.push(Attempt {
            id: attempt.to_owned(),
            session: session.to_owned(),
            registered: Stamp::now(self.origin),
            events: Events::new(),
            views: BTreeMap::new(),
        });
    }

    fn observe_view(
        &mut self,
        session: &str,
        attempt: Option<&str>,
        surface: Surface,
        event: Event,
        details: Details,
    ) {
        let events = if let Some(attempt) = attempt {
            let Some(item) = self
                .attempts
                .iter_mut()
                .find(|item| item.id == attempt && item.session == session)
            else {
                return;
            };
            let phase = if details.finalized_through.is_some() {
                Phase::Finalized
            } else {
                Phase::Active
            };
            let view = item
                .views
                .entry(surface)
                .or_default()
                .entry(phase)
                .or_default();
            match details.egui_pass {
                Some(pass) if pass.will_discard => &mut view.discarded_pass,
                Some(_) => &mut view.retained_pass,
                None => &mut view.state,
            }
        } else if let Some(item) = self.unattributed_sessions.get_mut(session) {
            item.views.entry(surface).or_default()
        } else {
            return;
        };
        record(
            events,
            event,
            Sample {
                time: Stamp::now(self.origin),
                details,
            },
        );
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

pub fn attempt(id: &str, event: Event, details: Details) {
    if let Some(trace) = active() {
        let mut trace = trace.locked();
        let origin = trace.origin;
        if let Some(item) = trace.attempts.iter_mut().find(|item| item.id == id) {
            record(
                &mut item.events,
                event,
                Sample {
                    time: Stamp::now(origin),
                    details,
                },
            );
        }
    }
}

pub fn session(id: &str, event: Event, details: Details) {
    if let Some(trace) = active() {
        let mut trace = trace.locked();
        let origin = trace.origin;
        if let Some(session) = trace.unattributed_sessions.get_mut(id) {
            record(
                &mut session.events,
                event,
                Sample {
                    time: Stamp::now(origin),
                    details,
                },
            );
        }
    }
}

pub fn view(
    session: &str,
    attempt: Option<&str>,
    surface: Surface,
    event: Event,
    details: Details,
) {
    if let Some(trace) = active() {
        trace
            .locked()
            .observe_view(session, attempt, surface, event, details);
    }
}

pub fn drop_pass_row() {
    if let Some(trace) = active() {
        let mut trace = trace.locked();
        trace.dropped_pass_rows = trace.dropped_pass_rows.saturating_add(1);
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
            "ended": ClockCalibration::now(trace.origin),
            "clock": "process_relative_monotonic_ns_with_unix_wall_ms_calibration",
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

    #[test]
    fn separates_attempts_surfaces_and_pass_outcomes_from_unattributed_reads() {
        let mut capture = Capture::new();
        capture.register("session", "intermediate");
        capture.register("session", "final");
        let view_row = Event::AnswerCaptionClipIntersection;
        for (attempt, surface, discard, finalized_through) in [
            ("intermediate", Surface::Home, false, None),
            ("final", Surface::Sidebar, false, None),
            ("final", Surface::Home, true, None),
            ("final", Surface::Home, false, None),
            ("final", Surface::Home, false, Some(7)),
            ("foreign", Surface::Home, false, None),
        ] {
            capture.observe_view(
                "session",
                Some(attempt),
                surface,
                view_row,
                Details {
                    finalized_through,
                    egui_pass: Some(EguiPass {
                        frame: 8,
                        pass: 10,
                        will_discard: discard,
                    }),
                    ..Details::default()
                },
            );
        }
        capture.observe_view(
            "session",
            None,
            Surface::Home,
            Event::ReadSubmitStarted,
            Details::default(),
        );
        let value = serde_json::to_value(capture).unwrap();
        let final_home = &value["attempts"][1]["views"]["home"];
        assert_eq!(
            final_home["active"]["retained_pass"]["answer_caption_clip_intersection"]["count"],
            1
        );
        assert_eq!(
            final_home["active"]["discarded_pass"]["answer_caption_clip_intersection"]["count"],
            1
        );
        assert_eq!(
            final_home["finalized"]["retained_pass"]["answer_caption_clip_intersection"]["first"]["details"]
                ["finalized_through"],
            7
        );
        assert_eq!(
            value["unattributed_sessions"]["session"]["views"]["home"]["read_submit_started"]["count"],
            1
        );
        assert!(!value.to_string().contains("foreign"));
    }
}
