//! What the other computer puts on this one's clipboard or disk: images (PNG), names
//! and paths of files, the lists of a drag, names of downloads and prints. A name
//! never becomes a path, a path never leaves its folder. An even first byte: an
//! image; an odd one: text.
#![no_main]

use std::path::Component;

use libfuzzer_sys::fuzz_target;
use nuvira_clipboard::{decode_png, list};

mod manager {
    include!(concat!(env!("OUT_DIR"), "/names.rs"));
    pub fn check(text: &str) {
        for name in [safe_local_name(text), safe_local_name(remote_name(text)), local_folder_name(text)] {
            super::one_name(&name);
            super::one_name(&numbered(&name, 2));
        }
        let _ = remote_join(text, &[text.to_string(), "a".into()]);
    }
}
mod print {
    include!(concat!(env!("OUT_DIR"), "/print_name.rs"));
    pub fn check(text: &str) {
        super::one_name(&file_name(text));
    }
}

fn one_name(name: &str) {
    assert!(!name.is_empty());
    assert!(!name.contains(['/', '\\', '\0', ':']), "{name:?}");
    assert!(name != "." && name != "..", "{name:?}");
}

fuzz_target!(|data: &[u8]| {
    let Some((&kind, data)) = data.split_first() else { return };
    if kind % 2 == 0 {
        if let Ok((w, h, rgba)) = decode_png(data) {
            assert_eq!(rgba.len(), w * h * 4);
        }
        return;
    }
    let text = String::from_utf8_lossy(data);
    let clean = list::clean_name(&text);
    if !clean.is_empty() {
        one_name(&clean);
        assert_eq!(list::clean_name(&clean), clean, "cleaning twice changes the name");
    }
    if let Some(path) = list::safe_relative(&text) {
        assert!(path.components().all(|c| matches!(c, Component::Normal(_))), "{path:?}");
    }
    manager::check(&text);
    print::check(&text);
    let _ = nuvira_clipboard::drag::parse_uri_list(&text);
});
