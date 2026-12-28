//! "Continue as administrator" (docs/58-continue-as-administrator.md): the part with
//! the administrator's rights, for one session and without installing anything.
//!
//! [`continue_as_admin`] is what the app starts with the UAC prompt. It takes no
//! program and no command from anyone: only which process the app is and the hash of
//! a secret. It makes sure that the file it was started from is the program that is
//! running (the person's folder can be written by any of their programs), copies it
//! from that same open file to a folder in Program Files that only administrators
//! can write, and starts it as a temporary service (SYSTEM), which Windows forgets
//! as soon as it ends. It then waits only to remove the folder.
//!
//! [`run`] is that service: it starts the agent in the person's session, as the
//! installed service does ([`crate::launch`]), and ends with it.

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use tracing::{error, info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_CALL_NOT_IMPLEMENTED, FILETIME, HANDLE, HLOCAL, LocalFree, NO_ERROR, WAIT_OBJECT_0,
};
use windows::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, FILE_EXECUTE, FILE_GENERIC_READ, FILE_SHARE_READ, MOVEFILE_DELAY_UNTIL_REBOOT,
    MoveFileExW,
};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Services::{
    CloseServiceHandle, CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatus,
    QueryServiceStatusEx, RegisterServiceCtrlHandlerExW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
    SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
    SERVICE_ALL_ACCESS, SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DEMAND_START, SERVICE_ERROR_NORMAL, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    StartServiceCtrlDispatcherW, StartServiceW,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::config;
use crate::launch::AgentProcess;

/// Name of the service and of its folder, followed by [`RANDOM`] hexadecimal digits.
const PREFIX: &str = "nuvira-temporary-";
const RANDOM: usize = 16;
const EXE: &str = "nuvira.exe";
const DATA: &str = "data";

/// Everybody may read and run the program (parts of it run as the person), only
/// SYSTEM and administrators write; the owner is the administrators, not the account
/// that answered the prompt.
const DIR_ACCESS: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)";
/// Logs and what the agent keeps meanwhile: not for the others of the computer.
const DATA_ACCESS: &str = "O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Exit codes for the app (the same numbers in nuvira-agent `elevate_win`).
const EXIT_INSTALLED: i32 = 80;
const EXIT_NOT_ADMIN: i32 = 81;
const EXIT_PROGRAM: i32 = 82;
const EXIT_APP: i32 = 83;
const EXIT_COPY: i32 = 84;
const EXIT_SERVICE: i32 = 85;
const EXIT_ENDED: i32 = 86;

/// A folder left by a power cut is removed when it is this old: a newer one may be
/// of another person's session, about to start its service.
const LEFT_AFTER: Duration = Duration::from_secs(600);

/// How long the temporary service gives the agent after the app is gone.
const APP_GONE_WAIT: Duration = Duration::from_secs(8);

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The app's process: its ID and when it was created (`pid:ticks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct App {
    pid: u32,
    created: u64,
}

impl std::str::FromStr for App {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (pid, created) = text.split_once(':').ok_or("expected pid:created")?;
        Ok(App {
            pid: pid.parse().map_err(|_| "expected pid:created")?,
            created: created.parse().map_err(|_| "expected pid:created")?,
        })
    }
}

impl std::fmt::Display for App {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.pid, self.created)
    }
}

/// `--hash`: 64 hexadecimal digits, lower case (it goes on a command line).
pub fn parse_hash(text: &str) -> Result<String, String> {
    let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    match text.len() == 64 && text.chars().all(hex) {
        true => Ok(text.to_string()),
        false => Err("expected 64 hexadecimal digits".into()),
    }
}

struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

/// First thing in a process started for this (before anything reads a variable or
/// writes a file): the person's variables are theirs to set, and a normal program of
/// theirs can set them for the ones started as administrator.
pub fn prepare() {
    use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, SetDefaultDllDirectories};
    // The program's own imports come from System32 already (`/DEPENDENTLOADFLAG`).
    let _ = unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32) };
    let ours = |name: &str| name.to_ascii_uppercase().starts_with("NUVIRA_") || name == "RUST_LOG";
    let names: Vec<_> = std::env::vars_os().map(|(n, _)| n).filter(|n| ours(&n.to_string_lossy())).collect();
    for name in names {
        // SAFETY: the process still has a single thread.
        unsafe { std::env::remove_var(name) };
    }
}

