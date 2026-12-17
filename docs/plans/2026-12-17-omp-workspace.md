# OMP Workspace Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A panel in the Rusty Teams client that is a complete, independent omp: own profile, own provider logins, every setting editable, sessions listed live and from history. Two ways to use omp, the user's choice: a lightweight omp agent in the existing Agents section (Task 4A, one-shot `omp -p` jobs on the user's installed omp) and the full independent workspace (all other tasks).

**Architecture:** New crate `crates/omp` (tokio, no GPUI) owns an isolated omp profile and one `omp --mode rpc-ui` child per open session, driven over omp's JSONL protocol. A GPUI-free view model in `crates/app-state/src/omp/` turns events into transcript rows; the UI lives in `crates/app/src/omp/`. Settings go through the `omp config` CLI, credentials through `omp login` on stdin.

**Tech Stack:** Rust 2024, tokio (already a workspace dependency, features `process io-util sync time`), serde_json, GPUI (vendored), omp ≥ 19.7.1 as an external binary.

**Spec:** `docs/specs/2026-12-17-omp-workspace-design.md` (read it first; section numbers below refer to it).

## Global Constraints

- Work only in the owner's fork; branch `omp-workspace`; remote `upstream` = `danieldaeschle/rusty-teams`. New code lives in `crates/omp`, `crates/app-state/src/omp/`, `crates/app/src/omp/`, locale keys, one ADR. Upstream files are edited only for registration (rail entry, `mod` lines, locale files, settings route). No refactors of upstream code.
- Children run `omp --mode rpc-ui` with `PI_CODING_AGENT_DIR=<profile>/agent`; the profile is `<app data dir>/omp/<account>/`. Production children keep the real `HOME`; only the isolation test overrides it.
- RPC limits: stdout frame 1 MiB (1048576 bytes), protocol v2 reassembled cap 64 MiB (67108864 bytes), negotiate v2 immediately after `ready`. Unknown frame types are ignored.
- Safe approval mode is written to the profile before the first prompt; the UI never offers `yolo`. Teams MCP bridge is off by default and forces the asking mode while on.
- Keys: UI → stdin of `omp login <provider>` → omp's `agent.db`. Never argv, env, logs or the app's SQLite.
- Child env: inherit, minus `TEAMS_*` variables and the Teams MCP token.
- Limits (settings): at most 4 live children; park a settled idle child after 10 minutes.
- Strings: `en.yml` and `de.yml` only. Format with `cargo fmt` (never `--all`). Test with `cargo test -p <package> <module>`.
- No real Teams account data, real paths or keys in code, fixtures, logs or screenshots; use `--demo`.
- v1 verified on Linux; macOS best-effort; Windows code must compile and is not claimed working until built and run on Windows.
- Minimum omp version constant `MIN_OMP_VERSION = "19.7.1"`.
- Task 4A runs the user's normal omp (their own profile and approvals); the isolated profile and `PI_CODING_AGENT_DIR` rules apply only to the workspace panel. Delegated runs never use omp's `yolo` default: the omp preset pins an explicit non-yolo `--approval-mode`.

## Review Focus

1. omp missing, not executable or older than `MIN_OMP_VERSION`: setup card, nothing spawns. (Task 2)
2. Child dies mid-turn or stdout closes with requests pending: every pending request fails, panel shows a banner with the stderr tail, the session file is untouched. (Task 4)
3. Composer text that starts with `-`, contains newlines/NUL or exceeds 1 MiB: sent as a JSON field, never argv; over-limit text is refused in the UI with a message. (Tasks 4, 10)
4. Working directory missing, unreadable, containing spaces or non-ASCII: clear error before spawning; history lists it correctly. (Tasks 5, 6)
5. Approval dialog cancelled, timed out or answered twice: the card disappears on `cancel`, a late answer is dropped, a double click sends one answer. (Tasks 4, 9)

---

### Task 1: Toolchain, fork and green baseline

**Domain skills:** engineer. **Files:** none in the repo except the two docs being moved in.

This task changes the machine (packages) and creates the owner's fork. Confirm with the owner before the install step.

- [ ] **Step 1: Install the build prerequisites.** Rust via rustup (stable ≥ 1.85, edition 2024), clang ≥ 21 from apt.llvm.org, mold, sccache, and the apt libraries listed under "Build dependencies" in the repo README. Run `cargo --version`, `clang --version`, `mold --version`. Expected: versions print, clang major ≥ 21.
- [ ] **Step 2: Fork and clone.** `gh repo fork danieldaeschle/rusty-teams --clone=false`, then `git clone https://github.com/simardwtf/rusty-teams ~/src/rusty-teams`, `git remote add upstream https://github.com/danieldaeschle/rusty-teams`, `git fetch upstream`, `git switch -c omp-workspace`. Expected: `git remote -v` shows `origin` = the fork, `upstream` = the original.
- [ ] **Step 3: Move the docs in and commit.** Copy `docs/specs/2026-12-17-omp-workspace-design.md` and this plan from `/tmp/rusty-teams-recon` into the clone; `git add docs/specs docs/plans`; `git commit -m "docs: omp workspace design and plan"`.
- [ ] **Step 4: Baseline.** `cargo test -p agents` and `cargo build -p app`. Expected: both pass. If `app` cannot build on this machine (missing system libraries, libwebrtc download), stop and report: Tasks 10–15 need it. Record the exact command and result in the task report.
- [ ] **Step 5: Push the branch** (`git push -u origin omp-workspace`).

