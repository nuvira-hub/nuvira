# NuviraHub — Automatic updates

[← Index](README.md)

Choices made with the user (2026-10-27): updates come from the device's own nuvira-server; installed devices update by themselves, portable copies offer the update; every version is signed with a NuviraHub release key.

## How it works

```
release machine                   nuvira-server                   devices
nuvira-release sign  ──copy──►  data/updates/windows-x64.json   ◄── GET (every 6 h)
                                data/updates/windows-x64/
                                  nuvira-0.0.2.exe              ◄── GET, checked
```

- **Manifest** (`windows-x64.json`): version, platform, size, SHA-256 of the program and an Ed25519 signature over all of them.
- **Publication time** (since the review, APP-1): `nuvira-release sign` also writes `published` (seconds since 1970) and `published_signature`, a second Ed25519 signature with the release key over the time and the fields above. The first signature is unchanged, so the programs of before, which ignore unknown fields, accept the new manifests. See "Updates that look held back" below.
- **Channels**: `windows-x64` (`nuvira-<v>.exe`), `linux-x64` (`nuvira-<v>`, the program alone), `linux-x64-deb` and `linux-x64-rpm` (`nuvira-<v>.deb`/`.rpm`), `macos` (`nuvira-<v>.zip`, the signed NuviraHub.app). The server serves only these names; servers older than 0.17.0 serve only the Windows one.
- **Release key**: made once with `nuvira-release keygen`, kept in `%USERPROFILE%\.nuvira\release-signing.pk8` on the machine that builds the releases, never in the repository. Its public half is built into the program (`client/update/src/lib.rs`): a tampered server, file or download cannot get anything installed, whatever the transport. Whoever has the private key can get any program installed on every device: it must be backed up offline and kept private. The program also trusts a **backup key** (since 0.21.1), made on 2026-11-09 and kept offline, never on the build machine: if the key in use is lost or stolen, the next release is signed with the backup (`nuvira-release sign --key <backup>`) and brings a new pair in `PUBLIC_KEYS`; the installed copies update as usual. Without the backup too, devices would need a program with new public keys, installed by hand.
- **Server** (`server/internal/updates`): serves only `<platform>.json` and `<platform>/nuvira-<version>.exe` from `updates` in its data, on the TCP port of the WebSocket fallback (`/nuvira/update/`). Whoever runs a server decides when its devices update by copying the files. With `NUVIRA_WS_LISTEN=off` there are no updates.
- **Client** (`client/update`): a minimal HTTP/HTTPS GET (behind a reverse proxy the URL follows `--server-ws`), at most 256 MB, written to a new `.part` file (one left by an earlier attempt is deleted first, a file or link put there is never written through), checked against size and SHA-256, then renamed. A manifest whose version is not digits and dots (`v1.0`, `1.0.0-rc.1`, `../x`) is refused: release candidates are numbered 0.99.x. A download already in a cache folder is installed only if its size and SHA-256 are the manifest's, otherwise it is downloaded again (Windows always did this; Linux and macOS since the review, APP-8).
- **Public server over HTTPS** (since the review, APP-1): for NuviraHub's public server, with no `--server-ws`, the programs ask `https://connect.nuvirahub.dev/nuvira/update/` (Caddy on the VPS in front of the hub's update files, certificate from Let's Encrypt checked with the built-in web roots), never the plain address; older programs keep using `http://connect.nuvirahub.dev:21116/nuvira/update/`, which stays. Self-hosted servers are unchanged (plain HTTP on their port, or their `--server-ws`): the manifest signature is what protects them.

## Installed devices (service)

The service checks 2 minutes after starting and then every 6 hours (1 hour after an error). A newer, correctly signed version is downloaded into `%ProgramData%\nuvira\update` (writable only by SYSTEM and administrators, so nobody can swap it before it runs), always as `nuvira-update.exe`: a file already there is used again only if its size and SHA-256 are the manifest's. The fixed name is for antiviruses that trust single files by path (Kaspersky Anti-Ransomware Tool): `C:\Program Files\nuvira\nuvira.exe`, `C:\ProgramData\nuvira\backup\nuvira.exe` and `C:\ProgramData\nuvira\update\nuvira-update.exe` are excluded once for all versions. Until 0.21.1 the file was `nuvira-<version>.exe`. If a session is in progress (the agent keeps the file `busy` in the data folder while it lasts) the update waits for it to end. Then the service starts `nuvira-update.exe service update`, which first checks that `nuvira.exe` can be moved aside (see "When the program cannot be replaced" below), then stops the service, replaces the program in Program Files and starts the service again with the settings in place: server, ID and passwords do not change. If anything fails after the stop, it starts the service again at once on the program in place. Its output goes to `update.log`; passwords are never written there.

### When an update stops halfway

Before stopping the service the update registers the system task "NuviraHub update rescue": from 60 s later, every 5 minutes for an hour, it puts a program back if `nuvira.exe` is missing and starts the service; the service removes the task as soon as it runs. Since 0.99.9 an installation that fails (rather than dies) starts the service again itself and removes the task: the task is only for an update process that is killed halfway. The program put back is the one the update moved aside (`nuvira.old.exe`), or else the service's own backup: 2 minutes after starting, once its agent is online, the service copies its program to `%ProgramData%\nuvira\backup\nuvira.exe` (only when it changed). The update process never touches that copy.

