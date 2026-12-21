//! What the viewer does with the events of its window: mouse and keyboard, dropped
//! files, resizing, redrawing, focus and closing.

use std::time::Instant;

use nuvira_proto::v1::{Button, Key, MouseButton, MouseMove, MouseWheel, SecureAttention, input_event::Event};
use tracing::info;
use winit::event::{ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::PhysicalKey;
use winit::window::WindowId;

use crate::App;
use crate::keys::{altgr_fix_needed, w3c_code};

impl App {
    pub(super) fn window_input(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        #[cfg(target_os = "linux")]
        if let WindowEvent::MouseWheel { delta, .. } = &event
            && self.button_wheel.drops(delta, Instant::now())
        {
            tracing::debug!(?delta, "wheel event of a button release left out (counted at the press)");
            return;
        }
        // The person is there: the agent's idle warning is answered.
        if self.idle_warned
            && matches!(
                event,
                WindowEvent::CursorMoved { .. }
                    | WindowEvent::MouseInput { .. }
                    | WindowEvent::MouseWheel { .. }
                    | WindowEvent::KeyboardInput { .. }
            )
        {
            self.still_here();
        }
        // Without the screen the session ends when the last of its windows closes
        // (Tools, terminals, file manager).
        let session_windows = |app: &mut Self, event_loop: &ActiveEventLoop| {
            if app.terminal_only && !app.no_screen_windows() {
                app.exit_reason.get_or_insert_with(|| "session closed by the user".into());
                event_loop.exit();
            }
        };
        if self.terminals.owns(id) {
            self.terminals.window_event(id, &event);
            session_windows(self, event_loop);
            return;
        }
        if self.tools.owns(id) {
            self.tools.window_event(&event);
            session_windows(self, event_loop);
            return;
        }
        if self.fm.owns(id) {
            self.fm.window_event(&event);
            session_windows(self, event_loop);
            return;
        }
        if self.tunnels.owns(id) {
            self.tunnels.window_event(&event);
            return;
        }
        if self.camera.owns(id) {
            self.camera.window_event(&event);
            return;
        }
        if self.credentials.owns(id) {
            self.credentials.window_event(&event);
            return;
        }
        if self.printing.owns(id) {
            self.printing.window_event(&event);
            return;
        }
        // The pen on: the mouse and keyboard draw here instead of going there.
        if self.drawing_event(&event) {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                self.release_keys();
                event_loop.exit();
            }
            WindowEvent::Resized(size) => {
                let window = self.window.clone();
                let by_system = || window.is_some_and(|w| crate::autosize::fitted_by_system(&w));
                if self.auto_size.resized_by(size, Instant::now(), by_system) {
                    info!("window resized by hand ({}x{}): its size is left alone", size.width, size.height);
                }
                if let Some(r) = self.renderer.as_mut() {
                    r.resize(size.width, size.height);
                    r.render();
                }
                if let Some(toolbar) = &self.toolbar {
                    toolbar.layout();
                }
                if let Some(chat) = &self.chat {
                    chat.layout();
                }
                if let Some(menu) = self.menu.as_mut() {
                    menu.hide();
                }
                self.notice_under_menu();
                if let Some(notice) = &self.notice {
                    notice.layout();
                }
                self.update_toolbar_state();
                self.send_view_size();
                self.schedule_adapt();
            }
            // Moved to a monitor with another scaling: a window still at real size
            // keeps its pixels (1:1) instead of its points; the new size is the
            // system's, not the person's.
            WindowEvent::ScaleFactorChanged { mut inner_size_writer, scale_factor } => {
                if !self.auto_size.off
                    && let Some(window) = &self.window
                {
                    // The size the viewer gave it, in pixels: on macOS the window's
                    // inner size already has the new scale here (its points times
                    // the new factor), so asking for it changed nothing and a
                    // 1x -> Retina switch doubled the picture (rented Mac, 2026-12-04).
                    let size = self.auto_size.expected().unwrap_or_else(|| window.inner_size());
                    // Linux also in fit: see below.
                    if (self.auto_size.set_actual || cfg!(target_os = "linux"))
                        && inner_size_writer.request_inner_size(size).is_ok()
                    {
                        info!(scale_factor, "scaling changed: the window keeps its size in pixels");
                    }
                    self.auto_size.sized(size, Instant::now());
                } else if cfg!(target_os = "linux")
                    && let Some(window) = &self.window
                {
                    // Linux: the window keeps its pixels also after being resized
                    // by hand. winit asks for the old size times the change, but
                    // the desktop has already given the window its size for the
                    // new scale (KWin with Xwayland), and the two together shrank
                    // or grew it at each change (1920x1077 -> 1080x583 -> 270x146,
                    // Kubuntu VM, 2026-12-21).
                    let _ = inner_size_writer.request_inner_size(window.inner_size());
                }
                // The WebViews' bounds follow the scale (`toolbar::wry_rect`): laid
                // out again also when the window keeps its size and no `Resized`
                // comes (KDE 200 % -> 100 %: the toolbar stayed 960 pixels wide at
                // the left of a 1920-pixel window, Kubuntu VM, 2026-12-21).
                self.relayout_webviews(true);
            }
            WindowEvent::RedrawRequested => {
                if let Some(r) = self.renderer.as_mut() {
                    r.render();
                }
            }
            WindowEvent::Focused(false) => self.release_keys(),
            WindowEvent::DroppedFile(path) => self.send_file(path),
            WindowEvent::CursorMoved { position, .. } => {
                // Real size: the image follows the mouse, so that moving it from one edge
                // of the window to the other crosses the whole remote screen.
                if self.view.actual
                    && let (Some(r), Some(window)) = (self.renderer.as_mut(), &self.window)
                {
                    let size = window.inner_size();
                    let pan = (
                        (position.x / size.width.max(1) as f64) as f32,
                        (position.y / size.height.max(1) as f64) as f32,
                    );
                    let before = r.viewport();
                    self.view.pan = pan;
                    r.set_view(self.view);
                    let after = r.viewport();
                    if (before.x, before.y) != (after.x, after.y) {
                        window.request_redraw();
                    }
                }
                // Out of the window with the button held: what is dragged there?
                if let Some(window) = &self.window
                    && !self.view_only
                {
                    let size = window.inner_size();
                    let inside = crate::drag_out::inside(position.x, position.y, size.width, size.height);
                    // Near the edge: the drag's selection taken ahead (Linux, Wayland).
                    let scale = crate::scale::of(window);
                    let ahead = self.drag_out.ahead(position.x, position.y, size.width, size.height, scale);
                    if let Some(ahead) = ahead {
                        self.drag_ahead(ahead);
                    }
                    if let Some(id) = self.drag_out.moved(inside) {
                        tracing::debug!(id, "pointer out of the window with the button held: asking what is dragged");
                        self.send_control(nuvira_proto::v1::control_message::Msg::DragOut(
                            nuvira_proto::v1::DragOut { id, ..Default::default() },
                        ));
                    }
                }
                let Some(r) = &self.renderer else { return };
                if let Some((x, y)) = r.viewport().normalize(position.x, position.y) {
                    self.send(Event::MouseMove(MouseMove { x, y }));
                    if !self.view_only {
                        self.pointer.local = Some((x, y));
                        self.update_pointer();
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                // Click on the image while typing in the chat: the keyboard goes back to the session.
                if state == ElementState::Pressed
                    && let Some(chat) = &self.chat
                {
                    chat.focus_session();
                }
                // ...and an open menu closes.
                if state == ElementState::Pressed
                    && let Some(menu) = self.menu.as_mut()
                {
                    menu.hide();
                }
                self.notice_under_menu();
                let button = match button {
                    winit::event::MouseButton::Left => Button::Left,
                    winit::event::MouseButton::Right => Button::Right,
                    winit::event::MouseButton::Middle => Button::Middle,
                    winit::event::MouseButton::Back => Button::Back,
                    winit::event::MouseButton::Forward => Button::Forward,
                    winit::event::MouseButton::Other(_) => return,
                };
                if button == Button::Left
                    && let Some(ahead) = self.drag_out.button(state == ElementState::Pressed)
                {
                    self.drag_ahead(ahead);
                }
                self.send(Event::MouseButton(MouseButton {
                    button: button as i32,
                    down: state == ElementState::Pressed,
                }));
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = wheel_units(delta);
                self.send(Event::MouseWheel(MouseWheel { dx, dy }));
            }
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else { return };
                let code = w3c_code(code, self.remote_mac);
                // Esc cancels a drag of remote files out of the window (Linux:
                // the drag's own loop; macOS: told to the drag, which does not
                // take Esc itself).
                if code == "Escape" && self.drag_out.takes_escape() {
                    #[cfg(target_os = "macos")]
                    if event.state == ElementState::Pressed {
                        nuvira_clipboard::drag::cancel();
                    }
                    return;
                }
                if self.remote_phone && self.typed_as_text(&code, &event) {
                    return;
                }
                self.key_to_remote(code, event.state == ElementState::Pressed, event.repeat);
            }
            _ => {}
        }
    }

    /// The drag's selection taken ahead, or let go (Linux: see `drag_out`).
    fn drag_ahead(&mut self, ahead: crate::drag_out::Ahead) {
        tracing::debug!(?ahead, "drag selection ahead");
        #[cfg(target_os = "linux")]
        match ahead {
            crate::drag_out::Ahead::Take => self.drag_out.source.arm(),
            crate::drag_out::Ahead::LetGo => self.drag_out.source.disarm(),
        }
    }

    /// Towards a phone (Android): a printable key, without Cmd/Win, goes as the
    /// text it types here, with this computer's keyboard layout (keys would be read
    /// with the phone's); its release is then not sent. Enter, Backspace, arrows,
    /// Escape and shortcuts stay keys. Returns whether the key was handled.
    pub(super) fn typed_as_text(&mut self, code: &str, event: &winit::event::KeyEvent) -> bool {
        if event.state == ElementState::Released {
            return self.typed_keys.remove(code);
        }
        let meta = self.pressed_keys.iter().any(|k| k.starts_with("Meta"));
        let printable = |t: &&str| !t.is_empty() && t.chars().all(|c| !c.is_control());
        let Some(text) = event.text.as_deref().filter(printable) else { return false };
        if meta {
            return false;
        }
        self.typed_keys.insert(code.to_string());
        self.send(Event::Text(nuvira_proto::v1::Text { text: text.to_string() }));
        true
    }

    /// A key of the window, or the Windows key taken by the hook (`win_keys`),
    /// towards the remote computer.
    pub(super) fn key_to_remote(&mut self, code: String, down: bool, repeat: bool) {
        // Ctrl+Alt+End (as in Remote Desktop) = Ctrl+Alt+Del on the controlled
        // device: the real Ctrl+Alt+Del is caught by the local system.
        if code == "End" && self.ctrl_alt_held() {
            if down && !repeat {
                if self.secure_attention || !self.remote_windows {
                    info!("Ctrl+Alt+End: sending Ctrl+Alt+Del");
                    self.send(Event::SecureAttention(SecureAttention {}));
                } else {
                    // A Windows agent not started by the service cannot do it
                    // (Hello.no_secure_attention): say so instead of nothing
                    // happening.
                    info!("Ctrl+Alt+End: Ctrl+Alt+Del not available on this computer");
                    self.notice(&nuvira_i18n::t("viewer.sas_unavailable"), false);
                }
            }
            return;
        }
        let keys = if altgr_fix_needed(self.remote_windows) {
            self.altgr.filter(&code, down, Instant::now())
        } else {
            vec![(code, down)]
        };
        for (code, down) in keys {
            if down {
                self.pressed_keys.insert(code.clone());
            } else {
                self.pressed_keys.remove(&code);
            }
            self.send(Event::Key(Key { code, down }));
        }
    }
}

/// winit's wheel in NuviraHub's units, Windows' ones: 120 per notch, positive up and
/// right (WM_MOUSEWHEEL / WM_MOUSEHWHEEL, as every agent injects them). Touchpads
/// give pixels: ~40 px per notch. winit's sign says where the content moves: up is
/// positive as in Windows, but right is negative (the content moves left), so x
/// changes sign: before 2026-12-02 a notch to the right scrolled the remote
/// computer to the left (seen at KDE's sign-in screen: a right notch arrived as a
/// left `wl_pointer.axis`, a wheel of the VM itself as a right one).
fn wheel_units(delta: MouseScrollDelta) -> (i32, i32) {
    let (x, y) = match delta {
        MouseScrollDelta::LineDelta(x, y) => (x * 120.0, y * 120.0),
        MouseScrollDelta::PixelDelta(p) => (p.x as f32 * 3.0, p.y as f32 * 3.0),
    };
    (-x as i32, y as i32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_in_windows_units() {
        // winit on X11: button 4 up, 5 down, 6 left, 7 right (LineDelta of ±1).
        assert_eq!(wheel_units(MouseScrollDelta::LineDelta(0.0, 1.0)), (0, 120));
        assert_eq!(wheel_units(MouseScrollDelta::LineDelta(0.0, -1.0)), (0, -120));
        assert_eq!(wheel_units(MouseScrollDelta::LineDelta(1.0, 0.0)), (-120, 0));
        assert_eq!(wheel_units(MouseScrollDelta::LineDelta(-1.0, 0.0)), (120, 0));
        // A touchpad moving the content left by 40 px: one notch to the right.
        assert_eq!(wheel_units(MouseScrollDelta::PixelDelta((-40.0, 0.0).into())), (120, 0));
    }
}
