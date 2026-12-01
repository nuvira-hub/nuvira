//! Choice of the camera's mode for a `Request` (the same on every OS).

use crate::Request;

/// A mode the camera offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Mode {
    pub width: u32,
    pub height: u32,
    /// Frames per second as a fraction (30000/1001 for 29.97).
    pub fps_num: u32,
    pub fps_den: u32,
    /// Preference of the pixel format among equal modes: lower is better.
    pub rank: u8,
}

impl Mode {
    pub fn fps(&self) -> f64 {
        if self.fps_den == 0 { 0.0 } else { f64::from(self.fps_num) / f64::from(self.fps_den) }
    }

    /// The rate rounded, as `Camera::mode` gives it.
    pub fn fps_rounded(&self) -> u32 {
        self.fps().round() as u32
    }
}

/// The mode to open, as an index into `modes`: the largest picture not above
/// the request (the smallest one when all are above), then at that size the
/// fastest rate not above the request (the slowest one when all are above),
/// then the preferred pixel format. `None` when `modes` is empty. A 0 in the
/// request means "no limit".
pub(crate) fn choose(modes: &[Mode], req: Request) -> Option<usize> {
    let max_w = if req.max_width == 0 { u32::MAX } else { req.max_width };
    let max_h = if req.max_height == 0 { u32::MAX } else { req.max_height };
    let fits = |m: &Mode| m.width <= max_w && m.height <= max_h;
    let area = |m: &Mode| (u64::from(m.width) * u64::from(m.height), m.width);

    let size = if modes.iter().any(fits) {
        modes.iter().filter(|m| fits(m)).max_by_key(|m| area(m))?
    } else {
        modes.iter().min_by_key(|m| area(m))?
    };
    let (w, h) = (size.width, size.height);

    // 29.97 counts as 30.
    let limit = if req.fps == 0 { f64::INFINITY } else { f64::from(req.fps) * 1.01 };
    let same_size = || modes.iter().enumerate().filter(|(_, m)| m.width == w && m.height == h);
    let any_rate_fits = same_size().any(|(_, m)| m.fps() <= limit);

    same_size()
        .filter(|(_, m)| !any_rate_fits || m.fps() <= limit)
        .min_by(|(_, a), (_, b)| {
            let by_rate =
                if any_rate_fits { b.fps().total_cmp(&a.fps()) } else { a.fps().total_cmp(&b.fps()) };
            by_rate.then(a.rank.cmp(&b.rank))
        })
        .map(|(i, _)| i)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(width: u32, height: u32, fps: u32, rank: u8) -> Mode {
        Mode { width, height, fps_num: fps, fps_den: 1, rank }
    }

    fn req(max_width: u32, max_height: u32, fps: u32) -> Request {
        Request { max_width, max_height, fps }
    }

    /// The modes of a LifeCam HD-3000 (YUYV rank 0, MJPEG rank 1).
    fn lifecam() -> Vec<Mode> {
        vec![
            m(640, 480, 30, 0),
            m(640, 480, 15, 0),
            m(1280, 720, 10, 0),
            m(1280, 720, 30, 1),
            m(1280, 720, 15, 1),
            m(960, 544, 15, 0),
            m(160, 120, 30, 0),
            m(1280, 800, 10, 0),
        ]
    }

    #[test]
    fn empty() {
        assert_eq!(choose(&[], Request::default()), None);
    }

    #[test]
    fn largest_size_not_above() {
        let modes = lifecam();
        // 1280x720: 15 fps in MJPEG beats 10 fps in YUYV (rate before format).
        assert_eq!(choose(&modes, req(1280, 720, 15)), Some(4));
        // 30 fps wanted: the 30 one.
        assert_eq!(choose(&modes, req(1280, 720, 30)), Some(3));
        // 1280x800 is above 720 in height; 960x544 is the largest that fits.
        assert_eq!(choose(&modes, req(1000, 720, 15)), Some(5));
        assert_eq!(choose(&modes, req(640, 480, 15)), Some(1));
        assert_eq!(choose(&modes, req(640, 480, 30)), Some(0));
    }

    #[test]
    fn smallest_when_all_are_above() {
        assert_eq!(choose(&lifecam(), req(100, 100, 15)), Some(6));
    }

    #[test]
    fn slowest_rate_when_all_are_above() {
        let modes = [m(640, 480, 30, 0), m(640, 480, 25, 0)];
        assert_eq!(choose(&modes, req(640, 480, 5)), Some(1));
    }

    #[test]
    fn format_rank_breaks_ties() {
        let modes = [m(1280, 720, 15, 2), m(1280, 720, 15, 0), m(1280, 720, 15, 1)];
        assert_eq!(choose(&modes, req(1280, 720, 15)), Some(1));
    }

    #[test]
    fn ntsc_rate_counts_as_its_round_value() {
        let modes =
            [Mode { width: 640, height: 480, fps_num: 30000, fps_den: 1001, rank: 0 }, m(640, 480, 15, 0)];
        assert_eq!(choose(&modes, req(640, 480, 30)), Some(0));
        assert_eq!(modes[0].fps_rounded(), 30);
    }

    #[test]
    fn no_limit() {
        assert_eq!(choose(&lifecam(), req(0, 0, 0)), Some(7));
    }

    #[test]
    fn rate_is_chosen_at_the_chosen_size_only() {
        // 1280x720 only at 7.5 fps: still the size first.
        let modes = [Mode { width: 1280, height: 720, fps_num: 15, fps_den: 2, rank: 0 }, m(640, 480, 15, 0)];
        assert_eq!(choose(&modes, req(1280, 720, 15)), Some(0));
    }
}
