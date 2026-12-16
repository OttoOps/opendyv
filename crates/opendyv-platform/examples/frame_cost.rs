use opendyv_platform::H264ScreenCapturer;
use std::time::{Duration, Instant};
fn main() {
    for fps in [4, 8, 12, 16] {
        let mut cap = H264ScreenCapturer::open_primary(1280, fps).unwrap();
        let frame = cap.capture_and_encode().unwrap();
        let period = Duration::from_secs_f64(1.0 / fps as f64);
        let mut times = Vec::new();
        let mut bytes = 0;
        let start = Instant::now();
        for _ in 0..fps * 4 {
            let t = Instant::now();
            let f = cap.capture_and_encode().unwrap();
            bytes += f.annex_b.len();
            times.push(t.elapsed().as_secs_f64() * 1000.0);
            std::thread::sleep(period.saturating_sub(t.elapsed()));
        }
        let elapsed = start.elapsed().as_secs_f64();
        times.sort_by(f64::total_cmp);
        println!(
            "{}x{} goal={} fps={:.2} median_ms={:.1} p95_ms={:.1} mbps={:.2}",
            frame.width,
            frame.height,
            fps,
            times.len() as f64 / elapsed,
            times[times.len() / 2],
            times[(times.len() * 95).div_ceil(100) - 1],
            bytes as f64 * 8.0 / elapsed / 1e6
        );
    }
}
