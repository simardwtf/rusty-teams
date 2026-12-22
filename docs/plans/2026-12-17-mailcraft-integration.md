# MailCraft Integration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Detect the separately installed MailCraft (UCSLabs/mailcraft), launch it from the rail, show its Inbox unread count when it offers one, and turn "Email this file" (chat file cards and the Files rail) into a MailCraft draft with the file attached. Where MailCraft cannot take a file, open a new message without it, keep the file in Downloads, and say so.

**Architecture:** New crate `crates/mailcraft-link` (tokio, no GPUI) holds detection, launch, the `mailto:` link, a staging folder, and a client for MailCraft's loopback control channel (HMAC challenge, then key, then a fixed command allowlist). The GPUI-free model and settings live in `crates/app-state/src/mailcraft.rs`. The UI lives in `crates/app/src/mailcraft/` plus `views/file_card_menu.rs`.

**Tech Stack:** Rust 2024, tokio (`net`, `process`, `io-util`, `time`), serde_json, `hmac` 0.12, `sha2` 0.10, `subtle` 2, `rand` 0.9 (all already in `Cargo.lock`), uuid, GPUI (vendored). MailCraft ≥ 0.18.0 is an external program.

**Spec:** `docs/specs/2026-12-17-mailcraft-integration-design.md`. Read it first; section numbers below refer to it.

## Global Constraints

- Branch `mailcraft` from the fork's `main`, in its own worktree: `git worktree add ../rusty-teams-mailcraft -b mailcraft main`. One project lead.
- Upstream files change for registration only (spec 8). The one exception is the `FileActions::menu` hook in `views/attachments.rs` and its filling in `views/conversation.rs`.
- Shared with Files/Office: `rail.rs`, `shell.rs`, `shortcuts.rs`, `settings_section.rs`, `settings/nav.rs`, `settings/mod.rs`, `app-state/src/lib.rs`, `views/attachments.rs` and `locales/{en,de}.yml`. Rebase rule: the second project to land rebases and keeps both sides. Each project owns one top-level locale block (`mailcraft:` here). Whoever lands second adds the "Email this file" item to `crates/app/src/files/row_menu.rs` (`row_menu_items`). `views/file_card_menu.rs` and `FileCardMenuActions` are created by the first lander; each project adds one member to it. The same rule applies to the omp and phone branches.
- MailCraft is never bundled, downloaded or installed by the app. Teams never sends mail and never runs a MailCraft command outside `ALLOWED_METHODS`.
- The control key goes out only after the HMAC proof matches. It is read fresh per connection, never stored, logged, shown or put in argv.
- No mail credentials anywhere. Nothing goes to the OS keyring, because this project has no secret of its own.
- Staged copies live only under `<local_data_dir>/mailcraft-outgoing/`. They are deleted right after `compose.attach` answers. Nothing outside that root is ever deleted.
- No real mailbox data in tests, fixtures, logs or screenshots. Fixtures come from `mailcraft --sample` with a temporary `XDG_CONFIG_HOME`. The owner's `~/.config/mailcraft` is never opened by tests or the spike.
- Strings: `en.yml` and `de.yml` only (German uses "Sie", as the existing file does). Format with `cargo fmt -p <crate>` (never `--all`). Test with `cargo test -p <package> <module>`.
- Linux verified; macOS best-effort; Windows code must compile and is not claimed working.
- `MIN_MAILCRAFT_VERSION = "0.18.0"`, `DEFAULT_CONTROL_PORT = 7991`, `MAX_ATTACHMENT_BYTES = 64 MiB` (67108864).

## Review Focus

1. Something other than MailCraft listens on the port (no proof, wrong proof, garbage, an HTTP server): the key is never written to the socket. (Task 3)
2. Every public client call sends only allowlisted methods, and `compose.send` cannot be reached. (Task 3)
3. `release` removes a slot under the staging root and refuses anything else: `..`, a symlink out of the root, a local original, a Downloads file. (Tasks 2, 5)
4. A draft whose attach fails is left open in MailCraft, the error is shown, and the staged copy is still deleted. (Tasks 3, 5)
5. MailCraft missing, too old, running without control, or still opening: the setup card, level B, or "still opening". Nothing hangs past 60 s. (Tasks 4, 5)

---

### Task 1: Spike: capability probe against a real MailCraft

**Domain skills:** engineer.

**Files:**
- Modify: `docs/specs/2026-12-17-mailcraft-integration-design.md` (append section `## 12. Spike findings`)
- Create: `crates/mailcraft-link/tests/fixtures/{challenge.jsonl,commands-subset.json,folder-list.json,mail-new.json,compose-attach.json,still-opening.json}` (recorded from `--sample`)
- Throwaway, never committed: `/tmp/mc-probe.py`

