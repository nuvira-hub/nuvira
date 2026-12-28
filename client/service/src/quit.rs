//! Ending the copies of NuviraHub still running when it is removed: the app in
//! every person's session (visible or only in the tray / menu bar), its viewers,
//! and whatever else runs the program. The other remote-control programs
//! (TeamViewer, AnyDesk, Splashtop, RustDesk) quit theirs on uninstall as well:
//! nothing keeps running from a program that is no longer installed.
//!
//! The caller (this process) and its parent (the non-elevated copy that started an
//! elevated one, on Windows) are left alone.

use std::path::Path;
use std::time::{Duration, Instant};

/// How long the copies get to end by themselves before they are killed (Unix).
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(3);

/// Ends every other process whose program is `exe` and returns their IDs.
pub(crate) fn end_copies(exe: &Path) -> Vec<u32> {
    end_copies_within(exe, Duration::from_secs(5))
}

#[cfg(unix)]
fn end_copies_within(exe: &Path, wait: Duration) -> Vec<u32> {
    let exe = std::fs::canonicalize(exe).unwrap_or_else(|_| exe.to_path_buf());
    // SAFETY: getpid and getppid cannot fail.
    let spared = unsafe { [libc::getpid() as u32, libc::getppid() as u32] };
    let found: Vec<u32> = running(&exe).into_iter().filter(|pid| !spared.contains(pid)).collect();
    for &pid in &found {
        // SAFETY: kill with a pid read just above; at worst it is already gone.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    }
    let start = Instant::now();
    let left = |found: &[u32]| -> Vec<u32> {
        let now = running(&exe);
        found.iter().copied().filter(|pid| now.contains(pid)).collect()
    };
    let mut remaining = left(&found);
    while !remaining.is_empty() && start.elapsed() < GRACE.min(wait) {
        std::thread::sleep(Duration::from_millis(100));
        remaining = left(&remaining);
    }
    for &pid in &remaining {
        // SAFETY: as above.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    }
    while !remaining.is_empty() && start.elapsed() < wait {
        std::thread::sleep(Duration::from_millis(100));
        remaining = left(&remaining);
    }
    found
}

/// The processes running `exe` (a zombie has no program any more and is not listed).
#[cfg(target_os = "linux")]
fn running(exe: &Path) -> Vec<u32> {
    let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read_link(format!("/proc/{pid}/exe")).is_ok_and(|path| same_program(&path, exe))
        })
        .collect()
}

/// The kernel's name of a program replaced or deleted since it started (an update,
/// the package being removed) ends in " (deleted)".
#[cfg(target_os = "linux")]
fn same_program(path: &Path, exe: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.strip_suffix(" (deleted)").unwrap_or(&text);
    Path::new(text) == exe
}

#[cfg(target_os = "macos")]
fn running(exe: &Path) -> Vec<u32> {
    // SAFETY: a null buffer asks for the number of processes.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for the processes started in between.
    let mut pids = vec![0 as libc::c_int; count as usize + 64];
    let size = (pids.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int;
    // SAFETY: the buffer holds `size` bytes.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(count.max(0) as usize);
    pids.into_iter()
        .filter(|&pid| pid > 0)
        .filter(|&pid| {
            let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            // SAFETY: the buffer holds PROC_PIDPATHINFO_MAXSIZE bytes.
            let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
            len > 0 && {
                use std::os::unix::ffi::OsStrExt;
                Path::new(std::ffi::OsStr::from_bytes(&buffer[..len as usize])) == exe
            }
        })
        .map(|pid| pid as u32)
        .collect()
}

/// `nuvira service end-running` (as root), from the `.deb` / `.rpm` / AUR package's
/// removal (not an update): the agent of every person's own unattended access
/// (`nuvira-agent.service` of their systemd, started again by `Restart=always`
/// if only its process ended), then every other copy of the program: the app,
/// hidden in the tray or open, and its viewers.
#[cfg(target_os = "linux")]
pub fn before_package_removal() -> anyhow::Result<()> {
    crate::signin::ensure_root()?;
    let uids = std::fs::read_dir("/run/user")
        .map(|entries| {
            entries.flatten().filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()).collect()
        })
        .unwrap_or_else(|_| Vec::new());
    for uid in uids {
        let _ = crate::signin::as_user(uid, "systemctl", &["--user", "stop", "nuvira-agent.service"]);
    }
    let exe = std::env::current_exe()?;
    let ended = end_copies(&exe);
    if !ended.is_empty() {
        println!("NuviraHub closed in the sessions where it was running ({} processes)", ended.len());
    }
    Ok(())
}

