//! How a session ends: the viewer's close of the connection with code 0 is a normal
//! end, and the reason the viewer reads when the connection closes.

use std::time::Duration;

use anyhow::Result;
use nuvira_transport::Connection;

#[cfg(doc)]
use crate::Gate;

/// The viewer closed the session on purpose (QUIC close with code 0): not an error
/// for the session log.
pub(crate) fn closed_normally(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        let closed = |c: &quinn::ConnectionError| {
            matches!(c, quinn::ConnectionError::ApplicationClosed(a) if a.error_code == quinn::VarInt::from_u32(0))
        };
        cause.downcast_ref::<quinn::ConnectionError>().is_some_and(closed)
            || cause.downcast_ref::<quinn::ReadError>().is_some_and(|r| matches!(r, quinn::ReadError::ConnectionLost(c) if closed(c)))
            || cause.downcast_ref::<quinn::WriteError>().is_some_and(|w| matches!(w, quinn::WriteError::ConnectionLost(c) if closed(c)))
            || cause
                .downcast_ref::<std::io::Error>()
                .and_then(|io| io.get_ref())
                .and_then(|inner| inner.downcast_ref::<quinn::ReadError>())
                .is_some_and(|r| matches!(r, quinn::ReadError::ConnectionLost(c) if closed(c)))
            || cause
                .downcast_ref::<quinn::ReadExactError>()
                .is_some_and(|r| matches!(r, quinn::ReadExactError::ReadError(quinn::ReadError::ConnectionLost(c)) if closed(c)))
    })
}

/// How long a viewer that stopped reading a stream is waited for to close the
/// connection (it does so at once: see [`stopped_then_closed`]).
const STOP_THEN_CLOSE: Duration = Duration::from_secs(2);

/// The viewer stopped reading a stream with code 0 (quinn's STOP_SENDING when a
/// stream is dropped unread).
fn stopped_by_peer(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| {
        cause.downcast_ref::<quinn::WriteError>().is_some_and(
            |w| matches!(w, quinn::WriteError::Stopped(code) if *code == quinn::VarInt::from_u32(0)),
        )
    })
}

/// A session ended with `e`. At the end of a session the viewer drops its
/// session's streams (video, control: STOP_SENDING, code 0) just before it closes
/// the connection, so an agent's write in between fails with "sending stopped by
/// peer: error 0" before the close arrives: that close, when it comes soon, is how
/// the session ended (normally with code 0, see [`closed_normally`]). Without one
/// in [`STOP_THEN_CLOSE`] the stop stays the error (review AGT-7; B42: any stream,
/// not only the video).
pub(crate) async fn stopped_then_closed(conn: &Connection, e: anyhow::Error) -> anyhow::Error {
    if !stopped_by_peer(&e) {
        return e;
    }
    tracing::debug!("the viewer stopped a stream, waiting for its close: {e:#}");
    match tokio::time::timeout(STOP_THEN_CLOSE, conn.closed()).await {
        Ok(closed) => anyhow::Error::new(closed).context(format!("the viewer stopped a stream ({e:#})")),
        Err(_) => e,
    }
}

/// Closes every connection of `endpoint` with `reason` (code 0) because the agent
/// leaves, and gives the close [`crate::CLOSE_FLUSH`] to go out before the session
/// is taken down (see there).
pub(crate) async fn close_and_flush(endpoint: &quinn::Endpoint, reason: &[u8]) {
    endpoint.close(0u32.into(), reason);
    let _ = tokio::time::timeout(crate::CLOSE_FLUSH, endpoint.wait_idle()).await;
}

/// A session the viewer closed on purpose ended normally: `Ok`, so it is neither
/// logged as a warning nor reported as an error (`SessionEnded`, session report).
pub(crate) fn normal_end(result: Result<()>) -> Result<()> {
    match result {
        Err(e) if closed_normally(&e) => Ok(()),
        r => r,
    }
}

/// What the viewer reads when the connection closes: the "@key" message of the
/// error that ended the session, if it has one (e.g. the screen of a Linux
/// computer is locked), translated on its side.
pub(crate) fn close_reason(result: &Result<()>) -> Vec<u8> {
    result
        .as_ref()
        .err()
        .and_then(|e| e.chain().map(|c| c.to_string()).find(|m| m.starts_with('@')))
        .map_or_else(|| b"end of session".to_vec(), String::into_bytes)
}

/// The close reason of a relayed session: [`close_reason`], or
/// [`ENDED_AT_COMPUTER`] when the person at the PC ended it and the viewer shows
/// that key (`Hello.end_reason`; older viewers get "end of session" as before).
/// Still a normal end (code 0, `Ok`): the viewer neither reports it as an error
/// nor opens the session again by itself.
pub(crate) fn end_reason(result: &Result<()>, at_computer_told: bool) -> Vec<u8> {
    match (result, at_computer_told) {
        (Ok(()), true) => ENDED_AT_COMPUTER.as_bytes().to_vec(),
        _ => close_reason(result),
    }
}

/// The person at the PC ended the session: the close reason of that end, and the
/// refusal of an automatic reopen after it ([`Gate::refuse_reopen`]).
pub(crate) const ENDED_AT_COMPUTER: &str = "@agent.ended_at_computer";

