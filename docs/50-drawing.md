# NuviraHub — Drawing on the remote screen

[← Index](README.md)

The technician can draw on the controlled computer's screen, to show the person
there where to click: the drawings appear on that screen on top of every window,
and so in the picture the technician sees too. Mouse and keyboard of the person
at the computer go through them.

- **Viewer** (`client/viewer/src/drawing.rs`): the pen button in the session bar
  (shown when the agent says `Hello.annotations`) turns drawing on; the bar then
  shows the tools in place of the other buttons: pen, highlighter, arrow,
  rectangle, ellipse, text (click, type, Enter), eraser (click a drawing), six
  colours, "keep", undo (Ctrl+Z or Cmd+Z) and clear. While on, the mouse and the
  keyboard draw here instead of going to the remote computer; Esc stops (or ends
  the text being typed first). The web client (NuviraHub Pro) has the same pen.
- **Fading**: a finished drawing stays 4 seconds and fades in 0.8 s, unless
  "keep" is on: then it stays until erased or cleared. All of them go when the
  session ends.
- **Protocol** (`session.proto`): `Annotation` on the control channel, sent while
  drawing (the same `id` again continues it): tool, colour, width, points in 0..1
  of the picture streamed, text, `done`, `keep`, `erase` and `clear`. Older
  agents do not say `annotations` and the button stays hidden.
- **Agent** (`client/annotate`): the first drawing of a session opens a window
  covering the screen streamed (all of them with "All screens"), closed with the
  session; the drawings are drawn with tiny-skia (text with a font of the system:
  Segoe UI, Arial, Helvetica, DejaVu, Noto, Liberation or Ubuntu, the first one
  found; without any the text tool draws nothing).
  - Windows: a layered, topmost, click-through window (`WS_EX_LAYERED |
    WS_EX_TRANSPARENT`), per-pixel alpha with `UpdateLayeredWindow`, raised again
    twice a second (the taskbar and menus are topmost too); it follows the input
    desktop, so the service's agent shows it as well.
  - macOS: a borderless window at the screen saver's level, clear, ignoring the
    mouse, on every Space and over full-screen windows. AppKit wants a main
    thread, which the agent's is not: the same program is started as a helper
    (`--nuvira-annotate`) and fed on its standard input; it ends with the input.
  - Linux X11: an override-redirect window with a 32-bit visual and an empty input
    shape (XShape); without a compositor its shape follows the drawings (no half
    transparency then).
  - Linux Wayland with layer-shell (KDE Plasma, wlroots compositors): a surface on
    the overlay layer, no input region, no keyboard.
  - GNOME on Wayland (no layer-shell): the X11 window through XWayland, which
    Mutter keeps above Wayland windows and puts in its screen cast. Without
    XWayland the button is not shown.
- **Not offered**: in terminal-only sessions, with synthetic test screens, at the
  macOS sign-in screen (root agent).

Tried on 2026-11-28 with real mouse input (Windows SendInput, Linux uinput, macOS
over Screen Sharing): agents Windows 10 (test agent and the installed service),
Linux Mint 22.3 Cinnamon (X11), Ubuntu 26.10 GNOME 51 Wayland (MSI, real
hardware, through XWayland: above a Wayland window, clicks and keys go through),
Kubuntu 26.04 Plasma Wayland (layer-shell, screen cast through the portal) and
macOS 27; viewers Windows, Linux (WebKitGTK), macOS and the web client in Firefox,
Chrome and Safari; every tool, colours, keep, fading, eraser, undo, clear, the
drawings gone at the end of the session. Example to try the window alone:
`cargo run -p nuvira-annotate --example demo -- [LEFT TOP WIDTH HEIGHT] [SECONDS]`.

Also tried on 2026-11-28, evening: two real monitors (NUC, Windows 11, 3840x1080
with "All screens": a stroke crossing from one monitor to the other, every drawing
in the picture); macOS with a virtual Retina screen beside the main one (all
screens streamed: one window per screen, as a macOS window cannot span screens; a
bug, fixed: before, the drawings showed on the main screen only); TextEdit full
screen on its own Space (drawings above it and in the picture).

**Known limit: Windows programs in exclusive full screen** (some games, mostly
older Direct3D 9/11 ones): they draw past the desktop compositor, so the drawings'
window stays hidden under them, on the screen and in the picture; the picture
itself still arrives. Tried on 2026-11-28 on PC-LABORATORIO (Windows 10) with a
Direct3D 11 test program in exclusive full screen (`SetFullscreenState`): no
drawings while it ran; the kept ones came back as soon as it closed. Borderless
full-screen programs (most of today's) are composed as usual and show them.

Not tried: macOS with real monitors.
