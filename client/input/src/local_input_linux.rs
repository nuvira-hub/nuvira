//! Linux: the local mouse and keyboard blocked by root, for privacy mode on
//! Wayland.
//!
//! On Wayland the compositor reads the input devices itself and no client can
//! hold them back (a GNOME Shell extension's event filter runs after Mutter has
//! given the events to the windows and run its shortcuts). Root can: an
//! `EVIOCGRAB` on a `/dev/input/event*` device makes the kernel deliver its
//! events only to the grabbing descriptor, so the compositor, and logind,
//! receive nothing from it. The technician's input is not affected: the
//! compositor's remote desktop devices (Mutter's, through the portal) are
//! virtual, with no `/dev/input` node.
//!
//! The root side ([`serve`]) runs in the sign-in screen's system service
//! (`nuvira service signin-run`), so it is there whenever unattended access
//! was installed with the administrator password. It listens on [`SOCKET`]:
//! a client writes `block`, gets `ok <devices>` or `error <text>`, and the
//! devices stay grabbed as long as its connection is open. Closing it, or the
//! client dying, releases them: the grabbing descriptors are closed and the
//! kernel drops the grab with them. Only the user of the active session of
//! `seat0` may ask (`SO_PEERCRED`): the person at the computer, whose input
//! it is.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt as _;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

pub const SOCKET: &str = "/run/nuvira-input.sock";
/// [`SOCKET`] for `unlink` in a signal handler (no allocation there).
pub const SOCKET_C: &std::ffi::CStr = c"/run/nuvira-input.sock";
/// How often the devices are looked at again (a mouse plugged in during privacy mode).
const RESCAN_EVERY: Duration = Duration::from_millis(500);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// Devices whose name starts so are NuviraHub's own (uinput) and stay free.
const OWN_DEVICE_PREFIX: &[u8] = b"NuviraHub";

// ioctl numbers of <linux/input.h>.
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;
const fn eviocgbit_ev(len: libc::c_ulong) -> libc::c_ulong {
    eviocgbit(0, len)
}
/// EVIOCGBIT(ev, len): the codes a device has for one event type.
const fn eviocgbit(ev: u32, len: libc::c_ulong) -> libc::c_ulong {
    // _IOC(_IOC_READ, 'E', 0x20 + ev, len)
    (2 << 30) | (len << 16) | ((b'E' as libc::c_ulong) << 8) | (0x20 + ev as libc::c_ulong)
}
const fn eviocgname(len: libc::c_ulong) -> libc::c_ulong {
    (2 << 30) | (len << 16) | ((b'E' as libc::c_ulong) << 8) | 0x06
}
/// EVIOCGKEY(len): the keys and buttons down now.
const fn eviocgkey(len: libc::c_ulong) -> libc::c_ulong {
    (2 << 30) | (len << 16) | ((b'E' as libc::c_ulong) << 8) | 0x18
}
const EV_KEY: u32 = 1;
const EV_REL: u32 = 2;
const EV_ABS: u32 = 3;
const KEY_A: usize = 30;
const KEY_Z: usize = 44;
const KEY_SPACE: usize = 57;
const BTN_LEFT: usize = 0x110;
const BTN_TOUCH: usize = 0x14a;
const REL_X: usize = 0;
const ABS_X: usize = 0;
const ABS_MT_POSITION_X: usize = 0x35;

/// The root side is there (the system part of unattended access is installed).
pub fn available() -> bool {
    Path::new(SOCKET).exists()
}

/// The local input is blocked as long as this value lives.
pub struct Block {
    stream: UnixStream,
    pub devices: usize,
}

impl Block {
    /// Holds the connection; `false` once root has closed it (its service stopped:
    /// the devices are free again).
    pub fn alive(&self) -> bool {
        // Root never writes after "ok": anything readable is the end of the connection.
        let mut b = [0u8; 16];
        match (&self.stream).read(&mut b) {
            Ok(0) => false,
            Ok(_) => true,
            Err(e) => e.kind() == std::io::ErrorKind::WouldBlock,
        }
    }
}

