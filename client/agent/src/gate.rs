//! The access control of a session arriving from the server: the password, the
//! two-factor code, the support ticket or the hand-over token, the access rules and
//! the confirmation by the person at the PC.

use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use nuvira_proto::v1::{Auth, ControlMessage, Hello, control_message::Msg};
use nuvira_transport::{FramedRecv, FramedSend};
use tracing::{info, warn};

use crate::{
    AgentEvent, CODE_MAX_WRONG, CODE_REQUIRED, CODE_WINDOW, CONFIRM_TIMEOUT, ENDED_AT_COMPUTER, NOT_ALLOWED,
    RESTART_GIVEN_UP, Request, SessionContext, WRONG_PASSWORD, access, control, guesses, merge_limits,
    resume, same_secret, shared, stats, switches,
};

/// Checks the viewer's `Auth`. When the computer also wants a two-factor code and
/// the viewer did not send one, a viewer that can answer is asked for it
/// (`CodeRequired`) and everything is checked again with it; an older viewer is
/// told to update. `Err` only when the connection broke.
pub(crate) async fn authorize_with_code(
    gate: &Gate<'_>,
    mut given: Auth,
    viewer_two_factor: bool,
    viewer_protocol: u32,
    ctrl_tx: &mut FramedSend,
    ctrl_rx: &mut FramedRecv,
) -> Result<Result<(), String>> {
    // Viewers that know it are told when the person at the PC is being asked.
    let tells_pending = viewer_protocol >= nuvira_proto::v1::ProtocolVersion::ConfirmationPending as u32;
    // While the person at the PC is asked, the viewer's end of the connection is
    // watched: a technician who gives up closes the question at once.
    let verdict =
        gate.authorize_watching(&given, tells_pending.then_some(&mut *ctrl_tx), Some(&mut *ctrl_rx)).await;
    if !matches!(&verdict, Err(e) if e == CODE_REQUIRED) {
        return Ok(verdict);
    }
    if !viewer_two_factor {
        info!("two-factor code needed: the viewer cannot ask for it");
        // A key older viewers know: "protocol version not supported: update NuviraHub".
        return Ok(Err("@server.old_version".into()));
    }
    info!("password right: asking the viewer for the two-factor code");
    ctrl_tx.send(&control(Msg::CodeRequired(nuvira_proto::v1::CodeRequired {}))).await?;
    let code = match tokio::time::timeout(Duration::from_secs(180), ctrl_rx.recv::<ControlMessage>()).await {
        Ok(Ok(Some(ControlMessage { msg: Some(Msg::Auth(auth)) }))) => auth.code,
        Ok(Err(e)) => return Err(e),
        _ => return Ok(Err("@agent.no_code".into())),
    };
    given.code = code;
    Ok(gate.authorize_watching(&given, tells_pending.then_some(ctrl_tx), Some(ctrl_rx)).await)
}

/// Access control of a session arriving from the server: permanent password
/// (unattended access) or temporary password, with confirmation by the person
/// at the PC if required.
pub(crate) struct Gate<'a> {
    pub(crate) ctx: &'a SessionContext,
    pub(crate) session_id: &'a str,
    pub(crate) request: &'a Request,
    pub(crate) direct: bool,
    /// `direct`, `relay` or `websocket`, for the statistics log.
    pub(crate) path: &'static str,
    /// How access went, for the report to the server.
    pub(crate) access: &'a std::sync::Mutex<&'static str>,
    /// The viewer asked for a terminal only (set from its Hello).
    pub(crate) terminal_only: AtomicBool,
    /// A session without the screen with the system tools (terminal only and
    /// system tools in its Hello, both offered here): set from its Hello.
    pub(crate) no_screen: AtomicBool,
    /// Switches off because of the profile whose password was given ([`access`]).
    pub(crate) profile_off: AtomicU16,
    /// Switched off by the person at the PC in the session handed over to this
    /// viewer ([`crate::shared::Handover`]): off at the start here too.
    pub(crate) handed_off: AtomicU16,
    /// A permanent password was given, also when the person at the PC had to confirm
    /// it after (`access` is "confirmed" then).
    pub(crate) permanent_given: AtomicBool,
    /// This viewer's session is the one in progress ([`Gate::claim`]).
    pub(crate) claimed: AtomicBool,
    /// This viewer joined the session in progress as a guest (past its password
    /// and the confirmation; `shared::guest_session`).
    pub(crate) joined: AtomicBool,
    /// Refused as a wrong password without checking it ([`guesses`]): the
    /// connection is closed without the longer pause of a wrong password.
    pub(crate) throttled: AtomicBool,
    /// The viewer shows "@agent.ended_at_computer" as the end of the session
    /// (`Hello.end_reason`): the person at the PC's end is closed with that key.
    pub(crate) end_reason: AtomicBool,
    /// The viewer connects again by itself when the agent at the sign-in screen
    /// ends (`Hello.signin_reconnect`): that end is closed with "@agent.signin_left".
    pub(crate) signin_reconnect: AtomicBool,
    /// A direct connection on the local network without the server ([`crate::lan`]).
    pub(crate) local: Option<LocalViewer>,
    /// The viewer's device key, as the server vouched for it (sessions through
    /// the server) or as the TLS handshake of a direct connection on the local
    /// network proved it: a reconnection token is bound to it ([`resume`]).
    pub(crate) viewer_key: Option<nuvira_transport::identity::PublicKey>,
    /// The viewer reconnects by itself after a network loss (`Hello.auto_reconnect`).
    pub(crate) auto_reconnect: AtomicBool,
    /// This session reopens one whose connection was lost: what it gets back.
    pub(crate) resumed: std::sync::Mutex<Option<resume::Resumed>>,
}

/// The viewer of a direct connection without the server: its ID is what it
/// claims, believed only when its key is the one the server vouched for before.
pub(crate) struct LocalViewer {
    /// Wrong passwords are counted under this (the viewer's key).
    pub(crate) guess_key: String,
    pub(crate) verified: bool,
    /// The viewer takes reconnection tokens on the local network
    /// (`LanHello.takes_tokens`, after 0.99.17): only then is it given one.
    pub(crate) takes_tokens: bool,
}

/// A gate dropped with its claim still on (its session over) frees the computer.
impl Drop for Gate<'_> {
    fn drop(&mut self) {
        if self.claimed.swap(false, Ordering::Relaxed) {
            let mut claims = self.ctx.claims.lock().unwrap_or_else(|e| e.into_inner());
            self.ctx.busy.fetch_sub(1, Ordering::Relaxed);
            *claims = None;
        }
    }
}

/// The viewer left while the person at the PC was asked (`SessionReport.access`
/// "cancelled"): nobody reads it but the log.
pub(crate) const CANCELLED: &str = "@agent.request_cancelled";

/// Returns when the viewer's control stream ends or breaks: the technician
/// cancelled the request, or the connection was lost. Never with `None` (nothing
/// to watch). A viewer sends nothing while it waits for the answer: anything it
/// sends then is dropped. `FramedRecv::recv` is cancel-safe: dropping this future
/// when the person answers first loses no bytes.
async fn viewer_gone(viewer: Option<&mut FramedRecv>) {
    let Some(rx) = viewer else {
        return std::future::pending().await;
    };
    loop {
        match rx.recv::<ControlMessage>().await {
            Ok(Some(_)) => warn!("message from the viewer while the person at the PC is asked: ignored"),
            Ok(None) => {
                return info!("the viewer closed the connection while the person at the PC was asked");
            }
            Err(e) => {
                return info!("the viewer's connection ended while the person at the PC was asked: {e:#}");
            }
        }
    }
}

