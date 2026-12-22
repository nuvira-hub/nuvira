//! Restart of the controlled computer, asked for by the viewer (`Restart`).
//!
//! Offered only with unattended access, so that the agent comes back by itself:
//! - Windows: the service starts the agent again after the boot. `shutdown /r /f`
//!   closes the open programs without asking (unsaved work is lost: the viewer
//!   warns before asking), a few seconds after the answer has left;
//! - Linux: `systemctl reboot` through logind, as the signed-in user, passing over
//!   the session's own inhibitors (apps with unsaved work on GNOME), not those of
//!   the system; the computer comes back only with automatic login (see the
//!   service's notes);
//! - macOS: the "restart" Apple event to loginwindow (`kAERestart`, what the
//!   Apple menu does without its dialog), which needs no administrator. The open
//!   apps are asked to quit: one with unsaved work can stop the restart. The Mac
//!   comes back only with automatic login, then the LaunchAgent starts the agent.

use anyhow::Result;

/// Windows, the service's agent (SYSTEM): it can restart into safe mode with
/// networking. The service is registered for safe mode first, so that it starts
/// there and the technician gets the computer back; when it starts in safe mode it
/// takes the setting off again, so that the next restart is a normal one.
pub fn safe_mode_available(unattended: bool) -> bool {
    cfg!(windows) && unattended
}

/// Registers the service for safe mode with networking and asks for it at the next
/// boot (`bcdedit /set {current} safeboot network`).
/// The service's registration for safe mode with networking.
#[cfg(windows)]
const SAFE_BOOT_KEY: &str = r"HKLM\SYSTEM\CurrentControlSet\Control\SafeBoot\Network\nuvira";

#[cfg(windows)]
pub fn prepare_safe_mode() -> Result<()> {
    use anyhow::{Context, bail};
    let system =
        std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    let run = |exe: &str, args: &[&str]| -> Result<()> {
        let out = std::process::Command::new(system.join("System32").join(exe))
            .args(args)
            .output()
            .with_context(|| exe.to_string())?;
        if !out.status.success() {
            bail!("{exe} {}: {}", args.join(" "), String::from_utf8_lossy(&out.stdout).trim());
        }
        Ok(())
    };
    run(
        "reg.exe",
        &["add", SAFE_BOOT_KEY, "/ve", "/d", "Service", "/f"],
    )?;
    run("bcdedit.exe", &["/set", "{current}", "safeboot", "network"])
}

#[cfg(not(windows))]
pub fn prepare_safe_mode() -> Result<()> {
    anyhow::bail!("safe mode is only on Windows")
}

/// The system can be restarted from here.
pub fn available() -> bool {
    cfg!(any(windows, target_os = "linux", target_os = "macos"))
}

/// `other_users` knows who else is signed in (Hello.restart_users). Not on macOS:
/// loginwindow does not restart with other people signed in anyway.
pub fn knows_users() -> bool {
    cfg!(any(windows, target_os = "linux"))
}

/// The other people signed in on this computer, whose sessions a restart closes
/// too: user names, without this session's own, each once.
#[cfg(windows)]
pub fn other_users() -> Vec<String> {
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW, WTSEnumerateSessionsW, WTSFreeMemory,
        WTSQuerySessionInformationW, WTSUserName,
    };
    use windows::core::PWSTR;

    let user_of = |id: u32| -> Option<String> {
        let mut buffer = PWSTR::null();
        let mut bytes = 0u32;
        unsafe { WTSQuerySessionInformationW(Some(WTS_CURRENT_SERVER_HANDLE), id, WTSUserName, &mut buffer, &mut bytes) }
            .ok()?;
        // SAFETY: a NUL-terminated UTF-16 string until WTSFreeMemory.
        let name = unsafe { buffer.to_string() }.unwrap_or_default();
        unsafe { WTSFreeMemory(buffer.0.cast()) };
        (!name.is_empty()).then_some(name)
    };
    let mut own = 0u32;
    let _ = unsafe { ProcessIdToSessionId(std::process::id(), &mut own) };
    let own_user = user_of(own);
    let mut list: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    if unsafe { WTSEnumerateSessionsW(Some(WTS_CURRENT_SERVER_HANDLE), 0, 1, &mut list, &mut count) }.is_err() {
        return Vec::new();
    }
    // SAFETY: WTSEnumerateSessionsW returned `count` entries, freed below.
    let ids: Vec<u32> = unsafe { std::slice::from_raw_parts(list, count as usize) }.iter().map(|s| s.SessionId).collect();
    unsafe { WTSFreeMemory(list.cast()) };
    // Active and disconnected sessions alike (fast user switching leaves the others
    // disconnected): `shutdown /r /f` closes them all.
    let mut names: Vec<String> =
        ids.into_iter().filter(|&id| id != own).filter_map(user_of).filter(|n| Some(n) != own_user.as_ref()).collect();
    names.sort_unstable_by_key(|n| n.to_lowercase());
    names.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    names
}

