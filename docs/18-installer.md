# NuviraHub — Installation on Windows

[← Index](README.md)

Choices made with the user (2026-10-27): one program that runs without installing and can install itself (like Supremo and AnyDesk), the server in the file name (like RustDesk), a classic NSIS setup for scripted installations.

## One program

`nuvira.exe` is the app and also contains the other programs, started on itself:

| Command | What it is |
|---|---|
| `nuvira.exe` | the app (Tauri) |
| `nuvira.exe viewer ...` | session window, started by the app for each connection |
| `nuvira.exe agent ...` | controlled device from the command line; started this way by the service |
| `nuvira.exe service install / status / uninstall / run` | unattended access (see [14-phase3-service.md](14-phase3-service.md)) |

One file to download, copy and sign: 28 MB instead of four programs totalling 41 MB, with the C runtime linked in (no DLLs next to it). The viewer, the agent's command line and the service are libraries with a `run(args)` function; `nuvira-viewer.exe`, `nuvira-agent.exe` and `nuvira-service.exe` are still built for development and tests.

The app is a windowed program: from a command prompt the subcommands attach to the prompt's console and open its handles (Windows does not give them to a windowed program).

## Server in the file name

```
nuvira-host=nuvira.example.com.exe
nuvira-host=10.0.0.5,port=21117,key=<64-hex fingerprint>.exe
```

Whoever hosts a server hands out the same program, renamed: at start-up it saves that server (and the fingerprint, pinned for agent and viewer) in its settings and connects with no setup. `:` is not allowed in Windows file names, hence `port=`. A browser's ` (1)` suffix is ignored; a bad port or key is dropped. Changing the server by hand forgets the fingerprint. The setup reads the same options from its own name (`nuvira-setup-host=....exe`).

## Install from the app

Settings → Unattended access → "Install on this computer": permanent password (empty: generated and shown once), then the administrator prompt (UAC). The app runs `nuvira.exe service install` as administrator:

- the password goes in a temporary file deleted at once (`--password-file`), not on the command line, which other programs can read;
- the outcome comes back as JSON in another file (`--report`): the app cannot see the output of a process started as administrator;
- once installed the app switches to the service's agent (same ID and passwords as the service).

### Changing the permanent password (from 0.22.5)

The permanent password cannot be read back (only its hash is stored), so a forgotten one is replaced. With unattended access installed from here (not by an organisation's deployment, and without a `PasswordHash` / `password_hash` policy: the service would put the policy's hash back at its next start, so the box is hidden and the command refuses), Settings → Unattended access → "Change the permanent password" installs again with the new password and the server already in use, so the ID stays: on Windows `service install --server <current> --password-file`, with the administrator prompt; on Linux and macOS the user service again, then the system's part (administrator password) so that the sign-in screen takes the new hash too. The service restarts, so a session in progress is closed. Without the app, as administrator: `nuvira.exe service install --server <current server> --password <new>` (without `--server` the PC moves to the public server and its ID may change). Tried on PC-LABORATORIO on 2026-11-11 (service on the NAS's server): same ID, the temporary password renewed, the old password refused and the new one accepted from the web client. Tried on Linux Mint 22.3 X11 the same day (package of 0b9fede, service on the NAS's server, the administrator prompt allowed by a temporary polkit rule): the message shown, same ID, user and root copies of `service.env` identical, from a viewer the old password refused and the new one accepted both in the session and at the LightDM sign-in screen. Fedora and Kubuntu have the managed installation, where the box is hidden by design. macOS 27 on the Scaleway Mac mini the same day (app of 4c62378, managed installation removed first, installed from the app; the administrator prompt declined and the system's part run with sudo while the prompt was open, since root needs the device key the app hands over only then): the old password refused and the new one accepted from a viewer, the user's and root's `service.env` identical after an update of the system's part; with the prompt declined only the user's copy changes and the app says the sign-in screen still uses the old password (since 4c62378: before, the note spoke of the printer not being installed). Then with the real administrator prompt (password typed, Allow Access): only the message of the change, both copies identical; the person signed out, at the sign-in screen the old password refused and the new one accepted, and the person signed in again from that viewer.

