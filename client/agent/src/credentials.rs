//! Saved credentials (S6, NuviraHub Pro): a password kept by the server, typed
//! here into the focused sign-in or UAC field without the technician seeing it.
//!
//! The server sends the credential on this device's own signalling connection
//! (TLS pinned, never through the relay nor the viewer): [`Hub::route`] hands it
//! to the session it names, which checks it ([`check`]) and has it typed on a
//! thread of its own on the input desktop ([`type_credential`], with UI
//! Automation on Windows). The outcome goes back to the server
//! (`CredentialResult`), to the viewer (`CredentialState`), to the app
//! ([`crate::AgentEvent::CredentialTyped`]) and to the session's report.
//!
//! Only on Windows, by the service's agent (SYSTEM: it reaches the `Winlogon`
//! desktop of the UAC prompt, the lock and the sign-in screens). Not on macOS:
//! Apple blocks synthetic input in authorization dialogs. Not on Linux: there is
//! no reliable way to know the focused field of greeters and polkit prompts, and
//! typing a password blind could put it in view.
//!
//! The user name and the password are never logged: the protocol message has a
//! Debug without them (nuvira-proto), here they live in [`Secret`] (redacted
//! Debug, wiped when dropped), and only the request's ID, the session, the
//! credential's name and the result are written in the log.

// Typing itself is Windows only: elsewhere its parts serve the tests.
#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use nuvira_proto::v1::{Credential, CredentialResult};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

pub(crate) const NOT_HERE: &str = "@agent.credential_not_here";
pub(crate) const EXPIRED: &str = "@agent.credential_expired";
pub(crate) const USED: &str = "@agent.credential_used";
pub(crate) const SWITCHED_OFF: &str = "@agent.credential_switched_off";
pub(crate) const RULES: &str = "@agent.credential_rules";
pub(crate) const UNSUPPORTED: &str = "@agent.credential_unsupported";
pub(crate) const NOT_PASSWORD_FIELD: &str = "@agent.credential_not_password_field";
pub(crate) const NOT_USER_FIELD: &str = "@agent.credential_not_user_field";
pub(crate) const DESKTOP_CHANGED: &str = "@agent.credential_desktop_changed";
pub(crate) const FAILED: &str = "@agent.credential_failed";
/// A user name or password with control characters is never typed.
pub(crate) const CONTROL_CHARACTERS: &str =
    "@agent.credential_failed: control characters in the saved credential";

/// Clock difference allowed with the server: the credential's `expires` (server
/// clock, 60 s after it was sent) is compared with this computer's clock, and
/// one that expired less than this ago is still typed. A clock further behind
/// only makes the window longer, which the single use ([`Hub::route`]) bounds.
pub(crate) const CLOCK_TOLERANCE_S: i64 = 30;

/// Request IDs remembered against replays: past their expiry they are refused as
/// expired anyway, so they are forgotten then (and at most this many are kept).
const SEEN_MAX: usize = 1000;

/// Time between two typed characters. Sign-in screens drop keys sent too fast;
/// `NUVIRA_CREDENTIAL_PACE_MS` changes it for the live measurements.
const PACE: Duration = Duration::from_millis(8);

/// Time for the focus to move after the Tab between user name and password.
pub(crate) const AFTER_TAB: Duration = Duration::from_millis(150);

pub(crate) fn pace() -> Duration {
    std::env::var("NUVIRA_CREDENTIAL_PACE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms <= 200)
        .map_or(PACE, Duration::from_millis)
}

/// How the characters are typed: `NUVIRA_CREDENTIAL_TYPING=keys` presses the
/// keys of the keyboard layout (for a screen that ignores `VK_PACKET`, to be
/// seen live); anything else, or nothing, sends them as Unicode.
pub(crate) fn typing_mode() -> nuvira_input::SecretTyping {
    typing_mode_of(std::env::var("NUVIRA_CREDENTIAL_TYPING").ok().as_deref())
}

fn typing_mode_of(value: Option<&str>) -> nuvira_input::SecretTyping {
    match value.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("keys") => nuvira_input::SecretTyping::Keys,
        _ => nuvira_input::SecretTyping::Unicode,
    }
}

