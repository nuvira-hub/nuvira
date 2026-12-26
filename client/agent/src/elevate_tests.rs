//! Tests of [`super`]: no program started, no server; the other agent is played by hand.

use super::*;
use crate::switches;

fn started() -> AgentEvent {
    AgentEvent::SessionStarted {
        viewer_id: "1".into(),
        viewer_name: "T".into(),
        direct: true,
        terminal: false,
        no_screen: false,
        reconnected: true,
    }
}

fn elevation(starter: Starter) -> Arc<Elevation> {
    let dir = std::env::temp_dir().join(format!("nuvira-elevate-{}", nuvira_secret::random_password()));
    let config = AgentConfig {
        display: None,
        synthetic: None,
        bitrate_kbps: 4000,
        fps: 30,
        plan: EncoderPlan::HardwareGpu,
        fixed_bitrate: false,
        view_only: false,
    };
    let opts = ServerOptions {
        server_name: "server.example".into(),
        server_key: Some([5; 32]),
        transport: TransportMode::Udp,
        server_ws: None,
        identity_path: dir.join("device.key"),
        confirm: true,
        permanent_password_hash: None,
        info_file: None,
        unattended: false,
        app: true,
    };
    let identity = Arc::new(Identity::load_or_create(&opts.identity_path).unwrap());
    let _ = std::fs::remove_file(&opts.identity_path);
    let _ = std::fs::remove_dir(&dir);
    Arc::new(Elevation::new(starter, &config, &opts, identity, Arc::new(Mutex::new("pw".into()))))
}

fn starter(answer: impl Fn() -> Result<Connect, String> + Send + Sync + 'static) -> Starter {
    Arc::new(move || {
        let answer = answer();
        Box::pin(async move { answer })
    })
}

struct Bench {
    elevation: Arc<Elevation>,
    events: mpsc::UnboundedReceiver<AgentEvent>,
    states: mpsc::UnboundedReceiver<ElevateState>,
    off: switches::Off,
    running: tokio::task::JoinHandle<()>,
    _switches: Arc<Switches>,
}

/// A request on a session in progress (with a token).
fn request(starter: Starter) -> Bench {
    let elevation = elevation(starter);
    let (events_tx, events) = mpsc::unbounded_channel();
    let (states_tx, states) = mpsc::unbounded_channel();
    let (switches, off) = switches::channel();
    switches.set_offered(switches::INPUT);
    let resume = Arc::new(Resumes::default());
    resume.issue("s1", "111", [7; 32], "confirmed", 0, off.clone(), Default::default());
    let who = Asker { session_id: "s1".into(), viewer_id: "111".into(), viewer_name: "T".into() };
    let permissions: Permissions = serde_json::from_str("{}").unwrap();
    let running = run(elevation.clone(), who, permissions, resume, events_tx, switches.clone(), states_tx);
    Bench { elevation, events, states, off, running: tokio::spawn(running), _switches: switches }
}

impl Bench {
    async fn question(&mut self) -> String {
        match self.events.recv().await {
            Some(AgentEvent::ElevateRequest { request_id, .. }) => request_id,
            e => panic!("{e:?}"),
        }
    }

    async fn state(&mut self) -> (Phase, String) {
        let s = self.states.recv().await.unwrap();
        (s.phase(), s.error)
    }
}

#[tokio::test(start_paused = true)]
async fn refused_or_unanswered_the_session_goes_on() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let prompted = Arc::new(AtomicBool::new(false));
    let seen = prompted.clone();
    let never = starter(move || {
        seen.store(true, Ordering::Relaxed);
        Err("prompt".into())
    });
    let mut b = request(never.clone());
    let id = b.question().await;
    assert_eq!(b.state().await.0, Phase::Asked);
    assert!(!b.off.is_on(switches::INPUT), "the technician cannot answer");
    assert!(!b.elevation.respond("another", true), "another question's answer");
    assert!(b.elevation.respond(&id, false));
    assert_eq!(b.state().await, (Phase::Failed, NOT_ACCEPTED.into()));
    assert!(matches!(b.events.recv().await, Some(AgentEvent::ElevateRequestClosed { .. })));
    b.running.await.unwrap();
    assert!(b.off.is_on(switches::INPUT) && !b.elevation.replaced());
    assert!(!b.elevation.respond(&id, true), "an answer after the end reaches nobody");

    // No answer: a no.
    let mut b = request(never);
    b.question().await;
    assert_eq!(b.state().await.0, Phase::Asked);
    assert_eq!(b.state().await, (Phase::Failed, NO_ANSWER.into()));
    assert!(!prompted.load(Ordering::Relaxed), "Windows was never asked");
}

