//! The panic's stack as instruction addresses, and the loaded images (program
//! and libraries) they fall in, with the identifiers that match an image to
//! its debug symbols: Windows PE (PDB GUID and age, timestamp and size),
//! Linux ELF (GNU build ID), macOS Mach-O (UUID). The program ships without
//! symbols; with these the developers' GlitchTip (or anyone holding the
//! release's symbols) turns the addresses into functions, files and lines
//! (docs/54-error-reports.md, "Symbols").
//!
//! Only the standard library and the system's own functions, read from the
//! images loaded in memory. Nothing here may panic (it runs inside the hook).

/// Frames kept (the innermost ones).
pub const MAX_FRAMES: usize = 128;

/// A loaded image some frame falls in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// `pe`, `elf` or `macho` (Sentry's names).
    pub kind: &'static str,
    /// Where it is loaded (its first byte: PE/Mach-O header, first ELF segment).
    pub base: u64,
    pub size: u64,
    /// Sentry's debug ID (empty: none found).
    pub debug_id: String,
    /// Sentry's code ID (empty: none found).
    pub code_id: String,
    /// The image holding this code (the program itself, not a system library).
    pub own: bool,
    /// The PDB's file name (Windows; empty elsewhere).
    pub debug_file: String,
    /// The file's name, without its folder.
    pub name: String,
}

/// The stack and the images of its frames.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    /// Innermost first: each address and the index of its image in `images`.
    pub frames: Vec<(u64, Option<usize>)>,
    pub images: Vec<Image>,
}

/// The current thread's stack (return addresses; the first is in this
/// function's caller chain inside the panic hook).
pub fn capture() -> Trace {
    let addrs = stack();
    let own = capture as *const () as usize as u64;
    let (images, index) = images(&addrs, own);
    Trace { frames: addrs.into_iter().zip(index).collect(), images }
}

/// Title of the addresses' section in a crash file.
pub const ADDRESSES_SECTION: &str = "addresses (innermost first):";
/// Title of the images' section in a crash file.
pub const IMAGES_SECTION: &str = "images:";

impl Trace {
    /// The two sections of the crash file:
    ///
    /// ```text
    /// addresses (innermost first):
    /// 0x00007ff6a1b21234 0 nuvira.exe+0x1234
    /// 0x0000000000001000 - ?
    /// images:
    /// 0 pe 0x00007ff6a1b20000 0x2a5c000 3c7f1a2b-...-1 5f3a0b1c2a5c000 own nuvira.pdb nuvira.exe
    /// ```
    ///
    /// An image's line: index, kind, base, size, debug ID, code ID, `own` or
    /// `other`, PDB name, file name (the last, it may hold spaces); `-` for
    /// an empty field.
    pub fn text(&self) -> String {
        use std::fmt::Write as _;
        let dash = |s: &str| if s.is_empty() { "-".to_string() } else { s.replace(char::is_whitespace, "_") };
        let mut s = format!("{ADDRESSES_SECTION}\n");
        for (addr, image) in &self.frames {
            match image.and_then(|i| self.images.get(i).map(|m| (i, m))) {
                Some((i, m)) => {
                    let _ = writeln!(s, "0x{addr:016x} {i} {}+0x{:x}", m.name, addr.wrapping_sub(m.base));
                }
                None => {
                    let _ = writeln!(s, "0x{addr:016x} - ?");
                }
            }
        }
        let _ = writeln!(s, "{IMAGES_SECTION}");
        for (i, m) in self.images.iter().enumerate() {
            let _ = writeln!(
                s,
                "{i} {} 0x{:016x} 0x{:x} {} {} {} {} {}",
                m.kind,
                m.base,
                m.size,
                dash(&m.debug_id),
                dash(&m.code_id),
                if m.own { "own" } else { "other" },
                dash(&m.debug_file),
                if m.name.is_empty() { "-" } else { m.name.as_str() }
            );
        }
        s
    }

