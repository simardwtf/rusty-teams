# Task 1 report: Gate

Status: DONE_WITH_CONCERNS. **GATE PASS** (every spec 7 item works; p95 33.3 ms at 1280x800 scale 1, limit 100 ms).

Full evidence and method: `spikes/warden-gate/README.md`. Raw results: `/tmp/warden-gate/final/run-s1/result-s1.json`, `run-s1.5/result-s1.5.json`; frames in the `shots/` folders (outside the repo).

## Deciding numbers
- Latency, 1280x800 scale 1, 190 samples: p50 22.5 ms, p95 33.3 ms, max 37.6 ms (keys p95 25.1, clicks 34.2, hover 20.8); PNG decode +4.6 ms p95. Load average about 2.0-2.5 on 16 cores.
- Scale 1.5 (1920x1200 frames, needs launch flag): p95 81.5 ms, max 93.1, decode p95 17.1 ms: passes but with little margin.
- Copy: password, username, TOTP code, generator, Send link and Secrets Manager value all captured exactly; the vault uses `execCommand('copy')` + `copy` event, never `navigator.clipboard.writeText`.
- Second factor sign-in, Send, attachments both ways (byte-identical), Secrets Manager project+secret, paste/accents/dead keys: pass.

## Concerns for the controller (details in README "Findings that change the plan")
1. The vault refuses http API URLs even on loopback, so spec 6.2/6.5 "http only for loopback" and `--demo` need an https loopback front with a trusted cert. The gate used a TLS proxy, `--host-resolver-rules` and `--ignore-certificate-errors`.
2. One native `<select>` (Tools > Export) is not drawn in the picture; Teams must draw it (keyboard choice works, options readable from DOM). Org member/collection dialogs were not crawled.
3. Screencast ignores emulated DSF; HiDPI needs `--force-device-scale-factor` at launch (restart on scale change).
4. Copy capture needs an injected page hook (execCommand is invisible to CDP).
5. `target=_blank` creates a new page target that Teams must close and route to the system browser.
6. Not driven: org member invites/collections/sharing, SM machine accounts/tokens, File Sends, real desktop presentation, GPUI render path.

## Deviations
- `scripts/warden-fixture.sh` shims `python` -> `python3` (the fixture calls `python`) and refuses a busy port 18787.
- Fixture ran from a copy (rsync without `.git`/`target`); the owner's checkout was only read.
- Nothing touched the owner's vault, rbw, keyring, browser profiles or running apps; temp HOME/profile under `/tmp/warden-gate/`.

## Fix round 1
- `scripts/warden-fixture.sh`: refuses a directory containing `.git` (checked: the worktree is refused, exit 1); exports `CLOUDFLARE_CF_FETCH_ENABLED=false`; no mktemp shim (fails with a message if `python` is missing); fails if `ss` is missing; kills the node process on the 60 s timeout.
- `gate.mjs`: latency step throws unless all 120/40/30 samples saw a changed frame; absolute home path replaced by `$WARDEN_WORKER_DIR`.
- README: result line says every spec 7 item passes with the native select drawn by Teams (spec 8); click latency is "first visual response"; run line uses `WARDEN_WORKER_DIR` without `.git`.
- Checked: `bash -n`, `node --check gate.mjs`, `.git` refusal. Gate not rerun. Note: with the shim gone, the fixture now needs a real `python` on PATH (this machine has only `python3`).

- Follow-up: the python->python3 shim is back, in a mktemp dir removed by an EXIT trap once the script ends; ran against the fixture copy, `/api/config` answered, fixture stopped, nothing listens on 18787.
