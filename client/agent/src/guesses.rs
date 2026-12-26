//! Limits on wrong passwords, against online guessing of the passwords (review
//! AGT-4). Two brakes, both refused before any password is checked (no PBKDF2 for
//! a refused attempt) and answered like a wrong password (nothing tells the viewer
//! it is locked out, nothing to learn from the answer):
//!
//! - per viewer ID: after [`MAX_WRONG`] wrong passwords that ID is refused for
//!   [`FIRST_LOCK`], doubling with each further wrong one up to [`MAX_LOCK`]; it is
//!   forgotten [`WINDOW`] after its last wrong password (or the end of its lock);
//! - on the whole computer: after [`BUDGET`] wrong passwords in [`WINDOW`], from
//!   any ID, only the IDs that already gave a right password here since the agent
//!   started are let in. Someone guessing with new IDs cannot lock out a known
//!   technician; a technician new to this computer waits until the attack stops.
//!
//! Everything is in memory: it starts empty when the agent starts.

use std::collections::{HashMap, HashSet, VecDeque};

use tokio::time::{Duration, Instant};

/// Wrong passwords from one viewer ID before it is refused for a while.
pub(crate) const MAX_WRONG: u32 = 5;
/// How long wrong passwords are remembered.
pub(crate) const WINDOW: Duration = Duration::from_secs(600);
/// First refusal of a viewer ID, doubled with each further wrong password.
pub(crate) const FIRST_LOCK: Duration = Duration::from_secs(60);
pub(crate) const MAX_LOCK: Duration = Duration::from_secs(900);
/// Wrong passwords in [`WINDOW`] (all IDs together) after which only known IDs are let in.
pub(crate) const BUDGET: usize = 20;

/// Why an attempt is refused before its password is checked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// This viewer ID gave too many wrong passwords.
    Locked,
    /// Too many wrong passwords on this computer, and this ID never gave a right one.
    Budget,
}

/// What a wrong password changed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Wrong {
    /// The viewer ID is refused from now for this long.
    pub lock: Option<Duration>,
    /// This wrong password used up the computer's budget.
    pub budget_reached: bool,
}

/// A wrong password counted in advance ([`Guesses::attempt`]).
#[derive(Debug)]
pub(crate) struct Attempt {
    at: Instant,
    /// The viewer's lock as this attempt left it, and as it was before.
    until: Option<Instant>,
    until_before: Option<Instant>,
}

#[derive(Default)]
pub(crate) struct Guesses {
    by_viewer: HashMap<String, Viewer>,
    /// When the recent wrong passwords came, all IDs together.
    recent: VecDeque<Instant>,
    /// IDs that gave a right password since the agent started.
    known: HashSet<String>,
}

struct Viewer {
    wrong: u32,
    last: Instant,
    until: Option<Instant>,
}

impl Guesses {
    /// `Some` when this viewer is refused without checking its password.
    pub(crate) fn check(&mut self, viewer: &str) -> Option<Refusal> {
        let now = Instant::now();
        self.prune(now);
        if self.by_viewer.get(viewer).and_then(|v| v.until).is_some_and(|until| now < until) {
            return Some(Refusal::Locked);
        }
        if self.recent.len() >= BUDGET && !self.known.contains(viewer) {
            return Some(Refusal::Budget);
        }
        None
    }

    /// A wrong password from `viewer`.
    pub(crate) fn wrong(&mut self, viewer: &str) -> Wrong {
        let now = Instant::now();
        self.prune(now);
        self.recent.push_back(now);
        let entry =
            self.by_viewer.entry(viewer.to_string()).or_insert(Viewer { wrong: 0, last: now, until: None });
        entry.wrong += 1;
        entry.last = now;
        let lock = (entry.wrong >= MAX_WRONG).then(|| {
            let lock = FIRST_LOCK.saturating_mul(1 << (entry.wrong - MAX_WRONG).min(4)).min(MAX_LOCK);
            entry.until = Some(now + lock);
            lock
        });
        Wrong { lock, budget_reached: self.recent.len() == BUDGET }
    }

    /// An attempt whose answer tells the viewer whether its password is right
    /// before it proves anything (the exchange on the local network, `lan`):
    /// counted as a wrong password first, so that leaving without a word counts
    /// too, and attempts side by side cannot pass the limits. `None`: refused.
    /// [`Guesses::proven`] takes the count back.
    pub(crate) fn attempt(&mut self, viewer: &str) -> Option<Attempt> {
        if self.check(viewer).is_some() {
            return None;
        }
        let until_before = self.by_viewer.get(viewer).and_then(|v| v.until);
        self.wrong(viewer);
        let (at, until) = self.by_viewer.get(viewer).map(|v| (v.last, v.until))?;
        Some(Attempt { at, until, until_before })
    }

    /// The viewer of `attempt` proved what it knows: that attempt was not wrong.
    /// The others stay counted.
    pub(crate) fn proven(&mut self, viewer: &str, attempt: &Attempt) {
        if let Some(i) = self.recent.iter().rposition(|t| *t == attempt.at) {
            self.recent.remove(i);
        }
        let Some(entry) = self.by_viewer.get_mut(viewer) else { return };
        entry.wrong = entry.wrong.saturating_sub(1);
        // Its own lock only: one set by a later wrong password holds.
        if entry.until == attempt.until {
            entry.until = attempt.until_before;
        }
        if entry.wrong == 0 {
            self.by_viewer.remove(viewer);
        }
    }

    /// A right password from `viewer`: its wrong ones are forgotten, and it is let in
    /// also while the computer's budget is used up.
    pub(crate) fn right(&mut self, viewer: &str) {
        self.by_viewer.remove(viewer);
        self.known.insert(viewer.to_string());
    }

