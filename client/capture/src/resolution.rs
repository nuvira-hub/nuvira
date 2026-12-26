//! Adapting the resolution of a screen to the viewer's window during a session.
//!
//! A screen takes only its own modes, so the viewer's area becomes the mode that
//! fills it best (see [`choose`]). The original mode is put back
//! when the session asks, when it ends, and at the next start of the agent if it
//! ended without doing it:
//!
//! - Windows: `ChangeDisplaySettingsEx` without `CDS_UPDATEREGISTRY`, so the mode
//!   saved in the registry stays the person's; recovery puts the registry mode back.
//! - macOS: a configuration "for this program only" (`kCGConfigureForAppOnly`):
//!   macOS itself restores the screen when the agent ends, however it ends.
//! - Linux: XRandR on X11 (the streamed monitor's output); on Wayland GNOME's
//!   monitor configuration (`org.gnome.Mutter.DisplayConfig`, applied as
//!   temporary). The original size, and on GNOME the layout of all the monitors, is
//!   written down for recovery. Not on other Wayland desktops.
//!
//! One session at a time changes a screen: another one is refused until it is back.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::Display;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

impl std::fmt::Display for Size {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}", self.width, self.height)
    }
}

/// Modes below this are left out when the screen has larger ones (320x200 and the
/// like: nobody works at them, even in a small window).
const MIN: Size = Size { width: 800, height: 600 };

/// A mode may be this much larger than the area, the viewer shrinking it a little.
/// A real monitor has few modes, and the one just larger often fills the window
/// far better than the largest that fits: 1280x768 for a 1280x720 area, not 800x600
/// (tried on PC-LABORATORIO and Mint, 2026-11-09).
const MAX_SHRINK: f64 = 0.85;

/// Aspect ratios this close (natural log of their quotient, about 3%) count as the
/// same shape when every mode is too large: 1366x768 and 1360x768 are 16:9, while
/// 16:10 (10% off) and 4:3 are other shapes.
const SAME_SHAPE: f64 = 0.03;

/// The mode for an area of `target` pixels: the one that fills it best once fitted
/// in it, among those it shrinks by at most [`MAX_SHRINK`]; a shrunk mode counts a
/// little less (blurrier text), so an exact fit wins at equal size, then the shape
/// closest to the area's. When every mode is larger than that, the shape closest to
/// the area's first (within [`SAME_SHAPE`]), then the smallest of that shape: a 16:9
/// window takes 1920x1080 rather than 1600x1200 (a Retina screen of the Mac whose
/// modes are all larger than the window, 2026-12-03). `None` without modes.
pub fn choose(modes: &[Size], target: Size) -> Option<Size> {
    let large: Vec<Size> =
        modes.iter().copied().filter(|m| m.width >= MIN.width && m.height >= MIN.height).collect();
    let modes = if large.is_empty() { modes } else { &large };
    let area = |m: &Size| m.width as u64 * m.height as u64;
    let scale = |m: &Size| {
        (target.width as f64 / m.width.max(1) as f64).min(target.height as f64 / m.height.max(1) as f64)
    };
    // Pixels shown, counted less when shrunk: (w*h*s^2) * s.
    let score = |m: &Size| area(m) as f64 * scale(m).min(1.0).powi(3);
    let shape = target.width.max(1) as f64 / target.height.max(1) as f64;
    let off_shape = |m: &Size| ((m.width as f64 / m.height.max(1) as f64) / shape).ln().abs();
    modes
        .iter()
        .filter(|m| scale(m) >= MAX_SHRINK)
        .max_by(|a, b| score(a).total_cmp(&score(b)).then(off_shape(b).total_cmp(&off_shape(a))))
        .or_else(|| {
            let closest = modes.iter().map(off_shape).min_by(f64::total_cmp)?;
            modes.iter().filter(|m| off_shape(m) <= closest + SAME_SHAPE).min_by_key(|m| area(m))
        })
        .copied()
}

/// Whether this system can change the resolution of its screens.
pub fn supported() -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    return true;
    #[cfg(target_os = "linux")]
    return !crate::wayland() || nuvira_portal::display_config::available();
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    false
}

/// A screen changed by a session.
struct Changed {
    owner: u64,
    key: String,
    original: platform::Original,
}

static CHANGED: Mutex<Vec<Changed>> = Mutex::new(Vec::new());
/// Screens a session could not put back, not even to the registry's mode (records):
/// kept in the state file so the next start of the agent tries again.
static LEFT: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// Where the changed screens are written down, for [`recover`].
static STATE_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// At the start of the agent: `file` keeps the screens changed by sessions, and the
/// ones a previous run left changed (it ended without putting them back) are restored.
pub fn recover(file: &Path) {
    *STATE_FILE.lock().expect("state file") = Some(file.to_path_buf());
    let Ok(text) = std::fs::read_to_string(file) else { return };
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match platform::recover(line) {
            Ok(()) => info!("screen resolution put back after an interrupted session: {line}"),
            Err(e) => warn!("screen resolution not put back ({line}): {e:#}"),
        }
    }
    let _ = std::fs::remove_file(file);
}

/// The state file's lines: the screens changed now, then the ones left changed, once each.
fn state_lines(changed: impl IntoIterator<Item = String>, left: &[String]) -> String {
    let mut records: Vec<String> = Vec::new();
    for record in changed.into_iter().chain(left.iter().cloned()) {
        if !records.contains(&record) {
            records.push(record);
        }
    }
    records.iter().map(|r| format!("{r}\n")).collect()
}

fn write_state(changed: &[Changed]) {
    let Some(file) = STATE_FILE.lock().expect("state file").clone() else { return };
    let left = LEFT.lock().expect("left screens").clone();
    let lines = state_lines(changed.iter().map(|c| c.original.record()), &left);
    let result = match lines.is_empty() {
        true => std::fs::remove_file(&file).or_else(|e| match e.kind() {
            std::io::ErrorKind::NotFound => Ok(()),
            _ => Err(e),
        }),
        false => std::fs::write(&file, lines),
    };
    if let Err(e) = result {
        warn!("{}: {e}", file.display());
    }
}