#[cfg(windows)]
fn end_copies_within(exe: &Path, wait: Duration) -> Vec<u32> {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        GetCurrentProcessId, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW, TerminateProcess,
        WaitForSingleObject,
    };

    enable_debug_privilege();
    let own = unsafe { GetCurrentProcessId() };
    let processes = processes();
    let parent = processes.iter().find(|(pid, _)| *pid == own).map(|(_, parent)| *parent);
    let deadline = Instant::now() + wait;
    let mut ended = Vec::new();
    for (pid, _) in processes {
        if pid == own || Some(pid) == parent || pid == 0 || removing(pid) {
            continue;
        }
        let access = PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE;
        let Ok(process) = (unsafe { OpenProcess(access, false, pid) }) else { continue };
        let mut buffer = [0u16; 1024];
        let mut len = buffer.len() as u32;
        let image = unsafe {
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                windows::core::PWSTR(buffer.as_mut_ptr()),
                &mut len,
            )
        }
        .ok()
        .map(|()| String::from_utf16_lossy(&buffer[..len as usize]));
        if image.is_some_and(|image| same_program(Path::new(&image), exe))
            && unsafe { TerminateProcess(process, 1) }.is_ok()
        {
            let left = deadline.saturating_duration_since(Instant::now()).as_millis() as u32;
            let _ = unsafe { WaitForSingleObject(process, left) } == WAIT_OBJECT_0;
            ended.push(pid);
        }
        let _ = unsafe { CloseHandle(process) };
    }
    ended
}

/// Every process and its parent's ID.
#[cfg(windows)]
fn processes() -> Vec<(u32, u32)> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
    };

    let mut processes = Vec::new();
    if let Ok(snapshot) = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut more = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
        while more {
            processes.push((entry.th32ProcessID, entry.th32ParentProcessID));
            more = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
        }
        let _ = unsafe { CloseHandle(snapshot) };
    }
    processes
}

/// Followed by a process ID: that copy is removing NuviraHub through its MSI package
/// and waits for Windows Installer, whose uninstall action (another copy, as SYSTEM)
/// ends the copies still running: not this one, nor the one that started it.
#[cfg(windows)]
const REMOVING_EVENT: &str = r"Global\nuvira-removing-";

/// Marked by [`spare_while_removing`].
#[cfg(windows)]
fn removing(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE};

    let name = windows::core::HSTRING::from(format!("{REMOVING_EVENT}{pid}"));
    match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &name) } {
        Ok(event) => {
            let _ = unsafe { CloseHandle(event) };
            true
        }
        Err(_) => false,
    }
}

/// Marks this process and its parent (the copy that asked for administrator rights)
/// as removing NuviraHub ([`REMOVING_EVENT`], default security: administrators and
/// SYSTEM) until the result is dropped. Without it, `service uninstall
/// --remove-program` on a computer installed by the MSI was ended by the package's
/// own uninstall action: exit code 1 and nothing printed, the removal itself done.
#[cfg(windows)]
pub(crate) fn spare_while_removing() -> Spared {
    use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId};

    let own = unsafe { GetCurrentProcessId() };
    let parent = processes().into_iter().find(|(pid, _)| *pid == own).map(|(_, parent)| parent);
    let events = std::iter::once(own)
        .chain(parent)
        .filter_map(|pid| {
            let name = windows::core::HSTRING::from(format!("{REMOVING_EVENT}{pid}"));
            unsafe { CreateEventW(None, true, false, &name) }.ok()
        })
        .collect();
    Spared(events)
}

#[cfg(windows)]
pub(crate) struct Spared(Vec<windows::Win32::Foundation::HANDLE>);

#[cfg(windows)]
impl Drop for Spared {
    fn drop(&mut self) {
        for &event in &self.0 {
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(event) };
        }
    }
}

/// `exe` itself, or a copy of it moved aside when it was replaced while running
/// (`nuvira.old.exe`, `nuvira.old-<seconds>[-n].exe`, crate::swap): the app opened
/// before an update or a reinstall by the setup keeps running from there, and
/// Windows names the renamed file. Left running, it stayed in the tray after the
/// removal and kept the program folder (PC-LENOVO-ALE, 2026-12-23).
#[cfg(windows)]
fn same_program(image: &Path, exe: &Path) -> bool {
    if image.as_os_str().eq_ignore_ascii_case(exe.as_os_str()) {
        return true;
    }
    let (Some(dir), Some(exe_dir)) = (image.parent(), exe.parent()) else { return false };
    let (Some(name), Some(stem)) = (image.file_name(), exe.file_stem()) else { return false };
    let name = name.to_string_lossy().to_lowercase();
    let aside = format!("{}.old", stem.to_string_lossy().to_lowercase());
    dir.as_os_str().eq_ignore_ascii_case(exe_dir.as_os_str())
        && name.ends_with(".exe")
        && (name == format!("{aside}.exe") || name.starts_with(&format!("{aside}-")))
}

