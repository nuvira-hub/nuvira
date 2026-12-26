//! What a session does by itself when the screen it shows goes away or the
//! monitors are laid out differently: which screen to show next, and when to try
//! again if it does not open. Decisions only, the session carries them out
//! (`video::Showing`).

use std::time::{Duration, Instant};

use nuvira_capture::{ALL_DISPLAYS, Display};

/// A new layout is acted on once it has stayed the same this long: Windows changes
/// several monitors one after the other.
const SETTLE: Duration = Duration::from_millis(400);
/// The same, when the screen shown is not in it: a monitor that goes to sleep, a
/// driver that restarts or a change of resolution can take it away for a moment.
const GONE: Duration = Duration::from_secs(2);
/// A screen that did not open is tried again this often, after [`EAGER`] less.
const RETRY: Duration = Duration::from_secs(1);
const RETRY_LATER: Duration = Duration::from_secs(5);
const EAGER: Duration = Duration::from_secs(10);

/// While a screen is captured the slower way ([`Screens::better_due`]) the better one
/// is asked for after this long, then twice as long every time.
#[cfg(any(windows, test))]
const BETTER: Duration = Duration::from_secs(1);
#[cfg(any(windows, test))]
const BETTER_LATER: Duration = Duration::from_secs(60);

/// A capture or an encoder that stops again this soon goes on in software.
const AGAIN: Duration = Duration::from_secs(60);

/// The screen to show next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Target {
    /// The screen with this name.
    Named(String),
    Primary,
    /// All of them in one picture.
    All,
}

impl Target {
    /// The one that shows `display` again.
    pub(crate) fn of(display: &Display) -> Self {
        match display.index {
            ALL_DISPLAYS => Self::All,
            _ => Self::Named(display.name.clone()),
        }
    }

    /// Its index among the screens there are now; one that is not there any more
    /// becomes the primary one, all of them too when only one is left.
    pub(crate) fn index(&self, screens: &[Display]) -> Option<usize> {
        let named = match self {
            Self::All if self.is_in(screens) => return Some(ALL_DISPLAYS),
            Self::Named(name) => screens.iter().find(|d| d.name == *name),
            Self::Primary | Self::All => None,
        };
        named.or(screens.iter().find(|d| d.primary)).or(screens.first()).map(|d| d.index)
    }
}

/// The monitors as the session last knew them, and what became of the screen shown.
pub(crate) struct Screens {
    known: Vec<Display>,
    /// A layout that differs from `known`, and since when it is like this.
    other: Option<(Vec<Display>, Instant)>,
    /// The screen the session left because it went away: shown again when it is
    /// back, unless the viewer chose another one meanwhile.
    left: Option<Target>,
    /// The capture did not open: since when, and when to try again.
    closed: Option<(Instant, Instant)>,
    /// When a running capture or its encoder last stopped.
    stopped: Option<Instant>,
    /// The better capture: when to ask for it next, and the wait after that.
    #[cfg(any(windows, test))]
    better: Option<(Instant, Duration)>,
}

impl Screens {
    pub(crate) fn new(layout: Option<Vec<Display>>) -> Self {
        Self {
            known: layout.unwrap_or_default(),
            other: None,
            left: None,
            closed: None,
            stopped: None,
            #[cfg(any(windows, test))]
            better: None,
        }
    }

    /// The session has just opened a screen, or tried to, with this layout.
    pub(crate) fn opened(&mut self, now: Instant, layout: Option<Vec<Display>>, ok: bool) {
        self.known = layout.unwrap_or_default();
        self.other = None;
        self.closed = match (ok, self.closed) {
            (true, _) => None,
            (false, closed) => {
                let since = closed.map_or(now, |(since, _)| since);
                let wait = if now.duration_since(since) < EAGER { RETRY } else { RETRY_LATER };
                Some((since, now + wait))
            }
        };
    }

