# Warden tab gate: the real web vault in headless Chromium

Throwaway probe for spec section 7 (`docs/specs/2026-12-22-warden-tab-design.md`). Plain Node scripts, no product code.
Result: **GATE PASS**: every spec 7 item works at 1280x800 scale 1, with the one native `<select>` drawn by Teams as spec 8 provides (details and caveats below). Run on 2026-12-22.

## What it drives

- Fixture: `scripts/warden-fixture.sh` starts `node tests/org-worker.mjs` (Miniflare, `127.0.0.1:18787`, fake `@example.test`
  accounts, no Cloudflare login) from `WARDEN_WORKER_DIR`, a **copy** of `warden-worker` (without `target/`), never the owner's checkout.
  Web vault 2026.6.4 (the patched Vaultwarden Web with Secrets Manager screens), Chromium 159.0.8154.112 (`google-chrome --headless=new`).
- `cdp.mjs`: CDP over `--remote-debugging-pipe` only (fd 3/4, NUL-framed JSON). Checked: no `--remote-debugging-port`, zero TCP listeners owned by the browser processes.
- `page.mjs`: `Page.startScreencast` (PNG, acked per frame), `Input.dispatchKeyEvent/MouseEvent`, `Input.insertText`, `Input.imeSetComposition`,
  `Page.setInterceptFileChooserDialog` + `DOM.setFileInputFiles`, `Browser.setDownloadBehavior` (`allowAndName`, events on).
- `gate.mjs`: the whole journey, writing `result-s<scale>.json` and screencast frames to `/tmp/warden-gate/run/` (outside the repo; temp `HOME`, temp profile).
- `tlsproxy.mjs`: gate-only https front for the plain-http fixture (see "Findings that change the plan", 1 and 2).
- `hook.js`: gate-only script injected with `Page.addScriptToEvaluateOnNewDocument`; reports clipboard writes through a `Runtime.addBinding`.

Run: `export WARDEN_WORKER_DIR=<copy without .git> && scripts/warden-fixture.sh && node tlsproxy.mjs & SCALE=1 node gate.mjs` (the script refuses a directory containing `.git`; `gate.mjs` reads `sharp` from `$WARDEN_WORKER_DIR/tests/node_modules` when set) (fresh fixture per run: a second
registration of the same fake account fails; a TOTP code is accepted once, so the probe waits for the next 30 s step).
The browser is launched with `--host-resolver-rules="MAP vault.example.test 127.0.0.1:18790, MAP * ~NOTFOUND"` and `--ignore-certificate-errors`
(gate only; the vault reaches nothing but the proxy; external hosts such as haveibeenpwned, app-store badges and `github.com` do not resolve).

## Results (all on the fixture, scale 1 unless noted)