/// A secret text (user name, password): wiped from memory when dropped, never
/// printed (its Debug says `<redacted>`).
pub(crate) struct Secret(Zeroizing<String>);

impl Secret {
    pub(crate) fn new(text: String) -> Self {
        Secret(Zeroizing::new(text))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// It has a control character (a line break, a tab…): typed, it would be
    /// a key (Enter in the middle of a user name sends the prompt too early).
    pub(crate) fn has_control(&self) -> bool {
        self.0.chars().any(char::is_control)
    }

    /// The text as UTF-16 units, wiped when dropped too.
    pub(crate) fn units(&self) -> Zeroizing<Vec<u16>> {
        Zeroizing::new(self.0.encode_utf16().collect())
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

/// A credential to type, as the session receives it.
#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) request_id: String,
    pub(crate) session_id: String,
    pub(crate) name: String,
    /// The technician's account (shown to the person at the computer).
    pub(crate) account: String,
    pub(crate) user: Secret,
    pub(crate) password: Secret,
    pub(crate) with_user: bool,
    pub(crate) enter: bool,
    /// Unix seconds, server clock.
    pub(crate) expires: i64,
}

impl From<Credential> for Request {
    /// The message's strings are moved, not copied: the only copies left are
    /// the ones in [`Secret`].
    fn from(c: Credential) -> Self {
        let Credential { session_id, request_id, name, user, password, with_user, enter, expires, account } =
            c;
        Request {
            request_id,
            session_id,
            name,
            account,
            user: Secret::new(user),
            password: Secret::new(password),
            with_user,
            enter,
            expires,
        }
    }
}

/// The outcome of a request, without the secrets (the request is gone by then).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Outcome {
    pub(crate) request_id: String,
    pub(crate) name: String,
    pub(crate) account: String,
    /// `None` when typed, else the `@agent.credential_*` key (`failed: detail`).
    pub(crate) error: Option<String>,
}

impl Outcome {
    pub(crate) fn of(request: &Request, error: Option<String>) -> Self {
        Outcome {
            request_id: request.request_id.clone(),
            name: request.name.clone(),
            account: request.account.clone(),
            error,
        }
    }

    pub(crate) fn result(&self) -> CredentialResult {
        CredentialResult {
            request_id: self.request_id.clone(),
            ok: self.error.is_none(),
            error: self.error.clone().unwrap_or_default(),
        }
    }

    pub(crate) fn state(&self) -> nuvira_proto::v1::CredentialState {
        nuvira_proto::v1::CredentialState {
            request_id: self.request_id.clone(),
            name: self.name.clone(),
            ok: self.error.is_none(),
            error: self.error.clone().unwrap_or_default(),
        }
    }
}

/// The sessions that can receive credentials and what is answered to the
/// server, kept by the agent's context (one per server connection).
pub(crate) struct Hub {
    /// The sessions in progress through this server, by session ID.
    sessions: Mutex<HashMap<String, mpsc::UnboundedSender<Request>>>,
    /// Request IDs seen, with their expiry (local clock), against replays.
    seen: Mutex<HashMap<String, i64>>,
    results_tx: mpsc::UnboundedSender<CredentialResult>,
    /// Taken by the one connection to the server in use; what a session answers
    /// while the server is unreachable goes with the next connection.
    pub(crate) results: tokio::sync::Mutex<mpsc::UnboundedReceiver<CredentialResult>>,
}

impl Default for Hub {
    fn default() -> Self {
        let (results_tx, rx) = mpsc::unbounded_channel();
        Hub {
            sessions: Default::default(),
            seen: Default::default(),
            results_tx,
            results: tokio::sync::Mutex::new(rx),
        }
    }
}

/// A session registered with the [`Hub`]: removed when dropped.
pub(crate) struct Registration<'a> {
    hub: &'a Hub,
    session_id: String,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.hub.sessions.lock().expect("credential sessions").remove(&self.session_id);
    }
}

impl Hub {
    /// The session `session_id` takes the credentials meant for it until the
    /// registration is dropped.
    pub(crate) fn register(&self, session_id: &str) -> (Registration<'_>, mpsc::UnboundedReceiver<Request>) {
        let (tx, rx) = mpsc::unbounded_channel();
        self.sessions.lock().expect("credential sessions").insert(session_id.to_string(), tx);
        (Registration { hub: self, session_id: session_id.to_string() }, rx)
    }

