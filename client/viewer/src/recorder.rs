//! Recording of a session: the H.264 frames received from the agent go into MP4
//! files (see `mp4.rs`) as they are, without encoding them again.
//!
//! A recording starts at a keyframe. When the remote resolution changes (another
//! screen, all the screens, a remote resolution change) the file is closed and the
//! next part starts, "name (2).mp4" and so on: MP4 players do not cope well with a
//! track whose picture size changes. Frames lost on the way (datagrams) break the
//! stream until the next keyframe: they are skipped, and the picture stays still.
//!
//! The remote computer's sound, when the session has it, goes into a second track.
//! Its packets carry no time of their own (and silence is not sent): each is placed
//! by when it arrived here, moved to the agent's clock with the difference measured
//! on the video frames, and packets that follow one another stay 20 ms apart.
//!
//! What happens in the session (files, chat, clipboard...: `events.rs`) goes into a
//! third track, placed the same way: an event seen here at our time `v` is put at
//! `v - offset` on the agent's clock, the picture that was on the screen here at that
//! moment.
//!
//! Both clocks can be corrected during a recording (time synchronisation, a person):
//! [`Clock`] sees it and keeps the times of the file going on as before.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use nuvira_proto::v1::VideoFrame;
use tracing::{info, warn};

use crate::mp4::{Mp4Writer, NAL_PPS, NAL_SPS, nal_type, nal_units, parse_sps};

/// Events in a part at most; one more says that the next ones were dropped.
pub const MAX_EVENTS: u32 = 10_000;

/// The latest time taken from the other side (µs, about the year 4250): with it,
/// no sum overflows.
const MAX_US: u64 = 1 << 56;
/// Clocks that part by more than this (µs) were corrected (or a frame was late).
const CLOCK_JUMP: i64 = 2_000_000;
/// Frames late by more than [`CLOCK_JUMP`] for this long (µs): not the network, the
/// agent's clock was put back.
const LATE_FOR: i64 = 5_000_000;

/// The agent's capture times and our arrival times on one line that only goes
/// forward, whichever of the two clocks is corrected meanwhile.
#[derive(Default)]
struct Clock {
    /// Added to the capture times (µs): the corrections of the agent's clock undone.
    agent: i64,
    /// Added to the arrival times (µs): those of ours undone.
    ours: i64,
    /// Arrival here minus the capture time of the video frames (µs): the lowest
    /// seen, slowly let up so that the two clocks drifting apart are followed.
    offset: Option<i64>,
    /// The last time given for a frame.
    last: i64,
    /// The arrival of the first of the frames late by more than [`CLOCK_JUMP`].
    late_since: Option<i64>,
    /// Our clock minus a steady one, when last looked at (µs).
    skew: Option<i64>,
}

impl Clock {
    /// Looks at our own clock: `wall_us` is it, `steady_us` one nobody corrects.
    fn look(&mut self, wall_us: u64, steady_us: u64) {
        let skew = wall_us as i64 - steady_us as i64;
        if let Some(old) = self.skew.replace(skew)
            && (skew - old).abs() > CLOCK_JUMP
        {
            info!(
                seconds = (skew - old) / 1_000_000,
                "this computer's clock was changed during the recording"
            );
            self.ours -= skew - old;
        }
    }

    /// The time (µs) of a frame captured at `capture_us` and received here at
    /// `received_us`: its capture time, until the agent's clock is corrected.
    fn frame(&mut self, capture_us: u64, received_us: u64) -> u64 {
        // The other side can send any number.
        let capture = capture_us.min(MAX_US) as i64;
        let received = received_us as i64 + self.ours;
        let mut time = capture + self.agent;
        let offset = received - time;
        let usual = *self.offset.get_or_insert(offset);
        let late = offset > usual + CLOCK_JUMP;
        if !late {
            self.late_since = None;
        }
        // Put forward: no frame arrives before it was captured. Put back: the
        // capture times go back, or (after a still screen) stay behind.
        let forward = offset < usual - CLOCK_JUMP;
        let back = late
            && (time < self.last - CLOCK_JUMP / 2
                || received - *self.late_since.get_or_insert(received) >= LATE_FOR);
        if forward || back {
            let kept = (received - usual).max(self.last);
            info!(seconds = (time - kept) / 1_000_000, "the remote clock was changed during the recording");
            time = kept;
            self.agent = time - capture;
            self.late_since = None;
        } else if !late {
            self.offset = Some(if offset < usual { offset } else { usual + (offset - usual) / 1000 });
        }
        let time = time.max(0);
        self.last = self.last.max(time);
        time as u64
    }

    /// The time (µs) of something that arrived or happened here at `at_us`: that of
    /// the picture shown here at that moment. `None` before the first frame.
    fn here(&self, at_us: u64) -> Option<i64> {
        self.offset.map(|offset| at_us as i64 + self.ours - offset)
    }
}

struct Part {
    writer: Mp4Writer<BufWriter<File>>,
    /// Events written in it (`more` included).
    events: u32,
    path: PathBuf,
    size: (u32, u32),
    /// Time ([`Clock`], µs) of the first frame.
    start_us: u64,
    /// Time (µs) of the last frame written, and when it arrived here: the
    /// last picture lasts until the file is closed.
    last_us: u64,
    last_at: std::time::Instant,
}

pub struct Recorder {
    /// NuviraHub Pro: every closed file is sent to the server.
    upload: Option<crate::upload::Target>,
    /// An Opus packet of silence when the session has sound: the files get a sound track.
    silence: Option<Vec<u8>>,
    clock: Clock,
    /// When the recorder was made: the steady clock of [`Clock::look`].
    made_at: std::time::Instant,
    /// The last audio packet written.
    audio_seq: Option<u32>,
    dir: PathBuf,
    stem: String,
    part: Option<Part>,
    parts: u32,
    last_seq: Option<u64>,
    waiting_key: bool,
    /// Files written, closed ones included.
    files: Vec<PathBuf>,
    /// The recording goes on from another connection (after a restart): its first
    /// part is not the first one either (it starts with a `screen` event).
    continued: bool,
    /// Events of the first part while it may still be dropped (see `on_keyframe`):
    /// they go into the part that replaces it.
    early: Vec<(u64, String, String)>,
    /// Events seen before the first frame of the recording (a file sent as the
    /// session starts, while the keyframe asked for is on its way): they go at the
    /// start of the first part.
    pending: Vec<(u64, String, String)>,
}

impl Recorder {
    /// Files go in `dir` (created if missing), named after `stem`; with `audio` they
    /// have a sound track.
    #[cfg(test)]
    pub fn new(dir: PathBuf, stem: String, upload: Option<crate::upload::Target>, audio: bool) -> Self {
        Self::with_events(dir, stem, upload, audio, false)
    }

    /// As [`new`](Self::new); `continued`: the recording goes on after a reconnection.
    pub fn with_events(
        dir: PathBuf,
        stem: String,
        upload: Option<crate::upload::Target>,
        audio: bool,
        continued: bool,
    ) -> Self {
        let silence = audio
            .then(|| silence_packet().inspect_err(|e| warn!("recording without sound: {e:#}")).ok())
            .flatten();
        Self {
            upload,
            silence,
            clock: Clock::default(),
            made_at: std::time::Instant::now(),
            audio_seq: None,
            dir,
            stem,
            part: None,
            parts: 0,
            last_seq: None,
            waiting_key: true,
            files: Vec::new(),
            continued,
            early: Vec::new(),
            pending: Vec::new(),
        }
    }

