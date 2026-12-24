# Answer Phone Calls From Any Page: Design and Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A ringing VoIP.ms call shows on screen on every page with Answer and Decline, reaches the app at any time, and neither the app nor its phone client stays behind when the desktop crashes.

**Status:** design approved by the owner in chat, 2026-12-24. Branch `phone-answer-anywhere`, from `combined`.

**Tech stack:** Rust, GPUI, baresip 1.1.0 as a child process. No new third-party crate (`log` and `libc` are already in the workspace's lockfile).

## Design

What was wrong, measured on 2026-12-23:

1. `CallId::new` allows only letters, digits and `-`. Incoming calls carry the provider's Call-ID, for example `<32 hex>@192.0.2.10:5061`, so `decode_event` dropped every incoming call without a trace: the phone client rang, the app showed nothing and wrote no history row.
2. Answer and Decline exist only on the Phone page and as buttons of the desktop pop-up. Some desktops (COSMIC) advertise pop-up actions but draw no buttons, and a click on the pop-up itself (`default`) was ignored.
3. baresip registers every 3600 s, but its SIP library closes a connection after 900 s of silence. Behind NAT nothing can reach the app until the next registration, while everything says "registered".
4. When the display server dies, the NVIDIA driver calls `exit()` while the graphics are torn down and the main thread deadlocks. The 8 s safety timer calls `std::process::exit`, which runs the same exit handlers and hangs too.
5. baresip survives an app that was killed or crashed and stays registered.

What gets built:

| # | Behaviour |
|---|---|
| 1 | Incoming calls with any SIP Call-ID show; unanswered ones are `missed` in the history |
| 2 | A call strip at the top of the main window, on every page: Answer and Decline while ringing; Mute, Hold, Keypad and Hang up afterwards |
| 3 | A click on the call's pop-up opens the main window, where the strip shows |
| 4 | The account registers every 300 s, the interval VoIP.ms recommends; this also keeps the connection open |
| 5 | The app ends within about 8 s when closing hangs, and baresip never outlives it |

Not built: caller names from the provider, a shortcut to answer, changes to how Teams calls ring.

## Global Constraints

- Never touch the owner's running app or its baresip, `~/.local/share/rustyteams*`, the keyring, `~/.baresip`, or any SIP provider. Run tests with `XDG_DATA_HOME`, `XDG_CONFIG_HOME` and `XDG_CACHE_HOME` in a temp folder.
- Never run `baresip -v` or a bare `baresip`: it starts a live client and writes `~/.baresip`.
- No real numbers, account ids or server addresses in code, tests or docs: `+1 438 555 01xx`, `192.0.2.x`, `100000_demo`.
- A Call-ID, a number or a password is never logged.
- `cargo fmt -p <package>`, never `--all`. Clippy with `--no-deps -- -D warnings` has no finding in lines this plan adds.
- Linux is the target. Code for other systems must keep compiling: gate with `cfg`.
- Comments say why, in the style of the file. No comment that restates the code.

## Review Focus

- A click on Answer while the settings dialog, the image viewer or the start-up splash covers the page must answer, not close the layer.
- Quitting during a call must still say goodbye to the server: the other side must not hear a dead line.
- A runtime thread that ends must not take baresip with it (the parent-death signal follows the thread that started the child).
- Two calls at once: each row acts on its own call.
- The window at 640x480 with a ringing call: nothing overlaps, the page stays usable.

---

### Task 1: The phone client: call ids, registration, end of the app

**Review:** per-task - concurrency

**Domain skills:** engineer

**Files:**
- Modify: `crates/phone-sip/Cargo.toml` (`log = "0.4"`; `[target.'cfg(unix)'.dependencies] libc = "0.2"`)
- Modify: `crates/phone-sip/src/protocol.rs`, `crates/phone-sip/src/supervisor.rs`
- Modify: `crates/app-state/src/phone/sip_service.rs`
- Modify: `crates/app-base/src/updater.rs`
- Modify: `crates/app/src/phone/worker.rs`, `crates/app/src/phone/mod.rs`, `crates/app/src/main.rs`
- Modify: `docs/decisions/0061-phone-rail-voipms-and-baresip.md`
- Test: `crates/phone-sip/tests/protocol.rs`, `crates/phone-sip/tests/supervisor.rs`, and the test modules of the files above

**Interfaces:**
- Produces: `CallId::new(&str)` accepts 1 to 512 bytes of printable ASCII without spaces (`u8::is_ascii_graphic`); `crate::phone::finish(timeout: Duration)`; `worker::Command::Quit`.

- [ ] **Step 1: Call ids.** Failing tests first:
  - `call_id_and_dtmf_validation`: `""`, `"a b"`, `"x\n"`, `"é"` and 513 times `a` are refused; `"0123456789abcdef0123456789abcdef@192.0.2.10:5061"` and 512 times `a` are accepted.
  - `an_incoming_call_with_a_providers_call_id_is_decoded`: `CALL_INCOMING` and `CALL_CLOSED` with that id give `Incoming` and `Closed` with the same `CallId`.
  - `commands_carry_a_providers_call_id_whole`: `accept`, `hangup`, `hold` and `resume` send it unchanged in `params`.

  Then widen `CallId::new` and its doc comment. When a call event carries an id that is still refused, `log::warn!` the event type and that its call id is unusable, never the id.
- [ ] **Step 2: Missed calls.** `sip_service.rs` test `an_unanswered_call_with_a_providers_call_id_is_missed_in_the_history`: `Incoming`, then `Closed { reason: "Connection reset by peer" }` through `SipService::from_parts` leaves exactly one row: incoming, `CallResult::Missed`, the caller's number.
- [ ] **Step 3: Registration.** `const REGISTER_EVERY_S: u32 = 300;` and `fn account_line(&SipRegistration) -> Result<AccountLine, AccountError>` in `sip_service.rs`, used by `SipService::start`. The comment gives the reason (design point 3). Test `the_account_registers_every_five_minutes`: the rendered line contains `;regint=300`.
- [ ] **Step 4: baresip ends with the app.** On Linux `spawn_child` sets `PR_SET_PDEATHSIG` to `SIGKILL` in `pre_exec`, then fails the exec when `getppid()` is no longer the app (it died in between). The kernel sends that signal when the *thread* that started the child ends, and tokio threads can end while the app runs (`block_in_place` in `crates/calling/src/devices.rs`), so the child is started from one thread that lives as long as the process: a `OnceLock` holding the sender of a job channel, the thread named `phone-spawner`, entering the caller's tokio handle for the spawn. Tests in `tests/supervisor.rs`:
  - `baresip_ends_when_the_app_is_killed`: the test binary starts itself as "the app" (an env variable selects a helper test that starts the supervisor with `fake_baresip` and waits), kills it with `SIGKILL`, and the fake baresip's pid is gone within 5 s.
  - `a_runtime_thread_that_ends_leaves_baresip_running`: a runtime with one worker and `thread_keep_alive(50 ms)` starts the supervisor, then runs `block_in_place`; a second later the same baresip pid is alive. Check that it fails when the child is started directly from the task.
- [ ] **Step 5: Closing cannot hang.** On Unix `updater::platform::terminate_current` calls `libc::_exit(0)`; the comment names the reason (design point 4). Test `exit_now_does_not_run_exit_handlers`: the test binary starts itself, the child registers an `atexit` handler that never returns and calls `exit_now()`; it must be gone within 5 s with status 0.
- [ ] **Step 6: A clean goodbye.** `Command::Quit` ends the worker loop the way a closed channel does (calls stop, then sync). `phone::install` sends it from `cx.on_app_quit`, so it goes out before the graphics are torn down. `phone::start` keeps the worker's `JoinHandle`; `phone::finish(timeout)` waits for it on the runtime, at most `timeout`. `main` calls `phone::finish(PHONE_STOP_TIMEOUT)` (3 s) right after `presence.on_exit(..)`: without it the app would end first and Step 4 would cut the goodbye. Worker test `quit_ends_the_worker_and_stops_the_calls` with the injected starter, while the command sender is still alive.
- [ ] **Step 7:** Add the as-built facts of Steps 1, 3, 4 and 6 to ADR 0061, two or three lines in its style.
- [ ] **Step 8:** Checks: `cargo test -p phone-sip --features fake-baresip`; `BARESIP_BIN=/usr/bin/baresip cargo test -p phone-sip --features fake-baresip --test real_baresip`; `cargo test -p app-state phone`; `cargo test -p app-base updater`; `cargo test -p app --bin teams phone`; clippy and fmt for the four packages; `cargo check -p phone-sip --target x86_64-pc-windows-msvc` if that target is installed. Afterwards no baresip that the tests started is left and `~/.baresip` does not exist.
- [ ] **Step 9:** Commit in small steps (`fix(phone): ...`, `fix(app): ...`).

### Task 2: The call strip on every page, and the pop-up click

**Domain skills:** engineer

**Files:**
- Create: `crates/app/src/phone/call_strip.rs`
- Modify: `crates/app/src/phone/{call_bar,incoming_call,panel,dial_pad,toasts,mod}.rs`, `crates/app/src/views/shell.rs`, `crates/app/src/layout_guard.rs`
- Modify: `crates/app-state/src/phone/notify.rs`
- Modify: `crates/app-base/locales/*.yml`, `README.md` (the Phone section)

**Interfaces:**
- Produces: `crate::phone::CallStrip` (`Entity`, `CallStrip::new(window, cx)`), `RingReply::Show(CallId)`.

- [ ] **Step 1: Move the calls out of the Phone page.** `CallStrip` owns what only the calls need: the hub, `keypad`, `keypad_open`, `busy`, the last command error, the call clock tick and `act`. `incoming` and `call_bars` become its methods. `PhonePanel` loses them and draws no calls itself. Each command still goes out once per click: the call's buttons stay disabled until it is answered.
- [ ] **Step 2: Place it.** `AppShell` holds one strip and draws it in its column right below the meeting banner, above the islands, on every page and also while the start-up splash shows. Without a call it takes no space. It is drawn with `deferred(..).with_priority(50)` and `.occlude()`: above the splash, the image viewer and the dialogs (10 plus their layer), below menus (100) and tooltips (200).
- [ ] **Step 3: Look.** One row per ringing call: accent bar at the left, "Incoming call" above the caller's name (and number when they differ), Answer, Decline. One row per other live call: name, state or clock, Mute, Hold or Resume, Keypad, Hang up. The last command's error shows below the rows in `theme::red_soft()`. The keypad opens as a floating panel below the strip at its right end, over the page, so the page does not move; it fits at 640x480.
- [ ] **Step 4: Tags.** `shell/phone-calls`; `shell/phone-calls/ringing` with `/answer` and `/decline`; `shell/phone-calls/bar` with `/mute`, `/hold`, `/keypad-toggle`, `/hangup`; `shell/phone-keypad` with `/key-1` and so on. The old `shell/islands/main/phone-ringing` and `phone-call-bar` names go.
- [ ] **Step 5: Tests** (failing first):
  - `call_strip.rs`: a click on Answer sends one `Act(id, Accept)` for that call, a second click before the answer sends nothing; Decline sends `Decline`; with two ringing calls each row acts on its own; a failed command shows its error; the strip is empty without calls.
  - `layout_guard.rs` `a_ringing_call_can_be_answered_on_every_page`: for every tab of the rail and every size in `SIZES`, the strip, Answer and Decline are inside the window, the buttons inside the strip, and the islands start below it. The same with the call answered and the keypad open on the Phone page.
  - `layout_guard.rs` `answer_works_over_a_dialog`: with the settings dialog open at 1280x800, and again with the image viewer or the splash up, a click on Answer reaches the phone worker and the layer stays open. Give the test build of `phone::start` a way to read the commands it was sent.
  - `check_layout` keeps the demo's ringing call, so every screen is checked with the strip on it. Fix real overlaps; add nothing to `KNOWN_VIOLATIONS`. A test that is about something else and only needs the old height may end the call with `phone::end_demo_calls`.
- [ ] **Step 6: Pop-up.** `ring_reply(key, action::DEFAULT)` is `RingReply::Show(call)`; SMS toasts and unknown keys stay `None`. `reply_from_toast` answers `Show` with `crate::main_window::show(cx)`, which also opens a window closed into the tray. The toast is not published again for that call. Its text comes from a new key `phone.calls.incoming_call_open`: "Incoming call. Click to open Rusty Teams and answer." (German: "Eingehender Anruf. Klicken, um Rusty Teams zu öffnen und anzunehmen."; the other complete languages take the English text, as for the other phone texts). Tests: `ring_reply` for `DEFAULT`, and `Show` opens the main window when it is closed into the tray.
- [ ] **Step 7:** README: the Phone section says incoming calls can be answered from every page.
- [ ] **Step 8:** Checks: `cargo test -p app --bin teams` (all of it: the layout guard covers every page), `cargo test -p app-state phone`, `cargo test -p app-base ui_locale`, clippy and fmt for the touched packages. Screenshots with `scripts/headless-shot.sh` at 1280x800 and 640x480: the strip on Chat and Calendar, over the settings dialog, answered with the keypad open. Look at them.
- [ ] **Step 9:** Commit (`feat(phone): ...`).

### Task 3: End to end, merge and install (controller)

- [ ] Merge Task 1 into the branch; full suites of the touched packages.
- [ ] The real app and the real baresip against a stand-in VoIP.ms server on this computer: it registers every 300 s, a call with a provider's Call-ID shows on the Chat page, a click on Answer connects it, Hang up ends it, an unanswered call is in the history.
- [ ] 20 crashes of a private test desktop: the app and its baresip are gone every time.
- [ ] Whole-branch review, then merge into `combined`, release build, install.
