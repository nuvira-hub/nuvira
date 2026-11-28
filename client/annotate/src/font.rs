//! Text of the drawings: a font of the system (none is shipped), its glyphs turned
//! into paths. Without a font the text tool draws nothing.

use ab_glyph::{Font, FontVec, OutlineCurve};
use tiny_skia::{Path, PathBuilder};

/// Fonts tried in order (the file, and the face in a collection).
#[cfg(windows)]
const CANDIDATES: &[(&str, u32)] = &[
    (r"C:\Windows\Fonts\segoeuib.ttf", 0),
    (r"C:\Windows\Fonts\segoeui.ttf", 0),
    (r"C:\Windows\Fonts\arialbd.ttf", 0),
    (r"C:\Windows\Fonts\arial.ttf", 0),
];
#[cfg(target_os = "macos")]
const CANDIDATES: &[(&str, u32)] = &[
    ("/System/Library/Fonts/Supplemental/Arial Bold.ttf", 0),
    ("/System/Library/Fonts/Supplemental/Arial.ttf", 0),
    ("/System/Library/Fonts/Helvetica.ttc", 1),
    ("/Library/Fonts/Arial Unicode.ttf", 0),
];
#[cfg(not(any(windows, target_os = "macos")))]
const CANDIDATES: &[(&str, u32)] = &[
    ("/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf", 0),
    ("/usr/share/fonts/dejavu-sans-fonts/DejaVuSans-Bold.ttf", 0),
    ("/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", 0),
    ("/usr/share/fonts/truetype/noto/NotoSans-Bold.ttf", 0),
    ("/usr/share/fonts/google-noto/NotoSans-Bold.ttf", 0),
    ("/usr/share/fonts/noto/NotoSans-Bold.ttf", 0),
    ("/usr/share/fonts/truetype/liberation/LiberationSans-Bold.ttf", 0),
    ("/usr/share/fonts/liberation-sans/LiberationSans-Bold.ttf", 0),
    ("/usr/share/fonts/truetype/ubuntu/Ubuntu-B.ttf", 0),
];

pub fn load() -> Option<FontVec> {
    for (path, index) in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = FontVec::try_from_vec_and_index(bytes, *index)
        {
            tracing::debug!(path, "font of the drawings");
            return Some(font);
        }
    }
    tracing::warn!("no font found for the text of the drawings");
    None
}

/// `text` as a path, `size` pixels high, its top left corner at (`x`, `y`).
pub fn text_path(font: &FontVec, text: &str, size: f32, x: f32, y: f32) -> Option<Path> {
    let units = font.units_per_em()?;
    let scale = size / units;
    let ascent = font.ascent_unscaled() * scale;
    let baseline = y + ascent;
    let mut pb = PathBuilder::new();
    let mut cursor = x;
    let mut previous = None;
    for c in text.chars() {
        let id = font.glyph_id(c);
        if let Some(prev) = previous {
            cursor += font.kern_unscaled(prev, id) * scale;
        }
        if let Some(outline) = font.outline(id) {
            let at = |p: ab_glyph::Point| (cursor + p.x * scale, baseline - p.y * scale);
            let mut last: Option<(f32, f32)> = None;
            for curve in &outline.curves {
                let (start, rest): ((f32, f32), Vec<(f32, f32)>) = match curve {
                    OutlineCurve::Line(a, b) => (at(*a), vec![at(*b)]),
                    OutlineCurve::Quad(a, b, c) => (at(*a), vec![at(*b), at(*c)]),
                    OutlineCurve::Cubic(a, b, c, d) => (at(*a), vec![at(*b), at(*c), at(*d)]),
                };
                if last.is_none_or(|l| (l.0 - start.0).abs() > 0.01 || (l.1 - start.1).abs() > 0.01) {
                    if last.is_some() {
                        pb.close();
                    }
                    pb.move_to(start.0, start.1);
                }
                match rest.as_slice() {
                    [b] => pb.line_to(b.0, b.1),
                    [b, c] => pb.quad_to(b.0, b.1, c.0, c.1),
                    [b, c, d] => pb.cubic_to(b.0, b.1, c.0, c.1, d.0, d.1),
                    _ => {}
                }
                last = rest.last().copied();
            }
            if last.is_some() {
                pb.close();
            }
        }
        cursor += font.h_advance_unscaled(id) * scale;
        previous = Some(id);
    }
    pb.finish()
}
