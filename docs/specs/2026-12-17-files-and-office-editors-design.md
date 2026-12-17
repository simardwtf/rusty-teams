# Files rail and external office editors (PdfCraft, WordCraft, GridCraft)

Status: draft for approval, 2026-12-17. Target: the owner's fork `simardwtf/rusty-teams`. Independent of the omp workspace (`2026-12-17-omp-workspace-design.md`) and the Phone rail (`2026-12-17-phone-voipms-design.md`); the projects share a few registration files (section 8).

## 1. Intent and why

The owner works in the Rusty Teams client all day. Today a Word, Excel or PDF file from a chat or a channel opens in the browser (Office for the web) or downloads to `~/Downloads`; edits made locally do not go back to OneDrive or SharePoint. The owner wants:

- a **Files rail** to browse OneDrive and SharePoint (sites, libraries, folders, search, recent, shared) without leaving the client, and
- an **"Open in" flow** that opens PDFs in **PdfCraft**, Word files in **WordCraft** and spreadsheets in **GridCraft**, and uploads saved changes back to the same file, safely.

The three editors are separate programs from the ArtCraft team (`github.com/storytold/pdfcraft`, `storytold/wordcraft`, `storytold/gridcraft`; MIT OR Apache-2.0; alpha). The client detects them on the machine; it never bundles, embeds or builds them.

## 2. Goals

1. **Capability probe first**: a read-only report of what the Teams Graph token can do for files (drives, sites, search, upload sessions, conditional writes, checkout/checkin, versions, `createLink`, delta), with a stop condition.
2. **Files rail**: My files, Recent, Shared with me, sites (followed and searched), libraries, folders, search; download, upload, new folder, rename and delete (both with confirmation), open in browser, copy link.
3. **Editor registry**: detect each editor (setting, `PATH`, `~/.local/bin`, `~/.cargo/bin`), check its version, map file types, show a setup card, and let the user pick a default per file type, including "keep Office in the browser".
4. **Open-in flow with safe save-back**: private 0700 folder per open file, editor started with the local path, saves detected with debounce and a file-stable check, upload only when the server eTag is unchanged, otherwise a conflict copy `name (conflict <time>).ext`; optional checkout/checkin; cleanup; crash recovery of pending edits.
5. **Chat integration**: the same "Open in" from file cards in chats and from the channel Files tab.

## 3. Non-goals

- Bundling, embedding, building or updating the editors. Install hints only.
- Real-time co-authoring, merging two versions, or opening a file in two editors at once.
- PowerPoint (DeckCraft is not part of this project); `.pptx` keeps opening in the browser.
- A general sync client (offline folders, background sync of whole libraries). Only files the user opened are tracked.
- Sharing management (`createLink`, invitations, permissions UI). The probe reports `createLink`; the rail's "Copy link" copies the item's `webUrl`, which opens only for people who already have access.
- Delta-based live refresh of folder views; v1 re-lists on open and on focus. Delta is probed and reported for later.
- Uploading to MailCraft or any non-Graph store. MailCraft authenticates itself and is a separate project.
- Upstreaming. Teams personal apps are on upstream's out-of-scope list (`ROADMAP.md`); this is a fork feature.

## 4. Anti-goals (failure even if it technically works)

- A save-back that overwrites a version someone else saved after the user opened the file (lost update).
- Any local change lost: cleanup or discard while the local file differs from the last uploaded copy without the user's explicit, confirmed choice.
- A file deleted or renamed on the server without a confirmation naming it.
- The Teams token, a pre-authenticated download/upload URL or any other secret on an editor's command line, in its environment, in a log line, in the edit journal or in a report.
- A remote file name escaping its private folder (path traversal), overwriting a local file, or starting with `-` on an editor's command line.
- Another local user able to read an open file's private copy.
- Invasive edits to upstream files that make rebasing hard.

## 5. Constraints and facts

Items marked **(web)** come from search summaries and are unverified; **(read)** was read in this repo on 2026-12-17; **(unknown)** is open. The plan's first task verifies every (web) and (unknown) item that a later task depends on.

