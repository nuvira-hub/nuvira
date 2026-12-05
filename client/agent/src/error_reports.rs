//! Error reports through the agent (nuvira-pro docs/internal/55-error-reports.md,
//! layers 2 and 3): the crash files of the service's agent's data folder, and those the app
//! hands over ([`crate::AgentCommand::SendErrorReports`]), go to the device's
//! server on the signalling connection, when the server keeps them (feature
//! [`nuvira_reports::SERVER_FEATURE`]), it is not NuviraHub's public server and
//! error reports are on for this computer. The service's agent also sends its
//! folder's files to the NuviraHub developers, with that consent.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use nuvira_reports::{Choice, Effective, Rules, consent, queue};
use tracing::{info, warn};

use crate::{AgentEvent, ErrorReportItem, SessionContext};

/// The data folder whose crash files and choice this agent follows: where its
/// program writes its crash files (`nuvira_transport::identity::data_dir`: the
/// service's folder for the Windows service's agent, the person's for a person's
/// agent on Linux and macOS, also when its key is a copy elsewhere). Tests: the
/// context's folder.
pub(crate) fn folder(ctx: &SessionContext) -> std::path::PathBuf {
    if cfg!(test) { ctx.access_dir.clone() } else { nuvira_transport::identity::data_dir() }
}

/// What holds for this agent's data folder: the copy of the choice there (the
/// person's, or the service's copy), the computer's policies, the server's rules.
pub(crate) fn effective(ctx: &SessionContext) -> Effective {
    let server = Rules::of_policy(&ctx.policy.lock().expect("policy"));
    consent::effective(Choice::load(&folder(ctx)).as_ref(), consent::os_rules(), server)
}

/// The crash files the root part of a managed Linux or macOS installation put
/// next to this agent's key (its daemon's own, which it cannot send: no server
/// connection; rented Mac, 2026-12-05): `crashes` in the folder of the key it
/// handed over. Each goes once: removed when the server kept it.
fn handed_reports(ctx: &SessionContext) -> Vec<(std::path::PathBuf, nuvira_reports::Report)> {
    if ctx.access_dir == folder(ctx) {
        return Vec::new();
    }
    let scrub = nuvira_reports::filter::Scrub::here();
    queue::crash_files(&ctx.access_dir.join("crashes"))
        .into_iter()
        .filter_map(|path| nuvira_reports::Report::read(&path).map(|r| (path, r.filtered(&scrub))))
        .collect()
}

enum Source {
    /// A crash file of this agent's folder, by name.
    Own(String),
    /// A crash file of the system's parts handed to this agent (its path).
    Handed(std::path::PathBuf),
    /// Handed over by the app: it is told when the server kept it.
    App,
}

/// The reports on their way to the server during one signalling connection.
#[derive(Default)]
pub(crate) struct Outbox {
    /// The server keeps them and may get them.
    open: bool,
    queue: VecDeque<nuvira_proto::v1::ErrorReport>,
    pending: HashMap<String, Source>,
}

impl Outbox {
    /// At the registration: the folder's reports not sent yet, if they may go.
    pub(crate) fn registered(ctx: &SessionContext, server_name: &str, features: &[String]) -> Outbox {
        let supported = features.iter().any(|f| f == nuvira_reports::SERVER_FEATURE);
        let public = nuvira_reports::is_public_server(server_name);
        let mut outbox = Outbox { open: supported && !public, ..Default::default() };
        if !outbox.open {
            return outbox;
        }
        // The app's own agent: the app hands over its folder's reports itself.
        if !ctx.unattended || !effective(ctx).send {
            return outbox;
        }
        let reports = nuvira_reports::for_server(&folder(ctx));
        if !reports.is_empty() {
            info!(count = reports.len(), "error reports to the server");
        }
        for (name, report) in reports {
            outbox.pending.insert(report.id.clone(), Source::Own(name));
            outbox.queue.push_back(report.to_proto());
        }
        let handed = handed_reports(ctx);
        if !handed.is_empty() {
            info!(count = handed.len(), "error reports of the computer's service to the server");
        }
        for (path, report) in handed {
            outbox.pending.insert(report.id.clone(), Source::Handed(path));
            outbox.queue.push_back(report.to_proto());
        }
        outbox
    }

