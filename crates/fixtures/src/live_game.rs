//! Deterministic synthetic game fixture for the live-perception prototype.
//!
//! This is **not** a real codec or renderer.  It models an opaque game whose
//! compressed frames carry a small state header for the local loop and
//! H.264-like payload sizes (keyframes larger than inter frames, about
//! 1.6 Mbps at 30 fps).  That is enough to exercise:
//!
//! * latest-frame-only conflation for a fast local controller (30 Hz) and a
//!   slow planner (2 Hz) reading the same stream independently;
//! * measured observation latency on a substitute [`ManualClock`];
//! * two-direction byte accounting (media to agent + control from agent +
//!   explicit transport overhead) under one task limit;
//! * deterministic clean completion of the stream.
//!
//! Real capture/encode adapters replace the frame producer later without
//! changing these budget and cursor rules.

use live_media::{
    Clock, Codec, CursorStats, Frame, FrameCursor, LiveStream, ManualClock, StopReason,
    StreamError, StreamProfile, StreamReport,
};
use thiserror::Error;

const HEADER_LEN: usize = 16;
const MAGIC: [u8; 4] = *b"CMGF";
const KEYFRAME_BYTES: usize = 24_000;
const TARGETS: [i32; 5] = [-160, 120, 0, 180, -100];
const PLAYER_STEP: i32 = 16;
const POSITION_LIMIT: i32 = 250;
const TOLERANCE: i32 = 10;

#[derive(Clone, Debug)]
pub struct SimGameConfig {
    /// Simulation/render ticks per second.
    pub tick_hz: u32,
    /// Frames published into the live stream per second.
    pub stream_fps: u32,
    /// Fast local controller poll/cadence.
    pub fast_hz: u32,
    /// Slow planner sample cadence.
    pub planner_hz: u32,
    pub duration_ms: u64,
    pub profile: StreamProfile,
    /// Keyframe interval in published frames.
    pub gop_frames: u32,
    /// Control bytes recorded per fast action.
    pub action_bytes: u64,
    /// Explicit transport overhead charged per published frame.
    pub overhead_bytes_per_frame: u64,
}

impl Default for SimGameConfig {
    fn default() -> Self {
        Self {
            tick_hz: 60,
            stream_fps: 30,
            fast_hz: 30,
            planner_hz: 2,
            duration_ms: 10_000,
            profile: StreamProfile::synthetic_fixture(),
            gop_frames: 60,
            action_bytes: 16,
            overhead_bytes_per_frame: 64,
        }
    }
}

impl SimGameConfig {
    pub fn validate(&self) -> Result<(), LiveSimError> {
        for (name, value) in [
            ("tick_hz", self.tick_hz),
            ("stream_fps", self.stream_fps),
            ("fast_hz", self.fast_hz),
            ("planner_hz", self.planner_hz),
        ] {
            if value == 0 {
                return Err(LiveSimError::Config(format!("{name} must be > 0")));
            }
        }
        if self.duration_ms == 0 {
            return Err(LiveSimError::Config(
                "duration_ms must be greater than zero".to_string(),
            ));
        }
        if self.gop_frames == 0 {
            return Err(LiveSimError::Config(
                "gop_frames must be greater than zero".to_string(),
            ));
        }
        if !self.tick_hz.is_multiple_of(self.stream_fps)
            || !self.tick_hz.is_multiple_of(self.fast_hz)
            || !self.tick_hz.is_multiple_of(self.planner_hz)
        {
            return Err(LiveSimError::Config(
                "tick_hz must be divisible by stream_fps, fast_hz and planner_hz".to_string(),
            ));
        }
        if u32::from(self.profile.max_fps) < self.stream_fps {
            return Err(LiveSimError::Config(format!(
                "profile max_fps {} is lower than stream_fps {}",
                self.profile.max_fps, self.stream_fps
            )));
        }
        Ok(())
    }

    pub fn total_ticks(&self) -> u64 {
        self.duration_ms
            .saturating_mul(u64::from(self.tick_hz))
            .saturating_div(1000)
    }

    pub fn tick_duration_us(&self) -> u64 {
        // Round up so fractional-Hz ticks (e.g. 60 Hz) never arrive slightly
        // before the profile's minimum frame interval.
        let hz = u64::from(self.tick_hz.max(1));
        1_000_000_u64.div_ceil(hz)
    }
}

