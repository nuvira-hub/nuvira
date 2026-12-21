//! Windows: files dragged out of the remote picture (A15 b).
//!
//! - The agent ([`probe`]): what is being dragged at the pointer, as Barrier does
//!   it: a topmost, almost transparent window under the pointer that is an OLE
//!   drop target, a small move of the pointer so that the drag in progress (in
//!   Explorer) looks at it, the files read from its `DragEnter` (`CF_HDROP`), then
//!   the left button let go over the window, which refuses the drop, so that the
//!   drag there ends without one, and the window gone. (An Esc went to the window
//!   with the keyboard: when it was not the drag's, the drag went on, and a drop
//!   back over the session window reached the remote window under the pointer,
//!   B44, Lenovo 2026-12-21.) It must run in a
//!   process of the person at the PC (medium integrity): Explorer cannot drag
//!   onto a window of a SYSTEM process (UIPI), so the service's agent runs it in
//!   a helper started as the person (`nuvira_agent::drag_user`).
//! - The viewer ([`start`]): a drag of the remote files on this desktop, with the
//!   virtual files of the clipboard (`FileGroupDescriptorW` + `FileContents`,
//!   `IDataObjectAsyncCapability`): Explorer copies them where they are dropped,
//!   asking the other side for their contents only then. The data object lives
//!   on a thread of its own (as the clipboard's), so that Explorer's blocking
//!   reads never hold the window's thread, which runs the drag itself (it has
//!   the mouse captured).

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{
    DRAGDROP_S_CANCEL, DRAGDROP_S_DROP, DRAGDROP_S_USEDEFAULTCURSORS, HWND, LPARAM, LRESULT, POINT, POINTL,
    S_OK, WPARAM,
};
use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, IStream, TYMED_HGLOBAL};
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
    IDropTarget, IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium,
    RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK, MOUSEINPUT, SendInput, VK_LBUTTON,
};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, HWND_TOPMOST, LWA_ALPHA, MSG, PM_NOREMOVE, PM_REMOVE, PeekMessageW, PostThreadMessageW,
    RegisterClassW, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, TranslateMessage, WM_APP, WM_USER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{BOOL, HRESULT, Interface, Ref, implement, w};

use crate::share::RemoteFiles;
use crate::win_files::DataObject;

/// Side of the probing window, in pixels, centred on the pointer.
const PROBE_SIZE: i32 = 96;
/// How long the probe waits for the drag in progress to come over its window.
pub const PROBE_WAIT: Duration = Duration::from_millis(700);
/// How long the probe waits for the drag to leave its window after the release.
const RELEASE_WAIT: Duration = Duration::from_millis(300);

/// The agent: the files dragged at the pointer right now (none: nothing is
/// dragged, or not files). When there are files and the button is still held,
/// it is let go over the probe, which refuses the drop: the drag there ends
/// without one, since the viewer takes it over. Blocks for at most
/// [`PROBE_WAIT`] and a little more; runs on a thread of its own (OLE wants one
/// it can own).
pub fn probe() -> Result<crate::drag::Probed> {
    let (tx, rx) = channel();
    std::thread::Builder::new().name("drag-probe".into()).spawn(move || {
        let _ = tx.send(probe_here());
    })?;
    rx.recv_timeout(PROBE_WAIT + Duration::from_secs(3)).context("the drag probe did not answer")?
}

fn probe_here() -> Result<crate::drag::Probed> {
    // SAFETY: once on this thread of its own, undone at its end.
    unsafe { OleInitialize(None) }.context("OleInitialize")?;
    let result = probe_window();
    unsafe { OleUninitialize() };
    result
}

