# Antigravity provider

Status: draft for design, engineering manager and engineer. Written by the PM. The lead's decisions are fixed and are not reopened here. Modeled on `docs/plans/opencode-provider/spec.md`.

## Who it is for

Someone who runs feiyi on a small machine (1 GB is the target), drives it from the Paseo app, and pays for Claude Code by plan or by token. They want a cheaper agent for routine work in the same app, with the same projects, timeline, permission prompts and Usage screen.

## User problem

feiyi runs three agent CLIs today: Claude Code, Codex and OpenCode (`is_supported` in `src/providers/mod.rs` accepts `claude`, `codex`, `opencode`). The README documents the cost pressure: `PASEO_CLAUDE_DOWNSHIFT_PCT` exists because the Claude 5-hour window runs out, and the Usage row prices every turn. A user who wants Google's agent must leave the app, which loses the project list, history, phone permission prompts and the ledger.

Google's Antigravity CLI (`agy`) replaces Gemini CLI. It is a closed-source Go binary that speaks the Agent Client Protocol (ACP) over stdio with `agy acp`. One provider id gives the app Google's models through the user's own login.

Evidence limits: the cost motivation comes from the README and the lead's brief. I found no support tickets and have no count of users who want this. Everything about `agy`'s wire behavior below comes from research notes, not from running the binary, and is marked "unverified". This is a hypothesis, measured as described below.

## Provider id the app expects

The id is `antigravity`. `web/app/src/components/provider-icons.ts:28` keys the provider icon by `antigravity`, and `provider-icons.test.ts:20` asserts that id has a mark before a host snapshot arrives. The key `agy` in `web/app/src/assets/acp-provider-icons.ts:4` belongs to a different map, the bundled ACP profile artwork; `e2e/browser/terminal-profile-icons.spec.ts:15` shows a terminal profile with id `antigravity` and `icon: "agy"`. So the daemon reports `antigravity` and no web change is expected. The engineer confirms the app renders an unknown provider id's models and modes from the daemon's lists, as it did for `opencode`, and reports any hard-coded list.

## Announcement

feiyi now runs Google's Antigravity CLI as a fourth agent provider. Install `agy`, sign in once as the user that runs the daemon (`agy login --no-browser`, paste the code), and "Antigravity" appears in the provider list with the models your account offers, in Always ask, Accept edits and Plan modes, plus a dangerous Bypass mode. Text, reasoning and tool calls stream into the same timeline, permission prompts reach the app's approve and deny buttons, stop works, and a chat resumes after a restart. Antigravity takes its turn in the same one-CLI-at-a-time queue as the others, so a 1 GB machine still holds one agent CLI at a time.

## Smallest version worth shipping

The lead's v1 scope and nothing else. Cut order if time runs short: bypass mode, the model cache on disk, the usage ledger rows, zilong-router injection. Do not cut permissions, cancel or the memory release gate. Without them the provider is unsafe or unusable on the target box.

## Hypothesis and success metric

Hypothesis: users with `agy` installed will move a meaningful share of turns to it because it costs less than Claude.

Primary metric: within 30 days of release, at least 20 percent of turns on a daemon that has `agy` on its PATH run on provider `antigravity`. Read it from the turn counts per provider in `~/.paseo-lite/usage.json`. feiyi has no telemetry, so the lead measures on their own daemons and treats the result as a sample of one to a few users.

Cheapness: the ledger books cost 0 for a subscription, so it cannot show savings. The lead compares the monthly Claude bill or window usage before and after. If the primary metric is met and the Claude spend did not fall, the hypothesis is false.

Guardrails: turns ending in TurnFailed stay under 5 percent of antigravity turns (stop promoting above 10 percent after two weeks), and no daemon on a 1 GB box is OOM-killed while `agy` is the active CLI. If the primary metric is below 5 percent after 30 days, stop work on deferred items.

## Assumptions

