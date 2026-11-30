//! Windows services through the Service Control Manager.

use crate::{Error, common};
use nuvira_proto::v1::{ServiceAction, ServiceInfo, ServiceList};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_NEVER_STARTED,
    ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::System::Services::*;
use windows::core::{HSTRING, PCWSTR};

/// How long a start or stop may take before the answer.
const WAIT: Duration = Duration::from_secs(30);

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn manager(access: u32) -> Result<Sc, Error> {
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Sc).map_err(|e| super::error(&e))
}

fn open(scm: &Sc, name: &str, access: u32) -> windows::core::Result<Sc> {
    unsafe { OpenServiceW(scm.0, &HSTRING::from(name), access) }.map(Sc)
}

/// A buffer filled by a "call, grow, call again" API, aligned for the structs in it.
fn query(mut call: impl FnMut(Option<&mut [u8]>, &mut u32) -> windows::core::Result<()>) -> Option<Vec<u64>> {
    let mut need = 0u32;
    match call(None, &mut need) {
        Ok(()) => return Some(Vec::new()),
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(_) => return None,
    }
    let mut buf = vec![0u64; (need as usize).div_ceil(8)];
    let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
    call(Some(bytes), &mut need).ok()?;
    Some(buf)
}

/// (start, description, display name) of a service.
fn config(svc: &Sc) -> (String, String, String) {
    let mut start = String::new();
    let mut display = String::new();
    if let Some(buf) = query(|b, need| unsafe {
        let len = b.as_ref().map_or(0, |b| b.len() as u32);
        QueryServiceConfigW(svc.0, b.map(|b| b.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW), len, need)
    }) && !buf.is_empty()
    {
        let c = unsafe { &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
        display = unsafe { super::wide(c.lpDisplayName.0) };
        start = match c.dwStartType {
            SERVICE_AUTO_START => {
                let delayed = query(|b, need| unsafe {
                    QueryServiceConfig2W(svc.0, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, b, need)
                })
                .filter(|b| !b.is_empty())
                .is_some_and(|b| {
                    unsafe { &*(b.as_ptr() as *const SERVICE_DELAYED_AUTO_START_INFO) }
                        .fDelayedAutostart
                        .as_bool()
                });
                if delayed { "delayed" } else { "auto" }
            }
            SERVICE_DEMAND_START => "manual",
            SERVICE_DISABLED => "disabled",
            _ => "",
        }
        .to_string();
    }
    let description =
        query(|b, need| unsafe { QueryServiceConfig2W(svc.0, SERVICE_CONFIG_DESCRIPTION, b, need) })
            .filter(|b| !b.is_empty())
            .map(|b| unsafe { super::wide((*(b.as_ptr() as *const SERVICE_DESCRIPTIONW)).lpDescription.0) })
            .unwrap_or_default();
    (start, description, display)
}

fn state(s: &SERVICE_STATUS_PROCESS) -> &'static str {
    match s.dwCurrentState {
        SERVICE_RUNNING => "running",
        SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => "starting",
        SERVICE_STOP_PENDING | SERVICE_PAUSE_PENDING => "stopping",
        SERVICE_STOPPED
            if s.dwWin32ExitCode != 0
                && s.dwWin32ExitCode != ERROR_SERVICE_NEVER_STARTED.0
                && s.dwWin32ExitCode != ERROR_SERVICE_NOT_ACTIVE.0 =>
        {
            "failed"
        }
        SERVICE_STOPPED => "stopped",
        _ => "unknown",
    }
}

const CHANGE: u32 = SERVICE_START | SERVICE_STOP | SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS;

pub fn list() -> Result<ServiceList, Error> {
    let scm = manager(SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)?;
    // At most 256 KB per call (larger buffers fail with RPC_X_BAD_STUB_DATA);
    // the resume handle continues where a full buffer stopped.
    let mut buf: Vec<u64> = vec![0; 32 * 1024];
    let mut entries: Vec<(String, String, SERVICE_STATUS_PROCESS)> = Vec::new();
    let mut resume = 0u32;
    loop {
        let (mut need, mut count) = (0u32, 0u32);
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
        let r = unsafe {
            EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                Some(bytes),
                &mut need,
                &mut count,
                Some(&mut resume),
                PCWSTR::null(),
            )
        };
        let more = match &r {
            Ok(()) => false,
            Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => true,
            Err(e) => return Err(super::error(e)),
        };
        let items = unsafe {
            std::slice::from_raw_parts(buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW, count as usize)
        };
        for i in items {
            let name = unsafe { super::wide(i.lpServiceName.0) };
            let display = unsafe { super::wide(i.lpDisplayName.0) };
            entries.push((name, display, i.ServiceStatusProcess));
        }
        if !more {
            break;
        }
        if count == 0 {
            return Err(common::failed("service list too large"));
        }
    }
    let mut services = Vec::with_capacity(entries.len());
    for (name, display, status) in entries {
        let (start, description) = match open(&scm, &name, SERVICE_QUERY_CONFIG) {
            Ok(svc) => {
                let (s, d, _) = config(&svc);
                (s, d)
            }
            Err(_) => Default::default(),
        };
        let can_change = !common::is_own_service(&name) && open(&scm, &name, CHANGE).is_ok();
        services.push(ServiceInfo {
            state: state(&status).into(),
            pid: status.dwProcessId,
            display_name: display,
            description,
            start,
            scope: "system".into(),
            can_change,
            name,
        });
    }
    services.sort_by_key(|s| s.display_name.to_lowercase());
    tracing::debug!(count = services.len(), "system tools: services listed");
    Ok(ServiceList { services })
}

