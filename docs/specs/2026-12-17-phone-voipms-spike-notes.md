# Phone rail spike notes

Findings from plan Tasks 2 and 3 (`docs/plans/2026-12-17-phone-voipms.md`). Real numbers, emails and addresses are replaced by the fictional values from the plan's Global Constraints.

## VoIP.ms

Status: **documentation pass only (Step 1 and a provisional Step 5)**. Steps 2–4 (owner-run probe) have not happened. Every fact below that only a live call can confirm is tagged **doc only**.

### Sources and reachability

| Source | Reachable? | Confidence |
|---|---|---|
| `https://voip.ms/m/apidocs.php`, `https://wiki.voip.ms/article/{API,SMS,SMS-MMS}`, `https://voip.ms/m/api.php` | **No.** HTTP 403 with a Cloudflare "Just a moment..." challenge, with and without a browser User-Agent. The apidocs page also needs a logged-in portal session. I did not try to get past the challenge or log in. | n/a |
| S1: `https://github.com/maxdubrinsky/voipms` (MIT, Go CLI). `internal/catalog/methods.json` is generated from a saved copy of the official `apidocs.php` (226 methods); `README.md` "Notes on the API" records observed behaviour. | Yes | **secondary, official-derived** for parameters and descriptions; secondary for behaviour notes |
| S2: `https://pypi.org/project/voipms/` 0.2.6 (`https://github.com/4doom4/python-voipms`), `voipms/helpers.py` `ERROR_CODES` and entity docstrings. Older copy of the same documentation. | Yes | **secondary, official-derived** |
| S3: recollection of community usage for response field names | n/a | **unverified**, always marked |

The owner can replace S1/S2 with the official text by saving `https://voip.ms/m/apidocs.php` from a browser (Save Page As, HTML only); S1's `cmd/gen-catalog` parses that file format.

### Transport and authentication

| Fact | Source | Confidence |
|---|---|---|
| Endpoint `https://voip.ms/api/v1/rest.php`; parameters `api_username`, `api_password`, `method` plus the method's own. | S1 client.go, S2 voipmsclient.py | secondary |
| **GET works for every method; POST is routed to the SOAP handler and answers a SOAP fault** (so a form POST is not usable). S2's library does POST, and the sendMMS catalogue text says "Requests can be made by the GET and POST methods", so the sources disagree. Decide GET vs POST from the probe. Provisional: **GET**. | S1 README line 131 vs S2 voipmsclient.py `_post`, S1 sendMMS note | secondary, conflicting; **doc only, confirm in probe** |
| GET puts the API password in the URL. The client must never log URLs, and the probe's curl uses `--data-urlencode ... --get` with `api_password@-`. | design | n/a |
| Failures come back as **HTTP 200** with `"status": "<string>"` in the body; success is `"status":"success"`. | S1 README | secondary |
| `getIP` is the only method that does not authenticate by IP; it returns the address VoIP.ms sees, which is the one to allowlist. | S1 catalogue, S2 docstring | secondary, official-derived |
| Allowlist accepts a DNS hostname; re-resolve delay unknown. | spec section 5 (web) | **doc only, Step 4** |

### Status strings (those relevant to the phone rail)

| `status` | Meaning | Rail mapping (design 7.2) | Source |
|---|---|---|---|
| `success` | OK | OK | S1, S2 |
| `ip_not_enabled` | "This IP is not enabled for API use": credentials fine, caller address not on the allowlist | `NotAllowedIp`, no retry loop | S2 ERROR_CODES, S1 Hint |
| `invalid_credentials` | "Username or Password is incorrect" | `BadCredentials`, no retry loop | S2 |
| `missing_credentials` | username or password not supplied | `BadCredentials` | S2 |
| `api_not_enabled` | "API has not been enabled or has been disabled" on the account | needs-attention banner, no retry | S2, S1 Hint |
| `no_sms` | "There are no SMS messages" (empty result for `getSMS`, **not an error**) | empty list | S2 |
| `no_did` | "There are no DIDs" | empty list | S2 |
| `no_cdr` | "There are no CDR entries for the filter" | empty list | S2 |
| `sms_toolong` | "The SMS message exceeds 160 characters": **long text is rejected, not split or truncated** | `Rejected` | S2 |
| `sms_failed` | "The SMS message was not sent" | `Rejected` | S2 |
| `limit_reached` | "You have reached the maximum number of messages allowed per day. SMS limit using the API." | `Rejected`, surface the daily-limit reason | S2 |
| `invalid_did` / `invalid_dst` | not a valid DID / destination number | `Rejected` | S2 |
| `invalid_date` | date not `yyyy-mm-dd` | bug in client | S2 |
| `invalid_daterange` | "Date Range should be 92 days or less" | bug in client (cap ranges below 92 days) | S2 |
| `invalid_timezone` | "Must be numeric" for CDR; likewise for SMS `timezone` | bug in client | S2 |
| `invalid_method`, `missing_method`, `missing_params`, `invalid_id`, `invalid_sms`, `error_deleting_msg` | self-describing | `Unknown`/error | S2 |
| `method_maintenance`, `provider_outofservice`, `unavailable_info`, `tls_error` | transient server side | backoff | S2 |
| `non_sufficient_funds` | account balance too low | `Rejected`, say so | S2 |