    /// The sections read back from a crash file's text (empty if it has none).
    pub fn parse(text: &str) -> Trace {
        let mut trace = Trace::default();
        let text = text.replace("\r\n", "\n");
        let Some((_, rest)) = text.split_once(&format!("{ADDRESSES_SECTION}\n")) else { return trace };
        let (addresses, rest) = rest.split_once(&format!("{IMAGES_SECTION}\n")).unwrap_or((rest, ""));
        let number = |s: &str| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok();
        for line in addresses.lines() {
            let mut w = line.split_whitespace();
            let Some(addr) = w.next().and_then(number) else { break };
            let image = w.next().and_then(|i| i.parse::<usize>().ok());
            trace.frames.push((addr, image));
            if trace.frames.len() >= MAX_FRAMES {
                break;
            }
        }
        let undash = |s: &str| if s == "-" { String::new() } else { s.to_string() };
        for line in rest.lines() {
            let w: Vec<&str> = line.splitn(9, ' ').collect();
            if w.len() < 9 || w[0].parse::<usize>().ok() != Some(trace.images.len()) {
                break;
            }
            let kind = match w[1] {
                "pe" => "pe",
                "elf" => "elf",
                "macho" => "macho",
                _ => break,
            };
            let (Some(base), Some(size)) = (number(w[2]), number(w[3])) else { break };
            trace.images.push(Image {
                kind,
                base,
                size,
                debug_id: undash(w[4]),
                code_id: undash(w[5]),
                own: w[6] == "own",
                debug_file: undash(w[7]),
                name: undash(w[8].trim_end()),
            });
        }
        for (_, image) in &mut trace.frames {
            if image.is_some_and(|i| i >= trace.images.len()) {
                *image = None;
            }
        }
        trace
    }
}

/// The last component of a path (either separator).
fn base_name(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_string()
}

/// A 16-byte identifier as a UUID, the first three fields read little-endian
/// (Windows GUIDs, and ELF build IDs as Sentry reads them).
fn guid_le(b: &[u8; 16]) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]),
        u16::from_le_bytes([b[4], b[5]]),
        u16::from_le_bytes([b[6], b[7]]),
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// The PE debug ID: the CodeView GUID and age (`guid-age`, age in hex).
pub fn pe_debug_id(guid: &[u8; 16], age: u32) -> String {
    format!("{}-{age:x}", guid_le(guid))
}

/// The PE code ID: the link timestamp (8 hex digits) and the image size, as
/// sentry-cli writes it (lowercase).
pub fn pe_code_id(timestamp: u32, size_of_image: u32) -> String {
    format!("{timestamp:08x}{size_of_image:x}")
}

/// The ELF debug ID from the GNU build ID: its first 16 bytes (zero-padded)
/// as a little-endian GUID, as Sentry's `symbolic` computes it.
pub fn elf_debug_id(build_id: &[u8]) -> String {
    let mut b = [0u8; 16];
    let n = build_id.len().min(16);
    b[..n].copy_from_slice(&build_id[..n]);
    guid_le(&b)
}

/// Hex of some bytes (ELF code ID: the whole build ID; Mach-O: the UUID).
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The Mach-O debug ID: the UUID as it is.
pub fn macho_debug_id(uuid: &[u8; 16]) -> String {
    let h = hex(uuid);
    format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32])
}

/// Reads a `T` at `addr` (no alignment needed).
///
/// # Safety
/// `addr .. addr + size_of::<T>()` must be readable memory.
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
unsafe fn read<T: Copy>(addr: usize) -> T {
    // SAFETY: the caller's.
    unsafe { std::ptr::read_unaligned(addr as *const T) }
}

// ---------------------------------------------------------------- Windows

#[cfg(windows)]
fn stack() -> Vec<u64> {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn RtlCaptureStackBackTrace(skip: u32, count: u32, trace: *mut *mut c_void, hash: *mut u32) -> u16;
    }
    let mut buf = [std::ptr::null_mut::<c_void>(); MAX_FRAMES];
    // SAFETY: a buffer of MAX_FRAMES pointers, its size given.
    let n = unsafe { RtlCaptureStackBackTrace(1, MAX_FRAMES as u32, buf.as_mut_ptr(), std::ptr::null_mut()) };
    buf[..usize::from(n).min(MAX_FRAMES)].iter().map(|p| *p as usize as u64).collect()
}

