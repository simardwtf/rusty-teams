# Files Rail and Office Editors Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Files rail in the Rusty Teams client to browse OneDrive and SharePoint, and an "Open in" flow that opens PDFs in PdfCraft, Word files in WordCraft and spreadsheets in GridCraft (separate programs found on the machine) and uploads saved changes back only when the server copy is unchanged, otherwise as a conflict copy.

**Architecture:** New crate `crates/files` (tokio, no GPUI) with one seam, `DriveSend`, between Graph request building and the Teams session; production sends through `Session::batch`, tests through an in-process `StubGraph`. A pure save-back state machine (`saveback.rs`) decides; `EditHub` executes (download, spawn editor, watch, upload, cleanup, recovery). View models in `crates/app-state/src/files/`, UI in `crates/app/src/files/`. `crates/graph` is not modified; its public helpers are reused.

**Tech Stack:** Rust 2024, tokio (workspace features), serde_json, chrono, `notify` 8.2, `sha2` 0.10, `libc`, `tempfile` (dev), `zip`-free format checks, GPUI (vendored); PdfCraft, WordCraft, GridCraft as external binaries.

**Spec:** `docs/specs/2026-12-17-files-and-office-editors-design.md` (read it first; section numbers below refer to it).

## Global Constraints

- Branch `files-office` created from `main` of the fork (`simardwtf/rusty-teams`) in its own worktree `../rusty-teams-files`; remote `upstream` = `danieldaeschle/rusty-teams`. Independent of `omp-workspace` and `phone-voipms`.
- New code only in `crates/files`, `crates/app-state/src/files/`, `crates/app/src/files/`, `crates/app/src/settings/files.rs`, `crates/cli/src/files_caps.rs`, a top-level `files:` locale block, one ADR. Upstream files are edited for registration only.
- **Shared files** (other projects edit them too): `crates/app/src/views/sidebar.rs`, `views/shell.rs`, `crates/app-base/locales/{en,de}.yml`, `crates/app-state/src/lib.rs`, `crates/app-state/src/settings_section.rs`, `crates/app/src/settings/{mod.rs,nav.rs}`, `crates/app/src/main.rs`, root `Cargo.toml` (`members`), and with the MailCraft project `crates/app/src/views/file_card_menu.rs` plus the one optional field on `FileActions` in `views/attachments.rs`. **Rebase rule:** every edit there is one contiguous block of added lines (variant at the end, `mod` line, locale block, match arm); never reorder or reformat; on conflict rebase onto `origin/main`, keep both sides' blocks, re-run `cargo test -p app layout_guard`.
- **Stop condition:** Task 1's verdict `Stop` (spec 7.2) ends the project at Task 1: report to the owner, do not start Task 3. A `Provisional` verdict (no scratch run) blocks Task 4 until a scratch run is done.
- Save-back: every replace carries `If-Match` with the last eTag the server returned for that target; 412/404/locked-by-other → conflict copy `<stem> (conflict YYYY-MM-DD HH-MM)<ext>`; the original is never written again in that edit; no automatic upload after a crash; no cleanup of unsynced changes without a confirmed Discard.
- Temp files: root `<local data dir>/file-edits/` mode 0700, owned by the user, not a symlink, checked on every start; edit folders 0700 with a 128-bit random id; files `O_CREAT|O_EXCL|O_NOFOLLOW` 0600 (`.original` 0400).
- Editors get exactly one argument (the absolute path, after `--` if Task 2 shows it is accepted); env inherited minus `TEAMS_*`; no shell; the app never kills an editor.
- Never on argv, env, logs, journal, reports, fixtures or screenshots: the token, pre-authenticated URLs (logged as host only), real names, ids or URLs. Fixtures use `contoso.example`, `Anna Demo`, `Ben Demo`. UI checks use `--demo`.
- **Real-account steps need the owner's explicit yes in the conversation, recorded in the task report, every time.** Only the signed-in user's own OneDrive; scratch files named `rusty-teams-probe-*`; deleted afterwards. Without the yes the step is skipped and reported as skipped.
- Constants: `DEBOUNCE = 2 s`, `STABLE_GAP = 1 s`, `STABLE_GIVE_UP = 30 s`, `DETACH_WINDOW = 3 s`, `BACKOFF = 5 s .. 5 min`, `MAX_EDIT_BYTES = 250 MiB` and `MAX_UPLOAD_BYTES = 2 GiB` (settings), `MAX_LOCAL_NAME_BYTES = 200`, `VERSION_TIMEOUT = 5 s`.
- Strings: `en.yml` and `de.yml` only. Format with `cargo fmt -p <crate>` (never `--all`). Test with `cargo test -p <package> <filter>`.
- v1 verified on Linux; macOS best-effort; Windows code must compile and is not claimed working until built and run there.

## Review Focus

1. Lost update: a server change between open and save always yields a conflict copy, including a change during the upload itself; a save during an upload is uploaded after it; two quick saves give one upload. (Tasks 4, 6, 7)
2. Local data loss: Done, Discard, crash, restart, view-only, retries and Save-as files never delete a local file whose hash differs from the last upload without a confirmed Discard. (Tasks 6, 7)
3. Temp-file safety: root folder mode/owner/symlink checks; `O_NOFOLLOW` reads; a symlink swapped in by the editor is never uploaded; remote names like `../../x.docx`, `a/b.pdf`, `-rf.pdf`, RLO names never leave `doc/`. (Tasks 5, 7)
4. Secrets: no token or pre-authenticated URL in argv, env, logs, journal or probe report. (Tasks 1, 7)
5. Destructive actions: rename and delete only after a confirmation naming the item, sent with `If-Match`; delete refused while the item is open in an editor. (Tasks 4, 9)

---

### Task 1: Worktree and capability probe (first deliverable, stop gate)

**Review:** per-task — security (token handling; account writes in scratch mode)

**Domain skills:** engineer.

