//! Running a blocking read on its own thread with a time limit: a WMI, COM or
//! D-Bus call that hangs must not hold the agent's blocking pool forever.

use std::sync::mpsc;
use std::time::Duration;

/// Runs `f` on a new thread and waits at most `limit` for its result. `None`:
/// it took too long (the thread is left to finish on its own) or panicked.
pub(crate) fn run<T: Send + 'static>(
    what: &str,
    limit: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    let spawned = std::thread::Builder::new().name(format!("diag-{what}")).spawn(move || {
        let _ = tx.send(f());
    });
    if let Err(e) = spawned {
        tracing::warn!("diagnostics: {what}: no thread: {e}");
        return None;
    }
    match rx.recv_timeout(limit) {
        Ok(v) => Some(v),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            tracing::warn!("diagnostics: {what}: no answer in {} s", limit.as_secs());
            None
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            tracing::warn!("diagnostics: {what}: the read failed (panic)");
            None
        }
    }
}

/// COM initialised (multithreaded) for the life of the value, on Windows.
#[cfg(windows)]
pub(crate) struct Com(bool);

#[cfg(windows)]
impl Com {
    pub(crate) fn init() -> Self {
        use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
        keep_mta();
        // S_FALSE (already initialised) also needs the matching uninitialise.
        Com(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok())
    }
}

/// Keeps the process's multithreaded apartment for the life of the process.
/// The installed packages are read with WinRT on a thread that did not
/// initialise COM (the implicit MTA, which holds no reference to it); when the
/// last thread that did (the disks' or the updates' read, at the same time
/// at the first inventory) uninitialised, COM tore the apartment down and
/// unloaded Windows.ApplicationModel.dll under the packages' read: the agent
/// crashed (c0000005 in "Windows.ApplicationModel.dll_unloaded", LAB
/// 2026-12-19, once in about 21 first starts).
#[cfg(windows)]
pub(crate) fn keep_mta() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // SAFETY: no arguments; the cookie is never given back, on purpose.
        match unsafe { windows::Win32::System::Com::CoIncrementMTAUsage() } {
            // The cookie is never passed to CoDecrementMTAUsage: the apartment stays for the whole process.
            Ok(_cookie) => {}
            Err(e) => tracing::debug!("diagnostics: the apartment is not kept: {e}"),
        }
    });
}

#[cfg(windows)]
impl Drop for Com {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

/// Unix seconds of an OLE automation date (days since 1899-12-30, UTC for the
/// Windows Update Agent); 0 for no date.
#[cfg(any(windows, test))]
pub(crate) fn ole_date_to_unix(date: f64) -> i64 {
    if !date.is_finite() || date <= 25569.0 {
        return 0;
    }
    ((date - 25569.0) * 86400.0).round() as i64
}

/// Unix seconds of a file's modification time (0 when it cannot be read).
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code))] // used on Windows and Linux
pub(crate) fn mtime(path: &str) -> i64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64)
}

/// Cuts a string to at most `max` characters.
pub(crate) fn cut(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ole_dates() {
        assert_eq!(ole_date_to_unix(0.0), 0);
        assert_eq!(ole_date_to_unix(25569.0), 0);
        // 2024-01-01 00:00 UTC = 45292.
        assert_eq!(ole_date_to_unix(45292.0), 1_704_067_200);
        assert_eq!(ole_date_to_unix(45292.5), 1_704_067_200 + 43_200);
    }

    #[test]
    fn cuts() {
        assert_eq!(cut("abc", 5), "abc");
        assert_eq!(cut("àbcdé", 3), "àbc");
    }

    #[test]
    fn timeouts() {
        assert_eq!(run("t", Duration::from_secs(5), || 7), Some(7));
        assert_eq!(run("t", Duration::from_millis(50), || std::thread::sleep(Duration::from_secs(2))), None);
        assert_eq!(run("t", Duration::from_secs(5), || -> u8 { panic!("boom") }), None);
    }
}
