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

/// What holds for this agent's data folder: the copy of the choice there (the
/// person's, or the service's copy), the computer's policies, the server's rules.
pub(crate) fn effective(ctx: &SessionContext) -> Effective {
    let server = Rules::of_policy(&ctx.policy.lock().expect("policy"));
    consent::effective(Choice::load(&ctx.access_dir).as_ref(), consent::os_rules(), server)
}

enum Source {
    /// A crash file of this agent's folder, by name.
    Own(String),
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
        let reports = nuvira_reports::for_server(&ctx.access_dir);
        if !reports.is_empty() {
            info!(count = reports.len(), "error reports to the server");
        }
        for (name, report) in reports {
            outbox.pending.insert(report.id.clone(), Source::Own(name));
            outbox.queue.push_back(report.to_proto());
        }
        outbox
    }

    /// The app's reports (already filtered by it), unless the rules say no.
    pub(crate) fn from_app(&mut self, ctx: &SessionContext, reports: Vec<ErrorReportItem>) {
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
                queue::mark_sent(&nuvira_reports::crash_dir(&ctx.access_dir), &name, queue::Leg::Server);
            }
            Some(Source::App) => {
                let _ = ctx.events.send(AgentEvent::ErrorReportStored { id: id.to_string() });
            }
            None => {}
        }
    }
}

/// The person (or the installation) changed the choice: kept in this agent's
/// data folder, the service's copy when it is the service's agent.
pub(crate) fn keep_choice(ctx: &SessionContext, send: bool, project: bool) {
    let current = Choice::load(&ctx.access_dir).unwrap_or_default();
    if current.send == send && current.project == (project && send) {
        return;
    }
    let choice = current.with(send, project);
    match choice.save(&ctx.access_dir) {
        Ok(()) => info!(
            send = choice.send,
            project = choice.project,
            "error reports chosen by the person at the PC"
        ),
        Err(e) => warn!("error reports' choice not saved: {e}"),
    }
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
                let installation = Choice::load(&ctx.access_dir).map(|c| c.installation).unwrap_or_default();
                nuvira_reports::send_to_project(&ctx.access_dir, &effective, &installation).await;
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
