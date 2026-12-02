//! Session results for automated tests (`--stats-file`).
//!
//! The JSON file is written when the viewer exits and read back by the test
//! script: it tells whether the session started, how many frames arrived and with what latency.

use std::time::Instant;

#[derive(Default)]
pub struct Report {
    pub renderer: Option<String>,
    pub agent: Option<String>,
    pub resolution: Option<(u32, u32)>,
    pub frames: u64,
    pub bytes: u64,
    pub encode_us: u64,
    pub decode_us: u64,
    /// Time to upload and draw the frames shown.
    pub render_us: u64,
    /// Frames decoded but overtaken by a more recent one before being shown.
    pub dropped: u64,
    /// Keep every latency and RTT sample (only with `--stats-file`, the one reader: without it
    /// the two vectors would grow by 4 bytes per frame shown for the whole session).
    pub keep_samples: bool,
    /// Capture→display latency of every frame, when the clocks are aligned.
    pub latencies_us: Vec<u32>,
    pub rtt_us: Vec<u32>,
    pub first_frame_ms: Option<u64>,
    /// Pauses between two frames shown longer than [`FREEZE`], and their total time:
    /// with a screen that keeps moving (the tests' animation) each is a visible freeze,
    /// which the latency of the frames that do arrive does not show.
    pub freezes: u64,
    pub freeze_ms: u64,
    last_shown: Option<Instant>,
    pub exit_reason: Option<String>,
    /// Session ended by the test duration and not by an error.
    pub completed: bool,
}

/// A longer pause between two frames shown counts as a freeze.
pub const FREEZE: std::time::Duration = std::time::Duration::from_millis(200);

fn percentile(sorted: &[u32], p: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let i = ((sorted.len() - 1) as f64 * p).round() as usize;
    Some(sorted[i] as f64 / 1000.0)
}

fn json_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn json_opt<T: std::fmt::Display>(v: Option<T>) -> String {
    v.map_or("null".into(), |v| v.to_string())
}

impl Report {
    /// `keep_samples`: see [`Report::keep_samples`].
    pub fn new(keep_samples: bool) -> Self {
        Self { keep_samples, ..Self::default() }
    }

    /// A frame's capture→display latency (kept only with [`Report::keep_samples`]).
    pub fn latency(&mut self, us: u32) {
        if self.keep_samples {
            self.latencies_us.push(us);
        }
    }

    /// A clock measurement's round trip (kept only with [`Report::keep_samples`]).
    pub fn rtt(&mut self, us: u32) {
        if self.keep_samples {
            self.rtt_us.push(us);
        }
    }

    /// A frame was shown now. Returns the pause before it if it was a freeze.
    pub fn shown(&mut self, now: Instant) -> Option<std::time::Duration> {
        let gap = now.duration_since(self.last_shown.replace(now)?);
        if gap <= FREEZE {
            return None;
        }
        self.freezes += 1;
        self.freeze_ms += gap.as_millis() as u64;
        Some(gap)
    }

    /// The pause from the last frame shown to the end of the session when longer
    /// than [`FREEZE`] (0 otherwise). Not in `freeze_ms`: a freeze still going on when
    /// the session ends (e.g. a lost capture) was not counted there, but with a still
    /// screen this pause is no freeze, so it is reported on its own.
    pub fn freeze_at_end(&self, ended: Instant) -> u64 {
        self.last_shown
            .map(|t| ended.saturating_duration_since(t))
            .filter(|gap| *gap > FREEZE)
            .map_or(0, |gap| gap.as_millis() as u64)
    }

