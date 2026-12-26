//! Software H.264 with OpenH264 (Cisco, BSD licence).

use anyhow::{Context, Result, bail, ensure};
use openh264::OpenH264API;
use openh264::decoder::{Decoder, DecoderConfig};
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType, RateControlMode, UsageType};
use openh264::formats::{YUVSlices, YUVSource};

use crate::{BgraImage, EncodedFrame, EncoderSettings, SizeLimit, VideoDecoder, VideoEncoder, YuvFrame};

pub struct OpenH264Encoder {
    encoder: Encoder,
    bitrate: u32,
    max_fps: u32,
    /// The current bitrate and frame rate have already been given to the encoder
    /// (done after the first frame: before that the encoder is not initialised).
    rates_applied: bool,
    /// Size of the last picture (0 before the first).
    size: (usize, usize),
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl OpenH264Encoder {
    pub fn new(settings: EncoderSettings) -> Result<Self> {
        // "Screen content" mode compresses more but is ~5 times slower
        // (98 against 19 ms at 1080p on an i7-10710U): for remote control latency matters.
        let config = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(settings.bitrate_bps))
            .max_frame_rate(FrameRate::from_hz(settings.max_fps as f32))
            .skip_frames(true);
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config)
            .context("OpenH264 initialisation")?;
        Ok(Self {
            encoder,
            bitrate: settings.bitrate_bps,
            max_fps: settings.max_fps,
            rates_applied: true,
            size: (0, 0),
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
        })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn name(&self) -> &'static str {
        "openh264"
    }

    fn set_bitrate(&mut self, bps: u32) {
        self.bitrate = bps;
        self.rates_applied = false;
    }

    fn set_max_fps(&mut self, fps: u32) {
        if fps != self.max_fps {
            self.max_fps = fps;
            self.rates_applied = false;
        }
    }

    fn max_size(&self) -> SizeLimit {
        SizeLimit::OPENH264
    }

    fn encode(&mut self, image: &BgraImage, force_keyframe: bool) -> Result<Option<EncodedFrame>> {
        // The crate refuses it anyway: without spending the conversion first.
        let (w, h) = crate::convert::even_size(image);
        if !SizeLimit::OPENH264.fits(w as u32, h as u32) {
            bail!("OpenH264 takes at most 3840x2160 (or 2160x3840), not {w}x{h}");
        }
        crate::convert::bgra_to_i420(image, &mut self.y, &mut self.u, &mut self.v);
        let yuv = YUVSlices::new((&self.y, &self.u, &self.v), (w, h), (w, w / 2, w / 2));

        if force_keyframe {
            self.encoder.force_intra_frame();
        }
        // The new rates are given only to an encoder initialised at this size: the first
        // frame, and every new size, starts it with the rates it was made with.
        let starts = self.size != (w, h);
        if !self.rates_applied && !starts {
            let mut fps = self.max_fps.max(1) as f32;
            let mut info = openh264_sys2::SBitrateInfo {
                iLayer: openh264_sys2::SPATIAL_LAYER_ALL,
                iBitrate: self.bitrate as i32,
            };
            // SAFETY: documented OpenH264 options with the structure each expects.
            unsafe {
                let api = self.encoder.raw_api();
                api.set_option(openh264_sys2::ENCODER_OPTION_FRAME_RATE, (&raw mut fps).cast());
                api.set_option(openh264_sys2::ENCODER_OPTION_BITRATE, (&raw mut info).cast());
            }
            self.rates_applied = true;
        }
        let bitstream = self.encoder.encode(&yuv).context("OpenH264 encoding")?;
        if starts {
            self.size = (w, h);
            self.rates_applied = false;
        }
        let keyframe = match bitstream.frame_type() {
            FrameType::Skip | FrameType::Invalid => return Ok(None),
            FrameType::IDR | FrameType::I => true,
            _ => false,
        };
        Ok(Some(EncodedFrame { data: bitstream.to_vec(), keyframe, ..Default::default() }))
    }
}

/// The frames come from the other computer, so the C++ decoder gets only what our
/// encoders send. A second SPS while a picture is incomplete makes it read beyond
/// the buffers of the first size: each decoder gets one SPS, and another one starts
/// a new decoder.
pub struct OpenH264Decoder {
    decoder: Decoder,
    /// The SPS this decoder was given; empty before the first.
    sps: Vec<u8>,
    /// The units given to the decoder, rewritten so that both split them alike.
    stream: Vec<u8>,
    frame: YuvFrame,
}

