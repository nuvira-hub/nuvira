//! What happens in the session, for the recording's events track (`mp4.rs`, see
//! docs/31-session-recording.md, "Events in the recording"): files, chat, clipboard,
//! terminals, tunnels, permissions, privacy, lock, restart, guests, system tools,
//! the remote camera, saved credentials.
//!
//! The places where the viewer sees these call the functions below from any thread;
//! each event gets its time (our clock) and goes into a queue that the decoding
//! thread, which writes the recording, empties (`net/video.rs`). Nothing is kept
//! while no recording runs. The event is a compact JSON (`k` the kind, the other
//! fields only when known) and a line of text in the viewer's language. Never the
//! contents of the clipboard.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use nuvira_i18n::{t, tf};
use serde_json::Value;

/// Characters of a string at most (names, hosts...).
pub const MAX_STRING: usize = 260;
/// Characters of a chat message at most.
pub const MAX_CHAT: usize = 500;
/// Bytes of the JSON at most.
pub const MAX_JSON: usize = 2048;
/// Events waiting for the decoding thread at most (it takes them every 200 ms).
const MAX_QUEUED: usize = 20_000;

/// An event: when it was seen here (Unix µs), its JSON and its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub at_us: u64,
    pub json: String,
    pub text: String,
}

struct Queue {
    on: AtomicBool,
    events: Mutex<Vec<Event>>,
    /// The last lock state of the remote screen (an event when it changes).
    locked: Mutex<Option<bool>>,
    /// Sizes of the files being sent with "Send files", by name: the agent's answer
    /// at the end has only the name.
    sizes: Mutex<Vec<(String, u64)>>,
}

/// The tests that use the queue (shared by the whole process) one at a time.
#[cfg(test)]
pub static TEST_LOCK: Mutex<()> = Mutex::new(());

static QUEUE: Queue = Queue {
    on: AtomicBool::new(false),
    events: Mutex::new(Vec::new()),
    locked: Mutex::new(None),
    sizes: Mutex::new(Vec::new()),
};

/// A recording runs (set by the decoding thread): events are kept.
pub fn set_on(on: bool) {
    QUEUE.on.store(on, Ordering::Relaxed);
    if !on {
        QUEUE.events.lock().expect("events").clear();
    }
}

fn on() -> bool {
    QUEUE.on.load(Ordering::Relaxed)
}

/// The events since the last call.
pub fn take() -> Vec<Event> {
    std::mem::take(&mut *QUEUE.events.lock().expect("events"))
}

fn push(event: Event) {
    if !on() {
        return;
    }
    let mut events = QUEUE.events.lock().expect("events");
    if events.len() < MAX_QUEUED {
        events.push(event);
    }
}

