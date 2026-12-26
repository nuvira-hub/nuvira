# NuviraHub — Address books

[← Index](README.md)

Since 0.4.0 there are two address books:

- **Local** (open): kept by each app in `address-book.json` next to `app.json`, with the device passwords protected with DPAPI (only the same Windows user on the same PC reads them). Entries have negative IDs; groups, tags, search and the automatic add at the first connection work as in the server's books. The online state comes from the server with `GetPresence` (at most 256 IDs, once every 2 s per connection, no sign-in).
- **Central** (NuviraHub Pro, feature `pro.address_book`): described below. Its code (`server/internal/accounts` until 0.3.0) is in the private `nuvira-pro` repository. With a Pro server the app shows the local book next to the server's books.

## Central address book (Pro)

Part of phase 2 (decision D16). Like Supremo or RustDesk Pro, the address book is kept **on the server**: a technician signs in from the NuviraHub app with an account and finds their devices on any PC.

## Choices made with the user

| Topic | Choice |
|---|---|
| Accounts | Several technicians, each with their own address books |
| Device passwords | Saved, encrypted on the server (D17) |
| Account and book management | Only from the NuviraHub app (no web console before phase 5) |
| Adding devices | Automatically at the first successful connection, plus by hand |

## Model (Pro module)

| Table | Content |
|---|---|
| `accounts` | username (case-insensitive), Argon2id hash of the password, administrator flag |
| `tokens` | SHA-256 of the sign-in tokens, with expiry (30 days) |
| `books` | address books: `owner_id` set = personal book of that account ("Personal", created with the account, one per account, not shareable); `owner_id` NULL = shared book |
| `book_members` | accounts that see a shared book |
| `entries` | device ID (9 digits), name, company, contact, e-mail, phone, notes, encrypted password; one entry per device per book |

Foreign keys are enforced (`PRAGMA foreign_keys`): deleting an account deletes its tokens, its personal book and its entries.

Visibility: an account sees its personal book and the shared books it is a member of; an administrator also sees every shared book and manages accounts and shared books. An administrator cannot remove their own rights or delete their own account.

## Security

- **Account passwords**: Argon2id (2 passes, 19 MB, OWASP parameters), at least 8 characters; a 1 s pause after a failed sign-in.
- **Tokens**: random, returned only at sign-in, stored on the server as SHA-256. The app saves the token in `app.json` protected, never the password: as `token_protected`, with DPAPI on Windows and with the local address book's key (Keychain, Secret Service) elsewhere, and on Linux and macOS `app.json` is the person's alone (0600). A token in clear text written by 0.28.0 or earlier is read once and saved protected; an older app reading the new file sees no token and asks to sign in again, and a token that cannot be read on this computer (a copied file, another user, a locked keyring) counts as signed out (since the review, APP-6). Logout deletes the token; changing the password invalidates all of the account's tokens.
- **Device passwords**: AES-256-GCM with the key `address-book.key` in the server's data folder (created at first start, readable only by the owner). The database alone is not enough to read them; the key must be backed up with it.
- **Transport**: the API runs inside the QUIC/TLS connection to the server, whose certificate the app pins at the first connection (as the agent and viewer do).
- **Errors** are translation keys (`@server.denied`, `@server.password_too_short`, …) that the app shows in the user's language (D15).
- **First administrator**: `NUVIRA_ADMIN_USER` and `NUVIRA_ADMIN_PASSWORD` when the server starts with no accounts; without them an `admin` account is created with a random password written once to the server log, to be changed at the first sign-in. A lost password is reset on the server with `nuvira-server reset-password` (NuviraHub Pro README).

## Roles and member levels (Pro, with the address book)

| Role of the account | What it may do |
|---|---|
| Administrator | everything: every shared book, accounts, rules |
| Technician | connects and works on the shared books it is a member of, at its level there |
| Read only | connects only, whatever its level (its personal book stays its own) |

| Level of a member of a shared book | What it may do there |
|---|---|
| connect only (`view`) | sees the entries and connects; the app hides the passwords and offers no editing. The app still receives them to connect: it keeps them from being read off the screen, not from a determined user of that PC |
| edit (`edit`) | creates, changes and deletes the entries. In a book with a list of who may connect, or with session permissions set on a member, taking a computer out (deleting its entry, moving it to another book, changing its ID) needs `manage` |
| manage (`manage`) | also name and members of the book; it does not create or delete books (administrators) |

The server says, for each book, what the signed-in account may do (`Book.access`) and gives the members with their levels to whoever manages it. Accounts that existed before became technicians (administrators stayed so) and the members kept editing: nothing changed until an administrator changed it. Apps before 0.8.0 still work: they see `admin`, and every member they add gets level "edit".

