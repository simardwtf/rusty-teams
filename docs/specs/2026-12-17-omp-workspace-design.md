# OMP workspace: a full, independent omp harness inside Rusty Teams

Status: draft for approval, 2026-12-17. Target repo: a personal fork of `danieldaeschle/rusty-teams` (the owner has no maintainer rights upstream, so upstream's `status: accepted` gate, the 5-PR limit and the PR-gate script do not apply). Upstream's GUARDRAILS.md, `--demo` screenshots and ADR notes still apply as house style.

## 1. Intent and why

Microsoft Teams ships a Copilot pane: an AI assistant that lives next to the chats. The owner wants the equivalent for **omp** (Oh My Pi, the coding agent): a panel in the Teams client that is a *complete, independent omp*, not a viewer for sessions started elsewhere.

"Complete and independent" was the owner's wording and means:

- It lists every omp session the panel owns (live now, and history) and lets the user open any of them, like omp Web.
- It has its **own AI provider connections**: its own logins, API keys, models and roles. It never reads or writes the user's terminal omp configuration.
- **Every omp setting is configurable from a UI** in the panel.
- Everything omp does in a terminal works here: prompt, steer, abort, tool approval, fork/branch, compaction, subagents, skills, MCP.

Why a client rather than a terminal: the user already lives in Teams for work chat. An agent next to the chat can later see allowed chats (via the app's existing MCP server) and help with them, the way Copilot does, with the app's existing "agents never send" guarantee kept intact.

## 2. Goals

1. Panel with session list (live and history), transcript view, composer, abort/steer, approval cards.
2. Real omp as the engine: one `omp --mode rpc` child per open session, driven over omp's JSONL protocol. Behaviour matches omp; Teams does not reimplement agent logic.
3. Separate omp **profile** owned by the app: own `agent.db` (credentials), `config.yml`, `models.yml`, sessions, memory, skills.
4. Provider/login UI: OAuth logins, API keys, custom OpenAI-compatible endpoints, model picker, thinking level, model roles.
5. Settings UI covering **all** keys omp reports (708 in omp 19.7.1), with curated pages for the common ones.
6. Optional Teams tools: hand the embedded omp the app's existing MCP server, under the existing policy (review before send, per-chat access).
7. **Lightweight option (added 2026-12-17 at the owner's request):** omp is also available as an agent in the existing Agents section: select a Teams message, run "Answer this" or "Build this" with the user's installed omp via `omp -p --mode json`, with the existing run chips, toasts and proposals. The user chooses per use between this and the full workspace panel. This path uses the user's normal omp profile and pins a non-yolo approval mode.

## 3. Non-goals

- Reimplementing the harness (tools, LSP, subagents, memory, providers) in Rust. Rejected: months of work that would drift from omp.
- Steering or taking over an omp running in the user's terminal. The panel manages only sessions it started (profile isolation makes terminal sessions invisible by design). A read-only import of the default profile's history is a possible later feature, not part of this design.
- Bundling or redistributing omp. omp's licence and redistribution terms were **not verified**; v1 finds omp on the machine and checks its version.
- WSL-hosted omp, collab/relay sharing, voice, dictation, curated pages for the TUI-only settings (`tui.*`, themes, keybindings); they stay reachable on the generic page under a collapsed "Terminal UI (no effect here)" group.
- Upstreaming. The fork is expected to stay a fork; see the rebase rule in section 8.

## 4. Anti-goals (would make this a failure even if it technically works)

- Any write to the user's `~/.omp`, any shared credential store, or any session landing in the terminal omp's history.
- Scope of "the user's terminal omp configuration" = the user's omp agent directory (`~/.omp/agent` and anything `PI_CODING_AGENT_DIR`/`PI_CONFIG_DIR` already points at) and its credentials, sessions and memory. A project's own `<cwd>/.omp/`, `AGENTS.md` and skills are workspace content: children read them as omp normally does (marked as a designer call, see section 10), but the settings UI writes **only** the profile's global layer, never a project file. Production children keep the real `HOME` (git, ssh and tools need it); only the isolation test overrides `HOME`.
- Tools running with auto-approval by default. omp's schema default for `tools.approvalMode` is `yolo` (observed in omp 19.7.1 on an empty profile), so the app **must** write a safe mode into the profile before the first prompt.
- Teams chat content reaching omp, or any model, without the user turning the Teams MCP bridge on (see section 7).
- API keys stored in plaintext by the app, passed on a command line, or logged.
- Invasive edits to upstream files that make rebasing on upstream painful.

## 5. Constraints and verified facts

Verified in this session against omp 19.7.1 and rusty-teams `main` (shallow clone):

| Fact | Evidence |
|---|---|
| A separate profile works via `PI_CODING_AGENT_DIR`; omp created `agent.db`, `models.db`, `cache/`, `sessions/` inside it. | Ran `omp --mode rpc --no-ui` with an empty dir: `ready` frame, `get_state` and `get_login_providers` answered. |
| RPC speaks JSONL over stdio; protocol v2 adds chunking for oversized frames; commands carry an optional `id`. | `rpc.md`; `ready` frame seen. |
| Sessions are `<profile>/agent/sessions/<encoded-cwd>/<timestamp>_<uuid>.jsonl` with a 256-byte title slot then a header. No RPC command lists sessions. | `session.md`, `session-switching-and-recent-listing.md`. |
| `get_messages_page` pages a transcript (default 100, max 256 per page); fails with `session_busy`/`stale_cursor` while streaming. | `rpc.md`. |
| Tool approval arrives as `extension_ui_request` (`method: select`, `approval: true`, `toolCallId`) under `--mode rpc-ui`; under `rpc --no-ui` approval-requiring tools fail closed. | `rpc.md`. |
| Provider logins: RPC `login` supports OAuth (`open_url`, non-secret `input`); secret prompts are refused. `omp login <provider>` reads prompts from stdin and saves to `agent.db`. `agent.db` credentials can be encrypted under the OS keyring. | `rpc.md`, `providers.md`, `omp login --help`. |
| `omp config list --json` returns 708 keys as `{value, type, description}` (277 boolean, 164 number, 123 enum, 77 string, 44 array, 23 record). It does **not** list enum members or group keys into tabs. `omp config set/reset` validate against the schema. | Ran it. |
| omp watches `config.yml` in long-lived RPC processes and reloads after a debounce. | `settings.md`. |
| An *empty* profile can still resolve a model, for example from a local `llama.cpp` server. Cause not determined: likely loopback auto-discovery of local engines, but a leak from `~/.omp` is not ruled out. | `get_state` output. |
| rusty-teams: tokio runtime, GPUI UI, `crates/<job>` layout, a SQLite `store` with a `meta` key table, a `keyring` dependency for Google tokens, an existing MCP server with bearer token and per-chat policy, `agents` panel and settings in `crates/app/src/agents/`, ADRs in `docs/decisions/`. | Read the clone. |

Unverified and carried as risks: omp licence terms; behaviour of `omp login <provider>` for API-key providers when fed from a pipe; how to register an MCP server in a profile; Windows behaviour of every item above; cost of starting an RPC child to resume a session.

## 6. Approaches considered

| | Approach | Verdict |
|---|---|---|
| **1** | Embed the real omp as a sidecar: one `--mode rpc` child per open session, isolated profile, GPUI front end. | **Chosen by the owner.** Full harness on day one, tracks omp upstream. Cost: needs omp installed and a process per live session. |
| 2 | Reimplement the harness natively in Rust. | Rejected: scale and drift. |
| 3 | A Bun helper embedding omp through its SDK. | Rejected: adds a second runtime and gives little over RPC. |
| B | One long-lived RPC child that switches sessions. | Rejected: a switch aborts the running turn, so only one session can be live. |

## 7. Design

### 7.1 Components

New crate `crates/omp` (no GPUI dependency, unit-testable) and a thin UI module `crates/app/src/omp/` (mirrors `crates/app/src/agents/`).

```
Teams app (GPUI)                         crates/omp (tokio)
 ┌─────────────────────┐                  ┌───────────────────────────────┐
 │ OmpPanel            │  OmpEvent  ◄──── │ OmpHost                       │
 │  session list       │  OmpCommand ───► │  SessionHandle × N (live)     │
 │  transcript         │                  │   └ RpcClient ── stdio ── omp │
 │  composer, approvals│                  │  HistoryIndex  (reads files)  │
 │ Provider UI         │                  │  ProfileDir    (paths, env)   │
 │ Settings UI         │                  │  ConfigStore   (omp config *) │
 └─────────────────────┘                  │  Login         (login flows)  │
                                          └───────────────────────────────┘
```

- **`ProfileDir`**: `<app data dir>/omp/<account>/agent/` (follows the app's `--account` isolation and the existing data-folder ADR 0032). Children are spawned with `PI_CODING_AGENT_DIR` set to it. At first creation the app writes `config.yml` with a safe approval mode (see 7.5).
- **`RpcClient`**: one per child. Newline-delimited JSON; negotiates protocol v2 and reassembles `rpc_chunk` frames (validate `chunkId`, `index`, `count`, `byteLength`, cap 64 MiB); correlates responses by `id`; surfaces events (`agent_start`, `message_update`, `message_end`, `tool_execution_*`, `agent_end`, `prompt_result`, `session_settled`, `subagent_*`, `extension_ui_request`, `notice`) as a typed stream. Always keeps reading stdout. Unknown frame types are logged and ignored so a newer omp does not break the panel.
- **`OmpHost`**: owns the children. Spawns `omp --mode rpc-ui` (approval dialogs need the UI mode; `--no-ui` keeps extensions headless) with `kill_on_drop`, `CREATE_NO_WINDOW` on Windows, and process-tree kill on quit. Defaults: at most 4 live children; a child whose session is `session_settled` and idle for 10 minutes is shut down by closing stdin, and re-opened on demand with `open_session`. Both numbers are settings.
- **`HistoryIndex`**: lists sessions by scanning `<profile>/agent/sessions/*/*.jsonl` read-only (mtime, title slot, header `cwd`/`id`/`parentSession`). Does not parse transcripts. Closed sessions are *opened* (a child resumes them) to read the transcript through `get_messages_page`, so the app never depends on the transcript line format.
- **`ConfigStore`**: reads the schema through `omp config list --json`, writes through `omp config set/reset --json` (omp validates and does the locked, merge-safe write; the running child reloads on its own). Never edits `config.yml` directly, except at first-run creation.
- **`Login`**: OAuth via RPC `login` (`open_url` opens the app's preferred external browser, ADR 0010). API keys: the UI collects the key in a masked field and pipes it to `omp login <provider>` on **stdin** of a short-lived process; omp stores it in the profile's `agent.db`. The app never persists the key. Custom providers: edit `models.yml` through a form (name, base URL, API type, model list), key via the same stdin path or an `$ENV_NAME` reference supplied from the OS keyring.

### 7.2 UI

New rail entry "OMP" beside Agents (upstream's `agents` rail stays untouched). Text sketch:

```
┌ OMP ───────────────────────────────────────────────────────────────┐
│ Sessions            │  refactor parser          claude-sonnet · ~/dev│
│ ● refactor parser   │  ───────────────────────────────────────────── │
│ ○ fix flaky test    │  you      split lex() out of parse.rs          │
│ ○ release notes     │  omp      I'll start by reading…               │
│ ─ history ───────── │           ▸ read parse.rs   ▸ edit parse.rs    │
│   yesterday …       │  ┌ Approve? bash: cargo test ──────────────┐   │
│ [+ New] [⚙ Settings]│  │ [Allow once] [Always for session] [Deny]│   │
│                     │  └─────────────────────────────────────────┘   │
│                     │  [ message… ]            [Send ▾ steer] [Stop] │
└────────────────────────────────────────────────────────────────────┘
```

- `●` live (child running, turn active), `○` idle/parked, history grouped by day, search over titles.
- New session asks for a working directory (recent list, as the existing start dialog does) and model (from `get_model_picker`). There is no default directory.
- Transcript renders markdown, tool cards (collapsed by default), thinking blocks (collapsed), todo list, subagent rows (from `subagent_*` events and `get_subagents`).
- Approval cards come from `extension_ui_request` with `approval: true`; `form`, `ask`, `select`, `input`, `confirm` and `editor` requests get native dialogs. A `form` request the panel cannot render is answered `{cancelled: true}` (omp requires an answer).
- Settings: left tree built from the dotted key prefixes of `omp config list --json`; curated pages first (models, providers, approval and tools, context, retry, memory, MCP), a generic page after that renders every key by `type` (switch, number box, text field, JSON editor for array/record). Enum members come from a bundled per-version table and fall back to a text field validated by `omp config set`, whose error lists valid values. Effective value, layer override (project/overlay/runtime) and a Reset button per key. Credential-typed keys are masked. A "Restart live sessions" button appears after any change; v1 does not classify keys as hot-reloaded or startup-only (omp reloads values but does not rerun startup work), so every key shows a "may need a session restart" hint.
- Strings go into `en.yml` and `de.yml` (the two languages the upstream guard requires); other locales fall back to English as upstream already does.

### 7.3 Data flow of one turn

1. User sends text: `prompt` (or `steer`/`follow_up` with `streamingBehavior` while a turn runs).
2. Events stream into `OmpEvent`s; the panel patches the live message from `message_update` deltas.
3. `prompt_result` ends the turn's UI state; `session_settled` allows parking the child.
4. `Stop` sends `abort`; Esc-like "take my queued input back" uses `abort_and_restore_queue`.
5. Child exit or a `notice` of level error surfaces as a banner with the stderr tail and a Restart button; the session on disk is untouched.

### 7.4 Concurrency rules

- Never two children on one session. The panel tracks owned session ids and asks omp (`omp session lease --json -- <id>...`) before opening a history item; a held lease shows "in use".
- Commands that mutate a session (`fork`, `branch`, `navigate_tree`, `compact`, `new_session`, `open_session`) are disabled in the UI while `session_busy`.
- `get_messages_page` walks are retried from page 0 on `stale_cursor`.
- Frame backpressure: the reader task never blocks on the UI; events go through a bounded channel and coalesce consecutive deltas on overflow.

### 7.5 Security

- **Approval mode.** The profile's `config.yml` is created with `tools.approvalMode` set to the asking mode (exact enum value chosen from omp's schema at build time; the builder must confirm that value prompts for `bash` and for edits). The settings UI shows a red "tools run without asking" banner if the effective mode is `yolo` or if `--auto-approve`-equivalent settings are on. The panel does not offer a "yolo" shortcut.
- **Secrets.** Keys flow UI → stdin of `omp login` → omp's store (encrypted when the OS keyring is available). Not in argv, env, logs or the app's SQLite. If the keyring is unavailable omp's own plaintext fallback applies; the UI says so.
- **Child environment.** Inherit the user's environment except `TEAMS_*` and the Teams MCP token; set `PI_CODING_AGENT_DIR`; set `PI_NO_TITLE`-style flags only as omp sets them in RPC mode.
- **Teams MCP bridge (off by default).** Enabling it writes the app's MCP endpoint and bearer token into the profile's MCP config (file mode 0600) and **forces** the approval mode to asking while on. Reason: chat text is untrusted input, and an agent with shell tools plus chat access is a prompt-injection path (a colleague's message instructing the agent). The existing policy (per-chat access, review before send) still governs what the MCP tools can read and propose; agents never send. State machine: enabling stores the previous `tools.approvalMode`, sets the asking mode, locks that key in the settings UI, and after every config reload reads it back with `omp config get` and re-asserts it if changed (including by `omp config set` from elsewhere). Disabling removes the MCP registration and restores the stored value. The forced mode already makes each MCP tool call ask, because omp declares MCP server tools at the `write` tier. v1 reuses the app's single existing bearer token (no change to upstream `crates/mcp`); distinguishing the embedded omp from other agents in audit is deferred and listed in section 11.
- **Rendering untrusted output.** Transcript markdown goes through the app's existing message renderer; links open via the external-browser path; no remote images load automatically.
- **Local engine discovery.** Because an empty profile can resolve a loopback model, the provider UI lists discovered local engines explicitly and offers `disabledProviders` per provider. The isolation test in section 9 decides whether this is only discovery or a leak.

### 7.6 Failure behaviour

| Event | Behaviour |
|---|---|
| omp not found / too old (no `ready` frame advertising v2, or below a minimum version constant) | Panel shows setup card with the path setting and install hint; nothing else spawns. |
| Child crashes | Session marked stopped; banner with stderr tail; Restart re-opens it with `open_session`. |
| `Could not restore model …` on resume | Show the notice and the model picker; retry with explicit `provider`/`modelId`. |
| `config.yml` invalid after a UI write | omp keeps last good values and logs; the settings page shows the warning from `notice`/stderr. |
| App quits during a turn | Ask; default is `abort` then close stdin so omp flushes the session. |

## 8. Delivery

Fork `danieldaeschle/rusty-teams` to the owner's account (`gh repo fork --clone=false`, then clone); branch `omp-workspace`; keep `upstream` as a remote. **Rebase rule:** all new code lives in `crates/omp`, `crates/app/src/omp/`, new locale keys and an ADR; upstream files are edited only for registration (rail entry, `mod` line, locale files, settings route). No refactors of upstream code.

Phases, each ending in something runnable and committed:

0. **Agents section (Task 4A).** `OutputFormat::OmpJson`, an `omp_host` profile, detection in `scan_clis`, output parser and settings-form entry. Runs in parallel with phase 1 (different crates).
1. **Host and transcript.** `crates/omp` (profile, binary discovery and version check, `RpcClient` with v2 chunking, `OmpHost`, `HistoryIndex`); panel with session list, new/open, transcript, composer, abort/steer, approval cards, safe-mode profile creation. `--demo` data.
2. **Providers and models.** `Login` (OAuth + stdin API key), custom provider form, model picker and thinking level, roles.
3. **Settings UI.** Schema-driven generic page, curated pages, per-key layer info, reset.
4. **Teams bridge.** MCP registration with forced approval mode, enable/disable UI, ADR.
5. **Depth.** Subagent view and steering, fork/branch/tree navigation, compaction and handoff controls, session export.

## 9. Verification strategy

- `crates/omp` tests need no omp: a **scripted fake omp** (a small binary or test harness that replays recorded JSONL and checks received commands) covers framing, v2 chunk reassembly (including interleaved/short/oversized chunks → reject), id correlation, `session_busy`/`stale_cursor` retry, backpressure, crash handling, deadlines.
- Recorded fixtures come from a real omp run in a throwaway profile; no keys, no real paths, no Teams data.
- One integration test, skipped unless `OMP_BIN` is set: start real omp in a temp profile, `get_state`, `get_login_providers`, create a session with no model, `config list --json`, `config set` round trip.
- **Isolation test (must pass before phase 2):** with `PI_CODING_AGENT_DIR`, `HOME` and `XDG_*` pointing at empty temp dirs, run the integration test under `strace -f -e trace=openat` (Linux) and assert nothing under the real home is opened except omp's own binary and system libraries. Settles the "empty profile found a model" question. If it fails: first try relocating omp's config root with `PI_CONFIG_DIR`; if that does not remove the read, stop at the end of phase 1 and report to the owner. No upstream omp patch and no documented-leak acceptance without the owner's decision.
- Approval test: with the safe mode written, a `bash` tool call produces an `extension_ui_request` with `approval: true`, and no command runs before the answer (integration, needs a scripted model or a stub provider).
- UI: `cargo test -p app layout_guard` plus `scripts/headless-shot.sh` screenshots of the panel in `--demo`, as upstream requires; Windows-only code is built on Windows or called out.
- Per upstream's AGENTS.md: `cargo fmt` (never `--all`), `cargo test -p <package> <module>` for changed modules.

## 10. Calls made by the designer (not agreed in conversation)

1. Profile per Teams account under the app data folder, via `PI_CODING_AGENT_DIR`.
2. `rpc-ui` rather than `rpc --no-ui`, so approvals can be shown.
3. API keys through `omp login` on stdin rather than env injection; env-from-keyring only for custom providers.
4. Session history is a read-only file scan for the list, RPC for transcripts.
5. At most 4 live children, 10-minute idle parking.
6. Teams MCP bridge off by default and forces asking approval while on.
7. Settings via `omp config` CLI, never direct YAML edits; enum members from a bundled table with fallback.
8. English and German strings only.
9. v1 does not bundle omp; minimum-version check at startup.
10. Phase order as in section 8.
11. Project-level `.omp/`, `AGENTS.md` and skills in a session's working directory are read normally; the UI never writes them.
12. Platforms: v1 is verified on Linux; macOS shares the unix code path and is best-effort; Windows code must compile and is reviewed but is not claimed working until built and run on Windows (process-tree kill, path encoding and lease command are the known gaps).
13. Bridge approval lock and restore as in section 7.5.
14. Generic settings page shows all keys with restart hint; `tui.*` collapsed.
15. If the isolation test fails, escalate to the owner.
16. Task 4A lives in upstream `crates/agents` and a few registration lines in `crates/app`; this is the only place the plan edits existing agent code, and it is additive (omp is detected, not added to the defaults).

## 11. Left to the builder

- The exact safe `tools.approvalMode` value and a check that it prompts for `bash`/edit.
- Whether `omp login <provider>` accepts a piped API key for each key-based provider; fall back to the RPC `login` path or a profile-scoped credential writer if not.
- How to register the MCP server in a profile (`mcp-config.md`).
- Start-up cost of resuming a session through a child; if it is multiple seconds, add a skeleton transcript from the title slot while loading.
- The bundled enum table: generated from omp's schema or its docs per omp version.
- Minimum omp version and where "find omp" looks (PATH, `~/.local/bin`, a setting).
- Windows specifics: process-tree kill, path encoding of session directories, lease command.
- Licence check before any decision to bundle omp.
- Audit distinction for the embedded omp (a second bearer token or an agent label) if the owner wants to tell it apart from external agents later.
