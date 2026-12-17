# Phone rail: SMS and calls through external providers (VoIP.ms first)

Status: draft for approval, 2026-12-17. Target: the owner's fork `simardwtf/rusty-teams`. Independent of the omp workspace project (`2026-12-17-omp-workspace-design.md`); the two share a few registration files (see section 8).

## 1. Intent and why

The owner works in the Rusty Teams client all day and wants their business phone number there too: send and receive SMS, and place and answer calls, using a number from an external VoIP provider. Teams Phone is out of scope upstream (it needs a Teams Phone licence), and Teams has no notion of an external number, so this is a **new rail beside chat**, not a change to the Teams data model.

The first provider is **VoIP.ms**. The code is built behind a provider interface so another provider can be added later without touching the UI.

## 2. Goals

1. A **Phone rail** (own rail entry, like the omp rail) with:
   - SMS conversations that look like chats: list, thread, composer, unread markers, notifications.
   - A call surface: dial pad, incoming-call toast with answer/decline, in-call controls, call history.
2. **SMS through the VoIP.ms REST API**: send, receive by polling, long-term local history, per-number selection, delivery states.
3. **Calls through an installed baresip** supervised by the app (same pattern as the omp sidecar): SIP over TLS with mandatory SRTP, registration status, dial, answer, decline, hang up, hold, mute, DTMF.
4. A **provider trait** (`phone-core`) with VoIP.ms as the first backend.
5. Credentials only in the OS keyring; nothing sensitive in logs, argv or the app's SQLite.
6. Clear setup and diagnostics: API allowlist check via `getIP`, SIP registration state, "baresip not installed" card.

## 3. Non-goals

- Reimplementing a SIP/RTP stack in Rust, or linking PJSIP. Rejected by the owner in favour of driving baresip.
- Reusing the Teams/libwebrtc call engine. libwebrtc dropped SDES-SRTP, which VoIP.ms's encrypted SIP requires.
- Bundling or redistributing baresip. It is detected on the machine; the setup card shows install hints.
- Emergency calling. Numbers such as 911/112 are **blocked** in the dial pad and the dial command, with a message telling the user to use a regular phone. The app never claims emergency support.
- A public webhook/relay for inbound SMS (the owner has no fixed address; polling is used, see 7.2).
- Group messaging, RCS, voicemail management, call recording, conferencing, video, fax. Voicemail playback and call recording may come later.
- Windows support claims. Windows code must compile; it is not claimed working until built and run there.
- Teams-side integration (showing SMS in Teams chats, Teams contacts lookup).

## 4. Anti-goals (failure even if it technically works)

- Any secret (API password, SIP password) in plaintext on disk beyond what baresip strictly requires, in argv, in logs, or in diagnostics bundles.
- An outbound SMS sent twice because of a retry, or a message silently lost.
- An emergency number dialled through the app.
- baresip control port reachable from the network, or baresip reading the user's own `~/.baresip` configuration.
- Polling that hammers VoIP.ms (rate or ban risk) or that loops on a permanent error.
- Invasive edits to upstream files that make rebasing hard.

## 5. Constraints and facts

Source notes: items marked **(web)** come from a search summary of third-party guides and VoIP.ms wiki pages; VoIP.ms's own API reference was not retrievable. **Every API parameter and error string below must be verified against the owner's account documentation before it is coded against**; the plan starts with that spike.

