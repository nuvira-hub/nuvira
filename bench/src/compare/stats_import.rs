//! `nuvira-bench import-stats`: turns the statistics log of real sessions
//! (`nuvira/docs/48-statistics-log.md`, JSON Lines with schema `nuvira-stats/1`)
//! into the bench's JSON schema, so that `compare` reads real sessions as it
//! reads the bench's own runs.
//!
//! Inputs: the files written by the desktop agent and viewer (`NUVIRA_STATS`) and
//! by the web client (`?stats=1`, `os` `web`, `path` `websocket`, decoder
//! `webcodecs`, `null` for what a browser cannot know: CPU, memory, threads, the
//! decoding queue). A folder stands for every `*.jsonl` below it. The parts of a
//! rotated session (`<…>.2.jsonl`, each starting with the header again) are joined
//! by side and session id.
//!
//! One result per side and case: ID `B-STATS-AGENT` or `B-STATS-VIEWER`, level
//! `stats`, case `<os>/<path>/<encoder or decoder>` (or `--case NAME`). Each
//! session gives one value to each metric (like the reps of a bench case); a
//! metric the session cannot know (`null` in every line) is left out for that
//! session, never counted as 0. Medians over the intervals leave out the first
//! interval (it includes the connection) when there are others; counts are summed
//! over all intervals. The summary line gives fps, kbps, latency and CPU; a
//! session cut before its summary has these computed from the intervals (noted).

use std::collections::{BTreeMap, BTreeSet};
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use crate::measure::{Better, Gate, Metric, median};

pub const STATS_SCHEMA: &str = "nuvira-stats/1";

/// One session of one side, all its parts joined.
#[derive(Debug, Default)]
pub struct Session {
    pub side: String,
    pub session: String,
    pub os: String,
    pub path: String,
    /// Encoder (agent) or decoder (viewer) at the start.
    pub codec: String,
    pub app_version: String,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub interval_ms: Option<u64>,
    pub intervals: Vec<Interval>,
    pub summary: Option<Value>,
    pub files: Vec<String>,
    parts: BTreeSet<u64>,
}

/// The fields of an interval line that [`Session::metrics`] reads. An interval is
/// kept as these numbers only: a part of 50 MB is about 75 000 lines, and kept
/// whole as JSON values the lines took ten times the file's size in memory.
const FIELDS: &[&[&str]] = &[
    &["t_ms"],
    &["frames_sent"],
    &["frames_shown"],
    &["frames_captured"],
    &["frames_skipped"],
    &["frames_received"],
    &["frames_dropped_slot"],
    &["keyframes"],
    &["keyframe_requests"],
    &["cpu_ms"],
    &["rss_mb"],
    &["threads"],
    &["kbps_sent"],
    &["kbps_received"],
    &["send_blocked_ms"],
    &["abr_target_kbps"],
    &["fec_ratio"],
    &["decode_queue_wait_ms"],
    &["freezes"],
    &["freeze_ms"],
    &["rtt_ms"],
    &["quic", "rtt_ms"],
    &["quic", "lost_packets"],
    &["quic", "congestion_events"],
    &["capture_ms", "p50"],
    &["capture_ms", "p95"],
    &["encode_ms", "p50"],
    &["encode_ms", "p95"],
    &["feedback", "latency_p50_ms"],
    &["feedback", "frames_lost"],
    &["feedback", "shards_lost"],
    &["latency_ms", "p50"],
    &["latency_ms", "p95"],
    &["latency_ms", "max"],
    &["transit_ms", "p50"],
    &["decode_ms", "p50"],
    &["decode_ms", "p95"],
    &["render_ms", "p50"],
    &["render_ms", "p95"],
    &["fec", "shards_lost"],
    &["fec", "frames_rebuilt"],
    &["fec", "frames_lost"],
];

/// One interval line: the numbers of [`FIELDS`] in that order, NaN for `null` or missing.
#[derive(Debug, Clone)]
pub struct Interval(Box<[f64]>);

impl Interval {
    fn from_line(v: &Value) -> Self {
        Self(FIELDS.iter().map(|path| num(v, path).unwrap_or(f64::NAN)).collect())
    }

    /// The value at `path`, one of [`FIELDS`].
    pub fn get(&self, path: &[&str]) -> Option<f64> {
        self.at(field(path))
    }