/// How long the local input may stay free while privacy mode is on: root's service
/// started again (an update, a crash: systemd waits 5 s) takes it back in time.
const LOST_LIMIT: Duration = Duration::from_secs(15);

/// The block of a privacy process, asked for again when root's service lost it.
pub struct Kept {
    block: Option<Block>,
    lost: Option<Instant>,
}

impl Kept {
    pub fn new(block: Block) -> Self {
        Self { block: Some(block), lost: None }
    }

    pub fn devices(&self) -> usize {
        self.block.as_ref().map_or(0, |b| b.devices)
    }

    /// Called again and again: blocks the input again if it is free. False once it
    /// could not be for [`LOST_LIMIT`]: privacy mode must not look on any more.
    pub fn keep(&mut self) -> bool {
        self.keep_with(block, LOST_LIMIT)
    }

    fn keep_with(&mut self, again: impl FnOnce() -> Result<Block>, limit: Duration) -> bool {
        if self.block.as_ref().is_some_and(Block::alive) {
            return true;
        }
        self.block = None;
        match again() {
            Ok(b) => {
                eprintln!("privacy: local input blocked again ({} devices)", b.devices);
                (self.block, self.lost) = (Some(b), None);
                true
            }
            Err(e) => {
                eprintln!("privacy: local input not blocked: {e:#}");
                self.lost.get_or_insert_with(Instant::now).elapsed() < limit
            }
        }
    }
}

/// Asks root to block the local input.
pub fn block() -> Result<Block> {
    let mut stream = UnixStream::connect(SOCKET).context("@agent.privacy_needs_system_linux")?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    // Refused before it was read, the request may fail to go: the answer says why.
    let _ = stream.write_all(b"block\n");
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).context("no answer from the system service")?;
    let line = line.trim();
    if let Some(n) = line.strip_prefix("ok ") {
        stream.set_read_timeout(None)?;
        stream.set_nonblocking(true)?;
        return Ok(Block { stream, devices: n.parse().unwrap_or(0) });
    }
    bail!("{}", line.strip_prefix("error ").unwrap_or("@agent.privacy_failed"));
}

/// Root: removes [`SOCKET`] when the service that serves it stops or is removed:
/// left there, the agent took privacy mode for available (`available`) until the
/// next restart (seen after `dnf remove nuvira` on Fedora 45 KDE, 2026-12-02). Only
/// a socket: a link or any other file in its place stays.
pub fn remove_socket() {
    remove_socket_at(Path::new(SOCKET));
}

fn remove_socket_at(path: &Path) {
    use std::os::unix::fs::FileTypeExt as _;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
        && let Err(e) = std::fs::remove_file(path)
    {
        warn!("cannot remove {}: {e}", path.display());
    }
}

/// Root: serves [`SOCKET`] for ever. `allowed` says whether a user id may block
/// the local input now.
pub fn serve(allowed: impl Fn(u32) -> bool + Send + Sync + 'static) -> Result<()> {
    let _ = std::fs::remove_file(SOCKET);
    let listener = UnixListener::bind(SOCKET).with_context(|| SOCKET.to_string())?;
    // Everyone may connect; who may block is checked per connection.
    std::fs::set_permissions(SOCKET, std::os::unix::fs::PermissionsExt::from_mode(0o666))?;
    info!(socket = SOCKET, "local input blocking for privacy mode");
    let allowed = Arc::new(allowed);
    // One block at a time: a device can have a single grab.
    let busy = Arc::new(Mutex::new(()));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        // Each connection being served holds one.
        if Arc::strong_count(&busy) > MAX_CONNECTIONS {
            warn!("input block: too many connections");
            continue;
        }
        let allowed = allowed.clone();
        let busy = busy.clone();
        let _ = std::thread::Builder::new().name("input-block".into()).spawn(move || {
            if let Err(e) = serve_one(stream, &*allowed, &busy) {
                warn!("input block: {e:#}");
            }
        });
    }
    Ok(())
}