/// Changes `display` to the mode that best fits `target`, for session `owner`; the
/// first change remembers the mode to put back. Returns the screen's new size.
pub fn fit(owner: u64, display: &Display, target: Size) -> Result<Size> {
    if !supported() {
        bail!("@agent.resolution_unavailable");
    }
    let screen = platform::Screen::of(display)?;
    let mut changed = CHANGED.lock().expect("changed screens");
    if changed.iter().any(|c| c.key == screen.key() && c.owner != owner) {
        bail!("@agent.resolution_busy");
    }
    let modes = screen.modes()?;
    let Some(mode) = choose(&modes, target) else { bail!("@agent.resolution_unavailable") };
    let current = screen.current()?;
    let index = display.index;
    if mode == current {
        info!("screen {index} already at {current}, the best mode for a {target} area");
        return Ok(current);
    }
    if !changed.iter().any(|c| c.key == screen.key()) {
        changed.push(Changed { owner, key: screen.key(), original: screen.original()? });
        write_state(&changed);
    }
    info!("screen {index} from {current} to {mode} (viewer area {target})");
    if let Err(e) = screen.set(mode) {
        // Nothing changed: nothing to put back.
        if screen.current().ok() == Some(current) {
            let first_change =
                changed.iter().position(|c| c.key == screen.key() && c.original.size() == current);
            if let Some(i) = first_change {
                changed.remove(i);
                write_state(&changed);
            }
        }
        return Err(e).context("@agent.resolution_failed");
    }
    Ok(mode)
}

/// The modes of `display` and its current one (tests, logs).
pub fn modes(display: &Display) -> Result<(Vec<Size>, Size)> {
    let screen = platform::Screen::of(display)?;
    Ok((screen.modes()?, screen.current()?))
}

/// Whether session `owner` has changed `display`.
pub fn adapted(owner: u64, display: &Display) -> bool {
    let Ok(screen) = platform::Screen::of(display) else { return false };
    CHANGED.lock().expect("changed screens").iter().any(|c| c.owner == owner && c.key == screen.key())
}

/// Puts back the screens session `owner` changed: only `display`, or all of them.
/// True if some screen was put back.
pub fn restore(owner: u64, display: Option<&Display>) -> bool {
    let key = display.and_then(|d| platform::Screen::of(d).ok()).map(|s| s.key());
    if display.is_some() && key.is_none() {
        return false;
    }
    let mut changed = CHANGED.lock().expect("changed screens");
    let mut restored = false;
    let mut left = Vec::new();
    changed.retain(|c| {
        if c.owner != owner || key.as_ref().is_some_and(|k| *k != c.key) {
            return true;
        }
        let size = c.original.size();
        match put_back_or_recover(|| c.original.put_back(), || platform::recover(&c.original.record())) {
            PutBack::Done => info!("screen resolution put back to {size}"),
            PutBack::Recovered(e) => {
                warn!("screen resolution not put back to {size}: {e:#}; the mode in the registry put back instead")
            }
            PutBack::Failed(e, again) => {
                warn!(
                    "screen resolution not put back to {size}: {e:#}; nor the mode in the registry: {again:#} \
                     (tried again at the next start)"
                );
                left.push(c.original.record());
            }
        }
        restored = true;
        false
    });
    if restored {
        LEFT.lock().expect("left screens").extend(left);
        write_state(&changed);
    }
    restored
}

/// How a changed screen went back at the end of its session.
enum PutBack {
    /// To the mode it had before the session.
    Done,
    /// Not to that mode (error), but to the one in the registry, the person's own.
    Recovered(anyhow::Error),
    /// Neither (both errors): the record stays for the next start of the agent.
    Failed(anyhow::Error, anyhow::Error),
}

/// Puts a screen back with `put_back`, and when that fails with `recover` (the
/// registry's mode on Windows): at Windows' sign-in screen a put back has failed
/// with DISP_CHANGE_FAILED and left the screen reduced (PC-LABORATORIO, 2026-12-15).
fn put_back_or_recover(
    put_back: impl FnOnce() -> Result<()>,
    recover: impl FnOnce() -> Result<()>,
) -> PutBack {
    match put_back() {
        Ok(()) => PutBack::Done,
        Err(e) => match recover() {
            Ok(()) => PutBack::Recovered(e),
            Err(again) => PutBack::Failed(e, again),
        },
    }
}

#[cfg(windows)]
mod platform {
    use anyhow::{Result, bail};
    use windows::Win32::Graphics::Gdi::{
        CDS_TYPE, ChangeDisplaySettingsExW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL,
        DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
        ENUM_DISPLAY_SETTINGS_MODE, EnumDisplaySettingsExW,
    };
    use windows::core::PCWSTR;

