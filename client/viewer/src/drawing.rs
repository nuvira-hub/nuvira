//! Drawing on the remote screen (A8): with the toolbar's pen on, the mouse draws
//! instead of controlling, and each drawing goes to the agent while it is drawn
//! (`Annotation`), which shows it there on top of everything; the picture brings
//! it back here. Tools: pen, highlighter, arrow, rectangle, ellipse, text and
//! eraser; colours; "keep" (otherwise the drawings fade a few seconds after they
//! are finished); undo (Ctrl+Z) and clear. Esc ends (or finishes the text first).

use nuvira_proto::v1::control_message::Msg;
use nuvira_proto::v1::{Annotation, AnnotationTool};
use tracing::info;
use winit::event::{ElementState, MouseButton, WindowEvent};
use winit::keyboard::{Key, NamedKey};

use crate::App;

/// Widths in thousandths of the picture's height.
const LINE: u32 = 5;
const TEXT: u32 = 38;
/// A click this close (0..1 of the picture) to a drawing's points erases it.
const ERASE_DISTANCE: f32 = 0.02;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tool {
    #[default]
    Pen,
    Highlighter,
    Arrow,
    Rectangle,
    Ellipse,
    Text,
    Eraser,
}

impl Tool {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "pen" => Self::Pen,
            "highlighter" => Self::Highlighter,
            "arrow" => Self::Arrow,
            "rectangle" => Self::Rectangle,
            "ellipse" => Self::Ellipse,
            "text" => Self::Text,
            "eraser" => Self::Eraser,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Pen => "pen",
            Self::Highlighter => "highlighter",
            Self::Arrow => "arrow",
            Self::Rectangle => "rectangle",
            Self::Ellipse => "ellipse",
            Self::Text => "text",
            Self::Eraser => "eraser",
        }
    }

    fn proto(self) -> AnnotationTool {
        match self {
            Self::Pen | Self::Eraser => AnnotationTool::AnnotationPen,
            Self::Highlighter => AnnotationTool::AnnotationHighlighter,
            Self::Arrow => AnnotationTool::AnnotationArrow,
            Self::Rectangle => AnnotationTool::AnnotationRectangle,
            Self::Ellipse => AnnotationTool::AnnotationEllipse,
            Self::Text => AnnotationTool::AnnotationText,
        }
    }
}

/// A drawing sent, as the eraser and undo need it.
#[derive(Debug, Clone)]
struct Sent {
    id: u32,
    tool: Tool,
    points: Vec<(f32, f32)>,
}

impl Sent {
    /// How far `p` is from what it draws (0..1 of the picture).
    fn distance(&self, p: (f32, f32)) -> f32 {
        let segment = |a: (f32, f32), b: (f32, f32)| {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let len = dx * dx + dy * dy;
            let t =
                if len > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / len).clamp(0.0, 1.0) } else { 0.0 };
            ((a.0 + t * dx - p.0).powi(2) + (a.1 + t * dy - p.1).powi(2)).sqrt()
        };
        let polyline = |points: &[(f32, f32)]| match points {
            [one] => segment(*one, *one),
            _ => points.windows(2).map(|w| segment(w[0], w[1])).fold(f32::MAX, f32::min),
        };
        match (self.tool, self.points.as_slice()) {
            (Tool::Rectangle, [a, b]) => polyline(&[*a, (b.0, a.1), *b, (a.0, b.1), *a]),
            (Tool::Ellipse, [a, b]) => {
                let (cx, cy, rx, ry) =
                    ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0, (b.0 - a.0).abs() / 2.0, (b.1 - a.1).abs() / 2.0);
                let ring: Vec<(f32, f32)> = (0..=48)
                    .map(|i| {
                        let t = i as f32 / 48.0 * std::f32::consts::TAU;
                        (cx + rx * t.cos(), cy + ry * t.sin())
                    })
                    .collect();
                polyline(&ring)
            }
            // The text: anywhere on its line, a little to the right of where it starts.
            (Tool::Text, [a]) => {
                if p.0 >= a.0 - 0.01 && p.0 <= a.0 + 0.4 && p.1 >= a.1 - 0.01 && p.1 <= a.1 + 0.05 {
                    0.0
                } else {
                    f32::MAX
                }
            }
            (_, points) if !points.is_empty() => polyline(points),
            _ => f32::MAX,
        }
    }
}

