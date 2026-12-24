# Phone Rail (VoIP.ms) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A Phone rail in the Rusty Teams client: SMS conversations through the VoIP.ms REST API (send, receive by polling, local history) and calls through an installed baresip that the app supervises (SIP over TLS, mandatory SRTP), behind a provider interface.

**Architecture:** Four new crates. `phone-core` (types, number normalisation, emergency block, SMS rules, provider traits, secret scrubbing; no network, no GPUI), `phone-store` (own SQLite file `<local data dir>/phone/phone.db`, own migrations), `phone-voipms` (REST client implementing `SmsProvider`), `phone-sip` (baresip detection, private profile, netstring `ctrl_tcp` codec, supervisor). App-wide singletons in `crates/app-state/src/phone/` (credentials, sync service, view models); views in `crates/app/src/phone/` and a settings page.

**Tech Stack:** Rust 2024, tokio (workspace features), rusqlite 0.37 (bundled, as `store`), reqwest 0.13 (`rustls`, `form`, `json`, as `chatsvc`), keyring 3 (as `app-state`), serde_json, chrono, GPUI (vendored); baresip as an external binary (distro package, 1.1.0).

**Spec:** `docs/specs/2026-12-17-phone-voipms-design.md` (read it first; section numbers below refer to it).

## Global Constraints

- Branch `phone-voipms` created from `main` of the fork (`simardwtf/rusty-teams`) in its own worktree; remote `upstream` = `danieldaeschle/rusty-teams`. Independent of the `omp-workspace` branch: nothing from `crates/omp` is reused (e.g. its `SecretString`).
- New code only in `crates/phone-core`, `crates/phone-store`, `crates/phone-voipms`, `crates/phone-sip`, `crates/app-state/src/phone/`, `crates/app/src/phone/`, `crates/app/src/settings/phone.rs`, locale keys under `phone.`, one ADR. Upstream files are edited for registration only. `crates/store` is never touched.
- **Shared files** (also edited by other projects): `crates/app/src/views/sidebar.rs`, `crates/app/src/views/shell.rs`, `crates/app-base/locales/en.yml`, `crates/app-base/locales/de.yml`, `crates/app-state/src/lib.rs`, `crates/app/src/settings/{mod.rs,nav.rs}`, root `Cargo.toml` (`members`), the callers of `notify::rules::in_call`. **Rebase rule:** keep each edit to added lines in one contiguous block (new enum variant, new match arms, new `mod` line, new keys appended at the end of the locale files); on conflict keep both sides, never reorder or reformat upstream lines; run `cargo build -p app` after every rebase.
- Secrets (API password, SIP password) live only in the OS keyring: service `rusty-teams.phone`, entries `<account_id>.api` and `<account_id>.sip.<username>`, behind `store::keyring_lock` / `store::try_keyring_lock` exactly like `crates/app-state/src/caldav_credentials.rs`. Never in argv, env, logs, error strings, `phone.db`, fixtures or screenshots. The only file that may hold the SIP password is baresip's 0600 `accounts` file, and only until registration (Task 13).
- No real account data anywhere in code, fixtures, logs or screenshots: numbers from the fictional range `+1 438 555 0100`–`0199`, user `owner@example.com`, addresses from `192.0.2.0/24`. UI checks use `--demo`.
- **Real-account checks need the owner's explicit yes in the conversation, recorded in the task report, every time.** Only the account holder's own numbers; read-only methods first; test messages deleted afterwards. Without the yes the step is skipped and reported as skipped.
- Nothing is sent automatically twice: no automatic resend of an SMS in state `Unknown`, ever.
- Emergency numbers are refused before any dial reaches baresip; incoming calls are not affected.
- baresip is detected, never bundled; it runs only with `-f <private profile>`; `ctrl_tcp` listens on `127.0.0.1` only. Child env: inherit minus `TEAMS_*`.
- Constants: `SMS_MAX_CHARS` and `SMS_DAILY_LIMIT` from Task 2, `MIN_BARESIP_VERSION` from Task 3, `NETSTRING_MAX_BYTES = 65_536`, `POLL_FOCUSED = 30 s`, `POLL_BACKGROUND = 120 s`, `BACKOFF_MAX = 15 min`, `OVERLAP = 1 h`, `MAX_RANGE_DAYS = 92`, `BACKFILL_DAYS = 30` (setting, ≤ 90).
- Strings: `en.yml` and `de.yml` only. Format with `cargo fmt -p <crate>` (never `--all`). Test with `cargo test -p <package> <filter>`.
- v1 verified on Linux; macOS best-effort; Windows code must compile and is not claimed working until built and run there.

## Review Focus

1. Ambiguous sends: a timeout after the request left, a crash while `Sending`, or a double click on Send never produces a second `sendSMS`; the row shows "not confirmed" and is reconciled by polling. (Tasks 8, 10)
2. Emergency numbers in any form (`9-1-1`, `+1 911`, `1911`, `*67911`, `tel:911`, `sip:911@host;transport=tls`, full-width digits, `+44 999`) are refused in the dial pad, by `Dialable::new` and again in the dial encoder; nothing is written to baresip. (Tasks 4, 13, 15)
3. Secrets absent from argv, env, logs, error and banner text, diagnostics bundles, `phone.db`, the baresip stdout tail, and (after registration) the `accounts` file; GET URLs carrying `api_password` are never logged. (Tasks 6, 7, 13)
4. Control channel: loopback only; oversize, garbage or split netstrings never panic and close the connection; baresip death fails every pending command, ends calls with a notice, restarts with backoff; `~/.baresip` is never read. (Tasks 12, 13)
5. Polling: `ip_not_enabled` and `invalid_credentials` pause the loop with one banner (no retry storm); windows never exceed 92 days and overlap by 1 h; duplicates never insert twice; two polls never run at once. (Task 8)

---

### Task 1: Worktree, branch and green baseline

**Domain skills:** engineer. **Files:** the two docs only.

- [ ] **Step 1: Worktree.** In the main checkout: `git fetch origin upstream`, `git worktree add -b phone-voipms ../rusty-teams-phone origin/main`. Expected: `git -C ../rusty-teams-phone branch --show-current` prints `phone-voipms`.
- [ ] **Step 2: Docs in.** Copy the spec and this plan into the worktree; `git add docs/specs/2026-12-17-phone-voipms-design.md docs/plans/2026-12-17-phone-voipms.md`; commit `docs: phone rail design and plan`.
- [ ] **Step 3: Baseline.** `cargo test -p store keyring` and `cargo build -p app`. Expected: both pass; if `app` does not build, stop and report (Tasks 10, 15–17 need it). Record commands and results.
- [ ] **Step 4: Push** `git push -u origin phone-voipms`.

