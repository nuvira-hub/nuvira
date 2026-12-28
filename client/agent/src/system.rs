//! System tools (docs/internal S2 in nuvira-pro): the processes, the services and
//! the system logs of this computer, served on a bidirectional stream of the viewer
//! that starts with `StreamOpen.system`. The viewer sends `SystemRequest`s, the
//! agent answers each with a `SystemAnswer` of the same id, in order.
//!
//! The work is done by `nuvira_systools` (blocking calls, on the blocking threads).
//! Whether the tools are allowed is checked at every request: the server's rules,
//! the setting of the person at the PC and the session's switch at that moment.
//! When the person at the PC switches them off the stream is closed. Every change
//! that worked (a process ended, a service started…) is told to the app, for the
//! strip, written to the log (names only) and counted for the session's report.

use std::future::Future;
use std::sync::Arc;

use anyhow::Result;
use nuvira_proto::v1::{
    LogEntries, LogQuery, ProcessEnd, ProcessList, ServiceAction, ServiceList, SystemAnswer, SystemRequest,
    system_answer::Answer, system_request::Req,
};
use nuvira_transport::{FramedRecv, FramedSend};
use tokio::sync::mpsc;
use tracing::info;

use crate::AgentEvent;
use crate::stats::Usage;

/// Largest request the viewer may send (they are a few dozen bytes; a log query
/// carries a search text).
pub(crate) const REQUEST_LIMIT: usize = 16 * 1024;
/// Most log entries in one answer (`LogQuery.limit` ≤ 1000, 0: 500).
pub(crate) const MAX_LOG_ENTRIES: u32 = 1000;
const DEFAULT_LOG_ENTRIES: u32 = 500;
/// Longest texts sent, in bytes (cut at a character boundary): with them a list
/// of a few thousand processes or 1000 log entries stays within a few megabytes,
/// far below the framing limit (`nuvira_proto::framing::MAX_MESSAGE_LEN`).
const MAX_LOG_MESSAGE: usize = 2 * 1024;
const MAX_COMMAND: usize = 1024;
const MAX_PATH: usize = 1024;
const MAX_DESCRIPTION: usize = 1024;
const MAX_NAME: usize = 256;

/// Why the system tools are refused, if they are ("@key" for the viewer), from
/// what holds at that moment: a session that cannot have them (view only, a
/// synthetic screen), the server's rules (or switch sides), the setting of the
/// person at the PC, the session's switch.
pub(crate) fn refusal(
    unavailable: bool,
    disabled: bool,
    allowed: bool,
    switched_on: bool,
) -> Option<&'static str> {
    if unavailable {
        Some("@agent.system_unavailable")
    } else if disabled {
        Some("@agent.system_disabled")
    } else if !allowed {
        Some("@agent.system_not_allowed")
    } else if !switched_on {
        Some("@agent.system_switched_off")
    } else {
        None
    }
}

/// What the tools do on this computer: `nuvira_systools` ([`Real`]), or a fake in
/// the tests. Errors are "@key" texts for the viewer.
pub(crate) trait Backend: Send + 'static {
    fn processes(&mut self) -> Result<ProcessList, String>;
    /// The name of the process ended.
    fn end_process(&mut self, req: &ProcessEnd) -> Result<String, String>;
    fn services(&mut self) -> Result<ServiceList, String>;
    /// The display name of the service changed.
    fn service_action(&mut self, action: &ServiceAction) -> Result<String, String>;
    fn logs(&mut self, query: &LogQuery) -> Result<LogEntries, String>;
}

/// The tools of this computer. One per stream: the CPU use of a process list is
/// measured since the stream's previous one.
#[derive(Default)]
pub(crate) struct Real {
    processes: Option<nuvira_systools::Processes>,
    /// Let in by the person at the PC only ([`crate::gate::Gate::let_in_by_person`]).
    by_person: bool,
}

impl Real {
    pub(crate) fn new(by_person: bool) -> Self {
        Self { processes: None, by_person }
    }
}

/// Runs one of the tools with the agent's own rights or, in a session let in by a
/// person who is not an administrator, with theirs (asked every time: another person
/// may have signed in). With nobody signed in there are no rights to use.
fn with_rights<T>(by_person: bool, f: impl FnOnce() -> Result<T, nuvira_systools::Error>) -> Result<T, String> {
    if !by_person || crate::fsops::person_is_admin() {
        return f().map_err(|e| e.0);
    }
    as_person(f)
}