    /// `ended`: when the session ended (the event loop returned), not when the
    /// report is written after the network thread's exit wait.
    pub fn to_json(&self, started: Instant, ended: Instant) -> String {
        let secs = ended.duration_since(started).as_secs_f64();
        let streaming_secs = secs - self.first_frame_ms.map_or(secs, |ms| ms as f64 / 1000.0);
        let mut lat = self.latencies_us.clone();
        lat.sort_unstable();
        let mut rtt = self.rtt_us.clone();
        rtt.sort_unstable();
        let per_frame = |total: u64| (self.frames > 0).then(|| total as f64 / self.frames as f64 / 1000.0);
        let fields = [
            ("completed", self.completed.to_string()),
            ("exit_reason", self.exit_reason.as_deref().map_or("null".into(), json_str)),
            ("renderer", self.renderer.as_deref().map_or("null".into(), json_str)),
            ("agent", self.agent.as_deref().map_or("null".into(), json_str)),
            ("width", json_opt(self.resolution.map(|r| r.0))),
            ("height", json_opt(self.resolution.map(|r| r.1))),
            ("seconds", format!("{secs:.2}")),
            ("first_frame_ms", json_opt(self.first_frame_ms)),
            ("frames", self.frames.to_string()),
            // From the first frame on: session start-up does not count.
            ("fps", format!("{:.1}", self.frames as f64 / streaming_secs.max(0.001))),
            ("mbit_s", format!("{:.2}", self.bytes as f64 * 8.0 / secs.max(0.001) / 1e6)),
            ("latency_ms_p50", json_opt(percentile(&lat, 0.5))),
            ("latency_ms_p95", json_opt(percentile(&lat, 0.95))),
            ("latency_ms_max", json_opt(percentile(&lat, 1.0))),
            ("rtt_ms_p50", json_opt(percentile(&rtt, 0.5))),
            ("encode_ms_avg", json_opt(per_frame(self.encode_us).map(|v| format!("{v:.2}")))),
            ("decode_ms_avg", json_opt(per_frame(self.decode_us).map(|v| format!("{v:.2}")))),
            ("render_ms_avg", json_opt(per_frame(self.render_us).map(|v| format!("{v:.2}")))),
            ("dropped", self.dropped.to_string()),
            ("freezes", self.freezes.to_string()),
            ("freeze_ms", self.freeze_ms.to_string()),
            ("freeze_at_end_ms", self.freeze_at_end(ended).to_string()),
        ];
        let body: Vec<String> = fields.iter().map(|(k, v)| format!("  \"{k}\": {v}")).collect();
        format!("{{\n{}\n}}\n", body.join(",\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_is_well_formed() {
        let r = Report {
            frames: 3,
            latencies_us: vec![30_000, 10_000, 20_000],
            exit_reason: Some("end \"test\"".into()),
            completed: true,
            ..Default::default()
        };
        let json = r.to_json(Instant::now(), Instant::now());
        assert!(json.contains("\"latency_ms_p50\": 20"));
        assert!(json.contains("\"exit_reason\": \"end \\\"test\\\"\""));
        assert!(json.contains("\"renderer\": null"));
    }

    #[test]
    fn samples_only_when_asked() {
        let mut r = Report::default();
        r.latency(1000);
        r.rtt(2000);
        assert!(r.latencies_us.is_empty() && r.rtt_us.is_empty());
        assert!(r.to_json(Instant::now(), Instant::now()).contains("\"latency_ms_p50\": null"));
        let mut r = Report::new(true);
        r.latency(1000);
        r.rtt(2000);
        assert_eq!((r.latencies_us.as_slice(), r.rtt_us.as_slice()), (&[1000][..], &[2000][..]));
        let json = r.to_json(Instant::now(), Instant::now());
        assert!(json.contains("\"latency_ms_p50\": 1"), "{json}");
        assert!(json.contains("\"rtt_ms_p50\": 2"), "{json}");
    }

    #[test]
    fn long_pauses_are_freezes() {
        let mut r = Report::default();
        let t0 = Instant::now();
        let ms = std::time::Duration::from_millis;
        for at in [0, 20, 40, 60, 400, 420, 1000] {
            r.shown(t0 + ms(at));
        }
        assert_eq!((r.freezes, r.freeze_ms), (2, 340 + 580));
        // A pause still going on at the end is reported apart, not as a freeze.
        assert_eq!(r.freeze_at_end(t0 + ms(1150)), 0);
        assert_eq!(r.freeze_at_end(t0 + ms(3000)), 2000);
        assert_eq!(Report::default().freeze_at_end(t0), 0);
        assert!(r.to_json(t0, t0 + ms(3000)).contains("\"freeze_at_end_ms\": 2000"));
    }
}
