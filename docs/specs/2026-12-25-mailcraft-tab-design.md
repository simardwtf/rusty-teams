# MailCraft inside the Teams window

Status: approved and built 2026-12-25.

## 1. What and why

Every app used with Teams should run **inside** the Teams window, not beside it. Today the MailCraft icon starts the installed MailCraft in a window of its own.

After this change a click on MailCraft opens a tab in the Teams window with the user's own MailCraft in it: the same mailbox, signed in, with the same rules and signatures. No other window opens.

MailCraft comes first. PdfCraft, WordCraft and GridCraft follow in the same way with their own short plan, so nothing here may be tied to mail that does not have to be.

## 2. Goals, non-goals, what would make it a failure

**Goals**
- The installed, unmodified MailCraft (0.18.0 or newer) is shown and used in a Teams tab.
- Typing feels direct: a letter is on the screen in at most 50 ms (95 of 100 keys) at 1600x1000. Of that the hidden desktop may use 30 ms, the page the rest.
- Accents, Compose key, shortcuts, wheel, text selection, right click, copy and paste of text, formatted text and pictures work, and files dropped on the tab are attached.
- No mail, draft or setting is lost by using the tab, by quitting Teams, or by Teams crashing.
- "Email this file" and the unread count go on working.

**Not in this version**
- PdfCraft, WordCraft, GridCraft (next plan). Dragging something out of the tab.
- A MailCraft that starts together with Teams, before the tab is opened once.
- A Flatpak MailCraft or a Flatpak Teams: they keep today's behaviour. So do Windows and macOS.

**A failure even if it works:** a second mailbox, a changed copy of MailCraft to maintain, mail lost at quit, a web page or picker opening where nobody sees it, an invisible MailCraft left running.

## 3. Ways considered

| Way | Why not, or why |
|---|---|
| Fork MailCraft with an "embedded" mode | A self-built copy has no Microsoft or Google sign-in (the client ids are given at build time); published, it needs another name; upstream releases every one to two weeks; every further app needs its own fork |
| `sway` as the hidden desktop | Works (tested), but needs an installed package, tells nothing about the pointer shape, cannot take dropped files, tiles extra windows |
| **A small hidden desktop of our own with the `smithay` library** (chosen) | The program stays untouched; windows, clipboard, drops and closing are ours to decide; the same library COSMIC is built with; works for the other apps too |

Tested on 2026-12-25 with headless `sway`: MailCraft 0.18.0 (`--sample`), PdfCraft, WordCraft and GridCraft start and draw on the graphics card; key to picture 13 ms (worst 29 ms); accents through the Compose key arrive.

## 4. Parts

- **Hidden desktop** (`crates/hidden-desktop`): a Wayland compositor without a screen, in a process of its own (`teams --hidden-desktop`, like the existing `--render-mermaid` helper). It runs one program, draws its windows into one picture and hands changed pictures to Teams through shared memory. Teams talks to it over a private socket pair.
- **Surface page** (exists, built for Warden): draws the picture, sends mouse and keys. It learns what a program needs and a web page does not.
- **MailCraft tab** (`crates/app/src/mailcraft/`): icon, tab, cards, settings, quitting.

Why a process of its own: a graphics or library crash there leaves chats and calls alone, and it can outlive Teams for as long as MailCraft needs to save.

## 5. Behaviour

### 5.1 Opening
- The MailCraft icon becomes a tab like the others, with the unread count. First opening starts MailCraft with the same arguments as today (`--control <port>`), so the count and "Email this file" work.
- **MailCraft is already open** (its mailbox lock is held; read from `/proc/locks`, never by taking the lock): nothing is started. The tab shows a card: "MailCraft is already open in its own window. It can only be open once." With its control channel reachable there is a button **Move it here**: Teams sends MailCraft its own quit command (drafts are saved; MailCraft may still ask about an unsaved appointment, in its window), waits until the lock is free and starts it in the tab. Without the channel the card says to close it, and the tab starts by itself when the lock is free.
- **It is still busy from the last time**, or runs in another Rusty Teams: the program carries a marker in its environment (`RUSTY_TEAMS_HIDDEN_DESKTOP`), so the holder of the lock can be recognised, also after its helper has gone. The card says: "MailCraft is still saving, or open in another Rusty Teams. It opens here when it is free." After 2 minutes it also offers **End MailCraft**, which asks once more and says that what is not written yet is lost.
- **Another program has the mailbox open** (`mailcraft-cli` takes the same lock and has no window): the card says so, without a button.
- Missing or too old: today's setup card.
- "Email this file" opens the tab first, then goes on as today.

### 5.2 Windows
- The main window fills the tab. It is told it is full screen: MailCraft then leaves its remembered window size alone (`window_geometry.rs:47`), and looks the same.
- Every other window (a message, an appointment, reminders) floats over it, centred, never larger than the tab, with the title bar MailCraft draws itself. It can be moved, maximised to the whole tab and closed. Minimise is not offered. A smaller tab moves it back into sight.
- Size and scale follow the tab and the Teams zoom while running.

### 5.3 Keyboard, mouse, clipboard
- Teams keeps its own tab shortcuts (`teams::Open*`), as in Warden and OMP. Everything else goes to MailCraft.
- Typed text arrives exactly once, also accents and characters the keyboard has no key for. A key held in Teams repeats; the program's own repeat is off. Losing the focus releases every key and button.
- Copies are ordinary copies: not marked secret, not cleared. Text, HTML and PNG pictures.
- What the desktop's clipboard holds is handed over when the tab gets the keyboard and again on a paste key or a right click, before those, and forgotten when the tab loses the keyboard. A password that is marked as one, or was copied from the Warden tab, is not even read when the tab gets the keyboard, only for a paste key or a right click. It is handed over only when it is new: never what was handed over before, and never in place of something MailCraft itself copied since. So copying and pasting inside MailCraft never takes the way over the desktop.
- Reading waits for the program that owns the clipboard, up to 4 s, like every paste in Teams today. An owner that did not answer is asked again only on a paste key, not each time the tab gets the keyboard.
- HTML, and pictures copied **out of** MailCraft, need the desktop's data-control access, as in the composer today. Without it: plain text both ways, and pictures only into the tab.