## Two-factor authentication (Pro, entitlement `TWO_FACTOR`)

Time-based codes (TOTP, RFC 6238: SHA-1, 6 digits, 30 s), the kind of every authenticator app. Each account switches it on by itself, from the app (Settings → Account) or the web console: the server creates a secret, answers its QR code (`TwoFactorSetup`), and activates it when a code of the app is confirmed (`TwoFactorEnable`), answering ten recovery codes shown once. From then on `Login` without `otp` answers `@server.otp_required` and the app asks for the code; a recovery code replaces it once. Switching off needs password and a code (`TwoFactorDisable`); an administrator can remove it from an account whose phone is lost (`TwoFactorReset`). The secret is encrypted with `address-book.key`, the recovery codes kept as SHA-256; each code of the app is accepted once (one step before or after the current one, for clocks a little off). Without `TWO_FACTOR` in the licence it cannot be switched on, but accounts that have it keep needing the code.

## API (`proto/nuvira/v1/rendezvous.proto`)

The app opens a signalling connection with `Register.api_only` (it does not appear as a device) and sends `ApiRequest` messages, each answered by an `ApiResponse` with a result or an error.

| Request | Who | Effect |
|---|---|---|
| `Login`, `LoginToken`, `Logout` | everyone | sign in with password or saved token, sign out |
| `ChangePassword` | everyone | own password, the old one is required |
| `GetBooks` | everyone | visible books with their entries (passwords decrypted) |
| `PutEntry`, `DeleteEntry` | everyone, in visible books | create/update or delete an entry |
| `AutoAdd` | everyone | adds the device to the personal book if it is in no visible book |
| `ListAccounts`, `PutAccount`, `DeleteAccount` | administrators | account management |
| `PutBook`, `DeleteBook` | administrators | shared books and their members |

## App (`client/app/src/address_book.rs`, `ui/address-book.js`)

- Address book section of the icon rail (D18): sign-in panel, then the list of books and entries with a search field; double click or "Connect" starts the session with the saved password.
- Entry form: all fields, password included (the password field stays masked).
- Administration section (administrators only): accounts (create, set the password, administrator flag, delete) and shared books with their members.
- **Automatic add**: when the viewer reports `@connected` on its standard output, the app calls `AutoAdd` with the ID, the remote device's name and the password used.
- Single sign-on (NuviraHub Pro, "Sign in with <provider>"): the app opens the server's page in the browser and waits. Only an `https` address is opened (`client/app/src/web_links.rs`), or also `http` when the server is not NuviraHub's public one. With servers that announce `pro.sso_confirm`, that page names the ID of the device that asked and asks the person to confirm it; this is the ID of the app's address-book connection (its own key `app.key`), not the "your ID" of the main screen (the service's or the app agent's key), so the app shows it under the button while it waits: "The browser page names the ID of this sign-in: ...". Since the review (Phase 7, F-SSO-APP-ID). The button stays clickable while the app waits (up to 10 minutes): a click begins a new sign-in, which replaces the one waiting on the server (its link then says "expired"), as on the web page. The provider may never send the browser back: "Not you?" at Authentik's consent (Authentik 2026.8 has no Deny button: it cancels the flow and shows Authentik's own sign-in page), Cancel at Dex ("Approval rejected"), a tab closed; before 2026-12-02 the button stayed disabled until the 10 minutes were over. A provider that does send the refusal back (`error=access_denied`, e.g. Keycloak's "No") ends the wait at once with "sign-in with the provider failed". Tried 2026-12-02 on Fedora 44 GNOME with Authentik 2026.8.7's explicit consent flow (test 1202e): "Not you?", the button clicked again, consent Continue: signed in, no "expired" message from the first sign-in.
- If the token has expired or was revoked the app goes back to the sign-in panel; if the connection to the server dropped it reopens it with the saved token.

## Names of a computer

Decided with the user on 2026-12-17: a computer has two names and every screen shows both, on two lines, so that it is clear at a glance which is which.

