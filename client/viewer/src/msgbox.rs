//! Message boxes of the session window (end of the session, restart, hand-over),
//! shown with `rfd`, each on a thread of its own.
//!
//! On Linux `rfd` shows them with `zenity`, which KDE does not have: the box
//! failed without a word ("Failed to open zenity dialog", Kubuntu 2026-12-14)
//! and the question counted as not answered. Without zenity KDE's own `kdialog`
//! shows them. When no box can be shown at all the answer is `Cancel`: nothing is
//! confirmed (no restart, no hand-over) and a warning goes to the log.
//!
//! kdialog's box is attached to the session window (its transient), so a click
//! on the window does not hide it behind (Kubuntu 2026-12-21). `rfd` gives
//! zenity no parent: its boxes are not attached.

use rfd::{MessageButtons, MessageDialogResult, MessageLevel};

/// The session window a box belongs to: its X11 window ID (on Linux the
/// window is always X11's, through XWayland on a Wayland desktop), `None`
/// elsewhere.
pub type Parent = Option<u64>;

/// The [`Parent`] of boxes over `window`.
pub fn parent_of(window: &winit::window::Window) -> Parent {
    #[cfg(target_os = "linux")]
    {
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match window.window_handle().ok()?.as_raw() {
            // A c_ulong: u64 on 64-bit Linux, u32 elsewhere.
            #[allow(clippy::unnecessary_cast)]
            RawWindowHandle::Xlib(h) => Some(h.window as u64),
            RawWindowHandle::Xcb(h) => Some(u64::from(h.window.get())),
            _ => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = window;
        None
    }
}

/// Shows the box and waits for the answer; `Cancel` when it could not be shown.
pub fn show(
    parent: Parent,
    level: MessageLevel,
    title: String,
    text: String,
    buttons: MessageButtons,
) -> MessageDialogResult {
    #[cfg(not(target_os = "linux"))]
    let _ = parent;
    #[cfg(target_os = "linux")]
    if !on_path("zenity") {
        if on_path("kdialog") {
            return kdialog(parent, &level, &title, &text, &buttons);
        }
        tracing::warn!(
            "no zenity nor kdialog to show a message box: \"{title}\" not shown, nothing confirmed"
        );
        return MessageDialogResult::Cancel;
    }
    rfd::MessageDialog::new()
        .set_level(level)
        .set_title(title)
        .set_description(text)
        .set_buttons(buttons)
        .show()
}

/// Whether `program` is in a folder of `PATH`.
#[cfg(target_os = "linux")]
fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

#[cfg(target_os = "linux")]
fn kdialog(
    parent: Parent,
    level: &MessageLevel,
    title: &str,
    text: &str,
    buttons: &MessageButtons,
) -> MessageDialogResult {
    let args = kdialog_args(level, title, text, buttons);
    // Attached to the session window. That window is X11's, and a kdialog running
    // natively on Wayland ignores an X11 window's ID (Plasma 6.6: the box went
    // behind the window at a click and had a taskbar entry of its own), so it runs
    // on X11 too. If it cannot (no X11 plugin of Qt) it is shown again unattached.
    if let Some(parent) = parent
        && std::env::var_os("DISPLAY").is_some()
    {
        let status = std::process::Command::new("kdialog")
            .env("QT_QPA_PLATFORM", "xcb")
            .args(attach_args(parent))
            .args(&args)
            .status();
        match status {
            Ok(status) if is_answer(status.code()) => return kdialog_answer(status.code(), buttons),
            Ok(status) => {
                tracing::warn!("kdialog attached to the window failed ({status}): shown unattached")
            }
            Err(e) => {
                tracing::warn!("message box not shown with kdialog: {e}");
                return MessageDialogResult::Cancel;
            }
        }
    }
    match std::process::Command::new("kdialog").args(args).status() {
        Ok(status) => kdialog_answer(status.code(), buttons),
        Err(e) => {
            tracing::warn!("message box not shown with kdialog: {e}");
            MessageDialogResult::Cancel
        }
    }
}

/// kdialog's options that make its box the transient of X11 window `parent`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn attach_args(parent: u64) -> [String; 2] {
    ["--attach".to_string(), parent.to_string()]
}

/// Whether kdialog's exit code is a button's (0, 1, 2), not a failure: killed
/// (no code), or Qt that could not start.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_answer(code: Option<i32>) -> bool {
    matches!(code, Some(0..=2))
}

/// The arguments of `kdialog` for the box.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kdialog_args(level: &MessageLevel, title: &str, text: &str, buttons: &MessageButtons) -> Vec<String> {
    let warning = !matches!(level, MessageLevel::Info);
    let mut args = vec!["--title".to_string(), title.to_string()];
    let mut labels = |pairs: &[(&str, &String)]| {
        for (option, label) in pairs {
            args.push(option.to_string());
            args.push(label.to_string());
        }
    };
    let kind = match buttons {
        MessageButtons::Ok | MessageButtons::OkCustom(_) => match level {
            MessageLevel::Info => "--msgbox",
            MessageLevel::Warning => "--sorry",
            MessageLevel::Error => "--error",
        },
        MessageButtons::OkCancel | MessageButtons::YesNo => match warning {
            true => "--warningyesno",
            false => "--yesno",
        },
        MessageButtons::OkCancelCustom(ok, cancel) => {
            labels(&[("--yes-label", ok), ("--no-label", cancel)]);
            match warning {
                true => "--warningyesno",
                false => "--yesno",
            }
        }
        MessageButtons::YesNoCancel => "--warningyesnocancel",
        MessageButtons::YesNoCancelCustom(yes, no, cancel) => {
            labels(&[("--yes-label", yes), ("--no-label", no), ("--cancel-label", cancel)]);
            "--warningyesnocancel"
        }
    };
    if let MessageButtons::OkCustom(ok) = buttons {
        args.extend(["--ok-label".to_string(), ok.clone()]);
    }
    // kdialog's yes/no box with the labels of OK and Cancel: without the second
    // one the hand-over's Cancel read "No" (Kubuntu, 2026-12-20).
    if let MessageButtons::OkCancel = buttons {
        args.extend([
            "--yes-label".to_string(),
            "OK".to_string(),
            "--no-label".to_string(),
            nuvira_i18n::t("viewer.cancel"),
        ]);
    }
    args.extend([kind.to_string(), text.to_string()]);
    args
}

