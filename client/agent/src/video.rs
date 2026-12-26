//! The video of a session: capture and encoding of a screen, restarted on another
//! one when the viewer changes it, the messages that describe the screens, and the
//! screens and wallpaper put back at the end.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use anyhow::{Context, Result};
use nuvira_codec::{EncoderPlan, EncoderSettings};
use nuvira_proto::v1::{
    Codec, ControlMessage, DisplayInfo, Displays, Quality, VideoFormat, VideoFrame, control_message::Msg,
};
use nuvira_transport::FramedSend;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::pipeline::{Controls, Pipeline};
use crate::recovery::{Screens, Target};
use crate::{AgentConfig, MIN_BITRATE, control, session_stats, shared};

/// Capture and encoding of a screen, restartable on another one during the session.
pub(crate) struct VideoSource {
    pub(crate) config: AgentConfig,
    /// Copy of the sender: keeps the video channel open while the screen changes.
    pub(crate) frames: mpsc::Sender<VideoFrame>,
    pub(crate) keyframe: Arc<AtomicBool>,
    pub(crate) bitrate: Arc<AtomicU32>,
    pub(crate) fps: Arc<AtomicU32>,
    pub(crate) view: Arc<AtomicU64>,
    pub(crate) stats: Option<Arc<session_stats::AgentStats>>,
    /// The hardware failed more than once in this session: OpenH264 until its end.
    pub(crate) software: AtomicBool,
}

impl VideoSource {
    pub(crate) async fn start(&self, display: Option<usize>) -> Result<(nuvira_capture::Display, Pipeline)> {
        let mut cap_config = self.config.clone();
        cap_config.display = display;
        // The encoder starts from the current bitrate of the adaptive control.
        let settings = EncoderSettings {
            bitrate_bps: self.bitrate.load(Ordering::Relaxed),
            max_fps: self.fps.load(Ordering::Relaxed),
            ..Default::default()
        };
        if self.software.load(Ordering::Relaxed) {
            cap_config.plan = EncoderPlan::Software;
        }
        let plan = cap_config.plan;
        // A new stream must start with a keyframe.
        self.keyframe.store(true, Ordering::Relaxed);
        let (frames, keyframe, bitrate, fps, view, stats) = (
            self.frames.clone(),
            self.keyframe.clone(),
            self.bitrate.clone(),
            self.fps.clone(),
            self.view.clone(),
            self.stats.clone(),
        );
        tokio::task::spawn_blocking(move || {
            Pipeline::start(
                move || cap_config.open_capturer(),
                move |gpu| nuvira_codec::create_encoder(plan, settings, gpu),
                plan == EncoderPlan::HardwareGpu,
                frames,
                Controls { max_fps: fps, keyframe, bitrate, view, stats },
            )
        })
        .await?
        .context("starting capture and encoding")
    }
}

pub(crate) fn video_format(display: &nuvira_capture::Display) -> ControlMessage {
    control(Msg::VideoFormat(VideoFormat {
        codec: Codec::H264 as i32,
        width: display.width,
        height: display.height,
    }))
}

/// List of screens for the viewer (none with the tests' synthetic image).
pub(crate) fn displays_message(config: &AgentConfig, current: &nuvira_capture::Display) -> Option<ControlMessage> {
    if config.synthetic.is_some() {
        return None;
    }
    let list = nuvira_capture::displays().ok()?;
    let all_available = list.len() > 1;
    let displays = list
        .into_iter()
        .map(|d| DisplayInfo {
            index: d.index as u32,
            name: d.name,
            width: d.width,
            height: d.height,
            primary: d.primary,
        })
        .collect();
    Some(control(Msg::Displays(Displays { displays, current: current.index as u32, all_available })))
}

pub(crate) fn screen_rect(display: &nuvira_capture::Display) -> nuvira_input::ScreenRect {
    nuvira_input::ScreenRect {
        left: display.left,
        top: display.top,
        width: display.width,
        height: display.height,
    }
}

