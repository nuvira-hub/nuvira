//! The software decoder (OpenH264, C++) with the frames the other computer sends,
//! and our copy of its pictures. Input: frames, each prefixed by its length (two
//! bytes, little endian). run-all.sh builds the C++ with AddressSanitizer too.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nuvira_codec::{OpenH264Decoder, VideoDecoder};

fuzz_target!(|data: &[u8]| {
    let Ok(mut decoder) = OpenH264Decoder::new() else { return };
    let mut rest = data;
    while rest.len() > 2 {
        let n = usize::from(u16::from_le_bytes([rest[0], rest[1]])).min(rest.len() - 2);
        let (frame, after) = rest[2..].split_at(n);
        if let Ok(Some(yuv)) = decoder.decode(frame) {
            let (w, h) = (yuv.width as usize, yuv.height as usize);
            assert!(w > 0 && h > 0);
            assert!(yuv.y.len() >= w * h, "{w}x{h}: {} bytes of Y", yuv.y.len());
            let chroma = (w / 2) * (h / 2);
            assert!(yuv.u.len() >= chroma && yuv.v.len() >= chroma, "{w}x{h}: {} of U", yuv.u.len());
        }
        rest = after;
    }
});