This task is read-only towards the owner's mail. It starts its own MailCraft instances with `--sample` or a scratch `--mailbox`, each under a temporary `XDG_CONFIG_HOME`. If MailCraft were missing on the machine, installing it changes the machine, so the owner would be asked first. It was installed (0.18.0, `.deb`) when the spec was written.

- [ ] **Step 1: Versions and install shape.** Run `mailcraft --version`, `mailcraft-cli --version`, `dpkg -S /usr/bin/mailcraft`, `flatpak list --app | grep -i mailcraft`, and `mailcraft-cli commands --json | jq '[.[] | select(.id|test("^(mail.new|compose.attach|compose.popOut|folder.list|account.list|sync.progress|app.status)$"))]' > crates/mailcraft-link/tests/fixtures/commands-subset.json`. If the command output is an object rather than an array, adjust the jq path and record that. Expected: `mailcraft 0.18.0 (…)`, the commands present. Record the Flatpak app id from the release's `.flatpak` metadata (`flatpak info --show-metadata` after a user install only with the owner's yes, or read `packaging/` in the MailCraft repo).
- [ ] **Step 2: Start a sample instance.** `export XDG_CONFIG_HOME=$(mktemp -d); mailcraft --sample --control 7999 &`. Check that `$XDG_CONFIG_HOME/mailcraft/control-key.local-7999` appears and has mode 0600. Measure seconds until it appears.
- [ ] **Step 3: Probe script.** Write `/tmp/mc-probe.py` (Python stdlib: `socket`, `hmac`, `hashlib`, `json`, `secrets`). It connects to `127.0.0.1:7999` and sends `{"id":0,"method":"auth.challenge","params":{"nonce":<32 hex>}}`. It checks `proof == hmac.new(key.encode(), b"mailcraft-control-v1 " + nonce.encode(), "sha256").hexdigest()`, then sends `{"id":1,"method":"auth","key":…}`. Then, one per line: `app.status`, `folder.list`, `account.list`, `sync.progress`, `mail.new {"subject":"probe.txt"}`, `compose.attach {"compose":<id>,"path":"/tmp/mc-scratch/probe.txt"}` (a 10-byte scratch file), `compose.popOut {"compose":<id>}` and `ui.focus`. It prints each raw reply. Save the replies to the fixture files, with the key and nonce replaced by `KEY`/`NONCE`. The sample data is MailCraft's invented mailbox.
- [ ] **Step 4: Attach semantics.** Delete the scratch file right after the `compose.attach` reply. Then `ui.inspect` (probe only, not in the allowlist) must still show the draft with one attachment of 10 bytes. Try `compose.attach` with a path to a 65 MiB sparse file and record the error text. Send a 1.1 MiB line and record `line too long`.
- [ ] **Step 5: Still opening and impostor.** Start a second instance on a scratch mailbox with ~50 MB of imported `.mbox` (`mailcraft --mailbox $(mktemp -d)/big.mailcraft --control 7998`, mbox generated by a script with invented addresses). Record the `still-opening.json` reply and the time to `open`. Run `python3 -m http.server 7997` and point the probe at it. Expected: no proof; the probe never sends the key.
- [ ] **Step 6: Hand-off and the no-control case.** Start `mailcraft --mailbox $S/a.mailcraft` (scratch, no control). Then run `mailcraft --mailbox $S/a.mailcraft --control 7996` and confirm the second process exits, the window comes forward, and no `control-key.local-7996` appears. Run `mailcraft --mailbox $S/a.mailcraft 'mailto:?subject=probe%20%C3%A9'`: a new message with subject "probe é" opens. Also confirm that `attach=` in the link is ignored.
- [ ] **Step 7: Decide the level** (spec 7.3) and write `## 12. Spike findings` in the spec. Give a table of every row of spec section 5 marked confirmed or corrected (real `folder.list` shape, Flatpak id and settings path, times measured), then the chosen level A, B or C.
  - **Level C** (no usable control channel and no `mailto:` hand-off): stop here. Report to the owner that the project ships only detection, launcher and setup card. Tasks 3 and 5 are dropped, and Task 4 runs without badge and email.
  - **Level B:** Task 3 is reduced to `status` + `capabilities` (to detect level A in later versions). Task 5 ships the mailto path only.
- [ ] **Step 8: Clean up and commit.** Quit the instances (`app.quit` via the probe), remove the temp dirs and `/tmp/mc-probe.py`. `git add docs/specs crates/mailcraft-link/tests/fixtures`; `git commit -m "docs(mailcraft): spike findings and recorded control-channel fixtures"`.