    /// The session opens the screen again because the capture or the encoder stopped
    /// (`running`), or did not open: whether in software from now on. The first time
    /// the hardware gets another chance, 10 s of it while nothing opens (a driver
    /// being updated); not when it stopped a short while before.
    pub(crate) fn software(&mut self, now: Instant, running: bool) -> bool {
        if running {
            return self.stopped.replace(now).is_some_and(|last| now.duration_since(last) < AGAIN);
        }
        self.stopped.is_some() && self.closed.is_some_and(|(since, _)| now.duration_since(since) >= EAGER)
    }

    /// `second_best`: the running capture is the slower one because the screen refused
    /// the better one (on Windows while the display is off, as at the start of many
    /// unattended sessions). Whether to look now if it would take it. Where it never
    /// does (some virtual machines) this ends at once a minute.
    #[cfg(any(windows, test))]
    pub(crate) fn better_due(&mut self, now: Instant, second_best: bool) -> bool {
        if !second_best {
            self.better = None;
            return false;
        }
        let (next, wait) = *self.better.get_or_insert((now + BETTER, 2 * BETTER));
        if now < next {
            return false;
        }
        self.better = Some((now + wait, (2 * wait).min(BETTER_LATER)));
        true
    }

    /// The viewer chose a screen: the session no longer goes back to the one it left.
    pub(crate) fn chosen(&mut self) {
        self.left = None;
    }

    /// The monitors are changing: not the moment to judge the capture's size.
    pub(crate) fn changing(&self) -> bool {
        self.other.is_some()
    }

    /// Looks at the monitors now (`None`: the system does not tell) while `shown` is
    /// on the viewer; the screen to open, if the session must open one. `failed`:
    /// nothing is being captured.
    pub(crate) fn step(
        &mut self,
        now: Instant,
        shown: &Display,
        layout: Option<Vec<Display>>,
        failed: bool,
    ) -> Option<Target> {
        if let Some(layout) = layout
            && let Some(target) = self.follow(now, shown, layout)
        {
            return Some(target);
        }
        let due = self.closed.is_none_or(|(_, next)| now >= next);
        (failed && due && self.other.is_none()).then(|| Target::of(shown))
    }

    fn follow(&mut self, now: Instant, shown: &Display, layout: Vec<Display>) -> Option<Target> {
        // Changed and back as it was: seen as a change too, the capture may be tied
        // to the monitor there was before.
        if self.other.is_none() && same(&self.known, &layout) {
            return None;
        }
        let since = match &self.other {
            Some((other, since)) if same(other, &layout) => *since,
            _ => now,
        };
        let there = Target::of(shown).is_in(&layout);
        let settled = now.duration_since(since) >= if there { SETTLE } else { GONE };
        // No monitor at all: nothing to open, what is there next counts.
        if !settled || layout.is_empty() {
            self.other = Some((layout, since));
            return None;
        }
        (self.known, self.other) = (layout, None);
        if let Some(left) = self.left.take_if(|left| left.is_in(&self.known)) {
            return Some(left);
        }
        if there {
            return Some(Target::of(shown));
        }
        self.left.get_or_insert_with(|| Target::of(shown));
        Some(Target::Primary)
    }
}

impl Target {
    fn is_in(&self, screens: &[Display]) -> bool {
        match self {
            Self::Named(name) => screens.iter().any(|d| d.name == *name),
            Self::Primary => !screens.is_empty(),
            Self::All => screens.len() > 1,
        }
    }
}

