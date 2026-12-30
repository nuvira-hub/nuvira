//! The agent registered with nuvira-server: the signalling loop that answers its
//! messages, and the sessions that arrive through it (direct or relayed).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use nuvira_transport::Fingerprint;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

use crate::ending::{EndedBy, closed_normally};
use crate::policy::{lock_after, set_policy};
use crate::{
    AgentCommand, AgentEvent, Gate, MAX_PENDING_SESSIONS, Request, ServerOptions, SessionContext, access,
    camera, credentials, inventory, normal_end, random_password, reopen, session, shared, stats, switches,
    watched,
};

/// While signalling goes through the WebSocket fallback, how often the agent looks
/// whether UDP gets through again (a firewall or a proxy fixed since). Tests set
/// another period in seconds with `NUVIRA_UDP_RECHECK`.
fn udp_recheck_every() -> Duration {
    std::env::var("NUVIRA_UDP_RECHECK")
        .ok()
        .and_then(|s| s.parse().ok())
        .filter(|&s: &u64| s > 0)
        .map_or(Duration::from_secs(10 * 60), Duration::from_secs)
}

/// [`signal_loop`] ends to connect again over UDP, which answers again: not a
/// loss of the server (no "offline", no wait before reconnecting).
#[derive(Debug)]
pub(crate) struct BackToUdp;

impl std::fmt::Display for BackToUdp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UDP answers again: reconnecting without the WebSocket")
    }
}

impl std::error::Error for BackToUdp {}

/// Nothing would notice the connection to the server going away for a moment: no
/// session in progress or arriving (also on the local network), nobody asked at
/// the PC, no network scan running, no support request waiting in the queue.
fn quiet(ctx: &SessionContext, accepted: &HashMap<String, Request>, scanning: bool) -> bool {
    ctx.busy.load(Ordering::Relaxed) == 0
        && ctx.attempts.load(Ordering::Relaxed) == 0
        && accepted.is_empty()
        && !scanning
        && ctx.waiting.lock().expect("waiting").is_none()
        && ctx.pending.lock().expect("requests").is_empty()
        && ctx.camera_pending.lock().expect("camera requests").is_empty()
        && ctx.support_ticket.lock().expect("support").is_none()
}