/// Runs one of the tools with the rights of the person signed in on this session.
fn as_person<T>(f: impl FnOnce() -> Result<T, nuvira_systools::Error>) -> Result<T, String> {
    crate::fsops::run_as_user(|| Ok(f())).unwrap_or_else(|e| {
        tracing::warn!("system tools as the signed-in person: {e:#}");
        Err(nuvira_systools::Error("@system.denied".into()))
    })
    .map_err(|e| e.0)
}

impl Backend for Real {
    fn processes(&mut self) -> Result<ProcessList, String> {
        let processes = self.processes.get_or_insert_with(nuvira_systools::Processes::new);
        with_rights(self.by_person, || Ok(processes.list()))
    }

    fn end_process(&mut self, req: &ProcessEnd) -> Result<String, String> {
        with_rights(self.by_person, || nuvira_systools::end_process(req))
    }

    fn services(&mut self) -> Result<ServiceList, String> {
        with_rights(self.by_person, nuvira_systools::services)
    }

    fn service_action(&mut self, action: &ServiceAction) -> Result<String, String> {
        with_rights(self.by_person, || nuvira_systools::service_action(action))
    }

    fn logs(&mut self, query: &LogQuery) -> Result<LogEntries, String> {
        with_rights(self.by_person, || nuvira_systools::logs(query))
    }
}

/// A change made with the tools that worked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Change {
    /// "process_ended", "service_started", "service_stopped", "service_restarted",
    /// "service_start_changed" (as in [`AgentEvent::SystemAction`]).
    pub(crate) what: &'static str,
    pub(crate) name: String,
}

/// Who is told of what a session uses: the app (events) and the session's report.
#[derive(Clone, Default)]
pub(crate) struct Notices {
    pub(crate) events: Option<mpsc::UnboundedSender<AgentEvent>>,
    pub(crate) usage: Option<Arc<Usage>>,
    /// See [`Real::new`]: it goes with them to every stream.
    pub(crate) by_person: bool,
}

impl Notices {
    pub(crate) fn terminal_opened(&self) {
        if let Some(usage) = &self.usage {
            usage.terminal_opened();
        }
    }

    pub(crate) fn tunnel_opened(&self) {
        if let Some(usage) = &self.usage {
            usage.tunnel_opened();
        }
    }

    fn changed(&self, change: Change) {
        info!(what = change.what, name = change.name, "system tools: changed by the technician");
        if let Some(usage) = &self.usage {
            match change.what {
                "process_ended" => usage.process_ended(),
                _ => usage.service_changed(),
            }
        }
        if let Some(events) = &self.events {
            let _ = events.send(AgentEvent::SystemAction { what: change.what.into(), name: change.name });
        }
    }
}

/// The stream of the requests and answers.
pub(crate) trait Channel {
    /// `None` when the viewer closed the stream.
    fn recv(&mut self) -> impl Future<Output = Result<Option<SystemRequest>>> + Send;
    fn send(&mut self, answer: &SystemAnswer) -> impl Future<Output = Result<()>> + Send;
}

impl Channel for (FramedSend, FramedRecv) {
    async fn recv(&mut self) -> Result<Option<SystemRequest>> {
        self.1.recv().await
    }

    async fn send(&mut self, answer: &SystemAnswer) -> Result<()> {
        self.0.send(answer).await
    }
}

/// Serves a system tools stream (after its `StreamOpen`) until the viewer closes it
/// or `stop` ends (the person at the PC switched the tools off: the stream is
/// closed, the viewer sees why in `Permissions`). `refused` is asked at every
/// request; a refused request is answered with the reason.
pub(crate) async fn serve<B: Backend, F: Future<Output = Option<&'static str>>>(
    mut channel: impl Channel,
    mut backend: B,
    refused: impl Fn() -> F,
    stop: impl Future<Output = ()>,
    notices: Notices,
) -> Result<()> {
    tokio::pin!(stop);
    loop {
        let request = tokio::select! {
            biased;
            () = &mut stop => {
                info!("system tools closed: switched off by the person at the PC");
                return Ok(());
            }
            request = channel.recv() => match request? {
                Some(request) => request,
                None => return Ok(()),
            },
        };
        let id = request.id;
        let answer = match refused().await {
            Some(reason) => SystemAnswer { id, error: reason.into(), ..Default::default() },
            None => {
                let (back, answer, change) = tokio::task::spawn_blocking(move || {
                    let (answer, change) = answer(&mut backend, request);
                    (backend, answer, change)
                })
                .await?;
                backend = back;
                if let Some(change) = change {
                    notices.changed(change);
                }
                answer
            }
        };
        channel.send(&answer).await?;
    }
}

