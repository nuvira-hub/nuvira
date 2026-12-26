//! The data folder (`%ProgramData%\nuvira`), which only SYSTEM and administrators
//! may own, read or change: it holds the device key, the password's hash and the
//! programs the service (SYSTEM) runs at an update.
//!
//! Every user of the PC may create folders in ProgramData, and whoever owns a folder
//! can always change its permissions: so a folder found there is used only if its
//! owner is SYSTEM or the administrators and it is not a link. Any other one is moved
//! aside (`nuvira.untrusted-<seconds>`, nothing is deleted) and a new one is made. An
//! installation in good order keeps its folder and everything in it.
//!
//! ESET refuses to rename anything that is directly in ProgramData, also to an
//! administrator: there the folder is taken where it is and what it holds goes into
//! `untrusted-<seconds>` inside it, and a link is removed (never what it points to).
//!
//! Each check and the change that follows are made on the same open handle, so what
//! was checked cannot be swapped before it is changed; links are opened themselves,
//! never what they point to.

use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HANDLE, HLOCAL, LocalFree,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
    SE_FILE_OBJECT,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED,
    SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME, SECURITY_ATTRIBUTES, SetKernelObjectSecurity,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    CreateDirectoryW, DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileAttributeTagInfo, FileDispositionInfo, FileRenameInfo, GetFileInformationByHandleEx, READ_CONTROL,
    SetFileInformationByHandle, WRITE_DAC, WRITE_OWNER,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{HSTRING, PCWSTR, PWSTR};

const SYSTEM: &str = "S-1-5-18";
const ADMINISTRATORS: &str = "S-1-5-32-544";

/// The folder of the service's backup program, which the rescue task may run.
const BACKUP: &str = "backup";

/// Start of the names, in the folder, of what was not trusted.
const UNTRUSTED: &str = "untrusted";

/// Who may own the folder, who gets it when it is made or taken back, and who has
/// access to it. Apart so that the tests run without administrator rights.
struct Access {
    trusted: Vec<String>,
    owner: String,
    full: Vec<String>,
}

impl Access {
    fn system() -> Self {
        let both = vec![SYSTEM.to_string(), ADMINISTRATORS.to_string()];
        Self { trusted: both.clone(), owner: ADMINISTRATORS.into(), full: both }
    }

    /// The folder while it is emptied: nobody else gets in, and its owner, who could
    /// give the access back to themselves, is held off too (`OW`, the owner's rights).
    /// The owner stays, so if the work stops halfway the folder is still not trusted.
    fn emptying_sddl(&self) -> String {
        format!("{}(A;;RC;;;OW)", self.sddl(false, true))
    }

    /// Full access for `full` only: on the folder (`P`: nothing comes from ProgramData,
    /// and what is inside inherits it) or, `inherited`, as something inside it has it.
    fn sddl(&self, inherited: bool, dir: bool) -> String {
        let control = if inherited { "D:ARAI" } else { "D:P" };
        let flags = match (inherited, dir) {
            (false, _) => "OICI",
            (true, true) => "OICIID",
            (true, false) => "ID",
        };
        let entries: String = self.full.iter().map(|sid| format!("(A;{flags};FA;;;{sid})")).collect();
        format!("O:{}{control}{entries}", self.owner)
    }
}

/// What was done with what had the folder's name and could not be trusted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Untrusted {
    Moved(PathBuf),
    LinkRemoved,
}

impl std::fmt::Display for Untrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Moved(to) => write!(f, "moved to {}", to.display()),
            Self::LinkRemoved => f.write_str("link removed"),
        }
    }
}

/// The data folder ready for an installation: the one in place if it can be trusted,
/// otherwise a new one. Returns what became of the untrusted one, if there was one.
pub fn prepare(dir: &Path) -> Result<Option<Untrusted>> {
    prepare_with(dir, &Access::system())
}

/// Before an automatic update, whose program and log are in the folder (it cannot be
/// moved then): a folder of another owner is taken from them where it is, with what it
/// holds, so that the PC keeps its ID and stays reachable. A link is refused.
pub fn take_back(dir: &Path) -> Result<bool> {
    take_back_with(dir, &Access::system())
}

