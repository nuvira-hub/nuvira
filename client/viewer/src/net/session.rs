//! The session with the agent, from the connection to its end: video, input, control
//! channel, clipboard, files, terminals and tunnels, all served together.

use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nuvira_proto::v1::{ControlMessage, FileChunk, Ping, RequestKeyframe, VideoFrame, control_message::Msg};
use nuvira_transport::FramedRecv;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use winit::event_loop::EventLoopProxy;

use super::audio::{LatePlayer, Opening, receive_audio};
use super::connect::{agent_reason, close, handshake, open_connection, split_reopen, viewer_gone};
use super::streams::{ReverseHosting, forward, run_system, run_terminal};
use super::transfer::{file_name, receive_download, send_file, send_upload};
use super::video::{ToDecoder, VideoLoss, cursor_png, decode_loop, receive_datagram_video};
use super::{Denied, FrameSlot, NetEvent, Outgoing, SessionChannels, SysCmd, Target, TermCmd, TermIn, TunnelCmd, control};

/// [`run_session`], ending its statistics log (if any) with the reason it ended.
pub(super) async fn session(
    target: Target,
    password: Option<String>,
    proxy: EventLoopProxy<NetEvent>,
    windows: (Arc<FrameSlot>, Arc<crate::recorder::Switch>),
    channels: SessionChannels,
    mode: (bool, bool),
) -> Result<()> {
    let recorder = Mutex::new(None);
    let result = run_session(target, password, proxy, windows, channels, mode, &recorder).await;
    if let Some(r) = recorder.into_inner().ok().flatten() {
        r.finish(nuvira_transport::stats::exit_reason(&result));
    }
    result
}