impl Gate<'_> {
    /// A viewer reopening by itself (`Hello.reopen`, the web page back from the
    /// background) a session that ended normally here (the person at the PC ended
    /// it while the page was suspended or stopped and never heard of it): refused,
    /// before its password is asked for or read (MT-P2-11 F2 case 1, MT-P2-12 F2).
    /// Called with every viewer's Hello: it also keeps `Hello.end_reason`.
    pub(crate) fn refuse_reopen(&self, hello: &Hello) -> Result<()> {
        self.end_reason.store(hello.end_reason, Ordering::Relaxed);
        self.signin_reconnect.store(hello.signin_reconnect, Ordering::Relaxed);
        self.auto_reconnect.store(hello.auto_reconnect, Ordering::Relaxed);
        if hello.reopen && self.ctx.ends.refuses_reopen(&self.request.viewer_id) {
            info!(viewer = self.request.viewer_id, "automatic reopen after a normal end: refused");
            bail!(ENDED_AT_COMPUTER);
        }
        Ok(())
    }

    /// How the session was let in: a reopened one (`Auth.resume`, a handover to
    /// the next agent) keeps how the first one was.
    /// This session gets a token to reconnect by itself after a network loss
    /// (`ResumeToken`, see `resume`): a first viewer that does it
    /// (`Hello.auto_reconnect`), whose device key is known (the server's word,
    /// or proven by the TLS handshake of a direct connection on the local
    /// network). On the local network only to a viewer that says it takes one
    /// there (`LanHello.takes_tokens`): a viewer of 0.99.17 would reconnect
    /// after a reset without `Hello.reopen`, so that a session the person at the
    /// PC ended would come back with a permanent password.
    pub(crate) fn gives_resume_token(&self) -> bool {
        !self.request.join
            && self.auto_reconnect.load(Ordering::Relaxed)
            && self.viewer_key.is_some()
            && self.local.as_ref().is_none_or(|l| l.takes_tokens)
    }

    pub(crate) fn first_access(&self) -> &'static str {
        let resumed = self.resumed.lock().expect("resumed").as_ref().map(|b| b.access);
        resumed.unwrap_or_else(|| *self.access.lock().expect("access"))
    }

    /// The same password lets this viewer in again after a restart of the
    /// computer without anyone there (permanent password or access profile, no
    /// confirmation): `RestartState.reconnect`.
    pub(crate) fn back_after_restart(&self) -> bool {
        matches!(self.first_access(), "permanent" | "profile")
    }

    /// Nobody but the person at the PC let this session in (their temporary password,
    /// their confirmation), at an agent of the service, which is SYSTEM on Windows:
    /// not the permanent password or a profile, nor an account of the server, which
    /// only an administrator gives. Such a session gets no more rights than that
    /// person's: they could be the technician too (doc 70, F-3). Not after "Continue
    /// as administrator", where an administrator's password was given.
    pub(crate) fn let_in_by_person(&self) -> bool {
        self.ctx.unattended
            && !self.permanent_given.load(Ordering::Relaxed)
            && !self.back_after_restart()
            && self.request.viewer_account.is_empty()
    }

    /// What this viewer reads when its session closes after ending `by` with
    /// `result`, after what its Hello said it shows.
    pub(crate) fn close_reason(&self, result: &Result<()>, by: crate::ending::EndedBy) -> Vec<u8> {
        crate::ending::close_reason_of(
            result,
            by,
            self.end_reason.load(Ordering::Relaxed),
            self.signin_reconnect.load(Ordering::Relaxed),
        )
    }

    /// From here this viewer's session is the one in progress (not for a guest):
    /// the computer is busy until it ends. Taken once the viewer's credentials are
    /// right, before the person at the PC is asked, so that they are asked about
    /// one viewer at a time. `Err` when another viewer authenticated first while
    /// both were connecting.
    fn claim(&self) -> Result<(), String> {
        if self.request.join || self.claimed.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut claims = self.ctx.claims.lock().unwrap_or_else(|e| e.into_inner());
        if self.ctx.busy.compare_exchange(0, 1, Ordering::Relaxed, Ordering::Relaxed).is_err() {
            info!("another viewer's session started first: refused as busy");
            return Err("@agent.busy".into());
        }
        *claims = self.viewer_key;
        self.claimed.store(true, Ordering::Relaxed);
        // The transfer counters of the report are this session's.
        stats::reset();
        self.ctx.usage.reset();
        Ok(())
    }

    /// `Err` with the reason to show to the viewer. Without watching the viewer's
    /// stream: the tests' entry; sessions go through [`authorize_with_code`].
    #[cfg(test)]
    async fn authorize(&self, auth: &Auth, pending: Option<&mut FramedSend>) -> Result<(), String> {
        self.authorize_watching(auth, pending, None).await
    }

    /// [`Gate::authorize`] that also watches `viewer_rx`, the viewer's control stream,
    /// while the person at the PC is asked: the viewer gone (the technician
    /// cancelled, or the connection broke) closes the question at once
    /// ([`viewer_gone`]).
    async fn authorize_watching(
        &self,
        auth: &Auth,
        pending: Option<&mut FramedSend>,
        viewer_rx: Option<&mut FramedRecv>,
    ) -> Result<(), String> {
        let ctx = self.ctx;
        if ctx.restarting.lock().expect("restarting").is_some_and(|t| t.elapsed() < RESTART_GIVEN_UP) {
            return Err("@agent.restarting".into());
        }
        let given = auth.password.as_str();
        let confirm_always = self.policy().confirm_always;
        let set = |access: &'static str| *self.access.lock().expect("access") = access;
        // The viewer reconnecting by itself after a network loss: with its token,
        // the session lost; without a valid one the password as usual, but never
        // a new question to the person at the PC.
        let reconnecting = !auth.resume.is_empty();
        if reconnecting {
            if self.request.join {
                // Only the first viewer's own session gets here (`shared` turns it
                // away before); another viewer's session is in progress.
                return Err("@agent.busy".into());
            }
            if let Some(reopened) = self.resume(auth) {
                return reopened;
            }
        }
        if ctx.only_resumed {
            // The agent that runs as administrator: the session handed over to it,
            // no password and nobody else (`elevate`).
            return Err(if reconnecting { resume::RECONNECT_EXPIRED } else { "@agent.busy" }.into());
        }
        let rules = access::AccessRules::load(&ctx.access_dir);
        if let Err(e) = &rules {
            warn!("rules of unattended access not read: {e}");
        }
        let viewer = match &self.local {
            Some(local) => local.guess_key.as_str(),
            None => self.request.viewer_id.as_str(),
        };
        // The ID the access list is checked against: none for a viewer on the local
        // network whose claim nobody vouched for (an access list refuses it).
        let listed = match &self.local {
            Some(local) if !local.verified => "",
            _ => self.request.viewer_id.as_str(),
        };
        // The viewer's account on the server (Pro), as the server checked it.
        let account = self.request.viewer_account.as_str();
        // The console's list of the server (A1) on the local network: the server
        // refuses the sessions it routes itself, before they get here.
        if self.local.is_some() && !crate::lan::console_allows(ctx, listed) {
            info!(viewer, "not among those the server's console allows to connect");
            set("not_allowed");
            return Err(NOT_ALLOWED.into());
        }
        // Who may connect, also with the temporary password when the rules say so.
        let attended_allowed = rules.as_ref().map_or(true, |r| r.allows(listed, account, true));
        if (!auth.handover.is_empty() || !auth.support_ticket.is_empty()) && !attended_allowed {
            info!(viewer, "this computer is not among those allowed to connect");
            set("not_allowed");
            return Err(NOT_ALLOWED.into());
        }
        // The guest a session was handed over to, with its token: the person at the
        // PC accepted it already (not asked again).
        if !auth.handover.is_empty() {
            let mut slot = ctx.handover.lock().expect("handover");
            let valid = !self.request.join
                && slot.as_ref().is_some_and(|h| {
                    h.at.elapsed() < shared::HANDOVER_VALID
                        && h.viewer_id == self.request.viewer_id
                        && same_secret(&auth.handover, &h.token)
                });
            if valid && let Some(h) = slot.take() {
                drop(slot);
                // What its own password allows, and what the person had switched off.
                self.profile_off.store(h.profile_off, Ordering::Relaxed);
                self.handed_off.store(h.off, Ordering::Relaxed);
                info!("access with the token of a session handed over");
                set("handover");
                return self.started();
            }
            set("wrong_password");
            return Err(WRONG_PASSWORD.into());
        }
        // The ticket of this device's support request, used once: it replaces the
        // password, never the consent of the person at the PC.
        let support = !auth.support_ticket.is_empty() && {
            let mut open = ctx.support_ticket.lock().expect("support");
            let matches = open.as_deref().is_some_and(|t| same_secret(&auth.support_ticket, t));
            if matches {
                *open = None;
            }
            matches
        };
        if support {
            info!("access with the support request's ticket: asking the person at the PC");
            // Served: "… is about to connect" goes away from the app, which else kept it
            // until the server forgets the taken request (10 minutes).
            let _ = ctx.events.send(AgentEvent::Support {
                position: 0,
                taken_by: String::new(),
                closed: true,
                error: String::new(),
                invited_by: String::new(),
            });
            set("support");
        } else if !auth.support_ticket.is_empty() {
            set("wrong_password");
            return Err("@agent.support_ticket_invalid".into());
        } else if let Some(refusal) = ctx.guesses.lock().expect("guesses").check(viewer) {
            // Before any password is checked (no PBKDF2), answered like a wrong one.
            match refusal {
                guesses::Refusal::Locked => info!(viewer, "too many wrong passwords from this viewer"),
                guesses::Refusal::Budget => info!(viewer, "too many wrong passwords: new viewer refused"),
            }
            self.throttled.store(true, Ordering::Relaxed);
            set("wrong_password");
            return Err(WRONG_PASSWORD.into());
        } else if let Some(profile) = self.permanent(given, rules.as_ref().ok()) {
            // A permanent password: the rules hold, and an unreadable file refuses it.
            let Ok(rules) = &rules else {
                set("not_allowed");
                return Err("@agent.access_rules_invalid".into());
            };
            if !rules.allows(listed, account, false) {
                info!(viewer, "this computer is not among those allowed to connect");
                set("not_allowed");
                return Err(NOT_ALLOWED.into());
            }
            if let Some(secret) = &rules.totp {
                self.check_code(secret, &auth.code)?;
            }
            ctx.guesses.lock().expect("guesses").right(viewer);
            self.permanent_given.store(true, Ordering::Relaxed);
            match profile {
                Some(profile) => {
                    let off = profile.off.iter().filter_map(|n| switches::bit(n)).fold(0, |a, b| a | b);
                    let (name, off_names) = (&profile.name, &profile.off);
                    info!(profile = name, off = ?off_names, "access with the permanent password of a profile");
                    self.profile_off.store(off, Ordering::Relaxed);
                    set("profile");
                }
                None => {
                    info!("access with the permanent password");
                    set("permanent");
                }
            }
            if !confirm_always {
                return self.started();
            }
            if reconnecting {
                return self.reconnect_expired();
            }
            info!("the server's rules require confirmation also with the permanent password");
        } else {
            let temporary = ctx.password.lock().expect("password").clone();
            if !same_secret(given, &temporary) {
                // An empty password guesses nothing (it is never right).
                if !given.is_empty() {
                    let wrong = ctx.guesses.lock().expect("guesses").wrong(viewer);
                    if let Some(lock) = wrong.lock {
                        let lock_s = lock.as_secs();
                        warn!(
                            viewer,
                            lock_s, "too many wrong passwords from this viewer: locked for a while"
                        );
                    }
                    if wrong.budget_reached {
                        warn!("too many wrong passwords: only viewers already known here let in for a while");
                    }
                }
                set("wrong_password");
                return Err(WRONG_PASSWORD.into());
            }
            if !attended_allowed {
                info!(viewer, "this computer is not among those allowed to connect");
                set("not_allowed");
                return Err(NOT_ALLOWED.into());
            }
            ctx.guesses.lock().expect("guesses").right(viewer);
            set("temporary");
            if !ctx.confirm && !confirm_always {
                return self.started();
            }
            if reconnecting {
                return self.reconnect_expired();
            }
        }
        // The credentials are right: the session is this viewer's from here.
        self.claim()?;
        if let Some(ctrl_tx) = pending {
            let waiting =
                nuvira_proto::v1::ConfirmationPending { timeout_s: CONFIRM_TIMEOUT.as_secs() as u32 };
            let _ = ctrl_tx.send(&control(Msg::ConfirmationPending(waiting))).await;
        }
        let (tx, rx) = tokio::sync::oneshot::channel();
        ctx.pending.lock().expect("requests").insert(self.session_id.to_string(), tx);
        let _ = ctx.events.send(AgentEvent::Incoming {
            session_id: self.session_id.to_string(),
            viewer_id: self.request.viewer_id.clone(),
            viewer_name: self.request.viewer_name.clone(),
            support,
            local: self.local.as_ref().is_some_and(|l| !l.verified),
            no_screen: self.no_screen.load(Ordering::Relaxed),
        });
        // `None`: the viewer went away first. Checked first, so that a viewer gone
        // and an answer arriving together count as gone: a cancelled request never
        // turns into an accepted one. Once over, the answer's channel is dropped
        // with the entry: an answer given afterwards reaches nobody.
        let answer = tokio::select! {
            biased;
            () = viewer_gone(viewer_rx) => None,
            answer = tokio::time::timeout(CONFIRM_TIMEOUT, rx) => Some(answer),
        };
        ctx.pending.lock().expect("requests").remove(self.session_id);
        let _ = ctx.events.send(AgentEvent::IncomingClosed { session_id: self.session_id.to_string() });
        match answer {
            Some(Ok(Ok(true))) => {
                set("confirmed");
                self.started()
            }
            // Rejected by the person at the PC, or no app open to ask them.
            Some(Ok(Ok(false))) => {
                info!("connection not accepted on the device");
                set("not_accepted");
                Err("@agent.not_accepted".into())
            }
            None => {
                info!(
                    "request cancelled by the technician (the viewer left) while the person at the PC was asked"
                );
                set("cancelled");
                Err(CANCELLED.into())
            }
            Some(_) => {
                info!("no answer to the connection request: rejected");
                set("no_answer");
                Err("@agent.no_answer".into())
            }
        }
    }

    /// The token of a session whose connection was lost ([`resume`]): `Some` with
    /// the verdict when it reopens that session, `None` when it does not (the
    /// password is then checked as usual, without asking the person at the PC).
    fn resume(&self, auth: &Auth) -> Option<Result<(), String>> {
        let ctx = self.ctx;
        let set = |access: &'static str| *self.access.lock().expect("access") = access;
        // The device key is the server's word, or on the local network the key
        // this connection's TLS handshake proved (`lan`): the token is taken only
        // from the device it was issued to, by either path.
        let now = Instant::now();
        // Windows: handed over by the agent that left after this one started.
        #[cfg(windows)]
        if ctx.unattended {
            ctx.resume.adopt(&ctx.access_dir, now, std::time::SystemTime::now());
        }
        let viewer_key = self.viewer_key.as_ref();
        // On the local network nobody gives the limits of the technician's account
        // again: a lost session with limits this one does not have (its viewer did
        // not say it holds a token, `LanHello.resume`) is not reopened here.
        if self.local.is_some()
            && let Some(lost) = viewer_key.and_then(|k| ctx.resume.lost_limits(k))
            && merge_limits(self.request.limits, &lost) != self.request.limits
        {
            info!("reconnection token not taken: the lost session had limits this one has not");
            return None;
        }
        let back =
            match ctx.resume.take(&self.request.viewer_id, viewer_key, &auth.resume, self.session_id, now) {
                Ok(back) => back,
                Err(why) => {
                    info!(
                        viewer = self.request.viewer_id,
                        ?why,
                        "reconnection token not taken: the password is checked instead"
                    );
                    return None;
                }
            };
        // The rules of who may connect, as they are now; on the local network the
        // viewer's ID is only its claim unless vouched for, as with a password.
        let unattended = matches!(back.access, "permanent" | "profile");
        let rules = access::AccessRules::load(&ctx.access_dir);
        let listed = match &self.local {
            Some(local) if !local.verified => "",
            _ => self.request.viewer_id.as_str(),
        };
        let account = self.request.viewer_account.as_str();
        let console = self.local.is_none() || crate::lan::console_allows(ctx, listed);
        if !console || !rules.as_ref().map_or(!unattended, |r| r.allows(listed, account, !unattended)) {
            info!(viewer = self.request.viewer_id, "this computer is not among those allowed to connect");
            set("not_allowed");
            return Some(Err(NOT_ALLOWED.into()));
        }
        info!(
            viewer = self.request.viewer_id,
            lost_session = back.session_id,
            was = back.access,
            "access with the token of a session lost a moment ago: reopened without asking again"
        );
        self.profile_off.store(back.profile_off, Ordering::Relaxed);
        *self.resumed.lock().expect("resumed") = Some(back);
        set("reconnect");
        Some(self.started())
    }

    /// A viewer reconnecting after a loss whose session would need the person at
    /// the PC to confirm it: refused, the person is not asked (the time for a
    /// reconnection without a question is over, or the token was not good).
    fn reconnect_expired(&self) -> Result<(), String> {
        info!(
            viewer = self.request.viewer_id,
            "reconnection after the loss refused: it would need a new confirmation"
        );
        *self.access.lock().expect("access") = "reconnect_expired";
        Err(resume::RECONNECT_EXPIRED.into())
    }

    /// `given` is a permanent password: `Some(None)` the main one, `Some(Some(_))`
    /// a profile's (only where there is a main one: unattended access).
    fn permanent(&self, given: &str, rules: Option<&access::AccessRules>) -> Option<Option<access::Profile>> {
        let main = self.ctx.permanent.as_deref()?;
        if given.is_empty() {
            return None;
        }
        #[cfg(test)]
        gate_characterisation::VERIFY_CALLS.with(|c| c.set(c.get() + 1));
        if nuvira_secret::verify(given, main) {
            return Some(None);
        }
        rules?.profile(given).cloned().map(Some)
    }

    /// The two-factor code: each works once, a few wrong ones lock it for a while.
    fn check_code(&self, secret: &str, code: &str) -> Result<(), String> {
        let ctx = self.ctx;
        let mut wrong = ctx.wrong_codes.lock().expect("codes");
        wrong.retain(|t| t.elapsed() < CODE_WINDOW);
        if wrong.len() >= CODE_MAX_WRONG {
            warn!("too many wrong two-factor codes: permanent passwords refused for a while");
            *self.access.lock().expect("access") = "code_locked";
            return Err("@agent.code_locked".into());
        }
        if code.trim().is_empty() {
            return Err(CODE_REQUIRED.into());
        }
        let now =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        match nuvira_secret::totp_verify(secret, code, now) {
            Some(step) if ctx.last_code_step.fetch_max(step, Ordering::Relaxed) < step => Ok(()),
            found => {
                if found.is_some() {
                    info!("two-factor code already used");
                }
                wrong.push(Instant::now());
                *self.access.lock().expect("access") = "wrong_code";
                Err("@agent.code_wrong".into())
            }
        }
    }

    /// Rules of the server now, with the limits of this session.
    pub(crate) fn policy(&self) -> nuvira_proto::v1::Policy {
        merge_limits(*self.ctx.policy.lock().expect("policy"), &self.request.limits)
    }

    fn started(&self) -> Result<(), String> {
        // A guest is told to the app with the list of guests (AgentEvent::Guests).
        if self.request.join {
            return Ok(());
        }
        self.claim()?;
        let _ = self.ctx.events.send(AgentEvent::SessionStarted {
            viewer_id: self.request.viewer_id.clone(),
            viewer_name: self.request.viewer_name.clone(),
            direct: self.direct,
            terminal: self.terminal_only.load(Ordering::Relaxed),
            no_screen: self.no_screen.load(Ordering::Relaxed),
            reconnected: self.resumed.lock().expect("resumed").is_some(),
        });
        Ok(())
    }
}