Why (2026-11-01): Kaspersky Anti-Ransomware Tool took the unsigned program installing the service for malware (`PDM:Trojan.Win32.Generic`), stopped it and rolled back what it had done: it deleted every file the update had written or renamed, the new program and the old one moved aside, so the service had nothing to start. With the backup the NUC was back on the previous version within a minute, with no one at the PC. The real fix is signing the program (see `tools/sign-code.sh`); this keeps a PC reachable whatever stops an update.

### When something keeps stopping it (from 0.22.4)

An antivirus or anti-ransomware program can stop every update without anything showing on the PC: on the NUC Kaspersky Anti-Ransomware Tool refused each one for days, and only `service.log` said so ("Access denied", every hour). Now the service counts its installations per version in `%ProgramData%\nuvira\update-attempts` ("0.22.4 2"; since 0.99.9 also when the last one started, "0.22.4 2 1795000000", see below). Starting the same version a second time means the first did not go through, so it writes that version to `update-blocked` in the same folder. The service's agent reads that file when an app connects and every minute after, and sends it in its `Info` message (`update_blocked`; older apps ignore the field). The app shows a notice with no button: a security program on the PC is probably stopping the update, allow the three files above in it, or install the new version by hand from nuvirahub.dev. Once the service finds no newer version (the update went through, or the person installed it), it removes both files, and the notice goes away within a minute. Tried on 2026-11-11 on PC-LABORATORIO with a test build: the file written by hand, the notice shown in the open app, then gone a minute after the service's check removed the file.

The Start menu shortcut is made by the program itself (no PowerShell: a script started by the update was the first thing Kaspersky flagged), only when missing, and after the service has started.

### When the program cannot be replaced (0.99.9)

On PC-LABORATORIO the update to 0.99.8 failed 427 times in a row (2026-11-29 23:33 to 2026-11-30 21:51 UTC) with "moving aside C:\Program Files\nuvira\nuvira.exe: access denied". Each attempt stopped the service first, failed, left it stopped until the rescue task started it 60 s later, and the service tried again 2 minutes after starting: the PC was offline a third of the time for 22 hours. It went through within 3 minutes of the open app being closed.

Why: the program moved aside at the update before, `nuvira.old.exe`, was still running (an app left open across the update to 0.99.7 keeps running from it). A running program can be renamed but not deleted, and nothing can be renamed onto it: the update's "delete `nuvira.old.exe`, rename `nuvira.exe` to `nuvira.old.exe`" failed at the rename. Tried on the W11 VM (2026-12-01) with running copies of a program: renaming the running `nuvira.exe` works with both `std::fs::rename` and `MoveFileExW`; with a running `nuvira.old.exe`, deleting it and renaming onto it (both functions, with or without replace) fail with access denied; renaming the running `nuvira.old.exe` itself to another name works. So `std::fs::rename` was not the cause. The unit test `swap::tests::running_old_copy_does_not_block` reproduces it.

Since 0.99.9:
- **A busy `nuvira.old.exe` is moved out of the way**: renamed to `nuvira.old-<seconds>.exe` and marked for deletion at the next restart; `nuvira.exe` then becomes `nuvira.old.exe` as before (the rescue task still finds it). Leftover `nuvira.old-*.exe` files are deleted by the next update, or by the app at its start for a portable copy, once nothing runs them. The open app keeps working and shows "Restart" as below. The app's own update of a portable copy does the same.
- **Checked before the stop**: `nuvira.exe` is renamed to `nuvira.probe-<seconds>.exe` and back. If that fails (a program holding the file without letting it be renamed: a scan, a backup tool, a security program), the update ends with "update not started, the service keeps running": the service is never stopped for an update that cannot go through.
- **Started again at once**: if the installation fails after the stop, the update puts the program back if needed and starts the service right away, not after the rescue task's 60 s.
- **Waits after a failure**: a version whose last installation did not go through is tried again only 1, 2, 4 and then every 6 hours after the last attempt (at most 4 a day after the first day), also after the service restarted: the time is in `update-attempts`. The log says "version X did not install at the last attempt: next attempt in N minutes". A new version, or the update going through, starts again from no wait. From the second attempt the app shows the notice of "When something keeps stopping it".

The updater that runs is the new version's (`nuvira-update.exe`), so the first three take effect for the update to 0.99.9 itself, also on PCs blocked like PC-LABORATORIO was; the wait is the service's, so it takes effect from the service of 0.99.9 on.

### The open app

The app open at the PC keeps running the old program (moved aside as `nuvira.old.exe`, or `nuvira.old-<seconds>.exe` if it was already the old copy at the update before). When its link with the service's agent comes back after the update, the agent tells it its version: if newer, a bar shows "NuviraHub X has been installed" with "Restart", which starts the installed program in place of the app. It works from the update after 0.11.0 on: the open app must already have this check. Until 0.99.8 an app left open across two updates stopped the second one (above).