fn probe_window() -> Result<crate::drag::Probed> {
    let began = Instant::now();
    // Real pixels: the window, the pointer and the moves in the same units on
    // every monitor whatever its scaling.
    // SAFETY: for this thread only.
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let mut at = POINT::default();
    // SAFETY: plain calls; the window is destroyed and its drop target revoked
    // before returning.
    unsafe { GetCursorPos(&mut at) }.context("GetCursorPos")?;
    let class = w!("NuviraDragProbe");
    let instance = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(probe_proc),
        hInstance: instance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    // Registered again at every probe of the same process: fails harmlessly then.
    unsafe { RegisterClassW(&wc) };
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class,
            w!(""),
            WS_POPUP,
            at.x - PROBE_SIZE / 2,
            at.y - PROBE_SIZE / 2,
            PROBE_SIZE,
            PROBE_SIZE,
            None,
            None,
            Some(instance.into()),
            None,
        )
    }
    .context("probe window")?;
    let seen = Arc::new(Mutex::new(None::<Vec<PathBuf>>));
    let left = Arc::new(AtomicBool::new(false));
    let target: IDropTarget = ProbeTarget { seen: seen.clone(), left: left.clone() }.into();
    let result = (|| -> Result<crate::drag::Probed> {
        // Alpha 1 of 255: invisible, but still a window the pointer is over
        // (fully transparent or WS_EX_TRANSPARENT windows are passed through).
        unsafe { SetLayeredWindowAttributes(hwnd, Default::default(), 1, LWA_ALPHA) }?;
        unsafe { RegisterDragDrop(hwnd, &target) }.context("RegisterDragDrop")?;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ =
                SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        let start = Instant::now();
        let setup_ms = began.elapsed().as_millis() as u64;
        let mut step = 0u32;
        let mut next_move = start;
        while start.elapsed() < PROBE_WAIT {
            pump();
            if seen.lock().expect("seen").is_some() {
                break;
            }
            // The drag looks at the window under the pointer only when it moves:
            // one pixel to the side and back, a few times.
            if Instant::now() >= next_move {
                let dx = if step.is_multiple_of(2) { 1 } else { 0 };
                move_pointer(at.x + dx, at.y);
                step += 1;
                next_move = Instant::now() + Duration::from_millis(40);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        move_pointer(at.x, at.y);
        let seen = seen.lock().expect("seen").take();
        // One line per probe: how soon the drag came over the window, or the whole
        // wait without one (a source slow to start vs. no drag of files at all).
        info!(
            ms = start.elapsed().as_millis() as u64,
            setup_ms,
            moves = step,
            over = seen.is_some(),
            files = seen.as_ref().map_or(0, Vec::len),
            "drag probe done"
        );
        let files = seen.unwrap_or_default();
        // The drag goes on in the viewer: here it ends over this window, which
        // refuses it, so nothing is dropped.
        let released = !files.is_empty() && release_over_probe(&left);
        Ok(crate::drag::Probed { files, released })
    })();
    unsafe {
        let _ = RevokeDragDrop(hwnd);
        let _ = DestroyWindow(hwnd);
    }
    pump();
    let probed = result?;
    if !probed.files.is_empty() {
        info!(
            files = probed.files.len(),
            released = probed.released,
            "files dragged on this desktop: the drag goes to the viewer"
        );
    } else {
        debug!("nothing dragged here (or not files)");
    }
    Ok(probed)
}

/// Lets go of the left button, if still held, over the probe (registered and
/// under the pointer, refusing the drop): the drag's loop then leaves it
/// without a drop, whatever window has the keyboard. Waits for the drag to
/// leave (`left`), at most [`RELEASE_WAIT`]. Whether the button was let go.
fn release_over_probe(left: &AtomicBool) -> bool {
    // SAFETY: a plain state query.
    if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 == 0 {
        debug!("the button was already released: nothing to let go");
        return false;
    }
    left.store(false, Ordering::SeqCst);
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: MOUSEEVENTF_LEFTUP, ..Default::default() } },
    };
    // SAFETY: one mouse input.
    unsafe {
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
    let at = Instant::now();
    while at.elapsed() < RELEASE_WAIT && !left.load(Ordering::SeqCst) {
        pump();
        std::thread::sleep(Duration::from_millis(5));
    }
    let ended = left.load(Ordering::SeqCst);
    info!(
        ended,
        ms = at.elapsed().as_millis() as u64,
        "button let go over the probe: the drag here ends without a drop"
    );
    true
}

fn pump() {
    let mut msg = MSG::default();
    // SAFETY: the usual message loop of this thread (OLE's calls come through it).
    unsafe {
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

extern "system" fn probe_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: the default handling of the window's messages.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// The pointer to `(x, y)` in real pixels, as a move of the mouse (the drag's
/// loop sees moves of the input, not of `SetCursorPos` alone).
fn move_pointer(x: i32, y: i32) {
    // SAFETY: plain calls; the input is a mouse move.
    unsafe {
        let (vx, vy) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
        let (vw, vh) =
            (GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2), GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2));
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 {
                mi: MOUSEINPUT {
                    dx: absolute(x - vx, vw),
                    dy: absolute(y - vy, vh),
                    dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                    ..Default::default()
                },
            },
        };
        SendInput(&[input], size_of::<INPUT>() as i32);
    }
}

/// A pixel of the virtual desktop as SendInput's 0..65535.
fn absolute(pixel: i32, extent: i32) -> i32 {
    ((pixel.clamp(0, extent - 1) as i64 * 65535 + (extent as i64 - 1) / 2) / (extent as i64 - 1)) as i32
}

/// The probe's drop target: reads the dragged files when the drag comes over
/// it and never takes the drop.
#[implement(IDropTarget)]
struct ProbeTarget {
    seen: Arc<Mutex<Option<Vec<PathBuf>>>>,
    /// The drag left the window, or ended over it (refused).
    left: Arc<AtomicBool>,
}

