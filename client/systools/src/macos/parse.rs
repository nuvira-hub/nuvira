//! Parsers of `launchctl list`, `launchctl print`, `launchctl print-disabled`
//! and `log show --style ndjson`.

use nuvira_proto::v1::{LogEntry, ServiceInfo};

/// A launchd job: (label, pid or 0, last exit status or None).
pub type Job = (String, u32, Option<i32>);

fn job(cols: &[&str]) -> Option<Job> {
    let [pid, status, label] = cols else { return None };
    let pid = if *pid == "-" { 0 } else { pid.parse().ok()? };
    let status = if *status == "-" { None } else { Some(status.parse().ok()?) };
    // Running application instances ("application.com.apple.Safari.1234.5678")
    // are processes, not services.
    if label.starts_with("application.") {
        return None;
    }
    Some((label.to_string(), pid, status))
}

/// `launchctl list`: "PID\tStatus\tLabel" lines after a header.
pub fn list(out: &str) -> Vec<Job> {
    out.lines()
        .filter_map(|l| {
            let cols: Vec<&str> = l.split('\t').map(str::trim).collect();
            job(&cols)
        })
        .collect()
}

/// The "services = { … }" block of `launchctl print <domain>` (lines "pid
/// status label"; the output is not a stable API: best effort).
pub fn print_services(out: &str) -> Vec<Job> {
    let mut inside = false;
    let mut jobs = Vec::new();
    for line in out.lines() {
        let t = line.trim();
        if !inside {
            inside = t == "services = {";
            continue;
        }
        if t == "}" {
            break;
        }
        let cols: Vec<&str> = t.split_whitespace().collect();
        jobs.extend(job(&cols));
    }
    jobs
}

/// The disabled labels of `launchctl print-disabled`: lines `"label" =>
/// disabled` (older systems: `=> true`).
pub fn disabled(out: &str) -> Vec<String> {
    out.lines()
        .filter_map(|l| {
            let (label, state) = l.trim().split_once("=>")?;
            let state = state.trim();
            (state == "disabled" || state == "true").then(|| label.trim().trim_matches('"').to_string())
        })
        .collect()
}

pub fn service(job: &Job, disabled: &[String], scope: &str, can_change: bool) -> ServiceInfo {
    let (label, pid, status) = job;
    let state = if *pid > 0 {
        "running"
    } else if status.is_some_and(|s| s != 0) {
        "failed"
    } else {
        "stopped"
    };
    ServiceInfo {
        name: label.clone(),
        display_name: label.clone(),
        description: String::new(),
        state: state.into(),
        start: if disabled.contains(label) { "disabled" } else { "" }.into(),
        scope: scope.into(),
        can_change: can_change && !crate::common::is_own_service(label),
        pid: *pid,
    }
}

/// A `log show` predicate string literal.
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The predicate of a query: log events only, of the level, with the text.
pub fn predicate(level: u32, text: &str) -> String {
    let mut p = "eventType == logEvent".to_string();
    if level > 0 {
        // The unified log has no warnings: "warnings and errors" is errors.
        p.push_str(" AND (messageType == error OR messageType == fault)");
    }
    if !text.is_empty() {
        let t = quote(text);
        p.push_str(&format!(" AND (eventMessage CONTAINS[c] {t} OR process CONTAINS[c] {t})"));
    }
    p
}

/// One line of `log show --style ndjson`.
pub fn log_entry(line: &str) -> Option<LogEntry> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let get = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    if get("eventType") != "logEvent" {
        return None;
    }
    let level = match get("messageType") {
        "Fault" | "Error" => 1,
        "Debug" => 4,
        _ => 3,
    };
    let process = get("processImagePath").rsplit('/').next().unwrap_or("");
    let source = if process.is_empty() { get("subsystem") } else { process };
    Some(LogEntry {
        time_ms: crate::common::parse_timestamp_ms(get("timestamp"))?,
        level,
        source: source.to_string(),
        event_id: 0,
        message: get("eventMessage").trim_end().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launchctl_list() {
        let out = "PID\tStatus\tLabel\n-\t0\tcom.apple.a\n412\t0\tcom.apple.b\n-\t78\tcom.example.c\n\
                   777\t-\tapplication.com.apple.Safari.1.2\n";
        let jobs = list(out);
        assert_eq!(
            jobs,
            [
                ("com.apple.a".into(), 0, Some(0)),
                ("com.apple.b".into(), 412, Some(0)),
                ("com.example.c".into(), 0, Some(78))
            ]
        );
        let s: Vec<_> = jobs.iter().map(|j| service(j, &["com.apple.a".into()], "user", true)).collect();
        assert_eq!((s[0].state.as_str(), s[0].start.as_str()), ("stopped", "disabled"));
        assert_eq!((s[1].state.as_str(), s[1].pid), ("running", 412));
        assert_eq!(s[2].state, "failed");
    }

    #[test]
    fn launchctl_print() {
        let out = "system = {\n\ttype = system\n\tservices = {\n\t\t       0      -     \tcom.apple.x\n\
                   \t\t     593      0     \tcom.apple.y\n\t}\n\tendpoints = {\n\t}\n}\n";
        assert_eq!(
            print_services(out),
            [("com.apple.x".into(), 0, None), ("com.apple.y".into(), 593, Some(0))]
        );
        let d = "disabled services = {\n\t\"com.apple.a\" => disabled\n\t\"com.apple.b\" => enabled\n\
                 \t\"com.apple.c\" => true\n}\n";
        assert_eq!(disabled(d), ["com.apple.a", "com.apple.c"]);
    }

    #[test]
    fn log_show() {
        let line = r#"{"traceID":1,"eventMessage":"disk full\n","eventType":"logEvent","source":null,"formatString":"%s","activityIdentifier":0,"subsystem":"com.apple.x","category":"","threadID":5,"senderImageUUID":"","processImagePath":"\/usr\/libexec\/diskd","senderImagePath":"","timestamp":"2026-11-30 10:15:30.123456+0100","machTimestamp":1,"messageType":"Error","processImageUUID":"","processID":12,"senderProgramCounter":0,"parentActivityIdentifier":0,"timezoneName":""}"#;
        let e = log_entry(line).unwrap();
        assert_eq!(
            (e.time_ms, e.level, e.source.as_str(), e.message.as_str()),
            (1_796_030_130_123, 1, "diskd", "disk full")
        );
        assert!(log_entry(r#"{"eventType":"activityCreateEvent"}"#).is_none());
        assert!(log_entry("Filtering the log data using ...").is_none());
        assert_eq!(
            predicate(1, "a\"b"),
            "eventType == logEvent AND (messageType == error OR messageType == fault) AND \
             (eventMessage CONTAINS[c] \"a\\\"b\" OR process CONTAINS[c] \"a\\\"b\")"
        );
    }
}