### Task 2: omp binary discovery and the safe profile

**Review:** per-task — security (approval default, file handling)

**Domain skills:** engineer.

**Files:**
- Create: `crates/omp/Cargo.toml`, `crates/omp/src/lib.rs`, `crates/omp/src/binary.rs`, `crates/omp/src/profile.rs`
- Test: `crates/omp/tests/profile.rs`, `crates/omp/tests/binary.rs`

**Interfaces:**
- Produces:
  - `pub const MIN_OMP_VERSION: &str`, `pub const SAFE_APPROVAL_MODE: &str`
  - `pub struct OmpBinary { pub path: PathBuf, pub version: Version }`; `pub fn locate(configured: Option<&Path>) -> Result<OmpBinary, BinaryError>` (order: configured path, `PATH`, `~/.local/bin`); `BinaryError::{NotFound, NotExecutable(PathBuf), TooOld{found: String, need: &'static str}, VersionUnreadable}`
  - `pub struct ProfileDir`; `ProfileDir::new(root: impl Into<PathBuf>)`, `agent_dir()`, `sessions_dir()`, `ensure(&self) -> io::Result<()>`, `child_env(&self, parent: impl Iterator<Item = (OsString, OsString)>) -> Vec<(OsString, OsString)>`

- [ ] **Step 1: Find the safe value.** In a throwaway profile run `omp config set tools.approvalMode bogus` (its error lists the enum members) and read `approval-mode.md`; pick the member that asks for `bash` and file edits ("Always ask"/"Ask and remember" family). Record the chosen literal as `SAFE_APPROVAL_MODE` with a comment naming the omp version it was checked on.
- [ ] **Step 2: Failing tests.**
  - `profile::ensure_writes_safe_mode_once`: fresh dir → `config.yml` exists and contains `tools:` with `approvalMode: <SAFE_APPROVAL_MODE>` (or the dotted-key form omp writes; check by loading with `omp config get` when `OMP_BIN` is set); a second `ensure` after the file was edited by hand leaves the edit intact.
  - `profile::child_env_drops_teams_vars`: input has `TEAMS_PAGE_FETCH`, `TEAMS_MCP_TOKEN`, `HOME`, `PATH` → output has no `TEAMS_*`, keeps `HOME` and `PATH`, adds `PI_CODING_AGENT_DIR=<root>/agent`.
  - `binary::missing_binary_is_not_found`, `binary::non_executable_file_is_rejected` (Unix), `binary::older_version_is_too_old` (fake script printing `omp/19.6.0`), `binary::parses_omp_slash_version` (`omp/19.7.1` → `19.7.1`).
- [ ] **Step 3: Run them.** `cargo test -p omp`. Expected: FAIL (crate does not exist / items undefined).
- [ ] **Step 4: Implement** the items above. Run `<binary> --version` with a 5 s timeout. `ensure` creates `agent/` and writes `config.yml` only if absent, mode 0600 on Unix.
- [ ] **Step 5: Run `cargo test -p omp`.** Expected: PASS.
- [ ] **Step 6: Commit** `feat(omp): binary discovery and safe profile`.

### Task 3: Frame decoder with protocol v2 chunks

**Files:**
- Create: `crates/omp/src/frame.rs`
- Test: `crates/omp/tests/frame.rs`

**Interfaces:**
- Produces: `pub const MAX_FRAME_BYTES: usize = 1_048_576; pub const MAX_REASSEMBLED_BYTES: usize = 67_108_864;` `pub struct FrameDecoder`; `FrameDecoder::new() -> Self`; `push_line(&mut self, line: &[u8]) -> Result<Option<serde_json::Value>, FrameError>` (`Ok(None)` for blank lines and non-final chunks); `FrameError::{Json, InvalidUtf8, ChunkInterleaved, ChunkOutOfOrder, ChunkLength, TooLarge, Base64}`.

- [ ] **Step 1: Failing tests** (inputs are JSON lines, chunks use the `rpc_chunk` shape from `rpc.md`):
  - `plain_object_passes_through`, `blank_line_is_none`, `unknown_type_is_returned_untouched`.
  - `three_chunks_reassemble_to_original`: split a 3 KiB response into 3 base64 chunks → third push returns the original value.
  - `interleaved_chunk_id_is_rejected`, `out_of_order_index_is_rejected`, `byte_length_mismatch_is_rejected`, `declared_length_over_cap_is_rejected_before_buffering` (declare 67108865, expect `TooLarge` on the first chunk), `invalid_utf8_after_reassembly_is_rejected`.
  - `decoder_recovers_after_an_error`: after a rejected sequence the next plain frame decodes.
- [ ] **Step 2: Run** `cargo test -p omp frame` → FAIL.
- [ ] **Step 3: Implement** `FrameDecoder` as a two-state machine (idle / assembling) using `base64` (already in the workspace).
- [ ] **Step 4: Run** → PASS. **Step 5: Commit** `feat(omp): rpc frame decoder with v2 chunking`.

### Task 4: RpcClient and the fake omp

**Review:** per-task — concurrency (reader/writer tasks, pending-request table, shutdown)

**Domain skills:** engineer.

**Files:**
- Create: `crates/omp/src/client.rs`, `crates/omp/src/event.rs`, `crates/omp/src/bin/fake_omp.rs` (built only with feature `fake-omp`; replays a script file named by `FAKE_OMP_SCRIPT` and asserts received commands)
- Test: `crates/omp/tests/client.rs`, fixtures `crates/omp/tests/fixtures/*.jsonl` (recorded from a real omp in a throwaway profile; no keys or real paths)

