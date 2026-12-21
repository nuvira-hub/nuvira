//! A direct mDNS question for the instances Avahi lists (Linux).
//!
//! Avahi's ResolveService answers from its cache until the SRV record's TTL
//! (120 s) runs out, and no lookup flag makes it ask the network
//! (avahi-common/defs.h: only USE_WIDE_AREA, USE_MULTICAST, NO_TXT and
//! NO_ADDRESS), so an agent gone without a goodbye (crash, power cut, cable
//! pulled) would stay listed for about two minutes. Windows' DnsServiceResolve
//! asks the network every time and drops it within a scan. This asks the same:
//! one multicast query (RFC 6762 section 5.3, QM, from port 5353, no known
//! answers, so every live responder answers) for the SRV records of the
//! instances, on each interface Avahi saw them on; an instance whose SRV record
//! is not heard within the wait is gone.
//!
//! Port 5353 is shared with avahi-daemon (it binds with SO_REUSEADDR and
//! SO_REUSEPORT as well): multicast datagrams reach every socket bound to the
//! port, so neither takes anything from the other. Responders that answer only
//! from port 5353 to multicast questions (the Windows DNS Client service does not
//! answer unicast or legacy-port questions, measured) are covered this way.
//! When the socket cannot be opened, or no question could be sent, nothing is
//! known and the caller keeps what Avahi said.

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use socket2::{Domain, InterfaceIndexOrAddress, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tracing::debug;

use crate::SERVICE_TYPE;

const MDNS_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 0, 251);
const MDNS_PORT: u16 = 5353;
const TYPE_SRV: u16 = 33;
const CLASS_IN: u16 = 1;
/// Questions in one query: well under a 1500-byte packet with 9-digit IDs.
const QUESTIONS_PER_PACKET: usize = 16;
/// The query is asked again after this, for the instances not heard yet (a lost
/// packet): RFC 6762 section 5.2 wants at least a second between the two.
const REPEAT_AFTER: Duration = Duration::from_millis(1000);

/// Asks the network for the SRV records of `names` (instance names, without the
/// service type) on the interfaces `ifaces` (Avahi's indexes) and listens for
/// `wait`, or until all have answered. `None` when the question could not be
/// asked on any interface; otherwise the interfaces it was asked on and the
/// names heard (lower case).
pub(crate) async fn ask(
    names: &[String],
    ifaces: &[i32],
    wait: Duration,
) -> Option<(HashSet<i32>, HashSet<String>)> {
    let socket = match open() {
        Ok(s) => s,
        Err(e) => {
            debug!("mDNS probe: no socket on port {MDNS_PORT}: {e}");
            return None;
        }
    };
    let packets = queries(names);
    let mut asked = HashSet::new();
    for &iface in ifaces {
        if send_on(&socket, iface, &packets).await {
            asked.insert(iface);
        }
    }
    if asked.is_empty() {
        return None;
    }
    let wanted: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let mut heard = HashSet::new();
    let started = tokio::time::Instant::now();
    let deadline = started + wait;
    let mut repeated = false;
    let mut buf = vec![0u8; 9000];
    while !wanted.is_subset(&heard) {
        let repeat_at = started + REPEAT_AFTER;
        let until = if repeated { deadline } else { deadline.min(repeat_at) };
        match tokio::time::timeout_at(until, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _from))) => {
                for name in answered(&buf[..len]) {
                    if wanted.contains(&name) {
                        heard.insert(name);
                    }
                }
            }
            Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(_) if !repeated && until == repeat_at => {
                repeated = true;
                let missing: Vec<String> =
                    names.iter().filter(|n| !heard.contains(&n.to_lowercase())).cloned().collect();
                let again = queries(&missing);
                for &iface in &asked {
                    send_on(&socket, iface, &again).await;
                }
            }
            Err(_) => break,
        }
    }
    Some((asked, heard))
}

