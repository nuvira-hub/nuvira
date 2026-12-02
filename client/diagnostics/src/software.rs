//! The installed software: Windows Uninstall registry keys and Store/MSIX
//! packages, Linux dpkg or rpm, flatpak and snap, macOS .app bundles. The
//! list is sorted and capped, hashed (SHA-256 of its protobuf encoding) and
//! split in parts of a size the signalling accepts.

use nuvira_proto::v1::{SoftwareInventory, SoftwareItem};
use prost::Message;
use sha2::{Digest, Sha256};
use std::time::Instant;

// The parsers are tested on every system.
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod linux;
#[cfg(any(target_os = "macos", test))]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod macos;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod win;

/// Longest name, publisher and ID, in characters.
const TEXT_CHARS: usize = 256;
/// Longest version, in characters.
const VERSION_CHARS: usize = 64;

pub fn software() -> (Vec<SoftwareItem>, bool) {
    let started = Instant::now();
    #[cfg(windows)]
    let items = win::list();
    #[cfg(target_os = "linux")]
    let items = linux::list();
    #[cfg(target_os = "macos")]
    let items = macos::list();
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    let items = Vec::new();
    let (items, truncated) = finish(items);
    tracing::debug!(
        count = items.len(),
        user_facing = items.iter().filter(|i| i.user_facing).count(),
        truncated,
        ms = started.elapsed().as_millis() as u64,
        "diagnostics: software listed"
    );
    (items, truncated)
}

/// Cleans every entry (control characters dropped, lengths capped), drops
/// the nameless and the repeated ones (same name, version and scope: the
/// first source wins), sorts by (source, name, version, scope) and caps the
/// list at [`crate::MAX_SOFTWARE`].
pub(crate) fn finish(items: Vec<SoftwareItem>) -> (Vec<SoftwareItem>, bool) {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<SoftwareItem> = items
        .into_iter()
        .map(clean)
        .filter(|i| !i.name.is_empty())
        .filter(|i| seen.insert((i.name.to_lowercase(), i.version.clone(), i.scope.clone())))
        .collect();
    out.sort_by(|a, b| {
        (&a.source, &a.name, &a.version, &a.scope, &a.id)
            .cmp(&(&b.source, &b.name, &b.version, &b.scope, &b.id))
    });
    let truncated = out.len() > crate::MAX_SOFTWARE;
    out.truncate(crate::MAX_SOFTWARE);
    (out, truncated)
}

fn clean(mut i: SoftwareItem) -> SoftwareItem {
    i.name = text(&i.name, TEXT_CHARS);
    i.version = text(&i.version, VERSION_CHARS);
    i.publisher = text(&i.publisher, TEXT_CHARS);
    i.id = text(&i.id, TEXT_CHARS);
    i.installed = i.installed.max(0);
    i
}

/// Without control characters, trimmed, at most `max` characters.
pub(crate) fn text(s: &str, max: usize) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    s.trim().chars().take(max).collect::<String>().trim_end().to_string()
}