// ---------------------------------------------------------------------------
// What is running, and from which file.

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQueryInformationProcess(
        process: HANDLE,
        class: u32,
        information: *mut c_void,
        length: u32,
        returned: *mut u32,
    ) -> i32;
}

/// The open `file` is the very file that `process` is running (not another one with
/// the same name or the same bytes). Anything unclear is a no.
fn runs(process: HANDLE, file: &File) -> bool {
    /// Is the image of the process this file? (needs FILE_EXECUTE on the file and
    /// PROCESS_QUERY_INFORMATION on the process).
    const PROCESS_IMAGE_FILE_MAPPING: u32 = 44;
    let mut handle = HANDLE(file.as_raw_handle());
    // SAFETY: the class takes a file handle, by its address.
    let status = unsafe {
        NtQueryInformationProcess(
            process,
            PROCESS_IMAGE_FILE_MAPPING,
            (&raw mut handle).cast(),
            size_of::<HANDLE>() as u32,
            std::ptr::null_mut(),
        )
    };
    status == 0
}

/// Opens a program so that nobody can write, rename or delete it while it is open.
pub(crate) fn lock_program(path: &Path) -> Result<File> {
    std::fs::OpenOptions::new()
        .access_mode(FILE_GENERIC_READ.0 | FILE_EXECUTE.0)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

/// The file at this program's path, locked, and only if it is the one running: the
/// person's folder can be written by any of their programs, which can rename a
/// running program and put another file in its place.
pub(crate) fn own_program() -> Result<File> {
    let file = lock_program(&std::env::current_exe().context("own program")?)?;
    if !runs(unsafe { GetCurrentProcess() }, &file) {
        bail!("the file of this program was replaced after it started: start it again");
    }
    Ok(file)
}

fn created(process: HANDLE) -> Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }?;
    let FILETIME { dwLowDateTime: low, dwHighDateTime: high } = created;
    Ok(u64::from(high) << 32 | u64::from(low))
}

/// The app's process, if it is still the one that asked and in that Windows session.
/// Held open, its ID cannot go to another one.
fn open_app(
    app: App,
    session: u32,
    access: windows::Win32::System::Threading::PROCESS_ACCESS_RIGHTS,
) -> Result<Owned> {
    let process = Owned(unsafe { OpenProcess(access, false, app.pid) }.context("the app is gone")?);
    if created(process.0)? != app.created {
        bail!("the app is gone");
    }
    let mut its = u32::MAX;
    unsafe { ProcessIdToSessionId(app.pid, &mut its) }.context("session of the app")?;
    if its != session || session == 0 {
        bail!("the app is in another session");
    }
    Ok(process)
}

/// The running program was signed, as its header in memory says (read when Windows
/// loaded it, before the prompt's answer mattered to anyone).
fn runs_signed() -> bool {
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    let Ok(module) = (unsafe { GetModuleHandleW(PCWSTR::null()) }) else { return true };
    let base = module.0 as *const u8;
    // SAFETY: the headers of a loaded program are mapped from its base; their layout
    // is the PE format's (64 bits: the only ones built).
    unsafe {
        let pe = base.add(base.add(0x3c).cast::<u32>().read_unaligned() as usize);
        let optional = pe.add(24);
        if optional.cast::<u16>().read_unaligned() != 0x20b {
            return true;
        }
        // Data directories from 112; the certificates' is the fifth.
        optional.add(112 + 4 * 8 + 4).cast::<u32>().read_unaligned() != 0
    }
}

