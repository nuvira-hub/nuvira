//! The phone's screen share, tried on a computer: frames of a phone-sized test
//! picture, encoded with OpenH264, turned into AVCC with the parameter sets apart
//! (what VideoToolbox gives the iOS extension) and handed to the C functions the
//! Swift side calls. A desktop viewer connects to the ID it prints.
//!
//! `cargo run --release -p nuvira-mobile --example share_demo -- SERVER [SECONDS] [WxH] [--rotate-at S] [--end-at S]`
//! (`--end-at`: the person at the phone ends the session S seconds after it starts)
//! (SERVER empty: the public server). The password is printed with the ID.

use std::ffi::{CStr, CString, c_char, c_void};
use std::time::{Duration, Instant};

use nuvira_codec::{BgraImage, EncoderSettings, VideoEncoder};
use nuvira_mobile::*;

extern "C" fn on_event(_: *mut c_void, json: *const c_char) {
    // SAFETY: a NUL-terminated string for the call.
    let json = unsafe { CStr::from_ptr(json) }.to_string_lossy();
    println!("event {json}");
    if json.contains(r#""type":"keyframe""#) {
        KEYFRAME.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

static KEYFRAME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// A phone-like screen: a status bar, rows of "text" and a moving block.
fn picture(w: usize, h: usize, t: usize) -> Vec<u8> {
    let mut data = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let mut c = [245u8, 245, 245, 255];
            if y < 40 {
                c = [40, 40, 40, 255];
            } else if (y / 24) % 2 == 0 && (x / 9) % 4 != 0 && x > 20 && x < w - 20 {
                c = [60, 60, 60, 255];
            }
            let bx = (t * 8) % w.saturating_sub(120).max(1);
            if (bx..bx + 120).contains(&x) && (h / 2..h / 2 + 120).contains(&y) {
                c = [200, 90, 30, 255];
            }
            data[(y * w + x) * 4..][..4].copy_from_slice(&c);
        }
    }
    data
}

/// Annex B into NAL units.
fn units(annex_b: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= annex_b.len() {
        if annex_b[i..i + 3] == [0, 0, 1] {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (n, &s) in starts.iter().enumerate() {
        let mut end = starts.get(n + 1).map_or(annex_b.len(), |next| next - 3);
        // The extra zero of a 4-byte start code belongs to the next one.
        while end > s && annex_b[end - 1] == 0 {
            end -= 1;
        }
        out.push(&annex_b[s..end]);
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let server = args.first().cloned().unwrap_or_default();
    let seconds: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(60);
    let (w, h) = args
        .get(2)
        .and_then(|s| s.split_once('x'))
        .and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)))
        .unwrap_or((590usize, 1280usize));
    let option = |name: &str| -> Option<u64> {
        args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)?.parse().ok())
    };
    let (rotate_at, end_at) = (option("--rotate-at"), option("--end-at"));
    let mut watching: Option<Instant> = None;

    let data_dir = std::env::temp_dir().join("nuvira-share-demo");
    let dir = CString::new(data_dir.to_string_lossy().as_bytes()).unwrap();
    let log = CString::new(data_dir.join("mobile.log").to_string_lossy().as_bytes()).unwrap();
    // SAFETY: C strings of this function.
    unsafe {
        assert_eq!(nuvira_mobile_init(dir.as_ptr(), log.as_ptr()), 0);
    }
    let password_ptr = nuvira_mobile_random_password();
    // SAFETY: returned by the library.
    let password = unsafe { CStr::from_ptr(password_ptr) }.to_string_lossy().into_owned();
    let server_c = CString::new(server.clone()).unwrap();
    let name = CString::new("iPhone (demo)").unwrap();
    // SAFETY: valid strings; the callback lives as long as the program.
    let share = unsafe {
        nuvira_share_start(
            server_c.as_ptr(),
            name.as_ptr(),
            password_ptr,
            Some(on_event),
            std::ptr::null_mut(),
        )
    };
    unsafe { nuvira_string_free(password_ptr) };
    assert!(!share.is_null());
    println!("password {password}");

    let mut encoder: Option<(Box<dyn VideoEncoder>, (usize, usize))> = None;
    let start = Instant::now();
    let mut t = 0usize;
    let mut sent = 0u32;
    while start.elapsed() < Duration::from_secs(seconds) {
        std::thread::sleep(Duration::from_millis(66));
        t += 1;
        // SAFETY: the share is running.
        if !unsafe { nuvira_share_wants_frames(share) } {
            watching = None;
            continue;
        }
        let since = *watching.get_or_insert_with(Instant::now);
        if end_at.is_some_and(|s| since.elapsed() >= Duration::from_secs(s)) {
            println!("ending the session from the phone");
            // SAFETY: the share is running.
            unsafe { nuvira_share_end_session(share) };
            watching = None;
            continue;
        }
        let turned = rotate_at.is_some_and(|s| since.elapsed() >= Duration::from_secs(s));
        let (fw, fh) = if turned { (h, w) } else { (w, h) };
        if encoder.as_ref().is_none_or(|(_, size)| *size != (fw, fh)) {
            let settings = EncoderSettings { bitrate_bps: 2_000_000, max_fps: 15, ltr: false };
            encoder = Some((Box::new(nuvira_codec::OpenH264Encoder::new(settings).unwrap()), (fw, fh)));
            KEYFRAME.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        let (enc, _) = encoder.as_mut().unwrap();
        let pixels = picture(fw, fh, t);
        let image = BgraImage { width: fw as u32, height: fh as u32, stride: fw * 4, data: &pixels };
        let force = KEYFRAME.swap(false, std::sync::atomic::Ordering::Relaxed);
        let captured = nuvira_proto::now_us();
        let began = Instant::now();
        let Some(out) = enc.encode(&image, force).unwrap() else { continue };
        let encode_us = began.elapsed().as_micros() as u32;
        // What VideoToolbox hands over: AVCC with 4-byte lengths, SPS and PPS apart.
        let (mut sps, mut pps, mut avcc) = (Vec::new(), Vec::new(), Vec::new());
        for unit in units(&out.data) {
            match unit[0] & 0x1f {
                7 => sps = unit.to_vec(),
                8 => pps = unit.to_vec(),
                9 => {} // access unit delimiter
                _ => {
                    avcc.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                    avcc.extend_from_slice(unit);
                }
            }
        }
        // SAFETY: buffers valid for the call.
        unsafe {
            nuvira_share_frame(
                share,
                avcc.as_ptr(),
                avcc.len(),
                4,
                sps.as_ptr(),
                sps.len(),
                pps.as_ptr(),
                pps.len(),
                out.keyframe,
                fw as u32,
                fh as u32,
                captured,
                encode_us,
            );
        }
        sent += 1;
        if sent == 10 {
            let hello = CString::new("Hi from the phone (demo)").unwrap();
            // SAFETY: as above.
            unsafe { nuvira_share_chat(share, hello.as_ptr()) };
        }
    }
    println!("frames handed over: {sent}");
    // SAFETY: stopped once.
    unsafe { nuvira_share_stop(share) };
    println!("stopped");
}
