//! Video received from the agent: on its stream or as datagrams with error correction,
//! decoded on a thread of its own (also writing the recordings), and the pointer shapes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_proto::v1::VideoFrame;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tracing::{info, warn};
use winit::event_loop::EventLoopProxy;

use super::{DecodedFrame, FrameSlot, NetEvent};

/// Losses of the video as datagrams since the last feedback.
#[derive(Default)]
pub(super) struct VideoLoss {
    pub(super) shards: AtomicU64,
    pub(super) shards_lost: AtomicU64,
    pub(super) frames_lost: AtomicU64,
}

impl VideoLoss {
    pub(super) fn fill(&self, feedback: &mut nuvira_proto::v1::Feedback) {
        let take = |n: &AtomicU64| Some(n.swap(0, Ordering::Relaxed).min(u32::MAX as u64) as u32);
        feedback.shards = take(&self.shards);
        feedback.shards_lost = take(&self.shards_lost);
        feedback.frames_lost = take(&self.frames_lost);
    }
}

/// Frames waiting for the decoder at most: with more the network is not read, and
/// the agent sends less.
const DECODE_QUEUE: usize = 4;

/// A frame for the decoding thread, when it arrived, and its place in the queue
/// (free again when dropped).
pub(super) type Received = (VideoFrame, u64, OwnedSemaphorePermit);

/// The way from the network to the decoding thread.
pub(super) struct ToDecoder {
    frames: std::sync::mpsc::Sender<Received>,
    room: Arc<Semaphore>,
}

impl ToDecoder {
    pub(super) fn new() -> (Self, std::sync::mpsc::Receiver<Received>) {
        let (frames, rx) = std::sync::mpsc::channel();
        (Self { frames, room: Arc::new(Semaphore::new(DECODE_QUEUE)) }, rx)
    }