**Interfaces:**
- Consumes: `FrameDecoder`, `ProfileDir::child_env`, `OmpBinary`.
- Produces:
  - `pub struct SpawnConfig { pub binary: PathBuf, pub args: Vec<OsString>, pub env: Vec<(OsString, OsString)>, pub cwd: PathBuf }`
  - `pub struct RpcClient`; `RpcClient::spawn(cfg: SpawnConfig) -> Result<(RpcClient, mpsc::Receiver<Event>), RpcError>` (waits for `ready`, sends `negotiate_protocol` 2); `request(&self, command: &str, params: serde_json::Value) -> Result<serde_json::Value, RpcError>`; `messages(&self) -> Result<Vec<serde_json::Value>, RpcError>` (walks `get_messages_page` with `limit` 100; on `stale_cursor` restarts from the first page, at most 3 times; on `session_busy` returns that error); `prompt(&self, message: &str, behavior: Option<StreamingBehavior>) -> Result<(), RpcError>`; `abort(&self)`; `answer_ui(&self, request_id: &str, answer: UiAnswer) -> Result<(), RpcError>`; `close(self, grace: Duration) -> ExitInfo`
  - `pub enum Event { Agent { kind: String, raw: Value }, PromptResult { id: Option<String>, status: PromptStatus, error: Option<String> }, SessionSettled, UiRequest(UiRequest), UiCancel { target_id: String }, Notice { level: String, message: String }, Exited(ExitInfo), Unknown(Value) }`
  - `pub struct UiRequest { pub id: String, pub method: String, pub title: Option<String>, pub options: Vec<String>, pub approval: bool, pub tool_call_id: Option<String>, pub raw: Value }`; `pub enum UiAnswer { Value(String), Confirmed(bool), Cancelled, Data(serde_json::Map<String, Value>) }`
  - `pub enum RpcError { Spawn(io::Error), NoReady, Command { code: Option<String>, message: String }, Exited(ExitInfo), Frame(FrameError) }`; `pub struct ExitInfo { pub status: Option<i32>, pub stderr_tail: Vec<String> }`

- [ ] **Step 1: Failing tests** (all against the fake omp):
  - `spawn_waits_for_ready_and_negotiates_v2`.
  - `responses_correlate_by_id_out_of_order`: two requests, script answers the second first.
  - `session_busy_code_is_surfaced`: `RpcError::Command { code: Some("session_busy"), .. }`.
  - `child_exit_fails_all_pending_requests`: three pending requests, script exits → each returns `RpcError::Exited` with the stderr tail (Review Focus 2); an `Event::Exited` is delivered once.
  - `prompt_text_with_dash_newline_and_nul_is_a_json_field`: message `"-rf\n\0x"` arrives intact in the script's captured command (Review Focus 3); `prompt` of more than `MAX_FRAME_BYTES` returns an error without writing.
  - `ui_cancel_event_and_late_answer`: after `UiCancel { target_id }`, `answer_ui` for that id returns `Ok` but writes nothing; a second `answer_ui` for the same id writes nothing (Review Focus 5).
  - `unknown_frame_becomes_unknown_event`.
  - `slow_consumer_does_not_block_reader`: 10 000 `message_update` frames with a consumer that sleeps; reader keeps draining and consecutive deltas coalesce (assert the consumer sees fewer events than were sent and the final text is complete).
  - `close_closes_stdin_then_kills_after_grace`.
  - `messages_restarts_on_stale_cursor`: script answers `stale_cursor` once, then a full walk → returns all messages in order.
  - `messages_reports_session_busy`.
- [ ] **Step 2: Run** `cargo test -p omp --features fake-omp client` → FAIL.
- [ ] **Step 3: Implement.** Reader task: line-read stdout → `FrameDecoder` → route (response → pending map; others → bounded `mpsc` with delta coalescing on overflow). Writer task owns stdin. stderr task keeps the last 20 lines. `kill_on_drop(true)`, `CREATE_NO_WINDOW` on Windows. Pending map is a `Mutex<HashMap<String, oneshot::Sender<_>>>`; drained with `Exited` when stdout closes.
- [ ] **Step 4: Run** → PASS (also run it 20× in a loop: `for i in $(seq 20); do cargo test -p omp --features fake-omp client || break; done`; expected: no failure).
- [ ] **Step 5: Commit** `feat(omp): rpc client over a child omp`.

### Task 4A: omp as an agent in the existing Agents section

**Review:** per-task — security (prompt-injected Teams text reaches an agent with tools; approval mode)

**Domain skills:** engineer.

**Files:**
- Modify: `crates/agents/src/profile.rs` (add `OutputFormat::OmpJson`, `AgentProfile::omp_host()`), `crates/agents/src/catalog.rs` (`scan_clis` template for `omp`), `crates/agents/src/action.rs` (`extra_args_for`: omp gets its own flags; `rejects_claude_flags` must list `omp`), `crates/agents/src/parse/mod.rs` (route `OmpJson`), `crates/agents/src/lib.rs` (re-exports if needed). `AgentSettings::default()` is NOT changed: omp is offered by detection, so existing installs and tests are unchanged.
- Create: `crates/agents/src/parse/omp.rs`, `crates/agents/tests/fixtures/omp-json.jsonl`
- Modify (UI, registration only): `crates/app/src/agents/settings_forms.rs` (the output-format dropdown near line 149 gains "omp JSON"), `crates/app-base/locales/en.yml`, `crates/app-base/locales/de.yml`
- Test: `crates/agents/tests/parsers.rs`; unit tests in `action.rs` and `catalog.rs`

