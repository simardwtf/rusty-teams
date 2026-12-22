# baresip 1.1.0 spike transcripts

Raw netstring transcripts captured by the Task 3 spike (`docs/specs/2026-12-17-phone-voipms-spike-notes.md`, section "baresip").
All data is fictional (users `a`, `b`, `alice`, `mallory`; loopback; 192.0.2.57 stands for the host's primary address; passwords are throwaway). Format: `<seconds> <dir> <netstring payload without length/comma>` where `>` is client to baresip and `<` is baresip to client. SRTP keys in `callstat` output are ephemeral per-call values.

- `help-no-call-and-uanew.txt` help, unknown command, `uanew` (password echoed in the response), `reginfo`, `uafind`.
- `call-plain-udp-caller-a.txt` / `call-plain-udp-callee-b.txt` full call: dial, ringing, answered, established, hold, resume, mute, DTMF, hangup.
- `call-reject-and-unknown-callee-a.txt` / `call-reject-callee-b-quit.txt` callee rejects (`486 Rejected`), then `quit` (`SHUTDOWN`, `EXIT`).
- `register-ok-fail-uadel.txt` + `fake-registrar-sip.log` REGISTERING / REGISTER_OK / REGISTER_FAIL (403) / UNREGISTERING, `uadel`, `uadelall`; registrar log shows the SIP exchange.
- `fake-registrar-refresh-sip.log` registrar log for the `accounts`-file re-read test.
- `tls-srtp-t1..t7-{a,b}.txt` TLS+SRTP matrix (t1 verify yes + self-signed, t1b default verify, t2 cafile trusts cert, t3 verify off, t4/t5 one side without SRTP, t6 UDP + srtp-mand, t7 trusted cert with wrong CN).
