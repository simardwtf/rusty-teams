# MailCraft beside Rusty Teams: launcher, unread badge and "Email this file"

Status: draft for approval, 2026-12-17. Target: the owner's fork `simardwtf/rusty-teams`. Independent of the omp workspace, phone and Files/Office projects; it shares a few registration files with them, chiefly with Files/Office (see section 8).

## 1. Intent and why

The owner reads mail in **MailCraft** ([github.com/UCSLabs/mailcraft](https://github.com/UCSLabs/mailcraft)): a clean-room Rust mail, calendar and contacts program for Microsoft 365, Outlook.com and IMAP, in public beta. Its apps are `mailcraft` (desktop), `mailcraft-cli`, `mailcraft-web` and `mailcraft-android`. (Not `ZIDAN44/mailcraft`, an unrelated project.)

Teams has no mail. The owner wants the two programs to work together without merging them: open MailCraft from the Teams rail, see how much unread mail is waiting, and send a Teams file by mail in two clicks. MailCraft stays a **separate installed program** that the user installs and updates. Teams finds it on the machine and never bundles or embeds it.

## 2. Goals

1. **Detection.** Find `mailcraft` and `mailcraft-cli` (setting, `PATH`, `~/.local/bin`, Flatpak if the spike finds an app id), read their versions and compare with a minimum version.
2. **Launcher.** A "MailCraft" item at the foot of the rail, under the tabs. A click starts MailCraft or brings its window forward. There is also an `OpenMailCraft` action.
3. **Unread badge**, but only if MailCraft offers a machine-readable count. The spike decides; see 7.3.
4. **"Email this file"** from chat file cards and from the Files rail. It opens a MailCraft draft with the file attached when MailCraft can take a file path. Otherwise it opens a new MailCraft message **without** the file, saves the file to Downloads, and says so.
5. **Setup card** when MailCraft is missing or too old. The card gives install hints and links only.

## 3. Non-goals

- **No embedded mail UI.** Teams shows no folders, messages or composer of its own.
- **No reading mail through the Teams token.** No Graph `Mail.*` call is added, and the Teams scopes are not widened.
- **No credential handling for mail.** MailCraft owns its sign-in (OAuth, keyring). Teams never sees, stores or forwards a mail password or token.
- **No bundling, downloading or installing MailCraft.** The setup card opens the release page in the browser. Nothing else.
- **No sending.** Teams never sends mail. It opens a draft, and the user presses Send in MailCraft.
- **"Open attachment in editor" is not built here.** MailCraft already opens an attachment with the system's default program (`mail.openAttachment`, owner only) and previews PDFs through `pdfcraft-cli`. If the Files/Office project makes PdfCraft, WordCraft or GridCraft the default handlers, MailCraft uses them without Teams code. A Teams-side path would cost a second download path and buy nothing.
- **No agent access.** Agents reached through the Teams MCP server get no tool that drives MailCraft. Only a user's click does.
- No calendar or contacts integration, no `mailto:` handler registration for Teams, no Windows or macOS claims beyond compiling.

## 4. Anti-goals (failure even if it technically works)

- Teams sends MailCraft's control key to a program that has not proved it is MailCraft.
- Teams issues any MailCraft command outside a fixed allowlist, above all `compose.send` or anything that deletes.
- A Teams file is mailed without the user seeing the draft first.
- A staged copy outlives the attach step. Or the opposite: the clean-up deletes anything that is not a staged copy (an original or a file in Downloads).
- The badge poller starts MailCraft, wakes it repeatedly, or reads the owner's mailbox file.
- Real mailbox content (names, subjects, addresses) appears in fixtures, logs or screenshots.

## 5. Constraints and facts

Facts marked **source** were read in the MailCraft repository at commit `a3f9547` (2026-12-17). Facts marked **machine** were observed read-only on the development machine. Everything else is unverified, and the spike (plan Task 1) checks all of it against a running MailCraft.

| Fact | Evidence |
|---|---|
| MailCraft 0.18.0 is installed from a `.deb` at `/usr/bin/mailcraft` and `/usr/bin/mailcraft-cli`. `mailcraft --version` prints `mailcraft 0.18.0 (b7136c82)`; `mailcraft-cli --version` prints `mailcraft-cli 0.18.0`. | machine |
| The owner has a real mailbox at `~/.config/mailcraft/mailbox.mailcraft` with `.lock` and `.instance` files. | machine (listed names only) |
| `mailcraft-cli` works on **mailbox files** (`info`, `folders`, `list`, `show`, `import`, `export`, `convert`, `run --cmd`, `sync`, `commands`, `detect`, `mcp`). It has no `unread`, `accounts`, `compose` or `mailto` subcommand and cannot open a window in the running app. `folders <file>` prints JSON with unread counts, but it parses the whole mailbox file. | source `apps/mailcraft-cli/src/main.rs` |
| The desktop app takes `mailcraft [--control <port> [--control-agents-only]] [--sample] [--mailbox <file>] [files or mailto: links…]`. A second start hands its files and `mailto:` links to the open window, brings that window forward, and exits. Flags are not handed over. | source `apps/mailcraft/src/main.rs` |
| A `mailto:` link starts a new message from its recipients, subject and body. **`attach=` is ignored on purpose** (engine test feeds `attach=/etc/passwd`). | source `crates/engine/src/tests.rs`, `cmd/compose.rs` |
| An `.eml` with `X-Unsent: 1` opens as a received message, not as a draft. | source `cmd/opened_file_tests.rs` |
| **Control channel:** with `--control <port>` (or `MAILCRAFT_CONTROL_PORT`) the app listens on `127.0.0.1` and takes JSON lines (one request per line, one reply per line, a 1 MiB line cap, closes after 30 s without an authorised request). Every request needs the key from `<settings>/control-key.local-<port>` (mode 0600, rewritten on every start, removed on exit). `<settings>` is `$XDG_CONFIG_HOME/mailcraft` on Linux, `~/Library/Application Support/MailCraft` on macOS and `%APPDATA%\MailCraft` on Windows. | source `docs/control-protocol.md`, `crates/control-key` |
| **The app proves itself first:** `auth.challenge {nonce}` returns `proof = HMAC-SHA256(key text, "mailcraft-control-v1 " + nonce)`. A client compares it and sends `auth {key}` only on a match. | source `docs/control-protocol.md` |
| A request with no `agent` field counts as the owner's own script. With `--control-agents-only`, every request is an agent's, and a parameter that names a file is refused. | source `docs/control-protocol.md` |
| Commands exist in 0.18.0: `mail.new` (safe; `to`, `subject`, `body`, …; answers `compose` id), `compose.attach` (safe; `{"path"}` or `{"name","data":base64}`), `compose.popOut`, `folder.list` (safe; per account `unread`, folder rows with `kind` and `unread`), `account.list`, `sync.progress`, `compose.send` (owner). 436 commands in total. | machine `mailcraft-cli commands --json`; source |
| `compose.attach` reads the file into the draft at once, keeps only the file name (not the folders), refuses more than 64 MiB per file, and allows at most 200 attachments. | source `cmd/compose.rs` (`MAX_ATTACHMENT`, `attach`) |
| `app.status` answers `opening` until the mailbox is read. Every other request gets "the mailbox is still opening" until then. | source `docs/control-protocol.md` |
| At most 13 messages can be open for writing at once. A script's `mail.new` starts in the reading pane, and a draft the owner had there is put aside and saved to Drafts. | source `docs/control-protocol.md` |
| Releases ship `.deb`, `.rpm`, `.AppImage`, `.flatpak`, `.tar.gz`, `.msi`, a macOS image and a FreeBSD tarball, unsigned. The ArtCraft Launcher also installs it on Windows and Linux. Licence is MIT OR Apache-2.0. | source README |
| Rusty Teams: rail items in `crates/app/src/views/rail.rs` (driven by `SidebarTab`), the folded-rail flyout reuses the same `RailView`, and chat file cards are in `views/attachments.rs` (`FileActions`). The download goes through `save_file` in `views/conversation.rs`. Right-click menus follow `views/image_menu.rs` (`ContextMenuExt`). Settings sections are listed in `app-state/src/settings_section.rs`; store meta keys follow `app_base::downloads::load_ask_where`; the app data root is `app_base::support::local_data_dir()`. Detected CLIs use `agents::catalog::resolve_program` (`PATH`, then `~/.local/bin`). | read `main` |

Unverified, so the spike checks it: the control channel end to end on 0.18.0, whether `--sample` still writes a key file, the Flatpak app id and its settings path, start-up time to `open`, `compose.popOut` from a script, and the reading-pane behaviour above.

## 6. Approaches considered

| | Approach | Verdict |
|---|---|---|
| **A** | Drive the **running app's control channel** as the owner's script, with a fixed command allowlist. | **Chosen.** It is the only route that opens a real draft with a file attached in the user's window, and it gives live unread counts. It needs MailCraft started with `--control`. |
| B | `mailcraft-cli mcp --connect` (the MCP bridge) | Rejected. It is the agent path: file paths are refused outside `--files DIR`, base64 data is capped by the 1 MiB line, and a user's click is not an agent. |
| C | `mailcraft-cli` on the mailbox file (`folders`, `run --cmd`) | Rejected. It parses the whole mailbox on every call, competes with the window's lock and saves, and cannot open anything in the window. |
| D | `mailto:` with `attach=` | Rejected. MailCraft ignores `attach=` by design. Plain `mailto:` hand-off is kept as the fallback. |
| E | Write an `X-Unsent` `.eml` and open it | Rejected. MailCraft opens it as a received message. |

## 7. Design

### 7.1 Components

```
crates/mailcraft-link   no GPUI, tokio: detection, version, launch, mailto link, control client, staging
crates/app-state        + mailcraft.rs: settings (store meta), availability/reach model, email mode
crates/app              + mailcraft/: service (detect, poll), rail launcher, setup card, settings page,
                          email_file flow; views/file_card_menu.rs; one hook in views/attachments.rs
```

- **Detection:** the configured path first, then `resolve_program("mailcraft")` and `resolve_program("mailcraft-cli")`, then `flatpak info <app id>` (only if the spike finds an id). Each binary's `--version` runs with a 5 s timeout. `MIN_MAILCRAFT_VERSION = "0.18.0"`. A missing `mailcraft-cli` is not an error, because nothing in v1 needs it. The result is cached, and refreshed at start-up, from Settings → "Check again", and whenever a launch fails.
- **Launch:** `mailcraft --control <port>` (or `flatpak run <id> --control <port>`), detached in its own process group with null stdio. A thread reaps the child, and nothing kills it on drop: MailCraft outlives Teams. The child inherits the environment minus `TEAMS_*`. If MailCraft is already running, this same command hands over and brings its window forward, so a click always runs it. When the "Start MailCraft with its control channel" setting is off, `--control` is left out.
- **Control client:** one short TCP connection per action or poll, to `127.0.0.1:<port>` only. The client reads the key file fresh each time (at most 1 KiB, 64 hex digits) and holds it in a type without `Debug` that is never logged. Then: `auth.challenge` with a random 32-hex nonce, a constant-time compare of the proof, and `auth` with the key only on a match. Requests are capped at 1 MiB, and every reply has a 10 s deadline. Public methods are typed: `status`, `capabilities` (from `engine.commands`), `compose_with_files`, `inbox_unread`. A private `call` accepts only `auth.challenge`, `auth`, `app.status`, `engine.commands`, `folder.list`, `mail.new`, `compose.attach`, `compose.popOut` and `ui.focus`.
- **Staging:** `<local_data_dir>/mailcraft-outgoing/<uuid>/<name>`, directory 0700 and file 0600. The name is sanitised: separators, control characters and leading dots are removed, and the name is capped at 200 bytes. Each copy is removed right after `compose.attach` answers, success or error. `release` removes only paths that resolve under the staging root. At start-up a sweep removes slots older than 1 hour.

### 7.2 UI

- **Rail launcher:** under the tab items, separated by 8 px. It has a mail icon and the label "MailCraft", with the unread count as the existing `badge_pill` when known. The tooltip says one of: "Open MailCraft · 12 unread", "Open MailCraft (unread count needs MailCraft started from Teams)", or "MailCraft is not installed". It is visible when MailCraft is detected; the setting `Show in rail` (Auto / Always / Never) overrides that. Under Always while MailCraft is missing, a click opens the setup card.
- **Setup card** (dialog, and the top of Settings → MailCraft): "MailCraft is a separate program. Teams does not install it." It links to the Releases page, `mailcraft.work` and the ArtCraft Launcher. It shows the found version against the minimum, and a "Check again" button. When MailCraft runs without its control channel, it also says: "To attach files from Teams, start MailCraft from Teams, or set `MAILCRAFT_CONTROL_PORT=<port>` in your desktop session." The app never edits the user's desktop files.
- **Settings → MailCraft:** program path (empty = automatic), control port (default 7991, the port MailCraft's docs use), "Start MailCraft with its control channel" (on), "Show unread count" (on), "Show in rail" (Auto). Status lines: version, connected or not, and whether attachments are possible.
- **Chat file card:** right-click opens a menu (`views/file_card_menu.rs`) with "Email this file". Loop components and cards without a download URL get no item.
- **Files rail** (Files/Office project, `crates/app/src/files/row_menu.rs`, `row_menu_items`): one "Email this file" item calls the same `email_file` entry point with `FileSource::Fetch` for remote rows (section 8). The channel Files tab rows (`views/conversation/shared.rs`) reuse `file_card_menu.rs`; they show the item once they pass the `email` callback.
- Strings live in their own `mailcraft:` block in `en.yml` and `de.yml`.

### 7.3 Flows

**Capability levels.** The spike decides which level ships. At run time the same three levels apply to each action, judged live from `engine.commands`.

| Level | Condition | "Email this file" | Badge |
|---|---|---|---|
| **A: attach** | The control channel answers the challenge, and `mail.new` and `compose.attach {path}` work | Draft with the file attached, popped out, window to the front | `folder.list` |
| **B: mailto** | No usable control channel (not started by Teams, `--control-agents-only`, older build), but `mailcraft mailto:` hand-off works | File saved to Downloads with the existing name rule, then `mailcraft "mailto:?subject=<name>"`, then a toast: "MailCraft can't take files from Teams right now, so the message was opened without the attachment. The file is in Downloads." with a [Show in folder] button | none |
| **C: nothing** | Neither works | Not offered | none |

If the spike finds level C on 0.18.0, the project ships **detection, launcher and setup card only**: plan Tasks 3 and 5 are dropped, and the lead reports to the owner before Task 4.

**Email this file (level A):**
1. If MailCraft is not detected, show the setup card and stop.
2. If no key file exists for the port and launching with control is on, launch, then wait up to 10 s for the key file and up to 60 s for `app.status` = `open` (polled every 500 ms). If the key file never appears, MailCraft is running without control: go to level B.
3. Check the size: over 64 MiB (known from the card, or after download) gets "too large to email; share it in Teams instead". Nothing is staged.
4. Fetch into a staging slot, with a progress toast. Local files are passed by their own path and never copied or deleted.
5. `mail.new {"subject": <file name>}`, then `compose.attach {"compose": id, "path": slot}`, then `compose.popOut {"compose": id}`, then `ui.focus`. No recipients and no body.
6. Release the slot and show the toast "Draft opened in MailCraft". On an error after `mail.new`, the draft stays open in MailCraft, the error is shown, and the slot is still released.

**Unread badge (level A only):** every 60 s, and only while the Teams window is focused, the app checks whether the key file exists. If it does not, there is no badge and no connection. If it does, the app calls `folder.list` and sums the `unread` of each `kind == "inbox"` row of every account that has no `sharedOf`. The poller never launches MailCraft and never reads the mailbox file. On an error the badge is cleared and the next poll tries again.

### 7.4 Security

- Trust boundary: same user, same machine. The key file is 0600 and belongs to MailCraft. Teams reads it the way MailCraft's docs tell local scripts to. It is not a mail credential, and it is never stored, copied, logged or shown.
- No key goes out before the HMAC proof matches. Any other listener on the port (an impostor or a stale port) gets the nonce and nothing else.
- Teams acts as the owner's script, because the user clicked. The command allowlist is the guard, so no `compose.send`, delete, settings or `ui.click` can be issued. This code is not reachable from the Teams MCP server or from agent runs.
- Starting MailCraft with `--control` lets any process of the same user that can read the key file drive MailCraft as the owner while it runs. MailCraft documents this boundary ("an agent that can run a shell or read files as the same user is outside the gate"). It is a designer call (section 10, item 3), and the setting turns it off.
- Paths handed to MailCraft are staged copies (0600, private directory) or local files the user chose. File names are sanitised. Teams-side size checks prevent a pointless 64 MiB+ download.
- Teams writes nothing to Teams or SharePoint files, so the save-back rules of the editor projects do not apply here.

### 7.5 Failure behaviour

| Event | Behaviour |
|---|---|
| Not installed, or older than the minimum | Setup card; nothing spawns |
| Launch fails (binary gone) | Detection reruns; setup card |
| Port held by something else (proof mismatch) | Treated as no control channel (level B); the status line says "port <n> is used by another program" |
| Wrong or stale key (`unauthorized`) | Read the key once more and retry once; then level B |
| Mailbox still opening after 60 s | Toast "MailCraft is still opening; try again"; slot released |
| `mail.new` refused (13 messages open) | MailCraft's error text in the toast; nothing staged is kept |
| Download fails | Existing download error text; slot released |
| MailCraft crashes mid-flow | I/O error is shown; slot released; next action relaunches |

## 8. Delivery

Branch `mailcraft` from `main` of the fork, in its own worktree (`git worktree add ../rusty-teams-mailcraft -b mailcraft main`), run by its own project lead. New code lives in `crates/mailcraft-link`, `crates/app-state/src/mailcraft.rs`, `crates/app/src/mailcraft/`, `crates/app/src/views/file_card_menu.rs`, `crates/app/src/views/conversation/email_file.rs`, locale blocks and one ADR.

**Upstream files touched, registration only:** `crates/app/src/main.rs` (`mod mailcraft;`), `crates/app/src/views/rail.rs` (one launcher child), `crates/app/src/views/shell.rs` and `views/shortcuts.rs` (`OpenMailCraft` action), `crates/app-state/src/lib.rs` (`pub mod mailcraft;`), `crates/app-state/src/settings_section.rs`, `crates/app/src/settings/nav.rs` and `settings/mod.rs` (one section), `crates/app-base/locales/{en,de}.yml`, `crates/app/Cargo.toml` and `crates/app-state/Cargo.toml` (one dependency line each). **The one hook beyond registration:** `views/attachments.rs` gains one optional field `menu: Option<FileCardMenuActions>` on `FileActions` and a right-click wrapper (the struct lives in `file_card_menu.rs`; MailCraft adds its `email` member, Files/Office its own), and `views/conversation.rs` fills it (`mod email_file;` plus one field).

**Shared with the Files/Office project and how to reconcile.** Agreed with the Files/Office designer on 2026-12-17. Files/Office adds `SidebarTab::Files` (appended last in `rail_items`), the Files rail module `crates/app/src/files/`, `SettingsSection::Files` and a top-level `files:` locale block. Both projects edit `rail.rs`, `shell.rs`, `shortcuts.rs`, `settings_section.rs`, `settings/nav.rs`, `settings/mod.rs`, `app-state/src/lib.rs`, `views/attachments.rs` and the two locale files. Rules:
1. Each project adds its own lines and its own top-level locale block (`mailcraft:`, `files:`). A conflict is resolved by keeping both, never by merging blocks.
2. The project that lands on `main` second rebases onto it and resolves.
3. MailCraft publishes `crate::mailcraft::email_file(EmailFile, window, cx)`. Whichever project lands second adds the single "Email this file" item to `row_menu_items` in `crates/app/src/files/row_menu.rs`, with `FileSource::Fetch` for remote rows and `FileSource::Local` for local ones.
4. The chat-card menu is `views/file_card_menu.rs`, and it hangs off the one optional field `FileActions::menu` (`FileCardMenuActions`, one member per project). Files/Office uses the same file and field for its "Open in <Editor>" item. Whichever project lands first creates them; the second adds its item.
The same rule covers the omp and phone branches (`rail.rs`, `shell.rs`, `lib.rs`, locales).

## 9. Verification strategy

- `crates/mailcraft-link` tests need no MailCraft. A **fake control server** (tokio listener on `127.0.0.1:0`, key file in a temp settings dir, scripted replies) covers the challenge (good, bad and missing proof), unauthorized-then-retry, line cap, still-opening, the compose sequence, the attach error, unread parsing, and the method allowlist. Fake `mailcraft` scripts printing versions cover detection.
- Fixtures are recorded by the spike from `mailcraft --sample` (MailCraft's invented mailbox) with a temporary `XDG_CONFIG_HOME`. The owner's mailbox and settings are never opened.
- An integration test is skipped unless `MAILCRAFT_BIN` is set. It starts `mailcraft --sample --control <free port>` with a temp `XDG_CONFIG_HOME`, runs `status`, `capabilities`, `inbox_unread` and `compose_with_files` on a scratch file, then quits through `app.quit`. That method is used only by this test, through the test's own raw connection.
- UI: `cargo test -p app layout_guard` with the launcher, `--demo` screenshots via `scripts/headless-shot.sh`. Demo mode spawns and connects nothing.
- Per `AGENTS.md`: `cargo fmt` per touched crate (never `--all`), `cargo test -p <package> <module>`.

## 10. Calls made by the designer (not agreed in conversation)

1. The running app's control channel is the integration surface. `mailcraft-cli` is only detected, because it offers no compose, unread or hand-off command that suits this.
2. Teams acts as the owner's script with a fixed command allowlist, not as an agent: the agent gate refuses file paths.
3. Teams starts MailCraft with `--control 7991` by default (a setting turns it off). This opens MailCraft's owner channel to same-user processes while it runs.
4. Reading MailCraft's control key file is not "credential handling": it is a local IPC key, read per connection, never stored.
5. Default port 7991, matching MailCraft's docs.
6. The unread badge is the sum of own Inbox unread from `folder.list`, polled every 60 s while Teams is focused, and only while MailCraft is already running with control.
7. Drafts get the file name as subject, with no recipients and no body; one file per action in v1.
8. Level B saves the file to Downloads and opens `mailto:` without it, and says so.
9. Staged copies are deleted right after the attach reply; a 1-hour sweep handles crashes.
10. A launcher item under the rail tabs rather than a `SidebarTab`: MailCraft has no panel in Teams.
11. The chat-card right-click menu is the one non-registration upstream hook.
12. No Teams-side "open attachment in editor" (section 3).
13. English and German strings only; Linux verified, macOS best-effort, Windows compile-only.
14. Separate `SettingsSection::MailCraft` instead of a shared "Apps" page with Files/Office.

## 11. Left to the builder

- Confirm every control-channel fact in section 5 on the installed 0.18.0 (spike), including whether `--sample` writes the key file, and record the real `folder.list` shape.
- The Flatpak app id and its settings path (`~/.var/app/<id>/config/mailcraft`?), and whether a Flatpak MailCraft can read the staging directory. If it cannot, Flatpak installs use level B for attachments.
- Whether `compose.popOut` works for a script's draft, and how a draft the owner already has in the reading pane is affected (record it; accept MailCraft's own save-to-Drafts behaviour).
- How the app spawns tokio work from GPUI (follow `crates/app/src/agents`), which toast API to use (`app-state/src/notice.rs`), and the exact mail icon from `IconName`.
- Windows detach flags and the macOS app-bundle path (`/Applications/MailCraft.app/Contents/MacOS/mailcraft`?): compile-only and best-effort respectively.
- The next free ADR number at merge time.