#[tokio::test]
async fn prompt_refused_the_session_goes_on() {
    let mut b = request(starter(|| Err(PROMPT_REFUSED.into())));
    let id = b.question().await;
    assert!(b.elevation.respond(&id, true));
    assert_eq!(b.state().await.0, Phase::Asked);
    assert_eq!(b.state().await.0, Phase::Prompt);
    assert_eq!(b.state().await, (Phase::Failed, PROMPT_REFUSED.into()));
    assert!(matches!(b.events.recv().await, Some(AgentEvent::ElevateRequestClosed { .. })));
    // The person is told too.
    let told = b.events.recv().await;
    assert!(matches!(told, Some(AgentEvent::Elevated { on: false, error }) if error == PROMPT_REFUSED));
    assert!(b.off.is_on(switches::INPUT));
}

/// The session ends (its future is dropped) while the question is open.
#[tokio::test]
async fn dropped_with_its_session() {
    let mut b = request(starter(|| Err("never".into())));
    let id = b.question().await;
    assert!(!b.off.is_on(switches::INPUT));
    b.running.abort();
    let _ = (&mut b.running).await;
    assert!(b.off.is_on(switches::INPUT));
    assert!(!b.elevation.respond(&id, true));
    assert!(matches!(b.events.recv().await, Some(AgentEvent::ElevateRequestClosed { .. })));
}

/// The other agent's side by hand: what it gets, in which order, and what the
/// app's agent does if it goes away halfway.
#[tokio::test]
async fn handover_and_a_handover_cut() {
    for cut in [false, true] {
        let (far_tx, mut far_rx) = mpsc::unbounded_channel();
        let start = starter(move || {
            let (near, far) = tokio::io::duplex(1 << 16);
            far_tx.send(far).unwrap();
            Ok(Box::pin(async move { Ok(Link::new(near)) }) as Connect)
        });
        let mut b = request(start);
        let id = b.question().await;
        b.elevation.respond(&id, true);
        let mut far = Link::new(far_rx.recv().await.unwrap());
        let Some(ToElevated::HandOff { hand_off }) = far.recv().await.unwrap() else { panic!() };
        assert_eq!((hand_off.server_name.as_str(), hand_off.transport.as_str()), ("server.example", "udp"));
        assert_eq!(hand_off.plan, "hardware_gpu");
        assert!(!hand_off.permissions.lan, "nothing on the local network");
        let der = nuvira_secret::unhex(&hand_off.device_key).unwrap();
        assert_eq!(Identity::from_der(&der).unwrap().public_key(), b.elevation.identity.public_key());
        assert!(b.elevation.replaced(), "it may lose its place on the server from here");
        assert!(b.off.is_on(switches::INPUT), "the prompt is over");
        far.send(&FromElevated::Online).await.unwrap();
        let Some(ToElevated::Resume { record }) = far.recv().await.unwrap() else { panic!() };
        let there = Resumes::default();
        assert!(there.put(&record, Instant::now(), SystemTime::now()));
        assert!(there.waits(Instant::now()));
        for expected in [Phase::Asked, Phase::Prompt, Phase::Starting] {
            assert_eq!(b.state().await.0, expected);
        }
        if cut {
            drop(far);
            let (phase, error) = b.state().await;
            assert!(phase == Phase::Failed && error.starts_with(FAILED), "{error}");
            assert!(!b.elevation.replaced(), "this agent registers again");
        } else {
            far.send(&FromElevated::Resumed { ok: true }).await.unwrap();
            b.elevation.handed_over().await;
            assert!(b.elevation.replaced());
            b.running.abort();
            let _ = b.running.await;
            assert!(b.elevation.replaced(), "still, once the session is gone");
        }
    }
}