fn peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: SO_PEERCRED fills a ucred of the given size.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// Most connections served at a time (one is enough: the others are refused).
const MAX_CONNECTIONS: usize = 16;

/// Most bytes of a request.
const MAX_REQUEST: u64 = 64;

fn serve_one(mut stream: UnixStream, allowed: &dyn Fn(u32) -> bool, busy: &Mutex<()>) -> Result<()> {
    // First of all: anyone can connect, and nothing is read from the others.
    let Some(uid) = peer_uid(&stream).filter(|&uid| allowed(uid)) else {
        let _ = stream.write_all(b"error @agent.privacy_not_active_user\n");
        bail!("refused: not the user of the active session");
    };
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    let mut line = String::new();
    BufReader::new((&stream).take(MAX_REQUEST)).read_line(&mut line)?;
    if line.trim() != "block" {
        bail!("unknown request {:?}", line.trim());
    }
    let Ok(_guard) = busy.try_lock() else {
        let _ = stream.write_all(b"error @agent.privacy_failed\n");
        bail!("refused: already blocked for another connection");
    };
    let mut grabbed = Grabbed::default();
    grabbed.scan();
    stream.write_all(format!("ok {}\n", grabbed.devices.len()).as_bytes())?;
    info!(uid, devices = ?grabbed.names(), "local input blocked");
    stream.set_read_timeout(None)?;
    loop {
        let mut fd = libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one valid pollfd.
        let n = unsafe { libc::poll(&mut fd, 1, RESCAN_EVERY.as_millis() as i32) };
        if n > 0 {
            let mut b = [0u8; 64];
            match stream.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        if !allowed(uid) {
            // Another person at the computer now (user switching): theirs is free.
            warn!(uid, "the active session changed: local input released");
            break;
        }
        grabbed.scan();
    }
    let names = grabbed.names();
    drop(grabbed);
    info!(uid, devices = ?names, "local input released");
    Ok(())
}

/// Grabbed devices by path; dropping it closes them, which ends the grabs.
#[derive(Default)]
struct Grabbed {
    devices: Vec<(String, String, OwnedFd)>,
}

impl Grabbed {
    fn names(&self) -> Vec<String> {
        self.devices.iter().map(|(p, n, _)| format!("{p} {n}")).collect()
    }

    /// Grabs the input devices not grabbed yet; forgets those unplugged.
    fn scan(&mut self) {
        // A device back at once has the same path but needs a new grab.
        self.devices.retain(|(path, _, fd)| Path::new(path).exists() && !unplugged(fd));
        let Ok(dir) = std::fs::read_dir("/dev/input") else { return };
        for entry in dir.flatten() {
            let path = entry.path();
            let Some(text) = path.to_str().map(str::to_owned) else { continue };
            if !path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("event")) {
                continue;
            }
            if self.devices.iter().any(|(p, _, _)| *p == text) {
                continue;
            }
            match grab(&path) {
                Ok(Some((name, fd))) => self.devices.push((text, name, fd)),
                Ok(None) => {}
                Err(e) => warn!(device = text, "not blocked: {e:#}"),
            }
        }
    }
}

/// The device of an open descriptor is gone.
fn unplugged(fd: &OwnedFd) -> bool {
    let mut fd = libc::pollfd { fd: fd.as_raw_fd(), events: 0, revents: 0 };
    // SAFETY: one valid pollfd, no wait.
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR) != 0
}

/// Lets go of the keys and buttons held as the device was grabbed: the compositor
/// does not see their release any more, and they stayed down for the technician.
/// Only a device not grabbed passes on what is written to it, so the grab is given
/// back for a moment; a few times, for a key pressed right then.
fn release_held(fd: &OwnedFd) -> std::io::Result<()> {
    for _ in 0..3 {
        let mut keys = [0u8; 96];
        // SAFETY: the kernel writes at most `len` bytes into `keys`.
        if unsafe { libc::ioctl(fd.as_raw_fd(), eviocgkey(keys.len() as libc::c_ulong), keys.as_mut_ptr()) } < 0 {
            break;
        }
        let held = held_codes(&keys);
        if held.is_empty() {
            break;
        }
        set_grab(fd, false)?;
        for code in held {
            write_event(fd, EV_KEY as u16, code);
        }
        write_event(fd, 0, 0); // SYN_REPORT
        set_grab(fd, true)?;
    }
    Ok(())
}

