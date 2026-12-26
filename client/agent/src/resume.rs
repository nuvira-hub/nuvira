//! Reconnecting after a network loss (owner's decision of 2026-12-04).
//!
//! A first viewer that reconnects by itself (`Hello.auto_reconnect`) gets a token
//! when its session starts through the server (`ResumeToken`). When the session
//! ends because the connection was lost (nothing received for 10 s, a reset), the
//! agent keeps the token for [`RESUME_VALID`]: the same viewer (its ID on the
//! server and its device key) presenting it once in that time (`Auth.resume`)
//! gets the session back without the person at the PC being asked again, with
//! its access and its permissions as they were (the access profile's limits and
//! what the person at the PC had switched off). Afterwards, or after any other
//! end, or once another session started, the token is worthless.
//!
//! One record at a time: the computer has one first viewer. The token is 32
//! random bytes (256 bits), compared in constant time, never logged; only its
//! SHA-256 is kept, and apart from it the secret the viewer proves with it on the
//! local network (`nuvira_transport::lan::resume_secret_of_token`).
//!
//! Taken, the token is spent once the reopened session gets its picture (or
//! starts without one, a terminal) ([`Resumes::spent`]). A reopened session that
//! ends before (seen: the screen's stream did not start, a portal that did not
//! answer) gives it back ([`Resumes::gave_back`]): the same viewer may present it
//! again, still only within [`RESUME_VALID`] of the loss, and not while that
//! session is still in progress.
//!
//! Windows: the service's agent that leaves because the person signs out (or the
//! sign-in screen's, because someone signed in) hands its record over to the
//! agent that takes the ID next ([`Resumes::hand_over`], [`Resumes::taken_over`],
//! in the service's folder): the viewer, back with its token
//! ("@agent.agent_restarting", "@agent.signin_left"), gets its session again on
//! the sign-in screen or the new desktop as after a network loss, also when it
//! was let in with the temporary password and the person's confirmation.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use nuvira_proto::v1::Policy;
use prost::Message;

use crate::switches;

/// How long after the loss the token reopens the session.
pub const RESUME_VALID: Duration = Duration::from_secs(120);

/// Refusal of a viewer that came back too late, or whose session cannot be
/// reopened without asking the person at the PC again.
pub const RECONNECT_EXPIRED: &str = "@agent.reconnect_expired";

/// What a reopened session gets back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Resumed {
    /// How the lost session was let in (`permanent`, `confirmed`, …), for the log.
    pub access: &'static str,
    /// Switches off because of the access profile of the lost session.
    pub profile_off: u16,
    /// What the person at the PC had switched off when the connection was lost.
    pub off: u16,
    /// The limits the lost session had (its technician's account, `Request.limits`).
    pub limits: Policy,
    /// The lost session (the server's ID), for the log.
    pub session_id: String,
}

/// Why a token was not taken (for the log only: the viewer reads one refusal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refused {
    /// No session to reopen, or another token.
    Unknown,
    /// The session it belongs to is still in progress (its end not seen yet).
    NotLost,
    /// Presented by another device.
    WrongViewer,
    /// Taken already by a session that reopens it, still in progress.
    Reopening,
    /// More than [`RESUME_VALID`] after the loss.
    Expired,
}

struct Entry {
    session_id: String,
    viewer_id: String,
    viewer_key: [u8; 32],
    /// SHA-256 of the token, in hexadecimal.
    token_hash: String,
    /// The SPAKE2 secret of the token on the local network
    /// (`nuvira_transport::lan::resume_secret_of_token`), kept apart from the
    /// hash: neither gives the other. `None` from a record of an agent before
    /// it (not offered on the local network then).
    lan_secret: Option<Vec<u8>>,
    access: &'static str,
    profile_off: u16,
    limits: Policy,
    /// What the person at the PC switches off: read at the loss.
    off: Option<switches::Off>,
    /// The connection was lost then, with these switches off.
    lost: Option<(Instant, u16)>,
    /// Taken by this session, which reopens the lost one and has not got its
    /// picture yet ([`Resumes::spent`], [`Resumes::gave_back`]).
    reopening: Option<String>,
    /// Given back once already ([`Resumes::gave_back`]): a second reopen that
    /// does not start spends it, so that a screen that cannot be shared does not
    /// keep its viewer coming back for the two minutes.
    given_back: bool,
}

/// The token of the session in progress, then of the session lost.
#[derive(Default)]
pub(crate) struct Resumes {
    slot: Mutex<Option<Entry>>,
}

/// The file, in the service's folder, of the record handed over to the next
/// agent ([`Resumes::hand_over`]).
#[cfg_attr(not(windows), allow(dead_code))]
const HANDOVER_FILE: &str = "resume-handover.json";

