# NuviraHub — macOS installation for the whole Mac (MDM: Jamf, Intune, Kandji, Mosyle)

For organisations that manage their Macs with an MDM: `nuvira-macos.pkg` and a configuration profile, and the Mac can be reached with a permanent password from then on, with the Mac's own ID. It is the Mac side of the Windows MSI package and policies ([30-msi-deployment.md](30-msi-deployment.md)) and of the Linux installation for the whole computer ([34-linux-deployment.md](34-linux-deployment.md)).

## The package

`nuvira-macos.pkg` (built by `tools/package-macos.sh` next to the `.dmg`) puts NuviraHub.app into /Applications and runs, as root:

```text
/Applications/NuviraHub.app/Contents/MacOS/nuvira service deploy
```

The same command can be run by hand or by a script, with the options of Linux: `--server`, `--server-key`, `--password-hash` (from `nuvira service password-hash`) or `--password-file`, `--profile`; `deploy --remove` removes it, and quits NuviraHub wherever it still runs (the app hidden in the menu bar or open, in every person's session, and its viewers), as the other remote-control programs do on removal. Options are read as on Linux (`--name=value` too, unknown or repeated options and a password file under 8 characters refused, the server printed at the end: [34-linux-deployment.md](34-linux-deployment.md)); tried on macOS on 2026-11-20 (review lot 22, Mac rental). Without options a first installation uses the public server and generates a password (printed once, in the installer's log); later ones keep what is in place.

- **Signed and notarized.** MDMs want a package signed with a *Developer ID Installer* certificate (not the *Application* one of the app). The CI signs and notarizes it when the certificate is in the secrets `MACOS_INSTALLER_P12` and `MACOS_INSTALLER_PASSWORD`; without them the package is built unsigned (`sudo installer -pkg nuvira-macos.pkg -target /` takes it, an MDM does not).
- **Never older over newer.** The automatic updates replace the app in /Applications; the package does not put an older one over it (`BundleIsVersionChecked`), and its script then runs `deploy` with the app in place.
- **A failure stops the installation**, so that the MDM reports it.
- **A device key of another signer.** The Mac's key is protected with the System keychain for the app that made it. A copy signed by someone else (a test or self-built build, then the official package, or the other way round) cannot open it: `deploy` gives up after 30 s and the installation fails with "the Mac's device key … could not be opened within 30 s" in `/var/log/install.log` (before, the script waited without end and the installer hung). Install that copy's package again, or move `/Library/Application Support/NuviraHub/device.key` aside and install again: the Mac gets a new ID. Releases of NuviraHub share one signature and are not concerned.

## What is installed

| What | Where | For |
|---|---|---|
| Device key, password hash, settings | `/Library/Application Support/NuviraHub` (root only) | the Mac's ID |
| LaunchDaemon `io.github.nuvira-hub.nuvira.managed` | `/Library/LaunchDaemons` | follows the person in front of the Mac, the profile, the Pro customisation |
| LaunchAgent `io.github.nuvira-hub.nuvira.managed-agent` | `/Library/LaunchAgents` | the agent in each person's desktop session, as that person |
| Sign-in screen's agent, virtual keyboard, printer | as with the person's own installation ([33-macos.md](33-macos.md)) | sign-in screen, lock screen, remote printing |
| State for the app | `/Library/Application Support/io.github.nuvira-hub.nuvira/managed.json` (readable by all, no password) | "Installed by your organisation", server fixed |
| Pro customisation | the same folder, `branding.json` | name, logo, colours, contacts of the profile |

**One agent at a time.** The daemon follows the console user (`SCDynamicStoreCopyConsoleUser`: the person in front, also with fast user switching). To that person it hands a copy of the key, the server and the hash in `/var/run/nuvira-session-<uid>` (theirs only, gone at the next restart) and starts the system's LaunchAgent in their session (`launchctl kickstart`, or `bootstrap gui/<uid>` when it was installed while they were signed in). When another person comes to the front, that copy is removed and the agent stopped (without the copy it ends at once and launchd leaves it). When the agent of the person in front ends by itself with a clean exit (a quit from Activity Monitor, `kill`), which its job does not start again, the daemon does within about 10 seconds (checked every 5 s, seen down twice; as `Restart=always` on Linux). At the sign-in screen the sign-in screen's agent has the same ID.

**Permissions.** The agent is the program inside the app's bundle, so the Screen Recording and Accessibility permissions, which macOS keeps for the whole Mac, hold for every person. A profile can allow Accessibility, not Screen Recording (Apple): someone at the Mac allows it once in System Settings → Privacy & Security → Screen & System Audio Recording; with the profile below a standard user may do it.