    /// The app's reports (already filtered by it), unless the rules say no.
    pub(crate) fn add_from_app(&mut self, ctx: &SessionContext, reports: Vec<ErrorReportItem>) {
        if !self.open || reports.is_empty() {
            return;
        }
        let server = Rules::of_policy(&ctx.policy.lock().expect("policy"));
        let os = consent::os_rules();
        if os.send == nuvira_reports::Rule::Off
            || (os.send == nuvira_reports::Rule::User && server.send == nuvira_reports::Rule::Off)
        {
            info!("error reports of the app not sent: turned off by the administrator");
            return;
        }
        info!(count = reports.len(), "error reports of the app to the server");
        for r in reports {
            self.pending.insert(r.id.clone(), Source::App);
            self.queue.push_back(r.into());
        }
    }

    pub(crate) fn has_next(&self) -> bool {
        !self.queue.is_empty()
    }

    pub(crate) fn next(&mut self) -> Option<nuvira_proto::v1::ErrorReport> {
        self.queue.pop_front()
    }

    /// The server kept the report `id`.
    pub(crate) fn stored(&mut self, ctx: &SessionContext, id: &str) {
        match self.pending.remove(id) {
            Some(Source::Own(name)) => {
                info!(file = name, "error report kept by the server");
                queue::mark_sent(&nuvira_reports::crash_dir(&folder(ctx)), &name, queue::Leg::Server);
            }
            Some(Source::Handed(path)) => {
                info!(file = %path.display(), "error report of the computer's service kept by the server");
                let _ = std::fs::remove_file(path);
            }
            Some(Source::App) => {
                let _ = ctx.events.send(AgentEvent::ErrorReportStored { id: id.to_string() });
            }
            None => {}
        }
    }
}

/// The person changed the choice in the app (`stored`: the app's choice as it
/// had it, sent at each connection): kept in this agent's data folder, the
/// service's copy when it is the service's agent. An installation's choice not
/// changed in the app since wins over the app's stored one: the app takes it.
/// A change made now brings the app's installation ID, kept here too; at a
/// connection the app takes this folder's instead (the event's `installation`).
pub(crate) fn keep_choice(ctx: &SessionContext, send: bool, project: bool, stored: bool, installation: &str) {
    let current = Choice::load(&folder(ctx)).unwrap_or_default();
    if stored && current.installer {
        if current.send != send || current.project != (project && send) {
            info!(
                send = current.send,
                project = current.project,
                "error reports: the installation's choice kept over the app's"
            );
        }
        let _ = ctx.events.send(AgentEvent::ErrorReportsChoice {
            send: current.send,
            project: current.project,
            installer: true,
            installation: current.installation,
        });
        return;
    }
    let apps_id = (!stored && send && nuvira_reports::consent::is_installation_id(installation))
        .then(|| installation.to_string())
        .filter(|id| *id != current.installation);
    let same = current.send == send && current.project == (project && send) && !current.installer;
    if same && apps_id.is_none() {
        return;
    }
    let mut choice = current.with(send, project);
    if let Some(id) = apps_id {
        choice.installation = id;
    }
    match choice.save(&folder(ctx)) {
        Ok(()) => info!(
            send = choice.send,
            project = choice.project,
            "error reports chosen by the person at the PC"
        ),
        Err(e) => warn!("error reports' choice not saved: {e}"),
    }
    let _ = ctx.events.send(AgentEvent::ErrorReportsChoice {
        send: choice.send,
        project: choice.project,
        installer: false,
        installation: choice.installation,
    });
}

/// The service's agent: its folder's reports to the NuviraHub developers, now
/// and then (a failure waits longer each time, `queue::failed`).
pub(crate) fn spawn_project_sender(ctx: Arc<SessionContext>) {
    tokio::spawn(async move {
        // After the start, not in its way.
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            let effective = effective(&ctx);
            if effective.project {
                let installation = Choice::load(&folder(&ctx)).map(|c| c.installation).unwrap_or_default();
                nuvira_reports::send_to_project(&folder(&ctx), &effective, &installation).await;
            }
            tokio::time::sleep(Duration::from_secs(10 * 60)).await;
        }
    });
}

impl From<ErrorReportItem> for nuvira_proto::v1::ErrorReport {
    fn from(r: ErrorReportItem) -> Self {
        nuvira_proto::v1::ErrorReport {
            id: r.id,
            component: r.component,
            version: r.version,
            os: r.os,
            time: r.time,
            message: r.message,
            location: r.location,
            text: r.text,
        }
    }
}

