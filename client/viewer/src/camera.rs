//! The camera window (S5, view only): the remote computer's camera, for agents
//! with `Hello.camera` while `Permissions.camera` is on. Opened from the
//! toolbar; every opening (and every "Try again") asks the person at the
//! computer again, the agent answers on the window's stream (`net::CamCmd`).
//!
//! The window draws the pictures with a [`Renderer`] of its own (wgpu or the
//! CPU, fitted keeping the proportions), decoded by OpenH264 on a thread of
//! their own (`net/camera.rs`). The renderers draw only pictures, so the texts
//! (waiting for the answer, a refusal, the camera's choice) are in a small
//! WebView over the picture (`camera.html`), like the session window's notice:
//! in the middle while there is no picture, a box at the top left with the
//! cameras when there are several, hidden otherwise.
//!
//! What happens is decided by [`Feed`], without windows or network, so that it
//! can be tested: answers, pictures, the choice of the camera, the ends, and the
//! recording's events (`camera_on` / `camera_off`).

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use nuvira_i18n::{t, tf};
use nuvira_proto::v1::{CameraAnswer, CameraControl, camera_control};
use serde_json::json;
use tokio::sync::mpsc::UnboundedSender;
use tracing::{error, info};
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::net::{CamCmd, FrameSlot, NetEvent};
use crate::render::Renderer;

const HTML: &str = include_str!("camera.html");

/// Sizes of the box over the picture (logical pixels).
const WAITING: (f64, f64) = (520.0, 76.0);
const MESSAGE: (f64, f64) = (480.0, 132.0);
const PICKER: (f64, f64) = (320.0, 44.0);
const MARGIN: f64 = 12.0;

/// Why the camera is not shown (any more).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum End {
    /// The agent's answer was no: its error ("@agent.camera_*[: detail]").
    Refused(String),
    /// The agent closed the stream (the person pressed Stop, the camera went away).
    Stopped,
    /// The stream broke (the text of the error).
    Failed(String),
    /// The session no longer allows the camera (switched off there, or the rules).
    NotAllowed,
    /// The session ended.
    SessionEnded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Phase {
    /// No stream: the window is closed.
    Idle,
    /// Asked: the person at the computer is answering.
    Waiting,
    /// Allowed: the pictures of the camera come (or are about to).
    Showing,
    Ended(End),
}

/// What [`Feed`] wants done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Effect {
    /// A new stream asking for camera `device`.
    Open {
        id: u32,
        device: u32,
    },
    Control {
        id: u32,
        control: CameraControl,
    },
    /// The stream closed from here.
    Close {
        id: u32,
    },
    /// Recording's event: the first picture of a camera.
    On {
        name: String,
        width: u32,
        height: u32,
    },
    /// Recording's event: the camera no longer shown, by whom when known.
    Off {
        by: Option<&'static str>,
    },
}

/// The state of the camera window's stream.
#[derive(Debug)]
pub(crate) struct Feed {
    /// The current stream (0: none).
    stream: u32,
    next: u32,
    phase: Phase,
    /// Cameras of the computer, as the agent last said.
    devices: Vec<String>,
    /// The camera shown (or asked for).
    device: u32,
    /// The answer came and its first picture not yet.
    first_pending: bool,
    /// `camera_on` written and `camera_off` not yet.
    on: bool,
}

impl Default for Feed {
    fn default() -> Self {
        Self {
            stream: 0,
            next: 0,
            phase: Phase::Idle,
            devices: Vec::new(),
            device: 0,
            first_pending: false,
            on: false,
        }
    }
}

/// Who stopped the camera, from the agent's refusal: the person there for the
/// refusals that are theirs.
fn refused_by(error: &str) -> Option<&'static str> {
    let key = error.trim_start_matches('@').split(':').next().unwrap_or_default().trim();
    matches!(key, "agent.camera_not_accepted" | "agent.camera_switched_off").then_some("person")
}

