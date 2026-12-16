//! A panic written to a local crash file (layer 1 of nuvira-pro
//! docs/internal/55-error-reports.md): message, location, full backtrace,
//! program version, OS, component, time and the last [`LOG_LINES`] lines of the
//! program's log, in a `crashes` folder next to the program's logs and data; the
//! last [`KEEP`] files are kept. Nothing is sent from here: the crate
//! `nuvira-reports` sends the files, filtered, only when error reports are on
//! (layers 2 and 3). A viewer started from the app has nobody reading its
//! standard error, and Windows' event log does not see a Rust panic: before this
//! a crash left no trace.
//!
//! Only the standard library, and nothing here may panic: a panic inside the
//! hook aborts the process. The hook that was there before (Rust's message on
//! standard error) still runs afterwards.

pub mod native;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Crash files kept in the folder (the oldest go first).
pub const KEEP: usize = 20;
/// Tests: a program whose component is this variable's value panics as soon as
/// the hook is in place (e.g. `NUVIRA_TEST_PANIC=viewer`).
pub const TEST_VAR: &str = "NUVIRA_TEST_PANIC";
/// Name of the folder, inside the data folder.
pub const FOLDER: &str = "crashes";
/// Lines of the program's log copied into the crash file (the last ones).
pub const LOG_LINES: usize = 50;
/// Title of the section with the log's lines in a crash file.
pub const LOG_SECTION: &str = "log (last lines):";

struct Installed {
    component: &'static str,
    version: &'static str,
    /// The data folder, asked at the time of the panic: the Windows service sets
    /// `NUVIRA_DATA_DIR` (ProgramData) only once it starts as a service.
    data_dir: fn() -> PathBuf,
    started: Instant,
}

static INSTALLED: OnceLock<Installed> = OnceLock::new();
/// One crash file at a time (two threads panicking together).
static WRITING: Mutex<()> = Mutex::new(());

/// A panic of `print!`/`eprint!` on an output nobody reads any more (`nuvira
/// service status | head -0`, a closed console or SSH session): the program was
/// told to stop talking, not a fault of its own, so no crash report is written or
/// sent (one reached the project's collector on 2026-12-15 from a test script).
fn closed_output(message: &str) -> bool {
    message.starts_with("failed printing to stdout") || message.starts_with("failed printing to stderr")
}

/// Puts the hook in place for `component` ("app", "viewer", "agent", "service",
/// ...) of `version`; crash files go to `data_dir()/crashes`. Only the first
/// call counts (the app calls it, then the subcommand's library would too).
pub fn install(component: &'static str, version: &'static str, data_dir: fn() -> PathBuf) {
    let installed = Installed { component, version, data_dir, started: Instant::now() };
    if INSTALLED.set(installed).is_err() {
        return;
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(installed) = INSTALLED.get()
            && !closed_output(&payload_text(info.payload()))
        {
            let _guard = WRITING.lock().unwrap_or_else(|e| e.into_inner());
            // The addresses first: the fewer frames of the hook's own above them.
            let native = native::capture();
            let message = payload_text(info.payload());
            let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()));
            let backtrace = std::backtrace::Backtrace::force_capture().to_string();
            let thread = std::thread::current().name().unwrap_or("unnamed").to_string();
            let data_dir = (installed.data_dir)();
            let log = log_tail(&data_dir, installed.component, LOG_LINES);
            let crash = Crash {
                component: installed.component,
                version: installed.version,
                os: os_description(),
                time: SystemTime::now(),
                uptime_s: installed.started.elapsed().as_secs(),
                pid: std::process::id(),
                thread,
                message,
                location,
                backtrace,
                native,
                log,
            };
            let dir = data_dir.join(FOLDER);
            // Not `eprintln!`: with the error output closed it would panic inside
            // the hook and abort.
            let note = match write(&dir, &crash) {
                Ok(path) => format!("crash report written to {}\n", path.display()),
                Err(e) => format!("crash report not written in {}: {e}\n", dir.display()),
            };
            let _ = std::io::Write::write_all(&mut std::io::stderr(), note.as_bytes());
        }
        previous(info);
    }));
    if std::env::var(TEST_VAR).is_ok_and(|v| v == component) {
        panic!("test panic asked with {TEST_VAR}={component}");
    }
}