fn prepare_with(dir: &Path, access: &Access) -> Result<Option<Untrusted>> {
    let _privileges = Privileges::enable();
    let mut aside = None;
    for _ in 0..5 {
        if create(dir, access)? {
            return Ok(aside);
        }
        if trusted(&open(dir, 0)?, access)? {
            secure(dir, access)?;
            return Ok(aside);
        }
        aside = Some(match move_aside(dir, access) {
            Ok(moved) => Untrusted::Moved(moved),
            Err(e) => clear_in_place(dir, access).map_err(|e2| e.context(format!("{e2:#}")))?,
        });
    }
    bail!("{} keeps being created by another program", dir.display())
}

fn take_back_with(dir: &Path, access: &Access) -> Result<bool> {
    let _privileges = Privileges::enable();
    let file = open(dir, 0)?;
    if trusted(&file, access)? {
        return Ok(false);
    }
    if is_link(&file)? || !is_dir(&file)? {
        bail!("{} is a link or not a folder: install NuviraHub again to replace it", dir.display());
    }
    drop(file);
    secure(dir, access)?;
    Ok(true)
}

/// Makes the folder, with its owner and permissions from the first moment; false if
/// there is something with that name.
fn create(dir: &Path, access: &Access) -> Result<bool> {
    let descriptor = Descriptor::new(&access.sddl(false, true))?;
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0.0,
        bInheritHandle: false.into(),
    };
    match unsafe { CreateDirectoryW(&HSTRING::from(dir.as_os_str()), Some(&attributes)) } {
        Ok(()) => Ok(true),
        Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => Ok(false),
        Err(e) => Err(e).with_context(|| format!("creating {}", dir.display())),
    }
}

/// Owner and permissions of the folder and of everything in it. The folder first: from
/// then on nobody else can add or swap anything inside.
fn secure(dir: &Path, access: &Access) -> Result<()> {
    // Held without FILE_SHARE_DELETE until the end: the folder cannot be renamed.
    let (file, owned) = open_to_change(dir, access, (FILE_SHARE_READ | FILE_SHARE_WRITE).0)?;
    if is_link(&file)? || !is_dir(&file)? {
        bail!("{} is a link or not a folder", dir.display());
    }
    set_security(&file, &access.sddl(false, true), !owned)
        .with_context(|| format!("protecting {}", dir.display()))?;
    secure_contents(dir, dir, access)
}

fn secure_contents(dir: &Path, root: &Path, access: &Access) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let mut path = entry?.path();
        let (file, owned) = match open_to_change(&path, access, SHARE_ALL) {
            Ok(opened) => opened,
            Err(e) if not_found(&e) => continue,
            Err(e) => return Err(e),
        };
        // A link leads out of the folder: removed, where it leads nothing changes.
        if is_link(&file)? {
            drop(file);
            remove_link(&path)?;
            continue;
        }
        // A backup program someone else put there would run as SYSTEM: another name,
        // before it becomes the administrators'.
        if dir == root && entry_is(&path, BACKUP) && !owned {
            let from = open(&path, DELETE.0)?;
            path = rename_free(&from, root, UNTRUSTED, &format!("-{BACKUP}"))
                .with_context(|| format!("moving {} aside", path.display()))?;
        }
        let is_dir = is_dir(&file)?;
        set_security(&file, &access.sddl(true, is_dir), !owned)
            .with_context(|| format!("protecting {}", path.display()))?;
        drop(file);
        if is_dir {
            secure_contents(&path, root, access)?;
        }
    }
    Ok(())
}

fn entry_is(path: &Path, name: &str) -> bool {
    path.file_name().is_some_and(|n| n.eq_ignore_ascii_case(name))
}

/// Moves what has the folder's name to a name next to it. Tried for a few seconds: a
/// program that has a file in it open (an antivirus) prevents it.
fn move_aside(dir: &Path, access: &Access) -> Result<PathBuf> {
    let mut last = None;
    for attempt in 0..10 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
        let moved = open(dir, DELETE.0).and_then(|file| {
            // Checked again on the handle that is renamed.
            if trusted(&file, access)? {
                bail!("{} changed meanwhile", dir.display());
            }
            let name = dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
            rename_free(&file, dir.parent().context("no parent folder")?, &format!("{name}.{UNTRUSTED}"), "")
        });
        match moved {
            Ok(aside) => return Ok(aside),
            Err(e) => last = Some(e),
        }
    }
    Err(last.expect("at least one attempt")).with_context(|| {
        format!(
            "{} was not made by NuviraHub's installation and cannot be moved aside: restart the computer and install again",
            dir.display()
        )
    })
}