impl Feed {
    pub(crate) fn phase(&self) -> &Phase {
        &self.phase
    }

    pub(crate) fn stream(&self) -> u32 {
        self.stream
    }

    pub(crate) fn devices(&self) -> &[String] {
        &self.devices
    }

    pub(crate) fn device(&self) -> u32 {
        self.device
    }

    /// The camera's name shown.
    pub(crate) fn device_name(&self) -> Option<&str> {
        self.devices.get(self.device as usize).map(String::as_str)
    }

    /// The camera no longer shown (if it was).
    fn off(&mut self, by: Option<&'static str>, effects: &mut Vec<Effect>) {
        if std::mem::take(&mut self.on) {
            effects.push(Effect::Off { by });
        }
        self.first_pending = false;
    }

    /// Asks the person (again), for the camera last shown: a new stream.
    pub(crate) fn open(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.stream != 0 {
            effects.push(Effect::Close { id: self.stream });
        }
        self.off(Some("viewer"), &mut effects);
        self.next += 1;
        self.stream = self.next;
        self.phase = Phase::Waiting;
        effects.push(Effect::Open { id: self.stream, device: self.device });
        effects
    }

    /// The agent's answer on stream `id`.
    pub(crate) fn answer(&mut self, id: u32, answer: &CameraAnswer) -> Vec<Effect> {
        let mut effects = Vec::new();
        if id != self.stream || id == 0 {
            return effects;
        }
        if !answer.devices.is_empty() {
            self.devices = answer.devices.clone();
        }
        if answer.ok {
            // Another camera (or the first one): its first picture writes camera_on.
            if self.on && answer.device != self.device {
                self.off(Some("viewer"), &mut effects);
            }
            self.device = answer.device;
            self.phase = Phase::Showing;
            self.first_pending = !self.on;
        } else {
            self.off(refused_by(&answer.error), &mut effects);
            self.phase = Phase::Ended(End::Refused(answer.error.clone()));
        }
        effects
    }

    /// A picture of `width` x `height` on stream `id` is shown.
    pub(crate) fn frame(&mut self, id: u32, width: u32, height: u32) -> Vec<Effect> {
        if id != self.stream || self.phase != Phase::Showing || !self.first_pending {
            return Vec::new();
        }
        self.first_pending = false;
        self.on = true;
        let name = self.device_name().unwrap_or_default().to_string();
        vec![Effect::On { name, width, height }]
    }

    /// The technician chose camera `index` (in the list of the agent).
    pub(crate) fn select(&mut self, index: u32) -> Vec<Effect> {
        if self.phase != Phase::Showing || index as usize >= self.devices.len() || index == self.device {
            return Vec::new();
        }
        let control = CameraControl { kind: Some(camera_control::Kind::Device(index)) };
        vec![Effect::Control { id: self.stream, control }]
    }

    /// The stream `id` ended (`error` when it broke).
    pub(crate) fn closed(&mut self, id: u32, error: &str) -> Vec<Effect> {
        let mut effects = Vec::new();
        if id != self.stream || id == 0 {
            return effects;
        }
        self.stream = 0;
        let clean = error.is_empty();
        self.off(clean.then_some("person"), &mut effects);
        // A refusal stays what it was.
        if !matches!(self.phase, Phase::Ended(_)) {
            self.phase = Phase::Ended(if clean { End::Stopped } else { End::Failed(error.to_string()) });
        }
        effects
    }

