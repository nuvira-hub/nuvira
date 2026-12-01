//! Live test of the camera capture: lists the cameras, opens one, grabs frames
//! and saves the last one as PNG.
//!
//! camera_probe [index] [WIDTHxHEIGHT] [fps] [frames] [out.png] [hold-seconds]
//!
//! `hold-seconds` keeps the camera open (still reading) after the frames, to
//! try a second probe on the same camera (busy).

use std::time::{Duration, Instant};

use nuvira_camera::{Camera, Request};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "debug".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |i: usize| args.get(i).map(String::as_str);
    let index: usize = arg(0).and_then(|s| s.parse().ok()).unwrap_or(0);
    let (max_width, max_height) = arg(1)
        .and_then(|s| s.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .unwrap_or((1280, 720));
    let fps: u32 = arg(2).and_then(|s| s.parse().ok()).unwrap_or(15);
    let frames: u32 = arg(3).and_then(|s| s.parse().ok()).unwrap_or(60);
    let out = arg(4).unwrap_or("camera_probe.png").to_string();
    let hold: u64 = arg(5).and_then(|s| s.parse().ok()).unwrap_or(0);

    let started = Instant::now();
    let cameras = nuvira_camera::list();
    println!("{} camera(s) listed in {:?}", cameras.len(), started.elapsed());
    for (i, c) in cameras.iter().enumerate() {
        println!("  [{i}] {}  ({})", c.name, c.id);
    }
    let Some(camera) = cameras.get(index) else {
        println!("no camera {index}");
        std::process::exit(2);
    };

    let req = Request { max_width, max_height, fps };
    let started = Instant::now();
    let mut cam = match Camera::open(camera, req) {
        Ok(cam) => cam,
        Err(e) => {
            println!("open failed: {e} ({e:?})");
            std::process::exit(3);
        }
    };
    let (w, h, f) = cam.mode();
    println!(
        "opened \"{}\" in {:?}: asked {max_width}x{max_height}@{fps}, mode {w}x{h}@{f}",
        camera.name,
        started.elapsed()
    );

    let mut last = None;
    let mut got = 0u32;
    let mut timeouts = 0u32;
    let mut first_at = None;
    let mut arrivals = Vec::new();
    let started = Instant::now();
    while got < frames {
        match cam.next_frame(Duration::from_secs(2)) {
            Ok(Some(frame)) => {
                got += 1;
                arrivals.push(Instant::now());
                if first_at.is_none() {
                    first_at = Some(Instant::now());
                    println!(
                        "first frame after {:?}: {}x{} stride {} ({} bytes)",
                        started.elapsed(),
                        frame.width,
                        frame.height,
                        frame.stride,
                        frame.data.len()
                    );
                }
                last = Some(frame);
            }
            Ok(None) => {
                timeouts += 1;
                println!("no frame in 2 s");
                if timeouts >= 15 {
                    break;
                }
            }
            Err(e) => {
                println!("next_frame failed: {e} ({e:?})");
                break;
            }
        }
    }
    if let (Some(first), true) = (first_at, got > 1) {
        let secs = first.elapsed().as_secs_f64();
        println!("{got} frames, real rate {:.2} fps", f64::from(got - 1) / secs);
        // The second half alone: without a burst at the start (frames held
        // while an antivirus asked about the camera).
        let half = &arrivals[arrivals.len() / 2..];
        if half.len() > 2 {
            let span = half[half.len() - 1].duration_since(half[0]).as_secs_f64();
            println!("steady rate (last {} frames) {:.2} fps", half.len(), (half.len() - 1) as f64 / span);
        }
    } else {
        println!("{got} frames");
    }

    if hold > 0 {
        println!("holding the camera for {hold} s");
        let until = Instant::now() + Duration::from_secs(hold);
        let mut held = 0u32;
        while Instant::now() < until {
            if let Ok(Some(_)) = cam.next_frame(Duration::from_millis(500)) {
                held += 1;
            }
        }
        println!("{held} frames while holding");
    }

    let started = Instant::now();
    drop(cam);
    println!("closed in {:?}", started.elapsed());

    if let Some(frame) = last {
        let mut rgba = Vec::with_capacity(frame.width as usize * frame.height as usize * 4);
        for row in frame.data.chunks(frame.stride).take(frame.height as usize) {
            for px in row[..frame.width as usize * 4].as_chunks::<4>().0 {
                rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
            }
        }
        let file = std::fs::File::create(&out).expect("create the PNG");
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), frame.width, frame.height);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header().and_then(|mut w| w.write_image_data(&rgba)).expect("write the PNG");
        println!("saved {out}");
    }
}
