//! Files and links the programs read: an address book in CSV, the policies, the
//! customisation of the app (also appended to its installer), `nuvirahub://` links,
//! crash files and what of them may leave the computer. The first byte picks one.
#![no_main]

use libfuzzer_sys::fuzz_target;

mod address_book {
    use serde::{Deserialize, Serialize};
    include!(concat!(env!("OUT_DIR"), "/entry.rs"));
}
#[allow(dead_code)]
mod book_csv {
    include!(concat!(env!("OUT_DIR"), "/book_csv.rs"));
}
#[allow(dead_code)]
mod branding {
    use serde::{Deserialize, Serialize};
    include!(concat!(env!("OUT_DIR"), "/app_branding.rs"));
    pub fn check(data: &[u8]) {
        if let Ok(b) = serde_json::from_slice::<Branding>(data) {
            let b = b.cleaned();
            assert!(b.name.chars().count() <= 60 && b.logo.len() <= 700_000);
            assert!(b.support_url.is_empty() || b.support_url.starts_with("https://"));
        }
    }
}
#[allow(dead_code)]
mod trailer {
    include!(concat!(env!("OUT_DIR"), "/service_branding.rs"));
}
#[allow(dead_code)]
mod policy {
    include!(concat!(env!("OUT_DIR"), "/policy.rs"));
    pub fn check(data: &[u8]) {
        if let Ok(v) = serde_json::from_slice(data) {
            let p = from_keys(&v);
            let _ = (p.is_empty(), p.error_rules(), p.same_for_service(&Policy::default()));
        }
    }
}
mod invite {
    include!(concat!(env!("OUT_DIR"), "/invite.rs"));
    pub fn check(link: &str) {
        if let Some((code, server)) = from_url(link) {
            assert!(format(&code).len() == CODE_LEN + 1 && server.len() <= 255);
        }
        let _ = is_queue_link(link);
        if let Some(id) = take_link(link) {
            assert!(!id.is_empty() && id.is_ascii());
        }
    }
}
mod cups {
    include!(concat!(env!("OUT_DIR"), "/cups.rs"));
    pub fn check(text: &str) {
        let local = "127.0.0.1:21222".parse().unwrap();
        let _ = (owner_in_table(text, local, None), owner_in_table(text, local, Some(local)));
    }
}
mod log_time {
    include!(concat!(env!("OUT_DIR"), "/log_time.rs"));
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else { return };
    let text = String::from_utf8_lossy(data);
    match kind % 8 {
        0 => {
            if let Ok((entries, _)) = book_csv::parse(&text) {
                let entries: Vec<_> = entries.into_iter().map(|(_, e)| e).collect();
                let (again, skipped) = book_csv::parse(&book_csv::export(&entries)).expect("its own export");
                assert_eq!((again.len(), skipped.len()), (entries.len(), 0));
            }
        }
        1 => branding::check(data),
        2 => {
            let path = format!("/dev/shm/nuvira-fuzz-trailer-{}", std::process::id());
            if std::fs::write(&path, data).is_ok() {
                if let Some(doc) = trailer::read_trailer(path.as_ref()) {
                    assert!(doc.len() < data.len());
                }
                let _ = std::fs::write(&path, trailer::trailer(data));
                let doc = trailer::read_trailer(path.as_ref());
                assert_eq!(doc.unwrap_or_default(), data);
                let _ = std::fs::remove_file(&path);
            }
        }
        3 => policy::check(data),
        4 => {
            invite::check(&text);
            invite::check(&format!("nuvirahub://invite/{text}"));
            invite::check(&format!("nuvirahub://take/{text}"));
        }
        5 => cups::check(&text),
        6 => {
            let _ = log_time::parse_timestamp_ms(&text);
        }
        _ => {
            let file = format!("NuviraHub crash report\ncomponent: agent\n{text}");
            for text in [text.as_ref(), &file] {
                if let Some(report) = nuvira_reports::Report::parse(text) {
                    let scrub =
                        nuvira_reports::filter::Scrub::with(&["mario.rossi".into()], &["PC-UFFICIO".into()]);
                    let out = report.filtered(&scrub);
                    assert!(out.text().len() <= nuvira_reports::report::MAX_TEXT);
                    let _ = nuvira_reports::sentry::frames(&out.backtrace);
                    let _ = nuvira_reports::sentry::native_frames(&out.native);
                }
            }
        }
    }
});
