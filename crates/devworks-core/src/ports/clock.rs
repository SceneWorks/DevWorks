use std::time::{Duration, Instant};

/// Supplies time for in-process elapsed measurements and deadlines. Its instants share
/// one monotonic timeline with the code that interprets them and are never persisted.
pub trait MonotonicClock: Send + Sync {
    fn monotonic_now(&self) -> Instant;

    fn elapsed_since(&self, start: Instant) -> Duration {
        self.monotonic_now().saturating_duration_since(start)
    }

    fn remaining_until(&self, deadline: Instant) -> Duration {
        deadline.saturating_duration_since(self.monotonic_now())
    }

    /// Project a deadline onto the native timeline for code that uses OS waits.
    /// A caller spanning multiple waits keeps the original native maximum.
    fn native_deadline(&self, deadline: Instant) -> Instant {
        let remaining = self.remaining_until(deadline);
        SystemMonotonicClock.monotonic_now() + remaining
    }
}

/// The native monotonic timeline used by platform transports and wait primitives.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMonotonicClock;

impl MonotonicClock for SystemMonotonicClock {
    fn monotonic_now(&self) -> Instant {
        Instant::now()
    }

    fn native_deadline(&self, deadline: Instant) -> Instant {
        deadline
    }
}

/// A core deadline with a fixed native bound. The injected clock may end work sooner.
#[derive(Clone, Copy)]
pub struct MonotonicDeadline {
    logical: Instant,
    native: Instant,
}

impl MonotonicDeadline {
    pub fn new(clock: &dyn MonotonicClock, logical: Instant) -> Self {
        Self {
            logical,
            native: clock.native_deadline(logical),
        }
    }

    pub fn capped(self, clock: &dyn MonotonicClock, bound: Duration) -> Self {
        let logical = self.logical.min(clock.monotonic_now() + bound);
        Self {
            logical,
            native: self.native.min(clock.native_deadline(logical)),
        }
    }

    pub fn native(self, clock: &dyn MonotonicClock) -> Instant {
        self.native.min(clock.native_deadline(self.logical))
    }

    pub fn remaining(self, clock: &dyn MonotonicClock) -> Duration {
        clock
            .remaining_until(self.logical)
            .min(SystemMonotonicClock.remaining_until(self.native))
    }

    pub fn expired(self, clock: &dyn MonotonicClock) -> bool {
        self.remaining(clock).is_zero()
    }
}

/// Time advanced by the test. It changes deadline observations without waking native waits.
#[cfg(any(test, feature = "test-support"))]
pub struct ManualMonotonicClock(std::sync::Mutex<Instant>);

#[cfg(any(test, feature = "test-support"))]
impl Default for ManualMonotonicClock {
    fn default() -> Self {
        Self(std::sync::Mutex::new(SystemMonotonicClock.monotonic_now()))
    }
}

#[cfg(any(test, feature = "test-support"))]
impl ManualMonotonicClock {
    pub fn advance(&self, by: Duration) {
        *self.0.lock().expect("manual monotonic clock") += by;
    }
}

#[cfg(any(test, feature = "test-support"))]
impl MonotonicClock for ManualMonotonicClock {
    fn monotonic_now(&self) -> Instant {
        *self.0.lock().expect("manual monotonic clock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_deadlines_translate_remaining_time_and_keep_the_original_cap() {
        let clock = ManualMonotonicClock::default();
        clock.advance(Duration::from_secs(3_600));
        let budget = Duration::from_secs(10);
        let logical = clock.monotonic_now() + budget;
        let before = SystemMonotonicClock.monotonic_now();
        let deadline = MonotonicDeadline::new(&clock, logical);
        let after = SystemMonotonicClock.monotonic_now();
        let native = deadline.native(&clock);
        assert!(native >= before + budget && native <= after + budget);
        assert_eq!(deadline.native(&clock), native);
        assert_eq!(SystemMonotonicClock.native_deadline(after), after);
        clock.advance(budget);
        assert!(deadline.expired(&clock));
        assert!(deadline.native(&clock) < native);
    }
}