/// What a crash file says.
#[derive(Debug, Clone)]
pub struct Crash {
    pub component: &'static str,
    pub version: &'static str,
    pub os: String,
    pub time: SystemTime,
    /// Seconds since the hook was put in place (about since the start).
    pub uptime_s: u64,
    pub pid: u32,
    pub thread: String,
    pub message: String,
    pub location: Option<String>,
    pub backtrace: String,
    /// The same stack as addresses and the images they fall in (for the
    /// release's symbols: the programs ship without them).
    pub native: native::Trace,
    /// The last lines of the program's log (none: no log file of its own).
    pub log: Vec<String>,
}

impl Crash {
    /// The file's text.
    pub fn text(&self) -> String {
        let mut s = String::new();
        let _ = writeln!(
            s,
            "NuviraHub crash report (kept on this computer; sent only when error reports are on)"
        );
        let _ = writeln!(s, "component: {}", self.component);
        let _ = writeln!(s, "version: {}", self.version);
        let _ = writeln!(s, "os: {}", self.os);
        let _ = writeln!(s, "time: {} UTC", timestamp(self.time, true));
        let _ = writeln!(s, "uptime: {} s", self.uptime_s);
        let _ = writeln!(s, "pid: {}", self.pid);
        let _ = writeln!(s, "thread: {}", self.thread);
        let _ = writeln!(s, "message: {}", self.message);
        let _ = writeln!(s, "location: {}", self.location.as_deref().unwrap_or("unknown"));
        if !self.native.frames.is_empty() {
            let _ = write!(s, "\n{}", self.native.text());
        }
        let _ = writeln!(s, "\nbacktrace:\n{}", self.backtrace);
        if !self.log.is_empty() {
            let _ = writeln!(s, "\n{LOG_SECTION}");
            for line in &self.log {
                let _ = writeln!(s, "{line}");
            }
        }
        s
    }

    /// `crash-20261204-101530-123-viewer-4242.txt`: in time order by name.
    pub fn file_name(&self) -> String {
        let component: String =
            self.component.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
        format!("crash-{}-{component}-{}.txt", timestamp(self.time, false), self.pid)
    }
}

/// Writes the crash file in `dir` (created if missing) and keeps the last [`KEEP`].
pub fn write(dir: &Path, crash: &Crash) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let mut path = dir.join(crash.file_name());
    // The same millisecond and process (two threads): another name.
    let mut n = 2;
    while path.exists() && n < 100 {
        path = dir.join(crash.file_name().replace(".txt", &format!("-{n}.txt")));
        n += 1;
    }
    std::fs::write(&path, crash.text())?;
    rotate(dir, KEEP);
    Ok(path)
}

/// Removes the oldest crash files of `dir` beyond `keep` (by name, which is by
/// time); other files are left alone.
pub fn rotate(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.starts_with("crash-") && n.ends_with(".txt"))
        .collect();
    names.sort();
    let extra = names.len().saturating_sub(keep);
    for name in &names[..extra] {
        let _ = std::fs::remove_file(dir.join(name));
    }
}

/// The log file of `component` in `data_dir`, if it has one: the app's, the
/// service's and the agent's (the service's agent and, on macOS, a person's
/// agent in `~/Library/Logs/NuviraHub`).
pub fn log_file(data_dir: &Path, component: &str) -> Option<PathBuf> {
    let name = match component {
        "app" => "nuvira-app.log",
        "service" => "service.log",
        "agent" => "agent.log",
        _ => return None,
    };
    let mut candidates = vec![data_dir.join(name)];
    if cfg!(target_os = "macos")
        && component == "agent"
        && let Some(home) = std::env::var_os("HOME")
    {
        candidates.push(PathBuf::from(home).join("Library/Logs/NuviraHub/agent.log"));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// The last `lines` lines of the log of `component` (read from the last 64 KB of
/// the file; nothing if it has none). Called inside the panic hook: no panic.
pub fn log_tail(data_dir: &Path, component: &str, lines: usize) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    const TAIL: u64 = 64 << 10;
    let Some(path) = log_file(data_dir, component) else { return Vec::new() };
    let Ok(mut file) = std::fs::File::open(&path) else { return Vec::new() };
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = size.saturating_sub(TAIL);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if file.take(TAIL).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut all: Vec<&str> = text.lines().collect();
    // Cut in the middle of a line: the first one is not whole.
    if start > 0 && !all.is_empty() {
        all.remove(0);
    }
    let first = all.len().saturating_sub(lines);
    all[first..].iter().map(|l| l.trim_end().to_string()).collect()
}

fn payload_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "(no text)".to_string()
    }
}

