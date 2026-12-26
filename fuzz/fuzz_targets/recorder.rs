//! A session recorded to a file: the frames, their numbers and times, and the sound
//! come from the other computer. Input: a list of operations. What is written stays
//! in proportion to what arrives and to the time that passes here.
#![no_main]

use libfuzzer_sys::arbitrary::{self, Arbitrary};
use libfuzzer_sys::fuzz_target;
use nuvira_proto::v1::VideoFrame;

macro_rules! out {
    ($($arg:tt)*) => {{
        let _ = format!($($arg)*);
    }};
}

#[path = "../../client/viewer/src/mp4.rs"]
#[allow(dead_code)]
mod mp4;
#[path = "../../client/viewer/src/recorder.rs"]
#[allow(dead_code)]
mod recorder;

/// What the recorder uses of the viewer.
mod events {
    pub struct Event {
        pub json: String,
        pub text: String,
    }
    pub fn screen(w: u32, h: u32) -> Event {
        Event { json: format!("{{\"w\":{w},\"h\":{h}}}"), text: "screen".into() }
    }
    pub fn more() -> Event {
        Event { json: "{}".into(), text: "more".into() }
    }
}
#[allow(dead_code)]
mod upload {
    #[derive(Clone)]
    pub struct Target;
    pub fn spawn(_: &Target, _: &std::path::Path) {}
}

#[derive(Arbitrary, Debug)]
enum Op {
    /// A frame as received (its times and number are the other side's).
    Frame { seq: u64, capture_us: u64, keyframe: bool, data: Vec<u8> },
    /// A frame with good parameter sets of one of two sizes.
    Good { step: u8, capture_us: u64, second: bool, keyframe: bool },
    /// The same at the right time.
    Now { second: bool, keyframe: bool },
    Audio { seq: u32, packet: Vec<u8> },
    Event { text: String },
    /// Time here goes on (ms).
    Wait(u16),
    Tick,
}

const SPS: [&[u8]; 2] = [
    // Baseline, 320x240 and 640x480 pixels, no cropping.
    &[0, 0, 0, 1, 0x67, 66, 0xc0, 30, 0xda, 0x05, 0x07, 0xe4, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80],
    &[0, 0, 0, 1, 0x67, 66, 0xc0, 30, 0xda, 0x02, 0x80, 0xf6, 0x40, 0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80],
];

fuzz_target!(|input: (bool, Vec<Op>)| {
    let (audio, ops) = input;
    for sps in SPS {
        assert!(mp4::parse_sps(mp4::nal_units(sps).next().unwrap()).is_ok());
    }
    // A folder of this process, in memory where there is one.
    let base = if std::path::Path::new("/dev/shm").exists() { "/dev/shm" } else { "/tmp" };
    let dir = std::path::Path::new(base).join(format!("nuvira-fuzz-rec-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut rec = recorder::Recorder::with_events(dir.clone(), "f".into(), None, audio, false);
    let start = 1_700_000_000_000_000u64;
    let mut now = start;
    let (mut seq, mut size) = (0u64, 0);
    let good = |seq, capture_us, second, keyframe| {
        let mut data = if keyframe { SPS[usize::from(second)].to_vec() } else { Vec::new() };
        data.extend_from_slice(&[0, 0, 0, 1, if keyframe { 0x65 } else { 0x41 }, 1, 2, 3]);
        VideoFrame { seq, capture_us, keyframe, data, ..Default::default() }
    };
    let ops = ops.into_iter().take(200);
    for op in ops {
        let _ = match op {
            Op::Frame { seq, capture_us, keyframe, data } => {
                size += data.len();
                let _ = mp4::parse_sps(&data);
                rec.push(&VideoFrame { seq, capture_us, keyframe, data, ..Default::default() }, now)
            }
            Op::Good { step, capture_us, second, keyframe } => {
                seq = seq.wrapping_add(u64::from(step));
                rec.push(&good(seq, capture_us, second, keyframe), now)
            }
            Op::Now { second, keyframe } => {
                seq = seq.wrapping_add(1);
                rec.push(&good(seq, now - 20_000, second, keyframe), now)
            }
            Op::Audio { seq, packet } => {
                size += packet.len();
                rec.push_audio(seq, &packet, now)
            }
            Op::Event { text } => {
                size += text.len() * 6;
                rec.event(now, "{}", &text)
            }
            Op::Wait(ms) => {
                now += u64::from(ms) * 1000;
                Ok(())
            }
            Op::Tick => rec.tick(),
        };
    }
    let _ = rec.finish();
    let mut written = 0;
    for f in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        written += f.metadata().map_or(0, |m| m.len());
    }
    let _ = std::fs::remove_dir_all(&dir);
    // Up to 200 files of 5 KB of headers, and silence: 50 packets a second of about
    // 30 bytes, for the time passed and what the clocks may be apart, in each file.
    let seconds = (now - start) / 1_000_000 + 30;
    assert!(written < 4 * size as u64 + 2_000_000 + seconds * 50 * 30 * 200, "{written} bytes written");
});
