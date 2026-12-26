//! Wayland input: mouse and keyboard through the remote desktop portal, in the
//! same session that shares the screen (opened by the capture).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_portal::{PixelRect, WheelAxis};
use nuvira_proto::v1::input_event::Event;
use nuvira_proto::v1::{Button, InputEvent};
use tracing::debug;

use crate::ibus_watch::Event as Ibus;
use crate::{InputInjector, Piece, ScreenRect, keys};

/// Units of one wheel notch in [`nuvira_proto::v1::MouseWheel`].
const NOTCH: i32 = 120;

/// Most time IBus may take to show or commit an entry before the next character
/// goes anyway (it takes a few milliseconds).
const IBUS_LIMIT: Duration = Duration::from_secs(1);

/// Characters in a row IBus may leave unanswered before it is taken for stuck:
/// each one waits [`IBUS_LIMIT`], and a long text held the control for minutes.
const IBUS_MISSES: u32 = 3;

/// How long a stuck IBus is then left alone.
const IBUS_PAUSE: Duration = Duration::from_secs(10);

pub struct PortalInjector {
    session: Arc<nuvira_portal::Session>,
    /// The streamed picture in pixels: one screen of the session, or all of them.
    screen: Option<ScreenRect>,
    keys: HashSet<u16>,
    buttons: HashSet<i32>,
    /// Wheel movement smaller than a notch, kept for the next event.
    wheel: (i32, i32),
    /// Characters of the compositor's layout (keymap_wayland.rs), read at the
    /// first text: `None` inside if it could not be read.
    layout: Option<Option<HashMap<char, u32>>>,
    /// IBus's signals (ibus_watch.rs), opened at the first character the layout
    /// lacks: `None` inside without IBus.
    ibus: Option<Option<crate::ibus_watch::IbusWatch>>,
    misses: IbusMisses,
    /// Ends a text being typed (`InputInjector::stop_with`).
    stop: Arc<AtomicBool>,
}

/// The characters IBus left unanswered in a row (see [`IBUS_MISSES`]).
#[derive(Default)]
struct IbusMisses {
    count: u32,
    paused_until: Option<Instant>,
}

impl IbusMisses {
    fn paused(&self, now: Instant) -> bool {
        self.paused_until.is_some_and(|until| now < until)
    }

    fn note(&mut self, answered: bool, now: Instant) {
        self.count = if answered { 0 } else { self.count + 1 };
        if self.count >= IBUS_MISSES {
            debug!("IBus does not answer: its characters left out for a while");
            *self = Self { count: 0, paused_until: Some(now + IBUS_PAUSE) };
        }
    }
}

impl PortalInjector {
    pub fn new() -> Result<Self> {
        let session =
            nuvira_portal::current().context("no remote desktop session: the screen is not shared")?;
        Ok(Self {
            session,
            screen: None,
            keys: HashSet::new(),
            buttons: HashSet::new(),
            wheel: (0, 0),
            layout: None,
            ibus: None,
            misses: IbusMisses::default(),
            stop: Arc::default(),
        })
    }

    fn key(&mut self, code: &str, down: bool) {
        let Some(keycode) = keys::evdev_code(code) else {
            debug!("key without a Linux code: {code}");
            return;
        };
        if down {
            self.keys.insert(keycode);
        } else if !self.keys.remove(&keycode) {
            return;
        }
        self.session.key(keycode.into(), down);
    }

    /// Characters as keysyms, control characters as their keys. The compositor
    /// types a keysym only if its layout has it: the others go through the
    /// input method's Unicode entry where there is IBus (Ctrl+Shift+U, the hex
    /// code, space), and are left out elsewhere.
    fn text(&mut self, text: &str) {
        let layout = self.layout.get_or_insert_with(|| match crate::keymap_wayland::layout_chars() {
            Ok(chars) => {
                debug!(chars = chars.len(), "characters of the compositor's layout");
                Some(chars)
            }
            Err(e) => {
                debug!("compositor's layout not read: {e:#}");
                None
            }
        });
        let layout = layout.clone();
        for piece in crate::pieces_until(text, &self.stop) {
            match piece {
                Piece::Key(code) => {
                    self.key(code, true);
                    self.key(code, false);
                }
                Piece::Char(c) => match layout.as_ref().map(|l| l.get(&c).copied()) {
                    // The layout makes it, or the layout is not known: as a keysym.
                    Some(Some(keysym)) => self.tap_keysym(keysym),
                    None => self.tap_keysym(keys::keysym(c)),
                    Some(None) => self.unicode_entry(c),
                },
            }
        }
    }

    fn tap_keysym(&self, keysym: u32) {
        self.session.keysym(keysym as i32, true);
        self.session.keysym(keysym as i32, false);
    }

