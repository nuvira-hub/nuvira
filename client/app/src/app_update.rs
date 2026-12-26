//! Updates of the app itself when the service does not do it: the checks with the
//! server at start-up and every 6 hours, the download and replacement of this
//! program, and the restart, where the new copy waits for the old one to end.

use std::path::PathBuf;
use std::time::Duration;

use nuvira_i18n::{t, tf};
use tauri::{AppHandle, Manager};
use tracing::info;

use crate::{NuviraApp, load_settings};

/// Set by a start of this program that replaces the running one (restart, update):
/// the new one waits for it to end, or it would hand over to it and close (one app
/// at a time).
const WAIT_PID: &str = "NUVIRA_WAIT_PID";

/// Set by an automatic restart (see [`start_auto_restart`]): the installed version
/// it was made for, so that the new start does not do it again for that version.
const RESTARTED_FOR: &str = "NUVIRA_RESTARTED_FOR";

/// The installed version this app already restarted for (or tried to): never twice.
static RESTARTED: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

pub(crate) fn wait_for_predecessor() {
    if let Some(version) = std::env::var_os(RESTARTED_FOR) {
        *RESTARTED.lock().expect("restarted") = Some(version.to_string_lossy().into_owned());
        // SAFETY: at the start of main, before other threads read the environment.
        unsafe { std::env::remove_var(RESTARTED_FOR) };
    }
    let Some(pid) = std::env::var(WAIT_PID).ok().and_then(|p| p.parse::<u32>().ok()) else { return };
    // SAFETY: at the start of main, before other threads read the environment.
    unsafe { std::env::remove_var(WAIT_PID) };
    let started = std::time::Instant::now();
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
        if let Ok(process) = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
            unsafe {
                WaitForSingleObject(process, 15_000);
                let _ = CloseHandle(process);
            }
        }
    }
    #[cfg(unix)]
    while started.elapsed() < Duration::from_secs(15) && unsafe { libc::kill(pid as i32, 0) } == 0 {
        std::thread::sleep(Duration::from_millis(100));
    }
    info!(pid, waited_ms = started.elapsed().as_millis() as u64, "previous app ended");
}

/// The app's own copy before the last update (see `apply_update`).
#[cfg(not(unix))]
fn previous_copy() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|exe| exe.with_extension("old.exe"))
}

/// This program's path at start-up: on Linux `current_exe` follows the file, so
/// after an update it would name the old copy put aside.
pub(crate) fn started_as() -> PathBuf {
    static PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    PATH.get_or_init(|| std::env::current_exe().unwrap_or_default()).clone()
}

/// Linux and macOS: the file this program was started from (device, inode), to
/// see whether an update put another one at its path.
#[cfg(unix)]
fn started_file() -> Option<(u64, u64)> {
    static FILE: std::sync::OnceLock<Option<(u64, u64)>> = std::sync::OnceLock::new();
    *FILE.get_or_init(|| file_id(&started_as()))
}

#[cfg(unix)]
fn file_id(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// The program the restart starts: the one installed by the service on Windows
/// (this copy may have been renamed by the update).
#[cfg(windows)]
fn installed_program() -> PathBuf {
    nuvira_service::installed_program()
}

/// Linux and macOS: this program's path (the updates put the new program, or the
/// new app on macOS, at the same path).
#[cfg(not(windows))]
fn installed_program() -> PathBuf {
    started_as()
}

/// The installed program is not the one running: on Windows it is there (the
/// service's version says it is newer).
#[cfg(windows)]
fn program_replaced() -> bool {
    nuvira_service::installed_program().is_file()
}

/// Linux and macOS: the file at this program's path is another one than at
/// start-up (an update replaced it).
#[cfg(unix)]
fn program_replaced() -> bool {
    started_file().is_some_and(|at_start| file_id(&started_as()).is_some_and(|now| now != at_start))
}

#[cfg(not(any(windows, unix)))]
fn program_replaced() -> bool {
    false
}

/// What the automatic restart looks at.
#[derive(Debug, Clone, Default)]
struct RestartCheck<'a> {
    /// Newer version installed by the service while this app runs (`UiState::installed`).
    installed: Option<&'a str>,
    /// The version this app already restarted for, or tried to.
    restarted_for: Option<&'a str>,
    /// The window is on screen, minimised in the Dock or taskbar, or its state is
    /// unknown.
    visible: bool,
    /// A session, a request or a session window of this app is open.
    busy: bool,
    /// See [`program_replaced`].
    replaced: bool,
}

/// The version to restart for, if the app should restart by itself now: a hidden
/// app (the start at login, or a window closed to the tray icon) left on the old
/// program after the service updated NuviraHub, with nothing in progress, once
/// per installed version.
fn restart_for<'a>(check: &RestartCheck<'a>) -> Option<&'a str> {
    let version = check.installed?;
    (!check.visible && !check.busy && check.replaced && check.restarted_for != Some(version))
        .then_some(version)
}

