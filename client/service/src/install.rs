//! Installing, removing and checking the service (from an administrator prompt).

use std::fs::File;
use std::io::Seek;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::ERROR_SERVICE_DOES_NOT_EXIST;
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW,
    DeleteService, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_ACTION,
    SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP,
    SERVICE_DESCRIPTIONW, SERVICE_ERROR, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
    SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

use crate::config::{self, ServiceConfig};

const FIREWALL_RULE: &str = "NuviraHub agent";

/// Scheduled task that starts the service if an automatic update dies after stopping
/// it (see [`update`]): the PC must never stay unreachable because of an update.
const RESCUE_TASK: &str = "NuviraHub update rescue";

/// Line of the installation output, with the time (the automatic update writes it to
/// update.log: if it stops halfway, the last line says where).
fn step(text: &str) {
    println!("{} {text}", utc_iso(SystemTime::now()));
}

/// `2026-11-01T00:30:00Z`.
fn utc_iso(time: SystemTime) -> String {
    let secs = time.duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rest) = ((secs / 86_400) as i64, secs % 86_400);
    // Civil date from the days since 1970 (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rest / 3600, rest % 3600 / 60, rest % 60)
}

/// Registers [`RESCUE_TASK`]: from `delay` on, every 5 minutes for an hour, the system
/// puts the previous program back if the new one is missing (see [`replace_program`])
/// and starts the service (harmless if it is already running). Independent of this process.
fn schedule_rescue(delay: Duration) -> Result<()> {
    let program = config::program_dir().join(config::PROGRAM_EXE);
    // The program moved aside if it is still there, otherwise the service's backup: an
    // antivirus that stopped the update deleted both files the update had touched
    // (Kaspersky, 2026-11-01). In parentheses: otherwise the start too is part of the if.
    let command = format!(
        r#"/c (if not exist "{0}" (if exist "{1}" (move /y "{1}" "{0}") else (copy /y "{2}" "{0}"))) &amp; sc.exe start {3}"#,
        program.display(),
        aside_path(&program).display(),
        config::backup_program().display(),
        config::SERVICE_NAME
    );
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Starts the NuviraHub service if an update stopped halfway.</Description></RegistrationInfo>
  <Triggers><TimeTrigger><StartBoundary>{}</StartBoundary><Repetition><Interval>PT5M</Interval><Duration>PT1H</Duration></Repetition><Enabled>true</Enabled></TimeTrigger></Triggers>
  <Principals><Principal id="System"><UserId>S-1-5-18</UserId><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><StartWhenAvailable>true</StartWhenAvailable><ExecutionTimeLimit>PT5M</ExecutionTimeLimit><Enabled>true</Enabled></Settings>
  <Actions Context="System"><Exec><Command>cmd.exe</Command><Arguments>{}</Arguments></Exec></Actions>
</Task>"#,
        utc_iso(SystemTime::now() + delay),
        command
    );
    // schtasks wants the file in UTF-16.
    let path = config::data_dir().join("rescue-task.xml");
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend(xml.encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(&path, bytes)?;
    let result =
        run(hidden("schtasks").args(["/create", "/tn", RESCUE_TASK, "/xml"]).arg(&path).arg("/f"));
    let _ = std::fs::remove_file(&path);
    result
}

/// Removes [`RESCUE_TASK`], if there is one (also at every start of the service).
pub fn remove_rescue() {
    let _ = hidden("schtasks").args(["/delete", "/tn", RESCUE_TASK, "/f"]).output();
}

/// Service manager handle, closed automatically.
struct Sc(SC_HANDLE);

impl Drop for Sc {
    fn drop(&mut self) {
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Sc> {
    unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access) }
        .map(Sc)
        .context("access to the service manager denied: an administrator command prompt is needed")
}

/// `None` if the service is not installed.
fn open_service(scm: &Sc, access: u32) -> Result<Option<Sc>> {
    match unsafe { OpenServiceW(scm.0, &HSTRING::from(config::SERVICE_NAME), access) } {
        Ok(h) => Ok(Some(Sc(h))),
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
        Err(e) => Err(e).context("OpenService"),
    }
}

fn state(service: &Sc) -> Result<SERVICE_STATUS_CURRENT_STATE> {
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status) }.context("QueryServiceStatus")?;
    Ok(status.dwCurrentState)
}

fn wait_state(service: &Sc, wanted: SERVICE_STATUS_CURRENT_STATE, timeout: Duration) -> Result<bool> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if state(service)? == wanted {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(false)
}

fn stop(service: &Sc) -> Result<()> {
    if state(service)? == SERVICE_STOPPED {
        return Ok(());
    }
    let mut status = SERVICE_STATUS::default();
    // It may fail if it is already stopping: only the final state counts.
    let _ = unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) };
    if !wait_state(service, SERVICE_STOPPED, Duration::from_secs(20))? {
        bail!("the service did not stop within 20 s");
    }
    Ok(())
}

pub struct InstallOptions {
    pub server: String,
    pub server_key: Option<String>,
    pub password: Option<String>,
    pub transport: String,
    pub server_ws: Option<String>,
    /// Installed by an MSI package (its ProductCode): settings left empty keep the
    /// ones in place, a newer program already installed is kept (the service updates
    /// itself past the package's version) and the installed apps entry goes through
    /// Windows Installer.
    pub msi_product: Option<String>,
    /// Profile of a customised installer of the Pro server; `None` keeps the one in place.
    pub profile: Option<String>,
    /// The installer's choice about error reports: to the server, to the project
    /// (`1`/`on` or `0`/`off`); `None` keeps the one in place.
    pub error_reports: (Option<String>, Option<String>),
}