/// The answer to one request (blocking), with the change it made if it made one.
pub(crate) fn answer(backend: &mut impl Backend, request: SystemRequest) -> (SystemAnswer, Option<Change>) {
    let mut out = SystemAnswer { id: request.id, ..Default::default() };
    let mut change = None;
    match request.req {
        // A request of a newer viewer that this agent does not know.
        None => out.error = "@system.unsupported".into(),
        Some(Req::Processes(_)) => match backend.processes() {
            Ok(mut list) => {
                cap_processes(&mut list);
                out.answer = Some(Answer::Processes(list));
            }
            Err(e) => out.error = e,
        },
        Some(Req::EndProcess(end)) => match backend.end_process(&end) {
            Ok(name) => change = Some(Change { what: "process_ended", name }),
            Err(e) => out.error = e,
        },
        Some(Req::Services(_)) => match backend.services() {
            Ok(mut list) => {
                cap_services(&mut list);
                out.answer = Some(Answer::Services(list));
            }
            Err(e) => out.error = e,
        },
        Some(Req::ServiceAction(action)) => {
            let what = match action.action.as_str() {
                "start" => "service_started",
                "stop" => "service_stopped",
                "restart" => "service_restarted",
                "set_start" => "service_start_changed",
                _ => {
                    out.error = "@system.unsupported".into();
                    return (out, None);
                }
            };
            match backend.service_action(&action) {
                Ok(name) => change = Some(Change { what, name }),
                Err(e) => out.error = e,
            }
        }
        Some(Req::Logs(mut query)) => {
            query.limit = match query.limit {
                0 => DEFAULT_LOG_ENTRIES,
                n => n.min(MAX_LOG_ENTRIES),
            };
            match backend.logs(&query) {
                Ok(mut entries) => {
                    cap_logs(&mut entries, query.limit as usize);
                    out.answer = Some(Answer::Logs(entries));
                }
                Err(e) => out.error = e,
            }
        }
    }
    (out, change)
}