### Task 2: Spike — VoIP.ms API facts and read-only capability probe

**Domain skills:** engineer. **Files:** Create `docs/specs/2026-12-17-phone-voipms-spike-notes.md` (section "VoIP.ms"), `crates/phone-voipms/tests/fixtures/` will receive the redacted responses in Task 6 (keep them in the notes until then).

This is the project's first deliverable: a report of what the account allows. **Stop condition:** if the account cannot list its DIDs with SMS status, cannot `sendSMS`/`getSMS` through the REST API, or the allowlist does not accept a DDNS hostname, stop and report to the owner before Task 4.

- [ ] **Step 1: Documentation.** Read VoIP.ms's API reference (portal: Main Menu → SOAP and REST/JSON API, and `https://voip.ms/m/apidocs.php`; if it needs a login, someone with an account exports the page). For `getIP`, `getDIDsInfo`, `getSMS`, `sendSMS`, `deleteSMS`, `getServersInfo`, `getSubAccounts`, `getCDR`, `getMMS`, `sendMMS` record: parameters, response fields, status strings (`success`, `no_sms`, `ip_not_enabled`, `invalid_credentials`, others), date format and time zone of `from`/`to` and of returned `date`, the `type` values for received/sent, the SMS-enabled flag in `getDIDsInfo`, number formats (10-digit vs E.164), international SMS, whether over-160 text is split, rejected or truncated, the daily limit, any rate limit, and whether POST is accepted. Write each as a row "fact — source (doc URL or observed)".
- [ ] **Step 2: Consent.** Ask the account holder: "May I run `getIP` and `getDIDsInfo` (read-only) against your VoIP.ms account now? You type the API password; it is not stored." Record the answer. No yes → skip Steps 3–4, mark the related facts "doc only".
- [ ] **Step 3: Read-only calls, account holder at the keyboard.** The account holder runs, for each method, `read -rs P; printf %s "$P" | curl -sS --fail-with-body https://voip.ms/api/v1/rest.php --data-urlencode api_username=<email> --data-urlencode api_password@- --data-urlencode method=getIP; unset P` (POST form), then the same with `--get` (GET) — the password never appears in argv or history. Repeat with `method=getDIDsInfo`. Then once from an address that is not on the allowlist (phone hotspot) for `getDIDsInfo` to observe the `ip_not_enabled` body. Record status, field names and shapes; replace numbers, emails and IPs with the fictional values from Global Constraints.
- [ ] **Step 4: DDNS.** Record whether the allowlist accepts a hostname; note the observed re-resolve delay if the address changed during the spike (else "not observed").
- [ ] **Step 5: Constants.** Fix `SMS_MAX_CHARS` (160 unless Step 1 shows otherwise), `SMS_DAILY_LIMIT` (100 unless the account shows otherwise), the time zone rule for date parameters, and GET vs POST. Commit `docs(phone): voip.ms spike notes`.

### Task 3: Spike — baresip 1.1.0 control channel and SRTP over TLS

**Domain skills:** engineer. **Files:** Modify `docs/specs/2026-12-17-phone-voipms-spike-notes.md` (section "baresip"); record transcripts for Task 12 fixtures.

No real credentials and no VoIP.ms registration in this task. Every run uses `P=$(mktemp -d)` as the profile; `~/.baresip` is never created or read.

