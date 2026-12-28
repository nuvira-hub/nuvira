//! nuvira-release — release key and signed updates.
//!
//! ```text
//! nuvira-release keygen                      creates the release key (once)
//! nuvira-release sign target\release\nuvira.exe --out dist\update
//! nuvira-release sign target\release\nuvira.exe --out dist\update --version 0.99.24.1 --test
//! ```
//!
//! `sign` writes `<out>/windows-x64.json` and `<out>/windows-x64/nuvira-<version>.exe`:
//! the contents of the `updates` folder in the server's data. The manifest carries
//! the signing time, signed too (`published`): the apps say that updates look held
//! back when the newest version a server offers is older than 90 days.
//!
//! The private key stays on the machine that builds the releases, outside the
//! repository: whoever has it can get any program installed on every NuviraHub
//! device. The program also trusts a backup key, kept offline: if the key in use is
//! lost or stolen, sign with the backup (`--key`), and that release brings a new
//! pair (`nuvira_update::PUBLIC_KEYS`).
//!
//! With `--test` everything is done with the test key, which only the test builds
//! (`--features test-updates`) trust. The release keys sign neither a test build nor
//! a version that is not X.Y.Z, so a file made for a test is never valid for the
//! devices in use.

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use nuvira_update::{Manifest, hex, public_key_of};
use ring::signature::Ed25519KeyPair;

#[derive(Parser)]
#[command(version, about = "NuviraHub release key and signed updates")]
struct Args {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Creates the release key and prints the public key to build into the program.
    Keygen {
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// The key of the test builds instead (`nuvira_update::TEST_KEY`).
        #[arg(long)]
        test: bool,
    },
    /// Signs a program and writes the files to publish on the server.
    Sign {
        /// The program to publish (nuvira.exe).
        program: PathBuf,
        /// Version of the program; default: this tool's (same workspace).
        #[arg(long)]
        version: Option<String>,
        #[arg(long, default_value = "windows-x64")]
        platform: String,
        #[arg(long, value_name = "FILE")]
        key: Option<PathBuf>,
        /// Output folder (the server's `updates`).
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
        /// Publication time to sign, seconds since 1970; default: now.
        #[arg(long, value_name = "SECONDS")]
        published: Option<u64>,
        /// With the test key: only the test builds install it.
        #[arg(long)]
        test: bool,
    },
}

/// Default key file: in the user's profile, never in the repository.
fn default_key(test: bool) -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_default()
        .join(".nuvira")
        .join(if test { "test-signing.pk8" } else { "release-signing.pk8" })
}

/// Why the release keys must not sign this program, if they must not.
fn not_for_release(version: &str, program: &[u8]) -> Option<&'static str> {
    if version.split('.').count() != 3 {
        return Some("a release's version is X.Y.Z: sign a test with --test");
    }
    let mark = nuvira_update::TEST_MARK.as_bytes();
    if program.windows(mark.len()).any(|w| w == mark) {
        return Some("this is a test build (--features test-updates): sign it with --test");
    }
    None
}

fn main() -> Result<()> {
    match Args::parse().command {
        Cmd::Keygen { key, test } => {
            let path = key.unwrap_or_else(|| default_key(test));
            if path.exists() {
                bail!("{} already exists: a new key would make the published one useless", path.display());
            }
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
                .map_err(|_| anyhow::anyhow!("key generation failed"))?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(&path, pkcs8.as_ref()).with_context(|| format!("writing {}", path.display()))?;
            let public = public_key_of(pkcs8.as_ref())?;
            if test {
                println!("test key written to {}", path.display());
            } else {
                println!("release key written to {} (back it up offline)", path.display());
            }
            println!("public key: {}", hex(&public));
            println!("for {} in client/update/src/lib.rs:", if test { "TEST_KEY" } else { "PUBLIC_KEYS" });
            for row in public.chunks(16) {
                println!("    {},", row.iter().map(|b| format!("0x{b:02x}")).collect::<Vec<_>>().join(", "));
            }
        }
        Cmd::Sign { program, version, platform, key, out, published, test } => {
            let path = key.unwrap_or_else(|| default_key(test));
            let pkcs8 = std::fs::read(&path)
                .with_context(|| format!("reading the signing key {}", path.display()))?;
            let key = Ed25519KeyPair::from_pkcs8(&pkcs8)
                .map_err(|_| anyhow::anyhow!("not an Ed25519 PKCS#8 key"))?;
            let public = public_key_of(&pkcs8)?;
            if test && public != nuvira_update::TEST_KEY {
                bail!("this key is not the test key (client/update/src/lib.rs)");
            }
            if !test && !nuvira_update::PUBLIC_KEYS.contains(&public) {
                bail!(
                    "this key does not match the public keys built into the program (client/update/src/lib.rs)"
                );
            }
            let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
            let data = std::fs::read(&program).with_context(|| format!("reading {}", program.display()))?;
            if let Some(why) = not_for_release(&version, &data).filter(|_| !test) {
                bail!("not signed: {why}");
            }
            let published = published.unwrap_or_else(nuvira_update::now);
            let manifest = Manifest::sign_published(&key, &version, &platform, &data, published);
            let target = out.join(manifest.program_path());
            std::fs::create_dir_all(target.parent().context("output folder")?)?;
            std::fs::write(&target, &data)?;
            let manifest_path = out.join(format!("{platform}.json"));
            std::fs::write(&manifest_path, serde_json::to_string_pretty(&manifest)?)?;
            println!("{} {version} ({} bytes, published {published})", platform, data.len());
            println!("  {}", manifest_path.display());
            println!("  {}", target.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_release_key_signs_releases_only() {
        assert_eq!(not_for_release("0.99.24", b"a program"), None);
        assert!(not_for_release("0.99.24.1", b"a program").is_some());
        let test_build = [b"MZ..", nuvira_update::TEST_MARK.as_bytes(), b".."].concat();
        assert!(not_for_release("0.99.24", &test_build).is_some());
    }
}