/// The arguments of the new start: this one's, without links (already handled),
/// and hidden like the window now.
fn restart_args(args: impl IntoIterator<Item = std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<_> =
        args.into_iter().filter(|a| !a.to_string_lossy().starts_with("nuvirahub:")).collect();
    if !args.iter().any(|a| a == crate::tray::HIDDEN_ARG) {
        args.push(crate::tray::HIDDEN_ARG.into());
    }
    args
}

/// Starts `program` in place of this app, which then ends.
fn restart_with(
    app: &AppHandle,
    program: &std::path::Path,
    args: &[std::ffi::OsString],
    restarted_for: Option<&str>,
) -> std::io::Result<()> {
    let mut command = std::process::Command::new(program);
    command.args(args).env(WAIT_PID, std::process::id().to_string());
    if let Some(version) = restarted_for {
        command.env(RESTARTED_FOR, version);
    }
    // macOS: launchd ends the processes of a job's group when the job (this app
    // started at login) ends: the new one gets a group of its own.
    #[cfg(target_os = "macos")]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    command.spawn()?;
    app.exit(0);
    Ok(())
}

/// A hidden app restarts by itself on the program installed by the service once
/// the service updated it: the start at login, for instance, kept running the old
/// program (renamed aside on Windows) next to the new agent until the next login.
/// Never with the window on screen (the update bar offers the restart) or during a
/// session, and only once per installed version.
pub(crate) fn start_auto_restart(app: &AppHandle) {
    if crate::test_instance() {
        return;
    }
    #[cfg(unix)]
    started_file();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30)).await;
            let ui = app.state::<NuviraApp>().ui.lock().expect("state").clone();
            // A minimised window counts as on screen: macOS says a window in the
            // Dock is not visible, and the restart would take it away from there.
            let visible = app.get_webview_window("main").is_none_or(|w| {
                w.is_visible().unwrap_or(true) || w.is_minimized().unwrap_or(false)
            });
            let busy = ui.session.is_some()
                || ui.incoming.is_some()
                || ui.camera_request.is_some()
                || ui.elevate_request.is_some()
                || ui.note_request.is_some()
                || crate::outgoing::VIEWERS_OPEN.load(std::sync::atomic::Ordering::SeqCst) > 0;
            let restarted = RESTARTED.lock().expect("restarted").clone();
            let check = RestartCheck {
                installed: ui.installed.as_deref(),
                restarted_for: restarted.as_deref(),
                visible,
                busy,
                replaced: ui.installed.is_some() && program_replaced(),
            };
            let Some(version) = restart_for(&check) else { continue };
            let version = version.to_string();
            *RESTARTED.lock().expect("restarted") = Some(version.clone());
            let program = installed_program();
            let args = restart_args(std::env::args_os().skip(1));
            info!(version, program = %program.display(), "hidden app on the old program: restarting");
            if let Err(e) = restart_with(&app, &program, &args, Some(&version)) {
                tracing::warn!("automatic restart: {e}");
            }
        }
    });
}

/// How this copy is updated by the app (Linux and macOS): `None` when the user
/// service or root's timer does it, or when this user cannot replace it.
#[cfg(unix)]
fn app_updates() -> Option<nuvira_update::unix::Install> {
    let installed = crate::service_installed();
    let install = nuvira_update::unix::this_install(&started_as());
    (!installed && install.channel().is_some()).then_some(install)
}

/// Without the service (which updates an installed NuviraHub by itself) the app asks
/// its server for a newer version at start-up and every 6 hours, and offers it.
pub(crate) fn start_update_checks(app: &AppHandle) {
    if nuvira_update::platform() == "unsupported" {
        return;
    }
    started_as();
    #[cfg(not(unix))]
    if let Some(old) = previous_copy() {
        let _ = std::fs::remove_file(old);
        nuvira_service::clean_aside(&started_as());
    }
    #[cfg(unix)]
    if let Some(install) = app_updates() {
        nuvira_update::unix::clean(&install);
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            #[cfg(windows)]
            let installed = nuvira_agent::ipc::service_installed();
            #[cfg(unix)]
            let installed = app_updates().is_none();
            #[cfg(not(any(windows, unix)))]
            let installed = false;
            let settings = load_settings();
            if !installed {
                let server = nuvira_transport::signal::server_or_public(&settings.server);
                let base = nuvira_update::update_base(server, None);
                match nuvira_update::check_offer(
                    &base,
                    &nuvira_update::PUBLIC_KEYS,
                    nuvira_update::platform(),
                )
                .await
                {
                    Ok((found, stale)) => {
                        let version = found.map(|m| m.version);
                        app.state::<NuviraApp>().update(&app, |ui| {
                            ui.update = version;
                            ui.update_stale = stale;
                        });
                    }
                    Err(e) => tracing::debug!("update check: {e:#}"),
                }
            }
            tokio::time::sleep(Duration::from_secs(6 * 3600)).await;
        }
    });
}