fn open() -> std::io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    s.set_reuse_address(true)?;
    s.set_reuse_port(true)?;
    s.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, MDNS_PORT).into())?;
    s.set_multicast_ttl_v4(255)?;
    // The questions also reach this computer's own Avahi, which answers for an
    // agent running here.
    s.set_multicast_loop_v4(true)?;
    s.set_nonblocking(true)?;
    UdpSocket::from_std(s.into())
}

/// Joins the group and sends the queries on one interface; false when that
/// fails (an interface without multicast, gone since Avahi saw it...).
async fn send_on(socket: &UdpSocket, iface: i32, packets: &[Vec<u8>]) -> bool {
    let Ok(index) = u32::try_from(iface) else { return false };
    let sock = socket2::SockRef::from(socket);
    // Already a member when asked again: not an error worth stopping for.
    let _ = sock.join_multicast_v4_n(&MDNS_GROUP, &InterfaceIndexOrAddress::Index(index));
    if let Err(e) = set_multicast_if_index(&sock, index) {
        debug!("mDNS probe: interface {iface}: {e}");
        return false;
    }
    for p in packets {
        if let Err(e) = socket.send_to(p, SocketAddrV4::new(MDNS_GROUP, MDNS_PORT)).await {
            debug!("mDNS probe: interface {iface}: {e}");
            return false;
        }
    }
    true
}

/// IP_MULTICAST_IF by interface index (struct ip_mreqn, Linux).
fn set_multicast_if_index(sock: &socket2::SockRef<'_>, index: u32) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let req = libc::ip_mreqn {
        imr_multiaddr: libc::in_addr { s_addr: 0 },
        imr_address: libc::in_addr { s_addr: 0 },
        imr_ifindex: index as libc::c_int,
    };
    // SAFETY: a valid socket and a correctly sized ip_mreqn that lives across the call.
    let r = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_IP,
            libc::IP_MULTICAST_IF,
            (&req as *const libc::ip_mreqn).cast(),
            std::mem::size_of::<libc::ip_mreqn>() as libc::socklen_t,
        )
    };
    if r == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The queries for the SRV records of `names`, a few questions each.
fn queries(names: &[String]) -> Vec<Vec<u8>> {
    let names: Vec<&String> = names.iter().filter(|n| !n.is_empty() && n.len() <= 63).collect();
    names
        .chunks(QUESTIONS_PER_PACKET)
        .map(|chunk| {
            // ID 0, flags 0 (a standard query), the questions, no records.
            let mut p = Vec::with_capacity(12 + chunk.len() * 40);
            p.extend_from_slice(&[0, 0, 0, 0]);
            p.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
            p.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
            for name in chunk {
                p.push(name.len() as u8);
                p.extend_from_slice(name.as_bytes());
                for label in SERVICE_TYPE.split('.').chain(["local"]) {
                    p.push(label.len() as u8);
                    p.extend_from_slice(label.as_bytes());
                }
                p.push(0);
                p.extend_from_slice(&TYPE_SRV.to_be_bytes());
                p.extend_from_slice(&CLASS_IN.to_be_bytes());
            }
            p
        })
        .collect()
}

/// The instances (lower case) whose SRV record a response carries with a TTL
/// above 0 (a TTL of 0 is a goodbye), in any of its sections.
fn answered(msg: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if msg.len() < 12 || msg[2] & 0x80 == 0 {
        return out; // not a response
    }
    let count = |i: usize| u16::from_be_bytes([msg[i], msg[i + 1]]) as usize;
    let (questions, records) = (count(4), count(6) + count(8) + count(10));
    let mut at = 12;
    for _ in 0..questions {
        let Some((_, next)) = read_name(msg, at) else { return out };
        at = next + 4;
    }
    let suffix = format!(".{SERVICE_TYPE}.local");
    for _ in 0..records {
        let Some((name, next)) = read_name(msg, at) else { return out };
        let Some(fixed) = msg.get(next..next + 10) else { return out };
        let rtype = u16::from_be_bytes([fixed[0], fixed[1]]);
        let ttl = u32::from_be_bytes([fixed[4], fixed[5], fixed[6], fixed[7]]);
        let len = u16::from_be_bytes([fixed[8], fixed[9]]) as usize;
        at = next + 10 + len;
        if at > msg.len() {
            return out;
        }
        let name = name.to_lowercase();
        if rtype == TYPE_SRV
            && ttl > 0
            && let Some(instance) = name.strip_suffix(&suffix)
        {
            out.push(instance.to_string());
        }
    }
    out
}