/// An administrator's copy opens the processes of the other people signed in only
/// with SeDebugPrivilege (held by the Administrators group, off until enabled);
/// SYSTEM (the MSI's uninstall action) does not need it.
#[cfg(windows)]
fn enable_debug_privilege() {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token) }
        .is_err()
    {
        return;
    }
    let mut luid = LUID::default();
    if unsafe { LookupPrivilegeValueW(None, SE_DEBUG_NAME, &mut luid) }.is_ok() {
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        let _ = unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None) };
    }
    let _ = unsafe { CloseHandle(token) };
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The copy removing through the MSI and the one that started it are marked
    /// while the guard lives, nothing else (the test needs administrator rights for
    /// the Global namespace, as the removal has: skipped without them).
    #[cfg(windows)]
    #[test]
    fn marks_the_removing_copy_and_its_parent() {
        let own = std::process::id();
        let parent = processes().into_iter().find(|(pid, _)| *pid == own).map(|(_, p)| p).unwrap();
        let spared = spare_while_removing();
        if spared.0.is_empty() {
            eprintln!("no administrator rights: not tried");
            return;
        }
        assert!(removing(own));
        assert!(removing(parent));
        assert!(!removing(4));
        drop(spared);
        assert!(!removing(own));
        assert!(!removing(parent));
    }

    /// A copy of a harmless system program in a folder of its own next to the test
    /// (in the build tree), started twice, ended by its path; the original program
    /// and its other runs are untouched.
    #[test]
    fn ends_the_copies_of_one_program_only() {
        let dir = std::env::current_exe()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("quit-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(windows)]
        let (source, name, args) = (
            Path::new(r"C:\Windows\System32\PING.EXE").to_path_buf(),
            "nuvira-quit-test.exe",
            ["-n", "60", "127.0.0.1"],
        );
        // Ubuntu's sleep may be a multi-call program (it goes by its name); the
        // shell does not replace itself with a command followed by another one.
        #[cfg(target_os = "linux")]
        let (source, name, args) =
            (Path::new("/bin/sh").to_path_buf(), "nuvira-quit-test", ["-c", "sleep 60; :"]);
        #[cfg(target_os = "macos")]
        let (source, name, args) = (Path::new("/bin/sleep").to_path_buf(), "nuvira-quit-test", ["60", "60"]);
        let copy = dir.join(name);
        std::fs::copy(&source, &copy).unwrap();
        // A copy of a system program keeps Apple's signature for another path and
        // is killed at start ("Code Signature Invalid"): signed again, ad hoc.
        #[cfg(target_os = "macos")]
        assert!(
            std::process::Command::new("/usr/bin/codesign")
                .args(["--force", "--sign", "-"])
                .arg(&copy)
                .output()
                .unwrap()
                .status
                .success()
        );
        let quiet = || std::process::Stdio::null();
        // "Text file busy" (Linux): another test's thread forked while the copy was
        // open for writing; it passes as soon as that child runs its program.
        let start = || {
            for _ in 0..100 {
                match std::process::Command::new(&copy).args(args).stdout(quiet()).spawn() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    started => return started.unwrap(),
                }
            }
            panic!("the copy stays busy");
        };
        let mut ours: Vec<_> = (0..2).map(|_| start()).collect();
        // Windows: the two running copies moved aside as an update does (crate::swap),
        // the program copied again and started once more; all three are its copies.
        #[cfg(windows)]
        {
            std::fs::rename(&copy, copy.with_extension("old-1.exe")).unwrap();
            std::fs::copy(&source, &copy).unwrap();
            ours.push(start());
        }
        let mut other = std::process::Command::new(&source).args(args).stdout(quiet()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(500));

        let mut ended = end_copies(&copy);
        ended.sort_unstable();
        let mut expected: Vec<u32> = ours.iter().map(|c| c.id()).collect();
        expected.sort_unstable();
        assert_eq!(ended, expected);
        for child in &mut ours {
            let status = child.wait().unwrap();
            assert!(!status.success(), "{status:?}");
        }
        assert!(other.try_wait().unwrap().is_none(), "the original program must keep running");
        let _ = other.kill();
        let _ = other.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
