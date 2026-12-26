//! The other computer's sound: datagrams and the Opus decoder (libopus translated to
//! unsafe Rust). Input: packets, each prefixed by its length (one byte); a length
//! of 0 is a lost packet.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nuvira_audio::{CHANNELS, FRAME, opus::Decoder, packet};

fuzz_target!(|data: &[u8]| {
    let _ = packet::is_audio(data);
    let _ = packet::decode(data);
    let mut decoder = Decoder::new().unwrap();
    let mut rest = data;
    while let Some((&len, tail)) = rest.split_first() {
        let n = usize::from(len).min(tail.len());
        let (opus, after) = tail.split_at(n);
        let pcm = if n == 0 {
            decoder.decode(None, false)
        } else {
            let _ = decoder.decode(Some(opus), true);
            decoder.decode(Some(opus), false)
        };
        if let Ok(pcm) = pcm {
            assert!(pcm.len() <= FRAME * CHANNELS);
        }
        rest = after;
    }
});
