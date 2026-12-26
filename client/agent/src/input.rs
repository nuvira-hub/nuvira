//! The viewer's input on this computer: the thread that injects it, and the keys
//! of a paste.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Result, anyhow};
use nuvira_proto::v1::InputEvent;
use tokio::sync::mpsc;
#[cfg(windows)]
use tracing::info;
use tracing::warn;

/// The keys of a Clipboard.paste, pressed and released in order.
pub(crate) fn paste_keys(paste: nuvira_proto::v1::Paste) -> Vec<InputEvent> {
    use nuvira_proto::v1::Paste;
    let combo: &[&str] = match paste {
        Paste::None => &[],
        Paste::V => &["KeyV"],
        Paste::Shortcut if cfg!(target_os = "macos") => &["MetaLeft", "KeyV"],
        Paste::Shortcut => &["ControlLeft", "KeyV"],
        Paste::Terminal => &["ControlLeft", "ShiftLeft", "KeyV"],
    };
    let key = |code: &str, down| InputEvent {
        event: Some(nuvira_proto::v1::input_event::Event::Key(nuvira_proto::v1::Key { code: code.into(), down })),
    };
    let downs = combo.iter().map(|c| key(c, true));
    let ups = combo.iter().rev().map(|c| key(c, false));
    downs.chain(ups).collect()
}

/// What the input thread receives.
pub(crate) enum InputCmd {
    Event(InputEvent),
    /// Screen change: mouse coordinates refer to this one.
    Screen(nuvira_input::ScreenRect),
    /// The button was let go by someone else (the drag probe, B44): no longer
    /// held by the injector.
    Forget(nuvira_proto::v1::Button),
}

/// Commands waiting for the input thread.
const QUEUE: usize = 256;

/// What one turn of the session's input loop sends at most (the keys of a paste).
const TURN: usize = 8;

/// The input thread. Dropping it stops the injection at once: what is still
/// waiting is thrown away and the keys still pressed are released.
pub(crate) struct Input {
    tx: mpsc::Sender<InputCmd>,
    stop: Arc<AtomicBool>,
}

