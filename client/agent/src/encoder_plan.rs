//! The encoder test of an agent served through a server, in the background.
//!
//! `nuvira_codec::plan_encoder` tries the encoders on a 1080p picture (~3 s, 5.6 s
//! at boot). The agent ran it before registering, at every start: on Windows the
//! service starts its agent again at every sign-in, sign-out, user switch and
//! restart of the service, and the viewer waiting to reconnect waited for it
//! (LAB and Lenovo, 2026-12-18). Now the agent registers and listens at once while
//! the test runs on a thread of its own ([`start`]); a session that reaches the
//! point where the plan matters before it ends waits for it ([`ready`]). The
//! result is kept next to the device key (`nuvira_codec::plan_encoder_kept`), so
//! the next agent on the same program, card and driver has it at once.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use nuvira_codec::{EncoderChoice, EncoderPlan, EncoderSettings};
use tokio::sync::Notify;
use tracing::info;

use crate::AgentConfig;

/// The file next to the device key with the last test's result.
pub(crate) const KEPT_FILE: &str = "encoder-test.txt";

static STARTED: AtomicBool = AtomicBool::new(false);
static PLAN: OnceLock<EncoderPlan> = OnceLock::new();
static DONE: Notify = Notify::const_new();
/// A session waited for the test ([`ready`]): it starts its own encoder the
/// moment the test ends, so the warm-up's would never be used
/// ([`a_session_waited`]).
static WAITED: AtomicBool = AtomicBool::new(false);

/// Starts the test on a thread of its own; its result goes to every session
/// from then on ([`ready`]). `kept`: where the result is kept between processes.
pub(crate) fn start(choice: EncoderChoice, settings: EncoderSettings, kept: Option<std::path::PathBuf>) {
    STARTED.store(true, Ordering::Relaxed);
    let spawned = std::thread::Builder::new().name("encoder test".into()).spawn(move || {
        let plan = match &kept {
            Some(file) => nuvira_codec::plan_encoder_kept(choice, settings, file),
            None => nuvira_codec::plan_encoder(choice, settings),
        };
        finish(plan);
    });
    if let Err(e) = spawned {
        tracing::warn!("encoder test not started ({e}): software encoder");
        finish(EncoderPlan::Software);
    }
}

fn finish(plan: EncoderPlan) {
    let _ = PLAN.set(plan);
    DONE.notify_waiters();
}

/// `config` with the tested plan, waiting for the test if it is still running;
/// `None` when no test was started in the background (the plan in `config` is
/// the one: chosen before, or the tests' and switch sides' own).
pub(crate) async fn ready(config: &AgentConfig) -> Option<AgentConfig> {
    if !STARTED.load(Ordering::Relaxed) {
        return None;
    }
    let plan = wait(&DONE, &PLAN, &WAITED).await;
    Some(AgentConfig { plan, ..config.clone() })
}

/// A session had to wait for the test: its encoder starts as soon as the test
/// ends, at the same moment as a warm-up's would (PC-RTX 2026-12-18, two NVENC
/// sessions, the warm-up's never used), so the warm-up is left out.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn a_session_waited() -> bool {
    WAITED.load(Ordering::Relaxed)
}

/// The plan, waiting on this thread for the test still running at most until
/// `deadline`: `chosen` when no test runs in the background, `None` when it did
/// not end in time. Used by the Windows sign-out hand-over (`signout`).
#[cfg(windows)]
pub(crate) fn plan_by(chosen: EncoderPlan, deadline: std::time::Instant) -> Option<EncoderPlan> {
    if !STARTED.load(Ordering::Relaxed) {
        return Some(chosen);
    }
    poll_until(&PLAN, deadline)
}

#[cfg(any(windows, test))]
fn poll_until(plan: &OnceLock<EncoderPlan>, deadline: std::time::Instant) -> Option<EncoderPlan> {
    loop {
        if let Some(plan) = plan.get() {
            return Some(*plan);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

async fn wait(done: &Notify, plan: &OnceLock<EncoderPlan>, waited: &AtomicBool) -> EncoderPlan {
    let mut logged = false;
    loop {
        let notified = done.notified();
        let mut notified = std::pin::pin!(notified);
        // Registered before the check: a result set right after it still wakes this one.
        notified.as_mut().enable();
        if let Some(plan) = plan.get() {
            return *plan;
        }
        if !std::mem::replace(&mut logged, true) {
            // Before the result is set: seen by whoever reads it after.
            waited.store(true, Ordering::Relaxed);
            info!("the encoder test is still running: the session waits for it");
        }
        notified.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session waits for a test still running, and is woken by its result.
    #[tokio::test]
    async fn a_session_waits_for_the_test() {
        static DONE: Notify = Notify::const_new();
        static PLAN: OnceLock<EncoderPlan> = OnceLock::new();
        static WAITED: AtomicBool = AtomicBool::new(false);
        let waiting = tokio::spawn(wait(&DONE, &PLAN, &WAITED));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        assert!(WAITED.load(Ordering::Relaxed), "the wait is known before the result");
        let _ = PLAN.set(EncoderPlan::HardwareGpu);
        DONE.notify_waiters();
        let plan = tokio::time::timeout(std::time::Duration::from_secs(2), waiting).await.unwrap().unwrap();
        assert_eq!(plan, EncoderPlan::HardwareGpu);
        // Once known, at once.
        static NOT_WAITED: AtomicBool = AtomicBool::new(false);
        assert_eq!(wait(&DONE, &PLAN, &NOT_WAITED).await, EncoderPlan::HardwareGpu);
        assert!(!NOT_WAITED.load(Ordering::Relaxed), "no wait once known");
        let soon = std::time::Instant::now();
        assert_eq!(poll_until(&PLAN, soon), Some(EncoderPlan::HardwareGpu));
    }

    /// The take-over does not wait past its deadline for a test still running.
    #[test]
    fn the_plan_is_waited_for_until_the_deadline() {
        static PLAN: OnceLock<EncoderPlan> = OnceLock::new();
        let start = std::time::Instant::now();
        assert_eq!(poll_until(&PLAN, start + std::time::Duration::from_millis(100)), None);
        assert!(start.elapsed() >= std::time::Duration::from_millis(100));
        std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(50));
            let _ = PLAN.set(EncoderPlan::Software);
        });
        let got = poll_until(&PLAN, std::time::Instant::now() + std::time::Duration::from_secs(5));
        assert_eq!(got, Some(EncoderPlan::Software));
    }
}
