//! Installing an update on Linux and macOS (docs/19-updates.md).
//!
//! What gets replaced depends on how NuviraHub was installed ([`this_install`]):
//! - Linux, a program the user can replace (`install.sh` of the tar.gz in
//!   `~/.local/share/nuvira`, or a copy anywhere): the `nuvira` program, channel
//!   `linux-x64`, by the user's unattended agent or the app;
//! - Linux, from the .deb or .rpm (`/usr/bin/nuvira`, root's): the package, channel
//!   `linux-x64-deb` / `linux-x64-rpm`, by root's timer (`nuvira service
//!   update-package`), never by the user;
//! - macOS: the whole NuviraHub.app (program, CUPS backend, signature), channel
//!   `macos`, a zip made with `ditto`, when the user can write the app and the
//!   folder holding it (an administrator, for an app dragged into /Applications);
//! - macOS, installed for the whole Mac by the `.pkg` (an app of root's): by the
//!   root service of that installation (`nuvira service managed-run`), never by the
//!   user: moving a folder elsewhere needs write access to the folder itself;
//! - root's own copy of a program the user can replace (sign-in screen: Linux
//!   `/usr/local/lib/nuvira/nuvira`, macOS [`copy_bundle_for_root`]): by the root
//!   service that runs from it, which downloads and checks the update itself
//!   ([`spawn_root_updates`]). It never takes the program from the user's folder.
//!
//! A replaced program is tried (`agent --version`) before it takes the old one's
//! place, and the old one comes back if anything fails. Programs already running
//! keep the old code: the unattended agent restarts by itself once it is not in a
//! session ([`Replaced`]), the open app shows "Restart".

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

/// How this copy of NuviraHub can be updated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Install {
    /// Linux: the program, in a folder this user can write.
    Program(PathBuf),
    /// macOS: the app bundle, in a folder this user can write.
    Bundle(PathBuf),
    /// Linux: installed by a package, updated by root's timer.
    Package(PackageKind),
    /// macOS: the app bundle is root's (the `.pkg` for the whole Mac): the root
    /// service of that installation updates it.
    RootBundle(PathBuf),
    /// This user cannot replace it (e.g. /Applications for a standard user).
    ReadOnly(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageKind {
    Deb,
    Rpm,
}

impl PackageKind {
    /// Update channel of the package.
    pub fn channel(self) -> &'static str {
        match self {
            PackageKind::Deb => "linux-x64-deb",
            PackageKind::Rpm => "linux-x64-rpm",
        }
    }

    /// The package NuviraHub is installed from, if any.
    pub fn installed() -> Option<Self> {
        let ok = |program: &str, args: &[&str], expect: &str| {
            let Some(program) = system_tool(program) else { return false };
            Command::new(program)
                .args(args)
                .env("LC_ALL", "C")
                .output()
                .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).contains(expect))
        };
        if ok("dpkg-query", &["-W", "-f=${Status}", "nuvira"], "install ok installed") {
            Some(PackageKind::Deb)
        } else if ok("rpm", &["-q", "nuvira"], "nuvira") {
            Some(PackageKind::Rpm)
        } else {
            None
        }
    }
}

impl Install {
    /// Channel of the file that updates this install, if this user can apply it.
    pub fn channel(&self) -> Option<&'static str> {
        match self {
            Install::Program(_) | Install::Bundle(_) => Some(crate::platform()),
            Install::Package(_) | Install::RootBundle(_) | Install::ReadOnly(_) => None,
        }
    }
}

