//! Tries the drawings' window here: `cargo run -p nuvira-annotate --example demo --
//! [LEFT TOP WIDTH HEIGHT] [SECONDS]` draws a line, an arrow, a rectangle, an
//! ellipse, a highlighter stroke and a text on that part of the screen (default
//! 0 0 1280 720), one kept and the others fading, then exits.

use std::time::Duration;

use nuvira_annotate::{Area, Overlay};
use nuvira_proto::v1::{Annotation, AnnotationTool};

fn main() -> anyhow::Result<()> {
    nuvira_annotate::helper_if_asked();
    tracing_subscriber::fmt().with_env_filter("info").init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let n = |i: usize, d: i64| args.get(i).and_then(|a| a.parse().ok()).unwrap_or(d);
    let area = Area {
        left: n(0, 0) as i32,
        top: n(1, 0) as i32,
        width: n(2, 1280) as u32,
        height: n(3, 720) as u32,
    };
    let seconds = n(4, 8) as u64;
    let overlay = Overlay::start(area)?;
    let a = |id: u32, tool: AnnotationTool, color: u32, points: &[f32], text: &str, keep: bool| Annotation {
        id,
        tool: tool as i32,
        color,
        width: if tool == AnnotationTool::AnnotationText { 50 } else { 6 },
        points: points.to_vec(),
        text: text.into(),
        done: true,
        keep,
        ..Default::default()
    };
    // The pen line arrives in pieces, as it does while drawn.
    for i in 0..30 {
        let t = i as f32 / 30.0;
        overlay.draw(Annotation {
            id: 1,
            tool: AnnotationTool::AnnotationPen as i32,
            color: 0xE53935,
            width: 6,
            points: vec![0.1 + 0.3 * t, 0.2 + 0.1 * (t * 6.0).sin()],
            done: i == 29,
            ..Default::default()
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    overlay.draw(a(2, AnnotationTool::AnnotationArrow, 0xFDD835, &[0.5, 0.15, 0.75, 0.35], "", false));
    overlay.draw(a(3, AnnotationTool::AnnotationRectangle, 0x43A047, &[0.1, 0.45, 0.35, 0.75], "", true));
    overlay.draw(a(4, AnnotationTool::AnnotationEllipse, 0x1E88E5, &[0.45, 0.5, 0.7, 0.8], "", false));
    overlay.draw(a(5, AnnotationTool::AnnotationHighlighter, 0xFDD835, &[0.75, 0.6, 0.95, 0.6], "", false));
    overlay.draw(a(6, AnnotationTool::AnnotationText, 0xFFFFFF, &[0.12, 0.82], "NuviraHub è qui", false));
    println!("drawn");
    std::thread::sleep(Duration::from_secs(seconds));
    drop(overlay);
    Ok(())
}
