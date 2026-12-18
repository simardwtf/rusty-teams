---
status: proposed
date: 2026-12-18
superseded-by:
---

# ADR 0062: MailCraft stays a separate program that Teams drives

## Context

The owner reads mail in MailCraft, a separate desktop mail client. Teams should open it, show its unread count and hand it a Teams file to email. The options were: bundle or install MailCraft with Teams, build mail into Teams, or treat MailCraft as an external program and talk to it over its loopback control channel (JSON lines on `127.0.0.1`: one request and one reply per line, in MailCraft's own `id`/`method`/`ok` shape, guarded by an HMAC proof from a key file in MailCraft's config folder). Plain `mailto:` alone cannot attach a file.

## Decision

MailCraft stays a separately installed program. Teams never bundles, downloads or installs it; it only detects it and starts it.

Teams starts MailCraft with `--control 7991` by default, so the badge and attachments work. A setting turns this off. While it is on, any process running as the same user that can read the key file can also drive MailCraft's control channel; MailCraft already allows that by design when `--control` is set.

Teams connects as the owner's script: it answers MailCraft's HMAC proof, then calls only the methods in a fixed allowlist (`ALLOWED_METHODS`: the auth handshake, `app.status`, `engine.commands`, `folder.list` for the unread count, `mail.new` with the file name as subject, `compose.attach`, `compose.popOut`, `ui.focus`). Nothing that sends, deletes or moves mail is on the list. Teams never sends mail; the owner does, in MailCraft.

Three levels, chosen by what the running MailCraft supports:

- **A**: attach the file to a new draft through the control channel, and show the unread badge.
- **B**: open `mailto:` without the file, and save the file to Downloads without overwriting an existing file, so the owner attaches it by hand.
- **C**: detection, launcher and setup card only.

The spike gave Level A on MailCraft 0.18.0. The Flatpak build cannot read the folder Teams stages the file in (its sandbox only grants Documents and Pictures), so it gets Level B for attachments; launcher, badge and `mail.new` still work there.

## Consequences

Teams holds no mail credentials and no mail data. The control key file is a local IPC key: Teams reads it fresh for each connection and never stores, caches or logs it. MailCraft updates on its own schedule; a MailCraft that changes its control methods drops Teams to Level B or C instead of breaking it. The badge only appears while MailCraft is running with control on. We are explicitly not adding a mail client, a mail account setting or any send path to Teams.
