//! GNOME's own remote desktop API (`org.gnome.Mutter.RemoteDesktop` and
//! `org.gnome.Mutter.ScreenCast` on the session bus), the one gnome-remote-desktop
//! uses. Unlike the portal it asks nothing and keeps going while the screen is
//! locked (the lock screen is in the stream and takes the keys), and it is there
//! also at GDM's sign-in screen, where no portal runs. Used for unattended access
//! only, where the person already allowed remote control when installing it.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow};
use ashpd::zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
use ashpd::zbus::{Connection, Proxy};
use futures_util::StreamExt;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::{Cmd, Screen, WheelAxis};

const RD: &str = "org.gnome.Mutter.RemoteDesktop";
const SC: &str = "org.gnome.Mutter.ScreenCast";

/// `cursor-mode` of `RecordMonitor`: drawn into the image.
const CURSOR_EMBEDDED: u32 = 1;
/// `cursor-mode` of RecordMonitor: the pointer as stream metadata.
const CURSOR_METADATA: u32 = 2;

async fn proxy(
    bus: &Connection,
    service: &'static str,
    path: OwnedObjectPath,
    iface: &'static str,
) -> Result<Proxy<'static>> {
    Ok(Proxy::new(bus, service, path, iface).await?)
}

struct Opened {
    remote: Proxy<'static>,
    /// One stream for each monitor, the primary one first: its object path and
    /// its screen.
    streams: Vec<(String, Screen)>,
    closed: futures_util::stream::BoxStream<'static, ()>,
}

/// The connectors of the logical monitors (`org.gnome.Mutter.DisplayConfig`),
/// the primary one first, then left to right. Empty when GNOME does not say:
/// the primary monitor alone then.
async fn connectors(bus: &Connection) -> Vec<String> {
    type MonitorSpec = (String, String, String, String);
    type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
    type Monitor = (MonitorSpec, Vec<Mode>, HashMap<String, OwnedValue>);
    type Logical = (i32, i32, f64, u32, bool, Vec<MonitorSpec>, HashMap<String, OwnedValue>);
    type State = (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>);
    let path: OwnedObjectPath = match "/org/gnome/Mutter/DisplayConfig".try_into() {
        Ok(path) => path,
        Err(_) => return Vec::new(),
    };
    let Ok(config) = proxy(bus, "org.gnome.Mutter.DisplayConfig", path, "org.gnome.Mutter.DisplayConfig").await
    else {
        return Vec::new();
    };
    let state: State = match config.call("GetCurrentState", &()).await {
        Ok(state) => state,
        Err(e) => {
            info!("GNOME's monitors not listed ({e}): the primary one alone");
            return Vec::new();
        }
    };
    let mut logical = state.2;
    logical.sort_by_key(|l| (!l.4, l.0, l.1));
    logical.into_iter().filter_map(|l| l.5.first().map(|m| m.0.clone())).collect()
}