#[cfg(windows)]
fn images(addrs: &[u64], own: u64) -> (Vec<Image>, Vec<Option<usize>>) {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleExW(flags: u32, name: *const u16, module: *mut *mut c_void) -> i32;
        fn GetModuleFileNameW(module: *mut c_void, name: *mut u16, size: u32) -> u32;
    }
    const FROM_ADDRESS: u32 = 0x4;
    const UNCHANGED_REFCOUNT: u32 = 0x2;
    let module_of = |addr: u64| -> Option<usize> {
        let mut module = std::ptr::null_mut();
        // SAFETY: with FROM_ADDRESS the "name" is an address inside the module;
        // the reference count is left alone (nothing to free).
        let ok = unsafe {
            GetModuleHandleExW(FROM_ADDRESS | UNCHANGED_REFCOUNT, addr as usize as *const u16, &mut module)
        };
        (ok != 0 && !module.is_null()).then_some(module as usize)
    };
    let own_base = module_of(own);
    let mut images: Vec<Image> = Vec::new();
    let mut bases: Vec<usize> = Vec::new();
    let mut index = Vec::with_capacity(addrs.len());
    for &addr in addrs {
        let Some(base) = module_of(addr) else {
            index.push(None);
            continue;
        };
        if let Some(i) = bases.iter().position(|b| *b == base) {
            index.push(Some(i));
            continue;
        }
        let mut name = [0u16; 1024];
        // SAFETY: the buffer and its length in characters.
        let len = unsafe { GetModuleFileNameW(base as *mut c_void, name.as_mut_ptr(), name.len() as u32) };
        let name = base_name(&String::from_utf16_lossy(&name[..(len as usize).min(name.len())]));
        // SAFETY: a loaded module: its headers are mapped at its handle.
        let mut image = unsafe { pe_image(base) };
        image.own = Some(base) == own_base;
        image.name = name;
        bases.push(base);
        images.push(image);
        index.push(Some(images.len() - 1));
    }
    (images, index)
}

/// The identifiers of the PE image loaded at `base`.
///
/// # Safety
/// `base` must be a loaded module's handle (its headers mapped there).
#[cfg(windows)]
unsafe fn pe_image(base: usize) -> Image {
    let mut image = Image {
        kind: "pe",
        base: base as u64,
        size: 0,
        debug_id: String::new(),
        code_id: String::new(),
        own: false,
        debug_file: String::new(),
        name: String::new(),
    };
    // SAFETY (all reads): inside the headers and the image, both checked
    // against the image's own size before each read beyond the headers.
    unsafe {
        if read::<u16>(base) != 0x5A4D {
            return image;
        }
        let nt = base + read::<u32>(base + 0x3C) as usize;
        if nt - base > 0x1000 || read::<u32>(nt) != 0x0000_4550 {
            return image;
        }
        let timestamp = read::<u32>(nt + 4 + 4);
        let optional = nt + 24;
        let magic = read::<u16>(optional);
        let size_of_image = read::<u32>(optional + 56);
        image.size = u64::from(size_of_image);
        image.code_id = pe_code_id(timestamp, size_of_image);
        let directories = match magic {
            0x20B => optional + 112,
            0x10B => optional + 96,
            _ => return image,
        };
        let count = read::<u32>(directories - 4);
        if count <= 6 {
            return image;
        }
        let debug_rva = read::<u32>(directories + 6 * 8) as usize;
        let debug_size = read::<u32>(directories + 6 * 8 + 4) as usize;
        if debug_rva == 0 || debug_rva + debug_size > size_of_image as usize {
            return image;
        }
        for i in 0..debug_size / 28 {
            let entry = base + debug_rva + i * 28;
            let (kind, size, rva) =
                (read::<u32>(entry + 12), read::<u32>(entry + 16) as usize, read::<u32>(entry + 20) as usize);
            // IMAGE_DEBUG_TYPE_CODEVIEW, "RSDS": GUID, age, PDB path.
            if kind != 2 || rva == 0 || size < 24 || rva + size > size_of_image as usize {
                continue;
            }
            let cv = base + rva;
            if read::<u32>(cv) != 0x5344_5352 {
                continue;
            }
            let guid: [u8; 16] = read(cv + 4);
            let age = read::<u32>(cv + 20);
            image.debug_id = pe_debug_id(&guid, age);
            let path: Vec<u8> = (cv + 24..cv + size).map(|a| read::<u8>(a)).take_while(|b| *b != 0).collect();
            image.debug_file = base_name(&String::from_utf8_lossy(&path));
            break;
        }
    }
    image
}

