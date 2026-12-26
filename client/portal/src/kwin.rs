//! KWin's own Wayland protocols, for the sign-in screen of SDDM on Wayland, where
//! no portal runs: the screen through `zkde_screencast_unstable_v1` (a PipeWire
//! stream of the output) and input through `org_kde_kwin_fake_input`.
//!
//! KWin offers the two to a program only when a `.desktop` file names it in
//! `X-KDE-Wayland-Interfaces` (looked up in the KDE service cache of the
//! compositor's user): the system service installs one for a dedicated path of
//! the program and starts the greeter's agent from there (`nuvira-service`,
//! `signin_linux`). Feasibility test and reasons: nuvira-pro
//! docs/internal/36-sddm-wayland-greeter.md.
//!
//! Only for a system user (the greeter's): in a person's session the portal asks
//! them, and a program authorised this way must not skip that.

use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;
use tracing::{info, warn};
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{wl_callback, wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1 as XdgOutputManager;
use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{
    self as xdg_output, ZxdgOutputV1 as XdgOutput,
};
use wayland_protocols_plasma::fake_input::client::org_kde_kwin_fake_input::OrgKdeKwinFakeInput as FakeInput;
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_stream_unstable_v1::{
    self as stream, ZkdeScreencastStreamUnstableV1 as Stream,
};
use wayland_protocols_plasma::screencast::v1::client::zkde_screencast_unstable_v1::ZkdeScreencastUnstableV1 as Screencast;

use crate::{Cmd, Screen, WheelAxis};

/// `pointer` of `stream_output`: the cursor drawn into the picture.
const POINTER_EMBEDDED: u32 = 2;
/// `pointer` of `stream_output`: the pointer as stream metadata.
const POINTER_METADATA: u32 = 4;
/// `fake_input.axis`: vertical and horizontal wheel.
const AXIS_VERTICAL: u32 = 0;
const AXIS_HORIZONTAL: u32 = 1;
/// One wheel notch, in the units of `axis`: Xwayland, GTK and Qt treat 10 of
/// these non-discrete units as one notch (15 scrolled a notch and a half).
const NOTCH: f64 = 10.0;

#[derive(Default)]
struct State {
    output: Option<wl_output::WlOutput>,
    /// Position (compositor space), mode size in pixels and scale of the output.
    position: (i32, i32),
    mode: (i32, i32),
    scale: i32,
    /// The output's place in the compositor space (xdg-output): with a
    /// fractional scale the mode divided by the whole `scale` is wrong.
    xdg_manager: Option<XdgOutputManager>,
    logical_position: Option<(i32, i32)>,
    logical_size: Option<(i32, i32)>,
    screencast: Option<Screencast>,
    fake: Option<(FakeInput, u32)>,
    node: Option<u32>,
    failed: Option<String>,
    closed: bool,
    /// The compositor is KWin (it offers its own interfaces to everyone).
    kwin: bool,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        if interface.starts_with("org_kde_kwin_") {
            state.kwin = true;
        }
        match interface.as_str() {
            // The first output: the sign-in screen is on it (one per greeter).
            "wl_output" if state.output.is_none() => {
                state.output = Some(registry.bind(name, version.min(4), qh, ()));
            }
            "zxdg_output_manager_v1" => {
                state.xdg_manager = Some(registry.bind(name, version.min(3), qh, ()));
            }
            "zkde_screencast_unstable_v1" => {
                state.screencast = Some(registry.bind(name, version.min(5), qh, ()));
            }
            "org_kde_kwin_fake_input" => {
                let version = version.min(6);
                state.fake = Some((registry.bind(name, version, qh, ()), version));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Geometry { x, y, .. } => state.position = (x, y),
            wl_output::Event::Mode { width, height, .. } => state.mode = (width, height),
            wl_output::Event::Scale { factor } => state.scale = factor,
            _ => {}
        }
    }
}

impl Dispatch<XdgOutputManager, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgOutputManager,
        _: <XdgOutputManager as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgOutput, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgOutput,
        event: xdg_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_output::Event::LogicalPosition { x, y } => state.logical_position = Some((x, y)),
            xdg_output::Event::LogicalSize { width, height } => state.logical_size = Some((width, height)),
            _ => {}
        }
    }
}