/// The same monitors in the same places (in whatever order the system lists them).
fn same(a: &[Display], b: &[Display]) -> bool {
    let key = |d: &Display| (d.name.clone(), d.left, d.top, d.width, d.height, d.primary);
    a.len() == b.len() && a.iter().all(|d| b.iter().any(|o| key(d) == key(o)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(index: usize, name: &str, left: i32, width: u32) -> Display {
        Display { index, name: name.into(), left, top: 0, width, height: 1080, primary: left == 0 }
    }

    fn two() -> Vec<Display> {
        vec![screen(0, "A", 0, 1920), screen(1, "B", 1920, 1280)]
    }

    fn all() -> Display {
        Display { index: ALL_DISPLAYS, primary: false, ..screen(0, "all screens", 0, 3200) }
    }

    /// The session's check, every 500 ms: what it opens, and how many checks after.
    struct Session {
        screens: Screens,
        shown: Display,
        now: Instant,
    }

    impl Session {
        fn new(layout: Vec<Display>, shown: usize) -> Self {
            let shown = layout[shown].clone();
            Self { screens: Screens::new(Some(layout)), shown, now: Instant::now() }
        }

        fn check(&mut self, layout: &[Display], failed: bool) -> Option<Target> {
            self.now += Duration::from_millis(500);
            self.screens.step(self.now, &self.shown, Some(layout.to_vec()), failed)
        }

        /// Checks until something is to be opened (at most `max` times), and opens it.
        fn opens(&mut self, layout: &[Display], max: usize) -> Option<(usize, Target)> {
            for n in 1..=max {
                if let Some(target) = self.check(layout, false) {
                    let index = target.index(layout).expect("a screen");
                    self.shown = match index {
                        ALL_DISPLAYS => all(),
                        _ => layout.iter().find(|d| d.index == index).expect("listed").clone(),
                    };
                    self.screens.opened(self.now, Some(layout.to_vec()), true);
                    return Some((n, target));
                }
            }
            None
        }
    }

    #[test]
    fn a_still_layout_changes_nothing() {
        let mut s = Session::new(two(), 1);
        assert_eq!(s.opens(&two(), 100), None);
        // Listed in another order: the same screens.
        assert_eq!(s.opens(&[two()[1].clone(), two()[0].clone()], 100), None);
    }

    /// The monitor shown is unplugged: another one takes its place after 2 s, and
    /// it is shown again when it is back.
    #[test]
    fn the_monitor_shown_goes_away_and_comes_back() {
        let mut s = Session::new(two(), 1);
        let alone = [screen(0, "A", 0, 1920)];
        assert_eq!(s.opens(&alone, 20), Some((5, Target::Primary)));
        assert_eq!(s.shown.name, "A");
        assert_eq!(s.opens(&alone, 100), None, "once");
        assert_eq!(s.opens(&two(), 20), Some((2, Target::Named("B".into()))));
        assert_eq!(s.shown.name, "B");
        assert_eq!(s.opens(&two(), 100), None);
    }

    #[test]
    fn a_screen_the_viewer_chose_is_kept() {
        let mut s = Session::new(two(), 1);
        let alone = [screen(0, "A", 0, 1920)];
        s.opens(&alone, 20);
        s.screens.chosen();
        assert_eq!(s.opens(&two(), 20), Some((2, Target::Named("A".into()))));
    }

    /// Asleep or restarting for a moment, no monitor at all included: the same
    /// screen is opened again, never another one.
    #[test]
    fn a_moment_without_the_monitor() {
        for gone in [vec![], vec![screen(0, "A", 0, 1920)]] {
            let mut s = Session::new(two(), 1);
            assert_eq!(s.opens(&gone, 3), None);
            assert_eq!(s.opens(&two(), 20), Some((2, Target::Named("B".into()))));
        }
        let mut s = Session::new(two(), 1);
        assert_eq!(s.opens(&[], 1000), None, "nothing to open");
    }

    /// A monitor added on the left moves the one shown and changes the indexes.
    #[test]
    fn the_screen_shown_is_followed_by_name() {
        let mut s = Session::new(vec![screen(0, "A", 0, 1920)], 0);
        let mut moved = vec![screen(0, "C", -1280, 1280), screen(1, "A", 0, 1920)];
        assert_eq!(s.opens(&moved, 20), Some((2, Target::Named("A".into()))));
        assert_eq!(s.shown.index, 1);
        moved[1].width = 1280;
        assert_eq!(s.opens(&moved, 20), Some((2, Target::Named("A".into()))));
    }

    /// "All screens" is laid out again at any change of the monitors; with one left
    /// that one is shown, and all of them again when there are more.
    #[test]
    fn all_screens_follow_the_layout() {
        let mut s = Session::new(two(), 0);
        s.shown = all();
        assert_eq!(s.opens(&two(), 100), None);
        let mut moved = two();
        moved[1].left = -1280;
        assert_eq!(s.opens(&moved, 20), Some((2, Target::All)));
        assert_eq!(s.shown.index, ALL_DISPLAYS);
        assert_eq!(s.opens(&[moved.clone(), vec![screen(2, "C", 1920, 800)]].concat(), 20), Some((2, Target::All)));
        assert_eq!(s.opens(&moved[..1], 20), Some((5, Target::Primary)));
        assert_eq!(s.shown.name, "A");
        assert_eq!(s.opens(&two(), 20), Some((2, Target::All)));
        assert_eq!(Target::All.index(&two()[..1]), Some(0));
    }

    /// Never given up, never in a tight loop: every second, then every five.
    #[test]
    fn a_screen_that_does_not_open_is_tried_again() {
        let mut s = Session::new(two(), 1);
        let mut tries = Vec::new();
        for n in 0..60 {
            if let Some(target) = s.check(&two(), true) {
                assert_eq!(target, Target::Named("B".into()));
                tries.push(n);
                s.screens.opened(s.now, Some(two()), false);
            }
        }
        assert_eq!(tries, [0, 2, 4, 6, 8, 10, 12, 14, 16, 18, 20, 30, 40, 50]);
        s.screens.opened(s.now, Some(two()), true);
        assert_eq!(s.check(&two(), false), None);
    }

    /// A graphics driver that restarts once keeps the hardware encoder; one that
    /// stops again shortly after, or never opens, ends in software.
    #[test]
    fn software_after_a_second_failure() {
        let mut s = Session::new(two(), 0);
        assert!(!s.screens.software(s.now, true), "first time");
        assert!(!s.screens.software(s.now + 2 * AGAIN, true), "long after");
        assert!(s.screens.software(s.now + 2 * AGAIN + AGAIN / 2, true), "again");

        let mut s = Session::new(two(), 0);
        assert!(!s.screens.software(s.now, true));
        s.screens.opened(s.now, Some(two()), false);
        assert!(!s.screens.software(s.now + EAGER / 2, false), "a driver takes a few seconds");
        assert!(s.screens.software(s.now + EAGER, false));

        // A monitor that is not there is no reason to leave the hardware.
        let mut s = Session::new(two(), 0);
        s.screens.opened(s.now, Some(two()), false);
        assert!(!s.screens.software(s.now + 2 * EAGER, false));
    }

    /// The better capture is asked for soon, then less and less often, also when the
    /// screen opened again is still captured the slower way; anew at the next time.
    #[test]
    fn the_better_capture_is_asked_for() {
        let mut s = Session::new(two(), 0);
        let start = s.now;
        let mut asked = Vec::new();
        for tenths in 0..2400 {
            let now = start + Duration::from_millis(100 * tenths);
            if s.screens.better_due(now, true) {
                asked.push(tenths / 10);
                s.screens.opened(now, Some(two()), true);
            }
        }
        assert_eq!(asked, [1, 3, 7, 15, 31, 63, 123, 183]);
        assert!(!s.screens.better_due(start + Duration::from_secs(300), false));
        assert!(!s.screens.better_due(start + Duration::from_secs(301), true));
        assert!(s.screens.better_due(start + Duration::from_secs(302), true));
    }

    /// Where the system does not tell the layout (Wayland, macOS).
    #[test]
    fn without_a_layout_only_a_failed_capture_is_opened_again() {
        let shown = screen(0, "A", 0, 1920);
        let mut screens = Screens::new(None);
        let now = Instant::now();
        assert_eq!(screens.step(now, &shown, None, false), None);
        assert_eq!(screens.step(now, &shown, None, true), Some(Target::Named("A".into())));
    }
}