    /// The window closed: the stream with it.
    pub(crate) fn close(&mut self) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.stream != 0 {
            effects.push(Effect::Close { id: self.stream });
        }
        self.off(Some("viewer"), &mut effects);
        self.stream = 0;
        self.phase = Phase::Idle;
        effects
    }

    /// The session no longer allows the camera (`Permissions.camera` off): the
    /// agent closes the stream, this one too.
    pub(crate) fn not_allowed(&mut self) -> Vec<Effect> {
        self.end(End::NotAllowed, Some("person"))
    }

    /// The session ended (or connects again).
    pub(crate) fn session_ended(&mut self) -> Vec<Effect> {
        self.end(End::SessionEnded, None)
    }

    fn end(&mut self, why: End, by: Option<&'static str>) -> Vec<Effect> {
        let mut effects = Vec::new();
        if self.phase == Phase::Idle {
            return effects;
        }
        if self.stream != 0 {
            effects.push(Effect::Close { id: self.stream });
            self.stream = 0;
        }
        self.off(by, &mut effects);
        // A refusal said already stays.
        if !matches!(self.phase, Phase::Ended(End::Refused(_))) {
            self.phase = Phase::Ended(why);
        }
        effects
    }
}

struct Ui {
    window: Arc<Window>,
    renderer: Renderer,
    webview: WebView,
    _context: WebContext,
    /// Where the current stream's pictures arrive.
    slot: Arc<FrameSlot>,
}

impl Ui {
    /// The graphics card was lost: another renderer from the next picture on.
    fn recover(&mut self) {
        // As at the opening: the choice of the screen's window stays.
        let native = nuvira_codec::native_frames();
        if self.renderer.recover().is_some() {
            nuvira_codec::set_native_frames(native);
        }
    }
}

/// The camera window and its stream.
#[derive(Default)]
pub struct Camera {
    ui: Option<Ui>,
    feed: Feed,
    /// Towards the network, while connected to an agent that offers the camera.
    link: Option<UnboundedSender<CamCmd>>,
    agent: String,
    /// The agent offers the camera (Hello) and the session allows it (Permissions).
    offered: bool,
    allowed: bool,
}

impl Camera {
    pub fn owns(&self, id: WindowId) -> bool {
        self.ui.as_ref().is_some_and(|ui| ui.window.id() == id)
    }

    /// The toolbar shows the button.
    pub fn available(&self) -> bool {
        self.offered && self.allowed && self.link.is_some()
    }

    pub fn set_agent(&mut self, agent: &str) {
        self.agent = agent.to_string();
        self.title();
    }

    /// Connected: the agent offers the camera or not (`link` towards it). An open
    /// window does not ask again by itself: "Try again" does.
    pub fn connect(&mut self, link: Option<UnboundedSender<CamCmd>>, offered: bool) {
        self.link = link.filter(|_| offered);
        self.offered = offered;
        // Until Permissions says otherwise.
        self.allowed = offered;
        self.push();
    }

    /// The session's links are gone (it ended, or it connects again).
    pub fn disconnect(&mut self) {
        let effects = self.feed.session_ended();
        self.apply(effects);
        self.link = None;
        self.push();
    }

    /// `Permissions.camera` from the agent.
    pub fn set_allowed(&mut self, allowed: bool) {
        if self.allowed && !allowed {
            let effects = self.feed.not_allowed();
            self.apply(effects);
        }
        self.allowed = allowed;
        self.push();
    }