    fn at(&self, i: usize) -> Option<f64> {
        Some(self.0[i]).filter(|x| x.is_finite())
    }
}

fn field(path: &[&str]) -> usize {
    FIELDS.iter().position(|f| *f == path).unwrap_or_else(|| panic!("{path:?} is not in FIELDS"))
}

fn str_of(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or("").to_string()
}

/// One part of a session's file: part number, header, intervals, summary, file name.
type Part = (u64, Value, Vec<Interval>, Option<Value>, String);

/// Reads the sessions of the given files and folders (`*.jsonl` below a folder).
pub fn read_sessions(inputs: &[PathBuf]) -> Result<Vec<Session>> {
    let mut files = Vec::new();
    for p in inputs {
        if p.is_dir() {
            collect_jsonl(p, &mut files)?;
        } else {
            files.push(p.clone());
        }
    }
    files.sort();
    files.dedup();
    // (side, session) -> parts
    let mut groups: BTreeMap<(String, String), Vec<Part>> = BTreeMap::new();
    for f in &files {
        let file = std::fs::File::open(f).with_context(|| format!("reading {}", f.display()))?;
        let name = f.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
        let mut current: Option<(Value, Vec<Interval>, Option<Value>)> = None;
        let mut flush = |cur: Option<(Value, Vec<Interval>, Option<Value>)>| {
            if let Some((h, intervals, summary)) = cur {
                let key = (str_of(&h, "side"), str_of(&h, "session"));
                let part = h.get("part").and_then(Value::as_u64).unwrap_or(1);
                groups.entry(key).or_default().push((part, h, intervals, summary, name.clone()));
            }
        };
        // Line by line: a rotated part is 50 MB.
        for (i, line) in std::io::BufReader::new(file).lines().enumerate() {
            let line = line.with_context(|| format!("reading {}", f.display()))?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let v: Value = serde_json::from_str(line)
                .with_context(|| format!("{} line {}: not JSON", f.display(), i + 1))?;
            match v.get("type").and_then(Value::as_str) {
                Some("header") => {
                    let schema = str_of(&v, "schema");
                    if schema != STATS_SCHEMA {
                        bail!("{} line {}: schema {schema:?}, expected {STATS_SCHEMA}", f.display(), i + 1);
                    }
                    if !matches!(str_of(&v, "side").as_str(), "agent" | "viewer") {
                        bail!("{} line {}: side must be agent or viewer", f.display(), i + 1);
                    }
                    flush(current.take());
                    current = Some((v, Vec::new(), None));
                }
                Some(kind @ ("interval" | "summary")) => match current.as_mut() {
                    Some((_, intervals, _)) if kind == "interval" => intervals.push(Interval::from_line(&v)),
                    Some((_, _, summary)) => *summary = Some(v),
                    None => bail!("{} line {}: a line before the header", f.display(), i + 1),
                },
                // Unknown line types (a later schema addition) are skipped.
                _ => {}
            }
        }
        flush(current.take());
    }
    let mut out = Vec::new();
    for ((side, session), mut parts) in groups {
        parts.sort_by_key(|p| p.0);
        let mut s = Session { side, session, ..Default::default() };
        for (part, h, intervals, summary, file) in parts {
            if s.parts.is_empty() {
                s.os = str_of(&h, "os");
                s.path = str_of(&h, "path");
                s.codec = str_of(&h, if s.side == "agent" { "encoder" } else { "decoder" });
                s.app_version = str_of(&h, "app_version");
                s.width = h.get("width").and_then(Value::as_u64);
                s.height = h.get("height").and_then(Value::as_u64);
                s.interval_ms = h.get("interval_ms").and_then(Value::as_u64);
            }
            s.parts.insert(part);
            if !s.files.contains(&file) {
                s.files.push(file);
            }
            s.intervals.extend(intervals);
            if summary.is_some() {
                s.summary = summary;
            }
        }
        out.push(s);
    }
    Ok(out)
}

