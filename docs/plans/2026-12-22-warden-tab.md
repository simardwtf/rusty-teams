# Warden Tab Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show the owner's Bitwarden-compatible web vault inside the Rusty Teams window.

**Architecture:** `crates/warden` runs headless Chromium on a debugging pipe and speaks the GPUI-free "surface" types of `crates/surface`. One reusable GPUI page in `crates/app/src/surface/` draws frames and forwards input. Teams holds no vault logic.

**Tech Stack:** Rust 2024, GPUI, tokio, Chrome DevTools Protocol, `teams_browser::PipeConnection`, `wl-clipboard-rs`; tests with Miniflare through `warden-worker`'s fixture.

**Spec:** `docs/specs/2026-12-22-warden-tab-design.md`

Domain skills: cloud-engineer, engineer

## Global Constraints

- Linux only; the rail item is hidden on other platforms.
- The vault browser uses `--remote-debugging-pipe` only, never a TCP debugging port, also when `TEAMS_DEBUG_PORT` is set.
- Profile: `<account data folder>/warden-browser`, mode 0700.
- Server address: `https`, or `http` for loopback only. In `--demo`, loopback only.
- Top-level navigation only to the configured origin.
- Never log or write: typed text, copied text, frames, URLs beyond their origin.
- Clipboard: marked `x-kde-passwordManagerHint` = `secret`, cleared after 30 s if unchanged.
- No MCP tool or OMP access to the tab.
- No change to `warden-worker`. No test opens the owner's server, vault or keyring; tests run with temp `HOME` and `XDG_*` folders.
- Every feature-crate rule of `AGENTS.md` and `crates/app/src/crate_layers.rs` holds. `cargo fmt -p <pkg>`, never `--all`.
- UI texts: English and German; every other complete locale file gets the English text.
- Code on branch `spike/mailcraft-tab` is reference only; do not copy it without tests.

## Review Focus

- A copy that happens while the tab is hidden or right after Teams lost focus must still be marked and cleared (Task 3).
- The user copies something else within 30 s: the clear must not wipe it (Task 3).
- A held key or a modifier released while Teams is unfocused must not stay down in the page (Task 4).
- Chromium dies, or the server is unreachable: a Retry page, never a frozen picture that looks live (Task 4).
- Two quick opens of the tab, or "Forget this device" while the browser is starting: one browser, and none left behind (Task 2, Task 5).

---

### Task 1: Gate — the real web vault in headless Chromium

**Review:** per-task — security

**Files:**
- Create: `spikes/warden-gate/` (own `[workspace]`), `spikes/warden-gate/README.md`
- Create: `scripts/warden-fixture.sh` (starts `node tests/org-worker.mjs` from `$WARDEN_WORKER_DIR`, waits for `127.0.0.1:18787`)

- [ ] **Step 1:** Run `scripts/warden-fixture.sh`; `curl -fsS http://127.0.0.1:18787/api/config` returns JSON.
- [ ] **Step 2:** Write a probe that starts Chromium `--headless=new --remote-debugging-pipe` with a temp profile, registers a fixture account through the web vault, and drives it with `Page.startScreencast` (PNG) and `Input.*`.
- [ ] **Step 3:** Record in `README.md`, with PNGs outside the repo: text legible at 1280x800 scale 1 and 1.5; input-to-frame median and p95; which copy paths the vault uses (`navigator.clipboard.writeText`, `copy` event, `execCommand`) for password, one-time code and generator, and that each is captured; every native pop-up met; attachment upload through `DOM.setFileInputFiles` and download through `Browser.setDownloadBehavior`.
- [ ] **Step 4:** Pass when p95 ≤ 100 ms at 1280x800 and every item of spec §7 works. **If it fails, stop and report; do not start Task 2.**
- [ ] **Step 5:** Commit `chore(warden): record the headless web vault gate`.

### Task 2: `crates/surface` and `crates/warden`

**Review:** per-task — security and concurrency

**Files:**
- Create: `crates/surface/{Cargo.toml,src/lib.rs}`
- Create: `crates/warden/{Cargo.toml,src/lib.rs,src/address.rs,src/browser.rs,src/input.rs,src/page_script.js}`, `crates/warden/tests/session.rs`, `crates/warden/tests/pages/*.html`
- Modify: `crates/browser/src/lib.rs`, `pipe.rs` (export what starting a browser on a pipe needs)

