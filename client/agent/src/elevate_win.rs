//! Windows: starting the agent that runs as administrator ([`crate::elevate`]) and
//! making sure, on both ends of the channel, of who is at the other one
//! (docs/58-continue-as-administrator.md, threat model).
//!
//! The app starts its own program with the UAC prompt (`service
//! continue-as-admin`, in nuvira-service `temporary`), which starts this program's
//! copy as SYSTEM (`agent --continue-for`). Command lines can be read by the other
//! programs of the person, so they carry nothing secret: which process the app is,
//! and the SHA-256 of a secret that only the app has. The SYSTEM agent makes the
//! pipe and serves only that process, knowing that secret; the app talks only to a
//! pipe made by SYSTEM, in its own session, held by a process it cannot open.

use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_CANCELLED, ERROR_TIMEOUT, FILETIME, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation};
use windows::Win32::System::Pipes::{
    GetNamedPipeClientProcessId, GetNamedPipeServerProcessId, GetNamedPipeServerSessionId,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
    PROCESS_QUERY_LIMITED_INFORMATION, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR};

use crate::elevate::{
    self, Connect, FAILED, INSTALLED, Link, PROMPT_OPEN, PROMPT_REFUSED, Starter, ToElevated,
};
use crate::ipc;

/// How long the program started as administrator has to bring the pipe up.
const PIPE_WAIT: Duration = Duration::from_secs(60);
/// How long the SYSTEM agent waits for the app.
const APP_WAIT: Duration = Duration::from_secs(30);

/// Exit codes of `service continue-as-admin` (the same numbers in nuvira-service
/// `temporary`): NuviraHub's service is installed; what else went wrong, for the log.
const EXIT_INSTALLED: u32 = 80;
const EXITS: &[(u32, &str)] = &[
    (81, "not started as administrator"),
    (82, "the program is not the file it was started from"),
    (83, "the app is not the one that asked"),
    (84, "the protected copy of the program could not be made"),
    (85, "the temporary service could not be started"),
    (86, "the temporary service ended"),
];

struct Owned(HANDLE);

// SAFETY: a process handle can be used from any thread.
unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Drop for Owned {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// `None` for a program that has the administrator's rights already, or without a
/// pipe of its own (see `crate::ipc::service_installed` for the installed service:
/// checked at every request, it can be installed meanwhile).
pub(crate) fn starter() -> Option<Starter> {
    if nuvira_clipboard::running_as_system() || elevated().unwrap_or(true) || ipc::service_installed() {
        return None;
    }
    Some(std::sync::Arc::new(|| Box::pin(prompt())))
}

/// This process has the administrator's rights.
fn elevated() -> Result<bool> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
    let token = Owned(token);
    let mut info = TOKEN_ELEVATION::default();
    let mut size = size_of::<TOKEN_ELEVATION>() as u32;
    unsafe { GetTokenInformation(token.0, TokenElevation, Some((&raw mut info).cast()), size, &mut size) }?;
    Ok(info.TokenIsElevated != 0)
}

/// When a process was created, in Windows' ticks: with its ID, exactly that process.
fn created(process: HANDLE) -> Result<u64> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }?;
    let FILETIME { dwLowDateTime: low, dwHighDateTime: high } = created;
    Ok(u64::from(high) << 32 | u64::from(low))
}

/// What the command lines carry of the secret.
fn hash_of(secret: &str) -> String {
    nuvira_secret::hex(ring::digest::digest(&ring::digest::SHA256, secret.as_bytes()).as_ref())
}

fn new_secret() -> String {
    let mut bytes = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("random generator");
    nuvira_secret::hex(&bytes)
}

fn pipe_name(hash: &str) -> String {
    format!(r"\\.\pipe\nuvira-continue-{}", &hash[..32])
}

/// A prompt is open: Windows shows one for each program started, and the one of a
/// session that ended meanwhile stays until it is answered.
static PROMPTING: AtomicBool = AtomicBool::new(false);

/// The UAC prompt; then the way to the agent it started.
async fn prompt() -> Result<Connect, String> {
    let failed = |e: anyhow::Error| format!("{FAILED}: {e:#}");
    if ipc::service_installed() {
        return Err(INSTALLED.into());
    }
    if PROMPTING.swap(true, Ordering::AcqRel) {
        return Err(PROMPT_OPEN.into());
    }
    let secret = new_secret();
    let hash = hash_of(&secret);
    let command = (|| {
        let pid = std::process::id();
        let session = ipc::current_session();
        let created = created(unsafe { GetCurrentProcess() })?;
        anyhow::Ok(format!(
            "service continue-as-admin --app {pid}:{created} --session {session} --hash {hash}"
        ))
    })();
    // On a thread of its own: it waits for the person, also past the session's end.
    let answered = tokio::task::spawn_blocking(move || {
        let answered = command.and_then(|c| run_as_administrator(&std::env::current_exe()?, &c));
        PROMPTING.store(false, Ordering::Release);
        answered
    })
    .await
    .map_err(|e| failed(e.into()))?;
    match answered {
        Ok(Some(helper)) => Ok(Box::pin(connect(helper, secret, hash))),
        Ok(None) => Err(PROMPT_REFUSED.into()),
        Err(e) => Err(failed(e)),
    }
}