fn collect_jsonl(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for e in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let p = e?.path();
        if p.is_dir() {
            collect_jsonl(&p, out)?;
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
    Ok(())
}

/// A number at `path` (`["latency_ms", "p50"]`); `None` for `null` or missing.
fn num(v: &Value, path: &[&str]) -> Option<f64> {
    let mut cur = v;
    for k in path {
        cur = cur.get(*k)?;
    }
    cur.as_f64().filter(|x| x.is_finite())
}

/// One metric of one session: (unit, better, gate, value).
pub type SessionMetric = (&'static str, Better, Gate, f64);

impl Session {
    /// The intervals that medians are taken over: without the first one when
    /// there are others.
    fn steady(&self) -> &[Interval] {
        &self.intervals[usize::from(self.intervals.len() > 1)..]
    }

    fn med(&self, path: &[&str]) -> Option<f64> {
        let i = field(path);
        let v: Vec<f64> = self.steady().iter().filter_map(|l| l.at(i)).collect();
        (!v.is_empty()).then(|| median(&v))
    }

    fn sum(&self, path: &[&str]) -> Option<f64> {
        let i = field(path);
        let v: Vec<f64> = self.intervals.iter().filter_map(|l| l.at(i)).collect();
        (!v.is_empty()).then(|| v.iter().sum())
    }

    fn max(&self, path: &[&str]) -> Option<f64> {
        let i = field(path);
        self.intervals.iter().filter_map(|l| l.at(i)).reduce(f64::max)
    }

    fn summary(&self, path: &[&str]) -> Option<f64> {
        self.summary.as_ref().and_then(|s| num(s, path))
    }

    /// Length of the session in seconds: the summary's, else up to the last interval.
    pub fn seconds(&self) -> Option<f64> {
        self.summary(&["seconds"])
            .or_else(|| {
                self.intervals.iter().filter_map(|l| l.get(&["t_ms"])).reduce(f64::max).map(|t| t / 1000.0)
            })
            .filter(|s| *s > 0.0)
    }

    /// Metrics of this session (name -> unit, better, gate, value); unknown values are absent.
    pub fn metrics(&self) -> BTreeMap<&'static str, SessionMetric> {
        use Better::*;
        use Gate::*;
        let mut m: BTreeMap<&'static str, SessionMetric> = BTreeMap::new();
        let mut put = |name: &'static str, unit: &'static str, better: Better, gate: Gate, v: Option<f64>| {
            if let Some(v) = v {
                m.insert(name, (unit, better, gate, v));
            }
        };
        let secs = self.seconds();
        let frames_field = if self.side == "agent" { "frames_sent" } else { "frames_shown" };
        let frames = self.summary(&["frames"]).or_else(|| self.sum(&[frames_field]));
        let fps = self.summary(&["fps"]).or_else(|| Some(frames? / secs?));
        let cpu_ms = self.summary(&["cpu_ms"]).or_else(|| self.sum(&["cpu_ms"]));
        put("fps", "fps", Higher, MacroThroughput, fps);
        put("frames", "1", Higher, Info, frames);
        put("seconds", "s", Higher, Info, secs);
        put(
            "kbps",
            "kbit/s",
            Lower,
            Info,
            self.summary(&["kbps"])
                .or_else(|| self.med(&[if self.side == "agent" { "kbps_sent" } else { "kbps_received" }])),
        );
        put("cpu_ms_per_s", "ms/s", Lower, MacroCpu, cpu_ms.zip(secs).map(|(c, s)| c / s));
        put("rss_mb_max", "MB", Lower, Info, self.summary(&["rss_mb_max"]).or_else(|| self.max(&["rss_mb"])));
        put("threads_max", "1", Lower, Info, self.max(&["threads"]));
        put("quic_rtt_ms", "ms", Lower, Info, self.med(&["quic", "rtt_ms"]));
        put("quic_lost_packets", "1", Lower, Info, self.sum(&["quic", "lost_packets"]));
        if self.side == "agent" {
            put("capture_p50_ms", "ms", Lower, MacroLatency, self.med(&["capture_ms", "p50"]));
            put("capture_p95_ms", "ms", Lower, Info, self.med(&["capture_ms", "p95"]));
            put("encode_p50_ms", "ms", Lower, MacroLatency, self.med(&["encode_ms", "p50"]));
            put("encode_p95_ms", "ms", Lower, Info, self.med(&["encode_ms", "p95"]));
            put("frames_captured", "1", Higher, Info, self.sum(&["frames_captured"]));
            put("frames_skipped", "1", Lower, Info, self.sum(&["frames_skipped"]));
            put("keyframes", "1", Lower, Info, self.sum(&["keyframes"]));
            put("keyframe_requests", "1", Lower, Info, self.sum(&["keyframe_requests"]));
            put("send_blocked_ms", "ms", Lower, Info, self.sum(&["send_blocked_ms"]));
            put("abr_target_kbps", "kbit/s", Higher, Info, self.med(&["abr_target_kbps"]));
            put("fec_ratio", "1", Lower, Info, self.med(&["fec_ratio"]));
            put("feedback_latency_p50_ms", "ms", Lower, Info, self.med(&["feedback", "latency_p50_ms"]));
            put("feedback_frames_lost", "1", Lower, Info, self.sum(&["feedback", "frames_lost"]));
            put("feedback_shards_lost", "1", Lower, Info, self.sum(&["feedback", "shards_lost"]));
            put("quic_congestion_events", "1", Lower, Info, self.sum(&["quic", "congestion_events"]));
        } else {
            let lat = |k: &str| self.summary(&["latency_ms", k]);
            put(
                "latency_p50_ms",
                "ms",
                Lower,
                MacroLatency,
                lat("p50").or_else(|| self.med(&["latency_ms", "p50"])),
            );
            put(
                "latency_p95_ms",
                "ms",
                Lower,
                MacroLatency,
                lat("p95").or_else(|| self.med(&["latency_ms", "p95"])),
            );
            put("latency_max_ms", "ms", Lower, Info, lat("max").or_else(|| self.max(&["latency_ms", "max"])));
            put("transit_p50_ms", "ms", Lower, Info, self.med(&["transit_ms", "p50"]));
            put("decode_p50_ms", "ms", Lower, MacroLatency, self.med(&["decode_ms", "p50"]));
            put("decode_p95_ms", "ms", Lower, Info, self.med(&["decode_ms", "p95"]));
            put("render_p50_ms", "ms", Lower, MacroLatency, self.med(&["render_ms", "p50"]));
            put("render_p95_ms", "ms", Lower, Info, self.med(&["render_ms", "p95"]));
            put("frames_received", "1", Higher, Info, self.sum(&["frames_received"]));
            put("frames_dropped_slot", "1", Lower, Info, self.sum(&["frames_dropped_slot"]));
            put("decode_queue_wait_ms", "ms", Lower, Info, self.sum(&["decode_queue_wait_ms"]));
            put("freezes", "1", Lower, Info, self.sum(&["freezes"]));
            put("freeze_ms", "ms", Lower, Info, self.sum(&["freeze_ms"]));
            put("rtt_ms", "ms", Lower, Info, self.med(&["rtt_ms"]));
            put("fec_shards_lost", "1", Lower, Info, self.sum(&["fec", "shards_lost"]));
            put("fec_frames_rebuilt", "1", Lower, Info, self.sum(&["fec", "frames_rebuilt"]));
            put("fec_frames_lost", "1", Lower, Info, self.sum(&["fec", "frames_lost"]));
        }
        m
    }

    /// Parts below the last one that were not in the input (the oldest go first
    /// when a folder holds more than 20 statistics files).
    pub fn missing_parts(&self) -> Vec<u64> {
        let last = self.parts.last().copied().unwrap_or(0);
        (1..last).filter(|p| !self.parts.contains(p)).collect()
    }

    pub fn bench_id(&self) -> &'static str {
        if self.side == "agent" { "B-STATS-AGENT" } else { "B-STATS-VIEWER" }
    }

    pub fn default_case(&self) -> String {
        let or_q = |s: &str| if s.is_empty() { "?".to_string() } else { s.to_string() };
        format!("{}/{}/{}", or_q(&self.os), or_q(&self.path), or_q(&self.codec))
    }
}

