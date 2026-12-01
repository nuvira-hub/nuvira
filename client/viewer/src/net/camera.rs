//! The remote camera (S5, agents with `Hello.camera`): one bidirectional stream
//! per camera window (`StreamOpen.camera`). The agent asks the person at the
//! computer, answers with a `CameraAnswer` and, when allowed, sends the camera's
//! H.264 pictures as `VideoFrame`s on the same stream (a new `CameraAnswer`
//! before the pictures of another camera); the viewer may write
//! `CameraControl`s (another camera, a keyframe).
//!
//! The pictures are decoded on a thread of their own with OpenH264 (never the
//! screen's decoder: the camera is small, and the software decoder always gives
//! planes in RAM whatever the screen's renderer asked for with
//! `nuvira_codec::set_native_frames`), into the window's own [`FrameSlot`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use nuvira_proto::v1::{
    CameraAnswer, CameraControl, CameraOpen, StreamOpen, VideoFrame, camera_control, stream_open::Kind,
};
use prost::Message;
use tokio::sync::mpsc;
use tracing::{info, warn};
use winit::event_loop::EventLoopProxy;

use super::{CamCmd, DecodedFrame, FrameSlot, NetEvent};

/// Bytes of one message at most: an H.264 picture of a 1280x720 camera is far
/// below this, even a keyframe.
const MAX_MESSAGE: usize = 4 * 1024 * 1024;

/// Serves the camera windows' commands for one connection: a stream for each
/// opening, its controls forwarded, closed when the window closes.
pub(super) async fn serve(
    conn: nuvira_transport::Connection,
    mut commands: mpsc::UnboundedReceiver<CamCmd>,
    proxy: EventLoopProxy<NetEvent>,
) -> Result<()> {
    let mut open = std::collections::HashMap::<u32, mpsc::UnboundedSender<CameraControl>>::new();
    while let Some(cmd) = commands.recv().await {
        match cmd {
            CamCmd::Open { id, device, slot } => {
                let (tx, rx) = mpsc::unbounded_channel();
                open.insert(id, tx);
                let (conn, proxy) = (conn.clone(), proxy.clone());
                tokio::spawn(async move {
                    let error = match run_camera(&conn, id, device, rx, slot, &proxy).await {
                        Ok(()) => String::new(),
                        Err(e) => format!("{e:#}"),
                    };
                    let _ = proxy.send_event(NetEvent::CameraClosed { id, error });
                });
            }
            CamCmd::Control { id, control } => {
                if let Some(tx) = open.get(&id) {
                    let _ = tx.send(control);
                }
            }
            CamCmd::Close { id } => {
                open.remove(&id);
            }
        }
    }
    std::future::pending::<Result<()>>().await
}

/// A message of the camera stream from the agent.
#[derive(Debug, PartialEq)]
pub(crate) enum Incoming {
    Answer(CameraAnswer),
    Frame(VideoFrame),
}

/// What a message of the camera stream is. The stream has no envelope: the
/// first message is always a `CameraAnswer`; after it, a `VideoFrame` is a
/// message that reads as one with picture data (field 5 bytes), and anything
/// else is a `CameraAnswer`. The two do not read as each other: a picture's
/// `data` (5, bytes) is not an answer's `width` (5, number), an answer's
/// `error` / `devices` (2, 3, text) are not a picture's times (numbers), so
/// prost refuses the wrong one; an answer with none of these (ok, no size, no
/// list) reads as a picture without data, hence the check on `data`.
pub(crate) fn classify(bytes: &[u8], first: bool) -> Result<Incoming> {
    if !first
        && let Ok(frame) = VideoFrame::decode(bytes)
        && !frame.data.is_empty()
    {
        return Ok(Incoming::Frame(frame));
    }
    Ok(Incoming::Answer(CameraAnswer::decode(bytes)?))
}

/// Length-delimited messages of a stream as bytes (as `FramedRecv`, without
/// choosing the message type before reading it).
struct RawRecv {
    stream: quinn::RecvStream,
    buf: Vec<u8>,
}

impl RawRecv {
    /// The next message; `None` when the stream ended after a whole message.
    async fn next(&mut self) -> Result<Option<Vec<u8>>> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(message) = split_message(&mut self.buf)? {
                return Ok(Some(message));
            }
            match self.stream.read(&mut chunk).await? {
                Some(n) => self.buf.extend_from_slice(&chunk[..n]),
                None if self.buf.is_empty() => return Ok(None),
                None => bail!("stream ended inside a message"),
            }
        }
    }
}