**A person's own installation** (Install in the app) gives way: at the first start of the system's agent in their session their LaunchAgent is unloaded and removed (same ID, it would take it back).

## The configuration profile

`deploy/macos/nuvira.mobileconfig` is an example with four payloads, to be adapted (values, new UUIDs) and sent by the MDM:

1. **NuviraHub's settings**, managed preferences of `io.github.nuvira-hub.nuvira`: `Server`, `ServerKey`, `PasswordHash`, `Profile` (the keys of the Windows policies) `NoTray` (boolean: no menu bar icon except during a session, [53](53-tray-icon.md)), `ErrorReports` and `ErrorReportsProject` (`on`, `off` or `user`, or a boolean: the crash reports to the Mac's NuviraHub server and also to the NuviraHub developers, above the person's choice in the app, [54](54-error-reports.md); the pkg has no page, so without them the app asks the person once at its first start) and `Keyboard`: `iso`, `ansi` or `auto` (the default, what macOS reports). A Mac without a keyboard of its own (Mac mini, Mac Studio) reports ANSI, so with an ISO layout (Italian, German, French…) the key left of 1 and the one left of Z come out swapped: set `iso` there. It wins over `NUVIRA_MAC_KEYBOARD` for every agent of the Mac (the app's, a person's own installation, the managed one, the sign-in screen's), read when the agent starts; in the managed installation a change starts the person's agent again, elsewhere it counts from the agent's next start. The agent's log says which: `Mac keyboard type iso=… forced=…`. In Jamf: Application & Custom Settings; in Intune: Preference file. They arrive in `/Library/Managed Preferences/io.github.nuvira-hub.nuvira.plist`; without an MDM an administrator can write the same keys with `sudo defaults write /Library/Preferences/io.github.nuvira-hub.nuvira Server nuvira.example.com` (the MDM's win). Only files of root's count.
2. **Privacy (PPPC)**: Accessibility allowed for the app (its code requirement, team 2T2G3ULLTF); Screen Recording left to a standard user.
3. **System extension**: Karabiner's driver extension for the virtual keyboard (team G43BCU2T37) allowed beforehand: the agent asks macOS to load it at its first start and it loads with no click.
4. **Background items** (`com.apple.servicemanagement`): NuviraHub's and the driver's items cannot be switched off in Login Items.

The daemon reads the settings at start and every minute: when they change it starts again (launchd, within 5 seconds) with them, and the person's agent with it. Removing a key (or the whole profile), as on Windows and Linux (decision of 2026-12-04):

- **`Server` (with `ServerKey`, as a pair) and `PasswordHash` keep their last value on the Mac**: removing the key keeps the last value, otherwise the Mac would no longer be reachable by the technicians. They are saved with the daemon's settings in `/Library/Application Support/NuviraHub`. To change them, set a new value in the profile, or remove the keys and run `sudo nuvira service deploy --server HOST --server-key FINGERPRINT`.
- **Every other key** (`Profile`, `Keyboard`, `NoTray`, `ErrorReports`, `ErrorReportsProject`, and those to come) works as a classic Group Policy: removing it brings back the local setting. `Profile`: the installation's own (`deploy --profile`), whose customisation is fetched again, or none (`branding.json` goes); `Keyboard`: the agent's own `NUVIRA_MAC_KEYBOARD`, otherwise what macOS reports; `NoTray`: the menu bar icon is shown again; `ErrorReports`, `ErrorReportsProject`: the person's choice in the app (not tried on macOS). Installations of versions before this change saved the profile's `Profile` over their own: there it stays as the local one until `deploy --profile` sets another. Not tried on macOS (no Mac at the time of the change).

## The app on such a Mac

Settings → Unattended access shows "Installed by your organisation for the whole computer…", with no Install or Remove; the server cannot be changed.

## Limits

- After a restart the Mac shows the sign-in screen (reachable); FileVault's unlock before macOS starts is not.
- The lock screen of a signed-in person: as with the person's own installation, no picture, typing through the virtual keyboard ([33-macos.md](33-macos.md)).

## Tests of 2026-11-08 on the Mac mini (macOS 27.2)

