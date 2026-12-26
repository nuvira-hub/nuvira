//! Files and folders copied on this side, listed for the other one: every file
//! and folder under them, with paths relative to the folder that holds them.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

/// At most this many files and folders in one copy (the rest is refused: the file
/// manager is the way for whole disks).
pub const MAX_ENTRIES: usize = 10_000;

/// One file or folder of a copy.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    /// Where it is on this computer.
    pub source: PathBuf,
    /// Relative path with "/" between parts ("photos/a.jpg").
    pub path: String,
    pub size: u64,
    pub dir: bool,
    /// Seconds since 1970, 0 when unknown.
    pub modified: i64,
}

/// Lists `paths` (what was copied) and, for folders, everything under them,
/// folders before their contents. Links are left out (they could lead anywhere,
/// also around in a circle).
pub fn expand(paths: &[PathBuf]) -> Result<Vec<Listed>> {
    let mut out = Vec::new();
    for path in paths {
        let name = match path.file_name() {
            Some(name) => name.to_string_lossy().into_owned(),
            None => bail!("{} cannot be copied", path.display()),
        };
        walk(path, name, &mut out)?;
    }
    if out.is_empty() {
        bail!("nothing to copy");
    }
    Ok(out)
}

fn walk(path: &Path, rel: String, out: &mut Vec<Listed>) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(());
    }
    if out.len() >= MAX_ENTRIES {
        bail!("more than {MAX_ENTRIES} files and folders");
    }
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs() as i64);
    let dir = meta.is_dir();
    out.push(Listed { source: path.to_path_buf(), path: rel.clone(), size: if dir { 0 } else { meta.len() }, dir, modified });
    if dir {
        let mut children: Vec<_> = std::fs::read_dir(path)?.filter_map(|e| e.ok()).collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let name = child.file_name().to_string_lossy().into_owned();
            walk(&child.path(), format!("{rel}/{name}"), out)?;
        }
    }
    Ok(())
}

/// Longest name kept, in bytes (UTF-8; so also at most this many UTF-16 units):
/// with ".part" it stays within the 255 of every usual file system.
pub const MAX_NAME_BYTES: usize = 200;

/// One name (of a file or folder) received from the other side, made safe on every
/// system; every name from there that becomes one here goes through this. Separators
/// and the characters Windows does not accept become "_"; the invisible characters
/// that change the direction of the text are dropped (a right-to-left override can
/// make "evil\u{202e}txt.exe" look like "evilexe.txt"); a name Windows reserves for a
/// device (`CON`, `NUL.txt`, `com1.tar.gz`…) gets a "_" in front; at most
/// [`MAX_NAME_BYTES`], keeping a short extension. The same name always gives the same
/// result; empty when nothing is left ("..", spaces).
pub fn clean_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .filter(|c| !is_bidi_format(*c))
        .map(|c| if c.is_control() || "<>:\"/\\|?*".contains(c) { '_' } else { c })
        .collect();
    let clean = unreserved(trim_name(&clean).to_string());
    // Cut after the prefix (which can make it one byte longer); a cut and trimmed
    // name can be reserved again only when it became short, hence the last check.
    unreserved(trim_name(&shorten(&clean)).to_string())
}

/// Without white space around and dots at the end (Windows drops those).
fn trim_name(name: &str) -> &str {
    name.trim_start().trim_end_matches(|c: char| c.is_whitespace() || c == '.')
}

/// Directional formatting characters (Unicode "bidi controls").
pub fn is_bidi_format(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// `_CON` for `CON`: Windows maps these names, with any extension, to devices.
pub fn unreserved(name: String) -> String {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
        && matches!(
            &stem[3..],
            "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}"
        );
    if numbered || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        format!("_{name}")
    } else {
        name
    }
}

/// At most [`MAX_NAME_BYTES`], cut on a character boundary; an extension shorter
/// than 16 bytes is kept.
fn shorten(name: &str) -> String {
    if name.len() <= MAX_NAME_BYTES {
        return name.to_string();
    }
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && ext.len() < 16 => (stem, &name[stem.len()..]),
        _ => (name, ""),
    };
    let mut end = MAX_NAME_BYTES - ext.len();
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{ext}", trim_name(&stem[..end]))
}

/// A relative path received from the other side, made safe: its parts only
/// (no "..", no roots, no drive letters), each through [`clean_name`]. `None` when
/// nothing is left.
pub fn safe_relative(path: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in path.split(['/', '\\']) {
        let clean = clean_name(part);
        if !clean.is_empty() {
            out.push(clean);
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_folders_before_their_files() {
        let root = std::env::temp_dir().join(format!("nuvira-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("a/b")).unwrap();
        std::fs::write(root.join("a/b/z.txt"), b"hello").unwrap();
        std::fs::write(root.join("a/y.txt"), b"hi").unwrap();
        std::fs::write(root.join("one.txt"), b"1").unwrap();
        let listed = expand(&[root.join("a"), root.join("one.txt")]).unwrap();
        let paths: Vec<_> = listed.iter().map(|l| (l.path.as_str(), l.dir, l.size)).collect();
        assert_eq!(
            paths,
            [("a", true, 0), ("a/b", true, 0), ("a/b/z.txt", false, 5), ("a/y.txt", false, 2), ("one.txt", false, 1)]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn relative_paths_stay_inside() {
        assert_eq!(safe_relative("a/b.txt"), Some(PathBuf::from("a").join("b.txt")));
        assert_eq!(safe_relative("../../etc/passwd"), Some(PathBuf::from("etc").join("passwd")));
        assert_eq!(safe_relative("/abs/x"), Some(PathBuf::from("abs").join("x")));
        assert_eq!(safe_relative("C:\\Windows\\x"), Some(PathBuf::from("C_").join("Windows").join("x")));
        assert_eq!(safe_relative("a/<b>?.txt"), Some(PathBuf::from("a").join("_b__.txt")));
        assert_eq!(safe_relative(".."), None);
        assert_eq!(safe_relative("a/ .. /b"), Some(PathBuf::from("a").join("b")));
        assert_eq!(safe_relative(""), None);
    }

    /// Pasted names cannot hide their extension, nor be a device of Windows.
    #[test]
    fn pasted_names_show_their_extension() {
        assert_eq!(safe_relative("a/evil\u{202e}txt.exe"), Some(PathBuf::from("a").join("eviltxt.exe")));
        assert_eq!(safe_relative("CON/nul.txt"), Some(PathBuf::from("_CON").join("_nul.txt")));
        let long = safe_relative(&format!("{}.exe", "a".repeat(300))).unwrap();
        assert!(long.to_string_lossy().ends_with("a.exe") && long.as_os_str().len() == MAX_NAME_BYTES);
    }

    #[test]
    fn one_name_never_becomes_a_path() {
        assert_eq!(clean_name("log 10:15.txt"), "log 10_15.txt");
        assert_eq!(clean_name("..\\..\\x"), ".._.._x");
        assert_eq!(clean_name(".."), "");
        assert_eq!(clean_name("  "), "");
        assert_eq!(clean_name("città ✓.pdf"), "città ✓.pdf");
    }
}
