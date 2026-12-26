//! What the person at the PC switches off (and back on) during a session, from the
//! strip of the app ([`crate::AgentCommand::Switch`]).
//!
//! Only what the session has can be switched: the server's rules, the limits of the
//! session (permissions of the technician's account) and the settings of this
//! computer come first, and nothing they do not allow becomes available here.
//! Switching something off stops it at once: keyboard and mouse are released, open
//! terminals, tunnels, file transfers, system tools and the camera's view end,
//! a saved credential being typed stops.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use tokio::sync::watch;

pub const INPUT: u16 = 1;
pub const CLIPBOARD: u16 = 2;
pub const FILES: u16 = 4;
pub const TERMINAL: u16 = 8;
pub const TUNNEL: u16 = 16;
pub const PRINT: u16 = 32;
pub const RESOLUTION: u16 = 64;
pub const AUDIO: u16 = 128;
/// System tools: processes, services, logs (`StreamOpen.system`).
pub const SYSTEM: u16 = 256;
/// Remote camera (`StreamOpen.camera`; the person is still asked at every view).
pub const CAMERA: u16 = 512;
/// Saved credentials (S6, typed by the agent into the sign-in or UAC field).
pub const CREDENTIALS: u16 = 1024;

/// Keyboard and mouse held back for a moment by the agent itself, not switched off
/// by the person ([`Switches::hold_input`]): [`INPUT`] then reads as off, the
/// masks given out never have it.
const HELD: u16 = 1 << 15;

/// The switches with their names (in the app's commands and in `Permissions`).
pub const ALL: [(u16, &str); 11] = [
    (INPUT, "input"),
    (CLIPBOARD, "clipboard"),
    (FILES, "files"),
    (TERMINAL, "terminal"),
    (TUNNEL, "tunnel"),
    (PRINT, "print"),
    (RESOLUTION, "resolution"),
    (AUDIO, "audio"),
    (SYSTEM, "system"),
    (CAMERA, "camera"),
    (CREDENTIALS, "credentials"),
];

pub fn bit(name: &str) -> Option<u16> {
    ALL.iter().find(|(_, n)| *n == name).map(|(b, _)| *b)
}

pub fn names(mask: u16) -> Vec<String> {
    ALL.iter().filter(|(b, _)| mask & b != 0).map(|(_, n)| n.to_string()).collect()
}

/// Switches of a session: what it offers, and what is off now (bits).
pub struct Switches {
    offered: AtomicU16,
    tx: watch::Sender<u16>,
}

impl Switches {
    pub fn offered(&self) -> u16 {
        self.offered.load(Ordering::Relaxed)
    }

    /// What the session has (set once it knows, after the hello).
    pub fn set_offered(&self, offered: u16) {
        self.offered.store(offered, Ordering::Relaxed);
    }

    /// What the access profile does not allow: off for the whole session, also
    /// what it does not offer now (allowed on this computer later, it would
    /// otherwise become available). [`Switches::set`] cannot bring them back
    /// once they are no longer offered.
    pub fn forbid(&self, bits: u16) {
        self.offered.fetch_and(!bits, Ordering::Relaxed);
        self.tx.send_if_modified(|off| std::mem::replace(off, *off | bits) & bits != bits);
    }

    /// Holds the remote keyboard and mouse back, or lets them go on: while the
    /// person answers a question the technician must not answer (`elevate`).
    pub fn hold_input(&self, hold: bool) {
        self.tx.send_if_modified(|off| {
            let new = if hold { *off | HELD } else { *off & !HELD };
            std::mem::replace(off, new) != new
        });
    }

    /// Sets one switch; false if the session does not offer it.
    pub fn set(&self, bit: u16, on: bool) -> bool {
        if self.offered() & bit == 0 {
            return false;
        }
        self.tx.send_if_modified(|off| {
            let new = if on { *off & !bit } else { *off | bit };
            std::mem::replace(off, new) != new
        });
        true
    }
}

fn bit_is_on(mask: u16, bit: u16) -> bool {
    mask & bit == 0 && (bit & INPUT == 0 || mask & HELD == 0)
}

/// What the session reads: whether a switch is on, and when one goes off.
#[derive(Clone)]
pub struct Off(watch::Receiver<u16>);

/// A new set of switches (all on); the session keeps `Switches` alive as long as it runs.
pub fn channel() -> (Arc<Switches>, Off) {
    let (tx, rx) = watch::channel(0);
    (Arc::new(Switches { offered: AtomicU16::new(0), tx }), Off(rx))
}

