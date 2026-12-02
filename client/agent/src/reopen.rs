//! A viewer that opens again by itself a session it lost: the web page back from
//! the background (iOS suspends a page it does not show, Chrome for Android stops
//! one hidden for about a minute). Two rules (review Phase 7, MT-P2-11 F2 case 1
//! and MT-P2-12 F1):
//!
//! - [`Ends`]: how each viewer's last session here ended. A viewer that says in its
//!   `Hello` that it is reopening (`Hello.reopen`) a session that ended normally
//!   (the person at the PC ended it, or the agent did) is refused before its
//!   password with `@agent.ended_at_computer`: the end never reached the page
//!   while it was not running, and the person at the PC must not see the session
//!   come back by itself. After a lost connection, or with no record (the agent
//!   restarted since: a known limit), it opens as before.
//! - [`Hosts`]: the first viewers whose session is in progress here, and since
//!   when nothing has arrived from them. While one has been silent for
//!   [`HOST_SILENT`] it is gone without closing (the agent ends its session at
//!   10 s without packets, `liveness`): a newcomer is not joined as a guest of
//!   that dead session ([`previous_closing`], checked after its `Hello`, before
//!   its password). The same viewer back before the loss was noticed (the web
//!   page back from the background, MT-P2-12 F1) or any other (the owner's choice
//!   of 2026-12-02, docs/39-shared-sessions.md): one that waits
//!   (`Hello.waits_while_closing`) is told "@agent.previous_closing" and asks
//!   again until it gets a session of its own; an older one is told busy (the
//!   web page's reconnection asks again on busy every 2 s).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nuvira_transport::Connection;

/// Records older than this are forgotten.
const KEEP: Duration = Duration::from_secs(24 * 3600);
/// At most this many viewers are remembered (the oldest go first).
const MAX_VIEWERS: usize = 64;
/// How often [`Hosts`] looks at a connection's counters.
const SAMPLE: Duration = Duration::from_millis(250);
/// A host silent this long is gone: a live viewer sends a ping every second and
/// QUIC keep-alives every 2 s (and acknowledges the video).
pub const HOST_SILENT: Duration = Duration::from_secs(3);
/// A host silent this long may be gone: a newcomer's answer waits until it is
/// heard again or silent for [`HOST_SILENT`] ([`previous_closing`]).
pub const HOST_QUIET: Duration = Duration::from_secs(1);
/// The close reason of a newcomer refused because the session in progress is
/// closing, for viewers that wait and ask again (`Hello.waits_while_closing`).
pub const PREVIOUS_CLOSING: &str = "@agent.previous_closing";
/// The same refusal for older viewers: busy, which they show translated (the
/// web page's reconnection after the background asks again on busy too).
pub const BUSY: &str = "@agent.busy";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ended {
    /// Ended on purpose: by the person at the PC, the agent (a time limit, its
    /// rules) or the viewer itself.
    Normal,
    /// The connection was lost (nothing received for 10 s, an idle timeout, a reset).
    Lost,
}

impl Ended {
    /// How a session that gave `result` ended (after [`crate::normal_end`]): `Ok`
    /// and an "@key" of the agent are a normal end, any other error a loss.
    pub fn of(result: &anyhow::Result<()>) -> Self {
        match result {
            Ok(()) => Ended::Normal,
            Err(e) if e.chain().any(|c| c.to_string().starts_with('@')) => Ended::Normal,
            Err(_) => Ended::Lost,
        }
    }
}

/// How each viewer's last session here ended.
#[derive(Default)]
pub struct Ends {
    map: Mutex<HashMap<String, (Ended, Instant)>>,
}

impl Ends {
    pub fn record(&self, viewer: &str, ended: Ended) {
        self.record_at(viewer, ended, Instant::now());
    }

    fn record_at(&self, viewer: &str, ended: Ended, at: Instant) {
        let mut map = self.map.lock().expect("ends");
        map.retain(|_, (_, t)| at.saturating_duration_since(*t) < KEEP);
        map.insert(viewer.to_string(), (ended, at));
        while map.len() > MAX_VIEWERS {
            let Some(oldest) = map.iter().min_by_key(|(_, (_, t))| *t).map(|(k, _)| k.clone()) else { break };
            map.remove(&oldest);
        }
    }

    /// Whether an automatic reopen from `viewer` is refused: its last session here
    /// ended normally, less than a day ago.
    pub fn refuses_reopen(&self, viewer: &str) -> bool {
        self.refuses_reopen_at(viewer, Instant::now())
    }

    fn refuses_reopen_at(&self, viewer: &str, now: Instant) -> bool {
        let map = self.map.lock().expect("ends");
        map.get(viewer).is_some_and(|(e, t)| *e == Ended::Normal && now.saturating_duration_since(*t) < KEEP)
    }
}

struct Host {
    id: u64,
    heard: Arc<Mutex<Instant>>,
    task: tokio::task::JoinHandle<()>,
}