// ---------------------------------------------------------------- Linux and macOS: the stack

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn stack() -> Vec<u64> {
    use std::ffi::{c_int, c_void};
    unsafe extern "C" {
        fn _Unwind_Backtrace(
            trace: extern "C" fn(*mut c_void, *mut c_void) -> c_int,
            arg: *mut c_void,
        ) -> c_int;
        fn _Unwind_GetIP(ctx: *mut c_void) -> usize;
    }
    extern "C" fn each(ctx: *mut c_void, arg: *mut c_void) -> c_int {
        // SAFETY: `arg` is the vector given below, alive for the whole walk.
        let addrs = unsafe { &mut *(arg as *mut Vec<u64>) };
        // SAFETY: the context the unwinder passes.
        let ip = unsafe { _Unwind_GetIP(ctx) };
        if ip != 0 {
            addrs.push(ip as u64);
        }
        // _URC_NO_REASON goes on; anything else stops the walk.
        if addrs.len() > MAX_FRAMES { 5 } else { 0 }
    }
    let mut addrs: Vec<u64> = Vec::with_capacity(MAX_FRAMES + 1);
    // SAFETY: the callback only touches `addrs`.
    unsafe { _Unwind_Backtrace(each, &mut addrs as *mut Vec<u64> as *mut c_void) };
    // The first is this function itself.
    if !addrs.is_empty() {
        addrs.remove(0);
    }
    addrs.truncate(MAX_FRAMES);
    addrs
}

// ---------------------------------------------------------------- Linux: the images

