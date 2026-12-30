//! Which way to reach nuvira-server when the network lets a connection start
//! and then cuts it (docs/59-blocked-networks.md).
//!
//! Some networks answer the handshake and drop everything a few packets later,
//! over UDP and also over the WebSocket. [`signal::connect_auto`] alone would
//! take UDP again at every attempt, since UDP "works": whoever keeps a
//! connection to the server open (the agent, a phone's share) remembers here how
//! its connections ended, to start from the next way, to wait longer between
//! attempts that lead nowhere, and to tell the person that it is the network.
//!
//! [`signal::connect_auto`]: crate::signal::connect_auto

use std::time::{Duration, Instant};

use crate::ServerTransport;
use crate::signal::{CutOff, is_unreachable};

/// Said to the person when the network keeps cutting the connection (a key of
/// the app's texts).
pub const BLOCKED: &str = "@net.blocked";

/// A connection lost to the network sooner than this was cut short.
const SHORT: Duration = Duration::from_secs(90);

/// Short connections in a row on one way before the next one is taken.
const CUTS_PER_WAY: u32 = 2;

/// Short connections in a row before the person is told.
const CUTS_TO_TELL: u32 = 2;

/// Once the person was told, a new connection has to last this long before it is
/// called good: each one works for a few seconds before it is cut too (10 to 50 s
/// seen), and the status would go back and forth between "ready" and [`BLOCKED`].
const PROVED: Duration = Duration::from_secs(30);

/// Waits before the next attempt after each cut in a row (the last one stays).
/// At most 30 s: a line that is only bad comes back as soon as it can.
const WAITS: [u64; 6] = [5, 5, 5, 10, 20, 30];

/// UDP taken again from a WebSocket and lost before this: the network lets UDP
/// start and then cuts it, so it is looked for less and less often.
const UDP_PROVED: Duration = Duration::from_secs(10 * 60);

/// Longest wait between two looks for UDP: 2^5 times the normal one.
const MAX_ROUNDS: u32 = 5;

/// A way to the server, in the order they are tried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// QUIC over UDP.
    Udp,
    /// The WebSocket on the server's own port.
    WebSocket,
    /// The WebSocket over TLS on port 443, as any web site.
    Tls,
}

impl Way {
    pub fn of(transport: &ServerTransport) -> Self {
        match transport {
            ServerTransport::Udp => Self::Udp,
            ServerTransport::WebSocket(url) if url.starts_with("wss://") => Self::Tls,
            ServerTransport::WebSocket(_) => Self::WebSocket,
        }
    }
}

/// The ways not worth trying now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Avoid {
    pub udp: bool,
    pub websocket: bool,
}

/// What to do after a connection to the server ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Next {
    pub wait: Duration,
    /// The network keeps cutting the connection: say [`BLOCKED`].
    pub blocked: bool,
}

/// A registered connection to the server: over which way and since when.
#[derive(Debug, Clone, Copy)]
pub struct Online {
    way: Way,
    since: Instant,
}

/// How the connections to the server ended lately.
#[derive(Debug, Default)]
pub struct Ways {
    avoid: Avoid,
    /// Cut short in a row, on any way.
    cuts: u32,
    /// Cut short in a row on `last`.
    on_way: u32,
    last: Option<Way>,
    /// UDP is being tried again after a WebSocket ([`Self::back_to_udp`]).
    trying_udp: bool,
    /// Times in a row that UDP tried again did not last.
    rounds: u32,
}

impl Ways {
    /// The ways to leave out of the next attempt.
    pub fn avoid(&self) -> Avoid {
        self.avoid
    }

    /// The person was told that the network cuts the connection ([`BLOCKED`]): that
    /// stays on the screen, through the attempts too, until [`Self::hold`] is over.
    pub fn told(&self) -> bool {
        self.cuts >= CUTS_TO_TELL
    }

    /// How long a connection just registered has to last before the person is told
    /// that all is well: no time at all where nothing was cut lately.
    pub fn hold(&self) -> Duration {
        if self.told() { PROVED } else { Duration::ZERO }
    }

