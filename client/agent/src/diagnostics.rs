//! Diagnostics of the light RMM (NuviraHub Pro S3, crate nuvira-diagnostics)
//! in the inventory: the disks' health with every inventory, the slow ones
//! kept in a cache refreshed in the background (recent errors every hour,
//! pending updates every 4 hours, the installed software's hash every hour),
//! and the software list sent in parts after the inventory when the
//! connection has not had it yet.
//!
//! Nothing here waits in the signalling loop: the cache is filled by its own
//! task (each call in `spawn_blocking`), the first inventory goes without the
//! slow values and a second one follows as soon as the first round is done
//! (see [`changes`]).

use nuvira_proto::v1::{Inventory, RecentErrors, SoftwareInventory, SoftwareItem, Updates};
use prost::Message;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{debug, warn};

/// What the agent can do for the server's diagnostics (`Inventory.capabilities`).
pub const CAPABILITIES: [&str; 2] = ["diagnostics", "software"];

const ERRORS_EVERY: Duration = Duration::from_secs(3600);
const UPDATES_EVERY: Duration = Duration::from_secs(4 * 3600);
const SOFTWARE_EVERY: Duration = Duration::from_secs(3600);
/// How often the background task looks at what is due.
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// Largest encoded part of the software list (the server's limit is 64 KiB).
const PART_BYTES: usize = 48 * 1024;
/// Pause between two parts of the software list (the signalling's other
/// messages go in between).
pub const PART_PACE: Duration = Duration::from_millis(100);

/// Least time between an inventory and a follow-up one with new diagnostics:
/// the Pro server stores a changed inventory only 30 s after the previous one
/// (inventory module, minChanged).
pub const FOLLOWUP_GAP: Duration = Duration::from_secs(35);
/// The last `Updates` (carries `security_since` and `reboot_since` across
/// restarts), protobuf, in the agent's data folder: its program's own
/// (`error_reports::folder`), not the key's, which for a managed Linux or macOS
/// installation is a copy in `/run` that a restart wipes.
const UPDATES_FILE: &str = "updates.state";

/// The installed software as last listed.
#[derive(Debug, PartialEq)]
pub struct Software {
    pub hash: String,
    pub items: Vec<SoftwareItem>,
    pub truncated: bool,
}

/// The slow diagnostics as last computed (None: not yet).
#[derive(Debug, Default, Clone)]
pub struct Snapshot {
    pub updates: Option<Updates>,
    pub errors: Option<RecentErrors>,
    pub software: Option<Arc<Software>>,
}

struct Shared {
    snapshot: Mutex<Snapshot>,
    /// Bumped when the first round is done and when the software changes:
    /// an inventory is then sent at once.
    changed: tokio::sync::watch::Sender<u64>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();

/// Starts the background refresh once per process (with the folder where
/// [`UPDATES_FILE`] is kept, and `old`, the key's folder, where earlier
/// versions kept it); further calls just return a new receiver of its changes.
pub fn changes(dir: &Path, old: &Path) -> tokio::sync::watch::Receiver<u64> {
    let mut first = false;
    let shared = SHARED.get_or_init(|| {
        first = true;
        Shared { snapshot: Mutex::new(Snapshot::default()), changed: tokio::sync::watch::channel(0).0 }
    });
    let rx = shared.changed.subscribe();
    if first {
        tokio::spawn(refresh(state_path(dir, old)));
    }
    rx
}

/// The slow diagnostics now (empty before the refresh started).
pub fn snapshot() -> Snapshot {
    SHARED.get().map(|s| s.snapshot.lock().expect("diagnostics").clone()).unwrap_or_default()
}

/// A diagnostics call, off the async threads; a panic is "not known", as a
/// missing value (never an alarm).
async fn blocking<T: Send + 'static>(
    what: &'static str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let started = Instant::now();
    let r = tokio::task::spawn_blocking(move || std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)))
        .await
        .ok()
        .and_then(Result::ok);
    match &r {
        Some(_) => debug!(what, ms = started.elapsed().as_millis() as u64, "diagnostics computed"),
        None => warn!(what, "diagnostics failed"),
    }
    r
}

/// The disks' health for an inventory (cheap, but blocking: call it off the
/// async threads). A failure leaves the list empty.
pub fn disks() -> Vec<nuvira_proto::v1::DiskHealth> {
    std::panic::catch_unwind(nuvira_diagnostics::disks).unwrap_or_default()
}

/// When each slow value was last computed.
#[derive(Debug, Default)]
struct Schedule {
    errors: Option<Instant>,
    updates: Option<Instant>,
    software: Option<Instant>,
}