/// Outcome of an installation.
pub struct Installed {
    /// Device ID, if the agent registered within the wait.
    pub id: Option<String>,
    /// The permanent password, if it was generated here (otherwise whoever installs
    /// knows it, and only its hash is stored).
    pub generated_password: Option<String>,
}

pub fn install(opts: InstallOptions) -> Result<Installed> {
    let scm = manager(SC_MANAGER_ALL_ACCESS)?;
    // Before anything is stopped: what will run as SYSTEM is the program that is
    // running (the one the prompt named), locked until it is copied.
    let src = source_program()?;
    let program_dir = config::program_dir();
    let program = program_dir.join(config::PROGRAM_EXE);
    let mut source = if same_file(&src, &program) { None } else { Some(open_source(&src)?) };
    let existing = open_service(&scm, SERVICE_ALL_ACCESS)?;
    if let Some(service) = &existing {
        step("service already installed: stopping it to update it");
        stop(service)?;
        step("service stopped");
    }
    crate::temporary::sweep();

    // The program in Program Files: the service (SYSTEM) must not run files a user can replace.
    std::fs::create_dir_all(&program_dir).with_context(|| format!("creating {}", program_dir.display()))?;
    let keep_newer = opts.msi_product.is_some()
        && installed_version().is_some_and(|v| nuvira_update::newer(&v, env!("CARGO_PKG_VERSION")));
    if keep_newer {
        step("a newer NuviraHub is already installed: kept");
    } else if let Some(source) = &mut source {
        replace_program(source, &program)?;
        step(&format!("program copied to {}", program.display()));
    }
    for old in config::OLD_EXES {
        let _ = std::fs::remove_file(program_dir.join(old));
    }
    // Customised installer: its configuration stays next to the program, for
    // the app of every user and across the updates (which bring the standard program).
    let branding = match &mut source {
        Some(source) => crate::branding::trailer_of(source),
        None => crate::branding::read_trailer(&program),
    };
    drop(source);
    if let Some(doc) = branding.filter(|_| !keep_newer) {
        crate::branding::save_installed(&program_dir.join("branding.json"), &doc)
            .context("saving the customisation")?;
    }

    // Data readable only by SYSTEM and administrators: it holds the key and the password.
    // A folder that was not made by an installation is not used, nor read (`datadir`).
    let data_dir = config::data_dir();
    match crate::datadir::prepare(&data_dir) {
        Ok(None) => {}
        Ok(Some(aside)) => step(&format!(
            "warning: {} did not belong to the administrators or was a link: {aside}, starting from a new one (new ID)",
            data_dir.display()
        )),
        Err(e) => {
            // The service stopped above keeps running as it was.
            if let Some(service) = &existing {
                let _ = start_service(service);
            }
            return Err(e).context("protecting the data folder");
        }
    }
    // Before the service starts: its agent reads the choice when it starts.
    let (send, project) = opts.error_reports;
    crate::set_error_reports(&data_dir, send, project);

    // Reinstalling without --password keeps the one already set.
    let previous = ServiceConfig::load().ok();
    // From an MSI package: what the command line leaves empty stays as it is (an
    // upgrade or a repair passes no settings), and a first installation gets the defaults.
    let (server, server_key, server_ws) = match (&opts.msi_product, &previous) {
        (Some(_), Some(previous)) => (
            if opts.server.is_empty() { previous.server.clone() } else { opts.server.clone() },
            opts.server_key.clone().or_else(|| previous.server_key.clone()),
            opts.server_ws.clone().or_else(|| previous.server_ws.clone()),
        ),
        // Otherwise the server given is used, and on the same server as before its key
        // and WebSocket address stay when not given again (setup.exe has no option for
        // the WebSocket address, and an older setup passed no key on a reinstall).
        _ => {
            let same = previous.as_ref().filter(|p| p.server.eq_ignore_ascii_case(&opts.server));
            (
                opts.server.clone(),
                opts.server_key.clone().or_else(|| same.and_then(|p| p.server_key.clone())),
                opts.server_ws.clone().or_else(|| same.and_then(|p| p.server_ws.clone())),
            )
        }
    };
    // Installed again without the package (setup, app): its ProductCode stays while the
    // package is still registered, so that the installed apps entry keeps removing it.
    let msi_product = opts.msi_product.clone().or_else(|| {
        previous.as_ref().and_then(|p| p.msi_product.clone()).filter(|code| msi_registered(code))
    });
    // Shown only when generated here: whoever chose it knows it, and the output of an
    // automatic update goes to a log, where passwords never go. Only the hash is stored.
    // A profile belongs to its server: on another server it is gone.
    let profile = opts.profile.clone().or_else(|| {
        previous.as_ref().filter(|p| p.server.eq_ignore_ascii_case(&server)).and_then(|p| p.profile.clone())
    });
    // Kept so that a policy taken away later is still said in the log.
    let policy_keys = previous.as_ref().map(|p| p.policy_keys.clone()).unwrap_or_default();
    let (password_hash, generated_password) = match (opts.password, previous) {
        (Some(password), _) => (nuvira_secret::hash(&password), None),
        (None, Some(previous)) => (previous.password_hash, None),
        (None, None) => {
            let password = config::random_password();
            (nuvira_secret::hash(&password), Some(password))
        }
    };
    let service_config = ServiceConfig {
        server,
        server_key,
        password_hash,
        transport: opts.transport,
        server_ws,
        msi_product: msi_product.clone(),
        profile,
        policy_keys,
    };
    service_config.save()?;
    step("configuration saved");

    let service = match existing {
        Some(service) => {
            // Earlier installations ran nuvira-service.exe.
            set_command(&service, &program)?;
            service
        }
        None => create(&scm, &program)?,
    };

    // Inbound rule for the direct (UDP) path towards the agent.
    let agent = &program;
    let _ =
        run(hidden("netsh")
            .raw_arg(format!("advfirewall firewall delete rule name=\"{FIREWALL_RULE}\"")));
    run(hidden("netsh").raw_arg(format!(
        "advfirewall firewall add rule name=\"{FIREWALL_RULE}\" dir=in action=allow program=\"{}\" enable=yes profile=any",
        agent.display()
    )))
    .context("firewall rule")?;

    allow_software_sas()?;
    // Remote printing: without the printer the rest works the same.
    match crate::printer::install() {
        Ok(done) => step(done),
        Err(e) => step(&format!("NuviraHub printer not installed: {e:#}")),
    }
    step("service configured, starting it");

    let _ = std::fs::remove_file(config::online_path());
    start_service(&service)?;
    step("service installed and started");
    // After the start: if an antivirus stops this process here, the PC is reachable anyway.
    register_app(&program, msi_product.as_deref())?;
    // The app's window and the viewer's panels are WebViews: without the runtime the app
    // does not open. Not fatal: the service itself does not need it (unattended access
    // works), and it runs after the service started: an automatic update is not
    // held up by its download. The app offers to install it again at its start.
    if let Err(e) = crate::webview2::ensure(&config::update_dir(), &|line| step(line)) {
        step(&format!("warning: {e:#}; the app needs it: {}", crate::webview2::DOWNLOAD_PAGE));
    }
    let id = wait_online(Duration::from_secs(30));
    match &id {
        Some(id) => match &generated_password {
            Some(password) => println!("ID {id}, permanent password {password}"),
            None => println!("ID {id}"),
        },
        None => println!(
            "the agent has not registered on {} yet: check {}",
            nuvira_transport::signal::server_or_public(&service_config.server),
            config::agent_log().display()
        ),
    }
    Ok(Installed { id, generated_password })
}

