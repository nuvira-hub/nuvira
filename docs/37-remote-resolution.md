# NuviraHub — Remote resolution adapted to the window

[← Index](README.md)

During a session the screen of the controlled computer can take the size of the technician's window, as Remote Desktop does: no shrinking, no black bands, text at its real size. At the end of the session the screen goes back to its own resolution.

- **From the viewer.** The toolbar button with a screen and two corners turns it on and off; it appears only when the agent can do it and the session allows it. It starts off (choice of 2026-11-09: whoever sits at the remote computer should not see the screen change unless the technician wants it); the viewer remembers the last choice (`viewer.json` in its data folder, `adapt_resolution`). `nuvira-viewer --adapt-resolution` turns it on for one session (tests).
- **From the web client.** Button "Adapt resolution" in the toolbar of the page, remembered by the browser (local storage). The area is the page's drawing area in device pixels; full screen in the page counts too.
- **When the window changes.** The request leaves once the window has kept its size for 0.8 s (while it is dragged the remote screen would change at every step). Changing screen (1, 2, …) puts the previous one back and adapts the new one; with "All" the resolution is not changed. A minimised window asks for nothing.
- **What the screen becomes.** A screen takes only its own modes (a real monitor has a few: 1280x1024, 1280x720, 1024x768, …), so "the window's size" becomes the mode that fills the window best: among the modes at most 15% larger than the window, the one that shows the most pixels once fitted in it, a shrunk mode counting a little less, then the shape closest to the window's (`nuvira_capture::resolution::choose`). With few modes the one just larger is usually better than the largest that fits: for a 1280x720 window on Mint's virtual screen, 1360x768 (shrunk by 6%) rather than 800x600. When every mode is larger than that (a small window, or a Mac's Retina screen whose modes are all large), the shape closest to the window's comes first (aspect ratios within 3% count as the same shape: 1366x768 and 1360x768 are 16:9, 16:10 and 4:3 are other shapes), then the smallest mode of that shape: a 600x338 window takes 1280x720 on a monitor whose smallest mode is 800x600, and a 16:9 window on the Mac's Retina screen of 2026-12-03 takes 1920x1080 rather than 1600x1200 (until 2026-12-03 the smallest mode was taken, whatever its shape). Modes below 800x600 are left out when the screen has larger ones. If the best mode is the current one nothing changes.
- **Back.** The screen goes back to its own resolution when the technician turns the button off, when the person at the computer switches it off, when the session ends however it ends (closed, connection lost), and, if the agent itself was killed, when it starts again.
- **At the remote computer.** The strip of the app has a switch "Screen resolution" among the session permissions ([32-session-permissions.md](32-session-permissions.md)): switched off, the screen goes back at once and the viewer is told; switched on again, the viewer asks again by itself.
- **Forbidding it.** On a NuviraHub Pro server an administrator forbids it for every device with the rule "No change of the screen resolution" (web console → Rules, or app → Administration), `Policy.no_resolution`, or for single accounts and book members in their permissions. The agents then do not announce it and the button does not appear.

## Systems

| System | How | Put back if the agent is killed |
|---|---|---|
| Windows | `ChangeDisplaySettingsEx` on the screen's device (`\\.\DISPLAY1`), same colour depth, the same refresh rate when the mode has it; never `CDS_UPDATEREGISTRY`, so the mode saved in the registry stays the person's | The agent writes the changed screens in `resolution.txt` in its data folder (`C:\ProgramData\nuvira` for the service); when it starts again it puts each back to the registry mode and deletes the file |
| macOS | `CGConfigureDisplayWithDisplayMode` with `kCGConfigureForAppOnly`, among the usable modes with the same pixels per point as now (a Retina mode stays Retina) | macOS itself restores the screen when the agent process ends, however it ends |
| Linux X11 | XRandR: the CRTC of the streamed monitor's output (RandR names a monitor after its output; with one screen, the one output turned on) gets a mode of that output, the X screen is resized around it (grown first, shrunk after, as `xrandr` does), under a server grab | `resolution.txt` keeps the output's name and size; put back when the agent starts again |
| Linux Wayland, GNOME | `org.gnome.Mutter.DisplayConfig`: `ApplyMonitorsConfig` as *temporary* (not saved by GNOME) with the monitor at the streamed screen's position in the new mode, the scale kept when the mode takes it, the closest it takes otherwise. With several monitors the others stay where they are if GNOME accepts it (it refuses overlaps and monitors that do not touch), else those right of and below the changed one follow its edges; all in a row only when neither works. Going back, the whole layout of before is applied: places, scales, rotation, primary monitor and modes; if the monitors changed meanwhile (one unplugged, another one adapted by another session) only the adapted one goes back. A monitor mirrored on another one is refused ("this screen is mirrored on another one"). Offered when GNOME allows it (`ApplyMonitorsConfigAllowed`). After the change the capture opens a new portal or Mutter session (the screens' sizes are the session's) and the input follows it | `resolution.txt` keeps "gnome CONNECTOR W H \| LAYOUT", the layout of all the monitors (up to 0.99.22 without it: such a line is still read, and puts back the size); put back when the agent starts again |
| Linux Wayland, other desktops | Not available: the agent does not announce it | — |

Not done: rotated screens under X11, KDE Plasma on Wayland.

**Windows sign-in, lock and Ctrl+Alt+Del screens (since 0.99.17).** These screens are on the `Winlogon` desktop. A change made from a thread of another desktop fails there (`DISP_CHANGE_FAILED`), so a session ending on one of them left the screen at the technician's resolution (PC-LABORATORIO, 2026-12-15, 2 times out of 2). The change now runs on a thread of its own moved to the desktop receiving input. If putting the screen back still fails, the mode saved in the registry (the person's own) is put back instead; if that fails too, the screen stays in `resolution.txt` and the next start of the agent tries again. At the sign-in screen DXGI is often refused and the agent captures through GDI: up to 0.99.16 those screens had no device name ("screen N") and the change was refused with "resolution not available" (seen on a Windows 11 laptop); GDI screens now carry their device names (`\\.\DISPLAY1`), so the resolution can be adapted with GDI capture too. Tried on 2026-12-15 on PC-LABORATORIO (Windows 10): put back at the sign-in screen 2 times out of 2, with GDI capture forced 3 out of 3 and through the service 3 out of 3, at the Ctrl+Alt+Del screen 3 out of 3 from the app and once from the web client; on a Windows 11 laptop at the sign-in and lock screens.

