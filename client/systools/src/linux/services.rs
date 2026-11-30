//! systemd services: the system units and the units of the user's manager,
//! through `systemctl` (see parse.rs for why `show` and not JSON or D-Bus).
//!
//! Changing system units needs root (the user service is not root: they are
//! listed read-only and an action is `@system.denied`, never a polkit prompt:
//! `--no-ask-password`). Run as root, the user's units are not listed.

use super::parse;
use crate::Error;
use crate::common::{self, first_line, run};
use nuvira_proto::v1::{ServiceAction, ServiceInfo, ServiceList};
use std::time::Duration;

const LIST_TIMEOUT: Duration = Duration::from_secs(20);
const ACTION_TIMEOUT: Duration = Duration::from_secs(60);

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

fn systemd() -> bool {
    std::path::Path::new("/run/systemd/system").exists()
}

fn systemctl(scope: &str, args: &[&str], timeout: Duration) -> Result<String, Error> {
    let mut all = vec![if scope == "user" { "--user" } else { "--system" }, "--no-pager"];
    all.extend_from_slice(args);
    let (ok, out, err) = run("systemctl", &all, timeout)?;
    if ok { Ok(out) } else { Err(error(&err)) }
}

fn error(stderr: &str) -> Error {
    let s = stderr.to_ascii_lowercase();
    if s.contains("access denied")
        || s.contains("interactive authentication required")
        || s.contains("not permitted")
        || s.contains("permission denied")
    {
        common::denied()
    } else if s.contains("not found") || s.contains("not loaded") || s.contains("no such") {
        common::not_found()
    } else {
        common::failed(first_line(stderr))
    }
}

fn scope_list(scope: &str, can_change: bool) -> Result<Vec<ServiceInfo>, Error> {
    let files = systemctl(scope, &["list-unit-files", "--type=service", "--no-legend"], LIST_TIMEOUT)?;
    let units =
        systemctl(scope, &["list-units", "--type=service", "--all", "--no-legend", "--plain"], LIST_TIMEOUT)?;
    let names = parse::unit_names(&files, &units);
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let mut args = vec!["show", "-p", parse::PROPERTIES, "--"];
    args.extend(names.iter().map(String::as_str));
    let out = systemctl(scope, &args, LIST_TIMEOUT)?;
    Ok(parse::show_blocks(&out).iter().filter_map(|b| parse::service(b, scope, can_change)).collect())
}

pub fn list() -> Result<ServiceList, Error> {
    if !systemd() {
        return Err(common::unsupported());
    }
    let root = is_root();
    let mut services = scope_list("system", root)?;
    if !root {
        match scope_list("user", true) {
            Ok(user) => services.extend(user),
            // No user manager (no session bus): the system units only.
            Err(e) => tracing::debug!(error = %e, "system tools: no user units"),
        }
    }
    tracing::debug!(count = services.len(), "system tools: services listed");
    Ok(ServiceList { services })
}

pub fn action(a: &ServiceAction) -> Result<String, Error> {
    if !systemd() {
        return Err(common::unsupported());
    }
    let scope = if a.scope == "user" { "user" } else { "system" };
    if a.action == "set_start" {
        return Err(common::unsupported());
    }
    // System units need root; the user's units are not served as root.
    if (scope == "system") != is_root() {
        return Err(common::denied());
    }
    let out = systemctl(scope, &["show", "-p", parse::PROPERTIES, "--", &a.name], LIST_TIMEOUT)?;
    let info = parse::show_blocks(&out)
        .first()
        .and_then(|b| parse::service(b, scope, true))
        .ok_or_else(common::not_found)?;
    systemctl(scope, &["--no-ask-password", &a.action, "--", &info.name], ACTION_TIMEOUT)?;
    tracing::info!(service = info.name, scope, action = a.action, "system tools: service changed");
    Ok(info.display_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads only: system units (and the user's when not root).
    #[test]
    fn lists_services() {
        if !systemd() {
            return;
        }
        let list = list().unwrap();
        let system: Vec<_> = list.services.iter().filter(|s| s.scope == "system").collect();
        assert!(system.len() > 10, "{}", system.len());
        let journald = system.iter().find(|s| s.name == "systemd-journald.service").expect("journald");
        assert_eq!(journald.state, "running");
        assert!(journald.pid > 1);
        assert_eq!(journald.can_change, is_root());
        if !is_root() {
            assert!(list.services.iter().any(|s| s.scope == "user" && s.can_change));
        }
    }

    #[test]
    fn refusals() {
        if !systemd() {
            return;
        }
        let a = |name: &str, scope: &str, action: &str| ServiceAction {
            name: name.into(),
            scope: scope.into(),
            action: action.into(),
            start: String::new(),
        };
        if !is_root() {
            assert_eq!(action(&a("systemd-journald.service", "system", "stop")), Err(common::denied()));
            assert_eq!(action(&a("no-such-unit-xyz.service", "user", "start")), Err(common::not_found()));
        }
        assert_eq!(action(&a("x.service", "user", "set_start")), Err(common::unsupported()));
        assert_eq!(crate::service_action(&a("nuvira-agent.service", "user", "stop")), Err(common::denied()));
    }
}
