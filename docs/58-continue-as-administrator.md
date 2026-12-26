# Continue as administrator

On Windows, a person who only runs `nuvira.exe`, without installing it, has the
agent in a normal process of their own. Windows hides two things from such a
process: the UAC prompt (it is on the secure desktop) and the windows of programs
running as administrator, which it can see but not click or type into (UIPI). The
technician sees the picture freeze and has to talk the person through it.

"Continue as administrator" is the technician asking, in the session, for the
rights an installed NuviraHub has, **for this session only**. RustDesk and AnyDesk
call it "Request elevation"; TeamViewer QuickSupport shows the person a notice
("Your supporter needs admin access"), then the UAC prompt. We do the same.

## What happens

1. The entry is in the viewer's **Actions** menu, only when the agent offered it
   (`Hello.can_elevate`, below).
2. The person gets a notice: who asks, what it allows, *Continue* / *No*. No answer
   in 30 seconds is a no. While the notice and the UAC prompt are open **the
   technician's mouse and keyboard do nothing** (guests' too): only the person can
   accept.
3. The person answers the Windows prompt (it may ask for an administrator's
   password; the administrator may be another account).
4. The picture stops for a few seconds and comes back: the same session, no
   password, no confirmation, same limits. Now the UAC prompts, the secure desktop
   and administrators' windows are in the picture and can be used.
5. The session ends: everything is removed, the app goes back to being the normal
   agent, with the same ID.

Refused, no answer, or an error: the session goes on as it was, with a message on
both sides.

### When it is offered

Only by the app's own agent on Windows, not elevated, with NuviraHub's service not
installed, in a session through the server, to the first viewer (not a guest, not a
session started from this PC towards the technician), when the session has keyboard
and mouse (a view-only session, or one whose profile, account or server rule
refuses input, cannot ask), to a viewer that reconnects by itself (docs/55). Checked
again at the request, also for the person's own switches and the privacy mode.

Not in a session on the local network without the server: the temporary program
would need a firewall rule of its own.

### The rule that forbids it

With a Pro server the administrator can forbid it (`Policy.no_elevate`, 25), like the
other limits of [32-session-permissions.md](32-session-permissions.md): for the whole
server, an account, a shared book, the sessions without an account. The agent then makes
no offer, and refuses a request if the rule arrived during the session
(`@agent.elevate_rules`). A session already running as administrator is not ended by it.
The open server has no rules, so nothing forbids it there but the person's answer.

### Protocol

Additive. `Hello.can_elevate` (43) and `Hello.elevated` (44) from the agent;
`ControlMessage.elevate_request` (52) from the viewer; `ControlMessage.elevate_state`
(53) from the agent: *asked*, *prompt*, *starting*, or *failed* with a message. An
older viewer ignores the offer, an older agent makes none.

## How it works

```
nuvira.exe (the person's)            helper (administrator)         temporary service (SYSTEM)
  notice accepted
  ShellExecuteEx "runas" ──────────►  locks and checks its own file
                                      copies it to Program Files
                                      creates the service, starts it,
                                      marks it for deletion ───────► checks the app
                                                                     starts the agent as SYSTEM
  ◄──────────────── named pipe, checked on both sides ────────────── in the person's session
  server settings, device key, resume record ─────────────────────►  registers with the same ID
  session moves ("the agent is restarting")                          the viewer resumes there
```