/// The first `max` characters of `s` (cut on a character boundary).
pub fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The JSON of an event: `{"k":kind,...}`, at most [`MAX_JSON`] bytes (the longest
/// string is shortened until it fits).
fn json(kind: &str, mut fields: Vec<(&'static str, Value)>) -> String {
    loop {
        let mut out = format!("{{\"k\":{}", Value::from(kind));
        for (key, value) in &fields {
            out.push_str(&format!(",\"{key}\":{value}"));
        }
        out.push('}');
        if out.len() <= MAX_JSON {
            return out;
        }
        let longest = fields
            .iter_mut()
            .filter_map(|(_, v)| v.as_str().map(|s| s.chars().count()).map(|n| (n, v)))
            .max_by_key(|(n, _)| *n);
        match longest {
            Some((n, value)) if n > 1 => {
                let shorter = cut(value.as_str().unwrap_or_default(), n * 3 / 4);
                *value = Value::from(shorter);
            }
            _ => return out,
        }
    }
}

fn event(kind: &str, fields: Vec<(&'static str, Value)>, text: String) -> Event {
    Event { at_us: nuvira_proto::now_us(), json: json(kind, fields), text }
}

/// A size for people: 950 B, 12.3 KB, 4.5 MB, 1.2 GB.
pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// The key of an error ("@key: detail" -> "key"), else the text (cut).
fn error_key(error: &str) -> String {
    match error.strip_prefix('@') {
        Some(rest) => cut(rest.split([':', ' ']).next().unwrap_or_default(), MAX_STRING),
        None => cut(error.trim(), MAX_STRING),
    }
}

/// Which way a file went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// "Send files" (the toolbar, dropped on the window).
    Send,
    /// The file manager.
    Manager,
    /// Copied and pasted.
    Clipboard,
}

impl Via {
    fn name(self) -> &'static str {
        match self {
            Via::Send => "send",
            Via::Manager => "manager",
            Via::Clipboard => "clipboard",
        }
    }
}

/// A file sent (`out`) or received ended; `error` when it failed or was stopped.
pub fn file(out: bool, name: &str, bytes: Option<u64>, via: Via, error: Option<&str>) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let mut fields = vec![("n", Value::from(name.clone()))];
    if let Some(b) = bytes {
        fields.push(("b", Value::from(b)));
    }
    fields.push(("via", Value::from(via.name())));
    if let Some(e) = error {
        fields.push(("ok", Value::from(false)));
        fields.push(("e", Value::from(error_key(e))));
    }
    let what = match bytes {
        Some(b) => format!("{name} ({})", size_text(b)),
        None => name,
    };
    let key = match (out, error.is_some()) {
        (true, false) => "recev.file_out",
        (true, true) => "recev.file_out_failed",
        (false, false) => "recev.file_in",
        (false, true) => "recev.file_in_failed",
    };
    push(event(if out { "file_out" } else { "file_in" }, fields, tf(key, &[("what", &what)])));
}

/// The size of a file being sent with "Send files" (its end has only the name).
pub fn note_size(name: &str, bytes: u64) {
    let mut sizes = QUEUE.sizes.lock().expect("sizes");
    sizes.retain(|(n, _)| n != name);
    if sizes.len() >= 100 {
        sizes.remove(0);
    }
    sizes.push((name.to_string(), bytes));
}

/// The size noted for `name`, forgotten.
pub fn take_size(name: &str) -> Option<u64> {
    let mut sizes = QUEUE.sizes.lock().expect("sizes");
    let i = sizes.iter().position(|(n, _)| n == name)?;
    Some(sizes.remove(i).1)
}

/// A chat message sent (`out`) or received.
pub fn chat(out: bool, text: &str) {
    if !on() {
        return;
    }
    let text = cut(text, MAX_CHAT);
    let line = tf(if out { "recev.chat_out" } else { "recev.chat_in" }, &[("text", &text)]);
    push(event(if out { "chat_out" } else { "chat_in" }, vec![("t", Value::from(text))], line));
}

/// What went through the clipboard (never its contents).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Clip {
    /// Text of so many bytes.
    Text(u64),
    /// An image (PNG) of so many bytes.
    Image(u64),
    /// So many files (and folders).
    Files(u64),
}

/// The clipboard sent to (`out`) or received from the remote computer.
pub fn clipboard(out: bool, clip: Clip) {
    if !on() {
        return;
    }
    let way = if out { "out" } else { "in" };
    let (c, fields, arg) = match clip {
        Clip::Text(b) => ("text", ("b", b), ("size", size_text(b))),
        Clip::Image(b) => ("image", ("b", b), ("size", size_text(b))),
        Clip::Files(n) => ("files", ("n", n), ("count", n.to_string())),
    };
    let text = tf(&format!("recev.clip_{way}_{c}"), &[(arg.0, &arg.1)]);
    let fields = vec![("c", Value::from(c)), (fields.0, Value::from(fields.1))];
    push(event(&format!("clip_{way}"), fields, text));
}

/// A terminal opened, or ended.
pub fn terminal(open: bool) {
    if !on() {
        return;
    }
    let (kind, key) =
        if open { ("term_open", "recev.term_open") } else { ("term_close", "recev.term_close") };
    push(event(kind, Vec::new(), t(key)));
}