/// Bitrate cap (bit/s) and fps for the quality chosen by the viewer.
pub(crate) fn quality_limits(config: &AgentConfig, quality: Quality) -> (u32, u32) {
    let (bps, fps) = (config.bitrate_kbps * 1000, config.fps);
    match quality {
        Quality::Sharp => (bps * 2, fps.min(30)),
        Quality::Fast => ((bps / 2).max(MIN_BITRATE), fps),
        Quality::Balanced | Quality::Unspecified => (bps, fps),
    }
}

/// Sessions, told apart by the screens they change.
pub(crate) static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Puts back the screens a session changed, however it ends.
pub(crate) struct RestoreScreens(pub(crate) u64);

impl Drop for RestoreScreens {
    fn drop(&mut self) {
        nuvira_capture::resolution::restore(self.0, None);
    }
}

pub(crate) fn recover_screens(dir: &std::path::Path) {
    nuvira_capture::resolution::recover(&dir.join("resolution.txt"));
    nuvira_capture::wallpaper::recover(&dir.join(WALLPAPER_STATE));
}

/// What the wallpaper was, while a session keeps it hidden (`SetWallpaper`).
pub(crate) const WALLPAPER_STATE: &str = "wallpaper.txt";

/// Puts the wallpaper back at the end of the session, however it ends.
pub(crate) struct RestoreWallpaper(pub(crate) Option<PathBuf>);

impl Drop for RestoreWallpaper {
    fn drop(&mut self) {
        if let Some(state) = &self.0 {
            nuvira_capture::wallpaper::restore(state);
        }
    }
}

/// What a change of the screen shown touches: the capture, the first viewer, the
/// guests and the input.
pub(crate) struct Showing<'a> {
    pub(crate) source: &'a VideoSource,
    /// Capture in progress.
    pub(crate) pipeline: &'a std::sync::Mutex<Option<Pipeline>>,
    pub(crate) shared: Option<&'a shared::Shared>,
    /// Where the input goes.
    pub(crate) screen_tx: tokio::sync::watch::Sender<nuvira_input::ScreenRect>,
    /// The monitors, followed while the session goes on.
    pub(crate) screens: std::sync::Mutex<Screens>,
}

/// The monitors and their places now (`None` with the tests' synthetic image).
pub(crate) async fn layout(config: &AgentConfig) -> Option<Vec<nuvira_capture::Display>> {
    match config.synthetic {
        Some(_) => None,
        None => tokio::task::spawn_blocking(nuvira_capture::layout).await.ok().flatten(),
    }
}

