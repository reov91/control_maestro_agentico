use crate::buffer::LatestFrameBuffer;
use crate::frame::Frame;
use crate::ledger::{BudgetExceeded, ByteClass, Direction, LedgerSnapshot, TrafficLedger};
use crate::profile::{Codec, ProfileError, StreamProfile};
use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopReason {
    Completed,
    Cancelled,
    SessionLost,
    BudgetExceeded,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            StopReason::Completed => "completed",
            StopReason::Cancelled => "cancelled",
            StopReason::SessionLost => "session_lost",
            StopReason::BudgetExceeded => "budget_exceeded",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamState {
    Active,
    Stopped(StopReason),
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum StreamError {
    #[error(transparent)]
    Profile(#[from] ProfileError),
    #[error("stream stopped: {0:?}")]
    Stopped(StopReason),
    #[error("frame of {size} bytes exceeds max_frame_bytes {max_frame_bytes}")]
    OversizeFrame { size: usize, max_frame_bytes: u32 },
    #[error("frame codec {actual:?} does not match profile codec {expected:?}")]
    WrongCodec { actual: Codec, expected: Codec },
    #[error("frame pts {pts_us} us is earlier than next allowed {next_allowed_us} us")]
    TooSoon { pts_us: u64, next_allowed_us: u64 },
    #[error(
        "byte budget exceeded while charging {requested_bytes} bytes: total {current_total} + request over limit {limit_bytes}"
    )]
    BudgetExceeded {
        requested_bytes: u64,
        current_total: u64,
        limit_bytes: u64,
    },
}

impl From<BudgetExceeded> for StreamError {
    fn from(error: BudgetExceeded) -> Self {
        StreamError::BudgetExceeded {
            requested_bytes: error.requested_bytes,
            current_total: error.current_total,
            limit_bytes: error.limit_bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamReport {
    pub stop_reason: Option<StopReason>,
    pub frames_published: u64,
    pub frames_rejected: u64,
    pub frames_throttled: u64,
    pub buffer_replacements: u64,
    pub ledger: LedgerSnapshot,
}

impl StreamReport {
    pub fn within_budget(&self) -> bool {
        self.ledger.within_budget()
    }
}

/// Live profile state machine.  There is intentionally no reconnect method:
/// once stopped, every publish/action call returns `StreamError::Stopped`.
pub struct LiveStream {
    profile: StreamProfile,
    buffer: LatestFrameBuffer,
    ledger: TrafficLedger,
    state: StreamState,
    frames_published: u64,
    frames_rejected: u64,
    frames_throttled: u64,
    last_published_pts_us: Option<u64>,
}

impl LiveStream {
    pub fn open(profile: StreamProfile) -> Result<Self, StreamError> {
        profile.validate()?;
        let ledger = TrafficLedger::new(profile.max_task_bytes);
        Ok(Self {
            profile,
            buffer: LatestFrameBuffer::new(),
            ledger,
            state: StreamState::Active,
            frames_published: 0,
            frames_rejected: 0,
            frames_throttled: 0,
            last_published_pts_us: None,
        })
    }

    pub fn profile(&self) -> &StreamProfile {
        &self.profile
    }

    pub fn state(&self) -> StreamState {
        self.state
    }

    pub fn is_active(&self) -> bool {
        self.state == StreamState::Active
    }

    pub fn latest_frame(&self) -> Option<Frame> {
        if !self.is_active() {
            return None;
        }
        self.buffer.latest()
    }

    pub fn buffer_stats(&self) -> crate::buffer::BufferStats {
        self.buffer.stats()
    }

    /// Publish one compressed frame.  Oversize/wrong-codec/too-soon frames are
    /// rejected without consuming budget and without stopping the stream.
    /// Budget exhaustion stops the stream, drops buffered data and fails
    /// closed; subsequent operations return `Stopped(BudgetExceeded)`.
    pub fn publish_frame(
        &mut self,
        frame: Frame,
        transport_overhead_bytes: u64,
    ) -> Result<(), StreamError> {
        self.ensure_active()?;
        let size = frame.payload_len();
        if size > self.profile.max_frame_bytes as usize {
            self.frames_rejected += 1;
            return Err(StreamError::OversizeFrame {
                size,
                max_frame_bytes: self.profile.max_frame_bytes,
            });
        }
        if frame.codec != self.profile.codec {
            self.frames_rejected += 1;
            return Err(StreamError::WrongCodec {
                actual: frame.codec,
                expected: self.profile.codec,
            });
        }
        if let Some(last_pts) = self.last_published_pts_us {
            let next_allowed_us = last_pts.saturating_add(self.profile.min_frame_interval_us());
            if frame.pts_us < next_allowed_us {
                self.frames_throttled += 1;
                return Err(StreamError::TooSoon {
                    pts_us: frame.pts_us,
                    next_allowed_us,
                });
            }
        }

        let needed = u64::try_from(size)
            .unwrap_or(u64::MAX)
            .saturating_add(transport_overhead_bytes);
        if !self.ledger.can_afford(needed) {
            return Err(self.fail_budget(needed));
        }
        self.ledger
            .charge(Direction::ToAgent, ByteClass::MediaPayload, size as u64)?;
        self.ledger.charge(
            Direction::ToAgent,
            ByteClass::TransportOverhead,
            transport_overhead_bytes,
        )?;
        self.last_published_pts_us = Some(frame.pts_us);
        self.buffer.publish(frame);
        self.frames_published += 1;
        Ok(())
    }

    /// Charge control/action bytes sent from the agent toward the game.
    pub fn record_action(&mut self, bytes: u64) -> Result<(), StreamError> {
        self.ensure_active()?;
        if let Err(error) =
            self.ledger
                .charge(Direction::FromAgent, ByteClass::ControlMessage, bytes)
        {
            let _ = self.fail_budget(bytes);
            return Err(error.into());
        }
        Ok(())
    }

    /// Stop the stream.  Idempotent: a second call preserves the first
    /// reason.  Buffered frame data is discarded and late operations fail.
    pub fn stop(&mut self, reason: StopReason) -> StreamReport {
        if self.state == StreamState::Active {
            self.state = StreamState::Stopped(reason);
        }
        self.buffer.close();
        self.buffer.clear();
        self.report()
    }

    pub fn report(&self) -> StreamReport {
        let stop_reason = match self.state {
            StreamState::Active => None,
            StreamState::Stopped(reason) => Some(reason),
        };
        StreamReport {
            stop_reason,
            frames_published: self.frames_published,
            frames_rejected: self.frames_rejected,
            frames_throttled: self.frames_throttled,
            buffer_replacements: self.buffer.stats().replaced,
            ledger: self.ledger.snapshot(),
        }
    }

    fn ensure_active(&self) -> Result<(), StreamError> {
        match self.state {
            StreamState::Active => Ok(()),
            StreamState::Stopped(reason) => Err(StreamError::Stopped(reason)),
        }
    }

    fn fail_budget(&mut self, requested_bytes: u64) -> StreamError {
        let current_total = self.ledger.total_bytes();
        let limit_bytes = self.ledger.limit_bytes();
        self.state = StreamState::Stopped(StopReason::BudgetExceeded);
        self.buffer.close();
        self.buffer.clear();
        StreamError::BudgetExceeded {
            requested_bytes,
            current_total,
            limit_bytes,
        }
    }
}

#[derive(Clone, Debug)]
pub struct CursorSample {
    pub frame: Frame,
    pub skipped_since_last: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CursorStats {
    pub taken: u64,
    pub skipped: u64,
    pub last_seq: Option<u64>,
}

/// Independent consumer cursor over a [`LiveStream`].  Each cursor samples
/// the latest retained frame at its own cadence and reports how many
/// intermediate sequence numbers it skipped.  Multiple cursors (fast local
/// controller, slow planner) never steal frames from each other and never
/// create a queue.
#[derive(Clone, Debug, Default)]
pub struct FrameCursor {
    last_seq: Option<u64>,
    taken: u64,
    skipped: u64,
}

impl FrameCursor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn poll(&mut self, stream: &LiveStream) -> Option<CursorSample> {
        let frame = stream.latest_frame()?;
        self.consume(frame)
    }

    /// Poll a raw slot directly.  Used by buffer-level tests and available for
    /// adapters that want to apply their own lifecycle policy around the slot.
    pub fn poll_buffer(&mut self, buffer: &LatestFrameBuffer) -> Option<CursorSample> {
        let frame = buffer.latest()?;
        self.consume(frame)
    }

    fn consume(&mut self, frame: Frame) -> Option<CursorSample> {
        if let Some(last) = self.last_seq {
            if frame.seq <= last {
                return None;
            }
            let skipped_since_last = frame.seq - last - 1;
            self.last_seq = Some(frame.seq);
            self.skipped += skipped_since_last;
            self.taken += 1;
            Some(CursorSample {
                frame,
                skipped_since_last,
            })
        } else {
            self.last_seq = Some(frame.seq);
            self.taken += 1;
            Some(CursorSample {
                frame,
                skipped_since_last: 0,
            })
        }
    }

    pub fn stats(&self) -> CursorStats {
        CursorStats {
            taken: self.taken,
            skipped: self.skipped,
            last_seq: self.last_seq,
        }
    }
}