**Files:**
- Create: `crates/files/Cargo.toml`, `crates/files/src/lib.rs`, `crates/files/src/send.rs`, `crates/files/src/probe.rs`, `crates/files/src/stub.rs` (feature `stub-graph`), `crates/cli/src/files_caps.rs`
- Modify (registration): root `Cargo.toml` (`members`), `crates/cli/Cargo.toml` (dependency `files`), `crates/cli/src/main.rs` (`FilesCaps` variant and dispatch)
- Test: `crates/files/tests/probe.rs`

**Interfaces:**
- Produces:
  - `pub struct DriveRequest { pub method: session::Method, pub url: String, pub headers: Vec<(String, String)>, pub body: DriveBody, pub auth: Auth }`; `pub enum DriveBody { None, Json(Value), Bytes(Vec<u8>) }`; `pub enum Auth { Graph, PreAuthenticated }`; `pub struct DriveResponse { pub status: u16, pub body: Value, pub bytes: Option<Vec<u8>>, pub retry_after: Option<String> }`
  - `pub trait DriveSend: Send + Sync { fn send(&self, request: DriveRequest) -> BoxFuture<'_, Result<DriveResponse, SendError>>; }`; `pub struct SessionSend { session: session::Session, scope: session::Scope }` (maps to `session::Request`: `with_body` for JSON, `anonymous_bytes` for pre-authenticated chunks, `anonymous_binary_get` with `Range` for downloads; uses `Session::batch` so failed statuses come back as values); `pub const GRAPH_V1: &str = "https://graph.microsoft.com/v1.0"`
  - `pub struct TokenClaims { pub scopes: Vec<String>, pub audience: String, pub app_id: Option<String> }`; `pub fn claims_from_jwt(token: &str) -> Result<TokenClaims, ProbeError>` (payload only; the token is never stored, logged or part of an error)
  - `pub enum Capability { OneDrive, OneDriveList, FollowedSites, SiteSearch, SiteDrives, LibraryList, DriveSearch, SearchQuery, Recent, SharedWithMe, Versions, Delta, UploadSession, ReplaceIfMatch, StaleIfMatchRefused, RenameIfMatch, Checkout, DiscardCheckout, Checkin, CreateLink }`; `pub enum Outcome { Ok, Denied { status: u16, code: Option<String> }, Failed { status: u16, code: Option<String> }, Inferred { scope: String }, NotRun }`
  - `pub async fn run_read(send: &dyn DriveSend) -> Vec<(Capability, Outcome)>`; `pub async fn run_scratch(send: &dyn DriveSend) -> Vec<(Capability, Outcome)>` (creates and always deletes `rusty-teams-probe-<8 hex>.txt` in `/me/drive/root`, also on failure)
  - `pub enum Verdict { Go, GoWithLimits(Vec<Limit>), Provisional(Vec<Limit>), Stop(Vec<StopReason>) }`; `pub fn verdict(claims: &TokenClaims, results: &[(Capability, Outcome)], scratch_ran: bool) -> Verdict` (rules: spec 7.2); `pub struct ProbeReport { .. }`; `pub fn render_json(&ProbeReport) -> String`; `pub fn render_markdown(&ProbeReport) -> String`
  - `pub struct StubGraph` (feature `stub-graph`): `StubGraph::new()`, `add_drive`, `add_site`, `add_item`, `fail_next(matcher: &str, status: u16, code: Option<&str>)`, `requests() -> Vec<DriveRequest>`; `impl DriveSend for StubGraph` (this task: the routes `run_read`/`run_scratch` touch; Tasks 3 and 4 extend it)
  - CLI: `teams-probe files-caps [--scratch] [--out <dir>]` (default `docs/research/`)

- [ ] **Step 1: Worktree and baseline.** In the main checkout: `git fetch origin upstream`, `git worktree add -b files-office ../rusty-teams-files origin/main`; copy the spec and this plan in; commit `docs: files rail and office editors design and plan`; `cargo build -p app` and `cargo test -p graph`. Expected: both pass; if `app` does not build, stop and report. `git push -u origin files-office`.
- [ ] **Step 2: Failing tests** (`crates/files/tests/probe.rs`, StubGraph):
  - `claims_read_scp_aud_and_app_id`, `malformed_or_unsigned_token_is_an_error_without_the_token_text` (error `Display` does not contain any token segment).
  - `read_probe_marks_denied_sites_as_denied` (stub answers 403 `accessDenied` for `/sites?search=*`).
  - `read_probe_sends_only_gets_and_the_search_query_post` (assert on `requests()`).
  - `scratch_probe_deletes_its_file_even_when_a_step_fails` (stub fails the checkout).
  - `stale_if_match_accepted_means_stop`, `onedrive_list_denied_means_stop`, `sites_denied_both_ways_means_stop`, `versions_denied_is_a_limit_not_a_stop`, `without_scratch_the_verdict_is_provisional`.
  - `report_contains_no_ids_names_urls_or_tenant` (stub data uses marker strings; neither rendering contains them).
