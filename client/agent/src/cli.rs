//! The controlled device from the command line (tests and use without an interface):
//! `nuvira-agent`, and `nuvira agent` in the app, which also starts it this way for the service.
//!
//! With `--server` it registers with nuvira-server and accepts sessions by ID
//! and password; without it, it waits for direct LAN connections (trusted networks only).

use std::sync::{Arc, Mutex};

use crate::{AgentConfig, AgentEvent, ServerOptions};
use anyhow::Result;
use clap::{Parser, ValueEnum};
use nuvira_codec::EncoderChoice;
use tokio::sync::mpsc;
use tracing::info;

const COPYRIGHT: &str =
    "NuviraHub © 2026 Alessandro Blason · AGPL-3.0 · https://github.com/nuvira-hub/nuvira";

#[derive(Parser, Debug, Clone)]
#[command(version, about = "NuviraHub agent: makes this PC controllable", after_help = COPYRIGHT)]
struct Args {
    /// UDP port to wait for the viewer on (without --server).
    #[arg(long, default_value_t = nuvira_transport::DEFAULT_PORT)]
    port: u16,

    /// Screen to stream (see --list-displays), or "all" for all of them at once.
    /// Default: the primary one.
    #[arg(long, value_parser = parse_display)]
    display: Option<usize>,

    /// Lists the screens and exits.
    #[arg(long)]
    list_displays: bool,

    /// Prints the clipboard's files and text and exits (Windows: started by the
    /// service's agent as the signed-in person, see `clip_user`).
    #[arg(long, hide = true)]
    clipboard_files: bool,

    /// Prints the files dragged at the pointer (and cancels that drag) and
    /// exits (Windows: started by the service's agent as the signed-in person,
    /// see `clip_user::drag_probe`).
    #[arg(long, hide = true)]
    drag_probe: bool,

    /// Opens a camera as asked on standard input and writes its pictures on
    /// standard output (Windows: started by the service's agent as the
    /// signed-in person for the remote camera, see `camera_user`).
    #[arg(long, hide = true)]
    camera_helper: bool,

    /// Automated tests: writes the fingerprint (without --server) or "ID password" (with --server) to this file.
    #[arg(long, value_name = "FILE")]
    fingerprint_file: Option<std::path::PathBuf>,

    /// File present while a session is in progress (the service does not update meanwhile).
    #[arg(long, value_name = "FILE", hide = true)]
    busy_file: Option<std::path::PathBuf>,

    /// Exits at the end of the first session (automated tests, without --server).
    #[arg(long)]
    once: bool,

    /// Streams a synthetic image instead of the screen, e.g. 1920x1080@60.
    #[arg(long, value_name = "LxA@FPS")]
    synthetic: Option<String>,

    /// Maximum video bitrate in kbit/s.
    #[arg(long, default_value_t = 8000)]
    bitrate: u32,

    /// Maximum frames per second.
    #[arg(long, default_value_t = 60)]
    fps: u32,

    /// Video encoder: the fastest of hardware and software (auto), hardware only or software only.
    #[arg(long, value_enum, default_value_t = EncoderArg::Auto)]
    encoder: EncoderArg,

    /// Fixed bitrate (--bitrate) instead of adapting it to the network.
    #[arg(long)]
    fixed_bitrate: bool,

    /// View only: ignores the viewer's mouse and keyboard.
    #[arg(long)]
    view_only: bool,

    /// nuvira-server to register with (host[:port]): the viewer connects by ID.
    /// Empty: NuviraHub's public server.
    #[arg(long, value_name = "HOST[:PORT]")]
    server: Option<String>,

    /// Server certificate fingerprint. Without it, the one seen at the first connection is remembered.
    #[arg(long, value_name = "FINGERPRINT")]
    server_key: Option<String>,

    /// Transport towards the server: auto (UDP, then WebSocket if UDP is blocked), udp, websocket.
    #[arg(long, value_enum, default_value_t = TransportArg::Auto)]
    transport: TransportArg,

    /// WebSocket URL of the server for the fallback (default: ws://<server>:<port>/nuvira),
    /// e.g. wss://nuvira.example.com/nuvira behind a reverse proxy.
    #[arg(long, value_name = "URL")]
    server_ws: Option<String>,