    /// Hands a credential from the server to its session. The answer to send
    /// at once when it cannot be: already seen (`used`), or no such session in
    /// progress here (`not_here`). Otherwise the session answers ([`Hub::finish`]).
    pub(crate) fn route(&self, request: Request, now: i64) -> Option<CredentialResult> {
        let refused = |error: &str| CredentialResult {
            request_id: request.request_id.clone(),
            ok: false,
            error: error.to_string(),
        };
        if request.request_id.is_empty() {
            return Some(refused(FAILED));
        }
        {
            let mut seen = self.seen.lock().expect("credential requests");
            seen.retain(|_, expiry| *expiry + CLOCK_TOLERANCE_S >= now);
            if seen.contains_key(&request.request_id) {
                return Some(refused(USED));
            }
            if seen.len() >= SEEN_MAX {
                // Never reached with the server's rate limits; the oldest go.
                let oldest = seen.iter().min_by_key(|(_, e)| **e).map(|(id, _)| id.clone());
                if let Some(id) = oldest {
                    seen.remove(&id);
                }
            }
            // Remembered past the tolerance even if the server's clock is ahead.
            seen.insert(request.request_id.clone(), request.expires.max(now));
        }
        let session = self.sessions.lock().expect("credential sessions").get(&request.session_id).cloned();
        let answer = refused(NOT_HERE);
        match session {
            Some(tx) => tx.send(request).err().map(|_| answer),
            None => Some(answer),
        }
    }

    /// The session's answer for the server.
    pub(crate) fn finish(&self, outcome: &Outcome) {
        let _ = self.results_tx.send(outcome.result());
    }
}

/// Unix seconds now (this computer's clock).
pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Whether credentials can be typed in a session at this moment (`None`) or
/// why not: `unavailable` (not Windows, not the service's agent, a viewer
/// without the menu, a session without the screen, view only, a guest...), the
/// rules, the switch (the person's or the access profile's).
pub(crate) fn refusal(unavailable: bool, rules: bool, switched_on: bool) -> Option<&'static str> {
    if unavailable {
        Some(UNSUPPORTED)
    } else if rules {
        Some(RULES)
    } else if !switched_on {
        Some(SWITCHED_OFF)
    } else {
        None
    }
}

/// The checks of a request in its session before anything is typed: expired
/// (with [`CLOCK_TOLERANCE_S`]), then the session's refusal at this moment.
pub(crate) fn check(request: &Request, now: i64, refused: Option<&'static str>) -> Result<(), &'static str> {
    if now > request.expires.saturating_add(CLOCK_TOLERANCE_S) {
        return Err(EXPIRED);
    }
    // The server refuses them when the credential is saved; an older server
    // may not.
    if request.user.has_control() || request.password.has_control() {
        return Err(CONTROL_CHARACTERS);
    }
    match refused {
        Some(reason) => Err(reason),
        None => Ok(()),
    }
}

/// This computer can type credentials at all: Windows, and the agent runs as
/// SYSTEM (the service's: it can open the `Winlogon` desktop).
pub(crate) fn supported() -> bool {
    #[cfg(windows)]
    {
        nuvira_clipboard::running_as_system()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// What has the keyboard focus, as UI Automation says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Focused {
    /// A password field (`IsPassword`).
    Password,
    /// An editable text field that is not a password one.
    Edit,
    /// Anything else (a button, a list...).
    Other,
    /// Nothing, or UI Automation could not tell.
    Unknown,
}

/// What may be typed now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Field {
    User,
    Password,
}

/// The focus decision: the user name only into an editable field that is not
/// a password one, the password only into a password field.
pub(crate) fn focus_ok(field: Field, focused: Focused) -> Result<(), &'static str> {
    match (field, focused) {
        (Field::User, Focused::Edit) | (Field::Password, Focused::Password) => Ok(()),
        (Field::User, _) => Err(NOT_USER_FIELD),
        (Field::Password, _) => Err(NOT_PASSWORD_FIELD),
    }
}

