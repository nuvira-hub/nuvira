//! The rules of a session: the server's, with the limits of each session on top, the
//! lock of the computer at its end, and what switch sides allows.

use std::sync::atomic::Ordering;

use tracing::{info, warn};

use crate::{AgentEvent, Request, SessionContext, lock};

pub(crate) fn set_policy(ctx: &SessionContext, policy: nuvira_proto::v1::Policy) {
    info!(
        confirm_always = policy.confirm_always,
        no_files = policy.no_files,
        no_clipboard = policy.no_clipboard,
        no_privacy = policy.no_privacy,
        no_terminal = policy.no_terminal,
        no_tunnel = policy.no_tunnel,
        no_print = policy.no_print,
        record_always = policy.record_always,
        no_resolution = policy.no_resolution,
        no_audio = policy.no_audio,
        no_lan_discovery = policy.no_lan_discovery,
        no_lan_direct = policy.no_lan_direct,
        no_system_tools = policy.no_system_tools,
        no_camera = policy.no_camera,
        no_credentials = policy.no_credentials,
        no_elevate = policy.no_elevate,
        no_tray = policy.no_tray,
        error_reports = policy.error_reports,
        error_reports_project = policy.error_reports_project,
        "rules of the server"
    );
    // The app shows the setting of the recordings locked when the rules want them.
    let _ = ctx.events.send(AgentEvent::Rules {
        recording_required: policy.record_always,
        lock_required: policy.lock_on_end,
        idle_minutes: policy.idle_minutes,
        lan_off: policy.no_lan_discovery,
        no_tray: policy.no_tray,
        error_rules: nuvira_reports::Rules::of_policy(&policy),
    });
    // In force before it is written: a slow disk (an antivirus) must not hold it up.
    *ctx.policy.lock().expect("policy") = policy;
    crate::lan::keep_policy(ctx, &policy);
    ctx.lan_wake.notify_one();
}

/// The rules and the limits of a session together: every limit of either holds.
pub(crate) fn merge_limits(
    a: nuvira_proto::v1::Policy,
    b: &nuvira_proto::v1::Policy,
) -> nuvira_proto::v1::Policy {
    nuvira_proto::v1::Policy {
        confirm_always: a.confirm_always || b.confirm_always,
        no_files: a.no_files || b.no_files,
        no_clipboard: a.no_clipboard || b.no_clipboard,
        no_privacy: a.no_privacy || b.no_privacy,
        no_terminal: a.no_terminal || b.no_terminal,
        no_tunnel: a.no_tunnel || b.no_tunnel,
        no_print: a.no_print || b.no_print,
        record_always: a.record_always || b.record_always,
        no_input: a.no_input || b.no_input,
        no_restart: a.no_restart || b.no_restart,
        no_record: a.no_record || b.no_record,
        no_resolution: a.no_resolution || b.no_resolution,
        no_audio: a.no_audio || b.no_audio,
        lock_on_end: a.lock_on_end || b.lock_on_end,
        idle_minutes: shorter_idle(a.idle_minutes, b.idle_minutes),
        no_microphone: a.no_microphone || b.no_microphone,
        no_system_tools: a.no_system_tools || b.no_system_tools,
        no_camera: a.no_camera || b.no_camera,
        no_credentials: a.no_credentials || b.no_credentials,
        no_elevate: a.no_elevate || b.no_elevate,
        // A rule of the computer, not of a session: the server's stays.
        no_lan_discovery: a.no_lan_discovery,
        no_lan_direct: a.no_lan_direct,
        no_tray: a.no_tray,
        error_reports: a.error_reports,
        error_reports_project: a.error_reports_project,
    }
}

/// The shorter of two idle limits in minutes (0: none).
pub(crate) fn shorter_idle(a: u32, b: u32) -> u32 {
    match (a, b) {
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
    }
}

/// Whether the computer is locked when the session in progress ends: by the
/// computer's setting, the server's rules (with this session's limits) or the
/// viewer's request.
pub(crate) fn lock_wanted(ctx: &SessionContext, request: &Request) -> (bool, bool) {
    let forced = ctx.lock_on_end.load(Ordering::Relaxed)
        || merge_limits(*ctx.policy.lock().expect("policy"), &request.limits).lock_on_end;
    (forced || ctx.lock_asked.load(Ordering::Relaxed), forced)
}