1. `agy` 1.5.1 or later speaks ACP protocol v1 as JSON-RPC 2.0, one JSON object per line, on `agy acp`. Unverified; no one ran the binary.
2. ACP methods exist as listed in the brief: `initialize`, `authenticate`, `session/new`, `session/load`, `session/fork`, `session/prompt`, `session/cancel`, `session/set_model`, `session/set_mode`, `session/set_config_option`. `session/update` carries `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `available_commands_update`. Wire shapes unverified against `agy`.
3. `session/request_permission` offers options Allow and Deny. The daemon answers with the `optionId` from the request, never a hard-coded id. Stop reasons are `end_turn`, `max_tokens`, `cancelled`, `refusal`.
4. One `agy acp` process can hold several sessions on one connection. If it cannot, `_MAX_ACTIVE` stays 1 and a second agent waits.
5. `agy acp` idles at 250 to 450 MB resident (research figure, unverified) and grows over time (upstream issues #2430 and #2891). On a 1 GB box that is most of the agent budget.
6. Mode ids follow the app's Claude set: `default`, `acceptEdits`, `plan`, `bypassPermissions`. ACP mode `accept-edits` maps to app id `acceptEdits`. Default mode is `default`. PM call, the same reuse of `bypassPermissions` the OpenCode spec made so the app shows its danger styling.
7. `PASEO_ANTIGRAVITY_IDLE_SECS` defaults to 120, below the 300 of the other CLIs, because the process is heavy. `PASEO_ANTIGRAVITY_MAX_ACTIVE` defaults to 1. Both are PM calls the lead can change.
8. ACP `usage` fields, if present, are cumulative per session: `input_tokens`, `output_tokens`, `thinking_tokens`, `cache_read_tokens`. Unverified.
9. A model option list arrives in the `session/new` response as a `model` config option. Unverified.

## Scope

In scope, v1:

- Provider id `antigravity`, accepted by `is_supported`, with its own modes, default mode and model list.
- One long-lived `agy acp` child per active use, stdio, no `--process-per-session`. Hard cap of 1 live `agy` process in feiyi.
- Turns, resume, cancel, streamed text, reasoning and tool calls in the timeline in the shapes the other providers produce.
- Permission prompts through the existing approve and deny flow.
- Models from the ACP `model` config option at session start, cached on disk.
- Per-turn usage from the diff of cumulative counters when ACP exposes them.
- Fourth slot in the one-CLI queue and four settings: `PASEO_ANTIGRAVITY_BIN` (default `agy`), `_IDLE_SECS`, `_MAX_ACTIVE`, `_KEEP_WARM` (default off).
- zilong-router through `session/new` `mcpServers` when the key can go over stdin only.
- Secret guard additions, version gate, memory controls, README updates.

## User-visible behaviour

### Installation and sign-in

The user installs `agy`, then either runs `agy login --no-browser` as the daemon user and pastes the code, or sets `GEMINI_API_KEY` and `modelProvider: gemini` in their own `~/.gemini/antigravity-cli/settings.json`. feiyi never writes that file and never prompts for keys. On a host with no keyring the README tells the user to set `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` in the daemon's environment; feiyi passes it to the child. `PASEO_ANTIGRAVITY_BIN` points feiyi at a binary that is not on PATH. `binary_available` never spawns anything.

### What the app shows

- Antigravity in the provider list when the binary is available; a missing binary follows what the app does today for Claude, Codex and OpenCode.
- Models as the ACP `model` option lists them, one default marked by the option's current value, else the first. No thinking picker in v1.
- Modes Always ask (`default`), Accept edits (`acceptEdits`), Plan (`plan`), Bypass (`bypassPermissions`, "Never ask (dangerous)", the same words as Claude).
- Streamed text, collapsible reasoning, tool rows that update in place by call id, the existing approve and deny prompt.
- Usage cards for antigravity models with tokens and cost 0, or no card when ACP reports no usage.

### Errors the user sees

- Binary missing: the turn fails naming the binary, giving the install link and `PASEO_ANTIGRAVITY_BIN`. Other providers keep working.
- Version below 1.5.1: the turn fails naming the installed and required versions and says to update `agy`.
- Not signed in (ACP `authenticate` required, or an auth error on `session/new`): the turn fails saying to run `agy login --no-browser` as the daemon user, or to set `GEMINI_API_KEY` and `modelProvider: gemini`, and mentions `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` on keyring-less hosts.
- Session gone on resume (`-32002`): feiyi starts a fresh session and adds a timeline notice that the old conversation could not be restored. This differs from OpenCode, which fails the turn.
- Process exited or did not answer `initialize` within 30 seconds: the turn fails with the last 2 KiB of stderr, and the next turn starts a new process.
- Provider-side errors pass through with `agy`'s message text. Usage-limit waiting does not apply.

### What happens on switch

Antigravity is the fourth CLI in the FIFO queue. When the next turn needs another CLI, running turns finish, the active CLI shuts down, then the next cold-starts. For antigravity, shutdown kills the `agy acp` process group. Model listing never starts `agy` while another CLI is active; it serves the disk cache, or an empty list with "Start an Antigravity chat to load models". A mode change never restarts the process (criterion 29). With one active process, a chat in a different project directory restarts it between turns (criterion 10), and the chat shows the normal "starting" state.

## Acceptance criteria

"Fake agent" means a test double that speaks ACP on stdio.

### Registration and configuration

1. WHEN the daemon is asked whether `antigravity` is supported THE SYSTEM SHALL answer yes, and WHEN asked about `gemini` or `agy` THE SYSTEM SHALL answer no.
2. WHEN the app lists modes for `antigravity` THE SYSTEM SHALL return exactly four modes with ids `default`, `acceptEdits`, `plan`, `bypassPermissions`, and the default mode SHALL be `default`.
3. WHEN `PASEO_ANTIGRAVITY_BIN` is set THE SYSTEM SHALL spawn that path, and WHEN unset THE SYSTEM SHALL spawn `agy` from PATH.
4. WHEN the binary does not exist and a turn is sent THE SYSTEM SHALL fail that turn with a message holding the binary name and install pointer and SHALL leave the other three providers working. (error)
5. WHEN `_KEEP_WARM`, `_IDLE_SECS` and `_MAX_ACTIVE` are unset THE SYSTEM SHALL use false, 120 and 1, and the README SHALL list all four variables with defaults.
6. WHEN `PASEO_ANTIGRAVITY_MAX_ACTIVE` is N and N turns run THE SYSTEM SHALL queue the N+1st until one ends. (boundary)

### Version gate

7. WHEN the first antigravity turn of a daemon run starts THE SYSTEM SHALL run `agy --version` once, log the version once, and cache the result for that run.
8. WHEN the version is 1.5.1 or higher THE SYSTEM SHALL continue, and WHEN it is 1.5.0 or lower THE SYSTEM SHALL refuse the turn with the message from "Errors the user sees". (boundary: 1.5.1 passes, 1.5.0 fails; 1.10.0 passes, so compare numbers, not strings)
9. WHEN the version output cannot be parsed THE SYSTEM SHALL log the first line once and continue, and the `initialize` protocol version check SHALL be the gate. WHEN `initialize` answers a protocol version other than 1 THE SYSTEM SHALL fail the turn naming both versions. (error)

### Process lifecycle

10. WHEN the first antigravity turn runs THE SYSTEM SHALL spawn one `agy acp` with `--disable-telemetry`, in its own process group, with the project directory of the agent whose turn starts it as cwd, and SHALL treat it as ready after `initialize` returns. WHEN `PASEO_ANTIGRAVITY_MAX_ACTIVE` is 1 and the next agent's directory differs from the one the process was spawned in THE SYSTEM SHALL restart the process between turns, until the release gate shows that a session's cwd is honoured. (amended after critic review)
11. WHEN `agy` is spawned THE SYSTEM SHALL NOT pass `--process-per-session`, and SHALL NOT keep more than one live `agy` process, counting the old one until its group is gone.
12. WHEN the child does not answer `initialize` within 30 seconds THE SYSTEM SHALL kill its group, fail the turn with the last 2 KiB of stderr, and let the next turn start it again. (error)
13. WHEN the child is spawned THE SYSTEM SHALL apply the same niceness, I/O priority, OOM score and file size limit as the other CLIs through `deprioritize`.
14. WHEN keep-warm is off and no turn ran for `_IDLE_SECS` THE SYSTEM SHALL kill the process group, and WHEN idle is 0 or a turn is running THE SYSTEM SHALL NOT stop it. (boundary)
15. WHEN the process is stopped by idle, a switch, a restart or daemon shutdown THE SYSTEM SHALL send SIGTERM to the group, SIGKILL after 3 seconds, and again after the leader exits. WHEN the daemon starts and finds a recorded `agy acp` pid still alive THE SYSTEM SHALL kill that group and SHALL NOT attach to it.
16. WHEN the child exits during a turn THE SYSTEM SHALL fail the turn with "Antigravity exited" plus the stderr tail, clear pending permissions, free the slot, and start a new process on the next turn. (error)

### Environment and sign-in

17. WHEN the child is spawned THE SYSTEM SHALL give it the standard allowlist (`PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`, `SHELL`, proxy and CA variables, `GH_TOKEN`) plus `AGY_CLI_DISABLE_AUTO_UPDATE=true` (the literal `true`), and `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`, `GEMINI_API_KEY`, `AGY_ADC_AUTH` and `DBUS_SESSION_BUS_ADDRESS` only when set in the daemon's environment. `agy --version` runs with the same environment.
18. WHEN the daemon starts or stops `agy` THE SYSTEM SHALL NOT create, edit or delete any file under `~/.gemini/antigravity-cli`. (QA compares modification times before and after.)
19. WHEN `session/new` or `initialize` reports that authentication is required THE SYSTEM SHALL fail the turn with the sign-in message and SHALL NOT call `authenticate` with any credential feiyi invented. (error)
20. WHEN `GEMINI_API_KEY` is set THE SYSTEM SHALL keep its value out of the daemon log, error text, the stderr tail, `debug_status`, `daemon_status` and `agent_processes`. (error: any printed value fails)

### Queue

21. WHEN the next queued turn is for antigravity and another CLI is active THE SYSTEM SHALL wait for running turns, shut that CLI down, then cold-start `agy`, in FIFO order with turns of other providers.
22. WHEN the next queued turn is for another CLI and antigravity is active THE SYSTEM SHALL wait for running turns, kill the `agy` group, and start the other CLI only after the group is gone, so no two CLIs hold a process at once.
23. WHEN the model list is requested while another CLI is active THE SYSTEM SHALL answer from cache without starting `agy`, and WHEN no cache exists THE SYSTEM SHALL return an empty list. (boundary)

### Models and modes

24. WHEN `session/new` returns a `model` config option THE SYSTEM SHALL build the model list from its values with `antigravity` as provider, write it to a cache file under `PASEO_LITE_HOME`, and mark the current value as default.
25. WHEN the cache file cannot be parsed THE SYSTEM SHALL ignore it and rebuild without failing. (error)
26. WHEN the `model` option is absent THE SYSTEM SHALL return an empty list and let a turn without a model run on `agy`'s own default. (error)
27. WHEN a turn names a model id not in the current list THE SYSTEM SHALL fail the turn before `session/prompt`, naming the id. (error)
28. WHEN a session is created or loaded THE SYSTEM SHALL call `session/set_mode` with `default`, `accept-edits` or `plan` for the agent's mode (`bypassPermissions` sends `default`) whatever mode `agy` reports as its own, read the mode back, and fail the turn naming both modes if it differs. WHEN the agent's mode is unchanged on a later turn of a loaded session THE SYSTEM SHALL NOT call it again. A mode changed while a turn runs applies to the next turn. (boundary; amended after critic review)
29. WHEN the mode is `bypassPermissions` THE SYSTEM SHALL NOT pass `--dangerously-skip-permissions` and SHALL auto-allow `session/request_permission` after the secret-guard verdict. No restart follows a mode change. (superseded by the lead: replaces the launch-flag rule)

### Turns, streaming and cancel

30. WHEN a turn is sent for an agent with no session id THE SYSTEM SHALL call `session/new` with the agent's directory, emit SessionStarted with the id, then `session/prompt`.
31. WHEN an agent has a stored session id THE SYSTEM SHALL call `session/load`, and WHEN it answers error -32002 THE SYSTEM SHALL call `session/new`, store the new id and add a timeline notice that the old conversation was lost. (error)
32. WHEN `session/load` fails with any other error THE SYSTEM SHALL fail the turn with that message and SHALL NOT start a new session. (error)
33. WHEN `agent_message_chunk` updates arrive THE SYSTEM SHALL emit `assistant_message` items with only the new text, `agent_thought_chunk` as `reasoning`, and `tool_call` / `tool_call_update` as `tool_call` items with a `callId` that later updates replace, status moving to completed or failed.
34. WHEN `session/prompt` returns `end_turn` THE SYSTEM SHALL emit TurnStarted once and TurnCompleted once, in that order, and for `max_tokens` THE SYSTEM SHALL complete the turn and add a timeline notice that output was cut off.
35. WHEN `session/prompt` returns `refusal` THE SYSTEM SHALL emit TurnFailed with a message saying the model refused, and no TurnCompleted. (error)
36. WHEN the user presses stop during a turn THE SYSTEM SHALL send `session/cancel`, and when the prompt returns `cancelled` emit TurnCanceled and neither TurnCompleted nor TurnFailed.
37. WHEN stop is pressed and no turn is running THE SYSTEM SHALL do nothing and report no error. (boundary)
38. WHEN notifications arrive for a session id that belongs to a different agent THE SYSTEM SHALL route each to its own agent, and SHALL ignore notifications for any session feiyi did not create or load. (boundary)
39. WHEN a line on stdout is not valid JSON, or a notification lacks an expected field THE SYSTEM SHALL log it at debug level and skip it, and SHALL NOT fail the turn. (error)
40. WHEN the response to `session/prompt` is empty (no text, tool or reasoning) THE SYSTEM SHALL use the same empty-turn handling as the other providers.
41. WHEN the default system prompt is non-empty THE SYSTEM SHALL deliver it in the first prompt of a new session as text before the user's message. Whether ACP or `agy` has a better channel is an open question.

### Permissions

42. WHEN `session/request_permission` arrives in a non-bypass mode THE SYSTEM SHALL send a Permission event, wait for the app, and reply with the `optionId` of Allow or Deny from the request.
43. WHEN the user denies THE SYSTEM SHALL reply with the Deny option and the turn SHALL continue to its end, the tool row shown as failed.
44. WHEN the turn is canceled or the process dies with a request pending THE SYSTEM SHALL drop it, clear the app's prompt, and ignore a later app reply without error. (error)
45. WHEN a request names a path or variable matching the secret guard, including the agy token file directory and `~/.gemini/antigravity-cli`, THE SYSTEM SHALL reject it in every mode. (error)
46. WHEN the mode is bypass and a `tool_call` update shows a secret-guard match THE SYSTEM SHALL send `session/cancel`, fail the turn naming the guarded path, and log it. `agy` runs reads and some other tools without a permission request, so reads are unguarded and this check is best effort, and the README says so. WHEN a request names a path outside the session directory in a mode other than bypass THE SYSTEM SHALL ask the app, never auto-allow. (amended after critic review)

### Usage

47. WHEN a `session/prompt` response or update carries cumulative `input_tokens`, `output_tokens`, `thinking_tokens` or `cache_read_tokens` THE SYSTEM SHALL book the difference from the value before the turn to the ledger under provider `antigravity` and the turn's model, with cost 0.
48. WHEN the first cumulative reading arrives after a `session/load` or a process start THE SYSTEM SHALL treat it as a baseline and book nothing, and WHEN a later reading is lower than the stored one THE SYSTEM SHALL re-baseline and book nothing, never a negative. Updates replayed during `session/load` SHALL NOT be counted. (boundary; amended after critic review)
49. WHEN ACP exposes no usage fields THE SYSTEM SHALL book no rows, cost 0, and not fail the turn. (error)

### MCP

50. WHEN `PASEO_ZILONG_MCP_URL` is set and `initialize` advertises HTTP MCP support THE SYSTEM SHALL pass `zilong-router` in `session/new` `mcpServers` with its bearer header, so the key travels only in the JSON on the child's stdin, never in argv, the environment or a file feiyi writes. (HTTP MCP capability unverified.)
51. WHEN the key cannot be delivered that way, or `initialize` does not advertise HTTP MCP THE SYSTEM SHALL skip zilong-router, log one line, and still start. (error)
52. WHEN any ACP message is logged THE SYSTEM SHALL redact `mcpServers` headers and the `GEMINI_API_KEY` value. THE SYSTEM SHALL NOT pass the feiyi debug MCP server, whatever `PASEO_DEBUG_MCP` says.

### Memory

53. WHEN the child exits with signal 9 or code 137 THE SYSTEM SHALL fail the turn with a message that says Antigravity was probably out of memory. THE SYSTEM SHALL NOT restart or kill the process because of its memory use; idle kill (criterion 14) is the only memory control and `PASEO_AGENT_MB` stays a capacity estimate. (amended by the lead: the RSS restart rule is dropped)
54. WHEN `agent_processes` is asked THE SYSTEM SHALL list the `agy acp` pid, memory, threads and idle time.
55. WHEN the release gate runs THE SYSTEM SHALL have a recorded RSS of `agy acp` on a 1 GB box after 1 turn and after 20 turns with nothing killing it (idle kill off), and SHALL hold the release above 600 MB, noted in the README next to the idle-cost sentence.

### Documentation

56. WHEN the change is merged THE SYSTEM SHALL have a README that names Antigravity as the fourth provider, extends the "One CLI at a time" row, covers the idle cost, lists four variables, the sign-in steps, the keyring flag, the bypass limit of criterion 46, and what Antigravity lacks.

### Added after critic review

57. WHEN the user presses stop while the turn is in the version gate, `initialize`, `session/new`, `session/load`, `session/set_model` or `session/set_mode` THE SYSTEM SHALL end the turn as canceled without sending `session/prompt`. WHEN stop is pressed before TurnStarted THE SYSTEM SHALL free the slot with no TurnCompleted or TurnFailed.
58. WHEN `session/new`, `session/load`, `session/set_model` or `session/set_mode` gets no answer in 30 seconds THE SYSTEM SHALL kill the group and fail the turn naming the method. (error)
59. WHEN a permission reply cannot be written THE SYSTEM SHALL fail the turn and kill the group, and WHEN the app leaves a permission request unanswered for 10 minutes THE SYSTEM SHALL reply `cancelled`, cancel the turn and clear the app's prompt. (error)
60. WHEN a `session/update` arrives for a turn whose `session/prompt` has not been sent yet, or has already answered, THE SYSTEM SHALL drop it, so history replayed by `session/load` never reaches the timeline.
61. WHEN a turn is silent for 10 minutes THE SYSTEM SHALL log one warning and add one timeline notice, and SHALL NOT kill the process. (boundary)
62. WHEN a line on stdout exceeds 8 MiB THE SYSTEM SHALL discard it up to its newline, log its length only, and keep reading. (boundary)
63. WHEN a hung prompt is abandoned after stop and another agent's turn is running THE SYSTEM SHALL end only the hung turn and kill the group when no turn remains. (boundary)
64. WHEN the next turn is for another CLI THE SYSTEM SHALL start it only after the stopping CLI's group is gone, including when the switch and the stop happen in the same queue pass, for OpenCode, Codex and Antigravity alike.

## Edge cases

The feiyi-edge-cases checklist, answered for this change.

- Inputs: an empty prompt follows the manager's handling. A directory with non-ASCII characters, spaces or `#` goes in `session/new` `cwd` as JSON, with no URL encoding, and the fake agent test checks the path comes back unchanged. A non-UTF-8 path is rejected with a message. A relative or empty cwd fails the turn without a request. Long prompts go as one JSON line with no limit of feiyi's own. Duplicate chunks cannot be told apart from repeats, so the daemon trusts ACP ordering.
- State: first run with no cache works (criterion 23). A daemon restart mid-turn kills the child (criterion 15), the stored session id survives, and the next message resumes with `session/load`; the running turn ends as "interrupted by restart". A session created but `session/prompt` failing leaves the id stored for the next turn. A retry after a prompt timeout can double-send: the engineer checks the session's last message before resending.
- Time and concurrency: two agents on one process route by session id (criterion 38). Every request except `session/prompt` has a 30-second timeout; a prompt has none and ends on the reply, cancel or child exit. A stdout reader and a stderr reader run separately so a full stderr pipe cannot block the child. Notifications after the prompt reply are ignored for the ended turn. Requests carry increasing integer ids; a response to an unknown id is dropped.
- Resources: one child, one reader pair, a 2 KiB stderr ring. Tool output clips at the existing 16 KiB. Memory is the main risk (assumption 5, criterion 53). Disk: only the model cache file is written; a failed write is logged and ignored.
- Permissions and trust: the child runs as the daemon user with an allowlisted environment. The token file and `~/.gemini/antigravity-cli` join the secret guard. The agent directory comes from the stored agent record, not the app's request. The child holds no listening socket, which is better than OpenCode's HTTP server, so no password question arises.
- Switching modes mid-chat: no restart (criterion 29); the new mode applies from the next turn (criterion 28). Agents in different project directories take turns and each switch pays a cold start (criterion 10).
- UI states: the empty model list shows the note above, loading is the normal cold-start state, and failures use the messages above. A disabled state is not needed.
- Closed binary: wire shapes may differ from ACP examples. Unexpected shapes are skipped (criterion 39). One end-to-end test against the real binary stays out of the default run.

