//! Linux: dpkg (its status file, read here) or rpm (`rpm -qa`), flatpak
//! (`flatpak list`) and snap (snapd's REST API on its socket). A package is
//! `user_facing` when it owns a menu entry (a visible .desktop file in
//! /usr/share/applications); flatpak apps and snaps of type "app" always.

use nuvira_proto::v1::SoftwareItem;

fn item(source: &str, name: &str, version: &str, publisher: &str, id: &str) -> SoftwareItem {
    SoftwareItem {
        name: name.into(),
        version: version.into(),
        publisher: publisher.into(),
        scope: "machine".into(),
        source: source.into(),
        id: id.into(),
        ..Default::default()
    }
}

/// The packages installed in a dpkg status file (`Status: … installed`).
/// The ID is the package name; `installed` is left 0 (dpkg does not keep it).
pub(crate) fn dpkg_status(text: &str) -> Vec<SoftwareItem> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let mut fields = std::collections::HashMap::new();
        for line in block.lines() {
            // Continuation lines (descriptions, conffiles) start with a space.
            if line.starts_with([' ', '\t']) {
                continue;
            }
            if let Some((k, v)) = line.split_once(':') {
                fields.insert(k.trim(), v.trim());
            }
        }
        let installed =
            fields.get("Status").is_some_and(|s| s.split_whitespace().last() == Some("installed"));
        let Some(name) = fields.get("Package").filter(|n| !n.is_empty() && installed) else { continue };
        let publisher = fields.get("Maintainer").map_or("", |m| m.split('<').next().unwrap_or("").trim());
        let mut i = item("deb", name, fields.get("Version").unwrap_or(&""), publisher, name);
        i.size = fields.get("Installed-Size").and_then(|s| s.parse::<u64>().ok()).unwrap_or(0) * 1024;
        out.push(i);
    }
    out
}

/// The query format of `rpm -qa` that [`rpm_list`] reads.
pub(crate) const RPM_FORMAT: &str =
    "%{NAME}\\t%{EPOCHNUM}:%{VERSION}-%{RELEASE}\\t%{VENDOR}\\t%{INSTALLTIME}\\t%{SIZE}\\n";

/// Lines of `rpm -qa --queryformat RPM_FORMAT` (the GPG keys, which rpm lists
/// as packages, are left out).
pub(crate) fn rpm_list(text: &str) -> Vec<SoftwareItem> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 5 || f[0].is_empty() || f[0] == "gpg-pubkey" {
                return None;
            }
            let version = f[1].strip_prefix("0:").unwrap_or(f[1]);
            let vendor = if f[2] == "(none)" { "" } else { f[2] };
            let mut i = item("rpm", f[0], version, vendor, f[0]);
            i.installed = f[3].trim().parse().unwrap_or(0);
            i.size = f[4].trim().parse().unwrap_or(0);
            Some(i)
        })
        .collect()
}

/// The columns of `flatpak list` that [`flatpak_list`] reads.
pub(crate) const FLATPAK_COLUMNS: &str = "--columns=application,name,version,origin,installation";

/// Lines of `flatpak list --app FLATPAK_COLUMNS` (tab separated).
pub(crate) fn flatpak_list(text: &str) -> Vec<SoftwareItem> {
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').map(str::trim).collect();
            if f.len() < 5 || f[0].is_empty() || f[0] == "Application ID" {
                return None;
            }
            let name = if f[1].is_empty() { f[0] } else { f[1] };
            let mut i = item("flatpak", name, f[2], "", f[0]);
            i.scope = if f[4] == "user" { "user" } else { "machine" }.into();
            i.user_facing = true;
            Some(i)
        })
        .collect()
}

/// The body of snapd's `GET /v2/snaps` answer.
pub(crate) fn snaps(json: &str) -> Vec<SoftwareItem> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(json) else { return Vec::new() };
    let Some(list) = v.get("result").and_then(|r| r.as_array()) else { return Vec::new() };
    list.iter()
        .filter_map(|s| {
            let id = s.get("name")?.as_str()?;
            let text = |k: &str| s.get(k).and_then(|v| v.as_str()).unwrap_or("");
            let name = if text("title").is_empty() { id } else { text("title") };
            let publisher = s
                .get("publisher")
                .and_then(|p| p.get("display-name"))
                .and_then(|p| p.as_str())
                .unwrap_or(text("developer"));
            let mut i = item("snap", name, text("version"), publisher, id);
            i.size = s.get("installed-size").and_then(|v| v.as_u64()).unwrap_or(0);
            i.installed = rfc3339(text("install-date")).unwrap_or(0);
            i.user_facing = text("type") == "app";
            Some(i)
        })
        .collect()
}

