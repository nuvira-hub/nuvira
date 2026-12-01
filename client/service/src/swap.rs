//! Replacing a program file that may be running (Windows).
//!
//! A running program cannot be overwritten or deleted, but it can be renamed. The
//! program is moved aside as `<name>.old.exe` and the new one takes its name. What
//! cannot be renamed over is a `<name>.old.exe` that is itself running: on
//! PC-LABORATORIO (2026-11-29) the app stayed open across the update to 0.99.7, so
//! it ran from `nuvira.old.exe`, and every update after that failed with "access
//! denied" on moving `nuvira.exe` aside (427 attempts in 22 hours, each stopping the
//! service). Tried on a Windows 11 VM: `std::fs::rename` and `MoveFileExW` behave the
//! same, both rename a running program, both fail onto a running target, while
//! renaming the running `.old.exe` itself to another name works. So a busy
//! `.old.exe` is first moved to a name of its own, deleted at the next restart.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};
use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
use windows::core::{HSTRING, PCWSTR};

/// `nuvira.exe` → `nuvira.old.exe` (any name: `nuvira-host=x.exe` → `nuvira-host=x.old.exe`).
pub fn aside_path(program: &Path) -> PathBuf {
    program.with_extension("old.exe")
}

/// Renames `from` to `to`, which must not exist.
pub fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    unsafe {
        MoveFileExW(&HSTRING::from(from.as_os_str()), &HSTRING::from(to.as_os_str()), MOVE_FILE_FLAGS(0))
    }
    .map_err(|e| std::io::Error::from_raw_os_error(e.code().0 & 0xFFFF))
}

/// Asks Windows to delete `path` at the next restart (administrators only; harmless
/// otherwise). For a copy put aside that is still running.
fn delete_at_restart(path: &Path) {
    let _ =
        unsafe { MoveFileExW(&HSTRING::from(path.as_os_str()), PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
}

/// A name next to `program` that does not exist: `<name>.<tag>-<seconds>[-n].exe`.
fn unique_name(program: &Path, tag: &str) -> PathBuf {
    let secs = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let mut n = 0u32;
    loop {
        let suffix = if n == 0 { format!("{tag}-{secs}.exe") } else { format!("{tag}-{secs}-{n}.exe") };
        let path = program.with_extension(suffix);
        if !path.exists() {
            return path;
        }
        n += 1;
    }
}

/// Moves `program` aside, also when the copy moved aside last time is still running
/// (an app not restarted after the update), and returns where it went: normally
/// `<name>.old.exe`, which the rescue task knows. The running old copy goes to
/// `<name>.old-<seconds>.exe`, deleted at the next restart and by [`clean_aside`].
pub fn put_aside(program: &Path) -> Result<PathBuf> {
    let aside = aside_path(program);
    let _ = std::fs::remove_file(&aside);
    if aside.exists() {
        let parked = unique_name(program, "old");
        match move_file(&aside, &parked) {
            Ok(()) => delete_at_restart(&parked),
            // Not even that: the program itself goes to a name of its own.
            Err(_) => {
                let target = unique_name(program, "old");
                move_file(program, &target).with_context(|| format!("moving aside {}", program.display()))?;
                delete_at_restart(&target);
                return Ok(target);
            }
        }
    }
    move_file(program, &aside).with_context(|| format!("moving aside {}", program.display()))?;
    Ok(aside)
}

/// Removes the copies [`put_aside`] gave a name of their own once nothing runs them
/// (those still running stay until the next restart).
pub fn clean_aside(program: &Path) {
    let (Some(dir), Some(stem)) = (program.parent(), program.file_stem().and_then(|s| s.to_str())) else {
        return;
    };
    let prefix = format!("{}.old-", stem.to_ascii_lowercase());
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name.starts_with(&prefix) && name.ends_with(".exe") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Checks, before anything is stopped, that `program` can be moved aside: it is
/// renamed to a name of its own and back. Something that holds it without letting it
/// be renamed (a scan, a backup, a security program) makes this fail, and the
/// service then keeps running instead of stopping for an update that cannot go through.
pub fn check_movable(program: &Path) -> Result<()> {
    if !program.exists() {
        return Ok(());
    }
    let probe = unique_name(program, "probe");
    move_file(program, &probe).with_context(|| format!("{} cannot be moved aside now", program.display()))?;
    let mut back = move_file(&probe, program);
    for _ in 0..20 {
        if back.is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        back = move_file(&probe, program);
    }
    back.with_context(|| format!("putting {} back from {}", program.display(), probe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-swap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Runs a copy of this test program from `path`: it stays running (and so its
    /// file stays mapped) until killed.
    fn run_copy(path: &Path) -> Child {
        std::fs::copy(std::env::current_exe().unwrap(), path).unwrap();
        let child = Command::new(path)
            .args(["--ignored", "--exact", "swap::tests::stays_running", "--nocapture"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(500));
        child
    }

    #[test]
    #[ignore = "helper: run by the other tests as a running program"]
    fn stays_running() {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }

    // The case of PC-LABORATORIO: the program and the old copy both running. The old
    // copy gets a name of its own, the program becomes `.old.exe` and the leftover is
    // removed once it no longer runs.
    #[test]
    fn running_old_copy_does_not_block() {
        let dir = folder("busy");
        let program = dir.join("nuvira.exe");
        let aside = aside_path(&program);
        let mut app = run_copy(&program);
        let mut old_app = run_copy(&aside);
        // What the update did before: fails with access denied.
        assert!(std::fs::remove_file(&aside).is_err());
        assert_eq!(std::fs::rename(&program, &aside).unwrap_err().raw_os_error(), Some(5));

        assert_eq!(put_aside(&program).unwrap(), aside);
        assert!(!program.exists() && aside.exists());
        std::fs::write(&program, b"new").unwrap();
        let parked: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("nuvira.old-"))
            .collect();
        assert_eq!(parked.len(), 1);
        clean_aside(&program);
        assert!(parked[0].path().exists(), "still running: kept");
        let _ = old_app.kill();
        let _ = old_app.wait();
        clean_aside(&program);
        assert!(!parked[0].path().exists());
        let _ = app.kill();
        let _ = app.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn running_program_is_movable_and_put_back() {
        let dir = folder("probe");
        let program = dir.join("nuvira.exe");
        let mut app = run_copy(&program);
        check_movable(&program).unwrap();
        assert!(program.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no probe left");
        let _ = app.kill();
        let _ = app.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    // Held open without sharing deletion (a scan, a backup tool): the probe fails and
    // the file stays where it was.
    #[test]
    fn held_program_is_not_movable() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder("held");
        let program = dir.join("nuvira.exe");
        std::fs::write(&program, b"program").unwrap();
        const FILE_SHARE_READ: u32 = 1;
        let held = std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&program).unwrap();
        assert!(check_movable(&program).is_err());
        assert!(program.exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(held);
        check_movable(&program).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn free_old_copy_is_replaced() {
        let dir = folder("free");
        let program = dir.join("nuvira-host=x.exe");
        std::fs::write(&program, b"current").unwrap();
        std::fs::write(aside_path(&program), b"older").unwrap();
        let aside = put_aside(&program).unwrap();
        assert_eq!(aside, dir.join("nuvira-host=x.old.exe"));
        assert_eq!(std::fs::read(&aside).unwrap(), b"current");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
