---
status: proposed
date: 2026-12-25
superseded-by:
---

# ADR 0064: MailCraft runs in a tab, on a hidden desktop

## Context

[ADR 0062](0062-mailcraft-as-external-program.md) keeps MailCraft a separate program and opens it in a window of its own. The programs used with Teams should be inside the Teams window instead. MailCraft is a desktop program, not a web page, so the browser of [ADR 0063](0063-warden-tab-in-a-headless-browser.md) does not help. The options were:

- **A changed copy of MailCraft with an embedded mode.** A self-built copy has no Microsoft or Google sign-in, needs another name, and has to follow a release every week or two.
- **An installed compositor such as `sway` as the hidden desktop.** It works, but it is one more package to install, and it does not tell the pointer's shape or take dropped files.
- **A small hidden desktop of our own**, built with the `smithay` library.

## Decision

The third. The installed, unmodified MailCraft runs on a Wayland compositor without a screen, in a process of its own (`teams --hidden-desktop`, crate `hidden-desktop`). The tab shows its picture and sends it the mouse, keys and clipboard. This supersedes the "separate window" part of 0062. The rest of 0062 stays: MailCraft is installed separately, Teams never sends mail, and the control channel has a fixed allowlist.

The mail comes first:

- **Nothing starts on a mailbox that is in use.** Teams reads who holds the mailbox's lock from `/proc/locks` and never takes that lock. When it cannot tell, it does not start. The tab says who has the mailbox and starts MailCraft once it is free.
- **One quit is one request to close.** After a save that failed, MailCraft gives in to the next request and leaves without saving. So Teams sends no second request while one is open and the user has not gone on using MailCraft. Teams quits when MailCraft has gone. **Quit now** leaves the waiting to the hidden desktop.
- **Only the user ends MailCraft by force.** The button appears for a MailCraft that a Rusty Teams started and that has held the mailbox for two more minutes. It asks once more, and checks right before the signal that it is still the same process.

The allowlist grows by one method, `app.quit`, for **Move it here**: a MailCraft in its own window is asked to quit and then opens in the tab.

**Settings > MailCraft > Show MailCraft inside Rusty Teams** switches the tab off, which is exactly the behaviour of 0062. The switch is on by default, but starts off on a computer with more than one graphics card, which is not tested. The tab exists on Linux only, not in a Flatpak Teams and not for a Flatpak MailCraft.

The Teams MCP server and the OMP panel have no tool for the tab. It is not covered while the screen is shared, because a MailCraft window would not be either.

## Consequences

MailCraft keeps its sign-in, its settings and its own updates. The same hidden desktop can show other desktop programs later. The costs are a compositor to maintain and a quit that can take as long as MailCraft needs to save. We are explicitly not changing, bundling or installing MailCraft.