/// Builds the nuvira-bench/1 document from the sessions.
pub fn import(
    sessions: &[Session],
    side: &str,
    round: u32,
    case: Option<&str>,
    extra_run: &BTreeMap<String, String>,
) -> Result<Value> {
    if sessions.is_empty() {
        bail!("no statistics session in the input");
    }
    let mut groups: BTreeMap<(&'static str, String), Vec<&Session>> = BTreeMap::new();
    for s in sessions {
        let c = case.map(String::from).unwrap_or_else(|| s.default_case());
        groups.entry((s.bench_id(), c)).or_default().push(s);
    }
    let mut results = Vec::new();
    for ((id, case), members) in &groups {
        let mut values: BTreeMap<&'static str, (SessionMetric, Vec<f64>)> = BTreeMap::new();
        let mut notes = Vec::<String>::new();
        for s in members {
            if s.summary.is_none() {
                notes.push(format!(
                    "session {}: no summary line (cut or still running): fps, kbps, latency and CPU from the intervals",
                    s.session
                ));
            }
            if s.intervals.is_empty() {
                notes.push(format!("session {}: no interval line", s.session));
            }
            let missing = s.missing_parts();
            if !missing.is_empty() {
                notes.push(format!(
                    "session {}: part(s) {} missing (deleted when more than 20 files were kept?): the counts and medians of the intervals cover the parts read only",
                    s.session,
                    missing.iter().map(u64::to_string).collect::<Vec<_>>().join(", ")
                ));
            }
            for (name, spec) in s.metrics() {
                values.entry(name).or_insert((spec, Vec::new())).1.push(spec.3);
            }
        }
        let mut metrics = serde_json::Map::new();
        for (name, ((unit, better, gate, _), vals)) in values {
            if vals.len() < members.len() {
                notes.push(format!(
                    "{name}: {} of {} sessions (null in the others)",
                    vals.len(),
                    members.len()
                ));
            }
            metrics.insert(
                name.to_string(),
                serde_json::to_value(Metric::from_values(unit, better, gate, vals))?,
            );
        }
        let uniq = |f: &dyn Fn(&Session) -> String| -> Vec<String> {
            members.iter().map(|s| f(s)).collect::<BTreeSet<_>>().into_iter().collect()
        };
        results.push(json!({
            "id": id,
            "case": case,
            "level": "stats",
            "config_ids": [],
            "status": "ok",
            "params": {
                "sessions": members.iter().map(|s| s.session.clone()).collect::<Vec<_>>(),
                "count": members.len(),
                "os": uniq(&|s| s.os.clone()),
                "path": uniq(&|s| s.path.clone()),
                "codec": uniq(&|s| s.codec.clone()),
                "app_version": uniq(&|s| s.app_version.clone()),
                "resolution": uniq(&|s| match (s.width, s.height) {
                    (Some(w), Some(h)) => format!("{w}x{h}"),
                    _ => "?".into(),
                }),
                "interval_ms": uniq(&|s| s.interval_ms.map_or("?".into(), |v| v.to_string())),
                "intervals": members.iter().map(|s| s.intervals.len()).sum::<usize>(),
                "files": members.iter().flat_map(|s| s.files.clone()).collect::<Vec<_>>(),
            },
            "metrics": metrics,
            "notes": notes,
        }));
    }
    let oses: BTreeSet<&str> = sessions.iter().map(|s| s.os.as_str()).collect();
    let mut run = json!({
        "id": format!("stats-{side}-r{round}"),
        "side": side,
        "round": round,
        "suite": "stats",
        "machine": {"os": oses.into_iter().collect::<Vec<_>>().join(",")},
    });
    let get = |k: &str| extra_run.get(k).cloned().unwrap_or_default();
    run["repos"] = json!({"nuvira": {"commit": get("nuvira_commit"), "describe": get("nuvira_describe"),
                                     "dirty": get("nuvira_dirty") == "true"}});
    if let Some(alias) = extra_run.get("machine_alias") {
        run["machine"]["alias"] = Value::String(alias.clone());
    }
    for (k, v) in extra_run {
        if !k.starts_with("nuvira_") && k != "machine_alias" {
            run[k] = Value::String(v.clone());
        }
    }
    Ok(json!({"schema": super::SCHEMA, "run": run, "results": results}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/stats"))
    }

    fn fixture(name: &str) -> PathBuf {
        fixtures().join(name)
    }

    const CHROMIUM: &str = "web-chromium-viewer-20261221-011939-cfc1aa311d2bc911.jsonl";
    const FIREFOX: &str = "web-firefox-viewer-20261221-012025-c658c9c3fd79fac2.jsonl";
    const AGENT: &str = "agent-20261117-0e945b91dbb7c997.jsonl";
    const VIEWER: &str = "viewer-20261117-0e945b91dbb7c997.jsonl";

    #[test]
    fn web_file_with_nulls() {
        let s = read_sessions(&[fixture(CHROMIUM)]).unwrap();
        assert_eq!(s.len(), 1);
        let s = &s[0];
        assert_eq!((s.side.as_str(), s.os.as_str(), s.path.as_str()), ("viewer", "web", "websocket"));
        assert_eq!(s.default_case(), "web/websocket/webcodecs");
        assert_eq!(s.intervals.len(), 22);
        let m = s.metrics();
        assert_eq!(m["fps"].3, 25.946);
        assert_eq!(m["latency_p50_ms"].3, 10.769);
        assert_eq!(m["latency_p95_ms"].3, 89.369);
        assert_eq!(m["frames"].3, 557.0);
        // What a browser cannot know is null: absent, never 0.
        for absent in ["cpu_ms_per_s", "rss_mb_max", "threads_max", "decode_queue_wait_ms", "fec_frames_lost"]
        {
            assert!(!m.contains_key(absent), "{absent} should be absent");
        }
        assert!(m["decode_p50_ms"].3 > 0.0);
        assert_eq!(m["decode_p50_ms"].2, Gate::MacroLatency);
    }

    #[test]
    fn desktop_agent_and_viewer() {
        let s = read_sessions(&[fixture(AGENT), fixture(VIEWER)]).unwrap();
        assert_eq!(s.len(), 2);
        let agent = s.iter().find(|s| s.side == "agent").unwrap();
        let viewer = s.iter().find(|s| s.side == "viewer").unwrap();
        assert_eq!(agent.session, viewer.session);
        assert_eq!(agent.default_case(), "linux/relay/openh264");
        let a = agent.metrics();
        assert_eq!(a["fps"].3, 59.34);
        assert_eq!(a["encode_p50_ms"].3, 5.175);
        assert_eq!(a["capture_p50_ms"].3, 1.093);
        assert_eq!(a["abr_target_kbps"].3, 4000.0);
        assert!(!a.contains_key("fec_ratio")); // null: video on its stream
        assert!(!a.contains_key("feedback_frames_lost"));
        assert!((a["cpu_ms_per_s"].3 - 22476.432 / 14.459).abs() < 1e-9);
        let v = viewer.metrics();
        assert_eq!(v["latency_p50_ms"].3, 17.386);
        assert_eq!(v["decode_queue_wait_ms"].3, 0.304);
        assert_eq!(v["rss_mb_max"].3, 204.1);
        assert!(v.contains_key("cpu_ms_per_s"));
    }

    #[test]
    fn import_groups_sessions_and_compare_reads_it() {
        let sessions = read_sessions(&[fixtures()]).unwrap();
        assert_eq!(sessions.len(), 4);
        assert!(sessions.iter().any(|s| s.files == [FIREFOX]));
        let mut extra = BTreeMap::new();
        extra.insert("machine_alias".to_string(), "PC-STUDIO-NUC".to_string());
        let doc = import(&sessions, "A", 2, None, &extra).unwrap();
        assert_eq!(doc["schema"], crate::compare::SCHEMA);
        assert_eq!(doc["run"]["round"], 2);
        assert_eq!(doc["run"]["machine"]["alias"], "PC-STUDIO-NUC");
        let results = doc["results"].as_array().unwrap();
        let keys: Vec<(String, String)> = results
            .iter()
            .map(|r| (r["id"].as_str().unwrap().into(), r["case"].as_str().unwrap().into()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("B-STATS-AGENT".into(), "linux/relay/openh264".into()),
                ("B-STATS-VIEWER".into(), "linux/relay/openh264".into()),
                ("B-STATS-VIEWER".into(), "web/websocket/webcodecs".into()),
            ]
        );
        let web = &results[2];
        assert_eq!(web["params"]["count"], 2);
        assert_eq!(web["metrics"]["fps"]["values"].as_array().unwrap().len(), 2);
        assert!(web["metrics"].get("cpu_ms_per_s").is_none());

        // `compare` reads the written file like a bench run.
        let dir = std::env::temp_dir().join(format!("nuvira-bench-import-stats-{}", std::process::id()));
        let file = dir.join("A").join("r2").join("stats.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, serde_json::to_string_pretty(&doc).unwrap()).unwrap();
        let side = crate::compare::load_side(&dir.join("A")).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        let obs = &side.obs[&("B-STATS-VIEWER".to_string(), "web/websocket/webcodecs".to_string())];
        assert_eq!(obs[0].round, 2);
        assert_eq!(obs[0].level, "stats");
        assert_eq!(obs[0].metrics["fps"].value, (25.946 + 20.508) / 2.0);
        assert_eq!(obs[0].metrics["fps"].better, Better::Higher);
    }

    #[test]
    fn case_override_rotation_and_cut_session() {
        let dir = std::env::temp_dir().join(format!("nuvira-bench-stats-rot-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let h = |part: u32| {
            format!(
                r#"{{"type":"header","schema":"nuvira-stats/1","side":"viewer","app_version":"0.1.0","os":"web","session":"s1","path":"websocket","decoder":"webcodecs","width":null,"height":null,"interval_ms":1000,"part":{part}}}"#
            )
        };
        let i = |t: u32, shown: u32, p50: &str| {
            format!(
                r#"{{"type":"interval","t_ms":{t},"side":"viewer","frames_shown":{shown},"latency_ms":{{"p50":{p50},"p95":null}},"cpu_ms":null,"quic":null}}"#
            )
        };
        let p1 = format!("{}\n{}\n{}\n", h(1), i(1000, 10, "null"), i(2000, 20, "5"));
        let p2 = format!("{}\n\n{}\n", h(2), i(3000, 30, "7"));
        std::fs::write(dir.join("viewer-x-s1.jsonl"), p1).unwrap();
        std::fs::write(dir.join("viewer-x-s1.2.jsonl"), p2).unwrap();
        let sessions = read_sessions(std::slice::from_ref(&dir)).unwrap();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.intervals.len(), 3);
        assert_eq!(s.files.len(), 2);
        let m = s.metrics();
        // No summary: fps from the intervals (60 frames in 3 s), latency median of
        // the intervals after the first (5 and 7).
        assert_eq!(m["fps"].3, 20.0);
        assert_eq!(m["latency_p50_ms"].3, 6.0);
        assert!(!m.contains_key("latency_p95_ms"));
        assert!(!m.contains_key("quic_rtt_ms"));
        let doc = import(&sessions, "B", 1, Some("chrome-lan"), &BTreeMap::new()).unwrap();
        assert_eq!(doc["results"][0]["case"], "chrome-lan");
        assert_eq!(doc["results"][0]["params"]["resolution"][0], "?");
        assert!(doc["results"][0]["notes"][0].as_str().unwrap().contains("no summary line"));
        assert_eq!(doc["results"][0]["notes"].as_array().unwrap().len(), 1, "{}", doc["results"][0]["notes"]);

        // Only the last parts left (the first deleted by the 20-file limit): one
        // session from part 2 on, with a note.
        let only = dir.join("only-later-parts");
        std::fs::create_dir_all(&only).unwrap();
        let p3 = format!("{}\n{}\n", h(3), i(4000, 40, "9"));
        std::fs::write(only.join("viewer-x-s1.2.jsonl"), format!("{}\n{}\n", h(2), i(3000, 30, "7"))).unwrap();
        std::fs::write(only.join("viewer-x-s1.4.jsonl"), p3.replace(r#""part":3"#, r#""part":4"#)).unwrap();
        let later = read_sessions(std::slice::from_ref(&only)).unwrap();
        assert_eq!((later.len(), later[0].intervals.len()), (1, 2));
        assert_eq!(later[0].missing_parts(), vec![1, 3]);
        let doc = import(&later, "B", 1, None, &BTreeMap::new()).unwrap();
        let notes = doc["results"][0]["notes"].to_string();
        assert!(notes.contains("part(s) 1, 3 missing"), "{notes}");

        // A wrong schema or a line before the header is an error.
        std::fs::write(dir.join("bad.jsonl"), h(1).replace("nuvira-stats/1", "nuvira-stats/9")).unwrap();
        assert!(read_sessions(&[dir.join("bad.jsonl")]).is_err());
        std::fs::write(dir.join("bad.jsonl"), i(1000, 1, "1")).unwrap();
        assert!(read_sessions(&[dir.join("bad.jsonl")]).is_err());
        std::fs::remove_dir_all(&dir).ok();
        assert!(import(&[], "A", 1, None, &BTreeMap::new()).is_err());
    }
}