/// Ticket of a support request: 128 random bits in hex.
fn support_ticket() -> String {
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("random generator");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new support request: `name` is this computer's, `user_name` and `user_email`
/// the person's who asks ("" not given). Kept in `ctx.support_request` as sent, so
/// that the request asked again after a reconnection says the same.
fn support_request(
    ticket: String,
    device_name: &str,
    message: String,
    invite: String,
    user_name: String,
    user_email: String,
) -> nuvira_proto::v1::SupportRequest {
    nuvira_proto::v1::SupportRequest {
        ticket,
        name: device_name.to_string(),
        message,
        cancel: false,
        invite,
        user_name,
        user_email,
    }
}

/// What the report to the server says about a session, filled while it runs.
#[derive(Default)]
pub(crate) struct Outcome {
    /// The viewer authenticated and this was the session in progress ([`Gate::claim`]):
    /// the computer stays busy until the end is handled.
    pub(crate) claimed: bool,
    /// A guest joined the session in progress ([`Gate::joined`]).
    pub(crate) joined: bool,
    pub(crate) connected: Option<std::time::Instant>,
    pub(crate) direct: bool,
    pub(crate) access: std::sync::Mutex<&'static str>,
}

/// `ways`: which ways to the server this network cuts; `online` gets the way and
/// the moment the registration was done, for [`nuvira_transport::ways::Ways::after`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn signal_loop(
    ctx: &Arc<SessionContext>,
    opts: &ServerOptions,
    identity: &Arc<nuvira_transport::identity::Identity>,
    server: SocketAddr,
    expected: Option<Fingerprint>,
    commands: &mut mpsc::UnboundedReceiver<AgentCommand>,
    ways: &mut nuvira_transport::ways::Ways,
    online: &mut Option<nuvira_transport::ways::Online>,
) -> Result<()> {
    use nuvira_proto::v1::{Accept, Reject, client_message, server_message};
    let device_name = nuvira_transport::device_name();
    let ws_url = opts
        .server_ws
        .clone()
        .unwrap_or_else(|| nuvira_transport::ws::default_url(&opts.server_name, server));
    let mut signal = nuvira_transport::signal::connect_avoiding(
        server,
        &ws_url,
        opts.transport,
        ways.avoid(),
        expected,
        identity,
        &nuvira_transport::signal::DeviceInfo {
            name: &device_name,
            reachable: true,
            alias: std::fs::read_to_string(ctx.access_dir.join(ALIAS_FILE))
                .ok()
                .map(|a| a.trim().to_string()),
        },
    )
    .await?;
    *online = Some(ways.registered(&signal.transport));
    let websocket = matches!(signal.transport, nuvira_transport::ServerTransport::WebSocket(_));
    if let nuvira_transport::ServerTransport::WebSocket(url) = &signal.transport {
        info!("connected to nuvira-server through the WebSocket {url}");
    }
    if expected.is_none() {
        nuvira_transport::signal::known_server::remember(&opts.server_name, &signal.server_fingerprint)?;
        info!(
            "nuvira-server fingerprint remembered: {}",
            nuvira_transport::fingerprint_hex(&signal.server_fingerprint)
        );
    }
    let id = signal.device_id.clone();
    info!("registered on {}: ID {} {} {}", opts.server_name, &id[..3], &id[3..6], &id[6..]);
    // The service's agent says it is ready once it can also show the screen
    // quickly (`signout::registered`).
    #[cfg(windows)]
    crate::signout::registered(&ctx.config, ctx.unattended);
    // The relay's address of the other IP family (IPv6 next to IPv4), for the
    // direct path of the sessions: resolved at every connection to the server.
    let relay_alt = match signal.transport {
        nuvira_transport::ServerTransport::Udp => {
            nuvira_transport::other_family(&opts.server_name, server).await
        }
        nuvira_transport::ServerTransport::WebSocket(_) => None,
    };
    // The ID on this server, kept for the local network (announced also while the
    // server cannot be reached, crate::lan) before the rules, which are kept too.
    crate::lan::registered(ctx, &signal.device_id, &signal.server_fingerprint);
    set_policy(ctx, signal.policy);
    crate::lan::set_console_access(ctx, signal.console_access);
    if let Some(path) = &opts.info_file {
        // In automated tests the viewer reads ID and password from here.
        let password = ctx.password.lock().expect("password").clone();
        std::fs::write(path, format!("{id} {password}"))?;
    }
    // On a network that cuts the connections "ready" waits until this one holds.
    let ready = || {
        let _ = ctx.events.send(AgentEvent::Online { device_id: id.clone(), websocket });
    };
    let mut announced = ways.hold().is_zero();
    if announced {
        ready();
    }
    let proved = tokio::time::sleep(ways.hold());
    tokio::pin!(proved);
    if !signal.alias_error.is_empty() {
        warn!(error = signal.alias_error, "alias refused by the server");
    }
    keep_alias(&ctx.access_dir, &signal.alias, &signal.alias_error);
    let _ =
        ctx.events.send(AgentEvent::Alias { alias: signal.alias.clone(), error: signal.alias_error.clone() });

    let mut accepted: HashMap<String, Request> = HashMap::new();
    // Reports of sessions that ended while the server was unreachable go first.
    let mut reports = ctx.reports.rx.lock().await;
    // The answers of the sessions to saved credentials (S6), also those given
    // while the server was unreachable.
    let mut credential_results = ctx.credentials.results.lock().await;
    // Light RMM: the inventory goes only to a server that asks for it.
    let send_inventory = signal.features.iter().any(|f| f == "pro.inventory");
    *ctx.features.lock().expect("features") = signal.features.clone();
    // Error reports: to a server that keeps them, one at a time between the rest.
    let mut error_reports =
        crate::error_reports::Outbox::registered(ctx, &opts.server_name, &signal.features);
    let mut inventory_tick = tokio::time::interval(inventory::INTERVAL);
    // The inventory is collected in a task of its own (the disks' health may
    // take a second): the loop never waits for it.
    let (inventory_tx, mut inventory_rx) = mpsc::channel::<nuvira_proto::v1::Inventory>(1);
    let collect_inventory = || {
        let tx = inventory_tx.clone();
        tokio::spawn(async move {
            if let Ok(inv) = tokio::task::spawn_blocking(inventory::collect).await {
                let _ = tx.send(inv).await;
            }
        });
    };
    // Diagnostics (S3): refreshed in the background; an inventory goes at once
    // when their first round is done and when the software changes. The
    // software list follows the inventory in parts, one every PART_PACE.
    let mut diagnostics_changed = send_inventory
        .then(|| crate::diagnostics::changes(&crate::error_reports::folder(ctx), &ctx.access_dir));
    let mut software = crate::diagnostics::Sending::default();
    let mut part_tick = tokio::time::interval(crate::diagnostics::PART_PACE);
    part_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The server stores a changed inventory only FOLLOWUP_GAP after the
    // previous one (and an unchanged one every 5 minutes): a follow-up asked
    // sooner waits for it.
    let mut last_inventory: Option<tokio::time::Instant> = None;
    let mut followup: Option<tokio::time::Instant> = None;
    // Network scans asked by the server (NuviraHub Pro): one at a time, the result
    // sent when it ends.
    let (scan_tx, mut scan_rx) = mpsc::channel::<nuvira_proto::v1::NetworkScan>(1);
    let mut scanning: Option<tokio::task::JoinHandle<()>> = None;
    // On the WebSocket chosen by `Auto`: back to UDP when it answers again, between
    // sessions (udp_recheck_every).
    let recheck_udp = websocket && opts.transport == nuvira_transport::signal::TransportMode::Auto;
    // Less often where UDP came back only to be cut again.
    let every = udp_recheck_every() * ways.udp_look_factor();
    let mut udp_recheck = tokio::time::interval_at(tokio::time::Instant::now() + every, every);

    // A support request still open from the last connection (a network cut, the
    // server restarted): the server dropped it when this device went away, so it is
    // asked again with the same ticket; the server gives it back its place.
    let open_ticket = ctx.support_ticket.lock().expect("support").clone();
    let resend = ctx
        .support_request
        .lock()
        .expect("support")
        .clone()
        .filter(|r| open_ticket.as_deref() == Some(r.ticket.as_str()));
    if let Some(request) = resend {
        info!("support request still open: asked again after reconnecting");
        signal.tx.send(client_message::Msg::SupportRequest(request)).await?;
    }

    loop {
        let reply = tokio::select! {
            () = &mut proved, if !announced => {
                ready();
                announced = true;
                None
            }
            Some(report) = reports.recv() => Some(client_message::Msg::SessionReport(report)),
            Some(result) = credential_results.recv() => Some(client_message::Msg::CredentialResult(result)),
            Some(scan) = scan_rx.recv() => Some(client_message::Msg::NetworkScan(scan)),
            _ = std::future::ready(()), if error_reports.has_next() => {
                error_reports.next().map(client_message::Msg::ErrorReport)
            }
            _ = udp_recheck.tick(), if recheck_udp => {
                let busy = || !quiet(ctx, &accepted, scanning.as_ref().is_some_and(|s| !s.is_finished()));
                if busy() {
                    None
                } else if nuvira_transport::signal::udp_answers(server).await && !busy() {
                    info!("nuvira-server answers over UDP again: leaving the WebSocket");
                    return Err(BackToUdp.into());
                } else {
                    None
                }
            }
            _ = inventory_tick.tick(), if send_inventory => {
                collect_inventory();
                None
            }
            Ok(()) = async { diagnostics_changed.as_mut().expect("guarded").changed().await },
                if diagnostics_changed.is_some() =>
            {
                let earliest = last_inventory.map(|t| t + crate::diagnostics::FOLLOWUP_GAP);
                let now = tokio::time::Instant::now();
                followup = Some(earliest.map_or(now, |t| t.max(now)));
                None
            }
            _ = async { tokio::time::sleep_until(followup.expect("guarded")).await }, if followup.is_some() => {
                followup = None;
                collect_inventory();
                None
            }
            Some(mut inv) = inventory_rx.recv() => {
                software.fill(&mut inv, &crate::diagnostics::snapshot());
                part_tick.reset();
                last_inventory = Some(tokio::time::Instant::now());
                Some(client_message::Msg::Inventory(inv))
            }
            _ = part_tick.tick(), if software.pending() => {
                software.next_part().map(client_message::Msg::Software)
            }
            msg = signal.rx.recv() => match msg? {
                Some(server_message::Msg::Policy(policy)) => {
                    set_policy(ctx, policy);
                    ctx.lan_wake.notify_one();
                    None
                }
                Some(server_message::Msg::ConsoleAccess(access)) => {
                    crate::lan::set_console_access(ctx, Some(access));
                    None
                }
                Some(server_message::Msg::ScanNetwork(request)) => {
                    if scanning.as_ref().is_some_and(|s| !s.is_finished()) {
                        Some(client_message::Msg::NetworkScan(nuvira_proto::v1::NetworkScan {
                            request_id: request.request_id,
                            error: "@rmm.scan_busy".into(),
                            ..Default::default()
                        }))
                    } else {
                        let tx = scan_tx.clone();
                        scanning = Some(tokio::spawn(async move {
                            let _ = tx.send(crate::netscan::scan(request).await).await;
                        }));
                        None
                    }
                }
                Some(server_message::Msg::Incoming(inc)) => {
                    // A technician got here: it works.
                    if !std::mem::replace(&mut announced, true) {
                        ready();
                    }
                    let mut request = Request {
                        viewer_id: inc.viewer_id,
                        viewer_name: inc.viewer_name,
                        limits: inc.limits.unwrap_or_default(),
                        join: false,
                        viewer_account: inc.viewer_account,
                    };
                    info!("connection request from {} ({})", request.viewer_name, request.viewer_id);
                    if !request.viewer_account.is_empty() {
                        info!(account = request.viewer_account, "the viewer's account on the server");
                    }
                    if request.limits != Default::default() {
                        info!(limits = ?request.limits, "limits of this session");
                    }
                    let retry = ctx
                        .waiting
                        .lock()
                        .expect("waiting")
                        .as_ref()
                        .filter(|(viewer, _)| *viewer == request.viewer_id)
                        .map(|(_, cancel)| cancel.clone());
                    if let Some(cancel) = retry {
                        info!("same viewer again: its previous attempt is abandoned");
                        cancel.notify_one();
                        accepted.insert(inc.session_id.clone(), request);
                        Some(client_message::Msg::Accept(Accept { session_id: inc.session_id }))
                    } else if ctx.busy.load(Ordering::Relaxed) > 0
                        && (shared::can_join(ctx)
                            || ctx.hosts.longest_silence().is_some_and(|s| s >= reopen::HOST_QUIET))
                    {
                        // Another viewer joins the session in progress, after the same
                        // access control. Unless that session is closing (its first
                        // viewer silent, also when it is this same viewer back before
                        // the loss was noticed, MT-P2-12 F1): then, once its Hello says
                        // whether it waits, it is refused before its password
                        // (`shared::guest_session`, reopen::previous_closing).
                        info!("a session is in progress: this viewer would join it");
                        request.join = true;
                        accepted.insert(inc.session_id.clone(), request);
                        Some(client_message::Msg::Accept(Accept { session_id: inc.session_id }))
                    } else if ctx.busy.load(Ordering::Relaxed) > 0
                        || ctx.attempts.load(Ordering::Relaxed) >= MAX_PENDING_SESSIONS
                    {
                        if ctx.busy.load(Ordering::Relaxed) == 0 {
                            warn!("too many connections waiting for their password: refused as busy");
                        }
                        Some(client_message::Msg::Reject(Reject {
                            session_id: inc.session_id,
                            reason: "@agent.busy".into(),
                        }))
                    } else {
                        // Not busy until the viewer has authenticated (Gate::claim): one that
                        // never does cannot keep the others out. Confirmation by the person
                        // at the PC, if needed, comes after the password.
                        accepted.insert(inc.session_id.clone(), request);
                        Some(client_message::Msg::Accept(Accept { session_id: inc.session_id }))
                    }
                }
                Some(server_message::Msg::Route(route)) => {
                    let request = accepted.remove(&route.session_id);
                    let p2p_route = nuvira_transport::p2p::Route {
                        relay: server,
                        transport: signal.transport.clone(),
                        token: route.relay_token.as_slice().try_into().context("invalid relay token")?,
                        peer_public_key: route
                            .peer_public_key
                            .as_slice()
                            .try_into()
                            .context("invalid viewer key")?,
                        role: nuvira_transport::p2p::Role::Agent,
                        relay_alt,
                    };
                    let Some(request) = request else {
                        // Only routes of requests accepted here: their limits are known.
                        warn!("route of a session not accepted here: ignored");
                        continue;
                    };
                    let join = request.join;
                    if !join {
                        ctx.attempts.fetch_add(1, Ordering::Relaxed);
                    }
                    let (ctx, identity) = (ctx.clone(), identity.clone());
                    let session_id = route.session_id.clone();
                    tokio::spawn(async move {
                        let mut request = request;
                        let mut outcome = Outcome::default();
                        let result = relayed_session(&ctx, &identity, &p2p_route, &mut request, &session_id, &mut outcome).await;
                        // A viewer let in through the server: its key is known for
                        // a direct connection without the server (crate::lan).
                        if outcome.claimed {
                            crate::lan::remember_viewer(&ctx, &request.viewer_id, &p2p_route.peer_public_key);
                        }
                        after_session(&ctx, &request, session_id, &outcome, result, None);
                    });
                    None
                }
                Some(server_message::Msg::Wake(wake)) => {
                    tokio::task::spawn_blocking(move || inventory::wake(&wake.macs));
                    None
                }
                Some(server_message::Msg::AliasState(state)) => {
                    info!(alias = state.alias, error = state.error, "alias on the server");
                    keep_alias(&ctx.access_dir, &state.alias, &state.error);
                    let _ = ctx.events.send(AgentEvent::Alias { alias: state.alias, error: state.error });
                    None
                }
                Some(server_message::Msg::SupportStatus(status)) => {
                    if status.closed {
                        *ctx.support_ticket.lock().expect("support") = None;
                    }
                    if !status.error.is_empty() {
                        warn!(error = status.error, "support request refused");
                    }
                    let _ = ctx.events.send(AgentEvent::Support {
                        position: status.position,
                        taken_by: status.taken_by,
                        closed: status.closed,
                        error: status.error,
                        invited_by: status.invited_by,
                    });
                    None
                }
                // Saved credentials (S6): to the session named, which answers;
                // never logged but for the request, the session and the name.
                Some(server_message::Msg::Credential(credential)) => {
                    let request = credentials::Request::from(credential);
                    info!(
                        request_id = request.request_id,
                        session_id = request.session_id,
                        name = request.name,
                        "saved credential to type"
                    );
                    let (request_id, session_id) = (request.request_id.clone(), request.session_id.clone());
                    let refused = ctx.credentials.route(request, credentials::unix_now());
                    if let Some(r) = &refused {
                        info!(request_id, session_id, error = r.error, "saved credential refused");
                    }
                    refused.map(client_message::Msg::CredentialResult)
                }
                Some(server_message::Msg::ErrorReportStored(stored)) => {
                    error_reports.stored(ctx, &stored.id);
                    None
                }
                Some(server_message::Msg::Error(e)) => {
                    warn!("nuvira-server: {}", e.message);
                    None
                }
                Some(_) => None,
                None => bail!("nuvira-server closed the connection"),
            },
            cmd = commands.recv() => match cmd {
                Some(AgentCommand::RequestSupport { message, invite, user_name, user_email }) => {
                    let ticket = support_ticket();
                    *ctx.support_ticket.lock().expect("support") = Some(ticket.clone());
                    info!(invitation = !invite.is_empty(), "support requested");
                    let request = support_request(ticket, &device_name, message, invite, user_name, user_email);
                    *ctx.support_request.lock().expect("support") = Some(request.clone());
                    Some(client_message::Msg::SupportRequest(request))
                }
                Some(AgentCommand::SetAlias { alias }) => {
                    // Kept once the server takes it (AliasState).
                    let alias = alias.trim().to_lowercase();
                    Some(client_message::Msg::SetAlias(nuvira_proto::v1::SetAlias { alias }))
                }
                Some(AgentCommand::SendErrorReports { reports }) => {
                    error_reports.add_from_app(ctx, reports);
                    None
                }
                Some(AgentCommand::CancelSupport) => {
                    *ctx.support_ticket.lock().expect("support") = None;
                    info!("support request withdrawn");
                    Some(client_message::Msg::SupportRequest(nuvira_proto::v1::SupportRequest {
                        cancel: true,
                        ..Default::default()
                    }))
                }
                // The rest is answered here without the server, also while it cannot be
                // reached (serve_via_server pumps them through local_command first).
                Some(other) => {
                    let _ = local_command(ctx, other);
                    None
                }
                None => return Ok(()),
            },
        };
        if let Some(reply) = reply {
            let report = match &reply {
                client_message::Msg::SessionReport(r) => Some(r.clone()),
                _ => None,
            };
            if let Err(e) = signal.tx.send(reply).await {
                // Kept for the next connection.
                if let Some(report) = report {
                    let _ = ctx.reports.tx.send(report);
                }
                return Err(e);
            }
        }
    }
}