/// A name at `at` (labels joined by dots, compression followed) and where the
/// record goes on after it.
fn read_name(msg: &[u8], mut at: usize) -> Option<(String, usize)> {
    let mut labels: Vec<String> = Vec::new();
    let mut end = None;
    for _ in 0..64 {
        let len = *msg.get(at)? as usize;
        match len {
            0 => {
                return Some((labels.join("."), end.unwrap_or(at + 1)));
            }
            l if l & 0xC0 == 0xC0 => {
                let ptr = ((l & 0x3F) << 8) | *msg.get(at + 1)? as usize;
                end.get_or_insert(at + 2);
                at = ptr;
            }
            l if l < 64 => {
                let label = msg.get(at + 1..at + 1 + l)?;
                labels.push(String::from_utf8_lossy(label).into_owned());
                at += 1 + l;
            }
            _ => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A response with the question echoed, a PTR to the instance and its SRV
    /// record by a compressed name.
    fn response(instance: &str, ttl: u32) -> Vec<u8> {
        let mut q = queries(&[instance.to_string()]).remove(0);
        q[2] = 0x84; // response, authoritative
        q[7] = 2; // two answers
        // PTR _nuvira._udp.local -> instance (pointer to the question's name at 12).
        let service_at = 12 + 1 + instance.len();
        q.extend_from_slice(&[0xC0 | (service_at >> 8) as u8, service_at as u8]);
        q.extend_from_slice(&12u16.to_be_bytes());
        q.extend_from_slice(&[0, 1, 0, 0, 0x11, 0x94, 0, 2, 0xC0, 12]);
        // SRV by a pointer to the question's name.
        q.extend_from_slice(&[0xC0, 12]);
        q.extend_from_slice(&TYPE_SRV.to_be_bytes());
        q.extend_from_slice(&[0x80, 1]);
        q.extend_from_slice(&ttl.to_be_bytes());
        let target = [4, b'h', b'o', b's', b't', 0];
        q.extend_from_slice(&((6 + target.len()) as u16).to_be_bytes());
        q.extend_from_slice(&[0, 0, 0, 0, 0x52, 0x7C]);
        q.extend_from_slice(&target);
        q
    }

    #[test]
    fn query_asks_for_the_srv_records() {
        let p = queries(&["123456789".into(), "987654321".into()]);
        assert_eq!(p.len(), 1);
        assert_eq!(&p[0][..12], &[0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0]);
        let (name, next) = read_name(&p[0], 12).unwrap();
        assert_eq!(name, "123456789._nuvira._udp.local");
        assert_eq!(&p[0][next..next + 4], &[0, 33, 0, 1]);
        let many: Vec<String> = (0..40).map(|i| format!("{:09}", i)).collect();
        assert_eq!(queries(&many).len(), 3);
    }

    #[test]
    fn srv_answers_are_heard_and_goodbyes_are_not() {
        assert_eq!(answered(&response("123456789", 120)), vec!["123456789"]);
        assert!(answered(&response("123456789", 0)).is_empty());
        // A query (even with the name in it) is not an answer.
        assert!(answered(&queries(&["123456789".into()])[0]).is_empty());
        // Cut short or looping: nothing, no panic.
        let r = response("123456789", 120);
        for cut in 0..r.len() {
            let _ = answered(&r[..cut]);
        }
        assert_eq!(read_name(&[0xC0, 0], 0), None);
    }
}