fn status(svc: &Sc) -> Result<SERVICE_STATUS_PROCESS, Error> {
    let mut s = SERVICE_STATUS_PROCESS::default();
    let mut need = 0;
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(
            &mut s as *mut SERVICE_STATUS_PROCESS as *mut u8,
            size_of::<SERVICE_STATUS_PROCESS>(),
        )
    };
    unsafe { QueryServiceStatusEx(svc.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut need) }
        .map_err(|e| super::error(&e))?;
    Ok(s)
}

/// Waits while the service is in `pending`; returns its state then.
fn wait_while(
    svc: &Sc,
    pending: SERVICE_STATUS_CURRENT_STATE,
) -> Result<SERVICE_STATUS_CURRENT_STATE, Error> {
    let deadline = Instant::now() + WAIT;
    loop {
        let s = status(svc)?;
        if s.dwCurrentState != pending || Instant::now() >= deadline {
            return Ok(s.dwCurrentState);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn stop(svc: &Sc) -> Result<(), Error> {
    let mut s = SERVICE_STATUS::default();
    match unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut s) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
        Err(e) => return Err(super::error(&e)),
    }
    match wait_while(svc, SERVICE_STOP_PENDING)? {
        SERVICE_STOPPED => Ok(()),
        _ => Err(common::failed("still stopping")),
    }
}

fn start(svc: &Sc) -> Result<(), Error> {
    match unsafe { StartServiceW(svc.0, None) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => return Ok(()),
        Err(e) => return Err(super::error(&e)),
    }
    match wait_while(svc, SERVICE_START_PENDING)? {
        // Still starting after the wait is reported as done: it is on its way.
        SERVICE_RUNNING | SERVICE_START_PENDING => Ok(()),
        _ => {
            let code = status(svc).map(|s| s.dwWin32ExitCode).unwrap_or(0);
            Err(common::failed(format!("stopped (exit code {code})")))
        }
    }
}

fn set_start(svc: &Sc, start: &str) -> Result<(), Error> {
    let (kind, delayed) = match start {
        "auto" => (SERVICE_AUTO_START, false),
        "delayed" => (SERVICE_AUTO_START, true),
        "manual" => (SERVICE_DEMAND_START, false),
        "disabled" => (SERVICE_DISABLED, false),
        _ => return Err(common::failed("unknown start")),
    };
    unsafe {
        ChangeServiceConfigW(
            svc.0,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            kind,
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            PCWSTR::null(),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .map_err(|e| super::error(&e))?;
    if kind == SERVICE_AUTO_START {
        let info = SERVICE_DELAYED_AUTO_START_INFO { fDelayedAutostart: delayed.into() };
        unsafe {
            ChangeServiceConfig2W(
                svc.0,
                SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                Some(&info as *const _ as *const std::ffi::c_void),
            )
        }
        .map_err(|e| super::error(&e))?;
    }
    Ok(())
}

pub fn action(a: &ServiceAction) -> Result<String, Error> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let access = SERVICE_QUERY_CONFIG
        | SERVICE_QUERY_STATUS
        | match a.action.as_str() {
            "start" => SERVICE_START,
            "stop" => SERVICE_STOP,
            "restart" => SERVICE_START | SERVICE_STOP,
            _ => SERVICE_CHANGE_CONFIG,
        };
    let svc = open(&scm, &a.name, access).map_err(|e| super::error(&e))?;
    let (_, _, display) = config(&svc);
    match a.action.as_str() {
        "start" => start(&svc)?,
        "stop" => stop(&svc)?,
        "restart" => {
            stop(&svc)?;
            start(&svc)?;
        }
        _ => set_start(&svc, &a.start)?,
    }
    tracing::info!(service = a.name, action = a.action, "system tools: service changed");
    Ok(if display.is_empty() { a.name.clone() } else { display })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only: the services of this PC, with the event log among them.
    #[test]
    fn lists_services() {
        let list = list().unwrap();
        assert!(list.services.len() > 50, "{}", list.services.len());
        let ev = list.services.iter().find(|s| s.name.eq_ignore_ascii_case("EventLog")).expect("EventLog");
        assert_eq!((ev.state.as_str(), ev.start.as_str(), ev.scope.as_str()), ("running", "auto", "system"));
        assert!(ev.pid > 0 && !ev.display_name.is_empty() && !ev.description.is_empty());
        assert!(
            list.services.iter().any(|s| s.start == "manual")
                && list.services.iter().any(|s| s.start == "delayed")
        );
    }

    #[test]
    fn unknown_service() {
        let a = ServiceAction {
            name: "no-such-service-xyz".into(),
            action: "start".into(),
            ..Default::default()
        };
        assert_eq!(action(&a), Err(common::not_found()));
    }
}
