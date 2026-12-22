---
status: proposed
date: 2026-12-22
superseded-by:
---

# ADR 0063: The Warden tab shows the web vault from a private headless browser

## Context

The owner runs `warden-worker`, a Bitwarden-compatible server that serves its own patched web vault. They want the vault inside the Teams window. Teams has no use for the vault's contents. Three ways were on the table:

- **Embed a webview widget.** Not possible here: the repo's `webview` crate is Windows only, and a Wayland window cannot host another toolkit's surface.
- **Rebuild the vault screens natively.** All of Bitwarden's cryptography and every screen again, with no gain for one user.
- **Run the real web vault in a headless Chromium that Teams drives, and show its picture.**

## Decision

The third. A Warden rail item appears once Settings → Warden holds a server address. Opening it starts a headless Chromium-family browser on a debugging pipe (`--remote-debugging-pipe`, no port, even when `TEAMS_DEBUG_PORT` is set). Teams shows the browser's pictures in a surface page and sends the window's mouse, keys, text and clipboard paste back to it.

- **One origin.** The browser may show only the configured server. Other top-level navigations are refused; `https` links open in the system browser, other schemes are dropped. The address is `https`, or `http` on this computer only. The demo accepts only an address on this computer.
- **Nothing of the vault in Teams.** No vault data is read, decrypted, cached, logged or searched. Typed text, pasted and copied text and page addresses never reach a log. The Teams MCP server and the OMP panel have no tool for the tab.
- **Own profile.** `<account data folder>/warden-browser`, mode 0700, holds the web vault's own session and encrypted data, as a normal browser would. Chromium's password saving and keyring are off. The server address sits in a small private file (`warden-address`) beside it, not in the cache database, so signing out of Teams leaves both alone. The demo keeps its profile in a throwaway folder and the address in memory. "Forget this device" refuses to delete while another browser holds the profile. "Forget this device" stops the browser, waits until it is gone and deletes that folder and its `.downloads` and `.lock` siblings, nothing else.
- **One browser at a time.** A second session on the profile is refused by a lock. A new page, a retry and a forget each wait for the previous browser to be gone. The browser starts when the tab is first drawn, never blocks the interface, and stops when Teams quits (the quit waits for it up to a few seconds).
- **Copying.** Text the page copies goes to the system clipboard marked secret and is cleared after 30 seconds if still there. Where the desktop cannot mark it, the copy is cleared when the Teams window next has focus after that, and the tab says so. The clipboard is read only when the user presses paste with the tab focused.
- **Screen sharing.** While Teams shares a screen or window, the tab is covered, with a button to show it anyway.
- **No Google background traffic.** The browser contacts Google on its own (time, optimization hints, sign-in) whatever its background-networking switches say, so it starts with `--host-resolver-rules`: `google.com`, `googleapis.com`, `gstatic.com`, `gvt1.com`, `googleusercontent.com` and their subdomains do not resolve, except the vault's own host (excluded first, so a vault served from one of these domains still works). Other hosts the web vault uses stay reachable.
- **Linux only, not in a Flatpak**, where the browser cannot be kept away from the host's desktop. Elsewhere no rail item and no settings page are offered.
- **Test certificate.** The demo trusts one extra certificate key (`RUSTY_WARDEN_TEST_SPKI`) only for an `https` address on this computer. A real run never does.

## Consequences

The web vault works as served, including the server's private invitation links and Secrets Manager screens, with no cryptography in Teams. Costs: a second Chromium (a few hundred MB while the tab has been opened); the browser's own pop-ups (tooltips, right-click menu) do not appear, and its one native drop-down is drawn by Teams; passkeys and hardware keys do not work. The surface page is reusable by other tabs that show another program's picture. Not doing: autofill for Teams or other apps, changes to `rbw` or `keywarden`, and any change to `warden-worker`.

## Measured (2026-12-22, `--demo` against a local copy of warden-worker, fake `@example.test` account)

Run on a private headless sway (wlroots, data-control) with its own runtime folder, a temporary `HOME`, `TMPDIR` and `XDG_*`, and a private D-Bus bus whose only service was a stand-in for the file-chooser portal. The app ran under `strace -f`.

- **Journey in the real app.** Sign-in with master password and authenticator code (three times, each on a fresh demo profile), add a login (name typed with é à ç and a ^ dead key + e), copy password and one-time code (the copied code matched an independent TOTP), upload a 4096-byte attachment and download it again (SHA-256 identical), create a text Send and copy its link, create an organization, open Secrets Manager, create a secret and copy its value, paste accented text from the system clipboard into a vault field, Forget this device.
- **Copying.** Every copy (password, one-time code, Send link, Secrets Manager value) put `x-kde-passwordManagerHint = secret` next to the text. With the window not focused the clipboard was empty 29.6 s after polling began (polling began about 0.8 s after the copy, every 0.25 s): the clear runs at 30 s. A copy of something else made 0.5 s after the secret was still there 35 s later (left alone).
- **Keys.** A named key (Tab, Backspace) sent with a press and release in the same millisecond is dropped by the page; with 2 ms between them it works. A real keyboard never does that.
- **Forget this device.** About 5 s from the second click to "This device was forgotten"; the browser processes ended, the profile, `.downloads` and `.lock` were gone, and the tab then started a new browser on an empty profile (log-in page). A quit with the window close ends the app with status 0, no browser left, the demo folder removed.
- **Processes.** 15 browser processes while the vault was open.
- **Network.** No TCP listener from the browser: its only `listen` is the unix `SingletonSocket` in its temporary folder. Teams itself listens on loopback for its MCP server (and one other loopback socket), as it always does. The browser nevertheless contacts Google on its own (`clients2.google.com`, `optimizationguide-pa.googleapis.com`, `accounts.google.com`, `www.google.com`), also on `about:blank`, despite `--disable-background-networking --no-pings --disable-component-update`; the extra `--disable-features` entries that were tried silenced two of the four. Fixed by the resolver rules above: a run of the real browser on `about:blank` and on the fixture afterwards resolved and connected to no Google host (the only remaining connect is Chromium's UDP IPv6 reachability probe to the literal `2001:4860:4860::8888`, no name lookup, no data).
- **Writes.** Everything written was under the temporary `HOME`, `TMPDIR` or the file the user chose, apart from `$XDG_RUNTIME_DIR/dconf/user` (dconf's shared memory, opened read-write by GIO) and `/dev/null`, `/dev/udmabuf` (GPU) and the browser's own `/proc/<pid>/oom_score_adj` and `clear_refs`. Chromium also tried `/dev/bus/usb/<bus>/<dev>` read-write for a USB camera and was refused.
- **Secrets on disk.** Neither the typed master password, the copied password, the Secrets Manager value, the typed Send text nor the authenticator key was found in any file written (profile, cache, logs, strace output). The only hit was the string `JBSWY3DPEHPK3PXP`, a constant inside the web vault's own JavaScript bundle.