/// The person's commands answered by the agent itself, with or without the server:
/// a connection request on the local network is accepted (or a session ended, the
/// password renewed) also while the server cannot be reached. Gives back those that
/// go to the server (support requests, alias, error reports), kept for when it
/// answers.
pub(crate) fn local_command(ctx: &Arc<SessionContext>, command: AgentCommand) -> Option<AgentCommand> {
    match command {
        AgentCommand::Respond { session_id, accept } => {
            if let Some(answer) = ctx.pending.lock().expect("requests").remove(&session_id) {
                let _ = answer.send(accept);
            }
        }
        AgentCommand::RespondCamera { request_id, accept, no_app } => {
            let reply = match (accept, no_app) {
                (_, true) => camera::Reply::NoApp,
                (true, false) => camera::Reply::Allow,
                (false, false) => camera::Reply::Refuse,
            };
            if !camera::respond(&ctx.camera_pending, &request_id, reply) {
                info!(request_id, "answer to a camera question no longer pending");
            }
        }
        AgentCommand::RespondElevate { request_id, accept } => {
            if !ctx.elevation.as_ref().is_some_and(|e| e.respond(&request_id, accept)) {
                info!(request_id, "answer to continue as administrator no longer pending");
            }
        }
        AgentCommand::Chat { text } => {
            if let Some(chat) = ctx.chat.lock().expect("chat").as_ref() {
                let _ = chat.send(text);
            }
        }
        AgentCommand::NewPassword => {
            let password = random_password();
            *ctx.password.lock().expect("password") = password.clone();
            let _ = ctx.events.send(AgentEvent::Password { password });
        }
        AgentCommand::EndSession => {
            ctx.end_session.notify_waiters();
        }
        AgentCommand::AllowPrivacy { allow } => {
            if ctx.allow_privacy.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "privacy mode allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::AllowTunnel { allow } => {
            if ctx.allow_tunnel.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "tunnels allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::AllowPrint { allow } => {
            if ctx.allow_print.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "remote printing allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::LanVisible { visible } => {
            if ctx.allow_lan.swap(visible, Ordering::Relaxed) != visible {
                info!(visible, "announcement on the local network set by the person at the PC");
                ctx.save_permissions();
            }
            ctx.lan_wake.notify_one();
        }
        AgentCommand::AllowRecording { allow } => {
            if ctx.allow_recording.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "session recording allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::IdleMinutes { minutes } => {
            if ctx.idle_minutes.swap(minutes, Ordering::Relaxed) != minutes {
                info!(minutes, "sessions end after a time without activity, by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::MuteMicrophone { muted } => {
            info!(muted, "technician's microphone muted by the person at the PC");
            ctx.mic_muted.send_replace(muted);
        }
        AgentCommand::GetAccess => {
            let _ = ctx.events.send(AgentEvent::Access { view: access::View::of(&ctx.access_dir) });
        }
        AgentCommand::LockOnEnd { on } => {
            if ctx.lock_on_end.swap(on, Ordering::Relaxed) != on {
                info!(on, "lock at the end of sessions, by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::AllowTerminal { allow } => {
            if ctx.allow_terminal.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "remote terminal allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::AllowSystemTools { allow } => {
            if ctx.allow_system_tools.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "system tools allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::AllowCamera { allow } => {
            if ctx.allow_camera.swap(allow, Ordering::Relaxed) != allow {
                info!(allow, "remote camera allowed by the person at the PC");
                ctx.save_permissions();
            }
        }
        AgentCommand::Switch { name, on } => {
            let switches = ctx.switches.lock().expect("switches").clone();
            match (switches, switches::bit(&name)) {
                (Some(switches), Some(bit)) if switches.set(bit, on) => {
                    info!(name, on, "switched by the person at the PC for this session");
                }
                _ => warn!(name, "nothing to switch in this session"),
            }
        }
        AgentCommand::ErrorReportsChoice { send, project, stored, installation } => {
            crate::error_reports::keep_choice(ctx, send, project, stored, &installation);
        }
        other @ (AgentCommand::RequestSupport { .. }
        | AgentCommand::CancelSupport
        | AgentCommand::SetAlias { .. }
        | AgentCommand::SendErrorReports { .. }) => return Some(other),
    }
    None
}

/// The viewer's claims of a session on the local network without the server,
/// for its report ([`crate::lan`]).
pub(crate) struct LocalReport {
    pub(crate) viewer_id: String,
    pub(crate) viewer_name: String,
    pub(crate) started: i64,
}

/// What follows the end of a session (routed by the server or on the local
/// network): its report for the server, how it ended for an automatic reopen,
/// the lock wanted at the end and the computer free again.
pub(crate) fn after_session(
    ctx: &SessionContext,
    request: &Request,
    session_id: String,
    outcome: &Outcome,
    result: Result<()>,
    local: Option<LocalReport>,
) {
    let join = request.join;
    if let Err(e) = &result {
        warn!("session ended: {e:#}");
    }
    // How it ended, for an automatic reopen by the same viewer: only
    // sessions that got in (the first viewer's, once claimed; a
    // guest's, once joined). A guest refused before that (the session in
    // progress closing, busy, a wrong password) did not end a session: its
    // "@agent..." refusal recorded as a normal end made the next automatic
    // reopen of the same viewer (the web page back from the background asking
    // again after "@agent.previous_closing") refused as ended at the computer.
    if outcome.claimed || (join && outcome.joined) {
        ctx.ends.record(&request.viewer_id, reopen::Ended::of(&result));
    }
    // A session that reopened a lost one with its token and failed before its
    // picture (the screen's stream did not start, a portal that did not answer):
    // the token is good again for the same viewer, for the time left (`resume`).
    // Before the computer is free again: the viewer's next try finds it back.
    // Any other end (the person at the computer ended it, the access rules
    // refused it, the viewer closed it) spends it: that end is final.
    if result.is_err() && ctx.resume.gave_back(&session_id) {
        info!(
            session_id,
            "the session reopened with the reconnection token failed before its picture: the token stays good for its viewer"
        );
    } else {
        ctx.resume.spent(&session_id);
    }
    // A first viewer's session whose connection was lost can be reopened by its
    // viewer for a while, with its token; any other end makes the token worthless.
    // On Windows, so can a session closed because the agent leaves (a sign-out, a
    // sign-in at the sign-in screen): the record goes to the next agent
    // (`resume`), and the viewer comes back to it with its token.
    if outcome.claimed {
        let leaving = cfg!(windows) && ctx.leaving.lock().expect("leaving").is_some();
        let lost = leaving || reopen::Ended::of(&result) == reopen::Ended::Lost;
        if ctx.resume.ended(&session_id, lost, std::time::Instant::now()) {
            info!(
                session_id,
                leaving,
                valid_s = crate::resume::RESUME_VALID.as_secs(),
                "connection lost: the viewer can reconnect to this session without a new confirmation for a while"
            );
            // At once: at a sign-out Windows ends the agent about half a second
            // after telling it.
            if leaving
                && ctx.unattended
                && !crate::SHUTTING_DOWN.load(std::sync::atomic::Ordering::Relaxed)
                && ctx.resume.hand_over(
                    &ctx.access_dir,
                    std::time::Instant::now(),
                    std::time::SystemTime::now(),
                )
            {
                info!("the session can be reopened by its viewer on the agent that comes next");
            }
        }
    }
    // The counters are reset when the session is claimed: a guest's
    // transfers are none (they stay the session's), and an attempt
    // that never authenticated had none.
    let counted = join || outcome.claimed;
    let usage = if counted { ctx.usage.now() } else { stats::UsageNow::default() };
    let (files_in, files_out, bytes_in, bytes_out) = match counted {
        true => (
            stats::FILES_IN.load(Ordering::Relaxed),
            stats::FILES_OUT.load(Ordering::Relaxed),
            stats::BYTES_IN.load(Ordering::Relaxed),
            stats::BYTES_OUT.load(Ordering::Relaxed),
        ),
        false => (0, 0, 0, 0),
    };
    let local =
        local.unwrap_or(LocalReport { viewer_id: String::new(), viewer_name: String::new(), started: 0 });
    let _ = ctx.reports.tx.send(nuvira_proto::v1::SessionReport {
        session_id,
        duration_s: outcome.connected.map_or(0, |t| t.elapsed().as_secs() as u32),
        direct: outcome.direct,
        access: outcome.access.lock().expect("access").to_string(),
        files_in,
        files_out,
        bytes_in,
        bytes_out,
        error: result
            .as_ref()
            .err()
            .filter(|e| !closed_normally(e))
            .map(|e| format!("{e:#}"))
            .unwrap_or_default(),
        local: local.started != 0,
        viewer_id: local.viewer_id,
        viewer_name: local.viewer_name,
        started: local.started,
        no_screen: usage.no_screen,
        terminal: usage.terminal,
        tunnels: usage.tunnels,
        processes_ended: usage.processes_ended,
        services_changed: usage.services_changed,
        camera: usage.camera,
        credentials: usage.credentials,
    });
    if !join {
        let ended = AgentEvent::SessionEnded { error: result.err().map(|e| format!("{e:#}")) };
        if outcome.claimed {
            lock_after(ctx, request, outcome.connected.is_some());
        }
        let mut claims = ctx.claims.lock().unwrap_or_else(|e| e.into_inner());
        ctx.attempts.fetch_sub(1, Ordering::Relaxed);
        if outcome.claimed {
            ctx.busy.fetch_sub(1, Ordering::Relaxed);
            *claims = None;
            let _ = ctx.events.send(ended);
        } else if ctx.busy.load(Ordering::Relaxed) == 0 {
            // As before: nobody else is connected.
            lock_after(ctx, request, outcome.connected.is_some());
            let _ = ctx.events.send(ended);
        }
        // Otherwise an attempt that never authenticated ended while another
        // viewer's session goes on: the app is not told (it would close that one).
    }
}

/// A request accepted to join the session in progress (`Incoming`) whose
/// session has ended by the time its viewer connected: it becomes a session of
/// its own, as the viewer's next request would. Refused instead ("ended
/// meanwhile", `shared::guest_session`), the viewer asked again 1-2 s later
/// (LAB 2026-12-18: the old session timed out at 21:04:48.90, this refusal at
/// 49.18, connected at 51.15).
fn joins_nothing(ctx: &SessionContext, request: &Request) -> bool {
    request.join
        && ctx.busy.load(Ordering::Relaxed) == 0
        && ctx.shared.lock().expect("shared").is_none()
        && ctx.attempts.load(Ordering::Relaxed) < MAX_PENDING_SESSIONS
}

async fn relayed_session(
    ctx: &SessionContext,
    identity: &nuvira_transport::identity::Identity,
    route: &nuvira_transport::p2p::Route,
    request: &mut Request,
    session_id: &str,
    outcome: &mut Outcome,
) -> Result<()> {
    let endpoint = nuvira_transport::p2p::agent_endpoint(identity, route).await?;
    // The viewer may open several connections (direct and through the relay): the one
    // it opens the control channel on counts; it closes the others itself.
    let (tx, mut rx) = mpsc::channel(2);
    let acceptor = {
        let endpoint = endpoint.clone();
        tokio::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(conn) = incoming.await else { return };
                    if let Ok(streams) = conn.accept_bi().await {
                        let _ = tx.send((conn, streams)).await;
                    }
                });
            }
        })
    };
    let cancel = Arc::new(Notify::new());
    *ctx.waiting.lock().expect("waiting") = Some((request.viewer_id.clone(), cancel.clone()));
    let connected = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(20), rx.recv()) => {
            r.context("the viewer did not connect within 20 s").map(|c| c.context("endpoint closed"))
        }
        () = cancel.notified() => Err(anyhow::anyhow!("the viewer asked again before connecting")),
    };
    {
        let mut waiting = ctx.waiting.lock().expect("waiting");
        if waiting.as_ref().is_some_and(|(_, c)| Arc::ptr_eq(c, &cancel)) {
            *waiting = None;
        }
    }
    acceptor.abort();
    let (conn, streams) = connected??;
    if joins_nothing(ctx, request) {
        info!(
            "the session in progress ended before this viewer connected: a session of its own instead of joining it"
        );
        request.join = false;
        ctx.attempts.fetch_add(1, Ordering::Relaxed);
    }
    let request = &*request;
    // Known as a host while it runs (a guest is not one).
    let _host = (!request.join).then(|| ctx.hosts.add(&conn));
    let remote = nuvira_transport::p2p::canonical(conn.remote_address());
    let direct = remote != route.relay;
    outcome.connected = Some(std::time::Instant::now());
    outcome.direct = direct;
    info!(
        "viewer connected {} ({remote})",
        match (direct, remote.is_ipv6()) {
            (true, true) => "directly over IPv6",
            (true, false) => "directly over IPv4",
            (false, _) => "through the relay",
        }
    );
    let gate = Gate {
        ctx,
        session_id,
        request,
        direct,
        path: match (direct, &route.transport) {
            (true, _) => "direct",
            (false, nuvira_transport::ServerTransport::WebSocket(_)) => "websocket",
            (false, nuvira_transport::ServerTransport::Udp) => "relay",
        },
        access: &outcome.access,
        terminal_only: AtomicBool::new(false),
        no_screen: AtomicBool::new(false),
        profile_off: AtomicU16::new(0),
        handed_off: AtomicU16::new(0),
        permanent_given: AtomicBool::new(false),
        claimed: AtomicBool::new(false),
        joined: AtomicBool::new(false),
        throttled: AtomicBool::new(false),
        end_reason: AtomicBool::new(false),
        signin_reconnect: AtomicBool::new(false),
        local: None,
        viewer_key: Some(route.peer_public_key),
        auto_reconnect: AtomicBool::new(false),
        resumed: Default::default(),
    };
    let mut ended_by = EndedBy::Session;
    let result = {
        // Pinned here, not moved into the select: when the session is ended from
        // outside (the agent leaving, the person at the PC), the viewer gets the
        // close with its reason before the session is taken down (`run` dropped
        // at the end of this block). Taking it down ends its streams, and can
        // take seconds: at a sign-out the desktop's portal is going away. A
        // viewer that saw the streams end first ended the session without the
        // reason (the web page after 0.5 s, the desktop viewer at once), so it
        // never connected again to the sign-in screen's agent.
        let run = std::pin::pin!(async {
            match request.join {
                true => match watched(&conn, shared::guest_session(conn.clone(), streams, &gate)).await {
                    Err(e) => Err(crate::ending::stopped_then_closed(&conn, e).await),
                    ok => ok,
                },
                false => session(conn.clone(), streams, &ctx.config, Some(&gate), None).await,
            }
        });
        tokio::select! {
            r = run => r,
            () = crate::end_requested(ctx) => {
                ended_by = crate::ended_by_notice(ctx);
                crate::ending::close_and_flush(&endpoint, &gate.close_reason(&Ok(()), ended_by)).await;
                Ok(())
            }
        }
    };
    let result = normal_end(result);
    // The whole endpoint is closed: including a connection left over through the relay,
    // which would otherwise keep the agent "busy" until its timeout.
    endpoint.close(0u32.into(), &gate.close_reason(&result, ended_by));
    endpoint.wait_idle().await;
    if result.is_ok() {
        info!("session ended");
    }
    // The caller frees the computer, after locking it if wanted.
    outcome.claimed = gate.claimed.swap(false, Ordering::Relaxed);
    outcome.joined = gate.joined.load(Ordering::Relaxed);
    result
}

