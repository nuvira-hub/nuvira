//! Session toolbar.
//!
//! A WebView (WebView2 on Windows) child of the window, at the top centre: the
//! buttons are HTML (`toolbar.html`, reusable in the future web client) and work
//! with both drawing methods, wgpu and CPU. Clicks reach the event loop as
//! [`NetEvent::Toolbar`]; the state goes back to the page with
//! `nuvira.update({...})`. The mouse over the toolbar does not reach the remote PC.
//!
//! The chat panel ([`ChatPanel`], `chat.html`) is a second WebView, on the right
//! below the toolbar, visible only when needed.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use anyhow::{Context, Result};
use nuvira_proto::v1::{DisplayInfo, Quality};
use winit::event_loop::EventLoopProxy;
use winit::window::Window;
use wry::{Rect, WebContext, WebView, WebViewBuilder};

use crate::net::NetEvent;

const HTML: &str = include_str!("toolbar.html");
const CHAT_HTML: &str = include_str!("chat.html");
const NOTICE_HTML: &str = include_str!("notice.html");
const MENU_HTML: &str = include_str!("menu.html");
/// Sizes in logical pixels: open toolbar and the tab to reopen it.
const BAR: (f64, f64) = (1078.0, 38.0);
/// Chat panel: width and maximum height, distance from the edges.
const CHAT: (f64, f64) = (340.0, 440.0);
const CHAT_MARGIN: f64 = 12.0;
const TAB: (f64, f64) = (56.0, 14.0);
/// The middle of the top edge, for [`bounds`].
pub const CENTRE: f64 = 0.5;
/// Message in the middle of the window, before the first image.
const NOTICE: (f64, f64) = (520.0, 76.0);
/// The message turned into the box asking for the two-factor code.
const CODE: (f64, f64) = (440.0, 150.0);
/// Drop-down menu: width, height of an item and of the padding.
const MENU_WIDTH: f64 = 340.0;
const MENU_ITEM: f64 = 40.0;
const MENU_PADDING: f64 = 8.0;
const MENU_SEPARATOR: f64 = 9.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    SecureAttention,
    ViewOnly,
    /// Privacy mode on or off at the agent.
    Privacy,
    /// The remote computer's sound on or muted.
    Sound,
    /// Starts or stops recording the session.
    Record,
    /// Saves the picture on screen as PNG.
    Screenshot,
    /// The technician's microphone on or off.
    Microphone,
    /// Lock the remote computer when the session ends, or not.
    LockOnEnd,
    /// The two-factor code typed in its box (6 digits).
    Code(String),
    /// The two-factor code's box closed without a code.
    CodeCancel,
    /// Opens a remote terminal window.
    Terminal,
    /// Opens the TCP tunnels window.
    Tunnels,
    /// Opens the Tools window (processes, services, logs).
    SystemTools,
    /// Opens the remote camera's window (the person there is asked).
    Camera,
    /// Opens the saved credentials' window (S6).
    Credentials,
    /// Asks the person there to continue as administrator (Windows, docs/58).
    Elevate,
    /// Restart of the remote computer: asks for confirmation first.
    Restart,
    /// Restart confirmed in the dialog.
    RestartConfirmed,
    /// Restart into safe mode with networking confirmed in the dialog (Windows).
    RestartSafeModeConfirmed,
    /// Real size (1:1) or fitted to the window.
    ActualSize,
    /// The remote screen takes the window's size (as close as its modes allow), or
    /// goes back to its own.
    AdaptResolution,
    Fullscreen,
    /// Stream the screen with this index.
    Display(u32),
    Quality(Quality),
    Collapse,
    Expand,
    /// The collapsed toolbar's tab dragged along the top edge.
    Tab(TabDrag),
    Close,
    /// Opens or closes the chat panel.
    Chat,
    /// Message written in the chat panel.
    ChatSend(String),
    /// Picks files to send to the remote PC.
    SendFile,
    /// Opens the file manager window.
    FileManager,
    /// Opens a drop-down menu (`quality`) under the button that starts this many
    /// logical pixels from the toolbar's left edge.
    Menu(String, i32),
    /// The drop-down menu closed (a choice, Esc, a click elsewhere).
    MenuClose,
    /// Hands the session over to this guest (asks for confirmation first).
    HandOver(u64),
    /// Handing over confirmed in the dialog.
    HandOverConfirmed(u64),
    /// Switch sides: shows this computer's screen there, or takes control back.
    SwitchSides,
    /// One of the toolbar's drop-down groups (View, Tools, Actions), with the
    /// buttons it holds as the page sees them now, under `x`.
    MenuList(i32, Vec<OwnedMenuItem>),
    /// The pen on or off (drawing on the remote screen).
    Draw,
    DrawTool(crate::drawing::Tool),
    /// 0xRRGGBB.
    DrawColor(u32),
    DrawKeep,
    DrawUndo,
    DrawClear,
    /// Tests: a few drawings sent (`--draw-after`).
    DrawTest,
    /// Tests: a panic inside the running event loop (`--actions N:panic`), to see
    /// the crash file written during a session. Never from the toolbar's page.
    TestPanic,
    /// Linux: GTK's display scale changed (`watch_display_scale`), the session
    /// window's WebViews are laid out again. Never from a page.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Relayout,
}