    /// Adds an event seen here at `viewer_us` (our clock, Unix µs): `json` for the
    /// file, `text` for people. Before the first keyframe it waits and goes at the
    /// start of the first part; after [`MAX_EVENTS`] in a part, one `more` and then
    /// nothing.
    pub fn event(&mut self, viewer_us: u64, json: &str, text: &str) -> Result<()> {
        self.look_at_our_clock();
        let (Some(at), Some(part)) = (self.clock.here(viewer_us), self.part.as_mut()) else {
            if self.pending.len() <= MAX_EVENTS as usize {
                self.pending.push((viewer_us, json.to_string(), text.to_string()));
            }
            return Ok(());
        };
        // Never far ahead of now (a clock corrected meanwhile): the next events
        // would all have to follow it.
        let at = at.min(part.now_us() as i64 + CLOCK_JUMP);
        let ms = (at - part.start_us as i64).max(0) as u64 / 1000;
        if self.parts == 1 && part.lasted_us() < FIRST_MOMENT_US {
            self.early.push((viewer_us, json.to_string(), text.to_string()));
        }
        part.event(ms, json, text)
    }

    /// Lets the events track go on with the time (a cue ends after 4 s, what is
    /// decided is written within a second), also while the picture is still, and
    /// writes that picture.
    pub fn tick(&mut self) -> Result<()> {
        self.look_at_our_clock();
        let Some(part) = self.part.as_mut() else { return Ok(()) };
        let lasted = part.lasted_us();
        if !self.early.is_empty() && (self.parts != 1 || lasted >= FIRST_MOMENT_US) {
            self.early.clear();
        }
        part.writer.video_tick(lasted * 9 / 100)?;
        part.writer.text_tick(lasted / 1000)
    }

    fn look_at_our_clock(&mut self) {
        self.clock.look(nuvira_proto::now_us(), self.made_at.elapsed().as_micros() as u64);
    }

    /// Adds a frame, received here at `received_us`. Errors (disk full, folder not
    /// writable) end the recording: the caller stops it and says why.
    pub fn push(&mut self, frame: &VideoFrame, received_us: u64) -> Result<()> {
        self.look_at_our_clock();
        let time = self.clock.frame(frame.capture_us, received_us);
        let gap = self.last_seq.is_some_and(|last| frame.seq != last.wrapping_add(1));
        self.last_seq = Some(frame.seq);
        if gap && !frame.keyframe {
            self.waiting_key = true;
        }
        if frame.keyframe {
            self.waiting_key = false;
            self.on_keyframe(frame, time)?;
        }
        if self.waiting_key {
            return Ok(());
        }
        let Some(part) = self.part.as_mut() else { return Ok(()) };
        // 90 kHz ticks from the first frame of the part.
        let ticks = time.saturating_sub(part.start_us) * 9 / 100;
        part.last_us = part.last_us.max(time);
        part.last_at = std::time::Instant::now();
        part.writer.push(&frame.data, ticks, frame.keyframe)
    }

    /// Adds a packet of the remote computer's sound, received here at `received_us`.
    pub fn push_audio(&mut self, seq: u32, packet: &[u8], received_us: u64) -> Result<()> {
        self.look_at_our_clock();
        let (Some(at), Some(part)) = (self.clock.here(received_us), self.part.as_mut()) else {
            return Ok(());
        };
        let Some(next) = part.writer.next_audio_slot() else { return Ok(()) };
        // Late or repeated.
        if self.audio_seq.is_some_and(|s| seq.wrapping_sub(s).wrapping_sub(1) > u32::MAX / 2) {
            return Ok(());
        }
        let follows = self.audio_seq.is_some_and(|s| seq == s.wrapping_add(1));
        self.audio_seq = Some(seq);
        let since = at - part.start_us as i64;
        if since < 0 {
            return Ok(());
        }
        let estimate = since as u64 / 20_000;
        // One packet after the other: the next slot, unless the time says otherwise by
        // more than 200 ms (the sound stopped and started again, the clocks moved).
        // Never far ahead of now: all the slots before it are filled with silence.
        let now = (part.lasted_us() + CLOCK_JUMP as u64) / 20_000;
        let slot = if follows && (estimate.abs_diff(next) <= 10 || estimate > now) {
            next
        } else {
            estimate.min(now).max(next)
        };
        part.writer.push_audio(packet, slot)?;
        Ok(())
    }

    /// A keyframe carries the parameter sets: a new part when the size changed.
    /// `time`: that of the frame ([`Clock::frame`]).
    fn on_keyframe(&mut self, frame: &VideoFrame, time: u64) -> Result<()> {
        let sps = nal_units(&frame.data).find(|n| nal_type(n) == NAL_SPS);
        let pps = nal_units(&frame.data).find(|n| nal_type(n) == NAL_PPS);
        let (Some(sps), Some(pps)) = (sps, pps) else {
            warn!("keyframe without parameter sets: not recorded");
            self.waiting_key = true;
            return Ok(());
        };
        let info = parse_sps(sps)?;
        let size = (info.width, info.height);
        if self.part.as_ref().is_some_and(|p| p.size == size) {
            return Ok(());
        }
        // A recording started during the session begins with the keyframe asked for,
        // still at the reduced size of the window, and the full-size one follows a
        // moment later: that first bit is dropped instead of becoming a file of its own.
        // By the time gone by, not by its frames: a still screen sends only one.
        let first_moment = self.parts == 1
            && self
                .part
                .as_ref()
                .is_some_and(|p| p.lasted_us().max(time.saturating_sub(p.start_us)) < FIRST_MOMENT_US);
        let early = if first_moment { std::mem::take(&mut self.early) } else { Vec::new() };
        if first_moment && let Some(part) = self.part.take() {
            drop(part.writer);
            let _ = std::fs::remove_file(&part.path);
            self.files.retain(|f| *f != part.path);
            self.parts = 0;
            info!("first {}x{} frames dropped: the full size follows", part.size.0, part.size.1);
        }
        self.close_part()?;
        std::fs::create_dir_all(&self.dir).with_context(|| format!("creating {}", self.dir.display()))?;
        self.parts += 1;
        let (path, file) = create_file(&self.dir, &self.stem, self.parts)?;
        let writer = Mp4Writer::create(
            BufWriter::with_capacity(1 << 20, file),
            sps,
            pps,
            self.silence.clone(),
            frame.capture_us.min(MAX_US),
        )?;
        self.audio_seq = None;
        info!(w = size.0, h = size.1, "recording to {}", path.display());
        self.files.push(path.clone());
        let mut part = Part {
            writer,
            events: 0,
            path,
            size,
            start_us: time,
            last_us: time,
            last_at: std::time::Instant::now(),
        };
        // Why this file starts: another screen, a resolution change, a reconnection.
        if self.parts > 1 || self.continued {
            let event = crate::events::screen(size.0, size.1);
            part.event(0, &event.json, &event.text)?;
        }
        self.part = Some(part);
        for (at, json, text) in early.into_iter().chain(std::mem::take(&mut self.pending)) {
            self.event(at, &json, &text)?;
        }
        Ok(())
    }

