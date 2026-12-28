//! This computer on its local network: announced for the "On this network" list
//! of the apps there ([`nuvira_discovery`]), and reachable directly without the
//! server when a viewer cannot reach it (docs/49-lan-discovery.md), unless the
//! person at the PC or a rule of the server turned it off.
//!
//! Both go on while the server is unreachable: the ID on that server and its last
//! rules are kept next to the device key (`lan-id.txt`, `policy-<tag>.bin`), so
//! a computer restarted without its server still announces itself and applies
//! the rules it knew. A viewer connecting directly first proves it knows a
//! password with SPAKE2 ([`nuvira_transport::lan`]); then the session is checked
//! by the same [`Gate`] as a routed one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;

use nuvira_discovery::{AnnounceState, Announcement};
use nuvira_transport::identity::{Identity, PublicKey};
use nuvira_transport::lan::{self as direct, AgentSecret};
use nuvira_transport::{FramedRecv, FramedSend};
use prost::Message;
use tracing::{info, warn};

use crate::connected::session;
use crate::ending::{EndedBy, normal_end};
use crate::gate::{Gate, LocalViewer};
use crate::handshake::control_channel;
use crate::signalling::{LocalReport, Outcome, after_session};
use crate::{MAX_PENDING_SESSIONS, Request, SessionContext, WRONG_PASSWORD, access, reopen, resume};

/// A direct connection that took this long from the viewer's introduction to its
/// control channel says how long each step took: the checks before the password
/// (one waits for the session in progress, `reopen::previous_closing`), the
/// password exchange, and the wait for the viewer's control channel (with its
/// Hello: a viewer that opened its sound output first sent it 2.6 s late, Lenovo
/// W11 2026-12-18).
const SLOW_TO_CHANNEL: Duration = Duration::from_millis(1000);

/// The refusal of an agent that is leaving: the viewer tries again.
const LEAVING: &str = "@agent.restarting";
/// The ID on a server: `<server tag> <ID>`.
const ID_FILE: &str = "lan-id.txt";
/// The viewers met through the server: ID → device key ([`remember_viewer`]).
const VIEWERS_FILE: &str = "lan-viewers.json";
/// Most viewers remembered.
const MAX_VIEWERS: usize = 500;
/// How often the announcement is checked even without a change (new addresses).
const RECHECK: Duration = Duration::from_secs(60);

/// The ID of this computer on its server and the server's tag, as announced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LanId {
    pub(crate) id: String,
    pub(crate) server: String,
}

fn policy_file(server: &str) -> String {
    format!("policy-{server}.bin")
}

/// The console's lists of who may connect (A1), kept like the rules.
fn console_access_file(server: &str) -> String {
    format!("console-access-{server}.bin")
}

/// Who may connect by the console's lists of the server (`None` or "on" false: no
/// list), as the server sent it at the registration or later: applied to direct
/// connections on the local network ([`Gate`]) and kept for when the server cannot
/// be reached ([`restore`]). A server that sends none (an open server, a Pro
/// server without a list for this computer) removes the one kept.
pub(crate) fn set_console_access(ctx: &SessionContext, access: Option<nuvira_proto::v1::ConsoleAccess>) {
    let access = access.filter(|a| a.on);
    match &access {
        Some(a) => info!(viewers = a.viewer_ids.len(), "the console's list of who may connect applies here"),
        None => {
            if ctx.console_access.lock().expect("console access").is_some() {
                info!("the console's list of who may connect no longer applies here");
            }
        }
    }
    // In force before it is written, as the rules (policy.rs).
    *ctx.console_access.lock().expect("console access") = access.clone();
    if let Some(server) = ctx.lan_id.lock().expect("lan id").as_ref().map(|l| l.server.clone()) {
        let path = ctx.access_dir.join(console_access_file(&server));
        let kept = match &access {
            Some(a) => std::fs::write(&path, a.encode_to_vec()),
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                other => other,
            },
        };
        if let Err(e) = kept {
            warn!("the console's list of who may connect not kept: {e}");
        }
    }
}

/// Whether the console's list (A1) lets the viewer of a direct connection in:
/// `listed` is its ID when its key is the one the server vouched for, else empty.
pub(crate) fn console_allows(ctx: &SessionContext, listed: &str) -> bool {
    match ctx.console_access.lock().expect("console access").as_ref() {
        None => true,
        Some(a) => !listed.is_empty() && a.viewer_ids.iter().any(|id| same_id(id, listed)),
    }
}

fn same_id(a: &str, b: &str) -> bool {
    a.chars().filter(char::is_ascii_digit).eq(b.chars().filter(char::is_ascii_digit))
}

/// At start, before any registration: the ID and the rules kept for this server
/// (`fingerprint`, when it is known), so that the computer is announced and
/// reachable on the local network also when the server cannot be reached.
pub(crate) fn restore(ctx: &SessionContext, fingerprint: Option<&[u8]>) {
    let Some(fingerprint) = fingerprint else { return };
    let tag = nuvira_discovery::server_tag(fingerprint);
    let Ok(text) = std::fs::read_to_string(ctx.access_dir.join(ID_FILE)) else { return };
    let mut parts = text.split_whitespace();
    let (Some(server), Some(id)) = (parts.next(), parts.next()) else { return };
    if server != tag || !nuvira_discovery::valid_id(id) {
        return;
    }
    *ctx.lan_id.lock().expect("lan id") = Some(LanId { id: id.to_string(), server: tag.clone() });
    if let Ok(bytes) = std::fs::read(ctx.access_dir.join(policy_file(&tag))) {
        match nuvira_proto::v1::Policy::decode(bytes.as_slice()) {
            Ok(policy) => {
                info!("rules of the server as last known (it was not reached yet)");
                crate::policy::set_policy(ctx, policy);
            }
            Err(e) => warn!("kept rules not read: {e}"),
        }
    }
    if let Ok(bytes) = std::fs::read(ctx.access_dir.join(console_access_file(&tag))) {
        match nuvira_proto::v1::ConsoleAccess::decode(bytes.as_slice()) {
            Ok(access) => {
                info!("the console's list of who may connect as last known (the server was not reached yet)");
                *ctx.console_access.lock().expect("console access") = Some(access).filter(|a| a.on);
            }
            // Unreadable: nobody on the local network rather than everybody.
            Err(e) => {
                warn!("kept list of who may connect not read: nobody may connect directly: {e}");
                *ctx.console_access.lock().expect("console access") =
                    Some(nuvira_proto::v1::ConsoleAccess { on: true, viewer_ids: Vec::new() });
            }
        }
    }
}

/// Registered on the server with `id`: kept for the local network.
pub(crate) fn registered(ctx: &SessionContext, id: &str, fingerprint: &[u8]) {
    let new = LanId { id: id.to_string(), server: nuvira_discovery::server_tag(fingerprint) };
    let mut current = ctx.lan_id.lock().expect("lan id");
    if current.as_ref() != Some(&new) {
        if let Err(e) = std::fs::write(ctx.access_dir.join(ID_FILE), format!("{} {}\n", new.server, new.id)) {
            warn!("ID for the local network not kept: {e}");
        }
        *current = Some(new);
        drop(current);
        ctx.lan_wake.notify_one();
    }
}

