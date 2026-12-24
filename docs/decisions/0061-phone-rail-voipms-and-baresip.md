---
status: proposed
date: 2026-12-18
superseded-by:
---

# ADR 0061: The Phone rail uses VoIP.ms and a baresip sidecar

## Context

The client should also handle a phone number: SMS and calls. Teams Phone needs a licence and is out of scope upstream, so the number comes from an external provider, VoIP.ms first. Design: `docs/specs/2026-12-17-phone-voipms-design.md`. Facts measured before coding: [spike notes](../specs/2026-12-17-phone-voipms-spike-notes.md).

The options on the table:

- Calls: an in-process SIP/RTP stack (PJSIP or a Rust one), the Teams libwebrtc engine, or an installed baresip driven by the app. libwebrtc dropped SDES-SRTP, which VoIP.ms encrypted SIP requires. A linked stack means owning SIP, RTP and codecs.
- Inbound SMS: a VoIP.ms URL callback or polling `getSMS`. A callback needs a public address, which a desktop app usually does not have.
- Storage: the shared Teams cache or a database of its own.
- Password to baresip: write it into the accounts file and strip it afterwards, or pass it over the control channel.

## Decision

- **External provider rail.** A `phone-core` provider trait, VoIP.ms the first backend (`phone-voipms`), so another provider needs no UI change.
- **baresip sidecar.** The app supervises an installed baresip (at least `MIN_BARESIP_VERSION`, 1.1.0) in a private profile, never `~/.baresip`. It is detected, not bundled. SIP over TLS with mandatory SRTP.
- **Polling, not webhook.** `getSMS` is day-granular, so each poll asks from the date of the last seen message minus a 1 h overlap, in UTC, to today, and deduplicates by provider id. Windows are at most 92 days. A window that returns the limit (1000) is bisected by day until each part returns fewer, so the provider's default limit of 50 never drops a message.
- **Own database.** `phone.db` (`phone-store`) with its own migrations and a `phone_settings` table. No upstream schema or settings file changes. Sends move `queued → sending` by compare-and-set only; an answer that may or may not have sent is `unknown` and is never retried on its own.
- **Emergency block at three gates.** The emergency list (911, 933, 988, 112, 999, 000, 110, 119, 118, 100, 101, 102, 108, 15, 17, 18; whole number or after a 1-3 digit country code or exit prefix, failing closed on malformed spellings) is refused when the number is typed (`Dialable::new`), in the dial pad, and in the dial command sent to baresip. The app never claims emergency support.
- **`ctrl_tcp` trust boundary.** The control port binds `127.0.0.1` only. The app picks the port (bind port 0, read it, release, write it into the config). Before it sends anything secret it runs a secret-free probe, so a squatter on that port sees nothing. "Ready" is a TCP connect within 5 s; baresip prints no ready line.
- **Password handling as built.** The SIP password goes over the control channel with `uanew` after the connect and again after every restart. The accounts file stays empty and never holds `auth_pass` (not the file-then-strip path). The `uanew` response is redacted and not stored, the encoded buffer is zeroized after the write, `callstat` is never sent, and registered secrets are scrubbed before `redact_secret_text`. Credentials live in the OS keyring only.
- **Server CA pin.** `sip_cafile` is an app-shipped PEM of the Let's Encrypt / ISRG hierarchy seen on the VoIP.ms SIP servers (origin and update steps in `crates/phone-sip/certs/README.md`); `sip_verify_server` stays yes. A chain failure fails closed and the setup card says "server certificate changed".
- **The user chooses the account for calls.** Sub account, default number and SIP server are picked from lists VoIP.ms returns (`getSubAccounts`, `getDIDsInfo`, `getServersInfo`), stored in `phone_settings` and never guessed from the numbers. Calls register as the chosen sub account only. While one is missing, the Phone panel shows the setup card with the three selects, until "Texts only for now"; texting needs none. The default number is preselected in New message only when it has SMS on, and is the header number without a selected conversation. Design: `docs/specs/2026-12-23-phone-account-choice-design.md`.
- **Call ids as built.** An incoming call carries the provider's SIP Call-ID (`<32 hex>@192.0.2.10:5061`), so `CallId` accepts 1 to 512 bytes of printable ASCII without spaces. A call event whose id is still refused is logged by event type only, never the id.
- **Registration as built.** The account registers every 300 s (`;regint=300`), the interval VoIP.ms recommends. baresip's default of 3600 s outlasts the 900 s after which its SIP library closes a silent connection, which leaves an app behind NAT unreachable while it shows "registered".
- **baresip ends with the app.** On Linux baresip is started with `PR_SET_PDEATHSIG` = `SIGKILL`, by a thread named `phone-spawner` that lives as long as the process: the signal follows the thread that forked, and tokio threads end while the app runs. On exit `exit_now` calls `_exit(0)` on Unix, because the exit handlers of the graphics driver can hang after the display server died. The worker gets `Command::Quit` from the app-quit hook and the app waits up to 3 s for it (`phone::finish`: `main` after the event loop returns on Linux and Windows; the quit hook itself on macOS, where the loop never returns; untested on macOS), so a call is hung up and the registration removed before the process ends.
- **Provisional, pending the owner probe.** The `Transport::{Get, Post}` switch defaults to GET (the Task 2 source); it flips after the owner's read-only probe. MMS receive and CDR reconciliation are deferred to the same probe: their response shapes are known only from secondary sources.

## Consequences

- No SIP stack to maintain, and encrypted calls work. The user installs baresip; the setup card says how. Linux is verified, macOS best-effort, Windows compile-only.
- SMS never waits for the call stack: the Messages section works with baresip missing or unregistered.
- Residual risk: baresip 1.1.0 does not check the server name against the certificate. The pin limits trust to the VoIP.ms CA chain, but any certificate that chain issues for any host would be accepted. A CA rotation breaks calling until the pin is updated, by design.
- The password exists briefly in app memory and in baresip's memory; baresip holds it for the registration. A local process running as the same user that reads memory is not defended against.
- Inbound SMS arrive with polling delay, and the account sees one request per poll interval.
- Upstream edits stay registration-only (rail item, module declarations, a worker hook), which keeps rebases small. It shares those registration files with the omp workspace project.
- Not done: emergency calling, group messaging, voicemail, recording, MMS receive, CDR reconcile, Windows support claims.