impl From<&nuvira_reports::Report> for ErrorReportItem {
    fn from(r: &nuvira_reports::Report) -> Self {
        let p = r.to_proto();
        ErrorReportItem {
            id: p.id,
            component: p.component,
            version: p.version,
            os: p.os,
            time: p.time,
            message: p.message,
            location: p.location,
            text: p.text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gate::gate_characterisation::fixture;

    fn crash(dir: &std::path::Path, at_ms: u64) {
        let c = nuvira_crashlog::Crash {
            component: "agent",
            version: "0.99.9",
            os: "Windows 10.0.26300 x86_64".into(),
            time: std::time::UNIX_EPOCH + Duration::from_millis(at_ms),
            uptime_s: 1,
            pid: 7,
            thread: "main".into(),
            message: "boom".into(),
            location: Some("client/agent/src/lib.rs:1:1".into()),
            backtrace: "   0: main".into(),
            native: Default::default(),
            log: vec![],
        };
        nuvira_crashlog::write(&nuvira_reports::crash_dir(dir), &c).unwrap();
    }

    fn features() -> Vec<String> {
        vec![nuvira_reports::SERVER_FEATURE.to_string()]
    }

    fn choose(dir: &std::path::Path, send: bool) {
        Choice::default().with(send, false).save(dir).unwrap();
    }

    #[test]
    fn only_to_a_server_that_keeps_them_and_not_the_public_one() {
        let f = fixture("reports-open", true, false, None);
        crash(&f.ctx.access_dir, 1_796_379_330_000);
        choose(&f.ctx.access_dir, true);
        assert!(!Outbox::registered(&f.ctx, "nuvira.example.com", &[]).has_next(), "old server");
        assert!(!Outbox::registered(&f.ctx, "connect.nuvirahub.dev", &features()).has_next(), "public");
        let mut o = Outbox::registered(&f.ctx, "nuvira.example.com", &features());
        let sent = o.next().expect("the report");
        assert_eq!(sent.component, "agent");
        assert!(!o.has_next());
        // Kept by the server: marked, not sent again at the next registration.
        o.stored(&f.ctx, &sent.id);
        assert!(!Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
    }

    #[test]
    fn the_server_rules_decide_above_the_person() {
        let f = fixture("reports-rules", true, false, None);
        crash(&f.ctx.access_dir, 1_796_379_330_000);
        // The person said no: nothing, unless the rules force it on.
        choose(&f.ctx.access_dir, false);
        assert!(!Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
        f.ctx.policy.lock().unwrap().error_reports = nuvira_reports::Rule::On.to_proto();
        assert!(Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
        // The person said yes, the rules say off.
        choose(&f.ctx.access_dir, true);
        f.ctx.policy.lock().unwrap().error_reports = nuvira_reports::Rule::Off.to_proto();
        assert!(!Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
        // Rule taken away: the person's choice again.
        f.ctx.policy.lock().unwrap().error_reports = nuvira_reports::Rule::User.to_proto();
        assert!(Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
    }

    #[test]
    fn the_apps_own_agent_leaves_its_folder_to_the_app() {
        // Not unattended: the app hands its reports over itself.
        let f = fixture("reports-app", false, false, None);
        crash(&f.ctx.access_dir, 1_796_379_330_000);
        choose(&f.ctx.access_dir, true);
        assert!(!Outbox::registered(&f.ctx, "nuvira.example.com", &features()).has_next());
    }

    #[test]
    fn the_apps_reports() {
        let mut f = fixture("reports-handed", false, false, None);
        let item = ErrorReportItem {
            id: "abc".into(),
            component: "viewer".into(),
            version: "0.99.9".into(),
            os: "Windows".into(),
            time: 1,
            message: "m".into(),
            location: "l".into(),
            text: "t".into(),
        };
        let mut closed = Outbox::registered(&f.ctx, "nuvira.example.com", &[]);
        closed.add_from_app(&f.ctx, vec![item.clone()]);
        assert!(!closed.has_next(), "a server that does not keep them");
        let mut o = Outbox::registered(&f.ctx, "nuvira.example.com", &features());
        f.ctx.policy.lock().unwrap().error_reports = nuvira_reports::Rule::Off.to_proto();
        o.add_from_app(&f.ctx, vec![item.clone()]);
        assert!(!o.has_next(), "turned off by the rules");
        f.ctx.policy.lock().unwrap().error_reports = nuvira_reports::Rule::User.to_proto();
        o.add_from_app(&f.ctx, vec![item.clone()]);
        let sent = o.next().unwrap();
        assert_eq!((sent.id.as_str(), sent.text.as_str()), ("abc", "t"));
        o.stored(&f.ctx, "abc");
        let mut told = false;
        while let Ok(e) = f.events.try_recv() {
            told |= matches!(e, AgentEvent::ErrorReportStored { ref id } if id == "abc");
        }
        assert!(told, "the app is told");
    }

    #[test]
    fn the_choice_is_kept_in_the_agents_folder() {
        let mut f = fixture("reports-choice", true, false, None);
        keep_choice(&f.ctx, true, true, false, "");
        let c = Choice::load(&f.ctx.access_dir).unwrap();
        assert!(c.send && c.project && c.installation.len() == 32);
        // The app is told the ID, to send with the same one.
        let told = std::iter::from_fn(|| f.events.try_recv().ok()).find_map(|e| match e {
            AgentEvent::ErrorReportsChoice { installation, .. } => Some(installation),
            _ => None,
        });
        assert_eq!(told.as_deref(), Some(c.installation.as_str()));
        keep_choice(&f.ctx, false, true, false, "");
        let c = Choice::load(&f.ctx.access_dir).unwrap();
        assert!(!c.send && !c.project);
        let told = std::iter::from_fn(|| f.events.try_recv().ok()).find_map(|e| match e {
            AgentEvent::ErrorReportsChoice { installation, .. } => Some(installation),
            _ => None,
        });
        assert_eq!(told.as_deref(), Some(""));
    }

    /// One installation ID per computer: a change made in the app brings its ID,
    /// kept by the service's agent; the stored choice at a connection does not.
    #[test]
    fn the_apps_installation_id_is_kept_with_a_change() {
        let f = fixture("reports-app-id", true, false, None);
        let app_id = "c".repeat(32);
        keep_choice(&f.ctx, true, false, false, &app_id);
        assert_eq!(Choice::load(&f.ctx.access_dir).unwrap().installation, app_id);
        // Already on, the app's new ID (it had none of the agent's): taken.
        let other = "d".repeat(32);
        keep_choice(&f.ctx, true, false, false, &other);
        assert_eq!(Choice::load(&f.ctx.access_dir).unwrap().installation, other);
        // At a connection (stored): this folder's stays, the app takes it.
        keep_choice(&f.ctx, true, false, true, &app_id);
        assert_eq!(Choice::load(&f.ctx.access_dir).unwrap().installation, other);
        // Not an installation ID: a new one of its own.
        keep_choice(&f.ctx, false, false, false, "");
        keep_choice(&f.ctx, true, false, false, "123456789");
        let c = Choice::load(&f.ctx.access_dir).unwrap();
        assert!(c.send && c.installation.len() == 32 && c.installation != other);
        // Off: none, whatever the app says.
        keep_choice(&f.ctx, false, false, false, &app_id);
        assert!(Choice::load(&f.ctx.access_dir).unwrap().installation.is_empty());
    }

    /// The setup's boxes checked after the person chose in the app: the app's
    /// stored choice, sent again at its connection, does not undo them; the app
    /// is told to take them. A change made in the app afterwards wins.
    #[test]
    fn the_installations_choice_wins_over_the_apps_stored_one() {
        let mut f = fixture("reports-installer", true, false, None);
        let installed = Choice { installer: true, ..Choice::default().with(true, true) };
        installed.save(&f.ctx.access_dir).unwrap();
        while f.events.try_recv().is_ok() {}
        keep_choice(&f.ctx, true, false, true, "");
        let c = Choice::load(&f.ctx.access_dir).unwrap();
        assert!(c.send && c.project && c.installer, "kept: {c:?}");
        let mut told = None;
        while let Ok(e) = f.events.try_recv() {
            if let AgentEvent::ErrorReportsChoice { send, project, installer, installation } = e {
                told = Some((send, project, installer, installation));
            }
        }
        assert_eq!(
            told,
            Some((true, true, true, installed.installation.clone())),
            "the app is given the installation's choice and ID"
        );
        // Changed in the app: kept, no longer the installation's.
        keep_choice(&f.ctx, true, false, false, "");
        let c = Choice::load(&f.ctx.access_dir).unwrap();
        assert!(c.send && !c.project && !c.installer);
        // The same choice confirmed in the app clears the mark too.
        let installed = Choice { installer: true, ..Choice::default().with(true, false) };
        installed.save(&f.ctx.access_dir).unwrap();
        keep_choice(&f.ctx, true, false, false, "");
        assert!(!Choice::load(&f.ctx.access_dir).unwrap().installer);
        // Without the mark the app's stored choice is kept as before.
        keep_choice(&f.ctx, false, false, true, "");
        assert!(!Choice::load(&f.ctx.access_dir).unwrap().send);
    }
}
