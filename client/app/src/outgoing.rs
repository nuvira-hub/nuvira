//! Sessions towards other devices: the session window (`nuvira viewer ...`, a
//! process of its own) started with the ID and password typed or saved in the
//! address book, what it reports back, and the technician's note at the end.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use nuvira_i18n::t;
use tauri::{AppHandle, Manager, State};
use tracing::info;

use crate::{NoteRequestUi, NuviraApp, address_book, load_settings, record_dir};

/// Session windows started by this app and still open: they report on pipes to
/// it, so the app does not restart by itself while any is open (see
/// `app_update::start_auto_restart`).
pub(crate) static VIEWERS_OPEN: AtomicUsize = AtomicUsize::new(0);

/// Opens the session window towards another device (`nuvira-viewer` process).
#[tauri::command]
pub(crate) fn connect(
    app: AppHandle,
    state: State<NuviraApp>,
    device_id: String,
    password: String,
    terminal: Option<bool>,
) -> Result<(), String> {
    launch_viewer(&app, &state, device_id, password, terminal.unwrap_or_default())
}

/// Connection from the address book, with the password saved in the entry.
#[tauri::command]
pub(crate) fn connect_entry(app: AppHandle, state: State<NuviraApp>, id: i64, terminal: Option<bool>) -> Result<(), String> {
    let entry = state
        .ui
        .lock()
        .expect("state")
        .books
        .iter()
        .flat_map(|b| &b.entries)
        .find(|e| e.id == id)
        .cloned()
        .ok_or_else(|| t("err.entry_not_found"))?;
    launch_viewer(&app, &state, entry.device_id, entry.password, terminal.unwrap_or_default())
}