/// The input desktop, its focus and its keyboard, as [`type_credential`] uses
/// them (UI Automation and SendInput on Windows, a fake in the tests).
pub(crate) trait Desk {
    /// The name of the input desktop now (`None`: cannot be known).
    fn desktop(&self) -> Option<String>;
    fn focused(&self) -> Focused;
    /// Types the units, asking `keep_going` before each.
    fn type_units(&self, units: &[u16], keep_going: &mut dyn FnMut() -> bool) -> Result<(), String>;
    /// Presses one key (`Tab`, `Enter`).
    fn press(&self, code: &str) -> Result<(), String>;
    /// Waits for the focus to move after a key.
    fn settle(&self);
}

/// Types a credential into the focused field, after checking it is the right
/// one, then (for `with_user`) Tab and the check of the password field; Enter
/// only when every check passed. Stops before the next character as soon as
/// the input desktop changes or `allowed` says no (the switch went off). The
/// error is an `@agent.credential_*` key (`failed: detail` for a failure of the
/// system).
pub(crate) fn type_credential(
    desk: &dyn Desk,
    user: &Secret,
    password: &Secret,
    with_user: bool,
    enter: bool,
    allowed: &(dyn Fn() -> bool + Sync),
) -> Result<(), String> {
    let Some(start) = desk.desktop() else { return Err(UNSUPPORTED.into()) };
    let stopped = || -> Option<&'static str> {
        if desk.desktop().as_deref() != Some(start.as_str()) {
            Some(DESKTOP_CHANGED)
        } else if !allowed() {
            Some(SWITCHED_OFF)
        } else {
            None
        }
    };
    let failed = |e: String| format!("{FAILED}: {e}");
    let type_text = |units: &[u16]| -> Result<(), String> {
        let mut why = None;
        let typed = desk.type_units(units, &mut || {
            why = stopped();
            why.is_none()
        });
        if let Some(reason) = why.or_else(stopped) {
            return Err(reason.into());
        }
        typed.map_err(failed)
    };

    if with_user {
        if user.is_empty() {
            return Err(NOT_USER_FIELD.into());
        }
        focus_ok(Field::User, desk.focused())?;
        type_text(&user.units())?;
        desk.press("Tab").map_err(failed)?;
        desk.settle();
    }
    focus_ok(Field::Password, desk.focused())?;
    type_text(&password.units())?;
    if enter {
        if let Some(reason) = stopped() {
            return Err(reason.into());
        }
        desk.press("Enter").map_err(failed)?;
    }
    Ok(())
}

/// Types the credential on a thread of its own, moved to the input desktop
/// (`Winlogon` for the UAC prompt and the sign-in screens: a new thread each
/// time, since a thread with windows or COM cannot change desktop), and gives
/// the outcome's error (`None`: typed). The secrets are wiped when the thread
/// ends, with the request.
pub(crate) async fn type_on_input_desktop(
    request: Request,
    allowed: impl Fn() -> bool + Send + Sync + 'static,
) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new().name("credential".into()).spawn(move || {
        let result = type_here(&request, &allowed);
        drop(request);
        let _ = tx.send(result.err());
    });
    if let Err(e) = spawned {
        return Some(format!("{FAILED}: {e}"));
    }
    rx.await.unwrap_or_else(|_| Some(format!("{FAILED}: typing thread lost")))
}

#[cfg(windows)]
fn type_here(request: &Request, allowed: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
    let desk = crate::credentials_win::WinDesk::open(typing_mode(), pace())?;
    type_credential(&desk, &request.user, &request.password, request.with_user, request.enter, allowed)
}

