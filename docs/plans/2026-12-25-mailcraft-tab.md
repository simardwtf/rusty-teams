# MailCraft Tab Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show the installed, unmodified MailCraft inside a tab of the Rusty Teams window.

**Architecture:** `crates/hidden-desktop` is a Wayland compositor without a screen (`smithay`), run as `teams --hidden-desktop`. It runs MailCraft, draws its windows into one picture and speaks the vocabulary of `crates/surface`. The surface page built for Warden shows it; `crates/app/src/mailcraft/` owns the tab and never lets MailCraft be cut off while it saves.

**Tech Stack:** Rust 2024, GPUI, tokio, `smithay` 0.7.1 (`default-features = false`, features `wayland_frontend`, `desktop`, `renderer_gl`, `backend_drm`), `rustix`; tests with `wayland-client`.

**Spec:** `docs/specs/2026-12-25-mailcraft-tab-design.md`. Facts with sources: `.superpowers/research/{teams,mailcraft,smithay}.md` (local, not in git).

Domain skills: engineer, cloud-engineer

## Global Constraints

- Linux only (`[target.'cfg(target_os = "linux")'.dependencies]`), not for a Flatpak Teams or a Flatpak MailCraft. Elsewhere, and with **Show MailCraft inside Rusty Teams** off, today's behaviour is unchanged.
- MailCraft is never modified and never started on a mailbox whose lock is held. It is ended by force only by the user's own confirmed **End MailCraft**.
- One quit is one close request: no second one while the first is open and MailCraft has not been used since.
- `smithay` from crates.io only; no new system library (no libgbm, libseat, libinput, libudev). `deny.toml` stays as it is.
- Never open `/dev/dri/card*`; only the render node.
- Never log or write: typed text, clipboard, pictures, window titles, web addresses. `Debug` of such types prints no content.
- No MCP tool or OMP access to the tab.
- No test touches a real mailbox, keyring, clipboard, desktop or running program: temp `HOME` and `XDG_*`, private D-Bus, no `DISPLAY`, `mailcraft --sample` or a temp `--mailbox`.
- Rules of the branch's `AGENTS.md` and `crates/app/src/crate_layers.rs` hold. `cargo t <filter>`, never `cargo test -p`; `cargo fmt`, never `--all`.
- UI texts: English and German; every other complete locale file gets the English text.

## Review Focus

- Teams quits while MailCraft needs a long time to save: nothing is cut off, and nothing stays behind afterwards (Task 3).
- "Don't quit" after MailCraft was asked to close: Teams stays, the tab is usable again, also when MailCraft has gone meanwhile (Task 4).
- Suspend and resume, or a graphics reset: a fresh picture or a clear "stopped" page, never a frozen one that looks live (Task 2).
- The window moves to a screen with another scale while a message window is open: sharp, and clicks land where they are drawn (Task 2).
- The program that owns the desktop's clipboard does not answer: one wait of at most 4 s, not one at every click into the tab (Task 1).

**Order:** Task 1 Step 1 and Task 2 Step 0 first (types only). Then Task 1, Task 2 and Task 4 Steps 1 to 4 side by side; Task 3 after Task 2; Task 4 Step 5 after Task 3; Task 5 last.

---

### Task 1: What a program needs from the surface page

**Files:**
- Modify: `crates/surface/src/lib.rs`, `crates/app/src/surface/{mod,core,page,keys}.rs`, `crates/warden/src/browser.rs`, `crates/app/src/warden/{mod,manager}.rs`, `crates/app-composer/src/views/composer/upload.rs`
- Create: `crates/app-base/src/clip.rs`

**Interfaces:**
- Produces, in `surface` (**Step 1, a commit of its own, with the signatures in `app` below; Tasks 2 and 4 start from it**):
  - `Frame { width: u32, height: u32, scale: f32, bgra: Vec<u8> }`
  - `Clip { text: Option<String>, html: Option<String>, png: Option<Vec<u8>> }` (`Default`; `Debug` names the parts present, no content)
  - `Input::{Focused, Modifiers(Modifiers), Clipboard(Clip), Drop { x: f32, y: f32, paths: Vec<PathBuf> }}`; the web vault ignores them
  - `Event::{Copied(Clip), Attention}`
  - `Cursor::{ResizeHorizontal, ResizeVertical, ResizeNwse, ResizeNesw}`
  - `Ended::Said(String)` replaces `Ended::NotStarted(String)`: a reason already in the user's language
