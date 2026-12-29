<img src="web/logo.svg" width="96" height="96" alt="feiyi logo">

# feiyi

A lightweight Rust daemon for the [Paseo](https://github.com/getpaseo/paseo) app: a rewrite of the
Paseo daemon for low-spec machines (small VMs, Raspberry Pi, free-tier cloud instances). It runs
**Claude Code**, **Codex**, **OpenCode** and **Antigravity** agents across all your projects from a single process, and reuses Paseo's
**end-to-end encrypted relay**, so you can pair it with the Paseo apps exactly like the Node daemon.

*The name:* Fei Yi (费祎), chancellor of Shu Han, was known for clearing heaps of state business quickly
while still finding time to host guests, which is what a light daemon juggling many coding agents on a
tiny VM tries to do.

feiyi was called paseo-lite before. The `PASEO_*` environment variables (including `PASEO_LITE_HOME`)
and the default data directory `~/.paseo-lite` keep their names for compatibility, so existing agents,
history and pairing carry over without changes.

## What's different from upstream

| | Paseo (Node) | feiyi |
|---|---|---|
| Daemon runtime | Node.js, multi-package | one static Rust binary, single-threaded tokio runtime |
| Codex | one `codex app-server` **per agent**, plus throwaway ones for model listing | **one shared** `codex app-server` for every agent in every project; threads are routed by `threadId`, each with its own `cwd`; the model list is cached on disk |
| OpenCode | – | **one shared** `opencode serve` on 127.0.0.1 for every agent in every project, one SSE stream, the project directory sent with every request; the model list is cached on disk |
| Antigravity | – | **one** `agy acp` process (Antigravity CLI) speaking ACP over stdio, one session per chat, started on demand (keep-warm is off by default; it pre-starts the process for the version check, sign-in and `initialize`, and the first turn restarts it in the project directory) and stopped after 120 s idle. With one slot, a turn for a chat in a different directory restarts the process first |
| Claude Code | one long-lived `claude` child per agent | **one shared** `claude` process (more when the machine allows, see below); a process is bound to one session and `cwd`, so switching agents replaces it (`--resume`) |
| One CLI at a time | both run freely | only one CLI has a process at any time. All turns from every project and every provider share one FIFO queue. The active CLI stays warm (pre-started at launch for the last used provider). When the next queued turn needs the other CLI, it waits for running turns to finish, the active CLI is shut down, and the other one cold-starts and stays warm until the next switch. Codex model listing never starts Codex while Claude Code is active. OpenCode model listing starts `opencode serve` only while OpenCode is the active CLI, and its process group is gone before the next CLI starts. Shutdown also kills the `agy acp` process group |
| Queued messages | each waits for its own turn | messages sent to a chat while it is busy are combined into **one** turn when the current one finishes (same conversation, one round trip, the context is sent once). Each still shows as its own bubble; slash commands always run on their own |
| Agents at once | each agent runs freely | `auto` by default: it starts at the ceiling below and drops one turn at a time when pressure builds up, then adds one back, queue or not, once the machine has stayed calm for `PASEO_AUTO_STABLE_SECS` (memory stalls under 5%, low CPU pressure, little CPU throttling, room for every unused slot plus one more agent (memory plus the 128 MB reserve, and processes), held for the whole window, where memory held by warm idle Claude processes counts as room); when growing relied on that memory and a turn is waiting, one idle process is released before it starts (if its context is past half the auto-compact thresholds and memory is not critical, it is compacted first, while the prompt cache is warm, and released when that turn ends). A slot is dropped only under real shortage (free memory short of one agent plus the reserve, CPU pressure or throttling, few pids left, or memory stalls of 25% or more), not on a stall blip of 10-25% with free memory; those still pause warm-ups. Running turns are never stopped, and spare warm processes are released. In Docker every figure is the container's: the cgroup memory limit (`--memory`, `memory.high`), CPU quota (`--cpus`, `--cpuset-cpus`), pids limit (`--pids-limit`) and the container's own pressure, re-read every minute so `docker update` applies live. The ceiling is the smallest of: what the memory limit (less 128 MB for the daemon) fits at `PASEO_AGENT_MB` per agent, twice the CPU count, what the pids limit fits at 64 pids per agent, and `PASEO_AUTO_MAX_AGENTS`; on a 1 GB VM set up with zram swap, `PASEO_AGENT_MB=135` and a 320-pids limit that is four. A number in `PASEO_CLAUDE_MAX_LIVE` / `PASEO_CODEX_MAX_ACTIVE` fixes the cap instead |
| Staying in control | – | the daemon keeps the room to step in: agents get an OOM score above the daemon's own (Docker's `--oom-score-adj` is shared by the whole container), so the kernel kills an agent first; when the container is nearly out of memory or pids, the limit drops at once and every idle `claude` process is stopped (fixed caps included); warm-ups wait while the machine is strained |
| Images and files | inline images and uploaded files | same protocol: images sent with a message and files uploaded through `file.upload` (binary frames, up to 100 MB) are saved under `~/.paseo-lite/uploads` (kept 14 days). The agent is told each file's path; images are also given to the model as images (Claude image blocks, Codex local images) |
| Usage | plan limit windows from provider plugins | tokens and cost **per provider and model**, booked from the CLIs' own totals (Claude Code `modelUsage` incl. its USD cost; Codex `tokenUsage`, priced from LiteLLM's public price list, refreshed daily). Shown in the app's Usage screen: cost today / 7 / 30 days / all time, tokens, the in/cached/out split, the top models, the 30-day daily average, a 30-day projection, the prompt cache hit rate and each of the last 30 days, plus one card per model with its cost and tokens over 7 / 30 days and all time, the token split and the effective cost per 1M tokens; an agent's view adds its own spend. Costs are API list prices (what the tokens would cost through the API), not subscription billing. Days are UTC; kept in `~/.paseo-lite/usage.json`. OpenCode tokens and cost per model come from OpenCode's own per-step figures, not the price list; free and local models show 0, and the card says "no cost reported" when OpenCode sent none. The per-chat total cost is not shown for OpenCode chats |
| Usage limits | the turn fails; you send it again after the reset | the turn **waits** for the Claude / Codex usage limit to reset (time read from Claude's rate-limit event or Codex's rate-limit windows), then continues on its own and runs anything queued meanwhile; the chat says when. Sending a message tries again at once; stop cancels (`PASEO_RESUME_AFTER_LIMIT`). OpenCode is excluded: a rate-limit error fails the turn |
| Timelines | in memory | append-only JSONL on disk; streamed chunks merged into one row; unloaded from memory after `PASEO_TIMELINE_UNLOAD_SECS` idle; tool output clipped to 16 KiB |
| Data use | — | streamed text is sent to the app in ~150 ms batches instead of one message per delta; Claude Code runs with `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` (no telemetry or update checks); contexts are compacted at `PASEO_AUTO_COMPACT_TOKENS`. `diagnostics` lists the bytes sent to apps per message type |
| MCP servers | per agent, per provider | one [zilong-router](https://github.com/sudtanj/zilong-router) MCP gateway (`PASEO_ZILONG_MCP_URL`) for every Claude Code and Codex agent, see [MCP: zilong-router](#mcp-zilong-router), plus the built-in `feiyi` debug MCP server (see [MCP: feiyi](#mcp-feiyi)); Paseo's own agent-control MCP server is not provided. OpenCode gets zilong-router only, through `OPENCODE_CONFIG_CONTENT` with the key as a `{file:}` reference to a 0600 file in the state directory; it does not get the `feiyi` debug server, and servers added in the app are not passed to it |
| Projects | — | a project is just a directory; adding one costs no process and no memory until an agent runs a turn |

Idle cost is the daemon plus one warm process of the active CLI (`claude`, `codex app-server`, `opencode serve` or `agy acp`). Set `PASEO_CODEX_KEEP_WARM=0` / `PASEO_OPENCODE_KEEP_WARM=0` / `PASEO_CLAUDE_KEEP_WARM=0` to start them on demand and release them after `PASEO_CODEX_IDLE_SECS` / `PASEO_OPENCODE_IDLE_SECS` / `PASEO_CLAUDE_IDLE_SECS` instead. The memory of `opencode serve` has not been measured yet. `agy acp` is not kept warm by default (`PASEO_ANTIGRAVITY_KEEP_WARM`; when on, it pre-starts the process and the first turn restarts it in the project directory), stops after `PASEO_ANTIGRAVITY_IDLE_SECS`. Its RSS is (not yet measured; see docs/plans/antigravity-provider/release-gate.md).

<!-- bench:summary -->
On a simulated GCP e2-micro (free tier) the daemon is listening 0.16 s after start and idles at 12.7 MiB RSS; a follow-up turn takes 0.81 s end to end, and 6 chats at once, 3 turns each finish in 20.86 s with the daemon peaking at 12.7 MiB RSS (0 errors; see [Benchmark](#benchmark)).
<!-- /bench:summary -->

## Relay and pairing

The relay code is a byte-compatible port of `@getpaseo/relay`:

- relay protocol v2: one control socket plus one data socket per connected client,
  `wss://<relay>/ws?serverId=…&role=server&v=2[&connectionId=…]`;
- `e2ee_hello` / `e2ee_ready` handshake, Curve25519 + XSalsa20-Poly1305 (NaCl `box`),
  bundle `nonce(24) || ciphertext`, base64 text frames;
- the same `server-id` and `daemon-keypair.json` files and the same pairing link format
  (`https://app.paseo.sh/#offer=…`).

The default relay is `relay.paseo.sh:443`. You can point it at a self-hosted
[paseo-relay](https://github.com/getpaseo/paseo-relay) with `PASEO_RELAY_ENDPOINT`.

### Web app on GitHub Pages

`.github/workflows/pages.yml` builds the official Paseo web app (upstream `packages/app`, pinned to a
release in `web-app.yml`, `v0.12.0` by default) and publishes it at `https://sudtanj.github.io/feiyi/`, so you don't
depend on app.paseo.sh and the app version stays one that works with feiyi. Run it from the
Actions tab, optionally with another upstream tag. To make the pairing QR/link open this copy:

```sh
PASEO_APP_BASE_URL=https://sudtanj.github.io/feiyi feiyi
```

The page is HTTPS, so it reaches the daemon through the relay (end-to-end encrypted, as with
app.paseo.sh). Browsers block plain `ws://` from an HTTPS page, so a direct connection only works to
`localhost` or to a daemon behind HTTPS whose name is in `PASEO_HOSTNAMES`.

The build is upstream's own `expo export` with source maps removed. For weak devices, the Mermaid
diagram runtime (~3.6 MB, inlined in the main bundle upstream) is shipped as its own file and loaded
only when a message shows a diagram, and a headless Chrome check makes sure the app still starts. The
job summary shows the JavaScript size a browser downloads. WebAssembly would not make it lighter: the app is React Native
Web, its cost is the JS UI and the DOM, which WebAssembly cannot reach without a full rewrite plus JS
glue, and the only compute-heavy part (the NaCl box encryption) is already small.

**Privacy of the pairing link.** The link holds the server id and the daemon's public key, and over
the relay it is all a client needs, so treat it like a password. On this site it stays in your browser:

- Paste it into the app's pair dialog rather than opening it: an opened link stays in the address bar
  and browser history (and in history sync). A `#fragment` is never sent to GitHub either way.
- The app parses it locally and saves the host in this browser's local storage. The web build has no
  analytics, error reporting or push registration.
- The page carries a Content Security Policy: it can only connect to `wss://relay.paseo.sh`, a daemon
  on `localhost`, and what you add in the `PAGES_EXTRA_CONNECT_SRC` repository variable (a self-hosted
  relay or an HTTPS daemon, e.g. `wss://relay.example.com wss://paseo.example.com`). No third-party
  scripts, and no referrer is sent. The relay only sees the server id and encrypted traffic.
- Local storage is shared by every page on the same origin. All `<user>.github.io/*` project sites
  share one, so a script on another of your Pages sites could read it. For full isolation, serve this
  site from its own origin: a custom (sub)domain in Settings > Pages, or a separate GitHub
  organization's `<org>.github.io`.

### macOS (Apple Silicon)

The `latest` release carries `feiyi-aarch64-apple-darwin.tar.gz` (+ `.sha256`): one unsigned binary
with the web app embedded (cargo feature `app`, built from the same `web-app.yml` workflow as the
Pages site). With the feature on, `/` serves the app and the pairing page moves to `/pair`.

```sh
tar xzf feiyi-aarch64-apple-darwin.tar.gz
xattr -d com.apple.quarantine feiyi
PASEO_PASSWORD=secret ./feiyi        # then open http://localhost:6768/
```

`claude`/`codex` must be on `PATH`. State is in `~/.paseo-lite`. macOS has no memory-pressure
reading, so the agent limit stays at its ceiling (from total RAM and CPUs); pin it with
`PASEO_CLAUDE_MAX_LIVE=<n>`. Details in [docs/README-mac.md](docs/README-mac.md).

## Protocol compatibility

feiyi speaks Paseo's core WebSocket protocol subset with the upstream message names and shapes:

- `hello` → `status/server_info` handshake, plus `ping`/`pong`;
- agents: `fetch_agents`, `fetch_agent`, `fetch_agent_history`, `create_agent` (with `initialPrompt`),
  `send_agent_message`, `cancel_agent`, `archive_agent`, `delete_agent`, `clear_agent_attention`;
- timeline and permissions: `fetch_agent_timeline` (projected rows with seq ranges),
  `agent_permission_request` / `_response` / `_resolved`;
- live events: `agent_update` and `agent_stream`;
- providers, workspaces and directories: `set_agent_mode`, `set_agent_model`, provider models/modes/snapshot,
  `fetch_workspaces` and `directory_suggestions`;
- agent controls: `update_agent` (rename, labels), `set_agent_thinking` (`claude --effort` / Codex `effort`),
  `refresh_agent`, `resume_agent`, `list_commands` (built-ins plus `.claude/commands` and `.claude/skills`),
  `wait_for_finish`, `agent.timeline.list_prompts`, `list_provider_features`, `set_agent_feature` (declined);
- daemon and projects: `daemon.get_status`, `get_daemon_config` / `set_daemon_config` (custom models via `providers.<id>.additionalModels`, `appendSystemPrompt`, company `roles` and `company: false`; saved in `daemon-config.json`; role memory in `roles/<role>.md`, Codex role files in `~/.codex/agents/feiyi-<role>.toml`, built-in skills (anti-slop, verification, debugging, reverse engineering, edge-cases) from `skills/` in `~/.claude/skills` and `~/.codex/skills` as `feiyi-<name>`), `diagnostics`,
  `project.rename`, `project.remove` / `archive_workspace` (archive the agents and clean up the folder, see below), `workspace.title.set`,
  `workspace.clear_attention`.
- git actions for the Changes panel (no agent turn needed): commit (with an auto-written message when empty), push, pull, switch/rename/validate branch, branch suggestions, discard changes, refresh (fetch), commit history with per-file stats and diffs, stash save/pop/list, merge into base / merge from base, and pull request status/create/merge through the `gh` CLI.
- file explorer and file pane: `file_explorer_request` (list a folder newest first, read a file: text up to 1 MiB
  inline, images up to 2 MiB as base64, other binaries as metadata only), `file_download_token_request` with
  `GET /api/files/download?token=…` on the direct listener (single-use, 60 s; over the relay the app reads the
  file instead), `fs.file.write.request` (saves a text file of up to 1 MiB atomically, with a conflict check against
  the version the app loaded), and `fs.entry.create` / `fs.entry.rename` (`git mv` for tracked files) /
  `fs.entry.duplicate` ("name copy.ext", "name copy 2.ext"; files and folders) / `fs.entry.delete`.
  Every path must stay inside the request's `cwd`, including through symlinks.
  `fs.file.subscribe` / `fs.file.unsubscribe` push `fs.file.update` when an open file changes on disk. feiyi
  polls the file once a second while it is subscribed (up to 32 per connection) and stops on unsubscribe or disconnect.

- git worktrees: `workspace.create` with a `worktree` source (new branch cut from `refName`/`baseBranch` or the default
  branch, `action: "checkout"` of an existing branch, or of a GitHub pull request: `checkoutSource` / `githubPrNumber`
  fetches `pull/<n>/head` from `origin` into a branch named after the head branch, else `pr-<n>`), `create_paseo_worktree`, `paseo_worktree_list`,
  `paseo_worktree_archive`, and `create_agent` with a `worktree` target or `git.createWorktree`. Worktrees live in
  `<PASEO_LITE_HOME>/worktrees/<repo hash>/<slug>` (upstream: `~/.paseo/worktrees/...`) and show up in the workspace
  list as `worktree` workspaces. Archiving the last workspace of a worktree removes the directory with
  `git worktree remove`, but archives nothing when it holds uncommitted or ignored non-regenerable files or commits on a
  detached HEAD: the app gets the reason. The branch always stays. `PASEO_DELETE_PROJECT_FILES=never` keeps the
  directory, `all` removes it with `--force`. `checkout_status` reports `isPaseoOwnedWorktree` and `mainRepoRoot`. Not supported: setup
  scripts (`paseo.json`).

- terminals: `create_terminal`, `list_terminals`, `subscribe_terminals` (live list), `subscribe_terminal` /
  `unsubscribe_terminal`, `terminal_input` (input, resize), `kill_terminal`, `terminal.rename`, with upstream's
  binary frames (`opcode, slot, payload`: output, input, resize, restore) on the direct socket and over the E2EE relay.
  A terminal is a shell (`$SHELL`, else `/bin/sh`) on a PTY in a known project or workspace directory, with
  `PASEO_*` removed from its environment. At most 4 run at once; each keeps the last 256 KiB of output, and a
  client that reattaches (or reconnects) gets that back as a `restore` frame, so the terminals survive a dropped
  connection. Killing, exiting or stopping the daemon kills the whole process group. There is no screen emulator:
  the restore is the raw output, so a full-screen program may redraw oddly until its next repaint. Mouse events,
  `capture_terminal`, `close_items` and activity/attention notices are not supported.

- schedules for the app's Schedules screen: `schedule/create`, `list`, `inspect`, `logs`, `pause`, `resume`, `update`,
  `run-once` and `delete` (see below).

Anything else (plugins, voice, Hub) answers with

`rpc_error` / `unsupported`. The official app is expected to handle the core agent flow. Screens built
on unsupported features will show errors.

**Removing a project** (or archiving its last workspace) archives its agents and deletes the local folder
when that can't lose work: it must be a git repository with no uncommitted changes, no stashes, no
other worktrees, every commit on a remote, and no ignored files beyond regenerable ones
(`node_modules`, `target`, `dist`, `.venv`, …, and the runtime state Claude Code keeps under `.claude/`), so a `.env` keeps it. Cloning a repository again onto a kept checkout of it reuses that checkout instead of failing. A folder feiyi created
that is still empty is deleted without checks. Otherwise the folder is kept and the app is told why.
Whatever the policy, only folders strictly inside your home directory are deleted, never one that
holds feiyi's data or another project. See `PASEO_DELETE_PROJECT_FILES`.

**Schedules** use upstream's shapes and rules, stored in `schedules.json`. A cadence is `every` (a fixed
interval, run on creation) or a five-field `cron` expression (`*`, ranges, lists, `/step`; all five fields must match,
so a day-of-month and a weekday together mean both). Without a `timezone` cron runs in UTC; IANA names such as
`Asia/Jakarta` are read from the system tz database (`/usr/share/zoneinfo`, or `TZDIR`), so the host needs tzdata.
A target is an existing agent (the prompt is sent to it) or a new agent per run (`provider`, `cwd`, `modeId`, `model`,
`thinkingOptionId`, `systemPrompt`, `archiveOnFinish`; the new agent is archived when its run ends unless
`archiveOnFinish` is false). Git worktree isolation is not supported. `maxRuns` and `expiresAt` complete a schedule.
Runs are recorded with their output (`schedule/logs`, newest 100 kept) and end when the agent's turn ends.

- A run starts only if the agent CLI has a free slot right now (see `PASEO_CLAUDE_MAX_LIVE`). Otherwise the run is
  recorded as failed with "Skipped: the daemon is at capacity" and the schedule moves on; nothing is queued.
- Runs missed while the daemon was down are not replayed. On start, runs that were in flight are marked failed and
  overdue schedules jump to their next slot.
- `schedule/run-once` answers as soon as the run has started, where upstream waits for it to finish.
- A schedule that targets an archived or deleted agent completes when it next fires.

**Notifications** work like upstream: the app registers its Expo push token, and when an agent
finishes or needs permission, a client that's looking at that agent gets nothing, the most recently
active client gets an in-app notice, and if nobody is active (phone locked, app closed) the phone
gets a push notification via Expo.

feiyi also serves a small built-in pairing page at `http://<listen>/` (one HTML file, no build step).
It shows only a password form; after the daemon accepts the password over `/ws` it shows the relay
pairing QR code and link, and locks again after two minutes or when the tab is hidden. It never lists
projects or agents (use the Paseo app for that), and it stays disabled when `PASEO_PASSWORD` is unset.

## Build

```sh
cargo build --release        # binary: target/release/feiyi
```

The release profile optimises for size (`opt-level="z"`, LTO, stripped). You can cross-compile
on a bigger machine or in CI (see `.github/workflows/build.yml`) and copy the binary over. Building
on a 1 GB VM is slow.

## Run

```sh
feiyi                    # 127.0.0.1:6768 + relay; prints a pairing QR/link
feiyi --no-relay         # direct connections only (LAN/Tailscale/SSH tunnel)
feiyi pair               # print the pairing link again
PASEO_LISTEN=0.0.0.0:6768 PASEO_PASSWORD=secret feiyi
```

`claude`, `codex`, `opencode` and/or `agy` must be on `PATH` and already logged in. To use other binaries, set
`PASEO_CLAUDE_BIN` / `PASEO_CODEX_BIN` / `PASEO_OPENCODE_BIN` / `PASEO_ANTIGRAVITY_BIN`.

To install OpenCode, run `npm i -g opencode-ai` or `curl -fsSL https://opencode.ai/install | bash`, then
`opencode auth login` once on the machine. feiyi never stores provider keys and never reads OpenCode's data
directory (it holds transcripts and provider keys in plain text); the daemon only adds its path to the secret-guard
list. A systemd user unit has a short `PATH`: set `Environment=PATH=...` or `Environment=PASEO_OPENCODE_BIN=/abs/path/opencode`
(see `contrib/feiyi.service`). In Docker, add the binary by bind mount or a derived image and keep `auth.json` on a volume.
`opencode serve` starts more threads and processes than the other CLIs; with `--pids-limit` use at least 256 until measured.

To install Antigravity, run `curl -fsSL https://antigravity.google/cli/install.sh | bash`, then `agy login --no-browser`
once, as the user that runs feiyi. The version floor is 1.5.1; tested version: none yet. For an API key instead of a
login, set `GEMINI_API_KEY` in feiyi's environment and `modelProvider: gemini` in `~/.gemini/antigravity-cli/settings.json`.
On a host without a keyring, set `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` before you run `agy login` and in feiyi's
environment, so both read the same token file. Under systemd the unit's `HOME` must belong to the account that ran
`agy login`; `DBUS_SESSION_BUS_ADDRESS` passes through when set. feiyi never reads Antigravity's token directory and
adds its path to the secret-guard list. feiyi sets `AGY_CLI_DISABLE_AUTO_UPDATE=true`, so you upgrade `agy` yourself.
`agy acp` is a Go binary with many threads; with `--pids-limit` use at least 256 until measured.

| Variable | Default | Meaning |
|---|---|---|
| `PASEO_LITE_HOME` | `~/.paseo-lite` | state: agents, timelines, server id, keypair |
| `PASEO_LISTEN` | `127.0.0.1:6768` | HTTP/WS listen address |
| `PASEO_PASSWORD` | – | required for direct (non-relay) clients |
| `PASEO_RELAY_ENABLED` (alias `PASEO_RELAY`) | `true` | enable the outbound relay |
| `PASEO_HOSTNAMES` | – | comma-separated extra Host names for direct connections (`paseo.example.com,.lan`); IPs and localhost always allowed, others get `403 Host not allowed` |
| `PASEO_LOG_CONSOLE_LEVEL` | `info` | `debug`, `info`, `warn`, `error` |
| `PASEO_RELAY_ENDPOINT` | `relay.paseo.sh:443` | relay `host:port` |
| `PASEO_RELAY_USE_TLS` | `true` for `:443` | `wss` vs `ws` |
| `PASEO_RELAY_PUBLIC_ENDPOINT` / `_USE_TLS` | same as above | what goes into the pairing offer |
| `PASEO_APP_BASE_URL` | `https://app.paseo.sh` | pairing link base |
| `PASEO_CLAUDE_MAX_LIVE` | `auto` | max concurrent `claude` processes, or `auto` to follow the machine; extra prompts queue |
| `PASEO_CLAUDE_KEEP_WARM` | `true` | keep the `claude` process warm and pre-start it |
| `PASEO_CLAUDE_IDLE_SECS` | `300` | keep-warm time after a Claude turn (when keep-warm is off). A process with background work still running (sub-agents, including ones resumed with `SendMessage`, `run_in_background` shell commands, workflows) is kept until it reports back (or goes 30 minutes without activity; 2 hours for shells and workflows, which show none until they finish); it is not evicted, but it takes no slot, so a prompt from another chat starts alongside it (while the machine is strained the prompt waits for it instead). Background shells that went quiet stop holding the process once the CLI has no child processes left (their report was lost). On resume Claude Code replays "stopped before the previous session ended" notices as an empty turn ahead of the prompt; that turn is not taken for a "no response" failure, so no retry kills the process |
| `PASEO_CODEX_IDLE_SECS` | `300` | idle time before the shared app-server exits (when keep-warm is off) |
| `PASEO_CODEX_MAX_ACTIVE` | `auto` | max concurrent Codex turns, or `auto`; extra prompts queue |
| `PASEO_AGENT_MB` | `300` | `auto`: memory budgeted per agent, for the ceiling and the room check; also the cap on each Claude process's node heap (this less 40 MB) |
| `PASEO_AUTO_MAX_AGENTS` | `8` | `auto`: never more agents at once than this |
| `PASEO_AUTO_STABLE_SECS` | `150` | `auto`: how long the machine must stay calm, with room for the unused slots plus one, before adding a worker (queue or not) |
| `PASEO_CODEX_KEEP_WARM` | `true` | start the app-server with the daemon and keep it up |
| `PASEO_OPENCODE_BIN` | `opencode` | the OpenCode binary, a name on `PATH` or an absolute path |
| `PASEO_OPENCODE_KEEP_WARM` | `true` | start `opencode serve` with the daemon while OpenCode is the active CLI and keep it up |
| `PASEO_OPENCODE_IDLE_SECS` | `300` | idle time before `opencode serve` stops (when keep-warm is off; `0` = never) |
| `PASEO_OPENCODE_MAX_ACTIVE` | `auto` | max concurrent OpenCode turns, or `auto`; extra prompts queue |
| `PASEO_OPENCODE_PORT` | – | fixed port for `opencode serve`; unset picks a free one. A fixed port that is in use fails the start and names the variable |
| `PASEO_ANTIGRAVITY_BIN` | `agy` | the Antigravity binary, a name on `PATH` or an absolute path |
| `PASEO_ANTIGRAVITY_KEEP_WARM` | `false` | start `agy acp` with the daemon while Antigravity is the active CLI and keep it up |
| `PASEO_ANTIGRAVITY_IDLE_SECS` | `120` | idle time before `agy acp` stops (`0` = never) |
| `PASEO_ANTIGRAVITY_MAX_ACTIVE` | `1` | max concurrent Antigravity turns, or `auto`; extra prompts queue |
| `PASEO_AGENT_NICE` | `10` | CPU niceness of `claude` / `codex` and everything they run (0 = off) |
| `PASEO_AGENT_OOM_SCORE_ADJ` | `500` | added to the daemon's own OOM score for agent processes (up to 1000), so the kernel kills them before the daemon (0 = off) |
| `PASEO_AGENT_LOW_IO` | `true` | lowest best-effort I/O priority for agent processes |
| `PASEO_AUTO_COMPACT_PCT` | `40` | after a turn, compact the context (`/compact`, Codex `thread/compact/start`) once it fills this % of the window (0 = off). Claude is asked to keep the goal, decisions, changed files, open tasks and verification results and to drop tool output |
| `PASEO_AUTO_COMPACT_TOKENS` | `120000` | also compact once the context reaches this many tokens, whatever the window (0 = no cap). Every model call uploads the whole context, so this caps the upload per call (~480 KB at 120K tokens) as well as cache-read cost on 1M-window models |
| `PASEO_CLAUDE_DOWNSHIFT_PCT` | `70` | when Claude's 5-hour usage window is at least this full (%), a Claude process that starts (new agent, or restart after being stopped) on an Opus model runs on `sonnet` instead and the log says so; the agent keeps its model setting and returns to it on a later start once the window resets. A running process is never switched (0 = off) |
| `PASEO_RETRY_MAX` | `3` | automatic retries of a turn that fails with a transient error, returns nothing, or stops in the middle of a tool call; a retry after partial output asks the model to continue, otherwise the prompt is resent (0 = off) |
| `PASEO_RETRY_BASE_SECS` | `5` | delay before the first retry; doubles each attempt, max 60s |
| `PASEO_STALL_SECS` | `1200` | a running turn with no output from the `claude` process for this long (and no tool call in progress, no pending permission, no sub-agents working, no compaction) is treated as stuck and retried (0 = off) |
| `PASEO_RESUME_AFTER_LIMIT` | `true` | when the Claude or Codex usage limit stops a turn, keep the turn open, wait until the limit resets (plus a minute) and continue automatically; messages sent meanwhile try again at once and then run after it; stop cancels the wait. Gives up if the reset is more than 8 days away |
| `PASEO_LIMIT_POLL_SECS` | `1800` | how often to try again when the provider doesn't say when the limit resets |
| `PASEO_CLAUDE_CONTEXT_WINDOW` | `200000` | Claude context window used for that check (`[1m]` models use 1M) |
| `PASEO_DELETE_PROJECT_FILES` | `safe` | what removing a project does to its folder: `safe` deletes it only when nothing would be lost (see above); `all` deletes any project folder inside your home; `never` keeps everything |
| `PASEO_TIMELINE_UNLOAD_SECS` | `600` | drop idle timelines from memory |
| `PASEO_DEFAULT_SYSTEM_PROMPT` | built-in low-resource note | instructions added to every agent (Claude `--append-system-prompt`, Codex `developerInstructions`); the default tells agents not to run, serve or test the app locally on a small VM, and to ask every question up front, then finish the task unattended without checking in. Set to an empty string to disable |
| `PASEO_CLAUDE_SUBAGENT_PROMPT` | built-in sub-agent note | instructions added to Claude Code agents only, after the ones above; the default tells them to hand bigger or independent parts of a task to parallel background sub-agents (Agent tool) and end the turn at once, without waiting or polling, so the chat stays free for your next message while they work; each result comes back as a notification the CLI acts on in a turn of its own, which the daemon records like any other (the same for background shell commands and workflows; their cards get their final status even when no turn follows). Sub-agents live inside the agent's own `claude` process, so they add parallelism on a machine that fits only one process. Set to an empty string to disable |
| `PASEO_CLAUDE_MAX_SUBAGENTS` | `2` | sub-agents (foreground or background) one Claude Code agent may run at once. The daemon registers a `PreToolUse` hook for `Agent`/`Task` and refuses further launches, with a reason the model acts on, until one reports back; once the machine has been strained (memory or CPU pressure, low free memory) for 30 s it allows one, and when memory is critical it starts none (a launch meeting that waits up to 45 s for it to recover before it is refused), and running ones carry on. A background sub-agent silent for 30 minutes stops counting against the cap (its report is taken for lost). A hook deny applies in every permission mode, Bypass included. Background shell commands and workflows don't count. `0` = no sub-agents |
| `CLAUDE_CODE_MAX_OUTPUT_TOKENS` | `64000` | passed to every `claude` process unless the daemon's own environment already sets it, so a long draft or diff is not cut at the CLI default |
| company role `maxTurns` | 120 / 80 / 50 | turns a company sub-agent may take before it stops: engineer, devops, qa 120; reviewer, researcher, designer, security, analyst, em, critic 80; the rest 50 (`src/company.rs`) |
| `PASEO_ZILONG_MCP_URL` | – | zilong-router MCP gateway (`http://<router>:20128/mcp`) for every Claude Code and Codex agent. See [MCP: zilong-router](#mcp-zilong-router) |
| `PASEO_ZILONG_API_KEY` | – | its API key, sent as a Bearer token |
| `PASEO_DEBUG_MCP` | on | `0`/`false`/`off` stops giving agents the built-in `feiyi` debug MCP server. See [MCP: feiyi](#mcp-feiyi) |
| `PASEO_CAVEMAN` | `ultra` | Token Saver terse-answer prompt level (always on): `lite`, `full`, `ultra`, `wenyan-lite`, `wenyan`, `wenyan-ultra`. See [Token Saver](#token-saver) |
| `PASEO_PONYTAIL` | `ultra` | Token Saver minimal-code prompt level (always on): `lite`, `full`, `ultra` |
| `PASEO_SECRET_GUARD` | on | `0` turns off the Claude Code hook that denies tool calls reading secret files (`~/.paseo-lite` except `roles/` and `uploads/`, Claude/Codex credentials, `~/.ssh`, `/proc/*/environ`) or secret environment variables. Agents also start without the daemon's secrets in their environment (`GH_TOKEN` stays for git). String matching, not a sandbox |

A systemd unit is in `contrib/feiyi.service`.

## MCP: zilong-router

Set `PASEO_ZILONG_MCP_URL` to a [zilong-router](https://github.com/sudtanj/zilong-router) MCP gateway
(`http://<router>:20128/mcp`, or `/mcp/all` to list every tool directly) and every Claude Code and Codex agent gets
it as one Streamable HTTP server, `zilong-router`, next to the servers in your `~/.claude.json`, project `.mcp.json`
and `~/.codex/config.toml`. Register the actual MCP servers in the router's dashboard.

- Claude Code: `--mcp-config ~/.paseo-lite/claude-mcp.json`, written at startup with mode 0600 (it also holds
  the `feiyi` server below; removed when neither is configured).
- Codex: `codex app-server -c mcp_servers.zilong-router.url=… -c mcp_servers.zilong-router.bearer_token_env_var="PASEO_ZILONG_API_KEY"`.
- `PASEO_ZILONG_API_KEY` is sent as `Authorization: Bearer …`; leave it unset for a router on loopback that doesn't
  require keys. The key never appears on a command line, but the agents inherit it in their environment.

Both are read once at startup; restart the daemon to change them. MCP tool calls ask for permission like any other
tool (Claude's permission prompt; Codex approvals and MCP elicitations, where requests with form fields or a URL,
which the app can't show, are declined). In a GitHub Actions workflow:

```yaml
env:
  PASEO_ZILONG_MCP_URL: ${{ secrets.PASEO_ZILONG_MCP_URL }}
  PASEO_ZILONG_API_KEY: ${{ secrets.PASEO_ZILONG_API_KEY }}
```

### MCP servers added in the app

Settings can also hold your own HTTP MCP servers (`mcp.servers` in the daemon config: name, URL, optional bearer
token, and whether Claude Code and Codex each get it). They are stored in `daemon-config.json` (mode 0600, tokens
included) and the app only sees whether a token is set. Names are 1-64 characters of letters, digits, `-` and `_`,
unique, not `zilong-router` or `feiyi`; URLs are `http://` or `https://` with a host, without credentials (`user:pass@`), query or fragment (put the secret in
the token field); at most 32 servers. An `http://` server receives its bearer token in cleartext, so use `https://`
unless it is on loopback or a trusted network. Changing a server's URL to another scheme, host or port needs the token
re-entered (or cleared); the stored token is never sent to a different origin. The daemon's `rpc` debug MCP tool
cannot change the daemon config.

Changes apply to agent processes started afterwards, not running ones: Claude Code reads the rewritten
`claude-mcp.json` at its next spawn; Codex gets `-c mcp_servers.<name>.url=…` when its shared app-server next starts
(it exits after `codex_idle` with no turns). A token reaches Codex as `PASEO_MCP_TOKEN_<NAME>` (upper case, `-` as
`_`) on the app-server's environment, never on a command line, and is masked from agent shells like the other `PASEO_*`
variables.

## OpenCode security

- Permissions: `OPENCODE_CONFIG_CONTENT` sets `ask` for bash, edit, write, webfetch, read and
  `external_directory`, for the top level and for the `build` and `plan` agents. Outside-project access is prompted in build mode and refused in bypass. The plan mode is read-only. Bypass
  answers `once` for a chat that is in bypass mode and rejects `external_directory` and `doom_loop`; in other modes both
  are asked like any request. Every request, bypass included, is string-matched against the secret-path and
  secret-variable rules and rejected on a match; a path in a request is also resolved against the chat's directory or its git root, so a
  symlink to `auth.json` is caught. This is matching on text, not a sandbox. A guard plugin for OpenCode is not built yet.
- A project's own `opencode.json` is merged by OpenCode and feiyi cannot switch that off (the documented config options
  have no such switch). The per-agent permissions above stop it from loosening the defaults, but it can still add MCP
  servers, plugins and agents. Do not point OpenCode chats at a repository you do not trust.
- The key file for zilong-router is written before each server start and removed when the server stops. Before it uses
  the password, feiyi sends one request without it and requires a 401; any other answer kills the server and fails the turn.
- The child gets an allowlist of environment variables (`PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`, `SHELL`,
  proxy and CA variables, `GH_TOKEN`) plus a random per-launch `OPENCODE_SERVER_PASSWORD`, the config and `OPENCODE_DISABLE_AUTOUPDATE=1`.
  Provider keys such as `ANTHROPIC_API_KEY` are not passed; log in with `opencode auth login`.
- The server listens on 127.0.0.1 only. The password keeps other local users and browsers out. The agent's own shell
  inherits it, so it does not protect against the agent. For real isolation run OpenCode under bwrap or as a separate user.
- `{file:}` references in the zilong-router header are not verified against a real OpenCode install.

## What OpenCode lacks

- No waiting out usage limits, no auto-compact, no company roles or sub-agents, no slash commands, no image attachments
  (the text arrives with a note), no reasoning-effort picker, no plan or limit windows, no Token Saver RTK, no per-server MCP
  toggles, no Paseo tool bridge.
- Every switch to OpenCode is a cold start. The model picker stays empty ("Start an OpenCode chat to load models") until the
  first OpenCode chat when no cache exists.
- OpenCode's own network traffic (providers, sharing) is outside feiyi's control; feiyi only sets `OPENCODE_DISABLE_AUTOUPDATE=1`.
- Not yet verified against a real install: event and route shapes, the model filter, the permission config keys and the
  server password check.

## Antigravity security

- Permissions: the chat's mode maps to `agy`'s `default`, `accept-edits` and `plan` through `session/set_mode`. Bypass
  answers every permission request with allow, after the secret-guard verdict. In the other modes a request that names a
  path outside the project is always asked, never auto-allowed.
- The guard is best effort. `agy` runs reads, and some other tools, without sending a permission request, so feiyi
  never sees them: a read of a secret file is not blocked. This is matching on text for the requests that do arrive, not a
  sandbox. For real isolation run `agy` under bwrap or as a separate user.
- The child gets an allowlist of environment variables (`PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`,
  `SHELL`, proxy and CA variables, `GH_TOKEN`), `GEMINI_API_KEY`, `AGY_ADC_AUTH`, `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` and
  `DBUS_SESSION_BUS_ADDRESS` when the daemon has them, and `AGY_CLI_DISABLE_AUTO_UPDATE=true`. Other provider keys such as
  `ANTHROPIC_API_KEY` are not passed.
- zilong-router is passed through `mcpServers` when its URL and key are set and `agy` advertises HTTP MCP. The key goes to
  the process's stdin and is not logged. The `feiyi` debug server is not passed.

## What Antigravity lacks

- No waiting out usage limits, no auto-compact, no reasoning-effort picker, no slash commands, no image attachments (the
  text arrives with a note), no `feiyi` debug MCP server, no company roles or sub-agents, no Token Saver RTK.
- The model picker stays empty until the first Antigravity chat.
- `PASEO_AGENT_MB` is a capacity estimate only. The idle kill is the only memory control; an exit 137 reads "probably out of
  memory".
- Not yet verified against a real install: the ACP message shapes, usage fields, the model list location, session reload, the
  token file path and which tools run without a permission request. The list is in
  `docs/plans/antigravity-provider/release-gate.md`.

## MCP: feiyi

Every Claude Code and Codex agent (and its sub-agents) also gets `feiyi`, an MCP server built into the daemon
for inspecting and debugging the daemon itself. It is served on the daemon's own listener as `POST /mcp` (Streamable
HTTP, JSON replies only, no sessions) at `http://127.0.0.1:<port>/mcp`, the port taken from `PASEO_LISTEN`; it is
disabled, with a warning, when no local address can be derived from it. Requests need `Authorization: Bearer <token>`,
a random token made at each daemon start, and must come from this machine. Claude Code reads the token from the same
0600 `--mcp-config` file as zilong-router; Codex from `PASEO_LITE_MCP_TOKEN` on the app-server's environment
(`bearer_token_env_var`). It never appears on a command line or in the log.

| Tool | What it returns |
|---|---|
| `daemon_status` | version, pid, uptime, config with secrets redacted (Token Saver levels under `config.tokenSaver`), turn capacity (limit, running, queued, ceiling and what bounds it, last grow/shrink decision), cgroup memory/swap/pids, memory and CPU pressure, load average, and `rpcErrors`: the `rpc_error` replies sent to apps since start, counted by request type and error |
| `list_agents` | `{limit=20, includeArchived=false}`: the most recently updated agents: provider, title, cwd, status, CLI slot or queue position, queued messages, retry/limit state, last activity and error, pending permissions |
| `agent_timeline` | `{agentId, limit=50}`: the agent's latest timeline rows, long text cut to ~2000 characters |
| `agent_processes` | live `claude` processes (agent, pid, busy, holding sub-agents, idle time, RSS/swap and descendants from `/proc`), prompts waiting for a slot, the shared `codex app-server`, the shared `opencode serve` (pid, port, stream state, memory, threads, open files) |
| `daemon_logs` | `{lines=200, filter?}`: recent log lines (the last 2000, at every level, are kept in memory even when `PASEO_LOG_CONSOLE_LEVEL` hides them) |
| `list_projects` | projects and workspaces with agent counts |
| `rpc` | `{message}`: one app-protocol session message through the same handler the app uses, returning its replies. Can change state |

Set `PASEO_DEBUG_MCP=0` to turn it off. The server was named `paseo-lite` before the rename, so Claude Code
permission rules for its tools must now name `mcp__feiyi__…`.

## Token Saver

Ported from zilong-router's Token Saver (9router's page of the same name). zilong-router rewrites proxied API requests; feiyi does not proxy the API, so it works through the CLIs instead:

- **Caveman** (`PASEO_CAVEMAN=lite|full|ultra|wenyan-lite|wenyan|wenyan-ultra`, `ultra` by default): a terse-style system prompt for shorter answers.
- **Ponytail** (`PASEO_PONYTAIL=lite|full|ultra`, `ultra` by default): biases the model toward minimal code.

  Both are always on at `ultra` by default and appended to every agent's system prompt after the other instructions (Claude `--append-system-prompt`, Codex `developerInstructions`). `PASEO_CAVEMAN` / `PASEO_PONYTAIL` only choose another level; they can't be turned off: `off` or an unknown level logs a warning and uses `ultra`.
- **RTK** (always on, no setting; Claude Code only, and it rewrites only in **Bypass** mode): compacts the output of git status/diff/log/show, grep/rg, find, ls, tree and cargo/npm/go build and test before it reaches the model, often 60-90% fewer tokens. At startup the daemon writes `~/.paseo-lite/claude-settings.json` with a `PreToolUse` hook on Bash (`feiyi pre-tool-hook`, which runs the secret guard and then RTK in one process; 15 s timeout) and starts `claude` with `--settings <that file>`, which adds to your own settings. The hook rewrites a plain, single command of that kind to `feiyi rtk -- '<command>'`, which runs it with `sh -c` (stderr merged into stdout, stdin and exit code kept) and prints the compressed output with a one-line note, or the output as is when no filter matched. Anything else runs unchanged: pipes, `&&`/`||`/`;`/`&`, redirections other than `2>&1`, heredocs, `$`/backtick expansion, `cd`, variable prefixes, background shells, and any error in the hook. It only rewrites in **Bypass** mode, and never sets a permission decision: Claude Code checks permissions against the rewritten command, so in the other modes it would stop matching your allow rules and the read-only command list and ask where it otherwise wouldn't. Append `| cat` to a command to see its raw output. Codex agents get no RTK for now: Codex's own `PreToolUse` hooks (with `updatedInput`) sit behind the experimental `codex_hooks` feature and a hook-trust step, which feiyi does not turn on.

`daemon_status` shows the active settings under `config.tokenSaver`.

## Code graph

feiyi keeps a graph of each project's code: files and symbols as nodes, calls and imports as edges. It is built per project directory and stored as plain rows in the backup Turso database, so it needs `backup.tursoUrl` and `backup.tursoToken`. Without them, or with `"codeGraph": false`, every graph tool answers "code graph is off: set backup.codeGraph=true with backup.tursoUrl and backup.tursoToken".

**The graph rows are stored unencrypted**, unlike the encrypted backup items: file paths, symbol names and line ranges are readable by anyone with access to the database. Set `"codeGraph": false` in the `backup` section of `daemon-config.json` to turn the graph off (the tools then answer with the same error and the Grep/Read hook is not installed). It is on by default whenever the Turso URL and token are set; no passphrase is needed. The database stays small: at most 12 projects, 80,000 rows per project and 400,000 rows in total, least recently used projects evicted first, and a project's rows are deleted when its last workspace is archived or, in a daily sweep, when its directory is gone or unused for 14 days. The graph is built on first use and refreshed when files change.

The `feiyi` MCP server (see [MCP: feiyi](#mcp-feiyi)) has five tools for it, each taking the project directory as `dir`:

| Tool | What it returns |
|---|---|
| `graph_query` | `{q, depth, budget}`: the symbols or files whose name or path contain `q`, with their callers, callees and imports up to `depth` edges |
| `graph_impact` | `{symbol, budget}`: everything that calls the symbol, directly or through other callers, grouped by file |
| `graph_path` | `{from, to}`: the shortest chain of calls and imports between two symbols or files |
| `graph_report` | file, symbol and edge counts, communities, the most depended-on nodes and the last scan |
| `graph_rebuild` | rescans the project and rewrites every row, ignoring the stored hashes |

`graph_rebuild` is only needed when the graph looks wrong.

For Claude Code, the daemon also adds a `PreToolUse` hook (`feiyi graph-hook`, 5 s timeout, in the same `claude-settings.json` as the RTK hook) on Grep and Read. Before a Grep it looks up the longest plain word of the pattern; before a Read of a file over 300 lines with no `offset` or `limit` it looks up the file's path. It calls `graph_query` with depth 1 and a 1500 character budget, and gives the answer to Claude as extra context. The hook is advisory: the tool always runs. It only runs when the working directory itself contains `.git`, so scratch directories are never indexed. If Turso is not configured, the daemon does not answer within 3 s, or nothing matches, the hook prints nothing. It reads the daemon's bearer token from the private MCP config file in the state directory, never from the command line.

Limits: 12 projects, 80,000 rows per project and 400,000 rows in total. A project nobody queried for 14 days is removed, and a project's rows are deleted when the last workspace on its directory is archived.

## Layout

```
src/main.rs              entry, runtime, signals
src/manager.rs           agent state actor: turns, queueing, timeline merge, persistence
src/capacity.rs          auto capacity: ceiling, pressure readings, grow/shrink
src/rpc.rs               Paseo session RPC handlers
src/snapshot.rs          wire projections (agent snapshot, workspace, timeline entry)
src/session.rs           per-connection hello/auth + fan-out (transport agnostic)
src/server.rs            HTTP + /ws + embedded UI
src/relay.rs, e2ee.rs    relay v2 client + NaCl box channel
src/providers/claude*.rs Claude Code pool + stream-json parser
src/providers/codex*.rs  shared Codex app-server client + event mapping
src/providers/opencode*.rs shared `opencode serve` client, SSE reader + event mapping
src/http1.rs             HTTP/1.1 request and response parsing shared by push and OpenCode
src/mcp.rs               MCP servers for agents (zilong-router, feiyi) as Claude --mcp-config / Codex -c overrides
src/mcp_server.rs        the built-in feiyi debug MCP server (/mcp)
src/token_saver/         Token Saver: Caveman/Ponytail prompts, RTK output compression + Claude Bash hook
src/store.rs             agents.json + JSONL timelines
src/usage.rs             token/cost ledger per provider and model, price list
web/index.html           built-in pairing page (QR behind the password)
contrib/feiyi.service    systemd user unit
```

## Support the project

feiyi is built and maintained by one person in their spare time. If it saves you time or money, you can support continued development:

- **GitHub Sponsors:** https://github.com/sponsors/sudtanj (monthly or one-time)
- **Star the repo**, report bugs and share it: it helps more than you'd think.
- **Commercial license, hosted/managed setups, custom features or consulting:** contact [@sudtanj](https://github.com/sudtanj) on GitHub.

## License

**Source-available: free for personal use, paid for commercial use.**

- Modifications and original code are under the [PolyForm Noncommercial License 1.0.0](LICENSE-POLYFORM-NONCOMMERCIAL.md), Copyright (c) 2025-present Sudono Tanjung. You can run, read and modify it for personal and other noncommercial use at no cost.
- **Commercial use** (in or for a business, as a hosted service, or in a commercial product) needs a paid commercial license: contact [@sudtanj](https://github.com/sudtanj).
- The portions derived from [Paseo](https://github.com/getpaseo/paseo) (Copyright (c) Mohamed Boudra) stay under [Apache-2.0](LICENSE-APACHE), and versions published before the license change remain available under it. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

## Testing

```sh
cargo test --bins          # unit tests (config, cleanup guards, push, snapshots, retries)
cargo test --test e2e      # integration tests: real binary over HTTP/WebSocket with a fake claude CLI
cargo test --release --test bench -- --ignored --nocapture   # benchmark on simulated small machines (needs Docker), see below
```

CI runs the unit and integration tests on every push and pull request, and the rolling `latest` release is only published when they pass.

## Benchmark

The Benchmark workflow (`.github/workflows/bench.yml`) runs `tests/bench.rs` on an amd64 and an arm64
runner whenever code changes on `main` (or from the Actions tab), and rewrites the numbers below and in
the summary near the top. Each simulated machine is a Docker container with that machine's memory
(swap off) and CPU quota. feiyi reads its limits from the container's cgroup, so the auto capacity
it picks is the one it would pick on that machine:

| System | Runner | Memory | CPUs |
|---|---|---:|---:|
| GCP e2-micro (free tier), sustained baseline | amd64 | 1 GB | 0.25 |
| 512 MB VPS | amd64 | 512 MB | 1 |
| Small VPS | amd64 | 4 GB | 2 |
| 1 GB single-board computer (Orange Pi Zero 3, Raspberry Pi 3) | arm64 | 1 GB | 4 |
| OCI Ampere A1 (free tier, scaled to the runner) | arm64 | 12 GB | 4 |

A fake `claude` CLI stands in for Claude Code. It holds 200 MiB like a real process does (`BENCH_CLAUDE_MB`),
and answers each prompt with a turn of about 1 s: streamed text, a tool call and a final message. On each
system the benchmark runs:

- one chat for 10 turns: the first turn starts the CLI process, the rest reuse it;
- 6 chats started at once, 3 turns each. These turns queue for the CLI slots the daemon allows on that
  machine, and turn latency includes that wait.

It records turn latency, the peak RSS of the daemon, the peak memory of the whole container (daemon plus
`claude` processes), the most `claude` processes running at once, the capacity the daemon chose, and OOM
kills. Auto capacity waits 10 s of calm before adding a worker here (`PASEO_AUTO_STABLE_SECS`;
the default is 150 s), so the runs show it growing. The benchmark fails on any failed turn or OOM kill, and
the README is only updated when every system passes.

```sh
docker pull ubuntu:24.04
BENCH_SYSTEMS=gcp-e2-micro,vps-512m cargo test --release --test bench -- --ignored --nocapture
```

<!-- bench:report -->
#### x86_64 runner

Measured 2026-12-29 on x86_64 at commit `f44b673`, binary 4.5 MiB. The fake `claude` holds 200 MiB and streams each turn in about 1 s (5 text deltas, a tool call, a final message).

### GCP e2-micro (free tier): 1 GB, 0.25 vCPU sustained

`--memory 1g --cpus 0.25` (`gcp-e2-micro`). Listening 0.16 s after `docker run`; idle 3 s later: daemon 12.7 MiB RSS, container 7.6 MiB.

| Scenario | Turns | Errors | Wall | p50 turn | p99 turn | Peak daemon RSS | Peak container memory | Peak `claude` processes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 chat, first turn (starts the CLI) | 1 | 0 | 1.30 s | 1.30 s | 1.30 s | 12.7 MiB | 234.3 MiB | 1 |
| 1 chat, 9 more turns | 9 | 0 | 7.32 s | 0.81 s | 0.81 s | 12.7 MiB | 234.3 MiB | 1 |
| 6 chats at once, 3 turns each | 18 | 0 | 20.86 s | 6.09 s | 8.18 s | 12.7 MiB | 460.4 MiB | 2 |

Auto capacity: limit 1 (ceiling 2) from 1024 MB and 1 CPU(s) seen in the cgroup. OOM kills: 0.

### 512 MB VPS: 512 MB, 1 vCPU

`--memory 512m --cpus 1` (`vps-512m`). Listening 0.13 s after `docker run`; idle 3 s later: daemon 12.7 MiB RSS, container 7.0 MiB.

| Scenario | Turns | Errors | Wall | p50 turn | p99 turn | Peak daemon RSS | Peak container memory | Peak `claude` processes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 chat, first turn (starts the CLI) | 1 | 0 | 0.95 s | 0.95 s | 0.95 s | 12.7 MiB | 234.2 MiB | 1 |
| 1 chat, 9 more turns | 9 | 0 | 7.32 s | 0.81 s | 0.81 s | 12.7 MiB | 234.2 MiB | 1 |
| 6 chats at once, 3 turns each | 18 | 0 | 17.08 s | 5.69 s | 5.71 s | 12.7 MiB | 234.3 MiB | 1 |

Auto capacity: limit 1 (ceiling 1) from 512 MB and 1 CPU(s) seen in the cgroup. OOM kills: 0.

### Small VPS: 4 GB, 2 vCPU

`--memory 4g --cpus 2` (`vps-2c-4g`). Listening 0.12 s after `docker run`; idle 3 s later: daemon 12.6 MiB RSS, container 7.1 MiB.

| Scenario | Turns | Errors | Wall | p50 turn | p99 turn | Peak daemon RSS | Peak container memory | Peak `claude` processes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 chat, first turn (starts the CLI) | 1 | 0 | 0.96 s | 0.96 s | 0.96 s | 12.6 MiB | 234.1 MiB | 1 |
| 1 chat, 9 more turns | 9 | 0 | 7.32 s | 0.81 s | 0.81 s | 12.6 MiB | 234.1 MiB | 1 |
| 6 chats at once, 3 turns each | 18 | 0 | 5.35 s | 1.17 s | 2.21 s | 12.6 MiB | 912.9 MiB | 4 |

Auto capacity: limit 4 (ceiling 4) from 4096 MB and 2 CPU(s) seen in the cgroup. OOM kills: 0.

#### aarch64 runner

Measured 2026-12-29 on aarch64 at commit `f44b673`, binary 3.7 MiB. The fake `claude` holds 200 MiB and streams each turn in about 1 s (5 text deltas, a tool call, a final message).

### 1 GB single-board computer (Orange Pi Zero 3, Raspberry Pi 3): 1 GB, 4 cores

`--memory 1g --cpus 4` (`sbc-1g`). Listening 0.16 s after `docker run`; idle 3 s later: daemon 11.1 MiB RSS, container 7.2 MiB.

| Scenario | Turns | Errors | Wall | p50 turn | p99 turn | Peak daemon RSS | Peak container memory | Peak `claude` processes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 chat, first turn (starts the CLI) | 1 | 0 | 0.94 s | 0.94 s | 0.94 s | 11.1 MiB | 234.0 MiB | 1 |
| 1 chat, 9 more turns | 9 | 0 | 7.45 s | 0.83 s | 0.84 s | 11.1 MiB | 234.0 MiB | 1 |
| 6 chats at once, 3 turns each | 18 | 0 | 8.08 s | 2.68 s | 2.71 s | 11.1 MiB | 460.3 MiB | 2 |

Auto capacity: limit 2 (ceiling 2) from 1024 MB and 4 CPU(s) seen in the cgroup. OOM kills: 0.

### OCI Ampere A1 (free tier, scaled to the runner): 12 GB, 4 OCPU

`--memory 12g --cpus 4` (`oci-a1`). Listening 0.09 s after `docker run`; idle 3 s later: daemon 11.1 MiB RSS, container 7.1 MiB.

| Scenario | Turns | Errors | Wall | p50 turn | p99 turn | Peak daemon RSS | Peak container memory | Peak `claude` processes |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 chat, first turn (starts the CLI) | 1 | 0 | 0.90 s | 0.90 s | 0.90 s | 11.1 MiB | 234.1 MiB | 1 |
| 1 chat, 9 more turns | 9 | 0 | 7.51 s | 0.83 s | 0.86 s | 11.1 MiB | 234.1 MiB | 1 |
| 6 chats at once, 3 turns each | 18 | 0 | 2.59 s | 0.81 s | 0.97 s | 11.1 MiB | 1591.0 MiB | 7 |

Auto capacity: limit 8 (ceiling 8) from 12288 MB and 4 CPU(s) seen in the cgroup. OOM kills: 0.
<!-- /bench:report -->
