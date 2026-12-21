use live_media::{
    ByteClass, Codec, Direction, Frame, FrameCursor, LatestFrameBuffer, LiveStream, ProfileError,
    StopReason, StreamError, StreamProfile, StreamState, TrafficLedger,
};
use std::time::Duration;

fn frame(seq: u64, pts_us: u64, len: usize, codec: Codec, keyframe: bool) -> Frame {
    Frame::new(
        seq,
        pts_us,
        1280,
        720,
        codec,
        keyframe,
        vec![seq as u8; len],
    )
}

fn small_profile() -> StreamProfile {
    StreamProfile {
        max_fps: 10,
        max_bitrate_bps: 100_000,
        max_latency_ms: 100,
        max_task_bytes: 1_000_000,
        max_frame_bytes: 4_096,
        codec: Codec::Synthetic,
    }
}

#[test]
fn profile_validates_and_estimates_budget() {
    let profile = StreamProfile::synthetic_fixture();
    assert_eq!(profile.validate(), Ok(()));
    assert_eq!(profile.min_frame_interval_us(), 33_333);
    assert_eq!(profile.average_frame_bytes(), 8_333);
    assert_eq!(
        profile.max_duration_ms_at_bitrate(),
        (4 * 1024 * 1024u64 * 8 * 1000) / 2_000_000
    );

    let mut invalid = profile.clone();
    invalid.max_fps = 0;
    assert_eq!(invalid.validate(), Err(ProfileError::ZeroFps));
    invalid = profile.clone();
    invalid.max_bitrate_bps = 0;
    assert_eq!(invalid.validate(), Err(ProfileError::ZeroBitrate));
    invalid = profile.clone();
    invalid.max_latency_ms = 0;
    assert_eq!(invalid.validate(), Err(ProfileError::ZeroLatency));
    invalid = profile.clone();
    invalid.max_task_bytes = 0;
    assert_eq!(invalid.validate(), Err(ProfileError::ZeroTaskBytes));
    invalid = profile.clone();
    invalid.max_frame_bytes = 0;
    assert_eq!(invalid.validate(), Err(ProfileError::ZeroFrameBytes));

    assert!(matches!(
        LiveStream::open(invalid),
        Err(StreamError::Profile(_))
    ));
}

#[test]
fn latest_buffer_conflates_without_backlog_and_cursors_are_independent() {
    let buffer = LatestFrameBuffer::new();
    let mut fast = FrameCursor::new();
    let mut slow = FrameCursor::new();

    for seq in 1..=5u64 {
        buffer.publish(frame(seq, seq * 33_333, 1_000, Codec::Synthetic, false));
    }
    assert_eq!(buffer.latest().map(|f| f.seq), Some(5));
    assert_eq!(buffer.stats().published, 5);
    assert_eq!(buffer.stats().replaced, 4);

    let first = fast.poll_buffer(&buffer).expect("fast sees latest");
    assert_eq!(first.frame.seq, 5);
    assert_eq!(first.skipped_since_last, 0);

    for seq in 6..=10u64 {
        buffer.publish(frame(seq, seq * 33_333, 1_000, Codec::Synthetic, false));
    }
    let fast_sample = fast.poll_buffer(&buffer).expect("fast sees new latest");
    assert_eq!(fast_sample.frame.seq, 10);
    assert_eq!(fast_sample.skipped_since_last, 4);
    assert_eq!(fast.stats().taken, 2);
    assert_eq!(fast.stats().skipped, 4);

    // A slow consumer starts later and sees the same latest slot without
    // stealing or being blocked by the fast cursor.
    let slow_first = slow.poll_buffer(&buffer).expect("slow independent");
    assert_eq!(slow_first.frame.seq, 10);
    assert_eq!(slow_first.skipped_since_last, 0);

    buffer.publish(frame(11, 11 * 33_333, 1_000, Codec::Synthetic, false));
    assert_eq!(fast.poll_buffer(&buffer).map(|s| s.frame.seq), Some(11));
    assert_eq!(slow.poll_buffer(&buffer).map(|s| s.frame.seq), Some(11));
    assert_eq!(buffer.latest().map(|f| f.seq), Some(11));
    assert_eq!(buffer.stats().published, 11);
    assert_eq!(buffer.stats().replaced, 10);

    // No new frame means no repeated sample.
    assert!(fast.poll_buffer(&buffer).is_none());

    buffer.close();
    assert!(buffer.is_closed());
    assert!(buffer.wait_latest(Duration::from_millis(2)).is_some());
    buffer.clear();
    assert!(buffer.latest().is_none());
    assert!(buffer.wait_latest(Duration::from_millis(2)).is_none());
}