| Fact | Source |
|---|---|
| Graph calls run through the Teams web page's session (`crates/session`): CDP or native HTTP with tokens taken from the page; only Microsoft hosts (incl. `sharepoint.com`) are allowed; one response is capped at 60 MiB (`MAX_DOWNLOAD_BYTES`). Requests take a `Scope`; files code uses `Files.ReadWrite` and `Files.ReadWrite.All`. | (read) `session.rs`, `trusted_url.rs`, `graph/src/files.rs`, `content.rs` |
| The token is Teams' own (first-party). A Graph call carries only what Teams was granted; whether that includes `Sites.Read(Write).All`, checkout/checkin, version history or conditional writes is **unknown**. | (unknown) |
| `crates/graph` already has: chunked upload of **new** files with numbered free names, ranged download (4 MiB chunks), folder list/create, recent files, shared with me, quick-access sites, `/sites/{id}/drive`, share resolution (`/shares/{id}/driveItem`), and public helpers `share_id`, `chunk_ranges`, `content_range`, `next_expected_start`, `parse_shared`, `parse_recent_files`. It has **no** replace-content, If-Match, rename, delete-by-user, checkout or versions calls. | (read) |
| `session::Request` has public `headers`, `body`, `body_base64`, `anonymous`; `Session::batch` returns the status of failed calls; `session::Error::Api { status, .. }` carries the HTTP status. | (read) `request.rs`, `error.rs` |
| Graph semantics: `createUploadSession` on an existing item replaces its content and accepts `If-Match` (412 on mismatch); `PATCH`/`DELETE` accept `If-Match`; `@microsoft.graph.conflictBehavior: fail` refuses an existing name; `checkout`, `checkin`, `versions` exist on `driveItem`. Whether the page transport passes `If-Match` through and returns 412 intact, and whether the commit of an upload session re-checks `If-Match`, are **unknown**. | (web) / (unknown) |
| Downloads: `app_base::downloads` has `safe_file_name` (strips bidi/format characters, separators, controls, trailing dots, Windows reserved names), `numbered_name`, `downloads_directory`, reveal helpers. Local settings live in `store.meta`/`set_meta` (e.g. `load_ask_where`). Per-account data folder: `app_base::support::local_data_dir()` (ADR 0032, 0030). | (read) |
| Chat file cards (`teams_core::FileCard { name, kind, open_url, .. }`) are activated through `FileActions` in `crates/app/src/views/conversation.rs` with `DownloadSource::Share` (share URL) or `DownloadSource::Library(DriveEntry)` (channel Files tab). `FileKind` has `Word`, `Excel`, `PowerPoint`, `Pdf`. | (read) |
| Rails are `SidebarTab` variants in `crates/app/src/views/sidebar.rs`, registered in `views/shell.rs`; layout rules in `crates/app/src/layout_guard.rs`; screenshots with `scripts/headless-shot.sh` and `--demo` (AGENTS.md). | (read) |
| `notify` 8.2 (file watching), `tempfile`, `sha2` 0.10, `libc`, `zip` and `uuid` are already in `Cargo.lock`/workspace dependencies. | (read) |
| PdfCraft: `cargo run --release -p pdfcraft -- some.pdf` opens a file; release 0.23.x; prebuilt Linux downloads on the releases page. WordCraft reads and writes `.docx` (drops charts, SmartArt, OLE on save), imports `.doc`; GridCraft uses `.xlsx` natively, no VBA. Both alpha. Binary names, `--version` output, single-instance behaviour and how they save (in place or temp-and-rename, lock files) are **unknown**. | (web) / (unknown) |

## 6. Approaches considered

| | Approach | Verdict |
|---|---|---|
| **A** | Download to a private folder, start the external editor with the path, watch for saves, upload with `If-Match`. | **Chosen.** Works with any editor that saves to a path; the server's eTag is the only lock needed. |
| B | WebDAV mount of the library (`webDavUrl`) and let the editor write there. | Rejected: needs the token inside a mount helper (a secret outside the app), no conflict detection, poor Linux support. |
| C | Embed the editors as libraries (`pdfcraft_automation`). | Rejected by the owner: editors stay separate programs. |
| D | Office desktop protocol handlers (`ms-word:ofe|u|…`). | Not available on Linux; Windows-only and out of scope for alpha editors. |

## 7. Design

### 7.1 Components