/// The keys and buttons down in a device's key bits. Not a finger or a pen on a
/// touchpad or screen (0x140-0x14f): that is more than its key.
fn held_codes(keys: &[u8]) -> Vec<u16> {
    (0..keys.len() * 8)
        .filter(|c| keys[c / 8] & (1 << (c % 8)) != 0 && !(0x140..0x150).contains(c))
        .map(|c| c as u16)
        .collect()
}

/// Writes an event of value 0 to the device, as if it came from it.
fn write_event(fd: &OwnedFd, kind: u16, code: u16) {
    // SAFETY: an input_event is plain integers; the kernel sets its time.
    let mut event: libc::input_event = unsafe { std::mem::zeroed() };
    event.type_ = kind;
    event.code = code;
    let size = size_of::<libc::input_event>();
    // SAFETY: `event` lives through the call and is `size` bytes long.
    if unsafe { libc::write(fd.as_raw_fd(), (&raw const event).cast(), size) } < 0 {
        warn!("held key not released: {}", std::io::Error::last_os_error());
    }
}

fn set_grab(fd: &OwnedFd, on: bool) -> std::io::Result<()> {
    // SAFETY: EVIOCGRAB takes an int.
    if unsafe { libc::ioctl(fd.as_raw_fd(), EVIOCGRAB, libc::c_int::from(on)) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Opens and grabs a keyboard, mouse, touchpad or touch screen; `None` for other
/// devices and for NuviraHub's own. Power and sleep buttons, brightness keys
/// ("Video Bus"), a laptop's hotkeys and the lid stay free: the person at the
/// computer can still turn it off (on a laptop of 2026-11-12 the power button
/// was blocked with the rest).
fn grab(path: &Path) -> Result<Option<(String, OwnedFd)>> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    // Writing only releases the keys held (`release_held`): blocked also without.
    let file = options.clone().write(true).open(path).or_else(|_| options.open(path))?;
    let fd = OwnedFd::from(file);
    let mut bits = [0u8; 4];
    // SAFETY: the kernel writes at most `len` bytes into `bits`.
    if unsafe { libc::ioctl(fd.as_raw_fd(), eviocgbit_ev(4), bits.as_mut_ptr()) } < 0 {
        return Ok(None);
    }
    let types = u32::from_le_bytes(bits);
    if types & ((1 << EV_KEY) | (1 << EV_REL) | (1 << EV_ABS)) == 0 {
        return Ok(None);
    }
    let has = |ev: u32, codes: &[usize]| -> bool {
        if types & (1 << ev) == 0 {
            return false;
        }
        let mut map = [0u8; 96]; // KEY_MAX 0x2ff: 768 bits
        // SAFETY: the kernel writes at most `len` bytes into `map`.
        if unsafe { libc::ioctl(fd.as_raw_fd(), eviocgbit(ev, map.len() as libc::c_ulong), map.as_mut_ptr()) } < 0 {
            return false;
        }
        codes.iter().all(|&c| map[c / 8] & (1 << (c % 8)) != 0)
    };
    let keyboard = has(EV_KEY, &[KEY_A, KEY_Z, KEY_SPACE]);
    let pointer = has(EV_REL, &[REL_X]) || has(EV_KEY, &[BTN_LEFT]);
    let touch = has(EV_ABS, &[ABS_X]) || has(EV_ABS, &[ABS_MT_POSITION_X]) || has(EV_KEY, &[BTN_TOUCH]);
    if !(keyboard || pointer || touch) {
        return Ok(None);
    }
    let mut name = [0u8; 128];
    // SAFETY: as above.
    let len =
        unsafe { libc::ioctl(fd.as_raw_fd(), eviocgname(name.len() as libc::c_ulong), name.as_mut_ptr()) };
    let name = &name[..usize::try_from(len).unwrap_or(0).min(name.len())];
    let name = name.split(|&b| b == 0).next().unwrap_or_default();
    if name.starts_with(OWN_DEVICE_PREFIX) {
        return Ok(None);
    }
    set_grab(&fd, true).and_then(|()| release_held(&fd)).context("EVIOCGRAB")?;
    Ok(Some((String::from_utf8_lossy(name).into_owned(), fd)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_signal_handlers_path_is_the_socket() {
        assert_eq!(SOCKET_C.to_str().unwrap(), SOCKET);
    }

    /// Another user is answered without a byte of theirs being read.
    #[test]
    fn another_user_is_refused_before_reading() {
        let (server, client) = UnixStream::pair().unwrap();
        assert!(serve_one(server, &|_| false, &Mutex::new(())).is_err());
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();
        assert_eq!(line, "error @agent.privacy_not_active_user\n");
    }

    /// A line without an end is not kept in memory.
    #[test]
    fn a_long_request_is_cut() {
        let (server, mut client) = UnixStream::pair().unwrap();
        client.write_all(&[b'x'; 4096]).unwrap();
        let error = serve_one(server, &|_| true, &Mutex::new(())).unwrap_err().to_string();
        assert_eq!(error, format!("unknown request {:?}", "x".repeat(MAX_REQUEST as usize)));
    }

    /// A pipe whose other end closed looks as a device unplugged (POLLHUP).
    #[test]
    fn an_unplugged_device_is_seen_on_its_descriptor() {
        let (reader, writer) = std::io::pipe().unwrap();
        let reader = OwnedFd::from(reader);
        assert!(!unplugged(&reader));
        drop(writer);
        assert!(unplugged(&reader));
    }

    #[test]
    fn held_keys_without_touches() {
        let mut keys = [0u8; 96];
        for code in [29, BTN_LEFT, BTN_TOUCH] {
            keys[code / 8] |= 1 << (code % 8);
        }
        assert_eq!(held_codes(&keys), [29, BTN_LEFT as u16]);
    }

    /// Root's service gone: asked again, given up after a while; back: kept.
    #[test]
    fn a_lost_block_ends_privacy_after_a_while() {
        let block = || {
            let (ours, root) = UnixStream::pair().unwrap();
            ours.set_nonblocking(true).unwrap();
            (Block { stream: ours, devices: 1 }, root)
        };
        let gone = || -> Result<Block> { bail!("gone") };
        let (first, root) = block();
        let mut kept = Kept::new(first);
        assert!(kept.keep_with(gone, Duration::ZERO), "still blocked: nothing asked");
        drop(root);
        assert!(kept.keep_with(gone, Duration::from_secs(60)));
        let (second, root) = block();
        assert!(kept.keep_with(|| Ok(second), Duration::ZERO) && kept.lost.is_none());
        drop(root);
        assert!(!kept.keep_with(gone, Duration::ZERO));
    }

    #[test]
    fn only_a_socket_is_removed() {
        let dir = std::env::temp_dir().join(format!("nuvira-input-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let _ = std::fs::remove_file(&socket);
        // A socket whose service is gone (the listener dropped, the file left).
        drop(UnixListener::bind(&socket).unwrap());
        assert!(socket.exists());
        remove_socket_at(&socket);
        assert!(!socket.exists());
        // A link to a socket stays, and so does its target; a plain file stays.
        drop(UnixListener::bind(&socket).unwrap());
        let link = dir.join("link.sock");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&socket, &link).unwrap();
        remove_socket_at(&link);
        assert!(std::fs::symlink_metadata(&link).is_ok() && socket.exists());
        let file = dir.join("file");
        std::fs::write(&file, b"x").unwrap();
        remove_socket_at(&file);
        assert!(file.exists());
        // Nothing there: nothing happens.
        remove_socket_at(&dir.join("none"));
        for f in [&socket, &link, &file] {
            std::fs::remove_file(f).unwrap();
        }
        std::fs::remove_dir(&dir).unwrap();
    }
}
