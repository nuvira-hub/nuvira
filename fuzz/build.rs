//! Some parsers are private functions of crates that are too heavy to build here
//! (the app, the viewer's window, the agent). Instead of opening them up for the
//! tests, this copies them as they are out of their source: whole files without
//! their tests, or single items by the start of their first line. An item that is
//! renamed or removed stops the build.

use std::path::Path;
use std::{env, fs};

/// (generated file, source, items; none: the whole file).
const PIECES: &[(&str, &str, &[&str])] = &[
    (
        "p2p.rs",
        "client/transport/src/p2p.rs",
        &[
            "const RELAY_BOUND",
            "struct Candidates",
            "impl Candidates",
            "fn parse_addr(",
            "fn push_addr(",
            "fn parse_candidates(",
            "fn bound_state(",
        ],
    ),
    ("signal.rs", "client/transport/src/signal.rs", &["fn is_version_negotiation("]),
    (
        "netscan.rs",
        "client/agent/src/netscan.rs",
        &["fn parse_nbstat(", "pub(crate) fn hidden_mac(", "mod neighbours {"],
    ),
    ("mdns.rs", "client/discovery/src/mdns_probe.rs", &["const TYPE_SRV", "fn answered(", "fn read_name("]),
    ("update_http.rs", "client/update/src/lib.rs", &["const TIMEOUT", "async fn exchange<"]),
    (
        "names.rs",
        "client/viewer/src/filemanager.rs",
        &[
            "fn remote_join(",
            "fn local_folder_name(",
            "fn remote_name(",
            "fn safe_local_name(",
            "fn numbered(",
        ],
    ),
    ("print_name.rs", "client/viewer/src/printing.rs", &["fn file_name("]),
    ("book_csv.rs", "client/app/src/book_csv.rs", &[]),
    ("entry.rs", "client/app/src/address_book.rs", &["pub struct EntryUi"]),
    ("app_branding.rs", "client/app/src/branding.rs", &["pub struct Branding", "impl Branding"]),
    ("service_branding.rs", "client/service/src/branding.rs", &[]),
    (
        "policy.rs",
        "client/service/src/policy.rs",
        &[
            "pub struct Policy",
            "impl Policy",
            "fn error_rule(",
            "fn usable_hash(",
            "fn from_keys(",
            "fn rule_text(",
        ],
    ),
    (
        "invite.rs",
        "client/app/src/invite.rs",
        &[
            "const CODE_LEN",
            "pub(crate) fn normalize(",
            "fn format(",
            "pub(crate) fn valid_code(",
            "fn valid_server(",
            "pub(crate) fn from_url(",
            "pub(crate) fn is_queue_link(",
            "pub(crate) fn take_link(",
        ],
    ),
    ("cups.rs", "client/cups/src/lib.rs", &["fn owner_in_table("]),
    (
        "log_time.rs",
        "client/systools/src/common.rs",
        &["pub fn days_from_civil(", "pub fn parse_timestamp_ms("],
    ),
];

fn main() {
    let root = Path::new(&env::var("CARGO_MANIFEST_DIR").unwrap()).join("..");
    let out = env::var("OUT_DIR").unwrap();
    for (name, source, items) in PIECES {
        let path = root.join(source);
        println!("cargo:rerun-if-changed={}", path.display());
        let text =
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("{source}: {e}")).replace("\r\n", "\n");
        // Inner doc comments are not allowed in an included file.
        let lines: Vec<&str> = text
            .lines()
            .take_while(|l| !l.starts_with("mod tests {"))
            .filter(|l| !l.starts_with("//!") && *l != "#[cfg(test)]")
            .collect();
        let copy = if items.is_empty() {
            lines.join("\n")
        } else {
            items.iter().map(|i| item(&lines, i).unwrap_or_else(|| panic!("{source}: no {i}"))).collect()
        };
        fs::write(Path::new(&out).join(name), copy).unwrap();
    }
}

/// The item whose first line starts with `start`, with its attributes, up to the
/// closing brace in the first column.
fn item(lines: &[&str], start: &str) -> Option<String> {
    let first = lines.iter().position(|l| l.starts_with(start))?;
    let attributes =
        lines[..first].iter().rev().take_while(|l| l.starts_with("#[") || l.starts_with("///")).count();
    let one_line = lines[first].ends_with(';');
    let last = if one_line { first } else { first + lines[first..].iter().position(|l| *l == "}")? };
    Some(lines[first - attributes..=last].join("\n") + "\n")
}
