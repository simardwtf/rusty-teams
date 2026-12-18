---
status: proposed
date: 2026-12-18
superseded-by:
---

# ADR 0052: The OMP workspace runs omp as a sidecar with its own profile

## Context

omp (Oh My Pi) is a coding agent that normally runs in a terminal. It talks to an AI model and, as far as the user allows, reads files, edits them and runs shell commands. This fork adds a panel, "OMP" in the rail, that puts a complete omp next to the chats, the way Teams has a Copilot pane: its own sessions, its own provider sign-ins and settings, and a card for every tool call that needs an answer.

Three things had to be decided.

The engine. The options were:

- Rebuild the agent (tools, subagents, memory, providers) in Rust inside the app. That is months of work, and it would drift from omp with every omp release.
- Embed omp through its SDK in a helper process. That adds a second runtime and gives little over omp's own remote-control mode.
- One long-lived omp process that switches between sessions. A switch aborts the running turn, so only one session could work at a time.
- Run the installed omp as a sidecar: a separate program that the app starts, talks to over the program's standard input and output, and stops. One process per open session.

Whose configuration. omp keeps its sign-ins, settings, sessions and memory in a folder, called a profile here. The panel could share the profile of the user's terminal omp or have one of its own. omp's own default approval mode is `yolo`, which runs every tool without asking, so a shared or empty profile cannot be relied on to ask.

Teams tools. The app already has a local MCP server (Model Context Protocol, ADR 0007) through which agents read the chats the user allows and propose messages. Giving it to omp is useful, but chat messages are written by other people. A message can try to make an agent that has shell tools run commands or send data somewhere. This is called prompt injection.

## Decision

**omp runs as a sidecar.** The app does not contain omp. It looks for it at a path the user can enter, on `PATH` and in `~/.local/bin`, and needs version 19.7.1 or newer. Without it the panel shows a setup card and starts nothing. Each open session is one child process started as `omp --mode rpc-ui`. In this mode omp takes commands and reports events as lines of JSON on its standard input and output, and it sends each question, tool approvals included, to the app, which shows it as a card. At most four children run at once. A child whose session has finished its work and stayed idle for ten minutes is closed, and it starts again when the session is used. The session list is read from omp's session files without changing them. A conversation is read through omp.

**The panel's omp has its own profile.** Every child gets `PI_CODING_AGENT_DIR=<profile>/agent`, where `<profile>` is `<app data folder>/omp/<account>`, one per app account. It also gets `PI_CONFIG_DIR=.rusty-teams-omp`, so omp's background process, log and debug files go to `~/.rusty-teams-omp` and not to the terminal omp's `~/.omp`. The rest of the environment is the app's, without the variables whose names start with `TEAMS_`. The panel never reads or writes the terminal omp's sign-ins, settings, sessions or memory, and neither side lists the other's sessions. The project files in a session's working folder (`.omp/`, `AGENTS.md`, skills) are read as omp reads them anywhere. The settings pages change settings in the profile only, through `omp config`, and never write a project's files.

**The profile asks before tools run.** The app creates the profile's config with `tools.approvalMode: always-ask` before the first session. In that mode omp runs read-only tools itself and asks before a command or a file change. Before every child starts, the app reads the approval mode in effect for the session's folder and starts nothing while it is `yolo`. The panel has no switch that turns approvals off. The settings pages show omp's own `tools.approvalMode`, but its list of choices leaves `yolo` out: the app never offers it. A profile that already has `yolo`, set outside the app, still shows that value, with a red banner and a fix button.

**Provider keys go to omp, not to the app.** A standard provider key typed into the panel’s masked field is written once to the standard input of a short-lived `omp login <provider>` process. omp stores it in the profile's `agent.db`, encrypted when the system keyring is usable and as plain text otherwise, which the dialog says. The key is never put on a command line, in an environment variable, in a log or in the app's database. Sign-ins in a browser run through omp's own login command. For a custom provider, the app stores the key in the OS keyring and writes only the variable name to `models.yml`, supplying the key only in that profile’s omp child environment unless the user has already set the variable.

**Two ways to use omp, and the user picks.** The Agents section (ADR 0007) has an omp preset. When omp is installed it can be added as an agent there, and "Answer this" or "Build this" on a Teams message then runs the user's normal omp once (`omp -p --mode json`), with the user's own profile and an approval mode set on the command line that is never `yolo`. Build on omp uses `--approval-mode write`: omp can then read and write files anywhere the user can, not only in the build folder, without asking, the same trust as Claude's `acceptEdits`. The action form warns when that is the case. The OMP panel is the full interactive omp with the separate profile; it shows native select, confirm, input, editor, ask and supported form dialogs and cancels forms it cannot show. Neither replaces the other.

**The Teams bridge is off by default and holds omp at asking while it is on.** The bridge is the setting "Teams tools for omp". Turning it on writes the app's MCP server (a loopback URL and its access token) into the profile's `agent/mcp.json` (mode 0600 on Unix). What the tools may read and send stays what Settings > MCP allows, and a message omp writes is a proposal like any other agent's: it waits for the user's review unless the user turned review off there. While the bridge is on, the app enforces the following:

- The approval mode is `always-ask`. It is held in the profile's config, where the settings page shows it locked and the app sets it again when something changes it. It is also put on every child's command line, which outranks a project's config. A session started this way is called pinned below. Every Teams tool call, command and file change asks.
- omp's `tools.restrictedFolders` setting holds the profile's root and its agent folder, where the token is. omp then asks before any read or search there, even under a rule that allows `read`. Without it the same read ran with no question.
- A pinned session does not start where the config in effect for its folder has one of these: a `tools.approval` rule that allows a tool other than `read`, `grep`, `glob` or `find`, or one with a wildcard name; a `bash.patterns` rule with `approval: allow`; or a `tools.restrictedFolders` list that does not cover omp's agent folder with an absolute path. A project's list replaces the profile's, and a `bash.patterns` rule of this kind ran `cat` on the token file with no question.
- An approval card has no "for this session" answer in a pinned session, and none for a Teams tool in any session.
- A profile `mcp.json` that is a symbolic link is refused. It is neither followed nor replaced.

Sessions find their MCP servers when they start, so turning the bridge on or off restarts the open ones. While it is off there is no Teams entry in the profile, and the name `teams` is on the profile's list of disabled servers. Turning it off gives back the approval mode from before, unless that was `yolo`.

**Fork, branch and handoff reopen the new session through the host.** These omp commands continue in a new session: a copy, a start from an earlier message, or a fresh session that begins with a summary. The app closes the child and opens the new session through `OmpHost::resume_session`, the same path as any saved session. The host's checks therefore apply to it: that no other omp holds the session, that the working folder exists, that the mode is not `yolo`, and the pin and start checks of the bridge.

## Consequences

- The panel behaves like omp and gets omp's new tools and providers with an omp update. Message types it does not know are ignored. The price is that omp must be installed, that each live session is a process, and that the panel depends on omp's remote-control mode and command output staying compatible. It was run against omp 19.8.1 and 19.8.2. omp 19.7.1, installed from npm into a throwaway folder and run as a bun script, matches the no-model exit, the login page and paste prompt, and the real-omp suites except that stopping the daemon matches the compiled binary, not a bun script.
- The user signs in to providers again in the panel. Nothing is shared with the terminal omp except omp's own cache of native libraries under `~/.omp/natives`.
- omp looks for local model servers on the loopback interface (Ollama, llama.cpp, LM Studio) by itself. On a computer that runs one, the new profile has a model before any sign-in. On a computer without one, omp 19.8.1 does not start in this mode until the profile has a model from a signed-in provider or a provider key in the environment: it exits with "No default model selected". The app reads that exit (status 1 and the fixed part of the message), says that omp has no model yet and leads to the providers page. omp cannot be asked for its providers then, so the page lists them from a table in the app and does not say who is signed in; signing out and the list of models come back once omp has a model. That table is a recording of the providers of omp 19.8.1 and is used only while omp cannot answer; it has to be recorded again when omp's providers change, and a test against the installed omp says when the table names a provider that omp does not have. omp exits the same way when its `enabledModels` setting matches no model of a signed-in provider; the app tells that case apart and points to the setting instead of the sign-in. Signing in works without a model: a key goes to `omp login` as always, and a browser sign-in runs through `omp login` as well, which opens the page in the system's default browser and not in the browser chosen in the app. The app does not give omp a stand-in key or model to get it past this check. Measured: a child started with a placeholder key lists that provider's models as available, hands the placeholder to omp's background process and connects to the provider.
- Verified on Linux only. macOS shares the Unix code and has not been tried. On Windows nothing was run and nothing is claimed to work. The `omp` crate, which holds the process and protocol code, compiles for Windows without warnings (`cargo check -p omp --target x86_64-pc-windows-msvc`, on Linux); the app crate was not built for Windows.
- omp is not bundled. Its licence and redistribution terms were not checked.
- We are not steering an omp that runs in a terminal, and not reimplementing any part of omp.

The bridge narrows what an injected message can do. It does not make omp safe to leave alone with chat text. These risks remain while it is on, measured on omp 19.8.1:

- omp still reads the user's other files and fetches public web pages without asking. What it reads can end up in a request the user then approves.
- The same Teams access token is in other places omp can read without asking: the config files of other agents the user installed the MCP server for (`~/.claude.json`, `~/.codex/config.toml`, `~/.copilot/mcp-config.json`, `~/.cursor/mcp.json`, VS Code's `mcp.json`), the scratch configs of Answer runs, and the app's own store. The token only works against the app's loopback server, and the per-chat MCP policy still applies. What to do about the token in those files is an open decision for the owner.
- A command the user approves has the shell's full access, the token file included. A subagent (omp's `task` tool) the user approves may run its tools without asking.
- The start checks run when a session starts. A rule written into `.omp/config.yml` during a session, by a write the user approved, is not checked until the next start. A rule written into the profile is checked while the bridge is on: measured on omp 19.8.2 and 19.7.1, a running pinned child honours a changed `tools.approval` allow rule and a `bash.patterns` allow rule within a few seconds and then runs the tool without asking. The settings page refuses that write, and the bridge watch stops the pinned sessions if the profile has it anyway.
- The start checks cover the settings known today: `tools.approval`, `bash.patterns` and `tools.restrictedFolders`. A later omp setting that approves automatically is not covered until it is added. `mcp.evalNamespaces` was not examined.
- Not verified: whether read-only tools that take a file but report no target (`lsp`, `debug`) are stopped by the restricted folders. Windows path forms are untested.