    /// Closes the file being written, tells the app and sends it to the server. Also
    /// when the closing fails (a full disk): what was written until then plays.
    pub fn close_part(&mut self) -> Result<()> {
        let Some(part) = self.part.take() else { return Ok(()) };
        // The still picture since the last frame counts.
        let end = part.lasted_us() * 9 / 100;
        let Part { mut writer, path, .. } = part;
        let seconds = writer.duration().max(end) / u64::from(crate::mp4::TIMESCALE);
        let result = writer.close(end).with_context(|| format!("closing {}", path.display()));
        let plays = writer.written();
        // Closed before anyone reads it.
        drop(writer);
        match &result {
            Ok(()) => info!(seconds, "recording saved: {}", path.display()),
            Err(e) if plays => warn!("recording saved without its end: {e:#}"),
            Err(_) => {
                // Not even the first picture.
                let _ = std::fs::remove_file(&path);
                self.files.retain(|f| *f != path);
                return result;
            }
        }
        // For the NuviraHub app, which reads the output (also while the window closes).
        out!("@recorded\t{}", path.display());
        if let Some(target) = &self.upload {
            crate::upload::spawn(target, &path);
        }
        result
    }

    /// The files of the recording.
    pub fn into_files(self) -> Vec<PathBuf> {
        self.files
    }

    /// A file was written (closed ones included).
    pub fn has_files(&self) -> bool {
        !self.files.is_empty()
    }

    /// Closes the file being written; returns all the files of the recording.
    #[cfg(test)]
    pub fn finish(mut self) -> Result<Vec<PathBuf>> {
        self.close_part()?;
        Ok(self.files)
    }
}

/// A part shorter than this when the next keyframe has another size is the first
/// moment of a recording started during the session (µs).
const FIRST_MOMENT_US: u64 = 1_500_000;

impl Part {
    /// The time now ([`Clock`], µs): that of the last frame and what has passed since.
    fn now_us(&self) -> u64 {
        self.last_us + self.last_at.elapsed().as_micros() as u64
    }

    /// How long the part has lasted so far (µs).
    fn lasted_us(&self) -> u64 {
        self.now_us().saturating_sub(self.start_us)
    }

    /// An event at `ms` from the start of the part, within the limit.
    fn event(&mut self, ms: u64, json: &str, text: &str) -> Result<()> {
        match self.events {
            n if n < MAX_EVENTS => {
                self.writer.push_cue(ms, json, text)?;
            }
            MAX_EVENTS => {
                let more = crate::events::more();
                self.writer.push_cue(ms, &more.json, &more.text)?;
            }
            _ => return Ok(()),
        }
        self.events += 1;
        Ok(())
    }
}

/// An Opus packet of 20 ms of silence, for the moments without sound.
fn silence_packet() -> Result<Vec<u8>> {
    let mut encoder = nuvira_audio::opus::Encoder::new()?;
    let zeros = vec![0f32; nuvira_audio::FRAME * nuvira_audio::CHANNELS];
    // The first packets of an encoder carry its start; the third is plain silence.
    let mut packet = Vec::new();
    for _ in 0..3 {
        packet = encoder.encode(&zeros)?;
    }
    Ok(packet)
}

/// The sound packets received while a recording runs, taken by the decoding thread
/// (which writes the files): (seq, packet, received at, µs).
#[derive(Default)]
pub struct AudioTap {
    on: AtomicBool,
    packets: Mutex<Vec<(u32, Vec<u8>, u64)>>,
}

impl AudioTap {
    pub fn push(&self, seq: u32, packet: &[u8]) {
        if self.on.load(Ordering::Relaxed) {
            let mut packets = self.packets.lock().expect("audio tap");
            // A few minutes at most, if nobody takes them.
            if packets.len() < 10_000 {
                packets.push((seq, packet.to_vec(), nuvira_proto::now_us()));
            }
        }
    }

    pub fn set_on(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
        if !on {
            self.packets.lock().expect("audio tap").clear();
        }
    }

    pub fn take(&self) -> Vec<(u32, Vec<u8>, u64)> {
        std::mem::take(&mut *self.packets.lock().expect("audio tap"))
    }
}

/// What the window wants recorded, read by the decoding thread (which writes the
/// files): a recording to the folder with the name, or none. Every start has its own
/// number, so that a stop and a new start between two frames are not missed.
#[derive(Default)]
pub struct Switch(
    Mutex<(u64, Option<(PathBuf, String)>)>,
    Mutex<Option<crate::upload::Target>>,
    /// The number of the last recording that wrote a file (see [`Switch::written`]).
    std::sync::atomic::AtomicU64,
);

impl Switch {
    /// Recording `number` wrote a file: after a reconnection it goes on in a new
    /// part that says why (a `screen` event).
    pub fn set_written(&self, number: u64) {
        self.2.store(number, Ordering::Relaxed);
    }

    pub fn written(&self, number: u64) -> bool {
        number != 0 && self.2.load(Ordering::Relaxed) == number
    }

    /// Where the files of the current session go besides the folder (NuviraHub Pro).
    pub fn set_upload(&self, target: Option<crate::upload::Target>) {
        *self.1.lock().expect("recording switch") = target;
    }

    pub fn upload(&self) -> Option<crate::upload::Target> {
        self.1.lock().expect("recording switch").clone()
    }

    pub fn start(&self, dir: PathBuf, stem: String) {
        let mut s = self.0.lock().expect("recording switch");
        s.0 += 1;
        s.1 = Some((dir, stem));
    }

    pub fn stop(&self) {
        self.0.lock().expect("recording switch").1 = None;
    }

    /// The recording wanted now, with its number.
    pub fn wanted(&self) -> Option<(u64, PathBuf, String)> {
        let s = self.0.lock().expect("recording switch");
        s.1.as_ref().map(|(dir, stem)| (s.0, dir.clone(), stem.clone()))
    }
}