/// Key of the entry in Windows' installed apps.
const UNINSTALL_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\nuvira";

/// The app started hidden at every sign-in, for every user (its tray icon, D2 of
/// docs/internal 54): `nuvira.exe --hidden`. Without the service installed the app
/// started this way closes at once.
const RUN_KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "NuviraHub";

fn start_menu_shortcut() -> std::path::PathBuf {
    std::env::var_os("ProgramData")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| r"C:\ProgramData".into())
        .join(r"Microsoft\Windows\Start Menu\Programs\NuviraHub.lnk")
}

/// Start menu shortcut and entry in the installed apps, so that NuviraHub can be
/// found and removed like any other program.
fn register_app(program: &Path, msi_product: Option<&str>) -> Result<()> {
    let program_s = program.display().to_string();
    let dir = program.parent().map(|d| d.display().to_string()).unwrap_or_default();
    // Installed by an MSI package: removed through Windows Installer, which then runs
    // `service uninstall --from-msi`, so that the package does not stay registered.
    let uninstall = match msi_product {
        Some(code) => format!("MsiExec.exe /X{code}"),
        None => format!("\"{program_s}\" service uninstall --remove-program"),
    };
    let values: [(&str, &str, &str); 9] = [
        ("DisplayName", "REG_SZ", "NuviraHub"),
        ("DisplayVersion", "REG_SZ", env!("CARGO_PKG_VERSION")),
        ("Publisher", "REG_SZ", "Alessandro Blason"),
        ("DisplayIcon", "REG_SZ", &program_s),
        ("InstallLocation", "REG_SZ", &dir),
        ("UninstallString", "REG_SZ", &uninstall),
        ("URLInfoAbout", "REG_SZ", "https://github.com/nuvira-hub/nuvira"),
        ("NoModify", "REG_DWORD", "1"),
        ("NoRepair", "REG_DWORD", "1"),
    ];
    for (name, kind, data) in values {
        run(hidden("reg").args(["add", UNINSTALL_KEY, "/v", name, "/t", kind, "/d", data, "/f"]))
            .with_context(|| format!("installed apps entry ({name})"))?;
    }
    // Made once (the program path never changes), in this process: a shortcut made by
    // PowerShell started from here was taken for malware by Kaspersky (PDM:Trojan.Win32.Generic,
    // 2026-11-01), which stopped the update and removed the shortcut.
    let shortcut = start_menu_shortcut();
    if !shortcut.exists() {
        create_shortcut(&shortcut, program).context("Start menu shortcut")?;
    }
    // Not fatal: the app can still be opened from the Start menu.
    let start = format!("\"{program_s}\" --hidden");
    match run(hidden("reg").args(["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &start, "/f"])) {
        Ok(()) => step("app started at sign-in (tray icon)"),
        Err(e) => step(&format!("app not started at sign-in: {e:#}")),
    }
    Ok(())
}

fn create_shortcut(shortcut: &Path, target: &Path) -> Result<()> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, IPersistFile,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
    use windows::core::Interface;

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(&HSTRING::from(target.as_os_str()))?;
        if let Some(dir) = target.parent() {
            link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
        }
        link.cast::<IPersistFile>()?.Save(&HSTRING::from(shortcut.as_os_str()), true)?;
    }
    Ok(())
}