/// Starts `exe` with the UAC prompt: its process, or `None` when the person
/// refused it (or did not answer: Windows closes it after two minutes).
fn run_as_administrator(exe: &std::path::Path, params: &str) -> Result<Option<Owned>> {
    use windows::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.as_os_str());
    let parameters = HSTRING::from(params);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        if [ERROR_CANCELLED, ERROR_TIMEOUT].iter().any(|c| e.code() == c.to_hresult()) {
            return Ok(None);
        }
        return Err(e).context("starting as administrator");
    }
    if info.hProcess.is_invalid() {
        bail!("Windows did not say what it started");
    }
    Ok(Some(Owned(info.hProcess)))
}

/// Waits for the pipe of the agent that `helper` starts, checks who made it and
/// proves who we are.
async fn connect(helper: Owned, secret: String, hash: String) -> Result<Link, String> {
    let name = pipe_name(&hash);
    let deadline = Instant::now() + PIPE_WAIT;
    let failed = |what: &str| format!("{FAILED}: {what}");
    loop {
        if let Ok(pipe) = ClientOptions::new().open(&name) {
            check_agent(&pipe).map_err(|e| {
                warn!("{name}: {e:#}");
                failed(&format!("{e:#}"))
            })?;
            let mut link = Link::new(pipe);
            link.send(&ToElevated::Secret { secret }).await.map_err(|e| failed(&format!("{e:#}")))?;
            return Ok(link);
        }
        if unsafe { WaitForSingleObject(helper.0, 0) } == WAIT_OBJECT_0 {
            let mut code = 0;
            let _ = unsafe { GetExitCodeProcess(helper.0, &mut code) };
            if code == EXIT_INSTALLED {
                return Err(INSTALLED.into());
            }
            let what = EXITS.iter().find(|(c, _)| *c == code).map_or("it ended", |(_, w)| w);
            return Err(failed(&format!("{what} ({code})")));
        }
        if Instant::now() >= deadline {
            return Err(failed("the agent did not start in time"));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The app's check: the pipe is SYSTEM's, of this session, and held by a process
/// that this one cannot open (any program of the same person can be opened).
fn check_agent(pipe: &NamedPipeClient) -> Result<()> {
    let handle = HANDLE(pipe.as_raw_handle());
    let mut session = u32::MAX;
    unsafe { GetNamedPipeServerSessionId(handle, &mut session) }.context("session of the pipe")?;
    ipc::check_origin(session, ipc::current_session(), ipc::pipe_owner(handle).as_deref())?;
    let mut pid = 0;
    unsafe { GetNamedPipeServerProcessId(handle, &mut pid) }.context("process of the pipe")?;
    match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(process) => {
            drop(Owned(process));
            bail!("the pipe is held by a program of this person")
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(()),
        Err(e) => Err(e).context("process of the pipe"),
    }
}

/// The app that asked: a process ID and when it was created (`pid:ticks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct App {
    pid: u32,
    created: u64,
}

impl std::str::FromStr for App {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let (pid, created) = text.split_once(':').ok_or("expected pid:created")?;
        let number = |t: &str| t.parse::<u64>().map_err(|e| e.to_string());
        Ok(App { pid: u32::try_from(number(pid)?).map_err(|e| e.to_string())?, created: number(created)? })
    }
}

/// `agent --continue-for`: the agent that runs as SYSTEM for one session.
pub(crate) async fn serve(app: App, hash: String) -> Result<()> {
    if !nuvira_clipboard::running_as_system() {
        bail!("started by NuviraHub's temporary service only");
    }
    let name = pipe_name(&hash);
    let mut options = ServerOptions::new();
    options.first_pipe_instance(true).max_instances(1).reject_remote_clients(true);
    let pipe = ipc::create_pipe_of(&name, &options, &ipc::pipe_sddl()).context("creating the pipe")?;
    let link = tokio::time::timeout(APP_WAIT, app_link(pipe, app, &hash)).await.context("no app came")??;
    info!("the app that asked is connected");
    elevate::serve_handed_over(link, nuvira_transport::identity::data_dir()).await
}

/// The channel once the app itself is on it, knowing the secret. Anyone else is
/// turned away, and the app waited for again.
async fn app_link(pipe: NamedPipeServer, app: App, hash: &str) -> Result<Link> {
    // Held open: its ID cannot go to another process meanwhile.
    let process = Owned(
        unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, app.pid) }
            .context("the app is gone")?,
    );
    if created(process.0)? != app.created {
        bail!("the app is gone");
    }
    loop {
        pipe.connect().await?;
        let mut client = 0;
        let known = unsafe { GetNamedPipeClientProcessId(HANDLE(pipe.as_raw_handle()), &mut client) };
        if known.is_ok() && client == app.pid {
            break;
        }
        warn!(client, "a program that is not the app: turned away");
        let _ = pipe.disconnect();
    }
    let mut link = Link::new(pipe);
    match link.recv::<ToElevated>().await? {
        Some(ToElevated::Secret { secret }) if crate::same_secret(&hash_of(&secret), hash) => Ok(link),
        _ => bail!("the app did not prove who it is"),
    }
}