- The agent is the service's: `nuvira-service`'s launcher (SYSTEM token in the
  person's session, in a job that dies with the service) and the same following of the
  secure desktop (docs/14).
- The session moves with the resume token of docs/55, as at a sign-in: the record
  (token's hash, viewer's key, limits, switches) goes over the pipe, never to disk.
  Only that token opens the new agent: it answers "busy" to everything else,
  guests included, and has no permanent password.
- The device key goes over the pipe too and stays in memory: the ID does not change.
- The pipe then carries the app's events and commands (strip, chat, permissions),
  so the app stays the only window the person sees.
- The elevated agent ends when the session ends, 2 minutes after a loss nobody
  came back from, when nobody resumes in the first 2 minutes, when the app closes
  (the pipe breaks), at sign-out and when the service stops.

### Nothing remains

| | |
|---|---|
| Service | `nuvira-temporary-<random>`, on demand, deleted right after its start: Windows keeps the record only while it runs. A crash, a sign-out or a restart leaves none |
| Folder | `Program Files\nuvira-temporary-<random>`, removed at the end by the service and, if it crashed, by the helper, which waits for that; at a shutdown, by Windows at the next start |
| Firewall | no rule created; one that Windows made for the temporary program is removed |
| Registry, tasks, autostart, permanent password | nothing |

After a power cut the folder may remain. It holds only a copy of the program, only
administrators can write to it, nothing starts it; the next use of this function (from
ten minutes later on), or installing NuviraHub, removes it. The Windows event log keeps its "a service was
installed" entry, as it should.

### NuviraHub also installed on that PC

With the service installed the app uses the service's agent, which can do all this
already: nothing is offered, and the helper refuses to run. If someone installs
NuviraHub during a temporary session, that session ends when the app moves to the
service.

## Threat model

What is protected: the way from a normal process to SYSTEM. Who may attack:

**A remote technician** who wants the rights without the person. The request does
nothing by itself; the notice needs a click at the PC, and remote input is off while
it is open. UAC is on the secure desktop, which a normal agent cannot reach.
Where UAC is set to "never notify" there is no prompt and the notice is the only
question: that is why the input is off and why it has no default button.

**Another program of the same person** (malware without administrator rights). It
can already press buttons in the person's windows and read the app's memory, but not
get past UAC. This function must not give it a way:

- *Swapping the program.* `nuvira.exe` is in a folder that person can write
  (Downloads). The helper opens its own file so that nobody can write, rename or
  delete it, then asks Windows whether **that open file** is the image it is running
  (`NtQueryInformationProcess`, `ProcessImageFileMapping`); it copies from that
  handle, into a folder only administrators can write. No path is read twice. When the
  running program is signed, the copy must have a valid signature too: this is for a
  program that kept a writable mapping of the file from before.
- *Planting a DLL.* The program is linked to load its DLLs from System32 only
  (`/DEPENDENTLOADFLAG:0x800`), the helper sets the same for the ones loaded later,
  and the service runs from the protected folder. Folders come from
  `SHGetKnownFolderPath`, not from environment variables, which a normal program can
  change for the elevated one. System tools are started by full path.
- *Giving it orders.* The helper takes no program, path or command: only the app's
  process ID and start time, the Windows session and the **hash** of a secret
  (command lines are readable by the same person's programs). The pipe is made by the
  SYSTEM agent, one instance, local only, and serves only the process with that ID
  and start time, running the same image, that knows the secret.
- *Pretending to be the elevated agent*, to get the device key. The app sends
  nothing until Windows says that the pipe belongs to SYSTEM.

**Someone on the network.** Nothing new listens. The elevated agent registers like
any other and accepts only the viewer of the session, by its device key and token.

### What remains

- A program that already runs as the person can inject code in the app, or put its own
  file in place of `nuvira.exe` *before* UAC opens. The prompt then shows what will
  run: the notice says to check that the publisher is NuviraHub's. This is the limit
  of every portable program that asks for UAC.
- During the elevated session the technician works with SYSTEM's rights, system tools
  and terminal included, as with an installed agent. The notice says so.
- Guests are disconnected at the change and have to be invited again.
- Ctrl+Alt+Del cannot be sent: it needs a system policy, which is a change that stays.

### Left out: the administrator's password typed by the technician

RustDesk and AnyDesk can send it. Here it would pass through the normal process, where
the person's other programs can read it, and stay useful after the session; UAC would
still have to be accepted. The person, or an administrator at the PC, types it in the
Windows prompt instead.

## Tests

Without Windows' part, the whole handover runs through a real local server in
`e2e` (`server/elevate/session-handed-over-and-back`). The locked file, the image check
after a swap and the protected folder are unit tests of `client/service/src/temporary.rs`.
UAC, the service and what remains afterwards need a Windows PC **without** NuviraHub
installed. After each way of ending (from either side, app closed, sign-out, restart,
network cut, agent or service killed) this must print nothing, in an administrator's
PowerShell, a few seconds later:

```powershell
Get-ChildItem 'HKLM:\SYSTEM\CurrentControlSet\Services' | Where-Object PSChildName -like 'nuvira*'
Get-ChildItem $env:ProgramFiles -Filter 'nuvira-temporary-*'
Get-Process nuvira* -IncludeUserName | Where-Object UserName -like '*SYSTEM'
Get-ScheduledTask | Where-Object TaskName -like '*nuvira*'
Get-NetFirewallApplicationFilter | Where-Object Program -like '*nuvira-temporary*'
```

Tried on 2026-12-26 on a Windows 11 virtual machine, the person's screen through Remote
Desktop: all the ends above, a restart without warning (the folder stays, the next use
removes it), network cut for 25 s and back, "No" and no answer in the notice, "No" in the
Windows prompt, a guest in the session, a program signed with a certificate trusted only
there and the same program changed after signing (refused), a person without administrator
rights who types an administrator's name and password in the prompt.

## Other systems

Not shown on Linux and macOS. There the agent does not lose the picture at a password
prompt: on macOS the two permissions (screen recording, accessibility) cover it, on
Linux the prompt is a window of the desktop, and what an agent can see depends on the
desktop's portal, not on its rights. Running it as root would add rights and no
visibility.

Phone viewers (`mobile/`): they read the same messages; a menu entry sending
`elevate_request` and a text for each state are enough. To do later.