Network-level or non-JSON/HTTP-non-200 answers are not documented anywhere I could reach; treat them as `Unknown` for sends. (S1 expects HTTP 200 and reports anything else as an error.)

### Methods

All parameters pass as GET query values. "(req)" = required. Source for the whole table: S1 `methods.json` (official-derived) cross-checked against S2.

| Method | Parameters | Notes |
|---|---|---|
| `getIP` | none | returns the caller address. Shape (**S3, doc only**): `{"status":"success","ip":"192.0.2.10"}` |
| `getDIDsInfo` | `client` (sub account or reseller client id), `did` | "Retrieves SMS information from a specific DID if the SMS is available". Returns `{"status":"success","dids":[...]}` (S1 test fixtures show `did`, `description`, `routing` per entry; S1 README mentions an `sms_enabled` column). Exact SMS flag names are **doc only**; see "Response shapes". |
| `getSMS` | `sms` (one message id), `from`, `to` (`yyyy-mm-dd`, default today), `type` (**1 = received, 0 = sent**), `did`, `contact`, `limit` (default **50**), `timezone` (numeric -12 to 13), `all_messages` (1 = also return MMS; "the sms ID must be 0") | `from`/`to` are **dates, not datetimes**: the rail polls by day and filters by the last-seen id/timestamp client-side. Range ≤ 92 days (`invalid_daterange`). |
| `sendSMS` | `did` (req), `dst` (req), `message` (req, "max chars: 160") | Examples use 10-digit numbers (`5551234567`). Success shape (S3, **doc only**): `{"status":"success","sms":<id>}`. |
| `deleteSMS` | `id` (req) | destructive; the rail does not call it in v1 |
| `getServersInfo` | `server_pop` | list of POPs with hostnames; used only for the calls rail (device hostname such as `london1.voip.ms`), not SMS |
| `getSubAccounts` | `account` (sub account id or reseller client id) | sub account list incl. device settings |
| `getRegistrationStatus` | `account` (req) | related method for the calls rail (not in the brief's list) |
| `getCDR` | `date_from` (req), `date_to` (req), `timezone` (req), `answered`, `noanswer`, `busy`, `failed` (1/0), `calltype`, `callbilling`, `account` | `no_cdr` when empty; the `timezone` here is a required numeric hour offset. Not needed for SMS. |
| `getMMS` | like `getSMS` plus `mms`; `all_messages=1` returns SMS and MMS together | `getMediaMMS(id, media_as_array)` returns the attachments |
| `sendMMS` | `did` (req), `dst` (req), `message` (req, max 2048), `media1` (URL), `media2` (base64 data URI), `media3` (empty) | base64 over GET is limited to roughly 160 kB, 1.2 MB per file over POST; URL submission has no such limit. (S1 sendMMS note, secondary.) Note the S2 library says 1600 chars: **older doc, doc only**. |
| `setSMS` | `did` (req), `enable` (req), `email_*`, `sms_forward*`, `url_callback*`, `webhook*`, `smpp_*`, `sms_sipaccount*`, `dialmode` | not called by the rail; the owner enables SMS per DID in the portal. Useful for facts below. |

### Constants (provisional, Step 5)

| Constant | Value | Basis | Confirm |
|---|---|---|---|
| `SMS_MAX_CHARS` | **160** | `sendSMS` doc text "max chars: 160"; `sms_toolong` status "exceeds 160 characters" (S1, S2: official-derived) | probe not possible without sending; the first real send by the owner may check. **doc only** |
| length unit | **characters as VoIP.ms counts them**; the docs do not say whether that is Unicode scalars, UTF-16 units or GSM-7 septets. Provisional rule: count Unicode scalar values (Rust `chars().count()`), refuse above 160, and treat any non-GSM-7 character as a risk of the provider's own rejection (the `Rejected` path handles `sms_toolong`). No segmenting by the client. | not documented | **doc only**; owner-sent test with an accented/emoji text if the owner agrees |
| over-length behaviour | **rejected** with `sms_toolong`, not split, not truncated | S2 `ERROR_CODES` | **doc only** |
| `SMS_DAILY_LIMIT` | **100** | spec section 5 (web); VoIP.ms's own error string confirms a per-day API SMS limit exists (`limit_reached`) but not the number | **doc only**; the account may differ. Only the first `limit_reached` response shows it for sure. |
| rate limit (per second/minute) | not documented in any source I reached | n/a | **doc only**; client sleeps ≥ 1 s between sends and treats any unknown status as `Unknown` |
| date params `from`/`to` | `yyyy-mm-dd` (date only); `timezone` is a numeric hour offset from -12 to 13; the docs do not say which zone applies when it is omitted (**S3 recollection: US Eastern, the portal default**, unverified) | S1, S2 | **confirm in probe**: send no message, call `getSMS` with `timezone=0`, then `timezone=-5`, and compare returned `date` values; the rail must always pass an explicit `timezone` (0, UTC) and use `last_seen − 1 day` overlap because the filter is day granular |
| returned `date` | `yyyy-mm-dd hh:mm:ss` with no zone marker (S3, unverified), interpreted in the requested `timezone` | S3 | **doc only** |
| GET vs POST | **GET** (see Transport) | S1 | **confirm in probe** |
| number format | request examples are 10-digit NANPA integers; `setSMS.dialmode`: `1` = NANPA (10 digits, no `+1`), `2` = E.164 (with `+1`) | S1 | confirm the DID's `dialmode` (see below); the rail normalizes to 10 digits for `+1` numbers and sends what the DID's `dialmode` requires |
| international SMS | not documented in the reachable text; VoIP.ms's own wiki says SMS is for US/Canada numbers (S3, unverified) | n/a | **doc only**; the rail refuses non-`+1` destinations in v1 unless the probe shows otherwise |
| inbound without polling | URL callback / email / SMPP / webhook per DID (`setSMS`); no push without a public endpoint | S1 `setSMS` | doc only, matches spec 5 |

### Response shapes (fictional values; **doc only**, to be replaced by probe output in Task 6)

Only the envelope and `dids`/`did`/`description`/`routing` are seen in S1's fixtures. All other field names below are recollection (S3) and must be replaced by what the probe returns.

```json
// any failure
{"status":"ip_not_enabled"}

// getIP
{"status":"success","ip":"192.0.2.10"}

// getDIDsInfo (SMS flags: names UNVERIFIED)
{"status":"success","dids":[
  {"did":"4385550100","description":"Test line","routing":"account:100000_example",
   "sms_available":"1","sms_enabled":"1","sms_email_enabled":"0","sms_forward_enable":"0",
   "sms_url_callback_enable":"0"}
]}

// getSMS (field names UNVERIFIED)
{"status":"success","sms":[
  {"id":"1001","date":"2026-12-17 09:30:00","type":"1","did":"4385550100",
   "contact":"4385550101","message":"hello"},
  {"id":"1002","date":"2026-12-17 09:31:10","type":"0","did":"4385550100",
   "contact":"4385550101","message":"on my way"}
]}
{"status":"no_sms"}

// sendSMS
{"status":"success","sms":1003}
{"status":"sms_toolong"}
```

Parser rules until the probe settles it: numeric values may arrive as JSON strings or numbers; tolerate both; ignore unknown fields.

### Pending owner probe (Steps 2–4; not run, needs the owner's explicit yes and keyboard)

Ask first: "May I run `getIP` and `getDIDsInfo` (read-only) against your VoIP.ms account now? You type the API password; it is not stored." Record the answer here: **not asked yet**.

The owner runs each command himself (password via `read -rs`, never in argv or history; `<email>` stays his real address and must not be pasted back into the notes):

```sh
# P1: getIP, POST then GET. Confirms transport and the address to allowlist.
read -rs P; printf %s "$P" | curl -sS --fail-with-body https://voip.ms/api/v1/rest.php \
  --data-urlencode api_username=<email> --data-urlencode api_password@- \
  --data-urlencode method=getIP; unset P
read -rs P; printf %s "$P" | curl -sS --fail-with-body --get https://voip.ms/api/v1/rest.php \
  --data-urlencode api_username=<email> --data-urlencode api_password@- \
  --data-urlencode method=getIP; unset P

# P2: the same two calls with method=getDIDsInfo.

# P3: one getDIDsInfo (GET) from an address not on the allowlist (phone hotspot).
```

| Probe | Must confirm |
|---|---|
| P1 POST vs GET | whether POST yields JSON or a SOAP fault; fixes GET vs POST (**doc only until run**) |
| P1 `ip` | the address allowlisted entry must match; shape of `getIP` |
| P2 | that DIDs list **with SMS status** (exact flag names, `dialmode`, which DID is SMS-enabled), and that the response is JSON with HTTP 200 |
| P3 | the exact `ip_not_enabled` body |
| Step 4 | allowlist entry type in use, whether the owner's DDNS hostname is accepted, re-resolve delay if the address changes ("not observed" otherwise) |
| optional, only with a second explicit yes | `getSMS` (read-only, `from`/`to` today, `timezone=0` vs `-5`) to settle the date and time-zone rule; **no `sendSMS`** unless the owner decides to send himself to his own number |

```sh
# P4: getMMS for one day (read-only; GET). Replace the date with a day that had an MMS.
read -rs P; printf %s "$P" | curl -sS --fail-with-body --get https://voip.ms/api/v1/rest.php \
  --data-urlencode api_username=<email> --data-urlencode api_password@- \
  --data-urlencode method=getMMS --data-urlencode from=2026-12-17 --data-urlencode to=2026-12-17 \
  --data-urlencode timezone=0 --data-urlencode limit=20; unset P

# P5: getMediaMMS for one id from P4 (output may be large: redirect to a file, do not paste it back).
read -rs P; printf %s "$P" | curl -sS --fail-with-body --get https://voip.ms/api/v1/rest.php \
  --data-urlencode api_username=<email> --data-urlencode api_password@- \
  --data-urlencode method=getMediaMMS --data-urlencode id=<mms id> > /tmp/p5.json; unset P

# P6: getCDR for one day, UTC, every disposition.
read -rs P; printf %s "$P" | curl -sS --fail-with-body --get https://voip.ms/api/v1/rest.php \
  --data-urlencode api_username=<email> --data-urlencode api_password@- \
  --data-urlencode method=getCDR --data-urlencode date_from=2026-12-17 --data-urlencode date_to=2026-12-17 \
  --data-urlencode timezone=0 --data-urlencode answered=1 --data-urlencode noanswer=1 \
  --data-urlencode busy=1 --data-urlencode failed=1; unset P
```

| Probe | Must confirm |
|---|---|
| P4 | `getMMS` row fields, media indicator, empty-day status (Task 19 Step 2) |
| P5 | media encoding (base64 vs URL), size, MIME, lifetime on a second call (Task 19 Step 2) |
| P6 | CDR fields, direction, `date` format in UTC, `duration`/`seconds`, `no_cdr` body (Task 19 Step 3) |

**Stop condition (brief):** if the account cannot list DIDs with an SMS status, cannot use `sendSMS`/`getSMS` through REST, or the allowlist rejects the DDNS hostname, stop and report before Task 4. Nothing in the documentation contradicts these three; none is confirmed either. The one documentation finding that bears on them: if the probe shows POST is unusable, the HTTP client must use GET, which puts the API password in the URL, so log redaction in `phone-voipms` is mandatory (not a stop).

### MMS and call-detail records (Task 19)

Spike only (controller ruling S44): Steps 2 and 3 are **not implemented**; no code changed. The official docs were unreachable and no `docs/specs/phone-spike-transcripts/voipms-apidocs*.html` exists, so everything below is S1 (`internal/catalog/methods.json`, fetched from `raw.githubusercontent.com/maxdubrinsky/voipms/main/`) and S2 (`voipms` 0.2.6 wheel, `entities/callsget.py`, `didsget.py`). Both carry **parameters and one-line summaries only; neither documents any response field**. Every response-side fact is therefore **unconfirmed** until the owner probe.

| Method | Parameters (S1/S2, official-derived) | Summary |
|---|---|---|
| `getMMS` | `mms` (one id), `from`, `to` (`yyyy-mm-dd`, default today), `type` (1 received / 0 sent), `did`, `contact`, `limit` (default 50), `timezone` (-12..13), `all_messages` (1 = SMS and MMS, "sms ID must be 0") | "Retrieves a list of MMS messages by: date range, mms type, DID number, and contact." |
| `getMediaMMS` | `id` (one MMS id), `media_as_array` (1 = array, 0 = JSON object, default 0) | "Retrieves media files from the message." |
| `getCDR` | `date_from`, `date_to`, `timezone` (all required), `answered`, `noanswer`, `busy`, `failed` (1/0), `calltype`, `callbilling`, `account` | "Retrieves the Call Detail Records of all your calls." |

Findings, per question in the brief:

| Question | Finding | Confidence |
|---|---|---|
| Media as URLs or base64? | **Not documented.** Two-step shape: `getMMS` lists messages, `getMediaMMS` is a separate call per MMS id returning "media files" (object or array via `media_as_array`). `sendMMS` takes base64 media in the query (S1 README line 131), which hints the media field is base64 too, but that is inference. S3 recollection (unverified): `getMediaMMS` returns base64 content, not a URL. | **doc only** |
| Media lifetime | **Not stated anywhere reachable.** Design assumption: media are fetched once, on click, and stored locally; never rely on being able to refetch. | **doc only** |
| `getMMS` row fields | Not documented. By analogy with `getSMS` (S3 recollection): `id`, `date`, `type`, `did`, `contact`, `message`, plus a media indicator. | **doc only** |
| CDR row direction | **Not documented.** Parameters offer no direction filter (`calltype`, `callbilling`, `account` are lookup ids from `getCallTypes`, `getCallBilling`, `getCallAccounts`, not inbound/outbound). S3 recollection: rows carry `callerid`, `destination`, `description`, `account`, `disposition`, `duration`, `seconds`, `rate`, `total`, `uniqueid`; direction is then inferred from `callerid`/`destination` against the owner's DID, or from `calltype`. | **doc only; infer, confirm by probe** |
| CDR start time and zone | **Not documented.** `timezone` is a required numeric offset and "adjusts time of calls". S3: `date` as `yyyy-mm-dd hh:mm:ss`, no zone marker, in the requested zone. The rail must pass `timezone=0` and treat the value as UTC. Only `date_from`/`date_to` dates filter, so one day is the smallest window. | **doc only** |
| CDR duration | Not documented; S3: `duration` as `hh:mm:ss` and `seconds` as integer. | **doc only** |
| Match to baresip history | Plan rule (peer + start within 60 s) is **plausible but unproven**. Risks: (a) CDR time has second precision and is the provider's leg start (ring start), baresip's is its own clock; (b) VoIP.ms CDR only holds calls that reached the platform, so purely local or failed-to-register attempts never appear; (c) peer must be normalised to E.164 on both sides (`callerid` may be a 10-digit national number with name text); (d) unanswered inbound calls may or may not be present (`noanswer=1` needed). | inference |

Decision for the plan steps, pending the probe:

- **Step 2 (MMS receive):** feasible in shape (list plus per-id media call) but **not buildable yet**: the media encoding, size and lifetime, the media indicator in `getMMS` rows, and the empty-result status are unknown. Nothing changes until P4 and P5 are read.
- **Step 3 (CDR reconcile):** same: direction, time zone, duration and peer formatting must be seen on real rows (P6). If direction cannot be derived reliably from `callerid`/`destination`/`calltype`, record "not supported" and change nothing.

What the owner probe must confirm before any code (added to the pending list above as P4 to P6):

1. P4 `getMMS`, one day: that `status` is `success`, the row field names, whether a media list or only a count/flag is present, whether rows appear with `all_messages=0`; or the status for no MMS (probably `no_mms`; **unknown**).
2. P5 `getMediaMMS` for one id found in P4: whether the payload is base64 or a URL (and if a URL, whether it needs credentials and an expiry), size, MIME field, behaviour of `media_as_array`, and whether a second call later returns the same content (lifetime). Needs an MMS the owner already has; do not ask anyone to send one.
3. P6 `getCDR`, one day, `timezone=0`, `answered=1&noanswer=1&busy=1&failed=1`: the row field names, whether direction exists or can be inferred, the `date` format and whether it matches the known local time of a real call (compare with the baresip history line for the same call), `duration` vs `seconds`, and the `no_cdr` body for an empty day.
4. A byte-level fixture for each (redacted by the owner: numbers replaced by `+1438555xxxx`, no media content) so the client tests use real shapes.

Stop condition: if P4 shows no media in `getMMS`/`getMediaMMS`, record "MMS receive not supported" and Step 2 stays unbuilt; if P6 shows no usable direction or time, record "CDR reconcile not supported" and Step 3 stays unbuilt.

<!-- end of VoIP.ms section -->

---

## baresip

Spike for plan Task 3 (spec section 7.3). Raw netstring transcripts for Task 12 fixtures are in `docs/specs/phone-spike-transcripts/` (see its `README.md`). All runs: loopback only, fictional users, throwaway passwords, a private profile directory per run, no real VoIP.ms account.

### Verdict

**`MIN_BARESIP_VERSION = "1.1.0"`.** 1.1.0 emits JSON events over `ctrl_tcp` and `srtp-mand` works over TLS, so the plan's stop condition does not trigger. The call phase can proceed, but the findings under "Things the app must handle" are binding for Tasks 11-13.

### Version and how it was run (deviation from plan Step 1)

The distro package was not installed (no sudo). The `.deb`s were downloaded with `apt-get download` and unpacked with `dpkg -x` into a scratch directory:

| package | version |
|---|---|
| `baresip-core` | `1.1.0-3build3` (Ubuntu resolute; `baresip -h` banner: `baresip v1.1.0`) |
| `libre1` | `2.0.1-3build1` |
| `librem1` | `1.0.0-3build1` |

Every other runtime library (libopus, libasound, ...) was already on the host; only `libre.so.1` and `librem.so.1` were missing. Differences caused by extraction rather than installation:

- Run with `LD_LIBRARY_PATH=<root>/usr/lib/x86_64-linux-gnu` (libre, librem). An installed package needs no such variable.
- Modules live in `<root>/usr/lib/baresip/modules` (not an arch-triplet directory); the private config sets `module_path` to it. An installed package's default `module_path` is `/usr/lib/baresip/modules`, so the app must still write `module_path` explicitly only if it probes elsewhere.
- CA bundle: `/etc/ssl/certs/ca-certificates.crt` is a host file, not part of the debs; it is the path baresip's own default config template uses, so no difference after a real install.
- `/usr/share/baresip/*.wav` (ring, ringback, busy) are absolute paths and were missing: log lines `play: /usr/share/baresip/ring.wav: No such file or directory`. Harmless; present after a real install.
- `baresip-core` ships the modules (there is no separate module package); the `baresip` metapackage only recommends gtk/x11/ffmpeg/gstreamer extras, which are not needed.

Modules shipped (all of them load; `ldd` clean): `account ctrl_dbus ctrl_tcp g711 g722 g726 opus srtp dtls_srtp menu stdio httpd mqtt aufile ausine auloop alsa portaudio jack oss sndio ice stun turn natpmp presence mwi uuid contact ...` (62 `.so` files).

### Step 2 - private profile, file access, port 0

Minimal `config` (explicit `module` lines only; the audio lines below are for a headless test host, a real profile would name the user's audio module):

```
module_path    <root>/usr/lib/baresip/modules
module         ctrl_tcp.so
module         account.so
module         menu.so        # REQUIRED, see below
module         srtp.so
module         g711.so
module         opus.so
module         aufile.so      # headless: speaker -> file, source <- wav file
module         ausine.so
ctrl_tcp_listen 127.0.0.1:0
audio_player   aufile,<P>/play.wav
audio_source   aufile,<P>/tone.wav
sip_listen     127.0.0.1:<port>
```

- **`menu.so` is mandatory**: without it `ctrl_tcp` answers every command (including `help`) with `{"ok":false,"data":"command not found (help)\n"}` or logs `ctrl_tcp: error processing command (Operation not supported)`. `dial`, `accept`, `hangup`, `hold`, ... are all `menu` commands. `menu` registers no hotkeys on its own (hotkeys come from `stdio.so`, not loaded; no stdin is read).
- `ausine` only supports 48 kHz; with `g711` (8 kHz) the call fails (`ausine: supports only 48kHz samplerate`, `Operation not supported` on `accept`). Use an `aufile` source (any WAV) or Opus.
- **Files opened** (`strace -f -e trace=openat,...`, `HOME=<fake empty dir>`): `/usr/lib/ssl/openssl.cnf`, `<P>/config` (read), `/etc/host.conf`, `/etc/resolv.conf`, `/etc/ssl/certs/ca-certificates.crt` (the `sip_cafile`), `<P>/accounts` (read, **once**, at startup), shared objects. Nothing is created or written in `<P>` by baresip itself (the only files written are those our `aufile` audio config names). **Nothing is opened, looked up or created under `$HOME/.baresip` or `/home/<user>/.baresip`** (grep of the full strace: no match; fake HOME stayed empty).
- **Exception to remember**: if `<P>/accounts` does not exist baresip **creates a template** (`account: creating accounts template <P>/accounts`). The app must create the file (empty is fine) before starting.
- **Port 0 is accepted** (`ctrl_tcp_listen 127.0.0.1:0` binds an ephemeral port) **but the bound port is never reported.** With `-v` the only line is `ctrl_tcp: TCP socket listening on 127.0.0.1:0` (the requested address, not the bound one); at the default log level nothing is printed. There is no usable machine-readable report. baresip also opens a SIP TCP listener (and, with `sip_certificate`, a TLS one) so a process has several listening TCP sockets, and the ctrl socket is the last one opened. **Decision: the app chooses the ctrl port itself** (bind `127.0.0.1:0`, read the port, drop the socket, write it as a fixed `ctrl_tcp_listen 127.0.0.1:<port>`, retry with a new port on failure) and verifies it by connecting.
- Failure mode of a busy fixed port: `ctrl_tcp: failed to listen on TCP 127.0.0.1:25070 (Address already in use)` then `module ctrl_tcp.so: Address already in use`; **baresip keeps running without a control channel**, so the supervisor must treat "cannot connect to the ctrl port within N s" as a failed start and kill the child.
- SIP listen: `sip_listen 127.0.0.1:<p>` opens UDP+TCP `<p>`; with `sip_certificate` the **TLS listener is on `<p>+1`**.
- Stdout is noisy: many blank lines (each key/log refresh), `tls: accept error: (r=-1, ssl_err=1)` for any non-TLS probe of the TLS port, and ANSI colour codes in some `data` strings. Never parse stdout; use the control channel.

### Step 3 - control channel

**Framing:** netstrings, `<len>:<payload>,`, UTF-8 JSON. Same framing both ways. Several frames can arrive in one TCP segment; events are pushed to every connected client unsolicited.

**Request:** `{"command":"<name>","params":"<string>","token":"<any>"}`. `params` is one string (omit if none); `token` is echoed.

**Response:** `{"response":true,"ok":<bool>,"data":"<text>","token":"<token>"}`. `data` is human text (newlines, sometimes ANSI codes in `reginfo`/`uanew` output), not structured. Unknown command: `ok:false, data:"command not found (x)\n"`. Responses and events interleave arbitrarily: match responses by `token`, never by order.

**Event:** `{"event":true,"type":"<TYPE>","class":"<call|register|other|application>","accountaor":"sip:...","direction":"incoming|outgoing","peeruri":"sip:...","id":"<callid>","remoteaudiodir":"sendrecv|sendonly|recvonly","param":"<string>"}`. Not every field is present on every type (register events only have `type,class,accountaor,param`; `CALL_LOCAL_SDP` on an outgoing call has no `id` yet).

**Exact command names (from `help`, in-call commands appear only while a call exists):**

| action | command | params | notes |
|---|---|---|---|
| dial | `dial` | `sip:b@host[:port][;transport=..]` | response `data:"call id: <id>\n"` (id usable to correlate events) |
| accept / answer | `accept` | bare call id | `static_menu.c` `cmd_answer`: `uag_call_find` when the parameter is set; absent, the current or first incoming call. A URI does not match `call->id` |
| hangup | `hangup` | bare call id | `cmd_hangup`: optional call id; a set id that does not match returns not found and does not fall back to the current call. Also rejects an incoming call |
| hold | `hold` | bare call id | `dynamic_menu.c` `cmd_call_hold`, registered as `hold`. Same optional call-id rule. Event is `CALL_REMOTE_SDP` |
| resume | `resume` | bare call id | `cmd_call_resume`, registered as `resume`. **`ok:false` / `Invalid argument` is unreliable**; confirm via the event |
| mute | `mute` | - | toggle; response data `\ncall muted\n` / `\ncall un-muted\n` |
| DTMF | **`sndcode`** | digits, e.g. `23#` | there is no `dtmf` command; digits `0-9*#`; remote sees one `CALL_DTMF_START`/`CALL_DTMF_END` pair per digit |
| create account | `uanew` | account line | see Step 5 |
| delete account | `uadel` | **full aor** `sip:alice@127.0.0.1:25060` (short `alice@host` fails: `No such file or directory`); `uadelall` too | sends unregister (`UNREGISTERING`) |
| registration info | `reginfo` | - | text table with ANSI codes: `OK`, `zzz` (not registered yet / regint=0), `FB-ERR` |
| quit | `quit` | - | events `SHUTDOWN` (class application, with accountaor) then `EXIT`; response `data:"Quit\n"` |
| other | `help`, `callstat`, `listcalls`, `uafind`, `dnd <true|false>` (`1` is rejected), `reinvite`, `transfer`, `line`, `answermode`, `options` | | |

**Events observed (all in the transcripts):**

| event | when | `param` | other |
|---|---|---|---|
| `REGISTERING` | account (re-)registering | - | class `register` |
| `REGISTER_OK` | 200 | `"200 OK"` | |
| `REGISTER_FAIL` | 403 from registrar | `"403 Forbidden"` | account then shows `FB-ERR` in `reginfo` |
| `UNREGISTERING` | `uadel`/`uadelall` | - | |
| `CALL_INCOMING` | INVITE received | peer URI | `id` = call id, `direction:"incoming"` |
| `CALL_RINGING` | 180 received (caller side) | peer URI | |
| `CALL_ANSWERED` | 200 (caller side) | peer URI | also re-sent on re-INVITE answers |
| `CALL_ESTABLISHED` | call up (both sides) | peer URI | |
| `CALL_RTPESTAB` | first RTP | `"audio"` | class `other` |
| `CALL_LOCAL_SDP` / `CALL_REMOTE_SDP` | offer/answer | `"offer"` / `"answer"` | class `other`; `remoteaudiodir` changes on hold |
| `CALL_RTCP` | every few seconds | `"audio"` | `rtcp_stats` object; **noisy, ignore** |
| `CALL_DTMF_START` / `CALL_DTMF_END` | digit received | digit (END has no param) | |
| `CALL_CLOSED` | call over | **reason string** | see below |
| `SHUTDOWN`, `EXIT` | `quit` | - | |

`CALL_CLOSED` reasons seen: `"Connection reset by user"` (local hangup after established), `"Connection reset by peer"` (remote hangup after established), `"486 Rejected"` (callee `hangup` before answering), `"486 Busy Here"` (callee busy), `"Protocol error"` (TLS verification failure), `"488 Not Acceptable Here"` (SRTP mismatch). The reason is free text, not a code field: match on the leading number when present.

A callee account created with `regint=0` answers a call addressed to **any user part** on its port (the request-URI user was not checked: a call to `sip:zzz@...` rang the `b` account).

**Non-TCP control modules:** shipped control modules are `ctrl_tcp`, `ctrl_dbus` (needs a session D-Bus; loads, not exercised), `httpd` and `mqtt`. There is **no unix-socket control module** in 1.1.0. Recorded only; staying on `ctrl_tcp` bound to `127.0.0.1` (any local process can connect: the app must pick a random port per run and bind loopback only).

### Step 4 - TLS + SRTP (two loopback profiles)

B: `sip_certificate <cert+key PEM>` (self-signed P-256, `CN=localhost`, SAN `localhost`/`127.0.0.1`), `;mediaenc=srtp-mand`; TLS port `sip_listen+1`. A dials `sip:b@127.0.0.1:<port>` with account `<sip:a@127.0.0.1;transport=tls>;mediaenc=srtp-mand` (do **not** also put `;transport=tls` in the dial URI: it gets appended twice). Config keys: **`sip_cafile <pem>`** (trust anchor; the generated default config points it at the system bundle) and **`sip_verify_server yes|no`**.

| case | A config | result |
|---|---|---|
| t1 | `sip_verify_server yes`, system CA | **refused**: `tls: verify_handler: err = 18 error_string = self-signed certificate`, `CALL_CLOSED "Protocol error"` |
| t1b | key absent (default), system CA | refused, same (verification is on by default) |
| t2 | `sip_cafile <B's cert>` | **established**, `crypto='1 AES_CM_128_HMAC_SHA1_80 inline:...'` on both legs, `SRTP is Enabled` |
| t3 | `sip_verify_server no` | established with SRTP |
| t4 | A `srtp-mand`, B no mediaenc | refused: `488 Not Acceptable Here` |
| t5 | A none, B `srtp-mand` | refused: `488 Not Acceptable Here` |
| t6 | **UDP**, both `srtp-mand` | **established** (SDES keys carried over unencrypted UDP) |
| t7 | cert `CN=wronghost.example.com` trusted via `sip_cafile`, A dials `127.0.0.1` | **established**: **the hostname/IP is NOT checked against the certificate** |

Conclusions for the app:
1. `srtp-mand` over TLS works; certificate chain verification works and is controlled by `sip_verify_server` + `sip_cafile`. Keep `sip_verify_server yes` and never emit `no`.
2. **`srtp-mand` does not require TLS** (t6). The SDES keys travel in the SDP, so SRTP is only confidential if the signalling is TLS. Measured on the installed 1.1.0: `;transport=tls` inside the account URI selects the REGISTER transport (TLS to 5061, no UDP/TCP SIP). The same account without that parameter emits a UDP REGISTER, including when `sip_trans_def tls` is set. `sip_trans_def` only sets the default `uri_match_transport` uses for an outbound peer URI with no transport parameter. The generated profile writes both, and loads `srtp.so` before `account.so` because account.so resolves `mediaenc` at load time.
3. **No hostname verification** (t7): any certificate that chains to the trusted CA is accepted for any server name. With the system CA bundle that means any publicly trusted cert. To pin VoIP.ms, set `sip_cafile` to a bundle containing only the CA that signs the VoIP.ms SIP/TLS endpoint (to be fetched/pinned by the app) rather than the full system store, or accept the residual risk and document it.
4. `callstat` output includes the SRTP master keys (`crypto='...inline:<key>'`): never call or log `callstat`.

### Step 5 - password handling

- **`uanew` over the control channel works** with `auth_pass` inline: `{"command":"uanew","params":"<sip:alice@127.0.0.1:25060>;auth_user=alice;auth_pass=spike-pass-123;regint=60;outbound=\"sip:127.0.0.1:25060\"","token":"r1"}` gave `REGISTERING` then `REGISTER_OK`; the registrar saw a proper digest `Authorization` (response matched MD5(user:realm:pass)). The password is therefore never written to disk by baresip.
- **But the `uanew` response echoes the full account line including `auth_pass`** in `data` (`Creating UA for <sip:alice@...>;auth_pass=spike-pass-123;... ...`). The app must never log, trace or store this response body (redact `data` for `uanew`). `reginfo`/`listcalls` output shows only `sip:user@host`.
- **stdout/stderr at default log level never contained the password** (grep for the password over stdout of every run: 0 hits, including the run where the account came from the `accounts` file). The account line is not printed. A SIP trace (`-s`) or verbose mode was not used for this check and may print the REGISTER (digest only, no clear password) - do not enable them.
- **`accounts` is read exactly once, at startup** (strace: a single `openat` of `<P>/accounts`). It was not re-read on the periodic re-registration (`regint=12`, three refreshes observed): after rewriting the file with a different `auth_pass` the refreshes kept using the original in-memory password digest. Network-change re-reads were not simulated (no interface change), but no further `openat` of the file was observed over 30 s. So: pass accounts with `uanew` after startup, keep `accounts` empty, and re-send `uanew` (after `uadel`) to change a password. Account changes require an explicit `uadel` + `uanew`.

### Step 6 - decision

- `ctrl_tcp` JSON events: present in 1.1.0. `srtp-mand` over TLS: works. **`MIN_BARESIP_VERSION = "1.1.0"`**; no install hint beyond the distro package (`baresip-core` provides binary and modules; `baresip` metapackage not needed) is required.
- Things the app must handle: (a) mandatory `menu.so` + explicit module list; (b) app-chosen fixed ctrl port, verify by connecting, kill on failure; (c) pre-create `accounts`; (d) force TLS and keep `sip_verify_server yes`; consider pinning the CA; (e) redact `uanew` responses, never use `callstat`; (f) key on `token` for responses and ignore `CALL_RTCP`; (g) `resume`'s `ok:false` is unreliable; (h) `CALL_CLOSED` reason is free text.

### Environment hygiene

Every run used `HOME=<scratch>/home` (stayed empty) and `-f <private profile>`. `/home/<user>/.baresip` does not exist before or after. All baresip processes were killed (checked with `pgrep`).

<!-- end of baresip section -->