#[cfg(target_os = "linux")]
fn images(addrs: &[u64], own: u64) -> (Vec<Image>, Vec<Option<usize>>) {
    use std::ffi::{CStr, c_char, c_int, c_void};

    #[repr(C)]
    struct DlPhdrInfo {
        addr: usize,
        name: *const c_char,
        phdr: *const c_void,
        phnum: u16,
    }
    unsafe extern "C" {
        fn dl_iterate_phdr(
            callback: extern "C" fn(*mut DlPhdrInfo, usize, *mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_int;
    }
    struct Walk<'a> {
        addrs: &'a [u64],
        own: u64,
        images: Vec<Image>,
        index: Vec<Option<usize>>,
        /// Objects seen (the first is the program itself).
        seen: usize,
    }
    extern "C" fn each(info: *mut DlPhdrInfo, _size: usize, data: *mut c_void) -> c_int {
        // SAFETY: `data` is the walk below; `info` the loader's, valid during the call.
        let (walk, info) = unsafe { (&mut *(data as *mut Walk), &*info) };
        walk.seen += 1;
        let program = walk.seen == 1;
        // SAFETY: the program headers of a loaded object, `phnum` of them.
        let Some(mut image) = (unsafe { elf_image(info.addr, info.phdr as usize, info.phnum) }) else {
            return 0;
        };
        let (start, end) = (image.base, image.base.saturating_add(image.size));
        let inside = |a: u64| a >= start && a < end;
        if !walk.addrs.iter().any(|a| inside(*a)) {
            return 0;
        }
        image.own = inside(walk.own);
        // The program itself has no name of its own in the loader's list (glibc:
        // empty, musl: the path it was started with).
        image.name = if info.name.is_null() || program {
            String::new()
        } else {
            // SAFETY: the loader's NUL-terminated name.
            base_name(&unsafe { CStr::from_ptr(info.name) }.to_string_lossy())
        };
        if image.name.is_empty() {
            image.name = std::env::current_exe()
                .ok()
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_default();
        }
        walk.images.push(image);
        let i = walk.images.len() - 1;
        for (slot, a) in walk.index.iter_mut().zip(walk.addrs) {
            if slot.is_none() && inside(*a) {
                *slot = Some(i);
            }
        }
        0
    }
    let mut walk = Walk { addrs, own, images: Vec::new(), index: vec![None; addrs.len()], seen: 0 };
    // SAFETY: the callback only touches the walk.
    unsafe { dl_iterate_phdr(each, &mut walk as *mut Walk as *mut c_void) };
    (walk.images, walk.index)
}

/// The range and build ID of an ELF object from its program headers (64-bit).
///
/// # Safety
/// `phdr` must point at `phnum` program headers of an object loaded with bias `bias`.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
unsafe fn elf_image(bias: usize, phdr: usize, phnum: u16) -> Option<Image> {
    const PT_LOAD: u32 = 1;
    const PT_NOTE: u32 = 4;
    const PHDR_SIZE: usize = 56;
    let (mut low, mut high) = (u64::MAX, 0u64);
    let mut build_id: Vec<u8> = Vec::new();
    for i in 0..usize::from(phnum) {
        let h = phdr + i * PHDR_SIZE;
        // SAFETY (all reads): the caller's program headers; notes inside their segment.
        unsafe {
            let kind = read::<u32>(h);
            let vaddr = read::<u64>(h + 16);
            let memsz = read::<u64>(h + 40);
            let align = read::<u64>(h + 48);
            if kind == PT_LOAD {
                low = low.min(vaddr);
                high = high.max(vaddr.saturating_add(memsz));
            } else if kind == PT_NOTE && build_id.is_empty() {
                let align = if align == 8 { 8 } else { 4 };
                let start = bias.wrapping_add(vaddr as usize);
                let end = start.saturating_add(memsz as usize);
                let mut at = start;
                while at + 12 <= end {
                    let (namesz, descsz, kind) =
                        (read::<u32>(at) as usize, read::<u32>(at + 4) as usize, read::<u32>(at + 8));
                    let name_at = at + 12;
                    let desc_at = name_at + namesz.next_multiple_of(align);
                    let next = desc_at + descsz.next_multiple_of(align);
                    if next > end || next <= at {
                        break;
                    }
                    // NT_GNU_BUILD_ID, name "GNU\0".
                    if kind == 3 && namesz == 4 && read::<[u8; 4]>(name_at) == *b"GNU\0" && descsz <= 64 {
                        build_id = (desc_at..desc_at + descsz).map(|a| read::<u8>(a)).collect();
                        break;
                    }
                    at = next;
                }
            }
        }
    }
    if low >= high {
        return None;
    }
    Some(Image {
        kind: "elf",
        base: (bias as u64).wrapping_add(low),
        size: high - low,
        debug_id: if build_id.is_empty() { String::new() } else { elf_debug_id(&build_id) },
        code_id: hex(&build_id),
        own: false,
        debug_file: String::new(),
        name: String::new(),
    })
}

#[cfg(all(target_os = "linux", not(target_pointer_width = "64")))]
unsafe fn elf_image(_bias: usize, _phdr: usize, _phnum: u16) -> Option<Image> {
    None
}

// ---------------------------------------------------------------- macOS: the images

#[cfg(target_os = "macos")]
fn images(addrs: &[u64], own: u64) -> (Vec<Image>, Vec<Option<usize>>) {
    use std::ffi::{CStr, c_char, c_int, c_void};
    #[repr(C)]
    struct DlInfo {
        fname: *const c_char,
        fbase: *mut c_void,
        sname: *const c_char,
        saddr: *mut c_void,
    }
    unsafe extern "C" {
        fn dladdr(addr: *const c_void, info: *mut DlInfo) -> c_int;
    }
    let image_of = |addr: u64| -> Option<(usize, String)> {
        let mut info = DlInfo {
            fname: std::ptr::null(),
            fbase: std::ptr::null_mut(),
            sname: std::ptr::null(),
            saddr: std::ptr::null_mut(),
        };
        // SAFETY: any address may be asked; the answer is the loader's.
        if unsafe { dladdr(addr as usize as *const c_void, &mut info) } == 0 || info.fbase.is_null() {
            return None;
        }
        let name = if info.fname.is_null() {
            String::new()
        } else {
            // SAFETY: the loader's NUL-terminated path.
            base_name(&unsafe { CStr::from_ptr(info.fname) }.to_string_lossy())
        };
        Some((info.fbase as usize, name))
    };
    let own_base = image_of(own).map(|(b, _)| b);
    let mut images: Vec<Image> = Vec::new();
    let mut bases: Vec<usize> = Vec::new();
    let mut index = Vec::with_capacity(addrs.len());
    for &addr in addrs {
        // A return address may be one past its function's end: look up the byte before.
        let Some((base, name)) = image_of(addr.saturating_sub(1)) else {
            index.push(None);
            continue;
        };
        if let Some(i) = bases.iter().position(|b| *b == base) {
            index.push(Some(i));
            continue;
        }
        // SAFETY: a loaded image's Mach-O header is mapped at its base.
        let mut image = unsafe { macho_image(base) };
        image.own = Some(base) == own_base;
        image.name = name;
        bases.push(base);
        images.push(image);
        index.push(Some(images.len() - 1));
    }
    (images, index)
}

/// The UUID and `__TEXT` size of the 64-bit Mach-O image whose header is at `base`.
///
/// # Safety
/// `base` must be a loaded image's header.
#[cfg(target_os = "macos")]
unsafe fn macho_image(base: usize) -> Image {
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_UUID: u32 = 0x1B;
    let mut image = Image {
        kind: "macho",
        base: base as u64,
        size: 0,
        debug_id: String::new(),
        code_id: String::new(),
        own: false,
        debug_file: String::new(),
        name: String::new(),
    };
    // SAFETY (all reads): the header and its load commands, `sizeofcmds` bytes.
    unsafe {
        if read::<u32>(base) != 0xFEED_FACF {
            return image;
        }
        let ncmds = read::<u32>(base + 16) as usize;
        let sizeofcmds = read::<u32>(base + 20) as usize;
        let (mut at, end) = (base + 32, base + 32 + sizeofcmds);
        for _ in 0..ncmds {
            if at + 8 > end {
                break;
            }
            let (cmd, size) = (read::<u32>(at), read::<u32>(at + 4) as usize);
            if size < 8 || at + size > end {
                break;
            }
            if cmd == LC_UUID && size >= 24 {
                let uuid: [u8; 16] = read(at + 8);
                image.debug_id = macho_debug_id(&uuid);
                image.code_id = hex(&uuid);
            } else if cmd == LC_SEGMENT_64 && size >= 72 && read::<[u8; 7]>(at + 8) == *b"__TEXT\0" {
                image.size = read::<u64>(at + 32);
            }
            at += size;
        }
    }
    image
}

// ---------------------------------------------------------------- other systems

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn stack() -> Vec<u64> {
    Vec::new()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn images(addrs: &[u64], _own: u64) -> (Vec<Image>, Vec<Option<usize>>) {
    (Vec::new(), vec![None; addrs.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers_as_sentry_writes_them() {
        // GUID {3C7F1A2B-4D5E-6F70-8192-A3B4C5D6E7F8}, as stored in the RSDS record.
        let guid =
            [0x2B, 0x1A, 0x7F, 0x3C, 0x5E, 0x4D, 0x70, 0x6F, 0x81, 0x92, 0xA3, 0xB4, 0xC5, 0xD6, 0xE7, 0xF8];
        assert_eq!(pe_debug_id(&guid, 1), "3c7f1a2b-4d5e-6f70-8192-a3b4c5d6e7f8-1");
        assert_eq!(pe_debug_id(&guid, 0x1a), "3c7f1a2b-4d5e-6f70-8192-a3b4c5d6e7f8-1a");
        assert_eq!(pe_code_id(0x5F3A_0B1C, 0x2A5_C000), "5f3a0b1c2a5c000");
        // An ELF build ID: its first three fields read little-endian.
        let build_id = [
            0xd2, 0xd6, 0x9f, 0x86, 0x6f, 0xdb, 0x0c, 0x9a, 0x1f, 0x6a, 0x0d, 0xb7, 0x86, 0xfa, 0x2b, 0x71,
            0x20, 0xc5, 0x6f, 0x5f,
        ];
        assert_eq!(elf_debug_id(&build_id), "869fd6d2-db6f-9a0c-1f6a-0db786fa2b71");
        assert_eq!(hex(&build_id), "d2d69f866fdb0c9a1f6a0db786fa2b7120c56f5f");
        // A short build ID is padded with zeros.
        assert_eq!(elf_debug_id(&[1, 2, 3, 4, 5, 6, 7, 8]), "04030201-0605-0807-0000-000000000000");
        let uuid =
            [0x3c, 0x7f, 0x1a, 0x2b, 0x4d, 0x5e, 0x6f, 0x70, 0x81, 0x92, 0xa3, 0xb4, 0xc5, 0xd6, 0xe7, 0xf8];
        assert_eq!(macho_debug_id(&uuid), "3c7f1a2b-4d5e-6f70-8192-a3b4c5d6e7f8");
        assert_eq!(base_name(r"C:\Users\x\AppData\nuvira.exe"), "nuvira.exe");
        assert_eq!(base_name("/usr/lib/libc.so.6"), "libc.so.6");
    }

    #[test]
    fn written_and_read_back() {
        let trace = Trace {
            frames: vec![(0x7ff6_a1b2_1234, Some(0)), (0x7ffb_0000_1234, Some(1)), (0x1000, None)],
            images: vec![
                Image {
                    kind: "pe",
                    base: 0x7ff6_a1b2_0000,
                    size: 0x2a5_c000,
                    debug_id: "3c7f1a2b-4d5e-6f70-8192-a3b4c5d6e7f8-1".into(),
                    code_id: "5f3a0b1c2a5c000".into(),
                    own: true,
                    debug_file: "nuvira.pdb".into(),
                    name: "nuvira.exe".into(),
                },
                Image {
                    kind: "pe",
                    base: 0x7ffb_0000_0000,
                    size: 0x20_0000,
                    debug_id: String::new(),
                    code_id: String::new(),
                    own: false,
                    debug_file: String::new(),
                    name: "My Library.dll".into(),
                },
            ],
        };
        let text = trace.text();
        assert!(text.contains("0x00007ff6a1b21234 0 nuvira.exe+0x1234\n"), "{text}");
        assert!(text.contains("0x0000000000001000 - ?\n"), "{text}");
        assert!(text.contains("1 pe 0x00007ffb00000000 0x200000 - - other - My Library.dll\n"), "{text}");
        let file = format!("location: x\n\n{text}\nbacktrace:\n   0: main\n");
        assert_eq!(Trace::parse(&file), trace);
        assert_eq!(Trace::parse(&file.replace("\n", "\r\n")), trace);
        assert_eq!(Trace::parse("no sections"), Trace::default());
    }

    /// The test program's own stack: frames, and its image with an ID.
    #[cfg(any(windows, target_os = "linux", target_os = "macos"))]
    #[test]
    #[inline(never)]
    fn the_stack_and_its_images() {
        let trace = capture();
        assert!(trace.frames.len() >= 3, "{trace:?}");
        let own: Vec<&Image> = trace.images.iter().filter(|i| i.own).collect();
        assert_eq!(own.len(), 1, "{trace:?}");
        let own = own[0];
        assert!(!own.debug_id.is_empty() && !own.code_id.is_empty(), "{own:?}");
        assert!(own.size > 0 && own.name.contains("nuvira_crashlog"), "{own:?}");
        let own_index = trace.images.iter().position(|i| i.own);
        // The first frames are in the test program, inside its image.
        let (addr, index) = trace.frames[0];
        assert_eq!(index, own_index, "{trace:?}");
        assert!(addr >= own.base && addr < own.base + own.size);
        #[cfg(windows)]
        assert!(own.debug_file.ends_with(".pdb"), "{own:?}");
    }
}
