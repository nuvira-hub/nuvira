//! Hand-over of frames from the thread that captures (Media Foundation's
//! reader, AVFoundation's delegate) to `Camera::next_frame`: only the newest
//! frame is kept, so a slow reader never sees old pictures; an error stays
//! until it is taken and ends the capture.

use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::{Error, Frame};

#[derive(Default)]
pub(crate) struct Slot {
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    frame: Option<Frame>,
    error: Option<Error>,
    /// Frames delivered since the start (the first one tells that it works).
    count: u64,
}

impl Slot {
    /// A new frame, replacing one not taken yet.
    pub fn put(&self, frame: Frame) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.error.is_none() {
            s.frame = Some(frame);
            s.count += 1;
        }
        self.changed.notify_all();
    }

    /// The capture ended with this error (only the first one is kept).
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    pub fn fail(&self, error: Error) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.error.is_none() {
            s.error = Some(error);
        }
        self.changed.notify_all();
    }

    /// The next frame, waiting at most `timeout`; frames before an error are
    /// given first.
    pub fn take(&self, timeout: Duration) -> Result<Option<Frame>, Error> {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = s.frame.take() {
                return Ok(Some(frame));
            }
            if let Some(error) = &s.error {
                return Err(error.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            s = self.changed.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Waits until the first frame or an error, at most `timeout`: the error
    /// if there was one (used by `open` to tell a busy camera at once).
    pub fn wait_started(&self, timeout: Duration) -> Result<(), Error> {
        let deadline = Instant::now() + timeout;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if s.count > 0 {
                return Ok(());
            }
            if let Some(error) = &s.error {
                return Err(error.clone());
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(());
            }
            s = self.changed.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn frame(n: u64) -> Frame {
        Frame { width: 2, height: 2, stride: 8, data: vec![0; 16], capture_us: n }
    }

    #[test]
    fn newest_frame_wins() {
        let slot = Slot::default();
        slot.put(frame(1));
        slot.put(frame(2));
        assert_eq!(slot.take(Duration::ZERO).unwrap().unwrap().capture_us, 2);
        assert!(slot.take(Duration::from_millis(10)).unwrap().is_none());
    }

    #[test]
    fn error_after_the_last_frame() {
        let slot = Slot::default();
        slot.put(frame(1));
        slot.fail(Error::NotFound);
        slot.put(frame(2)); // after the error: dropped
        assert_eq!(slot.take(Duration::ZERO).unwrap().unwrap().capture_us, 1);
        assert_eq!(slot.take(Duration::ZERO).err(), Some(Error::NotFound));
        assert_eq!(slot.wait_started(Duration::ZERO), Ok(()));
    }

    #[test]
    fn waits_for_another_thread() {
        let slot = Arc::new(Slot::default());
        let s = slot.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            s.fail(Error::Busy);
        });
        assert_eq!(slot.wait_started(Duration::from_secs(5)), Err(Error::Busy));
        t.join().unwrap();
    }
}
