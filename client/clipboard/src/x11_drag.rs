//! Linux X11: the files dragged at the pointer (A15 b, the agent's side).
//!
//! As on Windows: a window on top of everything under the pointer that takes
//! drags (XDND: `XdndAware`), a small move of the pointer (XTest) so that the
//! source of the drag in progress (Nautilus, Nemo, Dolphin, Thunar...) looks at
//! it, the dragged `text/uri-list` read from the source once it comes over the
//! window (`XdndPosition`), the window gone and Esc pressed to cancel the drag
//! there. Reading the selection without being the drag's target does not work
//! (Qt sources refuse it). Not on Wayland: there the agent says it cannot.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info};
use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConfigureWindowAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, StackMode, WindowClass,
};
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::wrapper::ConnectionExt as _;

/// Side of the probing window, in pixels, centred on the pointer.
const PROBE_SIZE: u16 = 64;
/// How long the probe waits for the drag in progress to come over its window.
pub const PROBE_WAIT: Duration = Duration::from_millis(700);
/// The XDND version spoken.
const XDND_VERSION: u32 = 5;
const MOTION_NOTIFY: u8 = 6;
const KEY_PRESS: u8 = 2;
const KEY_RELEASE: u8 = 3;
const XK_ESCAPE: u32 = 0xff1b;

/// An X11 session (no Wayland display): the probe can work.
pub fn available() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_some()
}

/// The files dragged at the pointer right now (none: nothing dragged, or not
/// files); when there are some, the drag there is cancelled (Esc).
pub fn probe() -> Result<Vec<PathBuf>> {
    let (conn, screen) = x11rb::connect(None).context("X11 display")?;
    let root = conn.setup().roots[screen].root;
    let atom = |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };
    let aware = atom(b"XdndAware")?;
    let enter = atom(b"XdndEnter")?;
    let position = atom(b"XdndPosition")?;
    let status = atom(b"XdndStatus")?;
    let leave = atom(b"XdndLeave")?;
    let selection = atom(b"XdndSelection")?;
    let uri_list = atom(b"text/uri-list")?;
    let property = atom(b"NUVIRA_DRAGGED")?;

    // An XDND source owns the selection while it drags: without an owner
    // nothing is dragged, and the answer comes at once rather than after the
    // whole wait (the viewer may hold its own drag selection until then).
    if conn.get_selection_owner(selection)?.reply()?.owner == x11rb::NONE {
        info!("drag probe done: no drag (XdndSelection has no owner)");
        return Ok(Vec::new());
    }
    let pointer = conn.query_pointer(root)?.reply()?;
    let (x, y) = (pointer.root_x, pointer.root_y);
    let window = conn.generate_id()?;
    let half = (PROBE_SIZE / 2) as i16;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        root,
        x - half,
        y - half,
        PROBE_SIZE,
        PROBE_SIZE,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        // No background: what is under it stays drawn (it is there for less than a second).
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixmap(x11rb::NONE)
            .event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    conn.change_property32(PropMode::REPLACE, window, aware, AtomEnum::ATOM, &[XDND_VERSION])?;
    conn.map_window(window)?;
    conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
    conn.flush()?;

    let start = Instant::now();
    let mut next_move = start;
    let mut step = 0i16;
    let mut source = None;
    let mut asked = false;
    let mut files = None;
    while start.elapsed() < PROBE_WAIT && files.is_none() {
        while let Some(event) = conn.poll_for_event()? {
            match event {
                Event::ClientMessage(ev) if ev.window == window && ev.type_ == enter => {
                    let data = ev.data.as_data32();
                    source = Some(data[0]);
                    debug!(source = data[0], "a drag came over the probe");
                }
                Event::ClientMessage(ev) if ev.window == window && ev.type_ == position => {
                    let data = ev.data.as_data32();
                    let from = data[0];
                    source = Some(from);
                    // Not taken here (the drop must not happen on this window).
                    let answer = ClientMessageEvent::new(32, from, status, [window, 0, 0, 0, 0]);
                    conn.send_event(false, from, EventMask::NO_EVENT, answer)?;
                    if !asked {
                        // XDND 1 and later: the time of XdndPosition.
                        let time = data[3];
                        conn.convert_selection(window, selection, uri_list, property, time)?;
                        asked = true;
                    }
                    conn.flush()?;
                }
                Event::SelectionNotify(ev) if ev.requestor == window => {
                    if ev.property == x11rb::NONE {
                        debug!("the drag has no list of files");
                        files = Some(Vec::new());
                    } else {
                        let reply = conn
                            .get_property(true, window, property, AtomEnum::ANY, 0, u32::MAX / 4)?
                            .reply()?;
                        files = Some(crate::drag::parse_uri_list(&String::from_utf8_lossy(&reply.value)));
                    }
                }
                _ => {}
            }
        }
        if files.is_some() {
            break;
        }
        // The source looks at the window under the pointer only when it moves.
        if Instant::now() >= next_move {
            let dx = step % 2;
            conn.xtest_fake_input(MOTION_NOTIFY, 0, x11rb::CURRENT_TIME, root, x + dx, y, 0)?;
            conn.flush()?;
            step += 1;
            next_move = Instant::now() + Duration::from_millis(40);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    conn.xtest_fake_input(MOTION_NOTIFY, 0, x11rb::CURRENT_TIME, root, x, y, 0)?;
    // One line per probe: how soon the drag came over the window, or the whole
    // wait without one (a source slow to start vs. no drag of files at all).
    info!(
        ms = start.elapsed().as_millis() as u64,
        moves = step,
        over = source.is_some(),
        asked,
        files = files.as_ref().map_or(0, Vec::len),
        "drag probe done"
    );
    if let Some(from) = source {
        let bye = ClientMessageEvent::new(32, from, leave, [window, 0, 0, 0, 0]);
        conn.send_event(false, from, EventMask::NO_EVENT, bye)?;
    }
    conn.destroy_window(window)?;
    conn.flush()?;
    let files = files.unwrap_or_default();
    if !files.is_empty() {
        // The drag goes on in the viewer: cancelled here, nothing is dropped.
        if let Some(escape) = keycode(&conn, XK_ESCAPE)? {
            conn.xtest_fake_input(KEY_PRESS, escape, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
            conn.xtest_fake_input(KEY_RELEASE, escape, x11rb::CURRENT_TIME, root, 0, 0, 0)?;
            conn.flush()?;
        }
        info!(files = files.len(), "files dragged on this desktop: the drag goes to the viewer");
    } else {
        debug!(over = source.is_some(), "nothing dragged here (or not files)");
    }
    conn.sync()?;
    Ok(files)
}

/// The keycode of `keysym` in the keyboard map, if any.
pub(crate) fn keycode(conn: &impl Connection, keysym: u32) -> Result<Option<u8>> {
    let setup = conn.setup();
    let (min, max) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(min, max - min + 1)?.reply()?;
    let per = map.keysyms_per_keycode.max(1) as usize;
    Ok(map.keysyms.chunks(per).position(|syms| syms.contains(&keysym)).map(|i| min + i as u8))
}
