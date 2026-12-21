use thiserror::Error;

/// Codec label attached to frames.  `Synthetic` exists only for deterministic
/// fixtures that model compressed payload sizes without running a codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Av1,
    Vp9,
    Synthetic,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Av1 => "av1",
            Codec::Vp9 => "vp9",
            Codec::Synthetic => "synthetic",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProfileError {
    #[error("max_fps must be greater than zero")]
    ZeroFps,
    #[error("max_bitrate_bps must be greater than zero")]
    ZeroBitrate,
    #[error("max_latency_ms must be greater than zero")]
    ZeroLatency,
    #[error("max_task_bytes must be greater than zero")]
    ZeroTaskBytes,
    #[error("max_frame_bytes must be greater than zero")]
    ZeroFrameBytes,
}

/// Per-task live profile.  The 16 KiB snapshot budget does not apply here:
/// live streams are bounded by bitrate, latency and a separate task total.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamProfile {
    pub max_fps: u16,
    pub max_bitrate_bps: u64,
    pub max_latency_ms: u32,
    pub max_task_bytes: u64,
    pub max_frame_bytes: u32,
    pub codec: Codec,
}

impl StreamProfile {
    pub fn validate(&self) -> Result<(), ProfileError> {
        if self.max_fps == 0 {
            return Err(ProfileError::ZeroFps);
        }
        if self.max_bitrate_bps == 0 {
            return Err(ProfileError::ZeroBitrate);
        }
        if self.max_latency_ms == 0 {
            return Err(ProfileError::ZeroLatency);
        }
        if self.max_task_bytes == 0 {
            return Err(ProfileError::ZeroTaskBytes);
        }
        if self.max_frame_bytes == 0 {
            return Err(ProfileError::ZeroFrameBytes);
        }
        Ok(())
    }

    /// Minimum frame pacing interval derived from `max_fps`.
    pub fn min_frame_interval_us(&self) -> u64 {
        1_000_000 / u64::from(self.max_fps).max(1)
    }

    /// Average payload budget per frame at the profile bitrate.  Bursts are
    /// still bounded by `max_frame_bytes` and the task ledger.
    pub fn average_frame_bytes(&self) -> u64 {
        self.max_bitrate_bps / 8 / u64::from(self.max_fps).max(1)
    }

    /// Conservative task duration at constant bitrate (diagnostic only).
    pub fn max_duration_ms_at_bitrate(&self) -> u64 {
        if self.max_bitrate_bps == 0 {
            return 0;
        }
        // bytes * 8 bits / bits-per-second, converted to milliseconds
        self.max_task_bytes
            .saturating_mul(8)
            .saturating_mul(1000)
            .saturating_div(self.max_bitrate_bps.max(1))
    }

    pub fn synthetic_fixture() -> Self {
        Self {
            max_fps: 30,
            max_bitrate_bps: 2_000_000,
            max_latency_ms: 100,
            max_task_bytes: 4 * 1024 * 1024,
            max_frame_bytes: 64 * 1024,
            codec: Codec::Synthetic,
        }
    }
}
