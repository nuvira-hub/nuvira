# NuviraHub — Session toolbar

[← Index](README.md)

## How it is built

Dark bar at the top centre of the session window (`client/viewer/src/toolbar.rs` and `toolbar.html`):

- it is a WebView (WebView2 on Windows, the wry library, the same one Tauri uses) that is a child of the session window. It works with both of the viewer's drawing modes (wgpu and CPU), and the HTML can be reused in the future web client;
- clicks reach the viewer as messages (`window.ipc.postMessage`), and the state goes back to the page with `nuvira.update({...})`;
- after every click the keyboard goes back to the session; the mouse over the bar does not reach the remote PC;
- the labels come from `client/i18n` in the interface language (D15);
- WebView2 data is stored in `%LOCALAPPDATA%\nuvira\WebView2` (next to the program, for example in Program Files, it often cannot write).

## Content

| Item | Function | Where it acts |
|---|---|---|
| Dot, name, fps and latency | Green: direct connection; orange: through the server's relay | viewer |
| 1, 2, …, All | Screen to transmit (only if the agent has more than one); "All" streams every screen at once, laid out as in the remote virtual desktop (gaps black). Composed in RAM: on the NUC two 1080p screens make 3840x1080 at ~19 fps with software encoding; tested by the user from the laptop | agent: `SelectDisplay` (65535 = all) |
| Quality ▾ | A drop-down menu: Balanced, Sharp, Smooth, each with what it does and a tick on the current one (arrows, Enter, Esc; a click elsewhere closes it) | agent: `SetQuality` |
| Ctrl+Alt+Del | Same as Ctrl+Alt+End (see [14-phase3-service.md](14-phase3-service.md)) | service |
| Eye | View only: mouse and keyboard are not sent | viewer |
| Screen with a slash | Privacy mode: the remote screen turns black and its mouse and keyboard are blocked (see [24-privacy-mode.md](24-privacy-mode.md)); only when the agent has it | agent: `SetPrivacy` (Windows) |
| Two arrows | TCP tunnels (Pro, see [26-tcp-tunnel.md](26-tcp-tunnel.md)); only when the agent offers them | agent: tunnel streams |
| Key | Saved credentials (S6, Pro): a window listing the credentials the technician's account may use on this computer (name and user name, never a password), with "Type password", "Type user name and password" and "then press Enter"; the viewer sends only the credential's ID to the server, on an API connection signed in with the app's account token. Without a sign-in the window says to sign in to the Pro account in the app. The agent's outcome is a notice ("Typed: name" / "Not typed") and a recording event | server: `CredentialsFor`, `UseCredential`; agent: `CredentialState` |
| Prompt | Opens a remote terminal window (see [25-remote-terminal.md](25-remote-terminal.md)); only when the agent offers it | agent: terminal stream |
| Chat, Send file | See [16-clipboard-chat-files.md](16-clipboard-chat-files.md) | viewer, agent |
| Camera | Screenshot: the picture on screen saved as PNG in the user's Pictures folder + `NuviraHub` (`XDG_PICTURES_DIR` on Linux), named like the recordings (`NuviraHub 2026-11-15 16.22.10 PC-NAME.png`), with the remote pointer drawn where it is; written on a thread of its own, then a message with the folder. The PNG has the size the picture arrives with: fitted to the window it is the scaled picture, at real size (1:1) the remote screen's own. Works with every decoder (the hardware ones' picture is read back from the GPU). Web client: the same button downloads the canvas as PNG. Tests: `--screenshot-after SECONDS` | viewer |
| Power | Restarts the remote computer after a confirmation, then waits for it and connects again (see [27-remote-restart.md](27-remote-restart.md)); only with unattended access | agent: `Restart` |
| Screen with two corners | The remote screen takes the window's size, as close as its modes allow, and goes back at the end (see [37-remote-resolution.md](37-remote-resolution.md)); off at the start, remembered; only when the agent can | agent: `SetResolution` |
| Real size | 1:1 instead of fitting the window; the image follows the mouse, so moving it from one edge of the window to the other crosses the whole remote screen. `--actual-size` starts in this mode. The window opens in it by itself, sized to the remote screen in physical pixels, when the whole window (frame included) fits the work area of its monitor (Windows: without the taskbar; macOS: the visible frame, not tried yet; Linux: the window manager's work area, or the monitor less 80 px); it follows another screen or resolution there until the window is resized by hand, full screen or this button is used, and never while the remote resolution adapts to the window. A later screen that does not fit (another screen, "All", a reconnection) puts the fit back and gives the window the size it had before it took a small screen's size. Its tip, and in the View menu the line under "Real size (1:1)", says what a click does: off "move the mouse to see the rest of the screen", on "click to fit the screen to the window again" (until 2026-12-16 the line said only "fit to the window" while real size was on, which read as the current state). Checked in the Mac viewer's View menu on 2026-12-16 (English and German, both states): the lines fit the menu; the German one first written was cut off, so the off line is at most about 44 characters in every language. | viewer |
| Full screen | Enters and leaves | viewer |
| Arrow | Shrinks the bar to a tab; a click opens it again. The tab can be dragged along the top edge, with the mouse or a finger, when it covers something; its place (a share of the window's width) is kept for the next sessions in `viewer.json` (`tab_position`). On Windows a finger's distance is taken in the page plus how far the viewer has moved it (WebView2 keeps the page's origin of when the finger went down). On Linux the drag is followed in GTK, not in the page: WebKitGTK loses some presses and gives wrong screen coordinates while the view moves | viewer |
| X | Closes the session | viewer |

## View, Tools and Actions (2026-11-28)

The bar grew to some twenty buttons, so the occasional ones are grouped in three drop-downs:

- **View ▾**: the quality (Balanced, Sharp, Smooth), the screens (1, 2…, All), adapt the remote resolution, real size.
- **Tools ▾**: send files, file manager, terminal, system tools, remote camera (S5: only when the agent offers it and the session allows it; it opens the camera window, and the person at the computer is asked every time), saved credentials (S6, a key: only when the server has `pro.credentials`, the agent can type them there (`Hello.credentials`) and the session allows it (`Permissions.credentials`); it opens the saved credentials window), tunnels, record the session.
- **Actions ▾**: switch sides, hand the session over (it opens the guests' menu), view only, privacy mode, lock when the session ends, restart.
- **In the bar**: chat, sound, microphone, pen, screenshot, Ctrl+Alt+Del (Windows agents), full screen, collapse, close.

How it works:

- The grouped buttons stay in the page with their actions and states, but out of the bar. A button that is on (a recording, privacy mode, view only, lock at the end, the adapted resolution, real size) also shows in the bar, so the state is never hidden.
- A drop-down lists the grouped buttons as they are now: only those the agent offers, with a tick when on, greyed when not allowed. Each item has a short name and the button's tip below it. A group with nothing to offer is not shown.
- The page sends `menulist:<x>:<JSON items>` and the menu below opens with them. The menu gained separators, greyed items and items that open another menu (`menu:handover`).
- Web client (NuviraHub Pro): View (quality, screens, resolution) and Tools (file manager, terminal), as a menu inside the page. It closes on a choice, a click elsewhere or Esc, and works on desktop and phone layouts.

Tried on 2026-11-28 with real clicks:

- Linux viewer (Mint, WebKitGTK, kernel input): every menu, "Sharp", view only and lock at the end (shown in the bar while on), the file manager.
- Windows 10 viewer (SendInput): view only, file manager.
- macOS viewer (Screen Sharing): view only; the hand-over item with a Windows guest in the session opened the guests' menu.
- Web client in Firefox (desktop and 390x844 phone): quality, file manager, closing by a click elsewhere.
- Web client in Chrome (Linux Mint, real Google Chrome) and Safari (macOS 27, Screen Sharing clicks): View (quality, "Sharp"), Tools (file manager).
- Desktop viewer towards a Windows agent (Mint → PC-LABORATORIO): Ctrl+Alt+Del in the bar; Actions with switch sides, view only, privacy mode, lock at the end; privacy mode turned on from the menu showed its icon in the bar, then off.
- Bugs found and fixed on the way: on Linux the menu showed only its first item (a hidden view is not laid out at its new size: shown first, then resized), and its WebKitGTK tooltips covered the next items and took their clicks (no tooltips now; the hint is on the second line).

## Drop-down menus

The toolbar's WebView is only as tall as the bar: a menu drawn in it would be cut, and making it taller would cover the picture. A menu is a WebView of its own (`toolbar::Menu`, `menu.html`), hidden until a button asks for it: the page sends `menu:quality:<x>` (the button's left edge in the bar), the viewer places the menu under it, inside the window, fills it (`nuvira.show([...])`) and gives it the keyboard. A choice sends its action (`quality:sharp`) and `menuclose`; Esc, losing the focus (a click on the session or the bar), a resize or a second click on the button close it. Tried 2026-11-13 on PC-LABORATORIO (UI Automation: the menu opened under the button with the tick on Balanced, "Sharp" chosen, the viewer's log "quality Sharp").

## New control messages (`session.proto`)

- `Displays` (agent → viewer): available screens and the one being transmitted, at the start and after every change.
- `SelectDisplay` (viewer → agent): the agent stops capture and encoding, restarts them on the new screen with a keyframe, sends updated `VideoFormat` and `Displays`, and updates the input area. If the new screen cannot be opened it stays on the previous one.
- `SetQuality` (viewer → agent): changes the ceiling of the adaptive bitrate and the frame rate, without restarting anything.

| Quality | Maximum bitrate | Frames per second |
|---|---|---|
| Balanced (default) | the agent's (8 Mbit/s) | the agent's (60) |
| Sharp | double | at most 30 |
| Smooth | half | the agent's |

The bitrate stays adaptive: the quality only moves its ceiling. The encoder is told the frame rate too, so that at 30 frames per second each one gets twice the share of the bitrate it has at 60 (with Media Foundation, NVENC and VA-API the change starts with a keyframe).

## Shrinking

When the remote screen is larger than the window each window pixel averages several source samples (GPU: up to 4x4 in the shader; CPU: the brightness at the corners of the area it covers). A single sample per pixel skipped strokes and broke up thin text: the case that showed it was a 1280x1024 screen on a 1366x768 laptop, shrunk to 75%. Cost on the CPU path: 6 ms per 1080p frame on PC-LABORATORIO, as before.

## Tests of 2026-10-27

- Bar, Ctrl+Alt+Del, view only, full screen, shrink and close towards PC-LABORATORIO: tested by the user.
- Screen and quality change: session from the NUC (two screens) to the NUC itself in view-only mode, tested by the user.

## Screenshot: tests of 2026-11-15

Agent on the Mint VM (X11, 1280x800, pointer moved with `xdotool` to a known place), viewer on PC-LABORATORIO through the NAS server, `--screenshot-after 6`:

- OpenH264: PNG 1152x720 (picture fitted to the window, scale 0.9), pointer at (360, 270) for (400, 300) on the Mint: right place, right colours.
- `NUVIRA_DECODER=hardware` (Media Foundation, readback of the decoded texture): same result, pointer at (810, 540) for (900, 600).
- Linux viewer (Mint): saved in the localised Pictures folder (`~/Immagini/NuviraHub`), pointer in place.
- Web client (Firefox on the Mint, Pro test server): the bar's button downloaded `NuviraHub <date> <ID>.png` (the page names the computer by its ID when it was not opened from the address book).

The macOS viewer on the Mac mini M1 (Scaleway, macOS 27.2.1, 2026-11-16; app built there from the branch, signed with a fixed test identity): the screenshot of a session with PC-LABORATORIO saved as `~/Pictures/NuviraHub/NuviraHub 2026-11-16 00.40.05 PC-LABORATORIO.png` (900x720, the picture of the session). Web client on 2026-11-16 (the Pro test server running on the Mac mini (Scaleway); Safari 27 on that Mac (`http://localhost:21216/web/`), Chrome 157 on PC-LABORATORIO (a test profile with the test server treated as a secure origin, driven through its DevTools protocol)): Safari downloaded `NuviraHub 2026-11-16 07.25.14 468 476 281.png` (1324x744) after asking once whether localhost may download, and the session stayed up through that question; Chrome downloaded `NuviraHub 2026-11-16 07.38.39 mac-mini.png` (named after the alias typed).

## Real size when the window opens: live tests of 2026-12-04

Viewer of main (945ada1) on the NUC (1920x1080, work area 1920x1032), view only; agent of main on PC-LABORATORIO (Windows 10, 1280x1024 monitor plus a second, virtual 800x600 monitor to its right, "All" 2080x1024) through the NAS server:

- **Screens and "All"**: screen 1 (1280x1024) does not fit, picture fitted; screen 2 (800x600) gives an 800x600 window at 1:1; "All" (2080x1024) and screen 1 again put the fit back. Found: the window kept the 800x600 of screen 2, so "All" was drawn in it at 800x394. Since then the window takes back the size it had before (1280x720), and the next small screen makes it 800x600 again (three rounds).
- **Network cut** (PC-LABORATORIO's network adapter off): 4 s, the session goes on, the window is not touched and follows the next screen change; 15 s, the agent closes the session after 10 s without news and the viewer after 30 s ("connection lost: timed out"): a network cut never made the viewer connect again on its own then (since 2026-12-04 it does, within 2 minutes: [55-reconnection.md](55-reconnection.md); the window is treated as after any reconnection, so a resize by hand still holds).
- **Real reconnection** (the session handed over, the guest viewer connects again by itself in the same window): without a resize by hand the window is sized again for the new connection's screen (1280x1024 does not fit: fit, the size before) and follows later screens; after a resize by hand before the handover, neither the reconnection nor a later screen change touch the window.
- **Recording on**: the window behaves the same; the recording keeps the remote screen's size while the picture is fitted (1280x1024, 800x600; "All" at 1920x944, the most the Intel encoder of that PC takes, as without recording).
- **Resize by hand while connecting** (later the same day, viewer of the branch with the fix below, agent of the same build in PC-LABORATORIO's user session, same two monitors with the Supremo virtual display driver): the window resized from outside (as a drag of its border does) to 1000x700 at the first moment it is on screen, while the toolbar's web views were still being created (the size change reached the viewer about 5 s later), and again 1.5 s after it appeared: both times "resized by hand", and screen 2 (800x600) and "All" did not touch it (984x661 throughout). The viewer before the fix, same run: the window went to 800x600 with screen 2. Cause: the size changes during the first 1.5 s after the web views were created were all taken as the system's. Now only a size the viewer itself asked for is waited for (the window's size at creation, real size, the size before, the work area): until that size is seen, or for 1.5 s, other sizes are the system's (Windows creates the window at a default size, 1424x714 on the NUC, and gives it the one asked for right after; a Linux window manager may adjust it); with nothing pending any size change is the person's, at once. The 1.5 s of the requests made while the web views are created start once they are ready. Screens again with this build: screen 2 -> All -> screen 2 -> screen 1 -> screen 2: 800x600 at 1:1, back to 1280x720, three rounds.
- **A panic inside the running event loop**: the hidden test option `--actions 10:panic` (only from the command line, the toolbar's page cannot ask for it) panics in the toolbar's action handler during the session. Crash file written (`crashes/crash-20261204-153151-595-viewer-14148.txt` in the data folder): component viewer, version, OS, thread main, message, location `clientiewer\src	oolbar_actions.rs:24:34`, backtrace. In a release build without debug information next to it the backtrace has frames but no names (only `CallWindowProcW`, `BaseThreadInitThunk` from Windows); with `nuvira_viewer.pdb` beside the exe it has the function names and the std lines. Not tried on Linux: the Ubuntu VM was in use by another test.

## Related

A viewer killed abruptly left the agent "busy" until the QUIC timeout (20 s). Then the timeout became 10 s with a keep-alive packet every 2 s (`transport/src/lib.rs`). Since review lot 9 (NET-1) the session's QUIC idle timeout is 30 s (to survive outages of a few seconds) and the agent ends the session itself after 10 s without packets from the viewer (`transport/src/liveness.rs`): the agent is free again after 10 s as before; a viewer whose agent vanished waits 30 s before "connection lost".

## To do

## Real size on macOS: tests of 2026-12-05 (rented Mac mini M1, macOS 27.2.1, main of 2026-12-05)

The macOS work area (`visibleFrame`) code built and ran. At 1x a 1280x800 remote screen opened at 1280x800 (window content and snapshot), a larger one was fitted, a 1900x900 one opened at real size placed inside the work area above the Dock (and fitted with the Dock on the left, where it no longer fits). On a Retina mode 1:1 is in pixels (640x400 points for 1280x800). Switching the Mac between a normal and a Retina mode during the session kept the window's pixels after a fix (on macOS the window's size already had the new scale when the change was announced, so it kept its points and the picture doubled). Resizing by hand and full screen stop the automatic sizing.