/// The tab's drag, as the toolbar's page sends it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabDrag {
    /// The button went down on the tab: a click or a drag.
    Start,
    /// Logical pixels from where the button went down.
    Move(i32),
    End,
}

impl Action {
    pub(crate) fn parse(s: &str) -> Option<Self> {
        if let Some(index) = s.strip_prefix("display:") {
            return index.parse().ok().map(Self::Display);
        }
        if let Some(rest) = s.strip_prefix("menu:") {
            let (kind, x) = rest.split_once(':')?;
            return Some(Self::Menu(kind.to_string(), x.parse().ok()?));
        }
        if let Some(rest) = s.strip_prefix("menulist:") {
            let (x, json) = rest.split_once(':')?;
            return Some(Self::MenuList(x.parse().ok()?, serde_json::from_str(json).ok()?));
        }
        if let Some(dx) = s.strip_prefix("tabmove:") {
            return dx.parse().ok().map(|dx| Self::Tab(TabDrag::Move(dx)));
        }
        if let Some(id) = s.strip_prefix("handover:") {
            return id.parse().ok().map(Self::HandOver);
        }
        if let Some(code) = s.strip_prefix("code:") {
            return Some(Self::Code(code.to_string()));
        }
        if let Some(text) = s.strip_prefix("chat:") {
            return Some(Self::ChatSend(text.to_string()));
        }
        if let Some(name) = s.strip_prefix("draw-tool:") {
            return crate::drawing::Tool::parse(name).map(Self::DrawTool);
        }
        if let Some(hex) = s.strip_prefix("draw-color:") {
            return u32::from_str_radix(hex, 16).ok().map(Self::DrawColor);
        }
        if let Some(name) = s.strip_prefix("quality:") {
            return Some(Self::Quality(match name {
                "sharp" => Quality::Sharp,
                "fast" => Quality::Fast,
                "balanced" => Quality::Balanced,
                _ => return None,
            }));
        }
        Some(match s {
            "sas" => Self::SecureAttention,
            "viewonly" => Self::ViewOnly,
            "privacy" => Self::Privacy,
            "sound" => Self::Sound,
            "record" => Self::Record,
            "screenshot" => Self::Screenshot,
            "mic" => Self::Microphone,
            "lock" => Self::LockOnEnd,
            "codecancel" => Self::CodeCancel,
            "terminal" => Self::Terminal,
            "tunnels" => Self::Tunnels,
            "systools" => Self::SystemTools,
            "camera" => Self::Camera,
            "credentials" => Self::Credentials,
            "elevate" => Self::Elevate,
            "restart" => Self::Restart,
            "actual" => Self::ActualSize,
            "resolution" => Self::AdaptResolution,
            "fullscreen" => Self::Fullscreen,
            "collapse" => Self::Collapse,
            "expand" => Self::Expand,
            "tabstart" => Self::Tab(TabDrag::Start),
            "tabend" => Self::Tab(TabDrag::End),
            "close" => Self::Close,
            "chat" => Self::Chat,
            "sendfile" => Self::SendFile,
            "files" => Self::FileManager,
            "menuclose" => Self::MenuClose,
            "switch" => Self::SwitchSides,
            "draw" => Self::Draw,
            "draw-keep" => Self::DrawKeep,
            "draw-undo" => Self::DrawUndo,
            "draw-clear" => Self::DrawClear,
            _ => return None,
        })
    }
}

/// The tab while the button is down on it.
struct TabGrab {
    /// Its left edge when the button went down.
    left: f64,
    moved: bool,
}

pub struct Toolbar {
    webview: WebView,
    window: Arc<Window>,
    collapsed: Rc<Cell<bool>>,
    /// Where the tab is, 0.0 (left edge) to 1.0 (right edge): a share of the room,
    /// so that it stays in the window when the window changes size.
    tab_position: f64,
    /// The button is down on the tab.
    tab_grab: Option<TabGrab>,
    // Must live as long as the WebView.
    _context: WebContext,
}