/// Starts `exe` with `params` as administrator (UAC prompt) and waits for it.
/// Returns its exit code; `Ok(None)` if the person declined the prompt.
pub fn run_elevated(exe: &Path, params: &str) -> Result<Option<u32>> {
    let guard = guard_own_program()?;
    use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED};
    use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    let verb = HSTRING::from("runas");
    let file = HSTRING::from(exe.as_os_str());
    let parameters = HSTRING::from(params);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        if e.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(None);
        }
        return Err(e).context("starting as administrator");
    }
    // Started: what it does may replace the program.
    drop(guard);
    let mut code = 1u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        let _ = GetExitCodeProcess(info.hProcess, &mut code);
        let _ = CloseHandle(info.hProcess);
    }
    Ok(Some(code))
}

/// Without administrator rights (e.g. from the installed apps entry) the same command
/// is started again as administrator. Returns true if that happened.
fn elevate_if_needed() -> Result<bool> {
    if unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }.map(Sc).is_ok() {
        return Ok(false);
    }
    let params = std::env::args()
        .skip(1)
        .map(|a| if a.contains(' ') { format!("\"{a}\"") } else { a })
        .collect::<Vec<_>>()
        .join(" ");
    run_elevated(&std::env::current_exe()?, &params)?;
    Ok(true)
}

/// "Allow software to generate SAS" policy (SoftwareSASGeneration): lets services
/// send Ctrl+Alt+Del (`SendSAS`). Values: 0 none, 1 services, 2 Ease of Access
/// applications, 3 both. Services are added without removing the rest.
fn allow_software_sas() -> Result<()> {
    const KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
    let output = hidden("reg").args(["query", KEY, "/v", "SoftwareSASGeneration"]).output()?;
    let current = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .last()
        .and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok())
        .filter(|_| output.status.success())
        .unwrap_or(0);
    if current & 1 == 0 {
        run(hidden("reg").args([
            "add",
            KEY,
            "/v",
            "SoftwareSASGeneration",
            "/t",
            "REG_DWORD",
            "/d",
            &(current | 1).to_string(),
            "/f",
        ]))
        .context("SoftwareSASGeneration policy")?;
    }
    Ok(())
}

/// Copies the new program in place of the installed one, which is first moved aside
/// (deleted at the next update). A running program (the app opened from the Start
/// menu, the agent of the service just stopped) cannot be overwritten but can be
/// renamed; and the previous program stays on disk: if this process is stopped
/// halfway, [`RESCUE_TASK`] puts it back. Overwritten, it was lost: an antivirus that
/// stopped the update deleted the new program and the PC stayed unreachable (2026-11-01).
/// An old copy still running (the app not restarted after the last update) is moved
/// to a name of its own first ([`crate::swap::put_aside`]).
fn replace_program(source: &mut File, program: &Path) -> Result<()> {
    let aside = if program.exists() { Some(crate::swap::put_aside(program)?) } else { None };
    if let Err(e) = copy_from(source, program) {
        if let Some(aside) = &aside {
            let _ = std::fs::remove_file(program);
            let _ = crate::swap::move_file(aside, program);
        }
        return Err(e).with_context(|| format!("copying the program to {}", program.display()));
    }
    crate::swap::clean_aside(program);
    Ok(())
}

/// Copies the open program, not whatever has its name by now.
fn copy_from(source: &mut File, to: &Path) -> Result<()> {
    source.rewind()?;
    let mut copy = File::create(to)?;
    let size = std::io::copy(source, &mut copy)?;
    copy.sync_all()?;
    if size != source.metadata()?.len() {
        bail!("not copied whole");
    }
    Ok(())
}