/// Creates `stem.mp4`, `stem (2).mp4` for the second part..., never over an existing
/// file, also one that another session creates at the same moment. On Linux and
/// macOS only its owner can read it.
fn create_file(dir: &Path, stem: &str, part: u32) -> Result<(PathBuf, File)> {
    let mut options = File::options();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut n = part;
    loop {
        let path = dir.join(match n {
            1 => format!("{stem}.mp4"),
            n => format!("{stem} ({n}).mp4"),
        });
        match options.open(&path) {
            Ok(file) => return Ok((path, file)),
            // Taken; for a folder with that name Windows may say something else.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists || path.symlink_metadata().is_ok() => {
                n += 1;
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
}

/// The remote computer's name in a file name at most (bytes): with the date and
/// " (2).mp4" within the 143 bytes of an encrypted Linux home folder (255 elsewhere).
const DEVICE_BYTES: usize = 100;

/// File name of a recording: date and time, and the remote computer, e.g.
/// "NuviraHub 2026-11-07 10.15.03 PC-UFFICIO". Characters not allowed in file names
/// are replaced and a long name is cut.
pub fn file_stem(device: &str) -> String {
    let (y, mo, d, h, mi, s) = local_time();
    let device: String = device
        .chars()
        .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
        .take(60)
        .collect();
    let device = &device[..device.floor_char_boundary(DEVICE_BYTES)];
    let device = device.trim().trim_end_matches('.');
    let mut stem = format!("NuviraHub {y:04}-{mo:02}-{d:02} {h:02}.{mi:02}.{s:02}");
    if !device.is_empty() {
        stem.push(' ');
        stem.push_str(device);
    }
    stem
}

/// The user's Videos folder (Movies on macOS) + NuviraHub.
pub fn default_dir() -> PathBuf {
    user_dir(Folder::Videos).join("NuviraHub")
}

/// The user's Pictures folder + NuviraHub: screenshots of the session.
pub fn pictures_dir() -> PathBuf {
    user_dir(Folder::Pictures).join("NuviraHub")
}

#[derive(Clone, Copy)]
enum Folder {
    Videos,
    Pictures,
}

#[cfg(windows)]
fn user_dir(folder: Folder) -> PathBuf {
    use windows::Win32::UI::Shell::{
        FOLDERID_Pictures, FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    let (id, fallback) = match folder {
        Folder::Videos => (&FOLDERID_Videos, "Videos"),
        Folder::Pictures => (&FOLDERID_Pictures, "Pictures"),
    };
    // SAFETY: the returned string is freed with CoTaskMemFree.
    unsafe {
        match SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None) {
            Ok(p) => {
                let path = PathBuf::from(p.to_string().unwrap_or_default());
                windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
                path
            }
            Err(_) => std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_default().join(fallback),
        }
    }
}

#[cfg(target_os = "macos")]
fn user_dir(folder: Folder) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(match folder {
        Folder::Videos => "Movies",
        Folder::Pictures => "Pictures",
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn user_dir(folder: Folder) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let (key, fallback) = match folder {
        Folder::Videos => ("XDG_VIDEOS_DIR=", "Videos"),
        Folder::Pictures => ("XDG_PICTURES_DIR=", "Pictures"),
    };
    // XDG_VIDEOS_DIR="$HOME/Video" in ~/.config/user-dirs.dirs (localised names).
    let config =
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
    std::fs::read_to_string(config.join("user-dirs.dirs"))
        .ok()
        .and_then(|text| {
            text.lines().find_map(|l| {
                let value = l.trim().strip_prefix(key)?.trim_matches('"');
                let path = match value.strip_prefix("$HOME") {
                    Some(rest) => home.join(rest.trim_start_matches('/')),
                    None => PathBuf::from(value),
                };
                (path != home).then_some(path)
            })
        })
        .unwrap_or_else(|| home.join(fallback))
}

/// Year, month, day, hour, minute, second of the local clock.
#[cfg(windows)]
fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

#[cfg(unix)]
fn local_time() -> (u16, u16, u16, u16, u16, u16) {
    let now = unsafe { libc::time(std::ptr::null_mut()) };
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    (
        (tm.tm_year + 1900) as u16,
        (tm.tm_mon + 1) as u16,
        tm.tm_mday as u16,
        tm.tm_hour as u16,
        tm.tm_min as u16,
        tm.tm_sec as u16,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_clock_does_not_fill_the_disk_with_silence() {
        // The other side's clock starts at 0 in the first frame and is the real time
        // from the second on: the sound's slot was billions of packets away, all of
        // them written as silence (fuzzing, 2026-12).
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-clock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        let now = 1_700_000_000_000_000u64;
        let mut video = frames(320, 240, 5, 1, now);
        video[0].capture_us = 0;
        for (i, f) in video.iter().enumerate() {
            rec.push(f, now + i as u64 * 33_333).unwrap();
        }
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            rec.push_audio(1, &[0xf8, 0xff, 0xfe], now + 200_000).unwrap();
            let _ = done.send(rec.finish().unwrap());
        });
        let files = wait.recv_timeout(std::time::Duration::from_secs(20)).expect("an endless silence");
        let data = std::fs::read(&files[0]).unwrap();
        assert!(crate::mp4::parse::samples(&data, 2).len() < 1000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn absurd_frame_numbers_and_times_are_recorded() {
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-absurd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        let now = 1_700_000_000_000_000u64;
        let mut video = frames(320, 240, 5, 1, now);
        for (f, (seq, at)) in video.iter_mut().zip([
            (u64::MAX, u64::MAX),
            (0, 1 << 63),
            (1, 0),
            (2, (1 << 63) - 1),
            (3, u64::MAX),
        ]) {
            (f.seq, f.capture_us) = (seq, at);
        }
        for f in &video {
            rec.push(f, now).unwrap();
            rec.event(now, "{}", "x").unwrap();
            rec.tick().unwrap();
        }
        rec.finish().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn frames(w: u32, h: u32, n: usize, first_seq: u64, start_us: u64) -> Vec<VideoFrame> {
        let mut encoder = nuvira_codec::OpenH264Encoder::new(Default::default()).unwrap();
        let mut bgra = vec![90u8; (w * h * 4) as usize];
        (0..n)
            .filter_map(|i| {
                bgra[i * 4..i * 4 + 64].fill((i as u8).wrapping_mul(3));
                let image =
                    nuvira_codec::BgraImage { width: w, height: h, stride: (w * 4) as usize, data: &bgra };
                nuvira_codec::VideoEncoder::encode(&mut encoder, &image, i == 0).unwrap()
            })
            .enumerate()
            .map(|(i, f)| VideoFrame {
                seq: first_seq + i as u64,
                capture_us: start_us + i as u64 * 33_333,
                keyframe: f.keyframe,
                data: f.data,
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn parts_follow_the_resolution() {
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        // It starts at a keyframe: the frames before are skipped.
        let mut first = frames(320, 240, 20, 1, 0);
        first.remove(0);
        // 2 s, then another size.
        let later = frames(320, 240, 60, 100, 1_000_000);
        let other = frames(640, 360, 20, 160, 3_100_000);
        for f in first.iter().chain(&later).chain(&other) {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        // A lost frame (datagrams): nothing until the next keyframe.
        let lost = frames(640, 360, 5, 250, 4_000_000);
        for f in &lost[1..] {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        let again = frames(640, 360, 5, 260, 5_000_000);
        for f in &again {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        let files = rec.finish().unwrap();
        assert_eq!(files, [dir.join("test.mp4"), dir.join("test (2).mp4")]);
        let ticks = |us: u64| us * 9 / 100;
        let wanted: [Vec<u64>; 2] = [
            later.iter().map(|f| ticks(f.capture_us - 1_000_000)).collect(),
            other.iter().chain(&again).map(|f| ticks(f.capture_us - 3_100_000)).collect(),
        ];
        for ((f, wanted), size) in files.iter().zip(wanted).zip([(320, 240), (640, 360)]) {
            let data = std::fs::read(f).unwrap();
            assert!(data.windows(4).any(|w| w == b"mfra"), "{} not closed", f.display());
            let times: Vec<u64> = video(&data).iter().map(|s| s.0).collect();
            assert_eq!(times, wanted, "{}", f.display());
            let sps = data.windows(4).position(|w| w == b"avcC").expect("avcC") + 12;
            let info = parse_sps(&data[sps..sps + usize::from(data[sps - 1])]).unwrap();
            assert_eq!((info.width, info.height), size);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The video samples of a file: start and duration (90 kHz), data.
    fn video(data: &[u8]) -> Vec<(u64, u64, Vec<u8>)> {
        crate::mp4::parse::samples(data, 1)
    }

    /// A folder of its own for a test.
    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// 3 s of video with sound, the remote clock corrected by `step` µs after 1 s:
    /// the file goes on as if nothing happened.
    fn clock_step(name: &str, step: i64) {
        const START: u64 = 1_700_000_000_000_000;
        let dir = test_dir(name);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        let video_in = frames(320, 240, 90, 1, START);
        let mut slot = 0;
        for (i, f) in video_in.iter().enumerate() {
            let received = f.capture_us + 20_000;
            let mut f = f.clone();
            if i >= 30 {
                f.capture_us = f.capture_us.saturating_add_signed(step);
            }
            rec.push(&f, received).unwrap();
            while START + u64::from(slot) * 20_000 <= received - 20_000 {
                rec.push_audio(slot, &[0xf8, 0xff, 0xfe], START + u64::from(slot) * 20_000 + 20_000).unwrap();
                slot += 1;
            }
            rec.tick().unwrap();
        }
        let last = video_in.last().unwrap().capture_us + 20_000;
        rec.event(last, r#"{"k":"end"}"#, "end").unwrap();
        let files = rec.finish().unwrap();
        assert_eq!(files.len(), 1);
        let data = std::fs::read(&files[0]).unwrap();
        let samples = video(&data);
        assert_eq!(samples.len(), 90);
        for (s, f) in samples.iter().zip(&video_in) {
            let wanted = (f.capture_us - START) * 9 / 100;
            assert!(s.0.abs_diff(wanted) <= 900, "a frame at {} instead of {wanted}", s.0);
        }
        let sound = crate::mp4::parse::samples(&data, 2);
        assert!((145..=152).contains(&sound.len()), "{} packets of sound", sound.len());
        let cues = crate::mp4::parse::cues(&data);
        assert!(cues[0].0.abs_diff((last - 20_000 - START) / 1000) <= 10, "the event at {} ms", cues[0].0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_remote_clock_put_forward_leaves_no_hole() {
        clock_step("clock-forward", 60_000_000);
    }

    #[test]
    fn a_remote_clock_put_back_does_not_crush_the_video() {
        clock_step("clock-back", -60_000_000);
    }

    #[test]
    fn the_clock_follows_corrections_not_delays() {
        const S: u64 = 1_000_000;
        // A frame that arrives 3 s late, then the others in time: nothing changes.
        let mut clock = Clock::default();
        assert_eq!(clock.frame(100 * S, 200 * S), 100 * S);
        assert_eq!(clock.frame(101 * S, 204 * S), 101 * S);
        assert_eq!(clock.frame(104 * S, 204 * S), 104 * S);
        assert_eq!(clock.here(205 * S), Some(105 * S as i64));
        // Put back by 5 s while the screen was still for 20 s: seen after a while.
        assert_eq!(clock.frame(119 * S, 224 * S), 119 * S);
        assert_eq!(clock.frame(125 * S, 230 * S), 130 * S);
        assert_eq!(clock.frame(126 * S, 231 * S), 131 * S);
        // Put forward by an hour.
        assert_eq!(clock.frame((127 + 3600) * S, 232 * S), 132 * S);
        // Our own clock put forward by an hour, then back.
        clock.look(232 * S, 32 * S);
        clock.look((233 + 3600) * S, 33 * S);
        assert_eq!(clock.frame((128 + 3600) * S, (233 + 3600) * S), 133 * S);
        assert_eq!(clock.here((234 + 3600) * S), Some(134 * S as i64));
        clock.look(235 * S, 35 * S);
        assert_eq!(clock.frame((130 + 3600) * S, 235 * S), 135 * S);
    }

    #[test]
    fn numbers_without_sense_are_recorded() {
        let dir = test_dir("absurd");
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        let now = 1_700_000_000_000_000u64;
        let mut video = frames(320, 240, 5, 1, now);
        let numbers = [(u64::MAX, u64::MAX), (0, 1 << 63), (1, 0), (2, (1 << 63) - 1), (3, 5)];
        for (f, (seq, at)) in video.iter_mut().zip(numbers) {
            (f.seq, f.capture_us) = (seq, at);
        }
        for (i, f) in video.iter().enumerate() {
            rec.push(f, now).unwrap();
            rec.push_audio(i as u32, &[0xf8, 0xff, 0xfe], now + i as u64 * 1_000_000_000_000).unwrap();
            rec.event(now, "{}", "x").unwrap();
            rec.tick().unwrap();
        }
        let files = rec.finish().unwrap();
        let data = std::fs::read(&files[0]).unwrap();
        assert!(crate::mp4::parse::samples(&data, 2).len() < 1000, "an endless silence");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_that_cannot_be_closed_is_kept_and_told() {
        let dir = test_dir("full");
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        for f in &frames(320, 240, 60, 1, 0) {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        // The disk refuses everything from now on.
        let path = dir.join("test.mp4");
        *rec.part.as_mut().unwrap().writer.output() = BufWriter::new(File::open(&path).unwrap());
        assert!(rec.close_part().is_err());
        assert_eq!(rec.into_files(), [path]);
        // Nothing written: no file to tell.
        let mut rec = Recorder::new(dir.clone(), "none".into(), None, false);
        rec.push(&frames(320, 240, 1, 1, 0)[0], 20_000).unwrap();
        let path = dir.join("none.mp4");
        *rec.part.as_mut().unwrap().writer.output() = BufWriter::new(File::open(&path).unwrap());
        assert!(rec.close_part().is_err());
        assert!(!rec.has_files() && !path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_recordings_never_share_a_file() {
        let dir = test_dir("same");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir(dir.join("test (2).mp4")).unwrap();
        let start = std::sync::Barrier::new(8);
        let mut paths: Vec<PathBuf> = std::thread::scope(|s| {
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        create_file(&dir, "test", 1).unwrap().0
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        paths.sort();
        paths.dedup();
        assert_eq!(paths.len(), 8);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(paths[0].metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_still_first_part_is_kept() {
        // One keyframe, 10 s of still screen, then another screen.
        let dir = test_dir("still");
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        for f in frames(320, 240, 1, 1, 0).iter().chain(&frames(640, 480, 20, 2, 10_000_000)) {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        assert_eq!(rec.finish().unwrap(), [dir.join("test.mp4"), dir.join("test (2).mp4")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_still_keyframe_is_written_within_a_moment() {
        let dir = test_dir("crash");
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        let first = frames(320, 240, 2, 1, 0);
        rec.push(&first[0], 20_000).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        rec.tick().unwrap();
        // As a crash would leave it.
        let file = dir.join("test.mp4");
        assert_eq!(video(&std::fs::read(&file).unwrap()).len(), 1, "the keyframe is not in the file");
        // The picture lasts until the next one, 5 s later.
        let mut next = first[1].clone();
        next.capture_us = 5_000_000;
        rec.push(&next, 5_020_000).unwrap();
        rec.finish().unwrap();
        let samples = video(&std::fs::read(&file).unwrap());
        assert_eq!(samples.iter().map(|s| s.0).collect::<Vec<_>>(), [0, 450_000]);
        assert_eq!(samples[0].1, 450_000);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_long_name_fits_the_file_system() {
        // Linux counts 255 bytes, and " (12).mp4" must still fit.
        for device in ["\u{1F5A5}".repeat(60), "è日本".repeat(30), "a".repeat(200)] {
            let stem = file_stem(&device);
            assert!(stem.len() <= 200, "{} bytes", stem.len());
            assert!(stem.len() > 80, "{stem}");
        }
    }

    #[test]
    fn first_moment_at_another_size_is_dropped() {
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        // 0.3 s at the window's size, then the full size.
        for f in frames(320, 240, 10, 1, 0).iter().chain(&frames(640, 480, 20, 11, 333_330)) {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        assert_eq!(rec.finish().unwrap(), [dir.join("test.mp4")]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sound_goes_into_a_second_track() {
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        // 3 s of video (the agent's clock 5 s behind this one, 30 ms on the way) and
        // a 440 Hz tone, with 0.5 s of silence not sent from 1 s (packets 50 to 74
        // missing) and the arrival a bit irregular.
        let video = frames(320, 240, 90, 1, 1_000_000);
        let mut encoder = nuvira_audio::opus::Encoder::new().unwrap();
        let mut packets = Vec::new();
        for i in 0..150u64 {
            let pcm: Vec<f32> = (0..nuvira_audio::FRAME)
                .flat_map(|n| {
                    let t = (i as usize * nuvira_audio::FRAME + n) as f32 / 48_000.0;
                    let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.3;
                    [v, v]
                })
                .collect();
            let packet = encoder.encode(&pcm).unwrap();
            if !(50..75).contains(&i) {
                packets.push((i, packet));
            }
        }
        let offset = 5_000_000 + 30_000;
        let mut seq = 0u32;
        let mut audio = packets.into_iter().peekable();
        for f in &video {
            rec.push(f, f.capture_us + offset).unwrap();
            while let Some((i, packet)) = audio.next_if(|(i, _)| 1_000_000 + i * 20_000 <= f.capture_us) {
                let jitter = (i % 3) * 7_000;
                rec.push_audio(seq, &packet, 1_000_000 + i * 20_000 + offset + 20_000 + jitter).unwrap();
                seq += 1;
            }
        }
        let files = rec.finish().unwrap();
        assert_eq!(files.len(), 1);
        let data = std::fs::read(&files[0]).unwrap();
        let count = |kind: &[u8]| data.windows(4).filter(|x| *x == kind).count();
        assert_eq!(count(b"trak"), 3);
        assert_eq!(count(b"dOps"), 1);
        let tracks: Vec<u32> = crate::mp4::parse::tracks(&data).iter().map(|t| t.0).collect();
        assert_eq!(tracks, [1, 2, 3]);
        assert_eq!(crate::mp4::parse::samples(&data, 2).len(), 150);
        // The audio fragments: 1 s each.
        assert!(count(b"moof") >= 5, "{} fragments", count(b"moof"));
        if let Some(keep) = std::env::var_os("NUVIRA_KEEP_TEST_MP4") {
            std::fs::copy(&files[0], keep).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn no_sound_no_sound_track() {
        // A session with sound where the remote computer stayed silent: no packet.
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-silent-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, true);
        for f in frames(320, 240, 30, 1, 1_000_000) {
            rec.push(&f, f.capture_us + 30_000).unwrap();
        }
        let files = rec.finish().unwrap();
        let data = std::fs::read(&files[0]).unwrap();
        let tracks: Vec<u32> = crate::mp4::parse::tracks(&data).iter().map(|t| t.0).collect();
        assert_eq!(tracks, [1, 3]);
        assert!(crate::mp4::parse::samples(&data, 2).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stem_is_a_valid_file_name() {
        let stem = file_stem("PC: \"Ufficio\"/2.");
        assert!(stem.starts_with("NuviraHub 20"));
        assert!(stem.ends_with("PC_ _Ufficio__2"), "{stem}");
    }

    #[test]
    fn events_go_into_their_track() {
        use crate::mp4::parse;
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-events-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        // The agent's clock 1 s after ours, 20 ms on the way.
        let start = 5_000_000;
        let first = frames(320, 240, 60, 1, start);
        let ours = |agent_us: u64| agent_us - 1_000_000 + 20_000;
        for (i, f) in first.iter().enumerate() {
            rec.push(f, ours(f.capture_us)).unwrap();
            if i == 10 {
                // Seen here 5 ms after the frame of 333 ms arrived: at 338 ms.
                rec.event(ours(f.capture_us) + 5_000, r#"{"k":"a"}"#, "a").unwrap();
            }
            if i == 30 {
                // Many at once: 10,000 in the part, then one "more", then nothing.
                for n in 0..MAX_EVENTS + 5 {
                    rec.event(ours(f.capture_us), &format!(r#"{{"k":"n","i":{n}}}"#), "n").unwrap();
                }
            }
            rec.tick().unwrap();
        }
        // Another size: a new part, which says why.
        for f in &frames(640, 360, 20, 61, start + 2_100_000) {
            rec.push(f, ours(f.capture_us)).unwrap();
            rec.tick().unwrap();
        }
        let files = rec.finish().unwrap();
        assert_eq!(files.len(), 2);
        let one = std::fs::read(&files[0]).unwrap();
        parse::check_continuous(&one);
        let cues = parse::cues(&one);
        assert_eq!(cues[0].0, 338);
        assert_eq!(cues[0].1, r#"{"k":"a"}"#);
        assert_eq!(cues.len(), MAX_EVENTS as usize + 1);
        // At the same millisecond: one after the other.
        assert_eq!(cues[1].0, 30 * 33_333 / 1000);
        assert_eq!(cues[2].0, cues[1].0 + 1);
        assert_eq!(cues[MAX_EVENTS as usize - 1].1, format!(r#"{{"k":"n","i":{}}}"#, MAX_EVENTS - 2));
        assert_eq!(cues[MAX_EVENTS as usize].1, r#"{"k":"more"}"#);
        let two = std::fs::read(&files[1]).unwrap();
        let cues = parse::cues(&two);
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].0, cues[0].1.as_str()), (0, r#"{"k":"screen","w":640,"h":360}"#));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn events_of_a_dropped_first_moment_go_on() {
        use crate::mp4::parse;
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-early-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        let small = frames(320, 240, 10, 1, 0);
        for (i, f) in small.iter().enumerate() {
            rec.push(f, f.capture_us + 20_000).unwrap();
            if i == 5 {
                rec.event(f.capture_us + 20_000, r#"{"k":"early"}"#, "early").unwrap();
            }
        }
        let full = frames(640, 480, 20, 11, 333_330);
        for (i, f) in full.iter().enumerate() {
            rec.push(f, f.capture_us + 20_000).unwrap();
            if i == 10 {
                rec.event(f.capture_us + 20_000, r#"{"k":"later"}"#, "later").unwrap();
            }
        }
        let files = rec.finish().unwrap();
        assert_eq!(files, [dir.join("test.mp4")]);
        let cues = parse::cues(&std::fs::read(&files[0]).unwrap());
        // The early one before the start of the file: at 0; no "screen" (first file).
        let kinds: Vec<(u64, &str)> = cues.iter().map(|c| (c.0, c.1.as_str())).collect();
        assert_eq!(kinds, [(0, r#"{"k":"early"}"#), (333, r#"{"k":"later"}"#)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn events_before_the_first_frame_wait_for_it() {
        use crate::mp4::parse;
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-before-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::new(dir.clone(), "test".into(), None, false);
        // A file sent as the session starts, before the keyframe asked for arrives.
        rec.event(1_000_000, r#"{"k":"file_out","n":"a.txt"}"#, "a").unwrap();
        rec.tick().unwrap();
        for (i, f) in frames(320, 240, 20, 1, 1_500_000).iter().enumerate() {
            rec.push(f, f.capture_us + 20_000).unwrap();
            if i == 10 {
                rec.event(f.capture_us + 20_000, r#"{"k":"later"}"#, "later").unwrap();
            }
        }
        let files = rec.finish().unwrap();
        let cues = parse::cues(&std::fs::read(&files[0]).unwrap());
        let kinds: Vec<(u64, &str)> = cues.iter().map(|c| (c.0, c.1.as_str())).collect();
        assert_eq!(kinds, [(0, r#"{"k":"file_out","n":"a.txt"}"#), (333, r#"{"k":"later"}"#)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_reconnection_starts_with_screen() {
        use crate::mp4::parse;
        let dir = std::env::temp_dir().join(format!("nuvira-rec-test-again-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut rec = Recorder::with_events(dir.clone(), "test".into(), None, false, true);
        for f in &frames(320, 240, 20, 1, 0) {
            rec.push(f, f.capture_us + 20_000).unwrap();
        }
        let files = rec.finish().unwrap();
        let cues = parse::cues(&std::fs::read(&files[0]).unwrap());
        assert_eq!(cues[0].1, r#"{"k":"screen","w":320,"h":240}"#);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A picture that changes: a bar going across, on a gradient.
    fn moving_frames(w: u32, h: u32, n: usize, first_seq: u64, start_us: u64, fps: u64) -> Vec<VideoFrame> {
        let mut encoder = nuvira_codec::OpenH264Encoder::new(Default::default()).unwrap();
        (0..n)
            .filter_map(|i| {
                let mut bgra = vec![0u8; (w * h * 4) as usize];
                let bar = (i as u32 * 7) % w;
                for y in 0..h {
                    for x in 0..w {
                        let p = ((y * w + x) * 4) as usize;
                        let on = x.abs_diff(bar) < 12;
                        bgra[p] = if on { 255 } else { (x * 255 / w) as u8 };
                        bgra[p + 1] = if on { 255 } else { (y * 255 / h) as u8 };
                        bgra[p + 2] = if on { 255 } else { 90 };
                        bgra[p + 3] = 255;
                    }
                }
                let image =
                    nuvira_codec::BgraImage { width: w, height: h, stride: (w * 4) as usize, data: &bgra };
                let key = (i as u64).is_multiple_of(2 * fps);
                nuvira_codec::VideoEncoder::encode(&mut encoder, &image, key).unwrap()
            })
            .enumerate()
            .map(|(i, f)| VideoFrame {
                seq: first_seq + i as u64,
                capture_us: start_us + i as u64 * 1_000_000 / fps,
                keyframe: f.keyframe,
                data: f.data,
                ..Default::default()
            })
            .collect()
    }

    /// Sample files for playback checks and for the reader of the NuviraHub Pro
    /// server: written into the folder in `NUVIRA_EVENTS_SAMPLES` (nothing without it).
    #[test]
    fn sample_files() {
        use crate::events::{self, Clip, Via};
        use crate::mp4::parse;
        let Some(out) = std::env::var_os("NUVIRA_EVENTS_SAMPLES").map(PathBuf::from) else { return };
        std::fs::create_dir_all(&out).unwrap();
        // The files of an earlier run (the recorder never writes over a file).
        for entry in std::fs::read_dir(&out).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("events-") && (name.ends_with(".mp4") || name.ends_with(".json")) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        // 2026-12-01 10:00:00 UTC on the agent's clock; ours 30 ms later.
        const START: u64 = 1_796_119_200_000_000;
        const OFFSET: u64 = 30_000;
        let fps = 10;

        // Without events, without sound.
        let mut rec = Recorder::new(out.clone(), "events-none".into(), None, false);
        for f in &moving_frames(640, 360, 50, 1, START, fps) {
            rec.push(f, f.capture_us + OFFSET).unwrap();
            rec.tick().unwrap();
        }
        rec.finish().unwrap();

        // A session with sound where the remote computer stayed silent (no packet,
        // no sound track), and one where the sound starts at 5 s (silence before).
        for (name, sound_from) in [("events-silent", None), ("events-late-sound", Some(250u64))] {
            let mut rec = Recorder::new(out.clone(), name.into(), None, true);
            let mut encoder = nuvira_audio::opus::Encoder::new().unwrap();
            let mut seq = 0u32;
            let mut audio_slot = 0u64;
            for (i, f) in moving_frames(640, 360, 100, 1, START, fps).iter().enumerate() {
                rec.push(f, f.capture_us + OFFSET).unwrap();
                if i % 30 == 20 {
                    let on = i % 60 == 20;
                    let json = format!(r#"{{"kind":"privacy","on":{on}}}"#);
                    rec.event(f.capture_us + OFFSET, &json, if on { "Privacy on" } else { "Privacy off" })
                        .unwrap();
                }
                while let Some(from) = sound_from
                    && START + audio_slot * 20_000 <= f.capture_us
                {
                    if audio_slot >= from {
                        let pcm: Vec<f32> = (0..nuvira_audio::FRAME)
                            .flat_map(|n| {
                                let t = (audio_slot as usize * nuvira_audio::FRAME + n) as f32 / 48_000.0;
                                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.2;
                                [v, v]
                            })
                            .collect();
                        let packet = encoder.encode(&pcm).unwrap();
                        rec.push_audio(seq, &packet, START + audio_slot * 20_000 + OFFSET).unwrap();
                        seq += 1;
                    }
                    audio_slot += 1;
                }
                rec.tick().unwrap();
            }
            let files = rec.finish().unwrap();
            let data = std::fs::read(&files[0]).unwrap();
            let tracks: Vec<u32> = parse::tracks(&data).iter().map(|t| t.0).collect();
            let sound = parse::samples(&data, 2).len();
            match sound_from {
                None => assert_eq!((tracks.as_slice(), sound), (&[1, 3][..], 0)),
                Some(_) => assert!(tracks == [1, 2, 3] && sound >= 495, "{tracks:?} {sound}"),
            }
        }

        // Every kind, with sound; then another size (a second file starting with
        // "screen").
        let schedule: Vec<(u64, Box<dyn Fn()>)> = vec![
            (1000, Box::new(|| events::file(true, "Relazione 2026.pdf", Some(1_234_567), Via::Send, None))),
            (2000, Box::new(|| events::file(false, "log.txt", Some(5_000), Via::Manager, None))),
            (
                2500,
                Box::new(|| {
                    events::file(
                        true,
                        "big.iso",
                        Some(4_000_000_000),
                        Via::Manager,
                        Some("@agent.no_space: D:"),
                    )
                }),
            ),
            (3000, Box::new(|| events::file(false, "foto.png", Some(250_000), Via::Clipboard, None))),
            (4000, Box::new(|| events::chat(true, "Ciao, ora controllo la stampante <HP> & co"))),
            (4000, Box::new(|| events::chat(false, "Grazie! 😀"))),
            (5000, Box::new(|| events::clipboard(true, Clip::Text(42)))),
            (5500, Box::new(|| events::clipboard(false, Clip::Image(150_000)))),
            (6000, Box::new(|| events::clipboard(true, Clip::Files(3)))),
            (7000, Box::new(|| events::terminal(true))),
            (8000, Box::new(|| events::tunnel(true, 13389, "192.168.1.20", 3389))),
            (9000, Box::new(|| events::terminal(false))),
            (10000, Box::new(|| events::tunnel(false, 13389, "192.168.1.20", 3389))),
            (11000, Box::new(|| events::permission("clipboard", false))),
            (11500, Box::new(|| events::permission("clipboard", true))),
            (12000, Box::new(|| events::privacy(true))),
            (13000, Box::new(|| events::privacy(false))),
            (14000, Box::new(|| events::lock(true))),
            (15000, Box::new(|| events::lock(false))),
            (16000, Box::new(|| events::guest(true, "Marco"))),
            (17000, Box::new(|| events::guest(false, "Marco"))),
            (17500, Box::new(|| events::process_ended("notepad.exe", 4242))),
            (18000, Box::new(|| events::service("Spooler", "stop", ""))),
            (18500, Box::new(|| events::service("Spooler", "set_start", "disabled"))),
            (19000, Box::new(events::restart)),
        ];
        let _lock = events::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        events::set_on(true);
        let mut expected = Vec::new();
        for (ms, emit) in &schedule {
            emit();
            let mut list = events::take();
            assert_eq!(list.len(), 1, "one event at {ms}");
            let mut e = list.remove(0);
            e.at_us = START + OFFSET + ms * 1000;
            expected.push((*ms, e));
        }
        events::chat(false, "Fatto, la stampante funziona");
        let mut later = events::take().remove(0);
        events::set_on(false);
        drop(_lock);

        let mut rec = Recorder::new(out.clone(), "events-all-kinds".into(), None, true);
        let video = moving_frames(640, 360, 200, 1, START, fps);
        let mut encoder = nuvira_audio::opus::Encoder::new().unwrap();
        let mut seq = 0u32;
        let mut next_event = 0;
        let mut audio_slot = 0u64;
        for f in &video {
            rec.push(f, f.capture_us + OFFSET).unwrap();
            // The sound up to this frame: a tone that changes every second.
            while START + audio_slot * 20_000 <= f.capture_us {
                let hz = 300.0 + (audio_slot / 50) as f32 * 50.0;
                let pcm: Vec<f32> = (0..nuvira_audio::FRAME)
                    .flat_map(|n| {
                        let t = (audio_slot as usize * nuvira_audio::FRAME + n) as f32 / 48_000.0;
                        let v = (t * hz * std::f32::consts::TAU).sin() * 0.2;
                        [v, v]
                    })
                    .collect();
                let packet = encoder.encode(&pcm).unwrap();
                rec.push_audio(seq, &packet, START + audio_slot * 20_000 + OFFSET).unwrap();
                seq += 1;
                audio_slot += 1;
            }
            while let Some((ms, e)) = expected.get(next_event)
                && START + ms * 1000 <= f.capture_us
            {
                rec.event(e.at_us, &e.json, &e.text).unwrap();
                next_event += 1;
            }
            rec.tick().unwrap();
        }
        assert_eq!(next_event, expected.len());
        let start2 = START + 20_000_000;
        later.at_us = start2 + OFFSET + 1_000_000;
        for f in &moving_frames(1280, 720, 40, 201, start2, fps) {
            rec.push(f, f.capture_us + OFFSET).unwrap();
            if f.capture_us == start2 + 1_000_000 {
                rec.event(later.at_us, &later.json, &later.text).unwrap();
            }
            rec.tick().unwrap();
        }
        let files = rec.finish().unwrap();
        assert_eq!(files.len(), 2);

        // What a reader must find, next to each file.
        let one = std::fs::read(&files[0]).unwrap();
        parse::check_continuous(&one);
        let cues = parse::cues(&one);
        let times: Vec<u64> = cues.iter().map(|c| c.0).collect();
        let mut wanted: Vec<u64> = expected.iter().map(|(ms, _)| *ms).collect();
        wanted[5] += 1; // the second at 4000 ms
        assert_eq!(times, wanted);
        let texts: Vec<&str> = expected.iter().map(|(_, e)| e.text.as_str()).collect();
        write_expected(&files[0], START, &cues, &texts);
        let two = std::fs::read(&files[1]).unwrap();
        parse::check_continuous(&two);
        let cues = parse::cues(&two);
        assert_eq!(cues.iter().map(|c| c.0).collect::<Vec<_>>(), [0, 1000]);
        let screen = events::screen(1280, 720).text;
        write_expected(&files[1], start2, &cues, &[&screen, &later.text]);

        // The limit: 10,000 events and "more".
        let mut rec = Recorder::new(out.clone(), "events-limit".into(), None, false);
        for (i, f) in moving_frames(640, 360, 30, 1, START, fps).iter().enumerate() {
            rec.push(f, f.capture_us + OFFSET).unwrap();
            if i == 5 {
                for n in 0..MAX_EVENTS + 10 {
                    let json = format!(r#"{{"k":"chat_in","t":"{n}"}}"#);
                    rec.event(f.capture_us + OFFSET, &json, &n.to_string()).unwrap();
                }
            }
            rec.tick().unwrap();
        }
        let files = rec.finish().unwrap();
        let cues = parse::cues(&std::fs::read(&files[0]).unwrap());
        assert_eq!(cues.len(), MAX_EVENTS as usize + 1);
        assert_eq!(cues[cues.len() - 1].1, r#"{"k":"more"}"#);
    }

    /// `name.json` next to `name.mp4`: the events a reader must find in it.
    fn write_expected(mp4: &Path, start_us: u64, cues: &[(u64, String, String)], texts: &[&str]) {
        assert_eq!(cues.len(), texts.len());
        let list: Vec<serde_json::Value> = cues
            .iter()
            .zip(texts)
            .map(|((at, json, payl), text)| {
                serde_json::json!({
                    "at": at,
                    "json": json,
                    "event": serde_json::from_str::<serde_json::Value>(json).unwrap(),
                    "text": text,
                    "payl": payl,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "file": mp4.file_name().unwrap().to_string_lossy(),
            "creation_time_unix": start_us / 1_000_000,
            "events": list,
        });
        let text = serde_json::to_string_pretty(&doc).unwrap();
        std::fs::write(mp4.with_extension("json"), text + "\n").unwrap();
    }
}