#[derive(Debug, Error)]
pub enum LiveSimError {
    #[error(transparent)]
    Stream(#[from] StreamError),
    #[error("invalid simulation config: {0}")]
    Config(String),
    #[error("malformed synthetic frame: {0}")]
    MalformedFrame(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveSimulationReport {
    pub stream: StreamReport,
    pub fast: CursorStats,
    pub slow: CursorStats,
    pub fast_polls: u64,
    pub planner_polls: u64,
    pub latency_p50_us: u64,
    pub latency_p95_us: u64,
    pub latency_max_us: u64,
    pub max_latency_allowed_us: u64,
    pub score: u32,
    pub final_player_x: i32,
    pub final_target_x: i32,
    pub total_ticks: u64,
}

impl LiveSimulationReport {
    pub fn latency_within_profile(&self) -> bool {
        self.latency_p95_us <= self.max_latency_allowed_us
    }
}

struct FrameState {
    player_x: i32,
    target_x: i32,
}

fn target_at(config: &SimGameConfig, tick: u64) -> i32 {
    let period = u64::from(config.tick_hz).saturating_mul(2).max(1);
    let stage = ((tick / period) as usize) % TARGETS.len();
    TARGETS[stage]
}

fn build_synthetic_frame(
    config: &SimGameConfig,
    seq: u64,
    pts_us: u64,
    player_x: i32,
    target_x: i32,
    score: u32,
) -> Frame {
    let keyframe = seq
        .saturating_sub(1)
        .is_multiple_of(u64::from(config.gop_frames.max(1)));
    let payload_len = if keyframe {
        KEYFRAME_BYTES
    } else {
        6_000 + ((seq % 5) as usize) * 300
    };
    let mut payload = vec![0u8; payload_len.max(HEADER_LEN)];
    payload[0..4].copy_from_slice(&MAGIC);
    payload[4..8].copy_from_slice(&player_x.to_le_bytes());
    payload[8..12].copy_from_slice(&target_x.to_le_bytes());
    payload[12..16].copy_from_slice(&score.to_le_bytes());
    let fill = (seq as u8).wrapping_mul(31).wrapping_add(17);
    for byte in &mut payload[HEADER_LEN..] {
        *byte = fill;
    }
    Frame::new(seq, pts_us, 1280, 720, Codec::Synthetic, keyframe, payload)
}

fn decode_synthetic_frame(frame: &Frame) -> Result<FrameState, LiveSimError> {
    if frame.payload.len() < HEADER_LEN {
        return Err(LiveSimError::MalformedFrame(format!(
            "frame {} payload too short: {}",
            frame.seq,
            frame.payload.len()
        )));
    }
    if frame.payload[0..4] != MAGIC {
        return Err(LiveSimError::MalformedFrame(format!(
            "frame {} has wrong magic",
            frame.seq
        )));
    }
    let player_x = i32::from_le_bytes([
        frame.payload[4],
        frame.payload[5],
        frame.payload[6],
        frame.payload[7],
    ]);
    let target_x = i32::from_le_bytes([
        frame.payload[8],
        frame.payload[9],
        frame.payload[10],
        frame.payload[11],
    ]);
    Ok(FrameState { player_x, target_x })
}

/// Run the deterministic live-perception simulation.
///
/// The fast local controller reads the latest frame (not direct game state),
/// picks an action and charges its control bytes.  The slow planner polls the
/// same stream at 2 Hz with its own cursor and only sees the latest frame.
pub fn run_live_simulation(config: &SimGameConfig) -> Result<LiveSimulationReport, LiveSimError> {
    config.validate()?;
    let mut stream = LiveStream::open(config.profile.clone())?;

    let total_ticks = config.total_ticks();
    let tick_us = config.tick_duration_us();
    let capture_every = u64::from(config.tick_hz / config.stream_fps);
    let fast_every = u64::from(config.tick_hz / config.fast_hz);
    let planner_every = u64::from(config.tick_hz / config.planner_hz);

    let mut clock = ManualClock::new(0);
    let mut fast_cursor = FrameCursor::new();
    let mut slow_cursor = FrameCursor::new();
    let mut fast_latencies = Vec::new();
    let mut fast_polls = 0u64;
    let mut planner_polls = 0u64;

    let mut player_x = 0i32;
    let mut score = 0u32;
    let mut pending_action: Option<i32> = None;
    let mut seq = 0u64;
    let mut last_target = target_at(config, 0);

    for tick in 0..total_ticks {
        let now_us = clock.now_us();
        let target_x = target_at(config, tick);
        last_target = target_x;

        // Input from the previous fast loop tick takes effect on this tick.
        if let Some(action) = pending_action.take() {
            player_x = (player_x + action * PLAYER_STEP).clamp(-POSITION_LIMIT, POSITION_LIMIT);
        }
        if (player_x - target_x).abs() <= TOLERANCE {
            score = score.wrapping_add(1);
        }

        // Capture/encode at stream_fps, independent of render/capture ticks.
        if tick % capture_every == 0 {
            seq += 1;
            let frame = build_synthetic_frame(config, seq, now_us, player_x, target_x, score);
            stream.publish_frame(frame, config.overhead_bytes_per_frame)?;
        }

        // Fast local loop: one tick after each capture so latency is visible.
        if tick % fast_every == fast_every - 1 {
            fast_polls += 1;
            if let Some(sample) = fast_cursor.poll(&stream) {
                fast_latencies.push(now_us.saturating_sub(sample.frame.pts_us));
                let state = decode_synthetic_frame(&sample.frame)?;
                let action = (state.target_x - state.player_x).signum();
                stream.record_action(config.action_bytes)?;
                pending_action = Some(action);
            }
        }

        // Slow planner: low-rate independent cursor over the same latest slot.
        if (tick + 1) % planner_every == 0 {
            planner_polls += 1;
            let _ = slow_cursor.poll(&stream);
        }

        clock.advance_us(tick_us);
    }

    let stream_report = stream.stop(StopReason::Completed);
    fast_latencies.sort_unstable();
    let latency_p50_us = percentile(&fast_latencies, 50);
    let latency_p95_us = percentile(&fast_latencies, 95);
    let latency_max_us = fast_latencies.last().copied().unwrap_or(0);

    Ok(LiveSimulationReport {
        stream: stream_report,
        fast: fast_cursor.stats(),
        slow: slow_cursor.stats(),
        fast_polls,
        planner_polls,
        latency_p50_us,
        latency_p95_us,
        latency_max_us,
        max_latency_allowed_us: u64::from(config.profile.max_latency_ms) * 1000,
        score,
        final_player_x: player_x,
        final_target_x: last_target,
        total_ticks,
    })
}

fn percentile(sorted: &[u64], percent: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = (percent * sorted.len()).div_ceil(100).max(1) - 1;
    sorted[rank.min(sorted.len() - 1)]
}