/// The agent at the sign-in screen ends (someone signed in, its service stops it):
/// the close reason of its sessions for viewers that connect again by themselves
/// (`Hello.signin_reconnect`); the agent of the person's desktop takes the same ID
/// a moment later.
// The Linux and macOS services stop their agents with SIGTERM (`cli`); on Windows
// the sign-in screen's agent ends by itself when someone signs in.
#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
pub(crate) const SIGNIN_LEFT: &str = "@agent.signin_left";

/// Windows: the exit code of the sign-in screen's agent when someone signed in to
/// its session; its service starts it again at once (nuvira-service `scm`, which
/// has the same number).
#[cfg(windows)]
pub(crate) const SIGNED_IN_EXIT: i32 = 75;

/// Windows: the exit code of the agent of a person's session when the person
/// signed out (`signout`): its service waits for the sign-in screen's session
/// before starting the agent again (nuvira-service `scm`, which has the same
/// number), instead of starting it in the session that is ending.
#[cfg(windows)]
pub(crate) const SIGNED_OUT_EXIT: i32 = 76;

/// Windows: the exit code of the sign-in screen's agent when its session left
/// the console (a switch back to a session already open, `signout`): it left
/// before its service noticed, and is started again at once in the session that
/// has the console now (nuvira-service `scm`, which has the same number).
#[cfg(windows)]
pub(crate) const SIGNIN_GONE_EXIT: i32 = 77;

/// The agent of a person's session is stopped by its service (SIGTERM): started
/// again (at a sign-in the desktop's autostart restarts the one the system
/// service started a moment before), or replaced by the sign-in screen's after a
/// sign-out (on Windows the agent sees the sign-out itself, `signout`). The close
/// reason of its sessions for the same viewers.
pub(crate) const AGENT_RESTARTING: &str = "@agent.agent_restarting";

/// The close reason of a session ended because the agent ends with `key`
/// ([`SIGNIN_LEFT`], [`AGENT_RESTARTING`]): the key to viewers that reconnect by
/// themselves, "end of session" to older ones (a normal end, at once, instead of
/// a picture frozen until their timeout).
pub(crate) fn leaving_reason(reconnects: bool, key: &str) -> Vec<u8> {
    match reconnects {
        true => key.as_bytes().to_vec(),
        false => b"end of session".to_vec(),
    }
}

/// How a session ended besides its own result: the person at the PC ended it, or
/// the agent is leaving with that key ([`leaving_reason`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EndedBy {
    Session,
    AtComputer,
    Leaving(&'static str),
}

/// The close reason of a session that ended `by` with `result`, for a viewer that
/// shows the end at the computer (`Hello.end_reason`) and reconnects after the
/// sign-in screen (`Hello.signin_reconnect`) as it said.
pub(crate) fn close_reason_of(
    result: &Result<()>,
    by: EndedBy,
    shows_end: bool,
    reconnects: bool,
) -> Vec<u8> {
    match by {
        EndedBy::Leaving(key) => leaving_reason(reconnects, key),
        EndedBy::AtComputer => end_reason(result, shows_end),
        EndedBy::Session => end_reason(result, false),
    }
}

/// The end of the video stream (review AGT-7): the viewer's stop of the video
/// followed by its close with code 0 is a normal end; a stop without a close, or
/// a close with another code, stays an error.
#[cfg(test)]
mod video_end_tests {
    use super::*;
    use anyhow::anyhow;
    use nuvira_proto::v1::VideoFrame;
    use nuvira_transport::FramedSend;

    use crate::{Duration, Instant};

    /// The agent's and the viewer's sides of a loopback session, and the agent's
    /// video stream as each side holds it.
    async fn pair() -> (Connection, Connection, FramedSend, quinn::RecvStream) {
        let (endpoint, fingerprint) =
            nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let agent = tokio::spawn(async move { endpoint.accept().await.unwrap().await.unwrap() });
        let viewer = nuvira_transport::connect(addr, Some(fingerprint)).await.unwrap();
        let agent = agent.await.unwrap();
        let mut video = FramedSend::new(agent.open_uni().await.unwrap());
        // A stream is seen by the other side only once written on.
        video.send(&VideoFrame::default()).await.unwrap();
        let rx = viewer.accept_uni().await.unwrap();
        (agent, viewer, video, rx)
    }