### 5.4 Hidden tab
Other tab or tray: no pictures are sent, the keyboard is taken away, and MailCraft still gets one picture turn per second. A minimised window loses the keyboard at once; its pictures stop where the desktop says that the window is hidden (COSMIC does not say it for minimised windows). That keeps reminders, questions and new-mail alerts alive (MailCraft announces mail only once it has lost the keyboard and drawn once more).

### 5.5 Things that open outside
- File pickers come from the desktop, as today. The hidden desktop does not offer `zxdg_exporter_v2`, so the picker gets no parent it cannot understand.
- Web pages: MailCraft honours `BROWSER`, which is set to a small script in the hidden desktop's private folder. It passes `http` and `https` addresses to Teams, and Teams opens them like its own links, so the page comes to the front. With Teams gone, the hidden desktop opens them itself.
- Attachments and everything else: MailCraft starts `gio` or `xdg-open`, which would inherit the hidden desktop. MailCraft gets a `PATH` whose first folder holds small wrappers for `xdg-open`, `gio`, `kde-open`, `kde-open5`, `gnome-open`, `x-www-browser`, `www-browser` and `zenity`. A wrapper puts the real desktop's variables back (also `BROWSER`) and runs the real program.
- `DISPLAY` is taken out of MailCraft's environment. With it, MailCraft can choose the X11 desktop (setting "close to tray") and would open a real window, and its clipboard would bypass Teams.

### 5.6 Coming forward
MailCraft started again from the app menu hands over to the one in the tab and asks to come forward. If the Teams window is not active, Teams opens the tab and asks the desktop for attention. If it is active, only a dot appears on the icon, so nobody's typing lands in the mail. A request that comes within a second of a new window (a reminder) is not passed on.

### 5.7 Closing and quitting: no mail is lost
- MailCraft is only ever **asked** to close, as with the X of its window. It then saves drafts unasked, writes the mailbox (this can take minutes after a large download) and may ask about an unsaved appointment. After a save that failed, MailCraft gives in to the **next** close request and leaves without saving. So one quit is one request: while a request is open, and MailCraft has not been used since, no second one is sent, whoever asks.
- **Quitting Teams:** Teams asks MailCraft to close and stays open until it has. If that takes longer than 1.5 s, Teams shows the MailCraft tab with a bar: "Rusty Teams quits when MailCraft has closed", with **Quit now** and **Don't quit**.
- **Teams gone without that** (Quit now, update or sign-out restart, crash, logout): the hidden desktop notices, asks MailCraft to close unless that is already open, and waits as long as MailCraft is still writing (more than 1 MB a minute by `/proc/<pid>/io`) and 3 minutes longer, at most 30 minutes. Then it ends; MailCraft still writes its mailbox and settings on that way out. Only an appointment form left unsaved is lost.
- **MailCraft ends by itself** (File › Exit): the tab says so and offers **Open again**. A crash says so too.
- Signing out of Teams does not touch MailCraft's data.

### 5.8 Settings
Settings → MailCraft gets **Show MailCraft inside Rusty Teams**, on by default where it can work. Off is exactly today's behaviour. It is the way back if something is wrong. Switched off while MailCraft runs in the tab, it is asked to close and the tab stays until it has. On a computer with more than one graphics card (render node) the switch starts off: that is not tested yet.

### 5.9 Screen sharing
The tab is not covered while sharing, unlike Warden: a MailCraft window would not be either.

## 6. Security and privacy
- No new power for MailCraft: same user, same files, same sign-in as in its own window. Teams reads no mail, password or token.
- The hidden desktop's socket lies in a private folder (0700) under the user's runtime folder. A connection is accepted only from the started program or a process it started.
- Never logged or written: typed text, clipboard, pictures, window titles (they are mail subjects), addresses of web pages.
- The tab is not reachable for Teams' MCP tools or OMP.
- The control channel's allow-list grows by one method, `app.quit`, used only by **Move it here**.
- Tests never use a real mailbox, keyring, clipboard or desktop: temp `HOME`, private D-Bus, `--sample`.

## 7. Graphics
Drawn on the graphics card of the render node and read back, only the changed part. Announced to programs: shared memory, `linux-dmabuf` with feedback for that render node, and explicit sync when the card supports it (`supports_syncobj_eventfd`); otherwise the picture waits for the buffer's own fence. `/dev/dri/card*` is never opened. Without a usable card the software renderer is used. Without any EGL the tab says it cannot start and offers the separate window. A lost graphics context (suspend, driver reset) is rebuilt and the windows are drawn again. If that fails, MailCraft is asked to close as in 5.7, and the tab says that it stopped.

## 8. Known limits
- A click on MailCraft's desktop notification selects the message in the tab but does not bring Teams forward: MailCraft sends nothing a desktop could see.
- Ctrl+1, Ctrl+2 and so on switch Teams' tabs, not MailCraft's modules.
- The tray icon of MailCraft's "close to tray" setting cannot show or hide the tab.

## 9. Left to the builder
Module layout inside the crates, message format on the private socket, number of picture buffers, look of the cards within the existing style.
