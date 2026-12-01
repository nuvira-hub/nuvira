//! Counters of the session in progress (one at a time), for the report to the server.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub static FILES_IN: AtomicU32 = AtomicU32::new(0);
pub static FILES_OUT: AtomicU32 = AtomicU32::new(0);
pub static BYTES_IN: AtomicU64 = AtomicU64::new(0);
pub static BYTES_OUT: AtomicU64 = AtomicU64::new(0);

pub fn reset() {
    for c in [&FILES_IN, &FILES_OUT] {
        c.store(0, Ordering::Relaxed);
    }
    for c in [&BYTES_IN, &BYTES_OUT] {
        c.store(0, Ordering::Relaxed);
    }
}

pub fn file_in(bytes: u64) {
    FILES_IN.fetch_add(1, Ordering::Relaxed);
    BYTES_IN.fetch_add(bytes, Ordering::Relaxed);
}

pub fn file_out(bytes: u64) {
    FILES_OUT.fetch_add(1, Ordering::Relaxed);
    BYTES_OUT.fetch_add(bytes, Ordering::Relaxed);
}

/// What the session in progress used besides the screen (system tools, S2), for
/// its report: kept by the agent's context, reset when a session is claimed.
#[derive(Default)]
pub struct Usage {
    no_screen: AtomicBool,
    terminal: AtomicBool,
    tunnels: AtomicU32,
    processes_ended: AtomicU32,
    services_changed: AtomicU32,
    /// The remote camera was shown (S5).
    camera: AtomicBool,
    /// Saved credentials typed (S6).
    credentials: AtomicU32,
}

/// [`Usage`] at one moment.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UsageNow {
    pub no_screen: bool,
    pub terminal: bool,
    pub tunnels: u32,
    pub processes_ended: u32,
    pub services_changed: u32,
    pub camera: bool,
    pub credentials: u32,
}

impl Usage {
    pub fn reset(&self) {
        self.no_screen.store(false, Ordering::Relaxed);
        self.terminal.store(false, Ordering::Relaxed);
        self.camera.store(false, Ordering::Relaxed);
        for c in [&self.tunnels, &self.processes_ended, &self.services_changed, &self.credentials] {
            c.store(0, Ordering::Relaxed);
        }
    }

    pub fn now(&self) -> UsageNow {
        UsageNow {
            no_screen: self.no_screen.load(Ordering::Relaxed),
            terminal: self.terminal.load(Ordering::Relaxed),
            tunnels: self.tunnels.load(Ordering::Relaxed),
            processes_ended: self.processes_ended.load(Ordering::Relaxed),
            services_changed: self.services_changed.load(Ordering::Relaxed),
            camera: self.camera.load(Ordering::Relaxed),
            credentials: self.credentials.load(Ordering::Relaxed),
        }
    }

    pub fn no_screen(&self) {
        self.no_screen.store(true, Ordering::Relaxed);
    }

    pub fn terminal_opened(&self) {
        self.terminal.store(true, Ordering::Relaxed);
    }

    pub fn tunnel_opened(&self) {
        self.tunnels.fetch_add(1, Ordering::Relaxed);
    }

    pub fn process_ended(&self) {
        self.processes_ended.fetch_add(1, Ordering::Relaxed);
    }

    pub fn service_changed(&self) {
        self.services_changed.fetch_add(1, Ordering::Relaxed);
    }

    pub fn camera_shown(&self) {
        self.camera.store(true, Ordering::Relaxed);
    }

    pub fn credential_typed(&self) {
        self.credentials.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_counts_and_resets() {
        let usage = Usage::default();
        assert_eq!(usage.now(), UsageNow::default());
        usage.no_screen();
        usage.terminal_opened();
        usage.terminal_opened();
        usage.tunnel_opened();
        usage.tunnel_opened();
        usage.process_ended();
        usage.service_changed();
        usage.service_changed();
        usage.service_changed();
        usage.camera_shown();
        usage.credential_typed();
        usage.credential_typed();
        let now = UsageNow {
            no_screen: true,
            terminal: true,
            tunnels: 2,
            processes_ended: 1,
            services_changed: 3,
            camera: true,
            credentials: 2,
        };
        assert_eq!(usage.now(), now);
        usage.reset();
        assert_eq!(usage.now(), UsageNow::default());
    }
}
