# NuviraHub — Phase 3: system service (unattended)

[← Index](README.md)

## Why

An agent started by the user cannot see Windows' **secure desktop**: administrator prompts (UAC), the lock screen, Ctrl+Alt+Del. During the test of 2026-10-27 the FileZilla update froze the image until someone answered at the PC. The service solves this and allows access to a PC with nobody in front of it.

Without installing anything, the person at the PC can give a technician the same for one session: [Continue as administrator](58-continue-as-administrator.md).

## How it works (Windows)

- The service is `nuvira.exe service run`: the app contains agent, viewer and service (one program to download, copy and sign). It runs as **LocalSystem** with automatic start, in session 0, which has no screen. `nuvira-service.exe` and `nuvira-agent.exe` are still built for development and tests.
- Every half second it reads the console session (`WTSGetActiveConsoleSessionId`) and keeps the agent (`nuvira.exe agent --ipc ...`) running in that session:
  - the agent starts with a copy of the service's SYSTEM token moved into the session (`SetTokenInformation(TokenSessionId)` + `CreateProcessAsUserW`, desktop `winsta0\default`);
  - at every session change (disconnection, user switch) the agent is closed and restarted in the new one;
  - if the agent exits by itself it is restarted, with a growing delay up to 30 s if it keeps failing right away;
  - the agent runs in a job object with `KILL_ON_JOB_CLOSE`: if the service dies, Windows closes the agent too (no orphan copies with the same ID). One job for each agent started: a job belongs to the session of the first process put in it. Up to 0.21.1 there was one job for the service's whole life, so after the first session change (user switch, sign-out and sign-in again, Remote Desktop) every start failed with `AssignProcessToJobObject: access denied` and the computer stayed unreachable until the service was restarted (found 2026-11-10 on PC-LABORATORIO).