impl OpenH264Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self { decoder: new_decoder()?, sps: Vec::new(), stream: Vec::new(), frame: YuvFrame::default() })
    }

    /// Fills `stream` with the units of a frame, and starts a new decoder if the
    /// frame brings another SPS.
    fn take_units(&mut self, data: &[u8]) -> Result<()> {
        self.stream.clear();
        let mut frame_sps: Option<&[u8]> = None;
        for unit in crate::h264::nal_units(data) {
            match unit[0] & 0x1f {
                // Slices, SEI, PPS, delimiter, ends of sequence and stream, filler.
                1 | 5 | 6 | 8..=12 => {}
                7 => {
                    ensure!(frame_sps.is_none_or(|sps| sps == unit), "H.264 frame with two different SPS");
                    frame_sps = Some(unit);
                }
                // Data partitions and the SVC/MVC extensions (prefix, subset SPS,
                // their slices): a baseline decoder skips them (7.4.1).
                _ => continue,
            }
            self.stream.extend_from_slice(&[0, 0, 0, 1]);
            self.stream.extend_from_slice(unit);
        }
        if let Some(sps) = frame_sps
            && self.sps != sps
        {
            if !self.sps.is_empty() {
                self.decoder = new_decoder()?;
            }
            self.sps = sps.to_vec();
        }
        Ok(())
    }
}

fn new_decoder() -> Result<Decoder> {
    Decoder::with_api_config(OpenH264API::from_source(), DecoderConfig::new())
        .context("OpenH264 decoder initialisation")
}

fn copy_plane(dst: &mut Vec<u8>, src: &[u8], stride: usize, width: usize, height: usize) {
    dst.clear();
    for y in 0..height {
        dst.extend_from_slice(&src[y * stride..][..width]);
    }
}