/// The server's rules, kept for when it cannot be reached ([`restore`]).
pub(crate) fn keep_policy(ctx: &SessionContext, policy: &nuvira_proto::v1::Policy) {
    let Some(server) = ctx.lan_id.lock().expect("lan id").as_ref().map(|l| l.server.clone()) else { return };
    if let Err(e) = std::fs::write(ctx.access_dir.join(policy_file(&server)), policy.encode_to_vec()) {
        warn!("rules of the server not kept: {e}");
    }
}

fn load_viewers(ctx: &SessionContext) -> BTreeMap<String, String> {
    std::fs::read_to_string(ctx.access_dir.join(VIEWERS_FILE))
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

/// A viewer let in through the server, whose key the server vouched for: on the
/// local network its claim to that ID is believed only with the same key.
pub(crate) fn remember_viewer(ctx: &SessionContext, viewer_id: &str, key: &PublicKey) {
    if !nuvira_discovery::valid_id(viewer_id) {
        return;
    }
    let key = nuvira_secret::hex(key);
    let mut viewers = load_viewers(ctx);
    if viewers.get(viewer_id) == Some(&key) {
        return;
    }
    viewers.insert(viewer_id.to_string(), key);
    while viewers.len() > MAX_VIEWERS {
        let first = viewers.keys().next().cloned().expect("not empty");
        viewers.remove(&first);
    }
    let text = serde_json::to_string(&viewers).unwrap_or_default();
    if let Err(e) = std::fs::write(ctx.access_dir.join(VIEWERS_FILE), text) {
        warn!("viewer key not kept: {e}");
    }
}

/// Announces the computer and listens for direct connections while the setting
/// and the rules allow, whether the server is reachable or not. Runs as long as
/// the agent.
///
/// The listener's port is kept next to the ID ([`PORT_FILE`]): the agent that
/// comes next (a sign-in or a sign-out on Windows, the agent started again)
/// listens on the same port, so a viewer reconnecting "where it was" finds it
/// there at once instead of waiting for its announcement. While the agent before
/// still holds the port (Windows starts the next agent first), this one listens
/// on another port and also takes the usual one as soon as it is free, and
/// announces that one ([`PORT_CLAIM`]).
pub(crate) async fn run(ctx: Arc<SessionContext>, identity: Arc<Identity>) {
    let name = nuvira_transport::device_name();
    let key = nuvira_secret::hex(identity.public_key());
    let mut listeners = Listeners::default();
    let mut announced = Announced::default();
    let mut failed = (false, false);
    loop {
        let (no_discovery, no_direct) = {
            let p = ctx.policy.lock().expect("policy");
            (p.no_lan_discovery, p.no_lan_direct)
        };
        let visible = ctx.allow_lan.load(Ordering::Relaxed) && !no_discovery;
        let lan_id = ctx.lan_id.lock().expect("lan id").clone();
        // The listener: only for a visible computer whose rules allow it. An agent
        // that is leaving keeps it until it exits (its sessions get their close),
        // but takes no other port.
        let want_direct = visible && !no_direct && lan_id.is_some();
        let leaving = ctx.leaving.lock().expect("leaving").is_some();
        // Its listeners let go ([`released`]) are forgotten here too, and no new one.
        if leaving {
            listeners.forget_released(&ctx);
        }
        match (want_direct, listeners.is_empty()) {
            (true, true) if !leaving => match listeners.start(&ctx, &identity) {
                Ok(port) => {
                    info!(port, "listening for direct connections on the local network");
                    failed.1 = false;
                }
                Err(e) => {
                    if !failed.1 {
                        warn!("no direct connections on the local network: {e:#}");
                    }
                    failed.1 = true;
                }
            },
            (true, false) if !leaving => {
                if let Some(port) = listeners.claim(&ctx, &identity) {
                    info!(port, "now also listening on the usual port for direct connections");
                }
            }
            (false, false) => {
                listeners.stop(&ctx);
                info!("no longer listening for direct connections");
            }
            _ => {}
        }
        // While the usual port is still held by the agent before, nothing is
        // announced: announcing the other port then left a record under another
        // name ("<ID>(1)") that Windows kept until the computer restarted, and a
        // fresh viewer dialed it after its port was gone (Lenovo W11, 2026-12-18).
        // A viewer reconnecting dials the usual port anyway. The agent that leaves
        // withdraws its own ([`withdraw`]), and touches it no more.
        let settled = !leaving && !listeners.claiming();
        let wanted = match (visible, lan_id) {
            (true, Some(lan_id)) if settled => {
                let port = listeners.announced_port();
                let mut addrs = if port != 0 { crate::netscan::own_addresses() } else { Vec::new() };
                addrs.truncate(nuvira_discovery::MAX_ADDRS);
                Some(Announcement {
                    id: lan_id.id,
                    name: name.clone(),
                    os: nuvira_discovery::this_os().to_string(),
                    server: lan_id.server,
                    port: if addrs.is_empty() { 0 } else { port },
                    key: if addrs.is_empty() { String::new() } else { key.clone() },
                    addrs,
                })
            }
            _ => None,
        };
        // Refused by the system's service (Windows answers a moment later): tried
        // again, a few times.
        if settled && let Some(state) = announced.state(&ctx) {
            match state {
                AnnounceState::Refused(status) if announced.retries < ANNOUNCE_RETRIES => {
                    warn!(status, "announcement on the local network refused: trying again");
                    announced.retries += 1;
                    announced.withdraw(&ctx).await;
                }
                AnnounceState::Refused(status) => {
                    if announced.reported_refusal() {
                        warn!(status, "announcement on the local network refused: given up");
                    }
                }
                AnnounceState::Announced => announced.confirmed(),
                AnnounceState::Pending => {}
            }
        }
        if settled && announced.current.as_ref() != wanted.as_ref() {
            // Withdrawn first, waiting for the system to confirm it: the new one has
            // the same name on the network.
            let was = announced.withdraw(&ctx).await;
            match wanted {
                Some(a) => {
                    // The first time: what agents before this one left behind.
                    if !std::mem::replace(&mut announced.cleaned, true) {
                        let gone = nuvira_discovery::withdraw_leftovers(&a.id, LEFTOVERS_WAIT).await;
                        if !gone.is_empty() {
                            info!(?gone, "announcements left on the local network withdrawn");
                        }
                    }
                    match nuvira_discovery::announce(&a).await {
                        Ok(announcer) => {
                            info!(direct = a.port != 0, port = a.port, "announced on the local network");
                            *ctx.lan_announcer.lock().expect("lan announcer") = Some(announcer);
                            announced.current = Some(a);
                            announced.since = Some(std::time::Instant::now());
                            failed.0 = false;
                        }
                        Err(e) => {
                            if !failed.0 {
                                warn!("not announced on the local network: {e:#}");
                            }
                            failed.0 = true;
                        }
                    }
                }
                None if was => info!("no longer announced on the local network"),
                None => {}
            }
        }
        // While the usual port is being waited for, looked at often.
        let next = match (listeners.claiming() || announced.waiting(&ctx)) && !leaving {
            true => PORT_RETRY,
            false => RECHECK,
        };
        tokio::select! {
            () = ctx.lan_wake.notified() => {}
            () = tokio::time::sleep(next) => {}
        }
    }
}

/// Times an announcement refused by the system's service is tried again.
const ANNOUNCE_RETRIES: u32 = 5;
/// How long the withdrawal of an announcement is waited for before the next one
/// (the same name), and that of the records left behind before the first.
const WITHDRAW_WAIT: Duration = Duration::from_millis(1000);
const LEFTOVERS_WAIT: Duration = Duration::from_millis(1000);
/// How long the system's answer to an announcement is looked for often.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The announcement of [`run`]: what was announced (its announcer is in
/// `SessionContext::lan_announcer`, for [`withdraw`]), and its refusals.
#[derive(Default)]
struct Announced {
    current: Option<Announcement>,
    /// When it was announced.
    since: Option<std::time::Instant>,
    retries: u32,
    /// The records left by agents before were withdrawn.
    cleaned: bool,
    refusal_reported: bool,
}

impl Announced {
    /// What the system said of the announcement in place, if there is one.
    fn state(&self, ctx: &SessionContext) -> Option<AnnounceState> {
        ctx.lan_announcer.lock().expect("lan announcer").as_ref().map(|a| a.state())
    }

    /// The system has not said yet (for a few seconds), or refused and it is
    /// tried again: looked at again soon.
    fn waiting(&self, ctx: &SessionContext) -> bool {
        match self.state(ctx) {
            Some(AnnounceState::Pending) => self.since.is_some_and(|t| t.elapsed() < ANSWER_WAIT),
            Some(AnnounceState::Refused(_)) => self.retries < ANNOUNCE_RETRIES,
            _ => false,
        }
    }

    fn confirmed(&mut self) {
        self.retries = 0;
        self.refusal_reported = false;
    }

    fn reported_refusal(&mut self) -> bool {
        !std::mem::replace(&mut self.refusal_reported, true)
    }

    /// Withdraws the announcement in place, waiting for the system; whether there
    /// was one.
    async fn withdraw(&mut self, ctx: &SessionContext) -> bool {
        self.current = None;
        let announcer = ctx.lan_announcer.lock().expect("lan announcer").take();
        match announcer {
            Some(a) => {
                a.withdraw(WITHDRAW_WAIT).await;
                true
            }
            None => false,
        }
    }
}

/// An agent that leaves: its announcement is withdrawn (the future waits for
/// the system to confirm it, at most `wait`); `None` when there is none. The
/// announcement loop of [`run`] touches it no more once the agent is leaving.
pub(crate) fn withdraw(
    ctx: &SessionContext,
    wait: Duration,
) -> Option<impl std::future::Future<Output = ()> + use<>> {
    let announcer = ctx.lan_announcer.lock().expect("lan announcer").take()?;
    info!("the announcement on the local network is withdrawn: the agent leaves");
    Some(announcer.withdraw(wait))
}

/// The port of the listener, kept for the agent that comes next ([`run`]).
const PORT_FILE: &str = "lan-port.txt";
/// How long an agent that could not listen on the usual port (the agent before
/// still holds it) keeps trying to take it as well, every [`PORT_RETRY`].
const PORT_CLAIM: Duration = Duration::from_secs(60);
const PORT_RETRY: Duration = Duration::from_millis(100);

/// The usual port of the direct connections ([`PORT_FILE`]), if one was kept.
fn usual_port(dir: &std::path::Path) -> Option<u16> {
    std::fs::read_to_string(dir.join(PORT_FILE)).ok()?.trim().parse().ok().filter(|p| *p != 0)
}

/// The listeners for direct connections: the first one, and the one on the
/// usual port when the first could not have it.
#[derive(Default)]
struct Listeners {
    open: Vec<(quinn::Endpoint, tokio::task::JoinHandle<()>)>,
    /// The usual port, while it is being waited for, and until when.
    claim: Option<(u16, std::time::Instant)>,
}

impl Listeners {
    fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    fn port_of(endpoint: &quinn::Endpoint) -> u16 {
        endpoint.local_addr().map_or(0, |a| a.port())
    }

    fn add(&mut self, ctx: &Arc<SessionContext>, endpoint: quinn::Endpoint) {
        let accept = tokio::spawn(accept(ctx.clone(), endpoint.clone()));
        ctx.lan_listeners.lock().expect("lan listeners").push(endpoint.clone());
        self.open.push((endpoint, accept));
    }

    /// Listens on the usual port, or on another one while it is taken. The
    /// port is kept as the usual one when there was none.
    fn start(&mut self, ctx: &Arc<SessionContext>, identity: &Identity) -> anyhow::Result<u16> {
        let usual = usual_port(&ctx.access_dir);
        let endpoint = match usual.map(|p| direct::listener_on(identity, p)) {
            Some(Ok(endpoint)) => endpoint,
            Some(Err(e)) => {
                info!(port = usual, "the usual port is taken for now ({e:#}): another one meanwhile");
                self.claim = usual.map(|p| (p, std::time::Instant::now() + PORT_CLAIM));
                direct::listener(identity)?
            }
            None => direct::listener(identity)?,
        };
        let port = Self::port_of(&endpoint);
        if usual.is_none()
            && port != 0
            && let Err(e) = std::fs::write(ctx.access_dir.join(PORT_FILE), format!("{port}\n"))
        {
            warn!("port for the local network not kept: {e}");
        }
        self.add(ctx, endpoint);
        Ok(port)
    }

    fn claiming(&self) -> bool {
        self.claim.is_some()
    }

    /// One more try at the usual port; `Some` with it once taken.
    fn claim(&mut self, ctx: &Arc<SessionContext>, identity: &Identity) -> Option<u16> {
        let (port, until) = self.claim?;
        if std::time::Instant::now() >= until {
            info!(port, "the usual port stayed taken: only the other one");
            self.claim = None;
            return None;
        }
        let endpoint = direct::listener_on(identity, port).ok()?;
        self.claim = None;
        self.add(ctx, endpoint);
        Some(port)
    }

    /// The port announced: the usual one once held, else the first listener's.
    fn announced_port(&self) -> u16 {
        self.open.last().map_or(0, |(e, _)| Self::port_of(e))
    }

    /// Drops the listeners let go by the agent that leaves ([`released`]): no
    /// longer in `SessionContext::lan_listeners`.
    fn forget_released(&mut self, ctx: &SessionContext) {
        let kept: Vec<u16> =
            ctx.lan_listeners.lock().expect("lan listeners").iter().map(Self::port_of).collect();
        self.open.retain(|(endpoint, accept)| {
            let keep = kept.contains(&Self::port_of(endpoint));
            if !keep {
                accept.abort();
            }
            keep
        });
    }

    fn stop(&mut self, ctx: &SessionContext) {
        self.claim = None;
        ctx.lan_listeners.lock().expect("lan listeners").clear();
        for (endpoint, accept) in self.open.drain(..) {
            accept.abort();
            endpoint.close(0u32.into(), b"direct connections off");
        }
    }
}

/// An agent that leaves: each listener for direct connections is let go as soon
/// as its connections are gone (their closes sent and confirmed, as a session
/// through the server waits for its endpoint, `signalling`), at once when it has
/// none. Its port is then free for the agent that comes next, which listened on
/// another one meanwhile and tries the usual one every [`PORT_RETRY`]: before,
/// the port was held until this process exited. The leaving agent waits for this
/// at most a moment (`leave`); the closes not confirmed by then are lost with
/// the process, as before.
pub(crate) async fn released(ctx: &SessionContext) {
    let endpoints = ctx.lan_listeners.lock().expect("lan listeners").clone();
    for endpoint in endpoints {
        endpoint.wait_idle().await;
        let port = Listeners::port_of(&endpoint);
        endpoint.close(0u32.into(), b"agent leaving");
        ctx.lan_listeners.lock().expect("lan listeners").retain(|e| Listeners::port_of(e) != port);
        ctx.lan_wake.notify_one();
        info!(port, "the port for direct connections is let go: the agent leaves");
    }
}

async fn accept(ctx: Arc<SessionContext>, endpoint: quinn::Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
        // An agent that is leaving takes no new connection: refused at once, so
        // that a viewer reconnecting tries again (the agent that comes next)
        // instead of being told busy by this one.
        if ctx.leaving.lock().expect("leaving").is_some() {
            info!(peer = %incoming.remote_address(), "direct connection on the local network refused: the agent is leaving");
            incoming.refuse();
            continue;
        }
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(e) => {
                    info!("direct connection on the local network failed: {e}");
                    return;
                }
            };
            let reason = match local_session(&ctx, &conn).await {
                Ok(()) => b"end of session".to_vec(),
                Err(e) => e.to_string().into_bytes(),
            };
            conn.close(0u32.into(), &reason);
        });
    }
}