    /// Hands a frame received to decoding; `false` when decoding ended. With a slow
    /// decoder it waits for room without holding the task, which also carries the
    /// keyboard, the mouse and the control messages. With the statistics log on, also
    /// counts the frame and that wait.
    pub(super) async fn send(
        &self,
        frame: VideoFrame,
        stats: Option<&crate::session_stats::ViewerStats>,
    ) -> bool {
        let received_us = nuvira_proto::now_us();
        let t = Instant::now();
        if let Some(s) = stats {
            s.frames_received.fetch_add(1, Ordering::Relaxed);
            s.bytes_received.fetch_add(frame.data.len() as u64, Ordering::Relaxed);
        }
        let Ok(place) = self.room.clone().acquire_owned().await else { return false };
        if let Some(s) = stats {
            s.decode_queue_wait_us.fetch_add(t.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
        self.frames.send((frame, received_us, place)).is_ok()
    }
}

/// Video as QUIC datagrams with error correction (`nuvira_transport::fec`, prototype):
/// frames go to decoding as they are rebuilt. After a lost frame the next ones cannot
/// be decoded: they are dropped until a keyframe, asked for at most once a second.
pub(super) async fn receive_datagram_video(
    conn: &nuvira_transport::Connection,
    frames: &ToDecoder,
    request_keyframe: &mpsc::UnboundedSender<()>,
    loss: &VideoLoss,
    audio: Option<(&super::audio::LatePlayer, &crate::recorder::AudioTap)>,
    stats: Option<&crate::session_stats::ViewerStats>,
) -> Result<()> {
    use prost::Message;
    let mut rx = nuvira_transport::fec::Receiver::default();
    let mut last = 0u64;
    let mut waiting_key = false;
    let mut asked: Option<Instant> = None;
    info!("receiving the video as datagrams");
    loop {
        let packet = match conn.read_datagram().await {
            Ok(p) => {
                tracing::trace!(bytes = p.len(), "video datagram");
                p
            }
            Err(e) => return super::datagrams_ended(e),
        };
        if nuvira_audio::packet::is_audio(&packet) {
            if let Some((player, tap)) = audio
                && let Some(player) = player.get()
                && let Ok((seq, data)) = nuvira_audio::packet::decode(&packet)
            {
                player.push(seq, data);
                tap.push(seq, data);
            }
            continue;
        }
        let pushed = rx.push(&packet);
        let (shards, lost) = rx.take_loss();
        loss.shards.fetch_add(shards, Ordering::Relaxed);
        loss.shards_lost.fetch_add(lost, Ordering::Relaxed);
        if let Some(s) = stats {
            s.shards.fetch_add(shards, Ordering::Relaxed);
            s.shards_lost.fetch_add(lost, Ordering::Relaxed);
            s.frames_rebuilt.fetch_add(rx.take_rebuilt(), Ordering::Relaxed);
        }
        let (seq, bytes) = match pushed {
            Ok(Some(done)) => done,
            Ok(None) => continue,
            Err(e) => {
                tracing::debug!("video datagram dropped: {e:#}");
                continue;
            }
        };
        let frame = VideoFrame::decode(bytes.as_slice()).context("video frame")?;
        if seq != last.wrapping_add(1) {
            tracing::debug!(lost = seq - last - 1, "video frames lost");
            loss.frames_lost.fetch_add(seq - last - 1, Ordering::Relaxed);
            if let Some(s) = stats {
                s.frames_lost.fetch_add(seq - last - 1, Ordering::Relaxed);
            }
            waiting_key = true;
        }
        last = seq;
        if waiting_key {
            if frame.keyframe {
                waiting_key = false;
                asked = None;
            } else {
                if asked.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
                    asked = Some(Instant::now());
                    let _ = request_keyframe.send(());
                }
                continue;
            }
        }
        if !frames.send(frame, stats).await {
            return Ok(());
        }
    }
}

pub(super) fn decode_loop(
    frames: std::sync::mpsc::Receiver<Received>,
    proxy: EventLoopProxy<NetEvent>,
    slot: Arc<FrameSlot>,
    request_keyframe: mpsc::UnboundedSender<()>,
    recording: &crate::recorder::Switch,
    audio: Option<Arc<crate::recorder::AudioTap>>,
    stats: Option<Arc<crate::session_stats::ViewerStats>>,
) {
    let mut decoder = match nuvira_codec::best_decoder() {
        Ok(d) => d,
        Err(e) => {
            let _ = proxy.send_event(NetEvent::Disconnected {
                reason: format!("decoder not available: {e:#}"),
                retry: false,
                lost: false,
                reset: false,
            });
            return;
        }
    };
    info!("decoder: {}", decoder.name());
    if let Some(s) = &stats {
        s.decoder(decoder.name());
    }
    let mut waiting_key = false;
    // The recording being written, with its number (see recorder::Switch).
    let mut recorder: Option<(u64, crate::recorder::Recorder)> = None;
    let close = |recorder: Option<(u64, crate::recorder::Recorder)>, error: Option<String>| {
        if let Some((n, mut r)) = recorder {
            // The events of the last moment.
            for event in crate::events::take() {
                let _ = r.event(event.at_us, &event.json, &event.text);
            }
            if r.has_files() {
                recording.set_written(n);
            }
            // Also with an error: the files written until then are there.
            let closing = r.close_part().err().map(|e| format!("{e:#}"));
            let (files, error) = (r.into_files(), error.or(closing));
            let _ = proxy.send_event(NetEvent::RecordingSaved { files, error });
        }
    };
    loop {
        // Also without frames (still screen), so that a stop closes the file at once.
        let next = frames.recv_timeout(Duration::from_millis(200));
        let wanted = recording.wanted();
        if recorder.as_ref().map(|r| r.0) != wanted.as_ref().map(|w| w.0) {
            close(recorder.take(), None);
            if let Some((n, dir, stem)) = wanted {
                // The same recording after a reconnection: its next file says why.
                let continued = recording.written(n);
                let r = crate::recorder::Recorder::with_events(
                    dir,
                    stem,
                    recording.upload(),
                    audio.is_some(),
                    continued,
                );
                recorder = Some((n, r));
                // It starts at a keyframe.
                let _ = request_keyframe.send(());
            }
            if let Some(tap) = &audio {
                tap.set_on(recorder.is_some());
            }
            crate::events::set_on(recorder.is_some());
        }
        let frame = match next {
            // Its place in the queue is free from here on.
            Ok((frame, received_us, _place)) => Some((frame, received_us)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        };
        if let Some((_, r)) = recorder.as_mut() {
            let mut result = frame.as_ref().map_or(Ok(()), |(f, received_us)| r.push(f, *received_us));
            if let Some(tap) = &audio {
                for (seq, packet, received_us) in tap.take() {
                    if result.is_ok() {
                        result = r.push_audio(seq, &packet, received_us);
                    }
                }
            }
            for event in crate::events::take() {
                if result.is_ok() {
                    result = r.event(event.at_us, &event.json, &event.text);
                }
            }
            if result.is_ok() {
                result = r.tick();
            }
            if let Err(e) = result {
                warn!("recording stopped: {e:#}");
                recording.stop();
                close(recorder.take(), Some(format!("{e:#}")));
                if let Some(tap) = &audio {
                    tap.set_on(false);
                }
                crate::events::set_on(false);
            }
        }
        let Some((frame, received_us)) = frame else { continue };
        // After an error frames are dropped until the next keyframe.
        if waiting_key && !frame.keyframe {
            continue;
        }
        let t = Instant::now();
        tracing::trace!(seq = frame.seq, bytes = frame.data.len(), "frame received");
        match decoder.decode(&frame.data) {
            Ok(Some(yuv)) => {
                waiting_key = false;
                let decoded = DecodedFrame {
                    yuv: yuv.clone(),
                    capture_us: frame.capture_us,
                    encode_us: frame.encode_us,
                    // Older agents: estimated from capture and encoding times.
                    encoded_us: match frame.encoded_us {
                        0 => frame.capture_us.wrapping_add(frame.encode_us as u64),
                        t => t,
                    },
                    received_us,
                    decode_us: t.elapsed().as_micros() as u32,
                    bytes: frame.data.len(),
                };
                if let Some(s) = &stats {
                    s.frames_decoded.fetch_add(1, Ordering::Relaxed);
                    s.decode.record_us(u64::from(decoded.decode_us));
                    s.size(yuv.width, yuv.height);
                }
                if slot.put(Box::new(decoded)) && proxy.send_event(NetEvent::FrameReady).is_err() {
                    break;
                }
            }
            Ok(None) => {}
            Err(e) => {
                warn!("frame {} not decodable: {e:#}; requesting a keyframe", frame.seq);
                // A failing hardware decoder is not trusted again: OpenH264 from the keyframe on.
                if decoder.name() != "openh264" {
                    match nuvira_codec::software_decoder() {
                        Ok(d) => {
                            warn!("hardware decoder dropped: {}", d.name());
                            decoder = d;
                        }
                        Err(e) => warn!("OpenH264 not available: {e:#}"),
                    }
                }
                waiting_key = true;
                let _ = request_keyframe.send(());
            }
        }
    }
    // End of the session: the recording is closed as it is.
    close(recorder.take(), None);
    crate::events::set_on(false);
}

/// A pointer shape sent as PNG (`CursorShape.png`): RGBA pixels of the size
/// announced, or `None`.
pub(super) fn cursor_png(data: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(data));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    if (info.width, info.height) != (width, height) || width > 256 || height > 256 {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut buf).ok()?;
    if frame.color_type != png::ColorType::Rgba || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    buf.truncate(frame.buffer_size());
    Some(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A decoder slower than the network: what else runs in the same task (the
    /// keyboard and the mouse) goes on, and every frame arrives in order.
    #[test]
    fn a_slow_decoder_does_not_hold_the_input() {
        let (to_decoder, frames) = ToDecoder::new();
        let sent = AtomicU64::new(0);
        let decoder = std::thread::spawn(move || {
            let mut seen = Vec::new();
            while let Ok((frame, _, place)) = frames.recv() {
                drop(place);
                std::thread::sleep(Duration::from_millis(100));
                seen.push(frame.seq);
            }
            seen
        });
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let worst = runtime.block_on(async {
            let video = async {
                for seq in 1..=10 {
                    assert!(to_decoder.send(VideoFrame { seq, ..Default::default() }, None).await);
                    sent.store(seq, Ordering::Relaxed);
                }
            };
            let input = async {
                let mut worst = Duration::ZERO;
                loop {
                    let t = Instant::now();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    worst = worst.max(t.elapsed());
                    if sent.load(Ordering::Relaxed) == 10 {
                        return worst;
                    }
                }
            };
            tokio::join!(video, input).1
        });
        assert!(worst < Duration::from_millis(80), "the input waited {worst:?}");
        drop(to_decoder);
        assert_eq!(decoder.join().unwrap(), (1..=10).collect::<Vec<_>>());
    }

    #[test]
    fn a_decoder_that_ended_stops_the_video() {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (to_decoder, frames) = ToDecoder::new();
        runtime.block_on(async {
            for _ in 0..DECODE_QUEUE {
                assert!(to_decoder.send(VideoFrame::default(), None).await);
            }
            // Waiting for room when the decoder goes away: told too.
            let waiting = to_decoder.send(VideoFrame::default(), None);
            let end = async { drop(frames) };
            assert!(!tokio::join!(waiting, end).0);
        });
    }
}