## Non-goals

Not built in this change:

- The `-p --output-format stream-json` fallback.
- Image attachments (the text goes through with a note; it does not fail).
- Slash commands and `available_commands_update` display.
- Quota display or `agy usage`.
- Folder trust changes.
- Antigravity extensions and hooks.
- Auto-compact; the `PASEO_AUTO_COMPACT_*` settings do not apply.
- Waiting on usage limits; `PASEO_RESUME_AFTER_LIMIT` does not apply.
- `PASEO_ANTIGRAVITY_MODELS` override.
- Writing or reading `settings.json`, and handling API keys beyond passing the environment variables through.
- `session/fork`, `--process-per-session`, more than one live `agy` process.
- A sandbox. The secret guard matches text and is not isolation.
- The feiyi debug MCP server and per-server MCP toggles.
- Reasoning-effort options; the thinking picker stays empty.

## Risks

1. Wire shapes unverified. Mitigation: skip unexpected events, test with a fake agent, run one real-binary test before release.
2. Memory on a 1 GB box. Baseline 250 to 450 MB plus a leak upstream. Mitigation: one process, idle kill at 120 seconds as the only control, measured release gate over 20 unkilled turns (criterion 55). If the figure is above 600 MB, hold the release.
3. Reads and some other tools run inside `agy` without a permission request, so the secret guard cannot see them. Criterion 46 reacts only after a tool call starts. The README says so.
4. Closed source and fast releases. A new `agy` version can change ACP behavior. Mitigation: version gate, protocol check, README states the tested version.
5. Sign-in friction on a headless host: the pasted code and the keyring flag are easy to miss. Mitigation: the error message names both.
6. Cost 0 hides real quota use, so the Usage screen shows tokens but no spend. The README says so.
7. Cold start on every switch, plus a restart when the next chat's directory differs (criterion 10).
8. The adoption hypothesis may be wrong (see metric).

## Open questions

The lead can answer after the build starts; defaults apply until then.

1. Bypass guard: decided by the lead. No launch flag; bypass auto-allows after the guard (criterion 29).
2. Does `agy acp` support several concurrent sessions on one connection? Default: `_MAX_ACTIVE` is 1 until the engineer shows it does.
3. Does ACP from `agy` expose usage fields and a `model` config option? Default: if not, empty model list and no ledger rows (criteria 26 and 49).
4. How does `agy` accept a system prompt? Default: text before the first user message (criterion 41), which will repeat in transcripts.
5. Does `agy` advertise HTTP MCP and a header field in `mcpServers`? Default: skip zilong-router (criterion 51).
6. Memory of `agy acp` on a 1 GB box. Unknown until measured; it decides whether `PASEO_AGENT_MB` guidance changes and whether the provider ships at all on that size.
7. Default idle seconds (120) and max active (1) were my picks, not the lead's.
