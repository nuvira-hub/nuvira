//! Windows: may a process be ended, and ending it.

use crate::{Error, common};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, HLOCAL, HWND, LPARAM, LocalFree, WPARAM};
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowThreadProcessId, PostMessageW, WM_CLOSE,
};
use windows::core::{BOOL, HSTRING, PWSTR};

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

fn open(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<Handle> {
    unsafe { OpenProcess(access, false, pid) }.map(Handle)
}

/// "DOMAIN\name" (or "name" for the well-known accounts) of a SID string.
pub fn user_name(sid: &str) -> String {
    let mut psid = PSID::default();
    if unsafe { ConvertStringSidToSidW(&HSTRING::from(sid), &mut psid) }.is_err() {
        return String::new();
    }
    let mut name = [0u16; 256];
    let mut domain = [0u16; 256];
    let (mut n, mut d) = (name.len() as u32, domain.len() as u32);
    let mut kind = SID_NAME_USE::default();
    let ok = unsafe {
        LookupAccountSidW(
            None,
            psid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut n,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut d,
            &mut kind,
        )
    }
    .is_ok();
    unsafe {
        LocalFree(Some(HLOCAL(psid.0)));
    }
    if !ok {
        return sid.to_string();
    }
    let name = String::from_utf16_lossy(&name[..n as usize]);
    let domain = String::from_utf16_lossy(&domain[..d as usize]);
    // "NT AUTHORITY\SYSTEM" reads better as "SYSTEM"; local and domain users keep it.
    if domain.is_empty()
        || domain.eq_ignore_ascii_case("NT AUTHORITY")
        || domain.eq_ignore_ascii_case("Window Manager")
    {
        name
    } else {
        format!("{domain}\\{name}")
    }
}

/// Whether this process's account may end it: opening it to terminate works.
pub fn can_end(pid: u32, _parent: u32, _uid: Option<&str>) -> bool {
    // The idle process and "System".
    pid > 4 && open(pid, PROCESS_TERMINATE).is_ok()
}

/// Unix seconds of a process's start, as sysinfo counts them.
fn started(h: &Handle) -> Option<i64> {
    let (mut c, mut e, mut k, mut u) = Default::default();
    unsafe { GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) }.ok()?;
    let c: FILETIME = c;
    let t = ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64;
    Some((t / 10_000_000) as i64 - 11_644_473_600)
}

/// The top-level windows of a process (also hidden ones, as taskkill does).
fn windows_of(pid: u32) -> Vec<HWND> {
    struct Search {
        pid: u32,
        found: Vec<HWND>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let s = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if pid == s.pid {
            s.found.push(hwnd);
        }
        true.into()
    }
    let mut s = Search { pid, found: Vec::new() };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut s as *mut Search as isize));
    }
    s.found
}

pub fn end(pid: u32, started_at: i64, force: bool) -> Result<(), Error> {
    let h = open(pid, PROCESS_TERMINATE | PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)
        .map_err(|e| super::error(&e))?;
    // The handle pins the process: check once more that it is the one asked for.
    if started(&h).is_some_and(|s| (s - started_at).abs() > 1) {
        return Err(common::changed());
    }
    let windows = if force { Vec::new() } else { windows_of(pid) };
    if windows.is_empty() {
        unsafe { TerminateProcess(h.0, 1) }.map_err(|e| super::error(&e))?;
        return if wait(&h) { Ok(()) } else { Err(common::failed("still running")) };
    }
    for w in &windows {
        unsafe {
            let _ = PostMessageW(Some(*w), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    if wait(&h) { Ok(()) } else { Err(common::failed("still running")) }
}

fn wait(h: &Handle) -> bool {
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::WaitForSingleObject;
    (unsafe { WaitForSingleObject(h.0, 5000) }) == WAIT_OBJECT_0
}

#[cfg(test)]
mod tests {
    #[test]
    fn well_known_accounts() {
        assert_eq!(super::user_name("S-1-5-18"), "SYSTEM");
        assert_eq!(super::user_name("not a sid"), "");
    }
}