- Produces, in `app`: `pub enum Kind { Web, Program }`; `SurfacePage::new(kind: Kind, start, cx)`; `pub enum SurfacePageEvent { Attention }` with `EventEmitter`; `Cover` unchanged.
- Produces, in `app-base`: `clip::read(cx: &mut App) -> Option<Clip>` (GPUI's clipboard, on the UI thread like every paste in Teams; `None` when the owner did not answer; a picture in another format becomes PNG; HTML through `arboard` as the composer does, which now calls this), `clip::write(clip: Clip, cx: &mut App)`.

- [ ] **Step 1:** The vocabulary above; `Kind`, `SurfacePageEvent` and the new `SurfacePage::new`, with `Program` still behaving like `Web`; `Frame.scale` replaces `Core`'s `frame_scale`; Warden sends its start scale. Existing tests pass with only their constructors changed. Commit `refactor(surface): words for programs beside web pages`.
- [ ] **Step 2: Failing tests** in `core.rs` with the recording `Source`, `Kind::Program`:
  - `the_clipboard_goes_ahead_when_the_page_gets_the_keyboard`: sent are `Focused`, then `Clipboard(..)`.
  - `a_paste_key_refreshes_the_clipboard_and_then_goes_as_a_key`: `Clipboard(..)`, `Key { name: "v", ctrl }`; no `Paste`.
  - `what_was_handed_over_before_is_not_sent_again`, `a_copy_of_the_program_is_not_replaced_by_what_the_desktop_held_before_it`, `a_new_copy_elsewhere_replaces_it` (compared by digest, no content kept).
  - `an_owner_that_does_not_answer_is_asked_again_only_on_a_paste_key`.
  - `an_ordinary_copy_is_neither_marked_nor_cleared`.
  - `alt_alone_reaches_the_program`: `Modifiers { alt: true }`, then `Modifiers::default()`.
  - `the_last_picture_stays_until_a_new_one_after_hiding`.
  - `a_picture_is_drawn_at_its_own_scale`: 1600x1000 at 2.0 covers 800x500.
  - `files_dropped_on_the_page_arrive_at_the_pointer`.
  - `attention_is_passed_on_and_draws_nothing`.
  - `the_web_page_behaves_as_before`: paste is `Paste`, copies are marked and cleared, the picture goes when hidden.
- [ ] **Step 3:** `cargo t surface::` fails. **Step 4:** Implement. `OpenUrl` of a program may also be `http`.
- [ ] **Step 5:** `cargo t surface::`, `cargo t warden::`, `cargo t upload` pass; clippy clean. Commit `feat(surface): show a desktop program as well as a web page`.

### Task 2: The hidden desktop, and the go or stop measurement

**Review:** per-task — concurrency

**Files:**
- Create: `crates/hidden-desktop/{Cargo.toml,src/lib.rs,src/client.rs,src/wire.rs,src/typist.rs}`, `src/desktop/{mod,windows,input,render,buffers}.rs`, `src/bin/hidden-desktop.rs` (only `run_child()`, for this crate's tests; not packaged), `tests/desktop.rs`, `tests/support/` (a small `wayland-client` program with `wl_shm` windows that reports what it receives), `examples/measure.rs`
- Modify: `crates/app/src/main.rs:199-210` (the flag, before any set-up), `crates/app/Cargo.toml`

**Interfaces:**
- Consumes: the vocabulary of Task 1, Step 1.
- Produces:

```rust
pub const HELPER_FLAG: &str = "--hidden-desktop";
pub fn run_child() -> !;                    // its end of the socket pair is standard input
pub enum Helper { ThisProgram, At(PathBuf) } // ThisProgram: /proc/self/exe with HELPER_FLAG
pub struct Program { pub path: PathBuf, pub args: Vec<OsString>, pub env: Vec<(OsString, OsString)> }
pub struct Config { pub helper: Helper, pub program: Program, pub size: Size }
pub enum StartError { NoGraphics, Program(io::ErrorKind), Helper(io::ErrorKind) }
impl Session {
    pub async fn start(config: Config) -> Result<(Session, mpsc::Receiver<Event>), StartError>;
    pub fn resize(&self, size: Size);
    pub fn send(&self, input: Input);
    pub fn set_visible(&self, visible: bool);
    pub fn ask_to_close(&self);
    pub fn program_pid(&self) -> u32;
}
```

  Events: `Frame`, `Cursor`, `Attention`, and one last `Gone(Ended::Closed | Crashed | Stopped)`.
- `typist.rs`, pure: `enum Stroke { Keymap(String), Down(u32), Up(u32) }` (evdev codes), `Typist::new()`, `Typist::keymap(&self) -> String`, `Typist::input(&mut self, input: &Input) -> Vec<Stroke>`.

Checked on 2026-12-25 with a throwaway program: this feature set builds in 23 s and links no new system library (`wayland-sys` comes in as an empty stub); `EGLDevice` gives a renderer without a screen or GBM; `linux-drm-syncobj` works on the render node; an offscreen `Abgr8888` target reads back directly as `Argb8888` (blue first), top row first; a whole 1600x1000 picture takes 3.6 ms, a line of text under 0.1 ms.

- [ ] **Step 0:** The crate with the public types above and Task 3's `Program::on_hidden_desktop`, bodies `todo!()`. Commit `feat(desktop): the shape of the hidden desktop`; Task 4 builds on it.
- [ ] **Step 1: Failing tests** `typist`: `letters_come_from_their_text_only_once` (`Key "a"` + `Text "a"` is one press), `shortcuts_are_keys_with_modifiers` (Ctrl+N), `named_keys_repeat_as_press_and_release`, `accented_letters_need_no_new_keymap` (all of `àâäçéèêëîïôöùûüÿœæ` and capitals, `«»€°’“”–—…ß¿¡ñ` are in the first keymap on spare codes up to 708), `an_unknown_character_adds_itself_to_the_keymap`, `a_character_typed_while_shift_is_held_is_that_character` (French `1`), `losing_the_focus_releases_everything`, and `the_keymap_types_what_was_asked` (read back through `xkbcommon`).
- [ ] **Step 2:** Implement `typist`. Commit.
- [ ] **Step 3: Failing tests** `tests/desktop.rs` (skipped with a printed reason when there is no EGL device; that line must be looked for in Step 6):
  - `a_window_fills_the_tab_and_is_told_it_is_full_screen`; `a_picture_arrives_top_row_first_blue_first` (four coloured corners)
  - `a_second_window_floats_with_its_own_title_bar` (main `ServerSide`, others `ClientSide`; centred, not larger than the tab, movable, maximise fills the tab, minimise not in `wm_capabilities`)
  - `clicks_land_where_things_are_drawn` at scales 1, 1.25, 1.5 and 2, also after a change while a second window is open
  - `only_changes_send_pictures` (a window that draws nothing: no `Frame` for 1 s)
  - `a_hidden_tab_gets_one_turn_a_second_and_no_keyboard`
  - `the_first_picture_after_showing_is_the_current_one`
  - `a_stranger_cannot_connect` (a process that is not the program or its child is refused; folder mode 0700)
  - `the_program_ending_is_closed_and_a_signal_is_crashed`; `a_lost_graphics_context_is_rebuilt_with_the_same_windows`; `one_that_cannot_be_rebuilt_asks_the_program_to_close_and_ends_as_stopped` (both through a message only the test binary accepts)
  - `a_start_that_fails_says_why` (no such program)
- [ ] **Step 4:** Implement. One picture for all windows with `OutputDamageTracker`, read back only where it changed, two shared-memory buffers, none reused before Teams has copied it; at most 60 a second. Globals: `wl_compositor`, `wl_subcompositor`, `wl_shm`, `linux-dmabuf` with feedback, `linux-drm-syncobj` when `supports_syncobj_eventfd`, `xdg_wm_base`, `wl_seat`, `wl_output`, xdg-decoration, viewporter, fractional scale, cursor shape, presentation time, xdg-activation. Not offered: `zxdg_exporter_v2`, text-input. Commit blockers as in anvil (`research/smithay.md` §2). Repeat rate 0. `Attention` only when no window opened within 1 s.
- [ ] **Step 5:** Commit `feat(desktop): run a program on a hidden desktop`.
- [ ] **Step 6: Go or stop.** `examples/measure.rs` starts `/usr/bin/mailcraft --sample` (temp `HOME`, private D-Bus, no `DISPLAY`) and types 100 keys into the search box, at 1600x1000 with scale 1 and 1.5. It prints the render node of both sides. Pass: key to `Event::Frame` p95 ≤ 30 ms (the page has the other 20 ms of the 50 ms goal); the picture after the last key equals the one a second later; under 5 % of one core while nothing happens; 20 fast resizes leave a sharp, full picture. Also start PdfCraft, WordCraft and GridCraft once and keep a picture of each outside the repo. Write the numbers into the task report. **If it fails, stop and report; do not start Task 3 or 4's Step 5.**

### Task 3: Clipboard, drops, the outside world, and closing

**Review:** per-task — security, and mail that could be lost

**Files:**
- Create: `crates/hidden-desktop/src/desktop/{clipboard,drops,closing}.rs`, `crates/hidden-desktop/src/outside.rs`; Modify: `src/desktop/mod.rs`, `src/lib.rs`, `tests/desktop.rs`

**Interfaces:**
- Consumes: Task 2's `Session`.
- Produces: `Input::{Clipboard, Drop}` and `Event::Copied` work; `pub const CLOSE_WAIT: Duration = Duration::from_secs(180)`, counted from the last minute with more than 1 MB written (`/proc/<pid>/io`), and `CLOSE_LIMIT` of 30 minutes; the marker `RUSTY_TEAMS_HIDDEN_DESKTOP` in the program's environment; `Event::OpenUrl` for web pages; `Program::on_hidden_desktop(path: PathBuf, args: Vec<OsString>, env: impl Iterator<Item = (OsString, OsString)>) -> Program` (what a program must not inherit is taken out here); dropping `Session` closes the socket and nothing else.

- [ ] **Step 1: Failing tests** `outside`: `the_real_x_server_is_out_of_reach` (`DISPLAY`, `WAYLAND_SOCKET`, `XDG_ACTIVATION_TOKEN`, `DESKTOP_STARTUP_ID` are gone, `BROWSER` is our script). Also `a_web_page_goes_to_teams` (`http` and `https` as `OpenUrl`; an address of 8 KB arrives whole), `with_teams_gone_the_page_opens_with_the_real_program`, `other_addresses_go_to_the_real_program`; `a_wrapper_gives_the_real_desktop_back` (a fake `xdg-open` behind the wrapper sees the original `PATH`, `WAYLAND_DISPLAY`, `DISPLAY`, `BROWSER`, no activation token, and its arguments unchanged, with spaces and quotes); `a_variable_that_was_not_set_stays_unset`; `the_folder_goes_with_the_helper`.
- [ ] **Step 2: Failing tests** `tests/desktop.rs`: `text_html_and_png_are_offered_and_pasted`, `what_is_not_there_is_not_offered`, `a_copy_through_the_window_and_through_data_control_both_arrive`, `the_clipboard_is_forgotten_with_the_focus`, `a_paste_nobody_reads_blocks_nothing`, `dropped_files_arrive_as_uri_list`.
- [ ] **Step 3: Failing tests**, closing: `asking_to_close_asks_the_main_window_and_kills_nothing`; `when_teams_goes_the_program_is_asked_and_waited_for` (socket closed; a client that needs 5 s to leave ends by itself with code 0); `a_killed_teams_is_the_same` (SIGKILL of the parent), also for SIGTERM and SIGHUP to the helper; `a_program_that_will_not_close_loses_the_display_after_the_wait` (wait shortened in the test) and no process is left; `an_answer_no_keeps_the_program` (it stays open after `ask_to_close`, input still works). Also `a_second_request_is_not_sent_while_the_first_is_open` (ask, then close the socket: the client sees one close), `after_the_user_went_on_a_new_quit_asks_again`, `a_program_that_still_writes_is_waited_for`.
- [ ] **Step 4:** Implement; the helper runs in a session of its own (`setsid`), no `PR_SET_PDEATHSIG`. **Step 5:** With `MAILCRAFT_BIN=/usr/bin/mailcraft` and a temp `--mailbox`: a message being written is in Drafts after the parent is killed, and the mailbox is whole after the display is taken away (both read with `mailcraft-cli`). **Step 6:** `cargo t hidden_desktop` passes; commit `feat(desktop): clipboard, dropped files and a clean end`.

### Task 4: The MailCraft tab

**Review:** per-task — concurrency, and mail that could be lost

**Files:**
- Create: `crates/app/src/mailcraft/{tab.rs,panel.rs,engine.rs,quit.rs}`, `crates/mailcraft-link/src/lock.rs`, `docs/decisions/0064-mailcraft-on-a-hidden-desktop.md` (supersedes the "separate window" part of 0062)
- Modify: `crates/app/src/mailcraft/{mod,service,launcher,email_file,settings_page,demo}.rs`, `crates/app/src/{quit.rs,layout_guard.rs}`, `crates/app/src/views/shell.rs`, `crates/app-sidebar/src/views/{rail,sidebar}.rs`, `crates/app-widgets/src/views/app_hooks.rs`, `crates/app-state/src/mailcraft.rs`, `crates/mailcraft-link/src/{control,launch}.rs`, locale files, `README.md`

**Interfaces:**
- Consumes: `SurfacePage::new(Kind::Program, ..)`, `SurfacePageEvent::Attention`; `hidden_desktop::{Session, Program, Config}` only inside `engine.rs`, behind `trait Engine { fn start(&self, program: Program, size: Size) -> BoxFuture<Result<(Box<dyn Running>, mpsc::Receiver<Event>), StartError>> }`, so Steps 1 to 4 run with a fake.
- Produces: `mailcraft_link::lock::{mailbox_path(&Launch) -> Option<PathBuf>, holder(&Path) -> io::Result<Option<u32>>}` (inode and device in `/proc/locks`; never locks), `enum Holder { MailCraft, Ours, Other }` and `lock::who(pid: u32) -> Holder` (the marker in `/proc/<pid>/environ`, the program's name); `ControlClient::quit(&self) -> Result<(), ControlError>` (`app.quit` joins `ALLOWED_METHODS`); setting `inside: bool`, key `mailcraft.inside`, default on; `SidebarTab::MailCraft` with key `"mailcraft"`; `mailcraft::{ask_before_quit(&mut App) -> bool, quit_would_ask(&App) -> bool}` called in `quit.rs` right after OMP's.

- [ ] **Step 1: Failing tests** `lock`: `a_held_lock_names_its_process`, `a_free_or_missing_lock_is_none`, `looking_never_takes_the_lock`, `a_linked_mailbox_uses_the_lock_beside_the_real_file`.
- [ ] **Step 2: Failing tests** `mailcraft::tab` with the fake engine: `a_click_opens_the_tab_and_starts_one_program` (also with two windows and with "Email this file" at the same time), `an_open_mailcraft_is_not_started_again`, `move_it_here_asks_it_to_quit_and_starts_when_the_lock_is_free`, `without_the_channel_there_is_no_button_and_it_starts_when_closed`, `one_of_ours_is_waited_for_and_can_be_ended_after_two_minutes` (only after a second yes), `another_program_with_the_mailbox_is_named_as_such`, `switching_off_while_it_runs_asks_and_keeps_the_tab_until_it_is_gone`, `two_graphics_cards_start_switched_off`, `the_program_gets_the_same_arguments_as_before`, `attention_opens_the_tab_only_while_teams_is_not_in_front` (else a dot, gone when the tab is opened), `closed_by_itself_offers_open_again`, `switched_off_everything_is_as_before`, `sharing_the_screen_does_not_cover_it`.
- [ ] **Step 3: Failing tests** `mailcraft::quit`: `quitting_asks_and_waits`, `after_1500_ms_the_tab_and_the_bar_show`, `quit_now_quits_and_leaves_the_rest_to_the_helper`, `dont_quit_keeps_teams_and_the_tab`, `a_second_quit_does_not_ask_twice`, `it_comes_after_omp_and_after_a_call`, `closing_into_the_tray_asks_nothing`, `without_a_running_program_nothing_changes`.
- [ ] **Step 4:** Implement; `--demo` runs `mailcraft --sample` with a throwaway `HOME` and `XDG_*`, never the user's. `layout_guard` cases for the tab, both cards and the quit bar at every size. Commit `feat(mailcraft): MailCraft in a tab of the window`.
- [ ] **Step 5** (after Task 3)**:** `engine.rs` on the real `Session`; started from one long-lived thread. `cargo t mailcraft`, `cargo t layout_guard`, `cargo t quit::`, `cargo t ui_locale` pass. Commit.

### Task 5: End to end, and into Rusty Teams Combined

**Files:**
- Create: `scripts/mailcraft-tab-check.sh` (private `sway` from a temp folder, private D-Bus, temp `HOME`, `teams --demo`)

- [ ] **Step 1:** In the real app with the real MailCraft on that private desktop, with pictures: open the tab; type with accents through Compose; Ctrl+N, right click, wheel, select and drag; copy and paste text, HTML and a picture both ways; reminders and a message window; drop a file on a new message; click a link (opens through Teams) and open an attachment (a fake program outside records its environment); switch tabs for a minute and back; change the scale; share the screen; quit with a message open and with an appointment unsaved; `kill -9` Teams. Key to screen: p95 ≤ 50 ms.
- [ ] **Step 2:** `strace` the run: nothing outside the temp folders is written; no typed text or title in any log; no process is left at the end.
- [ ] **Step 3:** The whole-branch review; fix P0 to P2.
- [ ] **Step 4:** Merge `craft-tabs` into `combined`, `cargo t` on the changed modules, release build, keep the old binary as `teams.before-mailcraft-tab`, install. Push only after approval.