    /// Opens the window and asks for the camera, or brings it to the front.
    pub fn open(
        &mut self,
        event_loop: &ActiveEventLoop,
        proxy: EventLoopProxy<NetEvent>,
        owner: Option<&Window>,
    ) -> Result<()> {
        if let Some(ui) = &self.ui {
            ui.window.focus_window();
            // Refused or stopped: the button asks again.
            if matches!(self.feed.phase(), Phase::Ended(_)) && self.available() {
                self.ask();
            }
            return Ok(());
        }
        if !self.available() {
            return Ok(());
        }
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut attrs = crate::window_attributes()
            .with_title(tf("camera.title", &[("agent", &self.agent)]))
            .with_inner_size(winit::dpi::LogicalSize::new(800.0, 450.0));
        #[cfg(not(windows))]
        let _ = owner;
        #[cfg(windows)]
        {
            let hwnd = owner
                .and_then(|o| winit::raw_window_handle::HasWindowHandle::window_handle(o).ok())
                .and_then(|h| match h.as_raw() {
                    winit::raw_window_handle::RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
                    _ => None,
                });
            if let Some(hwnd) = hwnd {
                use winit::platform::windows::WindowAttributesExtWindows;
                attrs = attrs.with_owner_window(hwnd);
            }
        }
        let window = Arc::new(event_loop.create_window(attrs).context("camera window")?);
        // The renderer of the screen's window chose whether its decoder keeps the
        // pictures on the GPU (process-wide): this one must not change that, its
        // own pictures are always in RAM (OpenH264).
        let native = nuvira_codec::native_frames();
        let made = Renderer::new(window.clone());
        nuvira_codec::set_native_frames(native);
        let (renderer, info) = made.context("camera rendering")?;
        info!("camera window rendering with {info}");
        let data_dir =
            std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("nuvira").join("WebView2"));
        let mut context = WebContext::new(data_dir);
        let webview = crate::toolbar::retry_in_use(|| {
            let proxy = proxy.clone();
            WebViewBuilder::new_with_web_context(&mut context)
                .with_html(HTML)
                .with_background_color((0x1f, 0x25, 0x2b, 0xff))
                .with_bounds(box_bounds(&window, WAITING, false))
                .with_initialization_script(crate::toolbar::init_script())
                .with_ipc_handler(move |request| {
                    let _ = proxy.send_event(NetEvent::CameraPage(request.body().clone()));
                })
                .build_as_child(&window)
        })
        .context("camera WebView")?;
        window.focus_window();
        info!("camera window opened");
        self.ui = Some(Ui { window, renderer, webview, _context: context, slot: Arc::default() });
        self.ask();
        Ok(())
    }

    /// A new stream: the person is asked.
    fn ask(&mut self) {
        let effects = self.feed.open();
        self.apply(effects);
        self.push();
    }

    /// Message of the page.
    pub fn message(&mut self, body: &str) {
        match body {
            "ready" => self.push(),
            "retry" if self.available() => self.ask(),
            "close" => self.window_event(&WindowEvent::CloseRequested),
            _ => {
                if let Some(n) = body.strip_prefix("device:").and_then(|n| n.parse().ok()) {
                    let effects = self.feed.select(n);
                    self.apply(effects);
                }
            }
        }
    }

    pub fn answer(&mut self, id: u32, answer: CameraAnswer) {
        let effects = self.feed.answer(id, &answer);
        self.apply(effects);
        self.push();
    }

    /// A picture of the stream `id` is in its slot.
    pub fn frame(&mut self, id: u32) {
        if id != self.feed.stream() {
            return;
        }
        let Some(ui) = self.ui.as_mut() else { return };
        let Some(frame) = ui.slot.take() else { return };
        ui.renderer.upload(&frame.yuv);
        ui.recover();
        ui.window.request_redraw();
        let effects = self.feed.frame(id, frame.yuv.width, frame.yuv.height);
        self.apply(effects);
    }

    pub fn closed(&mut self, id: u32, error: &str) {
        if id == self.feed.stream() {
            info!(id, error, "camera stream ended");
        }
        let effects = self.feed.closed(id, error);
        self.apply(effects);
        self.push();
    }

    pub fn window_event(&mut self, event: &WindowEvent) {
        let Some(ui) = self.ui.as_mut() else { return };
        match event {
            WindowEvent::CloseRequested => {
                let effects = self.feed.close();
                self.apply(effects);
                self.ui = None;
                info!("camera window closed");
            }
            WindowEvent::Resized(size) => {
                ui.renderer.resize(size.width, size.height);
                ui.renderer.render();
                self.layout();
            }
            WindowEvent::ScaleFactorChanged { .. } => self.layout(),
            WindowEvent::RedrawRequested => {
                ui.renderer.render();
                ui.recover();
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                // 1-9: another camera; Escape closes the window, as in its page.
                if let Key::Character(c) = &event.logical_key
                    && let Some(n) = c.parse::<u32>().ok().filter(|n| (1..=9).contains(n))
                {
                    let effects = self.feed.select(n - 1);
                    self.apply(effects);
                } else if event.logical_key == Key::Named(NamedKey::Escape) {
                    self.window_event(&WindowEvent::CloseRequested);
                }
            }
            _ => {}
        }
    }

    fn apply(&mut self, effects: Vec<Effect>) {
        for effect in effects {
            match effect {
                Effect::Open { id, device } => {
                    // A slot of its own: a late picture of the previous stream does not show.
                    let slot = Arc::new(FrameSlot::default());
                    if let Some(ui) = self.ui.as_mut() {
                        ui.slot = slot.clone();
                    }
                    if let Some(link) = &self.link {
                        info!(id, device, "camera asked");
                        let _ = link.send(CamCmd::Open { id, device, slot });
                    }
                }
                Effect::Control { id, control } => {
                    if let Some(link) = &self.link {
                        let _ = link.send(CamCmd::Control { id, control });
                    }
                }
                Effect::Close { id } => {
                    if let Some(link) = &self.link {
                        let _ = link.send(CamCmd::Close { id });
                    }
                }
                Effect::On { name, width, height } => crate::events::camera_on(&name, width, height),
                Effect::Off { by } => crate::events::camera_off(by),
            }
        }
    }

    fn title(&self) {
        let Some(ui) = &self.ui else { return };
        let title = match (self.feed.phase(), self.feed.device_name()) {
            (Phase::Showing, Some(device)) if !device.is_empty() => {
                tf("camera.title_device", &[("agent", &self.agent), ("device", device)])
            }
            _ => tf("camera.title", &[("agent", &self.agent)]),
        };
        ui.window.set_title(&title);
    }

    /// The page and the window as the state is now.
    fn push(&self) {
        let Some(ui) = &self.ui else { return };
        self.title();
        let state = match self.feed.phase() {
            Phase::Idle => return,
            Phase::Waiting => {
                json!({ "phase": "waiting", "text": tf("camera.waiting", &[("agent", &self.agent)]) })
            }
            Phase::Showing => {
                json!({ "phase": "showing", "devices": self.feed.devices(), "device": self.feed.device() })
            }
            Phase::Ended(end) => {
                json!({ "phase": "message", "text": end_text(end, &self.agent), "retry": self.available() })
            }
        };
        let _ = ui.webview.evaluate_script(&format!("window.cam && cam.state({state})"));
        self.layout();
    }

    /// The box over the picture: in the middle without a picture, the cameras'
    /// choice at the top left when there are several, hidden otherwise.
    fn layout(&self) {
        let Some(ui) = &self.ui else { return };
        let (size, corner, visible) = match self.feed.phase() {
            Phase::Idle => (WAITING, false, false),
            Phase::Waiting => (WAITING, false, true),
            Phase::Ended(_) => (MESSAGE, false, true),
            Phase::Showing => (PICKER, true, self.feed.devices().len() > 1),
        };
        crate::toolbar::place(&ui.webview, box_bounds(&ui.window, size, corner));
        if let Err(e) = ui.webview.set_visible(visible) {
            error!("camera box: {e}");
        }
    }
}