/// The passwords this computer accepts, as it keeps them: the temporary one, and
/// with unattended access the permanent one and those of the access profiles;
/// last, `resume`, the secret of a lost session's token ([`resume_secret`]).
fn secrets(ctx: &SessionContext, resume: Option<Vec<u8>>) -> Vec<AgentSecret> {
    let mut out = vec![AgentSecret::Plain(ctx.password.lock().expect("password").clone())];
    let derived = |hash: &str| {
        nuvira_secret::derived(hash).map(|d| AgentSecret::Derived {
            salt: d.salt,
            iterations: d.iterations,
            key: d.key,
        })
    };
    if let Some(main) = ctx.permanent.as_deref() {
        out.extend(derived(main));
        if let Ok(rules) = access::AccessRules::load(&ctx.access_dir) {
            out.extend(rules.profiles.iter().filter_map(|p| derived(&p.password_hash)));
        }
    }
    out.truncate(direct::MAX_SECRETS - usize::from(resume.is_some()));
    out.extend(resume.map(AgentSecret::Resume));
    out
}

/// The secret of the reconnection token of the session that `key`'s viewer lost
/// here, when it says it holds one (`LanHello.resume`) and that session can
/// still be reopened: on Windows also one handed over by the agent before (a
/// sign-out, a sign-in). Never offered to another device key.
fn resume_secret(ctx: &SessionContext, key: &PublicKey, asked: bool) -> Option<Vec<u8>> {
    if !asked {
        return None;
    }
    #[cfg(windows)]
    if ctx.unattended {
        ctx.resume.adopt(&ctx.access_dir, std::time::Instant::now(), std::time::SystemTime::now());
    }
    ctx.resume.lan_secret(key, std::time::Instant::now())
}