| Fact | Source |
|---|---|
| REST endpoint `https://voip.ms/api/v1/rest.php`; every call carries `api_username` (account email) and `api_password` (a separate API password). | (web) |
| API access needs the caller's address on an allowlist that accepts IPs, CIDR, wildcards or **DNS hostnames**; `0.0.0.0` disables the check. The owner has a DDNS name and no fixed IP: the hostname goes in the allowlist. How fast VoIP.ms re-resolves it is unknown. | (web) |
| Credentials OK but address not allowed returns `ip_not_enabled`; bad credentials return `invalid_credentials`; `getIP` is the only method that works without the allowlist and returns the address VoIP.ms sees. | (web) |
| `sendSMS(did, dst, message)`; message limited to 160 characters; default limit 100 SMS/day; business (A2P) messaging needs a separate verification. | (web) |
| `getSMS` filters by date range (`from`, `to`), `did`, `type`, `limit`; ranges up to 92 days; returns status `no_sms` when empty. | (web) |
| Inbound SMS is delivered only by a URL callback per DID (`setSMS`); no push without a public URL. Polling `getSMS` is the only option here. | (web) |
| SIP: encrypted SIP uses TLS (port 5061, device hostname like `london1.voip.ms`, which differs from the portal POP name `london.voip.ms`) plus **mandatory SRTP (SDES)**; once enabled on a sub account, plain SIP stops working for it. Registration status shows in the portal. | (web) |
| baresip supports TLS and SDES-SRTP (`transport=tls;mediaenc=srtp-mand` on the account line) and has a `ctrl_tcp` module: JSON in netstrings, commands such as `dial`, responses with `ok`/`data`/`token`, pushed events with `class`/`type`/`param` (for example `CALL_CLOSED`). `ctrl_tcp` is off by default and unauthenticated. Command names `accept`/`hangup` and the exact event types were **not** confirmed. | (web) |
| baresip 1.1.0 is available in the distro repository of the development machine (Pop!_OS 26.04). The `ctrl_tcp` docs found describe v4.11; the installed version may differ. | verified: `apt-cache policy` |
| baresip version | Target is the distribution's baresip. The spike decides whether 1.1.0 has working `ctrl_tcp` JSON events and `mediaenc=srtp-mand` over TLS. If it falls short, the minimum-version constant is raised and the setup card tells the user to install a newer baresip themselves (backport, Flatpak or source build); the app never bundles it. | designer call |
| rusty-teams: tokio, GPUI, `crates/<job>` layout; `store` crate with numbered SQL migrations (`crates/store/src/migrations.rs`); keyring pattern in `crates/app-state/src/caldav_credentials.rs` with `store::keyring_lock`; rails are `SidebarTab` variants in `crates/app/src/views/sidebar.rs` registered in `crates/app/src/views/shell.rs`; notifications in `crates/app-state/src/notify`. | read |

## 6. Approaches considered

| | Approach | Verdict |
|---|---|---|
| A | Link PJSIP through FFI; own the audio devices. | Rejected by the owner: big C dependency in every build. |
| **B** | Drive an installed **baresip** as a supervised child over `ctrl_tcp`, like omp. | **Chosen by the owner.** Much less code; baresip owns audio. Needs baresip installed; weaker device integration. |
| C | Gateway from SIP to the Teams WebRTC engine. | Rejected: needs a server and SDES/DTLS conversion. |
| Linphone as the child | | Rejected: its console daemon has no structured events. |

## 7. Design

### 7.1 Crates

```
crates/phone-core     provider trait, types, number handling, emergency block, SMS rules (no network, no GPUI)
crates/phone-voipms   VoIP.ms REST client implementing the trait
crates/phone-sip      baresip supervisor: binary detection, private config, ctrl_tcp codec, call events
crates/phone-store    own SQLite file, migrations, accessors (app-wide, independent of the Teams account)
crates/app-state      + phone/ view model (conversations, thread, call state), credentials, sync service
crates/app            + phone/ views, SidebarTab::Phone, settings page, strings (en, de)
```