/// `path` has a valid signature: whatever changed it since it was signed.
fn signature_valid(path: &Path) -> Result<()> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_DATA_0, WINTRUST_FILE_INFO,
        WTD_CACHE_ONLY_URL_RETRIEVAL, WTD_CHOICE_FILE, WTD_REVOKE_NONE, WTD_STATEACTION_IGNORE, WTD_UI_NONE,
        WinVerifyTrust,
    };
    let name = HSTRING::from(path.as_os_str());
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(name.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
        dwStateAction: WTD_STATEACTION_IGNORE,
        dwProvFlags: WTD_CACHE_ONLY_URL_RETRIEVAL,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: the structures live for the whole call.
    match unsafe { WinVerifyTrust(HWND::default(), &mut action, (&raw mut data).cast()) } {
        0 => Ok(()),
        code => bail!("signature of the copy: 0x{:08x}", code as u32),
    }
}

// ---------------------------------------------------------------------------
// The protected folder.

/// Program Files, from Windows (not from the environment).
fn program_files() -> Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None) }
        .context("Program Files")?;
    let text = unsafe { path.to_string() };
    unsafe { CoTaskMemFree(Some(path.0 as *const _)) };
    Ok(text?.into())
}

/// A new folder with this access: an error if anything has that name already.
fn create_dir(path: &Path, sddl: &str) -> Result<()> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    let text = HSTRING::from(sddl);
    unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&text, 1, &mut descriptor, None) }
        .context("security descriptor")?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    };
    let created = unsafe { CreateDirectoryW(&HSTRING::from(path.as_os_str()), Some(&attributes)) };
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    created.with_context(|| format!("creating {}", path.display()))
}

/// The protected copy of the open program.
fn copy_program(mut program: &File, dir: &Path) -> Result<PathBuf> {
    create_dir(dir, DIR_ACCESS)?;
    create_dir(&dir.join(DATA), DATA_ACCESS)?;
    let exe = dir.join(EXE);
    let mut copy = File::create_new(&exe).with_context(|| format!("creating {}", exe.display()))?;
    let size = std::io::copy(&mut program, &mut copy).context("copying the program")?;
    copy.sync_all()?;
    if size != program.metadata()?.len() {
        bail!("the program was not copied whole");
    }
    drop(copy);
    // The file was locked, but a program that mapped it to write before could still
    // change it: what will run as SYSTEM is what was signed, as the prompt said.
    if runs_signed() {
        signature_valid(&exe)?;
    }
    Ok(exe)
}

fn new_name() -> String {
    // The secret of nobody: only a name not taken yet.
    let random = nuvira_secret::random_password() + &nuvira_secret::random_password();
    format!(
        "{PREFIX}{}",
        nuvira_secret::hex(random.as_bytes()).chars().rev().take(RANDOM).collect::<String>()
    )
}

fn is_ours(name: &str) -> bool {
    name.strip_prefix(PREFIX).is_some_and(|r| r.len() == RANDOM && r.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Removes a folder of ours (links inside are removed, not followed), trying for
/// `wait`: a program that just ended can still hold its file.
fn remove(dir: &Path, wait: Duration) -> bool {
    let named_so = dir.file_name().is_some_and(|n| is_ours(&n.to_string_lossy()));
    if !named_so {
        return false;
    }
    let deadline = Instant::now() + wait;
    loop {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => return true,
            Err(_) if !dir.exists() => return true,
            Err(_) if Instant::now() >= deadline => return false,
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

/// Folders in `parent` that a power cut left, by name and age, not `in_use`.
fn left_over(parent: &Path, now: SystemTime, in_use: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else { return Vec::new() };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let old = || {
                let at = e.metadata().and_then(|m| m.created());
                at.is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age >= LEFT_AFTER))
            };
            is_ours(&name) && old() && !in_use(&name)
        })
        .map(|e| e.path())
        .collect()
}

/// Removes what an earlier session could not (docs/58: a power cut). Needs an
/// administrator; also at an installation.
pub fn sweep() {
    let Ok(parent) = program_files() else { return };
    for dir in left_over(&parent, SystemTime::now(), service_runs) {
        let _ = remove(&dir, Duration::ZERO);
    }
}