### Task 2: `mailcraft-link`: detection, launch, mailto, staging

**Domain skills:** engineer.

**Files:**
- Create: `crates/mailcraft-link/Cargo.toml` (deps: `agents` for `catalog::resolve_program`, tokio, serde, serde_json, uuid, thiserror, log; dev: tempfile), `src/lib.rs`, `src/detect.rs`, `src/launch.rs`, `src/mailto.rs`, `src/staging.rs`
- Test: `crates/mailcraft-link/tests/detect.rs`, `tests/staging.rs`; unit tests in `mailto.rs` and `launch.rs`

**Interfaces:**
- Produces:
  - `pub const MIN_MAILCRAFT_VERSION: &str = "0.18.0"; pub const DEFAULT_CONTROL_PORT: u16 = 7991; pub const MAX_ATTACHMENT_BYTES: u64 = 67_108_864;`
  - `#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)] pub struct Version(pub u32, pub u32, pub u32);` and `pub fn parse_version(stdout: &str) -> Option<Version>` (accepts `mailcraft 0.18.0 (b7136c82)` and `mailcraft-cli 0.18.0`)
  - `pub enum Launch { Native(PathBuf), Flatpak { app_id: String } }`; `pub struct Install { pub launch: Launch, pub cli: Option<PathBuf>, pub version: Version }`
  - `pub enum DetectError { NotFound, NotExecutable(PathBuf), TooOld { found: Version, need: &'static str }, VersionUnreadable(String) }`
  - `pub async fn detect(configured: Option<&Path>) -> Result<Install, DetectError>`: configured path, then `resolve_program("mailcraft")`, then Flatpak (only when Task 1 recorded an app id, as `const FLATPAK_APP_ID`). Each `--version` runs with a 5 s timeout.
  - `pub fn settings_dir(launch: &Launch) -> Option<PathBuf>` (the per-OS rule from spec 5, plus the Flatpak path from Task 1); `pub fn key_path(settings: &Path, port: u16) -> PathBuf` (`control-key.local-<port>`)
  - `pub fn launch(install: &Install, control_port: Option<u16>) -> io::Result<()>`: detached (`process_group(0)` on Unix; `DETACHED_PROCESS | CREATE_NO_WINDOW` on Windows), null stdio, reaped on a `std::thread`, env from `child_env`
  - `pub fn open_mailto(install: &Install, link: &str) -> io::Result<()>`: the same spawn with the link as the only argument
  - `pub fn child_env(parent: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)>` (drops `TEAMS_*`)
  - `pub fn mailto_link(subject: &str) -> String` (RFC 6068 `mailto:?subject=…`, percent-encoded UTF-8; never `attach=`)
  - `pub struct Staging { root: PathBuf }`; `Staging::new(root: PathBuf)`; `fn slot(&self, name: &str) -> io::Result<PathBuf>` (creates `<root>/<uuid>/` 0700, returns `<that>/<sanitize_name(name)>`); `fn release(&self, path: &Path) -> io::Result<()>`; `fn sweep(&self, older_than: Duration) -> usize`; `pub fn sanitize_name(name: &str) -> String`

- [ ] **Step 1: Failing tests.**
  - `detect.rs`: `configured_missing_is_not_found`, `non_executable_is_rejected` (Unix), `old_version_is_too_old` (a fake script printing `mailcraft 0.17.4 (x)`), `parses_desktop_and_cli_versions`, `garbage_version_is_unreadable`, `cli_is_optional` (only `mailcraft` on a temp `PATH` gives `cli == None`), `hanging_version_times_out` (a script that sleeps 30 s gives `VersionUnreadable` in under 6 s).
  - `launch.rs`: `child_env_drops_teams_vars_keeps_path_and_home`, `control_flag_is_added_only_when_asked` (a pure `fn argv(install, port) -> Vec<OsString>` covers both and the Flatpak `run <id>` prefix).
  - `mailto.rs`: `subject_with_ampersand_hash_space_newline_and_umlaut_is_encoded` (`a&b #1\nä.pdf` → `mailto:?subject=a%26b%20%231%0D%0A%C3%A4.pdf`), `never_contains_attach`.
  - `staging.rs`: `slot_dir_is_0700_and_unique`, `sanitize_strips_separators_controls_and_leading_dots` (`../x/..\\y\u{7}.pdf` → `y.pdf`; empty → `file`; 300-byte name → ≤ 200 bytes keeping the extension), `release_removes_file_and_slot_dir`, `release_refuses_paths_outside_root` (a temp file elsewhere, `<root>/../x`, and a symlink in a slot pointing outside all stay), `sweep_removes_only_old_slots`.
