//! A shell in a pseudo-terminal, for the remote terminal.
//!
//! - Windows: ConPTY (`CreatePseudoConsole`) with Windows PowerShell. As SYSTEM (the
//!   service's agent) the shell is started with the token of the user signed in to
//!   the session, with that user's environment and profile folder: the technician
//!   has the rights of that user, not of the system. Without a user signed in there
//!   is no terminal (`@agent.no_user`).
//! - Linux and macOS: `openpty` with the user's login shell (`$SHELL`, else /bin/sh),
//!   in a session of its own (all of it gets SIGHUP when the terminal closes, and
//!   SIGKILL a moment later). The
//!   sign-in screen's agent (root, nobody signed in) has no terminal (`@agent.no_user`).

use std::io::{Read, Write};

use anyhow::Result;

/// The shell running: write the keys with [`Shell::writer`], read the output
/// from the reader returned by [`spawn`] (it ends when the shell ends).
pub struct Shell {
    pub writer: Box<dyn Write + Send>,
    pub process: std::sync::Arc<Process>,
}

/// Starts the shell with the terminal of `cols` x `rows` characters.
pub fn spawn(cols: u16, rows: u16) -> Result<(Shell, Box<dyn Read + Send>)> {
    // The sign-in screen's agent runs as root (or the greeter's account): no shell
    // there, as on Windows without a user signed in.
    if crate::at_signin_screen() {
        anyhow::bail!("@agent.no_user");
    }
    imp::spawn(cols.max(1), rows.max(1))
}

pub use imp::Process;

