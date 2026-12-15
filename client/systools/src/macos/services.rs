//! launchd services (launchctl(1)).
//!
//! - user scope: the gui/<uid> domain of the agent's account, or, run as root
//!   (LaunchDaemon), of the person at the console. Listed with `launchctl list`
//!   (as that person: `launchctl asuser <uid> launchctl list`).
//! - system scope: the system domain, `launchctl print system` (readable by
//!   anyone, changeable by root only: read-only otherwise).
//! - start: `launchctl kickstart <domain>/<label>`; restart: `kickstart -k`;
//!   stop: `launchctl kill 15 <domain>/<label>` (SIGTERM: a KeepAlive job is
//!   started again by launchd, as its plist asks). `bootout` would unload the
//!   job, which could not be started again from the list. No set_start.
//!
//! Tried on a Mac on 2026-12-02: restart (new PID) and stop (launchd starts it
//! again).

use super::parse;
use crate::Error;
use crate::common::{self, first_line, run};
use nuvira_proto::v1::{ServiceAction, ServiceList};
use std::os::unix::fs::MetadataExt;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(30);

fn euid() -> u32 {
    unsafe { libc::geteuid() }
}

/// The uid of the gui domain served: ours, or (as root) the console's owner.
fn gui_uid() -> Option<u32> {
    match euid() {
        0 => std::fs::metadata("/dev/console").ok().map(|m| m.uid()).filter(|u| *u != 0),
        uid => Some(uid),
    }
}

fn launchctl(args: &[&str]) -> Result<String, Error> {
    let (ok, out, err) = run("launchctl", args, TIMEOUT)?;
    if ok {
        return Ok(out);
    }
    let s = format!("{err}{out}").to_ascii_lowercase();
    Err(if s.contains("not privileged") || s.contains("not permitted") || s.contains("permission") {
        common::denied()
    } else if s.contains("could not find") || s.contains("no such process") {
        common::not_found()
    } else {
        common::failed(first_line(if err.trim().is_empty() { &out } else { &err }))
    })
}

pub fn list() -> Result<ServiceList, Error> {
    let root = euid() == 0;
    let mut services = Vec::new();
    match launchctl(&["print", "system"]) {
        Ok(out) => {
            let disabled =
                launchctl(&["print-disabled", "system"]).map(|o| parse::disabled(&o)).unwrap_or_default();
            services.extend(
                parse::print_services(&out).iter().map(|j| parse::service(j, &disabled, "system", root)),
            );
        }
        Err(e) => tracing::debug!(error = %e, "system tools: no launchd system domain"),
    }
    if let Some(uid) = gui_uid() {
        let uid_s = uid.to_string();
        let out =
            if root { launchctl(&["asuser", &uid_s, "launchctl", "list"]) } else { launchctl(&["list"]) };
        let domain = format!("gui/{uid}");
        let disabled =
            launchctl(&["print-disabled", &domain]).map(|o| parse::disabled(&o)).unwrap_or_default();
        match out {
            Ok(out) => {
                services.extend(parse::list(&out).iter().map(|j| parse::service(j, &disabled, "user", true)))
            }
            Err(e) => tracing::debug!(error = %e, "system tools: no launchd gui domain"),
        }
    }
    if services.is_empty() {
        return Err(common::failed("launchctl"));
    }
    tracing::debug!(count = services.len(), "system tools: services listed");
    Ok(ServiceList { services })
}

pub fn action(a: &ServiceAction) -> Result<String, Error> {
    let domain = if a.scope == "user" {
        format!("gui/{}", gui_uid().ok_or_else(common::not_found)?)
    } else {
        if euid() != 0 {
            return Err(common::denied());
        }
        "system".to_string()
    };
    let target = format!("{domain}/{}", a.name);
    // Exists? (`print` of a service fails with "Could not find service").
    launchctl(&["print", &target])?;
    match a.action.as_str() {
        "start" => launchctl(&["kickstart", &target])?,
        "restart" => launchctl(&["kickstart", "-k", &target])?,
        "stop" => launchctl(&["kill", "15", &target])?,
        _ => return Err(common::unsupported()),
    };
    tracing::info!(service = a.name, scope = a.scope, action = a.action, "system tools: service changed");
    Ok(a.name.clone())
}
