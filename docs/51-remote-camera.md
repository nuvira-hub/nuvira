# NuviraHub — Remote camera

[← Index](README.md)

The technician can see the controlled computer's camera, for example to look at
a device in front of the person, a cable, a label. View only: no sound from the
camera, nothing is sent back. **The person at the computer is asked every time**:
nothing is remembered, the next view (also in the same session) asks again.

## What each side sees

- **Viewer**: a "Camera" button (only when the agent offers it) opens a window
  that first says it is waiting for the person to allow it, then shows the
  picture; a list chooses the camera when there are several (also the keys 1-9);
  closing the window, or Escape (on the picture as on the list's bar), ends the
  view. The bar over the picture is always dark, in its own colours (also the
  closed list: WebKitGTK drew it as a light box with the bar's light text, light
  grey on white, seen 2026-12-02 on Linux Mint); the open list is the desktop's
  own (GTK theme on Linux, light or dark).
- **Controlled computer**: the app comes to the front with "<technician> wants to
  see your camera", **Allow** / **Don't allow**, and a 30 s countdown (then it is
  refused; Escape is Don't allow). On GNOME (Wayland) a program cannot take the
  front by itself: GNOME shows a notification "NuviraHub is ready" and the
  question appears when the person clicks it, while the countdown already runs
  (seen 2026-12-01, Ubuntu 26.04). While the camera is seen the strip at the top
  says "<technician> is seeing your camera" with a **Stop** button (the session's
  `camera` switch, see [32-session-permissions.md](32-session-permissions.md));
  the camera's own light and the system's indicators show it too (macOS: the
  green dot; Windows: Settings → Privacy → Camera lists it as in use, under the
  person's name; Linux: only the camera's light, since a direct V4L2 opening is
  not seen by GNOME or KDE).
- **Settings → This computer → "Allow the camera"**: on by default (the
  question at every view is the real consent). Off, technicians cannot ask
  (`permissions.json` of the agent, `AgentCommand::AllowCamera`, also sent to the
  service's agent).
- **NuviraHub Pro**: the rule "No remote camera" (`Policy.no_camera`), for every
  device or as a limit of a technician; the end-of-session report says when the
  camera was seen (`SessionReport.camera`).

## When it is refused

The viewer shows the reason (keys `@agent.camera_*`):

| Key | When |
|---|---|
| `unavailable` | no camera; no app at the computer able to ask (the agent from the command line without `--ipc`, the sign-in screen); a guest of a shared session; a session without the screen; switch sides; a LAN session without the confirmation step |
| `no_app` | the app was closed (or not open) when the question had to be shown |
| `disabled` | "Allow the camera" is off at the computer |
| `rules` | the server's rule (or the technician's limits) |
| `switched_off` | the person switched the camera off for this session (also during a view: the view ends) |
| `not_accepted` / `no_answer` | the person said no, or did not answer within 30 s |
| `busy` | the camera is used by another program, or a view of this session is already open (one at a time) |
| `blocked` | the system's privacy settings refuse it (Windows: "Let desktop apps access your camera" off; macOS: NuviraHub not allowed in Privacy & Security → Camera) |
| `failed` | anything else, with a short English detail after the key |

The rules and the setting are checked again every 2 s during a view: a change
closes it with the reason.

## How it works

- **Protocol** (`proto/nuvira/v1/session.proto`): `Hello.camera` (field 36) from
  both sides; the viewer opens a bidirectional stream with `StreamOpen.camera`
  (`CameraOpen { device, max_width, max_height, fps }`, 0 = 1280x720 at 15 fps;
  the agent caps them at 1920x1080 and 30 fps). The agent asks the person, then
  writes one `CameraAnswer { ok, error, devices, device, width, height, fps }`
  and, when ok, length-delimited `VideoFrame`s (H.264, a keyframe first and then
  every 4 s) until either side closes the stream. The viewer may write
  `CameraControl`s: `device` (another camera: no new question, a new
  `CameraAnswer`, then the new camera's frames from a keyframe) or `keyframe`.
  A refusal during the view (switched off, the rules, the camera unplugged) is a
  last `CameraAnswer` with `ok` false before the stream closes. All the messages
  are plain length-delimited Protobuf: the viewer takes a message that decodes
  as a `VideoFrame` with non-empty `data` as a frame, anything else as a
  `CameraAnswer` (an ok answer always lists the cameras, so it never decodes as
  a frame). Older agents close the unknown stream; older viewers never ask.
- **Agent** (`client/agent/src/camera.rs`): the refusals, the question
  (`AgentEvent::CameraRequest` / `CameraRequestClosed`, answer
  `AgentCommand::RespondCamera`), one view per session, the capture and the
  encoding on a thread of their own: pictures from `nuvira_camera` (BGRA),
  encoded with OpenH264 in software at about 800 kbit/s, so it never competes
  with the screen's hardware encoder. `AgentEvent::Camera { on, viewer_name }`
  tells the app while the camera is seen (repeated to an app opened meanwhile).
- **The local channel** (`ipc.rs`): with no app connected the question is
  refused at once as `no_app`; an app that closes while it is shown refuses it
  the same way.

### Capture on each system (`client/camera`)

- **Windows**: Media Foundation (`IMFSourceReader`, NV12, MJPEG and YUY2 decoded
  by Windows). The service's agent runs as SYSTEM: it lists the cameras itself
  (to announce `Hello.camera`), but the camera is opened by a short-lived helper,
  the same program started **as the person signed in** with `--camera-helper`
  (`client/agent/src/camera_user.rs`, like the clipboard helper:
  `WTSQueryUserToken` and `CreateProcessAsUserW`), so that Windows' privacy
  switch applies and the use is listed under the person's name. The helper
  inherits only its two pipes: on its input the agent writes the `CameraOpen`
  and then the viewer's `CameraControl`s; on its output it writes the
  `CameraAnswer`s and the encoded `VideoFrame`s, each message as a kind byte, a
  4-byte length and the Protobuf message. When the view ends the agent closes
  the helper's input and the helper ends (stopped after 3 s otherwise); if the
  agent dies its pipes close and the helper ends too. The app's own agent (no
  service) runs as the person and captures in its own process.
- **Linux**: V4L2 by the agent, which runs as the person (systemd user unit);
  YUYV, or MJPEG decoded in software.
- **macOS**: AVFoundation in the agent inside the app bundle; the first use shows
  macOS's own question for NuviraHub as well.

## Limits

- A view needs the app at the computer: with the service and nobody signed in,
  or at the sign-in screen, there is nobody to ask and it is refused.
- One view per session at a time; the technician switches camera in the same
  view.
- No sound from the camera; no recording of the camera by the viewer.
- Linux: GNOME and KDE do not show that the camera is in use (only its light).
- Antivirus webcam protection (seen with ESET Internet Security on Windows 10)
  holds the camera until the person answers its own prompt, for every program
  that opens it, our helper included (`C:\Program Files
uvira
uvira.exe`).
  Answered "allow once", ESET let only one or two pictures through and then held
  the camera again for the whole view (the technician sees a still picture);
  with a rule that allows NuviraHub, or the protection paused, the view runs at
  the camera's rate. To be said in the support pages.
- Windows: the helper writes `camera-helper.log` in the person's data folder
  (`%APPDATA%
uvira`), with the pictures counted every 5 s (got / waits /
  skipped by the encoder / sent): the place to look when the picture stands still.

## Tests

- Unit tests (`client/agent/src/camera.rs`, `ipc.rs`, `policy.rs`,
  `switches.rs`, `stats.rs`) with a fake camera: each refusal before the
  question, the question allowed, refused, unanswered and with the app gone, the
  viewer giving up while asked, switched off during the question and during the
  view, the rules changing during the view, one view at a time, switching
  camera (new answer, keyframe first, the first camera closed), camera errors
  as answers, the helper's pipe protocol, the report flag, the JSON of the new
  events and commands with older apps and agents.
- Live, 2026-12-01 (details in nuvira-pro docs/internal/50, S5):
  - Linux agent (Ubuntu 26.04 VM, `v4l2loopback` test patterns) with a Windows
    viewer: the question every time, allow / don't allow / no answer / app
    closed, Stop from the strip, two cameras switched without a new question,
    camera busy, the setting and the Pro rule, 1280x720 at 15 fps, about
    950 kbit/s for screen and camera.
  - Windows 10 service (PC-LABORATORIO, real Microsoft LifeCam HD-3000) with a
    Windows viewer: the helper runs as the person signed in (not SYSTEM), the
    question, the strip, 1280x720 at 15 fps (75 pictures every 5 s), the second
    camera (a USB grabber, 800x600), Windows' privacy switch for desktop apps
    off → "blocked by Windows privacy settings", "Ask again" asks the person
    again. Two bugs found and fixed there: the helper's logs on its data pipe,
    and no log of the helper at all.
- Live, 2026-12-02 (Ubuntu 26.04 VM: agent with two `v4l2loopback` cameras, the
  viewer on a virtual display with Metacity, keys and clicks through xdotool,
  screenshots; evidence `D:/nuvira-review/results-1202-dsw/cam`): before the
  fix, Escape with the picture focused did nothing (the window's key handler took
  only 1-9), with the bar focused it closed the window; the closed list was light
  grey on a white box with the default GTK theme too (the theme does not matter:
  WebKitGTK draws its own controls). After: Escape on the picture closes the
  window, on the bar too, Escape on the open list closes only the list; the
  closed list is drawn in the bar's colours, the open list follows the GTK theme
  (Adwaita light and dark tried). Without a window manager (keys go to the window
  under the pointer) the window also got the Escape meant for the open list and
  closed: not seen with a window manager.
- **Not tried**: macOS (needs a rented Mac with a virtual camera); a Linux
  viewer; a real camera on Linux.