impl Input {
    pub(crate) fn send(&self, cmd: InputCmd) -> Result<()> {
        self.tx.try_send(cmd).map_err(|e| anyhow!("input thread: {e}"))
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Waits until the input thread can take what one turn sends. Awaited before
/// reading an event, so a viewer faster than the injection is slowed down (the
/// events wait in its stream) and nothing is lost, releases least of all.
pub(crate) async fn room(input: &Option<Input>) {
    if let Some(input) = input {
        // An ended thread is told by `send`.
        let _ = input.tx.reserve_many(TURN).await;
    }
}

/// Injects input on a dedicated thread, which can follow the active desktop
/// (UAC, lock screen) without touching tokio's threads.
pub(crate) fn input_thread(
    mut injector: Box<dyn nuvira_input::InputInjector>,
) -> Result<Input> {
    let (tx, mut rx) = mpsc::channel::<InputCmd>(QUEUE);
    let stop = Arc::new(AtomicBool::new(false));
    injector.stop_with(stop.clone());
    let input = Input { tx, stop: stop.clone() };
    std::thread::Builder::new().name("input".into()).spawn(move || {
        while let Some(cmd) = rx.blocking_recv() {
            // A closed channel still gives all it holds.
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let event = match cmd {
                InputCmd::Event(event) => event,
                InputCmd::Screen(screen) => {
                    injector.set_screen(screen);
                    continue;
                }
                InputCmd::Forget(button) => {
                    injector.forget_button(button);
                    continue;
                }
            };
            #[cfg(windows)]
            if let Some(name) = nuvira_capture::desktop::follow_input_desktop() {
                info!("input on desktop {name}");
            }
            // macOS: the drag pasteboard as it is before this press, so that a
            // drag out of the picture counts only a drag of this press (A15 b).
            #[cfg(target_os = "macos")]
            if let Some(nuvira_proto::v1::input_event::Event::MouseButton(b)) = &event.event
                && b.down
                && b.button == nuvira_proto::v1::Button::Left as i32
            {
                nuvira_clipboard::drag::pressed();
            }
            if let Err(e) = injector.inject(&event) {
                warn!("input not injected: {e:#}");
            }
        }
        // The desktop may have changed since the last event: the releases go to
        // the one with the input now.
        #[cfg(windows)]
        nuvira_capture::desktop::follow_input_desktop();
        injector.release_all();
    })?;
    Ok(input)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use nuvira_proto::v1::input_event::Event;
    use nuvira_proto::v1::{Key, Text};

    use super::*;

    /// Takes 20 ms for each event and character, and notes them.
    struct Slow {
        log: Arc<Mutex<Vec<String>>>,
        held: Vec<String>,
        stop: Arc<AtomicBool>,
    }

    impl Slow {
        fn note(&self, what: String) {
            self.log.lock().unwrap().push(what);
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    impl nuvira_input::InputInjector for Slow {
        fn inject(&mut self, event: &InputEvent) -> Result<()> {
            match &event.event {
                Some(Event::Key(k)) => {
                    self.held.retain(|c| *c != k.code);
                    if k.down {
                        self.held.push(k.code.clone());
                    }
                    self.note(format!("{} {}", k.code, k.down));
                }
                Some(Event::Text(t)) => {
                    for piece in nuvira_input::pieces_until(&t.text, &self.stop) {
                        self.note(format!("{piece:?}"));
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn release_all(&mut self) {
            let held = std::mem::take(&mut self.held);
            self.log.lock().unwrap().push(format!("released {held:?}"));
        }

        fn set_screen(&mut self, _: nuvira_input::ScreenRect) {}

        fn stop_with(&mut self, stop: Arc<AtomicBool>) {
            self.stop = stop;
        }
    }

    fn slow() -> (Input, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        let injector = Slow { log: log.clone(), held: Vec::new(), stop: Arc::default() };
        (input_thread(Box::new(injector)).unwrap(), log)
    }

    fn wait_for(log: &Mutex<Vec<String>>, what: impl Fn(&[String]) -> bool) {
        let start = Instant::now();
        while !what(&log.lock().unwrap()) {
            assert!(start.elapsed() < Duration::from_secs(5), "{:?}", log.lock().unwrap());
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn key(code: &str, down: bool) -> InputCmd {
        InputCmd::Event(InputEvent { event: Some(Event::Key(Key { code: code.into(), down })) })
    }

    /// Dropped with much still waiting: nothing more is injected, the key held is
    /// released (its own release was among what was waiting).
    #[test]
    fn dropping_the_input_throws_away_what_waits() {
        let (input, log) = slow();
        input.send(key("ShiftLeft", true)).unwrap();
        for _ in 0..100 {
            input.send(key("KeyA", true)).unwrap();
            input.send(key("KeyA", false)).unwrap();
        }
        input.send(key("ShiftLeft", false)).unwrap();
        wait_for(&log, |l| l.len() >= 3);
        drop(input);
        let before = log.lock().unwrap().len();
        wait_for(&log, |l| l.last().is_some_and(|l| l.starts_with("released")));
        let log = log.lock().unwrap();
        // At most the event being injected at that moment, then the releases.
        assert!(log.len() <= before + 2, "{log:?}");
        assert!(log.last().unwrap().contains("ShiftLeft"), "{log:?}");
    }

    #[test]
    fn dropping_the_input_ends_a_long_text() {
        let (input, log) = slow();
        let text = Text { text: "x".repeat(5000) };
        input.send(InputCmd::Event(InputEvent { event: Some(Event::Text(text)) })).unwrap();
        wait_for(&log, |l| l.len() >= 3);
        drop(input);
        let before = log.lock().unwrap().len();
        wait_for(&log, |l| l.last().is_some_and(|l| l.starts_with("released")));
        assert!(log.lock().unwrap().len() <= before + 2);
    }

    /// A full queue makes the reader wait instead of growing or losing events.
    #[tokio::test]
    async fn a_full_queue_has_no_room_until_events_are_injected() {
        let (input, log) = slow();
        while input.tx.capacity() >= TURN {
            input.send(key("KeyA", true)).unwrap();
        }
        let input = Some(input);
        assert!(tokio::time::timeout(Duration::from_millis(1), room(&input)).await.is_err());
        tokio::time::timeout(Duration::from_secs(5), room(&input)).await.expect("room again");
        assert!(!log.lock().unwrap().is_empty());
        room(&None).await;
    }
}
