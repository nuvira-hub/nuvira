# Shared sessions

[← Index](README.md)

While a technician is connected, others can join the same session: a colleague called in to help, a second-level technician watching, someone checking from the browser. Each one reaches the computer the usual way (its ID, a password, the confirmation by the person at the computer when it is required), and then sees the same screen and can use the same keyboard and mouse.

## Who has what

| | The first viewer (who started the session) | Viewers who joined (up to 3) |
|---|---|---|
| Picture | yes | yes, the same frames |
| Keyboard and mouse | yes | yes, through the same input (the person's "Keyboard and mouse" switch and the technician's limits apply to each) |
| Choice of screen, resolution, quality | yes | no: they follow the first viewer |
| Sound of the computer | yes | yes, the same packets, each with its own mute button (from 0.26.0; when the first viewer has sound) |
| Files, clipboard, terminal, tunnels, printing, recording, privacy mode, restart | yes | no |

The agent tells a joining viewer, in its `Hello`, that only the picture, the keyboard and the sound are there: any viewer can join (the app's viewer, the web client of NuviraHub Pro, older versions), it shows only what it is offered. When the first viewer's session ends, the others end with it.

**The first technician is told.** Whoever started the session sees "PC-B joined this session: they see the screen and can use the keyboard and mouse" when someone joins, and "PC-B left the session" when they leave (the app's viewer and the web client, from 0.26.0; the control message `Guests`, ignored by older viewers).

**Access profiles**: a guest let in with the password of a profile ([42-access-rules.md](42-access-rules.md)) gets no keyboard and mouse, or no sound, where the profile does not allow them, whatever the first viewer has.

## Handing the session over (2026-11-15)

What the guest's own profile does not allow stays off after the handover, and so does what the person at the PC had switched off (they can switch that back on).

The technician who started the session can give it to a colleague who joined, and leave: the colleague carries on with everything (files, clipboard, terminal, tunnels, recording…), and the person at the computer is not asked again.

- **Toolbar**: "Hand the session over to a colleague" (shown while a guest that can take it over is in the session) opens a menu with them; a choice asks for confirmation ("You leave the session and PC-B carries on…"). The first viewer then closes with "You handed the session over to PC-B".
- **Protocol** (`session.proto`): `Hello.handover` on both sides; `Guests` also carries `ids` and `can_take_over` (a guest with `Hello.handover`); the first viewer sends `HandOver { guest }`. The agent sends the guest `HandedOver { token, from }` (24 characters, valid once, for one minute, for that device's ID only: `shared::Handover`), tells the first viewer `HandedOver { to }`, and ends the session (the guests' with it). The guest connects again by itself with `Auth.handover` = the token; the `Gate` accepts it as the start of a new session with access `handover` and no question at the computer (the person accepted that technician already, when it joined).
- **The app at the computer** sees the session end and the colleague's start (`session_ended`, then `session_started` with its name).
- The web client neither hands over nor takes over yet (it ignores the new fields; a guest from the browser is not offered in the menu). Tests: `--handover-after SECONDS` (hidden) hands over to the first guest that can take it, without asking.

Tests of 2026-11-15:
- PC-LABORATORIO's test agent (permanent password) through the NAS's server; the first viewer on PC-RTX, the guest on PC-LABORATORIO: handed over after 12 s, the guest connected again in 2.5 s with the token ("access with the token of a session handed over") and had the full session (clipboard, files, terminal, tunnels); the first viewer closed with the notice.
- Linux Mint's test agent with `--ipc`, its temporary password and confirmation, and a stand-in for the app on its socket accepting the requests: the first viewer on PC-LABORATORIO (Windows) and the Linux viewer on Mint each asked once at the computer; after the handover nobody was asked again (no third `incoming`), the app's events were `session_ended` then `session_started` with the Linux viewer, which had the full permissions.
- In a unit test (`shared::tests::handover_goes_to_a_guest_that_can_take_it`): a guest that cannot take it over (the web client) is never handed it; the token goes to the right guest, once.
- Through the relay (`--transport websocket` on both viewers): handed over, the guest connected again through the relay in 2.6 s with the token, full session.
- Handed over, then switch sides by the new first viewer: PC-RTX first, the Linux viewer on Mint as the guest; Mint took the session over and switched sides towards PC-LABORATORIO (8 fps, the window closed when it took control back).
- Tried on the Mac mini M1 (Scaleway, macOS 27.2.1, 2026-11-16, the app built from the branch, personal unattended installation): the Mac as the controlled computer (PC-LABORATORIO's viewer handed the session over to Mint's viewer, which carried on with the single-use token), and the Mac's viewer as the one taking over (Mint's viewer handed a session with PC-LABORATORIO's service to the Mac's viewer).
- The token's checks, live on 2026-11-16 (PC-LABORATORIO's service on the Mac's Pro test server; the first viewer on Mint with `--handover-after 20`; the guest the Mac's viewer with `NUVIRA_TEST_HANDOVER_TOKEN=file`, a test aid that keeps the token instead of using it; the token then presented as the password `\x01handover:TOKEN`, as the viewer does):
  - presented by another device (Mint) within the minute: "access denied: wrong password";
  - then by the right device (the Mac) within the minute: session (so the other device's attempt did not spend it);
  - the same token again within the minute: refused (once only);
  - a new token presented by the right device after 68 s: refused; control: the same way after 18 s, accepted.

## At the computer

- **Asked like any other.** A request arriving during a session goes through the same access control: with the temporary password and confirmation on, the person at the computer is asked ("Incoming connection") and can refuse; with the permanent password the rules decide as for the first one.
- **The strip says who.** "PC-STUDIO-NUC and NuviraHub Web are controlling this computer · direct connection": the app's strip names every viewer, and comes to the front when someone joins. "End" ends the whole session, everyone's.
- With the rule "Record every session", nobody can join: a joining viewer does not record, and the recording is the first viewer's.
- A terminal-only request during a session is refused as before ("the device is busy in another session"), and so is a fourth guest.

## A first viewer that vanished: the newcomer waits (2026-12-02)

A first viewer can vanish without closing (its program killed, its network cut, a page stopped by the phone). The agent notices only after 10 s without packets (`liveness`) and then ends that session, and its guests with it. Before, a viewer arriving in those 10 s (another technician, the same one starting the viewer again, a page back from the background) was accepted as a guest of the dead session: no picture, then dropped when it ended ("closed by peer: end of session (code 0)" in the desktop viewer, the web page back home with no message). The owner's choice: wait, then a new session.

- **Agent.** While the session in progress has a first viewer from which nothing has arrived for 3 s (`reopen::HOST_SILENT`: a live viewer sends a ping every second, QUIC keep-alives every 2 s, and acknowledges the video), a newcomer, whoever it is, is not joined. The request is accepted as for a guest; right after the newcomer's `Hello` and before its password (no password read, no confirmation asked, the wrong-password budget untouched) the agent closes it with `"@agent.previous_closing"` to a viewer that says it waits (`Hello.waits_while_closing`, field 39) and with `"@agent.busy"` to any other one. A first viewer quiet for 1 s only (`HOST_QUIET`, maybe between two pings) makes the answer wait until it is heard again (joined as before) or silent for 3 s (refused): at most about 2 s more, so that a newcomer arriving a moment after the first viewer vanished is not joined either. A session that ended between the request and the `Hello` is answered the same way, and the newcomer's next attempt gets a session of its own. A request arriving while nothing can be joined (terminal-only, guests full) gets the same answer when the first viewer is silent, `Reject "@agent.busy"` as before otherwise. Live first viewers are not concerned: their guests join as before.
- **Desktop viewer.** On `"@agent.previous_closing"` the window says "The previous session on … is still closing: you'll get a new one in a moment…" (title "NuviraHub — …: waiting for the previous session to close…") and asks again after 1 s, then every second, for up to 20 s (the agent's 10 s and a margin); once connected, "Connected to … in a new session". Not back within 20 s, or refused (wrong password, refused at the computer): "No new session could be opened on …: <reason>". The same machinery as the reconnection after an agent's restart (`Rejoin::Closing`).
- **Web page.** The same: the notice while it asks again every second for up to 20 s, the same message when it gives up. Its own reconnection after the background (the same viewer back before the loss was noticed, MT-P2-12 F1) now gets this answer too instead of `Reject "@agent.busy"`.
- **Compatibility.** New agent, older viewer: `"@agent.busy"`, translated, as a refusal before the password (a 0.99.x page in its reconnection after the background asks again on busy, as with the earlier `Reject`; elsewhere the page and the desktop viewer show "the device is busy in another session"): no guest of a dead session any more. Older agent, new viewer: the viewer is joined to the dead session as before (the agent ignores the flag). Server: nothing changes (the `Hello` and the close travel inside the session's QUIC connection). Each refused attempt is a short session for the server (accepted, then closed by the agent), so the Pro session log can show a few of them, one per second at most, while a newcomer waits.
- **Known limits.** A newcomer whose `Hello` reaches the agent less than 1 s after the first viewer's last packet is still joined as a guest, and dropped when the session ends. The direct connection on the local network without the server is unchanged (busy while a session is in progress, never a guest).
- **Tests.** Unit: `reopen::tests` (a silent host for any newcomer; a newcomer 1 s after the host went quiet waits until it is silent, or joins when it is heard again; the refusal's key per `Hello` flag), the viewer's `Rejoin::Closing` (key, timing, texts), the web crate (flag in the page's `Hello`, the key as the page's error) and the page's loop (`tests/web-unit`: asks again with its notice, a refusal meanwhile, gives up after 20 s). Live, 2026-12-02 (Ubuntu 26.04 VM: throwaway server and a synthetic agent; first viewer on the Fedora 44 VM's desktop, killed with SIGKILL 8 s after connecting; newcomer on the Ubuntu VM's desktop or, same viewer ID, on Fedora; the web page in headless Chromium on the development PC; evidence `D:/nuvira-review/results-1202-dsw/live`):

| builds (agent / newcomer) | newcomer's request after the kill | result |
|---|---|---|
| main / main | 0.9, 2.0, 3.9 s | joined as guest, dropped with the dead session ("closed by peer: end of session (code 0)") 6-9 s later |
| main / main | 9.9 s | arrived as the dead session ended: "busy" |
| main / main, same viewer ID | 1.7 s | joined (option D needs 3 s of silence), dropped |
| new / new | 1.0, 1.9, 3.9, 5.9, 8.1 s | 2-5 refusals, notice, own session 12.5-13.9 s after the kill (the dead one ended at 10.8-12.0 s), ran to the end (500-752 frames) |
| new / new, same viewer ID | 1.4 s | 3 refusals, own session at 15.7 s |
| new / main (older viewer) | 2.2, 4.9 s | "the device is busy in another session" at once |
| main / new (older agent) | 1.9 s | joined, dropped (as before) |
| new / new, first viewer alive | - | joined as guest at once, as before |
| web page: main / main | 1.1, 4.1 s | joined, then back home with no message 6-11 s later |
| web page: new / new | 1.1, 4.1 s (English and Italian) | notice "The previous session on … is still closing…", 4-5 attempts, own session 9.3-12.4 s after submitting, kept |
| web page: new agent / main page | 1.1 s | home: "the device is busy in another session" |
| web page: main agent / new page | 1.1 s | joined, dropped (as before) |

The web page back from the background (its automatic reopen, `Hello.reopen`), 2026-12-02 on the Kubuntu 26.04 VM (synthetic agent, Pro server there; headless Chromium and Firefox on the development PC, harness `docs/review/phase7/web-bg/repro-bg-remote.mjs` adapted; evidence `D:/nuvira-review/results-1202d-kubuntu/web`): in the race (the page wakes 5 s after its WebSocket died, before the agent's 10 s) the first attempt got `"@agent.previous_closing"` and the second, a second later, was refused as "automatic reopen after a normal end" (`"@agent.ended_at_computer"`): the page went home with "No new session could be opened on …: the session was ended at the remote computer" (new page 4/4, 0.99.8 page 1/1 with its "the session was closed by the remote computer"). The refusal before the password had been recorded as a normal end of that viewer's session (a guest's end counted once its connection arrived). Fixed: a guest's end is recorded only once it joined (`Gate::joined`). With the fix, new page and agent: race 6/6 (Chromium frozen through CDP, Firefox by a busy loop) own session 12.6-14.5 s after the freeze after 3-4 closing answers, no guest join; close-first, cut-first and case 2 (busy freeze) 9/9 own session, front-loss 3/3 home with "Session closed: the connection to the remote computer was lost"; the 0.99.8 page against the fixed agent: race 4/4 (2-3 `"@agent.busy"`, asked again as it always did) own session 13.6-16.5 s, the other scenarios 8/8 as with the new page; new page against the 0.99.8 agent: as before (race: 3 refusals as busy for the same silent viewer, own session at 13.7 s; the other scenarios 4/4). During the race's wait the page shows "Connecting…" (the closing notice is for a first connection only).

Not tried live: Windows and macOS viewers and agents (the logic is the same code on every system), the direct LAN path (unchanged), a real phone suspending the page.

## How

- **Agent** (`client/agent/src/shared.rs`): the session in progress puts a `Shared` in the agent's context once its picture is running (sessions through a server; LAN tests stay single). A request from the server while busy is accepted when a session can be joined (or its first viewer has been quiet for 1 s: see above); its connection goes through the same `Gate` (password, confirmation), then `guest_session` runs: the current `VideoFormat`, `Permissions` (input only), a video stream, the guest's input stream into the session's input loop (one injector for everyone, so the switch and the release of pressed keys work for all), `Ping`/`Pong` and `RequestKeyframe`.
- **Sound.** The capture runs once: each packet sent to the first viewer (the same datagram, `0xA0` + sequence number + Opus) is copied to the guests that play sound (`Hello.audio`), through a broadcast channel of 64 packets; a guest that falls behind skips. Each viewer's mute button (`SetAudio`) counts: the capture runs while the first viewer or a guest wants sound, and the person's "Sound" switch stops it for everyone. A guest has sound only when the session has it (the first viewer plays sound, the rules and the computer allow it).
- **Video.** The encoder runs once. Each frame sent to the first viewer is copied to every guest's queue (8 frames). A guest that falls behind loses frames, skips everything until the next keyframe, and asks for one; keyframes for guests are asked every 2 s at most, so a slow guest cannot fill the first viewer's network with them. The bitrate and the size of the picture follow the first viewer (its network, its window). A change of screen or resolution sends the new `VideoFormat` to the guests too.
- **Video on a stream** for guests, never as datagrams.
- **First viewer.** The same list as the control message `Guests { names }` (proto, field 32 of `ControlMessage`), at every change; the viewer compares it with the last one, counting each name (two windows of one computer have the same name), and shows who joined or left.
- **App.** `AgentEvent::Guests { names }` at every change (empty when the last one leaves), repeated to an app that opens during the session; the strip uses `session.strip_shared`.
- **Server.** No change: each viewer's request is a session of its own for the server (its own route, relay and report); a guest's report has no transfers.

## Tests

2026-11-13, PC-LABORATORIO (Windows 10):

- A test agent of this branch (through the NAS's server), the NUC's desktop viewer connected first, then the web client (headless Edge 157 on the bench) with the same ID and password: the web client joined ("viewer joined the session guests=1"), showed the picture at 9 to 10 fps at the first viewer's size (900x720), with no files, terminal or sound buttons. The web client moved the mouse: PC-LABORATORIO's cursor went to the two points (read by a task in the user's session). When the desktop viewer's 35 s were over, the web client's session ended too ("viewer left the session").
- First try: the guest's mouse did nothing while the first viewer had not used its own input yet (the agent opened the input loop only with the first viewer's input stream, which shows with its first event). Fixed: the guests' events open the injector by themselves.
- The installed app and service of this branch on PC-LABORATORIO (the 0.23.1 installation put back afterwards): with the desktop viewer and the web client connected, the app's strip read "PC-STUDIO-NUC e NuviraHub Web stanno controllando questo computer · connessione diretta" (screenshot of the user's session), and the guest's mouse worked through the service's agent.

- 2026-11-13, a Mac mini M1 (macOS 27.0, release 0.25.0, installed for the whole Mac): the NUC's viewer first, the web client joined; the guest saw the Mac's desktop and moved its pointer; the app's strip on the Mac read "PC-STUDIO-NUC and NuviraHub Web are controlling this computer · direct connection".

- 2026-11-13, branch `guests-notice`: PC-LABORATORIO's test agent, the NUC's viewer first; the web client, then two more desktop viewers joined (three guests, "guests=3" in the agent's log); a fourth was refused ("the device is busy in another session"). The first viewer's log: joins and leaves of each, also of the two with the same name.
- 2026-11-13, a Linux agent (Linux Mint VM, X11) of the branch with `--ipc`, its temporary password, and a stand-in for the app on its socket answering the requests: the first viewer accepted; a second viewer refused at the computer ("access denied: connection not accepted on the device"); a third accepted, joined and saw the screen; the stand-in got `guests` with the name, then empty; the first viewer was told of the join and the leave.
- 2026-11-13, the web client as the first viewer (bench, headless Edge) and a desktop viewer joining: the page showed "PC-STUDIO-NUC si è unito alla sessione…", then "…ha lasciato la sessione".
- A slow guest, in a unit test (`shared::tests::slow_guest_waits_for_a_keyframe`): its queue of 8 frames full, the next is dropped, it waits for a keyframe and one is asked for, at most once in 2 s; the frames it had queued still come, nothing is shown until the keyframe.

- 2026-11-13, branch `guests-audio`: PC-LABORATORIO's test agent through the NAS's server playing a tone in a loop, two desktop viewers on the NUC (each with `NUVIRA_AUDIO_DUMP`), the second joining 8 s after the first: the first received 2073 sound packets, the guest 1333, none lost, the same level in both recordings (RMS 3537 and 3487). Tried live on 2026-11-16: the Mac's agent playing a sound in a loop, the first viewer on Mint and the guest on PC-LABORATORIO, both with `NUVIRA_AUDIO_DUMP`; the guest's "Sound" button pressed through UI Automation ("muted (click to hear it)"): in 15 s the guest's recording grew by 0 bytes, the first viewer's by 2.3 MB; pressed again: 2.2 MB and 2.1 MB.

A guest on a slow network, 2026-11-16: the Mint guest behind `tc netem` (150 ms more delay, 2 Mbit/s, 1% loss: RTT 177 ms), the first viewer on PC-LABORATORIO, the Mac's screen changing every 2 s (Mission Control):

| | fps | latency p50 / p95 | freezes |
|---|---|---|---|
| guest (slow) | 25.3 | 107 / 122 ms | 0 |
| first viewer, with the slow guest | 26.4 | 32 / 47 ms | 0 |
| first viewer alone (baseline, right after) | 23.8 | 32 / 48 ms | 0 |

The first viewer is not slowed down by a guest on a bad network. Not tried: a real slow network (mobile).