/// Unix seconds of "2024-05-01T12:34:56.123+02:00" / "…Z".
pub(crate) fn rfc3339(s: &str) -> Option<i64> {
    let (date, rest) = s.split_once('T')?;
    let mut d = date.split('-');
    let day = super::date_unix(d.next()?.parse().ok()?, d.next()?.parse().ok()?, d.next()?.parse().ok()?)?;
    let time = rest.get(..8)?;
    let mut t = time.split(':');
    let (h, m, sec): (i64, i64, i64) =
        (t.next()?.parse().ok()?, t.next()?.parse().ok()?, t.next()?.parse().ok()?);
    let zone = rest[8..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone {
        "Z" | "z" | "" => 0,
        z => {
            let sign = if z.starts_with('-') { -1 } else { 1 };
            let (zh, zm) = z.get(1..)?.split_once(':')?;
            sign * (zh.parse::<i64>().ok()? * 3600 + zm.parse::<i64>().ok()? * 60)
        }
    };
    Some(day + h * 3600 + m * 60 + sec - offset)
}

/// A .desktop file shown in the menus: an application, not NoDisplay nor Hidden.
pub(crate) fn desktop_visible(text: &str) -> bool {
    let mut in_entry = false;
    let mut application = true;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        match (k.trim(), v.trim()) {
            ("NoDisplay" | "Hidden", "true") => return false,
            ("Type", t) => application = t == "Application",
            _ => {}
        }
    }
    application
}

/// The package of a dpkg file list (`/var/lib/dpkg/info/NAME[:ARCH].list`).
pub(crate) fn dpkg_list_package(file_name: &str) -> Option<&str> {
    let stem = file_name.strip_suffix(".list")?;
    Some(stem.split(':').next().unwrap_or(stem))
}

#[cfg(target_os = "linux")]
pub fn list() -> Vec<SoftwareItem> {
    let desktop = os::visible_desktop_files();
    let mut out = match std::fs::read_to_string("/var/lib/dpkg/status") {
        Ok(status) if !status.trim().is_empty() => os::dpkg(&status, &desktop),
        _ => os::rpm(&desktop),
    };
    out.extend(os::flatpak());
    out.extend(os::snap());
    out
}

