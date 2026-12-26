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

**The display was off (Windows).** DXGI refuses a screen whose display is off, as
at the start of many unattended sessions, and the capture starts with GDI, which is
slower and leaves the hardware encoder without images on the card. While it does, the
agent asks after 1 s, then at growing intervals up to a minute, whether DXGI takes the
screen now, and then opens it again.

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

## The graphics card of the technician's computer

The viewer draws with wgpu (`client/viewer/src/render.rs`). When the card is lost, or
wgpu reports an error, the window stays open (`Renderer::recover`):

- the renderer is made again and the last picture drawn on it; while the driver is
  starting it is tried every second;
- lost again within a minute, or not to be opened for 10 s, the CPU draws until the
  window closes (`NUVIRA_RENDERER=gpu` never goes over to it);
- on Windows the CPU then draws into a child window that fills the session's window:
  after Direct3D has presented on a window, what GDI draws there is not shown any
  more.

The camera window does the same. With `NUVIRA_DECODER=hardware` the decoder works on
the card too, and is not opened again by this.

To try it without touching the driver (Windows): `cargo run -p nuvira-viewer --example
gpu_soak -- 15 30 4` loses the card every 4 s and says whether the picture is still on
the screen.

## A slow decoder

At most 4 frames wait for the viewer's decoder; with more the video is not read from
the network, and the agent lowers its bitrate. The keyboard, the mouse and the control
messages, on the same connection, do not wait for it.

## By system

| System | Monitors followed |
|---|---|
| Windows | yes |
| Linux, X11 | yes (RandR) |
| Linux, Wayland | no: the screens are the ones the person shared, the portal follows them |
| macOS | not yet: listing the screens there is too slow to repeat; the capture tries again by itself |
