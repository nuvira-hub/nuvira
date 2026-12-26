# NuviraHub — Saved credentials

[← Index](README.md)

NuviraHub Pro can keep passwords on the server (for example the local
administrator of a customer's computers) and have the controlled computer type
one into its sign-in screen or into a UAC prompt, **without the technician ever
seeing it**: the password does not reach the technician's computer, the viewer,
the recording nor the session's picture before it is typed (the field shows
dots). This page is about the controlled computer's side: the agent and the app
at the computer. The credentials are kept by the Pro server; who may use them, their rules and
their audit are managed by its administrators in the web console ("Saved
credentials") and through the REST API ([23](23-rest-api.md)).

## What each side sees

- **Technician (viewer, signed in to the Pro account)**: in the toolbar,
  "Credentials" lists by name the ones the account may use on this computer
  (the user name shown, the password never), with "Type the password" and "Type
  user name and password", each with "then press Enter". The menu is there only
  when the agent says it can type them (`Hello.credentials`). The outcome comes
  back from the agent: typed, or refused with the reason.
- **Person at the computer**: the app's strip says "<account> typed a saved
  credential (<name>)" for a few seconds, and keeps the line in the list of what
  was done in the session (as the system tools' changes). An attempt stopped by
  the checks below says so ("… tried to type a saved credential (<name>): stopped
  by the checks"). The person can switch saved credentials off for the session
  from the strip ("Saved credentials", switch `credentials`), and an access
  profile can take them away (Settings → access profiles).
- **Session log (Pro)**: how many credentials were typed in the session
  (`SessionReport.credentials`).

## Where it works: Windows only

Credentials are typed only by **the agent of the NuviraHub service on Windows**
(it runs as SYSTEM): only it can reach the `Winlogon` desktop, where the UAC
credential prompt, the lock screen and the sign-in screen live. On the normal
desktop it works too (a password field of a program).

- **Not on macOS**: macOS blocks synthetic keyboard input in its authorization
  dialogs and on the login window (secure input), so the password could not be
  typed where it is needed.
- **Not on Linux**: there is no reliable way to know which field has the focus
  on the greeters (GDM, SDDM, LightDM) and the polkit prompts, so the agent could
  not check that it types into a password field; typing blind could put a
  password in view in a text field or a chat window.
- **Not** in the app's own agent (without the service), in a session without
  the screen, view only, as a guest of a shared session, with switch sides, nor
  in a session on the local network without the server (the credential comes
  from the server, on its connection to the agent).

In all these cases the agent does not offer it (`Hello.credentials` false) and
the viewer does not show the menu.

## The checks before typing

The server sends the credential only on the agent's own connection to the server
(`ServerMessage.credential`, valid 60 seconds, single use). The agent then:

1. Hands it to the session it names (`session_id`), which must be in progress
   through this server, with its viewer: otherwise it is refused (`not_here`).
   A request ID seen before is refused (`used`), also when sent to another
   session.
2. Refuses it when expired: the server's `expires` against this computer's
   clock, with **30 seconds** of tolerance for clocks that differ (`expired`).
   A clock further behind only makes the window longer; the single use still
   holds.
3. Checks the session at that moment: the rules of the server and the limits of
   the technician (`Policy.no_credentials`, also "no keyboard and mouse"), the
   switches of the person at the computer or of the access profile (saved
   credentials, and keyboard and mouse). One credential at a time per session.
4. On a thread of its own, moved to the desktop that receives the input now
   (`Winlogon` for the secure desktop), asks **UI Automation** what has the
   focus:
   - "Type the password": the focused element must be a password field
     (`IsPassword`), else `not_password_field`.
   - "Type user name and password": the focused element must be an editable
     text field that is not a password one (control type Edit), else
     `not_user_field`; the user name is typed, then Tab, then the focus must be
     on a password field before the password is typed.
5. Between every character, checks that the input desktop is still the same
   (`desktop_changed`: a UAC prompt closed, the screen locked) and that the
   switch is still on: otherwise it stops at once, and Enter is not pressed.
6. Presses **Enter** only if asked and every check passed.

The characters are typed with `SendInput` and `KEYEVENTF_UNICODE` (the keyboard
layout does not matter), one every 8 ms. For a screen that ignores those
characters the agent can press the keys of the foreground window's layout
instead (with Shift, Ctrl and Alt as the layout wants): set
`NUVIRA_CREDENTIAL_TYPING=keys` for the service (a measuring aid for the live
tests; `NUVIRA_CREDENTIAL_PACE_MS` changes the pace).

The outcome goes to the server (`ClientMessage.credential_result`, for its
audit), to the viewer (`CredentialState`: the credential's name, typed or the
reason) and to the app at the computer.

## Only on approved computers

An administrator approves each computer for each credential (console → Settings →
Saved credentials → the credential's computers, with "Approve all"), for
everybody's use and for the credentials of "every device" too. Who edits a shared
address book can add a computer to it, but the password is not typed there until
an administrator has approved it. A use elsewhere is refused before the password
is read: the technician reads why and the request waits in the console. The
approval ends when the computer leaves the book or the credential moves to
another one. When approving, check the computer's **ID**: its names are chosen by
others.

**After an update from a server without approvals** the computers already in the
credential's book are approved, so that nothing stops working: look through them
once.

## When it is refused

The viewer shows the reason (keys `@agent.credential_*`):

| Key | When |
|---|---|
| `not_here` | no such session in progress on this computer (ended, another viewer's, a session on the local network) |
| `expired` | arrived more than 60 s (plus 30 s of tolerance) after the server sent it |
| `used` | the same request again |
| `rules` | the server's rules or the technician's limits: no saved credentials, or no keyboard and mouse |
| `switched_off` | switched off by the person at the computer or by the access profile (also keyboard and mouse), or during the typing |
| `unsupported` | not Windows, not the service's agent, or the secure desktop could not be reached |
| `not_password_field` | the focused element is not a password field |
| `not_user_field` | the focused element is not a user name field (or no user name is saved) |
| `desktop_changed` | the input desktop changed before or while typing |
| `failed` | the system refused the keys or UI Automation could not start (with the detail) |

## Security

- **The password's path**: Pro server → agent only, on the agent's own
  signalling connection (TLS 1.3 with the server's pinned key). It never goes
  through the relay, the viewer or the session's connection; the viewer sends
  the server only the credential's ID.
- **No logs**: the agent logs only the request's ID, the session, the
  credential's name and the result. The protocol message itself prints without
  the user name and the password (`Debug` of `Credential` in nuvira-proto), and
  inside the agent they are kept in a type that prints `<redacted>`.
- **Wiped from memory**: user name and password are moved out of the message
  into buffers wiped when dropped (`zeroize`), at the end of the typing; they
  are never stored on disk nor kept for later. The bytes of the received message
  in the network layer's buffers are not wiped by the agent (they are reused and
  overwritten).
- **Never offered where it could be typed blind** (macOS, Linux, without UI
  Automation's answer).

## Limits

- Windows only, with the NuviraHub service (see above).
- The focused field must be the right one: the technician clicks into it first.
  A program that does not mark its password field for UI Automation
  (`IsPassword`) is refused; nothing is typed.
- `KEYEVENTF_UNICODE` is taken by the lock screen, the sign-in screen and the
  UAC credential prompt of Windows 11 (live test 2026-12-01); the keys of the
  layout stay as a fallback (`NUVIRA_CREDENTIAL_TYPING=keys`, not needed so
  far). With Caps Lock on the keys mode turns the Shift of letters around.
- At the sign-in screen the password box must have the caret: right after the
  screen appears the focus can be on the user's tile, and the request is
  refused (nothing typed) until the technician clicks into the box.
- On a computer in a domain the UAC prompt takes the user name as a domain one:
  a local account is written `.\Administrator` (or `COMPUTER\Administrator`).
- A user name or password with control characters (a line break, a tab) is
  refused when saved and never typed (it would be a key: Enter in the middle).
- A session that ends because the person signs out has no report from the agent:
  its uses are in the audit and in the recording, not in the session's count.
- Refusals by the server (rules, rate limits, permissions) are in the audit only;
  the recording marks what the agent answered.
- What the technician does with the keyboard at the same moment is not held
  back: their keys could mix with the typed ones.
- The person at the computer sees the dots appear in the field, and the strip
  line; they can switch saved credentials off for the session.

## Tests

Unit tests (`client/agent/src/credentials.rs`): routing (a session not here, a
request seen before, a session ended), expiry with the tolerance, the refusals by
rules and switch, the focus decision for both modes with a fake desktop (password
field, text field, other; Tab; the desktop changing or the switch going off in
the middle; Enter only at the end), the redacted Debug; the switch, the rules,
the report's count, the app's event (`ipc.rs`), the access profile accepting
`credentials`.

Live, 2026-12-01 (Windows 11 VM in a domain, the service's agent; viewer on
Windows 10; NuviraHub Pro test server):

- lock screen: "Type password" + Enter unlocked the session;
- UAC credential prompt (administrators asked for credentials): "Type user name
  and password" + Enter opened an elevated command prompt (High integrity);
- sign-in screen after a sign-out: signed in, after a click into the box (the
  first request, with the focus on the user's tile, was refused);
- Notepad in focus on the desktop: refused (`not_password_field`), nothing
  typed;
- the switch "Saved credentials" off at the computer: the menu goes away, the
  window says not allowed; the Pro rule: refused by the server; the rate limit:
  refused after five a minute; the strip line at the computer;
- the test password found in no log (server, agent, service, app, viewer,
  upload), no database page (only ciphertext), no recording (server and
  technician's copies), no webhook, no helpdesk note.

Not tried: macOS and Linux (not offered by design), the keys mode
(`NUVIRA_CREDENTIAL_TYPING=keys`, Unicode was taken everywhere), a computer not
in a domain for the UAC prompt (same prompt, user name without `.\`).