**Interfaces:**
- Consumes: existing `OutputParser`, `RunEvent` (`Step`, `Text`, `Final`, `SessionId`, `Failed`, `ApiRetry`), `AgentAction::extra_args_for`, `scan_clis`.
- Produces: `OutputFormat::OmpJson`; `AgentProfile::omp_host() -> AgentProfile` (id `"omp"`, name `"omp"`, command like `omp -p --mode json --session-id {session_id} {prompt}`; verify exact flags and the resume flag against `omp --help` and `omp://cli-reference.md`; `open_session_command` stays empty when no portable terminal launcher exists, as for Codex/Cursor); `parse::omp::parse_line(line: &str) -> Vec<RunEvent>`; `mcp_config_flag` set to omp's way of adding an MCP server for one run if one exists (Step 1), otherwise empty, and the report says the Teams MCP tools are then unavailable to omp runs.

- [ ] **Step 1: Record the real shapes.** With a throwaway `PI_CODING_AGENT_DIR=$(mktemp -d)` (never `~/.omp`) run `omp -p --mode json --session-id <uuid> "reply with the word ok"` against whatever model the isolated profile resolves (a local engine at 127.0.0.1:8080 was observed; if nothing answers, a stub OpenAI-compatible server returning one text message is enough). Save the JSONL as `tests/fixtures/omp-json.jsonl` with real paths and ids replaced by placeholders. Also record one run with a tool call (a `read` of a scratch file) and one failure (bad model or credential). Read `omp -p --help`, `omp --help` and the CLI reference for: the flag that pins the approval mode (`--approval-mode`), the resume flag, and how to pass an MCP server config for one run. Write what you found in the report.
- [ ] **Step 2: Failing tests.** `parsers.rs`: `omp_fixture` (session id, step labels for tool calls, final text, in order), `omp_failure_becomes_failed` (terminal error or aborted event → `RunEvent::Failed` with the provider message), `omp_streaming_deltas_do_not_duplicate_the_final_text` (incremental `message_update` events must not each become `Text`; only completed messages count), `omp_unknown_and_garbage_lines_are_ignored`. `action.rs`: `omp_gets_its_own_default_flags` (answer-this → read-only-plus-MCP approval mode, build-this → workspace-write mode; never `yolo`, never Claude flags), `omp_is_in_rejects_claude_flags`. `catalog.rs`: `omp_template_is_scanned` (a fake `omp` file on a temp PATH yields a `CliHit` with `profile.id == "omp"`).
- [ ] **Step 3: Run** `cargo test -p agents` → FAIL (variants and functions missing).
- [ ] **Step 4: Implement.** Approval: the Teams text in the prompt is untrusted (see `UNTRUSTED_OPEN` in `action.rs`) and omp's default mode is `yolo`, so the omp preset **must** pass an explicit approval mode: Answer = the mode that auto-approves read-only plus MCP tools but fails closed on bash (print mode has no UI, so approval-requiring tools fail closed); Build = the workspace-write mode. Choose the enum members from `omp config set tools.approvalMode bogus` in a throwaway profile and from `omp://approval-mode.md`; MCP tools are declared at the `write` tier. Working dirs stay `ANSWER_WORKING_DIR` / `BUILD_WORKING_DIR` (never `~`).
- [ ] **Step 5: UI.** Add the dropdown entry and the en/de strings; no other UI change (an omp agent then appears in Settings > Agents like the others). Run `cargo test -p agents`, `cargo build -p app`, `cargo run -p app -- --demo` plus `scripts/headless-shot.sh "$(mktemp --suffix=.png)"` showing the agent settings with the new format; note the screenshot path.
- [ ] **Step 6: Real check.** With the owner's omp in a scratch directory and no Teams data: run the preset command by hand once (answer-style) and confirm `parse_line` over its real output yields a `Final`; confirm that a bash tool call is refused under the Answer flags. Report what ran.
- [ ] **Step 7: Commit** `feat(agents): omp as a command agent`.

### Task 5: History index

**Files:**
- Create: `crates/omp/src/history.rs`
- Test: `crates/omp/tests/history.rs`, fixtures `crates/omp/tests/fixtures/sessions/` (real files from a throwaway omp profile: one with a title slot, one legacy header-first, one untitled empty stub, one malformed, one with a cwd containing a space and `é`)

**Interfaces:**
- Produces: `pub struct SessionSummary { pub id: String, pub path: PathBuf, pub cwd: PathBuf, pub title: Option<String>, pub modified: SystemTime, pub parent: Option<String> }`; `pub fn scan_sessions(sessions_dir: &Path) -> Vec<SessionSummary>` (newest first; reads at most the first 4 KiB of each file; never parses transcripts).

- [ ] **Step 1: Failing tests:** `titled_and_legacy_files_are_listed_newest_first`, `untitled_empty_stub_is_skipped`, `malformed_file_is_skipped_not_fatal`, `non_ascii_and_spaced_cwd_round_trips` (Review Focus 4), `missing_dir_is_empty`, `parent_session_is_reported`.
- [ ] **Step 2–4:** run → FAIL; implement (header `cwd`, `id`, `title`, `parentSession` per `session.md`); run → PASS.
- [ ] **Step 5: Commit** `feat(omp): history index`.

### Task 6: OmpHost

