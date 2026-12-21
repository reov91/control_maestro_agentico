//! Live perception primitives for control tasks (stage 1 prototype).
//!
//! This crate implements the deterministic, transport-agnostic pieces of the
//! live profile described in `docs/adr/0001-percepcion-en-vivo.md`:
//!
//! * [`profile::StreamProfile`]: fps / bitrate / latency / byte budget;
//! * [`frame::Frame`]: shared, immutable compressed-frame handle;
//! * [`buffer::LatestFrameBuffer`]: bounded latest-frame-only slot;
//! * [`ledger::TrafficLedger`]: explicit accounting in both directions;
//! * [`stream::LiveStream`] and [`stream::FrameCursor`]: fail-closed stream
//!   lifecycle and independent latest-frame consumers (fast loop + slow
//!   planner);
//! * [`clock::ManualClock`]: substitute clock for deterministic tests.
//!
//! It deliberately does not contain a video codec, X11/PipeWire capture or a
//! network transport.  Those adapters plug into these contracts later; the
//! stage-1 fixture uses synthetic H.264-like payload sizes to exercise the
//! budget, conflation, latency and cancellation rules.

pub mod buffer;
pub mod clock;
pub mod frame;
pub mod ledger;
pub mod profile;
pub mod stream;

pub use buffer::{BufferStats, LatestFrameBuffer, PublishOutcome};
pub use clock::{Clock, ManualClock, SystemClock};
pub use frame::Frame;
pub use ledger::{BudgetExceeded, ByteClass, Direction, LedgerSnapshot, TrafficLedger};
pub use profile::{Codec, ProfileError, StreamProfile};
pub use stream::{
    CursorSample, CursorStats, FrameCursor, LiveStream, StopReason, StreamError, StreamReport,
    StreamState,
};
