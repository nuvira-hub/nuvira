//! Compares the decoders: `cargo run --release -p nuvira-codec --example decbench [WxH]`.
//!
//! Encodes a desktop-like image with a moving window, then decodes the stream with
//! OpenH264 and with the hardware decoder: time per frame, frames that come out
//! late (a frame must come out of the same call that takes it), and difference
//! between the two images.
//!
//! `ENCODER=software`: OpenH264 makes the stream instead of the hardware
//! encoder. `SAVE=FILE` writes the stream made (frames with 4-byte big-endian
//! lengths) and `LOAD=FILE` decodes such a file instead of encoding (a stream
//! of another machine's encoder; `WxH` is then the file's picture size).

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn main() {
    use std::time::Instant;

    #[cfg(windows)]
    use nuvira_codec::MfDecoder as HardwareDecoder;
    #[cfg(target_os = "linux")]
    use nuvira_codec::VaapiDecoder as HardwareDecoder;
    #[cfg(target_os = "macos")]
    use nuvira_codec::VtDecoder as HardwareDecoder;
    use nuvira_codec::{BgraImage, EncoderPlan, EncoderSettings, OpenH264Decoder, VideoDecoder};

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let size = std::env::args().nth(1).unwrap_or_else(|| "1920x1080".into());
    let (w, h) = size.split_once('x').expect("WxH format");
    let (w, h): (usize, usize) = (w.parse().unwrap(), h.parse().unwrap());

    let mut stream = Vec::new();
    if let Ok(file) = std::env::var("LOAD") {
        let data = std::fs::read(&file).expect("stream file");
        let mut rest = &data[..];
        while rest.len() >= 4 {
            let n = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            stream.push(rest[4..4 + n].to_vec());
            rest = &rest[4 + n..];
        }
        println!("{} frames read from {file}", stream.len());
    } else {
        let plan = if std::env::var("ENCODER").as_deref() == Ok("software") {
            EncoderPlan::Software
        } else {
            EncoderPlan::Hardware
        };
        let mut enc = nuvira_codec::create_encoder(plan, EncoderSettings::default(), None).expect("encoder");
        for t in 0..240 {
            let mut data = vec![0u8; w * h * 4];
            for (i, p) in data.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let (x, y) = (i % w, i / w);
                let wx = (t * 6) % (w / 2);
                *p = if (wx + 100..wx + 900).contains(&x) && (150..750).contains(&y) {
                    if (y / 18) % 2 == 0 && (x / 7) % 3 != 0 {
                        [20, 20, 20, 255]
                    } else {
                        [250, 250, 250, 255]
                    }
                } else {
                    [180, 120, 40, 255]
                };
            }
            let img = BgraImage { width: w as u32, height: h as u32, stride: w * 4, data: &data };
            if let Some(f) = enc.encode(&img, t == 0).expect("encode") {
                stream.push(f.data);
            }
        }
        println!("{} frames encoded with {}, {w}x{h}", stream.len(), enc.name());
        if let Ok(file) = std::env::var("SAVE") {
            let mut out = Vec::new();
            for frame in &stream {
                out.extend_from_slice(&(frame.len() as u32).to_be_bytes());
                out.extend_from_slice(frame);
            }
            std::fs::write(&file, out).expect("stream file written");
        }
    }
    let mut soft = OpenH264Decoder::new().unwrap();
    let mut hard = match HardwareDecoder::new() {
        Ok(d) => d,
        Err(e) => {
            println!("hardware decoder not available: {e:#}");
            return;
        }
    };
    let (mut t_soft, mut t_hard, mut late, mut diff_sum, mut diff_max) = (0u128, 0u128, 0, 0f64, 0f64);
    // ONLY=soft|hard|none: one decoder alone (to measure its CPU time with `time`).
    let only = std::env::var("ONLY").unwrap_or_default();
    if !only.is_empty() {
        let t = Instant::now();
        for frame in &stream {
            match only.as_str() {
                "soft" => drop(soft.decode(frame).expect("openh264")),
                "hard" => drop(hard.decode(frame).expect("hardware")),
                _ => {}
            }
        }
        println!("{only}: {:.2} ms/frame", t.elapsed().as_secs_f64() * 1000.0 / stream.len() as f64);
        return;
    }
    for (i, frame) in stream.iter().enumerate() {
        let t = Instant::now();
        let a = soft.decode(frame).expect("openh264").map(|f| f.y.clone());
        t_soft += t.elapsed().as_micros();
        let t = Instant::now();
        let b = hard.decode(frame).expect("hardware");
        t_hard += t.elapsed().as_micros();
        let Some(b) = b else {
            late += 1;
            continue;
        };
        if let Some(a) = a {
            assert_eq!((b.width as usize, b.height as usize), (w, h), "frame {i}: size");
            let d =
                a.iter().zip(&b.y).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() as f64 / a.len() as f64;
            diff_sum += d;
            diff_max = diff_max.max(d);
        }
    }
    let n = stream.len() as f64;
    println!(
        "OpenH264 {:.2} ms/frame, hardware {:.2} ms/frame (with readback to RAM); \
         {late} frames late; Y difference: mean {:.3}, worst {:.3} levels",
        t_soft as f64 / n / 1000.0,
        t_hard as f64 / n / 1000.0,
        diff_sum / n,
        diff_max
    );
    #[cfg(target_os = "linux")]
    println!("of which reading back: {:.2} ms/frame", hard.readback_us() as f64 / n / 1000.0);
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn main() {}