#[cfg(target_os = "linux")]
pub fn other_users() -> Vec<String> {
    let own = std::env::var("USER").unwrap_or_default();
    let Ok(out) = std::process::Command::new("loginctl").args(["list-sessions", "--no-legend"]).output() else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for id in String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.split_whitespace().next()) {
        // People's sessions only: not the greeters' nor the user managers.
        let Ok(info) =
            std::process::Command::new("loginctl").args(["show-session", id, "-p", "Name", "-p", "Class"]).output()
        else {
            continue;
        };
        let info = String::from_utf8_lossy(&info.stdout);
        let value = |key: &str| info.lines().find_map(|l| l.strip_prefix(key)).unwrap_or("").to_string();
        let (name, class) = (value("Name="), value("Class="));
        if class == "user" && !name.is_empty() && name != own && !names.contains(&name) {
            names.push(name);
        }
    }
    names.sort();
    names
}

#[cfg(not(any(windows, target_os = "linux")))]
pub fn other_users() -> Vec<String> {
    Vec::new()
}

/// Asks the system to restart; `Err` with the reason when it refused.
#[cfg(windows)]
pub fn restart() -> Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
    let exe = std::path::Path::new(&system).join("System32").join("shutdown.exe");
    // A few seconds: the answer reaches the viewer before the network goes down.
    // "p:4:1" = planned, application maintenance (event log).
    let output = std::process::Command::new(exe)
        .args(["/r", "/f", "/t", "3", "/d", "p:4:1", "/c", "NuviraHub: remote restart"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    check(output)
}

/// Forced, as on Windows (`shutdown /r /f`): the person's own block inhibitors
/// are passed over (`systemctl reboot -i`). GNOME's gnome-session takes one
/// ("user session inhibited") as soon as an app has unsaved work, and logind then
/// refuses the restart (`CanReboot` = "challenge") unless polkit grants
/// `org.freedesktop.login1.reboot-ignore-inhibit`, `auth_admin_keep` by default:
/// the packages' rule (`client/app/linux/nuvira-restart.rules`) grants it to the
/// person at the computer. Inhibitors of the system or of other people (an update
/// being installed, for example) are never passed over: the restart is refused.
/// Without the rule (installed without the packages), GNOME is asked to restart
/// instead: its dialog shows the apps with unsaved work and restarts by itself
/// after 60 s (GNOME 48), or at once with its Restart button. The technician,
/// told so, sees it in the session, which stays open (the agent then ends as at
/// any restart, and the viewer connects again).
#[cfg(target_os = "linux")]
pub fn restart() -> Result<()> {
    // SAFETY: getuid has no failure mode.
    let own = unsafe { libc::getuid() };
    // Root (the sign-in screen's agent): as before, logind decides.
    let blockers = if own == 0 { None } else { shutdown_blockers() };
    if let Some(list) = &blockers {
        let foreign: Vec<&Blocker> = list.iter().filter(|b| b.uid != own).collect();
        for b in &foreign {
            tracing::warn!(
                who = %b.who,
                why = %b.why,
                uid = b.uid,
                "restart blocked by an inhibitor of the system or of another user"
            );
        }
        if !foreign.is_empty() {
            anyhow::bail!("@agent.restart_blocked");
        }
    }
    let own_blockers = blockers.as_ref().is_some_and(|l| !l.is_empty());
    if own_blockers {
        for b in blockers.iter().flatten() {
            tracing::info!(
                who = %b.who,
                why = %b.why,
                "restart: passing over the session's own inhibitor (unsaved work is lost)"
            );
        }
    }
    let mut args = vec!["reboot", "--no-ask-password"];
    if own_blockers {
        args.push("-i");
    }
    let output = std::process::Command::new("systemctl").args(&args).output()?;
    match check(output) {
        Ok(()) => Ok(()),
        // The session stays open: the technician sees GNOME's dialog and answers it.
        Err(e) if own_blockers && gnome_session_reboot() => {
            tracing::warn!(
                "systemctl reboot -i refused ({e:#}): GNOME asked to restart, its dialog waits for an answer"
            );
            anyhow::bail!("@agent.restart_answer_on_screen")
        }
        Err(e) => Err(e),
    }
}

/// A logind block inhibitor of shutdown (`ListInhibitors`).
#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq)]
struct Blocker {
    who: String,
    why: String,
    uid: u32,
}

/// The block inhibitors of shutdown, `None` when they cannot be read.
#[cfg(target_os = "linux")]
fn shutdown_blockers() -> Option<Vec<Blocker>> {
    let out = std::process::Command::new("busctl")
        .args([
            "--json=short",
            "call",
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "ListInhibitors",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        tracing::debug!("busctl ListInhibitors: {}", String::from_utf8_lossy(&out.stderr).trim());
        return None;
    }
    parse_blockers(&out.stdout)
}

/// `busctl --json=short` of `ListInhibitors` (`a(ssssuu)`: what, who, why, mode,
/// uid, pid): those blocking shutdown, strong or weak.
#[cfg(target_os = "linux")]
fn parse_blockers(json: &[u8]) -> Option<Vec<Blocker>> {
    let value: serde_json::Value = serde_json::from_slice(json).ok()?;
    let rows = value.get("data")?.get(0)?.as_array()?;
    let mut list = Vec::new();
    for row in rows {
        let field = |i: usize| row.get(i).and_then(|v| v.as_str()).unwrap_or("");
        let blocks = matches!(field(3), "block" | "block-weak");
        if blocks && field(0).split(':').any(|w| w == "shutdown") {
            let uid = row.get(4).and_then(|v| v.as_u64()).and_then(|u| u32::try_from(u).ok())?;
            list.push(Blocker { who: field(1).to_string(), why: field(2).to_string(), uid });
        }
    }
    Some(list)
}

/// Asks GNOME's session manager to restart (`org.gnome.SessionManager.Reboot`),
/// without waiting: the call returns only when the session ends. `false` without
/// gnome-session.
#[cfg(target_os = "linux")]
fn gnome_session_reboot() -> bool {
    let call = |method: &str| {
        let mut cmd = std::process::Command::new("busctl");
        cmd.args([
            "--user",
            "call",
            "--timeout=1h",
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
            method,
        ]);
        cmd
    };
    let present = call("CanShutdown").output().is_ok_and(|o| o.status.success());
    if !present {
        return false;
    }
    match call("Reboot").stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(e) => {
            tracing::warn!("busctl not started: {e}");
            false
        }
    }
}

/// The event starts closing the apps at once, this agent among them: it is sent
/// two seconds later from a thread, after the answer has reached the viewer.
/// A refusal is only logged; the viewer then finds the agent still online and
/// connects again.
#[cfg(target_os = "macos")]
pub fn restart() -> Result<()> {
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(2));
        match std::process::Command::new("/usr/bin/osascript")
            .args(["-e", "tell application \"loginwindow\" to «event aevtrest»"])
            .output()
        {
            Ok(output) => {
                if let Err(e) = check(output) {
                    tracing::warn!("restart refused by macOS: {e:#}");
                }
            }
            Err(e) => tracing::warn!("osascript not started: {e}"),
        }
    });
    Ok(())
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn restart() -> Result<()> {
    anyhow::bail!("@agent.restart_unavailable")
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn check(output: std::process::Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let text = String::from_utf8_lossy(&output.stderr);
    let text = if text.trim().is_empty() { String::from_utf8_lossy(&output.stdout) } else { text };
    anyhow::bail!("{} ({})", text.trim(), output.status)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn blockers_from_busctl() {
        let json = br#"{"type":"a(ssssuu)","data":[[
            ["sleep","UPower","Pause device polling","delay",0,1100],
            ["shutdown","alessandro","user session inhibited","block",1000,997],
            ["handle-power-key:handle-suspend-key","alessandro","GNOME handling keypresses","block",1000,1129],
            ["shutdown:sleep","PackageKit","Installing updates","block-weak",0,42],
            ["shutdown","x","y","delay",0,1]]]}"#;
        let list = parse_blockers(json).unwrap();
        assert_eq!(
            list,
            [
                Blocker { who: "alessandro".into(), why: "user session inhibited".into(), uid: 1000 },
                Blocker { who: "PackageKit".into(), why: "Installing updates".into(), uid: 0 },
            ]
        );
        assert_eq!(parse_blockers(br#"{"type":"a(ssssuu)","data":[[]]}"#).unwrap(), []);
        assert!(parse_blockers(b"nonsense").is_none());
    }
}