async fn open() -> Result<Opened> {
    let bus = Connection::session().await.context("D-Bus session bus")?;
    let root: OwnedObjectPath = "/org/gnome/Mutter/RemoteDesktop".try_into()?;
    let rd = proxy(&bus, RD, root, RD).await?;
    let path: OwnedObjectPath =
        rd.call("CreateSession", &()).await.context("GNOME's remote desktop API not available")?;
    let remote = proxy(&bus, RD, path, "org.gnome.Mutter.RemoteDesktop.Session").await?;
    let session_id: String = remote.get_property("SessionId").await?;

    let root: OwnedObjectPath = "/org/gnome/Mutter/ScreenCast".try_into()?;
    let sc = proxy(&bus, SC, root, SC).await?;
    let mut options: HashMap<&str, Value> = HashMap::new();
    options.insert("remote-desktop-session-id", Value::from(session_id.as_str()));
    let path: OwnedObjectPath = sc.call("CreateSession", &(options,)).await?;
    let cast = proxy(&bus, SC, path, "org.gnome.Mutter.ScreenCast.Session").await?;
    // The pointer as metadata when the agent wants it (Mutter has it since 3.34).
    let metadata = crate::cursor::wanted();
    crate::cursor::set_active(metadata);
    // Every monitor: the viewer switches between them, or shows them all. An
    // empty connector: the primary monitor.
    let mut wanted = connectors(&bus).await;
    if wanted.is_empty() {
        wanted.push(String::new());
    }
    let mut recorded = Vec::new();
    for connector in &wanted {
        let mut options: HashMap<&str, Value> = HashMap::new();
        options.insert("cursor-mode", Value::from(if metadata { CURSOR_METADATA } else { CURSOR_EMBEDDED }));
        let stream_path: OwnedObjectPath = match cast.call("RecordMonitor", &(connector.as_str(), options)).await {
            Ok(path) => path,
            Err(e) if !recorded.is_empty() => {
                warn!(connector, "monitor not recorded: {e}");
                continue;
            }
            Err(e) => return Err(e.into()),
        };
        let stream = proxy(&bus, SC, stream_path.clone(), "org.gnome.Mutter.ScreenCast.Stream").await?;
        let added = stream.receive_signal("PipeWireStreamAdded").await?;
        recorded.push((stream_path, stream, added));
    }

    let closed = remote.receive_signal("Closed").await?.map(|_| ()).boxed();
    remote.call::<_, _, ()>("Start", &()).await.context("starting the remote desktop session")?;
    let mut streams = Vec::new();
    for (connector, (stream_path, stream, mut added)) in wanted.iter().zip(recorded) {
        let message = tokio::time::timeout(std::time::Duration::from_secs(10), added.next())
            .await
            .map_err(|_| anyhow!("no screen stream from GNOME"))?
            .context("screen stream signal ended")?;
        let node_id: u32 = message.body().deserialize()?;
        let parameters: HashMap<String, OwnedValue> = stream.get_property("Parameters").await.unwrap_or_default();
        let pair = |name: &str| -> Option<(i32, i32)> {
            parameters.get(name).and_then(|v| <(i32, i32)>::try_from(v.try_clone().ok()?).ok())
        };
        let (left, top) = pair("position").unwrap_or((0, 0));
        let (width, height) = pair("size").unwrap_or((0, 0));
        let screen = Screen { node_id, left, top, width: width.max(0) as u32, height: height.max(0) as u32 };
        info!(connector, ?screen, "GNOME remote desktop stream");
        streams.push((stream_path.to_string(), screen));
    }
    info!(screens = streams.len(), "GNOME remote desktop session started");
    keep_screen_on(&bus, &remote).await;
    Ok(Opened { remote, streams, closed })
}

/// GNOME records nothing while its screen is off: seen at GDM's sign-in screen of
/// Debian 13 left alone for a few minutes, the session never got a picture. The
/// screen is woken with a one-pixel move there and back, and does not go off by
/// itself during the session, as on Windows and macOS. Both only tried: a GNOME
/// without them goes on as before.
async fn keep_screen_on(bus: &Connection, remote: &Proxy<'_>) {
    for dx in [1.0f64, -1.0] {
        if let Err(e) = remote.call::<_, _, ()>("NotifyPointerMotionRelative", &(dx, 0.0f64)).await {
            info!("GNOME's screen not woken: {e}");
            break;
        }
    }
    const SESSION: &str = "org.gnome.SessionManager";
    /// "Inhibit the session being marked as idle".
    const IDLE: u32 = 8;
    let Ok(path) = "/org/gnome/SessionManager".try_into() else { return };
    let Ok(manager) = proxy(bus, SESSION, path, SESSION).await else { return };
    // Ends with the bus connection, which is this session's own.
    let asked = manager.call::<_, _, u32>("Inhibit", &("nuvira", 0u32, "Remote session", IDLE)).await;
    if let Err(e) = asked {
        info!("GNOME's screen may go off during the session: {e}");
    }
}