/// A tunnel set up (`add`) or removed: local port, target host and port.
pub fn tunnel(add: bool, local_port: u16, host: &str, port: u16) {
    if !on() {
        return;
    }
    // An IPv6 address in brackets, as in a URL.
    let to = match host.contains(':') {
        true => format!("[{host}]:{port}"),
        false => format!("{host}:{port}"),
    };
    let to = cut(&to, MAX_STRING);
    let (kind, key) =
        if add { ("tunnel_add", "recev.tunnel_add") } else { ("tunnel_remove", "recev.tunnel_remove") };
    let text = tf(key, &[("port", &local_port.to_string()), ("to", &to)]);
    push(event(kind, vec![("p", Value::from(local_port)), ("to", Value::from(to))], text));
}

/// The person at the remote computer switched `name` (a name of the agent's
/// `switches.rs`) off or on again.
pub fn permission(name: &str, on_now: bool) {
    if !on() {
        return;
    }
    let what = t(&format!("perm.{name}"));
    let text = tf(if on_now { "recev.perm_on" } else { "recev.perm_off" }, &[("what", &what)]);
    let name = cut(name, MAX_STRING);
    push(event("perm", vec![("s", Value::from(name)), ("on", Value::from(on_now))], text));
}

/// Privacy mode turned on or off.
pub fn privacy(on_now: bool) {
    if !on() {
        return;
    }
    let text = t(if on_now { "recev.privacy_on" } else { "recev.privacy_off" });
    push(event("privacy", vec![("on", Value::from(on_now))], text));
}

/// The lock state of the remote screen, as the agent tells it: an event when it
/// changes (and for a screen already locked at the start).
pub fn lock(locked: bool) {
    let before = QUEUE.locked.lock().expect("locked").replace(locked);
    if before == Some(locked) || (before.is_none() && !locked) || !on() {
        return;
    }
    let text = t(if locked { "recev.lock_on" } else { "recev.lock_off" });
    push(event("lock", vec![("on", Value::from(locked))], text));
}

/// A restart of the remote computer was asked (and accepted).
pub fn restart() {
    if !on() {
        return;
    }
    push(event("restart", Vec::new(), t("recev.restart")));
}

/// A guest joined (`join`) or left the session.
pub fn guest(join: bool, name: &str) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let (kind, key) =
        if join { ("guest_join", "recev.guest_join") } else { ("guest_leave", "recev.guest_leave") };
    let text = tf(key, &[("name", &name)]);
    push(event(kind, vec![("n", Value::from(name))], text));
}

/// A process ended from the system tools.
pub fn process_ended(name: &str, pid: u32) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let text = tf("recev.proc_end", &[("name", &name), ("pid", &pid.to_string())]);
    let mut fields = Vec::new();
    if !name.is_empty() {
        fields.push(("n", Value::from(name)));
    }
    fields.push(("pid", Value::from(pid)));
    push(event("proc_end", fields, text));
}

/// A service changed from the system tools: `action` as the agent knows it
/// (`start`, `stop`, `restart`, `set_start` with the new start type `start`).
pub fn service(name: &str, action: &str, start: &str) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let mut fields = vec![("n", Value::from(name.clone()))];
    let text = match action {
        "set_start" => {
            let start = cut(start, MAX_STRING);
            let label = match t(&format!("tools.start_{start}")) {
                l if l.starts_with("tools.") => start.clone(),
                l => l,
            };
            fields.push(("a", Value::from("start_type")));
            fields.push(("v", Value::from(start)));
            tf("recev.service_start_type", &[("name", &name), ("start", &label)])
        }
        "start" | "stop" | "restart" => {
            fields.push(("a", Value::from(action)));
            tf(&format!("recev.service_{action}"), &[("name", &name)])
        }
        _ => return,
    };
    push(event("service", fields, text));
}