impl IDropTarget_Impl for ProbeTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let files = data.ok().map(dropped_files).unwrap_or_default();
        debug!(files = files.len(), "a drag came over the probe");
        *self.seen.lock().expect("seen") = Some(files);
        refuse(effect);
        Ok(())
    }

    fn DragOver(
        &self,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        refuse(effect);
        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        self.left.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn Drop(
        &self,
        _: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        _: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        refuse(effect);
        self.left.store(true, Ordering::SeqCst);
        Ok(())
    }
}

fn refuse(effect: *mut DROPEFFECT) {
    // SAFETY: OLE passes a valid pointer (checked anyway).
    if let Some(effect) = unsafe { effect.as_mut() } {
        *effect = DROPEFFECT_NONE;
    }
}

/// The paths of a `CF_HDROP` (Explorer's drags of files); none without one.
fn dropped_files(data: &IDataObject) -> Vec<PathBuf> {
    let format = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    };
    // SAFETY: the medium is an HGLOBAL holding a DROPFILES, read with
    // DragQueryFileW and released.
    unsafe {
        let Ok(mut medium) = data.GetData(&format) else { return Vec::new() };
        let drop = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(drop, u32::MAX, None);
        let mut files = Vec::with_capacity(count as usize);
        for i in 0..count {
            let len = DragQueryFileW(drop, i, None);
            let mut buf = vec![0u16; len as usize + 1];
            let n = DragQueryFileW(drop, i, Some(&mut buf));
            files.push(PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])));
        }
        ReleaseStgMedium(&mut medium);
        files
    }
}

/// How a drag of the remote files here ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dropped {
    /// Dropped where files are taken (they are being copied there).
    Copied,
    /// Cancelled (Esc), or dropped where nothing is taken.
    Nothing,
}

/// The viewer: drags `files` (the other side's) on this desktop from where the
/// pointer is, until the left button is released. To be called on the thread
/// that has the mouse captured, with the button still held (the window's
/// thread, OLE initialised: winit does it for its own drops); returns when the
/// drag ends. The copy itself goes on afterwards, in Explorer.
pub fn start(files: RemoteFiles) -> Result<Dropped> {
    // SAFETY: a plain state query.
    if unsafe { GetAsyncKeyState(VK_LBUTTON.0 as i32) } as u16 & 0x8000 == 0 {
        bail!("the button was released before the drag could start");
    }
    let entries = files.files.len();
    let marshaled = host()?.run(move || -> Result<Marshaled> {
        let object: IDataObject = DataObject::new(files).into();
        // SAFETY: marshaled for the window's thread, which unmarshals it once.
        let stream = unsafe { CoMarshalInterThreadInterfaceInStream(&IDataObject::IID, &object) }?;
        Ok(Marshaled(stream))
    })??;
    // SAFETY: the stream from the host thread, used here once.
    let object = unsafe { CoGetInterfaceAndReleaseStream::<_, IDataObject>(&marshaled.0) };
    // CoGetInterfaceAndReleaseStream released the stream: dropping it again would
    // free it twice (the viewer crashed a moment later, executing freed memory,
    // LAB → Lenovo 2026-12-21).
    std::mem::forget(marshaled);
    let object = object?;
    let source: IDropSource = Source.into();
    let mut effect = DROPEFFECT_NONE;
    info!(entries, "remote files dragged here");
    // SAFETY: a modal loop on this thread until the drop or the cancel.
    let hr = unsafe { DoDragDrop(&object, &source, DROPEFFECT_COPY, &mut effect) };
    let dropped =
        if hr == DRAGDROP_S_DROP && effect != DROPEFFECT_NONE { Dropped::Copied } else { Dropped::Nothing };
    if hr != DRAGDROP_S_DROP && hr != DRAGDROP_S_CANCEL {
        warn!("drag of the remote files: {hr:?}");
    }
    info!(?dropped, effect = effect.0, "drag of the remote files over");
    Ok(dropped)
}

/// The drag's source: goes on while the left button is held, Esc cancels.
#[implement(IDropSource)]
struct Source;

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// A marshaled interface on its way between two threads.
struct Marshaled(IStream);
// SAFETY: made for exactly that (CoMarshalInterThreadInterfaceInStream) and
// unmarshaled once on the other thread.
unsafe impl Send for Marshaled {}

type Job = Box<dyn FnOnce() + Send>;

/// The thread the dragged data objects live on: a single-threaded apartment with
/// a message loop, for the rest of the process (a drag's copy goes on after the
/// drag; the object stays readable until Explorer lets it go).
struct Host {
    jobs: Mutex<Sender<Job>>,
    thread: u32,
}