#[cfg(windows)]
mod imp {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    use anyhow::{Context, Result};
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
    use windows::Win32::System::Console::{
        COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::Pipes::CreatePipe;
    use windows::Win32::System::Threading::{
        CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
        LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
        WaitForSingleObject,
    };
    use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
    use windows::core::{PCWSTR, PWSTR};

    use super::Shell;

    /// A handle that can travel between threads (the shell's I/O and waiting).
    struct Owned(HANDLE);
    unsafe impl Send for Owned {}
    unsafe impl Sync for Owned {}
    impl Drop for Owned {
        fn drop(&mut self) {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Process {
        handle: Owned,
        /// Closed when the shell ends: only then does the output pipe reach its end.
        console: Mutex<Option<HPCON>>,
    }
    unsafe impl Send for Process {}
    unsafe impl Sync for Process {}

    impl Process {
        pub fn resize(&self, cols: u16, rows: u16) {
            if let Some(console) = *self.console.lock().expect("console") {
                let size = COORD { X: cols.max(1) as i16, Y: rows.max(1) as i16 };
                let _ = unsafe { ResizePseudoConsole(console, size) };
            }
        }

        /// Waits for the end of the shell and returns its exit code.
        pub fn wait(&self) -> i32 {
            let mut code = 1u32;
            unsafe {
                if WaitForSingleObject(self.handle.0, INFINITE) == WAIT_OBJECT_0 {
                    let _ = GetExitCodeProcess(self.handle.0, &mut code);
                }
            }
            self.close_console();
            code as i32
        }

        pub fn kill(&self) {
            let _ = unsafe { TerminateProcess(self.handle.0, 1) };
            self.close_console();
        }

        fn close_console(&self) {
            if let Some(console) = self.console.lock().expect("console").take() {
                unsafe { ClosePseudoConsole(console) };
            }
        }
    }

    struct PipeReader(Owned);
    impl Read for PipeReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let mut read = 0u32;
            match unsafe { ReadFile(self.0.0, Some(buf), Some(&mut read), None) } {
                Ok(()) => Ok(read as usize),
                // The other end closed (the console was closed): the end of the output.
                Err(_) => Ok(0),
            }
        }
    }

    struct PipeWriter(Owned);
    impl Write for PipeWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut written = 0u32;
            unsafe { WriteFile(self.0.0, Some(buf), Some(&mut written), None) }
                .map_err(std::io::Error::other)?;
            Ok(written as usize)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub fn spawn(cols: u16, rows: u16) -> Result<(Shell, Box<dyn Read + Send>)> {
        let token = crate::files::session_user_token()?.map(Owned);
        let (mut input_read, mut input_write) = (HANDLE::default(), HANDLE::default());
        let (mut output_read, mut output_write) = (HANDLE::default(), HANDLE::default());
        unsafe {
            CreatePipe(&mut input_read, &mut input_write, None, 0).context("input pipe")?;
            CreatePipe(&mut output_read, &mut output_write, None, 0).context("output pipe")?;
        }
        let (input_read, input_write) = (Owned(input_read), Owned(input_write));
        let (output_read, output_write) = (Owned(output_read), Owned(output_write));
        let size = COORD { X: cols as i16, Y: rows as i16 };
        let console = unsafe { CreatePseudoConsole(size, input_read.0, output_write.0, 0) }
            .context("pseudo console")?;
        // The console keeps its own copies.
        drop((input_read, output_write));

        let started = start_shell(console, token.as_ref().map(|t| t.0));
        let handle = match started {
            Ok(handle) => handle,
            Err(e) => {
                unsafe { ClosePseudoConsole(console) };
                return Err(e);
            }
        };
        let process = Arc::new(Process { handle, console: Mutex::new(Some(console)) });
        let shell = Shell { writer: Box::new(PipeWriter(input_write)), process };
        Ok((shell, Box::new(PipeReader(output_read))))
    }

    /// Windows PowerShell, which every Windows has, in the user's profile folder.
    fn start_shell(console: HPCON, token: Option<HANDLE>) -> Result<Owned> {
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let mut command: Vec<u16> =
            format!(r#""{system_root}\System32\WindowsPowerShell\v1.0\powershell.exe" -NoLogo"#)
                .encode_utf16()
                .chain(Some(0))
                .collect();

        let mut list_size = 0usize;
        let _ = unsafe { InitializeProcThreadAttributeList(None, 1, None, &mut list_size) };
        let mut list_buffer = vec![0u8; list_size];
        let list = LPPROC_THREAD_ATTRIBUTE_LIST(list_buffer.as_mut_ptr().cast());
        unsafe {
            InitializeProcThreadAttributeList(Some(list), 1, None, &mut list_size)
                .context("attribute list")?;
            UpdateProcThreadAttribute(
                list,
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                Some(console.0 as *const std::ffi::c_void),
                size_of::<HPCON>(),
                None,
                None,
            )
            .context("pseudo console attribute")?;
        }
        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        // Empty standard handles: otherwise, when the agent's own output goes to a file
        // (service, tests), the shell writes there instead of to the pseudo console.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.lpAttributeList = list;
        let mut info = PROCESS_INFORMATION::default();

        let result = match token {
            Some(token) => {
                let mut environment = std::ptr::null_mut();
                unsafe { CreateEnvironmentBlock(&mut environment, Some(token), false) }
                    .context("user environment")?;
                let mut profile = [0u16; 512];
                let mut len = profile.len() as u32;
                let dir = match unsafe {
                    GetUserProfileDirectoryW(token, Some(PWSTR(profile.as_mut_ptr())), &mut len)
                } {
                    Ok(()) => PCWSTR(profile.as_ptr()),
                    Err(_) => PCWSTR::null(),
                };
                let created = unsafe {
                    CreateProcessAsUserW(
                        Some(token),
                        PCWSTR::null(),
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        false,
                        EXTENDED_STARTUPINFO_PRESENT | CREATE_UNICODE_ENVIRONMENT,
                        Some(environment),
                        dir,
                        &startup.StartupInfo,
                        &mut info,
                    )
                };
                let _ = unsafe { DestroyEnvironmentBlock(environment) };
                created
            }
            None => {
                let home: Vec<u16> = std::env::var_os("USERPROFILE")
                    .map(|h| {
                        use std::os::windows::ffi::OsStrExt;
                        h.encode_wide().chain(Some(0)).collect()
                    })
                    .unwrap_or_default();
                let dir = if home.is_empty() { PCWSTR::null() } else { PCWSTR(home.as_ptr()) };
                unsafe {
                    CreateProcessW(
                        PCWSTR::null(),
                        Some(PWSTR(command.as_mut_ptr())),
                        None,
                        None,
                        false,
                        EXTENDED_STARTUPINFO_PRESENT,
                        None,
                        dir,
                        &startup.StartupInfo,
                        &mut info,
                    )
                }
            }
        };
        unsafe { DeleteProcThreadAttributeList(list) };
        result.context("starting PowerShell")?;
        let _ = unsafe { CloseHandle(info.hThread) };
        Ok(Owned(info.hProcess))
    }
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};

    use super::Shell;

    pub struct Process {
        pid: libc::pid_t,
        master: OwnedFd,
    }

    impl Process {
        pub fn resize(&self, cols: u16, rows: u16) {
            let size = winsize(cols, rows);
            unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) };
        }