// ---------------------------------------------------------------------------
// The temporary service, from outside.

fn manager(access: u32) -> Result<Sc> {
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }.map(Sc).context("service manager")
}

fn open_service(name: &str) -> Option<Sc> {
    let scm = manager(SC_MANAGER_CONNECT).ok()?;
    unsafe { OpenServiceW(scm.0, &HSTRING::from(name), SERVICE_QUERY_STATUS) }.ok().map(Sc)
}

fn service_runs(name: &str) -> bool {
    let Some(service) = open_service(name) else { return false };
    let mut status = SERVICE_STATUS::default();
    let known = unsafe { QueryServiceStatus(service.0, &mut status) };
    known.is_err() || status.dwCurrentState != SERVICE_STOPPED
}

/// The program's command line in the service: nothing but checked numbers.
fn service_command(exe: &Path, app: App, session: u32, hash: &str) -> String {
    format!("\"{}\" service continue-run --app {app} --session {session} --hash {hash}", exe.display())
}

/// Creates the service, starts it and has Windows forget it: the record stays only
/// while it runs, whatever ends it. Gives its process.
fn start_service(name: &str, command: &str) -> Result<Owned> {
    let scm = manager(SC_MANAGER_ALL_ACCESS)?;
    let service = unsafe {
        CreateServiceW(
            scm.0,
            &HSTRING::from(name),
            &HSTRING::from("NuviraHub (this session only)"),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_DEMAND_START,
            SERVICE_ERROR_NORMAL,
            &HSTRING::from(command),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            // No account: LocalSystem.
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .map(Sc)
    .context("CreateService")?;
    let started = unsafe { StartServiceW(service.0, None) }.context("StartService");
    // Also when it did not start.
    let deleted = unsafe { DeleteService(service.0) }.context("DeleteService");
    started?;
    deleted?;
    let mut status = SERVICE_STATUS_PROCESS::default();
    let mut needed = 0;
    // SAFETY: a plain structure, as bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut((&raw mut status).cast::<u8>(), size_of::<SERVICE_STATUS_PROCESS>())
    };
    unsafe { QueryServiceStatusEx(service.0, SC_STATUS_PROCESS_INFO, Some(bytes), &mut needed) }
        .context("QueryServiceStatusEx")?;
    let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
    unsafe { OpenProcess(access, false, status.dwProcessId) }.map(Owned).context("the service's process")
}

/// The debug privilege, which administrators have but off: the person's app is
/// another account's process when an administrator answered the prompt for them.
fn enable_debug_privilege() {
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_DEBUG_NAME,
        SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::OpenProcessToken;
    let mut token = HANDLE::default();
    let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
    if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }.is_err() {
        return;
    }
    let token = Owned(token);
    let mut privileges = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES { Attributes: SE_PRIVILEGE_ENABLED, ..Default::default() }],
    };
    unsafe {
        if LookupPrivilegeValueW(PCWSTR::null(), SE_DEBUG_NAME, &mut privileges.Privileges[0].Luid).is_ok() {
            let _ = AdjustTokenPrivileges(token.0, false, Some(&privileges), 0, None, None);
        }
    }
}

/// `service continue-as-admin`: started by the app with the UAC prompt; its exit
/// code tells the app what went wrong.
pub fn continue_as_admin(app: App, session: u32, hash: &str) -> i32 {
    if manager(SC_MANAGER_ALL_ACCESS).is_err() {
        return EXIT_NOT_ADMIN;
    }
    if open_service(config::SERVICE_NAME).is_some() {
        return EXIT_INSTALLED;
    }
    sweep();
    // Locked from here to the end of the copy.
    let Ok(program) = own_program() else {
        return EXIT_PROGRAM;
    };
    enable_debug_privilege();
    let its = open_app(app, session, PROCESS_QUERY_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION);
    if !its.is_ok_and(|process| runs(process.0, &program)) {
        return EXIT_APP;
    }
    let name = new_name();
    let Ok(dir) = program_files().map(|p| p.join(&name)) else { return EXIT_COPY };
    let Ok(exe) = copy_program(&program, &dir) else {
        remove(&dir, Duration::from_secs(5));
        return EXIT_COPY;
    };
    drop(program);
    let Ok(service) = start_service(&name, &service_command(&exe, app, session, hash)) else {
        remove(&dir, Duration::from_secs(10));
        return EXIT_SERVICE;
    };
    // The service removes its folder too: this is for one that was ended.
    unsafe { WaitForSingleObject(service.0, u32::MAX) };
    remove_firewall_rules(&exe);
    remove(&dir, Duration::from_secs(20));
    EXIT_ENDED
}

