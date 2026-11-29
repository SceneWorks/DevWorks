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
}

/// The native monotonic timeline used by platform transports and wait primitives.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemMonotonicClock;

impl MonotonicClock for SystemMonotonicClock {
    fn monotonic_now(&self) -> Instant {
        Instant::now()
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