/// Downloads the newer version, checks it (signature, size, SHA-256) and replaces
/// this program, keeping its file name (which may carry the server), then starts it.
/// A running program cannot be overwritten but can be renamed: the old copy is
/// moved aside and deleted at the next start (an older copy still running there is
/// first given a name of its own, see `nuvira_service::put_aside`).
#[tauri::command]
pub(crate) async fn apply_update(app: AppHandle) -> Result<(), String> {
    let settings = load_settings();
    let server = nuvira_transport::signal::server_or_public(&settings.server);
    let base = nuvira_update::update_base(server, None);
    let error = |e: anyhow::Error| tf("update.failed", &[("e", &format!("{e:#}"))]);
    let manifest = nuvira_update::check(&base, &nuvira_update::PUBLIC_KEYS)
        .await
        .map_err(error)?
        .ok_or_else(|| t("update.none"))?;
    // Linux and macOS: in this user's data folder, not the shared /tmp of Linux,
    // where another user can take the names first (APP-9).
    #[cfg(unix)]
    let folder = nuvira_transport::identity::data_dir().join("update");
    #[cfg(not(unix))]
    let folder = std::env::temp_dir();
    std::fs::create_dir_all(&folder).map_err(|e| error(e.into()))?;
    let download =
        folder.join(format!("nuvira-{}{}", manifest.version, nuvira_update::extension(&manifest.platform)));
    nuvira_update::download(&base, &manifest, &download).await.map_err(error)?;

    // Linux: the program; macOS: the whole app.
    #[cfg(unix)]
    {
        let install = app_updates().ok_or_else(|| t("update.none"))?;
        let applied = tauri::async_runtime::spawn_blocking({
            let download = download.clone();
            move || nuvira_update::unix::apply(&install, &download)
        })
        .await
        .map_err(|e| e.to_string())?;
        let _ = std::fs::remove_file(&download);
        applied.map_err(error)?;
        info!("updated to {}: restarting", manifest.version);
        std::process::Command::new(started_as())
            .env(WAIT_PID, std::process::id().to_string())
            .spawn()
            .map_err(|e| error(e.into()))?;
        app.exit(0);
        Ok(())
    }

    #[cfg(not(unix))]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let aside = nuvira_service::put_aside(&exe).map_err(error)?;
        if let Err(e) = std::fs::copy(&download, &exe) {
            let _ = std::fs::remove_file(&exe);
            let _ = nuvira_service::move_file(&aside, &exe);
            return Err(error(e.into()));
        }
        let _ = std::fs::remove_file(&download);
        info!("updated to {}: restarting", manifest.version);
        std::process::Command::new(&exe)
            .env(WAIT_PID, std::process::id().to_string())
            .spawn()
            .map_err(|e| error(e.into()))?;
        app.exit(0);
        Ok(())
    }
}

/// Starts the program installed by the service (updated while this app was open)
/// in place of this one.
#[tauri::command]
pub(crate) fn restart_app(app: AppHandle) -> Result<(), String> {
    let program = installed_program();
    info!("restarting with the installed program {}", program.display());
    restart_with(&app, &program, &[], None).map_err(|e| tf("update.failed", &[("e", &e.to_string())]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hidden_idle() -> RestartCheck<'static> {
        RestartCheck {
            installed: Some("0.99.16"),
            restarted_for: None,
            visible: false,
            busy: false,
            replaced: true,
        }
    }

    #[test]
    fn hidden_idle_app_restarts_for_the_installed_version() {
        assert_eq!(restart_for(&hidden_idle()), Some("0.99.16"));
    }

    #[test]
    fn no_restart_without_a_newer_installed_version() {
        assert_eq!(restart_for(&RestartCheck { installed: None, ..hidden_idle() }), None);
    }

    #[test]
    fn no_restart_with_the_window_on_screen_or_during_a_session() {
        assert_eq!(restart_for(&RestartCheck { visible: true, ..hidden_idle() }), None);
        assert_eq!(restart_for(&RestartCheck { busy: true, ..hidden_idle() }), None);
    }

    #[test]
    fn no_restart_when_the_program_was_not_replaced() {
        assert_eq!(restart_for(&RestartCheck { replaced: false, ..hidden_idle() }), None);
    }

    #[test]
    fn once_per_installed_version() {
        // Already restarted (or tried) for this version: not again, no loop.
        assert_eq!(restart_for(&RestartCheck { restarted_for: Some("0.99.16"), ..hidden_idle() }), None);
        // A later version installed afterwards: once more.
        assert_eq!(
            restart_for(&RestartCheck { restarted_for: Some("0.99.15"), ..hidden_idle() }),
            Some("0.99.16")
        );
    }

    #[test]
    fn restart_keeps_the_arguments_hidden_and_drops_links() {
        let args = |v: &[&str]| v.iter().map(std::ffi::OsString::from).collect::<Vec<_>>();
        assert_eq!(restart_args(args(&["--hidden"])), args(&["--hidden"]));
        assert_eq!(restart_args(args(&[])), args(&["--hidden"]));
        assert_eq!(restart_args(args(&["nuvirahub://invite/x"])), args(&["--hidden"]));
    }
}