/// The remote camera shown: its first picture (`name` the camera, the picture's size).
pub fn camera_on(name: &str, width: u32, height: u32) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let size = format!("{width}x{height}");
    let text = match name.is_empty() {
        true => tf("recev.camera_on_unnamed", &[("size", &size)]),
        false => tf("recev.camera_on", &[("name", &name), ("size", &size)]),
    };
    let mut fields = Vec::new();
    if !name.is_empty() {
        fields.push(("n", Value::from(name)));
    }
    fields.push(("w", Value::from(width)));
    fields.push(("h", Value::from(height)));
    push(event("camera_on", fields, text));
}

/// The remote camera no longer shown; `by` `viewer` (the technician closed it) or
/// `person` (stopped at the computer) when known.
pub fn camera_off(by: Option<&str>) {
    if !on() {
        return;
    }
    let (key, fields) = match by {
        Some(by @ ("viewer" | "person")) => (format!("recev.camera_off_{by}"), vec![("by", Value::from(by))]),
        _ => ("recev.camera_off".to_string(), Vec::new()),
    };
    push(event("camera_off", fields, t(&key)));
}

/// A saved credential typed by the agent (S6), or refused with `error`: only its
/// name, never the user name nor the password.
pub fn credential(name: &str, ok: bool, error: &str) {
    if !on() {
        return;
    }
    let name = cut(name, MAX_STRING);
    let mut fields = vec![("n", Value::from(name.clone())), ("ok", Value::from(ok))];
    let text = match ok {
        true => tf("recev.credential_ok", &[("name", &name)]),
        false => {
            fields.push(("e", Value::from(error_key(error))));
            tf("recev.credential_failed", &[("name", &name), ("reason", &crate::credentials::reason(error))])
        }
    };
    push(event("credential", fields, text));
}

/// The first event of a part after the first: the picture of `width` x `height`
/// starts a new file (written by the recorder itself, not queued).
pub fn screen(width: u32, height: u32) -> Event {
    let text = tf("recev.screen", &[("w", &width.to_string()), ("h", &height.to_string())]);
    event("screen", vec![("w", Value::from(width)), ("h", Value::from(height))], text)
}

