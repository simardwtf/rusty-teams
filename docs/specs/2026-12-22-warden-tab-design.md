# Warden tab: your Bitwarden-compatible web vault inside Rusty Teams

Status: draft for approval, 2026-12-22. Target: the owner's fork. Branch `warden-tab`, from `combined`.

## 1. Intent

The owner runs `warden-worker`, a Bitwarden-compatible server on Cloudflare Workers that serves its own patched web vault (private invitation links, Secrets Manager screens). They want "a full warden integration" inside Rusty Teams, and chose a **vault tab**: the server's own web vault shown inside the Teams window. Teams does not use the vault for anything else.

## 2. Goals

1. A "Warden" rail item opens the web vault inside the Teams window. No other window appears.
2. Everything the web vault does works there: sign-in with one-time-code second factor, items, one-time codes, generator, organizations and collections, Sends, attachments, Secrets Manager.
3. Copying a password, username or code reaches the system clipboard. Pasting works. Accented typing and dead keys work.
4. Attachments can be uploaded and downloaded through Teams' own file prompts.

## 3. Non-goals

- Teams reads, decrypts, searches or caches no vault data. No encryption code in Teams.
- No autofill of other apps or of Teams' own sign-ins. No change to `rbw` or `keywarden`.
- No native re-design of the vault screens. It looks like the web vault.
- No passkeys or hardware keys. Linux only; the rail item is hidden elsewhere.
- No change to `warden-worker`.

## 4. Anti-goals (failure even if it works)

- The vault browser is reachable by another program over a network port.
- The vault browser shows a page from any origin other than the configured server.
- Typed text, copied text, page pictures or full page URLs end up in a log, a diagnostics bundle or a file written by Teams.
- An agent (the Teams MCP server or the OMP panel) gets a tool that reads or drives the vault tab.
- A copied password stays on the clipboard indefinitely.
- The vault is visible to others because the owner shares their screen from Teams without noticing.

## 5. Approaches

| | Approach | Verdict |
|---|---|---|
| **A** | Headless Chromium that Teams drives over `--remote-debugging-pipe`; Teams shows its picture and forwards input. | **Chosen.** Runs the real web vault unchanged, on Wayland, with no new dependency. |
| B | Embed a webview widget in the window. | Not possible here: the existing `crates/webview` is Windows only, and Wayland cannot place another toolkit's surface inside this window. |
| C | Rebuild the vault screens natively. | Rejected for now: Bitwarden cryptography and every screen again. |

## 6. Design

### 6.1 Parts

```
crates/surface      no GPUI: the "embedded surface" types (input in, frames and requests out)
crates/warden       no GPUI: starts Chromium on a pipe, maps CDP to the surface types
crates/app          surface page (GPUI, reusable), Warden rail item, settings page, clipboard, prompts
```

The surface page is written so the MailCraft and editor tabs can use it later with their own helper processes. The prototype on `spike/mailcraft-tab` is a reference only, not code to keep.

`crates/warden` reuses `teams_browser`'s pipe connection and browser lookup. Pictures come from `Page.startScreencast` (PNG, so text stays sharp), only when the page changes. Input uses `Input.dispatch*`, `Input.insertText` and `Input.imeSetComposition`.

### 6.2 Settings and first use

- Settings → Warden: **Server address** (https; http only for loopback), and **Forget this device** (asks first, stops the browser, deletes its profile).
- The rail item appears once an address is set.
- A Chromium-family browser must be installed. Without one the page says so.
- The browser profile is `<account data folder>/warden-browser`, mode 0700, so named accounts get their own. It holds the web vault's own session and encrypted data, as a normal browser would. Chromium's password saving is off.
- The browser starts on first opening the tab and stops when Teams quits. Locking and timeout are the web vault's own settings. Signing out of Teams leaves the vault as it is.

### 6.3 Security

- Only the pipe. No debugging port, even when `TEAMS_DEBUG_PORT` is set.
- Top-level navigation is allowed only to the configured origin. Other `https` links open in the system browser; other schemes are dropped. What the page itself may call is left to the server's own content security policy, as in any browser: blocking more would break the breach reports and the email-alias generator. *(My call.)*
- Keystrokes, including the master password, pass through the Teams process. Teams does not store or log them.
- **Copy:** text the page copies is put on the system clipboard, marked secret for clipboard managers (`x-kde-passwordManagerHint`), and cleared after 30 seconds if it is still there. This uses the data-control protocol, which the owner's COSMIC session offers. On a desktop without it, copy still works, unmarked, and is cleared when the Teams window next has focus after the 30 seconds; the tab says so. *(My call.)*
- **Paste:** the clipboard is read only when the user presses paste while the tab has focus.
- **Screen sharing:** while Teams is sharing the screen, the tab is covered, with a button to show it anyway.
- **Downloads** go to a private temporary folder, then to the place the user picks. Cancelling deletes them.

### 6.4 What the user sees when something fails

No server address: a setup card. Server unreachable or browser crashed: a message with Retry. No Chromium: a message naming what to install.

### 6.5 Testing

`warden-worker`'s local fixture (`tests/org-worker.mjs`, Miniflare on `127.0.0.1:18787`) serves the web vault with fake accounts and no Cloudflare login. Automated and manual tests use it or a static test page. Tests never open the owner's server, vault or keyring. In `--demo`, only a loopback address is accepted.

## 7. Gate before building the rest

The first task drives the real web vault from the local fixture in headless Chromium and checks: text is legible; input to picture at 1280x800 has a 95th percentile of at most 100 ms; copying a password, a one-time code and a generated password can be captured; the web vault's dropdowns and menus appear in the picture; attachment upload and download work. If any check fails, work stops and the owner is told.

## 8. Risks

- The embedding approach is shared with the MailCraft prototype, which the owner has not yet tried on the real desktop. If typing or speed is poor there, it will be here too.
- Headless Chromium does not draw native pop-ups. Missing tooltips and the browser's right-click menu are accepted. If the web vault uses a native select list, Teams draws it. Anything else the vault needs and Chromium does not draw stops the work. *(My call.)*
- The mouse pointer shape must be reported by a script in the page.
- A second Chromium costs a few hundred MB while the tab has been opened.

## 9. Left to the builder

Internal module layout, frame decoding, the error texts' wording (English and German; other complete languages get the English text), and the decision-record number (the next free one).