**Interfaces:**
- Produces, in `surface`: `Input` (pointer move/button/leave, scroll, key with name and modifiers, `Text`, `Preedit`, `Paste`, `FocusLost`), `Size { width: u32, height: u32, scale: f32 }`, `Frame { width, height, bgra: Vec<u8> }`, and `Event { Frame(Frame), Cursor(Cursor), Copy(Secret), OpenUrl(String), PickFiles { id: u64, multiple: bool }, SaveFile { id: u64, name: String, temp: PathBuf }, ImeArea(Option<[f32;4]>), Gone(String), Select { id: u64, options: Vec<String>, selected: usize, rect: [f32; 4] } }` (`Select` is a native list; used only if Task 1's README lists one). `Secret` wraps a `String`, has no `Debug` output of its value and no `Serialize`. `Cursor` is `Default, Pointer, Text, Crosshair, Grab, Grabbing, ResizeColumn, ResizeRow, NotAllowed, None`.
- Produces, in `warden`: `ServerAddress::parse(&str, demo: bool) -> Result<ServerAddress, AddressError>`; `ServerAddress::allows(&self, url: &str) -> bool`; `Session::start(Config { executable, profile, address }) -> Result<(Session, mpsc::Receiver<Event>), StartError>`; `Session::{resize(Size), send(Input), files_picked(id, Vec<PathBuf>), selected(id, Option<usize>), close().await}`; `StartError::NoBrowser` is the error when no Chromium is found.

- [ ] **Step 1: Failing tests** `address.rs`: `https_and_loopback_http_are_accepted`, `plain_http_elsewhere_is_refused`, `userinfo_and_other_schemes_are_refused`, `allows_only_the_same_origin` (other port, subdomain, `https://host.evil`, `data:`, `file:` all false), `demo_accepts_loopback_only`.
- [ ] **Step 2:** `cargo test -p warden address` fails.
- [ ] **Step 3:** Implement; tests pass; commit.
- [ ] **Step 4: Failing tests** `tests/session.rs` against the static pages (skip with a printed reason when no Chromium): `the_profile_is_private_and_no_port_listens`, `typed_and_composed_text_reaches_the_page_once`, `a_copy_on_the_page_arrives_as_copy`, `a_foreign_link_is_reported_and_not_loaded`, `a_file_input_asks_for_files`, `a_download_lands_in_the_temp_folder`, `focus_lost_releases_held_keys`, `closing_leaves_no_browser_process`, `an_unreachable_server_is_gone_not_a_browser_error_page`.
- [ ] **Step 5:** Implement `Session`; `page_script.js` is added with `Page.addScriptToEvaluateOnNewDocument` and reports copies and the pointer shape through `Runtime.addBinding`; the launch turns Chromium's password saving off.
- [ ] **Step 6:** `cargo test -p warden -p surface` passes; `cargo clippy -p warden -p surface --all-targets --no-deps -- -D warnings` is clean; commit `feat(warden): drive the web vault in a private headless browser`.

### Task 3: Secret clipboard

**Review:** per-task — security

**Files:**
- Create: `crates/app-base/src/secret_clipboard.rs`; Modify: `crates/app-base/src/lib.rs`

**Interfaces:**
- Produces: `copy_secret(text: &str) -> Protection` (`Marked` or `Unavailable`), and `ClearTimer::new(text_digest)` with `due(now) -> bool` and `should_clear(current: Option<&str>) -> bool`. 30 s is `SECRET_CLIPBOARD_TTL`.

- [ ] **Step 1: Failing tests** `the_offer_carries_the_password_manager_hint` (the MIME sources built for the copy), `clears_after_the_ttl_only_while_the_text_is_unchanged`, `another_copy_in_between_is_left_alone`, `the_timer_keeps_no_plain_text` (stores a SHA-256).
- [ ] **Step 2:** Fails. **Step 3:** Implement with `wl-clipboard-rs` multi-MIME copy (`text/plain;charset=utf-8` and `x-kde-passwordManagerHint` = `secret`). **Step 4:** `cargo test -p app-base secret_clipboard` passes. **Step 5:** Commit.

### Task 4: The surface page

**Review:** per-task — security

**Files:**
- Create: `crates/app/src/surface/{mod.rs,page.rs,keys.rs}`
- Modify: `crates/app/Cargo.toml`, `crates/app/src/main.rs`

**Interfaces:**
- Consumes: `surface::{Input, Event, Size}`, `copy_secret`.
- Produces: `trait Source { fn resize(&mut self, Size); fn send(&mut self, Input); fn files_picked(&mut self, u64, Vec<PathBuf>); fn selected(&mut self, u64, Option<usize>); }` and `SurfacePage::new(start: impl Fn() -> Result<(Box<dyn Source>, Receiver<Event>), String>, cx)`, with `set_shown(bool)` and `set_covered(Option<Cover>)`. `Cover::ScreenShare` hides the picture behind a text and a "Show anyway" button.

- [ ] **Step 1: Failing tests** with a recording `Source`: `a_typed_character_is_sent_once`, `a_dead_key_sends_preedit_then_text`, `teams_shortcuts_stay_with_teams_and_the_rest_go_to_the_page`, `paste_is_read_only_on_the_paste_key`, `losing_focus_sends_focus_lost`, `a_gone_source_shows_retry_and_restarts`, `a_covered_page_sends_no_input`, `a_copy_while_the_page_is_hidden_is_still_marked`, `an_unmarked_copy_is_cleared_on_the_next_focus_and_said_once`, `a_missing_browser_says_what_to_install`.
- [ ] **Step 2:** Fails. **Step 3:** Implement; superseded `RenderImage`s are dropped; downloads are moved to the chosen path on confirm and deleted on cancel; `OpenUrl` opens only `https`. A native list is drawn only if Task 1's README lists one.
- [ ] **Step 4:** `cargo test -p app --bin teams surface` passes; commit `feat(app): a page that shows an embedded surface`.

### Task 5: Warden in Teams

**Review:** per-task — security

**Files:**
- Create: `crates/app/src/warden/{mod.rs,settings_page.rs}`, `docs/decisions/<next>-warden-tab-in-a-headless-browser.md`
- Modify: `crates/app-widgets/src/views/app_hooks.rs` (`WardenHooks { settings_page, configured }`), `app-state/src/settings_section.rs`, `app-settings/src/settings/dialog.rs` and `nav.rs`, `app-sidebar/src/views/{sidebar,rail}.rs`, `app/src/views/shell.rs`, `app/src/quit.rs`, `app/src/layout_guard.rs`, `app/src/sign_out.rs`, locale files, `README.md`

**Interfaces:**
- Consumes: `SurfacePage`, `warden::{ServerAddress, Session}`. Store meta key `warden.address`.

- [ ] **Step 1: Failing tests** `the_rail_shows_warden_only_with_an_address`, `the_tab_covers_the_conversation`, `the_tab_is_covered_while_teams_shares_the_screen` (`call.local_share_source` or `held_call`'s set), `forget_this_device_stops_the_browser_and_removes_only_its_profile`, `opening_twice_starts_one_browser`, `quitting_closes_the_browser`, `forget_during_start_leaves_no_browser`, `signing_out_keeps_the_warden_profile`, plus layout_guard cases for the page at 640x480 and the settings page.
- [ ] **Step 2:** Fails. **Step 3:** Implement. **Step 4:** `cargo test -p app --bin teams`, `-p app-sidebar`, `-p app-settings`, `-p app-base ui_locale` pass; screenshots with `scripts/headless-shot.sh --demo` against the fixture show sign-in, the vault and the cover.
- [ ] **Step 5:** Commit `feat(warden): a Warden tab with your web vault`.

### Task 6: End to end and install

**Files:**
- Modify: the decision record with the measured numbers.

- [ ] **Step 1:** In the app against the fixture: sign in with a second factor, add an item, copy password and code, upload and download an attachment, create a Send, open Secrets Manager; record what ran.
- [ ] **Step 2:** `strace` the run in a temp `HOME`: no TCP listener from the browser, no writes outside the temp folder, no typed password in any file.
- [ ] **Step 3:** Merge `warden-tab` into `combined`, build release, update `~/.local/lib/rusty-teams-combined/teams`. The owner sets the server address and signs in himself.