    use super::Size;
    use crate::Display;

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(Some(0)).collect()
    }

    fn mode(name: &[u16], index: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut dm = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
        // SAFETY: NUL-terminated name, a DEVMODEW with its size set.
        let ok = unsafe {
            EnumDisplaySettingsExW(PCWSTR(name.as_ptr()), index, &mut dm, ENUM_DISPLAY_SETTINGS_FLAGS(0))
        };
        ok.as_bool().then_some(dm)
    }

    fn change(name: &[u16], dm: Option<&DEVMODEW>) -> Result<()> {
        // On a thread of its own moved to the desktop receiving input: from a thread
        // of another desktop the change fails (DISP_CHANGE_FAILED) while the input
        // desktop is Winlogon, the sign-in or lock screen, where the end of a session
        // put back nothing (PC-LABORATORIO, 2026-12-15). The callers' threads (the
        // runtime's) stay where they are.
        let dm = dm.copied();
        let result = std::thread::scope(|s| {
            s.spawn(|| {
                let _ = crate::desktop::follow_input_desktop();
                // Not CDS_UPDATEREGISTRY: the registry keeps the person's own mode.
                // SAFETY: NUL-terminated name; the DEVMODEW, if any, lives for the call.
                unsafe {
                    ChangeDisplaySettingsExW(
                        PCWSTR(name.as_ptr()),
                        dm.as_ref().map(|d| d as *const _),
                        None,
                        CDS_TYPE(0),
                        None,
                    )
                }
            })
            .join()
        })
        .map_err(|_| anyhow::anyhow!("ChangeDisplaySettingsEx: the thread panicked"))?;
        if result != DISP_CHANGE_SUCCESSFUL {
            bail!("ChangeDisplaySettingsEx: {}", result.0);
        }
        Ok(())
    }

    fn size(dm: &DEVMODEW) -> Size {
        Size { width: dm.dmPelsWidth, height: dm.dmPelsHeight }
    }

    pub struct Screen {
        name: String,
        wide: Vec<u16>,
    }

    impl Screen {
        pub fn of(display: &Display) -> Result<Self> {
            // Only a device name (`\\.\DISPLAY1`) can be changed; not GDI's fallback
            // "screen N" nor the "WinDisc" placeholder of a session without a display.
            if !display.name.starts_with(r"\\.\") {
                bail!("@agent.resolution_unavailable");
            }
            Ok(Self { name: display.name.clone(), wide: wide(&display.name) })
        }

        pub fn key(&self) -> String {
            self.name.clone()
        }

        fn current_mode(&self) -> Result<DEVMODEW> {
            match mode(&self.wide, ENUM_CURRENT_SETTINGS) {
                Some(dm) => Ok(dm),
                None => bail!("the mode of {} cannot be read", self.name),
            }
        }

        pub fn current(&self) -> Result<Size> {
            Ok(size(&self.current_mode()?))
        }

        /// Modes of the current orientation, colour depth as now.
        fn all(&self) -> Result<Vec<DEVMODEW>> {
            let current = self.current_mode()?;
            let mut list = Vec::new();
            for i in 0.. {
                let Some(dm) = mode(&self.wide, ENUM_DISPLAY_SETTINGS_MODE(i)) else { break };
                if dm.dmBitsPerPel == current.dmBitsPerPel && dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
                    list.push(dm);
                }
            }
            Ok(list)
        }

        pub fn modes(&self) -> Result<Vec<Size>> {
            let mut sizes: Vec<Size> = self.all()?.iter().map(size).collect();
            sizes.sort_by_key(|s| (s.width, s.height));
            sizes.dedup();
            Ok(sizes)
        }

        pub fn set(&self, to: Size) -> Result<()> {
            let current = self.current_mode()?;
            // The same refresh rate as now when the size has it, otherwise the highest.
            let candidates: Vec<DEVMODEW> = self.all()?.into_iter().filter(|dm| size(dm) == to).collect();
            let Some(mut dm) = candidates
                .iter()
                .find(|dm| dm.dmDisplayFrequency == current.dmDisplayFrequency)
                .or_else(|| candidates.iter().max_by_key(|dm| dm.dmDisplayFrequency))
                .copied()
            else {
                bail!("no mode {to} on {}", self.name);
            };
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
            change(&self.wide, Some(&dm))
        }

        pub fn original(&self) -> Result<Original> {
            Ok(Original { name: self.name.clone(), mode: self.current_mode()? })
        }
    }

    pub struct Original {
        name: String,
        mode: DEVMODEW,
    }

    impl Original {
        pub fn size(&self) -> Size {
            size(&self.mode)
        }

        pub fn record(&self) -> String {
            self.name.clone()
        }

        pub fn put_back(&self) -> Result<()> {
            let mut dm = self.mode;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
            change(&wide(&self.name), Some(&dm))
        }
    }

    /// The mode in the registry: the person's own, never changed by a session.
    pub fn recover(record: &str) -> Result<()> {
        change(&wide(record.trim()), None)
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use anyhow::{Result, anyhow, bail};
    use core_foundation::array::{CFArray, CFArrayRef};
    use core_foundation::base::{CFRetain, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::{CFDictionary, CFDictionaryRef};
    use core_foundation::string::{CFString, CFStringRef};
    use core_graphics::display::{CGConfigureOption, CGDisplay, CGDisplayMode};
    use foreign_types::ForeignType;

    use super::Size;
    use crate::Display;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGDisplayCopyAllDisplayModes(display: u32, options: CFDictionaryRef) -> CFArrayRef;
        static kCGDisplayShowDuplicateLowResolutionModes: CFStringRef;
    }

    /// The screen's modes, each with a reference of its own. core-graphics 0.25's
    /// `all_display_modes` takes none: dropping its list released every mode once
    /// too many, and the next call got a damaged list (only the current mode), so
    /// the mode chosen from the first list was "not found" when applied.
    /// With the Retina (HiDPI) modes: without the option the list has none, and a
    /// Mac in a Retina mode, as most are, found no mode of its own scale at all.
    fn display_modes(id: u32) -> Option<Vec<CGDisplayMode>> {
        // SAFETY: a CFArray of CGDisplayMode under the create rule; each mode is
        // retained before it is wrapped, the array released when dropped. The
        // option key is a constant string of CoreGraphics.
        unsafe {
            let key = CFString::wrap_under_get_rule(kCGDisplayShowDuplicateLowResolutionModes);
            let options = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
            let array = CGDisplayCopyAllDisplayModes(id, options.as_concrete_TypeRef());
            if array.is_null() {
                return None;
            }
            let array: CFArray = CFArray::wrap_under_create_rule(array);
            Some(array.iter().map(|mode| CGDisplayMode::from_ptr(CFRetain(*mode) as *mut _)).collect())
        }
    }

    /// kDisplayModeValidFlag | kDisplayModeSafeFlag: a mode for the desktop. The
    /// list also has valid modes without the safe flag, not usable for the desktop
    /// (macOS 27 on the Mac mini's 1080p screen: 1280x720 at 60 Hz twice); setting
    /// one of those fails with kCGErrorFailure (1001).
    const DESKTOP: u32 = 0x1 | 0x2;

    pub struct Screen {
        id: u32,
    }

    fn pixels(mode: &CGDisplayMode) -> Size {
        Size { width: mode.pixel_width() as u32, height: mode.pixel_height() as u32 }
    }

    /// Pixels per point: Retina modes stay Retina.
    fn scale(mode: &CGDisplayMode) -> u64 {
        mode.pixel_width() / mode.width().max(1)
    }

    impl Screen {
        pub fn of(display: &Display) -> Result<Self> {
            Ok(Self { id: crate::macos::display_id(display.index)? })
        }

        pub fn key(&self) -> String {
            self.id.to_string()
        }

        fn current_mode(&self) -> Result<CGDisplayMode> {
            CGDisplay::new(self.id)
                .display_mode()
                .ok_or_else(|| anyhow!("the mode of screen {} cannot be read", self.id))
        }

        pub fn current(&self) -> Result<Size> {
            Ok(pixels(&self.current_mode()?))
        }

        /// Usable modes with the same pixels per point as now.
        fn all(&self) -> Result<Vec<CGDisplayMode>> {
            let current = self.current_mode()?;
            let modes = display_modes(self.id)
                .ok_or_else(|| anyhow!("the modes of screen {} cannot be read", self.id))?;
            Ok(modes
                .into_iter()
                .filter(|m| m.io_flags() & DESKTOP == DESKTOP && scale(m) == scale(&current))
                .collect())
        }

        pub fn modes(&self) -> Result<Vec<Size>> {
            let mut sizes: Vec<Size> = self.all()?.iter().map(pixels).collect();
            sizes.sort_by_key(|s| (s.width, s.height));
            sizes.dedup();
            Ok(sizes)
        }

        pub fn set(&self, to: Size) -> Result<()> {
            let current = self.current_mode()?;
            let candidates: Vec<CGDisplayMode> =
                self.all()?.into_iter().filter(|m| pixels(m) == to).collect();
            let Some(mode) = candidates
                .iter()
                .find(|m| m.refresh_rate() == current.refresh_rate())
                .or_else(|| candidates.iter().max_by(|a, b| a.refresh_rate().total_cmp(&b.refresh_rate())))
            else {
                bail!("no mode {to} on screen {}", self.id);
            };
            apply(self.id, mode)
        }

        pub fn original(&self) -> Result<Original> {
            Ok(Original { id: self.id, mode: self.current_mode()? })
        }
    }

    /// For this program only: macOS puts the screen back when the agent ends.
    fn apply(id: u32, mode: &CGDisplayMode) -> Result<()> {
        let display = CGDisplay::new(id);
        let config =
            display.begin_configuration().map_err(|e| anyhow!("CGBeginDisplayConfiguration: {e}"))?;
        if let Err(e) = display.configure_display_with_display_mode(&config, mode) {
            let _ = display.cancel_configuration(&config);
            bail!("CGConfigureDisplayWithDisplayMode: {e}");
        }
        display
            .complete_configuration(&config, CGConfigureOption::ConfigureForAppOnly)
            .map_err(|e| anyhow!("CGCompleteDisplayConfiguration: {e}"))
    }

    pub struct Original {
        id: u32,
        mode: CGDisplayMode,
    }

    // SAFETY: an immutable CoreFoundation object, retained.
    unsafe impl Send for Original {}

    impl Original {
        pub fn size(&self) -> Size {
            pixels(&self.mode)
        }

        pub fn record(&self) -> String {
            String::new()
        }

        pub fn put_back(&self) -> Result<()> {
            apply(self.id, &self.mode)
        }
    }

    /// Nothing to do: macOS restored the screens when the previous agent ended.
    pub fn recover(_record: &str) -> Result<()> {
        Ok(())
    }
}