        /// Waits for the end of the shell and returns its exit code.
        pub fn wait(&self) -> i32 {
            let mut status = 0;
            loop {
                let r = unsafe { libc::waitpid(self.pid, &mut status, 0) };
                if r == self.pid {
                    break;
                }
                if r < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
                    return 1;
                }
            }
            if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 128 + libc::WTERMSIG(status) }
        }

        /// The whole session of the shell (it is the leader): what it started too,
        /// also the background jobs, which have process groups of their own. They get
        /// [`GRACE`] to end by themselves; the caller does not wait for it.
        pub fn kill(&self) {
            let session = self.pid;
            if !signal_session(session, libc::SIGHUP) {
                return;
            }
            // A stopped job (Ctrl+Z) gets the SIGHUP only once it runs again.
            signal_session(session, libc::SIGCONT);
            let ended = std::thread::Builder::new().name("terminal-end".into()).spawn(move || {
                let start = Instant::now();
                while start.elapsed() < GRACE {
                    std::thread::sleep(Duration::from_millis(50));
                    if session_members(session).is_empty() {
                        return;
                    }
                }
                // More than once: a process may start another between the look and the signal.
                for _ in 0..5 {
                    if !signal_session(session, libc::SIGKILL) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
            if ended.is_err() {
                signal_session(session, libc::SIGKILL);
            }
        }
    }

    /// What the programs of a closed terminal have to end by themselves.
    const GRACE: Duration = Duration::from_secs(1);

    /// Sends `signal` to the processes of `session`; false when there are none.
    fn signal_session(session: libc::pid_t, signal: libc::c_int) -> bool {
        let members = session_members(session);
        for &pid in &members {
            // SAFETY: a process seen just now; at worst it is already gone.
            unsafe { libc::kill(pid, signal) };
        }
        !members.is_empty()
    }

    /// The processes of `session`. Its number is not given to another process while
    /// one of them is left, so it stays the shell's also after the shell has ended.
    fn session_members(session: libc::pid_t) -> Vec<libc::pid_t> {
        // SAFETY: getsid only reads.
        let of_session = |&pid: &libc::pid_t| pid > 0 && unsafe { libc::getsid(pid) } == session;
        processes().into_iter().filter(of_session).filter(|&pid| !ended(pid)).collect()
    }

    /// Ended, only not yet collected by its parent: in a container whose first
    /// process collects nobody it stays like that.
    #[cfg(not(target_os = "macos"))]
    fn ended(pid: libc::pid_t) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return true };
        // The state follows the name, which can hold anything, in parentheses.
        stat.rsplit_once(')').is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X']))
    }

    /// `getsid` does not answer for them there.
    #[cfg(target_os = "macos")]
    fn ended(_: libc::pid_t) -> bool {
        false
    }

    #[cfg(target_os = "macos")]
    fn processes() -> Vec<libc::pid_t> {
        // SAFETY: a null buffer asks for the number of processes.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        // Room for the processes started in between.
        let mut pids = vec![0 as libc::pid_t; count.max(0) as usize + 64];
        let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
        // SAFETY: the buffer holds `size` bytes.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
        pids.truncate(count.max(0) as usize);
        pids
    }

    #[cfg(not(target_os = "macos"))]
    fn processes() -> Vec<libc::pid_t> {
        let Ok(entries) = std::fs::read_dir("/proc") else { return Vec::new() };
        entries.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()
    }

    fn winsize(cols: u16, rows: u16) -> libc::winsize {
        libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 }
    }

    pub fn spawn(cols: u16, rows: u16) -> Result<(Shell, Box<dyn Read + Send>)> {
        let (mut master, mut slave) = (0, 0);
        let mut size = winsize(cols, rows);
        // macOS declares the size `*mut winsize`, Linux `*const`: a raw `*mut` fits both.
        let size_ptr = std::ptr::addr_of_mut!(size);
        if unsafe {
            libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), size_ptr)
        } != 0
        {
            return Err(std::io::Error::last_os_error()).context("openpty");
        }
        let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        let home = std::env::var_os("HOME").unwrap_or_else(|| "/".into());
        let mut command = Command::new(&shell);
        // A login shell, as on a new terminal: its profile is read.
        command
            .arg("-l")
            .current_dir(&home)
            .env("TERM", "xterm-256color")
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        unsafe {
            command.pre_exec(|| {
                // A session of its own with the terminal as the controlling one.
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn().with_context(|| format!("starting {shell}"))?;
        // Dropping `command` closed our copies of the terminal side.
        drop(command);
        let reader = File::from(master.try_clone()?);
        let writer = File::from(master.try_clone()?);
        let process = Arc::new(Process { pid: child.id() as libc::pid_t, master });
        Ok((Shell { writer: Box::new(writer), process }, Box::new(EioIsEnd(reader))))
    }

    /// On Linux reading the master side gives EIO once the shell has ended.
    struct EioIsEnd(File);
    impl Read for EioIsEnd {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            match self.0.read(buf) {
                Err(e) if e.raw_os_error() == Some(libc::EIO) => Ok(0),
                other => other,
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{BufRead, BufReader, Write};

        /// Closing the terminal ends the background jobs too: one in a process group
        /// of its own, one that ignores SIGHUP (`nohup`).
        #[test]
        fn background_jobs_end_with_the_terminal() {
            let (mut shell, output) = spawn(80, 24).unwrap();
            // `set -m`: job control, as in a person's shell, whatever `$SHELL` is.
            let line = "/bin/sh -c 'set -m; sleep 300 & a=$!; (trap \"\" HUP; exec sleep 300) & \
                        echo \"jobs=$a,$!;\"; wait'\n";
            shell.writer.write_all(line.as_bytes()).unwrap();
            let (found, jobs) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(output).split(b'\n').map_while(Result::ok) {
                    let line = String::from_utf8_lossy(&line).into_owned();
                    // The echo of the command line has `$a` there, not a number.
                    let pids: Option<Vec<libc::pid_t>> = line
                        .split_once("jobs=")
                        .and_then(|(_, rest)| rest.split_once(';'))
                        .and_then(|(pids, _)| pids.split(',').map(|p| p.parse().ok()).collect());
                    if let Some(pids) = pids {
                        let _ = found.send(pids);
                    }
                }
            });
            let jobs = jobs.recv_timeout(Duration::from_secs(20)).expect("the jobs' numbers");
            let session = shell.process.pid;
            let members = session_members(session);
            assert!(jobs.len() == 2 && jobs.iter().all(|pid| members.contains(pid)), "{jobs:?} {members:?}");

            let process = shell.process.clone();
            let waited = std::thread::spawn(move || process.wait());
            let start = Instant::now();
            shell.process.kill();
            assert!(start.elapsed() < GRACE, "the caller does not wait");
            waited.join().unwrap();
            while !session_members(session).is_empty() && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(session_members(session), Vec::<libc::pid_t>::new());
        }
    }
}