/// The user's PipeWire daemon: Mutter's (and KWin's) stream is a node of it.
pub(crate) fn pipewire_socket() -> Result<OwnedFd> {
    let path = match std::env::var_os("PIPEWIRE_REMOTE") {
        Some(remote) if std::path::Path::new(&remote).is_absolute() => remote.into(),
        remote => {
            let dir = std::env::var_os("XDG_RUNTIME_DIR").context("XDG_RUNTIME_DIR not set")?;
            std::path::PathBuf::from(dir).join(remote.unwrap_or_else(|| "pipewire-0".into()))
        }
    };
    let socket = std::os::unix::net::UnixStream::connect(&path).with_context(|| path.display().to_string())?;
    Ok(socket.into())
}

/// An input event into the session (not [`Cmd::PipeWire`]).
async fn inject(remote: &Proxy<'_>, paths: &[String], cmd: Cmd) -> ashpd::zbus::Result<()> {
    match cmd {
        Cmd::PipeWire(_) => Ok(()),
        Cmd::Motion(index, x, y) => {
            let path = paths.get(index).or(paths.first()).map(String::as_str).unwrap_or_default();
            remote.call::<_, _, ()>("NotifyPointerMotionAbsolute", &(path, x, y)).await
        }
        Cmd::Button(button, down) => remote.call::<_, _, ()>("NotifyPointerButton", &(button, down)).await,
        Cmd::Wheel(axis, steps) => {
            let axis: u32 = if matches!(axis, WheelAxis::Horizontal) { 1 } else { 0 };
            remote.call::<_, _, ()>("NotifyPointerAxisDiscrete", &(axis, steps)).await
        }
        // Flags 0: a scroll in the middle of a gesture.
        Cmd::Scroll(dx, dy) => remote.call::<_, _, ()>("NotifyPointerAxis", &(dx, dy, 0u32)).await,
        Cmd::Key(keycode, down) => {
            remote.call::<_, _, ()>("NotifyKeyboardKeycode", &(keycode as u32, down)).await
        }
        Cmd::Keysym(keysym, down) => {
            remote.call::<_, _, ()>("NotifyKeyboardKeysym", &(keysym as u32, down)).await
        }
    }
}

/// How long the start of a session may take, its screen streams included (each
/// waited for up to 10 s).
const START_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) fn run(
    ready: std::sync::mpsc::Sender<Result<Vec<Screen>>>,
    mut cmds: mpsc::Receiver<Cmd>,
    open_flag: &AtomicBool,
) {
    let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            let _ = ready.send(Err(e.into()));
            return;
        }
    };
    rt.block_on(async {
        // No dialog on this path: GNOME answers at once, or never.
        let Opened { remote, streams, mut closed } = match crate::bounded(START_TIMEOUT, open()).await {
            Ok(opened) => opened,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let paths: Vec<String> = streams.iter().map(|(p, _)| p.clone()).collect();
        let _ = ready.send(Ok(streams.into_iter().map(|(_, s)| s).collect()));
        let mut failed = false;
        loop {
            let cmd = tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => cmd,
                    None => break,
                },
                _ = closed.next() => {
                    info!("GNOME closed the remote desktop session");
                    open_flag.store(false, Ordering::Relaxed);
                    return;
                }
            };
            let result = match cmd {
                Cmd::PipeWire(reply) => {
                    let _ = reply.send(pipewire_socket());
                    continue;
                }
                input => crate::bounded(crate::REQUEST_TIMEOUT, inject(&remote, &paths, input)).await,
            };
            if let Err(e) = result
                && !std::mem::replace(&mut failed, true)
            {
                warn!("GNOME remote desktop input: {e}");
            }
        }
        open_flag.store(false, Ordering::Relaxed);
        match crate::bounded(crate::REQUEST_TIMEOUT, remote.call::<_, _, ()>("Stop", &())).await {
            Ok(()) => info!("GNOME remote desktop session closed"),
            Err(e) => warn!("GNOME remote desktop session left without stopping it: {e:#}"),
        }
    });
}