- [ ] **Step 1: Install and version.** With the owner's yes, install the distro package (for example `sudo apt install baresip`); `baresip -h` and `dpkg -s baresip | grep Version`. List modules shipped (`dpkg -L baresip | grep '\.so$'`): `ctrl_tcp`, `ctrl_dbus`, `stdio`, `srtp`, `account`, audio modules.
- [ ] **Step 2: Minimal private profile.** Write `$P/config` with explicit `module` lines only (`ctrl_tcp.so`, `account.so`, `srtp.so`, `g711.so`, `opus.so` and the distro's default audio module; no `stdio`, no `menu` hotkeys, no ICE), `ctrl_tcp_listen 127.0.0.1:0` and an empty `$P/accounts`; run `baresip -f $P` under `strace -f -e trace=openat` and record every file it opens or creates in `$P` and whether anything under `$HOME/.baresip` is touched. Record whether port `0` is accepted and how the bound port is reported (stdout line text); if not, record the error for a fixed port.
- [ ] **Step 3: Commands and events.** Over the control port send netstrings (`printf '27:{"command":"help","token":"1"},' | nc 127.0.0.1 <port>`) and record: framing, response shape (`response`, `ok`, `data`, `token`), the exact names for dial, accept/answer, hangup, hold, resume, mute, send DTMF, `uanew`/`uadel`, `reginfo`, `quit`, and the event JSON (`class`, `type`, `param`, call id field) for register OK/fail, incoming, ringing, established, closed (with reason), DTMF. Also check whether 1.1.0 has a non-TCP control module usable from the app (`ctrl_dbus`, unix socket); record but do not switch.
- [ ] **Step 4: TLS + SRTP without credentials.** Two throwaway profiles A and B on loopback, B listening on TLS with a self-signed certificate (`openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj /CN=localhost`), A dialling `sip:b@127.0.0.1:<port>;transport=tls` with `mediaenc=srtp-mand`: record whether the call establishes, whether a call without SRTP is refused, and whether A verifies B's certificate (a self-signed B must fail unless `sip_cafile` trusts it; record the config key that controls verification).
- [ ] **Step 5: Password handling.** Determine: does `uanew <account line with auth_pass>` over the control channel work (password then never written to disk)? Does baresip print the account line or password to stdout/stderr at default log level? Does it re-read `accounts` on re-register or network change? Record each answer.
- [ ] **Step 6: Decision.** If 1.1.0 lacks JSON events over `ctrl_tcp`, or `srtp-mand` over TLS does not work, set `MIN_BARESIP_VERSION` to the lowest version whose changelog fixes it, write the install hint (backport, Flatpak or source) and **stop the call phase and report to the owner**; SMS tasks continue. Otherwise `MIN_BARESIP_VERSION = "1.1.0"`. Commit `docs(phone): baresip spike notes`.

### Task 4: phone-core — types, numbers, emergency block, SMS rules

**Review:** per-task — safety (emergency block)

**Files:**
- Create: `crates/phone-core/Cargo.toml`, `src/lib.rs`, `src/number.rs`, `src/emergency.rs`, `src/sms_rules.rs`, `src/provider.rs`, `src/secret.rs`; Modify: root `Cargo.toml` (`members`)
- Test: `crates/phone-core/tests/number.rs`, `tests/emergency.rs`, `tests/sms_rules.rs`, `tests/secret.rs`

**Interfaces:**
- Produces:
  - `pub struct PhoneNumber(String)` (E.164, `+` and 8–15 ASCII digits); `PhoneNumber::parse(input: &str, default_country: CountryCode) -> Result<Self, NumberError>`; `as_e164(&self) -> &str`; `national(&self) -> &str`; `NumberError::{Empty, InvalidChar, TooShort, TooLong}`
  - `pub fn normalise_dial_digits(input: &str) -> Result<String, NumberError>`: strips `tel:`, `sip:`/`sips:` scheme plus `@host` and `;params`, spaces, `-`, `.`, `(`, `)`, caller-ID prefixes `*67`/`*82`; accepts only ASCII digits and one leading `+` (full-width and other Unicode digits → `InvalidChar`)
  - `pub const EMERGENCY_NUMBERS: &[&str] = &["911", "933", "988", "112", "999", "000", "110", "119", "118", "100", "101", "102", "108", "15", "17", "18"];` `pub fn is_emergency(input: &str) -> bool` (true when the normalised digits equal an entry, or end with an entry and the prefix before it is 1–3 digits, i.e. a country code; when normalisation fails, the same match runs on the input's digits alone, with full-width digits U+FF10–U+FF19 folded to ASCII and every other character dropped, so malformed spellings fail closed; non-ASCII digits never reach `Dialable` because normalisation rejects them)
  - `pub struct Dialable(PhoneNumber)`; `Dialable::new(input: &str, default_country: CountryCode) -> Result<Self, DialError>`; `DialError::{Emergency, Number(NumberError)}`
  - `pub struct SmsRules { pub max_chars: usize, pub daily_limit: u32 }`; `fn check(&self, text: &str) -> Result<(), SmsTextError>` (`Empty`, `TooLong { len, max }`; length counted in `char`s unless Task 2 recorded another unit); `fn usage(&self, sent_last_24h: u32) -> DailyUsage` (`Ok`, `Warn` at ≥ 80 %, `Exhausted`)
  - `trait SmsProvider` and `trait SipProvider`, `SendOutcome::{Sent { provider_id }, Rejected { reason }, Unknown}`, `ProviderError::{NotAllowedIp { seen_ip: Option<String> }, BadCredentials, RateLimited, Unavailable, Rejected(String), Malformed}`, `AccessReport`, `ProviderNumber`, `OutgoingSms`, `FetchQuery { from, to, did: Option<PhoneNumber> }`, `ProviderSms { provider_id, direction, own, peer, body, at }`, `SipRegistration { host, port, transport: Transport::Tls, srtp_mandatory: true, username }` — methods return `Pin<Box<dyn Future<Output = Result<_, ProviderError>> + Send + '_>>` so `Arc<dyn SmsProvider>` works (Task 8); shapes as spec 7.1
  - `pub struct Secret(String)` (no `Debug`/`Display`/`Clone`/`Serialize`; `expose(&self) -> &str`; overwritten on drop); `pub struct Scrubber`; `fn add(&mut self, secret: &Secret)`; `fn scrub(&self, text: &str) -> String` (replaces each secret value, and any `api_password=…` up to `&`/whitespace, with `***`)

- [ ] **Step 1: Failing tests.**
  - `emergency.rs` (one table, each row `(input, expected)`): blocked `911`, `9-1-1`, `9 1 1`, `+1 911`, `1911`, `+1-911`, `*67911`, `*82 911`, `tel:911`, `tel:+1911`, `sip:911@london1.voip.ms`, `sips:911@h;transport=tls`, `(911)`, `112`, `+44 999`, `+33 112`, `+61 000`, `933`, `988`, `９１１` (full-width), `911\u{200b}` (zero-width); allowed `+1 438 555 0199`, `4385550142`, `+1 911 555 0100` (a full number that merely contains 911), `19110`; `Dialable::new` returns `DialError::Emergency` for every blocked row.
  - `number.rs`: `4385550199` with CA/US default → `+14385550199`; `+44 20 7946 0000` kept; letters → `InvalidChar`; 16 digits → `TooLong`.
  - `sms_rules.rs`: empty, exactly `max_chars` accepted, one over refused, emoji counted by the recorded unit, usage at 79/80/100 of 100.
  - `secret.rs`: `Scrubber` on `"…api_password=hunter2&method=getSMS…"`, on a stdout line containing the SIP password, and that unrelated text is unchanged.
- [ ] **Step 2: Run** `cargo test -p phone-core` → FAIL (crate missing).
- [ ] **Step 3: Implement** the items above; `Dialable` has no public constructor other than `new`.
- [ ] **Step 4: Run** → PASS. **Step 5: Commit** `feat(phone-core): numbers, emergency block, sms rules, provider traits`.

### Task 5: phone-store — own database and migrations

**Review:** per-task — persisted format (schema, migrations)

**Files:**
- Create: `crates/phone-store/Cargo.toml`, `src/lib.rs`, `src/migrations.rs`, `src/migrations/0001_initial.sql`, `src/messages.rs`, `src/conversations.rs`, `src/calls.rs`, `src/settings.rs`
- Test: `crates/phone-store/tests/store.rs`

**Interfaces:**
- Consumes: `phone_core::{PhoneNumber, ProviderSms}`.
- Produces:
  - `pub struct PhoneStore`; `PhoneStore::open(path: &Path) -> Result<Self>` (creates parent dir 0700 on Unix, file 0600, WAL, runs migrations in one transaction per migration, `user_version` = count, the same `Migration { script, after }` pattern as `crates/store/src/migrations.rs`); `open_in_memory()`
  - Schema 0001 = spec 7.5 tables plus `phone_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)`; `phone_messages.status TEXT NOT NULL CHECK (status IN ('queued','sending','sent','rejected','unknown','received'))`, `reject_reason TEXT`, `provider_id TEXT UNIQUE`; `phone_conversations UNIQUE(account_id, own_e164, peer_e164)`; indexes on `(conversation_id, created_at)`
  - Messages: `insert_outgoing(conv, body) -> MessageId` (status `queued`); `claim_for_send(id) -> bool` (`UPDATE … SET status='sending' WHERE id=? AND status IN ('queued')`, true only for the caller that changed the row); `mark_sent(id, provider_id)`, `mark_rejected(id, reason)`, `mark_unknown(id)`; `sending_to_unknown_on_start() -> usize`; `upsert_provider(sms: &ProviderSms) -> Upsert::{Inserted, Duplicate}`; `unknown_candidates() -> Vec<OutgoingRow>`; `reconcile(id, provider_id)`; `sent_since(t) -> u32`
  - Conversations: `list(account) -> Vec<ConversationRow>` (newest first, unread, alias), `mark_read(conv)`, `set_alias(peer, name)`
  - Calls: `insert_call(..)`, `finish_call(id, duration_s, result)`, `recent_calls(limit)`; Settings: `get(key) -> Option<String>`, `set(key, value)`; `last_seen(account) / set_last_seen(account, t)` via settings

- [ ] **Step 1: Failing tests:** `fresh_db_reaches_latest_version_and_reopen_is_noop`; `file_and_dir_modes_are_private` (Unix); `failed_migration_rolls_back_and_keeps_version` (inject a broken second script through a test-only list); `claim_for_send_succeeds_once_under_two_threads`; `duplicate_provider_id_is_reported_not_inserted`; `sending_rows_become_unknown_on_start`; `received_message_bumps_unread_and_mark_read_clears`; `status_check_rejects_unknown_values`; `no_column_named_password_exists` (scan `sqlite_master`).
- [ ] **Step 2: Run** `cargo test -p phone-store` → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(phone-store): phone database with migrations`.

### Task 6: phone-voipms — REST client and stub server

**Files:**
- Create: `crates/phone-voipms/Cargo.toml`, `src/lib.rs`, `src/client.rs`, `src/wire.rs`, `src/errors.rs`; `tests/support/stub.rs` (tokio `TcpListener` HTTP/1.1 stub: scripted method → status/body, records requests), `tests/fixtures/*.json` (Task 2 responses, redacted)
- Test: `crates/phone-voipms/tests/client.rs`

**Interfaces:**
- Consumes: `phone_core` traits and types, `Secret`, `Scrubber`.
- Produces: `pub struct VoipMsClient`; `VoipMsClient::new(base_url: Url, user: String, password: Secret, timeouts: Timeouts) -> Self` (`Timeouts { connect: 10 s, total: 30 s }`); `impl SmsProvider`; `pub async fn get_ip(&self) -> Result<String, ProviderError>`; `pub async fn servers(&self) -> Result<Vec<SipServer>, ProviderError>`; `impl SipProvider`. Requests use POST form bodies if Task 2 confirmed POST, else GET with the query never logged and every `reqwest::Error` rebuilt from its kind without the URL.

- [ ] **Step 1: Failing tests** (stub server, fixtures): `status_map` table — `success` → Ok, `no_sms` → empty `Vec`, `ip_not_enabled` → `NotAllowedIp` with `seen_ip` from a follow-up `getIP`, `invalid_credentials` → `BadCredentials`, HTTP 429 or the recorded limit status → `RateLimited`, 5xx and connect refused → `Unavailable`, unknown status `x` → `Rejected("x")`, non-JSON → `Malformed`; `send_timeout_after_body_written_is_unknown` (stub reads the request then stalls past `total`) and `connect_failure_before_send_is_unavailable_not_unknown`; `fetch_splits_ranges_over_92_days`; `dates_use_the_recorded_time_zone`; `numbers_round_trip_between_e164_and_wire_format`; `password_never_in_error_text_or_debug` (force each error, assert the password is absent from `to_string()` and `{:?}`); `password_is_in_body_not_url` (if POST).
- [ ] **Step 2: Run** `cargo test -p phone-voipms` → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(phone-voipms): rest client with error mapping`.

### Task 7: Credentials and redaction

**Review:** per-task — security (keyring, redaction)

**Files:**
- Create: `crates/app-state/src/phone/mod.rs`, `crates/app-state/src/phone/credentials.rs`; Modify: `crates/app-state/src/lib.rs` (one `pub mod phone;` line), `crates/app-state/Cargo.toml` (phone crates)
- Test: unit tests in `credentials.rs`

**Interfaces:**
- Produces: `const SERVICE: &str = "rusty-teams.phone"`; `pub fn store_api_password(account: &str, pw: &Secret)`, `load_api_password(account) -> Result<Secret, CredError>`, `store_sip_password(account, username, pw)`, `load_sip_password(account, username)`, `delete_account_secrets(account, sip_usernames: &[String])`, async `_async` wrappers on `spawn_blocking` holding `store::keyring_lock()`; `pub fn scrubber_for(account) -> Scrubber` (loads both secrets once, adds them); `pub fn redact(text: &str, scrubber: &Scrubber) -> String` = `caldav_credentials::redact_secret_text` then `scrubber.scrub` (no edit to the CalDAV file). `CredError::{Missing, Keyring(String)}` whose text never contains the value.

- [ ] **Step 1: Failing tests:** `entry_names_follow_the_scheme` (pure name builder), `keyring_round_trip` (behind `PHONE_KEYRING_TEST=1`, test service name `rusty-teams.phone.test`, deletes afterwards), `missing_entry_is_missing_not_error_text_with_value`, `redact_removes_api_and_sip_passwords_and_userinfo`, `all_phone_error_types_display_without_secrets` (construct each error of Tasks 6–7 with a planted secret and assert absence after `redact`).
- [ ] **Step 2: Run** `cargo test -p app-state phone::credentials` → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(phone): keyring credentials and redaction`.

### Task 8: Sync service — polling, backoff, dedup, send state machine

**Review:** per-task — money/duplication (send state machine), concurrency (poll vs send)

**Files:**
- Create: `crates/app-state/src/phone/sync.rs`, `crates/app-state/src/phone/send.rs`
- Test: `crates/app-state/tests/phone_sync.rs` (stub provider implementing `SmsProvider` in-process with scripted outcomes and a call log; `tokio::time::pause`)

**Interfaces:**
- Consumes: `SmsProvider`, `PhoneStore`, `SmsRules`.
- Produces:
  - `pub struct SyncService`; `SyncService::start(provider: Arc<dyn SmsProvider>, store: Arc<Mutex<PhoneStore>>, cfg: SyncConfig) -> (SyncHandle, watch::Receiver<SyncState>, mpsc::Receiver<SyncEvent>)`; `SyncHandle::{poll_now(), set_focused(bool), retry(), credentials_changed(), send(conv, body) -> Result<MessageId, SendError>, pause_sending(bool), shutdown()}`
  - `pub enum SyncState { Idle, Polling, Backoff { until }, NeedsAttention(Attention) }`, `Attention::{NotAllowedIp { seen_ip }, BadCredentials}`; `SyncEvent::{Received { conv, count }, MessageChanged(MessageId), DailyUsage(DailyUsage)}`; `SendError::{Text(SmsTextError), DailyLimit, Paused}`
  - Send state machine (`send.rs`): `queued → sending` only through `claim_for_send`; `sending → sent | rejected | unknown`; `unknown → sent` only through reconciliation; `rejected → queued` only by the user's Retry (new `claim_for_send`); `unknown → queued` only by the user's "Send again" after a confirmation that it may arrive twice. On start `sending → unknown`. Network down before the request left → stays `queued` ("will send when online").

- [ ] **Step 1: Failing tests:**
  - `one_send_call_per_message`: `send` then `poll_now` ×3 and a second `send` of the same `MessageId` via Retry path while `sending` → provider log shows exactly one `send_sms`.
  - `timeout_after_request_left_becomes_unknown_and_is_never_resent` (advance 1 h, poll many times → still one call).
  - `unknown_is_reconciled_by_matching_sent_sms` (same DID, peer, exact body, provider time within `created_at − 2 min ..= created_at + 10 min`, provider id unused) and `two_identical_unknowns_take_two_distinct_provider_ids`.
  - `rejected_shows_reason_and_retry_sends_once_more`.
  - `crash_while_sending_restarts_as_unknown`.
  - `daily_limit_refuses_and_warns_at_80_percent` (rolling 24 h count of `sending|sent|unknown`); `pause_sending_refuses_new_sends`.
  - `poll_interval_30s_focused_120s_background`; `backoff_doubles_to_15_min_on_unavailable_and_resets_on_success`.
  - `not_allowed_ip_pauses_with_seen_ip_and_resumes_on_retry_or_after_15_min`; `bad_credentials_stops_until_credentials_changed`.
  - `window_is_last_seen_minus_1h_to_now_capped_at_92_days`; `first_sync_backfills_30_days`.
  - `duplicate_sms_across_overlapping_polls_inserted_once`; `outgoing_sms_from_portal_is_inserted_as_sent`.
  - `poll_now_while_polling_does_not_start_a_second_request`; `send_while_polling_both_complete`.
- [ ] **Step 2: Run** `cargo test -p app-state --test phone_sync` → FAIL. **Step 3: Implement**: one tokio task owns the poll loop (`select!` on timer, commands, shutdown); sends run on their own task per message but only after `claim_for_send`; store access through `spawn_blocking`. **Step 4: Run** → PASS, then 20× in a loop (`for i in $(seq 20); do cargo test -p app-state --test phone_sync || break; done`).
- [ ] **Step 5: Commit** `feat(phone): sms sync service and send state machine`.

### Task 9: SMS view model and setup state

**Files:**
- Create: `crates/app-state/src/phone/model.rs`, `crates/app-state/src/phone/setup.rs`, `crates/app-state/src/phone/demo.rs`
- Test: `crates/app-state/tests/phone_model.rs`

**Interfaces:**
- Consumes: `PhoneStore`, `SyncState`, `SyncEvent`, `SmsRules`, `DailyUsage`.
- Produces: `pub struct PhoneModel`; `fn conversations(&self) -> &[ConversationRow]`; `fn thread(&self, conv) -> &[MessageRow]` (`MessageRow { direction, body, at, status: RowStatus::{Sending, Sent, NotConfirmed, Failed(String), WillSendOnline, Received} }`); `fn composer(&self, text: &str) -> ComposerState { count, max, can_send, over_limit }`; `fn banner(&self) -> Option<Banner>`; `pub fn setup_step(creds: bool, access: Option<&ProviderError>, baresip: BaresipStatus, registration: RegState) -> SetupStep::{Credentials, AllowlistIp(String), InstallBaresip(Hint), NotRegistered(String), Ready}`; `demo::seed(&mut PhoneStore)` (fictional conversations, one ringing call for `--demo`).

- [ ] **Step 1: Failing tests:** `conversations_sorted_newest_first_with_unread`, `alias_replaces_number_in_title`, `composer_counter_and_over_limit_disable_send`, `unknown_shows_not_confirmed`, `setup_step_priority_order` (table), `banner_for_needs_attention_is_single`.
- [ ] **Step 2–4:** run `cargo test -p app-state --test phone_model` → FAIL; implement; → PASS.
- [ ] **Step 5: Commit** `feat(phone): sms view model and setup state`.

### Task 10: Phone rail UI — SMS (phase 1 deliverable)

**Files:**
- Create: `crates/app/src/phone/mod.rs`, `panel.rs`, `conversation_list.rs`, `thread_view.rs`, `composer.rs`, `setup_card.rs`, `new_message_dialog.rs`
- Modify (registration only): `crates/app/src/main.rs` (`mod phone;`), `crates/app/src/views/sidebar.rs` (`SidebarTab::Phone`, title, icon), `crates/app/src/views/shell.rs` (panel construction and rail routing next to the Agents entry), `crates/app-base/locales/{en,de}.yml` (`rail.phone`, `phone.*`)
- Test: `crates/app/src/layout_guard.rs` cases for the Phone panel at 640×480, 1280×800, 1920×1080 in demo mode; unit tests in `composer.rs`

**Interfaces:**
- Consumes: `PhoneModel`, `SyncHandle`, `setup_step`, credential functions (Task 7), `VoipMsClient::get_ip`.
- Produces: `pub struct PhonePanel` (GPUI view, sections Messages / Calls / Status per spec 7.4); `PhonePanelEvent::OpenSettings`.

- [ ] **Step 1: Failing tests:** composer: Send disabled when empty or over limit, a double activation within one frame produces one `send` call (debounce by pending `MessageId`); layout-guard cases.
- [ ] **Step 2: Run** `cargo test -p app phone` and `cargo test -p app layout_guard` → FAIL.
- [ ] **Step 3: Implement.** Setup card: account form (API email, API password field that writes only to the keyring, DDNS note, "one sub account per device" text), allowlist card showing `getIP`'s address, retry button. Thread renders SMS as plain text; links are detected and open only on click through the existing external-browser path; nothing is fetched. Message rows show status and Retry / Send again (with the may-arrive-twice confirmation). All provider and store work on the tokio runtime; the UI receives changes through channels. `--demo` uses `demo::seed` with no network.
- [ ] **Step 4: Run** → PASS; `cargo build -p app`; `cargo run -p app -- --demo` and `scripts/headless-shot.sh "$(mktemp --suffix=.png)"` with the Phone rail open and with the setup card; note both paths.
- [ ] **Step 5: Commit** `feat(app): phone rail with sms conversations`.

### Task 11: Real-account SMS check (with consent)

**Files:** none (report only).

- [ ] **Step 1: Ask** the account holder: "May I store your VoIP.ms API password in the keyring through the setup card and send ONE SMS from your DID to your own mobile number, then delete it?" Record the answer; no yes → skip and report.
- [ ] **Step 2: Run** the app (`cargo run -p app`) with the account holder entering the credentials; confirm the Status section shows the DIDs and SMS-enabled flags. Send one SMS (`test 1`) to the account holder's own number, and reply `ok` from that phone.
- [ ] **Step 3: Observe:** outgoing row → `Sent` with a provider id; the reply arrives within one poll; restarting the app shows both without duplicates; `grep -rF` the app log dir and `phone.db` (`sqlite3 … .dump`) for the API password → no match (the account holder types the grep pattern; it is not echoed).
- [ ] **Step 4: Clean up:** delete both messages via `deleteSMS` (if Task 2 confirmed it) or in the portal; report what ran, with numbers masked.

### Task 12: phone-sip — detection, private profile, netstring codec, fake baresip

**Review:** per-task — security (file modes, isolation, input limits)

**Domain skills:** engineer.

**Files:**
- Create: `crates/phone-sip/Cargo.toml` (feature `fake-baresip = []`, `[[bin]] fake_baresip` with `required-features`), `src/lib.rs`, `src/binary.rs`, `src/profile.rs`, `src/netstring.rs`, `src/protocol.rs`, `src/bin/fake_baresip.rs`
- Test: `crates/phone-sip/tests/binary.rs`, `tests/profile.rs`, `tests/netstring.rs`, `tests/protocol.rs`, fixtures `tests/fixtures/*.ns` (Task 3 transcripts)

**Interfaces:**
- Produces:
  - `pub const MIN_BARESIP_VERSION: &str` (Task 3); `pub fn locate(configured: Option<&Path>) -> Result<BaresipBinary, BinaryError>` (configured path, `PATH`, `~/.local/bin`; version via `baresip -h` or the recorded flag with a 5 s timeout); `BinaryError::{NotFound, NotExecutable(PathBuf), TooOld { found, need }, VersionUnreadable}`
  - `pub struct PrivateProfile`; `PrivateProfile::create(root: &Path, cfg: &ProfileConfig) -> io::Result<Self>` (dir 0700, `config` and `accounts` 0600, written atomically via temp + rename in the same dir; `config` holds only the module list recorded in Task 3, `ctrl_tcp_listen 127.0.0.1:<port>`, `sip_cafile` to the system bundle, TLS verification on, audio module/device lines from settings); `write_accounts(&self, lines: &[AccountLine])`; `strip_passwords(&self)`; `AccountLine::render(&self, password: Option<&Secret>) -> String` (`<sip:user@host>;transport=tls;mediaenc=srtp-mand[;auth_pass=…]`)
  - `pub struct NetstringDecoder`; `push(&mut self, bytes: &[u8]) -> Vec<Result<Value, NetstringError>>`; `pub fn encode(v: &Value) -> Vec<u8>`; `NetstringError::{BadLength, Oversize, MissingComma, Json}` (after any error the decoder is poisoned and the caller closes the connection)
  - `pub enum Command { Dial(Dialable), Accept { call: CallId }, Hangup { call }, Hold { call }, Resume { call }, Mute(bool), Dtmf { call, digits: DtmfDigits }, UaNew(AccountLine) }`; `pub fn encode_command(cmd: &Command, token: u64, secret: Option<&Secret>) -> Result<Vec<u8>, EncodeError>` (re-checks `is_emergency` for `Dial` → `EncodeError::Emergency`); `pub enum SipEvent { Registered { aor }, RegistrationFailed { aor, reason }, Incoming { call, peer }, Ringing { call }, Established { call }, Held { call }, Closed { call, reason }, Dtmf { call, digit }, Response { token, ok, data } }`; `pub fn decode_event(v: &Value) -> Option<SipEvent>` (unknown → `None`)
  - `fake_baresip`: accepts `-f <dir>`, reads `ctrl_tcp_listen` from `<dir>/config`, listens, replays `FAKE_BARESIP_SCRIPT` (JSONL `{"expect": {...}}` / `{"emit": {...}}` / `{"exit": n}`), writes its argv, env and a copy of `accounts` at load time to `FAKE_BARESIP_RECORD`

- [ ] **Step 1: Failing tests:** binary: missing, not executable (Unix), too old, parses the recorded version line. profile: modes 0700/0600, files contain only the listed keys, `ctrl_tcp_listen` host is `127.0.0.1`, `strip_passwords` leaves no `auth_pass` and keeps lines otherwise identical, a profile path with spaces and `é` works. netstring: fixtures decode, split at every byte boundary decodes the same, `65537:` → `Oversize` before buffering, `12x:` → `BadLength`, missing comma → `MissingComma`, garbage JSON → `Json`, leading zeros and >5 length digits → `BadLength`. protocol: each command encodes to the Task 3 names; `Dial` built from an emergency spelling is impossible, and a forged `Value` path in `encode_command` for `911` returns `Emergency`; each recorded event decodes; unknown class → `None`.
- [ ] **Step 2: Run** `cargo test -p phone-sip --features fake-baresip` → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS.
- [ ] **Step 5: Commit** `feat(phone-sip): baresip detection, private profile and control codec`.

### Task 13: phone-sip — supervisor, control channel, registration and password removal

**Review:** per-task — security and concurrency (child lifecycle, control channel, secrets)

**Domain skills:** engineer.

**Files:**
- Create: `crates/phone-sip/src/supervisor.rs`, `crates/phone-sip/src/control.rs`
- Test: `crates/phone-sip/tests/supervisor.rs` (fake baresip), `crates/phone-sip/tests/real_baresip.rs` (skipped unless `BARESIP_BIN` is set)

**Interfaces:**
- Consumes: Task 12 items, `Scrubber`.
- Produces: `pub struct Supervisor`; `Supervisor::start(bin: BaresipBinary, profile: PrivateProfile, accounts: Vec<(AccountLine, Secret)>, scrubber: Scrubber) -> (SupervisorHandle, mpsc::Receiver<SipEvent>, watch::Receiver<EngineState>)`; `SupervisorHandle::{command(Command) -> Result<Response, ControlError>, shutdown()}`; `EngineState::{Starting, Running, Restarting { attempt, until }, Failed(String)}`; `ControlError::{NotRunning, Closed, Timeout, Rejected(String), Emergency}`; `fn stderr_tail(&self) -> Vec<String>` (scrubbed).

- [ ] **Step 1: Failing tests:**
  - `spawn_uses_private_profile_and_clean_env`: record shows argv `-f <dir>` only, no `TEAMS_*`, no secret in argv or env.
  - `connects_only_to_loopback_and_after_ready_line`.
  - `password_path`: with the path chosen in Task 3 — `uanew` (accounts file never contains `auth_pass`; record proves it) or file-then-strip (`accounts` at load contained it; after `Registered` the file has none; with no `Registered` it is stripped after 30 s, `tokio::time::pause`).
  - `stdout_tail_is_scrubbed` (fake prints the password).
  - `pending_commands_fail_when_child_dies`; `closed_events_for_all_calls_on_death`; `restarts_with_backoff_1s_2s_4s_capped_at_60s_and_resets_after_5_min_running`.
  - `oversize_frame_closes_connection_and_restarts_without_panic`.
  - `responses_correlate_by_token_out_of_order`; `dial_emergency_never_writes` (the fake's record shows no bytes).
  - `real_baresip.rs`: `isolation_reads_nothing_under_real_home` (Linux, `strace -f -e trace=openat`, `HOME` set to an empty temp dir and the real `$HOME` scanned for opened paths) and `ctrl_port_is_loopback_only` (`ss -ltnp` shows `127.0.0.1:<port>`).
- [ ] **Step 2: Run** `cargo test -p phone-sip --features fake-baresip supervisor` → FAIL. **Step 3: Implement**: one task owns the child (`kill_on_drop(true)`, `CREATE_NO_WINDOW` on Windows), one owns the TCP stream (reader → decoder → events/pending map; writer behind an `mpsc`); pending map drained with `Closed` on disconnect. **Step 4: Run** → PASS, 20× loop; `BARESIP_BIN=$(which baresip) cargo test -p phone-sip --test real_baresip` → PASS. If the isolation test fails, stop and report to the owner.
- [ ] **Step 5: Commit** `feat(phone-sip): baresip supervisor and control channel`.

### Task 14: Call model and call history

**Files:**
- Create: `crates/app-state/src/phone/call_model.rs`, `crates/app-state/src/phone/sip_service.rs`
- Test: `crates/app-state/tests/phone_calls.rs`

**Interfaces:**
- Consumes: `SupervisorHandle`, `SipEvent`, `EngineState`, `PhoneStore` calls API, `Dialable`, `load_sip_password_async`, `SipProvider::sip_settings`.
- Produces: `pub struct CallModel`; `fn apply(&mut self, ev: &SipEvent, now)`; `fn calls(&self) -> &[CallRow]` (`CallRow { id, peer, direction, state: CallState::{Dialing, Ringing, Incoming, Established { since }, Held, Closed { reason } }, muted }`); `fn any_active(&self) -> bool`; `pub struct SipService` (starts the supervisor when credentials, a SIP server choice and a located baresip exist; `dial(&str) -> Result<(), DialUiError>` going through `Dialable::new`; `accept`, `decline`, `hangup`, `hold`, `resume`, `mute`, `dtmf`); history written on `Closed` (number, direction, start, duration, result `answered|missed|declined|failed`).

- [ ] **Step 1: Failing tests:** `outgoing_lifecycle_writes_one_history_row`, `incoming_declined_is_declined_missed_is_missed`, `events_for_unknown_call_are_ignored`, `engine_restart_closes_calls_with_notice`, `dial_emergency_returns_emergency_and_sends_nothing`, `phone_and_second_incoming_call_coexist_without_auto_hold`.
- [ ] **Step 2–4:** run → FAIL; implement; → PASS.
- [ ] **Step 5: Commit** `feat(phone): call model and history`.

### Task 15: Call UI — dial pad, in-call bar, incoming-call toast, history

**Files:**
- Create: `crates/app/src/phone/dial_pad.rs`, `call_bar.rs`, `incoming_call.rs`, `call_history.rs`; Modify: `crates/app/src/phone/panel.rs`, `setup_card.rs`, locale files
- Test: layout-guard cases (dial pad, ringing row, in-call bar) at the three sizes; unit tests in `dial_pad.rs`

- [ ] **Step 1: Failing tests:** dial pad: typing `911` shows the emergency message ("use a regular phone") and the Call button stays disabled; DTMF keys enabled only in `Established`; layout guard.
- [ ] **Step 2: Run** → FAIL. **Step 3: Implement**: dial pad (also used for DTMF), Call button from a thread, in-call bar (hang up, hold/resume, mute, keypad, duration), in-app incoming-call row with Answer/Decline, call history list with call-back; setup card states for baresip missing/too old (install hint from Task 3) and registration failure reason. `--demo` shows a ringing call.
- [ ] **Step 4: Run** → PASS; `cargo build -p app`; two `--demo` screenshots (dial pad with emergency message, ringing call).
- [ ] **Step 5: Commit** `feat(app): phone dial pad, call bar and call history`.

### Task 16: Notifications integration

**Files:**
- Create: `crates/app-state/src/phone/notify.rs`; Modify (one added condition each): every caller of `notify::rules::in_call` (`grep -rn "rules::in_call\|notify::in_call" crates`) ORs in `phone.any_active()`; `crates/app/src/phone/incoming_call.rs` wires the desktop toast actions
- Test: unit tests in `notify.rs`

**Interfaces:**
- Consumes: `notify::{message_payload or DesktopPayload, ring_payload, RingLabels, rules::alerts, pause}`, `SyncEvent::Received`, `SipEvent::Incoming`.
- Produces: `fn sms_toast(conv: &ConversationRow, body: &str, preview_on: bool, labels) -> DesktopPayload` (body replaced by "New SMS" when preview is off, the default); `fn ring_toast(call: &CallRow, labels) -> DesktopPayload` (Answer / Decline actions routed to `SipService`).

- [ ] **Step 1: Failing tests:** `preview_off_by_default_hides_text`, `dnd_suppresses_sms_toast_but_ringing_row_stays` (model flag), `mute_in_calls_counts_an_active_phone_call`, `answer_action_from_toast_accepts_the_right_call`.
- [ ] **Step 2–4:** run → FAIL; implement; → PASS; on Linux trigger a demo SMS and a demo ring and check the freedesktop toasts by eye; report.
- [ ] **Step 5: Commit** `feat(phone): sms and incoming-call notifications`.

### Task 17: Settings page

**Files:**
- Create: `crates/app/src/settings/phone.rs`, `crates/app-state/src/phone/settings.rs`; Modify (registration only): `crates/app/src/settings/mod.rs` (`SettingsSection::Phone`), `crates/app/src/settings/nav.rs` (label, icon, element id, search terms), locale files
- Test: unit tests in `settings.rs`

**Interfaces:**
- Produces: `pub struct PhoneSettings { backfill_days: u16 (1..=90), preview_text: bool, baresip_path: Option<PathBuf>, audio_module: String, audio_device_in: String, audio_device_out: String, ringtone: Ringtone::{Baresip, Silent}, sip_server: Option<String>, pause_sending: bool }` loaded from and saved to `phone_settings`; page also edits account credentials (replace / remove: removal deletes keyring entries and stops sync and the supervisor) and contact aliases; SIP server picker fed by `servers()`.

- [ ] **Step 1: Failing tests:** `defaults_match_spec`, `backfill_clamped_to_90`, `audio_change_rewrites_config_and_restarts_engine` (fake supervisor), `remove_account_deletes_keyring_entries_and_keeps_history`.
- [ ] **Step 2–4:** run → FAIL; implement; → PASS; layout guard and one `--demo` screenshot.
- [ ] **Step 5: Commit** `feat(phone): settings page`.

### Task 18: Real-account call check (with consent)

**Domain skills:** engineer. **Files:** none (report only).

- [ ] **Step 1: Ask** the account holder: "May I store the SIP sub-account password in the keyring, enable encrypted SIP on that sub account in the portal (you click), register, and make ONE call to your own mobile and receive ONE call from it?" Record the answer; no yes → skip and report.
- [ ] **Step 2: Register.** The account holder enables TLS/SRTP on the sub account and picks the device server (e.g. `<pop>1.voip.ms`) in settings; app shows "registered"; portal shows the registration.
- [ ] **Step 3: Calls.** Outgoing call to the account holder's mobile: audio both ways, hold, mute, DTMF `1`, hang up. Incoming call from the mobile: toast, answer, hang up. Dial `911` once in the dial pad: refused, and `ss -tnp` / baresip stdout show no INVITE.
- [ ] **Step 4: Secrets.** `grep -c auth_pass <profile>/accounts` → `0` after registration (or, if Task 3 forced it, the documented 0600 exception); `ps -o args= -C baresip` shows no secret; log dir grep for both passwords → no match. Report what ran with numbers masked.

### Task 19: Polish spikes — MMS receive and call-detail reconcile

**Files:**
- Modify: `crates/phone-core/src/provider.rs` (`ProviderSms.media: Vec<MediaRef>` only if supported), `crates/phone-voipms/src/client.rs`, `crates/phone-store/src/migrations/0002_mms_media.sql` (only if supported), `crates/app/src/phone/thread_view.rs`, spike notes
- Test: `crates/phone-voipms/tests/client.rs`, `crates/phone-store/tests/store.rs`

- [ ] **Step 1: Spike** from the Task 2 notes plus `getMMS` and `getCDR` docs: whether media URLs are returned and how long they live; whether CDR rows carry call direction and duration matching baresip history. Record in the notes.
- [ ] **Step 2: If `getMMS` returns media:** failing tests `mms_fetch_maps_media_refs`, `migration_0002_adds_media_table_and_keeps_rows`; implement receiving only (media downloaded on click, stored under `<local data dir>/phone/media/` 0600, rendered as attachment chips; never auto-fetched); → PASS. Else record "not supported" and change nothing.
- [ ] **Step 3: If `getCDR` fits:** failing test `cdr_fills_missing_history_rows_without_duplicates` (match by peer and start within 60 s); implement a daily reconcile in `SipService`; → PASS. Else record and change nothing.
- [ ] **Step 4: Commit** `feat(phone): mms receive and call-detail reconcile` (or `docs(phone): mms and cdr spike notes`).

### Task 20: ADR, docs and final checks

**Files:**
- Create: `docs/decisions/<next free number>-phone-rail-voipms-and-baresip.md` (follow `0000-template.md`: external provider rail, baresip sidecar over SIP stack, polling over webhook, own database, emergency block, `ctrl_tcp` trust boundary, password-file handling)
- Modify: `README.md` (one "Phone (VoIP.ms)" feature block: requires a VoIP.ms account and installed baresip ≥ `MIN_BARESIP_VERSION`, no emergency calls), `ROADMAP.md` (one row)

- [ ] **Step 1: Write** the ADR and doc edits; spike notes linked from the ADR.
- [ ] **Step 2: Full local check:** `cargo fmt -p phone-core -p phone-store -p phone-voipms -p phone-sip -p app-state -p app`; `cargo test -p phone-core`; `cargo test -p phone-store`; `cargo test -p phone-voipms`; `cargo test -p phone-sip --features fake-baresip`; `cargo test -p app-state phone`; `cargo test -p app layout_guard`; `BARESIP_BIN=$(which baresip) cargo test -p phone-sip --test real_baresip`. Expected: all pass; record each command and result.
- [ ] **Step 3: Rebase rehearsal:** on a scratch branch `git fetch upstream && git rebase upstream/main`, then the same against the fork's `omp-workspace` if it has landed; expected: conflicts only in the shared files listed in Global Constraints, resolved by the rebase rule; `cargo build -p app` passes. Report conflicts.
- [ ] **Step 4: Commit** `docs: phone rail decision, readme and roadmap`.

## Calls made by the designer

Calls made while planning, beyond spec section 10:

1. Spike notes live in `docs/specs/2026-12-17-phone-voipms-spike-notes.md`; the spec is not edited.
2. The read-only probe is run by the account holder with `curl` and the password on stdin, before any client code exists, so the first deliverable needs no keyring entry.
3. Phone settings live in a `phone_settings` table inside `phone.db` (not in the app's shared settings file), so no upstream settings file changes.
4. The redaction helper is phone-owned (`Scrubber` + a call to the existing `redact_secret_text`), instead of editing `caldav_credentials.rs`, to keep upstream edits registration-only.
5. If baresip 1.1.0 supports `uanew` over the control channel, the SIP password is passed that way and never written to disk; otherwise the spec's file-then-strip path is used.
6. Emergency list `911, 933, 988, 112, 999, 000, 110, 119, 118, 100, 101, 102, 108, 15, 17, 18`, matched as the whole number or after a 1–3 digit country code, failing closed on malformed spellings; 933 (VoIP.ms address test) and 988 (crisis line) are blocked too.
7. Message states `queued, sending, sent, rejected, unknown, received`; `queued → sending` only by a compare-and-set update; the user may "Send again" an `Unknown` message only after a may-arrive-twice confirmation.
8. Daily limit counted over a rolling 24 h of `sending|sent|unknown`.
9. Reconciliation window for `Unknown`: provider time from 2 min before to 10 min after the local creation time, exact body, same DID and peer, unused provider id.
10. baresip restart backoff 1 s doubling to 60 s, reset after 5 min of running.
11. Real-account checks split in two tasks (SMS after phase 1, calls after phase 2), each with its own consent.

## Left to the builder

- Exact VoIP.ms parameter names, status strings, time zone, GET/POST, length unit and limits: from Task 2, recorded before coding.
- Exact baresip command and event names, the bound-port report line, the TLS verification key and module list: from Task 3.
- Field names inside each struct beyond those listed in the interfaces; GPUI layout details within spec 7.4.
- Whether a non-TCP control module (`ctrl_dbus`) is worth adopting later (recorded in Task 3, not switched in v1).
- Windows and macOS packaging hints for baresip in the setup card text.
- The observed DDNS re-resolve delay (documented if observed).