pub fn software_hash(items: &[SoftwareItem]) -> String {
    let mut sha = Sha256::new();
    let mut buf = Vec::new();
    for item in items {
        buf.clear();
        item.encode_length_delimited(&mut buf).expect("a Vec grows");
        sha.update(&buf);
    }
    sha.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub fn software_parts(items: Vec<SoftwareItem>, truncated: bool, max_bytes: usize) -> Vec<SoftwareInventory> {
    let hash = software_hash(&items);
    // What a part holds besides its items, at most: the hash, part, parts
    // (u32 varints) and truncated.
    let overhead = SoftwareInventory {
        hash: hash.clone(),
        part: u32::MAX,
        parts: u32::MAX,
        truncated: true,
        items: vec![],
    }
    .encoded_len();
    let budget = max_bytes.saturating_sub(overhead);
    let mut parts: Vec<Vec<SoftwareItem>> = vec![Vec::new()];
    let mut used = 0;
    for item in items {
        let len = item.encoded_len();
        // The item's field: its tag (1 byte), its length and itself.
        let size = 1 + prost::length_delimiter_len(len) + len;
        let current = parts.last_mut().expect("one part at least");
        if !current.is_empty() && used + size > budget {
            parts.push(Vec::new());
            used = 0;
        }
        parts.last_mut().expect("one part at least").push(item);
        used += size;
    }
    let count = parts.len() as u32;
    parts
        .into_iter()
        .enumerate()
        .map(|(n, items)| SoftwareInventory {
            hash: hash.clone(),
            part: n as u32,
            parts: count,
            items,
            truncated,
        })
        .collect()
}

/// Unix seconds of a civil date at 00:00 UTC (None: not a date).
#[cfg_attr(not(any(windows, target_os = "linux", test)), allow(dead_code))]
pub(crate) fn date_unix(year: i64, month: u32, day: u32) -> Option<i64> {
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn item(source: &str, name: &str, version: &str) -> SoftwareItem {
        SoftwareItem {
            name: name.into(),
            version: version.into(),
            source: source.into(),
            scope: "machine".into(),
            ..Default::default()
        }
    }

    #[test]
    fn finish_cleans_dedupes_sorts() {
        let mut long = item("deb", &"n".repeat(300), &"1".repeat(100));
        long.publisher = "p\u{7}ub\r\n".into();
        let (list, truncated) = finish(vec![
            item("rpm", "zeta", "1"),
            item("deb", "  alpha\t", "2"),
            item("deb", "Alpha", "2"),
            item("deb", "", "1"),
            item("deb", "alpha", "1"),
            long,
        ]);
        assert!(!truncated);
        let names: Vec<_> =
            list.iter().map(|i| (i.source.as_str(), i.name.len(), i.version.as_str())).collect();
        assert_eq!(names[0], ("deb", 5, "1"));
        assert_eq!(names[1], ("deb", 5, "2"));
        assert_eq!(list[2].name.chars().count(), TEXT_CHARS);
        assert_eq!(list[2].version.len(), VERSION_CHARS);
        assert_eq!(list[2].publisher, "pub");
        assert_eq!(list[3].source, "rpm");
        assert_eq!(list.len(), 4);

        let many: Vec<_> =
            (0..crate::MAX_SOFTWARE + 10).map(|n| item("deb", &format!("p{n:05}"), "1")).collect();
        let (list, truncated) = finish(many);
        assert!(truncated);
        assert_eq!(list.len(), crate::MAX_SOFTWARE);
        assert_eq!(list[0].name, "p00000");
    }

    #[test]
    fn hash_is_stable() {
        let a = vec![item("deb", "a", "1"), item("deb", "b", "2")];
        let h = software_hash(&a);
        assert_eq!(h.len(), 64);
        assert_eq!(h, software_hash(&a.clone()));
        // Fixed: the encoding must not change between versions of the agent.
        assert_eq!(h, software_hash(&[item("deb", "a", "1"), item("deb", "b", "2")]));
        assert_ne!(h, software_hash(&[item("deb", "a", "1"), item("deb", "b", "3")]));
        assert_ne!(h, software_hash(&[item("deb", "b", "2"), item("deb", "a", "1")]));
        // The empty list's hash is SHA-256 of nothing.
        assert_eq!(software_hash(&[]), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn parts_fit_and_keep_everything() {
        let items: Vec<_> = (0..5000)
            .map(|n| {
                let mut i =
                    item("registry", &format!("Program number {n} with a long name"), "10.0.12345.6789");
                i.publisher = "Some Publisher Corporation".into();
                i.id = format!("{{{n:08}-1234-5678-9ABC-DEF012345678}}");
                i.installed = 1_700_000_000 + n as i64;
                i.size = 123_456_789;
                i.user_facing = true;
                i
            })
            .collect();
        let hash = software_hash(&items);
        let max = 48 * 1024;
        let parts = software_parts(items.clone(), true, max);
        assert!(parts.len() > 5, "{}", parts.len());
        for (n, p) in parts.iter().enumerate() {
            assert!(p.encoded_len() <= max, "part {n}: {}", p.encoded_len());
            assert_eq!((p.part as usize, p.parts as usize, p.hash.as_str()), (n, parts.len(), hash.as_str()));
            assert!(p.truncated);
            // Not wasteful: every part but the last is nearly full.
            if n + 1 < parts.len() {
                assert!(p.encoded_len() > max - 200, "part {n}: {}", p.encoded_len());
            }
        }
        let joined: Vec<_> = parts.into_iter().flat_map(|p| p.items).collect();
        assert_eq!(joined, items);

        let empty = software_parts(Vec::new(), false, max);
        assert_eq!(empty.len(), 1);
        assert_eq!((empty[0].part, empty[0].parts, empty[0].items.len()), (0, 1, 0));
        assert_eq!(empty[0].hash, software_hash(&[]));
        // A tiny limit: one item per part, never an empty one.
        let tiny = software_parts(vec![item("a", "x", "1"), item("a", "y", "1")], false, 10);
        assert_eq!(tiny.iter().map(|p| p.items.len()).collect::<Vec<_>>(), [1, 1]);
    }

    #[test]
    fn dates() {
        assert_eq!(date_unix(1970, 1, 1), Some(0));
        assert_eq!(date_unix(2024, 2, 29), Some(1_709_164_800));
        assert_eq!(date_unix(2026, 11, 30), Some(1_795_996_800));
        assert_eq!(date_unix(2026, 13, 1), None);
        assert_eq!(date_unix(1601, 1, 1), None);
    }

    /// Reads only: the software of this computer, nothing printed but counts.
    #[test]
    fn lists_this_computer() {
        let (items, _) = software();
        let facing = items.iter().filter(|i| i.user_facing).count();
        eprintln!("software: {} entries, {} user facing", items.len(), facing);
        if cfg!(any(windows, target_os = "linux")) {
            assert!(items.len() > 10, "{}", items.len());
        }
        // A Linux system with no menu entries (the CI's ubuntu:22.04 container, a
        // server) has nothing user-facing; with a desktop there is.
        let desktop = cfg!(windows)
            || std::fs::read_dir("/usr/share/applications")
                .map(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "desktop")))
                .unwrap_or(false);
        if cfg!(any(windows, target_os = "linux")) && desktop {
            assert!(facing > 0);
        }
        for i in &items {
            assert!(!i.name.is_empty() && !i.source.is_empty());
            assert!(i.scope == "machine" || i.scope == "user", "{}", i.scope);
            assert!(i.installed == 0 || i.installed > 315_532_800, "{}", i.installed);
        }
        assert!(items.windows(2).all(|w| (&w[0].source, &w[0].name) <= (&w[1].source, &w[1].name)));
        if cfg!(windows) {
            assert!(
                items
                    .iter()
                    .any(|i| i.source == "registry" && !i.version.is_empty() && !i.publisher.is_empty())
            );
        }
    }
}