/// The text of an end for the window.
pub(crate) fn end_text(end: &End, agent: &str) -> String {
    match end {
        End::Refused(error) => {
            let text = crate::tools::error_text(error);
            // A key this viewer does not know (a newer agent): said as a refusal.
            match text.starts_with('@') || text.is_empty() {
                true => tf("camera.refused", &[("reason", error)]),
                // The agent's texts are written to follow "access denied: ":
                // shown on their own they start with a capital letter.
                false => sentence(&text),
            }
        }
        End::Stopped => tf("camera.stopped", &[("agent", agent)]),
        End::Failed(reason) => tf("camera.failed", &[("reason", reason)]),
        End::NotAllowed => t("camera.not_allowed"),
        End::SessionEnded => t("camera.session_ended"),
    }
}

/// `text` with its first letter in upper case.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// `size` in the middle of the window, or at its top left (`corner`).
fn box_bounds(window: &Window, size: (f64, f64), corner: bool) -> Rect {
    let inner = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    let w = size.0.min(inner.width - 2.0 * MARGIN).max(0.0);
    let h = size.1.min(inner.height).max(0.0);
    let (x, y) = match corner {
        true => (MARGIN, MARGIN),
        false => (((inner.width - w) / 2.0).round(), ((inner.height - h) / 2.0).round()),
    };
    crate::toolbar::wry_rect(window, x, y, w, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(devices: &[&str], device: u32) -> CameraAnswer {
        CameraAnswer {
            ok: true,
            devices: devices.iter().map(|d| d.to_string()).collect(),
            device,
            width: 1280,
            height: 720,
            fps: 15,
            ..Default::default()
        }
    }

    fn refused(error: &str) -> CameraAnswer {
        CameraAnswer { ok: false, error: error.into(), ..Default::default() }
    }

    #[test]
    fn allowed_then_closed_by_the_viewer() {
        let mut feed = Feed::default();
        assert_eq!(feed.open(), [Effect::Open { id: 1, device: 0 }]);
        assert_eq!(feed.phase(), &Phase::Waiting);
        assert!(feed.answer(1, &ok(&["Integrated"], 0)).is_empty());
        assert_eq!(feed.phase(), &Phase::Showing);
        // camera_on with the first picture only, at its size.
        assert_eq!(
            feed.frame(1, 640, 480),
            [Effect::On { name: "Integrated".into(), width: 640, height: 480 }]
        );
        assert!(feed.frame(1, 640, 480).is_empty());
        // A picture of another stream counts for nothing.
        assert!(feed.frame(2, 640, 480).is_empty());
        assert_eq!(feed.close(), [Effect::Close { id: 1 }, Effect::Off { by: Some("viewer") }]);
        assert_eq!(feed.phase(), &Phase::Idle);
        // The agent's end of that stream after it: nothing more.
        assert!(feed.closed(1, "").is_empty());
    }

    #[test]
    fn refused_and_asked_again() {
        let mut feed = Feed::default();
        feed.open();
        assert!(feed.answer(1, &refused("@agent.camera_not_accepted")).is_empty(), "nothing was shown");
        assert_eq!(feed.phase(), &Phase::Ended(End::Refused("@agent.camera_not_accepted".into())));
        // The agent closes the stream after the refusal: the refusal stays.
        assert!(feed.closed(1, "").is_empty());
        assert_eq!(feed.phase(), &Phase::Ended(End::Refused("@agent.camera_not_accepted".into())));
        // Try again: a new stream (the person is asked again).
        assert_eq!(feed.open(), [Effect::Open { id: 2, device: 0 }]);
        // Answers of the old stream are not this one's.
        assert!(feed.answer(1, &ok(&["A"], 0)).is_empty());
        assert_eq!(feed.phase(), &Phase::Waiting);
        // No answer in time.
        feed.answer(2, &refused("@agent.camera_no_answer"));
        assert!(matches!(feed.phase(), Phase::Ended(End::Refused(_))));
    }

    #[test]
    fn another_camera() {
        let mut feed = Feed::default();
        feed.open();
        feed.answer(1, &ok(&["Front", "Back"], 0));
        feed.frame(1, 1280, 720);
        // Not while it is the one shown, nor one that does not exist.
        assert!(feed.select(0).is_empty());
        assert!(feed.select(2).is_empty());
        assert_eq!(
            feed.select(1),
            [Effect::Control {
                id: 1,
                control: CameraControl { kind: Some(camera_control::Kind::Device(1)) }
            }]
        );
        // The agent's new answer: the old camera off, the new one on with its first picture.
        assert_eq!(feed.answer(1, &ok(&[], 1)), [Effect::Off { by: Some("viewer") }]);
        assert_eq!(feed.devices(), ["Front", "Back"], "the list stays when not sent again");
        assert_eq!(feed.frame(1, 640, 360), [Effect::On { name: "Back".into(), width: 640, height: 360 }]);
        // Try again later asks for the camera last shown.
        feed.closed(1, "");
        assert_eq!(feed.open(), [Effect::Open { id: 2, device: 1 }]);
        // Nothing to choose before the answer.
        assert!(feed.select(0).is_empty());
    }

    #[test]
    fn ends_and_who_ended() {
        // Stopped at the computer: the agent closes the stream.
        let mut feed = Feed::default();
        feed.open();
        feed.answer(1, &ok(&["A"], 0));
        feed.frame(1, 640, 480);
        assert_eq!(feed.closed(1, ""), [Effect::Off { by: Some("person") }]);
        assert_eq!(feed.phase(), &Phase::Ended(End::Stopped));

        // The stream broke: by whom is not known.
        let mut feed = Feed::default();
        feed.open();
        feed.answer(1, &ok(&["A"], 0));
        feed.frame(1, 640, 480);
        assert_eq!(feed.closed(1, "connection lost"), [Effect::Off { by: None }]);
        assert_eq!(feed.phase(), &Phase::Ended(End::Failed("connection lost".into())));

        // Switched off there while shown (Permissions.camera off).
        let mut feed = Feed::default();
        feed.open();
        feed.answer(1, &ok(&["A"], 0));
        feed.frame(1, 640, 480);
        assert_eq!(feed.not_allowed(), [Effect::Close { id: 1 }, Effect::Off { by: Some("person") }]);
        assert_eq!(feed.phase(), &Phase::Ended(End::NotAllowed));
        assert!(feed.closed(1, "").is_empty());

        // A refusal during the view (the camera unplugged): not the person's.
        let mut feed = Feed::default();
        feed.open();
        feed.answer(1, &ok(&["A"], 0));
        feed.frame(1, 640, 480);
        assert_eq!(feed.answer(1, &refused("@agent.camera_failed: gone")), [Effect::Off { by: None }]);

        // The session ended while waiting: nothing was shown.
        let mut feed = Feed::default();
        feed.open();
        assert_eq!(feed.session_ended(), [Effect::Close { id: 1 }]);
        assert_eq!(feed.phase(), &Phase::Ended(End::SessionEnded));
        // With the window closed, nothing at all.
        let mut feed = Feed::default();
        assert!(feed.session_ended().is_empty());
        assert_eq!(feed.phase(), &Phase::Idle);
    }

    #[test]
    fn texts_of_the_ends() {
        let not_accepted = nuvira_i18n::t("agent.camera_not_accepted");
        let text = end_text(&End::Refused("@agent.camera_not_accepted".into()), "PC");
        if not_accepted == "agent.camera_not_accepted" {
            // The agent's keys are not in this build yet: said as a refusal.
            assert!(text.contains("@agent.camera_not_accepted") && !text.contains("{reason}"), "{text}");
        } else {
            assert_eq!(text, sentence(&not_accepted));
        }
        let unknown = end_text(&End::Refused("@agent.camera_newer: x".into()), "PC");
        assert!(unknown.contains("@agent.camera_newer: x") && !unknown.contains('{'), "{unknown}");
        for end in [End::Stopped, End::Failed("x".into()), End::NotAllowed, End::SessionEnded] {
            let text = end_text(&end, "PC");
            assert!(!text.starts_with("camera.") && !text.contains('{'), "{text}");
        }
        assert!(end_text(&End::Stopped, "PC").contains("PC"));
        assert_eq!(sentence("la fotocamera è usata"), "La fotocamera è usata");
        assert_eq!(sentence("état"), "État");
        assert_eq!(sentence(""), "");
    }
}