/// macOS: the session window is another process, and since macOS 14 a program can
/// no longer put itself in front of the active one (cooperative activation): it
/// opened behind this window and had to be found in the Dock. As soon as the viewer
/// is known to macOS, the app, while still the active one, hands it the front.
/// Nothing happens if the person went to another program meanwhile.
#[cfg(target_os = "macos")]
fn bring_viewer_in_front(app: &AppHandle, pid: u32) {
    use objc2_app_kit::NSRunningApplication;

    let app = app.clone();
    std::thread::spawn(move || {
        // A viewer shows up in a fraction of a second; one that does not within 5 s
        // is left where it is.
        for _ in 0..100 {
            // NSRunningApplication is thread safe.
            if NSRunningApplication::runningApplicationWithProcessIdentifier(pid as libc::pid_t).is_some() {
                let _ = app.run_on_main_thread(move || activate_from_app(pid));
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        info!(pid, "session window not seen by macOS: left behind");
    });
}

#[cfg(target_os = "macos")]
fn activate_from_app(pid: u32) {
    use objc2::sel;
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    use objc2_foundation::NSObjectProtocol;

    let me = NSRunningApplication::currentApplication();
    if !me.isActive() {
        return;
    }
    let Some(viewer) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid as libc::pid_t)
    else {
        return;
    };
    let options = NSApplicationActivationOptions::empty();
    // macOS 14 and later: activation handed over by the active app; macOS 13 (the
    // oldest the app runs on) has only the older call, which works there.
    let done = if viewer.respondsToSelector(sel!(activateFromApplication:options:)) {
        viewer.activateFromApplication_options(&me, options)
    } else {
        viewer.activateWithOptions(options)
    };
    info!(pid, done, "session window brought in front");
}

pub(crate) fn launch_viewer(
    app: &AppHandle,
    state: &NuviraApp,
    device_id: String,
    password: String,
    terminal: bool,
) -> Result<(), String> {
    // An ID, or a computer's alias on the server (docs/46-aliases.md).
    let device_id = nuvira_transport::signal::target(&device_id);
    if !nuvira_transport::signal::valid_target(&device_id) {
        return Err(t("err.id_digits"));
    }
    let server =
        nuvira_transport::signal::server_or_public(&state.ui.lock().expect("state").server).to_string();
    // The viewer is in this same program (`nuvira viewer ...`).
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    // As administrator from a folder others can write: only the program that is running.
    #[cfg(windows)]
    let _guard = nuvira_service::guard_own_program().map_err(|e| format!("{e:#}"))?;
    // The password goes in the process environment, not on the command line
    // (which other programs on the same PC can read).
    let mut command = std::process::Command::new(&exe);
    command.args(["viewer", "--server", &server, &device_id]);
    // Its name in an address book: the session window shows it with the
    // computer's own name ("PC-MARINO — DESKTOP-1").
    let book_name = address_book::book_name_of(&state.ui.lock().expect("state").books, &device_id);
    if !book_name.is_empty() {
        command.arg("--book-name").arg(&book_name);
    }
    // A session that ends by itself says why in the viewer, before it closes.
    command.arg("--error-dialog");
    // Without the screen: the Tools window (terminal, files, processes, services,
    // logs); with an older agent the viewer opens the terminal alone.
    if terminal {
        command.arg("--no-screen");
    }
    if let Some(key) = load_settings().server_key {
        command.args(["--server-key", &key]);
    }
    // Signed in to the address book: the session log records the account, and at
    // the end the technician may write what they did.
    let settings = load_settings();
    if let Some(token) = &settings.token {
        command.env("NUVIRA_ACCOUNT_TOKEN", token);
    }
    // Recordings: from the start when the technician asked for it, and where.
    if !terminal {
        if settings.record_sessions {
            command.arg("--record");
        }
        if settings.hide_wallpaper {
            command.arg("--hide-wallpaper");
        }
        command.arg("--record-dir").arg(record_dir(&settings));
    }
    let ask_note = settings.token.is_some()
        && state.ui.lock().expect("state").features.iter().any(|f| f == "pro.session_log");
    let mut child = command
        .env("NUVIRA_PASSWORD", &password)
        // The session window uses the app's language.
        .env("NUVIRA_LANG", nuvira_i18n::lang())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("starting the viewer: {e}"))?;
    VIEWERS_OPEN.fetch_add(1, Ordering::SeqCst);
    info!("session towards {device_id} started");
    #[cfg(target_os = "macos")]
    bring_viewer_in_front(app, child.id());
    state.update(app, |ui| ui.viewer_message = None);

    // The viewer reports on its standard output: session started (time for the
    // address book's automatic add) and, at the end, why it closed.
    let closed_reason = std::sync::Arc::new(Mutex::new(None::<String>));
    let connected_name = std::sync::Arc::new(Mutex::new(None::<String>));
    let note_device = device_id.clone();
    let reader = child.stdout.take().map(|stdout| {
        let (app, closed_reason, connected_name) = (app.clone(), closed_reason.clone(), connected_name.clone());
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                if line == "@pending" {
                    app.state::<NuviraApp>()
                        .update(&app, |ui| ui.viewer_message = Some("@app.waiting_confirmation".into()));
                } else if let Some(name) = line.strip_prefix("@connected\t") {
                    app.state::<NuviraApp>().update(&app, |ui| ui.viewer_message = None);
                    *connected_name.lock().expect("name") = Some(name.to_string());
                    address_book::auto_add(&app, device_id.clone(), name.to_string(), password.clone());
                    // The local book keeps the computer name to show it under the entry's.
                    address_book::remember_computer(&app, &device_id, name);
                } else if let Some(reason) = line.strip_prefix("@closed\t") {
                    // Already translated by the viewer.
                    *closed_reason.lock().expect("reason") = Some(reason.to_string());
                }
            }
        })
    });
    let app = app.clone();

    // When the viewer exits with an error, the reason reaches the interface.
    std::thread::spawn(move || {
        let mut stderr = String::new();
        if let Some(mut err) = child.stderr.take() {
            let _ = std::io::Read::read_to_string(&mut err, &mut stderr);
        }
        let status = child.wait();
        VIEWERS_OPEN.fetch_sub(1, Ordering::SeqCst);
        if let Some(reader) = reader {
            let _ = reader.join();
        }
        let failed = !matches!(status, Ok(s) if s.success());
        let reason = closed_reason.lock().expect("reason").take();
        let message = match (failed, reason) {
            (_, Some(r)) => Some(r),
            (true, None) => {
                info!("viewer error output: {}", stderr.trim());
                Some(t("err.session_error"))
            }
            _ => None,
        };
        let name = connected_name.lock().expect("name").take();
        let state = app.state::<NuviraApp>();
        state.update(&app, |ui| {
            ui.viewer_message = message;
            // A session was held: what was done goes in the session log (reports).
            if let Some(name) = name.filter(|_| ask_note) {
                ui.note_request = Some(NoteRequestUi { device_id: note_device, name });
            }
        });
    });
    Ok(())
}

/// The technician's note on the session just ended (NuviraHub Pro session log);
/// an empty note only closes the question.
#[tauri::command]
pub(crate) async fn session_note(app: AppHandle, device_id: String, note: String) -> Result<(), String> {
    if !note.trim().is_empty() {
        // On error the question stays open, with the note still written.
        address_book::session_note(&app, device_id, note).await?;
    }
    app.state::<NuviraApp>().update(&app, |ui| ui.note_request = None);
    Ok(())
}