/// The length of a token's secret for the local network (an HMAC-SHA256,
/// `nuvira_transport::lan::resume_secret_of_token`).
#[cfg_attr(not(windows), allow(dead_code))]
const LAN_SECRET_LEN: usize = 32;

/// How a session can have been let in (`Gate`'s access), as the next agent
/// reads it back from the record handed over.
#[cfg_attr(not(windows), allow(dead_code))]
const ACCESSES: &[&str] =
    &["permanent", "profile", "confirmed", "temporary", "support", "handover", "reconnect"];

/// SHA-256 of a token, in hexadecimal: what is kept and compared.
fn token_hash(token: &str) -> String {
    nuvira_secret::hex(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

/// 32 bytes from the system's random generator, in hexadecimal.
fn new_token() -> String {
    let mut bytes = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).expect("random generator");
    nuvira_secret::hex(&bytes)
}

impl Resumes {
    /// A new session `session_id` of `viewer_id` (key `viewer_key`) started with
    /// `access`: its token, replacing any earlier one.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn issue(
        &self,
        session_id: &str,
        viewer_id: &str,
        viewer_key: [u8; 32],
        access: &'static str,
        profile_off: u16,
        off: switches::Off,
        limits: Policy,
    ) -> String {
        let token = new_token();
        *self.slot.lock().expect("resume") = Some(Entry {
            session_id: session_id.to_string(),
            viewer_id: viewer_id.to_string(),
            viewer_key,
            token_hash: token_hash(&token),
            lan_secret: Some(nuvira_transport::lan::resume_secret_of_token(&token)),
            access,
            profile_off,
            limits,
            off: Some(off),
            lost: None,
            reopening: None,
            given_back: false,
        });
        token
    }

    /// Session `session_id` ended: kept for [`RESUME_VALID`] when its connection
    /// was `lost` (true then), forgotten otherwise. Another session's end
    /// changes nothing.
    pub(crate) fn ended(&self, session_id: &str, lost: bool, now: Instant) -> bool {
        let mut slot = self.slot.lock().expect("resume");
        let Some(entry) = slot.as_mut().filter(|e| e.session_id == session_id && e.lost.is_none()) else {
            return false;
        };
        if !lost {
            *slot = None;
            return false;
        }
        let off = entry.off.take().map_or(0, |o| o.mask());
        entry.lost = Some((now, off));
        true
    }

    /// The agent leaves (Windows): the session in progress, if any, counts as
    /// lost now, before its connection is closed, so that it can be handed over
    /// ([`Resumes::hand_over`]) even when Windows ends the agent before the end
    /// of the session is processed (the sign-in screen's session, closed by
    /// Windows a moment after the person's session takes the console). `true`
    /// when there was one.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn lost_now(&self, now: Instant) -> bool {
        let mut slot = self.slot.lock().expect("resume");
        let Some(entry) = slot.as_mut().filter(|e| e.lost.is_none()) else { return false };
        let off = entry.off.take().map_or(0, |o| o.mask());
        entry.lost = Some((now, off));
        true
    }

    /// The agent leaves (Windows, see the module documentation): the session
    /// lost meanwhile, if any, is written to `dir` for the agent that takes the
    /// ID next. A record left there before is removed in any case. `true` when
    /// one was written.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn hand_over(&self, dir: &Path, now: Instant, wall: SystemTime) -> bool {
        let path = dir.join(HANDOVER_FILE);
        let _ = std::fs::remove_file(&path);
        self.record(false, now, wall).is_some_and(|record| std::fs::write(&path, record).is_ok())
    }

    /// The record of the session lost, for another agent ([`Resumes::put`]); with
    /// `in_progress` of the one in progress too, as if it were lost now (nothing
    /// changes here). `None` when there is none to reopen.
    pub(crate) fn record(&self, in_progress: bool, now: Instant, wall: SystemTime) -> Option<String> {
        let slot = self.slot.lock().expect("resume");
        // Not one taken by a session that reopens it (as before it could be given
        // back: spent).
        let entry = slot.as_ref().filter(|e| e.reopening.is_none())?;
        let (at, off) = match entry.lost {
            Some(lost) => lost,
            None if in_progress => (now, entry.off.as_ref().map_or(0, |o| o.mask())),
            None => return None,
        };
        let age = now.saturating_duration_since(at);
        let lost_at = wall.checked_sub(age).filter(|_| age < RESUME_VALID)?;
        let lost_ms = lost_at.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
        let mut record = serde_json::json!({
            "session_id": entry.session_id,
            "viewer_id": entry.viewer_id,
            "viewer_key": nuvira_secret::hex(&entry.viewer_key),
            "token_hash": entry.token_hash,
            "access": entry.access,
            "profile_off": entry.profile_off,
            "off": off,
            "lost_unix_ms": lost_ms,
        });
        // Added after 0.99.22 (an agent before ignores it).
        record["limits"] = nuvira_secret::hex(&entry.limits.encode_to_vec()).into();
        // Added after 0.99.17 (an agent before ignores it).
        if let Some(secret) = &entry.lan_secret {
            record["lan_secret"] = nuvira_secret::hex(secret).into();
        }
        Some(record.to_string())
    }

    /// Takes the session of a [`Resumes::record`] from the agent before; `false`
    /// when it does not read or is too old.
    pub(crate) fn put(&self, record: &str, now: Instant, wall: SystemTime) -> bool {
        let entry = Self::entry_of(record, now, wall);
        let taken = entry.is_some();
        *self.slot.lock().expect("resume") = entry;
        taken
    }

    /// A lost session can still be reopened with its token.
    pub(crate) fn waits(&self, now: Instant) -> bool {
        let slot = self.slot.lock().expect("resume");
        slot.as_ref()
            .and_then(|e| e.lost)
            .is_some_and(|(at, _)| now.saturating_duration_since(at) < RESUME_VALID)
    }

    /// Nothing can be reopened here any more.
    pub(crate) fn forget(&self) {
        *self.slot.lock().expect("resume") = None;
    }

    /// Windows: a record handed over after this agent started (the previous one
    /// leaves once this one is ready, see `signout`) replaces what is kept,
    /// unless it is a session in progress here. Read when a viewer comes back
    /// with a token.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn adopt(&self, dir: &Path, now: Instant, wall: SystemTime) {
        if !dir.join(HANDOVER_FILE).exists() {
            return;
        }
        let Some(entry) = Self::taken_over(dir, now, wall).slot.into_inner().ok().flatten() else { return };
        let mut slot = self.slot.lock().expect("resume");
        // Not over a lost session being reopened here right now: its session
        // would no longer find it to spend or give back.
        if slot.as_ref().is_none_or(|e| e.lost.is_some() && e.reopening.is_none()) {
            *slot = Some(entry);
        }
    }

    /// At the start of the service's agent: the record the agent that left a
    /// moment ago handed over ([`Resumes::hand_over`]), its file removed; none
    /// when there is no file, it does not read, or the loss is [`RESUME_VALID`]
    /// old already.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn taken_over(dir: &Path, now: Instant, wall: SystemTime) -> Self {
        let path = dir.join(HANDOVER_FILE);
        let text = std::fs::read_to_string(&path);
        let _ = std::fs::remove_file(&path);
        Self { slot: Mutex::new(text.ok().and_then(|t| Self::entry_of(&t, now, wall))) }
    }

    /// The session of a [`Resumes::record`].
    fn entry_of(record: &str, now: Instant, wall: SystemTime) -> Option<Entry> {
        let v = serde_json::from_str::<serde_json::Value>(record).ok()?;
        let text = |k: &str| v.get(k).and_then(serde_json::Value::as_str).map(str::to_string);
        let number = |k: &str| v.get(k).and_then(serde_json::Value::as_u64);
        let lost_at = SystemTime::UNIX_EPOCH + Duration::from_millis(number("lost_unix_ms")?);
        // A clock put back makes the age negative: not taken either.
        let age = wall.duration_since(lost_at).ok().filter(|age| *age < RESUME_VALID)?;
        let key: [u8; 32] = nuvira_secret::unhex(&text("viewer_key")?)?.try_into().ok()?;
        let access = text("access")?;
        // Without them (an agent before 0.99.23, or a record tampered
        // with) nothing says what the session was allowed: only through
        // the server, which gives the limits again.
        let limits = text("limits")
            .and_then(|t| nuvira_secret::unhex(&t))
            .and_then(|b| Policy::decode(b.as_slice()).ok());
        Some(Entry {
            session_id: text("session_id")?,
            viewer_id: text("viewer_id")?,
            viewer_key: key,
            token_hash: text("token_hash")?,
            // Exactly the 32 bytes of an HMAC-SHA256 ([`LAN_SECRET_LEN`]):
            // anything else (a record cut or tampered with) offers nothing
            // on the local network; the session still reopens through
            // the server.
            lan_secret: text("lan_secret")
                .and_then(|t| nuvira_secret::unhex(&t))
                .filter(|s| s.len() == LAN_SECRET_LEN && limits.is_some()),
            access: ACCESSES.iter().copied().find(|a| *a == access)?,
            profile_off: u16::try_from(number("profile_off")?).ok()?,
            limits: limits.unwrap_or_default(),
            off: None,
            lost: Some((now.checked_sub(age)?, u16::try_from(number("off")?).ok()?)),
            reopening: None,
            given_back: false,
        })
    }

    /// The secret a viewer with device key `viewer_key` proves on the local
    /// network for the token of its lost session (`nuvira_transport::lan`,
    /// `LanSecret.resume`): only while that session can be reopened (lost, less
    /// than [`RESUME_VALID`] ago) and only to the key it was issued to. It opens
    /// the exchange only: the session still wants the token itself ([`take`]).
    ///
    /// [`take`]: Resumes::take
    pub(crate) fn lan_secret(&self, viewer_key: &[u8; 32], now: Instant) -> Option<Vec<u8>> {
        let slot = self.slot.lock().expect("resume");
        let entry = slot.as_ref().filter(|e| e.reopening.is_none())?;
        let (at, _) = entry.lost?;
        let same_key =
            crate::same_secret(&nuvira_secret::hex(viewer_key), &nuvira_secret::hex(&entry.viewer_key));
        let secret = entry.lan_secret.as_ref()?;
        (same_key && now.saturating_duration_since(at) < RESUME_VALID).then(|| secret.clone())
    }

    /// The limits of the session that the viewer with `viewer_key` lost here.
    pub(crate) fn lost_limits(&self, viewer_key: &[u8; 32]) -> Option<Policy> {
        let slot = self.slot.lock().expect("resume");
        slot.as_ref().filter(|e| e.lost.is_some() && &e.viewer_key == viewer_key).map(|e| e.limits)
    }

    /// Whether `viewer_id`'s own session is the one in progress, its end not
    /// seen yet: the viewer came back before the agent noticed the loss, or
    /// while the session that reopens it is still starting.
    pub(crate) fn still_running(&self, viewer_id: &str) -> bool {
        self.slot
            .lock()
            .expect("resume")
            .as_ref()
            .is_some_and(|e| (e.lost.is_none() || e.reopening.is_some()) && e.viewer_id == viewer_id)
    }

    /// The token presented by `viewer_id` with key `viewer_key`: the session it
    /// reopens, by session `by_session`, once (see [`Resumes::spent`]).
    pub(crate) fn take(
        &self,
        viewer_id: &str,
        viewer_key: Option<&[u8; 32]>,
        token: &str,
        by_session: &str,
        now: Instant,
    ) -> Result<Resumed, Refused> {
        let mut slot = self.slot.lock().expect("resume");
        let Some(entry) = slot.as_ref() else { return Err(Refused::Unknown) };
        if !crate::same_secret(&token_hash(token), &entry.token_hash) {
            return Err(Refused::Unknown);
        }
        // Expired first: a reopen that never ended (its session task gone
        // without `after_session`) does not keep the record forever.
        if entry.lost.is_some_and(|(at, _)| now.saturating_duration_since(at) >= RESUME_VALID) {
            *slot = None;
            return Err(Refused::Expired);
        }
        if entry.reopening.is_some() {
            return Err(Refused::Reopening);
        }
        let Some((_, off)) = entry.lost else { return Err(Refused::NotLost) };
        let same_key = viewer_key.is_some_and(|k| {
            crate::same_secret(&nuvira_secret::hex(k), &nuvira_secret::hex(&entry.viewer_key))
        });
        if entry.viewer_id != viewer_id || !same_key {
            return Err(Refused::WrongViewer);
        }
        let entry = slot.as_mut().expect("checked above");
        entry.reopening = Some(by_session.to_string());
        Ok(Resumed {
            access: entry.access,
            profile_off: entry.profile_off,
            off,
            limits: entry.limits,
            session_id: entry.session_id.clone(),
        })
    }

    /// Session `session_id`, which took the token ([`Resumes::take`]), got its
    /// picture (or started without one): the token is worthless from now on.
    pub(crate) fn spent(&self, session_id: &str) {
        let mut slot = self.slot.lock().expect("resume");
        if slot.as_ref().is_some_and(|e| e.reopening.as_deref() == Some(session_id)) {
            *slot = None;
        }
    }

    /// Session `session_id`, which took the token, ended before it was spent:
    /// the token is good again for the same viewer, until [`RESUME_VALID`] after
    /// the loss (not later), once (a second such end spends it). `true` when it
    /// was so given back.
    pub(crate) fn gave_back(&self, session_id: &str) -> bool {
        let mut slot = self.slot.lock().expect("resume");
        let Some(entry) = slot.as_mut().filter(|e| e.reopening.as_deref() == Some(session_id)) else {
            return false;
        };
        if std::mem::replace(&mut entry.given_back, true) {
            *slot = None;
            return false;
        }
        entry.reopening = None;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];
    const OTHER_KEY: [u8; 32] = [8; 32];

    fn issued(r: &Resumes) -> (String, std::sync::Arc<switches::Switches>) {
        let (switches, off) = switches::channel();
        switches.set_offered(switches::INPUT | switches::FILES);
        let token = r.issue("s1", "111", KEY, "confirmed", 0, off, Policy::default());
        (token, switches)
    }

    /// 256 random bits, a new one at every session.
    #[test]
    fn tokens_are_long_and_new() {
        let r = Resumes::default();
        let (a, _s) = issued(&r);
        let (b, _s) = issued(&r);
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    /// Only after the loss; once; with what was switched off then.
    #[test]
    fn once_after_the_loss() {
        let r = Resumes::default();
        let (token, switches) = issued(&r);
        let t0 = Instant::now();
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s2", t0),
            Err(Refused::NotLost),
            "session still running"
        );
        assert!(r.still_running("111"));
        assert!(!r.still_running("222"));
        switches.set(switches::FILES, false);
        r.ended("s1", true, t0);
        drop(switches);
        assert!(!r.still_running("111"));
        let back = r.take("111", Some(&KEY), &token, "s2", t0 + Duration::from_secs(60)).expect("reopened");
        assert_eq!(
            back,
            Resumed { access: "confirmed", profile_off: 0, off: switches::FILES, limits: Policy::default(), session_id: "s1".into() }
        );
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s3", t0 + Duration::from_secs(61)),
            Err(Refused::Reopening),
            "in use"
        );
        r.spent("s2");
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s3", t0 + Duration::from_secs(61)),
            Err(Refused::Unknown),
            "used"
        );
        assert!(!r.gave_back("s2"), "nothing to give back once spent");
    }

    /// A reopened session that ends before its picture gives the token back:
    /// the same viewer may use it again, once, still only within two minutes of
    /// the loss; not while that session is in progress, not another device, and
    /// not after a session that got its picture.
    #[test]
    fn given_back_when_the_reopened_session_did_not_start() {
        let r = Resumes::default();
        let (token, switches) = issued(&r);
        let t0 = Instant::now();
        switches.set(switches::FILES, false);
        r.ended("s1", true, t0);
        drop(switches);
        assert!(r.take("111", Some(&KEY), &token, "s2", t0 + Duration::from_secs(10)).is_ok());
        // While it starts: no second use, nothing on the local network, and the
        // viewer is told its session is still ending.
        assert_eq!(r.take("111", Some(&KEY), &token, "s3", t0), Err(Refused::Reopening));
        assert_eq!(r.lan_secret(&KEY, t0), None);
        assert!(r.still_running("111"));
        assert!(!r.still_running("222"));
        // Another session's end or spending changes nothing.
        r.spent("other");
        assert!(!r.gave_back("other"));
        assert!(!r.ended("s2", true, t0), "not the session the token was issued for");
        // The capture did not start: given back, with what was switched off.
        assert!(r.gave_back("s2"));
        assert!(!r.gave_back("s2"), "once");
        assert!(!r.still_running("111"));
        assert!(r.lan_secret(&KEY, t0 + Duration::from_secs(20)).is_some());
        assert_eq!(r.take("222", Some(&KEY), &token, "s3", t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", Some(&OTHER_KEY), &token, "s3", t0), Err(Refused::WrongViewer));
        let back = r.take("111", Some(&KEY), &token, "s3", t0 + Duration::from_secs(20)).expect("again");
        assert_eq!(back.off, switches::FILES);
        assert_eq!(back.session_id, "s1");
        // This one got its picture: spent for good, its end gives nothing back.
        r.spent("s3");
        assert!(!r.gave_back("s3"));
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s4", t0 + Duration::from_secs(21)),
            Err(Refused::Unknown)
        );
    }

    /// Given back once only: a second reopen that does not start spends it.
    #[test]
    fn given_back_once_only() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        assert!(r.take("111", Some(&KEY), &token, "s2", t0).is_ok());
        assert!(r.gave_back("s2"));
        assert!(r.take("111", Some(&KEY), &token, "s3", t0).is_ok());
        assert!(!r.gave_back("s3"));
        assert_eq!(r.take("111", Some(&KEY), &token, "s4", t0), Err(Refused::Unknown));
        assert_eq!(r.lan_secret(&KEY, t0), None);
    }

    /// Given back, the token still expires two minutes after the loss, not
    /// after the failed reopen.
    #[test]
    fn given_back_keeps_the_time_of_the_loss() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        assert!(r.take("111", Some(&KEY), &token, "s2", t0 + RESUME_VALID - Duration::from_secs(5)).is_ok());
        assert!(r.gave_back("s2"));
        assert_eq!(r.lan_secret(&KEY, t0 + RESUME_VALID), None);
        assert_eq!(r.take("111", Some(&KEY), &token, "s3", t0 + RESUME_VALID), Err(Refused::Expired));
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s3", t0),
            Err(Refused::Unknown),
            "gone with the expiry"
        );
    }

    /// A new session's token replaces one being reopened (the reopened session
    /// cannot give back what is no longer there), and a token taken by a
    /// reopening session is not handed over to the next agent.
    #[test]
    fn a_new_token_or_a_hand_over_does_not_revive_it() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        assert!(r.take("111", Some(&KEY), &token, "s2", t0).is_ok());
        let dir = handover_dir("reopening");
        assert!(!r.hand_over(&dir, t0, SystemTime::now()), "being reopened");
        let _ = std::fs::remove_dir_all(&dir);
        let (_new, _s2) = issued(&r);
        assert!(!r.gave_back("s2"));
        assert_eq!(r.take("111", Some(&KEY), &token, "s3", t0), Err(Refused::Unknown));
    }

    /// Two minutes after the loss it is worthless, also from the right viewer.
    #[test]
    fn expires_after_two_minutes() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        let late = t0 + RESUME_VALID;
        assert_eq!(r.take("111", Some(&KEY), &token, "s2", late), Err(Refused::Expired));
        assert_eq!(
            r.take("111", Some(&KEY), &token, "s2", t0),
            Err(Refused::Unknown),
            "gone with the expiry"
        );
        // Just in time.
        let (token, _s) = issued(&r);
        r.ended("s1", true, t0);
        assert!(r.take("111", Some(&KEY), &token, "s2", late - Duration::from_millis(1)).is_ok());
    }

    /// Another device (another ID, or the same ID with another key, or no key)
    /// is refused, and the token stays for the right one.
    #[test]
    fn another_viewer_is_refused() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        assert_eq!(r.take("222", Some(&KEY), &token, "s2", t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", Some(&OTHER_KEY), &token, "s2", t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", None, &token, "s2", t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", Some(&KEY), "00", "s2", t0), Err(Refused::Unknown), "a wrong token");
        assert_eq!(r.take("111", Some(&KEY), "", "s2", t0), Err(Refused::Unknown), "no token");
        assert!(r.take("111", Some(&KEY), &token, "s2", t0).is_ok());
    }

    /// A session that ended otherwise (normally, by the person at the PC, the
    /// viewer's own end) leaves nothing; nor does a token of a session replaced
    /// by another; another session's end changes nothing.
    #[test]
    fn only_a_lost_session_is_kept() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("other", true, t0);
        assert_eq!(r.take("111", Some(&KEY), &token, "s2", t0), Err(Refused::NotLost));
        r.ended("s1", false, t0);
        assert_eq!(r.take("111", Some(&KEY), &token, "s2", t0), Err(Refused::Unknown));
        let (old, _s) = issued(&r);
        let (new, _s2) = issued(&r);
        r.ended("s1", true, t0);
        assert_eq!(r.take("111", Some(&KEY), &old, "s2", t0), Err(Refused::Unknown), "replaced");
        assert!(r.take("111", Some(&KEY), &new, "s2", t0).is_ok());
    }

    fn handover_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-resume-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The secret for the local network: the one the viewer derives from its
    /// token, only for the key the token was issued to, only once the session
    /// was lost and until the token expires; from a record handed over too.
    #[test]
    fn the_lan_secret_only_for_its_key_while_valid() {
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        let t0 = Instant::now();
        assert_eq!(r.lan_secret(&KEY, t0), None, "still running");
        assert!(r.lost_now(t0));
        let secret = r.lan_secret(&KEY, t0).expect("lost: offered");
        assert_eq!(secret, nuvira_transport::lan::resume_secret_of_token(&token));
        assert_eq!(r.lan_secret(&OTHER_KEY, t0), None, "another device");
        assert_eq!(r.lan_secret(&KEY, t0 + RESUME_VALID), None, "expired");
        let dir = handover_dir("lan-secret");
        assert!(r.hand_over(&dir, t0, SystemTime::now()));
        let next = Resumes::taken_over(&dir, Instant::now(), SystemTime::now());
        assert_eq!(next.lan_secret(&KEY, Instant::now()), Some(secret));
        assert!(next.take("111", Some(&KEY), &token, "s2", Instant::now()).is_ok());
        assert_eq!(next.lan_secret(&KEY, Instant::now()), None, "used");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The handover file keeps the token's hash (to check the token) and the
    /// secret for the local network apart: the hash is no SPAKE2 credential
    /// (review of 2026-12-18, finding 3). A record of an agent before, without
    /// the secret, still reopens the session through the server, and offers
    /// nothing on the local network.
    #[test]
    fn the_handover_file_keeps_the_hash_and_the_lan_secret_apart() {
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        let t0 = Instant::now();
        assert!(r.lost_now(t0));
        let dir = handover_dir("lan-secret-apart");
        assert!(r.hand_over(&dir, t0, SystemTime::now()));
        let text = std::fs::read_to_string(dir.join(HANDOVER_FILE)).unwrap();
        let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
        let hash = record["token_hash"].as_str().unwrap().to_string();
        let secret = nuvira_transport::lan::resume_secret_of_token(&token);
        assert_eq!(record["lan_secret"].as_str(), Some(nuvira_secret::hex(&secret).as_str()));
        assert_ne!(nuvira_transport::lan::resume_secret_of_token(&hash), secret, "not from the hash");
        assert!(!text.contains(&token), "never the token itself");
        // As an agent of 0.99.17 writes it.
        record.as_object_mut().unwrap().remove("lan_secret");
        std::fs::write(dir.join(HANDOVER_FILE), record.to_string()).unwrap();
        let next = Resumes::taken_over(&dir, Instant::now(), SystemTime::now());
        assert_eq!(next.lan_secret(&KEY, Instant::now()), None);
        assert!(next.take("111", Some(&KEY), &token, "s2", Instant::now()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A LAN secret of another length in the handover file (cut, or written by
    /// hand) is not offered on the local network: a short one would be a weak
    /// SPAKE2 input. The session itself still reopens with the token.
    #[test]
    fn a_lan_secret_of_another_length_is_ignored() {
        for bad in [String::new(), "ab".into(), "00".repeat(31), "00".repeat(33)] {
            let r = Resumes::default();
            let (token, _switches) = issued(&r);
            let t0 = Instant::now();
            assert!(r.lost_now(t0));
            let dir = handover_dir(&format!("lan-secret-len-{}", bad.len()));
            assert!(r.hand_over(&dir, t0, SystemTime::now()));
            let text = std::fs::read_to_string(dir.join(HANDOVER_FILE)).unwrap();
            let mut record: serde_json::Value = serde_json::from_str(&text).unwrap();
            record["lan_secret"] = bad.clone().into();
            std::fs::write(dir.join(HANDOVER_FILE), record.to_string()).unwrap();
            let next = Resumes::taken_over(&dir, Instant::now(), SystemTime::now());
            assert_eq!(next.lan_secret(&KEY, Instant::now()), None, "{} hex digits", bad.len());
            assert!(next.take("111", Some(&KEY), &token, "s2", Instant::now()).is_ok());
            let _ = std::fs::remove_dir_all(&dir);
        }
        // The right length is taken.
        let r = Resumes::default();
        let (_token, _switches) = issued(&r);
        let t0 = Instant::now();
        assert!(r.lost_now(t0));
        let dir = handover_dir("lan-secret-len-ok");
        assert!(r.hand_over(&dir, t0, SystemTime::now()));
        let next = Resumes::taken_over(&dir, Instant::now(), SystemTime::now());
        assert_eq!(next.lan_secret(&KEY, Instant::now()).map(|s| s.len()), Some(LAN_SECRET_LEN));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A record written after the next agent started is taken when the viewer
    /// comes back.
    #[test]
    fn adopted_after_the_start() {
        let dir = handover_dir("adopt");
        let next = Resumes::taken_over(&dir, Instant::now(), SystemTime::now());
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        let (t0, wall) = (Instant::now(), SystemTime::now());
        assert!(r.lost_now(t0));
        assert!(r.hand_over(&dir, t0, wall));
        next.adopt(&dir, Instant::now(), wall);
        assert!(!dir.join(HANDOVER_FILE).exists(), "read once");
        assert!(next.take("111", Some(&KEY), &token, "s2", Instant::now()).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A record handed over while a lost session is being reopened here does not
    /// replace it: that session still spends it or gives it back.
    #[test]
    fn not_adopted_over_a_reopen_in_progress() {
        let dir = handover_dir("adopt-reopening");
        let other = Resumes::default();
        let (_other_token, _other_switches) = issued(&other);
        let (t0, wall) = (Instant::now(), SystemTime::now());
        assert!(other.lost_now(t0));
        assert!(other.hand_over(&dir, t0, wall));
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        assert!(r.lost_now(t0));
        assert!(r.take("111", Some(&KEY), &token, "s2", t0).is_ok());
        r.adopt(&dir, Instant::now(), wall);
        assert!(r.gave_back("s2"), "the reopen in progress was kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A reopen that never ended does not hold the record past two minutes.
    #[test]
    fn a_reopen_that_never_ended_expires() {
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        let t0 = Instant::now();
        assert!(r.lost_now(t0));
        assert!(r.take("111", Some(&KEY), &token, "s2", t0).is_ok());
        assert_eq!(r.take("111", Some(&KEY), &token, "s3", t0 + RESUME_VALID), Err(Refused::Expired));
        assert!(!r.still_running("111"));
    }

    /// The agent leaves while the session is still open: handed over at once,
    /// its end afterwards changes nothing.
    #[test]
    fn handed_over_before_the_session_ends() {
        let dir = handover_dir("now");
        let r = Resumes::default();
        let (token, _switches) = issued(&r);
        let (t0, wall) = (Instant::now(), SystemTime::now());
        assert!(r.lost_now(t0));
        assert!(!r.lost_now(t0), "once");
        assert!(r.hand_over(&dir, t0, wall));
        assert!(!r.ended("s1", false, t0), "the close that follows does not forget it");
        let next = Resumes::taken_over(&dir, Instant::now(), wall + Duration::from_secs(1));
        assert_eq!(
            next.take("111", Some(&KEY), &token, "s2", Instant::now()).map(|b| b.access),
            Ok("confirmed")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The agent that leaves hands the lost session over; the next one reopens
    /// it once for the same viewer, with its access and what was switched off.
    /// The file goes with the first read, and it never holds the token.
    #[test]
    fn handed_over_to_the_next_agent() {
        let dir = handover_dir("next");
        let r = Resumes::default();
        let (token, switches) = issued(&r);
        let (t0, wall) = (Instant::now(), SystemTime::now());
        switches.set(switches::FILES, false);
        r.ended("s1", true, t0);
        assert!(r.hand_over(&dir, t0 + Duration::from_secs(1), wall));
        let text = std::fs::read_to_string(dir.join(HANDOVER_FILE)).unwrap();
        assert!(!text.contains(&token), "only the token's hash is written");
        let next = Resumes::taken_over(&dir, Instant::now(), wall + Duration::from_secs(5));
        assert!(!dir.join(HANDOVER_FILE).exists(), "read once");
        assert_eq!(
            next.take("111", Some(&OTHER_KEY), &token, "s2", Instant::now()),
            Err(Refused::WrongViewer)
        );
        assert_eq!(next.take("111", Some(&KEY), "00", "s2", Instant::now()), Err(Refused::Unknown));
        let back = next.take("111", Some(&KEY), &token, "s2", Instant::now()).expect("reopened");
        assert_eq!(
            back,
            Resumed { access: "confirmed", profile_off: 0, off: switches::FILES, limits: Policy::default(), session_id: "s1".into() }
        );
        assert_eq!(
            Resumes::taken_over(&dir, Instant::now(), wall).take(
                "111",
                Some(&KEY),
                &token,
                "s2",
                Instant::now()
            ),
            Err(Refused::Unknown)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Nothing is handed over for a session in progress or ended otherwise, and
    /// an older record goes; a record read later than two minutes after the loss
    /// (or before it, a clock put back) is not taken.
    #[test]
    fn only_a_fresh_lost_session_is_handed_over() {
        let dir = handover_dir("fresh");
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let (t0, wall) = (Instant::now(), SystemTime::now());
        std::fs::write(dir.join(HANDOVER_FILE), "{}").unwrap();
        assert!(!r.hand_over(&dir, t0, wall), "still running");
        assert!(!dir.join(HANDOVER_FILE).exists(), "the older record removed");
        r.ended("s1", true, t0);
        assert!(!r.hand_over(&dir, t0 + RESUME_VALID, wall), "too old already");
        assert!(r.hand_over(&dir, t0, wall));
        let late = Resumes::taken_over(&dir, Instant::now(), wall + RESUME_VALID);
        assert_eq!(late.take("111", Some(&KEY), &token, "s2", Instant::now()), Err(Refused::Unknown));
        assert!(r.hand_over(&dir, t0, wall));
        let early = Resumes::taken_over(&dir, Instant::now(), wall - Duration::from_secs(10));
        assert_eq!(early.take("111", Some(&KEY), &token, "s2", Instant::now()), Err(Refused::Unknown));
        // Expires two minutes after the loss, not after the hand-over.
        assert!(r.hand_over(&dir, t0, wall));
        let now = Instant::now();
        let next = Resumes::taken_over(&dir, now, wall + Duration::from_secs(100));
        assert_eq!(
            next.take("111", Some(&KEY), &token, "s2", now + Duration::from_secs(20)),
            Err(Refused::Expired)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