```
crates/files          (tokio, no GPUI)
  send.rs     DriveSend seam: DriveRequest → DriveResponse. SessionSend (production, Session::batch)
  stub.rs     StubGraph: in-memory drive behind DriveSend, failure injection (feature "stub-graph")
  probe.rs    capability probe, token-claim reader, report and verdict
  drive.rs    Graph files API on DriveSend: browse, search, download, replace with If-Match,
              upload new (conflictBehavior=fail), rename, delete, checkout/checkin, versions
  names.rs    remote name → local name, conflict/edited copy names, OData quoting
  editors.rs  editor table, detection, version check, file-type mapping, open choice
  edit_dir.rs private folders, snapshots, journal (edit.json)
  saveback.rs pure save-back state machine (inputs → effects)
  watch.rs    notify watcher, debounce, stable check, format completeness
  hub.rs      EditHub: runs edit sessions (download, spawn, watch, upload, cleanup, recovery)
  bin/fake_editor.rs   scripted editor for tests (feature "fake-editor")
crates/cli            + `teams-probe files-caps` (registration + one module)
crates/app-state      + files/: browser model, edit cards, editor settings (store.meta), demo data
crates/app            + files/: Files rail, browser, dialogs, edit cards, setup card; settings/files.rs;
                        "Open in" hook on file cards
```

`DriveSend` is the only seam: everything above it (URLs, headers, paging, parsing, eTags, error mapping, the state machine) runs unchanged against `StubGraph` in tests and against the Teams session in production. `crates/graph` is not modified; its public helpers are reused.

### 7.2 Capability probe (first deliverable)

`teams-probe files-caps [--scratch] [--out <dir>]` connects like the other `teams-probe` commands (the app started with `TEAMS_DEBUG_PORT=1`, or `--endpoint`).

- **Token claims**: asks the session for a Graph token, decodes only the JWT payload (no signature check, token never printed or stored) and keeps `scp`, `aud` and the app id. Scope names are not secrets.
- **Read checks** (GET only, `$top` ≤ 5): `/me/drive`, `/me/drive/root/children`, `/me/followedSites`, `/sites?search=*`, `/sites/{id}/drives`, library root children, `/me/drive/root/search(q='a')`, `POST /search/query` (driveItem, read-only), `/me/drive/recent`, `/me/drive/sharedWithMe`, `/drives/{d}/items/{i}/versions` on the first file found, `/me/drive/root/delta?token=latest`.
- **Scratch checks** (`--scratch`, only with the owner's yes, only in the owner's own OneDrive root, which only the owner sees): create `rusty-teams-probe-<8 hex>.txt` with an upload session, replace it with the right `If-Match` (expect success and a new version), replace with a stale `If-Match` (expect 412), rename with a stale `If-Match` (expect 412), checkout → discard checkout → checkout → checkin, list versions, delete the file. `createLink` is never exercised (it creates a sharing artifact); it is reported from the scope claims.
- **Report**: `files-caps.json` and `files-caps.md` in `--out` (default `docs/research/`, which is local and untracked). One row per capability: name, endpoint template (no ids), outcome `ok | denied(status, code) | failed(status, code) | inferred(scope) | not-run`. No ids, names, URLs, tenant, user or token in the report.
- **Verdict and stop condition**:
  - **Stop** (the project lead stops and reports to the owner): OneDrive list fails; or both site search and followed sites are denied (no SharePoint browsing); or, in scratch mode, a stale `If-Match` is accepted (safe save-back impossible); or replace-content is denied.
  - **Go with limits** (continue, the limit becomes visible in the UI): versions unreadable → save-back writes `name (edited <time>).ext` instead of replacing; checkout denied → libraries that require checkout open read-only; search/query denied → search only inside one drive; delta or createLink unavailable → informational.
  - Without `--scratch` the write rows are `inferred(scope)`; the verdict is then **provisional** and the plan's write tasks wait for a scratch run.

### 7.3 Files browser