/// `2026-12-04T10:15:30.123Z`-like (`readable`) or `20261204-101530-123` (file names), UTC.
fn timestamp(time: SystemTime, readable: bool) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = since.as_secs();
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    let (h, m, s, ms) = (rest / 3600, rest % 3600 / 60, rest % 60, since.subsec_millis());
    let (y, mo, d) = civil_from_days(days);
    match readable {
        true => format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}:{s:02}.{ms:03}"),
        false => format!("{y:04}{mo:02}{d:02}-{h:02}{m:02}{s:02}-{ms:03}"),
    }
}

/// Year, month, day of a day count since 1970-01-01 (H. Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// The system and its version, and the CPU architecture.
fn os_description() -> String {
    format!("{} {}", os_version(), std::env::consts::ARCH)
}

#[cfg(windows)]
fn os_version() -> String {
    #[repr(C)]
    struct OsVersionInfoW {
        size: u32,
        major: u32,
        minor: u32,
        build: u32,
        platform: u32,
        service_pack: [u16; 128],
    }
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OsVersionInfoW) -> i32;
    }
    let mut info = OsVersionInfoW {
        size: size_of::<OsVersionInfoW>() as u32,
        major: 0,
        minor: 0,
        build: 0,
        platform: 0,
        service_pack: [0; 128],
    };
    // SAFETY: a structure of the documented layout, with its size set.
    match unsafe { RtlGetVersion(&mut info) } {
        0 => format!("Windows {}.{}.{}", info.major, info.minor, info.build),
        _ => "Windows".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn os_version() -> String {
    let plist =
        std::fs::read_to_string("/System/Library/CoreServices/SystemVersion.plist").unwrap_or_default();
    let version = plist
        .split("<key>ProductVersion</key>")
        .nth(1)
        .and_then(|rest| rest.split("<string>").nth(1))
        .and_then(|rest| rest.split("</string>").next())
        .unwrap_or("");
    format!("macOS {version}").trim_end().to_string()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn os_version() -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    release
        .lines()
        .find_map(|l| l.strip_prefix("PRETTY_NAME="))
        .map(|v| v.trim_matches('"').to_string())
        .unwrap_or_else(|| std::env::consts::OS.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_output_is_not_a_crash() {
        assert!(closed_output(
            "failed printing to stderr: È in corso la chiusura della pipe. (os error 232)"
        ));
        assert!(closed_output("failed printing to stdout: Broken pipe (os error 32)"));
        assert!(!closed_output("called `Option::unwrap()` on a `None` value"));
        assert!(!closed_output("index out of bounds: failed printing to stdout"));
    }
    use std::time::Duration;

    fn crash(at_ms: u64) -> Crash {
        Crash {
            component: "viewer",
            version: "0.99.9",
            os: os_description(),
            time: UNIX_EPOCH + Duration::from_millis(at_ms),
            uptime_s: 42,
            pid: 4242,
            thread: "main".into(),
            message: "index out of bounds".into(),
            location: Some("client/viewer/src/cpu.rs:173:30".into()),
            backtrace: "   0: std::backtrace::Backtrace::force_capture\n   1: nuvira_viewer::cpu".into(),
            native: native::Trace::default(),
            log: vec!["2026-12-04T10:15:29Z  INFO nuvira_viewer: frame".into()],
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-crashlog-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn dates_are_utc_calendar_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(11_016), (2000, 2, 29));
        // 2026-12-04 10:15:30.123 UTC.
        let t = UNIX_EPOCH + Duration::from_millis(1_796_379_330_123);
        assert_eq!(timestamp(t, true), "2026-12-04 10:15:30.123");
        assert_eq!(timestamp(t, false), "20261204-101530-123");
    }

    #[test]
    fn the_file_says_what_happened() {
        let dir = temp_dir("content");
        let c = crash(1_796_379_330_123);
        let path = write(&dir, &c).unwrap();
        assert_eq!(path.file_name().unwrap(), "crash-20261204-101530-123-viewer-4242.txt");
        let text = std::fs::read_to_string(&path).unwrap();
        for line in [
            "component: viewer",
            "version: 0.99.9",
            "time: 2026-12-04 10:15:30.123 UTC",
            "uptime: 42 s",
            "pid: 4242",
            "thread: main",
            "message: index out of bounds",
            "location: client/viewer/src/cpu.rs:173:30",
            "backtrace:\n   0: std::backtrace::Backtrace::force_capture",
            "log (last lines):\n2026-12-04T10:15:29Z  INFO nuvira_viewer: frame",
        ] {
            assert!(text.contains(line), "{line:?} missing in:\n{text}");
        }
        assert!(text.contains(&format!("os: {}", os_description())));
        assert!(text.contains(std::env::consts::ARCH));
        // The same millisecond again: a second file, not overwritten.
        let again = write(&dir, &c).unwrap();
        assert_ne!(again, path);
        assert!(again.to_string_lossy().ends_with("-2.txt"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_last_twenty_are_kept() {
        let dir = temp_dir("rotate");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "not a crash").unwrap();
        let first = 1_796_379_330_000;
        for i in 0..25 {
            write(&dir, &crash(first + i * 1000)).unwrap();
        }
        let mut names: Vec<String> =
            std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names.len(), KEEP + 1, "{names:?}");
        assert!(names.contains(&"notes.txt".to_string()));
        // The five oldest went: the first kept is the sixth (10:15:35).
        assert_eq!(names[0], "crash-20261204-101535-000-viewer-4242.txt");
        assert_eq!(names[KEEP - 1], "crash-20261204-101554-000-viewer-4242.txt");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn hook_dir() -> PathBuf {
        std::env::temp_dir().join(format!("nuvira-crashlog-hook-{}", std::process::id()))
    }

    /// The hook itself: a thread's panic leaves its file, and the program goes on
    /// (the previous hook ran, the panic reached `join`).
    #[test]
    fn a_panic_leaves_a_file() {
        let _ = std::fs::remove_dir_all(hook_dir());
        install("hooktest", "9.9.9", hook_dir);
        let joined = std::thread::Builder::new()
            .name("crashing".into())
            .spawn(|| {
                let v: Vec<u32> = Vec::new();
                v[3]
            })
            .unwrap()
            .join();
        assert!(joined.is_err());
        let dir = hook_dir().join(FOLDER);
        let files: Vec<PathBuf> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "{files:?}");
        let text = std::fs::read_to_string(&files[0]).unwrap();
        assert!(text.contains("component: hooktest"), "{text}");
        assert!(text.contains("version: 9.9.9"));
        assert!(text.contains("thread: crashing"));
        assert!(text.contains("index out of bounds"), "{text}");
        assert!(text.contains("crashlog") && text.contains("lib.rs:"), "{text}");
        assert!(text.contains("backtrace:\n") && text.lines().count() > 15, "{text}");
        // The addresses, and the test program's image with its debug ID.
        let trace = native::Trace::parse(&text);
        assert!(trace.frames.len() > 5, "{text}");
        assert!(trace.images.iter().any(|i| i.own && !i.debug_id.is_empty()), "{text}");
        eprintln!("{}", trace.text());
        std::fs::remove_dir_all(hook_dir()).unwrap();
    }

    #[test]
    fn the_log_tail() {
        let dir = temp_dir("log");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(log_tail(&dir, "app", 50).is_empty());
        assert!(log_tail(&dir, "viewer", 50).is_empty());
        let text: String = (0..80).map(|i| format!("line {i}\r\n")).collect();
        std::fs::write(dir.join("nuvira-app.log"), &text).unwrap();
        let tail = log_tail(&dir, "app", 50);
        assert_eq!(tail.len(), 50);
        assert_eq!(tail[0], "line 30");
        assert_eq!(tail[49], "line 79");
        // A long log: only its end is read, the first line (cut) is dropped.
        let long: String = (0..20_000).map(|i| format!("a longer line of the log number {i}\n")).collect();
        std::fs::write(dir.join("service.log"), &long).unwrap();
        let tail = log_tail(&dir, "service", 50);
        assert_eq!(tail.len(), 50);
        assert_eq!(tail[49], "a longer line of the log number 19999");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_os_is_named() {
        let os = os_description();
        assert!(os.len() > std::env::consts::ARCH.len() + 1, "{os}");
        #[cfg(windows)]
        assert!(os.starts_with("Windows 10.") || os.starts_with("Windows 11."), "{os}");
    }
}
