//! The NuviraHub computers of the local network ("On this network").
//!
//! An agent connected to its server announces itself with DNS-SD over mDNS
//! (RFC 6762/6763) as `<ID>._nuvira._udp.local`, with a TXT record that carries
//! its ID, computer name, operating system and a tag of its server; the app looks
//! for these announcements to list the computers it can connect to without
//! typing their ID. The connection itself is the usual one, through the server.
//!
//! Each system's own DNS-SD service does the work, so no program opens port 5353
//! by itself and no firewall rule is needed: the DNS Client service on Windows
//! (`DnsServiceRegister` / `DnsServiceBrowse`, Windows 10 1903 or later), Avahi
//! over D-Bus on Linux, mDNSResponder (Bonjour) on macOS. Where the service is
//! missing (Avahi not running) announcing and searching fail and the callers
//! carry on without the list. One exception: on Linux a scan also asks the
//! network itself whether the instances Avahi lists still answer (Avahi answers
//! from its cache for two minutes), on port 5353 shared with avahi-daemon, which
//! needs no firewall rule either (see `mdns_probe`).

use std::time::Duration;

use anyhow::Result;

#[cfg(target_os = "linux")]
mod avahi;
#[cfg(target_os = "macos")]
mod bonjour;
#[cfg(target_os = "linux")]
mod mdns_probe;
#[cfg(windows)]
mod windows_dns;

/// The DNS-SD service type, without the domain.
pub const SERVICE_TYPE: &str = "_nuvira._udp";
/// Version of the TXT record's content.
const TXT_VERSION: &str = "1";
/// Longest computer name announced (a TXT string holds at most 255 bytes).
const MAX_NAME: usize = 63;

/// What an agent announces.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Announcement {
    /// The 9-digit ID on its server.
    pub id: String,
    /// The computer's name.
    pub name: String,
    /// `windows`, `macos` or `linux`.
    pub os: String,
    /// [`server_tag`] of the server the ID belongs to.
    pub server: String,
    /// Direct connection without the server (docs/49-lan-discovery.md): the UDP
    /// port of the agent's listener, 0 when it has none.
    pub port: u16,
    /// Its device key (Ed25519, 64 hex digits), with `port`.
    pub key: String,
    /// Its IPv4 addresses on the local network, at most [`MAX_ADDRS`].
    pub addrs: Vec<std::net::Ipv4Addr>,
}

/// Most addresses announced.
pub const MAX_ADDRS: usize = 4;

/// A computer found on the local network.
pub type Found = Announcement;

impl Announcement {
    /// The TXT record's strings (`key=value`).
    pub fn txt(&self) -> Vec<String> {
        let mut txt = vec![
            format!("v={TXT_VERSION}"),
            format!("id={}", self.id),
            format!("n={}", short_name(&self.name)),
            format!("os={}", self.os),
            format!("s={}", self.server),
        ];
        if self.port != 0 && valid_key(&self.key) && !self.addrs.is_empty() {
            txt.push(format!("p={}", self.port));
            txt.push(format!("k={}", self.key));
            let addrs: Vec<String> = self.addrs.iter().take(MAX_ADDRS).map(|a| a.to_string()).collect();
            txt.push(format!("a={}", addrs.join(",")));
        }
        txt
    }

    /// Back from a TXT record; `None` when it is not a valid announcement.
    pub fn from_txt<S: AsRef<str>>(strings: &[S]) -> Option<Self> {
        let mut a = Announcement::default();
        for s in strings {
            let Some((key, value)) = s.as_ref().split_once('=') else { continue };
            match key {
                "id" => a.id = value.to_string(),
                "n" => a.name = short_name(value),
                "os" => a.os = value.chars().filter(|c| c.is_ascii_alphanumeric()).take(16).collect(),
                "s" => a.server = value.chars().filter(|c| c.is_ascii_hexdigit()).take(16).collect(),
                "p" => a.port = value.parse().unwrap_or(0),
                "k" => a.key = value.to_ascii_lowercase(),
                "a" => {
                    a.addrs = value.split(',').filter_map(|v| v.trim().parse().ok()).take(MAX_ADDRS).collect()
                }
                _ => {}
            }
        }
        // The direct connection needs all three.
        if a.port == 0 || !valid_key(&a.key) || a.addrs.is_empty() {
            (a.port, a.key, a.addrs) = (0, String::new(), Vec::new());
        }
        valid_id(&a.id).then_some(a)
    }