- [ ] **Step 2: Run** `cargo test -p mailcraft-link` → FAIL (crate missing).
- [ ] **Step 3: Implement.** `release` canonicalises both the root and the path, requires `path.parent().parent() == root`, removes the file (not following symlinks), then the empty slot dir.
- [ ] **Step 4: Run** `cargo test -p mailcraft-link` → PASS. Then `cargo fmt -p mailcraft-link`.
- [ ] **Step 5: Commit** `feat(mailcraft): detection, launch, mailto and staging`.

### Task 3: Control client

**Review:** per-task — security (local key handling, impostor listener, command allowlist)

**Files:**
- Create: `crates/mailcraft-link/src/control.rs`, `crates/mailcraft-link/tests/support/fake_mailcraft.rs` (tokio listener on `127.0.0.1:0`; writes a key file into a temp settings dir; replays the Task 1 fixtures; records every received line)
- Modify: `crates/mailcraft-link/Cargo.toml` (`hmac`, `sha2`, `subtle`, `rand`), `src/lib.rs`
- Test: `crates/mailcraft-link/tests/control.rs`, `tests/real_mailcraft.rs` (skipped unless `MAILCRAFT_BIN` is set)

**Interfaces:**
- Consumes: `key_path`, the fixtures.
- Produces:
  - `pub(crate) const ALLOWED_METHODS: &[&str] = &["auth.challenge", "auth", "app.status", "engine.commands", "folder.list", "mail.new", "compose.attach", "compose.popOut", "ui.focus"];`
  - `pub struct ControlClient { port: u16, key_file: PathBuf }`; `ControlClient::new(port: u16, settings: &Path) -> Self`; `fn key_present(&self) -> bool`
  - `async fn status(&self) -> Result<AppStatus, ControlError>`; `pub enum AppStatus { Open, Opening }`
  - `async fn capabilities(&self) -> Result<Capabilities, ControlError>`; `pub struct Capabilities { pub compose: bool, pub attach_path: bool, pub pop_out: bool, pub unread: bool }` (from `engine.commands` ids and the `params` text of `compose.attach` containing `"path"`)
  - `async fn wait_open(&self, deadline: Duration) -> Result<(), ControlError>` (polls `status` every 500 ms)
  - `async fn compose_with_files(&self, subject: &str, files: &[PathBuf]) -> Result<ComposeOutcome, ControlError>`; `pub struct ComposeOutcome { pub compose_id: u64, pub attached: Vec<String>, pub popped_out: bool }`
  - `async fn inbox_unread(&self) -> Result<u32, ControlError>` (sums `unread` of `kind == "inbox"` rows of accounts without `sharedOf`; follow the shape recorded in spec 12)
  - `pub enum ControlError { NotRunning, Impostor, Unauthorized, StillOpening, LineTooLong, Refused(String), AttachFailed { compose_id: u64, message: String }, Timeout, Io(io::Error), Protocol(String) }`
  - `struct ControlKey(String)`: no `Debug` or `Display`; read at most 1 KiB; exactly 64 hex digits after trim, otherwise `Unauthorized`.

- [ ] **Step 1: Failing tests** (all against the fake):
  - `challenge_match_then_auth_then_request`: the line order seen is `auth.challenge`, `auth`, `app.status`.
  - `wrong_proof_never_sends_key`, `no_proof_never_sends_key`, `http_listener_never_sends_key` (the fake answers `HTTP/1.0 400`). Each returns `Impostor`, and no recorded line contains the key (Review Focus 1).
  - `missing_key_file_is_not_running` (no connection is attempted), `connection_refused_is_not_running`.
  - `unauthorized_rereads_key_once_then_fails`: the fake rotates its key after the first attempt. The second attempt succeeds; a third rotation gives `Unauthorized`.
  - `still_opening_maps_to_still_opening`, `wait_open_returns_after_opening_then_open`, `wait_open_times_out` (`tokio::time::pause`).
  - `compose_sends_new_attach_popout_focus_in_order_with_compose_id`, `attach_error_returns_attach_failed_with_compose_id` (Review Focus 4), `popout_refused_still_succeeds_with_popped_out_false`.
  - `unread_sums_own_inboxes_and_skips_shared` (from `folder-list.json` plus a shared-mailbox entry added in the test).
  - `over_1mib_request_is_refused_before_writing`, `reply_deadline_is_10s`.
  - `call_rejects_methods_outside_allowlist` (`compose.send`, `mail.delete`, `ui.click`, `app.quit`), and `every_public_call_stays_inside_allowlist`, which runs each public method against the fake and asserts every recorded method is in `ALLOWED_METHODS` (Review Focus 2).
