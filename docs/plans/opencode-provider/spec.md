# OpenCode provider

Status: draft for design, engineering manager and engineer. Written by the PM. The lead's decisions are fixed and are not reopened here.

## Who it is for

Someone who runs feiyi on a small machine and drives it from the Paseo app, and who pays for Claude Code or Codex by the token or by the plan. They want to hand routine work to a cheaper model and keep using the same app, the same projects and the same chat screen.

## User problem

feiyi runs two agent CLIs, Claude Code and Codex (`is_supported` in `src/providers/mod.rs` accepts only `claude` and `codex`). Both are priced by their vendors. The README's Usage row shows the cost per model in the app's Usage screen, and the `PASEO_CLAUDE_DOWNSHIFT_PCT` setting exists because the Claude 5-hour window runs out. Both facts point the same way: users already feel the cost of the two providers and the repository already contains workarounds for it. A user who wants a cheaper model today must leave the app and run another tool by hand, which loses the project list, the timeline history, the permission prompts on their phone and the usage ledger.

OpenCode (https://opencode.ai) is a CLI that talks to many model providers (hosted APIs, subscription logins and local models), so one new provider id gives the app access to every model the user has connected there.

Evidence limits: the cost motivation comes from the README and the lead's brief. I have no measured count of users who want this, and no support tickets were found in the repository. This is a hypothesis, measured as described below.

## Announcement (what the finished thing is)

feiyi now runs OpenCode as a third agent provider next to Claude Code and Codex. Install OpenCode, run `opencode auth login` once on the machine, and "OpenCode" appears in the app's provider list with the models you connected, in the build and plan modes, with a bypass mode for unattended work. Chats stream text, reasoning and tool calls into the same timeline, permission prompts reach the app's approve and deny buttons, stop works, a chat resumes by its OpenCode session id, and the tokens and cost of every turn land in the Usage screen under the model that ran them. OpenCode takes its turn in the same queue as the other two CLIs, so a small machine still holds one agent CLI at a time.

## Smallest version worth shipping

Everything in the lead's v1 scope, and nothing else. The cut line is the non-goals section. If time runs short, cut in this order: bypass mode (the daemon can ship with build and plan only), the on-disk model cache, the PASEO_OPENCODE_PORT override. Do not cut permission prompts or cancel: without them the provider is unsafe or unusable.

## Hypothesis and success metric

Hypothesis: users with OpenCode installed will move a meaningful share of turns to it because it costs less per turn.

Primary metric: within 30 days of release, at least 20 percent of turns on a daemon that has the `opencode` binary on its PATH run on provider `opencode`. Read it from the usage ledger (`~/.paseo-lite/usage.json`, per provider and model), which already records provider, tokens and cost. Since feiyi has no telemetry, the lead measures this on their own daemons only and treats the result as a sample of one to a few users.

Guardrail metrics, checked on the same daemons: the share of opencode turns that end in TurnFailed stays under 5 percent, and the average cost per turn on opencode is lower than on the cheapest Claude model used in the same period. If the failure share is above 10 percent after two weeks, stop promoting the provider and fix reliability first.

## Assumptions

1. The OpenCode 1.x HTTP API behaves as upstream Paseo v0.12.0 relies on it. I did not run OpenCode; the endpoint list comes from the lead's brief.
2. The app already renders any provider id the daemon lists, so no app change is needed beyond what the daemon reports. If the app hard-codes provider names for icons or resume templates, the engineer reports it and uses a text fallback. The resume template `opencode --session {sessionId}` is already in the app, as the brief says.
3. `opencode serve` accepts a port flag and prints a line containing "listening on" to stdout when ready. A server that never prints it is a startup failure.
4. Mode ids follow the app's current conventions: the Claude set uses a camelCase id `bypassPermissions` for the dangerous mode, so the OpenCode bypass mode uses that same id, and the other two ids are the OpenCode agent names `build` and `plan`. The default mode is `build`. This is the PM call; see open questions.
5. A model id has the form `providerID/modelID`, split on the first slash only, because some model ids contain further slashes.
6. Cost reported by OpenCode on a `step-finish` part is in US dollars, the same unit as the other providers' ledger entries. A free or local model reports cost 0, which is booked as 0, not as unknown.

## Scope

In scope, v1:

- Provider id `opencode`, listed wherever `claude` and `codex` are listed, accepted by `is_supported`, with its own modes, default mode and model list.
- One long-lived `opencode serve` child on 127.0.0.1, one SSE stream, every request carrying the agent's working directory, as in the brief.
- Turns, resume by session id, cancel, streamed assistant text, reasoning and tool calls in the timeline with the item shapes the other providers produce.
- Models from OpenCode's connected providers, cached on disk like Codex's list.
- Modes from `GET /agent`: build, plan, and bypass.
- Permission prompts through the existing approve and deny flow.
- Tokens and cost per model into the usage ledger.
- MCP injection of zilong-router through `OPENCODE_CONFIG_CONTENT`, with its key kept in a 0600 file referenced by `{file:...}`; the built-in feiyi MCP server is not passed to OpenCode; the user's `opencode.json` is never read for writing or edited.
- The default system prompt (including the Token Saver text, as for the other providers) sent in the prompt's `system` field.
- The third slot in the one-CLI-at-a-time queue, the five `PASEO_OPENCODE_*` settings, `deprioritize` applied to the child, and README updates (provider list, the "One CLI at a time" row, the idle-cost sentence, the settings table, the MCP sections, the usage row).

## User-visible behaviour

### Installation

The user installs OpenCode with the official install script or `npm i -g opencode-ai`, then runs `opencode auth login` and picks a provider. feiyi never stores or prompts for API keys. The README documents these two steps and says that `PASEO_OPENCODE_BIN` points feiyi at a binary that is not on PATH.

The daemon checks for the binary with `binary_available`, which never spawns anything. It does not start OpenCode at daemon launch unless `PASEO_OPENCODE_KEEP_WARM` is true and OpenCode was the last used provider, the same rule as the other CLIs.

### What the app shows

- The provider list includes OpenCode when the binary is available. When it is missing, the provider is listed as unavailable with a message, or omitted, matching what the app does today for a missing Claude or Codex binary. The engineer confirms which and follows it.
- The model list shows each connected model once, labelled with its provider name and model name, with ids of the form `providerID/modelID`. One model is marked as the default: the first model of OpenCode's own configured default if the server reports one, otherwise the first model in the list.
- The mode picker shows Build, Plan and Bypass. Bypass is described as dangerous, in the same words as Claude's.
- A chat shows streamed text, collapsible reasoning and tool calls as rows that update in place by call id, as the other providers do.
- A permission request appears as the existing approve and deny prompt, with the tool name and its arguments.
- The Usage screen lists OpenCode models as their own cards, priced from OpenCode's reported cost, not from the LiteLLM price list.

### Errors the user sees

- Binary missing: starting or sending a turn on an opencode agent fails the turn with a message that names the binary, says it was not found, and gives the install command and `PASEO_OPENCODE_BIN`. The daemon does not crash and the other providers keep working.
- No provider connected: the model list is empty, and starting a turn fails with a message that says no OpenCode provider is connected and tells the user to run `opencode auth login` on the machine running feiyi. Providers whose source is not "api" and that are not connected are not offered.
- Server failed to start or did not print "listening on" within 30 seconds: the turn fails with the last lines of the child's stderr, clipped, and the daemon retries the start on the next turn.
- Unknown model id: the turn fails before sending, naming the id and telling the user to pick another model from the list.
- Provider-side errors from `session.error` (bad key, quota, network) fail the turn with OpenCode's message text unchanged. If the text reads like a usage limit, it is reported as the message only; waiting for limits is a non-goal for this provider.

### What happens on switch

OpenCode is the third CLI in the queue. Turns from every project and provider share one FIFO queue. When the next queued turn needs a different CLI than the active one, it waits for running turns to finish, the active CLI shuts down, and the next cold-starts. For OpenCode, shutting down means stopping the `opencode serve` child and closing the SSE stream. Switching to OpenCode costs one cold start, which the chat shows as a normal "starting" state, not as an error. Model listing for OpenCode never starts the server while another CLI is active; it serves the disk cache instead, as Codex does. When there is no cache and another CLI is active, the model list is empty with a "start an OpenCode chat to load models" note, not a forced switch.

## Acceptance criteria

Each item is written so QA can turn it into one test. "Fake server" means a test double that speaks the OpenCode HTTP and SSE API.

### Provider registration and configuration

1. WHEN the daemon is asked whether provider `opencode` is supported THE SYSTEM SHALL answer yes, and WHEN it is asked about `gemini` THE SYSTEM SHALL still answer no.
2. WHEN the app lists modes for `opencode` THE SYSTEM SHALL return exactly three modes with ids `build`, `plan` and `bypassPermissions`, and WHEN it asks for the default mode THE SYSTEM SHALL return `build`.
3. WHEN `PASEO_OPENCODE_BIN` is set THE SYSTEM SHALL spawn that path, and WHEN it is unset THE SYSTEM SHALL spawn `opencode` from PATH.
4. WHEN `PASEO_OPENCODE_BIN` names a file that does not exist and a turn is sent THE SYSTEM SHALL fail that turn with a message containing the binary name and the install command, and SHALL leave the Claude and Codex providers working. (error)
5. WHEN `PASEO_OPENCODE_KEEP_WARM`, `PASEO_OPENCODE_IDLE_SECS` and `PASEO_OPENCODE_MAX_ACTIVE` are unset THE SYSTEM SHALL default to the values the Codex equivalents use (true, 300 and auto), and the README SHALL list all five variables with their defaults.

### Server lifecycle

6. WHEN the first opencode turn is requested THE SYSTEM SHALL spawn one `opencode serve` child bound to 127.0.0.1 on a free port, in a neutral directory that is not the user's home directory, and SHALL treat the server as ready only after stdout prints "listening on".
7. WHEN a second opencode agent in a different project starts a turn THE SYSTEM SHALL reuse the same server process and SHALL send that agent's own directory in both the `directory` query parameter and the `x-opencode-directory` header on every request for it.
8. WHEN `PASEO_OPENCODE_PORT` is set to a free port THE SYSTEM SHALL use it, and WHEN it is unset THE SYSTEM SHALL pick a free port itself.
9. WHEN `PASEO_OPENCODE_PORT` names a port that is already in use THE SYSTEM SHALL fail the start with a message naming the port and the variable, and SHALL NOT silently pick another port. (error)
10. WHEN the daemon-chosen port is taken between selection and bind THE SYSTEM SHALL retry with a new free port up to 3 times before failing the turn. (boundary: the fourth attempt does not happen)
11. WHEN the child does not print "listening on" within 30 seconds THE SYSTEM SHALL kill it, fail the turn with the last stderr lines clipped to 2 KiB, and allow the next turn to start it again. (error)
12. WHEN the SSE stream opens THE SYSTEM SHALL treat the first event `server.connected` as the signal that the stream is live, and SHALL NOT send a prompt before it arrives.
13. WHEN the child process is started THE SYSTEM SHALL apply the same CPU niceness, I/O priority, OOM score and file size limit as the Claude and Codex children.
14. WHEN keep-warm is off and no opencode turn has run for `PASEO_OPENCODE_IDLE_SECS` THE SYSTEM SHALL stop the child and close the stream. WHEN the idle time is 0 or the turn is still running THE SYSTEM SHALL NOT stop it early. (boundary)

### One-CLI-at-a-time queue

15. WHEN the next queued turn is for opencode and Claude Code or Codex is active THE SYSTEM SHALL wait for running turns to finish, shut the active CLI down, then cold-start opencode, in FIFO order with turns from other providers.
16. WHEN the next queued turn is for Claude or Codex and opencode is active THE SYSTEM SHALL wait for running opencode turns to finish, stop the `opencode serve` process group (the child and everything it started), and start the other CLI only after that group is gone, which SHALL happen within 2 seconds of the switch in the normal case, so that at no moment do two CLIs have a process.
17. WHEN the model list for opencode is requested while another CLI is active THE SYSTEM SHALL answer from the disk cache without starting OpenCode, and WHEN no cache exists THE SYSTEM SHALL return an empty list and not start OpenCode.
18. WHEN `PASEO_OPENCODE_MAX_ACTIVE` is a number N and N opencode turns are running THE SYSTEM SHALL queue the N+1st turn until one finishes. (boundary)

### Models and modes

19. WHEN the model list is built THE SYSTEM SHALL include only models from providers that are connected or whose source is "api", with ids `providerID/modelID` and a label that shows the provider and model names.
20. WHEN the list is built successfully THE SYSTEM SHALL write it to the cache file under `PASEO_LITE_HOME`, and WHEN the file later cannot be parsed THE SYSTEM SHALL ignore it and rebuild without failing. (error)
21. WHEN no provider is connected THE SYSTEM SHALL return an empty model list and a turn started on opencode SHALL fail with a message that says to run `opencode auth login`. (error)
22. WHEN a turn names a model id that is not in the current list, or has no slash THE SYSTEM SHALL fail the turn before any request to `prompt_async`, with a message naming the id. (error)
23. WHEN a model id contains more than one slash THE SYSTEM SHALL split on the first slash only, so that provider `openrouter` and model `anthropic/claude-x` are sent as two fields. (boundary)
24. WHEN a turn starts in mode `build` or `plan` THE SYSTEM SHALL send that name in the `agent` field, and WHEN the mode is `bypassPermissions` THE SYSTEM SHALL send `build` and answer permission requests with an allow without showing a prompt, except those criterion 50 rejects.

### Turns, streaming and cancel

25. WHEN a turn is sent for an agent with no session id THE SYSTEM SHALL create a session in the agent's directory, emit SessionStarted with the OpenCode session id, then send the prompt with `model {providerID, modelID}`.
26. WHEN an agent has a stored session id THE SYSTEM SHALL resume it without creating a new session, and WHEN the session no longer exists on the server THE SYSTEM SHALL fail the turn with a message saying the session was not found and SHALL NOT silently start a new one. (error)
27. WHEN the default system prompt is non-empty THE SYSTEM SHALL send it in the prompt's `system` field on every turn, and WHEN it is the empty string THE SYSTEM SHALL omit the field.
28. WHEN `message.part.updated` events arrive with assistant text THE SYSTEM SHALL emit timeline items of kind `assistant_message` with only the new text since the previous event for that part, so the manager's merge does not duplicate text.
29. WHEN reasoning parts arrive THE SYSTEM SHALL emit `reasoning` items, and WHEN tool parts arrive THE SYSTEM SHALL emit `tool_call` items carrying a `callId` so later updates replace the same row, with status moving from running to completed or failed.
30. WHEN `session.status` reports busy and then `session.idle` arrives for the session THE SYSTEM SHALL emit TurnStarted once and TurnCompleted once, in that order.
31. WHEN events arrive for a session that belongs to a different agent THE SYSTEM SHALL route each to its own agent and SHALL NOT mix them. (boundary: two agents streaming at once)
32. WHEN the user presses stop during a busy turn THE SYSTEM SHALL call the abort route for that session, emit TurnCanceled, and not emit TurnCompleted or TurnFailed for that turn.
33. WHEN stop is pressed and no turn is running THE SYSTEM SHALL do nothing and report no error. (boundary)
34. WHEN `session.error` arrives THE SYSTEM SHALL emit TurnFailed with OpenCode's message text and SHALL NOT also emit TurnCompleted for that turn. (error)
35. WHEN an assistant message is empty (no text, no tool, no reasoning) and the session goes idle THE SYSTEM SHALL end the turn through the same empty-turn handling the other providers use, so the retry setting applies.

### Permissions

36. WHEN `permission.asked` arrives in a non-bypass mode THE SYSTEM SHALL send a Permission event to the manager, wait for the app's approve or deny, and post the matching reply to the permission reply route.
37. WHEN the user denies THE SYSTEM SHALL post a reject reply and the turn SHALL continue to its end, with the tool call shown as failed.
38. WHEN the turn is canceled or the server dies while a permission request is pending THE SYSTEM SHALL drop the pending request and the app's prompt SHALL be cleared, and a later reply from the app SHALL be ignored without error. (error)

### Usage and cost

39. WHEN a `step-finish` part arrives THE SYSTEM SHALL book its `tokens.input`, `tokens.output`, `tokens.reasoning`, `tokens.cache.read`, `tokens.cache.write` and `cost` to the ledger under provider `opencode` and the model that ran the step.
40. WHEN one turn has several `step-finish` parts THE SYSTEM SHALL add them all, and WHEN the same part is delivered twice (a repeated event) THE SYSTEM SHALL count it once, keyed by part id. (boundary)
41. WHEN a `step-finish` part lacks a token field or cost THE SYSTEM SHALL treat the missing number as 0 and SHALL NOT fail the turn. (error)
42. WHEN the model is free or local and reports cost 0 THE SYSTEM SHALL book cost 0 and still book the tokens.

### MCP injection and environment

43. WHEN `PASEO_ZILONG_MCP_URL` is set THE SYSTEM SHALL pass a remote MCP entry named `zilong-router` to the `opencode serve` child in `OPENCODE_CONFIG_CONTENT`; WHEN `PASEO_ZILONG_API_KEY` is set THE SYSTEM SHALL write it to a 0600 file under `PASEO_LITE_HOME` and reference it in that entry with `{file:/abs/path}`, so that no bearer value appears in the child's environment or in the config string. WHEN the real OpenCode does not support `{file:}` THE SYSTEM SHALL skip zilong-router for OpenCode, log one line, and never put the key in a variable. (`{file:}` support is unverified.)
44. (Dropped for OpenCode.) THE SYSTEM SHALL NOT pass the built-in `feiyi` debug MCP server to `opencode serve`, whatever `PASEO_DEBUG_MCP` says.
45. THE SYSTEM SHALL always pass `OPENCODE_CONFIG_CONTENT` with a `permission` block (`bash`, `edit`, `write`, `webfetch` set to ask; the plan agent read-only), and WHEN no MCP server is configured the block SHALL hold no MCP entries and the server SHALL still start.
46. WHEN the daemon starts or stops the OpenCode server THE SYSTEM SHALL NOT create, edit or delete any `opencode.json` or other file in the user's OpenCode config directory. (QA checks file modification times before and after.)
47. WHEN the child is spawned THE SYSTEM SHALL give it only an allowlisted environment (`PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`, `SHELL`, proxy and CA variables, `GH_TOKEN`) plus `OPENCODE_SERVER_PASSWORD`, `OPENCODE_CONFIG_CONTENT` and `OPENCODE_DISABLE_AUTOUPDATE=1`, and SHALL keep the server password and every bearer value out of the daemon log, error messages, the stderr tail, `debug_status` and `daemon_status`. (error: a log line or status field that prints one fails this item)

### Documentation

48. WHEN the change is merged THE SYSTEM SHALL have a README that names OpenCode as a third provider, extends the "One CLI at a time" row to three CLIs, covers the idle-cost sentence for `opencode serve`, lists the five variables in the settings table, mentions OpenCode in both MCP sections and the Usage row, and states which features OpenCode lacks (see non-goals).

### Reliability and containment

49. WHEN the SSE stream drops while the server is alive THE SYSTEM SHALL reconnect with a backoff of 1 second doubling to 10 seconds, ask the session status once after reconnecting and finish or continue the turn from it, and WHEN the stream stays down for 60 seconds THE SYSTEM SHALL fail the turn with a clear message and stop the server. (error)
50. WHEN a permission request arrives THE SYSTEM SHALL reject it, even in bypass mode, if its permission is `external_directory` or `doom_loop` or its patterns or command match the secret-path or secret-variable rules, SHALL auto-allow with `once` only for a session whose live turn started in bypass mode, and SHALL ignore requests, events and usage for any session it did not start. (error)
51. WHEN the opencode server is stopped by idle reaping, a CLI switch or daemon shutdown THE SYSTEM SHALL kill its whole process group (SIGTERM, up to 3 seconds, then SIGKILL, and again after the leader exits), and WHEN the daemon starts and finds a recorded opencode pid that is still `opencode serve` THE SYSTEM SHALL kill that group and SHALL NOT attach to it.
52. WHEN any error, log line or status output is produced THE SYSTEM SHALL have removed the server password and bearer values from it, and SHALL NOT log the body of a `/config` response. (error)
53. WHEN a session id, permission request id or working directory is empty, relative, contains NUL, `/`, `..` or a percent sequence that decodes to one, or a resumed session's `directory` differs from the agent's directory, THE SYSTEM SHALL send no request and fail the turn with a message. (error)

## Edge cases

The feiyi-edge-cases checklist, answered for this change. "Handled" points to the criterion that tests it.

### Required cases from the brief

- Server dies mid-turn (the child exits or is OOM-killed): the stream ends and the process-exit event arrives. The running turn fails with "OpenCode server exited" plus the last stderr lines, pending permissions clear (item 38), the pool slot frees, and the next turn starts a fresh server. The turn is not retried blind if tool calls already ran; the existing retry setting handles "stops in the middle of a tool call" by asking the model to continue, which is safe because the session history lives in OpenCode's storage. Handled by criteria 11, 34 and 38, plus a QA test that kills the fake server mid-stream.
- SSE drops while the server is alive: the daemon reconnects with a short backoff, 1 second doubling to a cap of 10 seconds. After reconnecting it asks the session's status once; if the session is idle it completes the turn, and if it is busy it continues. A turn whose stream stays down for 60 seconds fails with a clear message. Events missed during the gap may leave a tool row stuck as running, so on completion the daemon closes any tool row still marked running as completed from the final message state. Handled by a new criterion QA derives from this paragraph; engineer to add the reconnect test.
- Abort while busy: item 32. A second stop is a no-op. A message sent right after stop queues normally and does not reuse a stale busy flag. If the abort request itself fails, the turn is marked canceled locally and the next turn's session status check clears any leftover busy state.
- Unknown model id: item 22. A model that disappears from the list after the user logged out of its provider fails at `session.error` and shows OpenCode's own message.
- Directory with non-ASCII characters: the `directory` query value is percent-encoded as UTF-8 and the `x-opencode-directory` header value is percent-encoded too, because HTTP header values must be ASCII. QA runs a turn in a directory named with accented letters, CJK characters and an emoji, and a directory with spaces and a `#` and `&`. A test fails if the server sees a different path than the agent's cwd. Paths that are not valid UTF-8 are rejected with a message instead of being sent mangled.
- Daemon restart mid-turn: the OpenCode child must not outlive the daemon. On daemon shutdown the child is killed; on a crash the next daemon start finds no listener it owns and starts a new one. The agent's session id is already stored, so the user sends a new message and it resumes. The turn that was running ends as failed with "interrupted by restart", the same wording the other providers use. The daemon never attaches to a server it did not start, so a leftover process on the old port does not receive prompts. If the old child is still alive and holds the fixed `PASEO_OPENCODE_PORT`, criterion 9 reports it.
- Port collision: criteria 9 and 10.

### Checklist groups

- Inputs: empty prompt follows the manager's existing handling and is not special for opencode. Very long prompts go to `prompt_async` as one request body; the daemon sets no limit of its own. Duplicate events are handled by criterion 40. Malformed SSE data lines or JSON are logged at debug level and skipped; they never fail a turn. A missing field in an event is treated as absent (criterion 41).
- State: first run with no cache file works (criterion 17). A cache file written by an older feiyi is not a case, since the file is new. Restart mid-operation is covered above. Partial failure: session created but `prompt_async` fails, so the session id is already stored and the next turn resumes it; no cleanup is needed because OpenCode sessions are cheap. Retry safety: a retry after `prompt_async` timed out could double-send; the engineer must check the session's status before resending and QA tests it.
- Time and concurrency: two agents at once on one server is criterion 31. Every HTTP call has a timeout of 30 seconds, except the SSE stream, which has none and relies on the 60-second dead-stream rule. Events can arrive after `session.idle`; the daemon ignores events for a turn that already ended. A double send in one chat follows the manager's combine-into-one-turn rule.
- Resources: the SSE stream and child are one each, not per agent. Stderr kept for error messages is a ring buffer of 2 KiB. Tool output is clipped to 16 KiB by the existing timeline code. The model cache is one small file. Memory: OpenCode is a larger process than the daemon, so the idle-cost sentence in the README must say it is the heaviest of the three CLIs if measurement shows it; the engineer records its resident memory with one session open and the lead decides whether the auto capacity figure of `PASEO_AGENT_MB` needs adjusting for it. Disk full is not special: the daemon only writes the cache file and a failed write is logged and ignored.
- Permissions and trust: the server listens on 127.0.0.1 only. Any local user on a shared machine could reach it, so the engineer checks whether `opencode serve` supports a password or token (`OPENCODE_SERVER_PASSWORD` in recent 1.x releases) and, if so, sets a random per-launch value and sends it with every request. If it does not, this goes in the README as a known limit on shared machines. The agent's directory is taken from the stored agent record, not from the app's request on each turn, so a client cannot point one agent at another project's files. The bearer key never appears in logs (criterion 47).
- UI: empty model list shows the note from the behaviour section. Loading state is the normal cold-start state. Offline and error states are the failure messages above. A disabled state is not needed.

## Non-goals

These are deferred and must not be built in this change:

- Waiting on usage limits for opencode. A rate-limit error fails the turn; `PASEO_RESUME_AFTER_LIMIT` does not apply to it.
- Auto-compact. The `PASEO_AUTO_COMPACT_*` settings do not apply to opencode and the README says so.
- Company roles and skills sync, including `--agents` style sub-agent definitions.
- Slash commands of any kind.
- Image attachments. A message with an image sent to an opencode agent delivers the text and a note that images are not supported; it does not fail.
- OpenCode v2.
- Paseo's tool bridge plugin.
- Per-server MCP toggles for opencode in the app. Zilong-router is on when configured. Servers the user added in the app are not passed to OpenCode.
- A guard plugin for OpenCode (the secret-path and secret-variable rules apply to permission requests by string matching only; this is not a sandbox).
- API-key handling. The user runs `opencode auth login` on the machine themselves.
- Editing or reading the user's `opencode.json`.
- Showing OpenCode plan or subscription limit windows.
- Reasoning-effort options for opencode models; the thinking picker is empty for this provider in v1.

## Risks

1. The OpenCode API is documented thinly and changes between 1.x releases. Mitigation: pin the tested version range in the README, and make an unexpected event shape a skipped event, not a crash. One end-to-end test against the real binary, kept out of the default test run, catches drift.
2. Memory on small machines. `opencode serve` is a heavier process than the daemon, and cold starts on a 1 GB machine may be slow or fail under memory pressure. Mitigation: it sits inside the one-CLI queue and gets the same OOM ranking as the others; measure before release.
3. Cold-start cost on every switch. Users who alternate providers pay a restart each time. Mitigation: the chat shows the starting state; the README explains the trade.
4. Bypass mode lets a model run commands unattended. Same risk class as Claude's bypass, with the same warning text. The secrets rule (criterion 47) and the file size limit still apply.
5. A localhost server with no authentication, if OpenCode offers none (see edge cases).
6. Cost figures come from OpenCode, not from the price list, so they may differ from what the provider bills; the Usage screen already labels costs as list-price estimates and the README adds that opencode figures are OpenCode's own.
7. The adoption hypothesis may be wrong. If the metric is below 5 percent after 30 days, stop work on deferred items and keep the provider as is.

## Open questions

The lead can answer these after the build starts; the defaults below apply until then.

1. Bypass mode id. Default: `bypassPermissions`, reusing the Claude id so the app shows its existing danger styling. The alternative, a new id such as `build-bypass`, is clearer in OpenCode terms but may lose that styling. The engineer checks how the app picks the styling and reports.
2. Does `opencode serve` accept a server password? Default: use one if it exists; otherwise document the limit.
3. Which OpenCode 1.x version is the lowest supported? Default: the version the engineer tests against, recorded in the README.
4. Should the provider list hide OpenCode when the binary is missing, or show it as unavailable? Default: whatever the app does for a missing Claude or Codex binary today.
5. Resident memory of one `opencode serve` with one open session: unknown until measured. It decides whether `PASEO_AGENT_MB` guidance changes.