    /// The DNS-SD instance name: the ID, unique on the network.
    pub fn instance(&self) -> &str {
        &self.id
    }
}

/// A device key as announced: 64 hex digits.
fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Announcement {
    /// The announced device key, when there is one.
    pub fn key_bytes(&self) -> Option<[u8; 32]> {
        if !valid_key(&self.key) {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&self.key[2 * i..2 * i + 2], 16).ok()?;
        }
        Some(out)
    }
}

/// An ID as the server gives them: 9 digits.
pub fn valid_id(id: &str) -> bool {
    id.len() == 9 && id.bytes().all(|b| b.is_ascii_digit())
}

fn short_name(name: &str) -> String {
    let clean: String = name.chars().filter(|c| !c.is_control()).collect();
    let clean = clean.trim();
    let mut end = clean.len().min(MAX_NAME);
    while !clean.is_char_boundary(end) {
        end -= 1;
    }
    clean[..end].to_string()
}

/// Tag of a server in the announcements: the start of its certificate's
/// fingerprint in hex, so that the app lists only computers it can reach with the
/// same ID (the same server), without naming the server on the network.
pub fn server_tag(fingerprint: &[u8]) -> String {
    fingerprint.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

/// The operating system's name in the announcements.
pub fn this_os() -> &'static str {
    std::env::consts::OS
}

/// An announcement in progress: it ends when this is dropped, or with
/// [`Announcer::withdraw`].
pub struct Announcer {
    #[cfg(windows)]
    inner: windows_dns::Registration,
    #[cfg(target_os = "linux")]
    _inner: avahi::Registration,
    #[cfg(target_os = "macos")]
    _inner: bonjour::Registration,
}

/// What the system's DNS-SD service said of an announcement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnounceState {
    /// Not said yet (Windows answers a moment later).
    Pending,
    /// Announced.
    Announced,
    /// Refused, with the service's status.
    Refused(u32),
}

impl Announcer {
    /// What the system's service said of it. Windows says it a moment after
    /// [`announce`]; Avahi and Bonjour as they accept it.
    pub fn state(&self) -> AnnounceState {
        #[cfg(windows)]
        {
            match self.inner.status() {
                None => AnnounceState::Pending,
                Some(0) => AnnounceState::Announced,
                Some(status) => AnnounceState::Refused(status),
            }
        }
        #[cfg(not(windows))]
        {
            AnnounceState::Announced
        }
    }

    /// Ends the announcement and waits up to `wait` for the system's service to
    /// confirm it (Windows; Avahi and Bonjour end it when the connection to them
    /// closes, at once). An agent that leaves withdraws it this way: on Windows a
    /// record never withdrawn stays until the computer restarts, with a port
    /// nobody listens on any more.
    pub async fn withdraw(self, wait: Duration) {
        #[cfg(windows)]
        self.inner.withdraw(wait).await;
        #[cfg(not(windows))]
        {
            let _ = wait;
            drop(self);
        }
    }
}

/// Announces this computer on the local network until the [`Announcer`] is dropped.
pub async fn announce(a: &Announcement) -> Result<Announcer> {
    anyhow::ensure!(valid_id(&a.id), "not an ID: {}", a.id);
    #[cfg(windows)]
    {
        Ok(Announcer { inner: windows_dns::register(a)? })
    }
    #[cfg(target_os = "linux")]
    {
        Ok(Announcer { _inner: avahi::register(a).await? })
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Announcer { _inner: bonjour::register(a)? })
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        anyhow::bail!("no DNS-SD on this system")
    }
}

/// Before the first announcement of `id` by this agent: withdraws what agents
/// before it left behind (Windows: the DNS Client service keeps a record that
/// was not withdrawn until the computer restarts, also under the names it gives
/// on a clash, "<ID>(1)"...), waiting up to `wait`. Nothing to do elsewhere
/// (Avahi and Bonjour end an announcement with the program that made it). The
/// names withdrawn.
pub async fn withdraw_leftovers(id: &str, wait: Duration) -> Vec<String> {
    if !valid_id(id) {
        return Vec::new();
    }
    #[cfg(windows)]
    {
        windows_dns::withdraw_leftovers(id, wait).await
    }
    #[cfg(not(windows))]
    {
        let _ = wait;
        Vec::new()
    }
}

/// The computers that announce themselves on the local network, gathered for
/// `wait`, sorted by name; each ID once (for a list of computers).
pub async fn scan(wait: Duration) -> Result<Vec<Found>> {
    Ok(tidy(scan_all(wait).await?))
}