#[cfg(not(windows))]
fn type_here(_: &Request, _: &(dyn Fn() -> bool + Sync)) -> Result<(), String> {
    Err(UNSUPPORTED.into())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    fn request(id: &str, session: &str, expires: i64) -> Request {
        Request::from(Credential {
            session_id: session.into(),
            request_id: id.into(),
            name: "Studio – local admin".into(),
            user: "admin-user".into(),
            password: "Pa55-word!".into(),
            with_user: false,
            enter: true,
            expires,
            account: "Tech".into(),
        })
    }

    /// A line break or a tab in the user name or password is never typed.
    #[test]
    fn control_characters_refused() {
        let now = 1_000;
        let mut r = request("r1", "s1", now + 60);
        assert_eq!(check(&r, now, None), Ok(()));
        r.user = Secret::new(".\nuvira".into());
        assert_eq!(check(&r, now, None), Err(CONTROL_CHARACTERS));
        let mut r = request("r2", "s1", now + 60);
        r.password = Secret::new("pass\tword".into());
        assert_eq!(check(&r, now, None), Err(CONTROL_CHARACTERS));
        let mut r = request("r3", "s1", now + 60);
        r.user = Secret::new(".\\nuvira".into());
        assert_eq!(check(&r, now, None), Ok(()), "a backslash is not a control character");
    }

    /// Never the user name nor the password in a Debug (a log line, a panic).
    #[test]
    fn secrets_never_printed() {
        let r = request("r1", "s1", 100);
        for text in [format!("{r:?}"), format!("{r:#?}"), format!("{:?}", r.password)] {
            assert!(!text.contains("admin-user") && !text.contains("Pa55-word"), "{text}");
        }
        assert!(format!("{r:?}").contains("r1"));
        let outcome = Outcome::of(&r, None);
        assert!(!format!("{outcome:?}").contains("Pa55"));
        assert_eq!(&*r.password.units(), &"Pa55-word!".encode_utf16().collect::<Vec<_>>());
    }

    /// To the session it names; nobody there: not_here; a second time: used.
    #[tokio::test]
    async fn routing_and_replay() {
        let hub = Hub::default();
        let now = 1_000;
        // No session at all.
        let answer = hub.route(request("r1", "s1", now + 60), now).expect("answered");
        assert_eq!((answer.request_id.as_str(), answer.ok, answer.error.as_str()), ("r1", false, NOT_HERE));
        // A session registered: it gets it.
        let (registration, mut rx) = hub.register("s2");
        assert!(hub.route(request("r2", "s2", now + 60), now).is_none());
        let got = rx.try_recv().expect("delivered");
        assert_eq!((got.request_id.as_str(), got.session_id.as_str()), ("r2", "s2"));
        // Another session's ID: not here.
        let answer = hub.route(request("r3", "other", now + 60), now).expect("answered");
        assert_eq!(answer.error, NOT_HERE);
        // The same request again, to the right session: used, not delivered.
        let answer = hub.route(request("r2", "s2", now + 60), now).expect("answered");
        assert_eq!(answer.error, USED);
        assert!(rx.try_recv().is_err());
        // Even a refused one cannot come back.
        assert_eq!(hub.route(request("r1", "s2", now + 60), now).expect("answered").error, USED);
        // The session ended: not here any more.
        drop(registration);
        assert_eq!(hub.route(request("r4", "s2", now + 60), now).expect("answered").error, NOT_HERE);
        // A session whose receiver is gone (ending): not here.
        let (_registration, rx) = hub.register("s3");
        drop(rx);
        assert_eq!(hub.route(request("r5", "s3", now + 60), now).expect("answered").error, NOT_HERE);
        // Without an ID: refused.
        assert_eq!(hub.route(request("", "s3", now + 60), now).expect("answered").error, FAILED);
        // The session's answer goes to the server.
        hub.finish(&Outcome::of(&got, Some(EXPIRED.into())));
        let sent = hub.results.lock().await.try_recv().expect("result");
        assert_eq!((sent.request_id.as_str(), sent.ok, sent.error.as_str()), ("r2", false, EXPIRED));
    }

    /// The seen IDs are forgotten once they could only be refused as expired.
    #[test]
    fn replay_memory_is_bounded() {
        let hub = Hub::default();
        assert_eq!(hub.route(request("old", "x", 100), 50).expect("answered").error, NOT_HERE);
        // Still remembered within the tolerance.
        assert_eq!(hub.route(request("old", "x", 100), 100 + CLOCK_TOLERANCE_S).unwrap().error, USED);
        // Past it, forgotten (and it would be expired in the session anyway).
        hub.route(request("new", "x", 1000), 1000);
        assert!(!hub.seen.lock().unwrap().contains_key("old"));
        for i in 0..SEEN_MAX + 10 {
            hub.route(request(&format!("r{i}"), "x", 2000), 1000);
        }
        assert!(hub.seen.lock().unwrap().len() <= SEEN_MAX);
    }

    /// Expired with the clock tolerance, then the session's refusal.
    #[test]
    fn expiry_and_refusals() {
        let r = request("r", "s", 1_000);
        assert_eq!(check(&r, 900, None), Ok(()));
        assert_eq!(check(&r, 1_000 + CLOCK_TOLERANCE_S, None), Ok(()));
        assert_eq!(check(&r, 1_001 + CLOCK_TOLERANCE_S, None), Err(EXPIRED));
        // Expired comes first.
        assert_eq!(check(&r, 2_000, Some(RULES)), Err(EXPIRED));
        assert_eq!(check(&r, 900, Some(SWITCHED_OFF)), Err(SWITCHED_OFF));
        assert_eq!(check(&request("r", "s", i64::MAX), 0, None), Ok(()));

        assert_eq!(refusal(true, true, false), Some(UNSUPPORTED));
        assert_eq!(refusal(false, true, false), Some(RULES));
        assert_eq!(refusal(false, false, false), Some(SWITCHED_OFF));
        assert_eq!(refusal(false, false, true), None);
        if !cfg!(windows) {
            assert!(!supported(), "only Windows types credentials");
        }
    }

    #[test]
    fn focus_decision() {
        use Focused::*;
        assert_eq!(focus_ok(Field::Password, Password), Ok(()));
        for f in [Edit, Other, Unknown] {
            assert_eq!(focus_ok(Field::Password, f), Err(NOT_PASSWORD_FIELD));
        }
        assert_eq!(focus_ok(Field::User, Edit), Ok(()));
        for f in [Password, Other, Unknown] {
            assert_eq!(focus_ok(Field::User, f), Err(NOT_USER_FIELD));
        }
    }

    #[test]
    fn typing_mode_from_the_environment() {
        use nuvira_input::SecretTyping::*;
        assert_eq!(typing_mode_of(None), Unicode);
        assert_eq!(typing_mode_of(Some("unicode")), Unicode);
        assert_eq!(typing_mode_of(Some("auto")), Unicode);
        assert_eq!(typing_mode_of(Some(" Keys ")), Keys);
    }

    /// A screen with a focus that moves on Tab, and a log of what was done.
    #[derive(Default)]
    struct FakeDesk {
        desktops: RefCell<Vec<&'static str>>,
        /// Focus before and after the Tab.
        focus: RefCell<Vec<Focused>>,
        typed: RefCell<String>,
        keys: RefCell<Vec<String>>,
        /// The desktop changes after this many characters.
        switch_desktop_after: Option<usize>,
        fail_typing: bool,
    }

    impl FakeDesk {
        fn new(focus: &[Focused]) -> Self {
            FakeDesk {
                desktops: RefCell::new(vec!["Winlogon"]),
                focus: RefCell::new(focus.to_vec()),
                ..Default::default()
            }
        }
        fn typed(&self) -> String {
            self.typed.borrow().clone()
        }
        fn keys(&self) -> Vec<String> {
            self.keys.borrow().clone()
        }
    }

    impl Desk for FakeDesk {
        fn desktop(&self) -> Option<String> {
            self.desktops.borrow().last().map(|d| d.to_string())
        }
        fn focused(&self) -> Focused {
            self.focus.borrow().first().copied().unwrap_or(Focused::Unknown)
        }
        fn type_units(&self, units: &[u16], keep_going: &mut dyn FnMut() -> bool) -> Result<(), String> {
            if self.fail_typing {
                return Err("SendInput refused".into());
            }
            for c in char::decode_utf16(units.iter().copied()) {
                if !keep_going() {
                    return Err("stopped".into());
                }
                self.typed.borrow_mut().push(c.unwrap());
                if self.switch_desktop_after == Some(self.typed.borrow().chars().count()) {
                    self.desktops.borrow_mut().push("Default");
                }
            }
            Ok(())
        }
        fn press(&self, code: &str) -> Result<(), String> {
            self.keys.borrow_mut().push(code.to_string());
            let mut focus = self.focus.borrow_mut();
            if code == "Tab" && focus.len() > 1 {
                focus.remove(0);
            }
            Ok(())
        }
        fn settle(&self) {}
    }

    fn secrets() -> (Secret, Secret) {
        (Secret::new("admin".into()), Secret::new("pässwörd€".into()))
    }

    #[test]
    fn password_only() {
        let (user, password) = secrets();
        let yes = || true;
        // Into a password field, then Enter.
        let desk = FakeDesk::new(&[Focused::Password]);
        assert_eq!(type_credential(&desk, &user, &password, false, true, &yes), Ok(()));
        assert_eq!((desk.typed(), desk.keys()), ("pässwörd€".to_string(), vec!["Enter".to_string()]));
        // Without Enter.
        let desk = FakeDesk::new(&[Focused::Password]);
        assert_eq!(type_credential(&desk, &user, &password, false, false, &yes), Ok(()));
        assert!(desk.keys().is_empty());
        // A normal text field, or nothing: refused, nothing typed.
        for focus in [Focused::Edit, Focused::Other, Focused::Unknown] {
            let desk = FakeDesk::new(&[focus]);
            let r = type_credential(&desk, &user, &password, false, true, &yes);
            assert_eq!(r, Err(NOT_PASSWORD_FIELD.to_string()));
            assert!(desk.typed().is_empty() && desk.keys().is_empty());
        }
    }

    #[test]
    fn user_and_password() {
        let (user, password) = secrets();
        let yes = || true;
        let desk = FakeDesk::new(&[Focused::Edit, Focused::Password]);
        assert_eq!(type_credential(&desk, &user, &password, true, true, &yes), Ok(()));
        assert_eq!(desk.typed(), "adminpässwörd€");
        assert_eq!(desk.keys(), ["Tab", "Enter"]);
        // The focus on the password field already: the user name is not typed there.
        let desk = FakeDesk::new(&[Focused::Password]);
        assert_eq!(type_credential(&desk, &user, &password, true, true, &yes), Err(NOT_USER_FIELD.into()));
        assert!(desk.typed().is_empty());
        // After Tab the focus is not on a password field: the password is not typed.
        let desk = FakeDesk::new(&[Focused::Edit, Focused::Other]);
        let r = type_credential(&desk, &user, &password, true, true, &yes);
        assert_eq!(r, Err(NOT_PASSWORD_FIELD.into()));
        assert_eq!((desk.typed(), desk.keys()), ("admin".to_string(), vec!["Tab".to_string()]));
        // No user name saved: refused.
        let empty = Secret::new(String::new());
        let desk = FakeDesk::new(&[Focused::Edit, Focused::Password]);
        assert_eq!(type_credential(&desk, &empty, &password, true, true, &yes), Err(NOT_USER_FIELD.into()));
    }

    #[test]
    fn stops_when_the_desktop_or_the_switch_changes() {
        let (user, password) = secrets();
        // The desktop changes while the password is typed: no Enter.
        let desk = FakeDesk { switch_desktop_after: Some(3), ..FakeDesk::new(&[Focused::Password]) };
        let r = type_credential(&desk, &user, &password, false, true, &|| true);
        assert_eq!(r, Err(DESKTOP_CHANGED.into()));
        assert!(desk.keys().is_empty());
        // The switch goes off: stops between characters, no Enter.
        let count = std::sync::atomic::AtomicUsize::new(0);
        let allowed = || count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4;
        let desk = FakeDesk::new(&[Focused::Password]);
        let r = type_credential(&desk, &user, &password, false, true, &allowed);
        assert_eq!(r, Err(SWITCHED_OFF.into()));
        assert!(desk.typed().chars().count() < 9 && desk.keys().is_empty());
        // Off from the start: nothing typed.
        let desk = FakeDesk::new(&[Focused::Password]);
        assert_eq!(
            type_credential(&desk, &user, &password, false, true, &|| false),
            Err(SWITCHED_OFF.into())
        );
        assert!(desk.typed().is_empty());
        // No desktop known: not possible here.
        let desk = FakeDesk::new(&[Focused::Password]);
        desk.desktops.borrow_mut().clear();
        assert_eq!(type_credential(&desk, &user, &password, false, true, &|| true), Err(UNSUPPORTED.into()));
        // The system refuses the keys: failed with the detail.
        let desk = FakeDesk { fail_typing: true, ..FakeDesk::new(&[Focused::Password]) };
        let r = type_credential(&desk, &user, &password, false, true, &|| true).unwrap_err();
        assert_eq!(r, format!("{FAILED}: SendInput refused"));
    }
}