// ---------------------------------------------------------------------------
// The temporary service, from inside.

static STOP: AtomicBool = AtomicBool::new(false);
static SHUTDOWN: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static TASK: std::sync::OnceLock<Task> = std::sync::OnceLock::new();

struct Task {
    app: App,
    session: u32,
    hash: String,
    dir: PathBuf,
}

/// `service continue-run`: called by the service manager.
pub fn run(app: App, session: u32, hash: String) -> Result<()> {
    let exe = std::env::current_exe()?;
    let dir = exe.parent().context("own folder")?.to_path_buf();
    let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if !is_ours(&name) || dir.parent() != Some(&program_files()?) {
        bail!("this command is reserved for NuviraHub's temporary service");
    }
    let data = dir.join(DATA);
    let log = std::fs::OpenOptions::new().create(true).append(true).open(data.join("service.log"))?;
    tracing_subscriber::fmt().with_ansi(false).with_writer(std::sync::Mutex::new(log)).init();
    // Inherited by the agent: everything it keeps goes with the folder.
    // SAFETY: the process still has a single thread.
    unsafe { std::env::set_var("NUVIRA_DATA_DIR", &data) };
    let _ = TASK.set(Task { app, session, hash, dir });
    let mut name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    let table = [
        SERVICE_TABLE_ENTRYW { lpServiceName: PWSTR(name.as_mut_ptr()), lpServiceProc: Some(service_main) },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }.context("reserved for the service manager")
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let Some(task) = TASK.get() else { return };
    let name = task.dir.file_name().map(HSTRING::from).unwrap_or_default();
    match unsafe { RegisterServiceCtrlHandlerExW(&name, Some(handler), None) } {
        Ok(h) => STATUS.store(h.0, Ordering::Relaxed),
        Err(e) => return error!("RegisterServiceCtrlHandlerEx: {e}"),
    }
    set_status(SERVICE_START_PENDING);
    set_status(SERVICE_RUNNING);
    info!(session = task.session, "temporary service started");
    if let Err(e) = serve(task) {
        error!("{e:#}");
    }
    clean_up(&task.dir);
    info!("temporary service ended");
    set_status(SERVICE_STOPPED);
}

unsafe extern "system" fn handler(
    control: u32,
    _event: u32,
    _data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            SHUTDOWN.store(control == SERVICE_CONTROL_SHUTDOWN, Ordering::Relaxed);
            STOP.store(true, Ordering::Relaxed);
            set_status(SERVICE_STOP_PENDING);
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

fn set_status(state: SERVICE_STATUS_CURRENT_STATE) {
    let pending = state == SERVICE_START_PENDING || state == SERVICE_STOP_PENDING;
    let accepted = SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING { accepted } else { 0 },
        dwWaitHint: if pending { 10_000 } else { 0 },
        ..Default::default()
    };
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(STATUS.load(Ordering::Relaxed)), &status) };
}