/// When it cannot be moved: a link is removed, and what a folder holds goes into
/// `untrusted-<seconds>` inside it, while nobody else can change it. Its owner becomes
/// a trusted one only at the end: stopped before, the next installation starts again.
fn clear_in_place(dir: &Path, access: &Access) -> Result<Untrusted> {
    // Held without FILE_SHARE_DELETE until the end: the folder cannot be renamed.
    let file = open_shared(dir, WRITE_DAC.0 | WRITE_OWNER.0, (FILE_SHARE_READ | FILE_SHARE_WRITE).0)?;
    if is_link(&file)? {
        drop(file);
        remove_link(dir)?;
        return Ok(Untrusted::LinkRemoved);
    }
    if !is_dir(&file)? {
        bail!("{} is not a folder", dir.display());
    }
    set_security(&file, &access.emptying_sddl(), false)
        .with_context(|| format!("protecting {}", dir.display()))?;
    let aside = (0..20)
        .map(|n| {
            dir.join(format!(
                "{UNTRUSTED}-{}{}",
                seconds(),
                if n == 0 { String::new() } else { format!("-{n}") }
            ))
        })
        .find_map(|path| match create(&path, access) {
            Ok(true) => Some(Ok(path)),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        })
        .context("no free name")??;
    let mut moved = Vec::new();
    let result = (|| {
        for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
            let from = entry?.path();
            if from == aside {
                continue;
            }
            let to = aside.join(from.file_name().unwrap_or_default());
            open(&from, DELETE.0)
                .and_then(|file| Ok(rename(&file, &to)?))
                .with_context(|| format!("moving {} aside", from.display()))?;
            moved.push((from, to));
        }
        set_security(&file, &access.sddl(false, true), true)
            .with_context(|| format!("protecting {}", dir.display()))
    })();
    if let Err(e) = result {
        for (from, to) in moved {
            let _ = open(&to, DELETE.0).and_then(|file| Ok(rename(&file, &from)?));
        }
        let _ = std::fs::remove_dir(&aside);
        return Err(e);
    }
    Ok(Untrusted::Moved(aside))
}

/// Removes a junction or a symbolic link, checked on the handle that removes it.
fn remove_link(path: &Path) -> Result<()> {
    let file = open(path, DELETE.0)?;
    if !is_link(&file)? {
        bail!("{} changed meanwhile", path.display());
    }
    let info = FILE_DISPOSITION_INFO { DeleteFile: true };
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
        )
    }
    .with_context(|| format!("removing the link {}", path.display()))
}

fn seconds() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Renames what is open to `<parent>/<stem>-<seconds><suffix>`, or with a number if
/// that name is taken.
fn rename_free(file: &std::fs::File, parent: &Path, stem: &str, suffix: &str) -> Result<PathBuf> {
    let seconds = seconds();
    let mut last = None;
    for n in 0..20 {
        let number = if n == 0 { String::new() } else { format!("-{n}") };
        let target = parent.join(format!("{stem}-{seconds}{number}{suffix}"));
        match rename(file, &target) {
            Ok(()) => return Ok(target),
            Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => last = Some(e),
            Err(e) => return Err(e.into()),
        }
    }
    Err(last.expect("at least one attempt").into())
}

/// Never over something that exists.
fn rename(file: &std::fs::File, target: &Path) -> windows::core::Result<()> {
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let size = size_of::<FILE_RENAME_INFO>() + name.len() * 2;
    // u64: the structure's alignment.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: the buffer is zeroed (no replacing, no root folder), aligned and large
    // enough for the structure followed by the name.
    unsafe {
        (*info).FileNameLength = (name.len() * 2) as u32;
        std::ptr::copy_nonoverlapping(name.as_ptr(), (&raw mut (*info).FileName).cast::<u16>(), name.len());
        SetFileInformationByHandle(HANDLE(file.as_raw_handle()), FileRenameInfo, info.cast(), size as u32)
    }
}