impl Toolbar {
    pub fn new(window: Arc<Window>, proxy: EventLoopProxy<NetEvent>, tab_position: f64) -> Result<Self> {
        let (webview, context) =
            child_webview(&window, proxy.clone(), HTML, bounds(&window, BAR, CENTRE), true)
                .context("toolbar WebView")?;
        let collapsed = Rc::new(Cell::new(false));
        #[cfg(target_os = "linux")]
        watch_tab(&webview, &window, &collapsed, proxy);
        let tab_position = if tab_position.is_finite() { tab_position.clamp(0.0, 1.0) } else { CENTRE };
        Ok(Self { webview, window, collapsed, tab_position, tab_grab: None, _context: context })
    }

    /// Repositions the toolbar (window resized or toolbar collapsed/expanded).
    pub fn layout(&self) {
        let (size, position) = if self.collapsed.get() { (TAB, self.tab_position) } else { (BAR, CENTRE) };
        place(&self.webview, bounds(&self.window, size, position));
    }

    /// The tab follows the pointer along the top edge. At the end of the drag, its
    /// position, to be kept for the next sessions (a click gives None).
    pub fn drag_tab(&mut self, drag: TabDrag) -> Option<f64> {
        let width = self.window.inner_size().to_logical::<f64>(crate::scale::of(&self.window)).width;
        match drag {
            TabDrag::Start if self.collapsed.get() => {
                self.tab_grab =
                    Some(TabGrab { left: left_at(width, TAB.0, self.tab_position), moved: false });
                None
            }
            TabDrag::Start => None,
            TabDrag::Move(dx) => {
                let grab = self.tab_grab.as_mut()?;
                grab.moved = true;
                let from = grab.left;
                self.tab_position = position_at(width, TAB.0, from + f64::from(dx));
                self.layout();
                // How far the page has moved, for a finger's next distance (toolbar.html).
                let shift = left_at(width, TAB.0, self.tab_position) - from;
                self.update(&format!("{{tabshift:{shift}}}"));
                None
            }
            TabDrag::End => self.tab_grab.take().filter(|grab| grab.moved).map(|_| self.tab_position),
        }
    }

    pub fn set_collapsed(&mut self, collapsed: bool) {
        self.collapsed.set(collapsed);
        self.tab_grab = None;
        self.layout();
        self.update(&format!("{{collapsed:{collapsed}}}"));
    }

    /// Updates the page; `state` is a JavaScript object, e.g. `{viewOnly:true}`.
    pub fn update(&self, state: &str) {
        let _ = self.webview.evaluate_script(&format!("window.nuvira && nuvira.update({state})"));
    }

    /// After a click on the toolbar the keyboard goes back to the session.
    pub fn focus_session(&self) {
        let _ = self.webview.focus_parent();
    }
}

/// Chat panel, hidden until needed.
pub struct ChatPanel {
    webview: WebView,
    window: Arc<Window>,
    visible: bool,
    _context: WebContext,
}

impl ChatPanel {
    pub fn new(window: Arc<Window>, proxy: EventLoopProxy<NetEvent>) -> Result<Self> {
        let (webview, context) =
            child_webview(&window, proxy, CHAT_HTML, chat_bounds(&window), false).context("chat WebView")?;
        // On Linux wry shows the GTK window and hides it again, but GTK maps it only
        // when it handles its events: the empty (black) container would stay above
        // the image. Hidden again once GTK is done.
        #[cfg(target_os = "linux")]
        {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            let _ = webview.set_visible(false);
        }
        Ok(Self { webview, window, visible: false, _context: context })
    }

    pub fn visible(&self) -> bool {
        self.visible
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
        self.layout();
        let _ = self.webview.set_visible(visible);
        if visible {
            let _ = self.webview.focus();
            let _ = self.webview.evaluate_script("window.nuvira && nuvira.focus()");
        } else {
            let _ = self.webview.focus_parent();
        }
    }

    pub fn layout(&self) {
        place(&self.webview, chat_bounds(&self.window));
    }

    /// Adds a message; `mine`: written by the controlling side.
    pub fn add(&self, mine: bool, text: &str) {
        let _ = self.webview.evaluate_script(&format!(
            "window.nuvira && nuvira.add({{mine:{mine},text:{}}})",
            js_string(text)
        ));
    }

    /// Viewer notice (e.g. file sent), not a message.
    pub fn notice(&self, text: &str) {
        let _ = self.webview.evaluate_script(&format!(
            "window.nuvira && nuvira.add({{system:true,text:{}}})",
            js_string(text)
        ));
    }

