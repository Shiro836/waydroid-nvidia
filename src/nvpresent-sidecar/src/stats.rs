/// Frame-time and latency summary (average, median, 1%/0.1% lows).
#[derive(Debug, Clone)]
pub struct FrameStats {
    pub count: usize,
    pub avg_ms: f64,
    pub fps: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub p99_9_ms: f64,
    pub low_1pct_fps: f64,
    pub low_0_1pct_fps: f64,
    pub min_ms: f64,
    pub max_ms: f64,
}

impl FrameStats {
    pub fn from_ms(samples: &[f64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let n = sorted.len();
        let sum: f64 = sorted.iter().sum();
        let avg_ms = sum / n as f64;

        let pct = |p: f64| -> f64 {
            let idx = ((n as f64 - 1.0) * p).round() as usize;
            sorted[idx.min(n - 1)]
        };

        let p50_ms = pct(0.50);
        let p95_ms = pct(0.95);
        let p99_ms = pct(0.99);
        let p99_9_ms = pct(0.999);

        // 1% / 0.1% low FPS = average of the slowest 1% / 0.1% frame intervals.
        let tail_1 = ((n as f64 * 0.01).ceil() as usize).max(1);
        let avg_slow_1 = sorted[n - tail_1..].iter().sum::<f64>() / tail_1 as f64;
        let tail_01 = ((n as f64 * 0.001).ceil() as usize).max(1);
        let avg_slow_01 = sorted[n - tail_01..].iter().sum::<f64>() / tail_01 as f64;

        Some(Self {
            count: n,
            avg_ms,
            fps: if avg_ms > 0.0 { 1000.0 / avg_ms } else { 0.0 },
            p50_ms,
            p95_ms,
            p99_ms,
            p99_9_ms,
            low_1pct_fps: if avg_slow_1 > 0.0 {
                1000.0 / avg_slow_1
            } else {
                0.0
            },
            low_0_1pct_fps: if avg_slow_01 > 0.0 {
                1000.0 / avg_slow_01
            } else {
                0.0
            },
            min_ms: sorted[0],
            max_ms: sorted[n - 1],
        })
    }

    pub fn format_line(&self, label: &str) -> String {
        format!(
            "{label}: n={} avg={:.3}ms ({:.1} FPS) p50={:.3}ms p95={:.3}ms p99={:.3}ms 1%low={:.1}FPS 0.1%low={:.1}FPS min={:.3}ms max={:.3}ms",
            self.count,
            self.avg_ms,
            self.fps,
            self.p50_ms,
            self.p95_ms,
            self.p99_ms,
            self.low_1pct_fps,
            self.low_0_1pct_fps,
            self.min_ms,
            self.max_ms
        )
    }
}