impl Dispatch<Screencast, ()> for State {
    fn event(
        _: &mut Self,
        _: &Screencast,
        _: <Screencast as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<Stream, ()> for State {
    fn event(
        state: &mut Self,
        _: &Stream,
        event: stream::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            stream::Event::Created { node } => state.node = Some(node),
            stream::Event::Failed { error } => state.failed = Some(error),
            stream::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<FakeInput, ()> for State {
    fn event(
        _: &mut Self,
        _: &FakeInput,
        _: <FakeInput as wayland_client::Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// A system account: the greeter's (`sddm` and the like), never a person's.
fn system_user() -> bool {
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    uid != 0 && uid < 1000
}

/// How long KWin may take to answer a round trip.
const ROUNDTRIP: Duration = Duration::from_secs(5);

impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for State {
    fn event(
        _: &mut Self,
        _: &wl_callback::WlCallback,
        event: wl_callback::Event,
        done: &Arc<AtomicBool>,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            done.store(true, Ordering::Relaxed);
        }
    }
}

/// As `EventQueue::roundtrip`, which waits forever for a compositor that hangs.
fn roundtrip(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    limit: Duration,
) -> Result<()> {
    let deadline = Instant::now() + limit;
    let done = Arc::new(AtomicBool::new(false));
    let _callback = conn.display().sync(&queue.handle(), done.clone());
    loop {
        queue.dispatch_pending(state)?;
        if done.load(Ordering::Relaxed) {
            return Ok(());
        }
        queue.flush()?;
        // None: events came meanwhile, to dispatch first.
        let Some(read) = queue.prepare_read() else { continue };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            bail!("no answer from KWin");
        }
        let mut fd = libc::pollfd { fd: read.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one pollfd, its descriptor open while `read` lives.
        let ready = unsafe { libc::poll(&mut fd, 1, left.as_millis().clamp(1, i32::MAX as u128) as i32) };
        if ready < 0 {
            let e = std::io::Error::last_os_error();
            if e.kind() != std::io::ErrorKind::Interrupted {
                return Err(e).context("Wayland socket");
            }
        }
        if ready > 0
            && let Err(e) = read.read()
            && !matches!(&e, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
        {
            return Err(e).context("Wayland connection");
        }
    }
}

struct Opened {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    _stream: Stream,
    screen: Screen,
}

fn open() -> Result<Opened> {
    if !system_user() {
        bail!("KWin's remote control protocols only for the sign-in screen");
    }
    std::env::var_os("WAYLAND_DISPLAY").context("not a Wayland session")?;
    // KWin reads the KDE service cache with its authorisation a few seconds after
    // the system service rebuilt it (at the start of the greeter's agent), and
    // decides for each connection when it is made: a new one until then.
    let deadline = Instant::now() + Duration::from_secs(15);
    let (conn, mut queue, mut state, screencast) = loop {
        let conn = Connection::connect_to_env().context("Wayland connection")?;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        let mut state = State { scale: 1, ..Default::default() };
        // Globals, then the output's properties.
        roundtrip(&conn, &mut queue, &mut state, ROUNDTRIP)?;
        roundtrip(&conn, &mut queue, &mut state, ROUNDTRIP)?;
        if let (Some(screencast), Some(_)) = (state.screencast.clone(), &state.fake) {
            break (conn, queue, state, screencast);
        }
        if !state.kwin {
            bail!("the compositor is not KWin");
        }
        if Instant::now() > deadline {
            bail!(
                "KWin's screen cast and fake input protocols not offered (not KWin, or the program is not authorised)"
            );
        }
        std::thread::sleep(Duration::from_secs(1));
    };
    let qh = queue.handle();
    let output = state.output.clone().context("no screen")?;
    // The logical size and position of the output, as fake_input's absolute
    // positions use them (683x512 for 1024x768 at scale 1.5).
    let xdg_output = state.xdg_manager.as_ref().map(|manager| manager.get_xdg_output(&output, &qh, ()));
    if xdg_output.is_some() {
        roundtrip(&conn, &mut queue, &mut state, ROUNDTRIP)?;
    }
    let metadata = crate::cursor::wanted();
    crate::cursor::set_active(metadata);
    let stream = screencast.stream_output(
        &output,
        if metadata { POINTER_METADATA } else { POINTER_EMBEDDED },
        &qh,
        (),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while state.node.is_none() && state.failed.is_none() && !state.closed {
        if Instant::now() > deadline {
            bail!("no screen stream from KWin");
        }
        roundtrip(&conn, &mut queue, &mut state, ROUNDTRIP)?;
        std::thread::sleep(Duration::from_millis(20));
    }
    if let Some(error) = &state.failed {
        bail!("KWin's screen stream failed: {error}");
    }
    let node_id = state.node.context("KWin closed the screen stream")?;
    if let Some(xdg_output) = xdg_output {
        xdg_output.destroy();
    }
    let scale = state.scale.max(1);
    let (left, top) = state.logical_position.unwrap_or(state.position);
    let (width, height) = state.logical_size.unwrap_or((state.mode.0 / scale, state.mode.1 / scale));
    let screen = Screen { node_id, left, top, width: width.max(0) as u32, height: height.max(0) as u32 };
    if let Some((fake, _)) = &state.fake {
        fake.authenticate("NuviraHub".into(), "Remote control of the sign-in screen".into());
        // SDDM's Breeze theme hides the sign-in form after a while with no input,
        // leaving the wallpaper: a nudge of the pointer brings it back for the viewer.
        fake.pointer_motion(1.0, 0.0);
        fake.pointer_motion(-1.0, 0.0);
    }
    conn.flush()?;
    info!(?screen, "KWin remote control of the sign-in screen started");
    Ok(Opened { conn, queue, state, _stream: stream, screen })
}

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
        let Opened { conn, mut queue, mut state, _stream, screen } = match open() {
            Ok(opened) => opened,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let wayland = match conn.backend().poll_fd().try_clone_to_owned().map_err(anyhow::Error::from).and_then(
            // SAFETY: an OwnedFd, owned by the AsyncFd for its whole life.
            |fd: OwnedFd| unsafe { AsyncFd::register(fd) }.map_err(|e| anyhow!("Wayland socket: {e}")),
        ) {
            Ok(fd) => fd,
            Err(e) => {
                let _ = ready.send(Err(e));
                return;
            }
        };
        let _ = ready.send(Ok(vec![screen]));
        let Some((fake, version)) = state.fake.clone() else { return };
        loop {
            tokio::select! {
                cmd = cmds.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        Cmd::PipeWire(reply) => {
                            let _ = reply.send(crate::mutter::pipewire_socket());
                            continue;
                        }
                        // KWin wants positions in the whole desktop's logical space.
                        // One screen at the sign-in screen: the greeter's.
                        Cmd::Motion(_, x, y) => {
                            fake.pointer_motion_absolute(
                                (x + f64::from(screen.left)).round(),
                                (y + f64::from(screen.top)).round(),
                            );
                        }
                        Cmd::Button(button, down) => fake.button(button as u32, u32::from(down)),
                        Cmd::Wheel(axis, steps) => {
                            let axis = if matches!(axis, WheelAxis::Horizontal) { AXIS_HORIZONTAL } else { AXIS_VERTICAL };
                            fake.axis(axis, f64::from(steps) * NOTCH);
                        }
                        Cmd::Scroll(dx, dy) => {
                            if dx != 0.0 {
                                fake.axis(AXIS_HORIZONTAL, dx);
                            }
                            if dy != 0.0 {
                                fake.axis(AXIS_VERTICAL, dy);
                            }
                        }
                        // keyboard_key since version 4.
                        Cmd::Key(keycode, down) if version >= 4 => fake.keyboard_key(keycode as u32, u32::from(down)),
                        Cmd::Key(..) => {}
                        // fake_input has no keysyms: text is left out on this sign-in screen.
                        Cmd::Keysym(..) => {}
                    }
                    if let Err(e) = conn.flush() {
                        warn!("KWin input: {e}");
                        break;
                    }
                }
                guard = wayland.readable() => {
                    let Ok(mut guard) = guard else { break };
                    if let Some(read) = queue.prepare_read()
                        && let Err(e) = read.read()
                        && !matches!(&e, WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
                    {
                        warn!("KWin connection: {e}");
                        break;
                    }
                    guard.clear_ready();
                    if let Err(e) = queue.dispatch_pending(&mut state) {
                        warn!("KWin connection: {e}");
                        break;
                    }
                    if state.closed {
                        info!("KWin closed the screen stream");
                        break;
                    }
                }
            }
        }
        open_flag.store(false, Ordering::Relaxed);
        _stream.close();
        if version >= 5 {
            fake.destroy();
        }
        let _ = conn.flush();
        info!("KWin remote control of the sign-in screen closed");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_compositor_that_hangs_is_given_up() {
        // The other end of the socket: open, and nobody answers.
        let (ours, _compositor) = std::os::unix::net::UnixStream::pair().unwrap();
        let conn = Connection::from_socket(ours).unwrap();
        let mut queue = conn.new_event_queue();
        let started = Instant::now();
        let e = roundtrip(&conn, &mut queue, &mut State::default(), Duration::from_millis(100)).unwrap_err();
        assert!(e.to_string().contains("no answer from KWin"), "{e:#}");
        assert!(
            started.elapsed() >= Duration::from_millis(100) && started.elapsed() < Duration::from_secs(3)
        );
    }
}
