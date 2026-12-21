//! The display scale of each window: winit's, except on Linux after a change.
//!
//! winit on X11 reports a new Xft.dpi with `ScaleFactorChanged` but its
//! `Window::scale_factor` keeps the old value until the window manager moves the
//! window (it is updated only on a synthetic `ConfigureNotify`): KDE 100 % ->
//! 200 % with the window left where it was gave the toolbar its 100 % bounds
//! (Kubuntu VM, 2026-12-21). The bounds of the WebViews take the scale from here.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::sync::Mutex;

use winit::window::{Window, WindowId};

#[cfg(target_os = "linux")]
static CHANGED: Mutex<Option<HashMap<WindowId, f64>>> = Mutex::new(None);

/// A window's `ScaleFactorChanged`.
pub fn changed(id: WindowId, scale: f64) {
    #[cfg(target_os = "linux")]
    if let Ok(mut map) = CHANGED.lock() {
        map.get_or_insert_with(HashMap::new).insert(id, scale);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (id, scale);
}

/// The window's scale: the last one it was told of, or winit's.
pub fn of(window: &Window) -> f64 {
    #[cfg(target_os = "linux")]
    if let Some(scale) = CHANGED.lock().ok().and_then(|map| map.as_ref()?.get(&window.id()).copied()) {
        return scale;
    }
    window.scale_factor()
}

/// The window is gone.
pub fn forget(id: WindowId) {
    #[cfg(target_os = "linux")]
    if let Ok(mut map) = CHANGED.lock()
        && let Some(map) = map.as_mut()
    {
        map.remove(&id);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = id;
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn changed_and_forgotten() {
        let id = WindowId::dummy();
        changed(id, 2.0);
        assert_eq!(CHANGED.lock().unwrap().as_ref().unwrap().get(&id), Some(&2.0));
        changed(id, 1.25);
        assert_eq!(CHANGED.lock().unwrap().as_ref().unwrap().get(&id), Some(&1.25));
        forget(id);
        assert_eq!(CHANGED.lock().unwrap().as_ref().unwrap().get(&id), None);
    }
}
