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

use nuvira_discovery::{Announcement, Announcer};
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
use crate::{MAX_PENDING_SESSIONS, Request, SessionContext, WRONG_PASSWORD, access};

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
pub(crate) async fn run(ctx: Arc<SessionContext>, identity: Arc<Identity>) {
    let name = nuvira_transport::device_name();
    let key = nuvira_secret::hex(identity.public_key());
    let mut listener: Option<(quinn::Endpoint, tokio::task::JoinHandle<()>)> = None;
    let mut held: Option<(Announcement, Announcer)> = None;
    let mut failed = (false, false);
    loop {
        let (no_discovery, no_direct) = {
            let p = ctx.policy.lock().expect("policy");
            (p.no_lan_discovery, p.no_lan_direct)
        };
        let visible = ctx.allow_lan.load(Ordering::Relaxed) && !no_discovery;
        let lan_id = ctx.lan_id.lock().expect("lan id").clone();
        // The listener: only for a visible computer whose rules allow it.
        let want_direct = visible && !no_direct && lan_id.is_some();
        match (want_direct, listener.is_some()) {
            (true, false) => match direct::listener(&identity) {
                Ok(endpoint) => {
                    let port = endpoint.local_addr().map(|a| a.port()).unwrap_or(0);
                    info!(port, "listening for direct connections on the local network");
                    let accept = tokio::spawn(accept(ctx.clone(), endpoint.clone()));
                    listener = Some((endpoint, accept));
                    failed.1 = false;
                }
                Err(e) => {
                    if !failed.1 {
                        warn!("no direct connections on the local network: {e:#}");
                    }
                    failed.1 = true;
                }
            },
            (false, true) => {
                if let Some((endpoint, accept)) = listener.take() {
                    accept.abort();
                    endpoint.close(0u32.into(), b"direct connections off");
                    info!("no longer listening for direct connections");
                }
            }
            _ => {}
        }
        let wanted = match (visible, lan_id) {
            (true, Some(lan_id)) => {
                let port = listener.as_ref().and_then(|(e, _)| e.local_addr().ok()).map_or(0, |a| a.port());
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
        if held.as_ref().map(|(a, _)| a) != wanted.as_ref() {
            // Withdrawn first: the new one has the same name on the network.
            let was = held.take().is_some();
            match wanted {
                Some(a) => match nuvira_discovery::announce(&a).await {
                    Ok(announcer) => {
                        info!(direct = a.port != 0, "announced on the local network");
                        held = Some((a, announcer));
                        failed.0 = false;
                    }
                    Err(e) => {
                        if !failed.0 {
                            warn!("not announced on the local network: {e:#}");
                        }
                        failed.0 = true;
                    }
                },
                None if was => info!("no longer announced on the local network"),
                None => {}
            }
        }
        tokio::select! {
            () = ctx.lan_wake.notified() => {}
            () = tokio::time::sleep(RECHECK) => {}
        }
    }
}

async fn accept(ctx: Arc<SessionContext>, endpoint: quinn::Endpoint) {
    while let Some(incoming) = endpoint.accept().await {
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
/// with unattended access the permanent one and those of the access profiles.
fn secrets(ctx: &SessionContext) -> Vec<AgentSecret> {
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
    out.truncate(direct::MAX_SECRETS);
    out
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
    let viewer_id =
        if nuvira_discovery::valid_id(&hello.viewer_id) { hello.viewer_id } else { String::new() };
    let viewer_name: String = hello.viewer_name.chars().filter(|c| !c.is_control()).take(64).collect();
    let verified =
        !viewer_id.is_empty() && load_viewers(ctx).get(&viewer_id) == Some(&nuvira_secret::hex(&key));
    // Wrong passwords are counted by the viewer's key: its ID is only a claim.
    let guess_key = format!("lan:{}", nuvira_secret::hex(&key));
    info!(%peer, viewer = viewer_id, verified, "direct connection on the local network");
    if ctx.guesses.lock().expect("guesses").check(&guess_key).is_some() {
        refuse(conn, &mut tx, WRONG_PASSWORD).await;
        anyhow::bail!(WRONG_PASSWORD);
    }
    if ctx.busy.load(Ordering::Relaxed) > 0 || ctx.attempts.load(Ordering::Relaxed) >= MAX_PENDING_SESSIONS {
        // Said before any password is asked: nothing secret is at stake (a shared
        // session is joined only through the server).
        refuse(conn, &mut tx, "@agent.busy").await;
        anyhow::bail!("@agent.busy");
    }
    let started =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
    let request = Request {
        viewer_id: viewer_id.clone(),
        viewer_name: viewer_name.clone(),
        limits: Default::default(),
        join: false,
    };
    let session_id = format!("lan-{}", nuvira_secret::random_password());
    let local = || LocalReport { viewer_id: viewer_id.clone(), viewer_name: viewer_name.clone(), started };
    ctx.attempts.fetch_add(1, Ordering::Relaxed);
    let mut outcome = Outcome { direct: true, ..Default::default() };
    let proved = direct::agent_exchange(conn, &mut tx, &mut rx, &secrets(ctx)).await;
    let proved = match proved {
        Ok(p) => p,
        Err(e) => {
            after_session(ctx, &request, session_id, &outcome, Err(e), Some(local()));
            anyhow::bail!("exchange failed");
        }
    };
    if proved.is_none() {
        info!(viewer = viewer_id, "direct connection: no password proven");
        ctx.guesses.lock().expect("guesses").wrong(&guess_key);
        *outcome.access.lock().expect("access") = "wrong_password";
        refuse(conn, &mut tx, WRONG_PASSWORD).await;
        after_session(ctx, &request, session_id, &outcome, Ok(()), Some(local()));
        anyhow::bail!(WRONG_PASSWORD);
    }
    direct::send_result(&mut tx, Ok(())).await?;
    let result = async {
        let streams = control_channel(conn).await?;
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
            joined: AtomicBool::new(false),
            throttled: AtomicBool::new(false),
            end_reason: AtomicBool::new(false),
            signin_reconnect: AtomicBool::new(false),
            local: Some(LocalViewer { guess_key: guess_key.clone(), verified }),
            // No reconnection token without the server (`resume`).
            viewer_key: None,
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
