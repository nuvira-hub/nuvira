//! The H.264 level the hardware encoder writes for large pictures, and whether
//! OpenH264 decodes them: `cargo run --release -p nuvira-codec --example level [WxH...]`.

use nuvira_codec::{BgraImage, EncoderPlan, EncoderSettings, VideoDecoder};

fn picture(w: u32, h: u32) -> Vec<u8> {
    let mut data = vec![0u8; (w * h * 4) as usize];
    for (i, p) in data.chunks_mut(4).enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        p.copy_from_slice(&[(x % 251) as u8, (y % 241) as u8, ((x ^ y) % 256) as u8, 255]);
    }
    data
}

/// SPS level_idc of an Annex B frame.
fn level(d: &[u8]) -> Option<u8> {
    let at = d.windows(4).position(|s| s[..3] == [0, 0, 1] && s[3] & 0x1f == 7)?;
    d.get(at + 6).copied()
}

fn main() {
    let sizes: Vec<String> = std::env::args().skip(1).collect();
    let sizes = if sizes.is_empty() {
        ["1920x1080", "3840x2160", "4096x2160", "3840x2400", "4096x2304", "2304x4096"]
            .map(String::from)
            .to_vec()
    } else {
        sizes
    };
    for size in &sizes {
        let (w, h) = size.split_once('x').expect("WxH");
        let (w, h): (u32, u32) = (w.parse().unwrap(), h.parse().unwrap());
        let data = picture(w, h);
        let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
        for fps in [30, 60] {
            let settings = EncoderSettings { max_fps: fps, ..EncoderSettings::default() };
            let mut enc = match nuvira_codec::create_encoder(EncoderPlan::Hardware, settings, None) {
                Ok(enc) => enc,
                Err(e) => {
                    println!("no hardware encoder: {e:#}");
                    return;
                }
            };
            let mut dec = nuvira_codec::OpenH264Decoder::new().unwrap();
            let mut result = None;
            for i in 0..8 {
                match enc.encode(&image, i == 0) {
                    Ok(Some(frame)) => {
                        let decoded = dec.decode(&frame.data);
                        result = Some((
                            level(&frame.data),
                            decoded.map(|f| f.is_some()).map_err(|e| e.to_string()),
                        ));
                        break;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        println!("{size} {fps} fps: {} encode error {e:#}", enc.name());
                        break;
                    }
                }
            }
            if let Some((level, decoded)) = result {
                println!("{size} {fps} fps: {} level_idc {level:?}, OpenH264 {decoded:?}", enc.name());
            }
        }
    }
    // Does OpenH264 refuse a level 6.0 SPS by itself? A software stream with
    // level_idc rewritten.
    let (w, h) = (1280, 720);
    let data = picture(w, h);
    let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
    for patched in [None, Some(51u8), Some(52), Some(60), Some(61)] {
        let mut enc =
            nuvira_codec::create_encoder(EncoderPlan::Software, EncoderSettings::default(), None).unwrap();
        let mut frame = enc.encode(&image, true).unwrap().expect("frame").data;
        let at = frame.windows(4).position(|s| s[..3] == [0, 0, 1] && s[3] & 0x1f == 7).unwrap();
        let original = frame[at + 6];
        if let Some(l) = patched {
            frame[at + 6] = l;
        }
        let mut dec = nuvira_codec::OpenH264Decoder::new().unwrap();
        let decoded = dec.decode(&frame).map(|f| f.is_some()).map_err(|e| e.to_string());
        println!("software {w}x{h} level_idc {original} written as {patched:?}: OpenH264 {decoded:?}");
    }
}