/// A whole message at the start of `buf` (length as a varint, then the bytes),
/// taken out of it; `None` while more bytes are needed.
fn split_message(buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    let mut peek = &buf[..];
    let len = match prost::encoding::decode_varint(&mut peek) {
        Ok(len) => len,
        Err(_) if buf.len() < 10 => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > MAX_MESSAGE as u64 {
        bail!("camera message too large: {len}");
    }
    let header = buf.len() - peek.len();
    if peek.len() < len as usize {
        return Ok(None);
    }
    let message = buf[header..header + len as usize].to_vec();
    buf.drain(..header + len as usize);
    Ok(Some(message))
}

/// One camera window's stream: opens it with `device`, then the agent's answers
/// go to the window, its pictures to the decoding thread and the window's
/// controls to the agent, until the window closes (`controls` closed: the stream
/// is finished) or the agent closes the stream.
async fn run_camera(
    conn: &nuvira_transport::Connection,
    id: u32,
    device: u32,
    mut controls: mpsc::UnboundedReceiver<CameraControl>,
    slot: Arc<FrameSlot>,
    proxy: &EventLoopProxy<NetEvent>,
) -> Result<()> {
    let (send, recv) = conn.open_bi().await?;
    let mut tx = nuvira_transport::FramedSend::new(send);
    let mut rx = RawRecv { stream: recv, buf: Vec::new() };
    // The agent's defaults (1280x720, 15 fps).
    let open = CameraOpen { device, max_width: 0, max_height: 0, fps: 0 };
    tx.send(&StreamOpen { kind: Some(Kind::Camera(open)) }).await?;
    info!(id, device, "camera asked");
    // Keyframes asked by the decoding thread after an error.
    let (key_tx, mut key_rx) = mpsc::unbounded_channel::<()>();
    let mut frames: Option<std::sync::mpsc::Sender<VideoFrame>> = None;
    let mut first = true;
    loop {
        tokio::select! {
            control = controls.recv() => match control {
                Some(control) => tx.send(&control).await?,
                None => {
                    info!(id, "camera closed by the viewer");
                    let _ = tx.finish();
                    return Ok(());
                }
            },
            Some(()) = key_rx.recv() => {
                tx.send(&CameraControl { kind: Some(camera_control::Kind::Keyframe(true)) }).await?;
            }
            message = rx.next() => {
                let Some(bytes) = message? else {
                    info!(id, "camera stream closed by the agent");
                    return Ok(());
                };
                match classify(&bytes, first)? {
                    Incoming::Answer(answer) => {
                        info!(id, ok = answer.ok, error = answer.error, device = answer.device,
                              w = answer.width, h = answer.height, cameras = answer.devices.len(), "camera answer");
                        let _ = proxy.send_event(NetEvent::CameraAnswer { id, answer });
                    }
                    Incoming::Frame(frame) => {
                        if frames.is_none() {
                            frames = Some(start_decoder(id, slot.clone(), proxy.clone(), key_tx.clone())?);
                        }
                        if let Some(f) = &frames && f.send(frame).is_err() {
                            bail!("camera decoding ended");
                        }
                    }
                }
                first = false;
            }
        }
    }
}

/// The decoding thread of a camera window: OpenH264, the newest picture in
/// `slot` and the window told; after an error pictures are dropped until a
/// keyframe, asked for at most once a second. Ends when the sender is dropped.
fn start_decoder(
    id: u32,
    slot: Arc<FrameSlot>,
    proxy: EventLoopProxy<NetEvent>,
    keyframe: mpsc::UnboundedSender<()>,
) -> Result<std::sync::mpsc::Sender<VideoFrame>> {
    let mut decoder = nuvira_codec::software_decoder()?;
    let (tx, rx) = std::sync::mpsc::channel::<VideoFrame>();
    std::thread::Builder::new().name(format!("camera-{id}")).spawn(move || {
        let mut gate = KeyGate::default();
        while let Ok(frame) = rx.recv() {
            let received_us = nuvira_proto::now_us();
            if !gate.decode(frame.keyframe) {
                continue;
            }
            let t = Instant::now();
            match decoder.decode(&frame.data) {
                Ok(Some(yuv)) => {
                    let decoded = DecodedFrame {
                        yuv: yuv.clone(),
                        capture_us: frame.capture_us,
                        encode_us: frame.encode_us,
                        encoded_us: frame.encoded_us,
                        received_us,
                        decode_us: t.elapsed().as_micros() as u32,
                        bytes: frame.data.len(),
                    };
                    if slot.put(Box::new(decoded)) && proxy.send_event(NetEvent::CameraFrame { id }).is_err()
                    {
                        break;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    warn!(id, "camera picture {} not decodable: {e:#}", frame.seq);
                    if gate.failed(Instant::now()) {
                        let _ = keyframe.send(());
                    }
                }
            }
        }
    })?;
    Ok(tx)
}

/// After a decoding error the pictures wait for a keyframe, asked for at most
/// once a second while they keep coming without one.
#[derive(Default)]
pub(crate) struct KeyGate {
    waiting: bool,
    asked: Option<Instant>,
}

/// How often a keyframe is asked for at most.
const KEY_INTERVAL: Duration = Duration::from_secs(1);

impl KeyGate {
    /// Whether a picture (`keyframe` or not) is to be decoded.
    pub(crate) fn decode(&mut self, keyframe: bool) -> bool {
        if keyframe {
            self.waiting = false;
            self.asked = None;
        }
        !self.waiting
    }

    /// A picture failed at `now`: whether to ask for a keyframe now.
    pub(crate) fn failed(&mut self, now: Instant) -> bool {
        self.waiting = true;
        if self.asked.is_some_and(|t| now.duration_since(t) < KEY_INTERVAL) {
            return false;
        }
        self.asked = Some(now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn framed<M: Message>(m: &M) -> Vec<u8> {
        nuvira_proto::framing::encode(m)
    }

    #[test]
    fn answers_and_pictures_are_told_apart() {
        let refused =
            CameraAnswer { ok: false, error: "@agent.camera_not_accepted".into(), ..Default::default() };
        let ok = CameraAnswer {
            ok: true,
            devices: vec!["Front".into(), "Back".into()],
            device: 1,
            width: 1280,
            height: 720,
            fps: 15,
            ..Default::default()
        };
        // An answer with nothing that a picture could not have either.
        let bare = CameraAnswer { ok: true, device: 2, ..Default::default() };
        let frame = VideoFrame {
            seq: 7,
            capture_us: 1_700_000_000_000_000,
            encode_us: 900,
            keyframe: true,
            data: vec![0, 0, 0, 1, 0x67, 0x42],
            encoded_us: 1_700_000_000_001_000,
        };
        let small = VideoFrame { seq: 1, data: vec![1], ..Default::default() };
        for (answer, first) in
            [(&refused, true), (&ok, true), (&ok, false), (&refused, false), (&bare, false)]
        {
            assert_eq!(classify(&answer.encode_to_vec(), first).unwrap(), Incoming::Answer(answer.clone()));
        }
        assert_eq!(classify(&frame.encode_to_vec(), false).unwrap(), Incoming::Frame(frame.clone()));
        assert_eq!(classify(&small.encode_to_vec(), false).unwrap(), Incoming::Frame(small.clone()));
        // The first message is the answer whatever it looks like.
        assert!(classify(&frame.encode_to_vec(), true).is_err());
    }

    #[test]
    fn messages_are_split_as_they_arrive() {
        let a = CameraAnswer { ok: true, width: 640, height: 480, ..Default::default() };
        let f = VideoFrame { seq: 1, data: vec![9; 300], ..Default::default() };
        let mut all = framed(&a);
        all.extend(framed(&f));
        let mut buf = Vec::new();
        let mut out = Vec::new();
        // One byte at a time.
        for b in all {
            buf.push(b);
            while let Some(m) = split_message(&mut buf).unwrap() {
                out.push(m);
            }
        }
        assert!(buf.is_empty());
        assert_eq!(out.len(), 2);
        assert_eq!(classify(&out[0], true).unwrap(), Incoming::Answer(a));
        assert_eq!(classify(&out[1], false).unwrap(), Incoming::Frame(f));
        // Too large.
        let mut huge = Vec::new();
        prost::encoding::encode_varint(MAX_MESSAGE as u64 + 1, &mut huge);
        assert!(split_message(&mut huge).is_err());
    }

    #[test]
    fn keyframes_after_errors() {
        let mut gate = KeyGate::default();
        let t0 = Instant::now();
        assert!(gate.decode(true));
        assert!(gate.decode(false));
        // An error: a keyframe asked, the next pictures dropped.
        assert!(gate.failed(t0));
        assert!(!gate.decode(false));
        // Another error within a second: not asked again...
        assert!(!gate.failed(t0 + Duration::from_millis(500)));
        // ...after a second it is.
        assert!(gate.failed(t0 + Duration::from_millis(1100)));
        assert!(!gate.decode(false));
        // The keyframe: decoding again, and the next error asks at once.
        assert!(gate.decode(true));
        assert!(gate.decode(false));
        assert!(gate.failed(t0 + Duration::from_millis(1200)));
    }
}