/// Linux: XRandR on X11, GNOME's monitor configuration on Wayland.
#[cfg(target_os = "linux")]
mod platform {
    use anyhow::Result;

    use super::{Size, gnome, x11};
    use crate::Display;

    pub enum Screen {
        X11(Box<x11::Screen>),
        Gnome(gnome::Screen),
    }

    pub enum Original {
        X11(x11::Original),
        Gnome(gnome::Original),
    }

    impl Screen {
        pub fn of(display: &Display) -> Result<Self> {
            Ok(if crate::wayland() {
                Self::Gnome(gnome::Screen::of(display)?)
            } else {
                Self::X11(Box::new(x11::Screen::of(display)?))
            })
        }

        pub fn key(&self) -> String {
            match self {
                Self::X11(s) => s.key(),
                Self::Gnome(s) => s.key(),
            }
        }

        pub fn current(&self) -> Result<Size> {
            match self {
                Self::X11(s) => s.current(),
                Self::Gnome(s) => s.current(),
            }
        }

        pub fn modes(&self) -> Result<Vec<Size>> {
            match self {
                Self::X11(s) => s.modes(),
                Self::Gnome(s) => s.modes(),
            }
        }

        pub fn set(&self, to: Size) -> Result<()> {
            match self {
                Self::X11(s) => s.set(to),
                Self::Gnome(s) => s.set(to),
            }
        }

        pub fn original(&self) -> Result<Original> {
            Ok(match self {
                Self::X11(s) => Original::X11(s.original()?),
                Self::Gnome(s) => Original::Gnome(s.original()?),
            })
        }
    }

    impl Original {
        pub fn size(&self) -> Size {
            match self {
                Self::X11(o) => o.size(),
                Self::Gnome(o) => o.size(),
            }
        }

        pub fn record(&self) -> String {
            match self {
                Self::X11(o) => o.record(),
                Self::Gnome(o) => o.record(),
            }
        }

        pub fn put_back(&self) -> Result<()> {
            match self {
                Self::X11(o) => o.put_back(),
                Self::Gnome(o) => o.put_back(),
            }
        }
    }

    /// A line of the recovery file: "gnome CONNECTOR W H | LAYOUT" for GNOME (no
    /// layout until 0.99.22), "OUTPUT W H" for X11.
    pub fn recover(record: &str) -> Result<()> {
        match record.strip_prefix(gnome::PREFIX) {
            Some(rest) => gnome::recover(rest),
            None => x11::recover(record),
        }
    }
}

/// GNOME on Wayland: the monitor of the streamed screen, through Mutter.
#[cfg(target_os = "linux")]
mod gnome {
    use std::sync::{Arc, Mutex, Weak};

    use anyhow::{Context, Result, bail};
    use nuvira_portal::display_config::{self as config, Layout, Monitor};

    use super::Size;
    use crate::Display;

    pub const PREFIX: &str = "gnome ";

    pub struct Screen {
        monitor: Monitor,
    }

    /// The monitor whose logical position is the streamed screen's (the session
    /// gives the screens' positions); the only one when there is one.
    fn monitor_of(display: &Display) -> Result<Monitor> {
        let monitors = config::monitors()?;
        if monitors.len() == 1 {
            return monitors.into_iter().next().context("no monitor");
        }
        let session = nuvira_portal::current().context("no screen shared")?;
        let screen = *session.screens().get(display.index).context("the screen is gone")?;
        monitors
            .into_iter()
            .find(|m| (m.x, m.y) == (screen.left, screen.top))
            .context("@agent.resolution_unavailable")
    }

    fn by_connector(connector: &str) -> Result<Monitor> {
        config::monitors()?.into_iter().find(|m| m.connector == connector).context("the screen is gone")
    }

    impl Screen {
        pub fn of(display: &Display) -> Result<Self> {
            Ok(Self { monitor: monitor_of(display)? })
        }

        pub fn key(&self) -> String {
            self.monitor.connector.clone()
        }

        pub fn current(&self) -> Result<Size> {
            // Read again: the monitor may have changed since this was made.
            let now = by_connector(&self.monitor.connector)?;
            let mode = now.mode(&now.current).context("current mode")?;
            Ok(Size { width: mode.width, height: mode.height })
        }