- **Address book name**: the name a person gave the computer in an address book (the entry's `name`). It is read by device ID when the screen is drawn, so renaming the entry renames it in the history too (Pro console). With entries in several books, the console takes the one changed last.
- **Computer name**: the name the operating system gives the computer, as the device registered it on the server (the `devices` table) or as a record kept it (the session log keeps the name of the time).
- Line 1, bold: the address book name; line 2, small and grey: the computer name and the ID (`914 650 388`). A computer in no book: the computer name in bold, the ID under it. The same name twice (an entry added automatically takes the computer name) is shown once. Long names end in "…", the whole text is in the tooltip.
- Fixed terms in the 5 languages: "Address book name" / "Computer name"; it "Nome in rubrica" / "Nome del computer"; de "Name im Adressbuch" / "Computername"; fr "Nom dans le carnet" / "Nom de l'ordinateur"; es "Nombre en la libreta" / "Nombre del equipo" (keys `address_book.book_name`, `address_book.computer_name`).
- **App**: the book list and the suggestions under "Control a computer" show the two lines; the search finds both names. The server's books get the computer name from the server (`Entry.computer_name`, Pro servers from 2026-12-17); the book on this computer keeps the name the computer had at the last connection (`address-book.json`, field `computer`). The incoming request has the same two lines (name in a book in bold; computer name · ID under it). The computers "On this network", the session strip, the camera request, the note after a session, the tray tooltip and the support queue show the name in a book first when the other device is in one. Older servers: only the entry's name, as before.
- **Session window**: the app passes the address book name to the viewer (`nuvira viewer --book-name NAME`); the window title, the toolbar and the other windows (tools, terminal, file manager, camera, credentials) say "PC-MARINO — DESKTOP-IRO1JTF" (address book name — computer name), only the computer name when it is in no book, the address book name alone until the agent says its own name. File names of recordings and screenshots keep the computer name.
- **CSV of the book** (below): unchanged, without the computer name. Its importer takes a `computer_name` column for the entry's name, so an extra column would rename the entries when an older app imports the file.

## CSV (import and export)

"Import" and "Export" next to each book's name (`client/app/src/book_csv.rs`, commands `address_book_import` and `address_book_export`): a backup, a spreadsheet, or another tool's list once the computers have their NuviraHub IDs.

- **Columns:** `id` (the NuviraHub ID, 9 digits, spaces allowed), `name`, `company`, `contact`, `email`, `phone`, `group`, `tags` (separated by `;`, `|` or `,` inside the cell), `notes`, `password`. The header names them in any order, in English or in one of the app's languages ("Nome", "Cliente", "Gruppo", "Etichette"…); other columns are ignored; `id` is required. Commas or semicolons separate the fields (Excel with an Italian, French, German or Spanish locale writes semicolons); quoted cells may hold separators, quotes and line breaks; UTF-8 (with or without BOM) or an older Excel's ANSI.
- **Import** (books the account may edit, the local one too): a device already in the book is updated, the others added. An empty cell keeps what the entry had, the password too: a CSV cannot clear a field. Rows without a valid ID, or repeating an ID of the file, are skipped and listed with their line ("line 3: the ID has 9 digits"), as are the entries the server refuses.
- **Export:** the book's entries in the columns above, without the passwords (a CSV file is plain text), UTF-8 with BOM so that Excel reads the accents; a cell starting with `=`, `+`, `-` or `@` gets a leading `'` so that a spreadsheet keeps it as text.
- Tried 2026-11-13 on PC-LABORATORIO (the app with its own data folder, UI Automation and the Windows dialogs): an Italian file with semicolons, a quoted note on two lines and a row without ID: "Imported: 2 new, 0 updated", "line 3: the ID has 9 digits", the entries in the group "Clienti" with their tags; then the export, read back. Unit tests in `book_csv.rs`.

## Tests

- `server/internal/accounts/accounts_test.go`: sign-in, tokens, personal and shared books, visibility between accounts, administrator rights, encryption of the passwords, automatic add.
- Test of 2026-10-27 between the NUC and PC-LABORATORIO: sign-in, automatic add at the first connection, connection from the address book with the saved password, shared book seen by a second account, account management. Tested by the user.

## Rules for all the devices (policy)

Administration → "Rules for all the computers" (phase 5, 2026-10-27): the person at the computer must always accept (also with the permanent password), no file transfers, no shared clipboard, no privacy mode, no remote terminal, no TCP tunnels (since 2026-11-06, see [24-privacy-mode.md](24-privacy-mode.md) and [25-remote-terminal.md](25-remote-terminal.md)), no remote printing (since 2026-11-07, [29-remote-printing.md](29-remote-printing.md)). Stored by the server (`policy` table), sent to each device at registration (`Registered.policy`) and to every connected device as soon as an administrator changes them (`ServerMessage.policy`); applied by the agent at the start of each session. They can only restrict: a device never allows more than its own settings because of them. With "always accept" and no app open on the PC (service only), sessions are refused.

Tested on the NUC test server: rules received at registration; with the permanent password the viewer showed "waiting for the person to accept", then "no answer" after 30 s.

## To do

- Import from RustDesk/Supremo address books: their IDs are not NuviraHub IDs (a computer gets a new one when NuviraHub is installed), so their lists come in through CSV once the new IDs are written in (see "CSV").