#[test]
fn it_lives_for_one_session() {
    let t = Instant::now();
    let s = Duration::from_secs;
    let mut life = Life::new(t);
    assert!(!life.over(false, t + s(30)), "waiting for the session");
    assert!(life.over(false, t + START_LIMIT));
    life.handed_over(t);
    assert!(!life.over(true, t + s(100)), "its viewer is on its way");
    assert!(life.over(false, t + s(121)), "and never came");
    life.event(&started(), t);
    assert!(!life.over(false, t + s(3600)));
    life.event(&AgentEvent::SessionEnded { error: None }, t + s(10));
    assert!(!life.over(false, t + s(11)), "a moment for the report");
    assert!(life.over(false, t + s(12)));
    assert!(!life.over(true, t + s(60)), "lost on the network: it can come back");
    life.event(&started(), t + s(70));
    assert!(!life.over(false, t + s(80)));
}

#[test]
fn who_can_ask() {
    assert_eq!(refusal(true, false, false), None);
    assert_eq!(refusal(false, false, false), Some(UNAVAILABLE));
    assert_eq!(refusal(true, false, true), Some(PRIVACY));
    assert_eq!(refusal(true, true, false), Some(RULES));
}

/// The app while the other agent serves: settings kept for this agent, the
/// password followed, the end seen also when it goes away without a word.
#[tokio::test]
async fn the_app_goes_on_through_the_other_agent() {
    let (near, far) = tokio::io::duplex(1 << 16);
    let mut far = Link::new(far);
    let password = Mutex::new("old".to_string());
    let (events_tx, mut events) = mpsc::unbounded_channel();
    let (commands, mut commands_rx) = mpsc::unbounded_channel();
    let resume = Resumes::default();
    let (_switches, off) = switches::channel();
    resume.issue("s1", "111", [7; 32], "confirmed", 0, off, Default::default());
    resume.ended("s1", true, Instant::now());
    let mut later = Vec::new();
    let other = async {
        commands.send(AgentCommand::AllowTerminal { allow: false }).unwrap();
        commands.send(AgentCommand::SetAlias { alias: "pc".into() }).unwrap();
        commands.send(AgentCommand::Switch { name: "files".into(), on: false }).unwrap();
        let mut got = Vec::new();
        for _ in 0..2 {
            let Some(ToElevated::Command { command }) = far.recv().await.unwrap() else { panic!() };
            got.push(command);
        }
        assert!(matches!(got[..], [AgentCommand::AllowTerminal { .. }, AgentCommand::Switch { .. }]));
        let event = AgentEvent::Alias { alias: String::new(), error: String::new() };
        far.send(&FromElevated::Event { event }).await.unwrap();
        let event = AgentEvent::Password { password: "new".into() };
        far.send(&FromElevated::Event { event }).await.unwrap();
        far.send(&FromElevated::Event { event: started() }).await.unwrap();
        drop(far);
    };
    let passed = pass_on(Link::new(near), &password, &events_tx, &mut commands_rx, &resume, &mut later);
    let (back, ()) = tokio::join!(passed, other);
    assert!(back);
    assert_eq!(*password.lock().unwrap(), "new");
    assert!(!resume.waits(Instant::now()), "never reopened in two places");
    assert!(matches!(later[..], [AgentCommand::AllowTerminal { .. }, AgentCommand::SetAlias { .. }]));
    let mut seen = Vec::new();
    while let Ok(e) = events.try_recv() {
        seen.push(e);
    }
    let right = matches!(
        seen[..],
        [
            AgentEvent::Password { .. },
            AgentEvent::SessionStarted { .. },
            AgentEvent::Elevated { on: true, .. },
            AgentEvent::SessionEnded { .. }
        ]
    );
    assert!(right, "{seen:?}");
}
