//! Processes through sysinfo; ending them and "may end" per system.

use crate::{Error, common};
use nuvira_proto::v1::{ProcessEnd, ProcessInfo, ProcessList};
use std::collections::HashMap;
#[cfg(unix)]
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System, UpdateKind};

/// How long a process is given to close when asked.
#[cfg(unix)]
const GRACE: Duration = Duration::from_secs(5);

pub struct Lister {
    sys: System,
    cpus: u32,
    /// User names by user ID (SID on Windows), looked up once.
    users: HashMap<String, String>,
    /// "May end" by (pid, started): it does not change while a process lives,
    /// and asking can be slow (antivirus hooks on PROCESS_TERMINATE opens).
    can_end: HashMap<(u32, i64), bool>,
}

impl Lister {
    pub fn new() -> Self {
        let mut sys = System::new();
        sys.refresh_cpu_list(sysinfo::CpuRefreshKind::nothing());
        let cpus = (sys.cpus().len() as u32).max(1);
        Self { sys, cpus, users: HashMap::new(), can_end: HashMap::new() }
    }

    pub fn list(&mut self) -> ProcessList {
        self.sys.refresh_memory();
        self.sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cpu()
                .with_memory()
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .with_exe(UpdateKind::OnlyIfNotSet),
        );
        let me = std::process::id();
        let mut can_end = HashMap::with_capacity(self.sys.processes().len());
        let mut processes = Vec::with_capacity(self.sys.processes().len());
        for (pid, p) in self.sys.processes() {
            // Threads of a process (Linux "tasks") are listed with it, not alone.
            if p.thread_kind().is_some_and(|k| k == sysinfo::ThreadKind::Userland) {
                continue;
            }
            let pid = pid.as_u32();
            let uid = p.user_id().map(|u| u.to_string());
            let user = match &uid {
                Some(uid) => self.users.entry(uid.clone()).or_insert_with(|| os::user_name(uid)).clone(),
                None => String::new(),
            };
            let parent = p.parent().map_or(0, |p| p.as_u32());
            let started = p.start_time() as i64;
            let key = (pid, started);
            let may_end = match self.can_end.get(&key) {
                Some(v) => *v,
                None => pid != me && os::can_end(pid, parent, uid.as_deref()),
            };
            can_end.insert(key, may_end);
            processes.push(ProcessInfo {
                pid,
                parent,
                name: p.name().to_string_lossy().into_owned(),
                user,
                cpu: p.cpu_usage() / self.cpus as f32,
                memory: memory(pid).unwrap_or_else(|| p.memory()),
                started,
                command: command_line(p.cmd()),
                path: p.exe().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default(),
                can_end: may_end,
            });
        }
        self.can_end = can_end;
        processes.sort_by_key(|p| p.pid);
        tracing::debug!(count = processes.len(), "system tools: processes listed");
        ProcessList {
            processes,
            cpus: self.cpus,
            memory_total: self.sys.total_memory(),
            memory_used: self.sys.used_memory().min(self.sys.total_memory()),
        }
    }
}

/// The command line, arguments with spaces quoted.
fn command_line(cmd: &[std::ffi::OsString]) -> String {
    let mut s = String::new();
    for (i, a) in cmd.iter().enumerate() {
        let a = a.to_string_lossy();
        if i > 0 {
            s.push(' ');
        }
        if a.is_empty() || a.contains(char::is_whitespace) {
            s.push('"');
            s.push_str(&a);
            s.push('"');
        } else {
            s.push_str(&a);
        }
    }
    s
}

/// macOS: the physical footprint, the "Memory" of Activity Monitor and `top`.
/// The resident size (sysinfo's number) counts shared mappings too: a screen
/// capturing agent with a 27 MB footprint read ~975 MB. `None` when the
/// process may not be read (another user's, without root), as for sysinfo.
#[cfg(target_os = "macos")]
fn memory(pid: u32) -> Option<u64> {
    let mut info: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            (&mut info as *mut libc::rusage_info_v2).cast::<libc::rusage_info_t>(),
        )
    };
    (rc == 0).then_some(info.ri_phys_footprint)
}

/// Elsewhere sysinfo's resident size is the usual number.
#[cfg(not(target_os = "macos"))]
fn memory(_: u32) -> Option<u64> {
    None
}

/// One process now: (name, started, parent, gone), `None` when there is none.
fn probe(pid: u32) -> Option<(String, i64, u32, bool)> {
    let mut sys = System::new();
    let pid = Pid::from_u32(pid);
    sys.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, ProcessRefreshKind::nothing());
    let p = sys.process(pid)?;
    let gone = matches!(p.status(), ProcessStatus::Zombie | ProcessStatus::Dead);
    Some((
        p.name().to_string_lossy().into_owned(),
        p.start_time() as i64,
        p.parent().map_or(0, |p| p.as_u32()),
        gone,
    ))
}

/// Whether the process `pid` that started at `started` has ended.
#[cfg(unix)]
fn ended(pid: u32, started: i64) -> bool {
    match probe(pid) {
        None => true,
        Some((_, s, _, gone)) => gone || s != started,
    }
}

