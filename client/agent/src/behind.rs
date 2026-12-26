//! macOS: fast user switching with this person's session behind another one, or
//! behind the sign-in screen.
//!
//! Nothing of this session can be served then: macOS gives the mouse and the keys
//! an agent sends to the session in front, and its pictures carry pieces of that
//! desktop. The technician would work on the desktop of a person who never let
//! them in. And the sign-in screen has an agent of its own with the same identity:
//! each took the ID back from the other every 5 s.
//!
//! So this agent leaves as before the next agent takes its place
//! ([`crate::ending::AGENT_RESTARTING`]: the viewers connect again, to the sign-in
//! screen's agent if that is what is in front), stays off the server and the local
//! network, and comes back when its person is in front again.

use std::time::Duration;

use tracing::info;

use crate::AgentConfig;

const CHECK: Duration = Duration::from_millis(250);

fn behind(config: &AgentConfig) -> bool {
    config.synthetic.is_none() && !crate::at_signin_screen() && nuvira_capture::session_behind()
}

/// Returns once this session is no longer the one in front.
pub(crate) async fn gone(config: &AgentConfig) {
    while !behind(config) {
        tokio::time::sleep(CHECK).await;
    }
    info!("another session is in front of the Mac: this one is not served meanwhile");
}

/// Returns once this session is the one in front: at once, usually.
pub(crate) async fn back(config: &AgentConfig) {
    if !behind(config) {
        return;
    }
    info!("this session is behind another one of the Mac: not served until it is in front");
    while behind(config) {
        tokio::time::sleep(CHECK).await;
    }
    info!("this session is in front of the Mac again");
}