/// How the program `exe` (this one: `std::env::current_exe()` at start-up) is installed.
pub fn this_install(exe: &Path) -> Install {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::MetadataExt;
        match bundle_of(exe) {
            // The bundle itself too: it is moved aside into another folder, which
            // needs write access to it (an app of root's: "Permission denied",
            // Mac mini 2026-11-10).
            Some(bundle) if bundle.parent().is_some_and(writable) && writable(&bundle) => {
                Install::Bundle(bundle)
            }
            Some(bundle) if std::fs::metadata(&bundle).is_ok_and(|m| m.uid() == 0) => {
                Install::RootBundle(bundle)
            }
            Some(bundle) => Install::ReadOnly(bundle),
            None => Install::ReadOnly(exe.to_path_buf()),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        // The packages install nothing in /usr/local: there it is root's own copy.
        if exe.starts_with("/usr/")
            && !exe.starts_with("/usr/local/")
            && let Some(kind) = PackageKind::installed()
        {
            return Install::Package(kind);
        }
        match exe.parent() {
            Some(dir) if writable(dir) => Install::Program(exe.to_path_buf()),
            _ => Install::ReadOnly(exe.to_path_buf()),
        }
    }
}

/// `…/NuviraHub.app` for `…/NuviraHub.app/Contents/MacOS/nuvira`.
pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let bundle = exe.parent()?.parent()?.parent()?;
    (bundle.extension().is_some_and(|e| e == "app") && exe.parent()?.ends_with("Contents/MacOS"))
        .then(|| bundle.to_path_buf())
}

fn writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
    // SAFETY: a valid NUL-terminated path.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