**The hidden app restarts by itself (since 0.99.17).** Until 0.99.16 an app with its window hidden (started at sign-in with only the icon in the notification area or the menu bar, or closed to the icon, [53](53-tray-icon.md)) kept running the old program until the next sign-in, since nobody saw the bar. Now the app checks every 30 s: when the agent reports a newer installed version, its window is hidden (not on screen and not minimised: a window minimised in the taskbar or the Dock counts as on screen and gets the bar instead) and nothing is in progress (a session, a request, a camera request, a note, a session window it opened), it starts the installed program with `--hidden` and ends. It does it once per installed version: the new start is told the version and does not restart again for it. On Linux and macOS it restarts only when the file at the program's path is another one than at its start (an update replaced it). On macOS the new start has a process group of its own, so that launchd does not end it with the login job's group. Code: `client/app/src/app_update.rs` (`start_auto_restart`). Tried on 2026-12-15/16 on a Windows 11 laptop (the service's update), on Ubuntu GNOME, Fedora KDE and Mint Cinnamon (root's timer) and on a Mac mini M1 with macOS 26.7.4 (the root updater): the hidden app restarted once, still hidden; with the window on screen or minimised it did not (the bar offered Restart); during a session it waited for the end. On the Mac a minimised window first vanished from the Dock (macOS says a minimised window is not visible): fixed before the release.

### Updates that look held back (since the review, APP-1)