    fn prune(&mut self, now: Instant) {
        while self.recent.front().is_some_and(|t| now.saturating_duration_since(*t) >= WINDOW) {
            self.recent.pop_front();
        }
        self.by_viewer
            .retain(|_, v| now.saturating_duration_since(v.until.unwrap_or(v.last).max(v.last)) < WINDOW);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Attempts counted in advance: side by side they stop at the limit, and one
    /// that proves its password takes back its own count only.
    #[tokio::test(start_paused = true)]
    async fn attempts_count_in_advance_and_a_proven_one_does_not() {
        let mut g = Guesses::default();
        let open: Vec<_> = (0..MAX_WRONG).map(|_| g.attempt("a").expect("let in")).collect();
        assert!(g.attempt("a").is_none(), "no more side by side");
        g.proven("a", open.last().unwrap());
        assert_eq!(g.check("a"), None, "the last one was right");
        assert_eq!(g.recent.len(), MAX_WRONG as usize - 1);
        assert!(g.attempt("a").is_some());
        assert_eq!(g.check("a"), Some(Refusal::Locked), "the other four still count");
        // Any number of proven attempts leaves nothing behind.
        for _ in 0..BUDGET * 2 {
            let one = g.attempt("b").expect("let in");
            g.proven("b", &one);
        }
        assert_eq!(g.recent.len(), MAX_WRONG as usize);
        assert!(!g.by_viewer.contains_key("b"));
        // A right one after an expired lock: not locked again by its own count.
        tokio::time::advance(FIRST_LOCK).await;
        let one = g.attempt("a").expect("the lock is over");
        g.proven("a", &one);
        assert_eq!(g.check("a"), None);
        // An earlier attempt proven late does not lift a later lock.
        let mut g = Guesses::default();
        let early = g.attempt("c").unwrap();
        for _ in 0..MAX_WRONG {
            g.wrong("c");
        }
        g.proven("c", &early);
        assert_eq!(g.check("c"), Some(Refusal::Locked));
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_is_locked_after_max_wrong_and_the_lock_doubles() {
        let mut g = Guesses::default();
        for _ in 1..MAX_WRONG {
            assert_eq!(g.check("a"), None);
            assert_eq!(g.wrong("a"), Wrong::default());
        }
        assert_eq!(g.check("a"), None);
        assert_eq!(g.wrong("a").lock, Some(FIRST_LOCK));
        assert_eq!(g.check("a"), Some(Refusal::Locked));
        assert_eq!(g.check("b"), None, "other IDs are not locked");
        tokio::time::advance(FIRST_LOCK).await;
        assert_eq!(g.check("a"), None);
        // Each further wrong one doubles the lock, up to MAX_LOCK.
        let mut expected = FIRST_LOCK;
        for _ in 0..6 {
            expected = (expected * 2).min(MAX_LOCK);
            assert_eq!(g.wrong("a").lock, Some(expected));
            assert_eq!(g.check("a"), Some(Refusal::Locked));
            tokio::time::advance(expected - Duration::from_secs(1)).await;
            assert_eq!(g.check("a"), Some(Refusal::Locked));
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(g.check("a"), None);
        }
        assert_eq!(expected, MAX_LOCK);
    }

    #[tokio::test(start_paused = true)]
    async fn wrong_passwords_are_forgotten_after_the_window() {
        let mut g = Guesses::default();
        for _ in 1..MAX_WRONG {
            g.wrong("a");
        }
        tokio::time::advance(WINDOW).await;
        // Forgotten: MAX_WRONG - 1 more before a lock.
        for _ in 1..MAX_WRONG {
            assert_eq!(g.wrong("a").lock, None);
        }
        assert!(g.wrong("a").lock.is_some());
        // After a lock, the window counts from the lock's end.
        tokio::time::advance(FIRST_LOCK + WINDOW - Duration::from_secs(1)).await;
        assert_eq!(g.wrong("a").lock, Some(FIRST_LOCK * 2), "still remembered");
        tokio::time::advance(FIRST_LOCK * 2 + WINDOW).await;
        assert_eq!(g.wrong("a").lock, None, "forgotten");
        assert_eq!(g.by_viewer.len(), 1);
        assert!(g.recent.len() < BUDGET);
    }

    #[tokio::test(start_paused = true)]
    async fn a_right_password_forgets_the_wrong_ones() {
        let mut g = Guesses::default();
        for _ in 1..MAX_WRONG {
            g.wrong("a");
        }
        g.right("a");
        for _ in 1..MAX_WRONG {
            assert_eq!(g.wrong("a").lock, None);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_refuses_only_ids_never_right_here() {
        let mut g = Guesses::default();
        g.right("known");
        // Many new IDs, a few wrong passwords each (never locked one by one).
        let mut reached = 0;
        for i in 0..BUDGET {
            let w = g.wrong(&format!("new{}", i / 2));
            assert_eq!(w.lock, None);
            reached += usize::from(w.budget_reached);
        }
        assert_eq!(reached, 1, "said once");
        assert_eq!(g.check("new0"), Some(Refusal::Budget));
        assert_eq!(g.check("never-seen"), Some(Refusal::Budget));
        assert_eq!(g.check("known"), None, "a known technician still gets in");
        // A known ID with wrong passwords is still locked on its own count.
        for _ in 0..MAX_WRONG {
            g.wrong("known");
        }
        assert_eq!(g.check("known"), Some(Refusal::Locked));
        // The budget frees itself once the wrong passwords are old enough.
        tokio::time::advance(WINDOW).await;
        assert_eq!(g.check("never-seen"), None);
        assert!(g.by_viewer.len() <= 1, "old IDs are forgotten");
    }
}