    /// While on a WebSocket, how many times longer than usual to wait before
    /// looking whether UDP gets through again.
    pub fn udp_look_factor(&self) -> u32 {
        1 << self.rounds.min(MAX_ROUNDS)
    }

    /// UDP answers again and the WebSocket is left for it.
    pub fn back_to_udp(&mut self) {
        self.avoid = Avoid::default();
        (self.cuts, self.on_way, self.last) = (0, 0, None);
        self.trying_udp = true;
    }

    /// Registered on the server over `transport`; the value is for [`Self::after`].
    pub fn registered(&mut self, transport: &ServerTransport) -> Online {
        let way = Way::of(transport);
        if way != Way::Udp && std::mem::take(&mut self.trying_udp) {
            // UDP answered the look and then did not even let the registration
            // through.
            self.udp_failed_again();
        }
        Online { way, since: Instant::now() }
    }

    fn udp_failed_again(&mut self) {
        self.rounds = (self.rounds + 1).min(MAX_ROUNDS);
        self.avoid.udp = true;
    }

    /// An attempt ended with `e`; `online` when it got as far as registering.
    pub fn after(&mut self, online: Option<Online>, e: &anyhow::Error) -> Next {
        match online {
            Some(online) => self.ended(online.way, online.since.elapsed(), is_unreachable(e)),
            None => self.failed(e.is::<CutOff>()),
        }
    }

    /// A connection that was registered over `way` ended after `lived`. `cut`:
    /// the network took it (nothing received any more), not the server or us.
    fn ended(&mut self, way: Way, lived: Duration, cut: bool) -> Next {
        if std::mem::take(&mut self.trying_udp) && way == Way::Udp {
            if cut && lived < UDP_PROVED {
                self.udp_failed_again();
            } else {
                self.rounds = 0;
            }
        }
        if !cut || lived >= SHORT {
            (self.cuts, self.on_way, self.last) = (0, 0, None);
            return self.next();
        }
        self.cuts = self.cuts.saturating_add(1);
        self.on_way = if self.last == Some(way) { self.on_way + 1 } else { 1 };
        self.last = Some(way);
        if self.on_way >= CUTS_PER_WAY {
            match way {
                Way::Udp => self.avoid.udp = true,
                // Taken although left out: there is nothing on port 443.
                Way::WebSocket if self.avoid.websocket => self.avoid = Avoid::default(),
                Way::WebSocket => self.avoid.websocket = true,
                // The last way is cut too: all of them again, from the first.
                Way::Tls => self.avoid = Avoid::default(),
            }
            (self.on_way, self.last) = (0, None);
        }
        self.next()
    }

    /// No connection at all this time. `cut`: the server's handshake went
    /// through and then nothing, on every way tried ([`crate::signal::CutOff`]).
    fn failed(&mut self, cut: bool) -> Next {
        self.trying_udp = false;
        // What was left out may be all that works now (another network).
        self.avoid = Avoid::default();
        (self.on_way, self.last) = (0, None);
        if cut {
            self.cuts = self.cuts.saturating_add(1);
            self.next()
        } else {
            // Server or network down: the usual wait, to be back soon.
            self.cuts = 0;
            self.next()
        }
    }

