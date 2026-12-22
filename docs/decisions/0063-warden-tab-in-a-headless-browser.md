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
- **Linux only, not in a Flatpak**, where the browser cannot be kept away from the host's desktop. Elsewhere no rail item and no settings page are offered.
- **Test certificate.** The demo trusts one extra certificate key (`RUSTY_WARDEN_TEST_SPKI`) only for an `https` address on this computer. A real run never does.

## Consequences

The web vault works as served, including the server's private invitation links and Secrets Manager screens, with no cryptography in Teams. Costs: a second Chromium (a few hundred MB while the tab has been opened); the browser's own pop-ups (tooltips, right-click menu) do not appear, and its one native drop-down is drawn by Teams; passkeys and hardware keys do not work. The surface page is reusable by other tabs that show another program's picture. Not doing: autofill for Teams or other apps, changes to `rbw` or `keywarden`, and any change to `warden-worker`.
