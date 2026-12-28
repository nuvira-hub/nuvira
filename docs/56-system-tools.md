# NuviraHub — System tools (processes, services, logs)

[← Index](README.md)

Since 0.99.9 the technician can see and manage the processes, the services and the system logs of the controlled computer, in a Tools window of the viewer, with or without the screen. The agent does the work with the `nuvira-systools` crate (`client/systools`); the window is `client/viewer/src/tools.rs` with `tools.html`.

## Opening them

- **In a screen session:** the toolbar's Tools menu, "Tools: processes, services and logs of the remote computer" ([15](15-toolbar.md)).
- **Without the screen:** in the app, "Without the screen" under Connect (`nuvira viewer --no-screen`). The session captures nothing and sends no video; the Tools window is the session, with buttons that open the terminal ([25](25-remote-terminal.md)) and the file manager ([16](16-clipboard-chat-files.md)). The person at the computer is asked as for any session ("wants to use this computer without seeing the screen: terminal, files, processes, services and logs") and the app's strip says it ("… is using the tools on this computer (no screen)"). An older agent without the tools gives the terminal-only session of before ("This computer offers only the terminal without the screen").

## What they do

| Tab | Windows | Linux | macOS |
|---|---|---|---|
| Processes | name, user, CPU, memory, start time, command line, program, parent (through `sysinfo`), refreshed every 3 seconds; memory = resident size (working set) | the same | the same, but memory = the physical footprint (`proc_pid_rusage`), the "Memory" of Activity Monitor: the resident size counts shared mappings (a screen-capturing agent with 27 MB read ~975 MB) |
| End a process | asked to close (its windows get `WM_CLOSE`), a process without windows is ended at once; up to 5 s to close, then "End now" ends it by force | SIGTERM, up to 5 s to close, then "End now" (SIGKILL) | as Linux |
| Services | the Service Control Manager: start, stop, restart, start type (automatic, automatic delayed, manual, disabled) | systemd through `systemctl`: the system units and the units of the user's manager; start, stop, restart | launchd through `launchctl`: the system domain and the person's `gui/<uid>` domain; start (`kickstart`), restart (`kickstart -k`), stop (SIGTERM: a KeepAlive job is started again by launchd); no start type |
| Logs | Event Log (System, Application, Security) through the wevtapi functions, with the event ID | the journal (`journalctl`): system and user | the unified log (`log show`), default level and above |

- **Log queries:** level (errors; warnings and errors; all), time range (last hour, last day, last week), a text to search, newest first, at most 1,000 entries per answer (500 by default); when more matched, the window says so ("narrow the search"). The entries can be exported to a text file on the technician's computer.
- **Only what the agent's account may do.** The lists say which processes and services can be changed (`can_end`, `can_change`); the others are read only, with the reason in the window. On Windows the service's agent (SYSTEM) can change most of them; on Linux the user service lists the system units read only (no polkit prompt: `--no-ask-password`) and reads the system journal only when its account is in `systemd-journal`, `adm` or `wheel`, else its own journal; on macOS the system domain is changeable by root only. NuviraHub's own services are never changeable from here.
- **A process ID reused** by another process in the meantime is refused (`ProcessEnd.started` must match: "it changed in the meantime").
- **Nothing private in the logs of NuviraHub:** the agent logs only names and counts of the changes, never command lines or log messages.

## Permissions and notices

The tools are checked at every request, and the whole window closes when they are switched off:

- **Pro rule:** "No system tools (processes, services, logs)" (`Policy.no_system_tools`), among the session limits ([32](32-session-permissions.md)): the agent answers "the rules of the server do not allow the system tools".
- **Whose rights (Windows with the service, since 0.99.24).** The service's agent is SYSTEM. In a session that only the
  person at the computer let in (the temporary password, a support request, their confirmation, a session handed over), the tools
  use that person's rights when they are not an administrator of the computer: they see every process and service, but end and
  change only what that person could, and the Security log is refused. Otherwise a normal user could connect to their own
  computer, accept, and get SYSTEM's tools. SYSTEM's rights stay with the permanent password, an access profile, a technician signed
  in with an account of a Pro server, "Continue as administrator" and when the person is an administrator (also with UAC).
  A permanent password that the rules make the person confirm keeps them too, until the session reconnects after a network loss.
- **Setting at the computer:** Settings → "Allow the system tools" (on by default); off, the agent answers "the person at the remote PC does not allow the system tools".
- **Switch during the session:** the person at the computer switches them off (and on again) from the app's strip, for that session only.
- **Not available:** in view-only mode, with switch sides, and at the sign-in screen of Linux and macOS (since 0.99.16, [06](06-security.md)).

Every change that worked (a process ended, a service started, stopped, restarted or its start type changed) is shown to the person at the computer in the app's strip ("Ended the process …", "Started the service …"), written in the agent's log, counted in the session's report and, when the session is recorded, written among the recording's events (`proc_end`, `service`, [31](31-session-recording.md)).

## Protocol

A bidirectional stream per Tools window, opened by the viewer with `StreamOpen.system` and announced by `Hello.system_tools` on both sides ([11](11-protocol.md)): the viewer sends `SystemRequest`s (`processes`, `end_process`, `services`, `service_action`, `logs`), the agent answers each with a `SystemAnswer` of the same id, in order. Errors are translated keys (`@system.not_found`, `@system.changed`, `@system.denied`, `@system.unsupported`, `@system.failed: …`).

## Tests

- Windows 11 VM with the service, 2026-11-30: a process ended, the Spooler stopped, started and its start type changed, the System, Application and Security logs, the tools switched off at the computer and off in its settings, the console's rule, the toolbar item.
- Ubuntu 26.04 with the user service, 2026-11-30: the user's processes and `--user` units changeable, the system units read only, system and user journal; on Fedora with an older agent the session without the screen fell back to the terminal.
- Mac viewer to a Mac agent, 2026-12-02 (Tools window in WKWebView): 616 processes, 982 launchd services, a process ended, a service restarted (new PID) and stopped (launchd started it again), the logs and their export, the tools switched off at the Mac and the viewer told, the report counting one process ended and two services changed.