**Review:** per-task — concurrency (child lifecycle, limits, parking)

**Domain skills:** engineer.

**Files:**
- Create: `crates/omp/src/host.rs`
- Test: `crates/omp/tests/host.rs` (fake omp)

**Interfaces:**
- Consumes: `RpcClient`, `ProfileDir`, `OmpBinary`, `scan_sessions`.
- Produces:
  - `pub struct HostLimits { pub max_live: usize, pub idle_park: Duration }` (defaults 4, 10 min)
  - `pub struct OmpHost`; `OmpHost::new(binary: OmpBinary, profile: ProfileDir, limits: HostLimits) -> Self`
  - `async fn start_session(&self, cwd: PathBuf, model: Option<ModelRef>) -> Result<SessionHandle, HostError>`; `async fn resume_session(&self, session_id: &str, cwd: &Path, model: Option<ModelRef>) -> Result<SessionHandle, HostError>`; `fn live(&self) -> Vec<LiveSession>`; `async fn shutdown(&self, abort_turns: bool)`
  - `pub struct SessionHandle { pub session_id: String, pub client: Arc<RpcClient> }`; `pub struct LiveSession { pub session_id: String, pub cwd: PathBuf, pub busy: bool, pub last_activity: Instant }`; `pub struct ModelRef { pub provider: String, pub model_id: String }`
  - `pub enum HostError { WorkingDirMissing(PathBuf), InUse, TooManyLive, ModelRestore { saved: String }, Rpc(RpcError) }`

- [ ] **Step 1: Failing tests:** `missing_cwd_fails_before_spawn` (Review Focus 4), `fifth_session_evicts_oldest_settled_child`, `fifth_session_with_all_busy_returns_too_many_live`, `settled_idle_child_is_parked_after_idle_park` (use `tokio::time::pause`), `parked_session_resumes_with_open_session`, `session_held_elsewhere_is_in_use` (fake `omp session lease --json` answers `held`), `shutdown_with_abort_sends_abort_then_closes`, `two_resumes_of_one_session_yield_one_child`, `unrestorable_model_surfaces_a_typed_error_and_retry_with_model_succeeds` (script answers `Could not restore model x/y` → `HostError::ModelRestore { saved: "x/y" }`; a second call with `Some(ModelRef)` passes `provider`/`modelId` to `open_session`).
- [ ] **Step 2–4:** run → FAIL; implement (spawn args `--mode rpc-ui`, `--session-id` for new sessions, `open_session` for resume; one `Mutex`-guarded table; parking driven by `session_settled`); run → PASS.
- [ ] **Step 5: Commit** `feat(omp): host with live-session limits and parking`.

### Task 7: Real-omp integration and the isolation gate

**Domain skills:** engineer.

**Files:**
- Create: `crates/omp/tests/real_omp.rs`, `crates/omp/tests/support/stub_provider.rs` (tiny local OpenAI-compatible server that returns a scripted `bash` tool call)

All tests here are skipped unless `OMP_BIN` is set.

- [ ] **Step 1: Write the tests:**
  - `real_ready_state_and_providers`: spawn with a temp profile → `get_state` and `get_login_providers` succeed.
  - `real_config_round_trip`: `config list --json` has > 600 keys; after `ensure`, `config get tools.approvalMode` equals `SAFE_APPROVAL_MODE`.
  - `approval_blocks_bash_until_answered`: custom provider pointing at the stub; prompt → an `Event::UiRequest` with `approval == true` arrives and a marker file the command would create does **not** exist; after `UiAnswer::Value` (allow) the file exists; with deny it never exists.
  - `isolation_reads_nothing_from_real_home` (Linux, also needs `OMP_ISOLATION=1` and `strace`): run `get_state` with `PI_CODING_AGENT_DIR`, `HOME`, `XDG_*` at empty temp dirs under `strace -f -e trace=openat`; assert no opened path is under the real `$HOME` except omp's own binary and shared libraries.
- [ ] **Step 2: Run** `OMP_BIN=$(which omp) cargo test -p omp --test real_omp` and, for the last test, `OMP_ISOLATION=1`. Expected: PASS. **If the isolation test fails:** retry with `PI_CONFIG_DIR` set; if it still reads the real home, stop and report to the owner (spec section 9). Do not start Task 11 before this passes.
- [ ] **Step 3: Commit** `test(omp): real omp integration and isolation gate`.

### Task 8: ConfigStore

**Files:**
- Create: `crates/omp/src/config.rs`
- Test: `crates/omp/tests/config.rs` (fake `omp` shell stub printing recorded `config list --json` output; one real-omp case behind `OMP_BIN`)