    /// The viewer stops reading as it does when its session ends (code 0); the
    /// agent's error once its writes fail.
    async fn stopped(video: &mut FramedSend, mut rx: quinn::RecvStream) -> anyhow::Error {
        rx.stop(0u32.into()).unwrap();
        let frame = VideoFrame { data: vec![7; 10_000], ..Default::default() };
        loop {
            if let Err(e) = video.send(&frame).await {
                return e;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn a_stop_then_the_viewers_close_is_a_normal_end() {
        let (agent, viewer, mut video, rx) = pair().await;
        let e = stopped(&mut video, rx).await;
        assert!(stopped_by_peer(&e), "{e:#}");
        assert!(!closed_normally(&e), "the stop alone is not the close: {e:#}");
        let close = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            viewer.close(0u32.into(), b"end of session");
            viewer
        });
        let e = stopped_then_closed(&agent, e).await;
        assert!(closed_normally(&e), "{e:#}");
        assert!(normal_end(Err(e.context("sending video"))).is_ok());
        drop(close.await);
    }

    /// B42: not only the video. The viewer drops its control stream unread just
    /// before its close (code 0): the agent's control write in between fails with
    /// "stopped by peer: error 0", and the close that follows is the end.
    #[tokio::test]
    async fn a_stop_of_the_control_stream_then_the_close_is_a_normal_end() {
        let (agent, viewer, _video, _rx) = pair().await;
        let (send, mut recv) = viewer.open_bi().await.unwrap();
        let mut viewer_ctrl = FramedSend::new(send);
        viewer_ctrl.send(&VideoFrame::default()).await.unwrap();
        let (agent_send, _agent_recv) = agent.accept_bi().await.unwrap();
        let mut ctrl = FramedSend::new(agent_send);
        ctrl.send(&VideoFrame::default()).await.unwrap();
        let mut first = [0u8; 1];
        recv.read_exact(&mut first).await.unwrap();
        let e = stopped(&mut ctrl, recv).await.context("control channel");
        assert!(stopped_by_peer(&e) && !closed_normally(&e), "{e:#}");
        let close = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            viewer.close(0u32.into(), b"end of session");
            viewer
        });
        let e = stopped_then_closed(&agent, e).await;
        assert!(closed_normally(&e), "{e:#}");
        assert!(format!("{e:#}").contains("control channel"), "the stopped write is kept in the text: {e:#}");
        assert!(normal_end(Err(e)).is_ok());
        drop(close.await);
    }

    #[tokio::test]
    async fn a_stop_without_a_close_stays_an_error() {
        let (agent, _viewer, mut video, rx) = pair().await;
        let e = stopped(&mut video, rx).await;
        let start = Instant::now();
        let e = stopped_then_closed(&agent, e).await;
        assert!(start.elapsed() >= STOP_THEN_CLOSE);
        assert!(stopped_by_peer(&e) && !closed_normally(&e), "{e:#}");
        assert!(normal_end(Err(e)).is_err());
    }

    #[tokio::test]
    async fn a_stop_then_a_close_with_another_code_stays_an_error() {
        let (agent, viewer, mut video, rx) = pair().await;
        let e = stopped(&mut video, rx).await;
        viewer.close(1u32.into(), b"failed");
        let e = stopped_then_closed(&agent, e).await;
        assert!(!closed_normally(&e), "{e:#}");
        assert!(format!("{e:#}").contains("the viewer stopped a stream"), "{e:#}");
    }

    /// The agent leaves and its thread is then held (the session taken down,
    /// Windows ending the process): the close with its reason reaches the viewer
    /// when it was given its moment first, not when the thread was held at once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn the_close_goes_out_before_the_thread_is_held() {
        for flushed in [true, false] {
            let (endpoint, fingerprint) =
                nuvira_transport::server_endpoint("127.0.0.1:0".parse().unwrap()).unwrap();
            let addr = endpoint.local_addr().unwrap();
            // The agent on a runtime of one thread of its own.
            let agent = std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                rt.block_on(async {
                    let conn = endpoint.accept().await.unwrap().await.unwrap();
                    let _ = conn.accept_uni().await;
                    match flushed {
                        true => close_and_flush(&endpoint, b"@agent.signin_left").await,
                        false => endpoint.close(0u32.into(), b"@agent.signin_left"),
                    }
                    // Held: nothing else runs on this thread for a while.
                    std::thread::sleep(Duration::from_millis(1500));
                    drop(conn);
                });
            });
            let viewer = nuvira_transport::connect(addr, Some(fingerprint)).await.unwrap();
            let mut first = viewer.open_uni().await.unwrap();
            first.write_all(b"x").await.unwrap();
            let closed = tokio::time::timeout(Duration::from_millis(800), viewer.closed()).await;
            match (flushed, closed) {
                (true, Ok(quinn::ConnectionError::ApplicationClosed(close))) => {
                    assert_eq!(&close.reason[..], b"@agent.signin_left");
                }
                (false, Err(_)) => {}
                (flushed, other) => panic!("flushed {flushed}: {other:?}"),
            }
            agent.join().unwrap();
        }
    }

    #[tokio::test]
    async fn other_errors_are_kept_at_once() {
        let (agent, _viewer, _video, _rx) = pair().await;
        let stop_with_code = |code: u32| anyhow::Error::new(quinn::WriteError::Stopped(code.into()));
        assert!(stopped_by_peer(&stop_with_code(0)));
        assert!(!stopped_by_peer(&stop_with_code(3)));
        let start = Instant::now();
        let e = stopped_then_closed(&agent, stop_with_code(3)).await;
        assert!(format!("{e}").contains("error 3"), "{e:#}");
        let e = stopped_then_closed(&agent, anyhow!("encoder failed")).await;
        assert_eq!(format!("{e}"), "encoder failed");
        assert!(start.elapsed() < STOP_THEN_CLOSE);
    }
}
