<div align="center">

<img src="crates/app/assets/icon/teams-fast-256.png" alt="Rusty Teams logo" width="112">

# Rusty Teams

**A native Microsoft Teams client, written in Rust. Runs on Windows, Linux and macOS. Just sign in.**

[![Rust](https://img.shields.io/badge/Rust-2024-dea584?logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![GPUI](https://img.shields.io/badge/UI-GPUI-c4642d)](https://www.gpui.rs/)
[![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20Linux%20%7C%20macOS-3b3b3b)](#platforms)
[![License: MIT](https://img.shields.io/badge/license-MIT-2ea043)](LICENSE)
[![Discord](https://img.shields.io/badge/chat-Discord-5865f2?logo=discord&logoColor=white)](https://discord.gg/SPQQp3DCH)

[Install](#install) · [Features](#features) · [How it works](#how-it-works) · [Roadmap](ROADMAP.md) · [Discord](https://discord.gg/SPQQp3DCH)

<a href="https://youtu.be/TbThfI_MqEI"><img src="site/assets/img/promo-youtube.jpg" alt="Rusty Teams product tour on YouTube" width="800"></a>

</div>

> [!NOTE]
> Unofficial, not affiliated with Microsoft. It uses the same web APIs as the Teams web app, which can change at any time.

## Install

```sh
# Linux and macOS (recommended)
curl -fsSL https://rusty-teams.app/install.sh | sh

# macOS with Homebrew
brew tap danieldaeschle/rusty-teams https://github.com/danieldaeschle/rusty-teams
brew install --cask danieldaeschle/rusty-teams/rusty-teams

# Nightly build of main
curl -fsSL https://rusty-teams.app/install.sh | sh -s -- --nightly
```

On Windows, run the installer from [Releases](https://github.com/danieldaeschle/rusty-teams/releases). Then sign in with your work account: nothing to register, so it works in company tenants too.

> [!NOTE]
> The macOS app is not notarized yet ([#876](https://github.com/danieldaeschle/rusty-teams/issues/876)), so macOS blocks the first start. Allow it under System Settings > Privacy & Security > Open Anyway.

A nightly updates to newer nightlies and then to the next release. Homebrew installs update with `brew upgrade`.

## Features

<details>
<summary><b>Chats and channels</b></summary>

- Pin order, chat folders, hidden teams, Muted and Meeting chats sections
- Channel posts as in Teams: one card per post, latest replies, inline reply, posts with a subject
- Channel tabs, Shared tab, per-channel notifications
- Read receipts, typing indicator, presence, own status and status message
- Activity feed for messages, @mentions and reactions
- Offline full-text search, `Ctrl+K` switcher

</details>

<details>
<summary><b>Messages and composer</b></summary>

- Send, edit, delete, react, quote-reply, forward, save, pin, @mentions
- Images, files, link previews, GIFs, stickers, Adaptive Cards
- Rich text with Markdown shortcuts, emoji picker, `:thumbsup:`-style shortcodes
- Scheduled send (`Ctrl+Shift+Enter`), drafts survive a restart
- Teams keyboard shortcuts, `Ctrl+.` lists them all

</details>

<details>
<summary><b>Calls and meetings</b> <i>(still unstable)</i></summary>

Expect dropped audio or video, failed joins and crashes. For an important call, keep Teams web or the official app at hand.

- 1:1 and group calls, incoming call toast, missed calls in Activity
- Join meetings from their chat: lobby, roster, speaking indicator
- Video, screen sharing, background blur, live captions
- Organizer controls: admit, mute, pin, spotlight, remove
- Mini window while you read other chats

</details>

<details>
<summary><b>Calendar</b></summary>

- Outlook calendar, optionally merged with Google Calendar accounts

</details>

<details>
<summary><b>Agents (MCP)</b></summary>

- Local MCP server, off by default (Settings > MCP)
- Choose which chats and channels agents can read. With write access, they can also send messages, edit or delete your messages, and add or remove your reactions.
- You review each change by default. You can [skip review temporarily in one chat](docs/agent-actions.md#message-permissions).
- One-click setup for Claude Code, Codex CLI, Copilot CLI, VS Code and Cursor
- Hand a message to a coding-agent CLI from the message toolbar

</details>

<details>
<summary><b>OMP workspace</b></summary>

- The coding agent omp in its own panel ("OMP" in the rail): sessions and history, transcript, tool approval cards, provider sign-ins, models and all omp settings
- omp must be installed on the computer, version 19.7.1 or newer. The app does not include it. Tested with omp 19.8.1 and 19.8.2 and, in part, with 19.7.1 and 19.8.9 ([ADR 0060](docs/decisions/0060-omp-workspace-sidecar.md) says which parts), on Linux only
- Uses its own omp profile, separate from the omp in your terminal, and asks before commands and file changes
- Teams tools for omp are off by default. While they are on, omp asks before every Teams tool call. [ADR 0060](docs/decisions/0060-omp-workspace-sidecar.md) says what this protects and what it does not
- To hand one message to your normal omp instead, add omp as an agent under Settings > Agents. Build with that agent uses `--approval-mode write`: omp can read and write files anywhere you can, not only in the build folder, without asking. The action form says so.

</details>

<details>
<summary><b>Phone (VoIP.ms)</b></summary>

- SMS and calls through your own VoIP.ms number, in a Phone rail beside Teams: conversations, dial pad, incoming-call toast, call history
- Incoming calls show a strip with Answer and Decline at the top of the window on every page, also over dialogs; a click on the desktop pop-up opens the window
- Needs a VoIP.ms account and an installed [baresip](https://github.com/baresip/baresip) 1.1.0 or newer (`MIN_BARESIP_VERSION`); the setup card says what is missing
- No emergency calls: numbers such as 911 and 112 are blocked, use a regular phone
- Linux verified, macOS best-effort, Windows compiles only
- SMS text in notifications is off by default

</details>

<details>
<summary><b>Warden (web vault)</b></summary>

- A Warden rail item shows your Bitwarden-compatible web vault inside the Teams window, once Settings > Warden has the server address ([ADR 0063](docs/decisions/0063-warden-tab-in-a-headless-browser.md))
- Runs the real web vault in a private headless Chromium or Chrome (must be installed); Teams reads and stores nothing of the vault, shows only your server, and the tab is covered while you share your screen
- Copied passwords are marked secret and cleared from the clipboard after 30 seconds; Settings > Warden > Forget this device removes the browser profile
- Linux only, not in the Flatpak build; passkeys and hardware keys are not supported

</details>

<details>
<summary><b>App</b></summary>

- Automatic updates on Windows, opt-in on Linux
- Guest orgs: switch between your home and guest tenants, with unread counts
- Single instance, tray icon
- MailCraft (separate install): rail launcher, unread badge and "Email this file" on chat files, tested with MailCraft 0.18.0 on Linux; not available in the Flatpak build of Teams, whose sandbox cannot reach the host's MailCraft
- On Linux the installed MailCraft opens in a tab of the Teams window ([ADR 0064](docs/decisions/0064-mailcraft-on-a-hidden-desktop.md)); Settings > MailCraft > Show MailCraft inside Rusty Teams brings its own window back. A Flatpak MailCraft always has its own window

</details>

After each call, a pseudonymized call report is saved to the app data folder `call-reports` (newest 30). Settings > Devices turns it off.

## Platforms

| | Windows | Linux | macOS |
|---|---|---|---|
| Supported | x64 and ARM64 | x86_64 on Wayland | macOS 14+ on Apple Silicon only (no Intel builds) |
| Download | `.exe` | `.tar.gz`, AppImage, deb, rpm, Arch package, Flatpak | `.app` |
| Sign-in | Embedded WebView2 | Your browser, headless | Your browser, headless |
| Tray | Yes | StatusNotifierItem | Menu bar |
| Updates | Download in the background, restart when idle | Asks, when installed under `~/.local`. Flatpak does not check | Opens the release page |

<details>
<summary><b>Sign-in on Linux and macOS</b></summary>

- Uses your default browser if it is Chromium- or Firefox-based, else the first one installed: Chrome, Chromium, Edge, Brave, Helium, Vivaldi, Firefox, Zen, LibreWolf, Floorp.
- Settings > General > Teams session browser picks another one.
- The browser runs headless with its own profile and only shows a window when Teams asks you to sign in.
- `--endpoint` connects to a Chrome you started yourself.
- On macOS, if clicking Chrome in the Dock opens no window after Rusty Teams starts, quit both apps and run `open --env TEAMS_CHROME_FIRST=1 -a "Rusty Teams"`. For that run, Rusty Teams starts Google Chrome hidden before its own headless Chrome if Chrome is closed. This can restore personal tabs. The two profiles stay separate.
- On macOS, Rusty Teams starts Firefox, Zen, LibreWolf or Floorp in the background first when that app is closed, so the Dock icon still opens your own browser. This can restore personal tabs. The two profiles stay separate.

</details>

<details>
<summary><b>Linux details</b></summary>

- **X11:** best-effort fallback only, not a supported Linux session. Before working on an X11-only fix, check the [X11 contribution policy](CONTRIBUTING.md#linux-x11).
- **Install:** on first start the app offers to install itself to `~/.local/share/rusty-teams/teams` and add a menu entry. Settings > General can install, replace or remove it. A deb, rpm, Flatpak, Nix or AppImage install brings its own menu entry, so the app neither offers nor shows the install there; a copy installed before can still be removed.
- **Tray:** any StatusNotifierItem host, also from the Flatpak: KDE Plasma natively, GNOME with the AppIndicator extension, a Quickshell bar on Hyprland.
- **Window id:** `rusty-teams`, for window manager rules.
- **Screen sharing on Wayland:** uses the desktop ScreenCast portal (KDE, GNOME, Hyprland).
- **Runtime:** calls need glib.

</details>

<details>
<summary><b>Google Calendar</b></summary>

1. Settings > Calendar accounts > Connect Google.
2. Finish sign-in in the browser. If Google says the app is not verified, choose Advanced, then continue.
3. Pick the home calendar and optional extra calendars to write new meetings to.

Release builds include an OAuth client. To use your own, paste its client ID and secret on the same page. Local builds without a built-in client read `TEAMS_GOOGLE_CLIENT_ID` and `TEAMS_GOOGLE_CLIENT_SECRET`.

</details>

## How it works

Rusty Teams signs you in through a hidden Teams web page and borrows that page's tokens for its API calls.

It never sees your password: the Microsoft session stays in the sign-in browser profile, and Google Calendar refresh tokens go to the OS keyring. The app starts from a local cache, then syncs live over the Teams realtime socket.

```text
┌─ Rusty Teams (Rust) ─────────────────────────────────────────────┐
│                                                                  │
│  app        window: sidebar, conversation, composer, calls       │
│  app-state  session that the window reads and writes             │
│  core       sync engine and the draft model                      │
│  store      SQLite cache and search                              │
│  calling    signaling and libwebrtc                              │
│  graph      Microsoft Graph                                      │
│  chatsvc    realtime, pins, folders, receipts                    │
│  session    requests inside the Teams page                       │
│  mcp        local MCP server                                     │
│                                                                  │
└─────────────────────────────────┬────────────────────────────────┘
                                  │
                                  │  DevTools protocol (CDP)
                                  ▼
┌─ Hidden browser page on teams.cloud.microsoft, own profile ──────┐
│                                                                  │
│  Windows        embedded WebView2 (crate webview)                │
│  Linux, macOS   your browser, headless, over a pipe (browser)    │
│                                                                  │
└─────────────────────────────────┬────────────────────────────────┘
                                  │
                                  │  HTTPS, sent from Rust with the page's MSAL tokens
                                  ▼
┌───────┐  ┌────────────────────┐  ┌──────────┐  ┌────────────────┐
│ Graph │  │ Chat service (ic3) │  │ Presence │  │ Trouter socket │
└───────┘  └────────────────────┘  └──────────┘  └────────────────┘
```

<details>
<summary><b>Sign-in and tokens</b></summary>

1. A hidden browser page loads Teams web with its own profile. On Windows this is WebView2, so single sign-on with the Windows account usually just works. On Linux, an identity broker on the session bus (Intune broker or Himmelblau) provides SSO, so device-based conditional access passes.
2. If Teams asks for a login, the login window shows itself. Afterwards the page stays parked in the background.
3. A small script (`crates/session/assets/fetch.js`) picks the matching token from the page's MSAL cache and refreshes it when needed.
4. Rust sends the requests itself and keeps access tokens in memory only, never logged. The Microsoft session persists in the sign-in browser profile: its MSAL cache is on disk and its cache-key cookie is kept for 90 days (`crates/session/src/msal_key.rs`). `TEAMS_PAGE_FETCH=1` sends everything through the page instead.
5. The Trouter socket is opened from Rust too, so the page can stay parked during a call.

Google Calendar refresh tokens use the OS keyring, keyed by account id; access tokens stay in memory. Existing plaintext Google tokens are removed from calendar metadata only after their keyring write succeeds. If the keyring is unavailable, the existing tokens remain in the private database and migration retries after restart. Inactive organizations keep their legacy plaintext tokens until that organization's calendar accounts are loaded. Connecting a Google account requires an available keyring.

</details>

<details>
<summary><b>Data flow</b></summary>

| Step | What happens |
|---|---|
| Start | The UI renders from the SQLite cache right away |
| Sync | `core` fetches chats and channels from Graph with delta queries, pins and folders from the chat service |
| Live | `chatsvc` keeps the Trouter socket open. An event only says "something changed", the content is then fetched fresh |
| Write | Sends, edits and reactions go out through Graph or the chat service, then the cache updates |
| Search | Local FTS5 index over cached messages |

</details>

<details>
<summary><b>Crates</b></summary>

| Crate | Job |
|---|---|
| `app` | Binary `teams`: main window, sign-in, loaded orgs, quitting |
| `app-state` | Session the window reads and writes: chats, rows, call actions |
| `app-call-model` | Call window state: tiles, roster, stage, captions |
| `app-conversation` | The open chat or channel: messages, posts, reactions, proposals |
| `app-composer` | Message composer, toolbars, attachments |
| `app-call` | Call and meeting windows, pre-join, calls page |
| `app-calendar` | Calendar views, event dialog, meeting proposals |
| `app-sidebar` | Rail, chat and channel list, activity panel, status menu |
| `app-notify` | Notification center, toasts and call cards |
| `app-settings` | Settings dialog |
| `app-agents` | Agents panel, start dialog and settings |
| `app-people` | Profile card, switcher, new chat, chat and channel menus |
| `app-viewers` | Image, video and text viewer, Mermaid diagrams |
| `app-cards` | Adaptive cards and task dialogs |
| `app-widgets` | Shared views that read the app state: avatar, title bar, shortcuts |
| `app-ui-kit` | Shared widgets: message text, layout, settings controls |
| `app-base` | Theme, formatting, diagnostics, images, updater |
| `agents` | Local coding-agent CLIs: profiles, actions, running a prompt |
| `core` | Sync engine, draft model, people ranking, cards |
| `store` | SQLite cache, migrations, search, image file cache |
| `calling` | Native calls: Teams signaling, SDP translation, libwebrtc audio and video |
| `mcp` | Local MCP server |
| `graph` | Typed Microsoft Graph client with batching and paging |
| `chatsvc` | Teams chat service: Trouter realtime, pins, folders, receipts |
| `session` | `Transport` trait, CDP session, in-page fetch |
| `webview` | Hidden WebView2 host (Windows only) |
| `browser` | Chrome lifecycle and watchdog for the CDP transport |
| `cli` | `teams-probe`, a read-only end-to-end check |

</details>

## Build from source

```bash
cargo run --release -p app
```

`cargo run -p app -- --demo` starts with demo data and no account.

<details>
<summary><b>Build dependencies and scripts</b></summary>

Linux needs clang 21+ (from [apt.llvm.org](https://apt.llvm.org) if your distro ships an older one), mold and these libraries:

```bash
sudo apt install clang mold sccache pkg-config libclang-dev libglib2.0-dev libfontconfig-dev \
  libasound2-dev libpulse-dev libva-dev libxkbcommon-dev libxkbcommon-x11-dev libx11-dev \
  libxcb1-dev libxext-dev libxfixes-dev libxdamage-dev libxrandr-dev libxcomposite-dev \
  libwayland-dev libpipewire-0.3-dev
```

Building a macOS `.app` requires the Xcode Command Line Tools and [rustup](https://rustup.rs/). The build script uses `rustup` to add the Rust target for the selected Mac architecture.

| Task | Command |
|---|---|
| Tests | `cargo test` |
| Windows `.exe` from WSL or Linux | `scripts/build-windows.sh crates/app teams` |
| macOS `.app` for Apple Silicon | `scripts/build-macos.sh crates/app teams` |
| macOS `.app` for Intel Macs (unsupported source build) | `MACOS_TARGET=x86_64-apple-darwin scripts/build-macos.sh crates/app teams` |
| Linux packages in `dist/release` (deb and rpm need [nfpm](https://nfpm.goreleaser.com)) | `packaging/linux/package.sh` |
| Against Chrome on a debug port | `cargo run -p app -- --endpoint http://127.0.0.1:9222` |
| Sign-in Chrome with its debug port, for `scripts/*.mjs` (any program on the computer can then drive the session) | `TEAMS_DEBUG_PORT=1 cargo run -p app` |

</details>

## Contributors

Want to help? Start with [CONTRIBUTING.md](CONTRIBUTING.md). [AGENTS.md](AGENTS.md) maps each area to its files.

### Maintainers

<a href="https://github.com/danieldaeschle">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="site/assets/img/maintainers-danieldaeschle-dark.svg">
    <img src="site/assets/img/maintainers-danieldaeschle-light.svg" width="200" alt="Daniel Däschle, creator and maintainer">
  </picture>
</a><a href="https://github.com/d0dg3r">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="site/assets/img/maintainers-d0dg3r-dark.svg">
    <img src="site/assets/img/maintainers-d0dg3r-light.svg" width="200" alt="Joe Mild, maintainer">
  </picture>
</a>

### Everyone who contributed

<a href="https://github.com/danieldaeschle/rusty-teams/graphs/contributors">
  <img src="https://contrib.rocks/image?repo=danieldaeschle/rusty-teams" alt="Contributors to Rusty Teams">
</a>

## License

[MIT](LICENSE)

## Star History

<a href="https://www.star-history.com/?repos=danieldaeschle%2Frusty-teams&type=date&legend=bottom-right">
 <picture>
   <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/chart?repos=danieldaeschle/rusty-teams&type=date&theme=dark&legend=bottom-right" />
   <source media="(prefers-color-scheme: light)" srcset="https://api.star-history.com/chart?repos=danieldaeschle/rusty-teams&type=date&legend=bottom-right" />
   <img alt="Star History Chart" src="https://api.star-history.com/chart?repos=danieldaeschle/rusty-teams&type=date&legend=bottom-right" />
 </picture>
</a>
