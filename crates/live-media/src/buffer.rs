use crate::frame::Frame;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublishOutcome {
    pub replaced_pending: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferStats {
    pub published: u64,
    /// Frames overwritten in the slot before any consumer took them.  This is
    /// a property of latest-frame-only retention, not a consumer backlog.
    pub replaced: u64,
}

struct Inner {
    latest: Option<Frame>,
    published: u64,
    replaced: u64,
    closed: bool,
}

/// Bounded single-slot buffer.  Publishing never blocks and never grows a
/// queue: a new frame atomically replaces the previous one.  Consumers sample
/// `latest()` at their own cadence; memory stays bounded by one frame.
pub struct LatestFrameBuffer {
    inner: Mutex<Inner>,
    changed: Condvar,
}

impl Default for LatestFrameBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl LatestFrameBuffer {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(Inner {
                latest: None,
                published: 0,
                replaced: 0,
                closed: false,
            }),
            changed: Condvar::new(),
        }
    }

    pub fn publish(&self, frame: Frame) -> PublishOutcome {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let replaced_pending = inner.latest.is_some();
        if replaced_pending {
            inner.replaced += 1;
        }
        inner.latest = Some(frame);
        inner.published += 1;
        self.changed.notify_all();
        PublishOutcome { replaced_pending }
    }

    /// Clone the latest frame handle, if any.
    pub fn latest(&self) -> Option<Frame> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .latest
            .clone()
    }

    /// Wait up to `timeout` for a frame.  Used by a consumer thread, not by
    /// the deterministic single-thread fixture.
    pub fn wait_latest(&self, timeout: Duration) -> Option<Frame> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.latest.is_none() && !inner.closed {
            let (guard, _) = self
                .changed
                .wait_timeout(inner, timeout)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
        }
        inner.latest.clone()
    }

    pub fn stats(&self) -> BufferStats {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        BufferStats {
            published: inner.published,
            replaced: inner.replaced,
        }
    }

    pub fn clear(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.latest = None;
        self.changed.notify_all();
    }

    pub fn close(&self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.closed = true;
        self.changed.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed
    }
}