/// Characterisation tests (Phase 2 of the full review) of the access gate of a
/// session (`Gate::authorize`, `Gate::check_code`): temporary and permanent
/// passwords, profiles, access rules, two-factor codes, hand-over tokens, support
/// tickets, confirmation by the person at the PC, restart. They pin the CURRENT
/// behaviour; the connection around it (Hello, AuthResult, pauses) is the end-to-end
/// tests' part.
#[cfg(test)]
pub(crate) mod gate_characterisation {
    use super::*;
    use anyhow::anyhow;

    use crate::ending::end_reason;
    use crate::{
        AgentConfig, Arc, AtomicU32, AtomicU64, EncoderPlan, HashMap, Mutex, Notify, close_reason,
        local_hello, mpsc, reopen, session,
    };
    use nuvira_proto::v1::Policy;
    use std::sync::OnceLock;

    pub(crate) const TEMPORARY: &str = "abcd2345";
    const PERMANENT: &str = "the permanent one";
    const PROFILE: &str = "view only please";
    const VIEWER: &str = "111 222 333";
    const VIEWER_KEY: [u8; 32] = [3; 32];

    thread_local! {
        /// PBKDF2 checks of a permanent password made on this thread (the tests'
        /// runtime is single-threaded).
        pub(super) static VERIFY_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }

    fn verify_calls() -> u32 {
        VERIFY_CALLS.with(|c| c.get())
    }

