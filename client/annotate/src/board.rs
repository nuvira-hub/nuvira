//! The drawings and how they look: what the viewer sent (`Annotation`), drawn on
//! a transparent picture the size of the screen, fading away a few seconds after
//! they are finished unless kept.

use std::time::{Duration, Instant};

use nuvira_proto::v1::{Annotation, AnnotationTool};
use tiny_skia::{Color, FillRule, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

/// A finished drawing stays this long before fading.
pub const STAY: Duration = Duration::from_secs(4);
/// ...and fades in this long.
pub const FADE: Duration = Duration::from_millis(800);
/// What one session can leave on the screen.
const MAX_DRAWINGS: usize = 300;
const MAX_POINTS: usize = 20_000;
const MAX_TEXT: usize = 300;

#[derive(Debug, Clone)]
struct Drawing {
    id: u32,
    tool: AnnotationTool,
    color: u32,
    /// Thousandths of the picture's height.
    width: u32,
    /// 0..1 of the picture.
    points: Vec<(f32, f32)>,
    text: String,
    done: Option<Instant>,
    keep: bool,
}

impl Drawing {
    /// How opaque it is now (0 = gone).
    fn opacity(&self, now: Instant) -> f32 {
        match self.done {
            Some(done) if !self.keep => {
                let age = now.saturating_duration_since(done);
                if age <= STAY {
                    1.0
                } else {
                    1.0 - ((age - STAY).as_secs_f32() / FADE.as_secs_f32()).min(1.0)
                }
            }
            _ => 1.0,
        }
    }
}

#[derive(Default)]
pub struct Board {
    drawings: Vec<Drawing>,
    font: Option<Option<ab_glyph::FontVec>>,
}

impl Board {
    pub fn new() -> Self {
        Self::default()
    }

    /// One message of the viewer.
    pub fn apply(&mut self, a: &Annotation, now: Instant) {
        if a.clear {
            self.drawings.clear();
            return;
        }
        if a.erase {
            self.drawings.retain(|d| d.id != a.id);
            return;
        }
        let tool = AnnotationTool::try_from(a.tool).unwrap_or(AnnotationTool::AnnotationPen);
        let points: Vec<(f32, f32)> = a
            .points
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|[x, y]| x.is_finite() && y.is_finite())
            .map(|[x, y]| (x.clamp(-0.5, 1.5), y.clamp(-0.5, 1.5)))
            .collect();
        let text: String = a.text.chars().filter(|c| !c.is_control()).take(MAX_TEXT).collect();
        let index = match self.drawings.iter().position(|d| d.id == a.id) {
            Some(i) => i,
            None => {
                if self.drawings.len() >= MAX_DRAWINGS {
                    self.drawings.remove(0);
                }
                self.drawings.push(Drawing {
                    id: a.id,
                    tool,
                    color: a.color & 0xFF_FF_FF,
                    width: a.width.clamp(1, 200),
                    points: Vec::new(),
                    text: String::new(),
                    done: None,
                    keep: a.keep,
                });
                self.drawings.len() - 1
            }
        };
        let d = &mut self.drawings[index];
        match tool {
            // Lines grow.
            AnnotationTool::AnnotationPen | AnnotationTool::AnnotationHighlighter => {
                let room = MAX_POINTS.saturating_sub(d.points.len());
                d.points.extend(points.into_iter().take(room));
            }
            // Shapes and text: their corners or place, as they are now.
            _ => {
                if !points.is_empty() {
                    d.points = points.into_iter().take(2).collect();
                }
                if !text.is_empty() || tool == AnnotationTool::AnnotationText {
                    d.text = text;
                }
            }
        }
        d.keep = a.keep;
        if a.done && d.done.is_none() {
            d.done = Some(now);
        }
    }

    /// Drops what has faded away; whether something is still there.
    pub fn prune(&mut self, now: Instant) -> bool {
        self.drawings.retain(|d| d.opacity(now) > 0.0);
        !self.drawings.is_empty()
    }

    /// When the picture changes by itself next (a drawing starting to fade, or
    /// fading): `None` while nothing will.
    pub fn next_change(&self, now: Instant) -> Option<Duration> {
        self.drawings
            .iter()
            .filter(|d| !d.keep)
            .filter_map(|d| d.done)
            .map(|done| {
                let age = now.saturating_duration_since(done);
                if age < STAY { STAY - age } else { Duration::from_millis(33) }
            })
            .min()
    }

    pub fn is_empty(&self) -> bool {
        self.drawings.is_empty()
    }

    /// The drawings on a transparent `width` x `height` picture (premultiplied
    /// RGBA, as tiny-skia keeps it).
    pub fn render(&mut self, width: u32, height: u32, now: Instant) -> Option<Pixmap> {
        let mut pixmap = Pixmap::new(width.max(1), height.max(1))?;
        let (w, h) = (width as f32, height as f32);
        let font = self.font.get_or_insert_with(crate::font::load).as_ref();
        for d in &self.drawings {
            let alpha = d.opacity(now);
            if alpha <= 0.0 {
                continue;
            }
            let mut paint = Paint { anti_alias: true, ..Default::default() };
            let (r, g, b) = ((d.color >> 16) as u8, (d.color >> 8) as u8, d.color as u8);
            let tool_alpha = if d.tool == AnnotationTool::AnnotationHighlighter { 0.38 } else { 1.0 };
            paint.set_color(Color::from_rgba8(r, g, b, (255.0 * alpha * tool_alpha) as u8));
            let line = (d.width as f32 / 1000.0 * h).max(1.5);
            let px = |(x, y): (f32, f32)| (x * w, y * h);
            match d.tool {
                AnnotationTool::AnnotationPen | AnnotationTool::AnnotationHighlighter => {
                    let width =
                        if d.tool == AnnotationTool::AnnotationHighlighter { line * 4.0 } else { line };
                    let mut pb = PathBuilder::new();
                    let mut points = d.points.iter().map(|p| px(*p));
                    let Some(first) = points.next() else { continue };
                    pb.move_to(first.0, first.1);
                    let mut only = true;
                    for (x, y) in points {
                        pb.line_to(x, y);
                        only = false;
                    }
                    if only {
                        // A dot.
                        pb.line_to(first.0 + 0.01, first.1);
                    }
                    if let Some(path) = pb.finish() {
                        let stroke = Stroke {
                            width,
                            line_cap: if d.tool == AnnotationTool::AnnotationHighlighter {
                                LineCap::Square
                            } else {
                                LineCap::Round
                            },
                            line_join: LineJoin::Round,
                            ..Default::default()
                        };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                }
                AnnotationTool::AnnotationArrow => {
                    let (Some(a), Some(b)) = (d.points.first(), d.points.get(1)) else { continue };
                    let ((x0, y0), (x1, y1)) = (px(*a), px(*b));
                    let len = ((x1 - x0).powi(2) + (y1 - y0).powi(2)).sqrt();
                    if len < 1.0 {
                        continue;
                    }
                    let (ux, uy) = ((x1 - x0) / len, (y1 - y0) / len);
                    let head = (line * 5.0).max(12.0).min(len * 0.6);
                    let base = (x1 - ux * head, y1 - uy * head);
                    let side = head * 0.5;
                    let mut pb = PathBuilder::new();
                    pb.move_to(x0, y0);
                    pb.line_to(base.0, base.1);
                    if let Some(path) = pb.finish() {
                        let stroke = Stroke { width: line, line_cap: LineCap::Round, ..Default::default() };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                    let mut tip = PathBuilder::new();
                    tip.move_to(x1, y1);
                    tip.line_to(base.0 - uy * side, base.1 + ux * side);
                    tip.line_to(base.0 + uy * side, base.1 - ux * side);
                    tip.close();
                    if let Some(path) = tip.finish() {
                        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                    }
                }
                AnnotationTool::AnnotationRectangle | AnnotationTool::AnnotationEllipse => {
                    let (Some(a), Some(b)) = (d.points.first(), d.points.get(1)) else { continue };
                    let ((x0, y0), (x1, y1)) = (px(*a), px(*b));
                    let Some(rect) =
                        tiny_skia::Rect::from_ltrb(x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1))
                    else {
                        continue;
                    };
                    let path = if d.tool == AnnotationTool::AnnotationRectangle {
                        Some(PathBuilder::from_rect(rect))
                    } else {
                        PathBuilder::from_oval(rect)
                    };
                    if let Some(path) = path {
                        let stroke = Stroke { width: line, line_join: LineJoin::Round, ..Default::default() };
                        pixmap.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
                    }
                }
                AnnotationTool::AnnotationText => {
                    let (Some(font), Some(at)) = (font, d.points.first()) else { continue };
                    let size = (d.width as f32 / 1000.0 * h).max(8.0);
                    let (x, y) = px(*at);
                    if let Some(path) = crate::font::text_path(font, &d.text, size, x, y) {
                        // A thin dark edge keeps the text readable on any background.
                        let mut edge = Paint { anti_alias: true, ..Default::default() };
                        let dark = if (r as u32 + g as u32 + b as u32) > 380 { 0 } else { 255 };
                        edge.set_color(Color::from_rgba8(dark, dark, dark, (200.0 * alpha) as u8));
                        let stroke = Stroke { width: (size / 12.0).max(1.5), ..Default::default() };
                        pixmap.stroke_path(&path, &edge, &stroke, Transform::identity(), None);
                        pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
                    }
                }
            }
        }
        Some(pixmap)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stroke(id: u32, points: &[f32], done: bool) -> Annotation {
        Annotation {
            id,
            tool: AnnotationTool::AnnotationPen as i32,
            color: 0xFF0000,
            width: 10,
            points: points.to_vec(),
            done,
            ..Default::default()
        }
    }

    #[test]
    fn a_line_grows_fades_and_goes() {
        let t0 = Instant::now();
        let mut b = Board::new();
        b.apply(&stroke(1, &[0.1, 0.1, 0.5, 0.5], false), t0);
        b.apply(&stroke(1, &[0.9, 0.1], true), t0);
        assert_eq!(b.drawings.len(), 1);
        assert_eq!(b.drawings[0].points.len(), 3);
        assert_eq!(b.next_change(t0), Some(STAY));
        let p = b.render(200, 100, t0).unwrap();
        // Red where the line passes (x 0.3 of 200, y 0.3 of 100).
        let px = p.pixel(60, 30).unwrap();
        assert!(px.red() > 200 && px.alpha() > 200, "{px:?}");
        assert!(b.prune(t0 + STAY));
        assert!(!b.prune(t0 + STAY + FADE + Duration::from_millis(1)));
    }

    #[test]
    fn kept_drawings_stay_until_cleared() {
        let t0 = Instant::now();
        let mut b = Board::new();
        let mut a = stroke(1, &[0.1, 0.1, 0.2, 0.2], true);
        a.keep = true;
        b.apply(&a, t0);
        assert_eq!(b.next_change(t0), None);
        assert!(b.prune(t0 + Duration::from_secs(3600)));
        b.apply(&Annotation { clear: true, ..Default::default() }, t0);
        assert!(b.is_empty());
    }

    #[test]
    fn erase_removes_one() {
        let t0 = Instant::now();
        let mut b = Board::new();
        b.apply(&stroke(1, &[0.1, 0.1], true), t0);
        b.apply(&stroke(2, &[0.2, 0.2], true), t0);
        b.apply(&Annotation { id: 1, erase: true, ..Default::default() }, t0);
        assert_eq!(b.drawings.iter().map(|d| d.id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn shapes_take_their_last_corners() {
        let t0 = Instant::now();
        let mut b = Board::new();
        let rect = |x: f32| Annotation {
            id: 5,
            tool: AnnotationTool::AnnotationRectangle as i32,
            color: 0x00FF00,
            width: 40,
            points: vec![0.1, 0.1, x, 0.8],
            ..Default::default()
        };
        b.apply(&rect(0.3), t0);
        b.apply(&rect(0.9), t0);
        assert_eq!(b.drawings[0].points, vec![(0.1, 0.1), (0.9, 0.8)]);
        let p = b.render(100, 100, t0).unwrap();
        assert!(p.pixel(10, 50).unwrap().green() > 200);
        assert_eq!(p.pixel(50, 50).unwrap().alpha(), 0);
    }

    #[test]
    fn junk_is_bounded() {
        let t0 = Instant::now();
        let mut b = Board::new();
        let mut a = stroke(1, &[f32::NAN, 0.5, 1e9, -1e9], false);
        a.width = 100_000;
        b.apply(&a, t0);
        assert_eq!(b.drawings[0].points, vec![(1.5, -0.5)]);
        assert_eq!(b.drawings[0].width, 200);
        for id in 0..400 {
            b.apply(&stroke(id + 10, &[0.1, 0.1], true), t0);
        }
        assert_eq!(b.drawings.len(), MAX_DRAWINGS);
    }
}