/// Every announcement seen in `wait`, also several of the same ID (an agent
/// that is starting and one that is leaving, or records left behind with a port
/// nobody listens on any more): for connecting, where each place is tried.
/// Identical ones once.
pub async fn scan_all(wait: Duration) -> Result<Vec<Found>> {
    #[cfg(windows)]
    let found = windows_dns::browse(wait).await?;
    #[cfg(target_os = "linux")]
    let found = avahi::browse(wait).await?;
    #[cfg(target_os = "macos")]
    let found = bonjour::browse(wait).await?;
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let found: Vec<Found> = {
        let _ = wait;
        anyhow::bail!("no DNS-SD on this system")
    };
    Ok(distinct(found))
}

fn distinct(found: Vec<Found>) -> Vec<Found> {
    let mut out: Vec<Found> = Vec::with_capacity(found.len());
    for f in found {
        if !out.contains(&f) {
            out.push(f);
        }
    }
    out
}

fn tidy(mut found: Vec<Found>) -> Vec<Found> {
    found.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then(a.id.cmp(&b.id)));
    let mut seen = std::collections::HashSet::new();
    found.retain(|f| seen.insert(f.id.clone()));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Announcement {
        Announcement {
            id: "123456789".into(),
            name: "Reception PC".into(),
            os: "windows".into(),
            server: "a1b2c3d4".into(),
            ..Default::default()
        }
    }

    #[test]
    fn txt_round_trip() {
        let a = sample();
        assert_eq!(Announcement::from_txt(&a.txt()), Some(a));
        // With the direct connection.
        let mut d = sample();
        d.port = 50123;
        d.key = "ab".repeat(32);
        d.addrs = vec!["192.168.1.20".parse().unwrap(), "10.0.0.7".parse().unwrap()];
        let txt = d.txt();
        assert!(txt.contains(&"a=192.168.1.20,10.0.0.7".to_string()));
        let back = Announcement::from_txt(&txt).unwrap();
        assert_eq!(back, d);
        assert_eq!(back.key_bytes(), Some([0xab; 32]));
        // Incomplete (no key, or an address list that does not parse): no direct connection.
        let mut half = d.clone();
        half.key = "xyz".into();
        assert!(!half.txt().iter().any(|t| t.starts_with("p=")));
        let key = format!("k={}", "ab".repeat(32));
        let back = Announcement::from_txt(&["id=123456789", "p=1", &key, "a=x"]).unwrap();
        assert_eq!((back.port, back.key.as_str(), back.addrs.len()), (0, "", 0));
    }

    #[test]
    fn txt_without_a_valid_id_is_ignored() {
        assert_eq!(Announcement::from_txt(&["v=1", "n=x"]), None);
        assert_eq!(Announcement::from_txt(&["id=12345678x"]), None);
        assert_eq!(Announcement::from_txt(&["id=1234567890"]), None);
    }

    #[test]
    fn txt_values_are_cleaned() {
        let long = "Ä".repeat(60);
        let a = Announcement::from_txt(&[
            "id=987654321".to_string(),
            format!("n=  {long}\u{7}  "),
            "os=win<dows>".to_string(),
            "s=zz12ab".to_string(),
            "unknown=1".to_string(),
            "noequals".to_string(),
        ])
        .unwrap();
        assert!(a.name.len() <= MAX_NAME);
        assert!(a.name.chars().all(|c| c == 'Ä'));
        assert_eq!(a.os, "windows");
        assert_eq!(a.server, "12ab");
    }

    #[test]
    fn server_tag_is_short_hex() {
        assert_eq!(server_tag(&[0xab, 0x01, 0xff, 0x10, 0x99]), "ab01ff10");
    }

    #[test]
    fn every_place_of_an_id_is_kept_for_connecting() {
        let mut stale = sample();
        stale.port = 50001;
        let mut live = sample();
        live.port = 64272;
        let out = distinct(vec![stale.clone(), live.clone(), stale.clone()]);
        assert_eq!(out, vec![stale, live.clone()]);
        assert_eq!(tidy(out).len(), 1, "the list shows the computer once");
    }

    #[test]
    fn tidy_sorts_and_keeps_each_id_once() {
        let mut b = sample();
        b.id = "111111111".into();
        b.name = "archive".into();
        let mut c = sample();
        c.name = "Zeta".into();
        let out = tidy(vec![sample(), c, b.clone(), sample()]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], b);
        assert_eq!(out[1].id, "123456789");
    }
}