impl Showing<'_> {
    /// Shows screen `index` (`fallback` if it cannot be opened) from now on, also
    /// the same one at another resolution, and tells the viewers.
    pub(crate) async fn change(
        &self,
        ctrl_tx: &mut FramedSend,
        index: usize,
        fallback: usize,
    ) -> Result<nuvira_capture::Display> {
        let layout = layout(&self.source.config).await;
        let display = reopen(self.source, self.pipeline, index, fallback).await?;
        self.screens().opened(Instant::now(), layout, true);
        self.tell(ctrl_tx, &display).await?;
        Ok(display)
    }

    pub(crate) fn screens(&self) -> std::sync::MutexGuard<'_, Screens> {
        self.screens.lock().expect("screens")
    }

    /// Checks the monitors while `shown` is on the viewer: when it went away, moved
    /// or changed size, or its capture stopped or is not open, the screen to show is opened and
    /// the viewers told. One that does not open leaves the session going, and is
    /// tried again at a later check. Only a viewer that cannot be told is an error.
    pub(crate) async fn follow(
        &self,
        ctrl_tx: &mut FramedSend,
        shown: &nuvira_capture::Display,
    ) -> Result<Option<nuvira_capture::Display>> {
        // The secure desktop, for an agent that may not open it: DXGI would refuse and
        // the capture stay on GDI afterwards. Looked at again when it is over.
        #[cfg(windows)]
        if nuvira_capture::desktop::input_desktop_name().is_none() {
            return Ok(None);
        }
        let now = layout(&self.source.config).await;
        let (closed, stopped) = {
            let pipeline = self.pipeline.lock().expect("pipeline");
            (pipeline.is_none(), pipeline.as_ref().is_some_and(|p| p.failed()))
        };
        let step = self.screens().step(Instant::now(), shown, now.clone(), closed || stopped);
        let step = match step {
            None if self.better_now(shown).await => Some(Target::of(shown)),
            step => step,
        };
        let Some(target) = step else { return Ok(None) };
        if (closed || stopped)
            && self.screens().software(Instant::now(), stopped)
            && !self.source.software.swap(true, Ordering::Relaxed)
        {
            warn!("capture or encoder failed again: software encoding until the end of the session");
        }
        let list = tokio::task::spawn_blocking(nuvira_capture::displays).await?.unwrap_or_default();
        let index = target.index(&list).unwrap_or(shown.index);
        let fallback = Target::Primary.index(&list).unwrap_or(index);
        info!(shown = shown.name, ?target, index, stopped, "the screens or the capture changed: opening the one to show");
        match reopen(self.source, self.pipeline, index, fallback).await {
            Ok(display) => {
                self.screens().opened(Instant::now(), now, true);
                self.tell(ctrl_tx, &display).await?;
                Ok(Some(display))
            }
            Err(e) => {
                if !closed {
                    warn!("no screen could be opened, trying again: {e:#}");
                }
                self.screens().opened(Instant::now(), now, false);
                Ok(None)
            }
        }
    }

    /// Whether the screen shown, captured with GDI because DXGI refused it, would be
    /// captured with DXGI if it was opened again: a session that starts with the
    /// display off stayed on the slower capture until its end.
    #[cfg(windows)]
    async fn better_now(&self, shown: &nuvira_capture::Display) -> bool {
        let second_best = self.pipeline.lock().expect("pipeline").as_ref().is_some_and(|p| p.second_best());
        if !self.screens().better_due(Instant::now(), second_best) {
            return false;
        }
        let index = shown.index;
        tokio::task::spawn_blocking(move || nuvira_capture::best_works(index)).await.unwrap_or(false)
    }

    #[cfg(not(windows))]
    async fn better_now(&self, _: &nuvira_capture::Display) -> bool {
        false
    }

    /// Tells the viewers which screen they see, and the input where it goes.
    async fn tell(&self, ctrl_tx: &mut FramedSend, display: &nuvira_capture::Display) -> Result<()> {
        ctrl_tx.send(&video_format(display)).await?;
        if let Some(shared) = self.shared {
            shared.set_display(display);
        }
        if let Some(msg) = displays_message(&self.source.config, display) {
            ctrl_tx.send(&msg).await?;
        }
        let _ = self.screen_tx.send(screen_rect(display));
        Ok(())
    }
}

/// Stops the capture and opens screen `index` (`fallback` if it cannot be opened):
/// after a change of screen or of its resolution.
async fn reopen(
    source: &VideoSource,
    pipeline: &std::sync::Mutex<Option<Pipeline>>,
    index: usize,
    fallback: usize,
) -> Result<nuvira_capture::Display> {
    // First the current capture is stopped, then the new one is opened.
    let old = pipeline.lock().expect("pipeline").take();
    let _ = tokio::task::spawn_blocking(move || drop(old)).await;
    let (display, started) = match source.start(Some(index)).await {
        Ok(started) => started,
        Err(e) if index != fallback => {
            warn!("screen {index} not available: {e:#}; staying on the previous one");
            source.start(Some(fallback)).await?
        }
        Err(e) => return Err(e),
    };
    *pipeline.lock().expect("pipeline") = Some(started);
    Ok(display)
}