/// The viewers whose (first-viewer) session runs here, with the last time
/// something arrived from each.
#[derive(Default)]
pub struct Hosts {
    list: Arc<Mutex<Vec<Host>>>,
    next: Mutex<u64>,
}

/// Removes its host from [`Hosts`] when dropped.
pub struct HostGuard {
    list: Arc<Mutex<Vec<Host>>>,
    id: u64,
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        let mut list = self.list.lock().expect("hosts");
        if let Some(i) = list.iter().position(|h| h.id == self.id) {
            list.remove(i).task.abort();
        }
    }
}

impl Hosts {
    /// A first viewer's session on `conn` runs from now until the guard is dropped.
    /// Must be called inside a Tokio runtime.
    pub fn add(&self, conn: &Connection) -> HostGuard {
        let heard = Arc::new(Mutex::new(Instant::now()));
        let task = tokio::spawn({
            let (conn, heard) = (conn.clone(), heard.clone());
            async move {
                let mut seen = nuvira_transport::liveness::frames_received(&conn);
                let mut tick = tokio::time::interval(SAMPLE);
                loop {
                    tokio::select! {
                        _ = tick.tick() => {}
                        _ = conn.closed() => return,
                    }
                    let now = nuvira_transport::liveness::frames_received(&conn);
                    if now != seen {
                        seen = now;
                        *heard.lock().expect("heard") = Instant::now();
                    }
                }
            }
        });
        let id = {
            let mut next = self.next.lock().expect("hosts");
            *next += 1;
            *next
        };
        self.list.lock().expect("hosts").push(Host { id, heard, task });
        HostGuard { list: self.list.clone(), id }
    }

    /// How long nothing has arrived from the most silent host; `None` without one.
    pub fn longest_silence(&self) -> Option<Duration> {
        self.list.lock().expect("hosts").iter().map(|h| h.heard.lock().expect("heard").elapsed()).max()
    }
}

/// Whether a newcomer (any viewer, before its password) is refused because the
/// session in progress is closing: its host has been silent for [`HOST_SILENT`]
/// (gone without closing; the agent ends that session at 10 s without packets).
/// A host silent for [`HOST_QUIET`] only may be a live viewer between two pings:
/// the answer waits until it is heard again or silent long enough (at most about
/// 2 s more), so that a newcomer a moment after the host vanished is not joined
/// to the dead session either.
pub async fn previous_closing(hosts: &Hosts) -> bool {
    loop {
        match hosts.longest_silence() {
            Some(s) if s >= HOST_SILENT => return true,
            Some(s) if s >= HOST_QUIET => tokio::time::sleep(SAMPLE).await,
            _ => return false,
        }
    }
}