- [ ] **Step 3: Run** `cargo test -p files --features stub-graph probe` → FAIL (crate missing).
- [ ] **Step 4: Implement** the items above and the CLI subcommand. Token: `session.access_token(App::Teams, &Scope::graph(name), false)` for each candidate scope name (`Files.ReadWrite.All`, `Sites.Read.All`, `Sites.ReadWrite.All`); report which names return a token and the union of `scp`. Run → PASS.
- [ ] **Step 5: Read run (owner's yes).** Ask: "May I run the read-only files probe against your account? It lists your OneDrive root, followed sites and one library, and stores no names or ids." Start the app with `TEAMS_DEBUG_PORT=1 cargo run -p app`, then `cargo run -p cli -- files-caps`. Record the verdict.
- [ ] **Step 6: Scratch run (owner's separate yes).** Ask: "May I create, edit, check out/in and delete one scratch file `rusty-teams-probe-….txt` in your OneDrive root?" Run with `--scratch`. Confirm in OneDrive (owner looks) that the file is gone; if not, delete it by hand with the owner.
- [ ] **Step 7: Record the decisions** at the top of `crates/files/src/send.rs` as a comment block: scope name used per call family (`FILES_SCOPE_NAME`, `SITES_SCOPE_NAME` constants), whether the commit re-checks `If-Match` (`COMMIT_RECHECKS_IF_MATCH: bool`), whether `discardCheckout` works. **If the verdict is `Stop`, stop here and send the owner the Markdown report.** Commit `feat(files): capability probe`.

### Task 2: Editor spike and registry

**Domain skills:** engineer.

**Files:**
- Create: `crates/files/src/editors.rs`, `crates/files/tests/editors.rs`, `crates/files/tests/fixtures/editors/` (scripts printing recorded `--version` outputs)
- Modify: `docs/research/files-editors.md` (local, untracked notes)

**Interfaces:**
- Produces: `pub enum EditorId { PdfCraft, WordCraft, GridCraft }`; `pub enum FileType { Pdf, Docx, Doc, Odt, Rtf, Xlsx, Csv, Ods }`; `FileType::from_extension(ext: &str) -> Option<FileType>` (lower-cased; `docm`/`xlsm`/`pptx` → `None`); `pub struct EditorSpec { pub id: EditorId, pub binaries: &'static [&'static str], pub min_version: &'static str, pub round_trip: &'static [FileType], pub open_only: &'static [FileType], pub accepts_double_dash: bool, pub lock_patterns: &'static [&'static str], pub release_url: &'static str }`; `pub const EDITORS: [EditorSpec; 3]`; `pub fn editor_for(ty: FileType) -> Option<&'static EditorSpec>`; `pub struct SearchPaths { pub path_var: Option<OsString>, pub home: Option<PathBuf> }`; `pub enum EditorStatus { Ready { path: PathBuf, version: String }, NotFound, NotExecutable(PathBuf), TooOld { path: PathBuf, found: String, need: &'static str }, VersionUnreadable(PathBuf) }`; `pub async fn detect(spec: &EditorSpec, configured: Option<&Path>, search: &SearchPaths) -> EditorStatus`; `pub enum OpenChoice { Ask, Editor(EditorId), Browser, Download }`; `pub fn resolve_choice(ty: FileType, chosen: Option<OpenChoice>, status: &EditorStatus) -> OpenChoice` (an `Editor` choice whose status is not `Ready` falls back to `Ask`).

This task installs programs: ask the owner before Step 1.

- [ ] **Step 1: Install (owner's yes).** Download the Linux release of each editor from `github.com/storytold/{pdfcraft,wordcraft,gridcraft}/releases/latest` into `~/.local/bin` (or another folder on `PATH`). Record versions and SHA-256 of the downloads.
- [ ] **Step 2: Observe**, in `P=$(mktemp -d)` with demo files (generate a `.docx`/`.xlsx`/`.ods`/`.csv`/`.pdf` from public sample content): binary name; `--version` output; whether `<bin> -- <path>` works; whether a second launch while one runs exits at once (hand-off); save style (`inotifywait -m $P` while saving: in-place write or temp-and-rename, names of lock/backup files); for each type, whether Save writes the same format back (`file` and a re-open). Write the notes.
- [ ] **Step 3: Failing tests:** `pdf_maps_to_pdfcraft_docx_to_wordcraft_xlsx_csv_ods_to_gridcraft`, `macro_and_pptx_types_are_unmapped`, `open_only_types_are_not_round_trip`, `configured_path_wins_over_path_var`, `found_in_local_bin_then_cargo_bin`, `missing_is_not_found`, `non_executable_is_rejected` (Unix), `older_than_min_is_too_old`, `garbage_version_is_unreadable`, `slow_version_times_out_as_unreadable` (script sleeps 10 s; returns within 6 s), `editor_choice_without_ready_editor_falls_back_to_ask`.
- [ ] **Step 4: Run** `cargo test -p files editors` → FAIL. **Implement** with the facts from Step 2 (`round_trip` only for formats seen to round-trip). Run → PASS.
- [ ] **Step 5: Commit** `feat(files): editor registry`.

### Task 3: Drive read API

**Files:**
- Create: `crates/files/src/drive.rs` (read half), `crates/files/src/names.rs` (only `odata_quote` here), `crates/files/tests/drive_read.rs`
- Modify: `crates/files/src/stub.rs` (sites, libraries, children paging, search, recent, shared, shares, ranged content)

**Interfaces:**
- Consumes: `DriveSend`; `graph::files::{share_id, download_ranges, DOWNLOAD_CHUNK_BYTES}`, `graph::cloud_files::{parse_shared, parse_recent_files}` where their shapes fit.
- Produces: `pub struct Drive { send: Arc<dyn DriveSend> }`; `pub struct ItemRef { pub drive_id: String, pub item_id: String }`; `pub struct Item { pub item: ItemRef, pub name: String, pub etag: String, pub size: u64, pub is_folder: bool, pub web_url: String, pub modified_at: Option<DateTime<Utc>>, pub modified_by: Option<String>, pub parent: Option<ItemRef>, pub checked_out_by: Option<String> }`; `pub struct Site { pub id: String, pub name: String, pub web_url: String }`; `pub struct Library { pub drive_id: String, pub name: String }`; `pub struct Page<T> { pub items: Vec<T>, pub next: Option<String> }`; methods `my_drive_root()`, `followed_sites()`, `search_sites(q)`, `libraries(site_id)`, `children(folder: &ItemRef, next: Option<&str>) -> Page<Item>`, `search(drive_id: Option<&str>, q: &str) -> Page<Item>`, `recent()`, `shared_with_me()`, `item(&ItemRef)`, `item_from_share(open_url: &str)`, `download_to(item: &Item, out: &mut dyn Write, progress: &dyn Fn(u8), max_bytes: u64) -> Result<u64, DriveError>`; `pub enum DriveError { PreconditionFailed, NotFound, Forbidden, Locked { message: String }, NameConflict, TooLarge { limit: u64 }, Throttled { retry_after: Option<Duration> }, Unavailable { status: u16 }, Network(String), Malformed(String) }` with `is_transient()`; `pub fn odata_quote(q: &str) -> String`.

- [ ] **Step 1: Failing tests:** `children_follow_next_link_pages`, `foreign_next_link_is_refused` (a `nextLink` to a non-Graph host → `Malformed`, nothing sent), `search_quotes_single_quotes_and_percent_encodes` (`O'Brien 50%`), `item_from_share_uses_share_id`, `download_uses_ranges_and_reports_progress`, `download_stops_when_server_sends_more_than_size`, `download_over_max_bytes_is_too_large_before_any_range`, `status_mapping_table` (412, 403, 404, 409, 423, 429 with `Retry-After: 7`, 500, malformed JSON), `checked_out_by_is_read_from_publication`.
- [ ] **Step 2: Run** `cargo test -p files --features stub-graph drive_read` → FAIL. **Implement.** Run → PASS.
- [ ] **Step 3: Commit** `feat(files): drive browse, search and download`.

### Task 4: Drive write API

**Review:** per-task — destructive (replace, rename, delete; conditional writes)

**Files:**
- Modify: `crates/files/src/drive.rs` (write half), `crates/files/src/stub.rs` (upload sessions, PATCH, DELETE, checkout/checkin/discard, versions, eTag bump, commit-time change injection)
- Test: `crates/files/tests/drive_write.rs`

**Interfaces:**
- Consumes: Task 1 constants `COMMIT_RECHECKS_IF_MATCH`, `graph::files::{chunk_ranges, content_range, next_expected_start}`.
- Produces: `replace_content(target: &ItemRef, if_match: &str, snapshot: &Path, progress: &dyn Fn(u8)) -> Result<Item, DriveError>`; `upload_new(folder: &ItemRef, name: &str, snapshot: &Path, progress: &dyn Fn(u8)) -> Result<Item, DriveError>` (`conflictBehavior=fail`; `NameConflict` on 409); `rename(item: &ItemRef, if_match: &str, new_name: &str) -> Result<Item, DriveError>`; `delete(item: &ItemRef, if_match: &str) -> Result<(), DriveError>`; `create_folder(parent: &ItemRef, name: &str) -> Result<Item, DriveError>`; `checkout(&ItemRef)`, `checkin(&ItemRef, comment: &str)`, `discard_checkout(&ItemRef)`; `versions(&ItemRef) -> Result<Vec<VersionInfo>, DriveError>`.

- [ ] **Step 1: Failing tests:**
  - `replace_sends_if_match_on_create_upload_session` (exact header value), `replace_with_stale_etag_is_precondition_failed_and_uploads_no_chunk`.
  - `server_change_during_upload_is_precondition_failed` (stub changes the eTag between session creation and the last chunk; with `COMMIT_RECHECKS_IF_MATCH = false` the code uses `deferCommit`, re-reads the item and does not commit).
  - `replace_reads_the_snapshot_in_chunks_and_retries_a_dropped_chunk_from_next_expected_range`.
  - `upload_new_refuses_existing_name_with_name_conflict`.
  - `rename_and_delete_send_if_match`, `delete_with_stale_etag_deletes_nothing`.
  - `checkout_checkin_discard_round_trip`, `versions_lists_entries_and_403_is_forbidden`.
- [ ] **Step 2: Run** `cargo test -p files --features stub-graph drive_write` → FAIL. **Implement.** Run → PASS.
- [ ] **Step 3: Commit** `feat(files): conditional replace, rename, delete, checkout`.

### Task 5: Local names, private edit folders and the journal

**Review:** per-task — security (temp-file handling, path traversal) and persisted format (journal)

**Files:**
- Create: `crates/files/src/edit_dir.rs`; extend `crates/files/src/names.rs`
- Test: `crates/files/tests/names.rs`, `crates/files/tests/edit_dir.rs`

**Interfaces:**
- Consumes: `app_base::downloads::safe_file_name` (add `app-base` as a dependency if it does not pull GPUI; otherwise copy the function into `names.rs` with a comment naming its source and a test pinning both to the same table), `FileType`.
- Produces:
  - `pub struct LocalName { pub file_name: String, pub file_type: FileType }`; `pub fn local_name(remote: &str) -> Result<LocalName, NameError>`; `NameError::{Unmapped, ExtensionChanged, Empty}`; `pub fn conflict_copy_name(remote: &str, at: NaiveDateTime, n: usize) -> String`; `pub fn edited_copy_name(remote: &str, at: NaiveDateTime, n: usize) -> String`; `pub fn validate_new_name(name: &str) -> Result<(), RenameError>` (spec 7.3 rules).
  - `pub struct EditRoot`; `EditRoot::open(base: &Path) -> Result<EditRoot, RootError>` (creates `file-edits` 0700 if missing; refuses symlink, foreign owner, group/other bits; takes `flock` on `.lock`; `RootError::{Insecure(String), Locked, Io}`); `EditRoot::create(&self, local: &LocalName) -> io::Result<EditDir>`; `EditRoot::scan(&self) -> Vec<(EditDir, Result<Journal, JournalError>)>`.
  - `pub struct EditDir { pub id: String, pub path: PathBuf }`; `doc_path()`, `create_doc() -> io::Result<File>` (via `.part`, renamed on `finish`), `write_original_from_doc()`, `snapshot() -> Result<Snapshot, SnapshotError>` (`O_NOFOLLOW`; `SnapshotError::NotRegularFile` for a symlink), `foreign_files(lock_patterns) -> Vec<String>`, `remove_known(self, lock_patterns) -> Result<(), Kept>` (keeps the folder if foreign files remain).
  - `pub struct Journal { pub schema: u32, pub edit_id: String, pub item: ItemRef, pub parent: Option<ItemRef>, pub remote_name: String, pub local_name: String, pub editor: EditorId, pub target: Target, pub base_etag: String, pub uploaded_sha256: String, pub checkout_held: bool, pub state: JournalState, pub opened_at: DateTime<Utc>, pub updated_at: DateTime<Utc> }`; `pub enum Target { Original, Copy { item: ItemRef, name: String } }`; `pub enum JournalState { Open, Pending, ViewOnly }`; `EditDir::write_journal(&Journal)` (temp file, `fsync`, rename, `fsync` dir; 0600); `EditDir::read_journal()`. `schema = 1`; unknown fields ignored; a higher schema is reported, never rewritten.

- [ ] **Step 1: Failing tests:**
  - names: table over `../../x.docx`, `a/b.pdf`, `..`, `CON.xlsx`, `-rf.pdf`, `report\u{202E}fdp.docx`, a 300-byte stem, `Budget.XLSX`, `plan.docx.` (trailing dot), `x.docm` → expected `LocalName` or error; the resulting path is always a direct child of `doc/`; `conflict_copy_name("Budget.xlsx", 2026-12-17 14:03, 0) == "Budget (conflict 2026-12-17 14-03).xlsx"`, with `n = 2` → `"Budget (conflict 2026-12-17 14-03) 2.xlsx"`; names without extension; `validate_new_name` table.
  - edit_dir (Unix): `root_is_created_0700`, `root_symlink_is_insecure`, `root_with_group_bits_is_insecure`, `second_open_of_the_same_root_is_locked`, `edit_folder_is_0700_and_doc_0600_and_original_0400`, `create_doc_refuses_existing_file` (`O_EXCL`), `snapshot_of_a_symlink_is_refused`, `journal_round_trips_and_survives_a_torn_write` (a leftover temp file is ignored), `journal_never_contains_url_or_token_fields` (serialize and assert keys), `foreign_file_keeps_the_folder`, `lock_files_are_removed_with_the_folder`.
- [ ] **Step 2: Run** `cargo test -p files names edit_dir` → FAIL. **Implement** (`std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, MetadataExt}`, `libc::{O_NOFOLLOW, geteuid}`; Windows: plain create, `#[cfg]`-gated checks reported as "not checked on Windows"). Run → PASS.
- [ ] **Step 3: Commit** `feat(files): private edit folders, safe names, journal`.

### Task 6: Save detection and the save-back state machine

**Review:** per-task — data loss (save-back and conflict state machine)

**Files:**
- Create: `crates/files/src/saveback.rs`, `crates/files/src/watch.rs`
- Test: `crates/files/tests/saveback.rs`, `crates/files/tests/watch.rs`

**Interfaces:**
- Produces:
  - `pub struct SaveMachine`; `SaveMachine::new(journal: &Journal) -> Self`; `fn on(&mut self, input: Input) -> Vec<Effect>`; `fn state(&self) -> &EditState`.
  - `pub enum Input { Downloaded { etag: String, sha256: String }, FsEvent, Stable { sha256: String }, Unstable, GaveUp, UploadOk { etag: String }, UploadFailed(DriveError), CopyOk { item: ItemRef, name: String, etag: String }, VersionsKnown(bool), CheckoutOk, CheckinOk, EditorExited { early_ok: bool }, DoneRequested, DiscardConfirmed, Recovered { local_sha256: String } }`
  - `pub enum Effect { StartDebounce, CheckStable, Snapshot, Replace { target: ItemRef, if_match: String }, UploadCopy { name: String }, UploadEdited { name: String }, FetchVersions, Checkout, Checkin, Persist, Notify(EditStatus), Cleanup, KeepFolder, ScheduleRetry(Duration) }`
  - `pub enum EditState { Downloading, Watching { dirty: bool }, Settling, Uploading { queued: bool }, Retrying { attempt: u32 }, ViewOnly, Pending, Closing, Closed }`; `pub enum EditStatus { .. }` (spec 7.10 card states).
  - `watch.rs`: `pub struct SaveWatcher`; `SaveWatcher::start(dir: &Path, tracked: &str) -> Result<(SaveWatcher, mpsc::Receiver<()>), notify::Error>` (one `()` per settled burst after `DEBOUNCE`, including renames onto the tracked name); `pub async fn stable(path: &Path, ty: FileType) -> Stability` (`Stable` / `Unstable` / `NotRegularFile`); `pub fn looks_complete(ty: FileType, bytes_tail: &[u8]) -> bool`.

- [ ] **Step 1: Failing tests** (`saveback.rs`, table-driven, no I/O):
  - `save_then_upload_carries_base_etag`; `upload_ok_moves_base_etag_forward`.
  - `same_hash_does_not_upload`.
  - `precondition_failed_uploads_conflict_copy_then_targets_it`; `after_conflict_no_effect_ever_targets_the_original` (property: run 200 random input sequences, assert every `Replace.target` after the first `UploadCopy` is the copy).
  - `not_found_and_locked_by_other_also_give_a_copy`; `copy_name_conflict_retries_with_number`.
  - `forbidden_becomes_view_only_and_never_replaces`.
  - `transient_error_retries_with_backoff_5s_to_5min_and_never_copies`.
  - `fs_event_during_upload_queues_exactly_one_more_upload`.
  - `versions_unavailable_uploads_edited_copy_instead_of_replacing`.
  - `locked_for_checkout_checks_out_and_retries_once`.
  - `done_while_dirty_uploads_first_then_cleans_up`; `done_while_retrying_or_view_only_keeps_the_folder_as_pending`.
  - `early_ok_exit_is_a_hand_off_not_done`.
  - `recovered_changes_wait_for_the_user` (no `Replace` until an explicit upload input); `discard_only_after_confirmation`.
  - `persist_precedes_every_replace_and_follows_every_result` (effect order).
  - `watch.rs`: `in_place_write_fires_once_after_debounce`, `temp_then_rename_fires`, `other_files_do_not_fire`, `growing_file_is_unstable`, `zip_without_end_record_is_incomplete`, `pdf_without_eof_is_incomplete`, `invalid_utf8_csv_is_incomplete`, `symlink_is_not_regular_file`.
- [ ] **Step 2: Run** `cargo test -p files saveback watch` → FAIL. **Implement** the machine as a `match (state, input)` with no clocks (the hub owns timers) and the watcher with `notify::RecommendedWatcher` plus a tokio debounce. Run → PASS; run `saveback` 20× in a loop (property test seeds differ per run; print the seed on failure).
- [ ] **Step 3: Commit** `feat(files): save detection and save-back state machine`.

### Task 7: EditHub, fake editor and crash recovery

**Review:** per-task — data loss and concurrency (executor of the state machine, recovery, process handling)

**Domain skills:** engineer.

**Files:**
- Create: `crates/files/src/hub.rs`, `crates/files/src/bin/fake_editor.rs` (feature `fake-editor`)
- Test: `crates/files/tests/hub.rs` (StubGraph + fake editor; `tokio::time::pause` where timers matter)

**Interfaces:**
- Consumes: `Drive`, `EditRoot`, `EditDir`, `Journal`, `SaveMachine`, `SaveWatcher`, `EditorSpec`, `EditorStatus::Ready`.
- Produces: `pub struct EditHub`; `EditHub::new(drive: Drive, root: EditRoot, limits: Limits) -> (EditHub, mpsc::Receiver<EditEvent>)`; `async fn open(&self, item: Item, editor: &EditorSpec, path: &Path) -> Result<String, OpenError>` (edit id); `fn done(&self, id: &str)`; `async fn recover(&self) -> Vec<PendingEdit>`; `async fn upload_now(&self, id: &str)`; `async fn save_copy(&self, id: &str, to: CopyDestination)` (`MyFilesRoot` or `Downloads(PathBuf)`); `async fn discard(&self, id: &str)` (UI confirms first); `async fn check_in(&self, id: &str)`, `async fn discard_checkout(&self, id: &str)`; `fn open_edit_for(&self, item: &ItemRef) -> Option<String>`; `pub struct EditEvent { pub id: String, pub item: ItemRef, pub name: String, pub status: EditStatus }`; `pub enum OpenError { AlreadyOpen(String), TooLarge, Unmapped, NameRefused(NameError), RootInsecure(String), Download(DriveError), Spawn(String) }`; `pub struct Limits { pub max_edit_bytes: u64 }`.

- [ ] **Step 1: Fake editor.** Script steps per spec 9 (`sleep`, `write-in-place`, `write-atomic`, `write-partial`, `lock-file`, `save-as`, `symlink-swap`, `detach`, `exit`); writes `argv` and `env` to `FAKE_EDITOR_CAPTURE`.
- [ ] **Step 2: Failing tests:**
  - `open_downloads_spawns_with_one_absolute_path_and_clean_env` (capture: argv = `[--,] <abs path>`; no `TEAMS_*`, no `graph.microsoft.com`, no `tempauth`, no token marker set in the stub).
  - `in_place_save_uploads_with_if_match`, `atomic_save_uploads`, `partial_write_waits_for_the_complete_file`.
  - `two_saves_within_debounce_upload_once`, `save_during_upload_uploads_again_after`.
  - `remote_change_gives_conflict_copy_and_later_saves_update_the_copy` (stub bumps the eTag; assert the original's content in the stub is the remote change, not ours).
  - `read_only_share_becomes_view_only_and_save_copy_goes_to_my_files_root`.
  - `checkout_required_library_checks_out_retries_and_checks_in_on_done`.
  - `detached_editor_keeps_the_edit_until_done`; `editor_failing_fast_reports_stderr_tail`.
  - `symlink_swap_is_never_uploaded`; `save_as_file_keeps_the_folder_as_pending`.
  - `done_cleans_up_folder`; `open_same_item_twice_returns_already_open`; `too_large_and_unmapped_are_refused_before_download`.
  - `crash_mid_upload_then_recover_shows_pending_without_uploading` (drop the hub during a chunk; a new hub on the same root lists the edit; nothing sent until `upload_now`); `recover_cleans_synced_folders_silently`; `unreadable_journal_is_listed_not_deleted`.
  - `second_hub_on_the_same_root_is_refused` (flock).
- [ ] **Step 3: Run** `cargo test -p files --features stub-graph,fake-editor hub` → FAIL. **Implement**: one tokio task per edit owning its `SaveMachine`, executing effects in order; `Command` with `stdin(null)`, piped stdout/stderr drained into a 20-line ring, no `kill_on_drop`; env = parent minus `TEAMS_*`. Run → PASS; then 20× in a loop, expected no failure.
- [ ] **Step 4: Commit** `feat(files): edit hub with save-back and recovery`.

### Task 8: View models, editor settings and demo data

**Files:**
- Create: `crates/app-state/src/files/{mod.rs,browser.rs,edit_cards.rs,settings.rs,demo.rs}`
- Modify (registration): `crates/app-state/src/lib.rs` (`pub mod files;`), `crates/app-state/Cargo.toml` (dependency `files`)
- Test: `crates/app-state/tests/files_model.rs`

**Interfaces:**
- Consumes: `files::{Item, Site, Library, Page, EditEvent, EditStatus, EditorId, FileType, OpenChoice, EditorStatus}`, `store::Store::{meta, set_meta}`.
- Produces: `pub enum Place { MyFiles, Recent, Shared, Site { id: String, name: String }, Library { drive_id: String, name: String }, Folder { item: ItemRef, name: String } }`; `pub struct BrowserModel`; `fn navigate(&mut self, place: Place)`, `fn back(&mut self)`, `fn breadcrumbs(&self) -> Vec<(String, usize)>`, `fn set_page(&mut self, page: Page<Item>, append: bool)`, `fn rows(&self) -> Vec<Row>` (folders first, then by sort key), `fn set_sort(&mut self, sort: Sort)`, `fn badge(&self, item: &ItemRef) -> Option<EditBadge>`, `fn delete_prompt(&self, item: &Item) -> DeletePrompt` (title, body naming the item and the place, `blocked_by_edit: bool`); `pub struct EditCards` (`apply(&mut self, ev: EditEvent)`, `cards()`, `pending()`); `pub struct EditorSettings { pub paths: HashMap<EditorId, PathBuf>, pub per_type: HashMap<FileType, OpenChoice>, pub max_edit_mib: u64, pub max_upload_mib: u64, pub checkout_drives: Vec<String> }`; `EditorSettings::load(&Store) -> Self` / `save(&self, &Store)` (meta keys `files.editor.<id>.path`, `files.open.<type>`, `files.max_edit_mib`, `files.max_upload_mib`, `files.checkout_drives`; defaults spec 10.14 and 10.16); `pub fn demo_browser() -> BrowserModel`, `pub fn demo_cards() -> EditCards` (one card per status; names from Global Constraints).

- [ ] **Step 1: Failing tests:** `folders_sort_first_then_name_or_modified`, `breadcrumb_click_truncates_the_stack`, `append_page_keeps_order_and_dedups_by_id`, `edit_event_sets_the_row_badge_and_closed_clears_it`, `delete_prompt_names_item_and_place_and_is_blocked_while_editing`, `settings_round_trip_through_meta_and_defaults_are_browser_for_word_excel_ask_for_pdf_csv`, `unknown_meta_values_fall_back_to_defaults`, `demo_has_one_card_per_status`.
- [ ] **Step 2: Run** `cargo test -p app-state files` → FAIL. **Implement.** Run → PASS.
- [ ] **Step 3: Commit** `feat(app-state): files browser, edit cards and editor settings models`.

### Task 9: Files rail UI

**Files:**
- Create: `crates/app/src/files/{mod.rs,rail.rs,places.rs,browser_view.rs,row_menu.rs,dialogs.rs,service.rs}`
- Modify (registration): `crates/app/src/main.rs` (`mod files;`), `crates/app/src/views/sidebar.rs` (`SidebarTab::Files` at the end, title `rail.files`, key `"files"`), `crates/app/src/views/shell.rs` (route), `crates/app-base/locales/{en,de}.yml` (`files:` block), `crates/app/Cargo.toml` (dependency `files`)
- Test: `crates/app/src/layout_guard.rs` cases; unit tests in `dialogs.rs`

**Interfaces:**
- Consumes: `BrowserModel`, `EditCards`, `EditorSettings`, `files::{Drive, SessionSend, EditHub}`; the account's `session::Session` from the engine the way `Engine::download_library_file` reaches Graph (read that first); `app_base::downloads::{downloads_directory, numbered_name, reveal_in_file_manager}`; `app_base::open_link::open_url`.
- Produces: `pub struct FilesRail` (GPUI view); `service::FilesService` (owns `Drive` and `EditHub` on the tokio runtime, forwards `EditEvent`s to the UI through a channel, created once per signed-in account, started after the session is ready and then calls `recover`); `row_menu::row_menu_items(row: &Row, ctx: &RowMenuContext) -> Vec<MenuItem>` (the MailCraft project adds "Email this file" here); `dialogs::{RenameDialog, DeleteDialog}`.

- [ ] **Step 1: Failing tests:** `RenameDialog` refuses illegal names and asks once on an extension change; `DeleteDialog` text names the item and place; layout-guard cases for the rail at 640×480, 1280×800, 1920×1080 with demo data, the delete dialog open, and a long breadcrumb.
- [ ] **Step 2: Run** `cargo test -p app files` and `cargo test -p app layout_guard` → FAIL.
- [ ] **Step 3: Implement** spec 7.3 and 7.10: places column (My files, Recent, Shared with me, followed and quick-access sites, Find a site), breadcrumbs, list with columns and badges, paging on scroll, search box (drive-scoped), toolbar Upload (file picker, `MAX_UPLOAD_BYTES` check, `upload_new` then numbered free name on `NameConflict`) and New folder, row menu (Open, Open in `<Editor>`, Open in browser, Download, Rename, Delete, Copy link), Pending edits section. Delete and rename go through the dialogs; errors 412/409/403 show inline messages. `--demo` uses `demo_browser()` and never calls Graph.
- [ ] **Step 4: Run** the tests → PASS; `cargo build -p app && scripts/headless-shot.sh "$(mktemp --suffix=.png)" -- <xdotool clicks to the Files rail>`; note the screenshot path in the task report.
- [ ] **Step 5: Real check (owner's yes):** browse My files, one followed site and one library; download one file; create, rename and delete a `rusty-teams-probe-*` folder in the signed-in user's OneDrive. Report what ran. Commit `feat(app): files rail`.

### Task 10: Editor settings, setup card and edit cards

**Files:**
- Create: `crates/app/src/settings/files.rs`, `crates/app/src/files/{setup_card.rs,edit_card.rs,open_in.rs}`
- Modify (registration): `crates/app-state/src/settings_section.rs` (`SettingsSection::Files`), `crates/app/src/settings/{mod.rs,nav.rs}`, locale block
- Test: layout-guard cases; unit tests in `open_in.rs`

**Interfaces:**
- Consumes: `EditorSettings`, `files::editors::{detect, resolve_choice, EDITORS}`, `EditHub`, `EditCards`.
- Produces: `open_in::open_item(item: Item, choice: OpenChoice, cx)` (Editor → `EditHub::open`; Browser → `open_url(web_url)`; Download → existing download; Ask → a small chooser listing Ready editors, Browser, Download, with "Always for .<ext>"); `SetupCard`; `EditCard` (actions per status, Discard behind a confirmation naming the file and saying local changes are lost).

- [ ] **Step 1: Failing tests:** `open_item` routing table for each `OpenChoice` × editor status (demo mode never spawns and shows the demo toast); layout-guard cases for Settings > Files, the setup card with all three statuses, and every edit-card state from `demo_cards()`.
- [ ] **Step 2: Run** `cargo test -p app open_in` and `cargo test -p app layout_guard` → FAIL. **Implement** spec 7.4 and 7.10 (path chooser, Check again, release URL, per-type selects, size limits, edit-folder path with Show; first detection offers to switch the type to the editor). Run → PASS; headless screenshot of Settings > Files and of the rail with cards.
- [ ] **Step 3: Real round trip (owner's yes)** for each installed editor on a scratch copy in the signed-in user's OneDrive (`rusty-teams-probe-edit.<ext>`): open, change, save, see "Saved"; then edit the same file in Office for the web, save again in the editor, see the conflict copy; Done; delete both files. Report what ran.
- [ ] **Step 4: Commit** `feat(app): editor settings, setup card and edit cards`.

### Task 11: Open from chat file cards and the channel Files tab

**Files:**
- Create or extend: `crates/app/src/views/file_card_menu.rs` (shared with MailCraft; create it in the pattern of `views/image_menu.rs` if it does not exist yet, else add one item)
- Modify (hook only): `crates/app/src/views/attachments.rs` (`menu: Option<FileCardMenuActions>` on `FileActions`, if not present), `crates/app/src/views/conversation.rs` (one match arm: per-type default on activate), `crates/app/src/views/conversation/shared.rs` (same menu for library rows)
- Test: unit tests in `crates/app/src/files/open_in.rs` for share resolution routing; existing tests in `conversation.rs` must stay green

**Interfaces:**
- Consumes: `open_in::open_item`, `files::Drive::{item_from_share, item}`, `DownloadSource::{Share, Library}`.
- Produces: in `views/file_card_menu.rs`, member `open_in: Option<FileOpenIn>` on the shared `pub struct FileCardMenuActions` (the MailCraft project owns the `email` member; the first lander creates the struct with its own member only) and the menu item "Open in `<Editor>`" for mapped `FileKind::{Word, Excel, Pdf}` and `.csv`; activation follows `EditorSettings::per_type` (Browser and Download keep today's code paths unchanged).

- [ ] **Step 1: Failing tests:** `share_card_resolves_through_shares_then_opens` (StubGraph), `library_row_uses_drive_and_item_ids_without_share_lookup`, `browser_default_keeps_the_existing_path` (no `EditHub` call), `pptx_and_xlsm_cards_get_no_editor_item`. Define `pub type FileOpenIn = Rc<dyn Fn(usize, EditorId, &mut Window, &mut App)>` in `views/file_card_menu.rs`.
- [ ] **Step 2: Run** `cargo test -p app open_in` and `cargo test -p app conversation` → FAIL on the new tests only. **Implement.** Run → PASS; `cargo test -p app layout_guard`; headless screenshot of a demo chat with the card menu open.
- [ ] **Step 3: Real check (owner's yes):** in the signed-in user's own `48:notes` chat, attach a scratch `.docx`, open it from the card in WordCraft, save, confirm the upload; delete the message and the file afterwards. Report what ran.
- [ ] **Step 4: Commit** `feat(app): open chat and channel files in external editors`.

### Task 12: ADR, docs and final checks

**Files:**
- Create: `docs/decisions/<next free number>-files-rail-and-external-editors.md` (follow `0000-template.md`: external editors over embedding; `DriveSend` seam; `If-Match` + conflict copy; edited copy when versions are unavailable; residual commit window if `COMMIT_RECHECKS_IF_MATCH = false`; edit folders in the data dir; no automatic upload after a crash; fork-only feature beside upstream's out-of-scope "personal apps")
- Modify: `README.md` (one "Files and external editors" block: editors must be installed separately, alpha warning, tested versions), `ROADMAP.md` (one row)

- [ ] **Step 1: Write the ADR and doc edits.**
- [ ] **Step 2: Full local check:** `cargo fmt -p files -p app-state -p app -p cli`; `cargo test -p files --features stub-graph,fake-editor`; `cargo test -p app-state files`; `cargo test -p app files`; `cargo test -p app open_in`; `cargo test -p app layout_guard`; `cargo build -p app`. Expected: all pass; record each command and result.
- [ ] **Step 3: Rebase rehearsal:** on a scratch branch `git fetch origin && git rebase origin/main`; expected: conflicts only in the shared files listed in Global Constraints, resolved by the rebase rule. Report conflicts if any.
- [ ] **Step 4: Commit** `docs: files rail decision, readme and roadmap`.

## Calls made by the designer

1. Twelve tasks; the probe is Task 1 and gates everything (Stop ends the project, Provisional blocks the write tasks).
2. The probe lives in `teams-probe` and writes to the untracked `docs/research/`; scratch mode needs a second, separate yes.
3. `StubGraph` is in-process behind `DriveSend` rather than an HTTP server, because the Teams session refuses non-Microsoft hosts; Session's own transport stays covered by upstream tests.
4. The state machine has no clock and no I/O; the hub owns timers, processes and files. Review is per task on Tasks 1, 4, 5, 6 and 7.
5. Real-account checks are spread over Tasks 1, 9, 10 and 11 instead of one final task, each with its own yes and cleanup.
6. `safe_file_name` is reused from `app-base` if that adds no GPUI dependency to `files`, otherwise copied with a pinning test.
7. The channel Files tab gets the same menu as chat cards (same `DownloadSource` code path).

## Left to the builder

- Exact scope names, `COMMIT_RECHECKS_IF_MATCH` and `discardCheckout` availability (Task 1).
- Editor binary names, minimum versions, `--` support, save style, lock-file patterns and round-trip formats (Task 2).
- How the UI reaches the account's `Session` (follow `Engine::download_library_file`).
- Icons and the xdotool clicks for the screenshots.
- Windows ACL check and macOS editor discovery beyond the path setting (compile and call out).