const SHARE_ALL: u32 = FILE_SHARE_READ.0 | FILE_SHARE_WRITE.0 | FILE_SHARE_DELETE.0;

/// Opens a file, a folder or a link itself (not what it points to).
fn open(path: &Path, access: u32) -> Result<std::fs::File> {
    open_shared(path, access, SHARE_ALL)
}

/// Opens it to change its permissions, and its owner if that is not a trusted one;
/// true with a trusted owner (which then stays).
fn open_to_change(path: &Path, access: &Access, share: u32) -> Result<(std::fs::File, bool)> {
    let is_owned = |file: &std::fs::File| Ok::<_, anyhow::Error>(access.trusted.contains(&owner(file)?));
    if is_owned(&open(path, 0)?)? {
        let file = open_shared(path, WRITE_DAC.0, share)?;
        if is_owned(&file)? {
            return Ok((file, true));
        }
    }
    Ok((open_shared(path, WRITE_DAC.0 | WRITE_OWNER.0, share)?, false))
}

fn open_shared(path: &Path, access: u32, share: u32) -> Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .access_mode(access | READ_CONTROL.0 | FILE_READ_ATTRIBUTES.0)
        .share_mode(share)
        .custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

fn not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>().and_then(std::io::Error::raw_os_error)
        == Some(ERROR_FILE_NOT_FOUND.0 as i32)
}

fn attributes(file: &std::fs::File) -> Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(file.as_raw_handle()),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    }
    .context("file attributes")?;
    Ok(info)
}

fn is_dir(file: &std::fs::File) -> Result<bool> {
    Ok(attributes(file)?.FileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0)
}

/// A junction, a symbolic link or anything else that stands for another path
/// (`IsReparseTagNameSurrogate`); not a compressed or deduplicated file.
fn is_link(file: &std::fs::File) -> Result<bool> {
    const NAME_SURROGATE: u32 = 0x2000_0000;
    let info = attributes(file)?;
    Ok(info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 && info.ReparseTag & NAME_SURROGATE != 0)
}

/// A folder, not a link, whose owner is one of the trusted accounts.
fn trusted(file: &std::fs::File, access: &Access) -> Result<bool> {
    let owner = owner(file)?;
    Ok(is_dir(file)? && !is_link(file)? && access.trusted.contains(&owner))
}

/// SID of the owner.
fn owner(file: &std::fs::File) -> Result<String> {
    let mut sid = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    unsafe {
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut sid),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    }
    .ok()
    .context("owner")?;
    // `sid` points into it.
    let _descriptor = Descriptor(descriptor);
    let mut text = PWSTR::null();
    unsafe { ConvertSidToStringSidW(sid, &mut text) }.context("owner")?;
    let owner = unsafe { text.to_string() };
    unsafe { LocalFree(Some(HLOCAL(text.0.cast()))) };
    Ok(owner?)
}

/// Sets the permissions, and the owner, of this object only: `SetSecurityInfo` would go through
/// what a folder holds by itself.
fn set_security(file: &std::fs::File, sddl: &str, change_owner: bool) -> Result<()> {
    let descriptor = Descriptor::new(sddl)?;
    let what = match change_owner {
        true => OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
        false => DACL_SECURITY_INFORMATION,
    };
    unsafe { SetKernelObjectSecurity(HANDLE(file.as_raw_handle()), what, descriptor.0) }
        .context("owner and permissions")
}

/// Security descriptor allocated by Windows.
struct Descriptor(PSECURITY_DESCRIPTOR);

impl Descriptor {
    fn new(sddl: &str) -> Result<Self> {
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                &HSTRING::from(sddl),
                1,
                &mut descriptor,
                None,
            )
        }
        .context("security descriptor")?;
        Ok(Self(descriptor))
    }
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
    }
}

/// The administrators' privileges that open and take files whose permissions leave
/// administrators out, on while this lives (without them, only what is allowed).
struct Privileges(Option<(HANDLE, Vec<TOKEN_PRIVILEGES>)>);