    fn next(&self) -> Next {
        let i = (self.cuts.saturating_sub(1) as usize).min(WAITS.len() - 1);
        Next { wait: Duration::from_secs(WAITS[i]), blocked: self.told() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn a_cut_network_gets_every_way_then_the_message_and_longer_waits() {
        let mut w = Ways::default();
        assert_eq!(w.ended(Way::Udp, S(10), true), Next { wait: S(5), blocked: false });
        assert_eq!(w.avoid(), Avoid::default());
        assert_eq!(w.ended(Way::Udp, S(10), true), Next { wait: S(5), blocked: true });
        assert_eq!(w.avoid(), Avoid { udp: true, websocket: false });
        assert_eq!(w.ended(Way::WebSocket, S(26), true), Next { wait: S(5), blocked: true });
        assert_eq!(w.ended(Way::WebSocket, S(26), true), Next { wait: S(10), blocked: true });
        assert_eq!(w.avoid(), Avoid { udp: true, websocket: true });
        assert_eq!(w.ended(Way::Tls, S(26), true), Next { wait: S(20), blocked: true });
        assert_eq!(w.ended(Way::Tls, S(26), true), Next { wait: S(30), blocked: true });
        // Round again, from UDP, still told and still waiting.
        assert_eq!(w.avoid(), Avoid::default());
        assert_eq!(w.ended(Way::Udp, S(10), true), Next { wait: S(30), blocked: true });
    }

    #[test]
    fn without_port_443_udp_gets_its_turn_again() {
        let mut w = Ways::default();
        for way in [Way::Udp, Way::Udp, Way::WebSocket, Way::WebSocket, Way::WebSocket] {
            w.ended(way, S(10), true);
        }
        assert_eq!(w.avoid(), Avoid { udp: true, websocket: true });
        w.ended(Way::WebSocket, S(10), true);
        assert_eq!(w.avoid(), Avoid::default());
    }

    #[test]
    fn a_way_that_holds_is_kept() {
        let mut w = Ways::default();
        w.ended(Way::Udp, S(10), true);
        w.ended(Way::Udp, S(10), true);
        // The WebSocket held for an hour: a loss now is an ordinary one, and UDP
        // stays left out.
        assert_eq!(w.ended(Way::WebSocket, S(3600), true), Next { wait: S(5), blocked: false });
        assert_eq!(w.avoid(), Avoid { udp: true, websocket: false });
    }

    #[test]
    fn server_restarts_and_outages_change_nothing() {
        let mut w = Ways::default();
        for _ in 0..10 {
            assert_eq!(w.ended(Way::Udp, S(3), false), Next { wait: S(5), blocked: false });
            assert_eq!(w.failed(false), Next { wait: S(5), blocked: false });
        }
        assert_eq!(w.avoid(), Avoid::default());
    }

    #[test]
    fn handshake_and_then_nothing_counts_as_cut() {
        let mut w = Ways::default();
        assert!(!w.failed(true).blocked);
        assert!(w.failed(true).blocked);
        assert!(!w.failed(false).blocked);
    }

    #[test]
    fn once_told_a_connection_has_to_last_before_it_is_called_good() {
        let mut w = Ways::default();
        assert_eq!((w.told(), w.hold()), (false, S(0)));
        w.ended(Way::Udp, S(10), true);
        // Once may happen to any line.
        assert_eq!((w.told(), w.hold()), (false, S(0)));
        w.ended(Way::Udp, S(10), true);
        assert_eq!((w.told(), w.hold()), (true, PROVED));
        w.registered(&ServerTransport::WebSocket("ws://server:21116/nuvira".into()));
        assert_eq!((w.told(), w.hold()), (true, PROVED));
        // It held: a loss afterwards starts from nothing.
        w.ended(Way::WebSocket, S(3600), true);
        assert_eq!((w.told(), w.hold()), (false, S(0)));
    }

    #[test]
    fn udp_that_does_not_last_is_looked_for_less_often() {
        let mut w = Ways::default();
        assert_eq!(w.udp_look_factor(), 1);
        for n in [2, 4, 8, 16, 32, 32] {
            w.back_to_udp();
            assert_eq!(w.avoid(), Avoid::default());
            // Five minutes: not short, but not a UDP to go back to either.
            w.ended(Way::Udp, S(300), true);
            assert_eq!(w.avoid(), Avoid { udp: true, websocket: false });
            assert_eq!(w.udp_look_factor(), n);
        }
        // Cut before the registration: the WebSocket registered instead.
        w.back_to_udp();
        w.registered(&ServerTransport::WebSocket("ws://server:21116/nuvira".into()));
        assert_eq!((w.udp_look_factor(), w.avoid().udp), (32, true));
        // Once it lasts, as before.
        w.back_to_udp();
        w.ended(Way::Udp, S(3600), true);
        assert_eq!((w.udp_look_factor(), w.avoid()), (1, Avoid::default()));
    }
}