- [ ] **Step 2: Run** `cargo test -p mailcraft-link control` → FAIL.
- [ ] **Step 3: Implement.** Use `TcpStream::connect(("127.0.0.1", port))` with a 2 s timeout and a `BufReader` line reader capped at 1 MiB. The nonce is 16 random bytes as hex. The proof is `Hmac<Sha256>` keyed with the key text bytes over `"mailcraft-control-v1 " + nonce`, compared with `subtle::ConstantTimeEq` on the hex bytes. Each public method opens its own connection. `call` checks `ALLOWED_METHODS` before writing.
- [ ] **Step 4: Real check.** Write `real_mailcraft.rs`: a temp `XDG_CONFIG_HOME`, `mailcraft --sample --control <free port>`, wait for the key file, then `wait_open(60 s)`, `capabilities` (all true on 0.18.0), `inbox_unread`, `compose_with_files("probe.txt", [scratch])`. Quit through a raw test-only connection sending `app.quit`. Run `MAILCRAFT_BIN=$(which mailcraft) cargo test -p mailcraft-link --test real_mailcraft -- --test-threads=1`. Expected: PASS. Record the command and result in the task report.
- [ ] **Step 5: Run** `cargo test -p mailcraft-link` → PASS (also 10× in a loop: `for i in $(seq 10); do cargo test -p mailcraft-link control || break; done`).
- [ ] **Step 6: Commit** `feat(mailcraft): control-channel client with challenge and allowlist`.

### Task 4: Model, settings, launcher, setup card, badge

**Domain skills:** engineer (launches a program from the UI).

**Files:**
- Create: `crates/app-state/src/mailcraft.rs`, `crates/app/src/mailcraft/{mod.rs,service.rs,launcher.rs,setup_card.rs,settings_page.rs,demo.rs}`, `crates/app/src/settings/mailcraft.rs` (thin route to `settings_page`)
- Modify (registration only): `crates/app-state/src/lib.rs` (`pub mod mailcraft;`), `crates/app-state/Cargo.toml` and `crates/app/Cargo.toml` (`mailcraft-link`), `crates/app-state/src/settings_section.rs` (`MailCraft`), `crates/app/src/settings/{nav.rs,mod.rs}`, `crates/app/src/main.rs` (`mod mailcraft;`), `crates/app/src/views/rail.rs` (one `.child(crate::mailcraft::launcher::rail_launcher(…))` after the tab items), `crates/app/src/views/shortcuts.rs` + `views/shell.rs` (`OpenMailCraft` action and its `on_action`), `crates/app-base/locales/{en,de}.yml` (the `mailcraft:` block)
- Test: `crates/app-state/tests/mailcraft_model.rs`; layout-guard cases in `crates/app/src/layout_guard.rs`

**Interfaces:**
- Consumes: `detect`, `launch`, `ControlClient::{key_present, capabilities, inbox_unread}`, `store::Store::{meta, set_meta}`.
- Produces:
  - `pub struct MailCraftSettings { pub path: Option<PathBuf>, pub port: u16, pub launch_with_control: bool, pub badge: bool, pub rail: RailMode }`; `pub enum RailMode { Auto, Always, Never }`; `MailCraftSettings::load(&Store) -> Self` and `save(&self, &Store)`. Meta keys `mailcraft.path`, `mailcraft.port`, `mailcraft.launch_with_control`, `mailcraft.badge`, `mailcraft.rail`; an invalid value reads as the default.
  - `pub enum Availability { Unknown, Missing, TooOld { found: String }, Installed { version: String } }`; `pub enum Reach { NotRunning, NoControl, PortTaken, Connected(Capabilities) }`
  - `pub struct MailCraftModel { pub availability: Availability, pub reach: Reach, pub unread: Option<u32> }`; `fn show_launcher(&self, mode: RailMode) -> bool`; `fn badge(&self, s: &MailCraftSettings) -> Option<u32>`; `fn tooltip_key(&self) -> &'static str`; `fn email_level(&self) -> EmailLevel`; `pub enum EmailLevel { Setup, Attach, Mailto, None }`
  - `crate::mailcraft::service::MailCraftService` (a GPUI global): detects at start-up and on demand, polls every 60 s while the main window is focused and `key_present()`, and emits a notify on change. `--demo` gives `Installed{0.18.0}`, `Connected(all true)`, `unread = Some(3)` with no process or socket.