    /// The PBKDF2 hashes, made once (300 000 iterations each).
    fn hashes() -> &'static (String, String) {
        static H: OnceLock<(String, String)> = OnceLock::new();
        H.get_or_init(|| (nuvira_secret::hash(PERMANENT), nuvira_secret::hash(PROFILE)))
    }

    pub(crate) struct Fixture {
        pub(crate) ctx: SessionContext,
        pub(crate) events: mpsc::UnboundedReceiver<AgentEvent>,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.ctx.access_dir);
        }
    }

    pub(crate) fn fixture(tag: &str, permanent: bool, confirm: bool, rules: Option<&str>) -> Fixture {
        let (ctx, events) = context(tag, permanent, confirm, rules);
        Fixture { ctx, events }
    }

    /// The context of [`fixture`] on its own (its folder is the caller's to remove).
    pub(crate) fn context(
        tag: &str,
        permanent: bool,
        confirm: bool,
        rules: Option<&str>,
    ) -> (SessionContext, mpsc::UnboundedReceiver<AgentEvent>) {
        let dir = std::env::temp_dir().join(format!("nuvira-p2-gate-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(rules) = rules {
            std::fs::write(dir.join(access::FILE), rules).unwrap();
        }
        let (events, rx) = mpsc::unbounded_channel();
        let ctx = SessionContext {
            config: AgentConfig {
                display: None,
                synthetic: Some((64, 64, 30)),
                bitrate_kbps: 1000,
                fps: 30,
                plan: EncoderPlan::Software,
                fixed_bitrate: false,
                view_only: false,
            },
            password: Arc::new(Mutex::new(TEMPORARY.to_string())),
            permanent: permanent.then(|| hashes().0.clone()),
            confirm,
            pending: Mutex::new(HashMap::new()),
            events,
            chat: Mutex::new(None),
            busy: AtomicU32::new(0),
            attempts: AtomicU32::new(0),
            claims: Mutex::new(None),
            waiting: Mutex::new(None),
            end_session: Notify::new(),
            leaving: Mutex::new(None),
            ends: Default::default(),
            hosts: Default::default(),
            shared: Mutex::new(None),
            handover: Mutex::new(None),
            resume: Default::default(),
            policy: Default::default(),
            console_access: Mutex::new(None),
            support_ticket: Mutex::new(None),
            support_request: Mutex::new(None),
            allow_privacy: AtomicBool::new(true),
            allow_terminal: AtomicBool::new(true),
            allow_tunnel: AtomicBool::new(true),
            allow_print: AtomicBool::new(true),
            allow_recording: AtomicBool::new(true),
            allow_system_tools: AtomicBool::new(true),
            allow_camera: AtomicBool::new(true),
            camera_pending: Default::default(),
            credentials: Default::default(),
            app: true,
            allow_lan: AtomicBool::new(true),
            lock_on_end: AtomicBool::new(false),
            lock_asked: AtomicBool::new(false),
            idle_minutes: AtomicU32::new(0),
            mic_muted: tokio::sync::watch::channel(false).0,
            access_dir: dir,
            last_code_step: AtomicU64::new(0),
            wrong_codes: Mutex::new(Vec::new()),
            guesses: Mutex::new(Default::default()),
            reports: Default::default(),
            only_resumed: false,
            elevation: None,
            usage: Default::default(),
            features: Mutex::new(Vec::new()),
            unattended: permanent,
            restarting: Mutex::new(None),
            computer_restarting: tokio::sync::watch::channel(false).0,
            switches: Mutex::new(None),
            lan_id: Mutex::new(None),
            lan_wake: tokio::sync::Notify::new(),
            lan_listeners: Mutex::new(Vec::new()),
            lan_announcer: Mutex::new(None),
        };
        (ctx, rx)
    }

    fn request(viewer: &str, join: bool) -> Request {
        Request {
            viewer_id: viewer.into(),
            viewer_name: "Tech".into(),
            limits: Policy::default(),
            join,
            viewer_account: String::new(),
        }
    }

    fn password(p: &str) -> Auth {
        Auth { password: p.into(), ..Default::default() }
    }

    /// What `authorize` said, the access noted for the report, the profile's switches off.
    struct Verdict {
        result: Result<(), String>,
        access: &'static str,
        profile_off: u16,
    }

    fn gate<'a>(
        ctx: &'a SessionContext,
        request: &'a Request,
        access: &'a std::sync::Mutex<&'static str>,
        session_id: &'a str,
    ) -> Gate<'a> {
        Gate {
            ctx,
            session_id,
            request,
            direct: true,
            path: "direct",
            access,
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
            viewer_key: Some(VIEWER_KEY),
            auto_reconnect: AtomicBool::new(false),
            resumed: Default::default(),
        }
    }

    async fn authorize(ctx: &SessionContext, request: &Request, auth: &Auth) -> Verdict {
        let access = std::sync::Mutex::new("");
        let gate = gate(ctx, request, &access, "s1");
        let result = gate.authorize(auth, None).await;
        let profile_off = gate.profile_off.load(Ordering::Relaxed);
        drop(gate);
        Verdict { result, access: *access.lock().unwrap(), profile_off }
    }

    /// `authorize` while answering the confirmation request with `answer` (`None`:
    /// no answer). Returns the verdict and the events seen.
    async fn authorize_answering(
        f: &mut Fixture,
        request: &Request,
        auth: &Auth,
        answer: Option<bool>,
    ) -> (Verdict, Vec<String>) {
        let (ctx, events) = (&f.ctx, &mut f.events);
        let seen = std::cell::RefCell::new(Vec::new());
        let respond = async {
            while let Some(event) = events.recv().await {
                let name = serde_json::to_value(&event).unwrap()["event"].as_str().unwrap().to_string();
                seen.borrow_mut().push(name);
                match event {
                    AgentEvent::Incoming { session_id, .. } => {
                        if let Some(answer) = answer {
                            let tx = ctx.pending.lock().unwrap().remove(&session_id).unwrap();
                            let _ = tx.send(answer);
                        }
                    }
                    AgentEvent::IncomingClosed { .. } => break,
                    _ => {}
                }
            }
        };
        let (verdict, ()) = tokio::join!(authorize(ctx, request, auth), async {
            // Stops once authorize is done and nothing more comes.
            let _ = tokio::time::timeout(CONFIRM_TIMEOUT + Duration::from_secs(5), respond).await;
        });
        while let Ok(event) = f.events.try_recv() {
            seen.borrow_mut()
                .push(serde_json::to_value(&event).unwrap()["event"].as_str().unwrap().to_string());
        }
        (verdict, seen.into_inner())
    }

    fn drain(f: &mut Fixture) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(event) = f.events.try_recv() {
            out.push(serde_json::to_value(&event).unwrap()["event"].as_str().unwrap().to_string());
        }
        out
    }

    fn code_now(secret: &str) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        nuvira_secret::totp_code(secret, now / nuvira_secret::TOTP_STEP).unwrap()
    }

    #[tokio::test]
    async fn temporary_password() {
        let mut f = fixture("temp", false, false, None);
        let req = request(VIEWER, false);
        let v = authorize(&f.ctx, &req, &password(TEMPORARY)).await;
        assert_eq!((v.result, v.access), (Ok(()), "temporary"));
        assert_eq!(drain(&mut f), ["session_started"]);
        for wrong in ["", "ABCD2345", "abcd234", "abcd23456", " abcd2345"] {
            let v = authorize(&f.ctx, &req, &password(wrong)).await;
            assert_eq!((v.result, v.access), (Err(WRONG_PASSWORD.into()), "wrong_password"), "{wrong:?}");
        }
        assert!(drain(&mut f).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn wrong_passwords_lock_the_viewer_for_a_while() {
        // Review AGT-4 (Phase 6 lot 3; was the Phase 2 pin
        // `characterises_wrong_passwords_are_never_locked_out`, K15): after
        // guesses::MAX_WRONG wrong passwords from one viewer ID, that ID is refused
        // like a wrong password, also with the right one, without the password being
        // checked (no PBKDF2), until the lock ends. Other IDs are not affected.
        let f = fixture("lock", true, false, None);
        let (req, other) = (request(VIEWER, false), request("444 555 666", false));
        for i in 0..guesses::MAX_WRONG {
            let before = verify_calls();
            let v = authorize(&f.ctx, &req, &password(&format!("guess{i}"))).await;
            assert_eq!((v.result, v.access), (Err(WRONG_PASSWORD.into()), "wrong_password"));
            assert_eq!(verify_calls(), before + 1, "a wrong guess is checked");
        }
        let before = verify_calls();
        for p in [TEMPORARY, PERMANENT, "guess again"] {
            let access = std::sync::Mutex::new("");
            let g = gate(&f.ctx, &req, &access, "s1");
            assert_eq!(g.authorize(&password(p), None).await, Err(WRONG_PASSWORD.into()), "{p}");
            assert!(g.throttled.load(Ordering::Relaxed), "no 2 s pause for a refusal without a check");
            assert_eq!(*access.lock().unwrap(), "wrong_password");
        }
        assert_eq!(verify_calls(), before, "no PBKDF2 while the viewer is locked");
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0);
        // Another viewer ID still gets in.
        assert_eq!(authorize(&f.ctx, &other, &password(PERMANENT)).await.result, Ok(()));
        f.ctx.busy.store(0, Ordering::Relaxed);
        // Once the lock is over the right password works, and the wrong ones are forgotten.
        tokio::time::advance(guesses::FIRST_LOCK).await;
        assert_eq!(authorize(&f.ctx, &req, &password(PERMANENT)).await.result, Ok(()));
        f.ctx.busy.store(0, Ordering::Relaxed);
        for _ in 1..guesses::MAX_WRONG {
            authorize(&f.ctx, &req, &password("wrong")).await;
        }
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn wrong_temporary_passwords_also_lock_and_empty_ones_do_not_count() {
        let f = fixture("lock-temp", false, false, None);
        let req = request(VIEWER, false);
        for _ in 0..3 * guesses::MAX_WRONG {
            assert_eq!(authorize(&f.ctx, &req, &password("")).await.result, Err(WRONG_PASSWORD.into()));
        }
        for _ in 0..guesses::MAX_WRONG {
            authorize(&f.ctx, &req, &password("ABCD2345")).await;
        }
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Err(WRONG_PASSWORD.into()));
        tokio::time::advance(guesses::FIRST_LOCK).await;
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_spares_viewers_that_were_right_here() {
        // Review AGT-4: guesses spread over many new IDs use up the computer's
        // budget; then only IDs that already gave a right password get in (the
        // technician cannot be locked out by an attacker); new ones are refused
        // without a check until the wrong passwords are old enough.
        let f = fixture("budget", true, false, None);
        let known = request(VIEWER, false);
        assert_eq!(authorize(&f.ctx, &known, &password(PERMANENT)).await.result, Ok(()));
        f.ctx.busy.store(0, Ordering::Relaxed);
        for i in 0..guesses::BUDGET {
            let req = request(&format!("900 000 {i:03}"), false);
            assert_eq!(authorize(&f.ctx, &req, &password("guess")).await.result, Err(WRONG_PASSWORD.into()));
        }
        let before = verify_calls();
        let new = request("777 888 999", false);
        assert_eq!(authorize(&f.ctx, &new, &password(PERMANENT)).await.result, Err(WRONG_PASSWORD.into()));
        assert_eq!(verify_calls(), before, "refused before the check");
        assert_eq!(authorize(&f.ctx, &known, &password(PERMANENT)).await.result, Ok(()), "known viewer");
        f.ctx.busy.store(0, Ordering::Relaxed);
        assert_eq!(authorize(&f.ctx, &known, &password(TEMPORARY)).await.result, Ok(()), "known viewer");
        f.ctx.busy.store(0, Ordering::Relaxed);
        tokio::time::advance(guesses::WINDOW).await;
        assert_eq!(authorize(&f.ctx, &new, &password(PERMANENT)).await.result, Ok(()));
    }

    #[tokio::test]
    async fn permanent_password_and_profiles() {
        let rules = serde_json::json!({
            "profiles": [{ "name": "View", "password_hash": hashes().1, "off": ["input", "files"] }]
        })
        .to_string();
        let mut f = fixture("perm", true, true, Some(&rules));
        let req = request(VIEWER, false);
        // The permanent password is never confirmed, also when ctx.confirm is set.
        let v = authorize(&f.ctx, &req, &password(PERMANENT)).await;
        assert_eq!((v.result, v.access, v.profile_off), (Ok(()), "permanent", 0));
        let v = authorize(&f.ctx, &req, &password(PROFILE)).await;
        let off = switches::bit("input").unwrap() | switches::bit("files").unwrap();
        assert_eq!((v.result, v.access, v.profile_off), (Ok(()), "profile", off));
        assert_eq!(drain(&mut f), ["session_started", "session_started"]);
        // Without a main permanent password, a profile's password is not one: it is
        // compared with the temporary password.
        let f2 = fixture("perm-none", false, false, Some(&rules));
        let v = authorize(&f2.ctx, &req, &password(PROFILE)).await;
        assert_eq!((v.result, v.access), (Err(WRONG_PASSWORD.into()), "wrong_password"));
        let v = authorize(&f2.ctx, &req, &password(PERMANENT)).await;
        assert_eq!(v.result, Err(WRONG_PASSWORD.into()));
    }

    #[tokio::test]
    async fn server_rule_confirm_always_asks_also_for_the_permanent_password() {
        let mut f = fixture("always", true, false, None);
        *f.ctx.policy.lock().unwrap() = Policy { confirm_always: true, ..Default::default() };
        let req = request(VIEWER, false);
        let (v, events) = authorize_answering(&mut f, &req, &password(PERMANENT), Some(true)).await;
        assert_eq!((v.result, v.access), (Ok(()), "confirmed"));
        assert_eq!(events, ["incoming", "incoming_closed", "session_started"]);
        // The same rule from the session's limits (Incoming.limits).
        let mut f = fixture("always-limits", true, false, None);
        let req = Request {
            limits: Policy { confirm_always: true, ..Default::default() },
            ..request(VIEWER, false)
        };
        let (v, _) = authorize_answering(&mut f, &req, &password(TEMPORARY), Some(false)).await;
        assert_eq!((v.result, v.access), (Err("@agent.not_accepted".into()), "not_accepted"));
    }

    #[tokio::test(start_paused = true)]
    async fn confirmation_by_the_person_at_the_pc() {
        let req = request(VIEWER, false);
        let mut f = fixture("confirm", false, true, None);
        let (v, events) = authorize_answering(&mut f, &req, &password(TEMPORARY), Some(true)).await;
        assert_eq!((v.result, v.access), (Ok(()), "confirmed"));
        assert_eq!(events, ["incoming", "incoming_closed", "session_started"]);
        let (v, events) = authorize_answering(&mut f, &req, &password(TEMPORARY), Some(false)).await;
        assert_eq!((v.result, v.access), (Err("@agent.not_accepted".into()), "not_accepted"));
        assert_eq!(events, ["incoming", "incoming_closed"]);
        // No answer within CONFIRM_TIMEOUT (the clock is paused: no real wait).
        let start = tokio::time::Instant::now();
        let (v, events) = authorize_answering(&mut f, &req, &password(TEMPORARY), None).await;
        assert_eq!((v.result, v.access), (Err("@agent.no_answer".into()), "no_answer"));
        assert_eq!(events, ["incoming", "incoming_closed"]);
        assert!(start.elapsed() >= CONFIRM_TIMEOUT);
        assert!(f.ctx.pending.lock().unwrap().is_empty());
        // A wrong password is refused before anyone is asked.
        let (v, events) = authorize_answering(&mut f, &req, &password("nope"), Some(true)).await;
        assert_eq!(v.result, Err(WRONG_PASSWORD.into()));
        assert!(events.is_empty());
    }

    #[tokio::test]
    async fn allow_list() {
        let only = r#"{"allow":[{"id":"999 888 777"}]}"#;
        let attended_too = r#"{"allow":[{"id":"999888777"}],"allow_attended":true}"#;
        let (other, listed) = (request(VIEWER, false), request("999-888-777", false));

        let f = fixture("allow", true, false, Some(only));
        let v = authorize(&f.ctx, &other, &password(PERMANENT)).await;
        assert_eq!((v.result, v.access), (Err(NOT_ALLOWED.into()), "not_allowed"));
        assert_eq!(authorize(&f.ctx, &listed, &password(PERMANENT)).await.result, Ok(()));
        // Without allow_attended the temporary password works from any computer.
        assert_eq!(authorize(&f.ctx, &other, &password(TEMPORARY)).await.result, Ok(()));

        let f = fixture("allow-att", true, false, Some(attended_too));
        let v = authorize(&f.ctx, &other, &password(TEMPORARY)).await;
        assert_eq!((v.result, v.access), (Err(NOT_ALLOWED.into()), "not_allowed"));
        // The password is checked first: a wrong one from such a computer is "wrong".
        let v = authorize(&f.ctx, &other, &password("nope")).await;
        assert_eq!(v.result, Err(WRONG_PASSWORD.into()));
        assert_eq!(authorize(&f.ctx, &listed, &password(TEMPORARY)).await.result, Ok(()));
        // An empty viewer ID is never on the list.
        let v = authorize(&f.ctx, &request("", false), &password(PERMANENT)).await;
        assert_eq!(v.result, Err(NOT_ALLOWED.into()));
    }

    /// A1: the device's own list names accounts of the server; the server vouches
    /// for the viewer's account (Incoming.viewer_account). On the local network
    /// there is no account: only IDs count there.
    #[tokio::test]
    async fn allow_list_with_accounts() {
        let rules = r#"{"allow":[{"id":"","account":"Mario"}],"allow_attended":true}"#;
        let f = fixture("allow-account", true, false, Some(rules));
        let signed_in = |account: &str| Request { viewer_account: account.into(), ..request(VIEWER, false) };
        assert_eq!(authorize(&f.ctx, &signed_in("mario"), &password(PERMANENT)).await.result, Ok(()));
        assert_eq!(authorize(&f.ctx, &signed_in("mario"), &password(TEMPORARY)).await.result, Ok(()));
        for other in [signed_in("anna"), signed_in(""), request(VIEWER, false)] {
            let v = authorize(&f.ctx, &other, &password(PERMANENT)).await;
            assert_eq!(
                (v.result, v.access),
                (Err(NOT_ALLOWED.into()), "not_allowed"),
                "{:?}",
                other.viewer_account
            );
        }
        // Direct on the local network: the account is never known there.
        let access = std::sync::Mutex::new("");
        let nobody = signed_in("");
        let lan = lan_gate(&f.ctx, &nobody, &access, VIEWER_KEY, true);
        assert_eq!(lan.authorize(&password(PERMANENT), None).await, Err(NOT_ALLOWED.into()));
    }

    /// A1: the console's list of the server (ConsoleAccess) holds for direct
    /// connections on the local network, before any password: only a viewer whose
    /// ID the server vouched for and that the list names. Through the server it is
    /// not checked here (the server refused the others before).
    #[tokio::test]
    async fn console_list_on_the_local_network() {
        let f = fixture("console-lan", true, false, None);
        let listed = request("999 888 777", false);
        *f.ctx.console_access.lock().unwrap() =
            Some(nuvira_proto::v1::ConsoleAccess { on: true, viewer_ids: vec!["999888777".into()] });
        async fn lan_verdict(
            ctx: &SessionContext,
            req: &Request,
            verified: bool,
        ) -> (Result<(), String>, &'static str) {
            let access = std::sync::Mutex::new("");
            let g = lan_gate(ctx, req, &access, VIEWER_KEY, verified);
            let r = g.authorize(&password(PERMANENT), None).await;
            drop(g);
            let a = *access.lock().unwrap();
            (r, a)
        }
        assert_eq!(lan_verdict(&f.ctx, &listed, true).await, (Ok(()), "permanent"));
        // The same ID claimed with another key (not vouched for): refused before the password.
        assert_eq!(lan_verdict(&f.ctx, &listed, false).await, (Err(NOT_ALLOWED.into()), "not_allowed"));
        let other = request(VIEWER, false);
        assert_eq!(lan_verdict(&f.ctx, &other, true).await, (Err(NOT_ALLOWED.into()), "not_allowed"));
        // Through the server: the server's check counts.
        assert_eq!(authorize(&f.ctx, &other, &password(PERMANENT)).await.result, Ok(()));
        // A list with no device ID (accounts only): nobody directly.
        *f.ctx.console_access.lock().unwrap() =
            Some(nuvira_proto::v1::ConsoleAccess { on: true, viewer_ids: vec![] });
        assert_eq!(lan_verdict(&f.ctx, &listed, true).await, (Err(NOT_ALLOWED.into()), "not_allowed"));
        // No list: as before.
        *f.ctx.console_access.lock().unwrap() = None;
        assert_eq!(lan_verdict(&f.ctx, &other, true).await, (Ok(()), "permanent"));
    }

    #[tokio::test]
    async fn characterises_unreadable_rules_refuse_only_permanent_passwords() {
        // An access.json that does not parse refuses every permanent password
        // (documented in access.rs). The temporary password is still accepted from
        // any computer, even if the broken file meant to restrict it
        // (`allow_attended`): `attended_allowed` falls back to true. Kept on purpose
        // (review AGT-5, user decision of 2026-11-18; docs/42-access-rules.md).
        let f =
            fixture("broken", true, false, Some(r#"{"allow":[{"id":"999888777"}],"allow_attended":true,"#));
        let req = request(VIEWER, false);
        let v = authorize(&f.ctx, &req, &password(PERMANENT)).await;
        assert_eq!((v.result, v.access), (Err("@agent.access_rules_invalid".into()), "not_allowed"));
        let v = authorize(&f.ctx, &req, &password(TEMPORARY)).await;
        assert_eq!((v.result, v.access), (Ok(()), "temporary"));
        // A UTF-8 BOM at the start is accepted (Notepad).
        let f = fixture("bom", true, false, Some("\u{feff}{\"allow\":[{\"id\":\"999888777\"}]}"));
        assert_eq!(authorize(&f.ctx, &req, &password(PERMANENT)).await.result, Err(NOT_ALLOWED.into()));
    }

    #[tokio::test]
    async fn two_factor_codes() {
        let secret = nuvira_secret::totp_secret();
        let rules = serde_json::json!({ "totp": secret }).to_string();
        let f = fixture("totp", true, false, Some(&rules));
        let req = request(VIEWER, false);
        let with_code =
            |code: &str| Auth { password: PERMANENT.into(), code: code.into(), ..Default::default() };
        // No code: asked for (not counted as wrong).
        for _ in 0..10 {
            assert_eq!(authorize(&f.ctx, &req, &with_code(" ")).await.result, Err(CODE_REQUIRED.into()));
        }
        assert!(f.ctx.wrong_codes.lock().unwrap().is_empty());
        // The temporary password needs no code.
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Ok(()));
        // A right code works once.
        let code = code_now(&secret);
        let v = authorize(&f.ctx, &req, &with_code(&code)).await;
        assert_eq!((v.result, v.access), (Ok(()), "permanent"));
        let v = authorize(&f.ctx, &req, &with_code(&code)).await;
        assert_eq!((v.result, v.access), (Err("@agent.code_wrong".into()), "wrong_code"), "already used");
        // A wrong password with a code: the password is wrong, the code not looked at.
        let v = authorize(
            &f.ctx,
            &req,
            &Auth { password: "nope".into(), code: "000000".into(), ..Default::default() },
        )
        .await;
        assert_eq!(v.result, Err(WRONG_PASSWORD.into()));
        assert_eq!(f.ctx.wrong_codes.lock().unwrap().len(), 1, "only the reused code");
    }

    #[tokio::test]
    async fn five_wrong_codes_lock_the_permanent_passwords() {
        let secret = nuvira_secret::totp_secret();
        let rules = serde_json::json!({ "totp": secret }).to_string();
        let f = fixture("totp-lock", true, false, Some(&rules));
        let req = request(VIEWER, false);
        let with_code =
            |code: &str| Auth { password: PERMANENT.into(), code: code.into(), ..Default::default() };
        let right = code_now(&secret);
        let wrong = if right == "123456" { "654321" } else { "123456" };
        for _ in 0..CODE_MAX_WRONG {
            assert_eq!(
                authorize(&f.ctx, &req, &with_code(wrong)).await.result,
                Err("@agent.code_wrong".into())
            );
        }
        // Locked: even the right code, and even an empty one, is refused.
        let v = authorize(&f.ctx, &req, &with_code(&right)).await;
        assert_eq!((v.result, v.access), (Err("@agent.code_locked".into()), "code_locked"));
        assert_eq!(authorize(&f.ctx, &req, &with_code("")).await.result, Err("@agent.code_locked".into()));
        // The lock does not grow while locked.
        assert_eq!(f.ctx.wrong_codes.lock().unwrap().len(), CODE_MAX_WRONG);
        // The temporary password is not locked.
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Ok(()));
        // After CODE_WINDOW the wrong codes are forgotten.
        let long_ago = Instant::now().checked_sub(CODE_WINDOW + Duration::from_secs(1)).unwrap();
        f.ctx.wrong_codes.lock().unwrap().iter_mut().for_each(|t| *t = long_ago);
        assert_eq!(authorize(&f.ctx, &req, &with_code(&right)).await.result, Ok(()));
    }

    #[tokio::test]
    async fn hand_over_tokens() {
        let mut f = fixture("handover", false, true, None);
        let token = "token-0123456789";
        let set = |f: &Fixture, viewer: &str, age: Duration| {
            *f.ctx.handover.lock().unwrap() = Some(shared::Handover {
                viewer_id: viewer.into(),
                token: token.into(),
                at: Instant::now().checked_sub(age).unwrap(),
                profile_off: switches::TERMINAL,
                off: switches::FILES,
            });
        };
        let with = |t: &str| Auth { handover: t.into(), ..Default::default() };
        let req = request(VIEWER, false);
        // Right viewer, right token, in time: no confirmation (ctx.confirm is set),
        // and only once.
        set(&f, VIEWER, Duration::ZERO);
        let v = authorize(&f.ctx, &req, &with(token)).await;
        // With what the guest's own profile does not allow.
        assert_eq!((v.result, v.access, v.profile_off), (Ok(()), "handover", switches::TERMINAL));
        assert_eq!(drain(&mut f), ["session_started"]);
        assert!(f.ctx.handover.lock().unwrap().is_none());
        assert_eq!(authorize(&f.ctx, &req, &with(token)).await.result, Err(WRONG_PASSWORD.into()));
        // Wrong token, another viewer (IDs compared as given), too late, or a join.
        for (viewer, age, auth, join) in [
            (VIEWER, Duration::ZERO, with("token-x"), false),
            ("111222333", Duration::ZERO, with(token), false),
            (VIEWER, shared::HANDOVER_VALID, with(token), false),
            (VIEWER, Duration::ZERO, with(token), true),
        ] {
            set(&f, viewer, age);
            let v = authorize(&f.ctx, &request(VIEWER, join), &auth).await;
            assert_eq!(
                (v.result, v.access),
                (Err(WRONG_PASSWORD.into()), "wrong_password"),
                "{viewer} {age:?}"
            );
            // A failed attempt leaves the token there.
            assert!(f.ctx.handover.lock().unwrap().is_some());
        }
        // A token beats the password: a right temporary password with a wrong token is refused.
        set(&f, VIEWER, Duration::ZERO);
        let auth = Auth { password: TEMPORARY.into(), handover: "bad".into(), ..Default::default() };
        assert_eq!(authorize(&f.ctx, &req, &auth).await.result, Err(WRONG_PASSWORD.into()));
    }

    /// The agent that runs as administrator lets in the session handed over to it
    /// and nothing else: no password, no guest, no other device, no second time.
    #[tokio::test]
    async fn only_the_session_handed_over() {
        let mut f = fixture("only-resumed", false, false, None);
        f.ctx.only_resumed = true;
        let app = resume::Resumes::default();
        let (_switches, off) = switches::channel();
        let token = app.issue("s0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
        let now = (Instant::now(), std::time::SystemTime::now());
        let record = app.record(true, now.0, now.1).expect("in progress");
        assert!(app.record(false, now.0, now.1).is_none(), "not lost");
        assert!(f.ctx.resume.put(&record, now.0, now.1));
        let back = Auth { resume: token.clone(), ..Default::default() };
        let busy = Err("@agent.busy".to_string());

        assert_eq!(authorize(&f.ctx, &request(VIEWER, false), &password(TEMPORARY)).await.result, busy);
        assert_eq!(authorize(&f.ctx, &request(VIEWER, true), &password(TEMPORARY)).await.result, busy);
        assert_eq!(authorize(&f.ctx, &request(VIEWER, true), &back).await.result, busy);
        let expired = Err(resume::RECONNECT_EXPIRED.to_string());
        let wrong = Auth { resume: "x".into(), password: TEMPORARY.into(), ..Default::default() };
        assert_eq!(authorize(&f.ctx, &request(VIEWER, false), &wrong).await.result, expired);
        assert_eq!(authorize(&f.ctx, &request("999 999 999", false), &back).await.result, expired);
        let v = authorize(&f.ctx, &request(VIEWER, false), &back).await;
        assert_eq!((v.result, v.access), (Ok(()), "reconnect"));
        assert_eq!(authorize(&f.ctx, &request(VIEWER, false), &back).await.result, expired, "once");
    }

    /// After a network loss (2026-12-04): the token of the lost session lets the
    /// same viewer (ID and key) back once within 2 minutes without asking the
    /// person at the PC, with the profile's switches; otherwise the password as
    /// usual, but never a new question: what would need one is refused.
    #[tokio::test]
    async fn reconnection_tokens() {
        let mut f = fixture("resume", true, true, None);
        let lost = |f: &Fixture, access: &'static str, profile_off: u16, age: Duration| {
            let (switches, off) = switches::channel();
            switches.set_offered(switches::INPUT | switches::FILES);
            switches.set(switches::FILES, false);
            let token = f.ctx.resume.issue("s0", VIEWER, VIEWER_KEY, access, profile_off, off, Policy::default());
            assert!(f.ctx.resume.ended("s0", true, Instant::now().checked_sub(age).unwrap()));
            token
        };
        let with = |token: &str, password: &str| Auth {
            resume: token.into(),
            password: password.into(),
            ..Default::default()
        };
        let req = request(VIEWER, false);
        // Confirmed by the person (ctx.confirm): back without a question, once.
        let token = lost(&f, "confirmed", switches::TERMINAL, Duration::from_secs(60));
        let access = std::sync::Mutex::new("");
        let g = gate(&f.ctx, &req, &access, "s1");
        assert_eq!(g.authorize(&with(&token, ""), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        assert_eq!(g.profile_off.load(Ordering::Relaxed), switches::TERMINAL);
        let back = g.resumed.lock().unwrap().clone().expect("resumed");
        assert_eq!((back.access, back.off, back.session_id.as_str()), ("confirmed", switches::FILES, "s0"));
        drop(g);
        let started = f.events.try_recv().expect("session started");
        assert!(matches!(started, AgentEvent::SessionStarted { reconnected: true, .. }));
        assert!(f.events.try_recv().is_err(), "nobody asked");
        // Used: the temporary password with it would need a question, refused.
        let v = authorize(&f.ctx, &req, &with(&token, TEMPORARY)).await;
        assert_eq!((v.result, v.access), (Err(resume::RECONNECT_EXPIRED.into()), "reconnect_expired"));
        assert!(drain(&mut f).is_empty(), "the person at the PC is not asked");
        // Too late (2 minutes), another viewer's ID, the same ID with another key:
        // refused the same way, the person never asked.
        let token = lost(&f, "confirmed", 0, resume::RESUME_VALID);
        let v = authorize(&f.ctx, &req, &with(&token, TEMPORARY)).await;
        assert_eq!(v.result, Err(resume::RECONNECT_EXPIRED.into()));
        let token = lost(&f, "confirmed", 0, Duration::ZERO);
        let v = authorize(&f.ctx, &request("999888777", false), &with(&token, TEMPORARY)).await;
        assert_eq!(v.result, Err(resume::RECONNECT_EXPIRED.into()));
        let access = std::sync::Mutex::new("");
        let mut other = gate(&f.ctx, &req, &access, "s2");
        other.viewer_key = Some([9; 32]);
        assert_eq!(
            other.authorize(&with(&token, TEMPORARY), None).await,
            Err(resume::RECONNECT_EXPIRED.into())
        );
        drop(other);
        assert!(drain(&mut f).is_empty());
        // Still good for the right device after those attempts.
        assert_eq!(authorize(&f.ctx, &req, &with(&token, "")).await.access, "reconnect");
        // A guest's request (another session in progress) is busy.
        let token = lost(&f, "confirmed", 0, Duration::ZERO);
        let v = authorize(&f.ctx, &request(VIEWER, true), &with(&token, "")).await;
        assert_eq!(v.result, Err("@agent.busy".into()));
        // Unattended: without a valid token the permanent password lets it in as usual.
        let v = authorize(&f.ctx, &req, &with("wrong", PERMANENT)).await;
        assert_eq!((v.result, v.access), (Ok(()), "permanent"));
        let _ = drain(&mut f);
        // A wrong password is a wrong password.
        let v = authorize(&f.ctx, &req, &with("wrong", "nope")).await;
        assert_eq!(v.result, Err(WRONG_PASSWORD.into()));
    }

    /// A gate of a direct connection on the local network: the key proven by
    /// TLS, the ID only claimed (`verified` when the server vouched for it).
    fn lan_gate<'a>(
        ctx: &'a SessionContext,
        request: &'a Request,
        access: &'a std::sync::Mutex<&'static str>,
        key: [u8; 32],
        verified: bool,
    ) -> Gate<'a> {
        let mut g = gate(ctx, request, access, "lan-1");
        let guess_key = format!("lan:{}", nuvira_secret::hex(&key));
        g.local = Some(LocalViewer { guess_key, verified, takes_tokens: true });
        g.viewer_key = Some(key);
        g
    }

    /// A session with the limits of its technician's account is not reopened on
    /// the local network without them; with them it is.
    #[tokio::test]
    async fn a_token_gives_no_session_without_its_limits() {
        let f = fixture("resume-limits", true, false, None);
        let limits = Policy { no_input: true, no_files: true, ..Default::default() };
        let (_switches, off) = switches::channel();
        let token = f.ctx.resume.issue("s0", VIEWER, VIEWER_KEY, "permanent", 0, off, limits);
        assert!(f.ctx.resume.ended("s0", true, Instant::now()));
        let access = std::sync::Mutex::new("");
        let auth = Auth { resume: token, ..Default::default() };
        let bare = request(VIEWER, false);
        let g = lan_gate(&f.ctx, &bare, &access, VIEWER_KEY, false);
        assert!(g.authorize(&auth, None).await.is_err());
        assert_ne!(*access.lock().unwrap(), "reconnect");
        drop(g);
        let mut limited = request(VIEWER, false);
        limited.limits = limits;
        let g = lan_gate(&f.ctx, &limited, &access, VIEWER_KEY, false);
        assert_eq!(g.authorize(&auth, None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        assert!(g.policy().no_input && g.policy().no_files);
    }

    /// Reconnection tokens on the local network (owner's decision, 2026-12-18):
    /// given there as through the server, bound to the device key the TLS
    /// handshake proved; the same viewer back within 2 minutes gets its session
    /// without the person at the PC being asked again, also when it was let in
    /// with the temporary password and a confirmation; another key, a late or a
    /// used token, and a wrong password are refused as through the server, and
    /// an access list is checked as for any unverified viewer there.
    #[tokio::test]
    async fn reconnection_tokens_on_the_local_network() {
        let mut f = fixture("resume-lan", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        // Given to a viewer that reconnects by itself, with its proven key.
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        assert!(!g.gives_resume_token(), "without Hello.auto_reconnect");
        g.auto_reconnect.store(true, Ordering::Relaxed);
        assert!(g.gives_resume_token());
        drop(g);
        let joined = request(VIEWER, true);
        let g = lan_gate(&f.ctx, &joined, &access, VIEWER_KEY, false);
        g.auto_reconnect.store(true, Ordering::Relaxed);
        assert!(!g.gives_resume_token(), "not to a guest");
        drop(g);
        // Not to a viewer of 0.99.17 (it does not say it takes tokens there).
        let mut g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        g.auto_reconnect.store(true, Ordering::Relaxed);
        g.local.as_mut().unwrap().takes_tokens = false;
        assert!(!g.gives_resume_token(), "a viewer of 0.99.17");
        drop(g);
        let lost = |f: &Fixture, age: Duration| {
            let (_switches, off) = switches::channel();
            let token = f.ctx.resume.issue("lan-0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
            assert!(f.ctx.resume.ended("lan-0", true, Instant::now().checked_sub(age).unwrap()));
            token
        };
        let with = |token: &str, password: &str| Auth {
            resume: token.into(),
            password: password.into(),
            ..Default::default()
        };
        // Let in with the temporary password and a confirmation, lost: back once
        // without a question, also without the password (another agent's).
        let token = lost(&f, Duration::from_secs(30));
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        assert_eq!(g.authorize(&with(&token, "old-temp-1"), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        drop(g);
        assert!(matches!(f.events.try_recv(), Ok(AgentEvent::SessionStarted { reconnected: true, .. })));
        assert!(f.events.try_recv().is_err(), "nobody asked");
        // Used: the temporary password with it would need a question, refused.
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        assert_eq!(g.authorize(&with(&token, TEMPORARY), None).await, Err(resume::RECONNECT_EXPIRED.into()));
        drop(g);
        // Another device key (the TLS handshake's), even with the right ID: refused.
        let token = lost(&f, Duration::ZERO);
        let g = lan_gate(&f.ctx, &req, &access, [9; 32], false);
        assert_eq!(g.authorize(&with(&token, TEMPORARY), None).await, Err(resume::RECONNECT_EXPIRED.into()));
        drop(g);
        // A wrong password with a token that is not taken is a wrong password.
        let g = lan_gate(&f.ctx, &req, &access, [9; 32], false);
        assert_eq!(g.authorize(&with(&token, "nope"), None).await, Err(WRONG_PASSWORD.into()));
        drop(g);
        assert!(drain(&mut f).is_empty(), "the person at the PC is never asked");
        // Still good for its own device; through the server too (same key).
        let g = gate(&f.ctx, &req, &access, "s9");
        assert_eq!(g.authorize(&with(&token, ""), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        drop(g);
        let _ = drain(&mut f);
        // Too late.
        let token = lost(&f, resume::RESUME_VALID);
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        assert_eq!(g.authorize(&with(&token, TEMPORARY), None).await, Err(resume::RECONNECT_EXPIRED.into()));
        drop(g);
        assert!(drain(&mut f).is_empty());
    }

    /// An access list holds for a token on the local network as for a password:
    /// a viewer whose ID nobody vouched for is not on it.
    #[tokio::test]
    async fn reconnection_tokens_on_the_local_network_follow_the_access_list() {
        let rules = format!(r#"{{"allow":[{{"id":"{VIEWER}"}}],"allow_attended":true}}"#);
        let mut f = fixture("resume-lan-list", false, true, Some(&rules));
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let lost = |f: &Fixture| {
            let (_switches, off) = switches::channel();
            let token = f.ctx.resume.issue("lan-0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
            assert!(f.ctx.resume.ended("lan-0", true, Instant::now()));
            token
        };
        let auth = |token: &str| Auth { resume: token.into(), ..Default::default() };
        let token = lost(&f);
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, false);
        assert_eq!(g.authorize(&auth(&token), None).await, Err(NOT_ALLOWED.into()));
        drop(g);
        let token = lost(&f);
        let g = lan_gate(&f.ctx, &req, &access, VIEWER_KEY, true);
        assert_eq!(g.authorize(&auth(&token), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        drop(g);
        let _ = drain(&mut f);
    }

    /// A session reopened with the token that ends before its picture (the
    /// screen's stream did not start) gives the token back: the same viewer gets
    /// its confirmed session on the next try without the person being asked
    /// again. Once the picture started the token is used up, and a second
    /// reopen that does not start is not given back.
    #[tokio::test]
    async fn a_reopen_that_did_not_start_gives_the_token_back() {
        let mut f = fixture("resume-back", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let with =
            |token: &str| Auth { resume: token.into(), password: TEMPORARY.into(), ..Default::default() };
        let gate_as = |id: &'static str| {
            let mut g = gate(&f.ctx, &req, &access, id);
            g.local = Some(LocalViewer { guess_key: "lan:test".into(), verified: false, takes_tokens: true });
            g.viewer_key = Some(VIEWER_KEY);
            g
        };
        // The session's end as `lan::session` hands it over.
        let end = |g: Gate<'_>, result: anyhow::Result<()>| {
            let outcome = crate::signalling::Outcome {
                claimed: g.claimed.swap(false, Ordering::Relaxed),
                connected: Some(Instant::now()),
                ..Default::default()
            };
            let id = g.session_id.to_string();
            drop(g);
            crate::signalling::after_session(&f.ctx, &req, id, &outcome, result, None);
        };
        let (_switches, off) = switches::channel();
        let token = f.ctx.resume.issue("lan-0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
        assert!(f.ctx.resume.ended("lan-0", true, Instant::now()));
        let failed = || Err(anyhow::anyhow!("starting capture and encoding: no image format from PipeWire"));
        // Reopened, then the capture did not start: given back.
        let g = gate_as("lan-1");
        assert_eq!(g.authorize(&with(&token), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        end(g, failed());
        // Reopened again without a question, and this time the picture started.
        let g = gate_as("lan-2");
        assert_eq!(g.authorize(&with(&token), None).await, Ok(()));
        assert_eq!(*access.lock().unwrap(), "reconnect");
        f.ctx.resume.spent("lan-2");
        end(g, Err(anyhow::anyhow!("@agent.ended_at_computer")));
        // Used up: the temporary password alone would need a question, refused.
        let g = gate_as("lan-3");
        assert_eq!(g.authorize(&with(&token), None).await, Err(resume::RECONNECT_EXPIRED.into()));
        end(g, Ok(()));
        // Ended by the person at the computer (or refused by the rules, or closed
        // by the viewer) before its picture: that end is final, nothing given back.
        let (_switches, off) = switches::channel();
        let token = f.ctx.resume.issue("lan-0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
        assert!(f.ctx.resume.ended("lan-0", true, Instant::now()));
        let g = gate_as("lan-7");
        assert_eq!(g.authorize(&with(&token), None).await, Ok(()));
        end(g, Ok(()));
        let g = gate_as("lan-8");
        assert_eq!(g.authorize(&with(&token), None).await, Err(resume::RECONNECT_EXPIRED.into()));
        end(g, Ok(()));
        // Given back once only.
        let (_switches, off) = switches::channel();
        let token = f.ctx.resume.issue("lan-0", VIEWER, VIEWER_KEY, "confirmed", 0, off, Policy::default());
        assert!(f.ctx.resume.ended("lan-0", true, Instant::now()));
        for (id, verdict) in
            [("lan-4", Ok(())), ("lan-5", Ok(())), ("lan-6", Err(resume::RECONNECT_EXPIRED.into()))]
        {
            let g = gate_as(id);
            assert_eq!(g.authorize(&with(&token), None).await, verdict, "{id}");
            end(g, failed());
        }
        let events = drain(&mut f);
        assert!(!events.iter().any(|e| e == "incoming"), "the person at the PC is never asked: {events:?}");
    }

    #[tokio::test]
    async fn hand_over_and_ticket_follow_allow_attended() {
        let f = fixture(
            "handover-allow",
            false,
            false,
            Some(r#"{"allow":[{"id":"999888777"}],"allow_attended":true}"#),
        );
        *f.ctx.handover.lock().unwrap() =
            Some(shared::Handover { viewer_id: VIEWER.into(), token: "t".into(), at: Instant::now(), profile_off: 0, off: 0 });
        let req = request(VIEWER, false);
        let v = authorize(&f.ctx, &req, &Auth { handover: "t".into(), ..Default::default() }).await;
        assert_eq!((v.result, v.access), (Err(NOT_ALLOWED.into()), "not_allowed"));
        let v = authorize(&f.ctx, &req, &Auth { support_ticket: "x".into(), ..Default::default() }).await;
        assert_eq!(v.result, Err(NOT_ALLOWED.into()));
    }

    #[tokio::test]
    async fn support_tickets_still_ask_the_person_at_the_pc() {
        let mut f = fixture("ticket", false, false, None);
        *f.ctx.support_ticket.lock().unwrap() = Some("ticket-1".into());
        let req = request(VIEWER, false);
        let with = |t: &str| Auth { support_ticket: t.into(), ..Default::default() };
        let v = authorize(&f.ctx, &req, &with("ticket-2")).await;
        assert_eq!((v.result, v.access), (Err("@agent.support_ticket_invalid".into()), "wrong_password"));
        // The right ticket: asked even though ctx.confirm is off; used up at once.
        let (v, events) = authorize_answering(&mut f, &req, &with("ticket-1"), Some(true)).await;
        assert_eq!((v.result, v.access), (Ok(()), "confirmed"));
        assert_eq!(events, ["support", "incoming", "incoming_closed", "session_started"]);
        assert!(f.ctx.support_ticket.lock().unwrap().is_none());
        let v = authorize(&f.ctx, &req, &with("ticket-1")).await;
        assert_eq!(v.result, Err("@agent.support_ticket_invalid".into()));
    }

    #[tokio::test]
    async fn a_restart_under_way_refuses_everyone_for_three_minutes() {
        let f = fixture("restart", true, false, None);
        let req = request(VIEWER, false);
        *f.ctx.restarting.lock().unwrap() = Some(Instant::now());
        for p in [TEMPORARY, PERMANENT, "wrong"] {
            assert_eq!(authorize(&f.ctx, &req, &password(p)).await.result, Err("@agent.restarting".into()));
        }
        let given_up = Instant::now().checked_sub(RESTART_GIVEN_UP).unwrap();
        *f.ctx.restarting.lock().unwrap() = Some(given_up);
        assert_eq!(authorize(&f.ctx, &req, &password(TEMPORARY)).await.result, Ok(()));
    }

    #[tokio::test]
    async fn one_session_is_claimed_at_a_time_once_the_password_is_right() {
        // Review AGT-1 (Phase 6 lot 2): a viewer is not counted as busy before its
        // credentials are right; the first right one takes the computer, a second
        // one is refused as busy until the first ends; a guest is not counted.
        let mut f = fixture("claim", false, false, None);
        let (req, other) = (request(VIEWER, false), request("444 555 666", false));
        let (a1, a2, a3) = (Mutex::new(""), Mutex::new(""), Mutex::new(""));
        let first = gate(&f.ctx, &req, &a1, "s1");
        assert_eq!(first.authorize(&password("nope"), None).await, Err(WRONG_PASSWORD.into()));
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0, "a wrong password claims nothing");
        assert_eq!(first.authorize(&password(TEMPORARY), None).await, Ok(()));
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 1);
        let second = gate(&f.ctx, &other, &a2, "s2");
        assert_eq!(second.authorize(&password(TEMPORARY), None).await, Err("@agent.busy".into()));
        let guest_req = request("444 555 666", true);
        let guest = gate(&f.ctx, &guest_req, &a3, "s3");
        assert_eq!(guest.authorize(&password(TEMPORARY), None).await, Ok(()));
        drop(guest);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 1);
        // The first session ends: the next one is let in.
        drop(first);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0);
        assert_eq!(second.authorize(&password(TEMPORARY), None).await, Ok(()));
        drop(second);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0);
        assert_eq!(drain(&mut f), ["session_started", "session_started"]);
    }

    #[tokio::test]
    async fn the_person_at_the_pc_is_asked_about_one_viewer_at_a_time() {
        // Review AGT-1: the session is claimed before the confirmation, so a second
        // viewer with the right password while the first waits is refused as busy
        // without asking the person at the PC again.
        let mut f = fixture("claim-confirm", false, true, None);
        let (req, other) = (request(VIEWER, false), request("444 555 666", false));
        let (a1, a2) = (Mutex::new(""), Mutex::new(""));
        let first = gate(&f.ctx, &req, &a1, "s1");
        let second = gate(&f.ctx, &other, &a2, "s2");
        let (ctx, events) = (&f.ctx, &mut f.events);
        let right = password(TEMPORARY);
        let (r1, r2) = tokio::join!(first.authorize(&right, None), async {
            let Some(AgentEvent::Incoming { session_id, .. }) = events.recv().await else {
                panic!("the first viewer was not asked about");
            };
            assert_eq!(session_id, "s1");
            let r2 = second.authorize(&right, None).await;
            ctx.pending.lock().unwrap().remove("s1").unwrap().send(true).unwrap();
            r2
        });
        assert_eq!((r1, r2), (Ok(()), Err("@agent.busy".into())));
        drop((first, second));
        assert_eq!(drain(&mut f), ["incoming_closed", "session_started"]);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn a_guest_joining_is_not_announced_as_a_session() {
        let mut f = fixture("join", false, false, None);
        let v = authorize(&f.ctx, &request(VIEWER, true), &password(TEMPORARY)).await;
        assert_eq!((v.result, v.access), (Ok(()), "temporary"));
        assert!(drain(&mut f).is_empty(), "no SessionStarted for a guest");
    }

    /// A reopen by itself (`Hello.reopen`) after a normal end of that viewer's last
    /// session is refused; after a loss, with no record, from another viewer or
    /// asked by the person (no flag) it is not (MT-P2-11 F2 case 1).
    #[tokio::test]
    async fn an_automatic_reopen_after_a_normal_end_is_refused() {
        let f = fixture("reopen", false, false, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let reopen = Hello { reopen: true, ..Default::default() };
        let asked = Hello::default();
        assert!(gate.refuse_reopen(&reopen).is_ok(), "no record: as before");
        f.ctx.ends.record(VIEWER, reopen::Ended::Normal);
        let e = gate.refuse_reopen(&reopen).unwrap_err();
        assert_eq!(format!("{e:#}"), "@agent.ended_at_computer");
        assert!(gate.refuse_reopen(&asked).is_ok(), "asked by the person: not refused");
        f.ctx.ends.record("someone-else", reopen::Ended::Lost);
        assert!(gate.refuse_reopen(&reopen).is_err(), "another viewer's record changes nothing");
        f.ctx.ends.record(VIEWER, reopen::Ended::Lost);
        assert!(gate.refuse_reopen(&reopen).is_ok(), "after a loss: reopened");
    }

    /// A guest refused before it joined (the session in progress closing, busy)
    /// ended no session: its refusal is not recorded as a normal end, so the same
    /// viewer's next automatic reopen (the web page asking again after
    /// "@agent.previous_closing") is not refused as ended at the computer. A guest
    /// that joined and left normally is recorded as before.
    #[tokio::test]
    async fn a_guest_refused_before_joining_is_no_normal_end() {
        let f = fixture("closing", false, false, None);
        let guest = request(VIEWER, true);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &guest, &access, "s1");
        let reopen = Hello { reopen: true, ..Default::default() };
        for refusal in [crate::reopen::PREVIOUS_CLOSING, "@agent.busy"] {
            let outcome = crate::signalling::Outcome {
                connected: Some(std::time::Instant::now()),
                ..Default::default()
            };
            crate::signalling::after_session(
                &f.ctx,
                &guest,
                "s1".into(),
                &outcome,
                Err(anyhow::anyhow!(refusal)),
                None,
            );
            assert!(
                gate.refuse_reopen(&reopen).is_ok(),
                "refused with {refusal} before joining: no end recorded"
            );
        }
        let outcome = crate::signalling::Outcome {
            connected: Some(std::time::Instant::now()),
            joined: true,
            ..Default::default()
        };
        crate::signalling::after_session(&f.ctx, &guest, "s2".into(), &outcome, Ok(()), None);
        assert!(gate.refuse_reopen(&reopen).is_err(), "a guest that joined and left normally: recorded");
    }

    /// The person at the PC ends the session (Phase 7 F-END-MSG): a viewer that
    /// said so in its Hello (`end_reason`) reads "@agent.ended_at_computer" as the
    /// close reason; an older viewer (no flag) reads "end of session" as before.
    /// Any other end keeps its own reason, and the flag is kept from each Hello.
    #[tokio::test]
    async fn the_end_at_the_computer_says_so_to_viewers_that_show_it() {
        let f = fixture("end-reason", false, false, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        assert!(!gate.end_reason.load(Ordering::Relaxed));
        gate.refuse_reopen(&Hello { end_reason: true, ..Default::default() }).unwrap();
        assert!(gate.end_reason.load(Ordering::Relaxed), "kept from the Hello");
        gate.refuse_reopen(&Hello::default()).unwrap();
        assert!(!gate.end_reason.load(Ordering::Relaxed), "an older viewer's Hello");

        assert_eq!(end_reason(&Ok(()), true), b"@agent.ended_at_computer".to_vec());
        assert_eq!(end_reason(&Ok(()), false), b"end of session".to_vec(), "older viewers: as before");
        let idle = || Err(anyhow!("@agent.idle_ended").context("session"));
        assert_eq!(end_reason(&idle(), true), b"@agent.idle_ended".to_vec(), "another end keeps its key");
        assert_eq!(end_reason(&Err(anyhow!("timed out")), true), b"end of session".to_vec());
        // Still a normal end: recorded as such (an automatic reopen is refused after it).
        assert_eq!(reopen::Ended::of(&Ok(())), reopen::Ended::Normal);
    }

    /// After a restart of the computer the same password lets the viewer in again
    /// only when nobody had to confirm it (`RestartState.reconnect`); a session
    /// reopened after a sign-in or a switch (`Auth.resume`) counts as the first.
    #[test]
    fn back_after_a_restart_only_without_a_confirmation() {
        let f = fixture("restart-back", false, false, None);
        let req = request(VIEWER, false);
        for (access, back) in [
            ("permanent", true),
            ("profile", true),
            ("confirmed", false),
            ("temporary", false),
            ("support", false),
            ("handover", false),
        ] {
            let access = std::sync::Mutex::new(access);
            let gate = gate(&f.ctx, &req, &access, "s1");
            assert_eq!(gate.back_after_restart(), back, "{access:?}");
        }
        let access = std::sync::Mutex::new("reconnect");
        let gate = gate(&f.ctx, &req, &access, "s1");
        assert!(!gate.back_after_restart(), "nothing known of the first session");
        for (first, back) in [("permanent", true), ("confirmed", false)] {
            *gate.resumed.lock().unwrap() = Some(crate::resume::Resumed {
                access: first,
                profile_off: 0,
                off: Default::default(),
                limits: Policy::default(),
                session_id: "s0".into(),
            });
            assert_eq!(gate.first_access(), first);
            assert_eq!(gate.back_after_restart(), back, "{first}");
        }
    }

    /// F-3: SYSTEM's rights are not for a session that only the person at the PC let in.
    #[tokio::test]
    async fn sessions_let_in_by_the_person_only() {
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let by_person = |f: &Fixture, req: &Request, how: &'static str| {
            *access.lock().unwrap() = how;
            gate(&f.ctx, req, &access, "s1").let_in_by_person()
        };
        let mut f = fixture("by-person", true, false, None);
        for how in ["temporary", "confirmed", "support", "handover", "reconnect", ""] {
            assert!(by_person(&f, &req, how), "{how}");
        }
        for how in ["permanent", "profile"] {
            assert!(!by_person(&f, &req, how), "{how}");
        }
        // An account of the server; an agent that runs as the person.
        let account = Request { viewer_account: "anna".into(), ..request(VIEWER, false) };
        assert!(!by_person(&f, &account, "confirmed"));
        // Reopened after a loss: as the lost session.
        *access.lock().unwrap() = "reconnect";
        let g = gate(&f.ctx, &req, &access, "s1");
        for (first, person) in [("permanent", false), ("temporary", true)] {
            *g.resumed.lock().unwrap() = Some(crate::resume::Resumed {
                access: first,
                profile_off: 0,
                off: Default::default(),
                limits: Policy::default(),
                session_id: "s0".into(),
            });
            assert_eq!(g.let_in_by_person(), person, "{first}");
        }
        drop(g);
        // The permanent password, whose session the rules make the person confirm.
        let ctx = std::sync::Arc::new(std::sync::Mutex::new("confirmed"));
        let g = gate(&f.ctx, &req, &ctx, "s2");
        assert!(g.let_in_by_person());
        assert_eq!(g.authorize(&password(PERMANENT), None).await, Ok(()));
        *ctx.lock().unwrap() = "confirmed";
        assert!(!g.let_in_by_person());
        drop(g);
        f.ctx.unattended = false;
        assert!(!by_person(&f, &req, "confirmed"));
    }

    /// The agent at the sign-in screen ends (someone signed in): a viewer that
    /// connects again by itself (`Hello.signin_reconnect`) reads
    /// "@agent.signin_left"; an older one "end of session" (a normal end at once).
    /// The person at the PC's end and every other end are unchanged.
    #[test]
    fn the_end_of_the_signin_screen_says_so_to_viewers_that_reconnect() {
        use crate::ending::EndedBy;
        let f = fixture("signin-left", false, false, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        gate.refuse_reopen(&Hello { signin_reconnect: true, ..Default::default() }).unwrap();
        assert!(gate.signin_reconnect.load(Ordering::Relaxed), "kept from the Hello");
        let signin = EndedBy::Leaving(crate::ending::SIGNIN_LEFT);
        assert_eq!(gate.close_reason(&Ok(()), signin), b"@agent.signin_left".to_vec());
        let restart = EndedBy::Leaving(crate::ending::AGENT_RESTARTING);
        assert_eq!(gate.close_reason(&Ok(()), restart), b"@agent.agent_restarting".to_vec());
        assert_eq!(gate.close_reason(&Ok(()), EndedBy::Session), b"end of session".to_vec());
        assert_eq!(
            gate.close_reason(&Ok(()), EndedBy::AtComputer),
            b"end of session".to_vec(),
            "no end_reason"
        );
        let idle = || Err(anyhow!("@agent.idle_ended").context("session"));
        assert_eq!(gate.close_reason(&idle(), EndedBy::Session), b"@agent.idle_ended".to_vec());

        gate.refuse_reopen(&Hello { end_reason: true, ..Default::default() }).unwrap();
        assert!(!gate.signin_reconnect.load(Ordering::Relaxed), "an older viewer's Hello");
        assert_eq!(gate.close_reason(&Ok(()), signin), b"end of session".to_vec(), "older viewers");
        assert_eq!(gate.close_reason(&Ok(()), restart), b"end of session".to_vec(), "older viewers");
        assert_eq!(gate.close_reason(&Ok(()), EndedBy::AtComputer), b"@agent.ended_at_computer".to_vec());
    }

    /// `LEAVE`: the sessions waiting on `end_session` wake up and
    /// read that the agent is leaving (not the person at the PC's end); the agent
    /// waits for them to close, at most `LEAVE_WAIT`.
    #[tokio::test]
    async fn leaving_wakes_the_sessions_with_its_reason() {
        use crate::ending::EndedBy;
        let f = fixture("leave", false, false, None);
        assert_eq!(crate::ended_by_notice(&f.ctx), EndedBy::AtComputer);
        f.ctx.attempts.fetch_add(1, Ordering::Relaxed);
        let ctx = &f.ctx;
        let notified = ctx.end_session.notified();
        let session = async {
            notified.await;
            let by = crate::ended_by_notice(ctx);
            tokio::time::sleep(Duration::from_millis(200)).await;
            ctx.attempts.fetch_sub(1, Ordering::Relaxed);
            by
        };
        let start = Instant::now();
        let (by, ()) = tokio::join!(session, crate::leave(ctx, crate::ending::SIGNIN_LEFT));
        assert_eq!(by, EndedBy::Leaving(crate::ending::SIGNIN_LEFT));
        assert!(start.elapsed() >= Duration::from_millis(200), "waited for the session to close");
        assert!(start.elapsed() < crate::LEAVE_WAIT, "{:?}", start.elapsed());
        // A session that does not close is not waited for longer.
        f.ctx.attempts.fetch_add(1, Ordering::Relaxed);
        let start = Instant::now();
        crate::leave(&f.ctx, crate::ending::SIGNIN_LEFT).await;
        assert!(start.elapsed() >= crate::LEAVE_WAIT && start.elapsed() < crate::LEAVE_WAIT * 2);
    }

    /// A session that starts waiting after `leave` woke the others (it was still
    /// connecting) ends at once with the agent's reason; one waiting before is woken.
    #[tokio::test]
    async fn a_session_connected_after_the_leave_ends_with_its_reason() {
        use crate::ending::EndedBy;
        let f = fixture("leave-late", false, false, None);
        let ctx = &f.ctx;
        let early = async {
            crate::end_requested(ctx).await;
            crate::ended_by_notice(ctx)
        };
        let (by, ()) = tokio::join!(early, crate::leave(ctx, crate::ending::AGENT_RESTARTING));
        assert_eq!(by, EndedBy::Leaving(crate::ending::AGENT_RESTARTING));
        // After the leave: no notification comes any more, the flag ends it.
        let late = tokio::time::timeout(Duration::from_millis(500), crate::end_requested(ctx)).await;
        assert!(late.is_ok(), "a session reaching its wait after the leave must end at once");
        assert_eq!(crate::ended_by_notice(ctx), EndedBy::Leaving(crate::ending::AGENT_RESTARTING));
    }

    /// The refusal comes right after the viewer's Hello, on the real session path:
    /// the agent sends nothing (no Hello, so no password is asked for or read) and
    /// the session ends with the key, which the caller gives as the close reason.
    #[tokio::test]
    async fn the_refused_reopen_ends_before_the_password() {
        let f = fixture("reopen-session", false, false, None);
        f.ctx.ends.record(VIEWER, reopen::Ended::Normal);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let (endpoint, fingerprint) =
            nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let accepted = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        let viewer = nuvira_transport::connect(addr, Some(fingerprint)).await.unwrap();
        let agent = accepted.await.unwrap();
        let (send, recv) = viewer.open_bi().await.unwrap();
        let (mut tx, mut rx) = (FramedSend::new(send), FramedRecv::new(recv));
        tx.send(&control(Msg::Hello(Hello { reopen: true, ..local_hello() }))).await.unwrap();
        let streams = agent.accept_bi().await.unwrap();
        let result = session(agent.clone(), streams, &f.ctx.config, Some(&gate), None).await;
        let e = result.unwrap_err();
        assert!(format!("{e:#}").contains("@agent.ended_at_computer"), "{e:#}");
        assert_eq!(close_reason(&Err(e)), b"@agent.ended_at_computer".to_vec());
        agent.close(0u32.into(), b"@agent.ended_at_computer");
        let next = rx.recv::<ControlMessage>().await;
        assert!(!matches!(next, Ok(Some(_))), "the agent sent something: {next:?}");
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0, "nothing claimed");
    }

    /// A loopback connection: the viewer's connection and its control stream, and
    /// the agent's connection and its end of that stream (seen once the viewer
    /// wrote its Hello on it).
    async fn control_stream()
    -> (quinn::Connection, FramedSend, FramedRecv, quinn::Connection, FramedSend, FramedRecv) {
        let (endpoint, fingerprint) =
            nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let accepted = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        let viewer = nuvira_transport::connect(addr, Some(fingerprint)).await.unwrap();
        let agent = accepted.await.unwrap();
        let (send, recv) = viewer.open_bi().await.unwrap();
        let (mut v_tx, v_rx) = (FramedSend::new(send), FramedRecv::new(recv));
        v_tx.send(&control(Msg::Hello(local_hello()))).await.unwrap();
        let (send, recv) = agent.accept_bi().await.unwrap();
        let (a_tx, mut a_rx) = (FramedSend::new(send), FramedRecv::new(recv));
        assert!(matches!(
            a_rx.recv::<ControlMessage>().await,
            Ok(Some(ControlMessage { msg: Some(Msg::Hello(_)) }))
        ));
        (viewer, v_tx, v_rx, agent, a_tx, a_rx)
    }

    /// The names of the events `events` holds now.
    fn names(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            out.push(serde_json::to_value(&event).unwrap()["event"].as_str().unwrap().to_string());
        }
        out
    }

    /// B4: the technician cancels (the viewer closes its connection) while the
    /// person at the PC is asked: the question closes at once (IncomingClosed, no
    /// 30 s wait), the request ends as "cancelled", nothing starts, the computer is
    /// free again. Through the real path (`authorize_with_code`, with the viewer
    /// told it waits).
    #[tokio::test]
    async fn cancel_while_pending_closes_the_question_at_once() {
        let mut f = fixture("cancel-pending", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let (viewer, _v_tx, mut v_rx, _agent, mut a_tx, mut a_rx) = control_stream().await;
        let protocol = nuvira_proto::v1::ProtocolVersion::ConfirmationPending as u32;
        let start = Instant::now();
        let technician = async {
            // The viewer hears that the person at the PC is asked, then gives up.
            let told = v_rx.recv::<ControlMessage>().await.unwrap();
            assert!(
                matches!(told, Some(ControlMessage { msg: Some(Msg::ConfirmationPending(_)) })),
                "{told:?}"
            );
            assert!(f.ctx.pending.lock().unwrap().contains_key("s1"), "the question is open");
            viewer.close(0u32.into(), b"cancelled");
        };
        let (verdict, ()) = tokio::join!(
            authorize_with_code(&gate, password(TEMPORARY), false, protocol, &mut a_tx, &mut a_rx),
            technician
        );
        assert_eq!(verdict.unwrap(), Err(CANCELLED.into()));
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "closed at once, not at the timeout: {:?}",
            start.elapsed()
        );
        assert_eq!(*access.lock().unwrap(), "cancelled");
        assert_eq!(names(&mut f.events), ["incoming", "incoming_closed"]);
        assert!(f.ctx.pending.lock().unwrap().is_empty(), "nothing left to answer");
        drop(gate);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0, "the computer is free again");
        assert_ne!(nuvira_i18n::message(CANCELLED), CANCELLED, "the key exists");
    }

    /// B4: the person at the PC accepts after the technician cancelled (the
    /// dialog was still on screen, or the answer was on its way): it starts
    /// nothing. Whether the answer comes through the app (`AgentCommand::Respond`,
    /// which finds no request any more) or was already taken from the list.
    #[tokio::test]
    async fn accept_after_cancel_starts_nothing() {
        let mut f = fixture("accept-after-cancel", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let (viewer, _v_tx, _v_rx, _agent, _a_tx, mut a_rx) = control_stream().await;
        let auth = password(TEMPORARY);
        let mut taken = None;
        let respond = async {
            // The app shows the question: its answer's channel is held meanwhile.
            loop {
                if let Some(AgentEvent::Incoming { session_id, .. }) = f.events.recv().await {
                    taken = f.ctx.pending.lock().unwrap().remove(&session_id);
                    break;
                }
            }
            viewer.close(0u32.into(), b"cancelled");
        };
        let (verdict, ()) = tokio::join!(gate.authorize_watching(&auth, None, Some(&mut a_rx)), respond);
        assert_eq!(verdict, Err(CANCELLED.into()));
        // The leftover dialog accepted: nobody hears it.
        assert!(taken.expect("answer channel").send(true).is_err());
        // The app's answer for that request: no request to answer any more.
        assert!(f.ctx.pending.lock().unwrap().remove("s1").is_none());
        assert_eq!(*access.lock().unwrap(), "cancelled");
        assert_eq!(names(&mut f.events), ["incoming_closed"]);
        drop(gate);
        assert_eq!(f.ctx.busy.load(Ordering::Relaxed), 0);
    }

    /// The viewer gone and the person's "yes" there together (both ready when the
    /// question is looked at again): gone wins, a cancelled request never becomes
    /// an accepted one. Multi-threaded: the connection's driver takes the viewer's
    /// end of the stream on another thread while this one is held.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gone_and_accepted_together_counts_as_cancelled() {
        let mut f = fixture("gone-and-yes", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let (_viewer, v_tx, _v_rx, _agent, _a_tx, mut a_rx) = control_stream().await;
        let auth = password(TEMPORARY);
        let mut v_tx = Some(v_tx);
        let respond = async {
            loop {
                if let Some(AgentEvent::Incoming { session_id, .. }) = f.events.recv().await {
                    // The question is open and waiting. Without yielding: the viewer
                    // ends its stream, the end arrives, and the person says yes.
                    v_tx.take().unwrap().finish().unwrap();
                    std::thread::sleep(Duration::from_millis(500));
                    let tx = f.ctx.pending.lock().unwrap().remove(&session_id).unwrap();
                    tx.send(true).unwrap();
                    break;
                }
            }
        };
        let (verdict, ()) = tokio::join!(gate.authorize_watching(&auth, None, Some(&mut a_rx)), respond);
        assert_eq!(verdict, Err(CANCELLED.into()));
        assert_eq!(*access.lock().unwrap(), "cancelled");
        assert_eq!(names(&mut f.events), ["incoming_closed"]);
    }

    /// With the viewer's stream watched (the connection stays open): accepted,
    /// refused and not answered end as before; a message the viewer sends while it
    /// waits is ignored, not taken for leaving.
    #[tokio::test]
    async fn watched_question_accept_refuse_and_no_answer() {
        for (answer, verdict, access_seen) in [
            (Some(true), Ok(()), "confirmed"),
            (Some(false), Err("@agent.not_accepted".to_string()), "not_accepted"),
        ] {
            let mut f = fixture("watched", false, true, None);
            let req = request(VIEWER, false);
            let access = std::sync::Mutex::new("");
            let gate = gate(&f.ctx, &req, &access, "s1");
            let (_viewer, mut v_tx, _v_rx, _agent, _a_tx, mut a_rx) = control_stream().await;
            let auth = password(TEMPORARY);
            let respond = async {
                loop {
                    if let Some(AgentEvent::Incoming { session_id, .. }) = f.events.recv().await {
                        // Something from the viewer meanwhile: not a cancellation.
                        v_tx.send(&control(Msg::Hello(local_hello()))).await.unwrap();
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        let tx = f.ctx.pending.lock().unwrap().remove(&session_id).unwrap();
                        tx.send(answer.unwrap()).unwrap();
                        break;
                    }
                }
            };
            let (v, ()) = tokio::join!(gate.authorize_watching(&auth, None, Some(&mut a_rx)), respond);
            assert_eq!(v, verdict);
            assert_eq!(*access.lock().unwrap(), access_seen);
            let seen = names(&mut f.events);
            assert_eq!(seen[0], "incoming_closed", "{seen:?}");
        }
    }

    /// Not answered within CONFIRM_TIMEOUT while the viewer stays connected: "no
    /// answer", as before (real time: the loopback connection lives on the clock).
    #[tokio::test]
    #[ignore = "waits the real 30 s of CONFIRM_TIMEOUT; run with --ignored"]
    async fn watched_question_not_answered() {
        let mut f = fixture("watched-timeout", false, true, None);
        let req = request(VIEWER, false);
        let access = std::sync::Mutex::new("");
        let gate = gate(&f.ctx, &req, &access, "s1");
        let (_viewer, _v_tx, _v_rx, _agent, _a_tx, mut a_rx) = control_stream().await;
        let auth = password(TEMPORARY);
        let start = Instant::now();
        let v = gate.authorize_watching(&auth, None, Some(&mut a_rx)).await;
        assert_eq!(v, Err("@agent.no_answer".into()));
        assert_eq!(*access.lock().unwrap(), "no_answer");
        assert!(start.elapsed() >= CONFIRM_TIMEOUT);
        assert_eq!(names(&mut f.events), ["incoming", "incoming_closed"]);
    }
}
