//! All the screens at once: one capturer per screen, composed into a single image
//! laid out as in the virtual desktop (gaps between screens of different sizes are
//! black). The image goes through RAM: the screens may be on different graphics
//! cards, and composing on the CPU costs a copy of each changed screen.
//!
//! The pointer (Windows, macOS, Linux with it as metadata) is drawn into the
//! composed picture, not by each screen: they publish it in the composed
//! picture's coordinates.

use std::time::Duration;

use anyhow::{Result, bail};

use crate::{Capturer, Display, Frame};

/// Index of the "all screens" pseudo-display.
pub const ALL_DISPLAYS: usize = 0xFFFF;

pub struct AllCapturer {
    parts: Vec<Box<dyn Capturer>>,
    /// Where each part goes in the picture.
    places: Vec<(usize, usize)>,
    display: Display,
    frame: Frame,
    /// The pointer drawn into `frame.data`.
    drawn: nuvira_pointer::Drawn,
}

impl AllCapturer {
    pub fn new(open: impl Fn(usize) -> Result<Box<dyn Capturer>>, screens: &[Display]) -> Result<Self> {
        if screens.len() < 2 {
            bail!("only one screen");
        }
        let parts = screens.iter().map(|d| open(d.index)).collect::<Result<Vec<_>>>()?;
        let rects = parts.iter().map(|p| p.display()).map(|d| (d.left, d.top, d.width, d.height)).collect();
        Self::from_parts(parts, rects)
    }

    /// From the screens' captures already open, laid out as `rects` (left, top, width,
    /// height) says: on Wayland their real sizes, and with them the places, are known
    /// only once all are open.
    pub fn from_parts(parts: Vec<Box<dyn Capturer>>, rects: Vec<(i32, i32, u32, u32)>) -> Result<Self> {
        if parts.len() < 2 || rects.len() != parts.len() {
            bail!("only one screen");
        }
        let left = rects.iter().map(|r| r.0).min().unwrap_or(0);
        let top = rects.iter().map(|r| r.1).min().unwrap_or(0);
        let right = rects.iter().map(|r| r.0 + r.2 as i32).max().unwrap_or(0);
        let bottom = rects.iter().map(|r| r.1 + r.3 as i32).max().unwrap_or(0);
        let places = rects.iter().map(|r| ((r.0 - left) as usize, (r.1 - top) as usize)).collect();
        // Even sizes: the encoders work on 2x2 chroma blocks.
        let (width, height) = (((right - left) as u32 + 1) & !1, ((bottom - top) as u32 + 1) & !1);
        crate::set_nested(Some((left, top)));
        let display = Display {
            index: ALL_DISPLAYS,
            name: "all screens".into(),
            left,
            top,
            width,
            height,
            primary: false,
        };
        let stride = width as usize * 4;
        let frame = Frame {
            width,
            height,
            stride,
            data: vec![0; stride * height as usize],
            captured_us: 0,
            #[cfg(windows)]
            texture: None,
            #[cfg(target_os = "linux")]
            dmabuf: None,
            #[cfg(target_os = "macos")]
            pixel_buffer: None,
        };
        Ok(Self { parts, places, display, frame, drawn: nuvira_pointer::Drawn::default() })
    }
}

impl Capturer for AllCapturer {
    fn display(&self) -> &Display {
        &self.display
    }

    #[cfg(windows)]
    fn second_best(&self) -> bool {
        self.parts.iter().any(|p| p.second_best())
    }

    fn next_frame(&mut self, timeout: Duration) -> Result<Option<&Frame>> {
        // The wait is shared between the screens, so that a change on any of them is
        // seen within the timeout.
        let share = timeout / self.parts.len() as u32;
        let mut changed = false;
        // The pointer comes out first: the screens' new pictures go under it.
        let before = self.drawn.generation();
        self.drawn.undo(&mut self.frame.data, self.frame.stride);
        for (part, &(x, y)) in self.parts.iter_mut().zip(&self.places) {
            let Some(image) = part.next_frame(share)? else { continue };
            let row = (image.width as usize * 4).min(self.frame.stride - x * 4);
            let rows = (image.height as usize).min(self.frame.height as usize - y);
            for r in 0..rows {
                let src = &image.data[r * image.stride..][..row];
                let start = (y + r) * self.frame.stride + x * 4;
                self.frame.data[start..start + row].copy_from_slice(src);
            }
            self.frame.captured_us = image.captured_us;
            changed = true;
        }
        let draw = !nuvira_pointer::active() || nuvira_pointer::composite();
        if draw {
            let (w, h, stride) = (self.frame.width, self.frame.height, self.frame.stride);
            self.drawn.draw(&mut self.frame.data, w, h, stride, false);
        }
        let moved = self.drawn.generation() != before;
        Ok((changed || (moved && self.frame.captured_us != 0)).then_some(&self.frame))
    }

    fn last_frame(&self) -> Option<&Frame> {
        (self.frame.captured_us != 0).then_some(&self.frame)
    }
}

impl Drop for AllCapturer {
    fn drop(&mut self) {
        crate::set_nested(None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SyntheticCapturer;

    #[test]
    fn screens_side_by_side() {
        // A 64x32 screen and, to its right, a 32x16 one: 96x32 with a black corner.
        let screens = [
            Display { index: 0, name: "a".into(), left: 0, top: 0, width: 64, height: 32, primary: true },
            Display { index: 1, name: "b".into(), left: 64, top: 0, width: 32, height: 16, primary: false },
        ];
        let open = |i: usize| -> Result<Box<dyn Capturer>> {
            let d = &screens[i];
            let mut c = SyntheticCapturer::new(d.width, d.height, 1000);
            c.set_position(d.left, d.top, i);
            Ok(Box::new(c))
        };
        let mut all = AllCapturer::new(open, &screens).expect("all");
        assert_eq!((all.display().width, all.display().height, all.display().index), (96, 32, ALL_DISPLAYS));
        let frame = all.next_frame(Duration::from_millis(50)).expect("frame").expect("changed");
        // Bottom-right corner, under the small screen: black.
        let px = |x: usize, y: usize| &frame.data[y * frame.stride + x * 4..][..4];
        assert_eq!(px(90, 30), [0, 0, 0, 0]);
        // Inside each screen something was drawn.
        assert!((0..32).any(|y| px(10, y) != [0, 0, 0, 0]));
        assert!((0..16).any(|y| px(70, y) != [0, 0, 0, 0]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn screens_of_different_scales() {
        use nuvira_portal::{Screen, pixel_rects};
        // 128x64 at 200% and 64x32 at 100% to its right, as a Wayland session has them.
        let screen = |left| Screen { node_id: 0, left, top: 0, width: 64, height: 32 };
        let rects = pixel_rects(&[screen(0), screen(64)], &[Some((128, 64)), Some((64, 32))]);
        let part = |width, height| Box::new(SyntheticCapturer::new(width, height, 1000)) as Box<dyn Capturer>;
        let mut all = AllCapturer::from_parts(vec![part(128, 64), part(64, 32)], rects).expect("all");
        assert_eq!((all.display().width, all.display().height), (192, 64));
        let frame = all.next_frame(Duration::from_millis(50)).expect("frame").expect("changed");
        let px = |x: usize, y: usize| &frame.data[y * frame.stride + x * 4..][..4];
        assert!((0..64).any(|y| px(100, y) != [0, 0, 0, 0]), "the first screen up to its own edge");
        assert!((0..32).any(|y| px(140, y) != [0, 0, 0, 0]), "the second one after it");
        assert_eq!(px(140, 60), [0, 0, 0, 0]);
    }
}