/// The session in progress is that of the viewer with `key`.
fn busy_with(ctx: &SessionContext, key: &PublicKey) -> bool {
    let claims = ctx.claims.lock().unwrap_or_else(|e| e.into_inner());
    ctx.busy.load(Ordering::Relaxed) > 0 && claims.as_ref() == Some(key)
}

/// Sends a refusal and waits a little for the viewer to read it and close the
/// connection: closing it at once could discard the message (the close overtakes
/// what is still on the stream).
async fn refuse(conn: &quinn::Connection, tx: &mut FramedSend, message: &str) {
    let _ = direct::send_result(tx, Err(message.into())).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
}

/// One direct connection: the password proven with SPAKE2, then the usual
/// session. `Err` with the reason sent when the connection closes.
async fn local_session(ctx: &Arc<SessionContext>, conn: &quinn::Connection) -> anyhow::Result<()> {
    let peer = nuvira_transport::p2p::canonical(conn.remote_address());
    let key = direct::peer_key(conn).ok_or_else(|| anyhow::anyhow!("no device key"))?;
    let (send, recv) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
    let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
    let hello = direct::receive_hello(&mut rx).await?;
    let resume = resume_secret(ctx, &key, hello.resume);
    // The limits its lost session had (the technician's, from the server): they
    // hold for whatever session a viewer that asks for it back gets here.
    let lost_limits = resume.as_ref().and_then(|_| ctx.resume.lost_limits(&key));
    // A viewer with a token and no password: only the token's secret can be
    // proven, so only that is offered (or nothing, below).
    let token_only = hello.resume && hello.no_password;
    let takes_tokens = hello.takes_tokens;
    let viewer_id =
        if nuvira_discovery::valid_id(&hello.viewer_id) { hello.viewer_id } else { String::new() };
    let viewer_name: String = hello.viewer_name.chars().filter(|c| !c.is_control()).take(64).collect();
    let verified =
        !viewer_id.is_empty() && load_viewers(ctx).get(&viewer_id) == Some(&nuvira_secret::hex(&key));
    // Wrong passwords are counted by the viewer's key: its ID is only a claim.
    let guess_key = format!("lan:{}", nuvira_secret::hex(&key));
    info!(%peer, viewer = viewer_id, verified, "direct connection on the local network");
    // From here to the viewer's control channel: said when slow, by steps
    // ([`SLOW_TO_CHANNEL`]).
    let t_conn = std::time::Instant::now();
    if ctx.guesses.lock().expect("guesses").check(&guess_key).is_some() {
        refuse(conn, &mut tx, WRONG_PASSWORD).await;
        anyhow::bail!(WRONG_PASSWORD);
    }
    // Leaving (a sign-in or a sign-out there, a restart): the viewer is told to
    // try again, as it does after "restarting" (the agent that comes next takes
    // it), not that the computer is busy.
    if ctx.leaving.lock().expect("leaving").is_some() {
        info!(viewer = viewer_id, "direct connection refused: the agent is leaving");
        refuse(conn, &mut tx, LEAVING).await;
        anyhow::bail!(LEAVING);
    }
    // Its own session is still in progress here, and silent: the viewer came back
    // before the end of the session it lost was noticed (it ends at 10 s without
    // packets), e.g. a window started again a moment after the one before was
    // killed. Told so, as through the server, and it asks again: busy was a
    // refusal for good (domain VM, 2026-12-18). Only for the same device key,
    // and only to a viewer that waits and asks again on the local network: one
    // that says it takes tokens there (after 0.99.17; `LanHello` has no
    // `waits_while_closing`). A viewer of 0.99.17 is told busy, as before (it
    // closes on either, and "still closing" would promise a wait it does not do).
    if busy_with(ctx, &key) && reopen::previous_closing(&ctx.hosts).await {
        let closing = reopen::closing_refusal(takes_tokens);
        info!(viewer = viewer_id, "its own session is still ending here: refused for now, {closing}");
        refuse(conn, &mut tx, closing).await;
        anyhow::bail!(closing);
    }
    if ctx.busy.load(Ordering::Relaxed) > 0 || ctx.attempts.load(Ordering::Relaxed) >= MAX_PENDING_SESSIONS {
        // Said before any password is asked: nothing secret is at stake (a shared
        // session is joined only through the server).
        info!(
            viewer = viewer_id,
            busy = ctx.busy.load(Ordering::Relaxed),
            attempts = ctx.attempts.load(Ordering::Relaxed),
            "direct connection refused: busy"
        );
        refuse(conn, &mut tx, "@agent.busy").await;
        anyhow::bail!("@agent.busy");
    }
    // A token alone, and no lost session of this key to reopen here (an agent that
    // does not keep it, expired, used): said before any exchange, and no wrong
    // password (none was at stake). The viewer may ask again: the agent that
    // takes over may have it a moment later.
    if token_only && resume.is_none() {
        info!(viewer = viewer_id, "direct connection with a token alone: no session of its to reopen here");
        refuse(conn, &mut tx, resume::RECONNECT_EXPIRED).await;
        anyhow::bail!(resume::RECONNECT_EXPIRED);
    }
    let started =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let request = Request {
        viewer_id: viewer_id.clone(),
        viewer_name: viewer_name.clone(),
        limits: lost_limits.unwrap_or_default(),
        join: false,
        // No server here to vouch for an account.
        viewer_account: String::new(),
    };
    let session_id = format!("lan-{}", nuvira_secret::random_password());
    let local = || LocalReport { viewer_id: viewer_id.clone(), viewer_name: viewer_name.clone(), started };
    ctx.attempts.fetch_add(1, Ordering::Relaxed);
    let mut outcome = Outcome { direct: true, ..Default::default() };
    let exchange = std::time::Instant::now();
    let checks = t_conn.elapsed();
    let resume_offered = resume.is_some();
    let offered = match token_only {
        true => resume.map(AgentSecret::Resume).into_iter().collect(),
        false => secrets(ctx, resume),
    };
    // Counted as a wrong password before the viewer learns whether it is right
    // ([`crate::guesses::Guesses::attempt`]), and taken back once proven. Not a
    // token alone (256 random bits, offered to this key only): no password is at
    // stake. Also with a token next to the passwords (`LanHello.resume`): a
    // viewer could say it holds one only to guess the passwords.
    let mut attempt = None;
    let count = || {
        if !token_only {
            attempt = ctx.guesses.lock().expect("guesses").attempt(&guess_key);
        }
        token_only || attempt.is_some()
    };
    let proved = direct::agent_exchange_counted(conn, &mut tx, &mut rx, &offered, count).await;
    // The part before the session's own steps (`connected`, logged when slow).
    if exchange.elapsed() >= Duration::from_millis(300) {
        info!(took_ms = exchange.elapsed().as_millis() as u64, "slow password exchange on the local network");
    }
    let proved = match proved {
        Ok(p) => p,
        Err(e) => {
            after_session(ctx, &request, session_id, &outcome, Err(e), Some(local()));
            anyhow::bail!("exchange failed");
        }
    };
    if proved.is_none() {
        info!(viewer = viewer_id, token_only, "direct connection: no password proven");
        *outcome.access.lock().expect("access") = "wrong_password";
        refuse(conn, &mut tx, WRONG_PASSWORD).await;
        after_session(ctx, &request, session_id, &outcome, Ok(()), Some(local()));
        anyhow::bail!(WRONG_PASSWORD);
    }
    if let Some(attempt) = &attempt {
        ctx.guesses.lock().expect("guesses").proven(&guess_key, attempt);
    }
    if resume_offered && proved == Some(offered.len() - 1) {
        // The session itself still wants the token (`Gate::resume`).
        info!(viewer = viewer_id, "direct connection: the secret of the lost session's token proven");
    }
    if let Err(e) = direct::send_result(&mut tx, Ok(())).await {
        // Gone right after its proof: this attempt is over like any other (it
        // would keep its place among the pending ones for ever).
        after_session(ctx, &request, session_id, &outcome, Err(e), Some(local()));
        anyhow::bail!("exchange failed");
    }
    let exchanged = exchange.elapsed();
    let result = async {
        let t_channel = std::time::Instant::now();
        let streams = control_channel(conn).await?;
        if t_conn.elapsed() >= SLOW_TO_CHANNEL {
            info!(
                took_ms = t_conn.elapsed().as_millis() as u64,
                checks_ms = checks.as_millis() as u64,
                exchange_ms = exchanged.as_millis() as u64,
                channel_ms = t_channel.elapsed().as_millis() as u64,
                "slow from the direct connection to the viewer's control channel"
            );
        }
        outcome.connected = Some(std::time::Instant::now());
        let _host = ctx.hosts.add(conn);
        let gate = Gate {
            ctx,
            session_id: &session_id,
            request: &request,
            direct: true,
            path: "lan",
            access: &outcome.access,
            terminal_only: AtomicBool::new(false),
            no_screen: AtomicBool::new(false),
            profile_off: AtomicU16::new(0),
            claimed: AtomicBool::new(false),
            handed_off: AtomicU16::new(0),
            permanent_given: AtomicBool::new(false),
            joined: AtomicBool::new(false),
            throttled: AtomicBool::new(false),
            end_reason: AtomicBool::new(false),
            signin_reconnect: AtomicBool::new(false),
            local: Some(LocalViewer { guess_key: guess_key.clone(), verified, takes_tokens }),
            // The key proven by this connection's TLS handshake: the session in
            // progress is known as this viewer's (`busy_with`).
            viewer_key: Some(key),
            auto_reconnect: AtomicBool::new(false),
            resumed: Default::default(),
        };
        let mut ended_by = EndedBy::Session;
        let result = {
            // The reason before the session is taken down, as in `signalling`.
            let run = std::pin::pin!(session(conn.clone(), streams, &ctx.config, Some(&gate), None));
            tokio::select! {
                r = run => r,
                () = crate::end_requested(ctx) => {
                    ended_by = crate::ended_by_notice(ctx);
                    conn.close(0u32.into(), &gate.close_reason(&Ok(()), ended_by));
                    // Out before the session is taken down (`CLOSE_FLUSH`); the
                    // listener is shared, so a pause rather than its idleness.
                    tokio::time::sleep(crate::CLOSE_FLUSH).await;
                    Ok(())
                }
            }
        };
        let result = normal_end(result);
        conn.close(0u32.into(), &gate.close_reason(&result, ended_by));
        outcome.claimed = gate.claimed.swap(false, Ordering::Relaxed);
        outcome.joined = gate.joined.load(Ordering::Relaxed);
        result
    }
    .await;
    if result.is_ok() {
        info!("session on the local network ended");
    }
    after_session(ctx, &request, session_id, &outcome, result, Some(local()));
    Ok(())
}

