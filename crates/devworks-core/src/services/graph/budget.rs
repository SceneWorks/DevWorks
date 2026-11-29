//! A query's work and memory budget covers every phase, including linking and ranking.
use crate::ports::storage::Cancellation;
use crate::ports::{MonotonicClock, SystemMonotonicClock};
use crate::protocol::data::QueryLimits;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An engineering memory bound, reported as partial coverage when reached. A client can
/// continue a stable page; exhausting this bound never manufactures an exact total.
pub(super) const MAX_RETAINED_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct Budget {
    clock: Arc<dyn MonotonicClock>,
    started: Instant,
    deadline: Duration,
    max_visited: u32,
    pub visited: u32,
    retained_bytes: usize,
    retention_limit: usize,
    pub exhausted: Option<&'static str>,
    cancellation: Option<Cancellation>,
}

impl Budget {
    /// Default for standalone parity probes and tests.
    pub fn new(limits: &QueryLimits) -> Self {
        Self::with_clock(limits, Arc::new(SystemMonotonicClock))
    }

    pub fn with_clock(limits: &QueryLimits, clock: Arc<dyn MonotonicClock>) -> Self {
        Self {
            started: clock.monotonic_now(),
            clock,
            deadline: Duration::from_millis(limits.deadline_ms.into()),
            max_visited: limits.max_visited,
            visited: 0,
            retained_bytes: 0,
            retention_limit: MAX_RETAINED_BYTES,
            exhausted: None,
            cancellation: None,
        }
    }

    /// Check non-visit bounds during bookkeeping that operates on already charged rows.
    pub fn check(&mut self) -> bool {
        if self.exhausted.is_some() {
            return false;
        }
        if self
            .cancellation
            .as_ref()
            .is_some_and(Cancellation::is_cancelled)
        {
            self.exhausted = Some("graph_cancelled");
            return false;
        }
        if self.clock.elapsed_since(self.started) >= self.deadline {
            self.exhausted = Some("graph_deadline");
            return false;
        }
        true
    }

    pub fn visit(&mut self) -> bool {
        if !self.check() {
            return false;
        }
        if self.visited >= self.max_visited {
            self.exhausted = Some("graph_visited_limit");
            return false;
        }
        self.visited += 1;
        true
    }

    /// Give materialization half the remaining visits, keeping actual work/memory and the
    /// original deadline/cancellation in this same budget. Only the phase's visit limit is
    /// recoverable: memory, deadline and cancellation failures remain terminal.
    pub fn reserve_visits<T>(&mut self, phase: impl FnOnce(&mut Self) -> T) -> (T, bool) {
        let maximum = self.max_visited;
        self.max_visited = self.visited + maximum.saturating_sub(self.visited) / 2;
        let result = phase(self);
        self.max_visited = maximum;
        let partial = self.exhausted == Some("graph_visited_limit") && self.visited < maximum;
        if partial {
            self.exhausted = None;
        }
        (result, partial)
    }

    /// Reserve room for the next query phase. An auxiliary index may have a useful prefix even
    /// when it cannot fit within its own allocation, so only that phase's memory cap is recoverable.
    pub fn reserve_retention<T>(&mut self, phase: impl FnOnce(&mut Self) -> T) -> (T, bool) {
        let limit = self.retention_limit;
        self.retention_limit = self.retained_bytes + (limit - self.retained_bytes) / 2;
        let already_exhausted = self.exhausted.is_some();
        let result = phase(self);
        self.retention_limit = limit;
        let partial = !already_exhausted && self.exhausted == Some("graph_memory_limit");
        if partial {
            self.exhausted = None;
        }
        (result, partial)
    }

    pub fn start_at(&mut self, started: Instant, cancellation: Option<Cancellation>) {
        self.started = started;
        self.cancellation = cancellation;
    }

    /// Carry prior query phases into this budget; neither work nor retained memory resets.
    pub fn absorb_usage(&mut self, prior: &Self) {
        self.started = self.started.min(prior.started);
        self.visited = self.visited.saturating_add(prior.visited);
        self.exhausted = self.exhausted.or(prior.exhausted);
        self.retain(prior.retained_bytes);
        if self.visited > self.max_visited {
            self.exhausted = Some("graph_visited_limit");
        }
    }

    pub fn retain(&mut self, bytes: usize) -> bool {
        match self.retained_bytes.checked_add(bytes) {
            Some(total) if total <= self.retention_limit => {
                self.retained_bytes = total;
                true
            }
            _ => {
                self.exhausted = Some("graph_memory_limit");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::ManualMonotonicClock;

    #[test]
    fn a_phase_keeps_its_original_deadline_and_cancellation_wins_at_expiry() {
        let clock = Arc::new(ManualMonotonicClock::default());
        let started = clock.monotonic_now();
        let limits = QueryLimits {
            max_results: 1,
            max_visited: 10,
            deadline_ms: 5,
        };
        clock.advance(Duration::from_millis(4));
        let mut budget = Budget::with_clock(&limits, clock.clone());
        budget.start_at(started, None);
        assert!(budget.visit());
        let cancellation = Cancellation::new();
        let mut cancelled = Budget::with_clock(&limits, clock.clone());
        cancelled.start_at(started, Some(cancellation.clone()));
        cancellation.cancel();
        clock.advance(Duration::from_millis(1));
        assert!(!budget.visit());
        assert_eq!(budget.exhausted, Some("graph_deadline"));
        assert!(!cancelled.visit());
        assert_eq!(cancelled.exhausted, Some("graph_cancelled"));
    }

    #[test]
    fn a_partial_materialization_preserves_the_global_limit_and_terminal_failures() {
        let limits = QueryLimits {
            max_results: 1,
            max_visited: 10,
            deadline_ms: 300_000,
        };
        let mut budget = Budget::new(&limits);
        let (_, partial) = budget.reserve_visits(|phase| while phase.visit() {});
        assert!(partial);
        assert_eq!(budget.visited, 5);
        for _ in 0..5 {
            assert!(budget.visit());
        }
        assert!(!budget.visit());
        assert_eq!(budget.visited, 10);
        let mut memory = Budget::new(&limits);
        let (_, partial) =
            memory.reserve_visits(|phase| assert!(!phase.retain(MAX_RETAINED_BYTES + 1)));
        assert!(!partial);
        assert_eq!(memory.exhausted, Some("graph_memory_limit"));
        let cancellation = Cancellation::new();
        cancellation.cancel();
        let mut cancelled = Budget::new(&limits);
        cancelled.start_at(Instant::now(), Some(cancellation));
        let (_, partial) = cancelled.reserve_visits(|phase| assert!(!phase.visit()));
        assert!(!partial);
        assert_eq!(cancelled.exhausted, Some("graph_cancelled"));
    }

    #[test]
    fn one_budget_accounts_for_all_phases_and_reports_the_actual_limit() {
        let mut budget = Budget::new(&QueryLimits {
            max_results: 1,
            max_visited: 2,
            deadline_ms: 300_000,
        });
        assert!(budget.visit());
        assert!(budget.visit());
        assert!(!budget.visit());
        assert_eq!(budget.exhausted, Some("graph_visited_limit"));
        assert_eq!(budget.visited, 2);
        let mut memory = Budget::new(&QueryLimits {
            max_results: 1,
            max_visited: 2,
            deadline_ms: 300_000,
        });
        assert!(memory.retain(MAX_RETAINED_BYTES));
        assert!(!memory.retain(1));
        assert_eq!(memory.exhausted, Some("graph_memory_limit"));
    }
}
