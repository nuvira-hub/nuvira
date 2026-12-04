//! What leaves the computer in an error report is filtered here (plan 55, "What
//! a report contains"): never the user's name, the computer's name, paths of
//! the user's folders, file names, IP and MAC addresses, NuviraHub IDs, e-mail
//! addresses, keys or tokens.
//!
//! Two strengths: [`Scrub::code`] for the backtrace and the code location (paths
//! of source files stay, a user's folder in them does not: the release builder's
//! own folder included), [`Scrub::text`] for the panic's message and the log's
//! lines (every path becomes `<path>`, values of fields that may name a person or
//! a file become `<…>`).

use std::sync::LazyLock;

use regex::{Captures, Regex};

/// The names of this computer that must not leave it.
#[derive(Debug, Clone, Default)]
pub struct Scrub {
    /// (name, placeholder), longest first: the user's and the computer's names.
    names: Vec<(String, &'static str)>,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("valid pattern")
}

/// Paths of the users' folders: Windows (`C:\Users\name`, also with `/` and
/// `\\?\`), Linux (`/home/name`, `/var/home/name`), macOS (`/Users/name`).
static USER_FOLDERS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)(?P<head>\b[a-z]:[\\/]+(?:users|documents and settings)[\\/]+|(?:^|[\s"'(=:\[])(?:/var)?/home/|(?:^|[\s"'(=:\[])/Users/)(?P<name>[^\\/\r\n"'<>|*?:]+)"#,
    )
});
/// Any absolute path, Windows or Unix (two segments at least), or a UNC path.
/// Names with spaces (`/home/anna/My Files/Invoice Rossi.pdf`): the words after
/// it go too, up to one with a separator or a file's extension, three plain
/// words at most before it (`… and /tmp/x` is one path; `… for printing` stays).
static PATHS: LazyLock<Regex> = LazyLock::new(|| {
    re(concat!(
        r#"(?i)(?:\b[a-z]:[\\/]|\\\\[^\\\s"']+\\|(?:^|(?P<pre>[\s"'(=\[]))/(?:[^/\s"']+/)+)[^\s"'<>|,;)\]]*"#,
        r#"(?:(?:[ ][^\s"'<>|,;)\]=]+){0,3}[ ][^\s"'<>|,;)\]=]*(?:[\\/]|\.[a-z0-9]{1,5}\b)[^\s"'<>|,;)\]]*)*"#,
    ))
});
/// Host names (a server's, a computer's on the network): three labels or more,
/// or two with a common top-level domain (`example.com`, not `main.rs`).
static HOSTS: LazyLock<Regex> = LazyLock::new(|| {
    re(r"(?i)\b[a-z0-9](?:[a-z0-9-]*[a-z0-9])?(?:\.[a-z0-9](?:[a-z0-9-]*[a-z0-9])?)*\.[a-z]{2,}\b")
});
const COMMON_TLDS: [&str; 18] = [
    "com", "net", "org", "dev", "io", "it", "de", "fr", "es", "eu", "uk", "ch", "at", "local", "lan", "home",
    "internal", "cloud",
];
static EMAILS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b[a-z0-9._%+-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)+\b"));
static MACS: LazyLock<Regex> = LazyLock::new(|| re(r"(?i)\b[0-9a-f]{2}(?:[:-][0-9a-f]{2}){5}\b"));
static IPV4: LazyLock<Regex> = LazyLock::new(|| re(r"\b\d{1,3}(?:\.\d{1,3}){3}\b"));
static IPV6: LazyLock<Regex> =
    LazyLock::new(|| re(r"(?i)(?:\b|::)[0-9a-f]{0,4}(?::[0-9a-f]{0,4}){2,7}(?:%\w+)?"));