/// The alias the device keeps (next to the device key), sent at every registration.
const ALIAS_FILE: &str = "alias.txt";

/// Keeps the alias the server confirmed: a server that lost it gets it back at the
/// next registration. One that is not valid gives way to the server's (it never
/// will be); one taken stays, asked for again at every start.
fn keep_alias(dir: &std::path::Path, alias: &str, error: &str) {
    if !error.is_empty() && error != "@server.alias_invalid" {
        return;
    }
    let path = dir.join(ALIAS_FILE);
    if std::fs::read_to_string(&path).map(|a| a.trim().to_string()).unwrap_or_default() == alias {
        return;
    }
    let result = if alias.is_empty() { std::fs::remove_file(&path) } else { std::fs::write(&path, alias) };
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!("alias not saved: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A join accepted while a session was in progress becomes a session of its
    /// own once that session has ended; not while it goes on, nor with too many
    /// viewers waiting for their password, nor a request that never joined.
    #[test]
    fn a_join_to_a_session_that_ended_is_a_session_of_its_own() {
        let f = crate::gate::gate_characterisation::fixture("join-ended", false, false, None);
        let request = |join| Request {
            viewer_id: "1".into(),
            viewer_name: "T".into(),
            limits: Default::default(),
            join,
            viewer_account: String::new(),
        };
        assert!(joins_nothing(&f.ctx, &request(true)), "ended: nothing to join");
        assert!(!joins_nothing(&f.ctx, &request(false)), "not a join");
        f.ctx.busy.store(1, Ordering::Relaxed);
        assert!(!joins_nothing(&f.ctx, &request(true)), "in progress");
        f.ctx.busy.store(0, Ordering::Relaxed);
        f.ctx.attempts.store(MAX_PENDING_SESSIONS, Ordering::Relaxed);
        assert!(!joins_nothing(&f.ctx, &request(true)), "too many waiting");
    }

    #[test]
    fn support_request_carries_the_person() {
        let r = support_request(
            "t".into(),
            "PC-1",
            "help".into(),
            String::new(),
            "Anna Rossi".into(),
            "anna@example.com".into(),
        );
        assert_eq!(r.name, "PC-1");
        assert_eq!(r.user_name, "Anna Rossi");
        assert_eq!(r.user_email, "anna@example.com");
        assert!(!r.cancel);
        // Not given: empty, as before.
        let r =
            support_request("t".into(), "PC-1", String::new(), "code".into(), String::new(), String::new());
        assert_eq!((r.user_name.as_str(), r.user_email.as_str(), r.invite.as_str()), ("", "", "code"));
    }
}
