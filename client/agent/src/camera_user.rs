//! Windows, agent running as SYSTEM (the service's): the remote camera is opened
//! by this program started as the person signed in (`--camera-helper`, the
//! pattern of `clip_user`), so that Windows' privacy switch ("let desktop apps
//! access your camera") is respected and the use is listed under the person's
//! name. The helper reads what to open and the viewer's controls on its standard
//! input and writes the answers and the encoded pictures on its standard output
//! (`camera::helper_loop`); the agent relays them to the stream. When the view
//! ends the agent closes the helper's input and the helper ends (it is stopped
//! if it does not within a few seconds); if the agent goes away its pipes close
//! and the helper ends too. The helper inherits only its two pipes.

use std::os::windows::io::FromRawHandle;
use std::sync::mpsc as std_mpsc;
use std::time::Duration;

use nuvira_proto::v1::{CameraAnswer, CameraOpen};
use tokio::sync::mpsc;
use tracing::{debug, warn};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW,
    TerminateProcess, UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::core::{HSTRING, PWSTR};

use crate::camera::{Control, FAILED, Out, PIPE_OPEN, Source, read_out, write_control, write_msg};

/// The capture in a helper started as the person signed in.
pub(crate) struct AsUser;

impl Source for AsUser {
    fn start(&self, open: CameraOpen, controls: std_mpsc::Receiver<Control>) -> mpsc::Receiver<Out> {
        let (tx, rx) = mpsc::channel(4);
        let spawned =
            std::thread::Builder::new().name("camera helper".into()).spawn(move || relay(open, controls, tx));
        if let Err(e) = spawned {
            warn!("camera helper thread not started: {e}");
        }
        rx
    }
}

/// A handle that can travel between threads, closed when dropped.
struct Owned(HANDLE);
unsafe impl Send for Owned {}
impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: a handle this program owns, closed once.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Starts the helper and relays: `controls` to its input, its output to `out`.
fn relay(open: CameraOpen, controls: std_mpsc::Receiver<Control>, out: mpsc::Sender<Out>) {
    let failed = |detail: &str| {
        let error = format!("{FAILED}: {detail}");
        let _ = out.blocking_send(Out::Answer(CameraAnswer { error, ..Default::default() }));
    };
    let token = match crate::files::session_user_token() {
        Ok(Some(token)) => Owned(token),
        _ => return failed("nobody signed in"),
    };
    let Some((process, input, output)) = start_helper(&token) else {
        return failed("the helper did not start");
    };
    drop(token);
    // To the helper: what to open, then the viewer's controls until the view ends.
    let writer = std::thread::Builder::new().name("camera helper input".into()).spawn(move || {
        let (mut input, process) = (input, process);
        if write_msg(&mut input, PIPE_OPEN, &open).is_ok() {
            while let Ok(control) = controls.recv() {
                if write_control(&mut input, control).is_err() {
                    break;
                }
            }
        }
        // Its input closed: the helper ends; stopped if it does not.
        drop(input);
        // SAFETY: the helper's process handle, open until `process` is dropped.
        unsafe {
            if WaitForSingleObject(process.0, Duration::from_secs(3).as_millis() as u32) != WAIT_OBJECT_0 {
                debug!("camera helper stopped");
                let _ = TerminateProcess(process.0, 1);
            }
        }
    });
    // From the helper: its answers and pictures.
    let mut output = output;
    let mut answered = false;
    loop {
        match read_out(&mut output) {
            Ok(Some(next)) => {
                answered |= matches!(next, Out::Answer(_));
                if out.blocking_send(next).is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => {
                warn!("camera helper: {e}");
                break;
            }
        }
    }
    if !answered {
        failed("the helper ended without an answer");
    }
    // The stream learns the view ended; the writer ends with the controls.
    drop(out);
    if let Ok(writer) = writer {
        let _ = writer.join();
    }
}

/// The helper started with the person's `token`: its process, its input and its output.
fn start_helper(token: &Owned) -> Option<(Owned, std::fs::File, std::fs::File)> {
    let exe = std::env::current_exe().ok()?;
    // The command-line agent takes the option directly; the app as "agent ...".
    let args = match exe.file_stem().and_then(|s| s.to_str()) {
        Some("nuvira-agent") => "--camera-helper",
        _ => "agent --camera-helper",
    };
    let mut command: Vec<u16> =
        format!("\"{}\" {args}", exe.display()).encode_utf16().chain(Some(0)).collect();
    let mut desktop: Vec<u16> = "winsta0\\default".encode_utf16().chain(Some(0)).collect();
    // SAFETY: two pipes (the helper's ends inheritable, ours not), the process
    // started with the person's token and environment and only those two
    // handles inherited; every handle closed by its owner.
    unsafe {
        let inherit = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            bInheritHandle: true.into(),
            ..Default::default()
        };
        let (mut in_read, mut in_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut in_read, &mut in_write, Some(&inherit), 0).ok()?;
        let (in_read, in_write) = (Owned(in_read), Owned(in_write));
        let (mut out_read, mut out_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut out_read, &mut out_write, Some(&inherit), 0).ok()?;
        let (out_read, out_write) = (Owned(out_read), Owned(out_write));
        let _ = SetHandleInformation(in_write.0, HANDLE_FLAG_INHERIT.0, Default::default());
        let _ = SetHandleInformation(out_read.0, HANDLE_FLAG_INHERIT.0, Default::default());

        // Only the helper's two ends are inherited (not the agent's log file).
        let handles = [in_read.0, out_write.0];
        let mut list_size = 0usize;
        let _ = InitializeProcThreadAttributeList(None, 1, None, &mut list_size);
        let mut list_buffer = vec![0u8; list_size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buffer.as_mut_ptr().cast());
        InitializeProcThreadAttributeList(Some(list), 1, None, &mut list_size).ok()?;
        let listed = UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(handles.as_ptr().cast()),
            size_of_val(&handles),
            None,
            None,
        );
        if let Err(e) = listed {
            DeleteProcThreadAttributeList(list);
            debug!("camera helper: handle list: {e}");
            return None;
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        startup.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = in_read.0;
        startup.StartupInfo.hStdOutput = out_write.0;
        // No standard error: its logs would go nowhere useful.
        startup.lpAttributeList = list;
        let mut env = std::ptr::null_mut();
        let _ = CreateEnvironmentBlock(&mut env, Some(token.0), false);
        let mut info = PROCESS_INFORMATION::default();
        let started = CreateProcessAsUserW(
            Some(token.0),
            &HSTRING::from(exe.as_os_str()),
            Some(PWSTR(command.as_mut_ptr())),
            None,
            None,
            true,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
            (!env.is_null()).then_some(env as *const _),
            None,
            &startup.StartupInfo,
            &mut info,
        );
        DeleteProcThreadAttributeList(list);
        if !env.is_null() {
            let _ = DestroyEnvironmentBlock(env);
        }
        // The helper's ends are its own now.
        drop((in_read, out_write));
        if let Err(e) = started {
            warn!("camera helper not started: {e}");
            return None;
        }
        let _ = CloseHandle(info.hThread);
        let input = std::fs::File::from_raw_handle(in_write.0.0);
        std::mem::forget(in_write);
        let output = std::fs::File::from_raw_handle(out_read.0.0);
        std::mem::forget(out_read);
        Some((Owned(info.hProcess), input, output))
    }
}