/// 9-digit NuviraHub IDs, also written in groups of three.
static IDS: LazyLock<Regex> = LazyLock::new(|| re(r"\b\d{3}[ -]?\d{3}[ -]?\d{3}\b"));
/// Keys, fingerprints, tokens: long runs of hex or base64.
static SECRETS: LazyLock<Regex> = LazyLock::new(|| re(r"\b[0-9a-fA-F]{32,}\b|\b[A-Za-z0-9+/_-]{40,}={0,2}"));
/// Fields of the log that may name a person, an account, a computer or a file
/// (the key; where its value ends: [`field_value_end`]).
static FIELDS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r#"(?i)\b(?P<key>[a-z_]*(?:name|user|account|email|mail|login|path|file|dir|folder|title|text|message|alias|viewer|host|server|ticket|note|invite|code|token|password|secret|key)s?)="#,
    )
});
/// Text in quotes (log messages often quote names): `"<…>"`.
static QUOTED: LazyLock<Regex> = LazyLock::new(|| re(r#""(?:[^"\\]|\\.){1,200}"|'[^'\s]{1,200}'"#));

impl Scrub {
    /// This computer's names: the user's (also as the last part of the home
    /// folder) and the computer's, from the environment.
    pub fn here() -> Scrub {
        let mut users: Vec<String> =
            ["USERNAME", "USER", "LOGNAME"].iter().filter_map(|v| std::env::var(v).ok()).collect();
        for home in ["USERPROFILE", "HOME"] {
            if let Some(name) = std::env::var_os(home).and_then(|h| {
                std::path::PathBuf::from(h).file_name().map(|n| n.to_string_lossy().into_owned())
            }) {
                users.push(name);
            }
        }
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut computers: Vec<String> =
            ["COMPUTERNAME", "HOSTNAME"].iter().filter_map(|v| std::env::var(v).ok()).collect();
        #[cfg(unix)]
        for file in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
            if let Ok(name) = std::fs::read_to_string(file) {
                computers.push(name.trim().to_string());
            }
        }
        #[cfg(target_os = "macos")]
        if let Ok(out) =
            std::process::Command::new("/usr/sbin/scutil").arg("--get").arg("ComputerName").output()
        {
            computers.push(String::from_utf8_lossy(&out.stdout).trim().to_string());
        }
        Scrub::with(&users, &computers)
    }

    /// The names given (names shorter than 3 characters, or system accounts, are
    /// left: they would cut ordinary words).
    pub fn with(users: &[String], computers: &[String]) -> Scrub {
        let ordinary =
            ["root", "system", "admin", "user", "users", "public", "default", "localhost", "nuvira"];
        let mut names: Vec<(String, &'static str)> = Vec::new();
        for (list, placeholder) in [(users, "<user>"), (computers, "<computer>")] {
            for name in list {
                let name = name.trim().trim_end_matches('$');
                if name.chars().count() < 3 || ordinary.contains(&name.to_ascii_lowercase().as_str()) {
                    continue;
                }
                // The short name of a computer too (host.example.com).
                let short = name.split('.').next().unwrap_or(name);
                for n in [name, short] {
                    if n.chars().count() >= 3 && !names.iter().any(|(m, _)| m.eq_ignore_ascii_case(n)) {
                        names.push((n.to_string(), placeholder));
                    }
                }
            }
        }
        names.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
        Scrub { names }
    }

    /// For the backtrace and the code's location: users' folders and names out,
    /// the rest (paths of source files, function names, addresses in memory) kept.
    pub fn code(&self, text: &str) -> String {
        let text = user_folders(text);
        self.names(&text)
    }

    /// For the panic's message and the log's lines.
    pub fn text(&self, text: &str) -> String {
        let text = fields(text);
        let text = PATHS
            .replace_all(&text, |c: &Captures| format!("{}<path>", c.name("pre").map_or("", |p| p.as_str())));
        // A user's folder left in what is not a whole path.
        let text = user_folders(&text);
        let text = QUOTED.replace_all(&text, "\"<…>\"");
        let text = EMAILS.replace_all(&text, "<email>");
        let text = HOSTS.replace_all(&text, |c: &Captures| {
            let host = &c[0];
            let labels: Vec<&str> = host.split('.').collect();
            let tld = labels.last().map(|l| l.to_ascii_lowercase()).unwrap_or_default();
            if labels.len() >= 3 || COMMON_TLDS.contains(&tld.as_str()) {
                "<host>".to_string()
            } else {
                host.to_string()
            }
        });
        let text = MACS.replace_all(&text, "<mac>");
        let text = IPV4.replace_all(&text, |c: &Captures| {
            let ip = &c[0];
            if ip.split('.').all(|p| p.parse::<u16>().is_ok_and(|n| n <= 255)) {
                "<ip>".to_string()
            } else {
                ip.to_string()
            }
        });
        let text = IPV6.replace_all(&text, |c: &Captures| {
            let s = &c[0];
            let hex = s.split('%').next().unwrap_or(s);
            let groups: Vec<&str> = hex.split(':').filter(|g| !g.is_empty()).collect();
            // Times (10:15:30) and Rust paths (module::item) are not addresses: two
            // groups at least, and "::", a letter or five groups and more.
            let address = groups.len() >= 2
                && (hex.contains("::")
                    || hex.chars().any(|ch| ch.is_ascii_alphabetic())
                    || groups.len() >= 5);
            if address { "<ip>".to_string() } else { s.to_string() }
        });
        let text = IDS.replace_all(&text, "<id>");
        let text = SECRETS.replace_all(&text, "<secret>");
        self.names(&text)
    }

    fn names(&self, text: &str) -> String {
        let mut out = text.to_string();
        for (name, placeholder) in &self.names {
            let pattern = format!(r"(?i)\b{}\b", regex::escape(name));
            if let Ok(r) = Regex::new(&pattern) {
                out = r.replace_all(&out, *placeholder).into_owned();
            } else {
                out = out.replace(name.as_str(), placeholder);
            }
        }
        out
    }
}

/// The values of the fields that may name someone or something become `<…>`.
fn fields(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut kept = 0;
    let mut from = 0;
    while let Some(c) = FIELDS.captures_at(text, from) {
        let all = c.get(0).expect("whole match");
        let end = field_value_end(text, all.end());
        from = end;
        if end == all.end() {
            // `key=` with nothing after it.
            continue;
        }
        out.push_str(&text[kept..all.start()]);
        out.push_str(&c["key"]);
        out.push_str("=<…>");
        kept = end;
    }
    out.push_str(&text[kept..]);
    out
}

/// Where the value of a field starting at `start` ends: a quoted one at its
/// closing quote; else its first word and the next words of the line up to the
/// next field (`word=`), since a value written with `%` (Display), such as a
/// path or a name with spaces (`path=/home/anna/My Files/Invoice Rossi.pdf`), has
/// no quotes. The field of a span (`conn{server=…}:`) is its first word only.
fn field_value_end(text: &str, start: usize) -> usize {
    let rest = &text[start..];
    if let Some(quoted) = rest.strip_prefix('"') {
        let mut escaped = false;
        for (i, ch) in quoted.char_indices() {
            match ch {
                '\n' => break,
                '\\' if !escaped => escaped = true,
                '"' if !escaped => return start + 1 + i + 1,
                _ => escaped = false,
            }
        }
    }
    let first = rest.find(|ch: char| ch.is_whitespace() || ch == ',').unwrap_or(rest.len());
    if first == 0 || rest[..first].contains('}') {
        return start + first;
    }
    let mut end = first;
    loop {
        let after = &rest[end..];
        let spaces = after.len() - after.trim_start_matches([' ', '\t']).len();
        if spaces == 0 {
            break;
        }
        let word = &after[spaces..];
        let len = word.find(char::is_whitespace).unwrap_or(word.len());
        if len == 0 || word[..len].contains('=') {
            break;
        }
        end += spaces + len;
    }
    start + end
}

/// `C:\Users\mario\…` → `C:\Users\<user>\…`, `/home/mario/…` → `/home/<user>/…`.
fn user_folders(text: &str) -> String {
    USER_FOLDERS.replace_all(text, |c: &Captures| format!("{}<user>", &c["head"])).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrub() -> Scrub {
        Scrub::with(&["mario.rossi".into(), "Mario".into()], &["UFFICIO-PC.studio.local".into()])
    }

    #[test]
    fn users_folders_in_code_paths() {
        let s = scrub();
        let bt = r"  12: nuvira_viewer::cpu::convert
             at C:\Users\mrbla\.cargo\registry\src\index.crates.io-1\wgpu-30.0.0\src\lib.rs:173:30
  13: std::rt::lang_start
             at /rustc/abc123/library/std/src/rt.rs:94:5
  14: main at /home/builder/nuvira/client/app/src/main.rs:10:5
  15: f at /Users/alice/src/x.rs:1:1
  16: g at \\?\C:\Users\Mario Rossi\x.rs:2:2";
        let out = s.code(bt);
        assert!(out.contains(r"C:\Users\<user>\.cargo\registry\src"), "{out}");
        assert!(out.contains("/rustc/abc123/library/std/src/rt.rs:94:5"), "{out}");
        assert!(out.contains("/home/<user>/nuvira/client/app/src/main.rs"), "{out}");
        assert!(out.contains("/Users/<user>/src/x.rs"), "{out}");
        assert!(out.contains(r"C:\Users\<user>\x.rs"), "{out}");
        assert!(out.contains("nuvira_viewer::cpu::convert"), "{out}");
        for gone in ["mrbla", "builder", "alice", "Rossi"] {
            assert!(!out.contains(gone), "{gone} in {out}");
        }
    }

    #[test]
    fn log_lines_lose_what_names_someone() {
        let s = scrub();
        let lines = [
            r#"2026-12-04T10:15:30.123Z  INFO nuvira_agent::signalling: connection request from "Anna Bianchi" (123456789)"#,
            "2026-12-04T10:15:31Z  INFO nuvira_agent: registered on nuvira.example.com: ID 123 456 789",
            r"2026-12-04T10:15:32Z  WARN nuvira_agent::files: file saved path=C:\Users\mario.rossi\Downloads\contratto.pdf",
            "2026-12-04T10:15:33Z  INFO nuvira_transport: direct path 192.168.1.20:50000 and [fe80::1c2b:3a4d:5e6f:7a8b%12]:443, relay 2607:5300:205:200::f3ae",
            "2026-12-04T10:15:34Z  INFO nuvira_app: signed in as mario.rossi@example.com on UFFICIO-PC",
            "2026-12-04T10:15:35Z  INFO nuvira_agent::lan: announced mac=aa:bb:cc:dd:ee:ff viewer_name=Anna account=anna",
            "2026-12-04T10:15:36Z  INFO nuvira_viewer: fingerprint 0123456789abcdef0123456789abcdef0123456789abcdef",
            "2026-12-04T10:15:37Z  INFO nuvira_app: opened /home/mario/Documenti/lettera.odt and /tmp/x/y.txt",
            "2026-12-04T10:15:38Z  INFO nuvira_app: hello Mario, on UFFICIO-PC.studio.local",
        ];
        let out: Vec<String> = lines.iter().map(|l| s.text(l)).collect();
        let all = out.join("\n");
        for gone in [
            "Anna",
            "Bianchi",
            "123456789",
            "123 456 789",
            "mario",
            "Mario",
            "contratto",
            "Downloads",
            "192.168.1.20",
            "fe80",
            "2607:5300",
            "example.com",
            "UFFICIO",
            "aa:bb:cc",
            "0123456789abcdef",
            "Documenti",
            "lettera",
            "y.txt",
            "studio.local",
        ] {
            assert!(!all.contains(gone), "{gone} left in:\n{all}");
        }
        // What helps to understand the crash stays: time, level, module, words.
        assert!(
            out[0].starts_with(
                "2026-12-04T10:15:30.123Z  INFO nuvira_agent::signalling: connection request from"
            ),
            "{}",
            out[0]
        );
        assert!(out[1].contains("registered on"), "{}", out[1]);
        assert!(out[2].contains("WARN nuvira_agent::files: file saved path=<…>"), "{}", out[2]);
        assert!(out[3].contains("direct path <ip>:50000"), "{}", out[3]);
        assert!(out[4].contains("<email>") && out[4].contains("<computer>"), "{}", out[4]);
        assert!(out[8].contains("hello <user>, on <host>"), "{}", out[8]);
    }

    /// Found on the Mint VM (2026-12-04): a file name with a space kept its second
    /// word (`path=<…> Rossi.pdf`).
    #[test]
    fn names_with_spaces_go_whole() {
        let s = Scrub::with(&["anna".into()], &["anna-laptop".into()]);
        let cases = [
            (
                r#"INFO nuvira::files: file received path=/home/anna/Documenti/Fattura Rossi.pdf viewer_name="Marco Bianchi""#,
                r#"INFO nuvira::files: file received path=<…> viewer_name=<…>"#,
            ),
            (
                "INFO x: pasted path=/home/anna/Le mie foto/Mare Bianchi 2026.jpg size=3",
                "INFO x: pasted path=<…> size=3",
            ),
            (
                r"WARN x: saved path=C:\Users\Mario Rossi\Documents\Offerta Bianchi.docx, retrying",
                "WARN x: saved path=<…>",
            ),
            (
                "INFO x: opened /home/anna/Documenti/Fattura Rossi.pdf for printing",
                "INFO x: opened <path> for printing",
            ),
            (
                r"INFO x: copied C:\Program Files\Studio Rossi\listino prezzi.xlsx to D:\Archivio Bianchi\x.txt now",
                "INFO x: copied <path> now",
            ),
            // Over-redaction rather than a leak: a word with an extension after a path goes with it.
            ("INFO x: wrote /tmp/x/report.txt and service.log", "INFO x: wrote <path>"),
            ("INFO x: wrote /tmp/x/report.txt, then stopped", "INFO x: wrote <path>, then stopped"),
            ("conn{server=1.2.3.4}: nuvira_agent: hello world", "conn{server=<…> nuvira_agent: hello world"),
            ("INFO x: empty name= here", "INFO x: empty name= here"),
            (r#"INFO x: name="a \"b\" c" done"#, "INFO x: name=<…> done"),
        ];
        for (line, expected) in cases {
            assert_eq!(s.text(line), expected, "from {line}");
        }
        // A multi-line log: a field's value never takes the next line.
        let log = "INFO a: path=/home/anna/x y.txt\nINFO b: still here";
        assert_eq!(s.text(log), "INFO a: path=<…>\nINFO b: still here");
    }

    #[test]
    fn ordinary_text_stays() {
        let s = scrub();
        for line in [
            "index out of bounds: the len is 0 but the index is 3",
            "2026-12-04T10:15:30Z  INFO nuvira_codec: encoder Media Foundation 1920x1080 at 30 fps, 8000 kbit/s",
            "Windows 10.0.26300 x86_64",
            "driver 31.0.101.5186",
            "2026-12-04T10:15:30.123Z  INFO nuvira_agent::files::receive: saved in main.rs and service.log",
            "connected to the service's agent",
        ] {
            assert_eq!(s.text(line), line);
        }
    }

    #[test]
    fn short_and_system_names_are_not_names() {
        let s = Scrub::with(&["al".into(), "root".into(), "SYSTEM".into()], &["PC".into()]);
        assert_eq!(s.text("the root of the system on the PC"), "the root of the system on the PC");
    }
}