        pub fn modes(&self) -> Result<Vec<Size>> {
            // A mode for one would have to suit the other too.
            if self.monitor.mirrored {
                bail!("@agent.resolution_mirrored");
            }
            let mut sizes: Vec<Size> =
                self.monitor.modes.iter().map(|m| Size { width: m.width, height: m.height }).collect();
            sizes.sort_by_key(|s| (s.width, s.height));
            sizes.dedup();
            Ok(sizes)
        }

        pub fn set(&self, to: Size) -> Result<()> {
            set(&self.monitor.connector, to)
        }

        pub fn original(&self) -> Result<Original> {
            let now = config::current()?;
            let connector = self.monitor.connector.clone();
            let mut base = BASE.lock().unwrap_or_else(|e| e.into_inner());
            // Another screen is changed already: the layout before that change, or the
            // last one to go back would bring the first one's change back.
            let layout = match base.upgrade().filter(|b| connectors(b) == connectors(&now.layout)) {
                Some(layout) if layout.mode(&connector) == now.layout.mode(&connector) => layout,
                _ => Arc::new(now.layout),
            };
            *base = Arc::downgrade(&layout);
            Ok(Original { connector, size: self.current()?, layout })
        }
    }

    /// The monitors as the person had them, while some session has changed one: held
    /// by the [`Original`]s of the changed screens.
    static BASE: Mutex<Weak<Layout>> = Mutex::new(Weak::new());

    fn connectors(layout: &Layout) -> Vec<&str> {
        let mut list: Vec<&str> =
            layout.logical.iter().flat_map(|l| l.monitors.iter().map(|(c, _)| c.as_str())).collect();
        list.sort_unstable();
        list
    }

    fn set(connector: &str, to: Size) -> Result<()> {
        let base = BASE.lock().unwrap_or_else(|e| e.into_inner()).upgrade();
        set_from(base.as_deref(), connector, to)
    }

    /// `connector` at `to`, the rest as in `base` (none: as it is now). At the size it
    /// has there, `base` itself comes back.
    fn set_from(base: Option<&Layout>, connector: &str, to: Size) -> Result<()> {
        let now = config::current()?;
        let base = base.unwrap_or(&now.layout);
        let monitor = now.monitors.iter().find(|m| m.connector == connector).context("the screen is gone")?;
        // The mode it had there, not only its size: by size alone it took the
        // refresh nearest the adapted mode's, 1600x1200 at 59.87 Hz instead of 60
        // (GNOME 51, a monitor with three 1600x1200 modes, 2026-12-23).
        let like = base.mode(connector).unwrap_or(&monitor.current);
        let mode = config::mode_like(monitor, like, to.width, to.height)?;
        config::set_mode(base, connector, &mode)?;
        // The session's screens keep the sizes they had: the capture opens a new
        // one, and the input follows it.
        nuvira_portal::forget();
        Ok(())
    }

    pub struct Original {
        connector: String,
        size: Size,
        /// All the monitors as they were: their places, scales and modes.
        layout: Arc<Layout>,
    }

    impl Original {
        pub fn size(&self) -> Size {
            self.size
        }

        pub fn record(&self) -> String {
            record(&self.connector, self.size, &self.layout)
        }

        pub fn put_back(&self) -> Result<()> {
            set_from(Some(&self.layout), &self.connector, self.size)
        }
    }

    pub(super) fn record(connector: &str, size: Size, layout: &Layout) -> String {
        format!("{PREFIX}{connector} {} {} | {}", size.width, size.height, layout.to_line())
    }

    /// Reads a [`record`] (after the prefix); no layout in those of 0.99.22 and
    /// before, or when it cannot be read.
    pub(super) fn parse(record: &str) -> Result<(String, Size, Option<Layout>)> {
        let (screen, layout) = match record.split_once(" | ") {
            Some((screen, layout)) => (screen, Layout::from_line(layout)),
            None => (record, None),
        };
        let mut parts = screen.trim().rsplitn(3, ' ');
        let (Some(h), Some(w), Some(connector)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("unreadable line");
        };
        Ok((connector.into(), Size { width: w.parse()?, height: h.parse()? }, layout))
    }

    pub fn recover(record: &str) -> Result<()> {
        let (connector, size, layout) = parse(record)?;
        let monitor = by_connector(&connector)?;
        let now = monitor.mode(&monitor.current).map(|m| Size { width: m.width, height: m.height });
        // At its size already (the person signed in again, and GNOME put its own
        // configuration back): the layout there may be a newer one of theirs.
        if now != Some(size) {
            set_from(layout.as_ref(), &connector, size)?;
        }
        Ok(())
    }
}

/// X11: XRandR.
#[cfg(target_os = "linux")]
mod x11 {
    use anyhow::{Context, Result, bail};
    use x11rb::connection::Connection;
    use x11rb::protocol::randr::{self, ConnectionExt as _};
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    use super::Size;
    use crate::Display;

    /// The one screen turned on, through XRandR.
    struct Output {
        conn: RustConnection,
        root: u32,
        name: String,
        crtc: randr::Crtc,
        config_timestamp: u32,
        /// The output's modes: id, size, refresh in mHz.
        modes: Vec<(randr::Mode, Size, u64)>,
    }

    fn open(name: Option<&str>) -> Result<Output> {
        let (conn, screen) = x11rb::connect(None).context("X11 connection")?;
        let root = conn.setup().roots[screen].root;
        conn.randr_query_version(1, 3)?.reply().context("@agent.resolution_unavailable")?;
        let res = conn.randr_get_screen_resources_current(root)?.reply()?;
        let mut on = Vec::new();
        for &output in &res.outputs {
            let info = conn.randr_get_output_info(output, res.config_timestamp)?.reply()?;
            if info.crtc != 0 {
                on.push((output, info));
            }
        }
        let (_, info) = match name {
            Some(name) => {
                on.into_iter().find(|(_, i)| i.name == name.as_bytes()).context("the screen is gone")?
            }
            None if on.len() == 1 => on.remove(0),
            None if on.is_empty() => bail!("@agent.resolution_unavailable"),
            None => bail!("@agent.resolution_several_screens"),
        };
        let modes = info
            .modes
            .iter()
            .filter_map(|id| res.modes.iter().find(|m| m.id == *id))
            .map(|m| {
                let total = m.htotal as u64 * m.vtotal as u64;
                let refresh = (m.dot_clock as u64 * 1000).checked_div(total).unwrap_or(0);
                (m.id, Size { width: m.width.into(), height: m.height.into() }, refresh)
            })
            .collect();
        Ok(Output {
            name: String::from_utf8_lossy(&info.name).into_owned(),
            crtc: info.crtc,
            config_timestamp: res.config_timestamp,

            modes,
            root,
            conn,
        })
    }

