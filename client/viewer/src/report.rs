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
    /// Keep the latency and RTT samples (only with `--stats-file`, the one reader).
    pub keep_samples: bool,
    /// Capture→display latency of every frame, when the clocks are aligned.
    pub latencies_us: Samples,
    pub rtt_us: Samples,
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

/// Samples in microseconds, as a count per [`Samples::STEP`]: the percentiles of
/// the whole session as from a sorted list, in memory that stops growing once the
/// values repeat, at most one entry per 10 µs of spread (a list grew by 4 bytes
/// per frame, plus the holes its reallocations left in the heap: part of review
/// finding F1 in every `--stats-file` session).
#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct Samples {
    /// Count per value in steps.
    counts: std::collections::BTreeMap<u32, u64>,
    len: u64,
}

impl Samples {
    /// Resolution, in microseconds (values are rounded down to it).
    pub const STEP: u32 = 10;

    pub fn push(&mut self, us: u32) {
        *self.counts.entry(us / Self::STEP).or_default() += 1;
        self.len += 1;
    }

    #[cfg(test)]
    pub fn len(&self) -> u64 {
        self.len
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The value at `p` (0 to 1) of the sorted samples, rounded to the nearest
    /// rank, in milliseconds.
    fn percentile(&self, p: f64) -> Option<f64> {
        let i = ((self.len.checked_sub(1)?) as f64 * p).round() as u64;
        let mut seen = 0;
        for (&step, &n) in &self.counts {
            seen += n;
            if seen > i {
                return Some(f64::from(step * Self::STEP) / 1000.0);
            }
        }
        None
    }
}

#[cfg(test)]
impl<const N: usize> From<[u32; N]> for Samples {
    fn from(values: [u32; N]) -> Self {
        let mut s = Self::default();
        for us in values {
            s.push(us);
        }
        s
    }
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
        let per_frame = |total: u64| (self.frames > 0).then_some(total as f64 / self.frames as f64 / 1000.0);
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
            ("latency_ms_p50", json_opt(self.latencies_us.percentile(0.5))),
            ("latency_ms_p95", json_opt(self.latencies_us.percentile(0.95))),
            ("latency_ms_max", json_opt(self.latencies_us.percentile(1.0))),
            ("rtt_ms_p50", json_opt(self.rtt_us.percentile(0.5))),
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
            latencies_us: Samples::from([30_000, 10_000, 20_000]),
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
        assert_eq!(
            (r.latencies_us.clone(), r.rtt_us.clone()),
            (Samples::from([1000]), Samples::from([2000]))
        );
        let json = r.to_json(Instant::now(), Instant::now());
        assert!(json.contains("\"latency_ms_p50\": 1"), "{json}");
        assert!(json.contains("\"rtt_ms_p50\": 2"), "{json}");
    }

    /// The percentiles of the sorted list the report kept before (review F1), to
    /// the step.
    #[test]
    fn samples_give_the_sorted_list_percentiles() {
        fn sorted_list(sorted: &[u32], p: f64) -> Option<f64> {
            let i = (sorted.len().checked_sub(1)? as f64 * p).round() as usize;
            Some(f64::from(sorted[i] / Samples::STEP * Samples::STEP) / 1000.0)
        }
        let mut seed = 0x2545_f491_u32;
        for len in [0usize, 1, 2, 3, 10, 99, 1000, 54_321] {
            let mut list = Vec::with_capacity(len);
            let mut samples = Samples::default();
            for _ in 0..len {
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                // Latencies of a session: mostly 5-40 ms, a few long ones, repeats.
                let us = if seed.is_multiple_of(97) { seed % 3_000_000 } else { 5_000 + seed % 35_000 };
                list.push(us);
                samples.push(us);
            }
            list.sort_unstable();
            assert_eq!(samples.len(), len as u64);
            for p in [0.0, 0.01, 0.5, 0.95, 0.99, 1.0] {
                assert_eq!(samples.percentile(p), sorted_list(&list, p), "len {len} p {p}");
            }
        }
    }

    /// One frame's latency more no longer costs memory once the values repeat:
    /// 5 ms of spread are 500 entries, whatever the number of frames.
    #[test]
    fn samples_stop_growing() {
        let mut s = Samples::default();
        for frame in 0..1_000_000u32 {
            s.push(20_000 + frame % 5_000);
        }
        assert_eq!((s.len(), s.counts.len()), (1_000_000, 500));
        assert_eq!(s.percentile(0.5), Some(22.5));
        assert_eq!(s.percentile(1.0), Some(24.99));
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