Package of the CI (unsigned: no Installer certificate yet), NuviraHub 0.17.0 in /Applications before, viewer on the NUC through alexbn.ddns.net:
- Settings without an MDM: `sudo defaults write /Library/Preferences/io.github.nuvira-hub.nuvira Server alexbn.ddns.net` and `PasswordHash`; `sudo installer -pkg nuvira-macos.pkg -target /`: installed, the daemon handed the copy to m1 (`/var/run/nuvira-session-501`), the system's LaunchAgent loaded in his session (installed while he was signed in: `bootstrap gui/501`), registered as 362 492 018; the viewer got in with the password of the preferences and saw the desktop (the Screen Recording permission of the app held). The app, started again, showed the Mac's ID and the server.
- Without the profile macOS asked to allow Karabiner's driver extension (expected: the profile's system extension payload allows it beforehand; not tried).
- A new `PasswordHash`: within the minute "the organisation's profile changed", started again by launchd, the agent with it; in with the new password.
- `deploy --remove`: daemon, agents' jobs, copy and state file gone, `/Library/Application Support/NuviraHub` kept; the package again: same ID.
- m1's own installation (`nuvira service install`, ID 660 850 769) and then the package: his LaunchAgent unloaded and removed, one agent left with the Mac's ID.

Later the same day, viewer on PC-LABORATORIO, a second (standard) account `nvtest` made with `sysadminctl`:
- m1 signed out: the daemon removed his copy and stopped his agent ("the person is no longer in front of the Mac"); the sign-in screen's agent took the Mac's ID and the viewer saw the sign-in screen with the managed password, and clicked the list of accounts open.
- Automatic login of `nvtest` and a restart: the daemon handed the ID to uid 503 and the system's LaunchAgent registered as 362 492 018 in that session; the viewer saw nvtest's desktop at once (the Mac-wide Screen Recording permission held, no Setup Assistant). macOS showed that person once "nuvira is requesting to bypass the system private window picker" (Allow / Open System Settings): a click from the viewer on Allow closed it, and input worked as nvtest (the Accessibility permission held as well). So a new person at a managed Mac can be helped from the start, the first session begins with that prompt.
- Back to m1's automatic login: ID handed to uid 501 again.
- Keyboard from the Windows viewer of the NUC (Italian keyboard), typed by a person into TextEdit: with the Mac on "U.S." the accented keys gave `[;'\§±` (by position, as expected); on "Italian – Pro" `èòàù` right, but `<`, `>` and `\` swapped (the Mac mini has no keyboard, so macOS reports ANSI); with `NUVIRA_MAC_KEYBOARD=iso` added by hand to the system's LaunchAgent all right. The left Alt of the PC is Option: Alt+è / Alt++ gave `[` `]`, Alt+Shift+è / Alt+Shift++ `{` `}` (as "Italian – Pro" has them); the Windows key is Cmd (Cmd+click selected several files in the Finder). AltGr+è typed nothing: Windows sends AltGr as left Ctrl + right Alt, so the Mac got Ctrl+Option; the viewer on Windows now lets that Ctrl go towards a Mac (`AltGrFix` in client/viewer/src/lib.rs) and AltGr gives what Option gives. The managed installation now has the `Keyboard` key in the managed preferences for it.
- With nvtest the agent's encoder test chose OpenH264 (5.0 ms against 8.6 ms for VideoToolbox from RAM): a choice, not an error.

Release 0.20.1, the signed package of the CI (Developer ID Installer, notarized: `spctl --assess --type install` "Notarized Developer ID"), with `sudo installer` over the managed installation: upgraded, ID and settings kept. It showed that the agent of the person in front, ending to start again with the new program, exited with 0, which the LaunchAgent (`SuccessfulExit` false) does not restart: the Mac stayed unreachable until the next sign-in. Fixed in 0.20.1 (exit code 3); checked by replacing the program under a running 0.20.1 agent: "restarting with the new one", exit 3, started again by launchd in 2 s with the same ID. An agent of 0.20.0 or older still ends for good at that first upgrade (0.20.0 was not published).

The `Keyboard` key (branch mac-keyboard-policy, package of the CI over 0.20.1), with `sudo defaults write /Library/Preferences/io.github.nuvira-hub.nuvira Keyboard …`: `iso` gave the agent of the person in front `NUVIRA_MAC_KEYBOARD=iso` (also in their `agent.json`); deleting the key, then `ansi`, then `iso` again each started the agent again within about a minute with no variable, `ansi`, `iso`. Mind for tests: `launchctl kickstart -k` does not read the job's property list again, so a variable added by hand stays in the loaded job until `bootout` and `bootstrap` (or signing out). Then (package of the CI with the key read at the program's start) an agent started by hand in m1's session, without the variable, with the Mint viewer moving the mouse: `Mac keyboard type iso=true forced="iso"` with the key, `iso=false forced="no"` without it. The sign-in screen's agent with the key was not tried (it reads it at every start, as the variables of `signin.env`).

Not tried then: an MDM and the profile (PPPC, system extension, background items), typing a password at the sign-in screen of the managed installation (the viewer's `--type-keys` stalled after a few letters on a nearly still sign-in screen and was not followed up), fast user switching with both people signed in, the Pro profile. The profile by hand and the typed password: see the test of 2026-12-03 below.

## Test of 2026-11-13 (settings before the package, release 0.25.0)

A Mac mini M1 with macOS 27.0 and nothing of NuviraHub: `Server`, `ServerKey` and `PasswordHash` written with `sudo defaults write /Library/Preferences/io.github.nuvira-hub.nuvira …`, then `sudo installer -pkg nuvira-macos.pkg -target /`. The package's script printed only "NuviraHub installed for the whole computer" (`/var/log/install.log`): no made-up permanent password any more (before 0.25.0 one was printed and did not work, the settings' hash replacing it). The person's agent registered on the settings' server (ID 376 589 722) and the viewer got in with the settings' password.

## Test of 2026-12-03 (official 0.99.7 package, profile by hand, rented Mac mini M1, macOS 27.2.1)

The Mac was enrolled in its provider's MDM (Scaleway's MicroMDM), which we could not use, so the example profile was installed by hand (System Settings → General → Device Management after opening the file; `profiles install` says the tool no longer installs profiles), values filled in (the test Pro server, its key, a password hash, `Keyboard` `iso`, new UUIDs):

- **By hand only the settings payload is accepted.** The whole profile, and each of the PPPC, system extension and background items payloads alone, were refused with "The profile must originate from a user approved MDM server". The settings payload alone was installed: `/Library/Managed Preferences/io.github.nuvira-hub.nuvira.plist` with the keys (and `_manualProfile`), read by the installation as an MDM's. Without the other payloads: Screen Recording and Accessibility are allowed by someone at the Mac, Karabiner's driver extension is allowed by a click (on this Mac it was already allowed, so its silent activation by a profile could not be seen), and macOS shows "App Background Activity" notices for the items (switchable in Login Items). `sudo profiles remove -identifier …` removes a profile installed by hand.
- **The package** (official 0.99.7, Developer ID Installer, notarized) with `sudo installer` in 5 s: the script printed only "NuviraHub installed for the whole computer", the person's agent registered on the profile's server with the Mac's ID, the app showed "Installed by your organization for the whole computer" and the server "set by your organization"; the profile's `Keyboard` reached the agent (`iso=true forced="iso"`).
- **Permissions after other builds:** on this Mac self-signed builds with the same bundle ID had been allowed before. The switches in Screen & System Audio Recording and Accessibility showed NuviraHub on, but macOS refused both to the official app (a different signature), and switching them off and on did not change that; `tccutil reset ScreenCapture io.github.nuvira-hub.nuvira` (and `Accessibility`), then allowing again at macOS's own question, did. Only Macs that ran differently signed builds meet this.
- **Password typed at the sign-in screen:** m1 signed out, the sign-in screen's agent took the Mac's ID; the Linux viewer (0.99.8) clicked the password field and typed the password and Enter with `--type-keys`: m1 signed in 6 s later, the system service handed the ID to m1's agent, which a new session reached on the desktop. With 0.99.8 the viewer then stayed on the last picture of the sign-in screen until it was closed: the reconnection after a sign-in through NuviraHub comes with the next release (it is in main).
- **Update by the system service** from 0.99.7 to 0.99.8 (the Pro server publishing the GitHub release's signed files through its console): 2 minutes after the service started, installed in 2 s, the app root's again and still notarized, the Mac's key unchanged, the person's agent back with the same ID 8 s later, Screen Recording and Accessibility kept, and the open app offered "NuviraHub 0.99.8 has been installed" with Restart. With a manifest without a publication time served instead, the service logged "updates may be held back" (it does not tell the app, as written in [19-updates.md](19-updates.md)).
- `deploy --remove` as before (the Mac keeps its ID and settings).

Still not tried: a real MDM (PPPC, the driver extension allowed beforehand, background items), fast user switching with both people signed in, the Pro profile.

## Test of 2026-12-05 (package of main, rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

Managed preferences written with `sudo defaults write /Library/Preferences/io.github.nuvira-hub.nuvira …`, then the package: the person's own installation removed, the daemons, the managed agent and the LaunchAgent `app-at-login` in place; after a restart with automatic login the app started hidden. Keys removed one by one (the mixed rule): `Server`, `ServerKey`, `PasswordHash` kept on the Mac (the old password still worked), `Profile` (customisation taken away), `Keyboard` (`NUVIRA_MAC_KEYBOARD` gone from the agent) and `NoTray` (icon back) back to the local setting within a minute; `ErrorReports` and `ErrorReportsProject` as in [54](54-error-reports.md). `nuvira service deploy --password-hash` changed the password (the old one refused). `deploy --remove` kept the ID and the settings. Not tried: the same with the settings payload installed by hand.