    /// Permanent password (with --server): whoever uses it connects without confirmation.
    /// A temporary password is also generated at every start.
    #[arg(long, env = "NUVIRA_PASSWORD", hide_env_values = true, conflicts_with = "password_hash")]
    password: Option<String>,

    /// The permanent password as stored by the service (hash): the agent never sees it
    /// in clear text.
    #[arg(long, env = "NUVIRA_PASSWORD_HASH", hide = true, hide_env_values = true)]
    password_hash: Option<String>,

    /// Local channel with the NuviraHub app (used by nuvira-service): the app shows the ID
    /// and the temporary password, and whoever uses that one must be confirmed at the PC.
    #[arg(long)]
    ipc: bool,

    /// Started for the sign-in screen (macOS LoginWindow, Linux greeter), by the
    /// system's part of unattended access: only the permanent password is accepted
    /// (nobody there could confirm a temporary one), and the user's agent does the
    /// updates.
    #[arg(long, hide = true)]
    signin_screen: bool,

    /// Windows: the agent that goes on as administrator for the app's session
    /// (`pid:created` of the app), started by the temporary service (see
    /// `elevate_win`), and the hash of the secret the app proves itself with.
    #[cfg(windows)]
    #[arg(long, hide = true, value_name = "APP", requires = "continue_hash")]
    continue_for: Option<crate::elevate_win::App>,
    #[cfg(windows)]
    #[arg(long, hide = true, value_name = "HASH", value_parser = crate::elevate_win::parse_hash)]
    continue_hash: Option<String>,

