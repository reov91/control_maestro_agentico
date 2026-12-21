use fixtures::live_game::{run_live_simulation, LiveSimError, SimGameConfig};
use live_media::{StopReason, StreamError};

fn expected_media_bytes(frames: u64, gop_frames: u64) -> u64 {
    let mut total = 0u64;
    for seq in 1..=frames {
        let keyframe = (seq - 1) % gop_frames == 0;
        let size = if keyframe {
            24_000
        } else {
            6_000 + (seq % 5) * 300
        };
        total += size;
    }
    total
}

#[test]
fn synthetic_game_runs_live_profile_with_fast_and_slow_cursors() {
    let config = SimGameConfig::default();
    let report = run_live_simulation(&config).expect("deterministic live simulation");

    assert_eq!(report.stream.stop_reason, Some(StopReason::Completed));
    assert_eq!(report.total_ticks, 600);
    assert_eq!(report.fast_polls, 300);
    assert_eq!(report.planner_polls, 20);

    // 60 Hz game, 30 fps stream, 10 s => 300 captured frames.
    assert_eq!(report.stream.frames_published, 300);
    assert_eq!(report.stream.frames_rejected, 0);
    assert_eq!(report.stream.frames_throttled, 0);
    assert_eq!(report.stream.buffer_replacements, 299);

    // Fast local loop keeps up at 30 Hz: every frame is observed, no skips.
    assert_eq!(report.fast.taken, 300);
    assert_eq!(report.fast.skipped, 0);
    assert_eq!(report.fast.last_seq, Some(300));

    // Slow planner samples the same latest slot at 2 Hz: it sees 20 frames
    // and skips intermediate ones instead of building a backlog.
    assert_eq!(report.slow.taken, 20);
    assert_eq!(report.slow.skipped, 266);
    assert_eq!(report.slow.last_seq, Some(300));

    // Frame captured at an even tick, polled one tick (16.7 ms) later.
    assert_eq!(report.latency_p50_us, 16_667);
    assert_eq!(report.latency_p95_us, 16_667);
    assert_eq!(report.latency_max_us, 16_667);
    assert_eq!(report.max_latency_allowed_us, 100_000);
    assert!(report.latency_within_profile());

    // Two-direction accounting with explicit overhead and a single task cap.
    let expected_media = expected_media_bytes(300, 60);
    let expected_control = 300 * 16;
    let expected_overhead = 300 * 64;
    let ledger = &report.stream.ledger;
    assert_eq!(ledger.media_to_agent_bytes, expected_media);
    assert_eq!(ledger.media_from_agent_bytes, 0);
    assert_eq!(ledger.control_bytes, expected_control);
    assert_eq!(ledger.overhead_bytes, expected_overhead);
    assert_eq!(
        ledger.total_bytes,
        expected_media + expected_control + expected_overhead
    );
    assert_eq!(ledger.limit_bytes, config.profile.max_task_bytes);
    assert!(report.stream.within_budget());
    assert!(ledger.total_bytes > 1_500_000 && ledger.total_bytes < 3_000_000);

    // The local controller actually closes the loop using only the frame
    // header: the player tracks targets and scores while it does so.
    assert!(report.score > 300, "score was {}", report.score);
    assert_eq!(report.final_target_x, -100);
    // Bang-bang controller with a 16-unit step: tracking error stays within
    // one step even at the arbitrary end of the run.
    assert!(
        (report.final_player_x - report.final_target_x).abs() <= 16,
        "final player {} target {} score {}",
        report.final_player_x,
        report.final_target_x,
        report.score
    );
}

#[test]
fn tiny_task_budget_fails_closed_mid_stream() {
    let mut config = SimGameConfig::default();
    config.profile.max_task_bytes = 30_000;
    let error = run_live_simulation(&config).expect_err("budget is too small for 10 s");
    match error {
        LiveSimError::Stream(StreamError::BudgetExceeded {
            requested_bytes,
            current_total,
            limit_bytes,
        }) => {
            assert_eq!(limit_bytes, 30_000);
            assert_eq!(current_total, 24_080);
            assert_eq!(requested_bytes, 6_664);
        }
        other => panic!("expected BudgetExceeded, got {other:?}"),
    }
}

#[test]
fn invalid_simulation_config_is_rejected() {
    let config = SimGameConfig {
        tick_hz: 60,
        stream_fps: 25,
        ..Default::default()
    };
    assert!(matches!(
        run_live_simulation(&config),
        Err(LiveSimError::Config(_))
    ));

    let mut config = SimGameConfig::default();
    config.profile.max_fps = 15;
    config.stream_fps = 30;
    assert!(matches!(
        run_live_simulation(&config),
        Err(LiveSimError::Config(_))
    ));

    let config = SimGameConfig {
        duration_ms: 0,
        ..Default::default()
    };
    assert!(matches!(
        run_live_simulation(&config),
        Err(LiveSimError::Config(_))
    ));
}