fn host() -> Result<&'static Host> {
    static HOST: OnceLock<Result<Host, String>> = OnceLock::new();
    HOST.get_or_init(|| Host::spawn().map_err(|e| format!("{e:#}")))
        .as_ref()
        .map_err(|e| anyhow::anyhow!("{e}"))
}

impl Host {
    fn spawn() -> Result<Self> {
        let (jobs, rx) = channel::<Job>();
        let (ready_tx, ready_rx) = channel();
        std::thread::Builder::new().name("drag-files".into()).spawn(move || {
            // SAFETY: once on this thread, which lives as long as the process.
            if let Err(e) = unsafe { OleInitialize(None) } {
                let _ = ready_tx.send(Err(anyhow::Error::from(e).context("OleInitialize")));
                return;
            }
            let mut msg = MSG::default();
            // The queue exists before anyone posts to it.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
            }
            let _ = ready_tx.send(Ok(unsafe { GetCurrentThreadId() }));
            loop {
                while let Ok(job) = rx.try_recv() {
                    job();
                }
                // SAFETY: the usual message loop; other programs' calls into the
                // objects (also the blocking reads) come through it.
                if unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 <= 0 {
                    break;
                }
                if msg.hwnd.is_invalid() && msg.message == WM_APP {
                    continue;
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })?;
        let thread = ready_rx.recv().context("drag files thread ended")??;
        Ok(Self { jobs: Mutex::new(jobs), thread })
    }

    /// Runs `job` on the host thread and waits for its result.
    fn run<R: Send + 'static>(&self, job: impl FnOnce() -> R + Send + 'static) -> Result<R> {
        let (tx, rx) = channel();
        self.jobs
            .lock()
            .expect("jobs")
            .send(Box::new(move || {
                let _ = tx.send(job());
            }))
            .ok()
            .context("drag files thread ended")?;
        // SAFETY: wakes the host's message loop; it then runs the job.
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_APP, WPARAM(0), LPARAM(0));
        }
        rx.recv_timeout(Duration::from_secs(5)).context("drag files thread did not answer")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_coordinates() {
        assert_eq!(absolute(0, 1920), 0);
        assert_eq!(absolute(1919, 1920), 65535);
        assert_eq!(absolute(5000, 1920), 65535);
        assert_eq!(absolute(-3, 1920), 0);
        assert_eq!(absolute(960, 1920), 32785);
    }

    /// The drop source: on while the button is held, dropped at its release,
    /// cancelled by Esc.
    #[test]
    fn drop_source_follows_the_button() {
        let source: IDropSource = Source.into();
        unsafe {
            assert_eq!(source.QueryContinueDrag(false, MK_LBUTTON), S_OK);
            assert_eq!(source.QueryContinueDrag(false, MODIFIERKEYS_FLAGS(0)), DRAGDROP_S_DROP);
            assert_eq!(source.QueryContinueDrag(true, MK_LBUTTON), DRAGDROP_S_CANCEL);
        }
    }

    /// The host thread runs jobs and hands a data object of the remote files to
    /// another thread through COM, which reads its file list there.
    #[test]
    fn data_object_crosses_threads() {
        use nuvira_proto::v1::ClipboardFile;
        let files = RemoteFiles::new(
            vec![
                ClipboardFile { path: "photos".into(), size: 0, dir: true, modified: 0 },
                ClipboardFile { path: "photos/a.jpg".into(), size: 3, dir: false, modified: 0 },
            ],
            |_, _| tokio::sync::mpsc::channel(1).1,
        );
        let marshaled = host()
            .unwrap()
            .run(move || -> Result<Marshaled> {
                let object: IDataObject = DataObject::new(files).into();
                Ok(Marshaled(unsafe { CoMarshalInterThreadInterfaceInStream(&IDataObject::IID, &object) }?))
            })
            .unwrap()
            .unwrap();
        std::thread::spawn(move || unsafe {
            // The whole wrapper moves here (a closure would otherwise take only its field).
            let marshaled = marshaled;
            OleInitialize(None).unwrap();
            let object = CoGetInterfaceAndReleaseStream::<_, IDataObject>(&marshaled.0);
            std::mem::forget(marshaled);
            let object = object.unwrap();
            let format = FORMATETC {
                cfFormat: windows::Win32::System::DataExchange::RegisterClipboardFormatW(w!(
                    "FileGroupDescriptorW"
                )) as u16,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: TYMED_HGLOBAL.0 as u32,
            };
            let mut medium = object.GetData(&format).unwrap();
            let p = windows::Win32::System::Memory::GlobalLock(medium.u.hGlobal) as *const u32;
            assert_eq!(*p, 2);
            let _ = windows::Win32::System::Memory::GlobalUnlock(medium.u.hGlobal);
            ReleaseStgMedium(&mut medium);
            drop(object);
            OleUninitialize();
        })
        .join()
        .unwrap();
    }
}