async fn run_session(
    target: Target,
    password: Option<String>,
    proxy: EventLoopProxy<NetEvent>,
    (slot, recording): (Arc<FrameSlot>, Arc<crate::recorder::Switch>),
    (mut input_rx, mut control_rx, mut files_rx, downloads, (mut terminals_rx, mut tunnels_rx, mut systools_rx, camera_rx)): SessionChannels,
    (terminal_only, no_screen): (bool, bool),
    recorder: &Mutex<Option<nuvira_transport::stats::Recorder>>,
) -> Result<()> {
    let (reopen, password) = split_reopen(password);
    // Until the session starts the viewer may close (window closed while connecting
    // or waiting for the confirmation): then nothing more is done, and a connection
    // already open is closed, or the agent would stay "busy" until the timeout.
    let (conn, direct, upload, mut path) = tokio::select! {
        r = open_connection(target, password.as_deref()) => r?,
        () = viewer_gone(&mut input_rx) => return Ok(()),
    };
    recording.set_upload(upload);
    // Before Connected (events arrive in order).
    let _ = proxy.send_event(NetEvent::CredentialAccess(path.credentials.take()));
    // The remote computer's sound, played here (none without an output device):
    // its player opens while the handshake goes on (`audio::Opening`).
    let opening = Opening::start(terminal_only);
    let (mut ctrl_tx, mut ctrl_rx, mut input_tx, video_rx, agent_audio, (agent_files, agent_drag)) = tokio::select! {
        r = handshake(&conn, direct, password, &proxy, (terminal_only, no_screen), &opening, reopen) => match r {
            Ok(channels) => channels,
            Err(e) => {
                // The agent's own reason, unless it already gave it in its answer.
                let e = match agent_reason(&conn).await {
                    Some(reason) if e.downcast_ref::<Denied>().is_none() => anyhow::anyhow!(reason),
                    _ => e,
                };
                close(&conn).await;
                return Err(e);
            }
        },
        () = viewer_gone(&mut input_rx) => {
            info!("viewer closed while connecting");
            close(&conn).await;
            return Ok(());
        }
    };

    // Asked for in the Hello before the player was open, and not waited for:
    // the picture waited for it (1 s at a Linux viewer's reconnection,
    // 2026-12-19). Played from when it is open; if it does not open (no output
    // device) the computer is told to stop sending it. Not with an older agent,
    // or one that cannot capture its sound.
    let sound_wanted = agent_audio && opening.wanted();
    let player = LatePlayer::new();
    let (no_sound_tx, mut no_sound_rx) = mpsc::unbounded_channel::<()>();
    let audio = async {
        if sound_wanted {
            let t = Instant::now();
            match opening.ready().await {
                Some(opened) => {
                    let _ = player.set(opened);
                    debug!(after_ms = t.elapsed().as_millis() as u64, "the sound plays from now on");
                }
                None => {
                    info!("no sound here after all: the computer is asked not to send it");
                    let _ = proxy.send_event(NetEvent::NoSound);
                    let _ = no_sound_tx.send(());
                }
            }
        }
        std::future::pending::<anyhow::Result<()>>().await
    };
    // The agent ends the session when nothing has arrived from here for 10 s:
    // the same here, instead of QUIC's 30 s with the picture frozen, so that
    // after a network loss the window can reconnect by itself in time (the
    // agent's token is good for 2 minutes from its end). Closed with the
    // watch's code, which the agent reads as a loss.
    let watch = nuvira_transport::liveness::watch(&conn, nuvira_transport::liveness::PEER_SILENCE_LIMIT);
    // Decoding happens on a separate thread so as not to block the network.
    let (key_tx, mut key_rx) = mpsc::unbounded_channel::<()>();
    let key_tx_for_datagrams = key_tx.clone();
    // Losses of the video as datagrams, reported to the agent with the feedback.
    let datagrams = video_rx.is_none() && !terminal_only;
    let loss = Arc::new(VideoLoss::default());
    let (to_decoder, frame_rx) = ToDecoder::new();
    // The statistics log, when NUVIRA_STATS asks for it (read at every session).
    let stats = match nuvira_transport::stats::Config::from_env() {
        Some(config) if !terminal_only => {
            let stats = Arc::new(crate::session_stats::ViewerStats::default());
            let source = crate::session_stats::ViewerSource {
                stats: stats.clone(),
                conn: conn.clone(),
                slot: slot.clone(),
                datagrams,
                last: Default::default(),
            };
            let session = path.session_id.unwrap_or_else(nuvira_transport::stats::local_session_id);
            *recorder.lock().expect("stats recorder") = Some(nuvira_transport::stats::Recorder::start(
                &config,
                "viewer",
                &session,
                path.path,
                Box::new(source),
            ));
            let _ = proxy.send_event(NetEvent::Stats(stats.clone()));
            Some(stats)
        }
        _ => None,
    };
    let decoder_stats = stats.clone();
    let decoder_proxy = proxy.clone();
    // The sound also goes into recordings.
    let audio_tap = Arc::new(crate::recorder::AudioTap::default());
    let decoder_tap = sound_wanted.then(|| audio_tap.clone());
    let decoder = std::thread::Builder::new().name("decoding".into()).spawn(move || {
        decode_loop(frame_rx, decoder_proxy, slot, key_tx, &recording, decoder_tap, decoder_stats)
    })?;
    let sound = sound_wanted.then_some((&player, &*audio_tap));

    let video = async {
        if terminal_only {
            return std::future::pending().await;
        }
        let Some(mut video_rx) = video_rx else {
            let stats = stats.as_deref();
            return receive_datagram_video(&conn, &to_decoder, &key_tx_for_datagrams, &loss, sound, stats)
                .await;
        };
        let stream = async {
            while let Some(frame) = video_rx.recv::<VideoFrame>().await? {
                if !to_decoder.send(frame, stats.as_deref()).await {
                    break;
                }
            }
            anyhow::Ok(())
        };
        // The video on its stream: the datagrams carry only the sound.
        match sound {
            Some(sound) => tokio::select! {
                r = stream => r,
                r = receive_audio(&conn, sound) => r,
            },
            None => stream.await,
        }
    };

    // Closing the input channel (the viewer exits) ends the session, also terminal only.
    let input = async {
        while let Some(event) = input_rx.recv().await {
            if let Some(tx) = input_tx.as_mut() {
                tx.send(&event).await?;
            }
        }
        anyhow::Ok(())
    };

    // Each terminal on a stream of its own, served by a task.
    let terminals = {
        let conn = conn.clone();
        let proxy = proxy.clone();
        async move {
            let mut open = std::collections::HashMap::<u32, mpsc::UnboundedSender<TermIn>>::new();
            while let Some(cmd) = terminals_rx.recv().await {
                match cmd {
                    TermCmd::Open { id, cols, rows } => {
                        let (tx, rx) = mpsc::unbounded_channel();
                        open.insert(id, tx);
                        let (conn, proxy) = (conn.clone(), proxy.clone());
                        tokio::spawn(async move {
                            let (code, error) = match run_terminal(&conn, id, cols, rows, rx, &proxy).await {
                                Ok(exit) => exit,
                                Err(e) => (0, format!("{e:#}")),
                            };
                            let _ = proxy.send_event(NetEvent::TerminalExit { id, code, error });
                        });
                    }
                    TermCmd::Input { id, data } => {
                        if let Some(tx) = open.get(&id) {
                            let _ = tx.send(TermIn::Data(data));
                        }
                    }
                    TermCmd::Resize { id, cols, rows } => {
                        if let Some(tx) = open.get(&id) {
                            let _ = tx.send(TermIn::Resize(cols, rows));
                        }
                    }
                    TermCmd::Close { id } => {
                        open.remove(&id);
                    }
                }
            }
            std::future::pending::<anyhow::Result<()>>().await
        }
    };

    // System tools: each Tools window on a stream of its own, served by a task.
    let systools = {
        let conn = conn.clone();
        let proxy = proxy.clone();
        async move {
            type Requests = mpsc::UnboundedSender<nuvira_proto::v1::SystemRequest>;
            let mut open = std::collections::HashMap::<u32, Requests>::new();
            while let Some(cmd) = systools_rx.recv().await {
                match cmd {
                    SysCmd::Open { id } => {
                        let (tx, rx) = mpsc::unbounded_channel();
                        open.insert(id, tx);
                        let (conn, proxy) = (conn.clone(), proxy.clone());
                        tokio::spawn(async move {
                            let error = match run_system(&conn, id, rx, &proxy).await {
                                Ok(()) => String::new(),
                                Err(e) => format!("{e:#}"),
                            };
                            let _ = proxy.send_event(NetEvent::SystemClosed { id, error });
                        });
                    }
                    SysCmd::Request { id, request } => {
                        if let Some(tx) = open.get(&id) {
                            let _ = tx.send(request);
                        }
                    }
                    SysCmd::Close { id } => {
                        open.remove(&id);
                    }
                }
            }
            std::future::pending::<anyhow::Result<()>>().await
        }
    };

    // The remote camera: each opening of the camera window on a stream of its own.
    let camera = super::camera::serve(conn.clone(), camera_rx, proxy.clone());

    // TCP tunnels: a listener on this computer for each one, a stream for each connection.
    let tunnels = {
        let conn = conn.clone();
        let proxy = proxy.clone();
        async move {
            let mut open = std::collections::HashMap::<u32, tokio::task::JoinHandle<()>>::new();
            while let Some(cmd) = tunnels_rx.recv().await {
                match cmd {
                    TunnelCmd::Add { id, local_port, host, port } => {
                        let listener = match tokio::net::TcpListener::bind(("127.0.0.1", local_port)).await {
                            Ok(listener) => listener,
                            Err(e) => {
                                warn!(id, local_port, "tunnel not opened: {e}");
                                let error = format!("{e}");
                                let _ = proxy.send_event(NetEvent::TunnelListening { id, local_port, error });
                                continue;
                            }
                        };
                        let local_port = listener.local_addr().map(|a| a.port()).unwrap_or(local_port);
                        info!(id, local_port, host, port, "tunnel listening");
                        let _ = proxy.send_event(NetEvent::TunnelListening { id, local_port, error: String::new() });
                        let (conn, proxy) = (conn.clone(), proxy.clone());
                        open.insert(id, tokio::spawn(async move {
                            while let Ok((socket, _)) = listener.accept().await {
                                let (conn, proxy, host) = (conn.clone(), proxy.clone(), host.clone());
                                tokio::spawn(async move {
                                    let error = match forward(&conn, socket, &host, port).await {
                                        Ok(()) => return,
                                        Err(e) => format!("{e:#}"),
                                    };
                                    let _ = proxy.send_event(NetEvent::TunnelConnection { id, error });
                                });
                            }
                        }));
                    }
                    TunnelCmd::Remove { id } => {
                        if let Some(task) = open.remove(&id) {
                            info!(id, "tunnel closed");
                            task.abort();
                        }
                    }
                }
            }
            std::future::pending::<anyhow::Result<()>>().await
        }
    };

    // Shared clipboard: what is copied here goes to the agent, what is copied there arrives here.
    let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<nuvira_clipboard::Content>();
    // Not in the window of switched sides: what is copied at the controlled
    // computer would go to the technician, also where the clipboard is forbidden.
    let clipboard = match terminal_only || crate::shows_other_side() {
        true => None,
        false => match nuvira_clipboard::spawn_sync(move |content| clip_tx.send(content).is_ok()) {
            Ok(tx) => Some(tx),
            Err(e) => {
                warn!("clipboard not shared: {e:#}");
                None
            }
        },
    };

    // Files copied through the clipboard, both ways (the list at once, the contents
    // when pasted), with agents that do it and while the session allows it.
    let files_by_clipboard = agent_files && clipboard.is_some();
    let (sharing, mut paste_rx_files) = nuvira_clipboard::Sharing::new();
    let (listed_tx, mut listed_rx) = mpsc::unbounded_channel::<nuvira_proto::v1::ClipboardFiles>();
    // Files of the agent pasted here, by request: name and size (the recording's events).
    let pasting: Arc<std::sync::Mutex<std::collections::HashMap<u32, String>>> = Arc::default();
    // The agent's last list of copied files: its number and the files' names.
    let mut remote_list: Option<(u32, Vec<String>)> = None;
    // The same for the files last dragged out of the picture (A15 b).
    let mut dragged_list: Option<(u32, Vec<String>)> = None;

    // After the video one, the agent's unidirectional streams carry images copied to
    // its clipboard, the files downloaded with the file manager and printed documents.
    let streams = {
        let clipboard = clipboard.clone();
        let sharing = sharing.clone();
        let conn = conn.clone();
        let proxy = proxy.clone();
        let pasting = pasting.clone();
        async move {
            loop {
                let mut rx = FramedRecv::new(conn.accept_uni().await?);
                let (clipboard, proxy, downloads) = (clipboard.clone(), proxy.clone(), downloads.clone());
                let (sharing, pasting) = (sharing.clone(), pasting.clone());
                tokio::spawn(async move {
                    let Ok(Some(first)) = rx.recv::<FileChunk>().await else { return };
                    // The answer to a paste here of files copied there.
                    if first.clipboard_file {
                        let id = first.transfer_id;
                        let outcome = sharing.receive(first, rx).await;
                        let name = pasting.lock().expect("pasting").remove(&id);
                        if let (Some(outcome), Some(name)) = (outcome, name) {
                            let (bytes, error) = match &outcome {
                                Ok(got) => (Some(*got), None),
                                Err(e) => (None, Some(e.as_str())),
                            };
                            crate::events::file(false, &name, bytes, crate::events::Via::Clipboard, error);
                        }
                        return;
                    }
                    if first.transfer_id != 0 {
                        let id = first.transfer_id;
                        let target = downloads.lock().expect("downloads").get(&id).cloned();
                        let Some(target) = target else { return };
                        let outcome = receive_download(first, rx, &target, &proxy).await;
                        downloads.lock().expect("downloads").remove(&id);
                        let (ok, message) = match outcome {
                            Ok(path) => (true, path.display().to_string()),
                            Err(e) => (false, format!("{e:#}")),
                        };
                        let _ = proxy.send_event(NetEvent::TransferDone { id, ok, message });
                        return;
                    }
                    if first.print && crate::shows_other_side() {
                        return;
                    }
                    if first.print {
                        match nuvira_transport::read_stream(&mut rx, &first, crate::printing::MAX_DOCUMENT).await {
                            Ok(data) => {
                                let _ = proxy.send_event(NetEvent::PrintJob { name: first.name, data });
                            }
                            Err(e) => warn!("printed document not received: {e:#}"),
                        }
                        return;
                    }
                    if !first.clipboard_image {
                        return;
                    }
                    match nuvira_transport::read_stream(
                        &mut rx,
                        &first,
                        nuvira_clipboard::MAX_IMAGE_PNG as u64,
                    )
                    .await
                    {
                        Ok(png) => {
                            crate::events::clipboard(false, crate::events::Clip::Image(png.len() as u64));
                            if let Some(clipboard) = clipboard {
                                let _ = clipboard.send(nuvira_clipboard::Content::Image(png).into());
                            }
                        }
                        Err(e) => warn!("clipboard image not received: {e:#}"),
                    }
                });
            }
            #[allow(unreachable_code)]
            anyhow::Ok(())
        }
    };

    let control_loop = async {
        let mut ping = tokio::time::interval(Duration::from_secs(1));
        // While frames are lost none is shown and the usual feedback stops: the losses
        // are then reported on their own, which is when the agent needs them most.
        let mut loss_tick = tokio::time::interval(Duration::from_millis(250));
        let mut last_feedback = Instant::now();
        // What is copied here goes to the agent while the session allows it (older
        // agents send no Permissions: always).
        let mut clipboard_allowed = true;
        // Switch sides: this computer's screen served to the other one, while on.
        let mut reverse = ReverseHosting::default();
        // The technician's microphone, while on: its packets go out as datagrams.
        let mut microphone: Option<nuvira_audio::microphone::Microphone> = None;
        let (mic_tx, mut mic_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let mut mic_seq = 0u32;
        let mut files_allowed = true;
        let drag_out_offered = |clipboard_allowed: bool, files_allowed: bool| {
            agent_drag && files_by_clipboard && clipboard_allowed && files_allowed
        };
        let _ = proxy.send_event(NetEvent::DragOutOffered(drag_out_offered(clipboard_allowed, files_allowed)));
        loop {
            tokio::select! {
                _ = ping.tick() => {
                    ctrl_tx.send(&control(Msg::Ping(Ping { sent_us: nuvira_proto::now_us() }))).await?;
                }
                _ = loss_tick.tick(), if datagrams => {
                    if last_feedback.elapsed() >= Duration::from_millis(250)
                        && loss.frames_lost.load(Ordering::Relaxed) > 0
                    {
                        let mut f = nuvira_proto::v1::Feedback {
                            window_ms: last_feedback.elapsed().as_millis() as u32,
                            ..Default::default()
                        };
                        loss.fill(&mut f);
                        last_feedback = Instant::now();
                        ctrl_tx.send(&control(Msg::Feedback(f))).await?;
                    }
                }
                Some(mut msg) = control_rx.recv() => {
                    // A drag out of the picture: asked only of agents that do it,
                    // while files go through the clipboard.
                    if let Msg::DragOut(d) = &msg
                        && !drag_out_offered(clipboard_allowed, files_allowed)
                    {
                        debug!(id = d.id, agent_drag, files_by_clipboard, "drag out of the picture not asked");
                        continue;
                    }
                    // Switch sides: served here, not a message for the agent.
                    if let Msg::SwitchSides(s) = &msg {
                        if s.on {
                            if let Err(e) = reverse.start(&conn, &proxy).await {
                                warn!("switch sides not started: {e:#}");
                                let error = format!("{e:#}");
                                let _ = proxy.send_event(NetEvent::SwitchSides { on: false, error });
                            }
                        } else {
                            reverse.stop();
                        }
                        continue;
                    }
                    // The microphone starts and stops here, with the message to the agent.
                    if let Msg::SetMicrophone(m) = &msg {
                        if m.on && microphone.is_none() {
                            let tx = mic_tx.clone();
                            match nuvira_audio::microphone::Microphone::start(move |p| {
                                let _ = tx.send(p);
                            }) {
                                Ok(mic) => microphone = Some(mic),
                                Err(e) => {
                                    warn!("microphone not started: {e:#}");
                                    // A key the toolbar translates; a system's error as it is.
                                    let error = match format!("{e:#}") {
                                        e if e.starts_with('@') => e,
                                        e => nuvira_i18n::tf("viewer.mic_failed", &[("e", &e)]),
                                    };
                                    let _ = proxy.send_event(NetEvent::Microphone { on: false, error });
                                    continue;
                                }
                            }
                        } else if !m.on {
                            microphone = None;
                        }
                    }
                    if let Msg::Feedback(f) = &mut msg
                        && datagrams
                    {
                        loss.fill(f);
                        last_feedback = Instant::now();
                    }
                    ctrl_tx.send(&control(msg)).await?;
                }
                Some(packet) = mic_rx.recv() => {
                    if microphone.is_some() {
                        let datagram = nuvira_audio::packet::encode(mic_seq, &packet);
                        mic_seq = mic_seq.wrapping_add(1);
                        if let Err(e) = conn.send_datagram(datagram.into()) {
                            tracing::debug!("microphone datagram not sent: {e}");
                        }
                    }
                }
                Some(content) = clip_rx.recv(), if clipboard_allowed => match content {
                    nuvira_clipboard::Content::Text(text) => {
                        sharing.forget();
                        crate::events::clipboard(true, crate::events::Clip::Text(text.len() as u64));
                        ctrl_tx.send(&control(Msg::Clipboard(nuvira_proto::v1::Clipboard { text, ..Default::default() }))).await?;
                    }
                    // Files: listed off the loop, offered to the agent.
                    nuvira_clipboard::Content::Files(paths) => {
                        sharing.forget();
                        debug!(files = paths.len(), files_by_clipboard, files_allowed, "files copied here");
                        if files_by_clipboard && files_allowed {
                            let (sharing, listed_tx) = (sharing.clone(), listed_tx.clone());
                            tokio::spawn(async move {
                                match tokio::task::spawn_blocking(move || nuvira_clipboard::list::expand(&paths)).await {
                                    Ok(Ok(listed)) => {
                                        let _ = listed_tx.send(sharing.announce(listed));
                                    }
                                    Ok(Err(e)) => info!("copied files not offered: {e:#}"),
                                    Err(e) => warn!("listing copied files: {e}"),
                                }
                            });
                        }
                    }
                    nuvira_clipboard::Content::RemoteFiles(_) => {}
                    // On its own stream, not to hold up the control channel.
                    nuvira_clipboard::Content::Image(png) => {
                        sharing.forget();
                        let conn = conn.clone();
                        tokio::spawn(async move {
                            let header = FileChunk { clipboard_image: true, ..Default::default() };
                            match nuvira_transport::send_stream(&conn, header, &png).await {
                                Ok(_) => crate::events::clipboard(true, crate::events::Clip::Image(png.len() as u64)),
                                Err(e) => warn!("clipboard image not sent: {e:#}"),
                            }
                        });
                    }
                },
                Some(list) = listed_rx.recv() => {
                    crate::events::clipboard(true, crate::events::Clip::Files(list.files.len() as u64));
                    ctrl_tx.send(&control(Msg::ClipboardFiles(list))).await?;
                }
                // Files of the agent pasted here: their contents asked for.
                Some(request) = paste_rx_files.recv() => {
                    if files_by_clipboard && clipboard_allowed && files_allowed {
                        if let Some((_, names)) =
                            [&remote_list, &dragged_list].into_iter().flatten().find(|(list, _)| *list == request.list)
                            && let Some(name) = names.get(request.index as usize)
                        {
                            pasting.lock().expect("pasting").insert(request.id, name.clone());
                        }
                        ctrl_tx.send(&control(Msg::ClipboardFileRequest(request))).await?;
                    } else {
                        sharing.refuse(request.id, "files switched off");
                    }
                }
                Some(()) = key_rx.recv() => {
                    ctrl_tx.send(&control(Msg::RequestKeyframe(RequestKeyframe {}))).await?;
                }
                Some(()) = no_sound_rx.recv() => {
                    ctrl_tx.send(&control(Msg::SetAudio(nuvira_proto::v1::SetAudio { on: false }))).await?;
                }
                msg = ctrl_rx.recv::<ControlMessage>() => match msg? {
                    Some(ControlMessage { msg: Some(Msg::Pong(pong)) }) => {
                        let now = nuvira_proto::now_us();
                        let rtt_us = now.saturating_sub(pong.ping_sent_us);
                        // Agent clock minus ours, assuming a symmetric round trip.
                        let midpoint = (pong.ping_sent_us + now) / 2;
                        let offset_us = pong.agent_us as i64 - midpoint as i64;
                        let _ = proxy.send_event(NetEvent::Clock { rtt_us, offset_us });
                    }
                    Some(ControlMessage { msg: Some(Msg::Displays(d)) }) => {
                        let _ = proxy.send_event(NetEvent::Displays {
                            displays: d.displays,
                            current: d.current,
                            all_available: d.all_available,
                        });
                    }
                    Some(ControlMessage { msg: Some(Msg::FileReceived(f)) }) if f.transfer_id != 0 => {
                        let message = if f.ok { f.path } else { f.message };
                        let _ = proxy.send_event(NetEvent::TransferDone { id: f.transfer_id, ok: f.ok, message });
                    }
                    Some(ControlMessage { msg: Some(Msg::FileReceived(f)) }) => {
                        let _ = proxy.send_event(NetEvent::FileDone { name: f.name, ok: f.ok, message: f.message });
                    }
                    Some(ControlMessage { msg: Some(Msg::FsResponse(answer)) }) => {
                        let _ = proxy.send_event(NetEvent::Fs(answer));
                    }
                    Some(ControlMessage { msg: Some(Msg::Chat(chat)) }) => {
                        let _ = proxy.send_event(NetEvent::Chat(chat.text));
                    }
                    Some(ControlMessage { msg: Some(Msg::Guests(g)) }) => {
                        let _ = proxy.send_event(NetEvent::Guests(g));
                    }
                    Some(ControlMessage { msg: Some(Msg::HandedOver(h)) }) => {
                        let _ = proxy.send_event(NetEvent::HandedOver(h));
                    }
                    Some(ControlMessage { msg: Some(Msg::ResumeToken(r)) }) => {
                        debug!(valid_s = r.valid_s, "token for reconnecting after a network loss");
                        let _ = proxy.send_event(NetEvent::ResumeToken { token: r.token, valid_s: r.valid_s });
                    }
                    Some(ControlMessage { msg: Some(Msg::SwitchSides(s)) }) => {
                        if !s.on {
                            reverse.stop();
                        }
                        let error = nuvira_i18n::message(&s.error);
                        let _ = proxy.send_event(NetEvent::SwitchSides { on: s.on, error });
                    }
                    Some(ControlMessage { msg: Some(Msg::ScreenState(s)) }) => {
                        let _ = proxy.send_event(NetEvent::ScreenLocked { locked: s.locked, input: s.input });
                    }
                    Some(ControlMessage { msg: Some(Msg::ResolutionState(r)) }) => {
                        let _ = proxy.send_event(NetEvent::Resolution {
                            width: r.width,
                            height: r.height,
                            adapted: r.adapted,
                            error: r.error,
                        });
                    }
                    Some(ControlMessage { msg: Some(Msg::PrivacyState(p)) }) => {
                        let _ = proxy.send_event(NetEvent::Privacy { on: p.on, error: p.error, warning: p.warning });
                    }
                    Some(ControlMessage { msg: Some(Msg::Permissions(p)) }) => {
                        info!(?p, "permissions of the session");
                        clipboard_allowed = p.clipboard;
                        files_allowed = p.files;
                        let _ = proxy.send_event(NetEvent::DragOutOffered(drag_out_offered(clipboard_allowed, files_allowed)));
                        if !(p.clipboard && p.files) {
                            sharing.forget();
                            // The agent's files leave this clipboard: a paste would only fail.
                            if files_by_clipboard && let Some(clipboard) = &clipboard {
                                let _ = clipboard.send(nuvira_clipboard::Content::RemoteFiles(nuvira_clipboard::RemoteFiles::none()).into());
                            }
                        }
                        let _ = proxy.send_event(NetEvent::Permissions {
                            input: p.input,
                            files: p.files,
                            terminal: p.terminal,
                            tunnel: p.tunnel,
                            resolution: p.resolution,
                            audio: p.audio,
                            system: p.system,
                            camera: p.camera,
                            credentials: p.credentials,
                            switched_off: p.switched_off,
                        });
                    }
                    Some(ControlMessage { msg: Some(Msg::CredentialState(c)) }) => {
                        let _ = proxy.send_event(NetEvent::CredentialState { name: c.name, ok: c.ok, error: c.error });
                    }
                    Some(ControlMessage { msg: Some(Msg::MicrophoneState(m)) }) => {
                        let _ = proxy.send_event(NetEvent::Microphone { on: m.on, error: m.error });
                    }
                    Some(ControlMessage { msg: Some(Msg::IdleWarning(w)) }) => {
                        let _ = proxy.send_event(NetEvent::IdleWarning(w.seconds));
                    }
                    Some(ControlMessage { msg: Some(Msg::LockOnEndState(l)) }) => {
                        let _ = proxy.send_event(NetEvent::LockOnEnd { on: l.on, forced: l.forced });
                    }
                    Some(ControlMessage { msg: Some(Msg::RecordingState(r)) }) => {
                        let _ = proxy.send_event(NetEvent::Recording { on: r.on, error: r.error });
                    }
                    Some(ControlMessage { msg: Some(Msg::RestartUsers(u)) }) => {
                        let _ = proxy.send_event(NetEvent::RestartUsers { others: u.others });
                    }
                    Some(ControlMessage { msg: Some(Msg::ElevateState(e)) }) => {
                        let _ = proxy.send_event(NetEvent::Elevate { phase: e.phase(), error: e.error });
                    }
                    Some(ControlMessage { msg: Some(Msg::RestartState(r)) }) => {
                        let _ = proxy.send_event(NetEvent::Restart { ok: r.ok, error: r.error, reconnect: r.reconnect });
                    }
                    Some(ControlMessage { msg: Some(Msg::Clipboard(clip)) }) => {
                        crate::events::clipboard(false, crate::events::Clip::Text(clip.text.len() as u64));
                        if let Some(clipboard) = &clipboard {
                            let _ = clipboard.send(nuvira_clipboard::Content::Text(clip.text).into());
                        }
                    }
                    // Files copied on the remote computer: offered on this clipboard.
                    Some(ControlMessage { msg: Some(Msg::ClipboardFiles(list)) }) => {
                        if files_by_clipboard
                            && clipboard_allowed
                            && files_allowed
                            && let Some(clipboard) = &clipboard
                        {
                            info!(entries = list.files.len(), "files copied there: on the clipboard");
                            crate::events::clipboard(false, crate::events::Clip::Files(list.files.len() as u64));
                            remote_list = Some((list.list, list.files.iter().map(|f| f.path.clone()).collect()));
                            let _ = clipboard.send(nuvira_clipboard::Content::RemoteFiles(sharing.remote(list)).into());
                        }
                    }
                    // The files dragged there when the pointer left the window: dragged
                    // on here by the window (A15 b).
                    Some(ControlMessage { msg: Some(Msg::DragOut(answer)) }) => {
                        let files = match answer.files {
                            Some(list) if files_by_clipboard && clipboard_allowed && files_allowed && !list.files.is_empty() => {
                                info!(entries = list.files.len(), "files dragged out of the picture");
                                dragged_list = Some((list.list, list.files.iter().map(|f| f.path.clone()).collect()));
                                Some(sharing.remote(list))
                            }
                            _ => {
                                debug!(id = answer.id, error = answer.error, "nothing dragged out of the picture");
                                None
                            }
                        };
                        let _ = proxy.send_event(NetEvent::DragOut { id: answer.id, files });
                    }
                    // Files copied here, pasted there.
                    Some(ControlMessage { msg: Some(Msg::ClipboardFileRequest(request)) }) => {
                        let allowed = files_by_clipboard && clipboard_allowed && files_allowed;
                        let (sharing, conn) = (sharing.clone(), conn.clone());
                        tokio::spawn(async move {
                            let mut sending = None;
                            let opened = match (allowed, sharing.requested(&request)) {
                                (false, _) => Err(anyhow::anyhow!("files switched off")),
                                (true, Err(e)) => Err(e),
                                (true, Ok(path)) => std::fs::File::open(&path)
                                    .with_context(|| format!("opening {}", path.display()))
                                    .inspect(|f| {
                                        let size = f.metadata().map_or(0, |m| m.len());
                                        sending = Some((file_name(&path), size.saturating_sub(request.offset)));
                                    }),
                            };
                            let sent = nuvira_clipboard::Sharing::answer(&conn, &request, opened).await;
                            if let Err(e) = &sent {
                                warn!("pasted file not sent: {e:#}");
                            }
                            // The recording's events: a file of this clipboard pasted there.
                            if let Some((name, bytes)) = sending {
                                let error = sent.as_ref().err().map(|e| format!("{e:#}"));
                                let via = crate::events::Via::Clipboard;
                                crate::events::file(true, &name, Some(bytes), via, error.as_deref());
                            }
                        });
                    }
                    Some(ControlMessage { msg: Some(Msg::VideoFormat(f)) }) => {
                        info!(w = f.width, h = f.height, "new video format");
                        let _ = proxy.send_event(NetEvent::ScreenSize { width: f.width, height: f.height });
                    }
                    Some(ControlMessage { msg: Some(Msg::CursorShape(s)) }) => {
                        let (w, h) = (s.width.min(256), s.height.min(256));
                        debug!(
                            serial = s.serial,
                            png = !s.png.is_empty(),
                            bytes = s.png.len().max(s.bgra.len()),
                            "pointer shape"
                        );
                        let rgba = if s.png.is_empty() {
                            let mut rgba = s.bgra;
                            for px in rgba.as_chunks_mut::<4>().0 {
                                px.swap(0, 2);
                            }
                            Some(rgba)
                        } else {
                            cursor_png(&s.png, s.width, s.height)
                        };
                        if let Some(mut rgba) = rgba
                            && w > 0
                            && h > 0
                            && rgba.len() >= (w * h * 4) as usize
                            && w == s.width
                            && h == s.height
                        {
                            rgba.truncate((w * h * 4) as usize);
                            let _ = proxy.send_event(NetEvent::CursorShape {
                                serial: s.serial,
                                width: w,
                                height: h,
                                hot_x: s.hot_x.min(w - 1),
                                hot_y: s.hot_y.min(h - 1),
                                rgba: std::sync::Arc::new(rgba),
                            });
                        }
                    }
                    Some(ControlMessage { msg: Some(Msg::CursorPosition(p)) }) => {
                        tracing::trace!(x = p.x, y = p.y, visible = p.visible, "remote pointer position");
                        let _ = proxy.send_event(NetEvent::CursorPosition { x: p.x, y: p.y, visible: p.visible, serial: p.serial });
                    }
                    Some(_) => {}
                    None => return anyhow::Ok(()),
                },
            }
        }
    };

    // Outgoing files, one at a time, each on its own stream.
    let files = async {
        while let Some(outgoing) = files_rx.recv().await {
            match outgoing {
                Outgoing::File(path) => {
                    if let Err(e) = send_file(&conn, &path, &proxy).await {
                        warn!("sending {} failed: {e:#}", path.display());
                        let name = file_name(&path);
                        let _ = proxy.send_event(NetEvent::FileDone {
                            name,
                            ok: false,
                            message: format!("{e:#}"),
                        });
                    }
                }
                Outgoing::Upload { id, local, dir, offset, create_dir } => {
                    // The outcome comes from the agent (FileReceived with the id).
                    if let Err(e) = send_upload(&conn, id, &local, dir, offset, create_dir, &proxy).await {
                        warn!("sending {} failed: {e:#}", local.display());
                        let _ = proxy.send_event(NetEvent::TransferDone {
                            id,
                            ok: false,
                            message: format!("{e:#}"),
                        });
                    }
                }
            }
        }
        // The channel closes only on exit: the input ends the session.
        std::future::pending::<anyhow::Result<()>>().await
    };

    let result = tokio::select! {
        r = files => r.context("sending files"),
        r = video => r.context("receiving video"),
        r = input => r.context("sending input"),
        r = control_loop => r.context("control channel"),
        r = streams => r.context("streams from the agent"),
        r = terminals => r,
        r = systools => r,
        r = camera => r,
        r = tunnels => r,
        r = audio => r,
    };
    // Nothing arrived from the agent for 10 s: "timed out" (a loss).
    let result = watch.result(result);
    drop(watch);
    // The agent ended the session with a reason ("@key"): e.g. a time without activity.
    let result = match agent_reason(&conn).await {
        Some(reason) => Err(anyhow::anyhow!(reason)),
        None => result,
    };
    close(&conn).await;
    // The decoder ends when its channel closes: it is waited for, so that on exit
    // none of our threads is still working.
    drop(to_decoder);
    let _ = tokio::time::timeout(Duration::from_secs(1), tokio::task::spawn_blocking(move || decoder.join()))
        .await;
    result
}