    /// File with the device key (default: device.key in the data folder).
    #[arg(long, value_name = "FILE")]
    identity: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum TransportArg {
    Auto,
    Udp,
    Websocket,
}

impl From<TransportArg> for nuvira_transport::signal::TransportMode {
    fn from(arg: TransportArg) -> Self {
        match arg {
            TransportArg::Auto => Self::Auto,
            TransportArg::Udp => Self::Udp,
            TransportArg::Websocket => Self::WebSocket,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum EncoderArg {
    Auto,
    Hardware,
    Software,
}

impl From<EncoderArg> for EncoderChoice {
    fn from(arg: EncoderArg) -> Self {
        match arg {
            EncoderArg::Auto => EncoderChoice::Auto,
            EncoderArg::Hardware => EncoderChoice::Hardware,
            EncoderArg::Software => EncoderChoice::Software,
        }
    }
}

/// Colours in the logs only if the terminal understands them (the old Windows
/// prompt would show them as `←[2m`).
fn ansi_colors() -> bool {
    #[cfg(windows)]
    return std::io::IsTerminal::is_terminal(&std::io::stderr())
        && nu_ansi_term::enable_ansi_support().is_ok();
    #[cfg(not(windows))]
    std::io::IsTerminal::is_terminal(&std::io::stderr())
}

fn parse_display(text: &str) -> Result<usize, String> {
    if text.eq_ignore_ascii_case("all") {
        return Ok(nuvira_capture::ALL_DISPLAYS);
    }
    text.parse().map_err(|_| format!("{text}: a screen number or \"all\""))
}

/// The agent's command line: `args` as from `std::env::args_os()` (program name first).
/// A start of the agent's process this slow is said so ([`since_process_created`]).
#[cfg(windows)]
const SLOW_START_MS: u64 = 1000;

/// Milliseconds since Windows created this process.
#[cfg(windows)]
fn since_process_created() -> Option<u64> {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: the pseudo handle of this process, valid out-pointers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) }
        .ok()?;
    let now = unsafe { GetSystemTimePreciseAsFileTime() };
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Some(ticks(now).saturating_sub(ticks(created)) / 10_000)
}

pub fn run(args: impl IntoIterator<Item = std::ffi::OsString>) -> Result<()> {
    let args = Args::parse_from(args);
    let filter =
        || tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,zbus=error".into());
    #[cfg(windows)]
    let helper = args.camera_helper || args.clipboard_files || args.drag_probe;
    #[cfg(not(windows))]
    let helper = args.camera_helper;
    if helper {
        // The helpers' standard output is their answer to the agent (framed
        // camera data, the clipboard's file list): logs must never go there.
        // The camera helper writes its own log in the person's data folder
        // (camera-helper.log, one session's worth, debug level); the others
        // log to standard error, which nobody reads.
        let log = args
            .camera_helper
            .then(|| {
                let dir = nuvira_transport::identity::data_dir();
                let _ = std::fs::create_dir_all(&dir);
                std::fs::File::create(dir.join("camera-helper.log")).ok()
            })
            .flatten();
        let builder = tracing_subscriber::fmt().with_ansi(false);
        let _ = match log {
            Some(file) => builder
                .with_writer(std::sync::Mutex::new(file))
                .with_env_filter(tracing_subscriber::EnvFilter::new("info,nuvira_agent::camera=debug"))
                .try_init(),
            None => builder.with_writer(std::io::stderr).with_env_filter(filter()).try_init(),
        };
    } else {
        let _ = tracing_subscriber::fmt().with_ansi(ansi_colors()).with_env_filter(filter()).try_init();
        // The service's agent: how long after Windows created the process it runs
        // its own code. Twice at a user switch back, 5.06 s passed between the
        // service's "agent started in session" and the agent's first line, with
        // nothing logged in between (LAB 2026-12-18, OBS-1): this tells whether
        // that is before the program runs (Windows) or in its start.
        #[cfg(windows)]
        if args.ipc {
            match since_process_created() {
                Some(ms) if ms >= SLOW_START_MS => info!(ms, "agent running: slow start of the process"),
                Some(ms) => info!(ms, "agent running"),
                None => info!("agent running"),
            }
        }
    }
    #[cfg(windows)]
    if args.clipboard_files {
        crate::clip_user::print();
        return Ok(());
    }
    #[cfg(windows)]
    if args.drag_probe {
        crate::clip_user::print_dragged();
        return Ok(());
    }
    if args.camera_helper {
        crate::camera::helper_main();
        return Ok(());
    }
    nuvira_input::set_dpi_awareness();
    // As the service's agent (SYSTEM): Explorer may read files pasted from the viewer.
    #[cfg(windows)]
    nuvira_clipboard::allow_session_user_calls();

    #[cfg(windows)]
    if let (Some(app), Some(hash)) = (args.continue_for, args.continue_hash.clone()) {
        let rt = tokio::runtime::Runtime::new()?;
        let served = rt.block_on(crate::elevate_win::serve(app, hash));
        if let Err(e) = &served {
            tracing::error!("{e:#}");
        }
        // At once: the runtime's shutdown would wait for the blocking threads.
        std::process::exit(served.is_err().into());
    }

    if args.list_displays {
        for d in nuvira_capture::displays()? {
            println!(
                "{}: {} {}x{} in ({}, {}){}",
                d.index,
                d.name,
                d.width,
                d.height,
                d.left,
                d.top,
                if d.primary { " [primary]" } else { "" }
            );
        }
        return Ok(());
    }
    let synthetic = args.synthetic.as_deref().map(crate::parse_synthetic).transpose()?;

    // Not `println!`: started by a script whose output is already closed, the
    // agent would panic here before serving anyone.
    let _ = std::io::Write::write_all(&mut std::io::stdout(), format!("{COPYRIGHT}\n").as_bytes());
    let mut config = AgentConfig {
        display: args.display,
        synthetic,
        bitrate_kbps: args.bitrate,
        fps: args.fps,
        plan: nuvira_codec::EncoderPlan::Software,
        fixed_bitrate: args.fixed_bitrate,
        view_only: args.view_only,
    };
    let rt = tokio::runtime::Runtime::new()?;
    let Some(server_name) = args.server.clone() else {
        // With `auto` the encoders are tried here, so they do not delay the first session.
        config.plan = nuvira_codec::plan_encoder(args.encoder.into(), config.encoder_settings());
        return rt.block_on(crate::serve_direct(config, args.port, args.once, args.fingerprint_file));
    };

    let ipc = args.ipc;
    if args.signin_screen {
        crate::set_signin_screen();
    }
    // Windows: the service starts its agent in the console session also when nobody
    // is signed in there; it is then the sign-in screen's agent, as on Linux and
    // macOS (no terminal, no files offered). When someone signs in, in this same
    // session, it ends and the service starts it again for them (below).
    #[cfg(windows)]
    if ipc && crate::files::session_without_user() {
        info!("nobody signed in to this session: the sign-in screen's agent");
        crate::set_signin_screen();
    }
    // Unattended on GNOME: its own remote desktop API, which asks nothing, keeps the
    // lock screen and exists at GDM's sign-in screen (the portal is the fallback).
    // `NUVIRA_GNOME_DIRECT` for tests, as the capture's probe.
    #[cfg(target_os = "linux")]
    nuvira_portal::set_direct(ipc || args.signin_screen || std::env::var_os("NUVIRA_GNOME_DIRECT").is_some());
    let opts = ServerOptions {
        server_name: nuvira_transport::signal::server_or_public(&server_name).to_string(),
        server_key: args.server_key.as_deref().map(nuvira_transport::parse_fingerprint).transpose()?,
        transport: args.transport.into(),
        server_ws: args.server_ws.clone(),
        identity_path: args
            .identity
            .clone()
            .unwrap_or_else(|| nuvira_transport::identity::data_dir().join("device.key")),
        // Without the app there is nobody to ask: the password is enough. At the
        // sign-in screen nobody can answer: a temporary password is refused.
        confirm: ipc || args.signin_screen,
        permanent_password_hash: args
            .password_hash
            .clone()
            .or_else(|| args.password.as_deref().map(nuvira_secret::hash)),
        info_file: args.fingerprint_file.clone(),
        unattended: args.ipc || args.signin_screen,
        // Only through the local channel does an app see the agent's questions.
        app: ipc,
    };
    // With `auto` the encoders are tried on a thread of their own while the agent
    // registers and listens (they took ~3 s at every start of the agent); a
    // session that needs the result before then waits for it. Kept next to the
    // device key for the next agent (`encoder_plan`).
    let kept = opts.identity_path.parent().map(|dir| dir.join(crate::encoder_plan::KEPT_FILE));
    crate::encoder_plan::start(args.encoder.into(), config.encoder_settings(), kept);
    let password = Arc::new(Mutex::new(crate::random_password()));
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    // The command channel must stay open: closing it would stop the agent.
    let (commands_tx, commands_rx) = mpsc::unbounded_channel();

    rt.block_on(async move {
        let (app_tx, app_rx) = mpsc::unbounded_channel::<AgentEvent>();
        #[cfg(any(windows, unix))]
        if ipc {
            let commands = commands_tx.clone();
            tokio::spawn(async move {
                if let Err(e) = crate::ipc::serve(server_name, app_rx, commands).await {
                    tracing::warn!("channel with the app closed: {e:#}");
                }
            });
        }
        #[cfg(not(any(windows, unix)))]
        drop((app_rx, server_name));
        let busy_file = args.busy_file.clone();
        // Linux and macOS: the user service runs this agent with --ipc; it updates
        // itself (nuvira_update::unix), outside sessions.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let busy_file = match (ipc, busy_file) {
            (true, None) => {
                let data = nuvira_transport::identity::data_dir();
                let base = nuvira_update::update_base(&opts.server_name, opts.server_ws.as_deref());
                crate::ipc::watch_update_stale(data.join(nuvira_update::STALE_FILE));
                nuvira_update::unix::spawn_agent_updates(base, data.join("busy"), data.join("update"));
                Some(data.join("busy"))
            }
            (_, given) => given,
        };
        // Windows: the service's agent has its data folder next to the busy file,
        // where the service says which update keeps failing.
        #[cfg(windows)]
        if let (true, Some(dir)) = (ipc, busy_file.as_ref().and_then(|f| f.parent())) {
            crate::ipc::watch_update_blocked(dir.join(nuvira_update::BLOCKED_FILE));
            crate::ipc::watch_update_stale(dir.join(nuvira_update::STALE_FILE));
        }
        if let Some(file) = &busy_file {
            // Left over by an agent that did not end cleanly.
            let _ = std::fs::remove_file(file);
        }
        tokio::spawn(async move {
            while let Some(event) = events_rx.recv().await {
                if let Some(file) = &busy_file {
                    match &event {
                        AgentEvent::SessionStarted { .. } => {
                            // Linux and macOS: which agent wrote it, so that root's
                            // update timer can ignore it once that agent is gone.
                            #[cfg(unix)]
                            let mark = nuvira_update::unix::busy_mark();
                            #[cfg(not(unix))]
                            let mark = String::new();
                            let _ = std::fs::write(file, mark);
                        }
                        AgentEvent::SessionEnded { .. } => {
                            let _ = std::fs::remove_file(file);
                        }
                        _ => {}
                    }
                }
                match &event {
                    AgentEvent::Online { device_id: id, .. } => {
                        info!("ID {} {} {}", &id[..3], &id[3..6], &id[6..])
                    }
                    // With the app the temporary password is seen by the person at the PC, not the log.
                    AgentEvent::Password { password } if !ipc && !args.signin_screen => {
                        info!("temporary password {password}")
                    }
                    _ => {}
                }
                if ipc {
                    let _ = app_tx.send(event);
                }
            }
        });
        // Run by a service, which stops it with SIGTERM: at the sign-in screen when
        // someone signs in, in a person's session when it is started again (the
        // desktop's autostart, an update) or the person signs out. The viewers are
        // told before it ends, and connect again to the agent that takes the ID
        // next (`Hello.signin_reconnect`).
        #[cfg(unix)]
        if args.signin_screen || ipc {
            let key = match args.signin_screen {
                true => crate::ending::SIGNIN_LEFT,
                false => crate::ending::AGENT_RESTARTING,
            };
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut terminate) => {
                    tokio::spawn(async move {
                        terminate.recv().await;
                        info!("asked to end (SIGTERM): closing the sessions first");
                        crate::LEAVE.ask(key);
                        // Once the sessions are closed, at once: the runtime's
                        // shutdown waits for blocking threads (a session's that
                        // does not end, others), and the next agent waits for this
                        // one. At most 3 s (the service kills it at 5 s).
                        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), crate::LEAVE.done()).await;
                        std::process::exit(crate::LEAVE_EXIT.load(std::sync::atomic::Ordering::Relaxed));
                    });
                }
                Err(e) => tracing::warn!("SIGTERM not handled: {e}"),
            }
        }
        // Windows: someone signed in where this agent served the sign-in screen. Its
        // sessions are closed with `SIGNIN_LEFT` (the viewers connect again by
        // themselves) and it ends; the service starts the agent again at once, which
        // offers the person's terminal and files. On Linux and macOS the service
        // stops the sign-in screen's agent itself (SIGTERM above).
        #[cfg(windows)]
        if crate::at_signin_screen() {
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                    let nobody = tokio::task::spawn_blocking(crate::files::session_without_user).await;
                    if !nobody.unwrap_or(true) {
                        break;
                    }
                }
                // The service starts the person's agent and asks this one to
                // leave once it is ready (`signout`), which keeps the picture
                // until then; this is for a service that does not.
                if ipc {
                    info!("someone signed in: the service starts the person's agent");
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                }
                info!("someone signed in: the sign-in screen's agent ends, its service starts it again");
                crate::LEAVE_EXIT.store(crate::ending::SIGNED_IN_EXIT, std::sync::atomic::Ordering::Relaxed);
                crate::LEAVE.ask(crate::ending::SIGNIN_LEFT);
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), crate::LEAVE.done()).await;
                std::process::exit(crate::LEAVE_EXIT.load(std::sync::atomic::Ordering::Relaxed));
            });
        }
        // Windows: the person signing out, seen by the service's agent of their
        // session, or the computer restarting (also from the sign-in screen); the
        // sessions are closed with `AGENT_RESTARTING` (the viewers connect again to
        // the agent that comes next) and it ends.
        #[cfg(windows)]
        if ipc {
            crate::signout::watch();
        }
        // Windows: its service asks it to leave before ending it (another session
        // to show, the service stopping), the same way.
        #[cfg(windows)]
        if ipc {
            crate::signout::on_service_request();
        }
        let _commands = commands_tx;
        let result = crate::serve_via_server(config, opts, password, events_tx, commands_rx).await;
        // Asked to end and the sessions closed: at once, not after the runtime's
        // shutdown (it waits for the blocking threads).
        #[cfg(any(unix, windows))]
        if crate::LEAVE.was_asked() {
            std::process::exit(crate::LEAVE_EXIT.load(std::sync::atomic::Ordering::Relaxed));
        }
        result
    })
}