| Spec 7 item | Result |
|---|---|
| Account + second factor | Register through the UI, turn on authenticator, log out, sign in with master password **and** one-time code: works. The server supports TOTP only. |
| Text legible | 1280x800 scale 1 frame and 1920x1200 frame (scale 1.5) read well: body text, small print, the TOTP digits. Frames: `/tmp/warden-gate/final/run-s1/shots/legible-*-s1.png`, `.../run-s1.5/shots/legible-*-s1.5.png`. |
| Input to picture, 1280x800 scale 1 | 190 samples (120 keystrokes, 40 clicks opening the New menu (click latency means first visual response), 30 hover moves): **p50 22.5 ms, p95 33.3 ms**, max 37.6 ms. Keys p95 25.1, clicks p95 34.2, hover p95 20.8. Plus PNG decode 4.3 ms p50 / 4.6 p95 (libvips via `sharp`; Teams' decoder will differ). **Pass (limit 100 ms).** |
| Same at scale 1.5 (frame 1920x1200) | p50 46.5 ms, **p95 81.5 ms**, max 93.1 ms; decode 12.2 ms p50 / 17.1 ms p95 (so about 99 ms p95 with decode). Under the limit, but barely; see finding 4. |
| Copy: password, username, one-time code, generator, Send link, Secrets Manager value | All six captured, exact text. Every one is `document.execCommand('copy')` (textarea selection) followed by a `copy` event. `navigator.clipboard.writeText` and `.write` were **not** used by any path. The vault's own "copied" toast appeared each time. |
| Dropdowns and menus in the picture | Drawn: New-item menu, avatar menu, Send row "Options" menu, the item Folder list and Send "Deletion date" list (ng-select style overlays), dialogs and drawers. **Not drawn: the one native `<select>`** (Tools > Export, "File format"); see finding 5. |
| Attachment upload | Click "Choose file" -> `Page.fileChooserOpened` (with `backendNodeId`) -> `DOM.setFileInputFiles` -> Upload: saved. |
| Attachment download | Click download -> `Browser.downloadWillBegin` (suggestedFilename `att-up.bin`) -> `Browser.downloadProgress completed`; file saved under a GUID name in the download folder; bytes identical to the upload (4096 B, compared). |
| Send | Text Send created, row menu "Copy Send link" captured (`.../#/send/<id>`). File Send not tried. |
| Secrets Manager | Reachable: company organization created, `#/sm/<org>/projects` and `/secrets`, project and secret created, value revealed (decrypted in the page) and copied. Machine accounts, access tokens, grants, trash: not driven. |
| Organizations and collections | Only creation of the organization and the Secrets Manager organization shell were driven; member invites, collections and org item sharing were not. |
| Paste, accents, dead keys | `Input.insertText("Pasted Zoë àéü ß ñ")` and `Input.imeSetComposition("^")` + `insertText("ê")` end as exactly that text in the vault's field. |
| Native pop-ups met | JS `alert/confirm/prompt/beforeunload`: none (`Page.javascriptDialogOpening` never fired). File chooser: yes (above). Downloads: yes. `target=_blank` link (avatar menu "Get help"): a new `page` target with an opener appears and navigates to the external URL; Teams must close it and hand the URL to the system browser. Permission prompts, HTTP auth: none seen. The one native `<select>`. Tooltips and the context menu: not drawn (accepted in the spec). |
| Secondary copy path | After `Browser.grantPermissions(clipboardReadWrite)`, `navigator.clipboard.readText()` in headless returned the copied password, so the browser clipboard is real; but nothing signals "a copy happened" without the injected hook. |
| Cost | 11 Chromium processes, about 455-471 MB PSS after the full journey. Chromium also exposes browser-internal `chrome-extension://` service-worker targets. Screencast 17-20 ms frame cadence; browser CPU 0.2 cores while typing/clicking at scale 1 (0.4 at 1.5). |

Load during the measurement: 16 cores; load average 2.0-2.5 before and after at scale 1 (3.7 -> 5.0 at 1.5; other work on the machine); the owner's desktop session was running (other programs, not measured).
Latency is measured in Node as `frame receipt time - time just before sending Input.*`, counting only frames whose PNG bytes differ from the previous one, with the text caret hidden so blinking cannot fake a frame.
It includes Chromium's PNG encode and the pipe, not Teams' decode/upload/paint (decode measured separately above).

## Findings that change the plan

1. **The pinned web vault refuses `http://` API URLs, even on loopback** (`Insecure URL not allowed. All URLs must use HTTPS.`). The spec's "https; http only for loopback" and the `--demo` loopback address cannot talk to this vault as it is. The fixture's own e2e works around it the same way (https name mapped to the fixture). Teams tests and `--demo` need an https front on loopback with a locally trusted certificate (or Teams must map a name itself), which also means certificate handling in Teams' test mode.
2. The Worker builds absolute URLs from the scheme it sees. Behind the gate's proxy it said `http://`, so the attachment upload URL was refused (`Attachment not found`). `tlsproxy.mjs` rewrites `http://vault.example.test` to `https://` in JSON bodies; a real https deployment is not affected.
3. A TOTP code is accepted once per 30 s step; automated tests that sign in twice must wait for the next step. The "breach check" box on account creation calls an external service; the probe leaves it unchecked.
4. **Screencast frames ignore the emulated device scale factor**: `Emulation.setDeviceMetricsOverride(deviceScaleFactor: 1.5)` still yields 1280x800 frames (CSS size), `maxWidth` does not help. Sharp HiDPI frames need the browser launched with `--force-device-scale-factor=<s>` and the viewport override kept at `deviceScaleFactor: 0`; then frames are 1920x1200 for a 1280x800 CSS viewport. The scale is therefore fixed at launch (a scale change means a restart), and frames get 60% bigger: p95 goes from 33 to 82 ms. For a 1280x800-pixel window at 1.5 the page lays out at 853x533 CSS pixels and frames are 1280x800.
5. **One native `<select>` exists** (Tools > Export). Its popup is not in the picture (screenshot: `.../run-s1/shots/native-select-open.png`, closed list only). Keyboard choice works (ArrowDown fired `change`). Teams has to draw its own list from the `<option>`s (readable through the DOM) as the spec's risk section planned. Routes crawled: vault, sends, generator, import, export, preferences, domain rules, account, security keys, devices, reports, password; Import, the item dialogs and the Send drawer use ng-select (drawn). Organization member and collection dialogs were not crawled, so more native selects may exist there.
6. Copy capture needs an in-page hook (or an equivalent) because the vault copies through `execCommand('copy')`, which CDP does not report. The hook here wraps `execCommand`, `Clipboard.writeText/write` and listens for `copy`. The vault keeps working with it, but Teams then runs its own script in the vault's origin: keep it minimal, and note the anti-goal about logging copied text.
7. Teams still has to handle: the new-page target from `target=_blank`, `Page.fileChooserOpened`, download events, and that toasts overlay the top-right of the page (they cover the "New" button for about 5 s).

## Not covered

Real desktop (Wayland) presentation, the GPUI texture path and its latency, sustained scrolling or animation load, screencast behaviour when the window is hidden/resized, session persistence across a browser restart, passkeys/hardware keys (non-goals), and any server other than the fixture.