The installation copies the program to `%ProgramFiles%\nuvira\nuvira.exe`, installs the service, opens the firewall for the direct path, enables Ctrl+Alt+Del for services and adds:

- a Start menu shortcut (all users);
- an entry in the installed apps, whose uninstall command is `nuvira.exe service uninstall --remove-program`: it asks for administrator rights by itself and removes service, firewall rule, entry, shortcut and the program folder, after closing NuviraHub wherever it still runs (the app in every person's session, in the tray or open, and its viewers), as the other remote-control programs do. The data in `%ProgramData%\nuvira` stays, so reinstalling keeps the device ID.

Updating over a running installation: a running program cannot be overwritten but can be renamed, so the installed one is moved aside (`nuvira.old.exe`, deleted at the next update) when the copy fails.

The system tools the installation runs (`icacls`, `netsh`, `reg`, `schtasks`, `msiexec`) start with `CREATE_NO_WINDOW`. Started by the app through the administrator prompt, `nuvira.exe` has no console to share (it is a GUI program and attaches to its parent's console only when there is one), so up to 0.21.1 each tool opened a console window of its own. Measured on 2026-11-09 on PC-LABORATORIO, `service install` started by a program with no console (`rundll32 shell32.dll,ShellExec_RunDLL`, as the app's `ShellExecuteEx`), every new visible top-level window recorded: 0.21.1 showed 13 console windows in 3 s (icacls, netsh twice, reg ten times); main (a064719) none, with the firewall rule, the installed apps entry and the data folder's permissions in place. Started from a console (PowerShell, a scheduled task) neither version shows any: the tools share that console.

## Setup (NSIS)

`tools/build-setup.sh` builds `dist/nuvira-setup.exe` (6.6 MB) from `deploy/windows/nuvira-setup.nsi`, downloading NSIS 3.08 once into `target/tools` (the archive Tauri uses, checked against its SHA-256).

The setup is a wrapper around the same installation: it unpacks `nuvira.exe` into a temporary folder and runs `service install`, so there is one installation logic. Pages: welcome, licence (AGPL-3.0), server and permanent password, progress, finish with "Run NuviraHub" (started through Explorer, so not as administrator). Languages: English, Italian, French, German, Spanish, chosen from Windows.

```
nuvira-setup.exe                                    wizard
nuvira-setup.exe /S [/SERVER=host[:port]] [/PASSWORD=...] [/KEY=fingerprint]
```

Without a server (neither `/SERVER=` nor in the file name, field left empty) the NuviraHub public server is used, also in a silent installation.

Reinstalling (since 0.99.16): on a computer where the service is already installed (`%ProgramData%\nuvira\service.json`), the wizard and `/S` keep its server and server key (`ServerFromInstalled` in `nuvira-setup.nsi`; the wizard shows the server already filled in) unless `/SERVER=`, `/KEY=` or the file name give others. An empty password keeps the current one (`service install` without `--password` keeps the stored hash, `client/service/src/install.rs`); the password label then says "empty: the current one is kept", while on a first installation it says "empty: one is generated and shown at the end". Before 0.99.16 an empty field meant the public server also on a reinstall, so a self-hosted computer was moved to it and lost its server key. Tried on PC-LABORATORIO on 2026-12-15 with the signed 0.99.16 setup: the server field filled in with the installed server, the "current one is kept" label, `service.json` identical after the reinstall; `/SERVER=` moved it to the server given; on a computer without the service the "generated and shown at the end" label.

For deployment tools (Intune, Group Policy, RMM) there is also an MSI package with the same settings as properties, and policies for the server and the permanent password: [30-msi-deployment.md](30-msi-deployment.md).

## Microsoft Edge WebView2 Runtime (from 0.28.1)

The app's window and the viewer's toolbar, file manager, chat and terminal are WebViews: on Windows they need the WebView2 Runtime. Windows 11 and recent Windows 10 have it; older Windows 10 builds, LTSC, Windows Server and PCs where it was removed do not, and the app used to stop with WebView2's own error ([issue #4](https://github.com/nuvira-hub/nuvira/issues/4)). `client/service/src/webview2.rs`:

- **Setup and MSI** (`service install`, as administrator): after the service is started (an automatic update is never held up by it), if the runtime is missing, Microsoft's Evergreen Bootstrapper is downloaded with `curl.exe` from `https://go.microsoft.com/fwlink/p/?LinkId=2124703`, run only if its Authenticode signature is valid and from Microsoft Corporation, with `/silent /install`: for every user. A failure (no Internet, proxy) is written in the output and does not stop the installation: unattended access does not need WebView2.
- **App**: at start, if the runtime is missing, it asks (5 languages) whether to install it; yes installs it the same way for this person only (no administrator needed) and opens the app; no closes the app; a failure shows the error and the download page.
- Detection as Microsoft documents it: `pv` of `{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}` under `EdgeUpdate\Clients`, per machine (64-bit and 32-bit view) or per user, not empty and not `0.0.0.0`.
- Tried on PC-LABORATORIO (Windows 10) on 2026-11-17, with the runtime hidden (its registry keys removed: Microsoft does not allow uninstalling it): `service install` installed 157.0.4341.60 for every user in 48 s, service already started, same ID; the app asked, "No" closed it, "Yes" installed it for the person in about 45 s and opened the window; without network (`HTTPS_PROXY` to a closed port) the error message with the page link. **Not tried**: the MSI package (same code, run as SYSTEM), Windows Server, Windows 10 LTSC, Windows on ARM64, a network with an authenticating proxy.

## Tests of 2026-10-27

- PC-LABORATORIO, from an administrator prompt: install with password file and report, update over a running service (an earlier installation with separate programs is converted: service command changed, old programs removed), full uninstall and reinstall with the same ID; silent setup with the server from its file name and with `/SERVER=`, and without a server (exit code 2, fixed the same day: empty means the public server).
- 2026-11-09, PC-LABORATORIO: the signed 0.21.1 setup with `/S` and no server: exit code 0, service running with the public server, same ID and permanent password; then `nuvira.exe service install --server alexbn.ddns.net` put the previous server back, password kept.
- Laptop (user): renamed program connected to the NAS server by itself; "Install on this computer" with UAC and a generated password.

## Customised programs (NuviraHub Pro)

A program generated by the web console of a Pro server (entitlement `CUSTOM_INSTALLER`) carries a JSON document appended after the executable image, followed by its length (u32, little endian) and `NUVIRA-BRAND1` (`client/service/src/branding.rs`): kind (`quick` for quick support, `full`), name shown, PNG logo, colour, support message and contacts, server and its fingerprint, language, locks for server and language. Windows ignores those bytes.

- The app reads it at start-up (`client/app/src/branding.rs`), drops what is not valid and keeps a copy in its data folder: an automatic update brings the standard program, the customisation stays. An installation keeps a copy next to the program (`Program Files
uviraranding.json`), readable by every user.
- Server and language of the document win over the file name; locked ones cannot be changed from the app (the commands refuse them too).
- Quick support shows only this computer's ID, password and chat: no address book, settings or installation.
- The NuviraHub credits stay visible (additional term 7(b)).
- The format is open, like the client: the value of Pro is the generator and the profiles. A future version may sign the document with the server's key.
- Code signing (to do) will need the document elsewhere: bytes after an Authenticode signature invalidate it.

## To do

- Code signing: SmartScreen warns about the unsigned program and setup until it is signed.
- Automatic updates.
- Builds of the setup in GitHub Actions.