/// The agent in the app's session, until it ends, the service is stopped or the app
/// is gone (the agent sees that by itself, at once: this is for one that does not).
fn serve(task: &Task) -> Result<()> {
    let app = open_app(task.app, task.session, PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION)?;
    let data = task.dir.join(DATA);
    let args = format!("agent --continue-for {} --continue-hash {}", task.app, task.hash);
    let agent =
        AgentProcess::spawn(task.session, &task.dir.join(EXE), &args, &data.join("agent.log"), &data)?;
    let mut app_gone: Option<Instant> = None;
    loop {
        if let Some(code) = agent.wait(Duration::from_millis(250)) {
            info!(code, "the agent ended");
            return Ok(());
        }
        if app_gone.is_none() && unsafe { WaitForSingleObject(app.0, 0) } == WAIT_OBJECT_0 {
            info!("the app is gone");
            app_gone = Some(Instant::now());
        }
        if STOP.load(Ordering::Relaxed) || app_gone.is_some_and(|t| t.elapsed() >= APP_GONE_WAIT) {
            info!("the agent is ended");
            agent.kill();
            return Ok(());
        }
    }
}

/// Nothing stays. The program of this process cannot be deleted while it runs: a
/// command does it a moment later, or Windows at the next start when the computer
/// is shutting down (asked for only then: a restart is never made "pending").
fn clean_up(dir: &Path) {
    let exe = dir.join(EXE);
    if SHUTDOWN.load(Ordering::Relaxed) {
        let files = |d: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(d).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default()
        };
        let data = dir.join(DATA);
        let mut all: Vec<PathBuf> = files(&data);
        all.extend([data, exe, dir.to_path_buf()]);
        for path in all {
            let name = HSTRING::from(path.as_os_str());
            if let Err(e) = unsafe { MoveFileExW(&name, PCWSTR::null(), MOVEFILE_DELAY_UNTIL_REBOOT) } {
                warn!("{} not removed at the next start: {e}", path.display());
            }
        }
        return;
    }
    remove_firewall_rules(&exe);
    let cmd = system32("cmd");
    let command = format!("/d /c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", dir.display());
    let spawned = Command::new(&cmd)
        .raw_arg(command)
        // Not in the folder to remove, and nothing looked for in it.
        .current_dir(cmd.parent().unwrap_or(Path::new(r"C:\")))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn();
    if let Err(e) = spawned {
        warn!("folder left to the program that started this one: {e}");
    }
}

/// None is made here; Windows may make one for a program it sees listening.
fn remove_firewall_rules(exe: &Path) {
    let rule = format!("advfirewall firewall delete rule name=all program=\"{}\"", exe.display());
    let _ = Command::new(system32("netsh")).raw_arg(rule).creation_flags(CREATE_NO_WINDOW).output();
}

fn system32(name: &str) -> PathBuf {
    crate::install::system32(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of this test's own, removed with it.
    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("nuvira-tmp-svc-{tag}-{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn own() -> HANDLE {
        unsafe { GetCurrentProcess() }
    }

    /// The check that decides what runs as SYSTEM: the open file is the one running.
    #[test]
    fn only_the_file_that_is_running() {
        let dir = Folder::new("runs");
        let exe = std::env::current_exe().unwrap();
        let itself = lock_program(&exe).unwrap();
        assert!(runs(own(), &itself));
        // The same bytes in another file; another program.
        let copy = dir.0.join("copy.exe");
        std::fs::copy(&exe, &copy).unwrap();
        assert!(!runs(own(), &lock_program(&copy).unwrap()));
        assert!(!runs(own(), &lock_program(&system32("ping")).unwrap()));
        // A handle that does not allow the question: no.
        assert!(!runs(own(), &File::open(&copy).unwrap()));
    }

    /// The program renamed while it runs and another put in its place (what a
    /// program of the person can do): the file at that path is not taken.
    #[test]
    fn a_program_swapped_after_the_start_is_refused() {
        let dir = Folder::new("swap");
        let exe = dir.0.join("app.exe");
        std::fs::copy(system32("ping"), &exe).unwrap();
        let mut child = Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let process = HANDLE(child.as_raw_handle());
        let locked = lock_program(&exe).unwrap();
        assert!(runs(process, &locked));
        // Locked: nobody writes, renames or deletes it.
        assert!(std::fs::rename(&exe, dir.0.join("aside.exe")).is_err());
        assert!(std::fs::OpenOptions::new().write(true).open(&exe).is_err());
        assert!(std::fs::remove_file(&exe).is_err());
        drop(locked);
        std::fs::rename(&exe, dir.0.join("aside.exe")).unwrap();
        std::fs::copy(system32("ping"), &exe).unwrap();
        assert!(!runs(process, &lock_program(&exe).unwrap()), "the same name and bytes, another file");
        assert!(runs(process, &lock_program(&dir.0.join("aside.exe")).unwrap()));
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn only_the_app_that_asked() {
        let mut session = 0;
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.unwrap();
        let app = App { pid: std::process::id(), created: created(own()).unwrap() };
        let access = PROCESS_QUERY_LIMITED_INFORMATION;
        // Session 0 (a remote shell) never has an app.
        assert_eq!(open_app(app, session, access).is_ok(), session != 0);
        assert!(open_app(App { created: app.created + 1, ..app }, session, access).is_err(), "its ID reused");
        assert!(open_app(app, session + 1, access).is_err(), "another session");
    }

    #[test]
    fn command_lines_carry_checked_values_only() {
        assert_eq!("12:34".parse::<App>(), Ok(App { pid: 12, created: 34 }));
        for bad in ["", "12", "12:", ":1", "1:2:3", "-1:1", "1:1 --x", "1:1\""] {
            assert!(bad.parse::<App>().is_err(), "{bad}");
        }
        assert!(parse_hash(&"0a".repeat(32)).is_ok());
        for bad in ["", "0a", &"0A".repeat(32), &format!("{}\" x", "0a".repeat(30))] {
            assert!(parse_hash(bad).is_err(), "{bad}");
        }
        let line = service_command(
            Path::new(r"C:\Program Files\nuvira-temporary-0123456789abcdef\nuvira.exe"),
            App { pid: 1, created: 2 },
            3,
            "ff",
        );
        assert_eq!(
            line,
            r#""C:\Program Files\nuvira-temporary-0123456789abcdef\nuvira.exe" service continue-run --app 1:2 --session 3 --hash ff"#
        );
    }

    #[test]
    fn names() {
        let name = new_name();
        assert!(is_ours(&name), "{name}");
        assert_ne!(name, new_name());
        for other in
            ["nuvira", "nuvira-temporary-", "nuvira-temporary-1", "nuvira-temporary-0123456789abcdeg"]
        {
            assert!(!is_ours(other), "{other}");
        }
        assert!(program_files().unwrap().is_dir());
    }

    /// Only folders of ours, old enough and not in use; nothing else is ever removed.
    #[test]
    fn what_a_power_cut_left() {
        let dir = Folder::new("sweep");
        let (a, b) = (new_name(), new_name());
        for name in [&a, &b, &"nuvira".to_string(), &"nuvira-temporary-x".to_string()] {
            std::fs::create_dir_all(dir.0.join(name).join(DATA)).unwrap();
        }
        let now = SystemTime::now();
        assert!(left_over(&dir.0, now, |_| false).is_empty(), "too new");
        let later = now + LEFT_AFTER + Duration::from_secs(5);
        assert_eq!(left_over(&dir.0, later, |n| n == b), [dir.0.join(&a)]);
        assert!(remove(&dir.0.join(&a), Duration::ZERO));
        assert!(!dir.0.join(&a).exists());
        assert!(!remove(&dir.0.join("nuvira"), Duration::ZERO), "not ours");
        assert!(dir.0.join("nuvira").exists());
    }

    #[test]
    fn signatures() {
        // A program of ours not signed: refused as a copy of a signed one.
        assert!(signature_valid(&std::env::current_exe().unwrap()).is_err());
        assert!(!runs_signed(), "the tests are not signed");
    }

    /// The copy can be made with this access only by an administrator (the owner):
    /// here, that the text is one Windows takes.
    #[test]
    fn access_is_understood() {
        for sddl in [DIR_ACCESS, DATA_ACCESS] {
            let mut descriptor = PSECURITY_DESCRIPTOR::default();
            let text = HSTRING::from(sddl);
            unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(&text, 1, &mut descriptor, None) }
                .unwrap();
            unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        }
    }
}