impl Privileges {
    fn enable() -> Self {
        let mut token = HANDLE::default();
        let access = TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY;
        if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut token) }.is_err() {
            return Self(None);
        }
        let mut previous = Vec::new();
        for name in [SE_BACKUP_NAME, SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME] {
            let mut wanted = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES { Attributes: SE_PRIVILEGE_ENABLED, ..Default::default() }],
            };
            let (mut before, mut size) = (TOKEN_PRIVILEGES::default(), 0u32);
            unsafe {
                if LookupPrivilegeValueW(PCWSTR::null(), name, &mut wanted.Privileges[0].Luid).is_ok()
                    && AdjustTokenPrivileges(
                        token,
                        false,
                        Some(&wanted),
                        size_of_val(&before) as u32,
                        Some(&mut before),
                        Some(&mut size),
                    )
                    .is_ok()
                {
                    // Only what changed (none if it was on already, or not held).
                    previous.push(before);
                }
            }
        }
        Self(Some((token, previous)))
    }
}

impl Drop for Privileges {
    fn drop(&mut self) {
        let Some((token, previous)) = &self.0 else { return };
        for before in previous.iter().filter(|p| p.PrivilegeCount > 0) {
            let _ = unsafe { AdjustTokenPrivileges(*token, false, Some(before), 0, None, None) };
        }
        let _ = unsafe { CloseHandle(*token) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::process::CommandExt;

    /// A new folder of the test, and the folder under test in it.
    fn place(name: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("nuvira-datadir-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        // All rights, as an administrator has in ProgramData: the temporary folder of
        // another disk may give less (no change of owner).
        let all = format!("*{}:(OI)(CI)F", me());
        let given = std::process::Command::new("icacls").arg(&base).args(["/grant", &all]).output().unwrap();
        assert!(given.status.success());
        let dir = base.join("nuvira");
        (base, dir)
    }

    fn moved(what: Untrusted) -> PathBuf {
        match what {
            Untrusted::Moved(to) => to,
            Untrusted::LinkRemoved => panic!("removed, not moved"),
        }
    }

    fn me() -> String {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nuvira-datadir-me{n}-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let me = owner(&open(&dir, 0).unwrap()).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        me
    }

    /// The person running the tests is the trusted account, or one of the others.
    fn access(trust_me: bool) -> Access {
        let me = me();
        let trusted = if trust_me { vec![me.clone()] } else { vec![SYSTEM.to_string()] };
        Access { trusted, owner: me.clone(), full: vec![SYSTEM.to_string(), me] }
    }

    fn junction(link: &Path, target: &Path) {
        let status = std::process::Command::new("cmd")
            .raw_arg(format!("/c mklink /J \"{}\" \"{}\"", link.display(), target.display()))
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn permissions(path: &Path) -> String {
        let output = std::process::Command::new("icacls").arg(path).output().unwrap();
        String::from_utf8_lossy(&output.stdout).replace(&path.display().to_string(), "")
    }

    fn asides(base: &Path) -> Vec<PathBuf> {
        let mut found: Vec<_> = std::fs::read_dir(base)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.file_name().unwrap().to_string_lossy().starts_with("nuvira.untrusted-"))
            .collect();
        found.sort();
        found
    }

    fn names(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn full_control(dir: &Path) {
        // Without the administrators' privileges the tests need it to set an owner.
        let grant = format!("*{}:F", me());
        let status =
            std::process::Command::new("icacls").arg(dir).args(["/grant", &grant, "/T", "/Q"]).output();
        assert!(status.unwrap().status.success());
    }

    #[test]
    fn a_first_installation_makes_the_folder() {
        let (base, dir) = place("new");
        assert_eq!(prepare_with(&dir, &access(true)).unwrap(), None);
        let text = permissions(&dir);
        assert_eq!(text.matches("(OI)(CI)(F)").count(), 2, "{text}");
        assert!(!text.contains("(I)"), "nothing inherited: {text}");
        assert!(trusted(&open(&dir, 0).unwrap(), &access(true)).unwrap());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Upgrade, repair, MSI, reinstall: the folder, its files and their contents stay,
    /// with the permissions of the folder; a second time nothing changes.
    #[test]
    fn a_folder_in_good_order_is_kept() {
        let (base, dir) = place("kept");
        std::fs::create_dir_all(dir.join("update")).unwrap();
        for (file, text) in
            [("service.json", "{}"), ("device.key", "key"), ("update/nuvira-update.exe", "exe")]
        {
            std::fs::write(dir.join(file), text).unwrap();
        }
        // The service or an antivirus may have them open.
        let _open = std::fs::OpenOptions::new().append(true).open(dir.join("device.key")).unwrap();
        for _ in 0..2 {
            assert_eq!(prepare_with(&dir, &access(true)).unwrap(), None);
            assert_eq!(std::fs::read_to_string(dir.join("device.key")).unwrap(), "key");
            assert_eq!(std::fs::read_to_string(dir.join("update/nuvira-update.exe")).unwrap(), "exe");
            let text = permissions(&dir.join("service.json"));
            assert_eq!(text.matches("(I)(F)").count(), 2, "{text}");
            let text = permissions(&dir.join("update"));
            assert_eq!(text.matches("(I)(OI)(CI)(F)").count(), 2, "{text}");
        }
        assert!(asides(&base).is_empty());
        // What is made later inherits them.
        std::fs::write(dir.join("later"), "x").unwrap();
        assert_eq!(permissions(&dir.join("later")).matches("(I)(F)").count(), 2);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_folder_of_someone_else_is_moved_aside_whole() {
        let (base, dir) = place("other");
        std::fs::create_dir_all(dir.join("update")).unwrap();
        std::fs::write(dir.join("service.json"), "planted").unwrap();
        let aside = prepare_with(&dir, &access(false)).unwrap().map(moved).expect("moved aside");
        assert_eq!(asides(&base), std::slice::from_ref(&aside));
        assert_eq!(std::fs::read_to_string(aside.join("service.json")).unwrap(), "planted");
        assert!(aside.join("update").is_dir());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "a new, empty folder");
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A file in it held open: the installation stops, nothing is lost or half done.
    #[test]
    fn a_folder_that_cannot_be_moved_stops_the_installation() {
        let (base, dir) = place("busy");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a"), "a").unwrap();
        let held =
            std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(dir.join("a")).unwrap();
        let e = prepare_with(&dir, &access(false)).unwrap_err();
        assert!(format!("{e:#}").contains("cannot be moved aside"), "{e:#}");
        drop(held);
        assert_eq!(std::fs::read_to_string(dir.join("a")).unwrap(), "a");
        assert!(asides(&base).is_empty());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// The link itself is moved, also when the trusted account made it; where it leads
    /// nothing is touched.
    #[test]
    fn a_link_is_moved_and_never_followed() {
        let (base, dir) = place("link");
        let target = base.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("precious"), "p").unwrap();
        let before = (permissions(&target), permissions(&target.join("precious")));
        junction(&dir, &target);
        assert!(take_back_with(&dir, &access(true)).is_err(), "an update refuses it");
        let aside = prepare_with(&dir, &access(true)).unwrap().map(moved).expect("moved aside");
        assert!(is_link(&open(&aside, 0).unwrap()).unwrap());
        assert!(!is_link(&open(&dir, 0).unwrap()).unwrap());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        // Inside a folder in good order.
        junction(&dir.join("update"), &target);
        std::fs::write(dir.join("service.json"), "{}").unwrap();
        assert_eq!(prepare_with(&dir, &access(true)).unwrap(), None);
        assert!(std::fs::symlink_metadata(dir.join("update")).is_err() && dir.join("service.json").exists());
        assert_eq!(asides(&base).len(), 1);

        // Where moving is refused (ESET).
        std::fs::remove_dir_all(&dir).unwrap();
        junction(&dir, &target);
        assert_eq!(clear_in_place(&dir, &access(true)).unwrap(), Untrusted::LinkRemoved);
        assert!(std::fs::symlink_metadata(&dir).is_err());
        assert_eq!(before, (permissions(&target), permissions(&target.join("precious"))));
        assert_eq!(std::fs::read_to_string(target.join("precious")).unwrap(), "p");
        // Links only: removing them leaves the target.
        for link in asides(&base) {
            std::fs::remove_dir(link).unwrap();
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// Where moving the folder is refused (ESET, directly in ProgramData): what it holds
    /// goes into a folder inside it, planted settings are never found.
    #[test]
    fn a_folder_of_someone_else_is_emptied_in_place() {
        let (base, dir) = place("inplace");
        std::fs::create_dir_all(dir.join("backup")).unwrap();
        std::fs::write(dir.join("backup/nuvira.exe"), "exe").unwrap();
        std::fs::write(dir.join("service.json"), "planted").unwrap();
        full_control(&dir);
        let aside = moved(clear_in_place(&dir, &access(false)).unwrap());
        assert_eq!(names(&dir), [aside.file_name().unwrap().to_string_lossy()]);
        assert_eq!(std::fs::read_to_string(aside.join("service.json")).unwrap(), "planted");
        assert!(aside.join("backup/nuvira.exe").exists());
        let text = permissions(&dir);
        assert_eq!(text.matches("(OI)(CI)(F)").count(), 2, "{text}");
        assert!(!text.contains("(RC)"), "the owner is held off only meanwhile: {text}");
        // In good order now: a second installation keeps it.
        assert_eq!(prepare_with(&dir, &access(true)).unwrap(), None);
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A file in it held open: everything back in its place, and the owner not changed.
    #[test]
    fn emptying_in_place_is_all_or_nothing() {
        let (base, dir) = place("inplacebusy");
        std::fs::create_dir(&dir).unwrap();
        for name in ["a", "b", "c"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        full_control(&dir);
        let held =
            std::fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ.0).open(dir.join("b")).unwrap();
        assert!(clear_in_place(&dir, &access(false)).is_err());
        drop(held);
        let mut left = names(&dir);
        left.sort();
        assert_eq!(left, ["a", "b", "c"]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_file_with_the_name_of_the_folder_is_moved() {
        let (base, dir) = place("file");
        std::fs::write(&dir, "x").unwrap();
        let aside = prepare_with(&dir, &access(true)).unwrap().map(moved).expect("moved aside");
        assert!(aside.is_file() && dir.is_dir());
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// An automatic update runs from the folder: taken back in place, with the ID and
    /// the settings; the backup program of the other owner is not kept there.
    #[test]
    fn an_update_takes_the_folder_back_in_place() {
        let (base, dir) = place("back");
        for folder in ["update", "backup"] {
            std::fs::create_dir_all(dir.join(folder)).unwrap();
            std::fs::write(dir.join(folder).join("nuvira.exe"), "exe").unwrap();
        }
        std::fs::write(dir.join("device.key"), "key").unwrap();
        full_control(&dir);
        assert!(!take_back_with(&dir, &access(true)).unwrap(), "nothing to do");
        let running = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(dir.join("update/nuvira.exe"))
            .unwrap();
        assert!(take_back_with(&dir, &access(false)).unwrap());
        drop(running);
        assert_eq!(std::fs::read_to_string(dir.join("device.key")).unwrap(), "key");
        assert!(dir.join("update/nuvira.exe").exists() && !dir.join("backup").exists());
        // Kept in the folder: next to it ESET would refuse the new name.
        assert!(asides(&base).is_empty());
        let kept = |name: &str| name.starts_with("untrusted-") && name.ends_with("-backup");
        assert_eq!(names(&dir).iter().filter(|n| kept(n)).count(), 1, "{:?}", names(&dir));
        assert_eq!(permissions(&dir.join("device.key")).matches("(I)(F)").count(), 2);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn only_system_and_administrators_in_the_real_rules() {
        let access = Access::system();
        assert_eq!(access.trusted, [SYSTEM, ADMINISTRATORS]);
        assert_eq!(
            access.sddl(false, true),
            "O:S-1-5-32-544D:P(A;OICI;FA;;;S-1-5-18)(A;OICI;FA;;;S-1-5-32-544)"
        );
        Descriptor::new(&access.emptying_sddl()).unwrap();
        assert_eq!(
            access.sddl(true, false),
            "O:S-1-5-32-544D:ARAI(A;ID;FA;;;S-1-5-18)(A;ID;FA;;;S-1-5-32-544)"
        );
        Descriptor::new(&access.sddl(true, true)).unwrap();
    }
}
