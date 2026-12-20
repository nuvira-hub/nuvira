//! The phone's viewer, tried on a computer: connects to a computer through the C
//! functions the Swift side calls, decodes the frames it hands over (AVCC with the
//! parameter sets apart, turned back into Annex B for OpenH264 here; VideoToolbox
//! on the phone) and prints the events.
//!
//! `cargo run --release -p nuvira-mobile --example view_demo -- SERVER ID PASSWORD [SECONDS] [--snapshot FILE.pgm] [--type TEXT] [--move]`
//! (SERVER empty: the public server; `--snapshot`: the last picture's brightness;
//! `--type`: a click in the middle, then text typed, after 3 s; `--move`: the pointer drawn in a circle;
//! `--script 'STEP; STEP...'`: after the first picture, one step after the other (positions 0 to 1):
//! `wait S`, `move X Y`, `tap X Y`, `hold X Y MS`, `drag X1 Y1 X2 Y2 MS`, `right`, `middle`, `wheel DY`,
//! `key CODE`, `text TEXT`, `chat TEXT`, `snap FILE.pgm` (the picture now). For the Android app's control.
//! Set NUVIRA_DATA_DIR to a folder of its own (the viewer's key goes there).

use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nuvira_codec::VideoDecoder;
use nuvira_mobile::*;

static DECODED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static LAST: Mutex<Option<(u32, u32, Vec<u8>)>> = Mutex::new(None);

struct Decoder(Option<Box<dyn VideoDecoder>>);
static DECODER: Mutex<Decoder> = Mutex::new(Decoder(None));

extern "C" fn on_event(_: *mut c_void, json: *const c_char) {
    // SAFETY: a NUL-terminated string for the call.
    let json = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    println!("event {json}");
}

extern "C" fn on_frame(
    _: *mut c_void,
    data: *const u8,
    len: usize,
    sps: *const u8,
    sps_len: usize,
    pps: *const u8,
    pps_len: usize,
    keyframe: bool,
) {
    let slice = |p: *const u8, n: usize| -> &[u8] {
        // SAFETY: buffers valid for the call (header).
        if p.is_null() || n == 0 { &[] } else { unsafe { std::slice::from_raw_parts(p, n) } }
    };
    let (data, sps, pps) = (slice(data, len), slice(sps, sps_len), slice(pps, pps_len));
    let sets: Vec<&[u8]> = [sps, pps].into_iter().filter(|s| !s.is_empty()).collect();
    if keyframe && sets.len() != 2 {
        println!("keyframe without SPS and PPS");
    }
    let Some(annexb) = annexb::from_avcc(data, 4, &sets) else {
        FAILED.fetch_add(1, Ordering::Relaxed);
        return;
    };
    let mut decoder = DECODER.lock().unwrap();
    let decoder = decoder.0.get_or_insert_with(|| nuvira_codec::software_decoder().expect("OpenH264"));
    match decoder.decode(&annexb) {
        Ok(Some(frame)) => {
            DECODED.fetch_add(1, Ordering::Relaxed);
            *LAST.lock().unwrap() = Some((frame.width, frame.height, frame.y.clone()));
        }
        Ok(None) => {}
        Err(e) => {
            FAILED.fetch_add(1, Ordering::Relaxed);
            println!("decode error: {e:#}");
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let positional: Vec<&String> = {
        let mut out = Vec::new();
        let mut skip = false;
        for a in &args {
            if skip {
                skip = false;
            } else if a == "--snapshot" || a == "--type" || a == "--script" {
                skip = true;
            } else if !a.starts_with("--") {
                out.push(a);
            }
        }
        out
    };
    let [server, id, password, rest @ ..] = positional.as_slice() else {
        eprintln!(
            "usage: view_demo SERVER ID PASSWORD [SECONDS] [--snapshot FILE.pgm] [--type TEXT] [--move]"
        );
        std::process::exit(2);
    };
    let seconds: u64 = rest.first().and_then(|s| s.parse().ok()).unwrap_or(15);
    let dir = std::env::var("NUVIRA_DATA_DIR").expect("NUVIRA_DATA_DIR: a folder of its own");
    let c = |s: &str| CString::new(s).unwrap();
    // SAFETY: valid strings.
    // The library's log in the same folder.
    unsafe { nuvira_mobile_init(c(&dir).as_ptr(), c(&format!("{dir}/view_demo.log")).as_ptr()) };
    let view = unsafe {
        nuvira_view_start(
            c(server).as_ptr(),
            // The name the other side shows (NUVIRA_DEMO_NAME, e.g. for store screenshots).
            c(&std::env::var("NUVIRA_DEMO_NAME").unwrap_or_else(|_| "NuviraHub view_demo".into())).as_ptr(),
            c(id).as_ptr(),
            c(password).as_ptr(),
            // An address book sign-in (book_demo prints one), for the server's rules.
            c(&std::env::var("NUVIRA_ACCOUNT_TOKEN").unwrap_or_default()).as_ptr(),
            Some(on_event),
            Some(on_frame),
            std::ptr::null_mut(),
        )
    };
    assert!(!view.is_null());
    let started = Instant::now();
    if let Some(script) = flag("--script") {
        while DECODED.load(Ordering::Relaxed) == 0 && started.elapsed() < Duration::from_secs(seconds) {
            std::thread::sleep(Duration::from_millis(50));
        }
        for step in script.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            // SAFETY: the view is running.
            unsafe { run_step(view, step) };
        }
    }
    let mut typed = false;
    while started.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(50));
        let t = started.elapsed().as_secs_f32();
        if args.iter().any(|a| a == "--move") && DECODED.load(Ordering::Relaxed) > 0 {
            let (x, y) = (0.5 + 0.2 * (t * 2.0).cos(), 0.5 + 0.2 * (t * 2.0).sin());
            unsafe { nuvira_view_mouse_move(view, x, y) };
        }
        if !typed
            && t > 3.0
            && let Some(text) = flag("--type")
        {
            typed = true;
            // A click in the middle first: the text goes to the window there.
            unsafe {
                nuvira_view_mouse_move(view, 0.5, 0.5);
                nuvira_view_mouse_button(view, 1, true);
                nuvira_view_mouse_button(view, 1, false);
            }
            std::thread::sleep(Duration::from_millis(300));
            unsafe { nuvira_view_text(view, c(&text).as_ptr()) };
            println!("typed {text:?}");
        }
    }
    unsafe { nuvira_view_stop(view) };
    let decoded = DECODED.load(Ordering::Relaxed);
    println!(
        "decoded {decoded} frames in {seconds} s ({:.1} fps), {} not decoded",
        decoded as f32 / seconds as f32,
        FAILED.load(Ordering::Relaxed)
    );
    if let Some(path) = flag("--snapshot")
        && let Some((w, h, y)) = LAST.lock().unwrap().take()
    {
        let mut out = format!("P5\n{w} {h}\n255\n").into_bytes();
        out.extend_from_slice(&y[..(w * h) as usize]);
        std::fs::write(&path, out).expect("snapshot");
        println!("snapshot {path} ({w}x{h})");
    }
}