**Interfaces:**
- Produces: `pub struct ConfigStore { .. }`; `ConfigStore::new(binary: OmpBinary, profile: ProfileDir)`; `async fn list(&self) -> Result<Vec<SettingEntry>, ConfigError>`; `async fn get(&self, key: &str) -> Result<SettingEntry, ConfigError>`; `async fn set(&self, key: &str, value: &str) -> Result<SetOutcome, ConfigError>`; `async fn reset(&self, key: &str) -> Result<SettingEntry, ConfigError>`
- `pub struct SettingEntry { pub key: String, pub value: Option<serde_json::Value>, pub ty: SettingType, pub description: String, pub redacted: bool }`; `pub enum SettingType { Boolean, Number, Enum, String, Array, Record }`; `pub struct SetOutcome { pub written: Value, pub overridden_by: Option<String> }`; `ConfigError::{Rejected{message: String, valid_values: Vec<String>}, Spawn(io::Error), Parse}` (`valid_values` parsed from omp's error text when present).

- [ ] **Step 1: Failing tests:** `list_parses_type_and_description`, `credential_entries_have_no_value_and_redacted_true`, `set_rejection_carries_valid_values` (`tools.approvalMode bogus`), `set_reports_override_source` (`overriddenBy: "project"`), `commands_run_with_profile_env` (stub asserts `PI_CODING_AGENT_DIR`), `value_with_quotes_and_newline_is_passed_as_one_argument`.
- [ ] **Step 2–4:** run → FAIL; implement (spawn `omp config … --json` with the child env; never build a shell string); run → PASS.
- [ ] **Step 5: Commit** `feat(omp): config store over the omp config cli`.

### Task 9: View model

**Files:**
- Create: `crates/app-state/src/omp/mod.rs`, `transcript.rs`, `sessions.rs`, `approvals.rs`
- Modify: `crates/app-state/src/lib.rs` (one `pub mod omp;` line)
- Test: `crates/app-state/tests/omp_model.rs`, fixtures reuse Task 4's recorded streams

**Interfaces:**
- Consumes: `omp::Event`, `omp::SessionSummary`, `omp::LiveSession`.
- Produces:
  - `pub struct TranscriptModel`; `fn apply(&mut self, ev: &Event)`; `fn rows(&self) -> &[Row]`; `pub enum Row { User { text: String }, Assistant { text: String, thinking: Option<String>, streaming: bool }, Tool { call_id: String, name: String, summary: String, status: ToolStatus, output: Option<String> }, Todos(Vec<TodoItem>), Notice { level: String, text: String } }`
  - `pub struct ApprovalQueue`; `fn push(&mut self, req: UiRequest)`; `fn cancel(&mut self, target_id: &str)`; `fn answer(&mut self, id: &str) -> Option<UiRequest>` (returns `None` the second time); `fn pending(&self) -> &[UiRequest]`
  - `pub struct SessionListModel`; `fn build(live: &[LiveSession], history: &[SessionSummary], now: SystemTime) -> Self`; `fn groups(&self) -> &[SessionGroup]` (live first, then Today/Yesterday/older); `fn search(&self, query: &str) -> Vec<&SessionEntry>`

- [ ] **Step 1: Failing tests:** `message_update_deltas_build_one_streaming_row_then_finalise_on_message_end`, `tool_execution_events_update_the_same_tool_row`, `thinking_goes_into_the_assistant_row_not_a_new_row`, `todo_updates_replace_the_list`, `approval_cancel_removes_the_card_and_late_answer_returns_none` (Review Focus 5), `session_list_puts_live_first_and_groups_history_by_day`, `search_matches_title_and_cwd_case_insensitively`, `unknown_event_changes_nothing`.
- [ ] **Step 2–4:** run `cargo test -p app-state omp` → FAIL; implement; run → PASS.
- [ ] **Step 5: Commit** `feat(app-state): omp transcript, approval and session models`.

### Task 10: Panel UI (phase 1 deliverable)

**Domain skills:** engineer (process spawning from the UI thread).

**Files:**
- Create: `crates/app/src/omp/mod.rs`, `panel.rs`, `session_list.rs`, `transcript_view.rs`, `composer.rs`, `approval_card.rs`, `setup_card.rs`, `new_session_dialog.rs`, `demo.rs`
- Modify (registration only): `crates/app/src/main.rs` (`mod omp;`), the rail/window file that registers the Agents rail entry (find with `grep -rn "AgentsPanel" crates/app/src`), `crates/app-base/locales/en.yml`, `crates/app-base/locales/de.yml`
- Test: `crates/app/src/layout_guard.rs` cases for the panel at 640×480, 1280×800, 1920×1080; unit tests for `composer` limits

**Interfaces:**
- Consumes: `OmpHost`, `TranscriptModel`, `ApprovalQueue`, `SessionListModel`, `omp::locate`.
- Produces: `pub struct OmpPanel` (GPUI view); `pub enum OmpPanelEvent { OpenSettings }`; `composer::validate(text: &str) -> Result<(), ComposerError>` (`Empty`, `TooLarge { limit: usize }` at `MAX_FRAME_BYTES - 4096`).

- [ ] **Step 1: Failing tests:** `composer::validate` cases (empty, whitespace only, `-rf` accepted, exactly at limit accepted, one byte over refused, text with NUL and newlines accepted); layout-guard cases for the panel in demo mode.
- [ ] **Step 2: Run** `cargo test -p app composer` and `cargo test -p app layout_guard` → FAIL.
- [ ] **Step 3: Implement** the panel per spec 7.2: session list (live ●, idle ○, history by day, search), new-session dialog (working directory required with recent list, model from `get_model_picker`), transcript view (markdown through the existing message renderer; tool and thinking blocks collapsed), composer (send, steer while busy, Stop → `abort`), approval cards (Allow once / Always for session / Deny from the request's `options`), setup card when `locate` fails (Review Focus 1), banner on `Event::Exited` with Restart. All process work runs on the tokio runtime; UI receives events through a channel. `--demo` shows fake sessions with one pending approval. On `HostError::ModelRestore` show the model picker and retry `resume_session` with the chosen model. Quitting with a running turn asks the user; the default answer is `shutdown(abort_turns = true)`.
- [ ] **Step 4: Run** the tests → PASS; `cargo build -p app`; `cargo run -p app -- --demo` and `scripts/headless-shot.sh "$(mktemp --suffix=.png)"` with the panel open; attach the screenshot path in the task report.
- [ ] **Step 5: Manual check against a real omp** (owner's account; no Teams chat content): create a session in a scratch directory with a configured provider, send a prompt, steer, stop, close and reopen from history. Report what ran.
- [ ] **Step 6: Commit** `feat(app): omp panel with sessions, transcript and approvals`.

### Task 11: Login and key storage

**Review:** per-task — security (secrets handling)

**Domain skills:** engineer.

**Files:**
- Create: `crates/omp/src/login.rs`
- Test: `crates/omp/tests/login.rs` (fake omp stub that records stdin and argv)

**Interfaces:**
- Produces: `pub struct SecretString(String)` (no `Debug`/`Display`; `expose(&self) -> &str`; zeroised on drop); `pub async fn login_with_key(binary: &OmpBinary, profile: &ProfileDir, provider: &str, key: SecretString) -> Result<(), LoginError>`; `pub async fn login_oauth(client: &RpcClient, provider_id: &str, open_url: impl Fn(&str)) -> Result<(), LoginError>`; `pub async fn providers(client: &RpcClient) -> Result<Vec<ProviderInfo>, RpcError>`; `pub async fn logout(client: &RpcClient, provider_id: &str, credential_id: i64) -> Result<(), RpcError>`; `LoginError::{Rejected(String), UnsupportedKeyPrompt, Spawn(io::Error)}`.

- [ ] **Step 1: Failing tests:** `key_goes_to_stdin_only` (argv and env of the stub contain no part of the key), `debug_and_error_output_never_contain_the_key`, `rejected_login_reports_stderr_last_line_without_the_key`, `oauth_forwards_open_url_to_the_callback_and_resolves_on_success`, `secret_prompt_over_rpc_is_reported_as_unsupported_key_prompt`.
- [ ] **Step 2–4:** run → FAIL; implement; run → PASS. Resolve the spec 11 unknown: with a real omp (`OMP_BIN`) test that a key-based provider accepts a piped key; if it does not, implement the fallback the spike shows and note it in the task report.
- [ ] **Step 5: Commit** `feat(omp): provider login with stdin key entry`.

### Task 12: Providers and models UI

**Files:**
- Create: `crates/omp/src/models.rs`, `crates/app/src/omp/providers_page.rs`, `crates/app/src/omp/model_picker.rs`
- Test: `crates/omp/tests/models.rs`

**Interfaces:**
- Consumes: `login`, `RpcClient`, `ConfigStore`.
- Produces: `pub async fn model_picker(client: &RpcClient, query: &str, limit: usize) -> Result<Vec<ModelRow>, RpcError>` (wraps `get_model_picker`); `pub async fn set_model(client: &RpcClient, m: &ModelRef, thinking: Option<&str>) -> Result<(), RpcError>`; `pub struct CustomProvider { pub name: String, pub base_url: String, pub api: String, pub models: Vec<String>, pub key_env: Option<String> }`; `pub fn write_custom_provider(profile: &ProfileDir, p: &CustomProvider) -> io::Result<()>` (merges into `models.yml`, preserving other providers).

- [ ] **Step 1: Failing tests:** `picker_rows_parse_roles_thinking_and_current`, `write_custom_provider_preserves_existing_entries`, `write_custom_provider_rejects_api_key_literals` (only `$ENV_NAME` style references are written), `discovered_local_engine_is_listed_with_a_disable_toggle` (UI model: toggling writes `disabledProviders` via `ConfigStore::set`).
- [ ] **Step 2–4:** run → FAIL; implement the backend and the UI pages (provider list with logged-in state, login/logout, custom provider form, model picker with thinking slider and role assignment); run → PASS; layout-guard and a `--demo` screenshot.
- [ ] **Step 5: Commit** `feat(omp): providers and model selection`.

### Task 13: Settings UI

**Files:**
- Create: `crates/app-state/src/omp/settings_model.rs`, `crates/app/src/omp/settings_page.rs`, `crates/app/src/omp/setting_widgets.rs`, `crates/omp/src/enum_table.rs` (bundled per-version enum members; generated from `omp config set <enum> bogus` error text by a script `scripts/gen-omp-enums.sh`)
- Test: `crates/app-state/tests/omp_settings_model.rs`

**Interfaces:**
- Consumes: `ConfigStore`, `SettingEntry`.
- Produces: `pub struct SettingsModel`; `fn build(entries: Vec<SettingEntry>, enums: &EnumTable) -> Self`; `fn tree(&self) -> &[Node]` (dotted-prefix tree); `fn widget_for(&self, key: &str) -> Widget` (`Switch`, `Number`, `Text`, `Enum(Vec<String>)`, `Json`); `fn search(&self, q: &str) -> Vec<&SettingEntry>`; `fn mark_changed(&mut self, key: &str)`; `fn needs_restart(&self) -> bool`; `fn terminal_ui_keys(&self) -> impl Iterator<Item = &SettingEntry>` (the collapsed "Terminal UI (no effect here)" group: `tui.*`, `theme.*`, keybinding-like keys).

- [ ] **Step 1: Failing tests:** `every_listed_key_gets_a_widget` (run over the full recorded 708-key list), `enum_without_table_entry_falls_back_to_text_validated_by_omp`, `credential_keys_are_masked_widgets`, `tui_keys_land_in_the_collapsed_group`, `change_sets_needs_restart_and_reset_clears_the_entry`, `yolo_effective_value_raises_the_banner_flag`.
- [ ] **Step 2–4:** run → FAIL; implement model, curated pages (models, providers, approval and tools, context, retry, memory, MCP) and the generic page; show effective value, layer override and Reset per key; "Restart live sessions" button wired to `OmpHost`; run → PASS; layout-guard; `--demo` screenshot. A `notice` or stderr warning about an invalid `config.yml` shows as a banner on the settings page.
- [ ] **Step 5: Commit** `feat(omp): settings ui for every omp key`.

### Task 14: Teams MCP bridge

**Review:** per-task — security (untrusted chat text into an agent with shell tools)

**Domain skills:** engineer.

Read `crates/agents/src/action.rs` and `crates/mcp/src/policy.rs` first. The existing Agents section already treats Teams text as untrusted data (`<teams_content>` wrapper, fixed scratch working dirs, per-chat access policy, review before send). The bridge reuses that policy and wording unchanged, adds no second policy, and the ADR states how the workspace approval lock relates to Task 4A's pinned approval modes.

**Files:**
- Create: `crates/omp/src/bridge.rs`, `crates/app/src/omp/bridge_settings.rs`
- Test: `crates/omp/tests/bridge.rs`

**Interfaces:**
- Consumes: `ConfigStore`, `ProfileDir`, the app's MCP endpoint and token (read through the existing `mcp` crate accessors; no change to `crates/mcp`).
- Produces: `pub struct Bridge`; `async fn enable(&self, endpoint: McpEndpoint, store: &ConfigStore) -> Result<(), BridgeError>`; `async fn disable(&self, store: &ConfigStore) -> Result<(), BridgeError>`; `async fn reassert(&self, store: &ConfigStore) -> Result<bool, BridgeError>` (returns whether it had to correct the mode); `pub fn is_locked(&self, key: &str) -> bool`.

- [ ] **Step 1: Spike.** Read `mcp-config.md`; find where a profile registers an MCP server (spec 11). Write the finding as a comment at the top of `bridge.rs`.
- [ ] **Step 2: Failing tests:** `enable_stores_previous_mode_sets_asking_mode_and_locks_the_key`, `registration_file_is_mode_0600_and_holds_the_token_only_there` (Unix), `reassert_restores_the_asking_mode_after_an_outside_change`, `disable_removes_registration_and_restores_previous_mode`, `enable_is_off_by_default_after_profile_creation`, `token_never_appears_in_child_env_or_logs`.
- [ ] **Step 3–4:** run → FAIL; implement; run → PASS; UI toggle with an explicit warning text (prompt-injection risk) and the lock shown on the approval-mode setting.
- [ ] **Step 5: Real check** (`OMP_BIN`): with the bridge on, a Teams MCP tool call from omp asks for approval. Report what ran.
- [ ] **Step 6: Commit** `feat(omp): teams mcp bridge with forced approval`.

### Task 15: Depth — subagents, branching, compaction, export

**Files:**
- Create: `crates/app/src/omp/subagents_view.rs`, `crates/app/src/omp/session_actions.rs`; extend `crates/app-state/src/omp/transcript.rs` with subagent rows
- Test: `crates/app-state/tests/omp_subagents.rs`

**Interfaces:**
- Consumes: `RpcClient::request` for `get_subagents`, `get_subagent_messages`, `steer_subagent`, `cancel_subagent`, `fork`, `branch`, `navigate_tree`, `compact`, `handoff`, `export_html`, `set_session_name`; events `subagent_lifecycle`, `subagent_progress`, `subagent_event` (enable with `set_subagent_subscription`).
- Produces: `pub struct SubagentRow { pub id: String, pub status: SubagentStatus, pub task: String, pub tool: Option<String> }`; `TranscriptModel::subagents(&self) -> &[SubagentRow]`.

- [ ] **Step 1: Failing tests:** `subagent_lifecycle_and_progress_build_rows`, `mutating_actions_are_disabled_while_session_busy` (view-model flag from `session_busy`), `fork_result_switches_the_panel_to_the_new_session_id`.
- [ ] **Step 2–4:** run → FAIL; implement subagent panel (list, transcript tail, steer, cancel), fork/branch/tree navigation, compaction and handoff buttons, export, rename; run → PASS; `--demo` screenshot.
- [ ] **Step 5: Commit** `feat(omp): subagents, branching and session actions`.

### Task 16: ADR, docs and final checks

**Files:**
- Create: `docs/decisions/0040-omp-workspace-sidecar.md` (next free number; follow `0000-template.md`: sidecar over reimplementation, own profile, rpc-ui, stdin key entry, bridge forcing approval)
- Modify: `README.md` (one "OMP workspace" feature block under Agents; says omp must be installed, tested on omp 19.7.1), `ROADMAP.md` (Agents table: one row)

- [ ] **Step 1: Write the ADR and doc edits.**
- [ ] **Step 2: Full local check:** `cargo fmt` on touched crates (never `--all`); `cargo test -p omp --features fake-omp`; `cargo test -p app-state omp`; `cargo test -p app layout_guard`; `OMP_BIN=$(which omp) cargo test -p omp --test real_omp` and the isolation run. Expected: all pass; record each command and result.
- [ ] **Step 3: Rebase rehearsal:** `git fetch upstream && git rebase upstream/main` on a scratch branch; expected: no conflicts outside the registration lines listed in Global Constraints. Report conflicts if any.
- [ ] **Step 4: Commit** `docs: omp workspace decision, readme and roadmap`.