/// The answer from `kdialog`'s exit code: 0 the first button, 1 the second, 2
/// the third ("Cancel" of a yes/no/cancel box); anything else (killed, failed)
/// is `Cancel`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kdialog_answer(code: Option<i32>, buttons: &MessageButtons) -> MessageDialogResult {
    use MessageDialogResult as R;
    match (buttons, code) {
        (MessageButtons::Ok, Some(0)) => R::Ok,
        (MessageButtons::OkCustom(ok), Some(0)) => R::Custom(ok.clone()),
        (MessageButtons::OkCancel, Some(0)) => R::Ok,
        (MessageButtons::YesNo, Some(0)) => R::Yes,
        (MessageButtons::YesNo, Some(1)) => R::No,
        (MessageButtons::OkCancelCustom(first, second), Some(c)) => match c {
            0 => R::Custom(first.clone()),
            1 => R::Custom(second.clone()),
            _ => R::Cancel,
        },
        (MessageButtons::YesNoCancel, Some(0)) => R::Yes,
        (MessageButtons::YesNoCancel, Some(1)) => R::No,
        (MessageButtons::YesNoCancelCustom(yes, no, cancel), Some(c)) => match c {
            0 => R::Custom(yes.clone()),
            1 => R::Custom(no.clone()),
            2 => R::Custom(cancel.clone()),
            _ => R::Cancel,
        },
        _ => R::Cancel,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kdialog_boxes() {
        let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        // The end of the session: information or warning, one button.
        assert_eq!(
            kdialog_args(&MessageLevel::Info, "T", "ended", &MessageButtons::Ok),
            s(&["--title", "T", "--msgbox", "ended"])
        );
        assert_eq!(
            kdialog_args(&MessageLevel::Warning, "T", "lost", &MessageButtons::Ok),
            s(&["--title", "T", "--sorry", "lost"])
        );
        assert_eq!(kdialog_answer(Some(0), &MessageButtons::Ok), MessageDialogResult::Ok);
        // The restart: yes/no, or the three buttons with safe mode.
        assert_eq!(
            kdialog_args(&MessageLevel::Warning, "T", "restart?", &MessageButtons::YesNo),
            s(&["--title", "T", "--warningyesno", "restart?"])
        );
        assert_eq!(kdialog_answer(Some(0), &MessageButtons::YesNo), MessageDialogResult::Yes);
        assert_eq!(kdialog_answer(Some(1), &MessageButtons::YesNo), MessageDialogResult::No);
        let three = MessageButtons::YesNoCancelCustom("Restart".into(), "Safe mode".into(), "Cancel".into());
        assert_eq!(
            kdialog_args(&MessageLevel::Warning, "T", "restart?", &three),
            s(&[
                "--title",
                "T",
                "--yes-label",
                "Restart",
                "--no-label",
                "Safe mode",
                "--cancel-label",
                "Cancel",
                "--warningyesnocancel",
                "restart?"
            ])
        );
        assert_eq!(kdialog_answer(Some(0), &three), MessageDialogResult::Custom("Restart".into()));
        assert_eq!(kdialog_answer(Some(1), &three), MessageDialogResult::Custom("Safe mode".into()));
        assert_eq!(kdialog_answer(Some(2), &three), MessageDialogResult::Custom("Cancel".into()));
        // The hand-over: OK or cancel.
        assert_eq!(
            kdialog_args(&MessageLevel::Info, "T", "hand over?", &MessageButtons::OkCancel),
            s(&[
                "--title",
                "T",
                "--yes-label",
                "OK",
                "--no-label",
                &nuvira_i18n::t("viewer.cancel"),
                "--yesno",
                "hand over?"
            ])
        );
        assert_eq!(kdialog_answer(Some(0), &MessageButtons::OkCancel), MessageDialogResult::Ok);
        assert_eq!(kdialog_answer(Some(1), &MessageButtons::OkCancel), MessageDialogResult::Cancel);
    }

    /// A box that could not be shown, or was closed some other way, confirms nothing.
    #[test]
    fn kdialog_failures_confirm_nothing() {
        let three = MessageButtons::YesNoCancelCustom("Restart".into(), "Safe mode".into(), "Cancel".into());
        for code in [None, Some(127), Some(-1), Some(3)] {
            assert_eq!(kdialog_answer(code, &MessageButtons::YesNo), MessageDialogResult::Cancel, "{code:?}");
            assert_eq!(kdialog_answer(code, &three), MessageDialogResult::Cancel, "{code:?}");
            assert_eq!(
                kdialog_answer(code, &MessageButtons::OkCancel),
                MessageDialogResult::Cancel,
                "{code:?}"
            );
        }
    }

    #[test]
    fn kdialog_attached_to_the_window() {
        assert_eq!(attach_args(0x1200002), ["--attach".to_string(), "18874370".to_string()]);
        // A button: an answer. Killed, or Qt that could not start (aborted): shown again.
        assert!([Some(0), Some(1), Some(2)].into_iter().all(is_answer));
        assert!(![None, Some(3), Some(134), Some(-1)].into_iter().any(is_answer));
    }
}