#[test]
fn stream_throttles_rejects_oversize_and_wrong_codec_without_charging() {
    let mut stream = LiveStream::open(small_profile()).expect("open stream");
    let mut cursor = FrameCursor::new();

    stream
        .publish_frame(frame(1, 0, 1_000, Codec::Synthetic, true), 50)
        .expect("first frame");
    assert_eq!(cursor.poll(&stream).map(|s| s.frame.seq), Some(1));

    let too_soon = stream
        .publish_frame(frame(2, 50_000, 1_000, Codec::Synthetic, false), 50)
        .expect_err("pacing must reject 20 fps frame");
    assert_eq!(
        too_soon,
        StreamError::TooSoon {
            pts_us: 50_000,
            next_allowed_us: 100_000
        }
    );
    assert_eq!(stream.report().frames_throttled, 1);
    assert_eq!(stream.report().ledger.total_bytes, 1_050);

    let oversize = stream
        .publish_frame(frame(3, 100_000, 5_000, Codec::Synthetic, false), 50)
        .expect_err("oversize frame must be rejected");
    assert_eq!(
        oversize,
        StreamError::OversizeFrame {
            size: 5_000,
            max_frame_bytes: 4_096
        }
    );
    assert_eq!(
        stream
            .publish_frame(frame(4, 100_000, 1_000, Codec::H264, false), 50)
            .expect_err("wrong codec"),
        StreamError::WrongCodec {
            actual: Codec::H264,
            expected: Codec::Synthetic
        }
    );
    assert_eq!(stream.report().frames_rejected, 2);
    assert_eq!(stream.report().ledger.total_bytes, 1_050);
    assert!(cursor.poll(&stream).is_none());

    stream
        .publish_frame(frame(5, 100_000, 1_000, Codec::Synthetic, false), 50)
        .expect("frame accepted after rejects");
    let sample = cursor.poll(&stream).expect("cursor advances");
    assert_eq!(sample.frame.seq, 5);
    assert_eq!(sample.skipped_since_last, 3);

    let report = stream.report();
    assert_eq!(report.frames_published, 2);
    assert_eq!(report.buffer_replacements, 1);
    assert_eq!(report.ledger.media_to_agent_bytes, 2_000);
    assert_eq!(report.ledger.overhead_bytes, 100);
    assert_eq!(report.ledger.total_bytes, 2_100);

    let stopped = stream.stop(StopReason::SessionLost);
    assert_eq!(stopped.stop_reason, Some(StopReason::SessionLost));
    assert_eq!(
        stream.state(),
        StreamState::Stopped(StopReason::SessionLost)
    );
    assert!(stream.latest_frame().is_none());
    assert!(cursor.poll(&stream).is_none());
    assert_eq!(
        stream
            .publish_frame(frame(6, 200_000, 1_000, Codec::Synthetic, false), 50)
            .expect_err("stopped stream fails closed"),
        StreamError::Stopped(StopReason::SessionLost)
    );
    assert_eq!(
        stream
            .record_action(16)
            .expect_err("stopped stream fails closed"),
        StreamError::Stopped(StopReason::SessionLost)
    );
    assert_eq!(
        stream.stop(StopReason::Cancelled).stop_reason,
        Some(StopReason::SessionLost),
        "stop is idempotent and preserves the first reason"
    );
}