- **Places**: My files (`/me/drive/root`), Recent (`/me/drive/recent`), Shared with me, Sites: followed sites first, then quick-access sites (existing), and a "Find a site" search (`/sites?search=`). A site lists its document libraries (`/sites/{id}/drives`); a library or folder lists children with paging (`@odata.nextLink`, only Graph hosts followed).
- **Search**: inside the current drive with `/drives/{d}/root/search(q='…')` (quotes doubled, percent-encoded); in My files and Recent the same on `/me/drive`. Cross-site search through `/search/query` only if the probe says it works.
- **Columns**: name with type icon, modified (relative), modified by, size; folders first; sort by name or modified. A file open in an editor shows a badge (`editing`, `uploading`, `conflict copy`, `pending`).
- **Actions** per row (menu and keyboard): Open (per-type default, 7.4), Open in `<Editor>`, Open in browser (`webUrl`), Download (reuses `app_base::downloads`, ranged), Rename, Delete, Copy link (`webUrl`). The row menu is built in `crates/app/src/files/row_menu.rs`; the MailCraft project adds one "Email this file" item there when both have landed. Toolbar: Upload (file picker; uses `conflictBehavior=fail`, then the numbered free name like the existing upload), New folder.
- **Rename**: inline field; illegal characters (`" * : < > ? / \ |`, leading/trailing spaces, trailing dot) refused before sending; extension change asks once; sent as `PATCH` with `If-Match` and `conflictBehavior=fail`; 412 → "changed by someone else, reload"; 409 → "name exists".
- **Delete**: dialog "Delete '<name>'? It moves to the recycle bin of <place>." (folders: "and everything in it"); sent with `If-Match`; refused while the file is open in an editor.
- **Limits**: upload ≤ 2 GiB, open-in-editor ≤ 250 MiB (settings); larger files get a message, never a partial transfer.

### 7.4 Editor registry