/// What a newcomer refused by [`previous_closing`] reads: [`PREVIOUS_CLOSING`]
/// when it waits and asks again (`Hello.waits_while_closing`), [`BUSY`] otherwise.
pub fn closing_refusal(waits: bool) -> &'static str {
    if waits { PREVIOUS_CLOSING } else { BUSY }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_normal_end_refuses_a_reopen_a_loss_does_not() {
        let ends = Ends::default();
        assert!(!ends.refuses_reopen("v"), "no record: as before");
        ends.record("v", Ended::Normal);
        assert!(ends.refuses_reopen("v"));
        assert!(!ends.refuses_reopen("other"), "only that viewer");
        ends.record("v", Ended::Lost);
        assert!(!ends.refuses_reopen("v"), "the last end counts");
        ends.record("v", Ended::Normal);
        assert!(ends.refuses_reopen("v"));
    }

    #[test]
    fn records_expire_and_are_bounded() {
        let ends = Ends::default();
        let t0 = Instant::now();
        ends.record_at("old", Ended::Normal, t0);
        assert!(ends.refuses_reopen_at("old", t0 + KEEP - Duration::from_secs(1)));
        assert!(!ends.refuses_reopen_at("old", t0 + KEEP), "a day later: forgotten");
        for i in 0..MAX_VIEWERS + 10 {
            ends.record_at(&format!("v{i}"), Ended::Normal, t0 + Duration::from_millis(i as u64));
        }
        let map = ends.map.lock().unwrap();
        assert_eq!(map.len(), MAX_VIEWERS);
        assert!(
            !map.contains_key("v0") && map.contains_key(&format!("v{}", MAX_VIEWERS + 9)),
            "the oldest go"
        );
    }

    #[test]
    fn how_a_session_ended() {
        assert_eq!(Ended::of(&Ok(())), Ended::Normal);
        assert_eq!(Ended::of(&Err(anyhow::anyhow!("@agent.idle_timeout"))), Ended::Normal);
        assert_eq!(Ended::of(&Err(anyhow::anyhow!("@agent.idle_timeout").context("control"))), Ended::Normal);
        let lost = anyhow::Error::new(quinn::ConnectionError::TimedOut)
            .context("connection lost: nothing received from the other side for 10 s");
        assert_eq!(Ended::of(&Err(lost)), Ended::Lost);
        assert_eq!(Ended::of(&Err(anyhow::anyhow!("sending video: connection lost"))), Ended::Lost);
    }

    /// A UDP forwarder on the loopback between one client and `to`: drops every
    /// packet both ways while `cut` is set (as in nuvira_transport::liveness).
    fn forwarder(to: std::net::SocketAddr, cut: Arc<std::sync::atomic::AtomicBool>) -> std::net::SocketAddr {
        use std::net::UdpSocket;
        use std::sync::atomic::Ordering;
        let front = UdpSocket::bind("127.0.0.1:0").unwrap();
        let back = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = front.local_addr().unwrap();
        let client = Arc::new(Mutex::new(None::<std::net::SocketAddr>));
        {
            let (front, back, cut, client) =
                (front.try_clone().unwrap(), back.try_clone().unwrap(), cut.clone(), client.clone());
            std::thread::spawn(move || {
                let mut buf = [0u8; 65536];
                while let Ok((n, from)) = front.recv_from(&mut buf) {
                    *client.lock().unwrap() = Some(from);
                    if !cut.load(Ordering::Relaxed) {
                        let _ = back.send_to(&buf[..n], to);
                    }
                }
            });
        }
        std::thread::spawn(move || {
            let mut buf = [0u8; 65536];
            while let Ok((n, _)) = back.recv_from(&mut buf) {
                let c = *client.lock().unwrap();
                if let (Some(c), false) = (c, cut.load(Ordering::Relaxed)) {
                    let _ = front.send_to(&buf[..n], c);
                }
            }
        });
        addr
    }

    /// A host connection with keep-alives only is not silent; once every packet is
    /// dropped it is, after HOST_SILENT, for any newcomer (previous_closing); not
    /// once its session ended (guard dropped).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_host_is_silent_only_when_nothing_arrives() {
        let (server, fp) = nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let front = forwarder(server.local_addr().unwrap(), cut.clone());
        let accepted = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let _client = nuvira_transport::connect(front, Some(fp)).await.unwrap();
        let conn = accepted.await.unwrap();
        let hosts = Hosts::default();
        let guard = hosts.add(&conn);
        tokio::time::sleep(HOST_SILENT + Duration::from_secs(2)).await;
        assert!(hosts.longest_silence().unwrap() < HOST_SILENT, "keep-alives arrive: not silent");
        assert!(!previous_closing(&hosts).await, "a live host: a newcomer joins");
        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        tokio::time::sleep(HOST_SILENT + Duration::from_millis(800)).await;
        assert!(hosts.longest_silence().unwrap() >= HOST_SILENT, "nothing for HOST_SILENT: silent");
        assert!(previous_closing(&hosts).await, "a silent host: the session is closing");
        drop(guard);
        assert_eq!(hosts.longest_silence(), None, "its session ended");
        assert!(!previous_closing(&hosts).await);
    }

    /// A newcomer a moment after the host went silent (HOST_QUIET, not yet
    /// HOST_SILENT) is answered once the host has been silent for HOST_SILENT:
    /// not joined to a session about to end, and without waiting longer than that.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_newcomer_waits_for_a_quiet_host_to_be_silent_or_heard() {
        let (server, fp) = nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let cut = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let front = forwarder(server.local_addr().unwrap(), cut.clone());
        let accepted = tokio::spawn(async move { server.accept().await.unwrap().await.unwrap() });
        let _client = nuvira_transport::connect(front, Some(fp)).await.unwrap();
        let conn = accepted.await.unwrap();
        let hosts = Hosts::default();
        let _guard = hosts.add(&conn);
        cut.store(true, std::sync::atomic::Ordering::Relaxed);
        // Quiet, not yet silent: the answer waits.
        tokio::time::timeout(Duration::from_secs(5), async {
            while hosts.longest_silence().unwrap() < HOST_QUIET + Duration::from_millis(300) {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let asked = Instant::now();
        assert!(previous_closing(&hosts).await, "silent by the time of the answer");
        let waited = asked.elapsed();
        assert!(waited >= Duration::from_millis(900) && waited < HOST_SILENT, "waited {waited:?}");
        // Heard again while quiet: joined as before.
        cut.store(false, std::sync::atomic::Ordering::Relaxed);
        let _ = _client.open_uni().await.unwrap().write_all(b"x").await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while hosts.longest_silence().unwrap() >= HOST_QUIET {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        assert!(!previous_closing(&hosts).await, "heard again: a newcomer joins");
    }

    #[test]
    fn older_viewers_read_busy() {
        assert_eq!(closing_refusal(true), "@agent.previous_closing");
        assert_eq!(closing_refusal(false), "@agent.busy");
    }
}
