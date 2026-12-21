use crate::profile::Codec;
use std::fmt;
use std::sync::Arc;

/// Immutable frame handle.  Cloning is cheap and shares the compressed
/// payload via `Arc`; it never copies the buffer.
#[derive(Clone)]
pub struct Frame {
    pub seq: u64,
    /// Presentation timestamp in microseconds on the stream timeline.
    pub pts_us: u64,
    pub width: u16,
    pub height: u16,
    pub codec: Codec,
    pub keyframe: bool,
    pub payload: Arc<[u8]>,
}

impl Frame {
    pub fn new(
        seq: u64,
        pts_us: u64,
        width: u16,
        height: u16,
        codec: Codec,
        keyframe: bool,
        payload: impl Into<Arc<[u8]>>,
    ) -> Self {
        Self {
            seq,
            pts_us,
            width,
            height,
            codec,
            keyframe,
            payload: payload.into(),
        }
    }

    pub fn payload_len(&self) -> usize {
        self.payload.len()
    }
}

impl fmt::Debug for Frame {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Frame")
            .field("seq", &self.seq)
            .field("pts_us", &self.pts_us)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("codec", &self.codec)
            .field("keyframe", &self.keyframe)
            .field("payload_len", &self.payload.len())
            .finish()
    }
}
