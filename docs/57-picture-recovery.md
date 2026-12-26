# NuviraHub — When the picture is lost

[← Index](README.md)

What a session does by itself when the screen it shows, a graphics card or a
driver goes away at one of the two computers. The session never has to be opened
again for it.

## The monitors of the remote computer

The agent (`client/agent/src/recovery.rs`, `Screens`) looks at the monitors every
half second (`nuvira_capture::layout`) and compares them, by name, with what it
knew when it opened the capture.

- **The monitor shown goes away** (unplugged, switched off, disabled): after 2 s
  without it the session goes on with the primary screen. The viewer gets the
  usual `VideoFormat` and `Displays`, so its screen buttons are right. When the
  monitor is back it is shown again, unless the viewer chose another one
  meanwhile.
- **Away for a moment** (a monitor that wakes up, a driver that restarts): less
  than 2 s, or no monitor at all, moves nothing. The same screen is opened again
  when it is back.
- **Moved, resized, or another one added or removed**: the same screen, found by
  name, is opened again, and the input goes to its new place.
- **"All screens"** is laid out again at any of these changes. With one monitor
  left that one is shown, and all of them again when there are two or more.
- **The secure desktop and the lock screen** are not a change of the monitors: the
  capture waits and resumes by itself, as before.
- **A screen that does not open** no longer ends the session: it is tried again
  every second, after 10 s every five.

A change the viewer asked for (another screen, another resolution) still ends the
session when neither the new screen nor the previous one opens.

## The graphics card of the remote computer

A driver that restarts, crashes or is updated takes away the Direct3D device the
capture and the hardware encoder work on. The pipeline says it has failed
(`Pipeline::failed`) when the capture reports a lost device
(`nuvira_capture::DeviceLost`), the encoder closed, gave only errors or took no
picture for 5 s, or one of the two threads ended. The session then opens both
again on a new device and the viewer gets a keyframe.

If it stops again within a minute, or nothing opens for 10 s, the session goes on
in software (OpenH264) until its end; the next session starts with the hardware
again. The same holds on Linux and macOS for the encoder and the two threads.

## By system

| System | Monitors followed |
|---|---|
| Windows | yes |
| Linux, X11 | yes (RandR) |
| Linux, Wayland | no: the screens are the ones the person shared, the portal follows them |
| macOS | not yet: listing the screens there is too slow to repeat; the capture tries again by itself |
