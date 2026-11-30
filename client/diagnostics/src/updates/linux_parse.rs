//! Pure parts of the Linux updates (tested on every system): PackageKit info
//! values, `apt-check` output, kernel versions.

use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Kind {
    pub security: bool,
    pub important: bool,
}

/// The `info` of a PackageKit `Package` signal emitted by GetUpdates.
/// PackageKit 1.x (lib/packagekit-glib2/pk-enum.h, PkInfoEnum): 7 important,
/// 8 security, 26 critical; since 1.2.6 the update severity (a PkInfoEnum
/// too) is packed in the upper 16 bits. PackageKit 2.x (not released yet):
/// 13 UPDATE_SECURITY, severity PkSeverityEnum (3 high, 4 critical).
pub(crate) fn classify(pk_major: u32, info: u32) -> Kind {
    let (base, severity) = (info & 0xffff, info >> 16);
    if pk_major >= 2 {
        Kind { security: base == 13, important: (3..=4).contains(&severity) }
    } else {
        Kind { security: base == 8, important: matches!(base, 7 | 26) || matches!(severity, 7 | 26) }
    }
}

/// "name;version;arch;data" → "name version".
pub(crate) fn package_title(package_id: &str) -> String {
    let mut parts = package_id.split(';');
    let name = parts.next().unwrap_or("");
    match parts.next() {
        Some(v) if !v.is_empty() => format!("{name} {v}"),
        _ => name.to_string(),
    }
}

/// `apt-check` writes "pending;security" on stderr.
pub(crate) fn apt_check(stderr: &str) -> Option<(u32, u32)> {
    let line = stderr.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    let (a, b) = line.split_once(';')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// Natural order of version strings (numbers compared as numbers).
pub(crate) fn version_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (trim_zeros(&a[..na]), trim_zeros(&b[..nb]));
                let o = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                if o != Ordering::Equal {
                    return o;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let z = d.iter().take_while(|c| **c == b'0').count();
    &d[z.min(d.len().saturating_sub(1))..]
}

/// A restart is needed when an installed kernel is newer than the running one.
/// `None`: no installed kernel known.
pub(crate) fn kernel_reboot(running: &str, installed: &[String]) -> Option<bool> {
    let newest = installed.iter().max_by(|a, b| version_cmp(a, b))?;
    Some(version_cmp(newest, running) == Ordering::Greater)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packagekit_1_info() {
        let k = |info| classify(1, info);
        assert_eq!(k(8), Kind { security: true, important: false });
        assert_eq!(k(7), Kind { security: false, important: true });
        assert_eq!(k(26), Kind { security: false, important: true });
        assert_eq!(k(5), Kind { security: false, important: false }); // normal
        assert_eq!(k(6), Kind { security: false, important: false }); // bugfix
        assert_eq!(k(4), Kind { security: false, important: false }); // enhancement
        // Severity packed in the upper 16 bits (1.2.6+).
        assert_eq!(k(8 | (26 << 16)), Kind { security: true, important: true });
        assert_eq!(k(6 | (7 << 16)), Kind { security: false, important: true });
        assert_eq!(k(6 | (3 << 16)), Kind { security: false, important: false });
    }

    #[test]
    fn packagekit_2_info() {
        assert_eq!(classify(2, 13), Kind { security: true, important: false });
        assert_eq!(classify(2, 12 | (4 << 16)), Kind { security: false, important: true });
        assert_eq!(classify(2, 12 | (2 << 16)), Kind { security: false, important: false });
        assert_eq!(classify(2, 8), Kind { security: false, important: false });
    }

    #[test]
    fn package_titles() {
        assert_eq!(
            package_title("openssl;3.0.13-0ubuntu3.4;amd64;noble-security"),
            "openssl 3.0.13-0ubuntu3.4"
        );
        assert_eq!(package_title("bash"), "bash");
    }

    #[test]
    fn apt_check_output() {
        assert_eq!(apt_check("12;3"), Some((12, 3)));
        assert_eq!(apt_check("W: something\n0;0\n"), Some((0, 0)));
        assert_eq!(apt_check(""), None);
        assert_eq!(apt_check("E: Error: BrokenCount > 0"), None);
    }

    #[test]
    fn kernels() {
        assert_eq!(version_cmp("6.8.0-49-generic", "6.8.0-45-generic"), Ordering::Greater);
        assert_eq!(version_cmp("6.10.0-1-generic", "6.9.12-1-generic"), Ordering::Greater);
        assert_eq!(version_cmp("6.11.5-300.fc41.x86_64", "6.11.5-300.fc41.x86_64"), Ordering::Equal);
        let installed = vec!["6.8.0-45-generic".to_string(), "6.8.0-49-generic".to_string()];
        assert_eq!(kernel_reboot("6.8.0-45-generic", &installed), Some(true));
        assert_eq!(kernel_reboot("6.8.0-49-generic", &installed), Some(false));
        assert_eq!(kernel_reboot("6.8.0-49-generic", &[]), None);
        let fedora = vec!["6.17.4-200.fc43.x86_64".to_string(), "6.17.10-200.fc43.x86_64".to_string()];
        assert_eq!(kernel_reboot("6.17.4-200.fc43.x86_64", &fedora), Some(true));
    }
}
