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

**Stop condition (brief):** if the account cannot list DIDs with an SMS status, cannot use `sendSMS`/`getSMS` through REST, or the allowlist rejects the DDNS hostname, stop and report before Task 4. Nothing in the documentation contradicts these three; none is confirmed either. The one documentation finding that bears on them: if the probe shows POST is unusable, the HTTP client must use GET, which puts the API password in the URL, so log redaction in `phone-voipms` is mandatory (not a stop).

<!-- end of VoIP.ms section -->

---

## baresip

(Task 3 writes this section.)

<!-- end of baresip section -->
