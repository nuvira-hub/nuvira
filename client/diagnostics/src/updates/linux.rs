//! Linux: PackageKit over the D-Bus system bus (GetUpdates from its cache: no
//! refresh, no rights needed), else Debian/Ubuntu `apt-check`. Restart needed:
//! `/run/reboot-required` (Debian/Ubuntu) or an installed kernel newer than
//! the running one.

use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use nuvira_proto::v1::Updates;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream, Proxy};

use super::linux_parse;
use crate::timed::mtime;

const PK: &str = "org.freedesktop.PackageKit";
const PK_PATH: &str = "/org/freedesktop/PackageKit";
const PK_TX: &str = "org.freedesktop.PackageKit.Transaction";
/// PkFilterEnum NONE as a bitfield (1 << 1).
const FILTER_NONE: u64 = 1 << 1;
/// PkRoleEnum.
const ROLE_REFRESH_CACHE: u32 = 13;
const ROLE_UPDATE_PACKAGES: u32 = 22;
/// PkExitEnum SUCCESS.
const EXIT_SUCCESS: u32 = 1;
const APT_CHECK: &str = "/usr/lib/update-notifier/apt-check";

pub(super) fn read() -> Updates {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let mut u = match packagekit(now) {
        Ok(u) => u,
        Err(pk_err) => match apt_check() {
            Ok(u) => u,
            Err(apt_err) => Updates { error: format!("{pk_err}; {apt_err}"), ..Default::default() },
        },
    };
    if !u.source.is_empty() {
        // The distribution's own timers (apt-daily, dnf-makecache) refresh
        // without PackageKit: the newest of all.
        u.last_check = u
            .last_check
            .max(mtime("/var/lib/apt/periodic/update-success-stamp"))
            .max(mtime("/var/cache/apt/pkgcache.bin"))
            .max(newest_repomd());
        // Any package installed or updated (approximate: also removals).
        u.last_install =
            u.last_install.max(mtime("/var/lib/dpkg/status")).max(mtime("/var/lib/rpm/rpmdb.sqlite"));
        u.reboot_required = reboot_required().into();
    }
    u
}

struct Collected {
    pk_major: u32,
    packages: Vec<(u32, String)>,
    error: Option<String>,
    exit: Option<u32>,
}

fn packagekit(now: i64) -> Result<Updates, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    let started = Instant::now();
    let (c, since_refresh, since_update) = rt.block_on(async {
        match tokio::time::timeout(Duration::from_secs(25), packagekit_async()).await {
            Ok(r) => r,
            Err(_) => Err("PackageKit did not answer in time".to_string()),
        }
    })?;
    tracing::debug!("diagnostics: PackageKit GetUpdates in {} ms", started.elapsed().as_millis());
    if let Some(e) = c.error {
        return Err(format!("PackageKit: {e}"));
    }
    if c.exit != Some(EXIT_SUCCESS) {
        return Err(format!("PackageKit: transaction ended with {:?}", c.exit));
    }
    let mut u = Updates { source: "packagekit".into(), ..Default::default() };
    let mut seen = HashSet::new();
    let (mut sec_titles, mut other_titles) = (Vec::new(), Vec::new());
    for (info, id) in c.packages {
        if !seen.insert(id.clone()) {
            continue;
        }
        let kind = linux_parse::classify(c.pk_major, info);
        u.pending += 1;
        if kind.security {
            u.security += 1;
            sec_titles.push(linux_parse::package_title(&id));
        } else {
            other_titles.push(linux_parse::package_title(&id));
        }
        if kind.important {
            u.important += 1;
        }
    }
    u.titles = super::titles(sec_titles, other_titles);
    let ago = |secs: u32| if secs == u32::MAX || secs == 0 { 0 } else { now - i64::from(secs) };
    u.last_check = ago(since_refresh);
    u.last_install = ago(since_update);
    Ok(u)
}

