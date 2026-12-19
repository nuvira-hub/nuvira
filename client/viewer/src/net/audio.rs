//! The remote computer's sound, played here: its player and, when the video is on its
//! stream, the datagrams that carry it.

use anyhow::Result;
use tracing::info;

/// The sound when the video is on its stream: every datagram is a packet of it.
pub(super) async fn receive_audio(
    conn: &nuvira_transport::Connection,
    (player, tap): (&LatePlayer, &crate::recorder::AudioTap),
) -> Result<()> {
    info!("receiving the sound");
    loop {
        let packet = match conn.read_datagram().await {
            Ok(p) => p,
            Err(quinn::ConnectionError::ApplicationClosed(_) | quinn::ConnectionError::LocallyClosed) => {
                return Ok(());
            }
            Err(e) => return Err(e.into()),
        };
        match nuvira_audio::packet::decode(&packet) {
            Ok((seq, data)) => {
                if let Some(player) = player.get() {
                    player.push(seq, data);
                    tap.push(seq, data);
                }
            }
            Err(e) => tracing::debug!("datagram dropped: {e:#}"),
        }
    }
}

/// The sound is wanted here: not for terminals nor with NUVIRA_NO_AUDIO.
fn wanted(terminal_only: bool) -> bool {
    !terminal_only && std::env::var_os("NUVIRA_NO_AUDIO").is_none()
}

/// The player, opened on a thread of its own while the connection's handshake
/// goes on. Opened before the viewer's Hello, it held the Hello back: once
/// 2.6 s on a Linux viewer (the output device slow to open), the whole wait of
/// the agent's handshake at a sign-in (Lenovo W11 2026-12-18, others 0.03-0.08 s);
/// [`nuvira_audio::player::Player::start`] waits up to 3 s for the device.
/// Not waited for before the session starts: the picture waited for it, 1 s
/// after the agent's answer at a Linux viewer's reconnection (2026-12-19); the
/// sound is played from when it is open ([`LatePlayer`]).
pub(super) struct Opening {
    wanted: bool,
    task: Option<tokio::task::JoinHandle<Option<nuvira_audio::player::Player>>>,
}

/// The player once open ([`Opening::ready`]): sound arriving before is dropped.
pub(super) type LatePlayer = std::sync::OnceLock<nuvira_audio::player::Player>;

impl Opening {
    pub(super) fn start(terminal_only: bool) -> Self {
        let wanted = wanted(terminal_only);
        let task = wanted.then(|| tokio::task::spawn_blocking(move || start_player(terminal_only)));
        Opening { wanted, task }
    }

    /// The sound is asked for (`Hello.audio`): told before the player is open.
    pub(super) fn wanted(&self) -> bool {
        self.wanted
    }

    /// Waits for the player: none without an output device.
    pub(super) async fn ready(mut self) -> Option<nuvira_audio::player::Player> {
        self.task.take()?.await.ok().flatten()
    }
}

/// The player of the remote computer's sound: none for terminals, with
/// NUVIRA_NO_AUDIO, or without an output device. NUVIRA_AUDIO_DUMP=file.wav also
/// writes what is received (automated tests).
fn start_player(terminal_only: bool) -> Option<nuvira_audio::player::Player> {
    if !wanted(terminal_only) {
        return None;
    }
    let dump = std::env::var_os("NUVIRA_AUDIO_DUMP").map(std::path::PathBuf::from);
    match nuvira_audio::player::Player::start(dump) {
        Ok(p) => Some(p),
        Err(e) => {
            info!("no sound: {e:#}");
            None
        }
    }
}