    /// Click on the image: the keyboard goes back to the session.
    pub fn focus_session(&self) {
        let _ = self.webview.focus_parent();
    }
}

/// Drop-down menu of the toolbar (for now the quality): a WebView of its own under
/// the button, hidden when not open. The toolbar's WebView is only as tall as the
/// bar, and making it taller would cover the picture.
pub struct Menu {
    webview: WebView,
    window: Arc<Window>,
    open: bool,
    _context: WebContext,
}

/// An item of the menu: the action sent when chosen, its name and hint as string
/// keys (or plain text); `action` "-" is a separator.
pub struct MenuItem<'a> {
    pub action: &'a str,
    pub label: &'a str,
    pub hint: &'a str,
    pub checked: bool,
    pub disabled: bool,
}

/// An item of a drop-down group, as the toolbar's page sends it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct OwnedMenuItem {
    pub action: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub hint: String,
    #[serde(default)]
    pub checked: bool,
    #[serde(default)]
    pub disabled: bool,
}

impl OwnedMenuItem {
    pub fn borrowed(&self) -> MenuItem<'_> {
        MenuItem {
            action: &self.action,
            label: &self.label,
            hint: &self.hint,
            checked: self.checked,
            disabled: self.disabled,
        }
    }
}

impl Menu {
    pub fn new(window: Arc<Window>, proxy: EventLoopProxy<NetEvent>) -> Result<Self> {
        let bounds = menu_bounds(&window, 0.0, MENU_PADDING + MENU_ITEM);
        let (webview, context) = child_webview(&window, proxy, MENU_HTML, bounds, false).context("menu WebView")?;
        // As the chat panel: GTK maps the window only when it handles its events.
        #[cfg(target_os = "linux")]
        {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            let _ = webview.set_visible(false);
        }
        Ok(Self { webview, window, open: false, _context: context })
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Opens under the button `x` logical pixels from the toolbar's left edge; it
    /// takes the keyboard (arrows, Enter, Esc).
    pub fn show(&mut self, x: f64, items: &[MenuItem]) {
        let list: Vec<String> = items
            .iter()
            .map(|i| {
                format!(
                    "{{action:{},label:{},hint:{},checked:{},disabled:{}}}",
                    js_string(i.action),
                    js_string(i.label),
                    js_string(i.hint),
                    i.checked,
                    i.disabled
                )
            })
            .collect();
        let separators = items.iter().filter(|i| i.action == "-").count();
        let height = MENU_PADDING + MENU_ITEM * (items.len() - separators) as f64 + MENU_SEPARATOR * separators as f64;
        // Linux: visible first, WebKitGTK does not lay out a hidden view at its new
        // size (the items beyond the first stayed unpainted).
        #[cfg(target_os = "linux")]
        {
            let _ = self.webview.set_visible(true);
            place(&self.webview, menu_bounds(&self.window, x, height));
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
        }
        #[cfg(not(target_os = "linux"))]
        place(&self.webview, menu_bounds(&self.window, x, height));
        let _ = self.webview.evaluate_script(&format!("window.nuvira && nuvira.show([{}])", list.join(",")));
        let _ = self.webview.set_visible(true);
        let _ = self.webview.focus();
        self.open = true;
    }

    pub fn hide(&mut self) {
        if self.open {
            self.open = false;
            let _ = self.webview.set_visible(false);
            let _ = self.webview.focus_parent();
        }
    }
}

/// Sets a WebView's bounds (from [`wry_rect`]). Linux: wry turns the pixels
/// into GTK's points with the WebKit widget's scale, both to size the X window
/// that holds the WebView and to lay out the widget. GTK does not give a new
/// display scale to that X window (a foreign window for GDK: KDE 100 % -> 200 %
/// during a session leaves it at 1 while the widget goes to 2), so one scale
/// cannot serve both: the toolbar became half as wide with its page drawn twice
/// as big (Kubuntu VM, 2026-12-21). The X window gets its pixels through wry with
/// its own scale, the widget its points with the widget's.
pub fn place(webview: &WebView, rect: Rect) {
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::WidgetExt;
        use wry::WebViewExtUnix;
        use wry::dpi::{PhysicalPosition, PhysicalSize};
        let widget = webview.webview();
        let widget_scale = widget.scale_factor().max(1);
        let top = widget.toplevel();
        let window_scale =
            top.as_ref().and_then(|t| t.window()).map_or(widget_scale, |w| w.scale_factor().max(1));
        if widget_scale != window_scale
            && let Some(top) = top
        {
            let f = widget_scale as f64 / window_scale as f64;
            let (p, s) = (rect.position.to_physical::<f64>(1.0), rect.size.to_physical::<f64>(1.0));
            let _ = webview.set_bounds(Rect {
                position: PhysicalPosition::new((p.x * f).round(), (p.y * f).round()).into(),
                size: PhysicalSize::new((s.width * f).round(), (s.height * f).round()).into(),
            });
            let scale = widget_scale as f64;
            let (w, h) = ((s.width / scale).round() as i32, (s.height / scale).round() as i32);
            top.size_allocate(&gtk::Allocation::new(0, 0, w, h));
            tracing::debug!(widget_scale, window_scale, w, h, "WebView placed with GTK's two scales");
            return;
        }
    }
    let _ = webview.set_bounds(rect);
}

