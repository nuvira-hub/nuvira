//! Small binary answers from the network: the relay's (addresses of the other side),
//! mDNS and NetBIOS answers of anyone on the LAN, the certificate of the other side,
//! the announcement of a computer, the public value of the password exchange.
//! The first byte picks the parser.
#![no_main]

use libfuzzer_sys::fuzz_target;

mod p2p {
    use std::net::SocketAddr;
    include!(concat!(env!("OUT_DIR"), "/p2p.rs"));
    pub fn check(data: &[u8]) {
        let c = parse_candidates(data);
        assert!(c.locals.len() <= 255 && c.all().len() <= 256);
        if let Some((addr, rest)) = parse_addr(data) {
            let mut again = Vec::new();
            push_addr(&mut again, addr);
            assert_eq!([again.as_slice(), rest].concat(), data);
        }
        if let Some(token) = data.get(5..21) {
            let _ = bound_state(data, token.try_into().unwrap());
        }
    }
}
mod signal {
    include!(concat!(env!("OUT_DIR"), "/signal.rs"));
    pub fn check(data: &[u8]) {
        let _ = is_version_negotiation(data);
    }
}
#[allow(dead_code)]
mod netscan {
    include!(concat!(env!("OUT_DIR"), "/netscan.rs"));
    pub fn check(data: &[u8]) {
        let _ = parse_nbstat(data);
        for header in [0, 92, data.len()] {
            let _ = neighbours::parse_route_dump(data, header);
        }
        let text = String::from_utf8_lossy(data);
        let _ = neighbours::parse_proc_arp(&text);
        let _ = neighbours::parse_arp_an(&text);
    }
}
mod mdns {
    use nuvira_discovery::SERVICE_TYPE;
    include!(concat!(env!("OUT_DIR"), "/mdns.rs"));
    pub fn check(data: &[u8]) {
        let _ = answered(data);
    }
}

fn spake(data: &[u8]) {
    use spake2::{Ed25519Group, Identity, Password, Spake2};
    let (a, b) = (Identity::new(b"viewer"), Identity::new(b"agent"));
    let (state, _) = Spake2::<Ed25519Group>::start_a(&Password::new(b"prova"), &a, &b);
    let _ = state.finish(data);
    let (state, _) = Spake2::<Ed25519Group>::start_b(&Password::new(b"prova"), &a, &b);
    let _ = state.finish(data);
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else { return };
    match kind % 7 {
        0 => p2p::check(data),
        1 => signal::check(data),
        2 => netscan::check(data),
        3 => mdns::check(data),
        4 => {
            let _ = nuvira_transport::p2p::cert_key(&data.to_vec().into());
        }
        5 => {
            let text = String::from_utf8_lossy(data);
            let strings: Vec<&str> = text.split('\n').collect();
            if let Some(a) = nuvira_discovery::Announcement::from_txt(&strings) {
                let _ = a.key_bytes();
                let again = nuvira_discovery::Announcement::from_txt(&a.txt()).expect("its own TXT");
                assert_eq!(again.id, a.id);
            }
        }
        _ => spake(data),
    }
});