    impl Output {
        fn current(&self) -> Result<(randr::GetCrtcInfoReply, Size)> {
            let crtc = self.conn.randr_get_crtc_info(self.crtc, self.config_timestamp)?.reply()?;
            let size = Size { width: crtc.width.into(), height: crtc.height.into() };
            Ok((crtc, size))
        }

        fn set(&self, to: Size) -> Result<()> {
            let (crtc, _) = self.current()?;
            if crtc.rotation != randr::Rotation::ROTATE0 {
                bail!("@agent.resolution_unavailable");
            }
            let current_refresh =
                self.modes.iter().find(|(id, ..)| *id == crtc.mode).map(|(.., r)| *r).unwrap_or(0);
            let candidates: Vec<_> = self.modes.iter().filter(|(_, s, _)| *s == to).collect();
            let Some((mode, ..)) =
                candidates.iter().min_by_key(|(.., r)| r.abs_diff(current_refresh)).copied()
            else {
                bail!("no mode {to} on {}", self.name);
            };
            let screen = self.conn.setup().roots.iter().find(|s| s.root == self.root).context("X screen")?;
            let (sw, sh) = (screen.width_in_pixels as u32, screen.height_in_pixels as u32);
            let (mmw, mmh) = (screen.width_in_millimeters as u32, screen.height_in_millimeters as u32);
            // The screen must hold the CRTCs at every step (as xrandr does): grown first,
            // shrunk after. Its new size also holds the other monitors' CRTCs: sized
            // for this one alone, RRSetScreenSize failed (BadMatch) with a second
            // monitor to the right, and the technician was told the change failed
            // although the mode had changed (Mint 22.3, two outputs, 2026-12-23).
            let (mut nw, mut nh) = (crtc.x as u32 + to.width, crtc.y as u32 + to.height);
            let res = self.conn.randr_get_screen_resources_current(self.root)?.reply()?;
            // The monitors to the right of this one (or below it) move by as much as
            // it changed, as Windows does: left where they were, a narrower first
            // monitor left a strip of desktop no monitor shows between the two
            // (Mint 22.3, two monitors, 2026-12-23). Putting the size back moves
            // them back.
            let old_size = Size { width: crtc.width.into(), height: crtc.height.into() };
            let mut moved = Vec::new();
            for &other in res.crtcs.iter().filter(|&&c| c != self.crtc) {
                let info = self.conn.randr_get_crtc_info(other, self.config_timestamp)?.reply()?;
                if info.mode == 0 {
                    continue;
                }
                let (x, y) = shifted((crtc.x, crtc.y), old_size, to, (info.x, info.y));
                nw = nw.max(x.max(0) as u32 + info.width as u32);
                nh = nh.max(y.max(0) as u32 + info.height as u32);
                if (x, y) != (info.x, info.y) {
                    moved.push((other, x, y, info));
                }
            }
            let (bw, bh) = (sw.max(nw), sh.max(nh));
            let mm =
                |px: u32, of_px: u32, of_mm: u32| (px as u64 * of_mm as u64 / of_px.max(1) as u64) as u32;
            let resize = |w: u32, h: u32| -> Result<()> {
                self.conn
                    .randr_set_screen_size(self.root, w as u16, h as u16, mm(w, sw, mmw), mm(h, sh, mmh))?
                    .check()
                    .context("RRSetScreenSize")
            };
            self.conn.grab_server()?;
            let result = (|| {
                if (bw, bh) != (sw, sh) {
                    resize(bw, bh)?;
                }
                let reply = self
                    .conn
                    .randr_set_crtc_config(
                        self.crtc,
                        x11rb::CURRENT_TIME,
                        self.config_timestamp,
                        crtc.x,
                        crtc.y,
                        *mode,
                        crtc.rotation,
                        &crtc.outputs,
                    )?
                    .reply()?;
                if reply.status != randr::SetConfig::SUCCESS {
                    bail!("RRSetCrtcConfig: {:?}", reply.status);
                }
                for (other, x, y, info) in &moved {
                    let reply = self
                        .conn
                        .randr_set_crtc_config(
                            *other,
                            x11rb::CURRENT_TIME,
                            self.config_timestamp,
                            *x,
                            *y,
                            info.mode,
                            info.rotation,
                            &info.outputs,
                        )?
                        .reply()?;
                    if reply.status != randr::SetConfig::SUCCESS {
                        bail!("RRSetCrtcConfig (moving a monitor beside it): {:?}", reply.status);
                    }
                }
                if (nw, nh) != (bw, bh) {
                    resize(nw, nh)?;
                }
                Ok(())
            })();
            let _ = self.conn.ungrab_server();
            let _ = self.conn.flush();
            result
        }
    }

    /// Where a monitor at `other` goes when the one at `at` changes from `from` to
    /// `to`: moved right (or down) by the change if it starts past this one's right
    /// (or bottom) edge, otherwise left where it is.
    pub(super) fn shifted(at: (i16, i16), from: Size, to: Size, other: (i16, i16)) -> (i16, i16) {
        let (dx, dy) = (to.width as i64 - from.width as i64, to.height as i64 - from.height as i64);
        let (x, y) = (other.0 as i64, other.1 as i64);
        if x >= at.0 as i64 + from.width as i64 {
            ((x + dx).max(0) as i16, other.1)
        } else if y >= at.1 as i64 + from.height as i64 {
            (other.0, (y + dy).max(0) as i16)
        } else {
            other
        }
    }

    pub struct Screen {
        output: Output,
    }

    impl Screen {
        pub fn of(display: &Display) -> Result<Self> {
            // A monitor of several: RandR names it after its output. One screen:
            // the whole X screen, with one output turned on.
            if let Ok(output) = open(Some(&display.name)) {
                return Ok(Self { output });
            }
            Ok(Self { output: open(None)? })
        }

        pub fn key(&self) -> String {
            self.output.name.clone()
        }

        pub fn current(&self) -> Result<Size> {
            Ok(self.output.current()?.1)
        }

        pub fn modes(&self) -> Result<Vec<Size>> {
            let mut sizes: Vec<Size> = self.output.modes.iter().map(|(_, s, _)| *s).collect();
            sizes.sort_by_key(|s| (s.width, s.height));
            sizes.dedup();
            Ok(sizes)
        }

        pub fn set(&self, to: Size) -> Result<()> {
            self.output.set(to)
        }