#[cfg(target_os = "linux")]
mod os {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant, UNIX_EPOCH};

    const APPLICATIONS: &str = "/usr/share/applications";
    const TIMEOUT: Duration = Duration::from_secs(20);

    /// The visible .desktop files of the system's menu.
    pub fn visible_desktop_files() -> HashSet<String> {
        let Ok(dir) = std::fs::read_dir(APPLICATIONS) else { return HashSet::new() };
        dir.flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "desktop"))
            .filter(|p| std::fs::read_to_string(p).is_ok_and(|t| desktop_visible(&t)))
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    }

    /// The installed packages of dpkg: the time of installation is the one of
    /// the package's file list, the menu entries are found in those lists.
    pub fn dpkg(status: &str, desktop: &HashSet<String>) -> Vec<SoftwareItem> {
        let mut times: HashMap<String, i64> = HashMap::new();
        let mut facing: HashSet<String> = HashSet::new();
        if let Ok(dir) = std::fs::read_dir("/var/lib/dpkg/info") {
            for e in dir.flatten() {
                let file = e.file_name().to_string_lossy().into_owned();
                let Some(package) = dpkg_list_package(&file) else { continue };
                let time = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_secs() as i64);
                let slot = times.entry(package.to_string()).or_insert(0);
                *slot = (*slot).max(time);
                if !desktop.is_empty()
                    && let Ok(files) = std::fs::read_to_string(e.path())
                    && files.lines().any(|l| l.starts_with(APPLICATIONS) && desktop.contains(l))
                {
                    facing.insert(package.to_string());
                }
            }
        }
        let mut out = dpkg_status(status);
        for i in &mut out {
            i.installed = times.get(&i.id).copied().unwrap_or(0);
            i.user_facing = facing.contains(&i.id);
        }
        out
    }

    pub fn rpm(desktop: &HashSet<String>) -> Vec<SoftwareItem> {
        let Some(out) = run("rpm", &["-qa", "--queryformat", RPM_FORMAT]) else { return Vec::new() };
        let mut list = rpm_list(&out);
        if !desktop.is_empty() {
            let mut args = vec!["-qf", "--queryformat", "%{NAME}\\n"];
            args.extend(desktop.iter().map(String::as_str));
            // Files of no package give a sentence (with spaces): not a name.
            let owners: HashSet<String> = run("rpm", &args)
                .unwrap_or_default()
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty() && !l.contains(' '))
                .map(str::to_string)
                .collect();
            for i in &mut list {
                i.user_facing = owners.contains(&i.id);
            }
        }
        list
    }

    pub fn flatpak() -> Vec<SoftwareItem> {
        run("flatpak", &["list", "--app", FLATPAK_COLUMNS]).map(|o| flatpak_list(&o)).unwrap_or_default()
    }

    /// snapd's list over its socket (HTTP/1.0: the answer ends with the
    /// connection, never chunked).
    pub fn snap() -> Vec<SoftwareItem> {
        let path = "/run/snapd.socket";
        if !std::path::Path::new(path).exists() {
            return Vec::new();
        }
        let get = || -> std::io::Result<String> {
            let mut s = std::os::unix::net::UnixStream::connect(path)?;
            s.set_read_timeout(Some(Duration::from_secs(10)))?;
            s.set_write_timeout(Some(Duration::from_secs(10)))?;
            s.write_all(b"GET /v2/snaps HTTP/1.0\r\nHost: localhost\r\n\r\n")?;
            let mut answer = Vec::new();
            s.take(32 * 1024 * 1024).read_to_end(&mut answer)?;
            Ok(String::from_utf8_lossy(&answer).into_owned())
        };
        match get() {
            Ok(answer) => answer.split_once("\r\n\r\n").map(|(_, body)| snaps(body)).unwrap_or_default(),
            Err(e) => {
                tracing::debug!(error = %e, "diagnostics: snapd not read");
                Vec::new()
            }
        }
    }

    /// A command's output, None when it is missing, fails or takes too long.
    fn run(program: &str, args: &[&str]) -> Option<String> {
        let mut child = Command::new(program)
            .args(args)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut out = Vec::new();
            let _ = stdout.read_to_end(&mut out);
            out
        });
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if started.elapsed() < TIMEOUT => std::thread::sleep(Duration::from_millis(20)),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    tracing::debug!(program, "diagnostics: command stopped (too long)");
                    return None;
                }
            }
        };
        let out = reader.join().ok()?;
        // `rpm -qf` exits 1 when a file has no package: its output is still good.
        if !status.success() && out.is_empty() {
            return None;
        }
        Some(String::from_utf8_lossy(&out).into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DPKG: &str = "Package: bash\n\
Status: install ok installed\n\
Priority: required\n\
Installed-Size: 1864\n\
Maintainer: Ubuntu Developers <ubuntu-devel-discuss@lists.ubuntu.com>\n\
Architecture: amd64\n\
Version: 5.2.21-2ubuntu4\n\
Description: GNU Bourne Again SHell\n Bash is an sh-compatible command language interpreter.\n .\n Line: with a colon\n\
\n\
Package: removed-one\n\
Status: deinstall ok config-files\n\
Version: 1.0\n\
\n\
Package: firefox\n\
Status: hold ok installed\n\
Maintainer: Mozilla\n\
Architecture: amd64\n\
Version: 1:133.0\n\
Conffiles:\n /etc/firefox/syspref.js 0123\n\
\n";

    #[test]
    fn parses_dpkg_status() {
        let list = dpkg_status(DPKG);
        assert_eq!(list.len(), 2);
        let b = &list[0];
        assert_eq!(
            (b.name.as_str(), b.version.as_str(), b.publisher.as_str()),
            ("bash", "5.2.21-2ubuntu4", "Ubuntu Developers")
        );
        assert_eq!(
            (b.size, b.source.as_str(), b.id.as_str(), b.scope.as_str()),
            (1864 * 1024, "deb", "bash", "machine")
        );
        assert_eq!(
            (list[1].name.as_str(), list[1].version.as_str(), list[1].size),
            ("firefox", "1:133.0", 0)
        );
        assert!(dpkg_status("").is_empty());
        assert_eq!(dpkg_list_package("libc6:amd64.list"), Some("libc6"));
        assert_eq!(dpkg_list_package("bash.list"), Some("bash"));
        assert_eq!(dpkg_list_package("bash.md5sums"), None);
    }

    #[test]
    fn parses_rpm() {
        let out = "bash\t0:5.2.26-3.fc40\tFedora Project\t1714000000\t8123456\n\
gpg-pubkey\t0:a15b79cc-63d04c2c\t(none)\t1714000000\t0\n\
firefox\t1:133.0-1.fc40\t(none)\t1715000000\t260000000\n\
broken line\n";
        let list = rpm_list(out);
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].name.as_str(), list[0].version.as_str(), list[0].publisher.as_str()),
            ("bash", "5.2.26-3.fc40", "Fedora Project")
        );
        assert_eq!(
            (list[0].installed, list[0].size, list[0].source.as_str()),
            (1_714_000_000, 8_123_456, "rpm")
        );
        assert_eq!((list[1].version.as_str(), list[1].publisher.as_str()), ("1:133.0-1.fc40", ""));
    }

    #[test]
    fn parses_flatpak() {
        let out = "org.mozilla.firefox\tFirefox\t133.0\tflathub\tsystem\n\
com.example.Tool\t\t\tflathub\tuser\n\
short\tline\n";
        let list = flatpak_list(out);
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].name.as_str(), list[0].version.as_str(), list[0].id.as_str()),
            ("Firefox", "133.0", "org.mozilla.firefox")
        );
        assert_eq!((list[0].scope.as_str(), list[0].source.as_str()), ("machine", "flatpak"));
        assert_eq!((list[1].name.as_str(), list[1].scope.as_str()), ("com.example.Tool", "user"));
        assert!(list.iter().all(|i| i.user_facing));
    }

    #[test]
    fn parses_snaps() {
        let json = r#"{"type":"sync","status-code":200,"result":[
 {"name":"firefox","title":"Firefox","version":"133.0-2","type":"app","installed-size":262144000,
  "install-date":"2024-11-20T10:00:00.123456789+01:00","publisher":{"id":"x","display-name":"Mozilla✓"}},
 {"name":"core22","version":"20241001","type":"base","installed-size":77000000,"install-date":"2024-10-01T00:00:00Z","developer":"canonical"},
 {"title":"no name"}
]}"#;
        let list = snaps(json);
        assert_eq!(list.len(), 2);
        assert_eq!(
            (list[0].name.as_str(), list[0].id.as_str(), list[0].publisher.as_str()),
            ("Firefox", "firefox", "Mozilla✓")
        );
        assert_eq!((list[0].installed, list[0].size), (1_732_093_200, 262_144_000));
        assert!(list[0].user_facing && !list[1].user_facing);
        assert_eq!((list[1].name.as_str(), list[1].publisher.as_str()), ("core22", "canonical"));
        assert!(snaps("not json").is_empty());
        assert!(snaps(r#"{"result":"oops"}"#).is_empty());
    }

    #[test]
    fn rfc3339_times() {
        assert_eq!(rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339("2024-11-20T10:00:00+01:00"), Some(1_732_093_200));
        assert_eq!(rfc3339("2024-11-20T09:00:00.5Z"), Some(1_732_093_200));
        assert_eq!(rfc3339("2024-11-20T04:00:00-05:00"), Some(1_732_093_200));
        assert_eq!(rfc3339("yesterday"), None);
    }

    #[test]
    fn desktop_files() {
        assert!(desktop_visible("[Desktop Entry]\nType=Application\nName=Files\n"));
        assert!(!desktop_visible("[Desktop Entry]\nType=Application\nNoDisplay=true\n"));
        assert!(!desktop_visible("[Desktop Entry]\nHidden=true\n"));
        assert!(!desktop_visible("[Desktop Entry]\nType=Link\n"));
        // Keys of an action group do not count.
        assert!(desktop_visible("[Desktop Entry]\nType=Application\n[Desktop Action new]\nNoDisplay=true\n"));
    }
}