/// `--continue-hash`: 64 hexadecimal digits, lower case.
pub(crate) fn parse_hash(text: &str) -> Result<String, String> {
    let hex = |c: char| c.is_ascii_digit() || ('a'..='f').contains(&c);
    match text.len() == 64 && text.chars().all(hex) {
        true => Ok(text.to_string()),
        false => Err("expected 64 hexadecimal digits".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This process as the app.
    fn me() -> App {
        App { pid: std::process::id(), created: created(unsafe { GetCurrentProcess() }).unwrap() }
    }

    fn pipe(hash: &str) -> NamedPipeServer {
        let mut options = ServerOptions::new();
        options.first_pipe_instance(true).max_instances(1);
        ipc::create_pipe_of(&pipe_name(hash), &options, &ipc::pipe_sddl()).unwrap()
    }

    #[test]
    fn arguments() {
        assert_eq!("12:34".parse::<App>(), Ok(App { pid: 12, created: 34 }));
        for bad in ["", "12", "12:", ":1", "a:1", "1:2:3", "99999999999:1", "-1:1"] {
            assert!(bad.parse::<App>().is_err(), "{bad}");
        }
        let hash = hash_of("x");
        assert_eq!(parse_hash(&hash), Ok(hash.clone()));
        for bad in [String::new(), hash[1..].to_string(), hash.to_uppercase(), format!("{} ", &hash[1..])] {
            assert!(parse_hash(&bad).is_err(), "{bad}");
        }
        assert_ne!(new_secret(), new_secret());
    }

    /// Only the app, with the secret whose hash was on the command line.
    #[tokio::test]
    async fn only_the_app_with_the_secret() {
        for (given, right) in [(None, true), (Some("another"), false)] {
            let secret = new_secret();
            let hash = hash_of(&secret);
            let server = pipe(&hash);
            let client = ClientOptions::new().open(pipe_name(&hash)).unwrap();
            // Nobody can add an instance that would answer in its place.
            assert!(ServerOptions::new().create(pipe_name(&hash)).is_err());
            let mut link = Link::new(client);
            let secret = given.map_or(secret, str::to_string);
            link.send(&ToElevated::Secret { secret }).await.unwrap();
            assert_eq!(app_link(server, me(), &hash).await.is_ok(), right);
        }
    }

    /// A process that is not the one that asked is turned away: also with its ID,
    /// if it was created at another time.
    #[tokio::test]
    async fn another_process_is_turned_away() {
        let secret = new_secret();
        let hash = hash_of(&secret);
        let app = App { created: me().created - 1, ..me() };
        assert!(app_link(pipe(&hash), app, &hash).await.is_err());

        // The one that asked is another program (still running): this one connects,
        // is cut off, and the wait goes on.
        let mut other = std::process::Command::new(r"C:\Windows\System32\ping.exe")
            .args(["-n", "20", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let app = App { pid: other.id(), created: created(HANDLE(other.as_raw_handle())).unwrap() };
        let server = pipe(&hash);
        let client = ClientOptions::new().open(pipe_name(&hash)).unwrap();
        let mut link = Link::new(client);
        link.send(&ToElevated::Secret { secret }).await.unwrap();
        let waited = tokio::time::timeout(Duration::from_millis(500), app_link(server, app, &hash)).await;
        assert!(waited.is_err(), "still waiting for the app");
        assert!(!matches!(link.recv::<serde_json::Value>().await, Ok(Some(_))), "cut off");
        let _ = other.kill();
        let _ = other.wait();
    }

    /// A pipe made by a program of the person (this test) is not SYSTEM's: the app
    /// gives it nothing.
    #[tokio::test]
    async fn a_pipe_of_the_person_is_refused() {
        let hash = hash_of(&new_secret());
        let _server = pipe(&hash);
        let client = ClientOptions::new().open(pipe_name(&hash)).unwrap();
        assert!(check_agent(&client).is_err());
    }

    #[test]
    fn a_normal_process_says_so() {
        // The tests run as the person or as an administrator: the answer is known.
        assert!(elevated().is_ok());
    }
}