- **Table** (`editors.rs`): `PdfCraft → .pdf`; `WordCraft → .docx` (round-trip), `.doc .odt .rtf` (open only, if the spike confirms the import); `GridCraft → .xlsx .csv .ods` (round-trip if the spike confirms each). Macro formats (`.docm`, `.xlsm`) are never mapped: the editors would drop the macros. A type is **round-trip** only if the spike saw the editor save that format back in the same format; other mapped types open **view-only** (no upload, card says so).
- **Detection** per editor, first hit wins: configured path (setting), `PATH`, `~/.local/bin`, `~/.cargo/bin`. Must be a regular executable file. Version: `<bin> --version` (5 s timeout, no shell), semver parsed from the output, compared with a per-editor minimum fixed by the spike. Statuses: Ready(version, path), NotFound, NotExecutable, TooOld(found, need), VersionUnreadable. Re-run on settings change and from the setup card's "Check again".
- **Per-type default**: Word, Excel, PDF and CSV each choose one of `Ask`, `<Editor>`, `Browser` ("keep Office in the browser", today's behaviour), `Download`. Defaults: Word and Excel → Browser, PDF → Ask, CSV → Ask; the first time an editor is detected the setup card offers to switch that type to it. Stored locally in `store.meta` (`files.open.<type>`, `files.editor.<id>.path`, `files.max_edit_mib`), never in the Teams account.
- **Setup card** (Files rail and Settings > Files): one row per editor with status, path, version, minimum, "Check again", "Choose file…", and the official release URL as the install hint.

### 7.5 Open-in flow and save-back

1. **Resolve** the item (`drive_id`, `item_id`, `name`, `eTag`, `size`, parent). Refuse: folders, size over the limit, unmapped type, local-name refusal (7.9). One edit per item: opening an item already open focuses its card.
2. **Prepare**: `<local data dir>/file-edits/<edit id>/` (0700) with `doc/<local name>` (0600) and `.original` (0400, the pristine download) and `edit.json` (the journal, 0600). Download by ranges into `doc/` through a `.part` file, then rename. Journal written (`Open`, base eTag, uploaded hash = hash of the download).
3. **Spawn** the editor: `Command::new(editor_path).arg(<absolute path>)`, `--` before the path if the editor accepts it (spike), cwd = `doc/`, stdin null, stdout/stderr into a 20-line ring buffer, environment inherited minus `TEAMS_*`. No shell, nothing else on the command line. The app never kills an editor (unsaved work lives there).
4. **Watch** `doc/` with `notify`. Any event touching the tracked name (including a rename onto it, which is how temp-and-rename saves look) starts a **2 s debounce**; then the **stable check**: size and mtime equal on two reads 1 s apart, the path is a regular file (opened with `O_NOFOLLOW`; a symlink fails the edit), and the format looks complete (`.docx/.xlsx/.ods`: ZIP end-of-central-directory record present; `.pdf`: `%%EOF` in the last 1 KiB; `.csv`: valid UTF-8). Unstable → wait another round, up to 30 s, then report "save looks incomplete" and keep waiting for the next event.
5. **Snapshot** the stable file into `.snapshot` (copy, SHA-256 on the way). Same hash as the last upload → nothing to do (touch or no-op save).
6. **Upload** the snapshot with `createUploadSession` on the target item and `If-Match: <base eTag>`, then the chunks (existing chunk helpers). If the spike shows the commit does not re-check `If-Match`, use `deferCommit`, re-read the item's eTag, and commit only if it still equals the base (residual window: one round trip; named in the ADR).
   - **Success** → base eTag = returned eTag, uploaded hash = snapshot hash, journal written, card "Saved to OneDrive 14:03".
   - **412 / item gone (404) / locked by someone else** → **conflict copy**: upload the snapshot as a new file `<stem> (conflict YYYY-MM-DD HH-MM)<ext>` in the same folder with `conflictBehavior=fail` (on 409 add ` 2`, ` 3`, …). The edit's target switches to the copy; later saves update the copy with its own eTag. The original is never written again in this session. Card: "Someone else changed <name>. Your version is saved as <copy>."
   - **403** → **view-only**: saves stay local; card offers "Save a copy to My files" (upload new, root of `/me/drive`) and "Save to Downloads".
   - **Transient** (network, 429 with `Retry-After`, 5xx) → retry with backoff 5 s → 5 min; local file kept; state persisted as pending.
   - A save that happens during an upload is processed after it finishes (never lost, never interleaved).
7. **Versions**: before the first replace in a session, `GET versions`; 200 with at least one entry → replace (the server keeps prior versions). Otherwise (403, empty, probe limit) the edit uploads `<stem> (edited YYYY-MM-DD HH-MM)<ext>` as a new file and targets that file from then on. The original on the server is therefore always kept either as a version or untouched.
8. **Checkout** (7.6) when needed.
9. **Done**: "Done editing" on the card, or the editor process exits after more than 3 s with no pending upload. A process that exits within 3 s with status 0 is treated as a hand-off to an already running instance (detached): the edit stays open until "Done editing". Done = final stable check, upload if dirty, checkin if we hold a checkout, then **cleanup**: remove `doc/<name>`, `.original`, `.snapshot`, `edit.json`, the editor lock files named in the editor table, then the folder. If anything else is in `doc/` (for example a "Save as" inside the folder) the folder is kept and listed under Pending edits with "Show in folder".

**State machine** (pure, in `saveback.rs`; the hub only executes its effects):

```
Downloading ─ok→ Watching ─fs event→ Settling ─stable, hash≠uploaded→ Uploading ─ok→ Watching
                    ▲                  │ hash==uploaded → Watching          │412/404/locked→ ConflictCopy → Watching(target=copy)
                    │                  └ unstable 30 s → Watching(warn)     │403 → ViewOnly (saves kept local)
                    └──────────── Retrying ←─ transient ────────────────────┘
Done requested: Watching(clean) → Checkin? → Cleanup → Closed;   dirty → Settling → Uploading → …
                Retrying/ViewOnly/unsynced → Pending (folder kept, card stays)
```

Invariants (tested): every replace carries `If-Match` equal to the last eTag the server gave for that target; after a conflict the original target is never written again; no cleanup while `hash(doc file) ≠ uploaded hash` unless the user confirmed Discard; the journal is written before an upload starts and after it ends; at most one upload per edit at a time.

### 7.6 Checkout, check-in and versions

- Checkout is used only when a library requires it, detected either from the item (`publication.level == "checkout"` held by someone else → view-only) or from an upload refused with 423 or 409 mentioning checkout. On that refusal the hub checks the item out, retries once, and remembers the drive id (`files.checkout_drives` in `store.meta`) so later opens in that drive check out at open time.
- Check-in at Done with the comment "Edited in <Editor> via Rusty Teams". If check-in fails the card keeps "Check in" and "Discard checkout" (Graph `discardCheckout` if the probe confirmed it, else "Open in browser").
- Checked out by someone else → view-only with their name. The app never discards someone else's checkout.

### 7.7 Crash recovery

- At start, after the Teams session is ready, the hub scans `file-edits/*/edit.json` (holding an exclusive `flock` on `file-edits/.lock`, so a second instance of the same account cannot run two hubs). Unreadable journals are reported, never deleted.
- Each journal is re-attached: the watcher restarts (an editor that outlived the app keeps saving into the same folder) and the card shows "Pending edit from <time>".
- **No automatic upload after a crash** (the file may be half-written by a crashed editor): if the local hash differs from the uploaded hash, the card offers **Upload** (normal path, `If-Match`, conflict copy if needed), **Save to Downloads**, **Discard** (confirmation naming the file; local only). If hashes match and no checkout is held, the folder is cleaned up silently. A held checkout shows "Check in" / "Discard checkout".

### 7.8 Chat and channel file integration

- File cards in messages and rows in the channel Files tab get "Open in `<Editor>`" in their menu for mapped types, and a click follows the per-type default (Browser keeps today's behaviour; Download keeps today's download).
- Message cards resolve the item through `/shares/{share_id}/driveItem` (`graph::files::share_id`), the Files tab already has `drive_id`/`item_id`. Files shared by others are often read-only for the user → 403 on upload → view-only path (7.5).
- Card actions go into the shared right-click menu `crates/app/src/views/file_card_menu.rs` (agreed with the MailCraft project, pattern of `views/image_menu.rs`, hooked by `menu: Option<FileCardMenuActions>` on `FileActions` in `views/attachments.rs`; `FileCardMenuActions` has one member per project, here `open_in`); whichever project lands on `main` second adds its item to that file. The click-handler branch for the per-type default is one `match` arm in `conversation.rs`; the logic lives in `crates/app/src/files/`.

### 7.9 Security

- **Private folders**: the root `<local data dir>/file-edits/` is created with mode 0700 (no chmod after create); on every start it must be a real directory (not a symlink), owned by the effective user, mode 0700, else the feature refuses to open files and says why. Edit folders get a random 128-bit id, created with `mkdir` 0700; files are created with `O_CREAT|O_EXCL|O_NOFOLLOW` and 0600 (`.original` 0400). Reads of the edited file use `O_NOFOLLOW`. On Windows the folder inherits the user profile ACL (compile-only, 7.10).
- **Names**: the local name is `app_base::downloads::safe_file_name(remote)` truncated to 200 bytes on a char boundary keeping the extension; the lower-cased extension must equal the remote one, else the file opens in the browser only. The final path is checked to be a direct child of `doc/`. Editors always receive an absolute path, so it never starts with `-`. Display text strips bidi controls (same helper).
- **No secrets** on argv, env (inherit minus `TEAMS_*`), logs, journal or reports. Pre-authenticated download/upload URLs are logged as host only. The journal holds ids, names, eTags, hashes and times, nothing else. The feature stores no secret of its own; if a later feature needs one, it goes to the OS keyring following `crates/app-state/src/caldav_credentials.rs`.
- **Size limits**: 250 MiB open-in-editor, 2 GiB upload (settings); download aborts if the server sends more bytes than the item size.
- **Untrusted content**: file names and site names render as plain text; the app never opens a downloaded file with the system default handler from the edit flow (only the chosen editor gets it).

### 7.10 UI

```
┌ Files ─────────────────────────────────────────────────────────────────────────┐
│ My files            │ Contoso Team › Documents › Q4      [⬆ Upload] [+ Folder] [🔍 Search ] │
│ Recent              │ Name                        Modified     Modified by   Size        │
│ Shared with me      │ 📁 Drafts                    2 days ago   Anna Demo     —          │
│ ─ Sites ─────────── │ 📊 Budget.xlsx  ✎ editing    14:02        You          48 KB       │
│   Contoso Team      │ 📝 Plan.docx                 Tue          Ben Demo     21 KB       │
│   Marketing         │ 📕 Contract.pdf              12 Nov       You         1.2 MB       │
│   Find a site…      │                                                                   │
│ ─ Pending edits ─── │ ┌ Budget.xlsx · GridCraft · saved 14:03 ✓    [Show folder] [Done editing] ┐ │
│   Budget.xlsx  ●    │ └─────────────────────────────────────────────────────────────────┘ │
└────────────────────────────────────────────────────────────────────────────────┘
```

- New rail entry "Files" (`SidebarTab::Files`, added after the existing variants). Settings > Files (`SettingsSection::Files`): editor setup rows, per-type defaults, size limits, the edit-folder path with "Show".
- Edit card states: Downloading n %, Editing (last saved time), Uploading n %, Saved ✓, Conflict copy (with link to the copy), View-only (with Save a copy / Save to Downloads), Retrying (next attempt), Pending (Upload / Save to Downloads / Discard), Checked out (Check in / Discard checkout), Failed (reason, Show folder).
- `--demo`: fake places, sites, files and one card per interesting state; editors are never started in demo ("Demo: editors are not started" toast).
- Strings in `en.yml` and `de.yml` in a new top-level `files:` block, never inside existing blocks.

### 7.11 Failure behaviour

| Event | Behaviour |
|---|---|
| Probe verdict Stop | Project stops before the browser tasks; report to the owner. |
| Editor missing / too old | Setup card; "Open in" items disabled with the reason; Browser/Download still work. |
| Editor exits with an error within 3 s | Card "Editor did not start" with the stderr tail; file stays in its folder; Retry / Open in browser. |
| Teams session lost while editing | Uploads queue as Retrying; editing continues locally. |
| Disk full while downloading | `.part` removed, message; nothing opened. |
| Journal unreadable | Card "Unknown pending edit" with Show folder; nothing deleted. |
| Edit folder root insecure (symlink, wrong owner or mode) | Feature disabled with the reason; nothing written. |

## 8. Delivery

Branch `files-office` created from `main` of the fork in its own worktree (`~/src/rusty-teams-files`); remote `upstream` = `danieldaeschle/rusty-teams`. New code lives in `crates/files`, `crates/app-state/src/files/`, `crates/app/src/files/`, `crates/app/src/settings/files.rs`, `crates/cli/src/files_caps.rs`, locale keys under `files.`, one ADR.

**Shared files** (the omp workspace and Phone projects edit them too): `crates/app/src/views/sidebar.rs`, `crates/app/src/views/shell.rs`, `crates/app-base/locales/en.yml`, `crates/app-base/locales/de.yml`, `crates/app-state/src/lib.rs`, `crates/app/src/settings/{mod.rs,nav.rs}`, `crates/app-state/src/settings_section.rs` (`SettingsSection::Files`), `crates/app/src/main.rs` (`mod` line), root `Cargo.toml` (`members`). Upstream files edited only by this project: `crates/cli/src/main.rs` (one subcommand), `crates/app/src/views/conversation.rs` (one click arm). Shared with the MailCraft project: `crates/app/src/views/file_card_menu.rs` (new file, created by the first lander) and the one optional field on `FileActions` in `views/attachments.rs`; `crates/app/src/views/conversation/shared.rs` hooks the same menu for channel Files tab rows. **Rebase rule:** each edit is added lines in one contiguous block (a new enum variant at the end, a new `mod` line, a new locale block, a new match arm), never a reformat or reorder of existing lines; on conflict, rebase onto `origin/main`, keep both sides' added blocks and re-run `cargo test -p app layout_guard`.

Phases: 1 probe (stop gate). 2 editors and drive API. 3 edit sessions (save-back, recovery). 4 UI (rail, settings, chat hook). 5 ADR and docs.

## 9. Verification strategy

- **StubGraph** (in-process, behind `DriveSend`): an in-memory drive with sites, libraries, folders, items with eTags that change on every content or name change, versions, checkout state, a per-drive "requires checkout" flag, read-only items, paging, and failure injection (412, 403, 404, 409, 423, 429 with `Retry-After`, 500, a dropped chunk, a commit-time eTag change). Upload sessions return its own pre-authenticated URLs. It records every request so tests assert headers (`If-Match`, `Range`, `Content-Range`) and that no request was sent.
- **Fake editor** (`fake_editor`, feature `fake-editor`): reads a script (`FAKE_EDITOR_SCRIPT`) of steps `sleep`, `write-in-place`, `write-atomic` (temp file then rename), `write-partial` (half, pause, rest), `lock-file <name>`, `save-as <name>`, `symlink-swap`, `detach` (exit 0 at once), `exit <code>`; writes its argv and environment to a capture file so tests assert no token, URL or `TEAMS_*` variable reached it.
- **Unit**: name sanitising table (`../../x.docx`, `a/b.pdf`, `..`, `CON.xlsx`, `-rf.pdf`, RLO names, 300-byte names, trailing dots, case-only extension changes), conflict names, OData quoting, JWT claim reading (malformed, missing `scp`), probe verdict table, editor detection with fake binaries (missing, non-executable, too old, garbage version), state machine transition table and invariants, stable check (partial write, growing file, atomic rename), format completeness.
- **Integration** (`crates/files/tests`, StubGraph + fake editor): open → in-place save → upload with `If-Match`; atomic save; two quick saves → one upload; save during upload → second upload; server change → conflict copy, later saves go to the copy; 403 → view-only; 423 → checkout, retry, check-in at Done; versions denied → edited copy; transient errors → retry then success; crash (drop the hub mid-upload) → recovery card, upload on request; detached editor; symlink swap refused; Save-as file keeps the folder; root folder with wrong mode refused.
- **Real checks** (owner's yes recorded each time, owner's own OneDrive only, cleaned up afterwards): the probe (read, then scratch); one round trip per editor on a scratch file in the owner's OneDrive; a conflict produced by editing the same scratch file in Office for the web meanwhile.
- **UI**: `cargo test -p app layout_guard` cases for the rail, dialogs and cards; `cargo build -p app && scripts/headless-shot.sh "$(mktemp --suffix=.png)"` with `--demo`.
- Per AGENTS.md: `cargo fmt` (never `--all`), `cargo test -p <package> <module>`; Windows-only code built on Windows or called out.

## 10. Calls made by the designer (not agreed in conversation)

1. One new crate `files` with a `DriveSend` seam; `crates/graph` untouched, its public helpers reused.
2. The probe is a `teams-probe files-caps` subcommand; reports go to the untracked `docs/research/`; scratch mode is opt-in, own OneDrive only, and never exercises `createLink`.
3. Stop conditions and "go with limits" rules as in 7.2.
4. Always upload through upload sessions (one write path, all sizes) with `If-Match` on creation; `deferCommit` plus re-check only if the spike shows the commit does not re-check.
5. eTag (not cTag) is the guard: a rename by someone else also produces a conflict copy (the safe direction).
6. Conflict copy name `<stem> (conflict YYYY-MM-DD HH-MM)<ext>`, local time, hyphens because `:` is illegal in SharePoint names; numbered on collision. After a conflict the edit targets the copy.
7. Without readable versions, save-back writes `<stem> (edited YYYY-MM-DD HH-MM)<ext>` instead of replacing.
8. Debounce 2 s; stable = two equal reads 1 s apart plus a format check; give up after 30 s per event.
9. Edit folders in the per-account local data folder (survive reboots for recovery), not in `/tmp` or `$XDG_RUNTIME_DIR`.
10. The app never kills an editor; an editor exiting within 3 s with status 0 counts as a hand-off; "Done editing" always available.
11. No automatic upload after a crash; recovered edits wait for the user.
12. Checkout only when the library requires it (learned from a refusal, remembered per drive).
13. Files shared by others that refuse writes become view-only; copies go only where the user chooses (My files root or Downloads).
14. Per-type defaults: Word and Excel stay in the browser, PDF and CSV ask, until the user chooses; settings are local (`store.meta`).
15. Macro formats and PowerPoint are never mapped to an editor.
16. Limits: 250 MiB open-in-editor, 2 GiB upload.
17. v1 re-lists folders instead of delta; "Copy link" copies `webUrl`, no sharing UI.
18. Editor search paths: setting, `PATH`, `~/.local/bin`, `~/.cargo/bin`; macOS `.app` bundles only through the path setting.
19. `--demo` never starts editors.
20. English and German strings only; Linux verified, macOS best-effort, Windows compile-only.

## 11. Left to the builder

- Everything the probe measures: scope names that yield usable tokens, whether `If-Match` and 412 survive the page transport, whether the upload-session commit re-checks `If-Match`, `discardCheckout` availability, the error shape of "requires checkout", versions behaviour on a library without versioning (only if the owner has one).
- Editor facts from the spike: binary names, `--version` format and minimum versions, whether `--` is accepted, single-instance hand-off, save style (in place or temp-and-rename) and lock/backup file names, which formats round-trip (`.odt`, `.rtf`, `.csv`, `.ods`).
- Whether Graph returns `publication` on items in the owner's tenant (needed for "checked out by someone else" before upload).
- Icons for the rail and file types (reuse existing file-card icons where possible).
- Windows: folder ACL check, process creation flags, path length; macOS editor discovery beyond the path setting.
- Whether Teams' own Files/OneDrive app has a source in `docs/research/` for the rail's element order; if found, follow it (GUARDRAILS "must match" for content of a screen).