/// Waits up to `GRACE` for the process to end.
#[cfg(unix)]
fn wait_ended(pid: u32, started: i64) -> bool {
    let deadline = Instant::now() + GRACE;
    loop {
        if ended(pid, started) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn end(req: &ProcessEnd) -> Result<String, Error> {
    let me = std::process::id();
    if req.pid == me || req.pid == 0 {
        return Err(common::denied());
    }
    let (name, started, _, gone) = probe(req.pid).ok_or_else(common::not_found)?;
    if started != req.started {
        return Err(common::changed());
    }
    if gone {
        return Err(common::not_found());
    }
    // The program that runs this agent (the service, or the app that started
    // it): ending it would cut the session too.
    if let Some((_, _, my_parent, _)) = probe(me)
        && my_parent == req.pid
        && name.to_ascii_lowercase().starts_with("nuvira")
    {
        return Err(common::denied());
    }
    os::end(req.pid, req.started, req.force)?;
    tracing::info!(pid = req.pid, force = req.force, "system tools: process ended");
    Ok(name)
}

#[cfg(windows)]
use crate::win::process as os;

#[cfg(unix)]
mod os {
    use super::*;

    pub fn user_name(uid: &str) -> String {
        let Ok(uid) = uid.parse::<libc::uid_t>() else { return String::new() };
        let mut buf = vec![0 as libc::c_char; 16384];
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
        if rc != 0 || result.is_null() {
            return uid.to_string();
        }
        unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }.to_string_lossy().into_owned()
    }

    pub fn can_end(pid: u32, parent: u32, uid: Option<&str>) -> bool {
        // init / launchd; Linux kernel threads (kthreadd and its children).
        if pid <= 1 || (cfg!(target_os = "linux") && (pid == 2 || parent == 2)) {
            return false;
        }
        let euid = unsafe { libc::geteuid() };
        euid == 0 || uid.and_then(|u| u.parse::<libc::uid_t>().ok()) == Some(euid)
    }

    pub fn end(pid: u32, started: i64, force: bool) -> Result<(), Error> {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        if unsafe { libc::kill(pid as libc::pid_t, signal) } != 0 {
            let e = std::io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::EPERM) => common::denied(),
                Some(libc::ESRCH) => common::not_found(),
                _ => common::failed(e),
            });
        }
        if wait_ended(pid, started) { Ok(()) } else { Err(common::failed("still running")) }
    }
}

#[cfg(not(any(windows, unix)))]
mod os {
    use super::*;
    pub fn user_name(_: &str) -> String {
        String::new()
    }
    pub fn can_end(_: u32, _: u32, _: Option<&str>) -> bool {
        false
    }
    pub fn end(_: u32, _: i64, _: bool) -> Result<(), Error> {
        Err(common::unsupported())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_lines() {
        let c: Vec<std::ffi::OsString> = vec!["/bin/a b".into(), "-x".into(), "".into()];
        assert_eq!(command_line(&c), "\"/bin/a b\" -x \"\"");
    }

    /// Reads only: the list has this test process, with its name and start.
    #[test]
    fn lists_this_process() {
        let mut l = Lister::new();
        let first = l.list();
        // A bare CI container runs only a handful of processes (CI is set by
        // GitHub Actions); a real computer many.
        let at_least = if std::env::var_os("CI").is_some() { 1 } else { 5 };
        assert!(first.processes.len() > at_least && first.cpus >= 1 && first.memory_total > 0);
        // The system's figure, never above the total (the processes' sizes added up
        // may be: shared memory counted more than once).
        assert!(
            first.memory_used > 0 && first.memory_used <= first.memory_total,
            "used {} of {}",
            first.memory_used,
            first.memory_total
        );
        std::thread::sleep(sysinfo::MINIMUM_CPU_UPDATE_INTERVAL);
        let list = l.list();
        let me = list.processes.iter().find(|p| p.pid == std::process::id()).expect("this process");
        assert!(!me.can_end, "never this process");
        assert!(me.started > 1_600_000_000 && me.memory > 0 && !me.path.is_empty() && !me.user.is_empty());
        assert!(list.processes.iter().all(|p| p.cpu >= 0.0 && p.cpu <= 100.5));
        if std::env::var_os("CI").is_none() {
            assert!(list.processes.iter().any(|p| p.can_end), "some process of the same user");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn footprint_of_this_process() {
        let me = memory(std::process::id()).expect("own footprint");
        assert!(me > 0);
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(memory(1), None, "launchd only as root");
        }
    }

    #[test]
    fn refuses_this_process_and_a_changed_start() {
        let me = std::process::id();
        assert_eq!(end(&ProcessEnd { pid: me, started: 0, force: true }), Err(common::denied()));
        let parent = probe(me).unwrap().2;
        let started = probe(parent).map_or(0, |p| p.1);
        assert_eq!(
            end(&ProcessEnd { pid: parent, started: started + 7, force: true }),
            Err(common::changed())
        );
    }

    /// Starts a child process and ends it, gently then by force.
    #[test]
    fn ends_a_child() {
        for force in [false, true] {
            #[cfg(windows)]
            let mut child =
                std::process::Command::new("ping").args(["-n", "30", "127.0.0.1"]).spawn().unwrap();
            #[cfg(unix)]
            let mut child = std::process::Command::new("sleep").arg("30").spawn().unwrap();
            let started = probe(child.id()).unwrap().1;
            let name = end(&ProcessEnd { pid: child.id(), started, force }).unwrap();
            assert!(name.to_lowercase().starts_with("ping") || name == "sleep", "{name}");
            let _ = child.wait();
        }
    }
}
