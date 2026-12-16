//! Feed every build identical observations. Decisions never change later inputs.
#[allow(dead_code)]
mod rate;

use std::time::{Duration, Instant};

const STEP_MS: u64 = 20;
const PATIENCE: Duration = Duration::from_millis(100);
const CEILING: u32 = 12_000;
const VIDEO: u64 = 4000;
const LOW: u64 = 1600;

fn replay(udp: bool, rtt_ms: u64, video: u64, bottleneck: u64) {
    // The clock origin is opaque. All subsequent time comes from the trace.
    let start = Instant::now();
    let mut controller = rate::Controller::new(start, CEILING, 0);
    let (mut written, mut received, mut lost) = (0_u64, 0, 0);
    let mut mark = None;
    let bytes = |kbps: u64| kbps * STEP_MS / 8;
    let demand = bytes(video);
    let flight = demand * rtt_ms / STEP_MS;
    for ms in (0..12_000).step_by(STEP_MS as usize) {
        let now = start + Duration::from_millis(ms);
        let capacity = bytes(match ms {
            2000..5000 => bottleneck,
            5000..6500 => 4500,
            _ => 8000,
        });
        written += demand;
        let backlog = written.saturating_sub(flight + received + lost);
        let served = backlog.min(capacity);
        // A short burst of UDP loss and a separate gap in feedback after recovery.
        let dropping = udp && (3600..3700).contains(&ms);
        let dropped = if dropping { served / 4 } else { 0 };
        lost += dropped;
        received += served - dropped;
        if !(6600..6800).contains(&ms) {
            mark = Some((now, received));
        }
        let queue_ms = (backlog - served) * STEP_MS / capacity;
        let decision = controller.step(&rate::Reading {
            now,
            written,
            received: mark,
            round_trip: Some(Duration::from_millis(rtt_ms + queue_ms)),
            swing: None,
            lost: udp.then_some(if (4000..5000).contains(&ms) { 0.025 } else { 0.0 }),
            lost_bytes: lost,
            frames: 1,
            coarse: u32::from((2000..8000).contains(&ms)),
            held_up: Duration::ZERO,
            ceiling: CEILING,
            patience: PATIENCE,
        });
        let rate::Verdict { kbps, padding, probing, surplus, held_back, climbing, .. } = decision;
        assert!((rate::LOWEST..=CEILING).contains(&kbps));
        assert!((0.0..=1.0).contains(&surplus));
        if bottleneck == LOW && ms == 5000 {
            assert!(u64::from(kbps) < VIDEO, "missed drop at {rtt_ms} ms RTT, UDP={udp}");
        }
        println!(
            "{udp},{rtt_ms},{video},{bottleneck},{ms},{kbps},{padding},{probing},{surplus},{held_back},{climbing}"
        );
    }
}

fn main() {
    println!("udp,rtt_ms,video_kbps,bottleneck_kbps,ms,kbps,padding,probing,surplus,held_back,climbing");
    for udp in [false, true] {
        for rtt in [20, 60, 100] {
            for (video, capacity) in [(VIDEO, LOW), (VIDEO, 3800), (VIDEO, 8000), (2000, 1800)] {
                replay(udp, rtt, video, capacity);
            }
        }
    }
}