/// One step of `--script`.
unsafe fn run_step(view: *mut NuviraView, step: &str) {
    let (name, rest) = step.split_once(' ').unwrap_or((step, ""));
    let n: Vec<f32> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
    let pause = |ms: f32| std::thread::sleep(Duration::from_millis(ms as u64));
    println!("step {step}");
    // SAFETY: the view is running (caller).
    unsafe {
        match (name, n.as_slice()) {
            ("wait", [s]) => pause(s * 1000.0),
            ("move", [x, y]) => nuvira_view_mouse_move(view, *x, *y),
            ("tap", [x, y]) => {
                nuvira_view_mouse_move(view, *x, *y);
                nuvira_view_mouse_button(view, 1, true);
                pause(60.0);
                nuvira_view_mouse_button(view, 1, false);
            }
            ("hold", [x, y, ms]) => {
                nuvira_view_mouse_move(view, *x, *y);
                nuvira_view_mouse_button(view, 1, true);
                pause(*ms);
                nuvira_view_mouse_button(view, 1, false);
            }
            ("drag", [x1, y1, x2, y2, ms]) => {
                nuvira_view_mouse_move(view, *x1, *y1);
                nuvira_view_mouse_button(view, 1, true);
                for i in 1..=20 {
                    pause(ms / 20.0);
                    let f = i as f32 / 20.0;
                    nuvira_view_mouse_move(view, x1 + (x2 - x1) * f, y1 + (y2 - y1) * f);
                }
                nuvira_view_mouse_button(view, 1, false);
            }
            ("down", [x, y]) => {
                nuvira_view_mouse_move(view, *x, *y);
                nuvira_view_mouse_button(view, 1, true);
            }
            ("up", []) => nuvira_view_mouse_button(view, 1, false),
            ("right" | "middle", []) => {
                let button = if name == "right" { 2 } else { 3 };
                nuvira_view_mouse_button(view, button, true);
                nuvira_view_mouse_button(view, button, false);
            }
            ("wheel", [dy]) => nuvira_view_wheel(view, 0, *dy as i32),
            ("key", _) => {
                let code = CString::new(rest.trim()).unwrap();
                nuvira_view_key(view, code.as_ptr(), true);
                nuvira_view_key(view, code.as_ptr(), false);
            }
            ("text", _) => nuvira_view_text(view, CString::new(rest).unwrap().as_ptr()),
            ("chat", _) => nuvira_view_chat(view, CString::new(rest).unwrap().as_ptr()),
            ("snap", _) => {
                if let Some((w, h, y)) = LAST.lock().unwrap().clone() {
                    let mut out = format!("P5\n{w} {h}\n255\n").into_bytes();
                    out.extend_from_slice(&y[..(w * h) as usize]);
                    std::fs::write(rest.trim(), out).expect("snapshot");
                    println!("snapshot {} ({w}x{h})", rest.trim());
                }
            }
            _ => println!("step not understood: {step}"),
        }
    }
}