impl Off {
    pub fn is_on(&self, bit: u16) -> bool {
        bit_is_on(*self.0.borrow(), bit)
    }

    /// The bits off now.
    pub fn mask(&self) -> u16 {
        *self.0.borrow() & !HELD
    }

    /// Ends when the switch goes off (never, if it stays on).
    pub async fn switched_off(&self, bit: u16) {
        let mut rx = self.0.clone();
        if rx.wait_for(|off| !bit_is_on(*off, bit)).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Ends at the next change, with the new bits (never, once the switches are gone).
    pub async fn changed(&mut self) -> u16 {
        if self.0.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
        *self.0.borrow_and_update() & !HELD
    }
}

/// Runs `fut` until the switch goes off: `None` if it was stopped that way.
pub async fn until_off<F: Future>(off: Off, bit: u16, fut: F) -> Option<F::Output> {
    tokio::select! {
        out = fut => Some(out),
        () = off.switched_off(bit) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a profile does not allow stays off, also what was not offered when
    /// the session started.
    #[test]
    fn forbidden_stays_off() {
        let (switches, off) = channel();
        switches.set_offered(INPUT | FILES);
        switches.forbid(FILES | TERMINAL);
        assert!(off.is_on(INPUT) && !off.is_on(FILES) && !off.is_on(TERMINAL));
        assert!(!switches.set(FILES, true) && !switches.set(TERMINAL, true));
        assert_eq!(off.mask(), FILES | TERMINAL);
        assert!(switches.set(INPUT, false), "the person still switches the rest");
    }

    /// Held back, the keyboard is off without looking switched off; the person's
    /// switch stays as it was.
    #[tokio::test]
    async fn input_held_back() {
        let (switches, mut off) = channel();
        switches.set_offered(INPUT | FILES);
        switches.hold_input(true);
        assert_eq!(off.changed().await, 0, "nothing the person switched off");
        assert!(!off.is_on(INPUT) && off.is_on(FILES));
        assert!(until_off(off.clone(), INPUT, std::future::pending::<()>()).await.is_none());
        assert_eq!(off.mask(), 0);
        assert!(switches.set(INPUT, false));
        switches.hold_input(false);
        assert!(!off.is_on(INPUT), "still switched off by the person");
        assert!(switches.set(INPUT, true));
        assert!(off.is_on(INPUT));
    }

    #[tokio::test]
    async fn switches() {
        let (switches, mut off) = channel();
        switches.set_offered(INPUT | FILES);
        assert!(off.is_on(INPUT) && off.is_on(TERMINAL));
        assert!(!switches.set(TERMINAL, false), "a switch the session does not offer");
        assert!(switches.set(FILES, false));
        assert_eq!(off.changed().await, FILES);
        assert!(!off.is_on(FILES) && off.is_on(INPUT));
        let stopped = until_off(off.clone(), FILES, std::future::pending::<()>()).await;
        assert!(stopped.is_none());
        switches.set(FILES, true);
        assert_eq!(off.changed().await, 0);
        assert_eq!(until_off(off.clone(), FILES, async { 7 }).await, Some(7));
        assert_eq!(names(INPUT | PRINT), ["input", "print"]);
        assert_eq!(bit("tunnel"), Some(TUNNEL));
        // The ninth switch, past the eight bits of the first version.
        assert_eq!(bit("system"), Some(SYSTEM));
        assert_eq!(names(SYSTEM | INPUT), ["input", "system"]);
        switches.set_offered(INPUT | SYSTEM);
        assert!(switches.set(SYSTEM, false));
        assert_eq!(off.changed().await, SYSTEM);
        assert!(!off.is_on(SYSTEM) && off.is_on(INPUT));
        // The tenth: the camera.
        assert_eq!(bit("camera"), Some(CAMERA));
        assert_eq!(names(CAMERA | SYSTEM), ["system", "camera"]);
        switches.set_offered(INPUT | CAMERA);
        assert!(!switches.set(SYSTEM, true), "not offered any more");
        assert!(switches.set(CAMERA, false));
        assert_eq!(off.changed().await & CAMERA, CAMERA);
        assert!(!off.is_on(CAMERA));
        // The eleventh: saved credentials.
        assert_eq!(bit("credentials"), Some(CREDENTIALS));
        assert_eq!(names(CREDENTIALS | CAMERA), ["camera", "credentials"]);
        switches.set_offered(INPUT | CREDENTIALS);
        assert!(switches.set(CREDENTIALS, false));
        assert_eq!(off.changed().await & CREDENTIALS, CREDENTIALS);
        assert!(!off.is_on(CREDENTIALS) && off.is_on(INPUT));
    }
}