#[cfg(test)]
mod direct_tests {
    use super::*;
    use crate::gate::gate_characterisation::{TEMPORARY, context};

    pub(crate) fn identity(name: &str) -> Arc<Identity> {
        let dir = std::env::temp_dir().join(format!("nuvira-agent-lan-{}-{name}", std::process::id()));
        Arc::new(Identity::load_or_create(&dir.join("device.key")).unwrap())
    }

    /// An agent listening for direct connections, as `run` makes it.
    pub(crate) struct Listening {
        pub(crate) ctx: Arc<SessionContext>,
        pub(crate) port: u16,
        pub(crate) key: PublicKey,
        _endpoint: quinn::Endpoint,
    }

    impl Drop for Listening {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.ctx.access_dir);
        }
    }

    pub(crate) fn listening(tag: &str, permanent: bool, confirm: bool) -> Listening {
        let (ctx, _events) = context(tag, permanent, confirm, None);
        let ctx = Arc::new(ctx);
        let identity = identity(&format!("agent-{tag}"));
        let endpoint = direct::listener(&identity).unwrap();
        let port = endpoint.local_addr().unwrap().port();
        tokio::spawn(accept(ctx.clone(), endpoint.clone()));
        Listening { ctx, port, key: *identity.public_key(), _endpoint: endpoint }
    }

    /// A viewer's direct connection up to the agent's verdict on the password:
    /// the connection, or the refusal's message.
    pub(crate) async fn dial(
        viewer: &Identity,
        agent: &Listening,
        password: &str,
    ) -> Result<quinn::Connection, String> {
        dial_with(viewer, agent, password, None).await
    }

    /// [`dial`] by a viewer holding reconnection token `token`.
    pub(crate) async fn dial_with(
        viewer: &Identity,
        agent: &Listening,
        password: &str,
        token: Option<&str>,
    ) -> Result<quinn::Connection, String> {
        let hello = nuvira_proto::v1::LanHello {
            viewer_id: "123456789".into(),
            resume: token.is_some(),
            takes_tokens: true,
            no_password: token.is_some() && password.is_empty(),
            ..Default::default()
        };
        dial_saying(viewer, agent, hello, password, token).await
    }

    /// [`dial_with`] saying `hello`.
    async fn dial_saying(
        viewer: &Identity,
        agent: &Listening,
        hello: nuvira_proto::v1::LanHello,
        password: &str,
        token: Option<&str>,
    ) -> Result<quinn::Connection, String> {
        let addrs = [std::net::SocketAddr::from(([127, 0, 0, 1], agent.port))];
        let conn = direct::connect(viewer, &addrs, agent.key).await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        direct::send_hello(&mut tx, hello).await.unwrap();
        let resume = token.map(direct::resume_secret_of_token);
        match direct::viewer_exchange_with(&conn, &mut tx, &mut rx, password, resume).await.unwrap() {
            Ok(()) => Ok(conn),
            Err(message) => Err(message),
        }
    }

    /// The same viewer back while its own session there is silent (closing): told
    /// so, and it asks again; another viewer, or one of 0.99.17, is told busy,
    /// as before.
    #[tokio::test]
    async fn its_own_closing_session_is_said_not_busy() {
        let agent = listening("closing", false, false);
        let (viewer, other) = (identity("viewer-closing"), identity("other-closing"));
        // The session in progress: this viewer's, its connection silent (gone).
        let (endpoint, fingerprint) =
            nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let accepted = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        let gone = nuvira_transport::connect(addr, Some(fingerprint)).await.unwrap();
        let host = accepted.await.unwrap();
        gone.close(0u32.into(), b"");
        // Its close arrived before it is watched: nothing heard from it since.
        host.closed().await;
        let _host = agent.ctx.hosts.add(&host);
        // Its viewer comes back once it noticed the loss: by then the session has
        // been silent a while (a newcomer a moment after the last packet is told
        // busy, as through the server).
        tokio::time::sleep(reopen::HOST_QUIET).await;
        agent.ctx.busy.store(1, Ordering::Relaxed);
        *agent.ctx.claims.lock().unwrap() = Some(*viewer.public_key());
        assert_eq!(dial(&other, &agent, TEMPORARY).await.err().as_deref(), Some("@agent.busy"));
        // A viewer of 0.99.17 does not wait and ask again: busy, as before
        // (its `LanHello` says nothing; Lenovo 2026-12-18 it read "still closing").
        let old = nuvira_proto::v1::LanHello { viewer_id: "123456789".into(), ..Default::default() };
        let refused = dial_saying(&viewer, &agent, old, TEMPORARY, None).await.err();
        assert_eq!(refused.as_deref(), Some("@agent.busy"));
        let started = std::time::Instant::now();
        let refused = dial(&viewer, &agent, TEMPORARY).await.err();
        assert_eq!(refused.as_deref(), Some(reopen::PREVIOUS_CLOSING));
        assert!(started.elapsed() < reopen::HOST_SILENT + Duration::from_secs(2), "{:?}", started.elapsed());
        // Once that session ended, the viewer gets one of its own.
        agent.ctx.busy.store(0, Ordering::Relaxed);
        *agent.ctx.claims.lock().unwrap() = None;
        let conn = dial(&viewer, &agent, TEMPORARY).await.expect("in");
        conn.close(0u32.into(), b"done");
    }

    /// The token of the session a viewer lost here opens the exchange on the
    /// local network for that viewer's device key only, also when its password
    /// is no longer one of this agent's (the temporary one of the agent before);
    /// not to another device with the same token, nor to a viewer that does not
    /// say it holds one (older viewers), nor once used.
    #[tokio::test]
    async fn the_token_of_a_lost_session_opens_the_exchange_for_its_device_only() {
        let agent = listening("resume-lan", false, true);
        let (viewer, other) = (identity("viewer-resume"), identity("other-resume"));
        let (_switches, off) = crate::switches::channel();
        let token = agent.ctx.resume.issue("lan-0", "123456789", *viewer.public_key(), "confirmed", 0, off, Default::default());
        let refused = dial_with(&viewer, &agent, "old-temp-1", Some(&token)).await.err();
        assert!(refused.is_some(), "not lost yet: nothing offered");
        assert!(agent.ctx.resume.ended("lan-0", true, std::time::Instant::now()));
        assert!(dial_with(&other, &agent, "old-temp-1", Some(&token)).await.is_err(), "another device");
        assert!(dial(&viewer, &agent, "old-temp-1").await.is_err(), "not asked for");
        let conn = dial_with(&viewer, &agent, "old-temp-1", Some(&token)).await.expect("its device");
        conn.close(0u32.into(), b"done");
        // Taken by the session (`Gate::resume`): no longer offered.
        let now = std::time::Instant::now();
        assert!(agent.ctx.resume.take("123456789", Some(viewer.public_key()), &token, "lan-1", now).is_ok());
        assert!(dial_with(&viewer, &agent, "old-temp-1", Some(&token)).await.is_err(), "used");
        // The temporary password still works with or without a token.
        let conn = dial_with(&viewer, &agent, TEMPORARY, Some(&token)).await.expect("password");
        conn.close(0u32.into(), b"done");
    }

    /// A viewer with a token and no password (a session let in with a support
    /// ticket): offered the token's secret alone, and in without a password
    /// when its session can be reopened here; otherwise refused at once with
    /// "reconnect expired", which is no wrong password however often it comes
    /// (review of 2026-12-18, finding 2: one window reconnecting for 2 minutes
    /// locked its key and used up the computer's budget).
    #[tokio::test]
    async fn a_token_alone_is_no_wrong_password() {
        let agent = listening("resume-alone", false, true);
        let viewer = identity("viewer-alone");
        let guess_key = format!("lan:{}", nuvira_secret::hex(viewer.public_key()));
        let token = "4d".repeat(32);
        for _ in 0..crate::guesses::MAX_WRONG + 2 {
            let refused = dial_with(&viewer, &agent, "", Some(&token)).await.err();
            assert_eq!(refused.as_deref(), Some(resume::RECONNECT_EXPIRED));
        }
        assert!(agent.ctx.guesses.lock().unwrap().check(&guess_key).is_none(), "not counted");
        // Its lost session: the token's secret alone is offered, and proven.
        let (_switches, off) = crate::switches::channel();
        let token = agent.ctx.resume.issue("lan-0", "123456789", *viewer.public_key(), "support", 0, off, Default::default());
        assert!(agent.ctx.resume.ended("lan-0", true, std::time::Instant::now()));
        let other = identity("other-alone");
        let refused = dial_with(&other, &agent, "", Some(&token)).await.err();
        assert_eq!(refused.as_deref(), Some(resume::RECONNECT_EXPIRED), "another device");
        let conn = dial_with(&viewer, &agent, "", Some(&token)).await.expect("its token");
        conn.close(0u32.into(), b"done");
        assert!(agent.ctx.guesses.lock().unwrap().check(&guess_key).is_none());
    }

    /// What the agent offers a viewer that says it holds a token and has no
    /// password: the token's secret alone, so saying so gives no password to
    /// guess at; a viewer that says it holds a token but tries a password has
    /// its wrong passwords counted as any other (finding 2: the exemption must
    /// not be a way to unlimited guesses).
    #[tokio::test]
    async fn saying_it_holds_a_token_gives_no_free_guesses() {
        let agent = listening("resume-guess", false, true);
        let viewer = identity("viewer-guess");
        let (_switches, off) = crate::switches::channel();
        let token = agent.ctx.resume.issue("lan-0", "123456789", *viewer.public_key(), "confirmed", 0, off, Default::default());
        assert!(agent.ctx.resume.ended("lan-0", true, std::time::Instant::now()));
        // The offer to "a token alone": one secret, the token's.
        let addrs = [std::net::SocketAddr::from(([127, 0, 0, 1], agent.port))];
        let conn = direct::connect(&viewer, &addrs, agent.key).await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        let hello = nuvira_proto::v1::LanHello {
            viewer_id: "123456789".into(),
            resume: true,
            no_password: true,
            takes_tokens: true,
            ..Default::default()
        };
        direct::send_hello(&mut tx, hello).await.unwrap();
        let offer = rx.recv::<nuvira_proto::v1::LanMessage>().await.unwrap().unwrap();
        let Some(nuvira_proto::v1::lan_message::Msg::Offer(offer)) = offer.msg else { panic!("no offer") };
        assert_eq!(offer.secrets.len(), 1);
        assert!(offer.secrets[0].resume);
        conn.close(0u32.into(), b"done");
        // With a token and wrong passwords: counted, the key locked.
        let other = identity("other-guess");
        let guess_key = format!("lan:{}", nuvira_secret::hex(other.public_key()));
        for _ in 0..crate::guesses::MAX_WRONG {
            assert!(dial_with(&other, &agent, "guess-1", Some(&token)).await.is_err());
        }
        assert!(agent.ctx.guesses.lock().unwrap().check(&guess_key).is_some(), "counted");
        let refused = dial_with(&other, &agent, TEMPORARY, Some(&token)).await.err();
        assert_eq!(refused.as_deref(), Some(WRONG_PASSWORD), "locked");
    }

    /// A viewer that reads the agent's confirmation, learns from it whether its
    /// password is right and leaves without a word: each one counts, also side
    /// by side, and it is locked like one that says it is wrong.
    #[tokio::test]
    async fn leaving_before_the_proof_counts_as_a_wrong_password() {
        use nuvira_proto::v1::{LanMessage, LanProof, lan_message::Msg};
        let agent = listening("silent-guess", false, true);
        let viewer = identity("viewer-silent");
        let guess_key = format!("lan:{}", nuvira_secret::hex(viewer.public_key()));
        let addrs = [std::net::SocketAddr::from(([127, 0, 0, 1], agent.port))];
        for _ in 0..crate::guesses::MAX_WRONG {
            let conn = direct::connect(&viewer, &addrs, agent.key).await.unwrap();
            let (send, recv) = conn.open_bi().await.unwrap();
            let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
            let hello =
                nuvira_proto::v1::LanHello { viewer_id: "123456789".into(), ..Default::default() };
            direct::send_hello(&mut tx, hello).await.unwrap();
            let offer = rx.recv::<LanMessage>().await.unwrap().unwrap();
            let Some(Msg::Offer(offer)) = offer.msg else { panic!("no offer") };
            // Whatever it sends, the confirmation comes: it tells it what it wants.
            let spake = vec![Vec::new(); offer.secrets.len()];
            tx.send(&LanMessage { msg: Some(Msg::Proof(LanProof { spake })) }).await.unwrap();
            let confirm = rx.recv::<LanMessage>().await.unwrap().unwrap();
            assert!(matches!(confirm.msg, Some(Msg::Confirm(_))));
            conn.close(0u32.into(), b"");
        }
        assert!(agent.ctx.guesses.lock().unwrap().check(&guess_key).is_some(), "counted");
        let refused = dial(&viewer, &agent, TEMPORARY).await.err();
        assert_eq!(refused.as_deref(), Some(WRONG_PASSWORD), "locked");
        // Every attempt gave its place back.
        for _ in 0..50 {
            if agent.ctx.attempts.load(Ordering::Relaxed) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(agent.ctx.attempts.load(Ordering::Relaxed), 0);
        // Right passwords are never counted, however many.
        let good = identity("viewer-good");
        for _ in 0..crate::guesses::MAX_WRONG + 2 {
            dial(&good, &agent, TEMPORARY).await.expect("in").close(0u32.into(), b"done");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// A session with the limits of the technician's account, lost and asked back
    /// on the local network: the limits hold, whatever the viewer proves there.
    #[tokio::test]
    async fn a_lost_session_keeps_its_limits_on_the_local_network() {
        let agent = listening("resume-limits", false, true);
        let viewer = identity("viewer-limits");
        let (_switches, off) = crate::switches::channel();
        let limits = nuvira_proto::v1::Policy { no_input: true, no_files: true, ..Default::default() };
        let key = *viewer.public_key();
        agent.ctx.resume.issue("s0", "123456789", key, "permanent", 0, off, limits);
        let now = std::time::Instant::now();
        assert!(agent.ctx.resume.ended("s0", true, now));
        assert_eq!(agent.ctx.resume.lost_limits(&key), Some(limits));
        assert_eq!(agent.ctx.resume.lost_limits(&[9; 32]), None, "another device's");
    }

    /// Whether another agent can listen on `port` within `wait` (the agent that
    /// comes next, trying the usual port).
    async fn free_within(identity: &Identity, port: u16, wait: Duration) -> bool {
        let deadline = std::time::Instant::now() + wait;
        loop {
            if let Ok(endpoint) = direct::listener_on(identity, port) {
                endpoint.close(0u32.into(), b"");
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The app's agent stopped from outside (its task aborted: unattended access
    /// installed, another server): its listener goes with it and the port is free
    /// for the service's agent (live test of A1 on Linux, 2026-12-21: it outlived
    /// the agent and answered with the old one's passwords).
    #[tokio::test]
    async fn the_listener_goes_with_the_agent_that_stops() {
        let (ctx, _events) = context("guard", false, false, None);
        let ctx = Arc::new(ctx);
        let (agent, next) = (identity("agent-guard"), identity("next-guard"));
        let endpoint = direct::listener(&agent).unwrap();
        ctx.lan_listeners.lock().unwrap().push(endpoint.clone());
        let port = endpoint.local_addr().unwrap().port();
        let accepting = tokio::spawn(accept(ctx.clone(), endpoint));
        let guard = crate::LanGuard { ctx: ctx.clone(), task: tokio::spawn(std::future::pending::<()>()) };
        let task = guard.task.abort_handle();
        assert!(!free_within(&next, port, Duration::from_millis(100)).await, "held while listening");
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), accepting).await.expect("its accept ends").unwrap();
        assert!(ctx.lan_listeners.lock().unwrap().is_empty());
        assert!(free_within(&next, port, Duration::from_secs(1)).await, "let go");
        tokio::task::yield_now().await;
        assert!(task.is_finished(), "the task is aborted");
    }

    /// The agent that leaves lets its port go at once without a session there,
    /// and right after its session's close went out with one: the next agent
    /// takes it without waiting for the process to exit.
    #[tokio::test]
    async fn the_port_is_let_go_as_soon_as_the_sessions_are_gone() {
        let (ctx, _events) = context("release", false, false, None);
        let ctx = Arc::new(ctx);
        let (agent, next) = (identity("agent-release"), identity("next-release"));
        let start = |ctx: &Arc<SessionContext>| {
            let endpoint = direct::listener(&agent).unwrap();
            ctx.lan_listeners.lock().unwrap().push(endpoint.clone());
            let port = endpoint.local_addr().unwrap().port();
            (port, tokio::spawn(accept(ctx.clone(), endpoint)))
        };
        // No session: let go at once.
        let (port, accepting) = start(&ctx);
        assert!(!free_within(&next, port, Duration::from_millis(100)).await, "held while listening");
        *ctx.leaving.lock().unwrap() = Some(crate::ending::AGENT_RESTARTING);
        tokio::time::timeout(Duration::from_millis(500), released(&ctx)).await.expect("at once");
        accepting.await.unwrap();
        assert!(ctx.lan_listeners.lock().unwrap().is_empty());
        assert!(free_within(&next, port, Duration::from_secs(1)).await, "let go");
        // A session on it: held until its connection is gone.
        *ctx.leaving.lock().unwrap() = None;
        let (port, accepting) = start(&ctx);
        let viewer = identity("viewer-release");
        let addrs = [std::net::SocketAddr::from(([127, 0, 0, 1], port))];
        let conn = direct::connect(&viewer, &addrs, *agent.public_key()).await.unwrap();
        *ctx.leaving.lock().unwrap() = Some(crate::ending::AGENT_RESTARTING);
        let mut releasing = std::pin::pin!(released(&ctx));
        assert!(tokio::time::timeout(Duration::from_millis(300), &mut releasing).await.is_err(), "held");
        assert!(!free_within(&next, port, Duration::from_millis(50)).await, "held with a session");
        // Meanwhile (a sign-out's agent closing its sessions) a viewer that
        // dials it is refused before the handshake, which it tells apart
        // (`lan::Refused`) and dials again at once (the viewer's
        // `LAN_LEAVING_REDIAL`): not left waiting for an answer.
        let dialer = direct::Dialer::new(&identity("viewer-refused"), *agent.public_key()).unwrap();
        let e = dialer.connect(&addrs, None).await.unwrap_err();
        assert!(e.downcast_ref::<direct::Refused>().is_some(), "{e:#}");
        conn.close(0u32.into(), b"gone");
        tokio::time::timeout(Duration::from_secs(3), releasing).await.expect("let go once closed");
        accepting.await.unwrap();
        assert!(free_within(&next, port, Duration::from_secs(1)).await, "let go");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_usual_port_is_read_back() {
        let dir = std::env::temp_dir().join(format!("nuvira-lan-port-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(PORT_FILE));
        assert_eq!(usual_port(&dir), None, "none kept yet");
        std::fs::write(dir.join(PORT_FILE), "50123\n").unwrap();
        assert_eq!(usual_port(&dir), Some(50123));
        for bad in ["0\n", "x\n", "70000\n", ""] {
            std::fs::write(dir.join(PORT_FILE), bad).unwrap();
            assert_eq!(usual_port(&dir), None, "{bad:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A1: the console's list is kept for the server it came from and read back
    /// at the next start; a server without one removes it; an unreadable one lets
    /// nobody in directly.
    #[test]
    fn the_console_list_is_kept_and_restored() {
        let fingerprint = [7u8; 32];
        let f = crate::gate::gate_characterisation::fixture("console-keep", false, false, None);
        let ctx = &f.ctx;
        registered(ctx, "123456789", &fingerprint);
        let list = nuvira_proto::v1::ConsoleAccess { on: true, viewer_ids: vec!["999888777".into()] };
        set_console_access(ctx, Some(list.clone()));
        assert!(
            console_allows(ctx, "999 888 777")
                && !console_allows(ctx, "111222333")
                && !console_allows(ctx, "")
        );
        // The next start, before the server answers.
        *ctx.console_access.lock().unwrap() = None;
        restore(ctx, Some(&fingerprint));
        assert_eq!(*ctx.console_access.lock().unwrap(), Some(list));
        // Another server's start does not take it.
        *ctx.console_access.lock().unwrap() = None;
        restore(ctx, Some(&[8u8; 32]));
        assert!(ctx.console_access.lock().unwrap().is_none());
        // Unreadable: nobody directly.
        let tag = nuvira_discovery::server_tag(&fingerprint);
        std::fs::write(ctx.access_dir.join(console_access_file(&tag)), [0xff, 0xff, 0xff]).unwrap();
        restore(ctx, Some(&fingerprint));
        assert!(!console_allows(ctx, "999888777"));
        // "on" false or none from the server: no list, the file removed.
        set_console_access(ctx, Some(nuvira_proto::v1::ConsoleAccess::default()));
        assert!(console_allows(ctx, "111222333"));
        assert!(!ctx.access_dir.join(console_access_file(&tag)).exists());
        set_console_access(ctx, None);
        assert!(ctx.console_access.lock().unwrap().is_none());
    }
}