        pub fn original(&self) -> Result<Original> {
            Ok(Original { name: self.output.name.clone(), size: self.current()? })
        }
    }

    pub struct Original {
        name: String,
        size: Size,
    }

    impl Original {
        pub fn size(&self) -> Size {
            self.size
        }

        /// Output name and size: "Virtual-1 1920 1080".
        pub fn record(&self) -> String {
            format!("{} {} {}", self.name, self.size.width, self.size.height)
        }

        pub fn put_back(&self) -> Result<()> {
            open(Some(&self.name))?.set(self.size)
        }
    }

    pub fn recover(record: &str) -> Result<()> {
        let mut parts = record.rsplitn(3, ' ');
        let (Some(h), Some(w), Some(name)) = (parts.next(), parts.next(), parts.next()) else {
            bail!("unreadable line");
        };
        let size = Size { width: w.parse()?, height: h.parse()? };
        let output = open(Some(name))?;
        if output.current()?.1 != size {
            output.set(size)?;
        }
        Ok(())
    }
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod platform {
    use anyhow::{Result, bail};

    use super::Size;
    use crate::Display;

    pub struct Screen;

    impl Screen {
        pub fn of(_display: &Display) -> Result<Self> {
            bail!("@agent.resolution_unavailable")
        }
        pub fn key(&self) -> String {
            String::new()
        }
        pub fn current(&self) -> Result<Size> {
            bail!("unsupported")
        }
        pub fn modes(&self) -> Result<Vec<Size>> {
            bail!("unsupported")
        }
        pub fn set(&self, _to: Size) -> Result<()> {
            bail!("unsupported")
        }
        pub fn original(&self) -> Result<Original> {
            bail!("unsupported")
        }
    }

    pub struct Original;

    impl Original {
        pub fn size(&self) -> Size {
            Size { width: 0, height: 0 }
        }
        pub fn record(&self) -> String {
            String::new()
        }
        pub fn put_back(&self) -> Result<()> {
            Ok(())
        }
    }

    pub fn recover(_record: &str) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(width: u32, height: u32) -> Size {
        Size { width, height }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_neighbours_follow() {
        use super::x11::shifted;
        // 1280x1024 on the left made 896x672: the monitor to its right comes left.
        assert_eq!(shifted((0, 0), s(1280, 1024), s(896, 672), (1280, 0)), (896, 0));
        // And goes back when the size is put back.
        assert_eq!(shifted((0, 0), s(896, 672), s(1280, 1024), (896, 0)), (1280, 0));
        // A monitor to the left, or overlapping (a clone), stays.
        assert_eq!(shifted((1600, 0), s(1280, 1024), s(896, 672), (0, 0)), (0, 0));
        assert_eq!(shifted((0, 0), s(1280, 1024), s(896, 672), (0, 0)), (0, 0));
        // One below moves up.
        assert_eq!(shifted((0, 0), s(1920, 1080), s(1280, 720), (0, 1080)), (0, 720));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn gnome_records_old_and_new() {
        use nuvira_portal::display_config::Layout;

        use super::gnome::{PREFIX, parse, record};
        let old = parse("eDP-1 1920 1080").unwrap();
        assert_eq!(old, ("eDP-1".to_string(), s(1920, 1080), None), "written by 0.99.22 and before");
        let line = "0,0,1.5,0,1,eDP-1=1920x1080@60.000 1280,0,1,1,0,DP-1=1280x1024@60.020";
        let layout = Layout::from_line(line).unwrap();
        let text = record("eDP-1", s(1920, 1080), &layout);
        assert_eq!(text, format!("gnome eDP-1 1920 1080 | {line}"));
        let new = parse(text.strip_prefix(PREFIX).unwrap()).unwrap();
        assert_eq!(new, ("eDP-1".to_string(), s(1920, 1080), Some(layout)));
        // A layout that cannot be read: the size is still put back.
        assert_eq!(parse("eDP-1 1920 1080 | what").unwrap().2, None);
        assert!(parse("eDP-1").is_err());
    }

    const MODES: [Size; 7] = [
        Size { width: 800, height: 600 },
        Size { width: 1024, height: 768 },
        Size { width: 1280, height: 720 },
        Size { width: 1280, height: 1024 },
        Size { width: 1366, height: 768 },
        Size { width: 1600, height: 900 },
        Size { width: 1920, height: 1080 },
    ];

    #[test]
    fn fills_the_area_best() {
        assert_eq!(choose(&MODES, s(1920, 1080)), Some(s(1920, 1080)));
        assert_eq!(choose(&MODES, s(2560, 1400)), Some(s(1920, 1080)));
        // A maximised window on a 1080p laptop: its own mode, shrunk by 6%.
        assert_eq!(choose(&MODES, s(1918, 1017)), Some(s(1920, 1080)));
        assert_eq!(choose(&MODES, s(1300, 1050)), Some(s(1280, 1024)));
        // Mint's virtual screen, a 1280x720 window: just larger rather than 800x600.
        let mint = [s(800, 600), s(1024, 768), s(1280, 768), s(1280, 800), s(1920, 1080)];
        assert_eq!(choose(&mint, s(1280, 720)), Some(s(1280, 768)));
        // PC-LABORATORIO's monitor, a 1100x728 window.
        let lab = [s(800, 600), s(1024, 768), s(1152, 864), s(1280, 720), s(1280, 1024)];
        assert_eq!(choose(&lab, s(1100, 728)), Some(s(1024, 768)));
    }

    #[test]
    fn a_failed_put_back_falls_back_to_the_registry_mode() {
        let recovered = std::cell::Cell::new(false);
        let done = put_back_or_recover(
            || Ok(()),
            || {
                recovered.set(true);
                Ok(())
            },
        );
        assert!(matches!(done, PutBack::Done));
        assert!(!recovered.get(), "no registry mode after a put back that worked");
        let fallback = put_back_or_recover(|| Err(anyhow::anyhow!("-1")), || Ok(()));
        assert!(matches!(fallback, PutBack::Recovered(e) if e.to_string() == "-1"));
        let neither = put_back_or_recover(|| Err(anyhow::anyhow!("-1")), || Err(anyhow::anyhow!("-1 again")));
        assert!(
            matches!(neither, PutBack::Failed(a, b) if a.to_string() == "-1" && b.to_string() == "-1 again")
        );
    }

    #[test]
    fn screens_left_changed_stay_in_the_state_file() {
        let display = r"\\.\DISPLAY1".to_string();
        assert_eq!(state_lines(Vec::<String>::new(), &[]), "");
        assert_eq!(state_lines(vec![display.clone()], &[]), format!("{display}\n"));
        // Left changed by an earlier session, and changed again now: once.
        let left = [display.clone(), "HDMI-1".to_string()];
        assert_eq!(state_lines(vec![display.clone()], &left), format!("{display}\nHDMI-1\n"));
        assert_eq!(state_lines(Vec::<String>::new(), &left), format!("{display}\nHDMI-1\n"));
    }

    #[test]
    fn exact_fit_wins() {
        assert_eq!(choose(&[s(1366, 768), s(1280, 720)], s(1280, 720)), Some(s(1280, 720)));
    }

    #[test]
    fn closest_shape_at_equal_size() {
        let modes = [s(1280, 800), s(1600, 640), s(1024, 1000)];
        // All the same area: the 16:10 window takes the 16:10 mode.
        assert_eq!(choose(&modes, s(1700, 1100)), Some(s(1280, 800)));
    }

    #[test]
    fn smallest_of_the_closest_shape_when_none_fits() {
        // A 4:3 area: 800x600 and 1024x768 are 4:3, the smallest.
        assert_eq!(choose(&MODES, s(480, 360)), Some(s(800, 600)));
        // A 5:4 area: 1280x1024 is 5:4, the 4:3 modes are 6% off.
        assert_eq!(choose(&MODES, s(500, 400)), Some(s(1280, 1024)));
        // A 16:9 area: 1280x720 (exactly 16:9), not 800x600.
        assert_eq!(choose(&MODES, s(640, 360)), Some(s(1280, 720)));
        // 1366x768 and 1360x768 are the same shape: the smaller.
        assert_eq!(choose(&[s(1366, 768), s(1360, 768), s(1024, 768)], s(640, 360)), Some(s(1360, 768)));
        let tiny = [s(320, 200), s(640, 480), s(800, 600), s(1024, 768)];
        assert_eq!(choose(&tiny, s(700, 500)), Some(s(800, 600)));
        assert_eq!(choose(&tiny[..2], s(500, 400)), Some(s(320, 200)));
        assert_eq!(choose(&[], s(500, 400)), None);
    }

    /// The Retina virtual screen of the Mac test of 2026-12-03 (CGVirtualDisplay,
    /// 1280x720 points at 2x): its usable 2x modes in pixels, a 1213x731 viewer area.
    /// 1600x1200 was taken before; 1920x1080 is the 16:9 one.
    #[test]
    fn mac_retina_modes_take_the_window_shape() {
        let mac = [s(1600, 1200), s(1920, 1080), s(2560, 1440)];
        assert_eq!(choose(&mac, s(1213, 731)), Some(s(1920, 1080)));
        // A 4:3 window keeps the 4:3 mode.
        assert_eq!(choose(&mac, s(1000, 750)), Some(s(1600, 1200)));
        // A MacBook Air panel (2560x1664) at 2x: 16:10-ish modes; a 16:9 window takes
        // the smallest of the shape closest to it.
        let air = [s(2048, 1330), s(2560, 1664), s(2940, 1912), s(3420, 2224)];
        assert_eq!(choose(&air, s(1213, 731)), Some(s(2048, 1330)));
        // A window large enough: the normal rule, unchanged.
        assert_eq!(choose(&mac, s(1920, 1050)), Some(s(1920, 1080)));
    }

    /// Windows: the modes of two 1080p monitors on Intel graphics (PC-STUDIO-NUC,
    /// read with the `resolution` tool, 2026-12-03), and small windows.
    #[test]
    fn windows_modes() {
        #[rustfmt::skip]
        let first = [
            s(320, 200), s(320, 240), s(400, 300), s(512, 384), s(640, 400), s(640, 480), s(720, 480),
            s(720, 576), s(800, 600), s(1024, 768), s(1152, 864), s(1280, 600), s(1280, 720),
            s(1280, 768), s(1280, 800), s(1280, 960), s(1280, 1024), s(1360, 768), s(1366, 768),
            s(1400, 1050), s(1440, 900), s(1600, 900), s(1680, 1050), s(1920, 1080),
        ];
        #[rustfmt::skip]
        let second = [
            s(640, 480), s(720, 480), s(720, 576), s(800, 600), s(1024, 768), s(1280, 720),
            s(1280, 960), s(1280, 1024), s(1440, 900), s(1680, 1050), s(1920, 1080),
        ];
        assert_eq!(choose(&first, s(1280, 720)), Some(s(1280, 720)));
        assert_eq!(choose(&first, s(1918, 1017)), Some(s(1920, 1080)));
        assert_eq!(choose(&first, s(1430, 890)), Some(s(1440, 900)));
        // Every mode of 800x600 and up too large: the window's shape (800x600 before).
        assert_eq!(choose(&first, s(600, 338)), Some(s(1280, 720)));
        assert_eq!(choose(&first, s(600, 375)), Some(s(1280, 800)));
        assert_eq!(choose(&first, s(600, 450)), Some(s(800, 600)));
        assert_eq!(choose(&second, s(600, 338)), Some(s(1280, 720)));
        // No 1280x800 there: the smallest 16:10 one.
        assert_eq!(choose(&second, s(600, 375)), Some(s(1440, 900)));
    }

    /// Linux X11: the modes of Mint's virtual screen (VM .197, 2026-12-03), and
    /// small windows: the same choices as the live test with the `resolution` tool.
    #[test]
    fn x11_modes() {
        #[rustfmt::skip]
        let x11 = [
            s(640, 480), s(800, 600), s(1024, 768), s(1280, 768), s(1280, 800), s(1280, 960),
            s(1280, 1024), s(1360, 768), s(1400, 1050), s(1440, 900), s(1600, 1200), s(1680, 1050),
            s(1792, 1344), s(1856, 1392), s(1920, 1080), s(1920, 1200), s(1920, 1440), s(2048, 1152),
            s(2560, 1080), s(3840, 2160), s(4096, 2160), s(5120, 2160),
        ];
        assert_eq!(choose(&x11, s(1280, 720)), Some(s(1360, 768)));
        assert_eq!(choose(&x11, s(1264, 840)), Some(s(1280, 800)));
        // Every mode too large: 16:9, 16:10 and 4:3 windows (800x600 for all before).
        assert_eq!(choose(&x11, s(600, 338)), Some(s(1360, 768)));
        assert_eq!(choose(&x11, s(600, 375)), Some(s(1280, 800)));
        assert_eq!(choose(&x11, s(600, 450)), Some(s(800, 600)));
    }
}