#[derive(Debug)]
pub struct Drawing {
    /// The pen is on: the mouse draws.
    pub on: bool,
    pub tool: Tool,
    pub color: u32,
    pub keep: bool,
    next_id: u32,
    /// The drawing under way: its id and points (shapes: start and end).
    current: Option<Sent>,
    /// Text being typed: its id, place and characters.
    text: Option<(u32, (f32, f32), String)>,
    sent: Vec<Sent>,
    /// The last pointer position over the picture.
    at: Option<(f32, f32)>,
    /// Ctrl (Cmd on a Mac) held: Ctrl+Z undoes.
    ctrl: bool,
}

impl Default for Drawing {
    fn default() -> Self {
        Self {
            on: false,
            tool: Tool::Pen,
            color: 0xE53935,
            keep: false,
            next_id: 0,
            current: None,
            text: None,
            sent: Vec::new(),
            at: None,
            ctrl: false,
        }
    }
}

impl Drawing {
    fn next(&mut self) -> u32 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }

    fn message(&self, id: u32, tool: Tool, points: &[(f32, f32)], done: bool) -> Annotation {
        Annotation {
            id,
            tool: tool.proto() as i32,
            color: self.color,
            width: if tool == Tool::Text { TEXT } else { LINE },
            points: points.iter().flat_map(|(x, y)| [*x, *y]).collect(),
            done,
            keep: self.keep,
            ..Default::default()
        }
    }

    /// The drawing that passes closest to `p`, within reach.
    fn hit(&self, p: (f32, f32)) -> Option<u32> {
        self.sent
            .iter()
            .rev()
            .map(|s| (s.id, s.distance(p)))
            .filter(|(_, d)| *d <= ERASE_DISTANCE)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(id, _)| id)
    }
}

impl App {
    fn annotate(&self, a: Annotation) {
        self.send_control(Msg::Annotation(a));
    }

    /// The pen on or off (the toolbar's button, Esc).
    pub(super) fn toggle_drawing(&mut self) {
        if !self.annotations_offered {
            return;
        }
        self.finish_text();
        self.drawing.on = !self.drawing.on;
        self.drawing.current = None;
        info!(on = self.drawing.on, "drawing on the remote screen");
        if self.drawing.on {
            // Whatever is held goes up before the mouse stops controlling.
            self.release_keys();
            self.notice(&nuvira_i18n::t("viewer.draw_hint"), false);
        }
        if let Some(window) = &self.window {
            window.set_cursor(if self.drawing.on {
                winit::window::CursorIcon::Crosshair
            } else {
                winit::window::CursorIcon::Default
            });
        }
        self.update_drawing_toolbar();
    }

    pub(super) fn set_draw_tool(&mut self, tool: Tool) {
        self.finish_text();
        self.drawing.tool = tool;
        if !self.drawing.on {
            self.toggle_drawing();
        }
        self.update_drawing_toolbar();
    }

    pub(super) fn set_draw_color(&mut self, color: u32) {
        self.drawing.color = color & 0xFF_FF_FF;
        self.update_drawing_toolbar();
    }

    pub(super) fn toggle_draw_keep(&mut self) {
        self.drawing.keep = !self.drawing.keep;
        self.update_drawing_toolbar();
    }

    pub(super) fn undo_drawing(&mut self) {
        if let Some(last) = self.drawing.sent.pop() {
            self.annotate(Annotation { id: last.id, erase: true, ..Default::default() });
        }
    }

    pub(super) fn clear_drawings(&mut self) {
        self.drawing.sent.clear();
        self.drawing.current = None;
        self.drawing.text = None;
        self.annotate(Annotation { clear: true, ..Default::default() });
    }