async fn packagekit_async() -> Result<(Collected, u32, u32), String> {
    let conn = Connection::system().await.map_err(|e| format!("D-Bus system bus: {e}"))?;
    let pk = Proxy::new(&conn, PK, PK_PATH, PK).await.map_err(|e| e.to_string())?;
    let pk_major: u32 = pk.get_property("VersionMajor").await.unwrap_or(1);
    let tx: OwnedObjectPath =
        pk.call("CreateTransaction", &()).await.map_err(|e| format!("PackageKit not available: {e}"))?;
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PK)
        .and_then(|r| r.path(tx.as_str()))
        .and_then(|r| r.interface(PK_TX))
        .map_err(|e| e.to_string())?
        .build();
    let mut signals =
        MessageStream::for_match_rule(rule, &conn, Some(1024)).await.map_err(|e| e.to_string())?;
    let txp = Proxy::new(&conn, PK, tx.as_str(), PK_TX).await.map_err(|e| e.to_string())?;
    // Never a prompt; low priority; cached metadata however old (no refresh).
    let hints = vec!["interactive=false", "background=true", "cache-age=4294967295"];
    if let Err(e) = txp.call::<_, _, ()>("SetHints", &(hints,)).await {
        tracing::debug!("diagnostics: PackageKit SetHints: {e}");
    }
    txp.call::<_, _, ()>("GetUpdates", &(FILTER_NONE,)).await.map_err(|e| format!("GetUpdates: {e}"))?;

    let mut c = Collected { pk_major, packages: Vec::new(), error: None, exit: None };
    while let Some(msg) = signals.next().await {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let member = header.member().map(|m| m.to_string()).unwrap_or_default();
        match member.as_str() {
            "Package" => {
                if let Ok((info, id, _summary)) = msg.body().deserialize::<(u32, String, String)>() {
                    c.packages.push((info, id));
                }
            }
            "Packages" => {
                if let Ok((list,)) = msg.body().deserialize::<(Vec<(u32, String, String)>,)>() {
                    c.packages.extend(list.into_iter().map(|(i, id, _)| (i, id)));
                }
            }
            "ErrorCode" => {
                if let Ok((code, details)) = msg.body().deserialize::<(u32, String)>() {
                    c.error = Some(format!("error {code}: {}", crate::timed::cut(&details, 200)));
                }
            }
            "Finished" => {
                c.exit = msg.body().deserialize::<(u32, u32)>().ok().map(|(exit, _)| exit);
                break;
            }
            _ => {}
        }
    }
    let since = |role: u32| {
        let pk = &pk;
        async move { pk.call::<_, _, u32>("GetTimeSinceAction", &(role,)).await.unwrap_or(u32::MAX) }
    };
    let refresh = since(ROLE_REFRESH_CACHE).await;
    let update = since(ROLE_UPDATE_PACKAGES).await;
    Ok((c, refresh, update))
}

/// Fedora and other rpm systems: the newest repository metadata downloaded
/// (PackageKit's own cache, dnf5, dnf4).
fn newest_repomd() -> i64 {
    let mut roots: Vec<std::path::PathBuf> = vec!["/var/cache/libdnf5".into(), "/var/cache/dnf".into()];
    if let Ok(versions) = std::fs::read_dir("/var/cache/PackageKit") {
        roots.extend(versions.flatten().map(|v| v.path().join("metadata")));
    }
    let mut newest = 0;
    for root in roots {
        let Ok(repos) = std::fs::read_dir(&root) else { continue };
        for repo in repos.flatten() {
            let path = repo.path().join("repodata/repomd.xml");
            newest = newest.max(mtime(&path.to_string_lossy()));
        }
    }
    newest
}

fn apt_check() -> Result<Updates, String> {
    if !std::path::Path::new(APT_CHECK).exists() {
        return Err("no apt-check".into());
    }
    let mut child = Command::new(APT_CHECK)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("apt-check: {e}"))?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(100)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("apt-check did not finish in time".into());
            }
        }
    }
    let out = child.wait_with_output().map_err(|e| format!("apt-check: {e}"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let (pending, security) = linux_parse::apt_check(&stderr).ok_or("apt-check: unexpected output")?;
    Ok(Updates { source: "apt".into(), pending, security, ..Default::default() })
}

fn reboot_required() -> &'static str {
    if std::path::Path::new("/run/reboot-required").exists() {
        return "yes";
    }
    let running = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let running = running.trim();
    if running.is_empty() {
        return "";
    }
    match linux_parse::kernel_reboot(running, &installed_kernels()) {
        Some(true) => "yes",
        Some(false) => "no",
        None => "",
    }
}

/// Versions of the installed kernels: /lib/modules/VERSION/vmlinuz (Fedora,
/// Arch) and /boot/vmlinuz-VERSION (Debian, Ubuntu).
fn installed_kernels() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/lib/modules") {
        for e in dir.flatten() {
            if e.path().join("vmlinuz").exists() {
                out.push(e.file_name().to_string_lossy().into_owned());
            }
        }
    }
    if let Ok(dir) = std::fs::read_dir("/boot") {
        for e in dir.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(v) = name.strip_prefix("vmlinuz-")
                && !v.contains("rescue")
                && !out.iter().any(|o| o == v)
            {
                out.push(v.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    /// The real update state of this computer: never fails for lack of data.
    #[test]
    fn real_updates() {
        let u = crate::updates(None, 1_800_000_000);
        if u.error.is_empty() {
            assert!(u.source == "packagekit" || u.source == "apt", "{}", u.source);
            assert!(u.security <= u.pending && u.important <= u.pending);
            assert!(u.titles.len() <= 20);
            assert!(["yes", "no", ""].contains(&u.reboot_required.as_str()));
        } else {
            assert!(u.source.is_empty());
        }
    }
}
