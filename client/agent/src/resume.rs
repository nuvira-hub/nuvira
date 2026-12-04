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
//! random bytes (256 bits), compared in constant time, never logged.

use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    /// More than [`RESUME_VALID`] after the loss.
    Expired,
}

struct Entry {
    session_id: String,
    viewer_id: String,
    viewer_key: [u8; 32],
    token: String,
    access: &'static str,
    profile_off: u16,
    /// What the person at the PC switches off: read at the loss.
    off: Option<switches::Off>,
    /// The connection was lost then, with these switches off.
    lost: Option<(Instant, u16)>,
}

/// The token of the session in progress, then of the session lost.
#[derive(Default)]
pub(crate) struct Resumes {
    slot: Mutex<Option<Entry>>,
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
    pub(crate) fn issue(
        &self,
        session_id: &str,
        viewer_id: &str,
        viewer_key: [u8; 32],
        access: &'static str,
        profile_off: u16,
        off: switches::Off,
    ) -> String {
        let token = new_token();
        *self.slot.lock().expect("resume") = Some(Entry {
            session_id: session_id.to_string(),
            viewer_id: viewer_id.to_string(),
            viewer_key,
            token: token.clone(),
            access,
            profile_off,
            off: Some(off),
            lost: None,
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

    /// Whether `viewer_id`'s own session is the one in progress, its end not
    /// seen yet: the viewer came back before the agent noticed the loss.
    pub(crate) fn still_running(&self, viewer_id: &str) -> bool {
        self.slot
            .lock()
            .expect("resume")
            .as_ref()
            .is_some_and(|e| e.lost.is_none() && e.viewer_id == viewer_id)
    }

    /// The token presented by `viewer_id` with key `viewer_key`: the session it
    /// reopens, once.
    pub(crate) fn take(
        &self,
        viewer_id: &str,
        viewer_key: Option<&[u8; 32]>,
        token: &str,
        now: Instant,
    ) -> Result<Resumed, Refused> {
        let mut slot = self.slot.lock().expect("resume");
        let Some(entry) = slot.as_ref() else { return Err(Refused::Unknown) };
        if !crate::same_secret(token, &entry.token) {
            return Err(Refused::Unknown);
        }
        let Some((at, off)) = entry.lost else { return Err(Refused::NotLost) };
        if now.saturating_duration_since(at) >= RESUME_VALID {
            *slot = None;
            return Err(Refused::Expired);
        }
        let same_key = viewer_key.is_some_and(|k| {
            crate::same_secret(&nuvira_secret::hex(k), &nuvira_secret::hex(&entry.viewer_key))
        });
        if entry.viewer_id != viewer_id || !same_key {
            return Err(Refused::WrongViewer);
        }
        let entry = slot.take().expect("checked above");
        Ok(Resumed {
            access: entry.access,
            profile_off: entry.profile_off,
            off,
            session_id: entry.session_id,
        })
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
        let token = r.issue("s1", "111", KEY, "confirmed", 0, off);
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
        assert_eq!(r.take("111", Some(&KEY), &token, t0), Err(Refused::NotLost), "session still running");
        assert!(r.still_running("111"));
        assert!(!r.still_running("222"));
        switches.set(switches::FILES, false);
        r.ended("s1", true, t0);
        drop(switches);
        assert!(!r.still_running("111"));
        let back = r.take("111", Some(&KEY), &token, t0 + Duration::from_secs(60)).expect("reopened");
        assert_eq!(
            back,
            Resumed { access: "confirmed", profile_off: 0, off: switches::FILES, session_id: "s1".into() }
        );
        assert_eq!(
            r.take("111", Some(&KEY), &token, t0 + Duration::from_secs(61)),
            Err(Refused::Unknown),
            "used"
        );
    }

    /// Two minutes after the loss it is worthless, also from the right viewer.
    #[test]
    fn expires_after_two_minutes() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        let late = t0 + RESUME_VALID;
        assert_eq!(r.take("111", Some(&KEY), &token, late), Err(Refused::Expired));
        assert_eq!(r.take("111", Some(&KEY), &token, t0), Err(Refused::Unknown), "gone with the expiry");
        // Just in time.
        let (token, _s) = issued(&r);
        r.ended("s1", true, t0);
        assert!(r.take("111", Some(&KEY), &token, late - Duration::from_millis(1)).is_ok());
    }

    /// Another device (another ID, or the same ID with another key, or no key)
    /// is refused, and the token stays for the right one.
    #[test]
    fn another_viewer_is_refused() {
        let r = Resumes::default();
        let (token, _s) = issued(&r);
        let t0 = Instant::now();
        r.ended("s1", true, t0);
        assert_eq!(r.take("222", Some(&KEY), &token, t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", Some(&OTHER_KEY), &token, t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", None, &token, t0), Err(Refused::WrongViewer));
        assert_eq!(r.take("111", Some(&KEY), "00", t0), Err(Refused::Unknown), "a wrong token");
        assert_eq!(r.take("111", Some(&KEY), "", t0), Err(Refused::Unknown), "no token");
        assert!(r.take("111", Some(&KEY), &token, t0).is_ok());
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
        assert_eq!(r.take("111", Some(&KEY), &token, t0), Err(Refused::NotLost));
        r.ended("s1", false, t0);
        assert_eq!(r.take("111", Some(&KEY), &token, t0), Err(Refused::Unknown));
        let (old, _s) = issued(&r);
        let (new, _s2) = issued(&r);
        r.ended("s1", true, t0);
        assert_eq!(r.take("111", Some(&KEY), &old, t0), Err(Refused::Unknown), "replaced");
        assert!(r.take("111", Some(&KEY), &new, t0).is_ok());
    }
}
