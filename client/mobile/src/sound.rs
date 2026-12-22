//! The computer's sound on the phone: Opus packets in QUIC datagrams
//! (`nuvira_audio::packet`: tag 0xA0, sequence number, packet), decoded here to
//! 48 kHz interleaved stereo 16-bit samples for the app, which plays them
//! (Android AudioTrack, iOS AVAudioEngine). The same codec as the desktop viewer
//! (`unsafe-libopus`, libopus translated to Rust); the desktop's whole audio crate
//! (devices, resampling) is not needed here.

use std::ffi::c_void;

use anyhow::{Result, bail, ensure};
#[allow(clippy::unsafe_removed_from_name)] // every call through it is in an `unsafe` block
use unsafe_libopus as ffi;

use crate::view::View;

/// As `nuvira_audio`: 48 kHz, stereo, 20 ms packets.
pub const RATE: u32 = 48_000;
pub const CHANNELS: usize = 2;
const FRAME: usize = 960;
/// `nuvira_audio::packet::TAG` and header length.
const TAG: u8 = 0xA0;
const HEADER: usize = 5;

/// The app's callback: `samples` interleaved stereo frames (`count` values in
/// all) at 48 kHz; the buffer lives only during the call.
pub type AudioCallback = extern "C" fn(*mut c_void, *const i16, usize);

#[derive(Clone, Copy)]
pub struct AudioSink {
    callback: AudioCallback,
    context: *mut c_void,
}

// SAFETY: the app lets the callback run on any thread with this context until the
// view is stopped (nuvira_mobile.h, android.rs).
unsafe impl Send for AudioSink {}
unsafe impl Sync for AudioSink {}

impl AudioSink {
    pub fn new(callback: AudioCallback, context: *mut c_void) -> Self {
        AudioSink { callback, context }
    }
}

/// The decoder of one connection and where its sequence is.
pub struct Sound {
    decoder: Decoder,
    next: Option<u32>,
}

impl Sound {
    pub fn new() -> Result<Self> {
        Ok(Sound { decoder: Decoder::new()?, next: None })
    }

    /// One datagram: decoded and handed to the app (video datagrams and wrong
    /// packets are dropped). One packet lost is rebuilt from the redundancy of
    /// the next (in-band FEC), more are concealed.
    pub fn datagram(&mut self, datagram: &[u8], view: &View) {
        if datagram.len() <= HEADER || datagram[0] != TAG {
            return;
        }
        let Ok(seq) = datagram[1..HEADER].try_into().map(u32::from_le_bytes) else { return };
        let packet = &datagram[HEADER..];
        if let Some(next) = self.next {
            // Late or repeated: dropped.
            if seq.wrapping_sub(next) > u32::MAX / 2 {
                return;
            }
            let lost = seq.wrapping_sub(next).min(5);
            for n in 0..lost {
                // The last lost one from this packet's redundancy, others concealed.
                let fec = n + 1 == lost;
                if let Ok(pcm) = self.decoder.decode(if fec { Some(packet) } else { None }, fec) {
                    deliver(view, &pcm);
                }
            }
        }
        self.next = Some(seq.wrapping_add(1));
        match self.decoder.decode(Some(packet), false) {
            Ok(pcm) => deliver(view, &pcm),
            Err(e) => tracing::debug!("sound packet not decoded: {e:#}"),
        }
    }
}

fn deliver(view: &View, pcm: &[i16]) {
    let sink = *view.audio.lock().expect("audio");
    if let Some(sink) = sink {
        (sink.callback)(sink.context, pcm.as_ptr(), pcm.len());
    }
}

struct Decoder(*mut ffi::OpusDecoder);

// Used by one task at a time.
unsafe impl Send for Decoder {}

impl Decoder {
    fn new() -> Result<Self> {
        let mut err = 0;
        // SAFETY: plain constructor; the pointer is checked below.
        let st = unsafe { ffi::opus_decoder_create(RATE as i32, CHANNELS as i32, &mut err) };
        ensure!(!st.is_null() && err == ffi::OPUS_OK, "Opus decoder: error {err}");
        Ok(Decoder(st))
    }

    /// `None`: a lost packet, made up by libopus; `fec`: the packet before this
    /// one rebuilt from its redundancy.
    fn decode(&mut self, packet: Option<&[u8]>, fec: bool) -> Result<Vec<i16>> {
        let mut pcm = vec![0i16; FRAME * CHANNELS];
        let (data, len) = match packet {
            Some(p) => (p.as_ptr(), p.len() as i32),
            None => (std::ptr::null(), 0),
        };
        // SAFETY: data is the packet (or null for a loss), pcm holds FRAME frames.
        let n = unsafe { ffi::opus_decode(self.0, data, len, pcm.as_mut_ptr(), FRAME as i32, fec as i32) };
        if n < 0 {
            bail!("Opus decoding: error {n}");
        }
        pcm.truncate(n as usize * CHANNELS);
        Ok(pcm)
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: created by opus_decoder_create, destroyed once.
        unsafe { ffi::opus_decoder_destroy(self.0) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_packet_and_conceals_a_loss() {
        // A packet of silence made by the desktop's encoder settings would need
        // the encoder: libopus decodes the shortest valid packet (TOC only, a
        // 20 ms CELT frame of silence) as well.
        let mut d = Decoder::new().unwrap();
        let pcm = d.decode(Some(&[0xF8]), false).unwrap();
        assert_eq!(pcm.len(), FRAME * CHANNELS);
        assert_eq!(d.decode(None, false).unwrap().len(), FRAME * CHANNELS);
    }
}