/// The program to install ([`source_program`]), locked: nobody writes, renames or
/// deletes it while it is open. This same program only if it is the file running.
fn open_source(src: &Path) -> Result<File> {
    let own = same_file(src, &std::env::current_exe()?);
    let mut tries = 0;
    loop {
        let opened = if own { crate::temporary::own_program() } else { crate::temporary::lock_program(src) };
        // Something may hold it for a moment (a scan, a download just ended).
        if opened.is_ok() || tries == 5 {
            return opened;
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Before an administrator's NuviraHub starts its own program again by its path: the
/// file is the one running, and stays so while the result is held. `None` when there
/// is nothing to protect: without administrator rights, or in Program Files.
pub fn guard_own_program() -> Result<Option<File>> {
    if manager(SC_MANAGER_ALL_ACCESS).is_err()
        || same_file(&std::env::current_exe()?, &config::program_dir().join(config::PROGRAM_EXE))
    {
        return Ok(None);
    }
    crate::temporary::own_program().map(Some)
}

fn aside_path(program: &Path) -> std::path::PathBuf {
    crate::swap::aside_path(program)
}

/// Brings [`config::backup_program`] up to date with the running program (called by
/// the service once it has run well for a while). Written aside and renamed, so a
/// copy cut halfway never replaces a good backup.
pub fn refresh_backup() -> Result<()> {
    let program = std::env::current_exe()?;
    let backup = config::backup_program();
    let current = std::fs::read(&program).with_context(|| format!("reading {}", program.display()))?;
    if std::fs::read(&backup).is_ok_and(|saved| saved == current) {
        return Ok(());
    }
    if let Some(dir) = backup.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let partial = backup.with_extension("partial");
    std::fs::write(&partial, &current).with_context(|| format!("writing {}", partial.display()))?;
    std::fs::rename(&partial, &backup).with_context(|| format!("renaming to {}", backup.display()))
}

/// The program to install: this one when it is the app (`nuvira.exe service install`,
/// whatever the file is called), otherwise the app next to nuvira-service.exe.
fn source_program() -> Result<std::path::PathBuf> {
    let here = std::env::current_exe()?;
    let name = here.file_name().and_then(|n| n.to_str()).unwrap_or_default().to_ascii_lowercase();
    if !name.starts_with("nuvira-service") {
        return Ok(here);
    }
    let app = here.with_file_name(config::PROGRAM_EXE);
    if !app.exists() {
        bail!("{} not found: it must be in the same folder as nuvira-service.exe", app.display());
    }
    Ok(app)
}

fn service_command(program: &Path) -> String {
    format!("\"{}\" service run", program.display())
}

fn set_command(service: &Sc, program: &Path) -> Result<()> {
    unsafe {
        ChangeServiceConfigW(
            service.0,
            ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
            SERVICE_START_TYPE(SERVICE_NO_CHANGE),
            SERVICE_ERROR(SERVICE_NO_CHANGE),
            &HSTRING::from(service_command(program)),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    }
    .context("ChangeServiceConfig")
}

fn create(scm: &Sc, exe: &Path) -> Result<Sc> {
    let command = service_command(exe);
    let service = unsafe {
        CreateServiceW(
            scm.0,
            &HSTRING::from(config::SERVICE_NAME),
            &HSTRING::from(config::SERVICE_DISPLAY_NAME),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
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

    let mut description: Vec<u16> = config::SERVICE_DESCRIPTION.encode_utf16().chain(Some(0)).collect();
    let info = SERVICE_DESCRIPTIONW { lpDescription: PWSTR(description.as_mut_ptr()) };
    let _ = unsafe {
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_DESCRIPTION, Some((&raw const info).cast()))
    };

    // If the service crashes, Windows restarts it after 5 s (the counter resets every day).
    let mut actions = [SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 }; 3];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 3600,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    let _ = unsafe {
        ChangeServiceConfig2W(service.0, SERVICE_CONFIG_FAILURE_ACTIONS, Some((&raw const failure).cast()))
    };
    Ok(service)
}

/// Starts the service, trying again a few times: right after the program was replaced
/// Windows once refused it with "access denied" (2026-10-30, the file probably still
/// held by a scan), and the PC stayed unreachable.
fn start_service(service: &Sc) -> Result<()> {
    let mut last = None;
    for attempt in 1..=5 {
        if attempt > 1 {
            std::thread::sleep(Duration::from_secs(5));
        }
        if let Err(e) = unsafe { StartServiceW(service.0, None) } {
            step(&format!("starting the service, attempt {attempt}: {e}"));
            last = Some(anyhow::Error::from(e));
            continue;
        }
        if wait_state(service, SERVICE_RUNNING, Duration::from_secs(20))? {
            return Ok(());
        }
        step(&format!("the service did not start, attempt {attempt}"));
        last = Some(anyhow::anyhow!("the service did not start: see {}", config::service_log().display()));
    }
    Err(last.expect("at least one attempt")).context("starting the service")
}

/// Automatic update: installs this program with the settings already in place.
/// First it checks that the installed program can be moved aside: if not, the service
/// is not stopped at all (2026-11-29, PC-LABORATORIO: an update that could not go
/// through stopped it every 3 minutes for 22 hours). Before the service is stopped a
/// system task is registered that starts it again if this process dies halfway; if
/// the installation fails, the service is started again at once and the task removed.
///
/// The data folder comes first: the settings, the rescue task's file and this program
/// itself are in it.
pub fn update() -> Result<()> {
    if crate::datadir::take_back(&config::data_dir()).context("protecting the data folder")? {
        step("warning: the data folder did not belong to the administrators: it does now");
    }
    let current = ServiceConfig::load()?;
    step(&format!("updating to {}", env!("CARGO_PKG_VERSION")));
    run_update(&mut SystemUpdate(Some(current)))
}

/// The steps of [`update`], apart so that their order can be tested.
trait UpdateSteps {
    /// The installed program can be replaced now.
    fn check(&mut self) -> Result<()>;
    fn schedule_rescue(&mut self);
    /// Stops the service, replaces the program, starts the service.
    fn install(&mut self) -> Result<()>;
    /// After a failed installation: the program in place and the service running.
    fn start_again(&mut self) -> Result<()>;
    fn remove_rescue(&mut self);
}

fn run_update(steps: &mut impl UpdateSteps) -> Result<()> {
    if let Err(e) = steps.check() {
        step(&format!("update not started, the service keeps running: {e:#}"));
        return Err(e);
    }
    steps.schedule_rescue();
    let result = steps.install();
    match &result {
        Ok(()) => steps.remove_rescue(),
        Err(e) => {
            step(&format!("update failed: {e:#}"));
            match steps.start_again() {
                Ok(()) => {
                    step("service started again on the program in place");
                    steps.remove_rescue();
                }
                // The task stays: it keeps trying to start the service.
                Err(e) => step(&format!("service not started again: {e:#}; the rescue task will try")),
            }
        }
    }
    result
}

struct SystemUpdate(Option<ServiceConfig>);

impl UpdateSteps for SystemUpdate {
    fn check(&mut self) -> Result<()> {
        crate::swap::check_movable(&config::program_dir().join(config::PROGRAM_EXE))
    }

    fn schedule_rescue(&mut self) {
        // Short (past the 20 s the stop may take): when an antivirus stops this process
        // the task is what starts the service.
        if let Err(e) = schedule_rescue(Duration::from_secs(60)) {
            step(&format!("rescue task not registered: {e:#}"));
        }
    }

    fn install(&mut self) -> Result<()> {
        let current = self.0.take().context("configuration")?;
        install(InstallOptions {
            server: current.server,
            server_key: current.server_key,
            // Kept by install().
            password: None,
            transport: current.transport,
            server_ws: current.server_ws,
            msi_product: current.msi_product,
            profile: None,
            error_reports: (None, None),
        })
        .map(|_| ())
    }

    fn start_again(&mut self) -> Result<()> {
        start_again()
    }

    fn remove_rescue(&mut self) {
        remove_rescue();
    }
}

/// Puts a program back in Program Files if the failed installation left none (the
/// copy moved aside, else the service's backup) and starts the service if it is not
/// running.
fn start_again() -> Result<()> {
    let program = config::program_dir().join(config::PROGRAM_EXE);
    if !program.exists() {
        let aside = aside_path(&program);
        if aside.exists() {
            crate::swap::move_file(&aside, &program).context("putting the previous program back")?;
        } else {
            std::fs::copy(config::backup_program(), &program).context("putting the backup program back")?;
        }
    }
    let scm = manager(SC_MANAGER_ALL_ACCESS)?;
    let service = open_service(&scm, SERVICE_ALL_ACCESS)?.context("the service is not installed")?;
    if state(&service)? != SERVICE_RUNNING {
        start_service(&service)?;
    }
    Ok(())
}

pub fn uninstall(remove_program: bool, from_msi: bool) -> Result<()> {
    if elevate_if_needed()? {
        return Ok(());
    }
    // Installed by an MSI package: Windows Installer removes it (and runs this again
    // with --from-msi), otherwise the package would stay registered and the deployment
    // tools would take NuviraHub for installed.
    if remove_program
        && !from_msi
        && let Some(code) = ServiceConfig::load().ok().and_then(|c| c.msi_product)
    {
        let _spared = crate::quit::spare_while_removing();
        let status = hidden("msiexec").args(["/x", &code, "/qn", "/norestart"]).status();
        match status.map(|s| s.code()) {
            Ok(Some(0)) => {
                println!("NuviraHub removed (MSI package {code})");
                return Ok(());
            }
            // 1605: the package is no longer registered: removed here as usual.
            Ok(Some(1605)) => {}
            other => bail!("removing the MSI package {code}: {other:?}"),
        }
    }
    let scm = manager(SC_MANAGER_ALL_ACCESS)?;
    match open_service(&scm, SERVICE_ALL_ACCESS)? {
        Some(service) => {
            stop(&service)?;
            unsafe { DeleteService(service.0) }.context("DeleteService")?;
            println!("service removed");
        }
        None => println!("the service is not installed"),
    }
    // Left by an update that did not go through (the service removes it when it
    // starts again): without the service it would keep running cmd.exe as SYSTEM
    // for its hour, then stay in Task Scheduler for ever (APP-18).
    remove_rescue();
    // Without the service the app is not started at sign-in any more.
    let _ = run(hidden("reg").args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"]));
    let _ =
        run(hidden("netsh")
            .raw_arg(format!("advfirewall firewall delete rule name=\"{FIREWALL_RULE}\"")));
    if let Err(e) = crate::printer::uninstall() {
        println!("NuviraHub printer not removed: {e:#}");
    }
    if !remove_program {
        println!(
            "the program remains in {} and the data in {} (with the device ID, reused if you reinstall)",
            config::program_dir().display(),
            config::data_dir().display()
        );
        return Ok(());
    }
    let _ = run(hidden("reg").args(["delete", UNINSTALL_KEY, "/f"]));
    // The app in every person's session (in the tray since their sign-in), its
    // viewers and anything else run from the program folder: as TeamViewer, AnyDesk,
    // Splashtop and RustDesk do, nothing keeps running from a removed program (and
    // the folder below can go whole). This process and its parent are spared.
    let ended = crate::quit::end_copies(&config::program_dir().join(config::PROGRAM_EXE));
    if !ended.is_empty() {
        println!("NuviraHub closed in the sessions where it was running ({} processes)", ended.len());
    }
    // The data stays (ID, password) for a later installation, the package does not.
    if let Ok(mut config) = ServiceConfig::load()
        && config.msi_product.take().is_some()
    {
        let _ = config.save();
    }
    if let Some(dir) = config::backup_program().parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
    let _ = std::fs::remove_file(start_menu_shortcut());
    remove_program_dir();
    println!(
        "NuviraHub removed; the data stays in {} (with the device ID, reused if you reinstall)",
        config::data_dir().display()
    );
    Ok(())
}

/// Removes the program folder. This program is running from it, so a separate command
/// deletes it once this process has exited; that command leaves the caller's job if it
/// can (a remote prompt closes its whole job when it ends). No deletion at restart as a
/// fallback: a reinstallation before the restart would be deleted too.
fn remove_program_dir() {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let command =
        format!("/c ping -n 3 127.0.0.1 >nul & rmdir /s /q \"{}\"", config::program_dir().display());
    let spawn = |flags| Command::new(system32("cmd")).raw_arg(&command).creation_flags(flags).spawn();
    if spawn(CREATE_NO_WINDOW | CREATE_BREAKAWAY_FROM_JOB).is_err() {
        let _ = spawn(CREATE_NO_WINDOW);
    }
}

pub fn status() -> Result<()> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let Some(service) = open_service(&scm, SERVICE_QUERY_STATUS)? else {
        println!("service: not installed");
        return Ok(());
    };
    let state = state(&service)?;
    let text = match state {
        SERVICE_RUNNING => "running",
        SERVICE_STOPPED => "stopped",
        _ => "changing state",
    };
    println!("service: {text}");
    match std::fs::read_to_string(config::online_path()) {
        Ok(info) => match info.split_whitespace().next() {
            Some(id) => println!("ID {}", format_id(id)),
            None => println!("ID: not registered yet"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            println!("ID: visible only from an administrator command prompt")
        }
        Err(_) => println!("ID: not registered yet"),
    }
    println!("logs: {} and {}", config::service_log().display(), config::agent_log().display());
    Ok(())
}

/// State of the service as the app sees it (no administrator rights needed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    NotInstalled,
    Stopped,
    Running,
    /// Starting or stopping.
    Changing,
}

pub fn service_state() -> Result<ServiceState> {
    let scm = manager(SC_MANAGER_CONNECT)?;
    let Some(service) = open_service(&scm, SERVICE_QUERY_STATUS)? else {
        return Ok(ServiceState::NotInstalled);
    };
    Ok(match state(&service)? {
        SERVICE_RUNNING => ServiceState::Running,
        SERVICE_STOPPED => ServiceState::Stopped,
        _ => ServiceState::Changing,
    })
}

/// Version of the installed program (from its version resource), `None` if unreadable.
pub fn installed_version() -> Option<String> {
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
    };

    let name = HSTRING::from(crate::installed_program().as_os_str());
    let size = unsafe { GetFileVersionInfoSizeW(&name, None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe { GetFileVersionInfoW(&name, None, size, data.as_mut_ptr().cast()) }.ok()?;
    let mut fixed = std::ptr::null_mut();
    let mut len = 0u32;
    let found =
        unsafe { VerQueryValueW(data.as_ptr().cast(), windows::core::w!("\\"), &mut fixed, &mut len) };
    if !found.as_bool() || fixed.is_null() || (len as usize) < size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }
    // Inside `data`, which is still alive.
    let fixed = unsafe { &*(fixed as *const VS_FIXEDFILEINFO) };
    Some(format!(
        "{}.{}.{}",
        fixed.dwProductVersionMS >> 16,
        fixed.dwProductVersionMS & 0xFFFF,
        fixed.dwProductVersionLS >> 16
    ))
}

/// The service is stopped and its program may be older than this one (an automatic
/// update that died halfway before 0.12.3 left PCs like that): installs this program
/// with the settings in place if it is newer, otherwise just starts the service.
/// Started by the app as administrator.
pub fn repair() -> Result<()> {
    let installed = installed_version();
    step(&format!("repair: installed program {}", installed.as_deref().unwrap_or("of unknown version")));
    if installed.as_deref().is_none_or(|v| nuvira_update::newer(env!("CARGO_PKG_VERSION"), v)) {
        return update();
    }
    let scm = manager(SC_MANAGER_ALL_ACCESS)?;
    let service = open_service(&scm, SERVICE_ALL_ACCESS)?.context("the service is not installed")?;
    if state(&service)? != SERVICE_RUNNING {
        start_service(&service)?;
    }
    step("service started");
    Ok(())
}

/// Waits for the agent to write the ID file after registering.
fn wait_online(timeout: Duration) -> Option<String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(info) = std::fs::read_to_string(config::online_path())
            && let Some(id) = info.split_whitespace().next()
        {
            return Some(format_id(id));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    None
}

fn format_id(id: &str) -> String {
    if id.len() == 9 { format!("{} {} {}", &id[..3], &id[3..6], &id[6..]) } else { id.to_string() }
}

/// The value the MSI package writes while it is installed (`HKLM\SOFTWARE\nuvira\Msi`).
fn msi_registered(code: &str) -> bool {
    hidden("reg")
        .args(["query", r"HKLM\SOFTWARE\nuvira\Msi", "/v", "ProductCode", "/reg:64"])
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(code))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// A program of System32 (`name` without `.exe`), by its full path. Windows looks a
/// bare name up first in the folder of this program, and the copy the app starts as
/// administrator may be the one downloaded into the user's Downloads: a `reg.exe`
/// put there would run elevated (APP-3).
pub(crate) fn system32(name: &str) -> std::path::PathBuf {
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is valid for its length; the result is the length written.
    let n = unsafe { GetSystemDirectoryW(Some(&mut buffer)) } as usize;
    let dir = if n > 0 && n < buffer.len() {
        std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..n]))
    } else {
        std::path::PathBuf::from(r"C:\Windows\System32")
    };
    dir.join(format!("{name}.exe"))
}

/// A system tool (icacls, netsh, reg, schtasks, msiexec) started with no console
/// window: from the app's "Save" or an update this process has no console of its
/// own, and every tool would otherwise flash a window of its own on the screen.
/// Always the one of System32 ([`system32`]).
fn hidden(program: &str) -> Command {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new(system32(program));
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

fn run(command: &mut Command) -> Result<()> {
    let output = command.output().context("starting the command")?;
    if !output.status.success() {
        bail!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// F-5: the program is copied from the open file, and nobody can put another one
    /// at its path meanwhile.
    #[test]
    fn the_open_program_is_what_gets_installed() {
        let dir = std::env::temp_dir().join(format!("nuvira-install-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (src, program) = (dir.join("download.exe"), dir.join("nuvira.exe"));
        std::fs::write(&src, b"the new one").unwrap();
        std::fs::write(&program, b"the old one").unwrap();
        let mut source = open_source(&src).unwrap();
        assert!(std::fs::rename(&src, dir.join("aside.exe")).is_err());
        assert!(std::fs::write(&src, b"planted").is_err());
        // Read before (the customisation): the copy starts from the beginning anyway.
        assert!(crate::branding::trailer_of(&mut source).is_none());
        replace_program(&mut source, &program).unwrap();
        assert_eq!(std::fs::read(&program).unwrap(), b"the new one");
        assert_eq!(std::fs::read(aside_path(&program)).unwrap(), b"the old one");
        drop(source);
        std::fs::remove_dir_all(&dir).unwrap();
        // This program, running from its own file.
        assert!(open_source(&std::env::current_exe().unwrap()).is_ok());
    }

    #[test]
    fn iso_time() {
        let at = |s| SystemTime::UNIX_EPOCH + Duration::from_secs(s);
        assert_eq!(utc_iso(at(0)), "1970-01-01T00:00:00Z");
        assert_eq!(utc_iso(at(1_793_488_200)), "2026-10-31T23:10:00Z");
        assert_eq!(utc_iso(at(951_782_400)), "2000-02-29T00:00:00Z");
    }

    /// APP-3: the system tools are System32's, never a copy next to this program.
    /// A copy of this test program is put there as `reg.exe`: run with "/?" it
    /// would print libtest's "running 0 tests" instead of reg's help.
    #[test]
    fn system_tools_never_from_the_program_folder() {
        let program = hidden("reg").get_program().to_owned();
        let path = Path::new(&program);
        assert!(path.is_absolute() && path.is_file(), "{}", path.display());
        let folder = path.parent().and_then(|d| d.file_name()).map(|n| n.to_string_lossy().to_lowercase());
        assert_eq!(folder.as_deref(), Some("system32"), "{}", path.display());
        assert!(system32("cmd").is_file());

        let exe = std::env::current_exe().expect("exe");
        let planted = exe.with_file_name("reg.exe");
        std::fs::copy(&exe, &planted).expect("plant");
        let output = hidden("reg").arg("/?").output();
        let _ = std::fs::remove_file(&planted);
        let text = String::from_utf8_lossy(&output.expect("reg").stdout).to_string();
        assert!(!text.contains("running 0 tests"), "the copy next to the program ran: {text}");
        assert!(text.contains("REG"), "{text}");
    }

    /// Records the steps of [`run_update`]; `fail` names those that fail.
    #[derive(Default)]
    struct Recorder {
        done: Vec<&'static str>,
        fail: Vec<&'static str>,
    }

    impl Recorder {
        fn step(&mut self, name: &'static str) -> Result<()> {
            self.done.push(name);
            if self.fail.contains(&name) { bail!("{name} failed") } else { Ok(()) }
        }
    }

    impl UpdateSteps for Recorder {
        fn check(&mut self) -> Result<()> {
            self.step("check")
        }
        fn schedule_rescue(&mut self) {
            let _ = self.step("rescue");
        }
        fn install(&mut self) -> Result<()> {
            self.step("install")
        }
        fn start_again(&mut self) -> Result<()> {
            self.step("start again")
        }
        fn remove_rescue(&mut self) {
            let _ = self.step("remove rescue");
        }
    }

    fn steps(fail: &[&'static str]) -> (bool, Vec<&'static str>) {
        let mut recorder = Recorder { fail: fail.to_vec(), ..Default::default() };
        let ok = run_update(&mut recorder).is_ok();
        (ok, recorder.done)
    }

    // The program cannot be moved aside: nothing is stopped, no task is left.
    #[test]
    fn update_that_cannot_go_through_does_not_stop_the_service() {
        assert_eq!(steps(&["check"]), (false, vec!["check"]));
    }

    #[test]
    fn update_steps() {
        assert_eq!(steps(&[]), (true, vec!["check", "rescue", "install", "remove rescue"]));
        // Failed after the stop: the service starts again at once, not 60 s later.
        assert_eq!(
            steps(&["install"]),
            (false, vec!["check", "rescue", "install", "start again", "remove rescue"])
        );
        // Not even that: the rescue task stays to keep trying.
        assert_eq!(
            steps(&["install", "start again"]),
            (false, vec!["check", "rescue", "install", "start again"])
        );
    }
}