    /// IBus's Unicode entry: Ctrl+Shift+U, the code in hex, space; each step
    /// once IBus shows the last one (ibus_watch.rs). Without IBus the character
    /// is left out: the keys would reach the application as they are.
    fn unicode_entry(&mut self, c: char) {
        let ibus = self.ibus.get_or_insert_with(|| {
            if !ibus() {
                return None;
            }
            crate::ibus_watch::IbusWatch::open().inspect_err(|e| debug!("IBus not reachable: {e:#}")).ok()
        });
        let Some(watch) = ibus.as_mut() else {
            debug!("character not in the layout, left out (no IBus)");
            return;
        };
        if self.misses.paused(Instant::now()) {
            return;
        }
        watch.drain();
        let session = &self.session;
        let key = |code: u16, down: bool| session.key(code.into(), down);
        // Ctrl+Shift+U by position (evdev codes), released at once.
        let (ctrl, shift, u) = (29, 42, 22);
        key(ctrl, true);
        key(shift, true);
        key(u, true);
        key(u, false);
        key(shift, false);
        key(ctrl, false);
        if !watch.wait(IBUS_LIMIT, |e| matches!(e, Ibus::Preedit(t) if t.starts_with('u'))) {
            debug!("IBus did not open the Unicode entry: {c:?} left out");
            self.misses.note(false, Instant::now());
            return;
        }
        let tap = |keysym: u32| {
            session.keysym(keysym as i32, true);
            session.keysym(keysym as i32, false);
        };
        for digit in format!("{:x}", u32::from(c)).chars() {
            tap(keys::keysym(digit));
        }
        tap(keys::keysym(' '));
        let want = c.to_string();
        let committed = watch.wait(IBUS_LIMIT, |e| matches!(e, Ibus::Commit(t) if *t == want));
        if !committed {
            debug!("IBus did not commit {c:?}");
        }
        self.misses.note(committed, Instant::now());
    }

    fn button(&mut self, button: Button, down: bool) {
        // BTN_LEFT, BTN_RIGHT, BTN_MIDDLE, BTN_SIDE, BTN_EXTRA.
        let code = match button {
            Button::Left => 0x110,
            Button::Right => 0x111,
            Button::Middle => 0x112,
            Button::Back => 0x113,
            Button::Forward => 0x114,
            Button::Unspecified => return,
        };
        if down {
            self.buttons.insert(code);
        } else if !self.buttons.remove(&code) {
            return;
        }
        self.session.pointer_button(code, down);
    }

    fn wheel(&mut self, dx: i32, dy: i32) {
        self.wheel.0 += dx;
        self.wheel.1 += dy;
        let (steps_x, steps_y) = (self.wheel.0 / NOTCH, self.wheel.1 / NOTCH);
        self.wheel.0 -= steps_x * NOTCH;
        self.wheel.1 -= steps_y * NOTCH;
        // Windows' wheel is positive upwards, Linux's downwards.
        if steps_y != 0 {
            self.session.wheel(WheelAxis::Vertical, -steps_y);
        }
        if steps_x != 0 {
            self.session.wheel(WheelAxis::Horizontal, steps_x);
        }
    }
}

/// IBus is the session's input method (GNOME always has it): its Unicode entry works.
fn ibus() -> bool {
    let env = |name| std::env::var(name).unwrap_or_default().to_ascii_lowercase();
    env("XMODIFIERS").contains("ibus") || env("XDG_CURRENT_DESKTOP").contains("gnome")
}

impl InputInjector for PortalInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<()> {
        // The capture opens a new session when the system closed the old one
        // (screen locked and unlocked) or the screens changed (a resolution): the
        // input follows it.
        if let Some(session) = nuvira_portal::current()
            && !Arc::ptr_eq(&session, &self.session)
        {
            self.session = session;
            self.keys.clear();
            self.buttons.clear();
        }
        match &event.event {
            Some(Event::MouseMove(m)) => {
                // Logical coordinates of the screen under the point, as the portal
                // wants them, rounded as on X11 and Windows: Mutter and KWin cut
                // the fraction off, which put half the moves a pixel up or left.
                let (index, fx, fy) = place(&self.session, self.screen, f64::from(m.x), f64::from(m.y));
                let screen = self.session.screens()[index];
                let x = (fx * f64::from(screen.width.saturating_sub(1))).round();
                let y = (fy * f64::from(screen.height.saturating_sub(1))).round();
                self.session.pointer_motion(index, x, y);
            }
            Some(Event::MouseButton(b)) => self.button(b.button(), b.down),
            Some(Event::MouseWheel(w)) => self.wheel(w.dx, w.dy),
            Some(Event::Key(k)) => self.key(&k.code, k.down),
            // The portal has no Ctrl+Alt+Del; it would mean nothing on Linux anyway.
            Some(Event::SecureAttention(_)) => debug!("Ctrl+Alt+Del ignored on Linux"),
            Some(Event::Text(t)) => self.text(&t.text),
            None => {}
        }
        Ok(())
    }

    fn set_screen(&mut self, screen: ScreenRect) {
        self.screen = Some(screen);
    }

    fn stop_with(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }

    fn release_all(&mut self) {
        for keycode in std::mem::take(&mut self.keys) {
            self.session.key(keycode.into(), false);
        }
        for button in std::mem::take(&mut self.buttons) {
            self.session.pointer_button(button, false);
        }
        self.wheel = (0, 0);
    }
}

