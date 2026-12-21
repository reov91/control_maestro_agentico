use std::time::Instant;

/// Substitutable monotonic clock.  Values are microseconds on a task-local
/// timeline; tests use [`ManualClock`] to stay deterministic.
pub trait Clock {
    fn now_us(&self) -> u64;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManualClock {
    now_us: u64,
}

impl ManualClock {
    pub fn new(start_us: u64) -> Self {
        Self { now_us: start_us }
    }

    pub fn advance_us(&mut self, delta_us: u64) {
        self.now_us = self.now_us.saturating_add(delta_us);
    }

    pub fn set(&mut self, now_us: u64) {
        self.now_us = now_us;
    }
}

impl Clock for ManualClock {
    fn now_us(&self) -> u64 {
        self.now_us
    }
}

#[derive(Debug)]
pub struct SystemClock {
    start: Instant,
}

impl SystemClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now_us(&self) -> u64 {
        let elapsed = self.start.elapsed();
        u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
    }
}