`phone-core` public surface (shape, signatures are the builder's within these rules):

- `PhoneNumber` (E.164 internally; provider adapters convert to the provider's format).
- `trait SmsProvider { check_access() -> AccessReport; list_numbers() -> Vec<ProviderNumber>; send_sms(&OutgoingSms) -> SendOutcome; fetch_sms(FetchQuery) -> Vec<ProviderSms>; }` and `trait SipProvider { sip_settings(&ProviderNumber) -> SipRegistration }` (host, port, transport TLS, SRTP mandatory, username; password supplied from the keyring, never part of the trait's data).
- `SendOutcome::{Sent{provider_id}, Rejected{reason}, Unknown}`: `Unknown` is for ambiguous failures (timeout after the request left); the app never auto-retries it.
- `ProviderError::{NotAllowedIp, BadCredentials, RateLimited, Unavailable, Rejected(String), Malformed}`.
- `fn is_emergency(number: &str) -> bool` and `Dialable::new(...)` that refuses emergency numbers after normalisation (spaces, dashes, `+1`, `tel:`, `sip:` forms).

### 7.2 SMS

- **Send:** store the message as `sending` first, then `sendSMS`. `Sent` stores the provider id; `Rejected` shows the reason and a Retry button; `Unknown` shows "not confirmed" and is reconciled on the next poll by matching the outgoing message in `getSMS` (type sent) by number, text and time window. No automatic resend.
- **Limits:** client refuses text over the provider's limit (160 for VoIP.ms unless the spike finds otherwise) with a counter in the composer; tracks sends per day and warns at 80 % of the daily limit. Over-limit text is refused (counter turns red, Send disabled); the client never splits a message into several SMS in v1, unless the spike shows the provider itself accepts or splits long text, in which case the limit follows the provider.
- **Receive by polling:** `getSMS` for the account's SMS-enabled numbers. Interval 30 s with the window focused, 2 min otherwise, exponential backoff to 15 min on errors, no retry loop on `NotAllowedIp`/`BadCredentials` (state "needs attention", one banner). Query from `last_seen − 1 h` (overlap) to now; ranges never exceed 92 days. First sync backfills the last 30 days (setting, up to 90). Deduplicate by provider message id (unique index).
- **History:** everything lives in the app's SQLite; VoIP.ms's roughly 92 days are only the recovery window.
- **Read state and notifications:** per conversation unread count; toast through the existing notification service, respecting Do Not Disturb and "quiet during calls" like Teams toasts; preview text off by default (setting), because SMS often carries one-time codes.
- **Numbers and contacts:** conversations are keyed by (own number, peer number). A small local alias table (peer number to display name). No Teams contact lookup.
- **MMS:** out of v1's first phases; a final task spikes `getMMS`/`sendMMS` and adds receiving media if the API supports it.

### 7.3 Calls

- **Supervisor (`phone-sip`)**: locates `baresip` (setting, `PATH`, `~/.local/bin`), checks the version, creates a private profile `<app data>/phone/<account>/baresip/` (mode 0700) holding `config`, `accounts` (0600) and nothing else; starts `baresip -f <that dir>` with `kill_on_drop`, never touching `~/.baresip`; restarts with backoff when it dies.
- **Control channel:** `ctrl_tcp` bound to `127.0.0.1` on an OS-assigned free port written into the private config. The module has no authentication, so any process of the same user could place calls; this is accepted (same trust boundary as the keyring-holding app) and documented. If the installed baresip offers a non-TCP control module (unix socket or stdin), prefer it (builder checks).
- **Codec**: netstring framing (`<len>:<json>,`), strict length cap, request tokens, typed events (`registered`, `registration_failed`, `incoming`, `ringing`, `established`, `held`, `closed{reason}`, `dtmf`); unknown events ignored.
- **Account line**: `<sip:user@host>;transport=tls;mediaenc=srtp-mand;auth_pass=…`. The SIP password is written to the 0600 `accounts` file only for the moment baresip loads it, then the file is rewritten without the password once registration succeeded (or after 30 s); baresip keeps it in memory. If this proves impossible with the installed baresip, the file stays 0600 and the setup page says so.
- **Commands:** dial, accept, hangup, hold/resume, mute, DTMF (names verified against the installed baresip `/help`, see the spike).
- **Audio:** baresip owns microphone and speaker. v1 exposes the audio module and device strings as text settings (blank = system default). The app's Teams device picker does not apply.
- **Incoming call:** event creates an incoming-call toast (Answer / Decline) and a ringing row in the Phone rail; ringtone is baresip's or silent (setting); quiet during Do Not Disturb still shows the row. **Phone and Teams calls together (designer call):** phone calls appear only in the Phone rail's history, not in the Teams Calls rail. A phone call can ring while a Teams call is active; answering is the user's choice and the app does not auto-hold either call. Both use the operating system's shared audio; if the OS device is exclusive the phone call reports the audio error. The Teams setting 'mute notifications during calls' counts an active phone call as a call.
- **Call history:** from call events (number, direction, start, duration, result); optional reconcile with the provider's call-detail records if the API offers them (builder decides).
- **Emergency block** enforced in `phone-core` and before every `dial` command; incoming calls are unaffected.

### 7.4 UI

Phone rail entry with three sections: Messages, Calls, Numbers/Status.

```
┌ Phone ─────────────────────────────────────────────────────────────┐
│ ● registered  (514) 555-0100 ▾          [ Messages ][ Calls ][ ⚙ ] │
│ Conversations         │  +1 438 555 0199  "Marie"                  │
│ ● Marie        2m  (1)│  ─────────────────────────────────────────  │
│   +1 438 555 0142  1h │  Marie   Are you free at 3?        14:02   │
│   Bell Alerts      Tue│  you     Yes, calling you now      14:03 ✓ │
│ [+ New message]       │  [ message…        142/160 ]        [Send] │
│ [dial pad] [history]  │  [ Call ]                                  │
└────────────────────────────────────────────────────────────────────┘
```

Setup card when something is missing: no credentials → account form (API email, API password, DDNS note); `ip_not_enabled` → "your current address `x.x.x.x` is not on the VoIP.ms allowlist; check your DDNS record" using `getIP`; baresip missing → install hint; SIP not registered → status with the reason. Strings in `en.yml` and `de.yml`.

### 7.5 Data model

**Where the data lives (designer call):** phone data is app-wide, not per Teams account. It goes in its own SQLite file `<app data>/phone/phone.db` with its own migrations (crate `phone-store`), so signing out of Teams, clearing the Teams cache or switching Teams accounts never deletes SMS history. `crates/store` and its migrations are not touched. The sync service and the baresip supervisor are app-wide singletons started with the app; keyring names use the phone account id. v1 supports one provider account with several numbers (DIDs); the schema keeps `account_id` so several accounts can be added later (one baresip registration per SIP sub account in the same baresip process).

`phone_accounts(id, provider, label, api_user, created_at)`, `phone_numbers(account_id, e164, provider_ref, sms_enabled, sip_username)`, `phone_conversations(id, account_id, own_e164, peer_e164, last_message_at, unread)`, `phone_messages(id, conversation_id, direction, body, provider_id UNIQUE nullable, status, sent_at, created_at)`, `phone_calls(id, account_id, own_e164, peer_e164, direction, started_at, duration_s, result)`, `phone_contacts(peer_e164, display_name)`. Passwords are never stored here (keyring service `rusty-teams.phone`, entries `<account>.api` and `<account>.sip.<username>`, using `store::keyring_lock` like the CalDAV passwords).

### 7.6 Security

- Keyring only, redaction of the API password and SIP password in every diagnostic and error text (extend the existing redaction helper). API requests are made with the credentials in the request body where the API allows POST; if only GET works, URLs are never logged and errors strip the query string.
- TLS verification on (rustls like the rest of the app).
- baresip private profile as in 7.3; loopback control port; child environment inherits minus `TEAMS_*` variables.
- SMS text is untrusted: rendered as plain text, links open through the external-browser path only on click, no automatic fetching.
- Daily-limit and rate protection so a bug cannot send a flood; a global "pause sending" switch.
- Real-account tests only against the owner's own numbers, with the owner's yes, deleting test messages afterwards.

### 7.7 Failure behaviour

| Event | Behaviour |
|---|---|
| `ip_not_enabled` | State "needs attention" with the address from `getIP`; polling pauses (no loop); resumes on Retry or after 15 min. |
| `invalid_credentials` | Banner, polling stops until credentials change. |
| Network down | Backoff; sending shows "will send when online" only for messages never sent; no silent resend of `Unknown`. |
| baresip missing or too old | Setup card; nothing spawns. |
| baresip crash | Calls end with a notice; supervisor restarts, re-registers. |
| Registration fails | Status shows server reason; no retry storm (backoff). |
| Emergency number dialled | Refused with a message; nothing sent to baresip. |

## 8. Delivery

Branch `phone-voipms` is created from `main` of the fork, in its own worktree. The Phone rail adds its own `SidebarTab::Phone` variant and does not depend on the omp rail; if both projects land, the shared files (`crates/app/src/views/sidebar.rs`, `shell.rs`, `crates/app-base/locales/{en,de}.yml`, `crates/app-state/src/lib.rs`) are reconciled by rebase. `crates/store` is not touched (phone data has its own database, 7.5).

Phases: 1 SMS (spike, core, VoIP.ms client, store, sync service, UI). 2 Calling (baresip spike, supervisor, call model, UI). 3 Polish (MMS spike, call history reconcile, settings, ADR, docs).

## 9. Verification strategy

- No real provider in automated tests: a local **stub VoIP.ms server** (HTTP, scripted responses for every method and error) and a **fake baresip** (a small binary that listens on a loopback port and speaks netstring JSON from a script, behind a `fake-baresip` feature like `fake_omp`).
- Unit tests for number normalisation and the emergency list (table of forms), SMS limits, dedup, backoff, netstring codec (split reads, oversize, garbage), state machines (send states, call states).
- Concurrency tests: two polls racing, send while polling, restart during a call.
- Secret tests: passwords absent from argv, env, logs, error strings and from the `accounts` file after registration (real baresip, behind `BARESIP_BIN`).
- Isolation test (Linux, `strace -f -e trace=openat`): baresip started with the private profile opens nothing under the real `~/.baresip`.
- Real checks, owner present and consenting: `getIP` and `getDIDsInfo` read-only first; one SMS to the owner's own number; one call to the owner's own number; each reported with what ran.
- UI: layout guard and `--demo` screenshots as upstream requires (`--demo` shows fake conversations, a ringing call).
- `cargo fmt -p <crate>` per touched crate, `cargo test -p <package>`; Windows-only code compiled on Windows or called out.

## 10. Calls made by the designer (not agreed in conversation)

1. Crate split and names (`phone-core`, `phone-voipms`, `phone-sip`).
2. Polling intervals, backoff, 30-day first backfill, 1-hour overlap.
3. No automatic resend for ambiguous (`Unknown`) sends; reconcile on poll instead.
4. SMS preview text off by default in notifications.
5. SIP password removed from baresip's `accounts` file after registration.
6. `ctrl_tcp` on loopback with a random port unless a safer control module exists.
7. Audio devices as text settings in v1.
8. Emergency numbers blocked (list in `phone-core`), no emergency support claimed.
9. MMS deferred to a final spike task.
10. English and German strings only.
11. One VoIP.ms sub account per device recommended in the setup text.
12. Linux verified, macOS best-effort, Windows compile-only.
13. Phone data in its own app-wide SQLite file (`phone-store`). 14. Phone calls only in the Phone rail; Teams and phone calls may overlap, no auto-hold. 15. If baresip 1.1.0 is too old the user installs a newer one; never bundled. 16. One provider account with several numbers in v1. 17. Over-limit SMS refused, never split. 18. Phone branch starts from main, independent of the omp rail.

## 11. Left to the builder

- Verify every VoIP.ms method, parameter, status string, rate limit, the 160-character rule (and whether longer texts are split or rejected), POST support, number formats, and international SMS against the owner's account documentation before coding.
- baresip: confirm command names and event types on the installed version (`/help`, source of `ctrl_tcp`), the account-line option for the password, whether a non-TCP control module exists, how to select audio module and device, behaviour of `mediaenc=srtp-mand` against VoIP.ms (real registration needs the owner's sub account).
- Which provider call-detail API (if any) reconciles call history.
- Exact emergency number list per region and the normalisation corner cases.
- Windows and macOS packaging of baresip.
- Whether VoIP.ms re-resolves a DDNS allowlist hostname quickly (document the observed behaviour).