Tried on Wayland 2026-11-14 (Ubuntu VM, GNOME 50, portal): a 1280x720 viewer area took the monitor from 1280x800 to 1360x768, clicks landed where aimed at the new size, 1280x800 came back at the end of the session.

After a change the agent stops the capture and opens the same screen again, as when the technician picks another screen: new video format, list of screens and input area. DXGI refuses the duplication for a moment after a mode change (`E_ACCESSDENIED`), X11 gives one `BadMatch`: the capture retries every half second and goes on by itself.

## Protocol

- `Hello.resolution` (agent): it can change the resolution (not in view-only mode, with a synthetic image, on Wayland, or with the rule).
- `SetResolution { width, height }` (viewer): the size of the drawing area in pixels; `0x0` puts the screen back.
- `ResolutionState { width, height, adapted, error }` (agent), after every `SetResolution`: the size now, whether the session changed it; `error` is an `@agent.resolution_*` key.
- `Permissions.resolution`: allowed now; `"resolution"` in `switched_off` when the person at the computer switched it off.
- `Policy.no_resolution` (server rules and session limits, bit 11 of the limits in the Pro server).

Older agents do not announce it, older viewers never send `SetResolution`: nothing changes for them. One session at a time changes a screen: a second one is refused with "another session has already changed the resolution of this screen".

## Tests of 2026-11-09

On PC-LABORATORIO (Windows 10, a 1280x1024 monitor with modes up to that), Mint 22.3 X11 (virtual screen, many modes), the NAS server and the Pro test server on the Ubuntu VM:

- Tool `cargo run -p nuvira-capture --example resolution` (list, fit, leave, recover) on PC-LABORATORIO and Mint: modes read, changed and put back; a run left changed was put back by `recover`.
- Agent on PC-LABORATORIO in the user's session, viewer on Mint with `--adapt-resolution`: 1280x1024 → 1280x720 for a 1280x720 window; window made 1100x728 and maximised: the remote screen followed each time; viewer closed: back to 1280x1024 when the session ended. Agent killed during a session: the screen stayed at 1280x720, and the agent started again put it back at once.
- The same with the installed service (agent as SYSTEM in the user's session, temporary password accepted in the app): changed, then the agent process killed: the service started it again and it put the screen back.
- Agent on Mint, viewer on PC-LABORATORIO: 1280x800 → 1360x768 for a 1280x720 window (after the first tests 800x600 was chosen: the rule then took the largest mode that fits, changed to the one above); the toolbar button clicked off: back to 1280x800.
- Switch of the person at the PC (local channel of the agent, `{"command":"switch","name":"resolution","on":false}`): back to 1280x800 at once, the viewer said "Switched off at the remote computer: Screen resolution"; on again: 1360x768 again without touching the viewer.
- Rule "No change of the screen resolution" set through the console API of the Pro test server: the agent received it while connected; the next session had no button and the screen stayed as it was.
- Web client in Chrome on PC-LABORATORIO towards Mint, through the Pro test server: off at the start; button on with a page of about 1264x840: "Remote screen at 1280x800" (already the best mode); full screen in the page (1280x985): 1280x960; button off: back to 1280x800.

macOS, 2026-11-10 (Mac mini M2 Pro, macOS 27.2.1): it did not work before three fixes, then the change, the end of the session, `kill -9` of the agent and a Retina mode all worked; see [33-macos.md](33-macos.md), "Tests of 2026-11-10". The modes are read with `kCGDisplayShowDuplicateLowResolutionModes` (the Retina ones), only valid and safe modes are used, and each mode is retained (core-graphics 0.25 does not).

Tried on a laptop panel 2026-11-26 (Lenovo i7-8550U, Ubuntu 26.10 live, GNOME on Wayland, Mutter direct session): the built-in eDP-1 panel offers 1366x768 (native) plus 1280x720, 1024x768 and 800x600. A 1280x720 viewer area took it to 1280x720, the capture opened a new Mutter session at that size, and 1366x768 came back at the end of the session.

The same panel under Windows 11 (same day): 1366x768 to 1280x720 for a 1280x720 viewer area (Media Foundation encoder at the new size), 1366x768 back at the end of the session.

Two monitors on Windows, 2026-12-01 (PC-STUDIO-NUC, Windows 11, Intel graphics, two 1920x1080 monitors side by side, primary on the left; viewer on PC-LABORATORIO with `--adapt-resolution` and the test option `--actions`), the layout read every 200 ms with `EnumDisplaySettings`:

- Screen 1 adapted to 1280x720 for a 1280x720 area: Windows moved the second monitor from 1920,0 to 1280,0 by itself (no gap); put back, both at their positions again, 1920x1080, same refresh rates (59 and 60 Hz).
- Switch to screen 2: screen 1 put back, screen 2 adapted (1920,0 1280x720); switch to "All": screen 2 put back, no change ("All" is never adapted); back to screen 1: adapted again; button off: put back.
- The agent killed with screen 2 at 1280x720: `resolution.txt` held `\\.\DISPLAY4`, the screen stayed changed; the agent started again put it back at once and removed the file.
- With privacy mode on: see [24-privacy-mode.md](24-privacy-mode.md) (the black windows follow the new layout).

Shape first when every mode is too large, 2026-12-03, with the `resolution` tool (`fit W H`, the function a session calls, then back): on PC-LABORATORIO (Windows 10, 1280x1024 monitor, modes from 800x600) a 600x338 area took 1280x720, 600x375 took 1280x800, 600x450 took 800x600 (800x600 for all three before), and 1280x1024 came back each time; on Mint's X11 virtual screen (1920x1080) the same areas took 1360x768, 1280x800 and 800x600, and 1920x1080 came back. Unit tests with the mode lists of PC-STUDIO-NUC's two monitors, Mint's screen and the Mac's Retina screen (`nuvira_capture::resolution` tests). Not tried: a full session with a viewer window that small (the change is only in the choice of the mode, which the tool exercises), and macOS (no Mac rented; the Mac's mode list is in the unit test).

Not tried yet: an NVIDIA or AMD driver on Windows; two monitors on macOS; on GNOME the layout put back with several monitors and with scales other than 100% (unit tests of the layouts only).

## Tests of 2026-12-05 on macOS (rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

Every mode larger than the window: a Mac on a Retina mode (its list in pixels) towards a 1264x720 window took 1920x1080 (16:9), not 1600x1200; a Mac window of 618x315 towards a Windows computer whose modes start at 800x600 took 1280x600, the closest shape. A resolution changed at the Mac during a session is now followed (before, the capture kept the old size and the mouse landed off the screen): within about a second the window gets the new size and the mouse lands where the technician points, at 1920x1080, 1280x720 and 1280x720 Retina.

## Tests on a real screen

`cargo test -p nuvira-capture --test resolution -- --ignored` with `NUVIRA_TEST_SCREEN=1` and `NUVIRA_TEST_RESOLUTION=1`, in the person's session of a test machine: it changes the resolution and puts it back. Without `--ignored` the tests that need a desktop (this one, `--test screen`, and `--test gnome` of `nuvira-portal`) show as ignored, not as passed.