impl Drop for PortalInjector {
    fn drop(&mut self) {
        self.release_all();
    }
}

/// The screen of the session under the point `(x, y)` (fractions of the streamed
/// picture) and the point's fractions of that screen. One screen streamed: that
/// one (its pixel rectangle is the streamed one). All of them: the screen whose
/// place in that picture has the point (the nearest when it falls in a gap).
fn place(
    session: &nuvira_portal::Session,
    streamed: Option<ScreenRect>,
    x: f64,
    y: f64,
) -> (usize, f64, f64) {
    let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    let count = session.screens().len();
    let Some(s) = streamed.filter(|_| count > 1) else { return (0, x, y) };
    let rect = (s.left, s.top, s.width, s.height);
    if let Some(i) = (0..count).find(|&i| session.pixel_rect(i) == Some(rect)) {
        return (i, x, y);
    }
    pick(&session.pixel_rects(), rect, x, y)
}

/// See [`place`]: the screen of `rects` under the point of the picture `all`.
fn pick(rects: &[PixelRect], all: PixelRect, x: f64, y: f64) -> (usize, f64, f64) {
    let px = f64::from(all.0) + x * f64::from(all.2);
    let py = f64::from(all.1) + y * f64::from(all.3);
    let distance = |r: &PixelRect| {
        let dx = (f64::from(r.0) - px).max(px - f64::from(r.0 + r.2 as i32)).max(0.0);
        let dy = (f64::from(r.1) - py).max(py - f64::from(r.1 + r.3 as i32)).max(0.0);
        dx * dx + dy * dy
    };
    let Some((index, r)) = rects.iter().enumerate().min_by(|a, b| distance(a.1).total_cmp(&distance(b.1)))
    else {
        return (0, x, y);
    };
    let fx = ((px - f64::from(r.0)) / f64::from(r.2.max(1))).clamp(0.0, 1.0);
    let fy = ((py - f64::from(r.1)) / f64::from(r.3.max(1))).clamp(0.0, 1.0);
    (index, fx, fy)
}

#[cfg(test)]
mod ibus_tests {
    use super::*;

    #[test]
    fn a_stuck_ibus_is_left_alone_for_a_while() {
        let (mut misses, now) = (IbusMisses::default(), Instant::now());
        for answered in [false, false, true, false, false] {
            misses.note(answered, now);
        }
        assert!(!misses.paused(now), "never three in a row");
        misses.note(false, now);
        assert!(misses.paused(now) && !misses.paused(now + IBUS_PAUSE));
    }
}

#[cfg(test)]
mod place_tests {
    use super::pick;

    #[test]
    fn all_the_screens() {
        // 1920x1080 at 0,0 and 1280x1024 at 1920,0: the picture 3200x1080.
        let rects = [(0, 0, 1920, 1080), (1920, 0, 1280, 1024)];
        let all = (0, 0, 3200, 1080);
        assert_eq!(pick(&rects, all, 0.3, 0.5), (0, 0.5, 0.5));
        let (i, fx, fy) = pick(&rects, all, 0.8, 0.5);
        assert_eq!(i, 1);
        assert!((fx - 0.5).abs() < 1e-9 && (fy - 540.0 / 1024.0).abs() < 1e-9);
        // Below the second screen (black there): its bottom edge.
        assert_eq!(pick(&rects, all, 0.8, 0.999).0, 1);
        assert_eq!(pick(&rects, all, 0.8, 0.999).2, 1.0);
    }

    #[test]
    fn all_the_screens_with_mixed_scales() {
        use nuvira_portal::{Screen, pixel_rects};
        // 3840x2160 at 200%, 1920x1080 at 100% to its right: the picture 5760x2160.
        let screen = |left, width, height| Screen { node_id: 0, left, top: 0, width, height };
        let screens = [screen(0, 1920, 1080), screen(1920, 1920, 1080)];
        let rects = pixel_rects(&screens, &[Some((3840, 2160)), Some((1920, 1080))]);
        let all = (0, 0, 5760, 2160);
        // The middle of the first screen: it was a click on the second.
        assert_eq!(pick(&rects, all, 1920.0 / 5760.0, 0.5), (0, 0.5, 0.5));
        let (i, fx, fy) = pick(&rects, all, 4800.0 / 5760.0, 0.25);
        assert_eq!(i, 1);
        assert!((fx - 0.5).abs() < 1e-9 && (fy - 0.5).abs() < 1e-9);
    }
}