- [ ] **Step 1: Failing tests** (`mailcraft_model.rs`): `settings_default_and_round_trip_through_meta` (in-memory `Store`), `invalid_port_reads_default`, `launcher_auto_shows_only_when_installed`, `launcher_always_shows_when_missing_and_never_hides`, `badge_needs_connected_unread_and_setting`, `email_level_follows_availability_and_reach` (Missing/TooOld → Setup; Connected with `attach_path` → Attach; NoControl/NotRunning/PortTaken → Mailto; level C build flag → None), `tooltip_key_per_state`. Layout guard: the rail with the launcher (with and without a badge) at 640×480, 1280×800 and 1920×1080, and in the folded-rail flyout.
- [ ] **Step 2: Run** `cargo test -p app-state mailcraft` and `cargo test -p app layout_guard` → FAIL.
- [ ] **Step 3: Implement.** A launcher click (and `OpenMailCraft`) calls `launch(install, settings.launch_with_control.then_some(port))` on the background executor. On error it re-detects and opens the setup card. The setup card and the settings page follow spec 7.2. "Open release page" uses `app_base::open_link::open_url` with `https://github.com/UCSLabs/mailcraft/releases`. The card also has `https://mailcraft.work` and `https://github.com/storytold/craft-launcher`. Locale block (English / German):

```yaml
mailcraft:                       # de.yml: same keys
  rail_label: MailCraft                                   # MailCraft
  tooltip_open: Open MailCraft                            # MailCraft öffnen
  tooltip_unread: "Open MailCraft · %{count} unread"      # "MailCraft öffnen · %{count} ungelesen"
  tooltip_no_count: Open MailCraft (unread count needs MailCraft started from Teams)  # MailCraft öffnen (ungelesene Mails nur, wenn MailCraft aus Teams gestartet wurde)
  tooltip_missing: MailCraft is not installed             # MailCraft ist nicht installiert
  setup_title: MailCraft is a separate program            # MailCraft ist ein eigenes Programm
  setup_body: Teams does not install MailCraft. Get it from its release page or the ArtCraft Launcher, then choose Check again.  # Teams installiert MailCraft nicht. Laden Sie es von der Release-Seite oder über den ArtCraft Launcher und wählen Sie dann „Erneut prüfen“.
  setup_too_old: "MailCraft %{found} is installed; Teams needs %{need} or newer."  # "MailCraft %{found} ist installiert; Teams benötigt %{need} oder neuer."
  setup_control_hint: "To attach files from Teams, start MailCraft from Teams or set MAILCRAFT_CONTROL_PORT=%{port} in your desktop session."  # "Um Dateien aus Teams anzuhängen, starten Sie MailCraft aus Teams oder setzen Sie MAILCRAFT_CONTROL_PORT=%{port} in Ihrer Desktop-Sitzung."
  check_again: Check again                                # Erneut prüfen
  open_releases: Open release page                        # Release-Seite öffnen
  settings_title: MailCraft                               # MailCraft
  path_label: Program path (empty = find automatically)   # Programmpfad (leer = automatisch suchen)
  port_label: Control port                                # Steuerungsport
  launch_with_control: Start MailCraft with its control channel  # MailCraft mit Steuerungskanal starten
  show_badge: Show unread count                           # Anzahl ungelesener Mails anzeigen
  show_in_rail: Show in rail                              # In der Leiste anzeigen
  rail_auto: When installed                               # Wenn installiert
  rail_always: Always                                     # Immer
  rail_never: Never                                       # Nie
  status_connected: Connected; files can be attached      # Verbunden; Dateien können angehängt werden
  status_no_control: Running without its control channel; files cannot be attached  # Läuft ohne Steuerungskanal; Dateien können nicht angehängt werden
  status_port_taken: "Port %{port} is used by another program"  # "Port %{port} wird von einem anderen Programm verwendet"
```