/// Bounds of a child WebView for wry, from a rectangle in the window's logical
/// pixels (winit's scale). On Linux wry turns them into GTK's units with GTK's
/// own scale, a whole number, while winit's scale is Xft.dpi / 96: with KDE at
/// 150 % (Xwayland scaling left to the applications) GTK says 1 and winit 1.5,
/// so the toolbar got 2/3 of its width at the left of the window and the View
/// menu lost its last items (Kubuntu VM, 2026-12-21). In physical pixels the
/// box is right at any scale; WebKitGTK already draws the page at Xft.dpi / 96
/// (its devicePixelRatio is 1.5 there), so the page's CSS pixels are winit's
/// logical pixels again.
pub fn wry_rect(window: &Window, x: f64, y: f64, width: f64, height: f64) -> Rect {
    #[cfg(target_os = "linux")]
    {
        let scale = crate::scale::of(window);
        Rect {
            position: wry::dpi::PhysicalPosition::new((x * scale).round(), (y * scale).round()).into(),
            size: wry::dpi::PhysicalSize::new((width * scale).round(), (height * scale).round()).into(),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        Rect {
            position: wry::dpi::LogicalPosition::new(x, y).into(),
            size: wry::dpi::LogicalSize::new(width, height).into(),
        }
    }
}

/// Under the toolbar, from the button's left edge, kept inside the window.
fn menu_bounds(window: &Window, x: f64, height: f64) -> Rect {
    let inner = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    let bar_left = ((inner.width - BAR.0.min(inner.width)) / 2.0).round();
    let w = MENU_WIDTH.min(inner.width);
    let h = height.min((inner.height - BAR.1 - 2.0).max(0.0));
    let left = (bar_left + x).min(inner.width - w).max(0.0).round();
    wry_rect(window, left, BAR.1 + 2.0, w, h)
}

/// Message in the middle of the window while there is no image yet (connecting,
/// waiting for the person at the remote computer to accept): without it the window
/// stays black. Dropped at the first image.
pub struct Notice {
    webview: WebView,
    window: Arc<Window>,
    /// Asking for the two-factor code (taller).
    code: Cell<bool>,
    /// Hidden while a drop-down menu is open (`set_under_menu`).
    under_menu: Cell<bool>,
    _context: WebContext,
}

impl Notice {
    pub fn new(window: Arc<Window>, proxy: EventLoopProxy<NetEvent>, text: &str) -> Result<Self> {
        let html = NOTICE_HTML.replace("/*TEXT*/\"\"", &js_string(text));
        let (webview, context) =
            child_webview(&window, proxy, &html, notice_bounds(&window, NOTICE), true)
                .context("notice WebView")?;
        let notice = Self {
            webview,
            window,
            code: Cell::new(false),
            under_menu: Cell::new(false),
            _context: context,
        };
        // Linux: GTK gives the view its size inside wry's window only when it
        // handles its events, after the window is mapped. The notice made with the
        // window got it from the window's first resize; one made during the session
        // (the remote computer restarting, the connection lost) got nothing after
        // and stayed a black box, its view 1x1 (Kubuntu, CPU drawing, 2026-12-21).
        // Laid out again once GTK has handled the new window, as `Menu::show` does.
        #[cfg(target_os = "linux")]
        {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            notice.layout();
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
        }
        Ok(notice)
    }

    pub fn set_text(&self, text: &str) {
        let _ = self.webview.evaluate_script(&format!("window.nuvira && nuvira.set({})", js_string(text)));
        if self.code.replace(false) {
            self.layout();
        }
    }

    /// Hidden while a drop-down menu is open, shown again once it closes. The
    /// notice is a WebView of its own over the session: made after the menu (the
    /// connection lost, the remote computer restarting) it stayed above the open
    /// menu and took the clicks on the items it covered, the last one (real size)
    /// in a small window; on Windows the child windows keep the order they were
    /// made in, so a menu opened while the notice was up went under it too.
    pub fn set_under_menu(&self, open: bool) {
        if self.under_menu.replace(open) == open {
            return;
        }
        let _ = self.webview.set_visible(!open);
        if !open {
            // Linux: WebKitGTK does not lay out a hidden view (a resize meanwhile).
            self.layout();
        }
    }

    /// Asks for the two-factor code of the remote computer: the page sends
    /// `code:<digits>` or `codecancel`.
    pub fn ask_code(&self) {
        self.code.set(true);
        self.layout();
        let _ = self.webview.evaluate_script("window.nuvira && nuvira.askCode()");
        let _ = self.webview.focus();
    }

    pub fn layout(&self) {
        let size = if self.code.get() { CODE } else { NOTICE };
        place(&self.webview, notice_bounds(&self.window, size));
    }
}

/// In the middle of the window.
fn notice_bounds(window: &Window, size: (f64, f64)) -> Rect {
    let inner = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    let w = size.0.min(inner.width - 2.0 * CHAT_MARGIN).max(0.0);
    let h = size.1.min(inner.height).max(0.0);
    wry_rect(window, ((inner.width - w) / 2.0).round(), ((inner.height - h) / 2.0).round(), w, h)
}

/// WebView child of the session window, with the page's messages forwarded to the viewer.
fn child_webview(
    window: &Window,
    proxy: EventLoopProxy<NetEvent>,
    html: &str,
    bounds: Rect,
    visible: bool,
) -> Result<(WebView, WebContext)> {
    // WebView2 data in the user's folder: next to the program (e.g. Program Files)
    // it often cannot write.
    let data_dir =
        std::env::var_os("LOCALAPPDATA").map(|d| std::path::PathBuf::from(d).join("nuvira").join("WebView2"));
    let mut context = WebContext::new(data_dir);
    let html = html.to_string();
    let webview = retry_in_use(|| {
        let proxy = proxy.clone();
        WebViewBuilder::new_with_web_context(&mut context)
            .with_html(&html)
            // Same colour as the pages: no white flash while loading.
            .with_background_color((0x1f, 0x25, 0x2b, 0xff))
            .with_bounds(bounds)
            .with_visible(visible)
            .with_initialization_script(init_script())
            .with_ipc_handler(move |request| {
                if let Some(action) = Action::parse(request.body()) {
                    let _ = proxy.send_event(NetEvent::Toolbar(action));
                }
            })
            .build_as_child(window)
    })?;
    Ok((webview, context))
}

/// Run by every page of the viewer before its own script: the strings in the
/// session's language, and no context menu (on Linux WebKitGTK's stays open
/// above every window when the WebView is a child of the session window).
pub fn init_script() -> String {
    format!(
        "window.I18N = {}; window.I18N_LANG = \"{}\"; document.addEventListener('contextmenu', e => e.preventDefault());",
        nuvira_i18n::json(),
        nuvira_i18n::lang()
    )
}

/// Builds a WebView, trying again for a couple of seconds while WebView2 answers
/// "resource in use" (0x800700AA): the data folder is shared, and a session window
/// closed just before is still shutting down its WebView2 processes.
pub fn retry_in_use(mut build: impl FnMut() -> wry::Result<WebView>) -> wry::Result<WebView> {
    let mut attempts = 0;
    loop {
        match build() {
            Err(e) if attempts < 8 && format!("{e:?}").contains("800700AA") => {
                attempts += 1;
                tracing::debug!("WebView2 data folder in use, trying again");
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
            result => return result,
        }
    }
}

/// On the right, below the toolbar.
fn chat_bounds(window: &Window) -> Rect {
    let inner = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    let w = CHAT.0.min(inner.width - 2.0 * CHAT_MARGIN).max(0.0);
    let top = BAR.1 + CHAT_MARGIN;
    let h = CHAT.1.min(inner.height - top - CHAT_MARGIN).max(0.0);
    wry_rect(window, (inner.width - w - CHAT_MARGIN).round(), top, w, h)
}

/// Linux: the tab's click and drag from GTK, for the mouse and for a finger.
/// WebKitGTK gives the page some presses late or never (seen on X11 with an absolute
/// pointer, as in a virtual machine), and while the tab moves its `screenX` is often
/// wrong; GTK has every event, with its place on the screen. The page does not see
/// these presses.
#[cfg(target_os = "linux")]
fn watch_tab(
    webview: &WebView,
    window: &Arc<Window>,
    collapsed: &Rc<Cell<bool>>,
    proxy: EventLoopProxy<NetEvent>,
) {
    use gtk::gdk::{EventType, ModifierType};
    use gtk::glib::Propagation;
    use gtk::prelude::*;
    use wry::WebViewExtUnix;

    let view = webview.webview();
    let tab = Rc::new(TabWatch { press: Cell::new(None), collapsed: collapsed.clone(), proxy });
    // GTK's units to the window's logical pixels.
    let window = window.clone();
    let unit = Rc::new(move |view: &webkit2gtk::WebView| {
        f64::from(view.scale_factor()) / crate::scale::of(&window)
    });
    {
        let tab = tab.clone();
        view.connect_button_press_event(move |_, e| {
            // A double click also comes as its own event, after its two presses.
            let taken = e.button() == 1 && (e.event_type() != EventType::ButtonPress || tab.down(e.root().0));
            if taken && tab.collapsed.get() { Propagation::Stop } else { Propagation::Proceed }
        });
    }
    {
        let (tab, unit) = (tab.clone(), unit.clone());
        view.connect_motion_notify_event(move |view, e| {
            if !e.state().contains(ModifierType::BUTTON1_MASK) {
                tab.cancel();
            }
            if tab.motion(e.root().0, unit(view)) { Propagation::Stop } else { Propagation::Proceed }
        });
    }
    {
        let tab = tab.clone();
        view.connect_button_release_event(move |_, e| {
            if e.button() == 1 && tab.up() { Propagation::Stop } else { Propagation::Proceed }
        });
    }
    view.connect_touch_event(move |view, e| {
        let x = e.root_coords().map(|(x, _)| x);
        let taken = match (e.event_type(), x) {
            (EventType::TouchBegin, Some(x)) => tab.down(x),
            (EventType::TouchUpdate, Some(x)) => tab.motion(x, unit(view)),
            (EventType::TouchEnd, _) => tab.up(),
            _ => tab.cancel(),
        };
        if taken { Propagation::Stop } else { Propagation::Proceed }
    });
}

/// The press on the tab, for [`watch_tab`]. Every function says whether the event
/// was the tab's.
#[cfg(target_os = "linux")]
struct TabWatch {
    /// Where it went down on the screen, and whether it is a drag by now.
    press: Cell<Option<(f64, bool)>>,
    collapsed: Rc<Cell<bool>>,
    proxy: EventLoopProxy<NetEvent>,
}

#[cfg(target_os = "linux")]
impl TabWatch {
    fn send(&self, action: Action) {
        let _ = self.proxy.send_event(NetEvent::Toolbar(action));
    }

    fn down(&self, x: f64) -> bool {
        if !self.collapsed.get() {
            return false;
        }
        // A second finger does not start again.
        if self.press.get().is_none() {
            self.press.set(Some((x, false)));
            self.send(Action::Tab(TabDrag::Start));
        }
        true
    }

    fn motion(&self, x: f64, unit: f64) -> bool {
        let Some((from, moved)) = self.press.get() else { return false };
        let dx = (x - from) * unit;
        if moved || dx.abs() >= 4.0 {
            self.press.set(Some((from, true)));
            self.send(Action::Tab(TabDrag::Move(dx.round() as i32)));
        }
        true
    }

    /// Without a drag it was a click.
    fn up(&self) -> bool {
        let Some((_, moved)) = self.press.take() else { return false };
        self.send(Action::Tab(TabDrag::End));
        if !moved {
            self.send(Action::Expand);
        }
        true
    }

    fn cancel(&self) -> bool {
        let taken = self.press.take().is_some();
        if taken {
            self.send(Action::Tab(TabDrag::End));
        }
        taken
    }
}

/// Left edge of a box `w` wide at `position` (0.0 to 1.0) of a window's width.
fn left_at(width: f64, w: f64, position: f64) -> f64 {
    ((width - w).max(0.0) * position).round()
}

/// The position of a box whose left edge is at `left`, kept inside the window.
fn position_at(width: f64, w: f64, left: f64) -> f64 {
    let room = width - w;
    if room <= 0.0 { CENTRE } else { (left / room).clamp(0.0, 1.0) }
}

/// At the top, at `position` of the width, at most as wide as the window.
fn bounds(window: &Window, (w, h): (f64, f64), position: f64) -> Rect {
    let inner = window.inner_size().to_logical::<f64>(crate::scale::of(window));
    let w = w.min(inner.width);
    wry_rect(window, left_at(inner.width, w, position), 0.0, w, h)
}

/// Quality name used by the page.
pub fn quality_name(quality: Quality) -> &'static str {
    match quality {
        Quality::Sharp => "sharp",
        Quality::Fast => "fast",
        Quality::Balanced | Quality::Unspecified => "balanced",
    }
}

/// Screens state for `nuvira.update`: the buttons appear only if there is more than one.
pub fn displays_state(displays: &[DisplayInfo], current: u32, all_available: bool) -> String {
    let items: Vec<String> = displays
        .iter()
        .map(|d| {
            let key = if d.primary { "tb.display_primary" } else { "tb.display" };
            let title = nuvira_i18n::tf(
                key,
                &[
                    ("n", &(d.index + 1).to_string()),
                    ("w", &d.width.to_string()),
                    ("h", &d.height.to_string()),
                ],
            );
            format!("{{index:{},title:{}}}", d.index, js_string(&title))
        })
        .collect();
    format!("{{displays:[{}],display:{current},all:{all_available}}}", items.join(","))
}

/// JavaScript string with quotes and special characters escaped.
pub fn js_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '<' => out.push_str("\\u003c"),
            c if (c as u32) < 0x20 || c == '\u{2028}' || c == '\u{2029}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_actions() {
        assert_eq!(Action::parse("menu:quality:412"), Some(Action::Menu("quality".into(), 412)));
        assert_eq!(Action::parse("menu:quality:x"), None);
        let list = Action::parse(r#"menulist:120:[{"action":"files","label":"File","checked":true},{"action":"-"}]"#);
        let Some(Action::MenuList(120, items)) = list else { panic!("{list:?}") };
        assert_eq!(items.len(), 2);
        assert!(items[0].checked && !items[0].disabled && items[1].action == "-");
        assert_eq!(Action::parse("menulist:1:not json"), None);
        assert_eq!(Action::parse("menuclose"), Some(Action::MenuClose));
    }

    #[test]
    fn tab_drag() {
        assert_eq!(Action::parse("tabstart"), Some(Action::Tab(TabDrag::Start)));
        assert_eq!(Action::parse("tabmove:-120"), Some(Action::Tab(TabDrag::Move(-120))));
        assert_eq!(Action::parse("tabmove:x"), None);
        assert_eq!(Action::parse("tabend"), Some(Action::Tab(TabDrag::End)));
        // From the middle, dragged and put back at the same place.
        assert_eq!(left_at(1056.0, 56.0, CENTRE), 500.0);
        assert_eq!(position_at(1056.0, 56.0, 250.0), 0.25);
        assert_eq!(left_at(1056.0, 56.0, 0.25), 250.0);
        // Never out of the window, also after it gets smaller than the tab.
        assert_eq!(position_at(1056.0, 56.0, -80.0), 0.0);
        assert_eq!(position_at(1056.0, 56.0, 5000.0), 1.0);
        assert_eq!(left_at(556.0, 56.0, 1.0), 500.0);
        assert_eq!(position_at(40.0, 56.0, 10.0), CENTRE);
        assert_eq!(left_at(40.0, 56.0, 1.0), 0.0);
    }

    #[test]
    fn actions_and_escaping() {
        assert_eq!(Action::parse("sas"), Some(Action::SecureAttention));
        assert_eq!(Action::parse("privacy"), Some(Action::Privacy));
        assert_eq!(Action::parse("sound"), Some(Action::Sound));
        assert_eq!(Action::parse("resolution"), Some(Action::AdaptResolution));
        assert_eq!(Action::parse("record"), Some(Action::Record));
        assert_eq!(Action::parse("screenshot"), Some(Action::Screenshot));
        assert_eq!(Action::parse("code:123456"), Some(Action::Code("123456".into())));
        assert_eq!(Action::parse("codecancel"), Some(Action::CodeCancel));
        assert_eq!(Action::parse("terminal"), Some(Action::Terminal));
        assert_eq!(Action::parse("systools"), Some(Action::SystemTools));
        assert_eq!(Action::parse("camera"), Some(Action::Camera));
        assert_eq!(Action::parse("credentials"), Some(Action::Credentials));
        assert_eq!(Action::parse("elevate"), Some(Action::Elevate));
        assert_eq!(Action::parse("altro"), None);
        assert_eq!(Action::parse("display:1"), Some(Action::Display(1)));
        assert_eq!(Action::parse("quality:sharp"), Some(Action::Quality(Quality::Sharp)));
        assert_eq!(Action::parse("quality:x"), None);
        assert_eq!(Action::parse("chat:hello: to you"), Some(Action::ChatSend("hello: to you".into())));
        // "<" is escaped: the text cannot close a <script> tag.
        let expected = concat!(r#""PC \"lab\"\u000a"#, r"\u", "003c", r#"/script>""#);
        assert_eq!(js_string("PC \"lab\"\n</script>"), expected);
    }
}