/// The last event of a part that reached the limit (written by the recorder).
pub fn more() -> Event {
    event("more", Vec::new(), t("recev.more"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_cut_on_characters() {
        assert_eq!(cut("àèìòù", 3), "àèì");
        assert_eq!(cut("ab", 5), "ab");
        // 4-byte characters: never half of one.
        let long = "😀".repeat(300);
        let c = cut(&long, MAX_STRING);
        assert_eq!(c.chars().count(), MAX_STRING);
        assert_eq!(c.len(), MAX_STRING * 4);
    }

    #[test]
    fn json_has_the_kind_first_and_fits() {
        let j = json("file_out", vec![("n", Value::from("a\"b")), ("b", Value::from(12))]);
        assert_eq!(j, r#"{"k":"file_out","n":"a\"b","b":12}"#);
        // 500 four-byte characters fit (2000 bytes)...
        let chat = cut(&"😀".repeat(600), MAX_CHAT);
        let j = json("chat_in", vec![("t", Value::from(chat))]);
        assert!(j.len() <= MAX_JSON, "{}", j.len());
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["t"].as_str().unwrap().chars().count(), MAX_CHAT);
        // ...500 escaped characters (6 bytes each) do not: the text is shortened.
        let j = json("chat_in", vec![("t", Value::from("\u{1}".repeat(MAX_CHAT)))]);
        assert!(j.len() <= MAX_JSON, "{}", j.len());
        let v: Value = serde_json::from_str(&j).unwrap();
        assert_eq!(v["k"], "chat_in");
        assert!(v["t"].as_str().unwrap().chars().count() < MAX_CHAT);
        // Control characters are escaped (6 bytes each): still within the limit.
        let j =
            json("file_in", vec![("n", Value::from("\u{1}".repeat(MAX_STRING))), ("e", Value::from("x"))]);
        assert!(j.len() <= MAX_JSON);
    }

    #[test]
    fn errors_become_keys() {
        assert_eq!(error_key("@agent.files_switched_off: detail"), "agent.files_switched_off");
        assert_eq!(error_key("@transfer.stopped"), "transfer.stopped");
        assert_eq!(error_key(" disk full "), "disk full");
    }

    #[test]
    fn sizes_for_people() {
        assert_eq!(size_text(950), "950 B");
        assert_eq!(size_text(12_345), "12.3 KB");
        assert_eq!(size_text(4_500_000), "4.5 MB");
    }

    #[test]
    fn events_of_every_kind() {
        // Only while a recording runs.
        let _lock = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_on(false);
        chat(true, "nothing");
        assert!(take().is_empty());
        set_on(true);
        file(true, "a.txt", Some(10), Via::Send, None);
        file(false, "b.txt", None, Via::Manager, Some("@agent.no_space: C:"));
        chat(false, "hello\nthere");
        clipboard(true, Clip::Text(42));
        clipboard(false, Clip::Files(3));
        clipboard(false, Clip::Image(1000));
        terminal(true);
        terminal(false);
        tunnel(true, 13389, "192.168.1.20", 3389);
        tunnel(false, 8080, "fe80::1", 80);
        permission("clipboard", false);
        privacy(true);
        lock(false);
        lock(true);
        lock(true);
        lock(false);
        restart();
        guest(true, "Anna");
        guest(false, "Anna");
        process_ended("notepad.exe", 42);
        service("Spooler", "set_start", "manual");
        service("Spooler", "restart", "");
        service("Spooler", "delete", "");
        camera_on("Integrated Camera", 1280, 720);
        camera_on("", 640, 480);
        camera_off(Some("viewer"));
        camera_off(Some("person"));
        camera_off(None);
        credential("Local admin", true, "");
        credential("Local admin", false, "@agent.credential_not_password_field");
        let events = take();
        set_on(false);
        let jsons: Vec<&str> = events.iter().map(|e| e.json.as_str()).collect();
        assert_eq!(
            jsons,
            [
                r#"{"k":"file_out","n":"a.txt","b":10,"via":"send"}"#,
                r#"{"k":"file_in","n":"b.txt","via":"manager","ok":false,"e":"agent.no_space"}"#,
                r#"{"k":"chat_in","t":"hello\nthere"}"#,
                r#"{"k":"clip_out","c":"text","b":42}"#,
                r#"{"k":"clip_in","c":"files","n":3}"#,
                r#"{"k":"clip_in","c":"image","b":1000}"#,
                r#"{"k":"term_open"}"#,
                r#"{"k":"term_close"}"#,
                r#"{"k":"tunnel_add","p":13389,"to":"192.168.1.20:3389"}"#,
                r#"{"k":"tunnel_remove","p":8080,"to":"[fe80::1]:80"}"#,
                r#"{"k":"perm","s":"clipboard","on":false}"#,
                r#"{"k":"privacy","on":true}"#,
                r#"{"k":"lock","on":true}"#,
                r#"{"k":"lock","on":false}"#,
                r#"{"k":"restart"}"#,
                r#"{"k":"guest_join","n":"Anna"}"#,
                r#"{"k":"guest_leave","n":"Anna"}"#,
                r#"{"k":"proc_end","n":"notepad.exe","pid":42}"#,
                r#"{"k":"service","n":"Spooler","a":"start_type","v":"manual"}"#,
                r#"{"k":"service","n":"Spooler","a":"restart"}"#,
                r#"{"k":"camera_on","n":"Integrated Camera","w":1280,"h":720}"#,
                r#"{"k":"camera_on","w":640,"h":480}"#,
                r#"{"k":"camera_off","by":"viewer"}"#,
                r#"{"k":"camera_off","by":"person"}"#,
                r#"{"k":"camera_off"}"#,
                r#"{"k":"credential","n":"Local admin","ok":true}"#,
                r#"{"k":"credential","n":"Local admin","ok":false,"e":"agent.credential_not_password_field"}"#,
            ]
        );
        // Every text is translated (no key left as it is).
        for e in &events {
            assert!(!e.text.contains("recev.") && !e.text.contains('{'), "{}", e.text);
        }
        assert!(events.windows(2).all(|w| w[0].at_us <= w[1].at_us));
    }
}