impl VideoDecoder for OpenH264Decoder {
    fn name(&self) -> &'static str {
        "openh264"
    }

    fn decode(&mut self, data: &[u8]) -> Result<Option<&YuvFrame>> {
        self.take_units(data)?;
        if self.stream.is_empty() {
            return Ok(None);
        }
        let Some(yuv) = self.decoder.decode(&self.stream).context("OpenH264 decoding")? else {
            return Ok(None);
        };
        let (w, h) = yuv.dimensions();
        let (ys, us, vs) = yuv.strides();
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let f = &mut self.frame;
        f.width = w as u32;
        f.height = h as u32;
        copy_plane(&mut f.y, yuv.y(), ys, w, h);
        copy_plane(&mut f.u, yuv.u(), us, cw, ch);
        copy_plane(&mut f.v, yuv.v(), vs, cw, ch);
        Ok(Some(&self.frame))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_round_trip() {
        let (w, h) = (322u32, 180u32);
        let stride = w as usize * 4 + 16;
        let mut data = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = &mut data[y * stride + x * 4..][..4];
                p.copy_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
            }
        }
        let image = BgraImage { width: w, height: h, stride, data: &data };

        let mut enc = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        let mut dec = OpenH264Decoder::new().unwrap();
        let first = enc.encode(&image, true).unwrap().expect("first frame");
        assert!(first.keyframe);

        let frame = dec.decode(&first.data).unwrap().expect("decoded image");
        assert_eq!((frame.width, frame.height), (w, h));
        assert_eq!(frame.y.len(), (w * h) as usize);
        assert_eq!(frame.u.len(), (w / 2 * h / 2) as usize);
    }

    /// The bitrate and the frame rate changed during the session hold, also after a
    /// change of size (which starts the encoder again with those it was made with).
    #[test]
    fn rates_hold_after_a_new_size() {
        let settings = EncoderSettings { bitrate_bps: 8_000_000, max_fps: 60, ltr: false };
        let mut enc = OpenH264Encoder::new(settings).unwrap();
        let data = vec![90u8; 640 * 480 * 4];
        let encode = |enc: &mut OpenH264Encoder, w: u32, h: u32| {
            let image = BgraImage { width: w, height: h, stride: w as usize * 4, data: &data };
            enc.encode(&image, false).unwrap();
        };
        let rates = |enc: &mut OpenH264Encoder| {
            let mut fps = 0f32;
            let mut info =
                openh264_sys2::SBitrateInfo { iLayer: openh264_sys2::SPATIAL_LAYER_ALL, iBitrate: 0 };
            // SAFETY: as in `encode`.
            unsafe {
                let api = enc.encoder.raw_api();
                api.get_option(openh264_sys2::ENCODER_OPTION_FRAME_RATE, (&raw mut fps).cast());
                api.get_option(openh264_sys2::ENCODER_OPTION_BITRATE, (&raw mut info).cast());
            }
            (info.iBitrate, fps)
        };
        encode(&mut enc, 640, 480);
        assert_eq!(rates(&mut enc), (8_000_000, 60.0));
        enc.set_bitrate(1_000_000);
        enc.set_max_fps(30);
        encode(&mut enc, 640, 480);
        assert_eq!(rates(&mut enc), (1_000_000, 30.0));
        encode(&mut enc, 320, 240);
        encode(&mut enc, 320, 240);
        assert_eq!(rates(&mut enc), (1_000_000, 30.0));
    }

    fn picture(width: u32, height: u32, seed: u32) -> Vec<u8> {
        (0..width * height * 4)
            .map(|i| (i.wrapping_mul(2_654_435_761).wrapping_add(seed) >> 24) as u8)
            .collect()
    }

    fn encoded(width: u32, height: u32) -> Vec<u8> {
        let data = picture(width, height, 0);
        let image = BgraImage { width, height, stride: width as usize * 4, data: &data };
        let mut encoder = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        encoder.encode(&image, true).unwrap().expect("first frame").data
    }

    /// The units of `data` with these types.
    fn only(data: &[u8], types: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for unit in crate::h264::nal_units(data).into_iter().filter(|u| types.contains(&(u[0] & 0x1f))) {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(unit);
        }
        out
    }

    /// Found by fuzzing: with a picture still incomplete, the SPS of a larger size
    /// made OpenH264 read beyond the buffers of the smaller one.
    #[test]
    fn another_size_starts_a_new_decoder() {
        let (small, large) = (encoded(64, 64), encoded(640, 480));
        // The first slice cut in half leaves the picture incomplete.
        let cut = {
            let slice = only(&small, &[5]);
            let mut cut = only(&small, &[7, 8]);
            cut.extend_from_slice(&slice[..slice.len() / 2]);
            cut
        };

        let mut decoder = OpenH264Decoder::new().unwrap();
        let mut both = cut.clone();
        both.extend_from_slice(&only(&large, &[7]));
        let error = decoder.decode(&both).err().expect("two sizes in a frame").to_string();
        assert!(error.contains("two different SPS"), "{error}");

        // In separate frames: the new size decodes, and so does the old one again.
        let _ = decoder.decode(&cut);
        let _ = decoder.decode(&only(&large, &[7]));
        let frame = decoder.decode(&large).unwrap().expect("larger picture");
        assert_eq!((frame.width, frame.height), (640, 480));
        let frame = decoder.decode(&small).unwrap().expect("smaller picture");
        assert_eq!((frame.width, frame.height), (64, 64));
    }

    /// The same SPS with every keyframe keeps the decoder and its reference frames.
    #[test]
    fn units_our_encoders_do_not_send_are_skipped() {
        let mut encoder = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        let mut decoder = OpenH264Decoder::new().unwrap();
        for n in 0..6u32 {
            let data = picture(64, 64, n << 26);
            let image = BgraImage { width: 64, height: 64, stride: 64 * 4, data: &data };
            let Some(frame) = encoder.encode(&image, n == 3).unwrap() else { continue };
            // A prefix unit and an SVC slice, as some hardware encoders add.
            let mut stream = vec![0, 0, 1, 0x6e, 0x40, 0x80, 0x07];
            stream.extend_from_slice(&frame.data);
            stream.extend_from_slice(&[0, 0, 1, 0x74, 0x40, 0x80, 0x07, 0xff]);
            assert!(decoder.decode(&stream).unwrap().is_some(), "frame {n}");
            assert!(!decoder.stream.windows(4).any(|w| matches!(w, [0, 0, 1, 0x6e | 0x74])));
        }
        assert!(decoder.decode(&[]).unwrap().is_none());
    }

    /// The `openh264` crate's own size check (0.9.9 `encoder.rs` `reinit`), which
    /// [`SizeLimit::OPENH264`] follows: an update that lifts or changes it fails here.
    #[test]
    fn refuses_beyond_3840() {
        let encode = |w: usize, h: usize| {
            let mut enc =
                Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new()).expect("encoder");
            let yuv = openh264::formats::YUVBuffer::new(w, h);
            enc.encode(&yuv).map(|_| ())
        };
        assert!(encode(3840, 2160).is_ok());
        assert!(encode(2160, 3840).is_ok(), "upright");
        assert!(encode(3842, 2160).is_err());
        assert!(encode(3840, 2162).is_err());
        assert!(encode(4096, 2304).is_err());
        assert!(encode(2162, 3840).is_err());
        for (w, h, fits) in [(3840, 2160, true), (2160, 3840, true), (3842, 2160, false), (3840, 2162, false)]
        {
            assert_eq!(SizeLimit::OPENH264.fits(w, h), fits, "{w}x{h}");
        }

        // The encoder refuses it before converting the picture.
        let data = vec![0u8; 4096 * 4 * 2304];
        let image = BgraImage { width: 4096, height: 2304, stride: 4096 * 4, data: &data };
        let mut ours = OpenH264Encoder::new(EncoderSettings::default()).unwrap();
        let Err(error) = ours.encode(&image, true) else { panic!("4096x2304 accepted") };
        let error = error.to_string();
        assert!(error.contains("3840x2160"), "{error}");
        assert!(ours.y.is_empty(), "converted anyway");
    }
}