fn due(last: Option<Instant>, every: Duration, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= every)
}

/// [`UPDATES_FILE`] in `dir`, moved there from `old` if only that one has it.
fn state_path(dir: &Path, old: &Path) -> PathBuf {
    let path = dir.join(UPDATES_FILE);
    let old = old.join(UPDATES_FILE);
    if old != path && !path.exists() && old.exists() {
        let moved = std::fs::create_dir_all(dir).and_then(|()| std::fs::copy(&old, &path));
        match moved {
            Ok(_) => {
                let _ = std::fs::remove_file(&old);
            }
            Err(e) => debug!(error = %e, "updates state not moved"),
        }
    }
    path
}

async fn refresh(path: PathBuf) {
    let shared = SHARED.get().expect("started by changes");
    let mut previous = read_updates(&path);
    let mut schedule = Schedule::default();
    let mut first_round = true;
    loop {
        let now = Instant::now();
        let mut notify = false;
        if due(schedule.errors, ERRORS_EVERY, now) {
            schedule.errors = Some(now);
            if let Some(errors) = blocking("recent errors", nuvira_diagnostics::recent_errors).await {
                shared.snapshot.lock().expect("diagnostics").errors = Some(errors);
            }
        }
        if due(schedule.software, SOFTWARE_EVERY, now) {
            schedule.software = Some(now);
            let listed = blocking("software", || {
                let (items, truncated) = nuvira_diagnostics::software();
                Software { hash: nuvira_diagnostics::software_hash(&items), items, truncated }
            })
            .await;
            if let Some(software) = listed {
                let mut snap = shared.snapshot.lock().expect("diagnostics");
                if snap.software.as_ref().is_none_or(|s| s.hash != software.hash) {
                    debug!(count = software.items.len(), "installed software changed");
                    snap.software = Some(Arc::new(software));
                    notify = true;
                }
            }
        }
        if due(schedule.updates, UPDATES_EVERY, now) {
            schedule.updates = Some(now);
            let before = previous.clone();
            let unix = unix_now();
            if let Some(updates) =
                blocking("updates", move || nuvira_diagnostics::updates(before.as_ref(), unix)).await
            {
                write_updates(&path, &updates);
                previous = Some(updates.clone());
                shared.snapshot.lock().expect("diagnostics").updates = Some(updates);
            }
        }
        if notify || first_round {
            first_round = false;
            shared.changed.send_modify(|n| *n += 1);
        }
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn read_updates(path: &Path) -> Option<Updates> {
    Updates::decode(std::fs::read(path).ok()?.as_slice()).ok()
}

fn write_updates(path: &Path, updates: &Updates) {
    // Only what is carried forward: not the titles.
    let keep = Updates { titles: Vec::new(), ..updates.clone() };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(path, keep.encode_to_vec()) {
        debug!(error = %e, "updates state not kept");
    }
}

/// What one connection to the server has had of the software list.
#[derive(Debug, Default)]
pub struct Sending {
    /// The hash of the list sent in full on this connection.
    sent: String,
    /// The list being sent: its hash and the parts still to go.
    queued: String,
    parts: VecDeque<SoftwareInventory>,
}

impl Sending {
    /// Puts the slow diagnostics in an inventory and, when this connection
    /// has not had the current software list, queues its parts (sent after
    /// the inventory, [`Sending::next_part`]). The inventory's software_hash
    /// is the list the server has, or will have once the queued parts
    /// (which follow at once) are in.
    pub fn fill(&mut self, inv: &mut Inventory, snap: &Snapshot) {
        inv.updates = snap.updates.clone();
        inv.recent_errors = snap.errors.clone();
        if let Some(sw) = &snap.software
            && sw.hash != self.sent
            && sw.hash != self.queued
        {
            self.queued = sw.hash.clone();
            self.parts =
                nuvira_diagnostics::software_parts(sw.items.clone(), sw.truncated, PART_BYTES).into();
            debug!(parts = self.parts.len(), "software list queued");
        }
        inv.software_hash = if self.queued.is_empty() { self.sent.clone() } else { self.queued.clone() };
    }

    /// Whether parts wait to be sent.
    pub fn pending(&self) -> bool {
        !self.parts.is_empty()
    }

    /// The next part to send; with the last one, the list counts as sent
    /// (a failed send ends the connection, and the next one starts again).
    pub fn next_part(&mut self) -> Option<SoftwareInventory> {
        let part = self.parts.pop_front()?;
        if self.parts.is_empty() {
            self.sent = std::mem::take(&mut self.queued);
        }
        Some(part)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn software(names: &[&str]) -> Arc<Software> {
        let items: Vec<SoftwareItem> = names
            .iter()
            .map(|n| SoftwareItem { name: n.repeat(2000), source: "deb".into(), ..Default::default() })
            .collect();
        Arc::new(Software { hash: nuvira_diagnostics::software_hash(&items), items, truncated: false })
    }

    #[test]
    fn due_times() {
        let now = Instant::now();
        assert!(due(None, ERRORS_EVERY, now));
        assert!(!due(Some(now), ERRORS_EVERY, now + Duration::from_secs(10)));
        assert!(due(Some(now), ERRORS_EVERY, now + ERRORS_EVERY));
    }

    #[test]
    fn software_sent_once_per_connection_and_on_change() {
        let mut s = Sending::default();
        let mut inv = Inventory::default();
        // Nothing listed yet: no hash, no parts.
        s.fill(&mut inv, &Snapshot::default());
        assert!(!s.pending() && inv.software_hash.is_empty() && inv.updates.is_none());

        let list: Vec<String> = (0..60).map(|n| format!("{n:02}")).collect();
        let a = software(&list.iter().map(String::as_str).collect::<Vec<_>>());
        let snap = Snapshot {
            software: Some(a.clone()),
            errors: Some(RecentErrors { errors_24h: 3, ..Default::default() }),
            ..Default::default()
        };
        s.fill(&mut inv, &snap);
        assert_eq!(inv.software_hash, a.hash);
        assert_eq!(inv.recent_errors.as_ref().map(|e| e.errors_24h), Some(3));
        assert!(s.pending());
        // Another inventory while the parts go: not queued twice.
        let mut inv2 = Inventory::default();
        s.fill(&mut inv2, &snap);
        let mut parts = Vec::new();
        while let Some(p) = s.next_part() {
            assert!(p.encoded_len() <= PART_BYTES);
            parts.push(p);
        }
        assert!(parts.len() > 1, "{}", parts.len());
        assert!(
            parts.iter().enumerate().all(|(n, p)| p.part as usize == n && p.parts as usize == parts.len())
        );
        assert_eq!(parts.iter().map(|p| p.items.len()).sum::<usize>(), 60);
        // Sent: the next inventories carry the hash, without parts.
        s.fill(&mut inv, &snap);
        assert!(!s.pending());
        assert_eq!(inv.software_hash, a.hash);
        // Changed: sent again.
        let b = software(&["x"]);
        s.fill(&mut inv, &Snapshot { software: Some(b.clone()), ..Default::default() });
        assert_eq!(inv.software_hash, b.hash);
        assert_eq!(s.next_part().map(|p| p.items.len()), Some(1));
        assert!(s.next_part().is_none());
        // A new connection has had nothing.
        let mut fresh = Sending::default();
        fresh.fill(&mut inv, &Snapshot { software: Some(b), ..Default::default() });
        assert!(fresh.pending());
    }

    #[test]
    fn updates_state_round_trip() {
        let dir = std::env::temp_dir().join(format!("nuvira-diag-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(UPDATES_FILE);
        assert!(read_updates(&path).is_none());
        let u = Updates {
            source: "wua".into(),
            pending: 3,
            security_since: 1_700_000_000,
            titles: vec!["x".into()],
            ..Default::default()
        };
        write_updates(&path, &u);
        let back = read_updates(&path).unwrap();
        assert_eq!(back, Updates { titles: vec![], ..u });
        std::fs::write(&path, b"\xff\xff\xff").unwrap();
        assert!(read_updates(&path).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn updates_state_moves_to_the_data_folder() {
        let base = std::env::temp_dir().join(format!("nuvira-diag-move-{}", std::process::id()));
        let (old, data) = (base.join("run"), base.join("data"));
        std::fs::create_dir_all(&old).unwrap();
        let u = Updates { source: "apt".into(), security_since: 1_700_000_000, ..Default::default() };
        write_updates(&old.join(UPDATES_FILE), &u);
        // Moved (the data folder made), then read from there.
        let path = state_path(&data, &old);
        assert_eq!(path, data.join(UPDATES_FILE));
        assert_eq!(read_updates(&path), Some(u.clone()));
        assert!(!old.join(UPDATES_FILE).exists());
        // One there already wins over an older copy.
        write_updates(&old.join(UPDATES_FILE), &Updates { source: "old".into(), ..Default::default() });
        assert_eq!(read_updates(&state_path(&data, &old)), Some(u.clone()));
        // The same folder: left as it is.
        assert_eq!(read_updates(&state_path(&data, &data)), Some(u));
        let _ = std::fs::remove_dir_all(&base);
    }
}