/// At the end of a session (not a guest's): locks the computer when wanted, unless
/// the session was handed over (the guest carries on) or the computer is restarting.
pub(crate) fn lock_after(ctx: &SessionContext, request: &Request, connected: bool) {
    let (wanted, _) = lock_wanted(ctx, request);
    ctx.lock_asked.store(false, Ordering::Relaxed);
    if !wanted || !connected || !lock::available() {
        return;
    }
    if ctx.restarting.lock().expect("restarting").is_some() {
        info!("not locked: the computer is restarting");
        return;
    }
    if ctx.handover.lock().expect("handover").is_some() {
        info!("not locked: the session was handed over");
        return;
    }
    if ctx.elevation.as_ref().is_some_and(|e| e.replaced()) {
        info!("not locked: the session goes on as administrator");
        return;
    }
    match lock::lock() {
        Ok(()) => info!("computer locked at the end of the session"),
        Err(e) => warn!("computer not locked at the end of the session: {e:#}"),
    }
}

/// What the person at the controlled computer can do on the technician's: see and
/// use the screen; no files, clipboard, terminal, tunnels, printing, recording,
/// privacy mode, restart, resolution, sound, system tools, camera or saved credentials.
pub(crate) fn reverse_policy() -> nuvira_proto::v1::Policy {
    nuvira_proto::v1::Policy {
        no_files: true,
        no_clipboard: true,
        no_privacy: true,
        no_terminal: true,
        no_tunnel: true,
        no_print: true,
        no_record: true,
        no_restart: true,
        no_resolution: true,
        no_audio: true,
        no_system_tools: true,
        no_camera: true,
        no_credentials: true,
        no_elevate: true,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nuvira_proto::v1::Policy;

    /// No system tools: by the server's rules or by the session's limits; never
    /// when the sides are switched. An older server never sets it.
    #[test]
    fn no_system_tools_merged() {
        let rule = Policy { no_system_tools: true, ..Default::default() };
        assert!(merge_limits(rule, &Policy::default()).no_system_tools);
        assert!(merge_limits(Policy::default(), &rule).no_system_tools);
        assert!(!merge_limits(Policy::default(), &Policy::default()).no_system_tools);
        assert!(reverse_policy().no_system_tools);
    }

    /// New rules, and the list of who may connect, hold at once, also while what is
    /// kept for the local network cannot be written yet.
    #[test]
    fn in_force_before_written() {
        let f = crate::gate::gate_characterisation::fixture("policy-first", true, false, None);
        let ctx = &f.ctx;
        std::thread::scope(|s| {
            // Both ask which server the files are for: held up here.
            let slow_disk = ctx.lan_id.lock().unwrap();
            s.spawn(|| set_policy(ctx, Policy { no_elevate: true, ..Default::default() }));
            let access = nuvira_proto::v1::ConsoleAccess { on: true, viewer_ids: Vec::new() };
            s.spawn(|| crate::lan::set_console_access(ctx, Some(access)));
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let in_force = || ctx.policy.lock().unwrap().no_elevate && !crate::lan::console_allows(ctx, "123456789");
            while !in_force() && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            let held = in_force();
            drop(slow_disk);
            assert!(held, "waited for the disk");
        });
    }

    /// No "continue as administrator": the same, by the rules or the session's limits.
    #[test]
    fn no_elevate_merged() {
        let rule = Policy { no_elevate: true, ..Default::default() };
        assert!(merge_limits(rule, &Policy::default()).no_elevate);
        assert!(merge_limits(Policy::default(), &rule).no_elevate);
        assert!(!merge_limits(Policy::default(), &Policy::default()).no_elevate);
        assert!(reverse_policy().no_elevate);
    }

    /// No remote camera: the same, by the rules or the session's limits.
    #[test]
    fn no_camera_merged() {
        let rule = Policy { no_camera: true, ..Default::default() };
        assert!(merge_limits(rule, &Policy::default()).no_camera);
        assert!(merge_limits(Policy::default(), &rule).no_camera);
        assert!(!merge_limits(Policy::default(), &Policy::default()).no_camera);
        assert!(reverse_policy().no_camera);
    }

    /// No saved credentials (S6): the same.
    #[test]
    fn no_credentials_merged() {
        let rule = Policy { no_credentials: true, ..Default::default() };
        assert!(merge_limits(rule, &Policy::default()).no_credentials);
        assert!(merge_limits(Policy::default(), &rule).no_credentials);
        assert!(!merge_limits(Policy::default(), &Policy::default()).no_credentials);
        assert!(reverse_policy().no_credentials);
    }
}