#[test]
fn budget_enforced_in_both_directions_and_failure_discards_buffer() {
    let mut profile = small_profile();
    profile.max_task_bytes = 9_000;
    let mut stream = LiveStream::open(profile).expect("open stream");

    stream
        .publish_frame(frame(1, 0, 4_000, Codec::Synthetic, true), 1_000)
        .expect("first frame fits");
    let error = stream
        .publish_frame(frame(2, 100_000, 4_000, Codec::Synthetic, false), 1_000)
        .expect_err("second frame exceeds task budget");
    assert_eq!(
        error,
        StreamError::BudgetExceeded {
            requested_bytes: 5_000,
            current_total: 5_000,
            limit_bytes: 9_000
        }
    );
    assert_eq!(
        stream.state(),
        StreamState::Stopped(StopReason::BudgetExceeded)
    );
    assert!(
        stream.latest_frame().is_none(),
        "buffered data discarded on stop"
    );
    assert_eq!(
        stream
            .publish_frame(frame(3, 200_000, 100, Codec::Synthetic, false), 0)
            .expect_err("budget stop is terminal"),
        StreamError::Stopped(StopReason::BudgetExceeded)
    );
    let report = stream.report();
    assert_eq!(report.frames_published, 1);
    assert_eq!(report.frames_rejected, 0);
    assert_eq!(report.stop_reason, Some(StopReason::BudgetExceeded));
    assert_eq!(report.ledger.total_bytes, 5_000);
    assert!(report.within_budget());

    let mut action_profile = small_profile();
    action_profile.max_task_bytes = 100;
    let mut action_stream = LiveStream::open(action_profile).expect("open action stream");
    action_stream.record_action(60).expect("first action fits");
    let action_error = action_stream
        .record_action(50)
        .expect_err("second action exceeds task budget");
    assert_eq!(
        action_error,
        StreamError::BudgetExceeded {
            requested_bytes: 50,
            current_total: 60,
            limit_bytes: 100
        }
    );
    assert_eq!(
        action_stream
            .record_action(1)
            .expect_err("action budget stop is terminal"),
        StreamError::Stopped(StopReason::BudgetExceeded)
    );
    let action_report = action_stream.report();
    assert_eq!(action_report.ledger.control_bytes, 60);
    assert_eq!(action_report.ledger.total_bytes, 60);
    assert_eq!(action_report.stop_reason, Some(StopReason::BudgetExceeded));
}

#[test]
fn ledger_counts_classes_and_rejects_atomically() {
    let mut ledger = TrafficLedger::new(100);
    ledger
        .charge(Direction::ToAgent, ByteClass::MediaPayload, 40)
        .expect("media");
    ledger
        .charge(Direction::FromAgent, ByteClass::ControlMessage, 20)
        .expect("control");
    ledger
        .charge(Direction::FromAgent, ByteClass::TransportOverhead, 30)
        .expect("overhead");

    let snapshot = ledger.snapshot();
    assert_eq!(snapshot.media_to_agent_bytes, 40);
    assert_eq!(snapshot.media_from_agent_bytes, 0);
    assert_eq!(snapshot.control_bytes, 20);
    assert_eq!(snapshot.overhead_bytes, 30);
    assert_eq!(snapshot.total_bytes, 90);
    assert_eq!(snapshot.limit_bytes, 100);
    assert!(snapshot.within_budget());
    assert_eq!(ledger.remaining_bytes(), 10);
    assert!(ledger.can_afford(10));
    assert!(!ledger.can_afford(11));

    let rejected = ledger
        .charge(Direction::ToAgent, ByteClass::MediaPayload, 11)
        .expect_err("one byte over limit");
    assert_eq!(
        rejected,
        live_media::BudgetExceeded {
            requested_bytes: 11,
            current_total: 90,
            limit_bytes: 100
        }
    );
    assert_eq!(ledger.total_bytes(), 90, "rejected charge must not mutate");
    assert!(ledger
        .charge(Direction::ToAgent, ByteClass::MediaPayload, u64::MAX)
        .is_err());
    assert_eq!(ledger.total_bytes(), 90);
}