The signature stops anything unsigned or older from being installed, but someone on the network (or a server nobody keeps up to date) could still keep a device on the version it has, or on an older release that is still newer than it. So after every check the updaters look at the newest version the server offers, whatever it is: if its manifest has no valid signed publication time, or one more than **90 days** old, updates look held back. Then:
- the check writes a warning to the log (service, agent, root's timer: "updates may be held back: the newest version on ... is X, published N days ago");
- the Windows service and the Unix user agent write it to `update-stale` in their data folder (JSON: version and time), which the agent sends to the app in its `Info` message (`update_stale`, ignored by older apps) when the app connects and when it changes; the app's own check (without unattended access) does the same directly;
- the app shows a notice with no button: "Updates may be held back: the newest version your server offers (X) is from DATE. Check on nuvirahub.dev whether there is a newer one." (or "has no publication date" for manifests of before). It goes away at the first check that finds a recent version.

No manifest at all (404, a server that does not publish updates) says nothing. A publication time ahead of the device's clock counts as recent. The manifests published before this change have no time: a device with this version on a server still serving them shows the notice until the server gets a newer release. macOS root's bundle updater only logs it.

## Linux and macOS (2026-11-07)

There is no separate service process: the user service (systemd user unit on Linux, LaunchAgent on macOS) runs `nuvira agent --ipc`, and that agent updates (`client/update/src/unix.rs`). What it replaces depends on how NuviraHub was installed:

| Installed | Who updates | Channel | How |
|---|---|---|---|
| Linux, `install.sh` of the tar.gz (`~/.local/share/nuvira`) or any copy the user can write | the user's agent, or the app without unattended access | `linux-x64` | the program is copied beside the old one, started once (`agent --version`), then renamed into place; the old one is kept as `nuvira.old` until the next start |
| Linux, root's copy of a tar.gz install (`/usr/local/lib/nuvira/nuvira`: sign-in screen, or the whole computer) | the root service that runs from it (`nuvira-signin.service`) | `linux-x64` | as above, by root by itself, from the server it was installed with, 2 minutes after it starts and then every hour, not during a session; downloads in `/var/cache/nuvira` (root only). Never copied from the person's folder: whoever can write there could have root run a program of theirs |
| Linux, .deb or .rpm (`/usr/bin/nuvira`) | root's `nuvira-update.timer` of the package | `linux-x64-deb` / `-rpm` | `nuvira service update-package`: `apt-get install` / `dnf install` of the downloaded package |
| macOS, NuviraHub.app in a folder the user can write (/Applications for an administrator) | the user's agent, or the app without unattended access | `macos` | the zip is unpacked with `ditto` beside the app (`.NuviraHub-update`), its signature checked (`codesign --verify --deep --strict`, same designated requirement as the running app: macOS keeps the Screen Recording and Accessibility permissions only for that), started once, then the bundles are swapped |
| macOS for the whole Mac (the `.pkg`, an MDM): NuviraHub.app is root's | the installation's root service (`nuvira service managed-run`), since 0.22.2 | `macos` | as above, run by root, from the installation's server, 2 minutes after the service starts and then every hour, not during a session; the new app is made root's again (`chown -R root:wheel`), then the virtual keyboard daemon is started again and the service ends: launchd starts the new program and the person's agent follows |
| macOS, root's copy of a person's app (`/Library/Application Support/io.github.nuvira-hub.nuvira/NuviraHub.app`: sign-in screen, lock screen keyboard) | the root service that runs from it (`nuvira service hid-run`) | `macos` | as for the whole Mac, by root by itself, from the server of the installation; the sign-in screen's job starts again when it sees its program replaced |
| macOS for a standard user, a program in a folder of root's | nobody (logged once by the agent) | — | updated by hand |

- **The agent** (user service only) checks 2 minutes after starting and every 6 hours (1 hour after an error). During a session it keeps `busy` in the data folder (`~/.config/nuvira`, `~/Library/Application Support/nuvira`): an update found then is downloaded and installed 5 minutes after the session ends. Every 15 s it looks whether its program file was replaced (by itself, by root's timer or by hand): if so and no session is in progress it ends, and systemd (`Restart=always`) or launchd (`KeepAlive`) starts the new program.
- **Root's timer** (`/usr/lib/systemd/system/nuvira-update.{timer,service}`, enabled by the package's postinstall, disabled when it is removed): 5 minutes after boot and then every hour. The server is the policy's (`/etc/nuvira/policy.json`), then the installation for the whole computer's, then the `--server` of the first user's unattended access found (`~/.config/systemd/user/nuvira-agent.service` of the users with uid ≥ 1000), otherwise NuviraHub's public server: on a computer shared by people of different organisations a policy fixes it. Downloads go to `/var/cache/nuvira` (root only). If a user's `busy` file holds it waits for the next hour: after 0.99.15 the agent writes into it its process id and start time, and the timer ignores a flag whose process is gone, belongs to another user, is not a NuviraHub program or started at another time (`nuvira_update::unix::busy_holds`); an empty flag of an older agent holds for 12 hours after it was written. Before, a flag left by an agent killed during a session (or a computer switched off) held every update back until that user's agent started again, possibly never ("session in progress (/home/alessandro): next time" on Mint, 2026-12-14). The root service of the whole-Mac installation follows the same rules since 0.99.17 (macOS looks the process up with `proc_pidinfo`, and its agents write the start time too); before, any `busy` file in a person's data folder held its updates back, also one left by an agent that was gone. Root reads the users' files only when they are regular files (not links, FIFOs or devices) of at most 64 KiB, opened without following links (since the review, APP-19: a FIFO there used to hang the timer for its 30 minutes, a link to `/dev/zero` to grow its memory); `dpkg`, `dpkg-query` and `rpm` are started by absolute path like `apt-get`, `dnf` and `zypper` (APP-12). The packages are not GPG-signed: zypper gets `--allow-unsigned-rpm`, which is safe because the Ed25519-signed manifest has already checked size and SHA-256. Output in the journal (`journalctl -u nuvira-update`).
- **The open app** behaves as on Windows: with unattended access the bar "NuviraHub X has been installed" with "Restart" appears when the agent comes back with a newer version; without it, "NuviraHub X is available" with "Update", if this user can replace the program. "Restart" starts the program at the path it was started from (on Linux `current_exe` would follow the file to its old copy).
- **Not updated**: the CUPS backend of the NuviraHub printer in `/usr/lib/cups/backend` (root's), except by the packages, whose postinstall copies it again. Its protocol carries a version (`NUVIRA-PRINT 1`).

## Portable copies (app without the service)

The app checks at start-up and every 6 hours. A bar shows "NuviraHub X is available" with "Update": the new version is downloaded and checked like above, the running program is renamed aside (a running program cannot be overwritten), the new one takes its file name (so the server in `nuvira-host=....exe` stays) and is started; the old copy is deleted at the next start. An old copy still running (a second copy of the app) is first given a name of its own, as for the service (0.99.9). With the service installed the app does not check: the service updates the installed program.

## Publishing a version

1. Raise the version in `Cargo.toml` (`[workspace.package]`) as in "Version numbers" below: devices already on it do not update.
2. `tools/publish-update.sh`: builds and signs into `dist/update/` (the manifests carry the signed publication time: build `nuvira-release` from the same tree, as the script does).
   For Linux and macOS: download the artifacts of the CI runs of the same commit (`gh run download … -D dist/ci`) and run `tools/sign-unix-updates.sh dist/ci`: it first checks GitHub's attestation of every file (built by our workflow from the commit of the tag `vVERSION`, which must exist; `--local-build` skips this for files built on this computer), then signs `linux-x64`, `linux-x64-deb`, `linux-x64-rpm` and `macos` into `dist/update/` and makes `dist/nuvira-update-VERSION.zip` again with every channel.
3. Copy the contents of `dist/update/` into `updates` in the server's data (on Unraid `/mnt/user/appdata/nuvira-server/updates`).
4. The apt and dnf repositories (docs/20, "Package repositories"): `tools/publish-repo.sh VERSION FOLDER` on a Linux host (OpenSSL 3), with the private key of the packages, then the folder copied to `/srv/nuvira/repo` on the server of the website (VPS). Copy the contents into the existing folder (`rsync -a --delete NEW/ /srv/nuvira/repo/`), do not replace the folder: Caddy's container mounts that folder, and after a `mv` it keeps serving the old, deleted one (0.27.0: `/apt` and `/rpm` answered 404 until `docker compose restart caddy`).
5. winget (Windows Package Manager, see "winget" below): after the GitHub release, `tools/winget-manifests.sh VERSION` writes the package's three manifests into `dist/winget/manifests/n/NuviraHub/NuviraHub/VERSION`; check them with `winget validate --manifest DIR`, then send them to `microsoft/winget-pkgs` as a pull request (one version per pull request).
6. AUR (Arch Linux, see "AUR" below): `tools/aur-package.sh VERSION` writes `PKGBUILD`, `nuvirahub-bin.install` and `.SRCINFO` into `dist/aur`; copy them into a clone of `ssh://aur@aur.archlinux.org/nuvirahub-bin.git`, commit and push (the owner's AUR account and SSH key). Only for versions with the Linux app (not "server only" releases).
7. Homebrew (macOS, see "Homebrew" below): `tools/homebrew-cask.sh VERSION TAP_DIR` with a clone of `github.com/nuvira-hub/homebrew-tap` as TAP_DIR, then commit and push. Only for versions with the Mac app.
8. Unraid templates (every release, server only too): add the version on top of `<Changes>` in `deploy/unraid/nuvira-server.xml` and in nuvira-pro's `deploy/unraid/nuvira-server-pro.xml` (what changed for that image and its apps, in one or two lines), and a `<Config>` for each new user-facing `NUVIRA_*` variable; then copy both files into a clone of `github.com/alexbn71/unraid-templates` (`NuviraHub/`), commit and push: Community Applications reads them from there. The copies must stay identical.

**Where the hashes come from.** `SHA256SUMS.txt` is in the same release as the files, so it proves nothing if the release is changed. `tools/release-check.sh` gives the scripts of steps 4 to 7 a hash from our side: for the `.deb` and `.rpm` (apt, dnf, AUR) the update manifest, whose signature it checks with the public keys of `client/update/src/lib.rs`; for `nuvira-setup.exe` (winget) and `nuvira-macos.dmg` (Homebrew), which have no manifest, the copy on the release computer that was uploaded (`dist/rel`, `dist`, `dist/ci` or `NUVIRA_RELEASE_DIR`). If the release says something else, the script stops.

**Version and lock file.** The build scripts use `cargo build --locked`: after raising the version run `cargo update --workspace` and commit `Cargo.lock` with it, otherwise they stop.

**Notarization.** In the `nuvira-macos` workflow the job "Notarized by Apple" is red when Apple refused the files or did not answer in time: the files are there, but do not publish them.

## winget

Status (2026-12-15): the package has been submitted to `microsoft/winget-pkgs` (pull request for 0.99.16, open) and is awaiting review; until it is merged `winget install NuviraHub.NuviraHub` does not find it in the catalogue.

`winget install NuviraHub.NuviraHub` installs the normal setup (`nuvira-setup.exe` of the GitHub release, NSIS, run silently with `/S`): unattended access with the NuviraHub public server, Start menu shortcut, the installed apps entry `nuvira`, exactly as the setup run by hand with `/S` (docs/18). winget checks the setup's SHA-256 against the manifest before running it; the SmartScreen warning of a browser download does not come up. A permanent password is generated and not shown (silent): the person sets one in the app's Settings, as after any silent installation.

- Identifier `NuviraHub.NuviraHub`, scope machine, the setup asks for administrator rights itself (`ElevationRequirement: elevatesSelf`), `ProductCode: nuvira` = the installed apps entry, so `winget list` and `winget uninstall` find an installation made with the setup or the app too. The program updates itself from its server (`UpgradeBehavior: install`: a newer manifest installs over it, as the setup does).
- `winget uninstall` runs the entry's `nuvira.exe service uninstall --remove-program`: service, program folder, shortcut and entry go, `%ProgramData%\nuvira` (ID and settings) stays.
- Tried on 2026-11-27 on a Windows Server 2025 VM (winget 1.29.380) with the manifests of 0.99.3 from a local folder (`winget settings --enable LocalManifestFiles`, `winget install --manifest`, run in the signed-in administrator's session: winget is an app package and does not run over SSH): manifest valid, setup downloaded and its hash checked, installed silently (exit 0), service running, 0.99.3 signed, entry and shortcut there; `winget list --name NuviraHub` finds it; `winget uninstall --manifest` removed it (exit 0), data kept. Not tried: from the winget-pkgs catalogue (needs the pull request merged), `winget upgrade` across two published versions.

## AUR

`yay -S nuvirahub-bin` (or any AUR helper, or `makepkg -si` in a clone) installs on Arch Linux and its derivatives (Manjaro, EndeavourOS, CachyOS) the files of the release's `.deb`, repacked by makepkg: the program in `/usr/bin/nuvira`, the CUPS backend, the `.desktop` files, the icons, the autostart entry of the status icon and the polkit text of unattended access. The `.deb`'s automatic update timer is left out: pacman updates the package, and the program does not update itself (in `/usr/bin` and installed neither by dpkg nor by rpm, it is `Install::ReadOnly`, `client/update/src/unix.rs`). `nuvirahub-bin.install` runs what the `.deb`'s scripts run, without the timer: the NuviraHub printer after installing, the sign-in screen's agent or the installation for the whole computer again after an update, their removal before removing.

- Tried on 2026-12-06 with 0.99.9 in an `archlinux:latest` container (VM .41): `makepkg --printsrcinfo` equal to the written `.SRCINFO`, `makepkg -s` and `pacman -U` fine, `namcap` only warnings about libraries pulled in by the listed ones, `ldd` nothing missing, `nuvira --version` 0.99.9; `nuvira agent --synthetic 1280x720@30` from the package on a 0.99.10 server, and viewer sessions from MSI-UBUNTU at 30 fps through the relay and the WebSocket (the "direct" attempt also ended on the relay: the container, not checked further).
- Not tried: a real Arch desktop (the GUI, the status icon, unattended access with polkit, the printer), an update between two AUR versions.

## Homebrew

`brew install --cask nuvira-hub/tap/nuvirahub` installs the release's signed and notarized `nuvira-macos.dmg` (our tap, `github.com/nuvira-hub/homebrew-tap`; the official cask list asks for a popular repository: later). `auto_updates true`: in `/Applications` the app updates itself from its server, as when installed by hand. `brew uninstall` quits the app and unloads the user's unattended access agent (`io.github.nuvira-hub.nuvira.agent`); the root parts for the sign-in screen are removed by Remove in the app (the cask's caveat says so); `--zap` deletes `~/Library/Application Support/nuvira` (ID and settings), the logs and the paste cache.

- Checked on 2026-12-06 with Homebrew 7.0.19 on Linux (VM .41): `brew style` clean, `brew livecheck` finds the release, `brew audit --cask --new --online` downloads the `.dmg` and checks its SHA-256 (it stops at `hdiutil`, macOS only); `brew tap nuvira-hub/tap` from GitHub works.
- **`brew upgrade` and unattended access (since 0.99.17).** Homebrew 7 upgrades `auto_updates` casks on a plain `brew upgrade` too (when the app in `/Applications` is older than the cask), and every upgrade runs the old version's `uninstall launchctl:`: the LaunchAgent of unattended access is unloaded and its plist deleted (Homebrew has no way to keep a `launchctl` directive out of upgrades; only `signal` can be). The cask stays as it is (a real `brew uninstall` should stop the agent) and NuviraHub puts the job back by itself while unattended access is still on, that is `~/Library/Application Support/nuvira/service.env` and the sign-in screen's part are there (Remove in the app deletes `service.env`, so a real removal is never undone): the app does it when it starts (Homebrew reopens it if it was running), and the root daemon of the lock screen keyboard (`service hid-run`, always running) checks every minute and runs `nuvira service heal` as the person at the screen (at most one try per person every 10 minutes). `nuvira service heal --server HOST [--server-key FP]` does the same by hand. The first upgrade to 0.99.17 still needs the app to be opened once, or a restart: the daemon running then is the older one.
- Checked on a Mac on 2026-12-16 (Mac mini M1, macOS 26.7.4, Homebrew 7.0.21): install, `--zap`, `brew uninstall` with unattended access on (the sign-in screen's parts, the keyboard daemon and the printer stay: press Remove first, as the caveat says), and `brew upgrade` between test builds with the local tap's cask pointed at a `file://` dmg: the job was back 7 s after the upgrade with the app closed (root daemon) and at the app's reopening with the daemon stopped; the permanent password worked again with nobody at the Mac.

## Test builds

Trying an update end to end needs a signed version, and it must never be one that the devices in use would install. So the tests have a key of their own (since 0.99.24; before, they used the release key):

- **Test key**: `TEST_KEY` in `client/update/src/lib.rs`, private half in `%USERPROFILE%\.nuvira\test-signing.pk8` (`nuvira-release keygen --test`). Only the programs built with `--features test-updates` trust it, together with the release keys: a real release takes the place of a test build. A normal build never does.
- **Build**: `cargo build --release --locked -p nuvira-app -p nuvira-update --features nuvira-app/test-updates`. The program says "NuviraHub TEST BUILD" in its log at every check for updates.
- **Sign**: `nuvira-release sign nuvira.exe --test --version X.Y.Z.N --out DIR`.
- **The release keys refuse tests**: `nuvira-release sign` without `--test` does not sign a program built with `test-updates`, nor a version that is not X.Y.Z. A package (`.deb`, `.rpm`, the Mac's zip) is not opened: there the checks are the version and, for a release, the attestation of the CI (`tools/sign-unix-updates.sh`), whose builds never have the feature.

## Version numbers

One version for the whole workspace (`Cargo.toml`), raised when a release is published, not at every change; each release is tagged `vX.Y.Z` (the tag also builds the server image with that version).

| Change since the last release | Before 1.0 | From 1.0 |
|---|---|---|
| Fixes only | patch: 0.2.**1** | patch: 1.2.**1** |
| New features, compatible | minor: 0.**3**.0 | minor: 1.**3**.0 |
| Breaks compatibility between app, agent and server (protocol, data) | minor: 0.**3**.0 | major: **2**.0.0 |

1.0.0 is the milestone of the roadmap (end of phase 5), decided with the project owner.

## Tests of 2026-10-27

- Unit tests: signature (other key or any field changed: rejected), versions, URLs, download from a local HTTP server (wrong hash or size: rejected, nothing left). Server: only the expected names, no way out of the folder, no POST, manifest not cached.
- PC-LABORATORIO with 0.0.1 and the server on the NUC publishing 0.0.2: "version 0.0.2 available" 2 minutes after start, downloaded and checked in 4 s, service stopped, program replaced and service started again in 2 s, same ID and password.
- Portable 0.0.1 on the NUC: the bar appeared, "Update" replaced the program (same SHA-256 as 0.0.2, same file name) and restarted it.
- Not yet tested on a real Windows device: waiting for a session in progress to end (tried on Linux on 2026-11-07, below).

## Tests of 2026-11-07 (Linux)

nuvira-server of this branch on the Ubuntu VM (port 21316), test version 0.16.0.1 signed with the release key (any real release is newer; the files were deleted after the test).
- Mint, agent `--ipc` run from `~/nuvira-upd` by a systemd user unit with `Restart=always` (as the user service): 2 minutes after start "version 0.16.0.1 available", downloaded and checked in 0.5 s, tried and swapped (new inode); 15 s later the agent ended, systemd started the new program, back online with the same ID; `nuvira.old` gone at that start.
- The same with a session open from the Fedora viewer: downloaded, "session in progress: the update waits for it to end"; installed at the next try 5 minutes later, after the session.
- Root's timer with the .deb on Mint: enabled and started by the postinstall; the server taken from the user's unattended access; with a `busy` file downloaded into `/var/cache/nuvira` and "session in progress: next time"; without, `apt-get` installed 0.16.0.1 (a repackaged .deb), the timer stayed active, the NuviraHub printer stayed, the download was removed.
- Unit tests: channels and file names, program replaced only if the new one starts (a broken one leaves the old in place), bundle path, /etc/passwd and unit parsing; server: the new names served, others refused.

## Test of 2026-11-09 (backup release key)

The update path signed only with the backup key, end to end. nuvira-server on the Ubuntu VM (port 21316), Mint's agent: the published 0.21.1 Linux program, run with `--ipc` from a folder of the user by the systemd user unit, pointed at that server.
- Manifest with one byte of the signature changed: "update check failed: the update signature is not valid", nothing downloaded.
- The same program as 0.21.1.1, signed with `nuvira-release sign --key <backup>`: 2 minutes after start "version 0.21.1.1 available", downloaded and checked in 0.3 s, installed (new inode); 15 s later the agent ended, systemd started the new program, same ID.
- `nuvira-release sign` with a key not built into the program refuses to sign.
The test files and the unit change were removed afterwards; the backup key was only read on the NUC, not copied.

## Test of 2026-11-09 (fixed download name)

PC-LABORATORIO's service with main (f6448b5, built on the NUC), pointed at a nuvira-server on PC-LABORATORIO itself (127.0.0.1:21196) publishing the same program as 0.21.1.3, signed with the release key. The update folder still held `nuvira-0.21.1.exe` of the previous update.
- 2 minutes after start: "version 0.21.1.3 available", downloaded and checked in 4 s as `update\nuvira-update.exe`, `nuvira-0.21.1.exe` removed, installed, service started again.
- The program still says 0.21.1, so 2 minutes later it found 0.21.1.3 again: no download (same size and SHA-256), installed from the file already there; again 2 minutes later.
- The file replaced with 18 bytes of text: at the next check downloaded again (33.8 MB) and installed.
Afterwards the manifest was removed, the service put back on alexbn.ddns.net (ID 260 905 122 as before) and the test server and files removed.

Not tested yet then: macOS (the bundle swap, signature and designated requirement check, the Screen Recording and Accessibility permissions after the swap, a standard user), the .rpm with dnf, the app's "Update" and "Restart" bars on Linux and macOS, an agent of a package install restarting after root's update. Since tried: the Mac (2026-11-10, below) and the .rpm with the agent restarting (2026-11-12 and 13, below).

## Test of 2026-11-10 (Mac installed with the .pkg)

Mac mini M2 Pro, NuviraHub 0.22.0 from the `.pkg` (app of root's), server the NAS publishing 0.22.1. The person's agent: "version 0.22.1 available", downloaded and checked, then "moving the old app aside: Permission denied (os error 13)": a folder moved into another needs write access to the folder itself, and the app is root's. So Macs deployed by the package or an MDM never updated by themselves. (The earlier macOS test, 2026-11-07, had the app dragged from the dmg, the person's.)

Fixed in main (0d56212, 0b3d0e5): the agent sees an app of root's (`RootBundle`) and leaves it to the root service, which updates it. Tried with the CI's signed and notarized package of main installed by `sudo installer`, a test nuvira-server on the Mac (127.0.0.1:21316) publishing that app as 0.22.1.1 and then 0.22.1.2 signed with the release key, the organisation's profile pointing at it:
- 2 minutes after the service started: available, downloaded and checked in 0.1 s, installed in 1.1 s, "the app was updated: starting again with the new one"; the service, the virtual keyboard daemon and the person's agent came back with the new program, same ID on the server;
- the first try left the app owned by the archive's user (`m1:staff`): `chown -R root:wheel` added; the second try kept it `root:wheel`;
- `codesign --verify --deep --strict` valid and Gatekeeper "Notarized Developer ID" after the swap.
Afterwards the profile and the server were put back (NAS) and the test files removed.

## The .rpm with dnf (Fedora, 2026-11-12 and 2026-11-13)

Fedora 44 VM, installation for the whole computer (`nuvira service deploy`), public server, root's `nuvira-update.timer` as shipped (5 minutes after the start, then every hour). Seen in the journal with nobody doing anything:
- 2026-11-12 09:02: "version 0.22.6 available on connect.nuvirahub.dev (this is 0.22.4)", "version 0.22.6 installed" 11 s later.
- 2026-11-13 12:23, the VM just started: "version 0.24.0 available (this is 0.22.6)", installed 54 s later. The package's script ran the deployment again: the person's agent restarted with the new program at 12:23:37 (`/proc/<pid>/exe` the new `/usr/bin/nuvira`, "0.24.0" in it), registered again with the same ID (462 631 005), the system service restarted at 12:23:59 and found the person's agent keeping the computer's ID.

## Test of 2026-12-01 (app left open across two updates)

W11 VM (W11-NUVIRATEST), a nuvira-server on the VM itself (127.0.0.1:21196) serving the updates, the released programs and a test build of the fix (branch `fix/update-while-app-running`, version raised to 0.99.9 for the build only), all signed with the release key as below and deleted after the test. The scenario ran by itself from a task in the signed-in user's session; the service state was sampled every 5 s.
- Released 0.99.7 installed with the service, the app opened from Program Files.
- 0.99.8 (released) published: installed 2 minutes later with the app open, which then ran from `nuvira.old.exe`; the app showed "NuviraHub 0.99.8 has been installed" with "Restart".
- The same program published as 0.99.8.1, so that the updater of 0.99.8 runs again with the app still open: at 15:02:37, 15:05:38 and 15:08:39 UTC "update failed: moving aside C:\Program Files\nuvira\nuvira.exe: Access is denied. (os error 5)", each time after stopping the service; the service was stopped for 60 s of every 180 s (the rescue task started it), and `update-blocked` was written from the second attempt. The loop of PC-LABORATORIO.
- The fixed program published as 0.99.9: at the next check (15:11:44) installed with the app still open; the old copy in use went to `nuvira.old-1796137905.exe` (marked in `PendingFileRenameOperations` for deletion at restart), 0.99.8 became `nuvira.old.exe`, the service was down less than 5 s, and the open app showed "NuviraHub 0.99.9 has been installed" with "Restart".
- With the fixed service: 0.99.9.1 published and `nuvira.exe` held open by another process without delete sharing. "update not started, the service keeps running: ... cannot be moved aside now: The process cannot access the file because it is being used by another process. (os error 32)": same service process before and after, no downtime, no rescue task. 2 minutes later "version 0.99.9.1 did not install at the last attempt: next attempt in 58 minutes"; after a restart of the service "next attempt in 56 minutes" (`update-attempts` "0.99.9.1 1 1796138100"). With the time in the file moved back an hour: the second attempt, again not started, and `update-blocked` written. The open app kept showing the "installed" bar, which comes before the blocked notice.
- `service.json` made read-only, so that the installation fails after the stop: stopped at 15:24:18, "update failed: writing ...service.json: Access is denied", "service started again on the program in place" at 15:24:19, rescue task removed.
Afterwards the VM was put back as it was (0.99.6, `nuvira.old.exe` 0.99.5, the service's configuration, policies and backup with the same SHA-256 as before, the same ID on its usual server) and the test files removed.

## Test of 2026-12-03 (Mac, official releases)

Rented Mac mini M1, macOS 27.2.1, only files of the GitHub releases (no test key): 0.99.7 installed, 0.99.8 offered by a Pro server whose console published the release's update zip, or by the public server.
- **Whole Mac** (0.99.7 package): the system service updated the app 2 minutes after it started, the person's agent came back with the same ID and macOS kept Screen Recording and Accessibility; with the 0.28.0 manifest (no publication time) it logged "updates may be held back".
- **A person's installation** (the app copied from the dmg as a download from Safari, unattended access installed): with the 0.28.0 manifest the agent wrote `update-stale` and the app connected to it showed "Updates may be held back: the newest version your server offers (0.28.0) has no publication date…"; with 0.99.8 offered the agent replaced the app in 2 minutes, the notice gave way to "NuviraHub 0.99.8 has been installed" with Restart, same ID and no keychain question. The same from the public server over `https://connect.nuvirahub.dev/nuvira/update/` (0.99.7 → 0.99.8 in 4 s after the check). Removing unattended access and the app and installing both again from the dmg kept the ID with no keychain question: the Developer ID app keeps its Keychain device key across updates and reinstalls.

## Code signing

- Code signing of the program: Certum Open Source Code Signing in the cloud, issued 2026-11-02 to "Open Source Developer Alessandro Blason" (valid until 2027-11-02, RSA 3072). SimplySign Desktop must be connected on the build machine (code from the SimplySign app on the owner's phone); the certificate is then in the user's store and `tools/sign-code.sh` signs with Certum's timestamp (about 5 s per file, no prompts). It is called by `build-setup.sh` and `publish-update.sh` (before the update signature, which covers the final bytes). `NUVIRA_UNSIGNED=1` skips it.
- Customised installers (Pro): the profile appended after the signature made Windows take the program for unsigned. The Pro generator now puts it inside the certificate table, as padding of the signature (both lengths updated, the signed bytes unchanged); the file still ends with the magic, so the app reads it as before. Verified with a program signed by Certum: signature valid for `Get-AuthenticodeSignature` and `signtool verify /pa`. Only Windows' optional strict check (`EnableCertPaddingCheck`, off by default) would refuse it.

## To do

- The open server could fetch new versions from GitHub Releases by itself, as the NuviraHub Pro console does (Settings → Updates, [deploy/README.md](../deploy/README.md)).