- [ ] **Step 4: Run** the tests → PASS. Run `cargo build -p app`. Run `cargo run -p app -- --demo` and `scripts/headless-shot.sh "$(mktemp --suffix=.png)"` for the rail with the badge and for Settings → MailCraft; note the paths.
- [ ] **Step 5: Manual check** (owner's machine, no mail content shown): with MailCraft closed, click the launcher → MailCraft opens and `control-key.local-7991` appears. Click again → its window comes forward. Within 60 s the badge shows a number. The task report states only that a number appeared, never the number. Report what ran.
- [ ] **Step 6: Commit** `feat(mailcraft): launcher, setup card, settings and unread badge`.

### Task 5: "Email this file"

**Review:** per-task — destructive (staged-copy deletion) and security (file paths handed to another program)

**Domain skills:** engineer.

**Files:**
- Create: `crates/app/src/mailcraft/email_file.rs`, `crates/app/src/views/file_card_menu.rs` (pattern: `views/image_menu.rs`; defines `pub struct FileCardMenuActions { pub email: Option<FileActivate> }` unless Files/Office landed it first, in which case add the `email` member), `crates/app/src/views/conversation/email_file.rs`
- Modify (hook): `crates/app/src/views/attachments.rs` (`FileActions` gains `pub menu: Option<FileCardMenuActions>`; `file_view` wraps the card with `with_file_card_menu` when it is `Some`), `crates/app/src/views/conversation.rs` (`mod email_file;` and `menu` filled in `file_actions`), `crates/app/src/views/mod.rs` (`mod file_card_menu;`), locale block (keys below)
- Modify (only if the Files rail is on `main` when this task starts): `crates/app/src/files/row_menu.rs` (one item in `row_menu_items`)
- Test: `crates/app-state/tests/mailcraft_model.rs` (decision function); unit tests in `crates/app/src/mailcraft/email_file.rs`

**Interfaces:**
- Consumes: `Staging`, `ControlClient::{key_present, wait_open, capabilities, compose_with_files}`, `launch`, `open_mailto`, `mailto_link`, `MailCraftModel::email_level`, `downloads::{downloads_directory, free_name, reveal_in_file_manager}`, `save_file` (parent module of `conversation/email_file.rs`).
- Produces:
  - In `app-state/src/mailcraft.rs`: `pub enum EmailStep { Setup, TooLarge, Attach { launch_first: bool }, Mailto }` and `pub fn email_step(model: &MailCraftModel, settings: &MailCraftSettings, key_present: bool, size: Option<u64>) -> EmailStep`
  - `pub struct EmailFile { pub name: String, pub size: Option<u64>, pub source: FileSource }`; `pub enum FileSource { Local(PathBuf), Fetch(Rc<dyn Fn(PathBuf, &mut App) -> Task<Result<PathBuf, String>>>) }`
  - `pub fn email_file(req: EmailFile, window: &mut Window, cx: &mut App)`: the public entry point for chat cards and the Files rail (spec 8, rule 3)

- [ ] **Step 1: Failing tests.** `email_step_*`: missing → `Setup`; size 64 MiB + 1 → `TooLarge` (before any fetch); size unknown → not `TooLarge`; installed, no key, `launch_with_control` on → `Attach { launch_first: true }`; key present and connected with `attach_path` → `Attach { launch_first: false }`; `launch_with_control` off and no key → `Mailto`; `NoControl` → `Mailto`. In `email_file.rs`: `fallback_toast_names_downloads_and_says_no_attachment` (string built from `fallback_message(path)`), `release_runs_after_success_and_after_attach_error` (a fake `ComposeRunner` trait object returning `Ok`/`AttachFailed`; `Staging` checked empty afterwards; Review Focus 3, 4), `local_source_is_never_released` (Review Focus 3), `size_after_fetch_over_limit_releases_and_reports_too_large`.
- [ ] **Step 2: Run** `cargo test -p app-state mailcraft` and `cargo test -p app mailcraft` → FAIL.
- [ ] **Step 3: Implement** spec 7.3. Attach path: optional `launch`, then wait for the key file (10 s, polled 250 ms; a timeout drops to Mailto), then `wait_open(60 s)`. Fetch into `Staging::slot`, or use the `Local` path as is. Re-check the size on disk, call `compose_with_files(name, [path])`, release the slot in every outcome, then toast `draft_opened` or the error. Mailto path: fetch into `downloads_directory().join(free_name(..))` (a `Local` path is used as is), call `open_mailto(mailto_link(name))`, and toast `fallback_no_attach` with a [Show in folder] button using `reveal_in_file_manager`. A `Staging::sweep(1 h)` runs once at service start-up. In demo mode the action shows the toast `draft_opened` and touches nothing. Chat cards: `conversation/email_file.rs` builds `FileSource::Fetch` from `super::save_file(engine, &card, &DownloadSource::Share, &target, &events)`. Loop cards and cards with an empty `open_url` get `menu: None`. Locale additions:

```yaml
  email_this_file: Email this file                        # Datei per E-Mail senden
  preparing: "Preparing %{name} for MailCraft…"           # "%{name} wird für MailCraft vorbereitet …"
  draft_opened: Draft opened in MailCraft                 # Entwurf in MailCraft geöffnet
  fallback_no_attach: "MailCraft can't take files from Teams right now, so the message was opened without the attachment. The file is in %{folder}."  # "MailCraft kann gerade keine Dateien aus Teams übernehmen. Die Nachricht wurde ohne Anhang geöffnet. Die Datei liegt in %{folder}."
  show_in_folder: Show in folder                          # Im Ordner anzeigen
  too_large: This file is larger than 64 MB and too large to email. Share it in Teams instead.  # Diese Datei ist größer als 64 MB und zu groß für eine E-Mail. Teilen Sie sie stattdessen in Teams.
  still_opening: MailCraft is still opening. Try again in a moment.  # MailCraft wird noch geöffnet. Versuchen Sie es gleich noch einmal.
  attach_failed: "The draft is open in MailCraft, but the file could not be attached: %{detail}"  # "Der Entwurf ist in MailCraft geöffnet, aber die Datei konnte nicht angehängt werden: %{detail}"
```

- [ ] **Step 4: Files rail.** If `crates/app/src/files/row_menu.rs` exists on `main`, rebase onto it and add one `email_this_file` item to `row_menu_items` that calls `crate::mailcraft::email_file` (with `FileSource::Fetch` from that module's download function for remote rows, `FileSource::Local` for local ones). If it does not exist, change nothing there; the Files/Office lead adds the item when they land second (spec 8, rule 3), and this task's report says so.
- [ ] **Step 5: Run** the tests → PASS. Run `cargo test -p app layout_guard`, `cargo build -p app`, and `--demo` plus a headless shot of the card menu open.
- [ ] **Step 6: Manual check** (owner's machine; a scratch Teams chat with a file the owner posted to themselves). (a) With MailCraft started from Teams: right-click → Email this file → a popped-out draft with the file attached and subject = file name. Afterwards, `ls <local_data_dir>/mailcraft-outgoing` is empty. Close the draft without sending. (b) With MailCraft started from its own desktop entry (no control): the new message opens without the file, the toast names Downloads, and the file is there. Nothing is sent in either case. Report what ran.
- [ ] **Step 7: Commit** `feat(mailcraft): email a Teams file through MailCraft`.

### Task 6: ADR, docs, final checks and rebase rehearsal

**Files:**
- Create: `docs/decisions/NNNN-mailcraft-as-external-program.md` (next free number on `main` at merge time; follow `docs/decisions/0000-template.md`: external program, control channel as the owner's script with an allowlist, `--control` by default, levels A/B/C, no mail credentials)
- Modify: `README.md` (one "MailCraft" feature line: separate install, tested with MailCraft 0.18.0), `ROADMAP.md` (one row, if the file has a matching table)

- [ ] **Step 1: Write the ADR and doc lines.**
- [ ] **Step 2: Full local check.** `cargo fmt -p mailcraft-link -p app-state -p app`; `cargo test -p mailcraft-link`; `cargo test -p app-state mailcraft`; `cargo test -p app mailcraft`; `cargo test -p app layout_guard`; `MAILCRAFT_BIN=$(which mailcraft) cargo test -p mailcraft-link --test real_mailcraft -- --test-threads=1`. Expected: all pass. Record each command and result.
- [ ] **Step 3: Rebase rehearsal.** On a scratch branch: `git fetch origin && git rebase origin/main`, and once each against the Files/Office branch if it is pushed. Expected: conflicts only in the shared files listed under Global Constraints, resolved by keeping both sides. Report every conflict.
- [ ] **Step 4: Commit** `docs: mailcraft decision, readme and roadmap`.

## Calls made by the designer

The spec's section 10 holds the full list. The ones that shape this plan:
1. The spike (Task 1) decides between levels A, B and C. Level C stops the project after detection, launcher and setup card, with a report to the owner.
2. The control channel is driven as the owner's script, restricted by `ALLOWED_METHODS`. MailCraft is started with `--control 7991` by default.
3. One file per action; the subject is the file name; no recipients; nothing is ever sent by Teams.
4. The chat-card right-click menu (`FileActions::menu`) is the single non-registration upstream hook, shared with Files/Office.
5. The badge comes only from `folder.list` while MailCraft is already running with control; it is polled every 60 s while Teams is focused.
6. Six tasks. Tasks 3 and 5 carry review marks; Tasks 1, 2, 4 and 5 carry `engineer` because they spawn programs or change the machine.

## Left to the builder

- Everything listed in spec section 11, in particular: the Flatpak id and settings path, `compose.popOut` behaviour, and how a draft the owner already has in the reading pane is treated. Task 1 records them.
- The tokio-from-GPUI pattern (copy `crates/app/src/agents`), the toast API (`app-state/src/notice.rs`) and the mail icon (`IconName`).
- Windows detach flags (compile-only) and the macOS bundle path (best-effort).
- If Files/Office lands first with `file_card_menu.rs`, add the `email` member and item instead of creating the file.