    pub(super) fn update_drawing_toolbar(&self) {
        if let Some(toolbar) = &self.toolbar {
            let d = &self.drawing;
            toolbar.update(&format!(
                "{{drawing:{},drawTool:{:?},drawColor:\"{:06x}\",drawKeep:{}}}",
                d.on,
                d.tool.name(),
                d.color,
                d.keep
            ));
        }
    }

    /// Ends the text being typed (sent as done).
    fn finish_text(&mut self) {
        if let Some((id, at, text)) = self.drawing.text.take() {
            if text.is_empty() {
                self.annotate(Annotation { id, erase: true, ..Default::default() });
                return;
            }
            let mut a = self.drawing.message(id, Tool::Text, &[at], true);
            a.text = text;
            self.annotate(a);
            self.drawing.sent.push(Sent { id, tool: Tool::Text, points: vec![at] });
        }
    }

    fn send_text(&self) {
        if let Some((id, at, text)) = &self.drawing.text {
            let mut a = self.drawing.message(*id, Tool::Text, &[*at], false);
            a.text = format!("{text}|");
            self.annotate(a);
        }
    }

    /// The session window's event while the pen is on: `true` when it was used
    /// here (not sent to the remote computer).
    pub(super) fn drawing_event(&mut self, event: &WindowEvent) -> bool {
        if let WindowEvent::ModifiersChanged(m) = event {
            self.drawing.ctrl = m.state().control_key() || m.state().super_key();
            return false;
        }
        if !self.drawing.on {
            return false;
        }
        match event {
            WindowEvent::CursorMoved { position, .. } => {
                let Some(p) =
                    self.renderer.as_ref().and_then(|r| r.viewport().normalize(position.x, position.y))
                else {
                    return true;
                };
                self.drawing.at = Some(p);
                let tool = self.drawing.tool;
                let Some(mut current) = self.drawing.current.take() else { return true };
                match tool {
                    Tool::Pen | Tool::Highlighter => {
                        // Moves too small to see are not sent.
                        let far = current
                            .points
                            .last()
                            .is_none_or(|l| (l.0 - p.0).abs() + (l.1 - p.1).abs() > 0.0015);
                        if far {
                            current.points.push(p);
                            self.annotate(self.drawing.message(current.id, tool, &[p], false));
                        }
                    }
                    Tool::Arrow | Tool::Rectangle | Tool::Ellipse => {
                        current.points.truncate(1);
                        current.points.push(p);
                        self.annotate(self.drawing.message(current.id, tool, &current.points, false));
                    }
                    Tool::Text | Tool::Eraser => {}
                }
                self.drawing.current = Some(current);
                true
            }
            WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
                let Some(p) = self.drawing.at else { return true };
                let tool = self.drawing.tool;
                match (state, tool) {
                    (ElementState::Pressed, Tool::Eraser) => {
                        if let Some(id) = self.drawing.hit(p) {
                            self.drawing.sent.retain(|s| s.id != id);
                            self.annotate(Annotation { id, erase: true, ..Default::default() });
                        }
                    }
                    (ElementState::Pressed, Tool::Text) => {
                        self.finish_text();
                        let id = self.drawing.next();
                        self.drawing.text = Some((id, p, String::new()));
                        self.send_text();
                    }
                    (ElementState::Pressed, _) => {
                        let id = self.drawing.next();
                        self.drawing.current = Some(Sent { id, tool, points: vec![p] });
                        self.annotate(self.drawing.message(id, tool, &[p], false));
                    }
                    (ElementState::Released, _) => {
                        if let Some(mut current) = self.drawing.current.take() {
                            if current.points.len() == 1
                                && matches!(tool, Tool::Arrow | Tool::Rectangle | Tool::Ellipse)
                            {
                                current.points.push(p);
                            }
                            let points: &[(f32, f32)] = match tool {
                                Tool::Pen | Tool::Highlighter => &[],
                                _ => &current.points,
                            };
                            self.annotate(self.drawing.message(current.id, tool, points, true));
                            self.drawing.sent.push(current);
                        }
                    }
                }
                true
            }
            // Other buttons and the wheel do nothing while drawing.
            WindowEvent::MouseInput { .. } | WindowEvent::MouseWheel { .. } => true,
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                if event.state != ElementState::Pressed {
                    return true;
                }
                let ctrl = self.drawing.ctrl;
                match &event.logical_key {
                    Key::Named(NamedKey::Escape) => {
                        if self.drawing.text.is_some() {
                            self.finish_text();
                        } else {
                            self.toggle_drawing();
                        }
                    }
                    Key::Named(NamedKey::Enter) if self.drawing.text.is_some() => self.finish_text(),
                    Key::Named(NamedKey::Backspace) if self.drawing.text.is_some() => {
                        if let Some((_, _, text)) = &mut self.drawing.text {
                            text.pop();
                        }
                        self.send_text();
                    }
                    Key::Character(c) if ctrl && c.eq_ignore_ascii_case("z") => self.undo_drawing(),
                    _ => {
                        if !ctrl
                            && let Some(typed) = &event.text
                            && let Some((_, _, text)) = &mut self.drawing.text
                        {
                            text.extend(typed.chars().filter(|c| !c.is_control()));
                            self.send_text();
                        }
                    }
                }
                true
            }
            _ => false,
        }
    }

    /// Tests (`--draw-after`): a few drawings on the remote screen, as the pen
    /// would send them.
    pub(super) fn draw_test(&mut self) {
        type Shape = (Tool, u32, &'static [(f32, f32)]);
        let shapes: [Shape; 4] = [
            (Tool::Pen, 0xE53935, &[(0.1, 0.2), (0.2, 0.3), (0.3, 0.2), (0.4, 0.3)]),
            (Tool::Arrow, 0xFDD835, &[(0.5, 0.2), (0.7, 0.4)]),
            (Tool::Rectangle, 0x43A047, &[(0.1, 0.5), (0.35, 0.8)]),
            (Tool::Ellipse, 0x1E88E5, &[(0.5, 0.55), (0.75, 0.85)]),
        ];
        for (tool, color, points) in shapes {
            let id = self.drawing.next();
            let mut a = self.drawing.message(id, tool, points, true);
            a.color = color;
            a.keep = true;
            self.annotate(a);
            self.drawing.sent.push(Sent { id, tool, points: points.to_vec() });
        }
        let id = self.drawing.next();
        let mut a = self.drawing.message(id, Tool::Text, &[(0.1, 0.88)], true);
        a.text = "NuviraHub test".into();
        a.color = 0xFFFFFF;
        a.keep = true;
        self.annotate(a);
        info!("test drawings sent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_eraser_finds_the_nearest_drawing() {
        let mut d = Drawing::default();
        d.sent.push(Sent { id: 1, tool: Tool::Pen, points: vec![(0.1, 0.1), (0.2, 0.2)] });
        d.sent.push(Sent { id: 2, tool: Tool::Pen, points: vec![(0.5, 0.5)] });
        d.sent.push(Sent { id: 3, tool: Tool::Rectangle, points: vec![(0.6, 0.6), (0.8, 0.9)] });
        d.sent.push(Sent { id: 4, tool: Tool::Ellipse, points: vec![(0.0, 0.6), (0.4, 1.0)] });
        assert_eq!(d.hit((0.15, 0.155)), Some(1));
        assert_eq!(d.hit((0.505, 0.5)), Some(2));
        // The middle of a rectangle's side, not only its corners.
        assert_eq!(d.hit((0.7, 0.605)), Some(3));
        assert_eq!(d.hit((0.7, 0.75)), None);
        // The ellipse's leftmost point.
        assert_eq!(d.hit((0.005, 0.8)), Some(4));
        assert_eq!(d.hit((0.9, 0.1)), None);
    }

    #[test]
    fn tools_round_trip() {
        for t in [
            Tool::Pen,
            Tool::Highlighter,
            Tool::Arrow,
            Tool::Rectangle,
            Tool::Ellipse,
            Tool::Text,
            Tool::Eraser,
        ] {
            assert_eq!(Tool::parse(t.name()), Some(t));
        }
    }
}