/// Cuts `text` to at most `max` bytes, at a character boundary.
fn cap(text: &mut String, max: usize) {
    if text.len() > max {
        let mut end = max;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
}

fn cap_processes(list: &mut ProcessList) {
    for p in &mut list.processes {
        cap(&mut p.name, MAX_NAME);
        cap(&mut p.user, MAX_NAME);
        cap(&mut p.command, MAX_COMMAND);
        cap(&mut p.path, MAX_PATH);
    }
}

fn cap_services(list: &mut ServiceList) {
    for s in &mut list.services {
        cap(&mut s.name, MAX_NAME);
        cap(&mut s.display_name, MAX_NAME);
        cap(&mut s.description, MAX_DESCRIPTION);
    }
}

fn cap_logs(entries: &mut LogEntries, limit: usize) {
    if entries.entries.len() > limit {
        entries.entries.truncate(limit);
        entries.truncated = true;
    }
    for e in &mut entries.entries {
        cap(&mut e.source, MAX_NAME);
        cap(&mut e.message, MAX_LOG_MESSAGE);
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use super::*;
    use nuvira_proto::v1::{LogEntry, ProcessInfo, ProcessListRequest, ServiceInfo, ServiceListRequest};

    /// An agent that is not SYSTEM has the person's rights already: nothing changes.
    #[test]
    fn the_rights_of_an_agent_of_the_person() {
        assert!(crate::fsops::person_is_admin());
        assert_eq!(with_rights(true, || Ok(1)), Ok(1));
        assert_eq!(with_rights(false, || Ok(1)), Ok(1));
    }

    /// To run by hand as SYSTEM in the session of a person signed in on Windows: what
    /// SYSTEM may do and that person may not. Their token is the limited one also for an
    /// administrator with UAC. Changes nothing: a service that is running is started.
    #[cfg(windows)]
    #[test]
    #[ignore = "as SYSTEM in a person's session"]
    fn the_rights_of_the_person_from_system() {
        let changeable = |l: &ServiceList| l.services.iter().filter(|s| s.can_change).count();
        let security = || {
            nuvira_systools::logs(&LogQuery { source: "Security".into(), limit: 1, ..Default::default() })
        };
        let start = || {
            nuvira_systools::service_action(&ServiceAction {
                name: "EventLog".into(),
                action: "start".into(),
                ..Default::default()
            })
        };
        let listed = || Ok(nuvira_systools::Processes::new().list());
        let count = |l: &ProcessList| {
            let command = l.processes.iter().filter(|p| !p.command.is_empty()).count();
            (l.processes.len(), l.processes.iter().filter(|p| p.can_end).count(), command)
        };
        println!("administrator: {}", crate::fsops::person_is_admin());
        let (own, theirs) = (listed().unwrap(), as_person(listed).unwrap());
        println!("processes, may end, command lines: {:?} -> {:?}", count(&own), count(&theirs));
        let services = as_person(nuvira_systools::services).unwrap();
        let all = nuvira_systools::services().unwrap();
        println!("services: {}, may change: {} -> {}", all.services.len(), changeable(&all), changeable(&services));
        println!("security log: {:?} -> {:?}", security().map(|_| ()), as_person(security).map(|_| ()));
        println!("start: {:?} -> {:?}", start(), as_person(start));
        assert!(changeable(&all) > 50 && changeable(&services) < 10);
        assert!(count(&theirs).1 < count(&own).1);
        assert!(security().is_ok() && as_person(security).is_err());
        assert_eq!(as_person(start), Err("@system.denied".into()));
        // A process of SYSTEM; back to SYSTEM afterwards.
        let other = theirs.processes.iter().find(|p| p.name.eq_ignore_ascii_case("spoolsv.exe")).unwrap();
        let end = ProcessEnd { pid: other.pid, started: other.started, force: true };
        let refused = as_person(|| nuvira_systools::end_process(&end));
        println!("end the spooler: {refused:?}");
        assert_eq!(refused, Err("@system.denied".into()));
        assert!(security().is_ok());
    }

    /// A computer with one process and one service; what was asked is noted.
    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<String>>>,
        log_entries: usize,
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn note(&self, call: impl Into<String>) {
            self.calls.lock().unwrap().push(call.into());
        }
    }

    impl Backend for Fake {
        fn processes(&mut self) -> Result<ProcessList, String> {
            self.note("processes");
            let process = ProcessInfo {
                pid: 42,
                name: "editor".into(),
                command: "é".repeat(3000),
                path: "p".repeat(5000),
                can_end: true,
                ..Default::default()
            };
            Ok(ProcessList { processes: vec![process], cpus: 4, memory_total: 1 << 30, memory_used: 1 << 29 })
        }

        fn end_process(&mut self, req: &ProcessEnd) -> Result<String, String> {
            self.note(format!("end {}", req.pid));
            match req.pid {
                42 => Ok("editor".into()),
                _ => Err("@system.not_found".into()),
            }
        }

        fn services(&mut self) -> Result<ServiceList, String> {
            self.note("services");
            let service = ServiceInfo {
                name: "spooler".into(),
                display_name: "Print Spooler".into(),
                description: "d".repeat(4000),
                ..Default::default()
            };
            Ok(ServiceList { services: vec![service] })
        }

        fn service_action(&mut self, action: &ServiceAction) -> Result<String, String> {
            self.note(format!("{} {}", action.action, action.name));
            match action.name.as_str() {
                "spooler" => Ok("Print Spooler".into()),
                _ => Err("@system.denied".into()),
            }
        }

        fn logs(&mut self, query: &LogQuery) -> Result<LogEntries, String> {
            self.note(format!("logs {}", query.limit));
            let entry = LogEntry { message: "m".repeat(10_000), level: 1, ..Default::default() };
            Ok(LogEntries { entries: vec![entry; self.log_entries], ..Default::default() })
        }
    }

    fn request(id: u32, req: Req) -> SystemRequest {
        SystemRequest { id, req: Some(req) }
    }

    fn action(name: &str, action: &str) -> Req {
        Req::ServiceAction(ServiceAction { name: name.into(), action: action.into(), ..Default::default() })
    }

    fn end(pid: u32) -> Req {
        Req::EndProcess(ProcessEnd { pid, ..Default::default() })
    }

    #[test]
    fn refusals_in_order() {
        assert_eq!(refusal(false, false, true, true), None);
        assert_eq!(refusal(true, true, false, false), Some("@agent.system_unavailable"));
        // The server's rules (or switch sides) before the setting and the switch.
        assert_eq!(refusal(false, true, false, false), Some("@agent.system_disabled"));
        assert_eq!(refusal(false, false, false, false), Some("@agent.system_not_allowed"));
        assert_eq!(refusal(false, false, true, false), Some("@agent.system_switched_off"));
    }

    #[test]
    fn answers_and_changes() {
        let mut fake = Fake { log_entries: 3, ..Default::default() };
        // Processes, with the long texts cut at a character boundary.
        let (a, change) = answer(&mut fake, request(1, Req::Processes(ProcessListRequest {})));
        let Some(Answer::Processes(list)) = a.answer else { panic!("no list: {a:?}") };
        assert_eq!((a.id, a.error.as_str(), change), (1, "", None));
        let p = &list.processes[0];
        assert_eq!((p.pid, p.command.len(), p.path.len()), (42, MAX_COMMAND, MAX_PATH));
        assert!(p.command.chars().all(|c| c == 'é'));
        // Ending a process: the change with its name; an error as it came.
        let (a, change) = answer(&mut fake, request(2, end(42)));
        assert_eq!((a.error.as_str(), a.answer), ("", None));
        assert_eq!(change, Some(Change { what: "process_ended", name: "editor".into() }));
        let (a, change) = answer(&mut fake, request(3, end(7)));
        assert_eq!((a.id, a.error.as_str(), change), (3, "@system.not_found", None));
        // Services and their actions.
        let (a, _) = answer(&mut fake, request(4, Req::Services(ServiceListRequest {})));
        let Some(Answer::Services(list)) = a.answer else { panic!("no services") };
        assert_eq!(list.services[0].description.len(), MAX_DESCRIPTION);
        for (verb, what) in [
            ("start", "service_started"),
            ("stop", "service_stopped"),
            ("restart", "service_restarted"),
            ("set_start", "service_start_changed"),
        ] {
            let (a, change) = answer(&mut fake, request(5, action("spooler", verb)));
            assert_eq!(a.error, "");
            assert_eq!(change, Some(Change { what, name: "Print Spooler".into() }));
        }
        let (a, change) = answer(&mut fake, request(6, action("other", "stop")));
        assert_eq!((a.error.as_str(), change), ("@system.denied", None));
        // An action this agent does not know never reaches the system.
        let before = fake.calls().len();
        let (a, change) = answer(&mut fake, request(7, action("spooler", "pause")));
        assert_eq!((a.error.as_str(), change, fake.calls().len()), ("@system.unsupported", None, before));
        // A request of a newer viewer.
        let (a, _) = answer(&mut fake, SystemRequest { id: 8, req: None });
        assert_eq!((a.id, a.error.as_str()), (8, "@system.unsupported"));
    }

    #[test]
    fn log_limits() {
        let mut fake = Fake { log_entries: 1500, ..Default::default() };
        let (a, _) = answer(&mut fake, request(1, Req::Logs(LogQuery { limit: 5000, ..Default::default() })));
        let Some(Answer::Logs(logs)) = a.answer else { panic!("no logs") };
        assert_eq!((logs.entries.len(), logs.truncated), (MAX_LOG_ENTRIES as usize, true));
        assert!(logs.entries.iter().all(|e| e.message.len() == MAX_LOG_MESSAGE));
        // 0: the default number.
        let (a, _) = answer(&mut fake, request(2, Req::Logs(LogQuery::default())));
        let Some(Answer::Logs(logs)) = &a.answer else { panic!("no logs") };
        assert_eq!(logs.entries.len(), DEFAULT_LOG_ENTRIES as usize);
        assert_eq!(fake.calls(), ["logs 1000", "logs 500"]);
        // The largest answer is far below the framing limit.
        let mut fake = Fake { log_entries: 1000, ..Default::default() };
        let (a, _) = answer(&mut fake, request(3, Req::Logs(LogQuery { limit: 1000, ..Default::default() })));
        let bytes = prost::Message::encoded_len(&a);
        assert!(bytes < nuvira_proto::framing::MAX_MESSAGE_LEN / 4, "{bytes} bytes");
        let Some(Answer::Logs(logs)) = a.answer else { panic!("no logs") };
        assert!(!logs.truncated);
    }

    /// Requests given in advance; then the stream stays open (`open`) or ends.
    struct Script {
        requests: VecDeque<SystemRequest>,
        answers: Arc<Mutex<Vec<SystemAnswer>>>,
        open: bool,
    }

    impl Channel for Script {
        async fn recv(&mut self) -> Result<Option<SystemRequest>> {
            match self.requests.pop_front() {
                Some(r) => Ok(Some(r)),
                None if self.open => std::future::pending().await,
                None => Ok(None),
            }
        }

        async fn send(&mut self, answer: &SystemAnswer) -> Result<()> {
            self.answers.lock().unwrap().push(answer.clone());
            Ok(())
        }
    }

    fn script(requests: Vec<SystemRequest>, open: bool) -> (Script, Arc<Mutex<Vec<SystemAnswer>>>) {
        let answers = Arc::new(Mutex::new(Vec::new()));
        (Script { requests: requests.into(), answers: answers.clone(), open }, answers)
    }

    #[tokio::test]
    async fn requests_in_order_checked_each_time() {
        let fake = Fake::default();
        let requests = vec![
            request(1, end(42)),
            request(2, action("spooler", "restart")),
            request(3, end(42)),
            request(4, end(7)),
            request(5, Req::Services(ServiceListRequest {})),
        ];
        let (channel, answers) = script(requests, false);
        // The third request finds the tools no longer allowed (the setting changed).
        let asked = std::sync::atomic::AtomicU32::new(0);
        let refused = || {
            let n = asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            async move { (n == 2).then_some("@agent.system_not_allowed") }
        };
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let usage = Arc::new(Usage::default());
        let notices = Notices { events: Some(events_tx), usage: Some(usage.clone()), by_person: false };
        serve(channel, fake.clone(), refused, std::future::pending(), notices).await.unwrap();
        let answers = answers.lock().unwrap().clone();
        let ids: Vec<u32> = answers.iter().map(|a| a.id).collect();
        let errors: Vec<&str> = answers.iter().map(|a| a.error.as_str()).collect();
        assert_eq!(ids, [1, 2, 3, 4, 5]);
        assert_eq!(errors, ["", "", "@agent.system_not_allowed", "@system.not_found", ""]);
        // The refused request never reached the system.
        assert_eq!(fake.calls(), ["end 42", "restart spooler", "end 7", "services"]);
        // The changes that worked: told to the app and counted for the report.
        let mut told = Vec::new();
        while let Ok(AgentEvent::SystemAction { what, name }) = events_rx.try_recv() {
            told.push(format!("{what} {name}"));
        }
        assert_eq!(told, ["process_ended editor", "service_restarted Print Spooler"]);
        let now = usage.now();
        assert_eq!((now.processes_ended, now.services_changed), (1, 1));
    }

    #[tokio::test]
    async fn switched_off_closes_the_stream() {
        let fake = Fake::default();
        let (channel, answers) = script(vec![request(1, Req::Services(ServiceListRequest {}))], true);
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let stop = async move {
            let _ = stop_rx.await;
        };
        let served = tokio::spawn(serve(channel, fake.clone(), || async { None }, stop, Notices::default()));
        // The answer to the first request, then the stream waits for the next one.
        for _ in 0..500 {
            if !answers.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(answers.lock().unwrap().len(), 1);
        stop_tx.send(()).unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), served).await;
        assert!(matches!(result, Ok(Ok(Ok(())))), "the stream is closed when switched off");
        assert_eq!(fake.calls(), ["services"]);
    }

    /// Switched off while a request is waiting: it is not served.
    #[tokio::test]
    async fn switched_off_before_a_request() {
        let fake = Fake::default();
        let (channel, answers) = script(vec![request(1, end(42))], true);
        serve(channel, fake.clone(), || async { None }, async {}, Notices::default()).await.unwrap();
        assert!(answers.lock().unwrap().is_empty());
        assert!(fake.calls().is_empty());
    }
}
