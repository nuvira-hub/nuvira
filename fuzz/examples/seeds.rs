//! Writes the first corpus of the targets that need well-formed input to get
//! anywhere: streams of our encoders cut in frames, a PNG, some names and files.
//! `cargo run --release --example seeds` (run-all.sh does).

use nuvira_codec::{BgraImage, EncoderSettings, OpenH264Encoder, VideoEncoder};

fn save(target: &str, name: &str, data: &[u8]) {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("corpus").join(target);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("seed-{name}")), data).unwrap();
}

fn main() {
    for (n, (w, h)) in [(16usize, 16usize), (64, 48), (100, 60)].into_iter().enumerate() {
        for ltr in [false, true] {
            let settings = EncoderSettings { bitrate_bps: 200_000, max_fps: 30, ltr };
            let mut encoder = OpenH264Encoder::new(settings).unwrap();
            let (mut framed, mut stream) = (Vec::new(), Vec::new());
            for t in 0..6usize {
                let bgra: Vec<u8> =
                    (0..w * h * 4).map(|i| (i / 4 % w * 5 + t * 40 + i % 4 * 9) as u8).collect();
                let image = BgraImage { width: w as u32, height: h as u32, stride: w * 4, data: &bgra };
                let Some(f) = encoder.encode(&image, t == 0 || t == 4).unwrap() else { continue };
                framed.extend_from_slice(&(f.data.len() as u16).to_le_bytes());
                framed.extend_from_slice(&f.data);
                stream.extend_from_slice(&[0, 0, 1, 9]);
                stream.extend_from_slice(&f.data[..f.data.len().min(200)]);
            }
            save("openh264_decode", &format!("{n}-{ltr}"), &framed);
            save("h264_headers", &format!("{n}-{ltr}"), &[&[0], stream.as_slice()].concat());
            save("annexb", &format!("{n}-{ltr}"), &[&[4], stream.as_slice()].concat());
        }
    }

    let mut encoder = nuvira_audio::opus::Encoder::new().unwrap();
    let mut packets = Vec::new();
    for i in 0..6usize {
        let pcm: Vec<f32> = (0..nuvira_audio::FRAME * nuvira_audio::CHANNELS)
            .map(|n| (((i * nuvira_audio::FRAME * 2 + n) as f32) * (0.01 + i as f32 * 0.05)).sin() * 0.4)
            .collect();
        let packet = encoder.encode(&pcm).unwrap();
        let packet = &packet[..packet.len().min(255)];
        packets.push(packet.len() as u8);
        packets.extend_from_slice(packet);
    }
    save("opus_packets", "tones", &packets);

    let mut png = Vec::new();
    {
        let mut e = png::Encoder::new(&mut png, 4, 3);
        e.set_color(png::ColorType::Rgba);
        e.write_header().unwrap().write_image_data(&[7; 48]).unwrap();
    }
    save("clipboard_inputs", "png", &[&[0], png.as_slice()].concat());
    for (i, text) in
        ["a/b c.txt", "C:\\x\\CON.txt", "file:///home/a%20b\nfile://localhost/c"].iter().enumerate()
    {
        save("clipboard_inputs", &format!("name-{i}"), &[&[1], text.as_bytes()].concat());
    }

    let imports: [&[u8]; 6] = [
        b"\x00id;name;tags;notes\n123456789;PC;a|b;\"x\"\"y\"\n",
        b"\x01{\"kind\":\"quick\",\"name\":\"X\",\"color\":\"#112233\",\"language\":\"it\"}",
        b"\x03{\"Server\":\"a:1\",\"ServerKey\":\"\",\"ErrorReports\":\"on\",\"NoTray\":1}",
        b"\x04nuvirahub://invite/abcde-fghjk?server=a.example",
        b"\x062026-12-04 10:15:30.123456+0100",
        b"\x07time: 2026-12-04 10:15:30.123 UTC\nmessage: x \"C:\\Users\\anna\\a.txt\" 10.0.0.1\nlocation: a.rs:1\n\nbacktrace:\n 0: nuvira::x\n at a.rs:1:2\n",
    ];
    for (i, data) in imports.iter().enumerate() {
        save("imported_files", &i.to_string(), data);
    }
}
