# NuviraHub — REST API of the Pro server

[← Index](README.md)

A NuviraHub Pro server with the REST API in its licence (feature `pro.rest_api`) answers HTTP requests at `/api/v1` on its TCP port (the one of the WebSocket fallback, 21116 by default). Ticketing and management software can use it to read the devices (with their inventory and installed software), the address books, the session log and recordings, the support reports, the support queue and the computers' error reports, to keep the address books up to date, and to manage webhooks, saved credentials, the helpdesk connection and the server's settings. The full description is in OpenAPI 3.1 at `/api/v1/openapi.json` on every Pro server. Anyone can read that file: it says nothing about the server. The same file and a reference generated from it are on the website: [nuvirahub.dev/en/docs/api/](https://nuvirahub.dev/en/docs/api/) ([openapi.json](https://nuvirahub.dev/docs/api/openapi.json)). The table below lists the paths briefly; parameters, bodies and error codes are in the OpenAPI file.

- **Tokens.** An administrator creates them in the web console (API tab) for an account: name, read-only or read and change, expiry (30, 90 or 365 days, or never). The token (`nvh_` followed by 64 hex digits) is shown once; the server keeps only its SHA-256. The list shows the first characters, the account, the access, the expiry and the last use; a token can be revoked from there. Deleting the account deletes its tokens; changing the account's password does not.
- **Permissions.** A token acts with the role and the address books its account has at the moment of the request. Administrators see every device, book and session. Technicians and read-only accounts see the devices of their books, the sessions on those devices and their own sessions, and change only what their level allows. Reports are for administrators only. Every account sees the support queue. A read-only token may only use GET.
- **Passwords.** The passwords of the computers saved in the books can be set and changed through the API, never read: entries say only `has_password`. The support queue does not give out its tickets either.
- **Transport.** As for the console, a token sent in clear from outside the LAN is refused (`console.https_required`): over the Internet the server goes behind a reverse proxy with HTTPS that sends `X-Forwarded-Proto`, believed only from the server's own machine or a proxy listed in `NUVIRA_TRUSTED_PROXIES` (deploy/README.md). When the refusal comes through a proxy of the local network that is not listed, the code is `console.proxy_not_trusted` instead (servers after 0.99.9): the administrator must add the proxy's address to `NUVIRA_TRUSTED_PROXIES`, which the server log names. A wrong token gets a one-second pause, as a wrong password does.
- **Requests.** `Authorization: Bearer nvh_...`; JSON bodies, with unknown fields refused (so a mistyped name is an error, not a silent no-op). `PATCH` changes only the fields it carries. The times are seconds since 1970; `from` and `to` also take RFC 3339. Errors have a stable code and an English message: `{"error": {"code": "api.read_only", "message": "This API token is read only."}}`.
- **Log.** Every change made through the API is in the server's log with the account and the name of the token.

| Method and path | What |
|---|---|
| `GET /me` | The token, its account and the parts of the API the licence allows |
| `GET /devices`, `GET /devices/{id}` | Devices (filters `q`, `online`); a device with its inventory and health (light RMM) |
| `POST /devices/{id}/wake` | Wake-on-LAN from the server, when it is on the computer's network, and through another computer of the same network |
| `POST`, `GET /devices/{id}/scan` | Network scan by that computer (administrators): start it (`{"ports": true}` to check open ports too), then read the latest result |
| `GET /devices/{id}/software`, `GET /devices/{id}/software/changes` | The programs installed on a device and what was installed, removed or updated (kept 180 days); needs the light RMM ([22](22-rmm.md)) |
| `GET /software`, `GET /software/changes` | Search a program across every device the account sees (e.g. a browser older than a given version); the latest changes of every device |
| `GET`, `POST /books`; `GET`, `PATCH`, `DELETE /books/{id}` | Address books with their entries; shared books |
| `POST /books/{id}/entries`; `GET`, `PATCH`, `DELETE /entries/{id}` | Computers in the books |
| `GET /sessions` | Session log (filters `from`, `to`, `device`, `q`, `limit`) |
| `GET /recordings`; `GET /recordings/{id}/events`, `GET /recordings/{id}/video` | Session recordings (administrators): the list, the events of one, its MP4 file (range requests answered; complete recordings only) ([31](31-session-recording.md)) |
| `GET /reports` | Support time to invoice, per customer and technician |
| `GET /queue` | Support requests waiting and just taken |
| `GET`, `POST /webhooks`; `GET`, `PATCH`, `DELETE /webhooks/{id}`; `POST /webhooks/{id}/test`, `POST /webhooks/{id}/secret`; `GET /webhooks/{id}/deliveries`; `POST /webhooks/deliveries/{id}/redeliver` | Webhook endpoints (administrators): create, change, delete, send a ping, regenerate the signing secret (shown only when made), the latest deliveries and sending one again |
| `GET`, `POST /credentials`; `GET`, `PATCH`, `DELETE /credentials/{id}`; `GET`, `PATCH /credentials/settings`; `GET /credentials/log`; `GET /credentials/{id}/devices`, `POST /credentials/{id}/devices/approve`, `POST /credentials/{id}/devices/revoke`; `GET /credentials/pending` | Saved credentials (administrators, [52](52-saved-credentials.md)): a password can be set or replaced, never read (`password_set`); their rules; the audit of their use; the computers approved for a credential and the requests waiting |
| `GET`, `PUT /helpdesk`; `POST /helpdesk/test`; `GET /helpdesk/jobs`; `POST /helpdesk/jobs/{id}/retry` | The helpdesk connection (administrators): settings (the token is never answered, `token_set`), a test, the latest calls and trying one again |
| `GET`, `PUT /settings` | Server settings (administrators), such as the language of the texts the server builds (tickets, e-mails) |
| `GET /errors`; `GET`, `DELETE /errors/{device}/{id}`; `DELETE /errors/{device}` | Error reports of the computers (administrators): the devices with reports and the latest ones (filters `device`, `limit`), one with its whole text, delete one or all of a device's ([54](54-error-reports.md)) |

Tested on 2026-11-06 with the Pro test server on a Linux VM: tokens made and revoked from the console in Edge, every call from a script on Windows, read-only and technician tokens refused where they should be, a book and an entry created, changed and deleted with the password kept and never returned; and the same calls from PowerShell on another Windows PC.

Example: the sessions held on one computer since the start of the month.

```sh
curl -H "Authorization: Bearer $NUVIRA_TOKEN" \
  "https://support.example.com/api/v1/sessions?device=123456789&from=2026-11-01T00:00:00Z"
```