/// The copy put aside by the last update, and the folder it was unpacked in.
fn leftovers(install: &Install) -> Vec<PathBuf> {
    match install {
        Install::Program(exe) => vec![aside_of(exe)],
        Install::Bundle(bundle) => bundle.parent().map(|p| vec![p.join(WORK_DIR)]).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Removes what the last update left (the old program is no longer running).
pub fn clean(install: &Install) {
    for path in leftovers(install) {
        let _ = if path.is_dir() { std::fs::remove_dir_all(&path) } else { std::fs::remove_file(&path) };
    }
}

fn aside_of(exe: &Path) -> PathBuf {
    let mut name = exe.file_name().unwrap_or_default().to_os_string();
    name.push(".old");
    exe.with_file_name(name)
}

/// Folder beside the bundle where the new one is unpacked (same volume: renames).
const WORK_DIR: &str = ".NuviraHub-update";

/// Puts the downloaded, already verified file in place of this install.
pub fn apply(install: &Install, downloaded: &Path) -> Result<()> {
    match install {
        Install::Program(exe) => apply_program(exe, downloaded),
        Install::Bundle(bundle) => apply_bundle(bundle, downloaded),
        Install::Package(_) => bail!("installed from a package: root's timer updates it"),
        Install::RootBundle(_) => bail!("installed for the whole Mac: the NuviraHub service updates it"),
        Install::ReadOnly(path) => bail!("{} cannot be replaced by this user", path.display()),
    }
}

/// The new program must start (libraries, architecture) before replacing anything.
fn try_program(program: &Path) -> Result<()> {
    // "Text file busy" (ETXTBSY): another thread of this process forked while the
    // copy of the new program was still open for writing, and the child holds that
    // descriptor until it calls exec. It goes away in a moment: try again.
    let mut attempt = 0;
    let output = loop {
        match Command::new(program).args(["agent", "--version"]).output() {
            Err(e) if e.raw_os_error() == Some(libc_etxtbsy()) && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            other => break other.with_context(|| format!("starting {}", program.display()))?,
        }
    };
    if !output.status.success() {
        bail!("the new program does not start: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

fn apply_program(exe: &Path, downloaded: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let dir = exe.parent().context("program folder")?;
    let new = dir.join(".nuvira.new");
    std::fs::copy(downloaded, &new).with_context(|| format!("copying into {}", dir.display()))?;
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    if let Err(e) = try_program(&new) {
        let _ = std::fs::remove_file(&new);
        return Err(e);
    }
    let aside = aside_of(exe);
    let _ = std::fs::remove_file(&aside);
    std::fs::rename(exe, &aside).context("moving the old program aside")?;
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::rename(&aside, exe);
        let _ = std::fs::remove_file(&new);
        return Err(e).context("putting the new program in place");
    }
    Ok(())
}

fn apply_bundle(bundle: &Path, downloaded: &Path) -> Result<()> {
    let parent = bundle.parent().context("folder of the app")?;
    let work = parent.join(WORK_DIR);
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work)?;
    // SAFETY: geteuid cannot fail.
    let root = unsafe { libc::geteuid() } == 0;
    if root {
        set_mode(&work, 0o700)?;
    }
    let result = (|| {
        run("/usr/bin/ditto", &["-x", "-k"], &[downloaded, &work]).context("unpacking the update")?;
        let new = work.join(bundle.file_name().context("app name")?);
        if !new.join("Contents/MacOS/nuvira").exists() {
            bail!("the update holds no {}", bundle.file_name().unwrap_or_default().to_string_lossy());
        }
        run("/usr/bin/codesign", &["--verify", "--deep", "--strict"], &[&new])
            .context("signature of the new app")?;
        // Same signer and identifier: macOS keeps the Screen Recording and
        // Accessibility permissions only for the same designated requirement.
        if let Some(current) = requirement(bundle)
            && requirement(&new).as_deref() != Some(current.as_str())
        {
            bail!("the new app is not signed like this one");
        }
        try_program(&new.join("Contents/MacOS/nuvira"))?;
        // Unpacked by root (the service of a whole-Mac installation) the files keep
        // the owner of the archive: the app must stay root's, as the .pkg left it,
        // or the people's agents would take it for theirs. Until then nobody else
        // can enter the folder (that owner may be a person of this Mac, who could keep
        // a file open for writing); afterwards the old app, moved here, still runs.
        if root {
            run("/usr/sbin/chown", &["-R", "root:wheel"], &[&new]).context("owner of the new app")?;
            set_mode(&work, 0o755)?;
        }
        let aside = work.join("previous.app");
        std::fs::rename(bundle, &aside).context("moving the old app aside")?;
        if let Err(e) = std::fs::rename(&new, bundle) {
            let _ = std::fs::rename(&aside, bundle);
            return Err(e).context("putting the new app in place");
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&work);
    }
    result
}

fn set_mode(path: &Path, mode: u32) -> Result<()> {
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode))
        .with_context(|| path.display().to_string())
}

/// macOS, as root: root's own copy `to` of the app `from`, which a person can replace,
/// for root's jobs. The whole bundle with its signature, by which macOS knows
/// NuviraHub (the Screen Recording and Accessibility permissions), checked once nobody
/// else can change it. `to` is in a folder only root can write.
pub fn copy_bundle_for_root(from: &Path, to: &Path) -> Result<()> {
    let folder = to.parent().context("folder of root's copy")?;
    std::fs::create_dir_all(folder)?;
    set_mode(folder, 0o755)?;
    // Closed to the others while the files are still the person's (see `apply_bundle`).
    let work = folder.join(".NuviraHub-copy");
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir(&work)?;
    let result = (|| {
        set_mode(&work, 0o700)?;
        let new = work.join(to.file_name().context("app name")?);
        // Without what a person may have put on the files besides their contents:
        // permissions of their own (ACL), the quarantine, setuid bits.
        run("/usr/bin/ditto", &["--noextattr", "--noqtn", "--noacl"], &[from, &new])?;
        run("/usr/sbin/chown", &["-R", "root:wheel"], &[&new])?;
        run("/bin/chmod", &["-R", "ug-s,go-w"], &[&new])?;
        run("/usr/bin/codesign", &["--verify", "--deep", "--strict"], &[&new])
            .context("signature of the app")?;
        if requirement(&new) != requirement(from) {
            bail!("the copy is not signed like the app");
        }
        let aside = work.join("previous.app");
        if to.exists() {
            std::fs::rename(to, &aside).context("moving the old copy aside")?;
        }
        std::fs::rename(&new, to).context("putting the copy in place")
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn run(program: &str, args: &[&str], paths: &[&Path]) -> Result<()> {
    let output =
        Command::new(program).args(args).args(paths).output().with_context(|| program.to_string())?;
    if !output.status.success() {
        bail!("{program}: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(())
}

/// The designated requirement of a signed bundle (`None` if unsigned, or signed ad
/// hoc: a test build).
pub fn requirement(bundle: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/codesign").args(["-d", "-r-"]).arg(bundle).output().ok()?;
    let text =
        format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    text.lines().find_map(|l| l.strip_prefix("designated => ").map(str::to_string))
}

/// A package tool by its absolute path, like the package managers above: root
/// runs these (the update timer, pkexec, sudo), and a fixed folder does not
/// depend on whatever PATH it was given. None where none of the usual folders
/// has it (never looked up in PATH).
fn system_tool(name: &str) -> Option<PathBuf> {
    ["/usr/bin", "/bin", "/usr/sbin", "/sbin"]
        .iter()
        .map(|dir| Path::new(dir).join(name))
        .find(|path| path.is_file())
}

/// Installs a downloaded, verified package (root, Linux).
pub fn install_package(kind: PackageKind, file: &Path) -> Result<()> {
    let exists = |p: &str| Path::new(p).exists();
    let mut command = match kind {
        PackageKind::Deb if exists("/usr/bin/apt-get") => {
            let mut c = Command::new("/usr/bin/apt-get");
            c.args([
                "install",
                "-y",
                "-o",
                "Dpkg::Options::=--force-confdef",
                "-o",
                "Dpkg::Options::=--force-confold",
            ]);
            c
        }
        PackageKind::Deb => {
            let mut c = Command::new(system_tool("dpkg").context("dpkg not found")?);
            c.arg("-i");
            c
        }
        PackageKind::Rpm if exists("/usr/bin/dnf") => {
            let mut c = Command::new("/usr/bin/dnf");
            c.args(["install", "-y"]);
            c
        }
        // The package is not GPG-signed: what makes it NuviraHub's is the
        // Ed25519-signed manifest (size and SHA-256) checked before this, as
        // dnf does for a local file (`localpkg_gpgcheck=0`).
        PackageKind::Rpm if exists("/usr/bin/zypper") => {
            let mut c = Command::new("/usr/bin/zypper");
            c.args(["--non-interactive", "install", "--allow-unsigned-rpm"]);
            c
        }
        PackageKind::Rpm => {
            let mut c = Command::new(system_tool("rpm").context("rpm not found")?);
            c.arg("-U");
            c
        }
    };
    let output = command
        .arg(file)
        .env("DEBIAN_FRONTEND", "noninteractive")
        .env("LC_ALL", "C")
        .output()
        .context("package manager")?;
    if !output.status.success() {
        let error = String::from_utf8_lossy(&output.stderr);
        let line = error.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or_default();
        bail!("installing {}: {}", file.display(), line.trim());
    }
    Ok(())
}

/// The program file was replaced since start-up (by an update of any kind).
pub struct Replaced {
    path: PathBuf,
    at_start: Option<(u64, u64, i64)>,
}

impl Replaced {
    pub fn watch(path: &Path) -> Self {
        Self { path: path.to_path_buf(), at_start: identity(path) }
    }

    pub fn happened(&self) -> bool {
        // Missing: in the middle of the swap.
        self.at_start.is_some() && identity(&self.path).is_some_and(|now| Some(now) != self.at_start)
    }
}

fn identity(path: &Path) -> Option<(u64, u64, i64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| (m.dev(), m.ino(), m.mtime()))
}

const FIRST_CHECK: Duration = Duration::from_secs(120);
const INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RETRY: Duration = Duration::from_secs(3600);
/// The root service of a whole-Mac installation checks every hour, as Linux root's timer.
const ROOT_INTERVAL: Duration = Duration::from_secs(3600);
/// Busy when the update was found: tried again soon.
const BUSY_RETRY: Duration = Duration::from_secs(300);

/// Exit code of an agent that ends to start again with its replaced program. Not 0:
/// the Mac's LaunchAgents of the whole-Mac installation and of the sign-in screen
/// restart only after an unsuccessful exit (`KeepAlive` → `SuccessfulExit` false),
/// so that their agent can end for good where it has nothing to do; with 0 a Mac
/// updated by its MDM stayed unreachable until the next sign-in. Not 75 either,
/// which the Linux session unit keeps for "not handed over" (no restart).
pub const RESTART_EXIT: i32 = 3;

/// What an agent writes in its `busy` file while a session is in progress: its
/// process id and its start time (Linux: clock ticks after boot, field 22 of
/// `/proc/<pid>/stat`; macOS: seconds since 1970, from `proc_pidinfo`), e.g.
/// "4242 1234567". The update of root (Linux's timer, the service of the whole-Mac
/// installation) tells by it a session in progress from a flag left behind by an
/// agent that is gone (killed, the computer switched off during a session), see
/// [`busy_holds`]: before, such a flag held every update back until that user's
/// agent started again.
pub fn busy_mark() -> String {
    let pid = std::process::id();
    match this_os_process(pid).and_then(|p| p.start) {
        Some(start) => format!("{pid} {start}\n"),
        None => format!("{pid}\n"),
    }
}

pub use crate::busy::UNMARKED_BUSY_HOLDS;

/// The start time of process `pid` (field 22 of `<proc>/<pid>/stat`, after the
/// name in brackets, which may hold spaces).
#[cfg(target_os = "linux")]
fn process_start(proc: &Path, pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// Process `pid` as seen in `proc` (`/proc`, another folder in the tests).
#[cfg(target_os = "linux")]
fn linux_process(proc: &Path, pid: u32) -> Option<crate::busy::Process> {
    use std::os::unix::fs::MetadataExt;

    let dir = proc.join(pid.to_string());
    // /proc/<pid> belongs to the process's user.
    let uid = std::fs::metadata(&dir).ok()?.uid();
    let name = std::fs::read_to_string(dir.join("comm")).unwrap_or_default();
    Some(crate::busy::Process { uid, name, start: process_start(proc, pid) })
}

#[cfg(target_os = "linux")]
fn this_os_process(pid: u32) -> Option<crate::busy::Process> {
    linux_process(Path::new("/proc"), pid)
}

/// Process `pid` as macOS tells it (`proc_pidinfo`, `PROC_PIDTBSDINFO`).
#[cfg(target_os = "macos")]
fn this_os_process(pid: u32) -> Option<crate::busy::Process> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: `info` is a buffer of `size` bytes, filled by the call when it
    // returns that size.
    let got = unsafe {
        libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size)
    };
    if got != size {
        return None;
    }
    // SAFETY: filled by proc_pidinfo (and zeroed before).
    let info = unsafe { info.assume_init() };
    let name: Vec<u8> = info.pbi_comm.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    Some(crate::busy::Process {
        uid: info.pbi_uid,
        name: String::from_utf8_lossy(&name).into_owned(),
        start: Some(info.pbi_start_tvsec),
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn this_os_process(_pid: u32) -> Option<crate::busy::Process> {
    None
}

/// Whether a `busy` file with `text`, owned by `uid` and written `age` ago, still
/// means a session in progress: the process of its mark ([`busy_mark`]) still
/// runs, as `uid`, is a NuviraHub program and started when the mark says (not
/// another process that got the same id later). A flag without a mark (an older
/// agent) holds for [`UNMARKED_BUSY_HOLDS`]; an unreadable mark does not hold.
/// `proc` is `/proc` (another folder in the tests).
#[cfg(target_os = "linux")]
pub fn busy_holds(text: &str, uid: u32, age: Duration, proc: &Path) -> bool {
    crate::busy::holds(text, uid, age, |pid| linux_process(proc, pid))
}

/// macOS: as on Linux, with the processes macOS tells.
#[cfg(target_os = "macos")]
pub fn busy_holds(text: &str, uid: u32, age: Duration) -> bool {
    crate::busy::holds(text, uid, age, this_os_process)
}

/// macOS, for root's service of the whole-Mac installation: whether the `busy`
/// file at `path` (in a person's data folder) holds the updates back, see
/// [`busy_holds`]. Only a regular file, never followed through a link, and only
/// its first bytes are read: the folder is the person's.
#[cfg(target_os = "macos")]
pub fn busy_file_holds(path: &Path) -> bool {
    use std::io::Read;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let Ok(file) =
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)
    else {
        return false;
    };
    let Ok(meta) = file.metadata() else { return false };
    if !meta.is_file() {
        return false;
    }
    let mut text = String::new();
    if file.take(256).read_to_string(&mut text).is_err() {
        return false;
    }
    let age = meta.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or_default();
    let holds = busy_holds(&text, meta.uid(), age);
    if !holds {
        info!("{}: no session in progress (its agent is gone, or an old flag): ignored", path.display());
    }
    holds
}

/// The unattended agent (user service): checks its server 2 minutes after start
/// and every 6 hours, installs what this user can install, and ends the process
/// when its program was replaced and no session is in progress (`busy` is the
/// file the agent keeps during a session): systemd or launchd start it again with
/// the new program. `cache` holds the downloads.
pub fn spawn_agent_updates(base: String, busy: PathBuf, cache: PathBuf) {
    let Ok(exe) = std::env::current_exe() else { return };
    let spawned = std::thread::Builder::new().name("updates".into()).spawn(move || {
        let install = this_install(&exe);
        clean(&install);
        let replaced = Replaced::watch(&exe);
        match &install {
            Install::Package(kind) => info!("installed from the {kind:?} package: root's timer updates it"),
            Install::RootBundle(_) => info!("installed for the whole Mac: the NuviraHub service updates it"),
            Install::ReadOnly(path) => {
                warn!("automatic updates off: {} cannot be replaced by this user", path.display())
            }
            _ => {}
        }
        let mut next = Instant::now() + FIRST_CHECK;
        loop {
            std::thread::sleep(Duration::from_secs(15));
            if replaced.happened() && !busy.exists() {
                info!("the program was updated: restarting with the new one");
                std::process::exit(RESTART_EXIT);
            }
            let Some(channel) = install.channel() else { continue };
            if Instant::now() < next || replaced.happened() {
                continue;
            }
            next = Instant::now()
                + match check_and_apply(&base, &install, channel, &|| busy.exists(), &cache, busy.parent()) {
                    Ok(wait) => wait,
                    Err(e) => {
                        warn!("update check failed: {e:#}");
                        RETRY
                    }
                };
        }
    });
    if let Err(e) = spawned {
        warn!("no automatic updates: {e}");
    }
}

fn check_and_apply(
    base: &str,
    install: &Install,
    channel: &str,
    busy: &dyn Fn() -> bool,
    cache: &Path,
    stale_dir: Option<&Path>,
) -> Result<Duration> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let (manifest, stale) = rt.block_on(crate::check_offer(base, &crate::PUBLIC_KEYS, channel))?;
    // The agent tells the app (crate::STALE_FILE).
    if let Some(dir) = stale_dir {
        crate::record_stale(dir, stale.as_ref());
    }
    let Some(manifest) = manifest else {
        return Ok(INTERVAL);
    };
    info!("version {} available (this is {})", manifest.version, crate::CURRENT);
    std::fs::create_dir_all(cache)?;
    let file = cache.join(format!("nuvira-{}{}", manifest.version, crate::extension(channel)));
    // A file already there is installed only if it is this version's program (APP-8).
    if rt.block_on(crate::download_unless_cached(base, &manifest, &file))? {
        info!("version {} downloaded and checked", manifest.version);
    }
    // Not in the middle of someone's work.
    if busy() {
        info!("session in progress: the update waits for it to end");
        return Ok(BUSY_RETRY);
    }
    info!("installing version {}", manifest.version);
    let result = apply(install, &file);
    let _ = std::fs::remove_file(&file);
    result.map(|()| {
        info!("version {} installed", manifest.version);
        INTERVAL
    })
}

/// A root service that runs from a program of root's (macOS: the app installed for the
/// whole Mac, or root's copy of a person's; Linux: root's copy) updates it as the
/// users' agents update their own, 2 minutes after it starts and then every hour (as
/// Linux root's timer). `busy` tells whether a session is in progress on the
/// computer; `restarted` is called once the program was replaced (the service then
/// ends and launchd or systemd starts the new one; the agents restart by themselves).
/// `cache` must be in a folder only root can write.
pub fn spawn_root_updates(
    base: String,
    busy: Box<dyn Fn() -> bool + Send>,
    cache: PathBuf,
    restarted: Box<dyn Fn() + Send>,
) {
    let Ok(exe) = std::env::current_exe() else { return };
    let spawned = std::thread::Builder::new().name("updates".into()).spawn(move || {
        let install = this_install(&exe);
        let (Install::Bundle(_) | Install::Program(_)) = &install else {
            warn!("automatic updates off: {install:?} cannot be replaced by the service");
            return;
        };
        clean(&install);
        let replaced = Replaced::watch(&exe);
        std::thread::sleep(FIRST_CHECK);
        loop {
            let wait = match check_and_apply(&base, &install, crate::platform(), &*busy, &cache, None) {
                Ok(wait) => wait.min(ROOT_INTERVAL),
                Err(e) => {
                    warn!("update check failed: {e:#}");
                    RETRY
                }
            };
            if replaced.happened() {
                info!("the program was updated: starting again with the new one");
                restarted();
                return;
            }
            std::thread::sleep(wait);
        }
    });
    if let Err(e) = spawned {
        warn!("no automatic updates: {e}");
    }
}

/// ETXTBSY ("Text file busy"): 26 on Linux and macOS.
const fn libc_etxtbsy() -> i32 {
    26
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `busy` flag holds while its agent runs: the real process, then a fake
    /// `/proc` for the agent gone, its id taken by another process or another
    /// user's, and the flags of older agents (empty).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_busy_flag_holds_only_while_its_agent_runs() {
        use std::os::unix::fs::MetadataExt;

        let uid = std::fs::metadata("/proc/self").unwrap().uid();
        let fresh = Duration::from_secs(60);
        let mark = busy_mark();
        let (pid, start) = mark.trim().split_once(' ').expect("pid and start time on Linux");
        assert_eq!(pid, std::process::id().to_string());
        // This test is not a NuviraHub program: in its own /proc it does not hold...
        let proc = Path::new("/proc");
        let comm = std::fs::read_to_string(proc.join("self/comm")).unwrap();
        assert_eq!(busy_holds(&mark, uid, fresh, proc), comm.starts_with("nuvira"));

        // ...so a /proc of our own: a process 4242 of this user named nuvira.
        let dir = std::env::temp_dir().join(format!("nuvira-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let agent = dir.join("4242");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(agent.join("comm"), "nuvira\n").unwrap();
        let stat =
            format!("4242 (nuvira (agent)) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 {start} 20 21\n");
        std::fs::write(agent.join("stat"), stat).unwrap();
        assert_eq!(process_start(&dir, 4242).map(|s| s.to_string()).as_deref(), Some(start));
        assert!(busy_holds(&format!("4242 {start}\n"), uid, fresh, &dir), "the agent runs");
        assert!(busy_holds("4242\n", uid, fresh, &dir), "no start time (macOS' mark)");
        // Old or not, a marked flag holds as long as its agent runs.
        assert!(busy_holds(&format!("4242 {start}"), uid, Duration::from_secs(30 * 24 * 3600), &dir));
        assert!(!busy_holds("4242 1", uid, fresh, &dir), "the id taken by a process started later");
        assert!(!busy_holds(&format!("4242 {start}"), uid + 1, fresh, &dir), "another user's process");
        assert!(!busy_holds(&format!("4343 {start}"), uid, fresh, &dir), "the agent is gone");
        std::fs::write(agent.join("comm"), "bash\n").unwrap();
        assert!(!busy_holds(&format!("4242 {start}"), uid, fresh, &dir), "not a NuviraHub program");
        assert!(!busy_holds("x y", uid, fresh, &dir), "not a mark");
        assert!(!busy_holds("4242 y", uid, fresh, &dir), "not a mark");

        // Older agents write an empty flag: it holds for some hours, then not.
        assert!(busy_holds("", uid, fresh, &dir));
        assert!(busy_holds(" \n", uid, UNMARKED_BUSY_HOLDS - Duration::from_secs(1), &dir));
        assert!(!busy_holds("", uid, UNMARKED_BUSY_HOLDS, &dir));
        assert!(!busy_holds("", uid, Duration::from_secs(16 * 24 * 3600), &dir), "a flag of 2026-11-28");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// macOS: the mark names this process with its start time, and a flag holds
    /// only while a NuviraHub program of its user runs with that mark (this test
    /// is not one); an empty flag of an older agent holds while fresh; a link is
    /// never followed.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_busy_flag_on_the_mac_holds_only_while_its_agent_runs() {
        let mark = busy_mark();
        let (pid, start) = mark.trim().split_once(' ').expect("pid and start time on macOS");
        assert_eq!(pid, std::process::id().to_string());
        let me = this_os_process(std::process::id()).expect("this process");
        assert_eq!(me.start.map(|s| s.to_string()).as_deref(), Some(start));
        // SAFETY: getuid cannot fail.
        assert_eq!(me.uid, unsafe { libc::getuid() });
        let fresh = Duration::from_secs(60);
        assert_eq!(busy_holds(&mark, me.uid, fresh), me.name.starts_with("nuvira"));
        assert!(!busy_holds(&format!("{pid} 1"), me.uid, fresh), "the id taken by a process started later");

        let dir = std::env::temp_dir().join(format!("nuvira-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let busy = dir.join("busy");
        std::fs::write(&busy, "").unwrap();
        assert!(busy_file_holds(&busy), "an empty flag just written");
        // A process id that is not running (beyond macOS' highest, 99999).
        std::fs::write(&busy, "999999 1\n").unwrap();
        assert!(!busy_file_holds(&busy), "the agent is gone");
        let link = dir.join("link");
        std::fs::write(&busy, "").unwrap();
        std::os::unix::fs::symlink(&busy, &link).unwrap();
        assert!(!busy_file_holds(&link), "a link is not followed");
        assert!(!busy_file_holds(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bundle_of_the_program() {
        assert_eq!(
            bundle_of(Path::new("/Applications/NuviraHub.app/Contents/MacOS/nuvira")),
            Some(PathBuf::from("/Applications/NuviraHub.app"))
        );
        assert_eq!(bundle_of(Path::new("/usr/bin/nuvira")), None);
        assert_eq!(bundle_of(Path::new("/tmp/x.app/Contents/Resources/nuvira")), None);
    }

    /// APP-12: the package tools root runs are found in the system folders.
    #[test]
    fn package_tools_by_absolute_path() {
        let sh = system_tool("sh").unwrap();
        assert!(sh.is_absolute() && sh.is_file(), "{}", sh.display());
        assert_eq!(system_tool("nuvira-no-such-tool"), None);
    }

    #[test]
    fn channels() {
        assert_eq!(PackageKind::Deb.channel(), "linux-x64-deb");
        assert_eq!(Install::Package(PackageKind::Rpm).channel(), None);
        assert_eq!(Install::Program("/x/nuvira".into()).channel(), Some(crate::platform()));
        assert_eq!(aside_of(Path::new("/x/nuvira")), PathBuf::from("/x/nuvira.old"));
    }

    /// A program replaced by a copy that starts; one that does not start is refused
    /// and the old one stays.
    #[test]
    fn program_replaced_only_if_it_starts() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("nuvira-apply-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("nuvira");
        let script = |path: &Path, body: &str| {
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(&exe, "echo old");
        let replaced = Replaced::watch(&exe);
        let broken = dir.join("broken");
        script(&broken, "exit 3");
        assert!(apply(&Install::Program(exe.clone()), &broken).is_err());
        assert!(std::fs::read_to_string(&exe).unwrap().contains("old"));
        assert!(!replaced.happened());
        let good = dir.join("good");
        script(&good, "echo new");
        apply(&Install::Program(exe.clone()), &good).unwrap();
        assert!(std::fs::read_to_string(&exe).unwrap().contains("new"));
        assert!(aside_of(&exe).exists() && replaced.happened());
        clean(&Install::Program(exe.clone()));
        assert!(!aside_of(&exe).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