- **Secure desktop**: the capture and input threads follow the desktop that receives input (`OpenInputDesktop` + `SetThreadDesktop`, in `nuvira-capture/src/desktop.rs`). When DXGI duplication stops because of a desktop switch, it is recreated on the new one. Input goes through a dedicated thread that checks the desktop before every event. Only a SYSTEM process can open `Winlogon`: as a user the switch fails and capture resumes when the normal desktop comes back.
- As SYSTEM, input also reaches windows opened as administrator (no UIPI block).
- **Nobody signed in: the screen only (since 0.99.17).** When the console session has no user (`WTSQueryUserToken` answers `ERROR_NO_TOKEN`: the sign-in screen after a restart or a sign-out, or after the person's session was disconnected) the agent is the sign-in screen's agent, as on Linux and macOS since 0.99.16 ([06](06-security.md)): files (sending, receiving, the file manager, files through the clipboard), the terminal and switch sides are not offered to the viewer and are refused (`@agent.no_user`). Before, they were offered and then failed with "nobody signed in". Tunnels and the system tools stay as with someone signed in (they run as SYSTEM anyway). The agent checks every 2 s: when someone signs in to that same session (a first sign-in at the console) it closes its sessions with `@agent.signin_left`, so the viewers connect again by themselves ([11](11-protocol.md)), and ends with code 75; the service starts it again at once, for the person, with their terminal and files. Tried on 2026-12-15 on PC-LABORATORIO (Windows 10, session disconnected) and on a Windows 11 laptop (signed out): terminal, files and switch sides not offered; at the sign-in the agent restarted within 14 ms and the viewer was back on the desktop in about 9 s, with the terminal as the person.
- **Sign-out and user switch from the viewer (2026-12-17).** Up to 0.99.17 a sign-out (Start, account, Sign out; Ctrl+Alt+Del, Sign out) killed the person's agent without a word (Windows ends every process of the session, the SYSTEM agent too, with `DBG_TERMINATE_PROCESS`): the picture froze for 10 s and the viewer took the network-loss path, which ends with "connection lost" when the session went on the local network without the server (no reconnection token there) or when it was let in with the temporary password and a confirmation (the sign-in screen's agent refuses the old temporary password). A user switch did the same, because the service ended the agent with `TerminateProcess`. Now the agent of a person's session keeps a hidden window (`client/agent/src/signout.rs`): at `WM_ENDSESSION` with `ENDSESSION_LOGOFF` it closes its sessions with `@agent.agent_restarting` and writes the reconnection record for the next agent (`%ProgramData%\nuvira\resume-handover.json`, [55](55-reconnection.md)); the service asks its agent to leave the same way (event `Global\nuvira-leave-<pid>`, 2.5 s, then `TerminateProcess`) when the console session changes or the service stops, and after a sign-out it waits for the next session (up to 60 s after exit code 76 or `DBG_TERMINATE_PROCESS`: a logoff took up to 28 s on PC-LABORATORIO) instead of starting an agent in the dying session. **No gap when the console moves to a session that is already there** (user switch, a sign-in at the sign-in screen): the service starts the next agent first, sets `Global\nuvira-successor-<pid>` (the previous agent stops registering again on the server, its viewers stay connected), and waits up to 15 s for `Global\nuvira-ready-<pid>`, which the next agent sets once it is registered on the server; only then it asks the previous agent to leave. The viewer, told `@agent.agent_restarting` or `@agent.signin_left`, keeps the last frame with a short note in the toolbar and connects again after 300 ms, to an agent that is already there. While the console has no session during a switch (up to 5 s) the agent keeps running. When the sign-in screen's session goes away (switch back to a person already signed in) Windows ends it about 0.7 s later, so the next agent is started only then. A sign-in at the sign-in screen: the sign-in screen's agent waits 30 s for the service to take over before its own exit 75 (fallback for an older service). Measured on 2026-12-17 on PC-LABORATORIO (Windows 10 22H2, standard account, NAS dev server, viewer on VM .41), picture gap in the viewer: through the server, user switch 0.71-0.75 s (6 runs, permanent and temporary password), sign-in at the sign-in screen 0.76-1.4 s (6 runs), switch back to the desktop 4.8 s (6 runs), sign-out 5.9-11.9 s (5 of 6 runs, one 28 s: the time is Windows' logoff); direct on the local network without the server, user switch 4.6-5.6 s and back 10.6 s, sign-out 9.6-15.6 s and sign-in 4.6-5.6 s (3 runs each: most of it is the viewer trying the unreachable server, 4 s per attempt, before the local search). 0.99.17 for comparison: sign-out 11.7-13.2 s through the server after the 10 s freeze, never on the local network ("connection lost", 3/3). Windows does not wait for the window: holding `WM_ENDSESSION` does not delay the end (tried: the agent was ended 0.4 s after the message, so exit code 76 is seen only if the agent wins that race). One agent across the Winlogon → Default desktop switch (no new agent at a sign-in) was considered and not done: the capabilities in `Hello` (files, terminal, switch sides, clipboard files, print) are fixed at the session start, so an older viewer would never get them after the sign-in, and the parts bound to the person (app IPC, sign-out watch, printer, clipboard as the person) are set at the agent's start; the sign-in screen's agent keeps offering only screen, keyboard and mouse. Not tried: Windows 11, an administrator's sign-out (the owner's session had open work; the same code: the agent runs as SYSTEM whatever the account), a restart of the computer, the owner's account (PIN only), Win+L then "other user", a session through the relay only or WebSocket.
- **Domain accounts: three fixes (2026-12-18, after the tests on the domain VM W11-NUVIRATEST).** (1) Switching back into a session already open froze the picture for 10 s in 2 of 6 runs through the server (and once domain → local): the service sees the console change only at its next look (every 0.5 s, after the moment with no console session) and then asks the sign-in screen's agent to leave, while Windows ends that session's processes less than a second after the switch; the agent had logged "session ended: the agent ends" (the close called) but not "session ended" (after its endpoint went idle): it was ended before the close went out, also because the close waits for the runtime's thread while the session is being taken down. Now the sign-in screen's agent registers its hidden window for session notifications (`WTSRegisterSessionNotification`) and leaves by itself on `WTS_CONSOLE_DISCONNECT` of its own session (`@agent.signin_left`, exit code 77, `signout.rs`); the service then starts the agent in the session that has the console at once, not again in the one that is ending (5 s, `SIGNIN_GONE_WAIT` in `scm.rs`); and every close of an agent that leaves gets 150 ms to go out before the session is taken down (`CLOSE_FLUSH`, `ending::close_and_flush`; unit test with the agent's thread held right after the close). (2) A restart from inside Windows: the viewers are first sent `RestartState { ok: true, reconnect }`, so they wait up to 10 minutes as after a restart they asked for, instead of 2 ([27](27-remote-restart.md)). (3) After a sign-in at the sign-in screen (autologon) the person's agent could not create `\\.\pipe\nuvira-agent-<session>` ("Access is denied", every 2 s) while the sign-in screen's agent of the same session still had it, and the person's app found the sign-in screen's agent there; this did not delay the readiness (the pipe is served on its own task; ready means registered on the server). Now the sign-in screen's agent gives the pipe up as soon as the service says the next agent is starting (`Global\nuvira-successor-<pid>`), and the next agent tries again every 0.5 s. The one `ready=false waited_ms=15008` of the tests was the next agent unable to register while the NAS server was stopped: the service waited its 15 s (`TAKE_OVER_WAIT`) and let the previous agent go, as designed. Not tried on hardware yet: all three.
- **Restart, administrator, PIN, Win+L, relay and WebSocket (2026-12-18).** A restart or a shut-down used to end the agent silently as well (Windows sends `WM_ENDSESSION` without `ENDSESSION_LOGOFF`): the viewer froze for 10 s, showed "connection lost" and came back by itself only after the boot. Now the same hidden window closes the sessions with `@agent.agent_restarting` (on the sign-in screen the service, stopping, asks its agent to leave first: `@agent.signin_left`, the same wait), so the viewer waits with its note and connects again once the computer is back; nothing is handed over across the restart (`SHUTTING_DOWN`): the viewer is let in again by its password, so a session let in with the temporary password and a confirmation needs a new confirmation after a restart. Measured on PC-LABORATORIO (Windows 10 22H2; administrator account with a Windows Hello PIN only, standard account nuvtest with a password; NAS dev server; viewer on VM .41; every key at the sign-in screen sent only after UI Automation found the account's tile and field and checked the focus), picture gap in the viewer: the administrator signing out: through the server 6.8-11.9 s, relay only 6.8-12.0 s, WebSocket 6.7-7.4 s, local network without the server 10.6-14.6 s (3 each; 0.99.17: 14-15 s with "connection lost" through the server, the window closed with "connection lost" on the local network, 3/3); signing in with the PIN at the sign-in screen (new session): server 0.73-0.77 s, relay 0.73-0.77 s, WebSocket 0.63-0.70 s, local network 4.6-5.6 s (0.99.17: about 5 s through the server, 6.3-6.4 s on the local network); user switch (Ctrl+Alt+Del, Switch user) between the two accounts: 0.61-0.76 s through the server, relay and WebSocket, 4.6-7.6 s on the local network; signing in to a session that already exists 3.8-5.8 s (server, relay, WebSocket), 9.6-14.6 s (local network); locking (Ctrl+Alt+Del, Lock: injected Win+L is ignored by Windows) and then signing in another person from the lock screen: 0.73-0.82 s (6; 0.99.17: about 12 s with "connection lost"); lock and unlock of the same person: no interruption (3); a restart with the viewer connected: back on the sign-in screen without "connection lost" after 45-56 s (4 with the desktop shown, 1 from the sign-in screen, 1 with a 0.99.17 viewer; the boot takes about 45 s); after a restart, connecting and signing in: 0.75 s through the server (3), 4.6-5.6 s on the local network (3) (0.99.17: 5.0-7.2 s and 6.4 s). Seen once and not ours: a 10 s stall of both sides while unlocking was the test VM pausing (`clocksource: Long readout interval` 9.3 s in its kernel log). Not tried: Windows 11, a domain account, a smart card or fingerprint, a shut-down without the restart (the same message, so the same path; the viewer then gives up after its 2 minutes).

## Files

| Path | Content | Access |
|---|---|---|
| `%ProgramFiles%\nuvira\` | `nuvira.exe` | writable by administrators only (the service must not run files a user can replace) |
| `%ProgramData%\nuvira\service.json` | server, permanent password, transport | SYSTEM and administrators only |
| `%ProgramData%\nuvira\device.key` | device key, protected with SYSTEM's DPAPI ([36](36-device-key.md)): the ID stays the same even after reinstalling | same |
| `%ProgramData%\nuvira\online` | "ID password" written by the agent once registered | same |
| `%ProgramData%\nuvira\service.log`, `agent.log` | logs (rotated at 5 and 10 MB) | same |

The installation uses the data folder it finds only if it belongs to SYSTEM or the administrators and is not a link (`client/service/src/datadir.rs`): then everything in it stays (ID, password, settings) and only its permissions are set again. Anything else with that name is moved aside to `%ProgramData%\nuvira.untrusted-<seconds>` (nothing is deleted), with a line in the installation's output, and the installation starts from a new folder, with a new ID. Some antivirus programs (ESET) refuse to rename anything directly in ProgramData: there the folder is taken where it is, what it holds goes into `untrusted-<seconds>` inside it, and a link is removed (what it points to is not touched). If a program has a file in it open, the installation stops, leaves everything as it was and says so. A link found inside the folder is removed and never followed. An automatic update runs from the folder, so it does not move it: it makes the administrators the owners where it is, keeping the ID, and refuses only a link (install NuviraHub again).

The password is passed to the agent in the `NUVIRA_PASSWORD` variable, not on the command line, and is never written to the logs.

## Usage

From an administrator command prompt:

```text
nuvira service install --server nuvira.example.com [--password ...] [--server-key ...]
nuvira service status
nuvira service uninstall
```

`install` copies `nuvira.exe` into Program Files (whatever the file it runs from is called; from `nuvira-service.exe` it takes the `nuvira.exe` next to it; an earlier installation is updated: service command changed, old programs removed), protects the data folder, registers the service (automatic restart if it fails), adds the "NuviraHub agent" firewall rule and prints ID and password. Run again on an existing service it updates it; without `--password` it keeps the one already set. `uninstall` leaves programs and data, so reinstalling keeps the same ID.

## Test of 2026-10-27

Service installed on PC-LABORATORIO, viewer on the NUC:

- the agent runs as `NT AUTHORITY\SYSTEM` in the console session;
- registration on the server 4 s after the service starts;
- UAC prompt opened during the session: capture switches to the `Winlogon` desktop immediately and the viewer shows the "Do you want to allow this app..." window. Once the prompt is closed, it goes back to `Default` within a few milliseconds, without interrupting the session;
- median latency 24 ms in a LAN;
- lock screen: with the session open from the NUC, LABORATORIO was locked; the lock screen appeared in the viewer and the user unlocked it remotely with the PIN. Capture and input moved to `Winlogon` and back to `Default` after unlocking;
- restart: LABORATORIO restarted at 08:11:18, service started at 08:11:33, agent registered at 08:11:39 with no user logged in. From the NUC the sign-in screen is visible; the user entered the PIN remotely and the session continued on the desktop (signing in does not change the console session);
- shutdown: Windows closes the sessions (and the agent, code `0x40010004`) before stopping services. The service treated this as a crash and scheduled a restart; now it recognises it and restarts silently only if the session continues.

## Ctrl+Alt+Del

Ctrl+Alt+Del cannot be sent as keys: the viewer's own system always intercepts it. The viewer uses **Ctrl+Alt+End** (as in Remote Desktop) and the toolbar button ([15-toolbar.md](15-toolbar.md)).

- The viewer sends `InputEvent.secure_attention` (`session.proto`).
- Windows runs `SendSAS` only when a **service** calls it (the agent, even though it is SYSTEM, is silently ignored) and when the `SoftwareSASGeneration` policy (`HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System`) allows it for services. `install` adds the value 1 without removing those already present.
- The agent signals the `Global\nuvira-sas` event, created by the service: with the default security of an object created by SYSTEM, only SYSTEM can signal it. The service runs `SendSAS(FALSE)`.
- Without the service (agent started by the app) Ctrl+Alt+Del is not available and the agent writes so in the log.

Test of 2026-10-27: from the NUC, Ctrl+Alt+End brings up the security screen on LABORATORIO in about 240 ms; Esc goes back to the desktop.

## App and service on the same PC

With the service installed the app does not start its own agent: it shows the ID and password of the service's agent and handles its confirmation requests.

**Two passwords:**

| Password | Who sees it | Confirmation by the person at the PC |
|---|---|---|
| Permanent (`install --password`, in `service.json`) | only the administrator who installs | no: unattended access |
| Temporary (generated by the agent, "New" in the app) | the person using the PC, in the app | yes, within 30 s; with no app open the request is refused immediately |

Confirmation comes **after** the password check: the person at the PC is not bothered by someone who gets the password wrong, and the agent knows which of the two was used. While the person is asked, the agent also watches the viewer's control stream: when the technician cancels (or the viewer's window closes, or its connection breaks) the question closes at once on the PC, the request ends as `cancelled` in the session report, and a "yes" given afterwards starts nothing (since 2026-12-21; before, the question stayed on screen until its 30 s timeout). This also applies to the app without the service (temporary password only, always with confirmation). The command-line agent without `--ipc` asks for no confirmation, because there is nobody to ask.

**Local channel** (`client/agent/src/ipc.rs`):

- the service's agent (started with `--ipc`) creates the named pipe `\\.\pipe\nuvira-agent-<Windows session>`, accessible to SYSTEM, administrators and the person signed in to that session (`pipe_sddl`; every interactive user while nobody is signed in there); it accepts only apps from its own session (`GetNamedPipeClientSessionId`);
- the app accepts only a pipe of its own session (`GetNamedPipeServerSessionId`) made by SYSTEM (the owner of the pipe), and a process it can examine only if it is the installed program running as SYSTEM (`check_server`);
- the first instance is created only if the name is free (`FILE_FLAG_FIRST_PIPE_INSTANCE`); then the agent always prepares the next instance before using the connected one, so the name stays its own even when the app disconnects;
- one JSON line per message: to the app `{"type":"info","server":...}` and `{"type":"event","event":{...}}` (the `AgentEvent`s), to the agent the `AgentCommand`s (`respond`, `end_session`, `new_password`, and the clipboard, chat and file commands);
- one app at a time; as soon as it connects it receives the current state (registration, password, session and pending request);
- the app recognises the service through the service manager (readable by a normal user too) and, if its agent does not answer (start-up, user switch, update), retries every 2 s.

Tests of 2026-10-27 on PC-LABORATORIO, viewer from the NUC:

- the app shows the service's ID, "Temporary password" and the note about unattended access;
- permanent password: access with no request;
- temporary password: the request appears in the app, "Accept" starts the session;
- temporary password with the app closed: refused immediately, the viewer shows "connection not accepted on the device";
- the app reconnects after an agent update and after two closes in a row. The first version did not recreate the pipe after the app closed ("Access denied" with `FIRST_PIPE_INSTANCE`): fixed by preparing the next instance in advance.

## The display stays on during a session (Windows)

A monitor that power saving has switched off is a problem for an unattended
session: DXGI Desktop Duplication delivers a frame only when DWM composes and
presents one, and with the display off some machines compose nothing at all.
On PC-LABORATORIO (Windows 10, a desktop monitor) the duplication gives not a
single frame while the monitor is off (while a GDI `BitBlt` still reads the
windows); a session there started black and the viewer, which only starts after
the first frame, also never began file transfers, until a technician happened to
move the mouse and woke the monitor. PC-LENOVO-ALE (Windows 11, laptop panel)
keeps giving a frame per change. This matches macOS, where the lock screen's
display-off hid the picture until `DisplayAwake` kept it on (see
[33-macos.md](33-macos.md), "Locked screen").

So while a session's capture is open (`client/capture/src/awake.rs`,
`DisplayAwake`, wrapped around the capturer by `client/agent/src/display_awake.rs`):

- a **power request** is held — `PowerCreateRequest` +
  `PowerSetRequest(PowerRequestDisplayRequired)` and `PowerRequestSystemRequired`,
  named "NuviraHub remote session" (shown by `powercfg /requests`), released when
  the session ends and by Windows if the process exits, so a crash cannot leave
  it set. It keeps the power plan from turning the display off while it is held;
  both requests together, as the documentation asks. It does not stop a sleep the
  person starts (lid, power button) nor the screen saver, and it does not turn a
  display that is **already** off back on;
- so a display that is off anyway is **woken** with a one-pixel pointer move and
  back through the agent's own injector (`nuvira_input::wake_display`, tagged so
  privacy mode lets it through, on the input desktop so it also reaches the lock
  screen and UAC): when no picture has come for about a quarter of a second, and
  again whenever Windows reports the display went off (the lock screen turns it
  off after its own "console lock display off timeout", 60 s by default). The
  wake is repeated at most every 3 s for a few tries, then every 30 s. The net
  movement is zero, so the pointer does not jump.

Not done in a Remote Desktop session (`GetSystemMetrics(SM_REMOTESESSION)`): it
has no physical monitor to wake and the request would be pointless.

The person at the controlled computer therefore sees their monitor stay on (or
come back on) for the length of the session: the visible change the user chose on
2026-11-18, parity with macOS. Privacy mode still works — it is a black topmost
window excluded from the capture, not a powered-off monitor — so with privacy on
the person sees black on the lit monitor, and the tagged wake move is not dropped
by its input hook.

## Remote Desktop sessions

When a user connects to the PC with Remote Desktop their session leaves the console, which is left on the sign-in screen. The service follows the console when someone is signed in there, otherwise the first Remote Desktop session in use with a user (`choose_session` in `launch.rs`, unit-tested); the agent is restarted when the choice changes, as for a user switch. Where DXGI Desktop Duplication is not available (some Remote Desktop sessions, virtual machines) capture falls back to GDI (`client/capture/src/gdi.rs`): a copy of the screen every 33 ms, reported only when it changed; `NUVIRA_CAPTURE=gdi` forces it. On the NUC, forced: 1920x1080, ~14 fps, 17 ms.

Test of 2026-10-27 with a real Remote Desktop session (NUC → PC-LABORATORIO, Microsoft account): the service moved the agent into the Remote Desktop session within a second; there DXGI `DuplicateOutput` is refused (access denied) and the GDI capture took over at the session's 1920x1080; image, mouse and keyboard worked from NuviraHub (user). The first start of the agent in the new session failed once with `AssignProcessToJobObject: access denied` while Windows was moving the session, and succeeded at the retry 5 s later.

**Ctrl+Alt+Del in a Remote Desktop session** (2026-11-13): `SendSAS` reaches only the console, so when the agent runs in a Remote Desktop session the service opens the session's "Windows Security" screen instead (lock, switch user, sign out, change password, Task Manager), as the Start menu of a Remote Desktop session does: Explorer started as the session's user (`WTSQueryUserToken`, its environment block) with the shell folder `shell:::{2559a1f2-21d7-11d4-bdaf-00c04f60b9f0}`, which the running shell turns into `IShellDispatch4::WindowsSecurity` (`windows_security_in` in `launch.rs`). The toolbar button and Ctrl+Alt+End work the same as at the console. Tried 2026-11-13: the owner signed in to PC-LABORATORIO with Remote Desktop from the NUC, the service (this version) moved the agent into that session; the agent's event signalled, the service logged "Windows Security of the Remote Desktop session session=1" and the Remote Desktop window showed the Windows Security screen (Lock, Sign out, Task Manager).

Remote Desktop with a Microsoft account needs its password stored on the PC: with "only Windows Hello sign-in for Microsoft accounts" on, or after signing in only with the PIN, sign-ins fail with `0xC000006A` (wrong password) until one sign-in with the password at the PC.

## Done since the first version

- The other end of the local channel is checked: a process the user cannot even query (SYSTEM) is accepted, one it can must be the program in Program Files running as SYSTEM. Tested with an impostor agent started by the user: refused.
- "Waiting for the person to accept" in the viewer and in the app (`ConfirmationPending`, session protocol version 2).
- Permanent password stored as a PBKDF2-SHA256 hash (`nuvira-secret`), converted automatically from earlier configurations.

## To do

