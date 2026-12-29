# Antigravity release gate

Two parts: the memory measurement (plan section 9) and the 15 unverified items (plan section 12). The lead runs both on a
real 1 GB VM with the daemon running and `agy` 1.5.1 or newer, then fills the figures into the README idle-cost sentence,
which holds the text "(not yet measured; see docs/plans/antigravity-provider/release-gate.md)" until then. While that text
is there, the release is held (AC 55). The README also says "tested version: none yet"; replace it with the `agy --version`
output used here.

## Memory measurement

Start the daemon with the idle kill off, so nothing stops `agy acp` mid-run:

```
PASEO_ANTIGRAVITY_IDLE_SECS=0 PASEO_ANTIGRAVITY_KEEP_WARM=false feiyi
```

Define the reading once. It sums the resident set of every process in the `agy acp` process group:

```
pgid=$(ps -o pgid= -p "$(pgrep -o -f 'agy acp')" | tr -d ' ')
ps -o rss= -g "$pgid" | awk '{s+=$1} END {printf "%.0f MB\n", s/1024}'
```

Record four figures in this order:

1. After `initialize`: open one Antigravity chat, wait for the model list to appear, send nothing, read the group RSS.
2. After 1 turn: send one short prompt, wait for the turn to end, read it.
3. After 20 turns: send 19 more prompts in the same chat, one at a time, each waiting for the turn to end. Read it after
   the 20th. Use prompts that read and edit a few files, not just "hi".
4. After the idle kill: restart the daemon with defaults (`PASEO_ANTIGRAVITY_IDLE_SECS` unset, so 120), run one turn, wait
   more than 120 s, and confirm with `pgrep -f 'agy acp'` that the process is gone. Record the daemon's own RSS (`ps -o rss=
   -p "$(pgrep -o -x feiyi)"`) and `free -m` at that point as the idle floor.

Hold the release if the figure after 20 turns is above 600 MB.

During the 20 turns, also check whether the kernel OOM killer fired and what the daemon showed:

```
dmesg | grep -i -E 'out of memory|oom-kill|killed process'
```

Note the result either way. If `agy acp` was killed, the chat should read "probably out of memory" (exit 137). If it was
not killed and the figure is under 600 MB, say so.

Write the four figures, the date, the VM size and the `agy --version` output under the README idle-cost sentence, in place
of the placeholder.

## Unverified items

Each item needs a real `agy` 1.5.1 or newer. Capture traffic with the daemon log at `debug` level
(`PASEO_LOG_CONSOLE_LEVEL=debug`), or run `agy acp` by hand and type JSON-RPC lines on stdin. The code path column names
what changes if the answer differs from the plan. Tick the box once the observation matches or the code is changed.

- [ ] 1. ACP wire shapes (method names, `stopReason` strings, permission option kinds, `tool_call` fields, `initialize`
  keys). Close: send `initialize`, `session/new`, `session/prompt` by hand and compare each response and update with plan
  sections 5 and 6. If different: the event mapping and the `initialize` parse in `src/providers/antigravity.rs`, and the
  fake `agy` in the tests.
- [ ] 2. `session/load` history replay and the missing-session error. Close: create a session with two turns, restart
  `agy acp`, call `session/load`, and see whether the history arrives as updates and whether it comes before or after the
  response. Load an unknown id and read the error code (plan expects `-32002`). If different: the replay suppression (D2)
  and the missing-session fallback to `session/new`.
- [ ] 3. System prompt delivery. Close: look in `agy acp` and its `initialize` result for a system-prompt or instructions
  field; test whether it changes behaviour. If a channel exists: replace the text prepended to the first prompt (AC 41).
- [ ] 4. More than one session per process, and overlapping prompts. Close: open two sessions in one process, send a
  prompt to each without waiting. If sessions work but prompts cannot overlap: keep `PASEO_ANTIGRAVITY_MAX_ACTIVE` at 1
  and say so in the README. If a second session fails: one process per active chat, which changes the manager handle and
  the slot count.
- [ ] 5. Usage fields (names, location in `result`, `_meta` or an update; cumulative or per prompt; whether `session/load`
  echoes lifetime totals). Close: run two turns, dump every message that carries token counts, then reload the session and
  check whether the counts reset or repeat. Until closed the code books nothing for an unknown shape and treats the first
  reading after a load or restart as a baseline (D6). If different: the usage parser and the booking rule in the adapter, and
  the `antigravity-usage.json` counters.
- [ ] 6. Model list location (`configOptions` or `models.availableModels`). Close: read both in the `session/new`
  response. If different: the model-list parser and the cache.
- [ ] 7. HTTP MCP support, the `mcpServers` header field shape, and whether `session/load` takes `mcpServers`. Close:
  read `initialize` for the HTTP MCP capability, start a session with zilong-router and list its tools; repeat on
  `session/load`. If different: `antigravity_mcp_servers` in `src/mcp.rs` and the `session/load` params.
- [ ] 8. Token file path, and whether `/.gemini/antigravity-cli` covers the file-token store. Close: run
  `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy login --no-browser`, then `find ~ -newer <marker file> -type f` (touch a marker
  before login) to see where the token lands, including under `~/.config`. If it sits outside the guarded directory: the
  secret-path list in the guard.
- [ ] 9. `agy --version` output format, and whether `AGY_CLI_DISABLE_AUTO_UPDATE` is honoured. Close: run
  `agy --version` and compare with the version parser; run `agy` with the variable set and watch for a download or a
  version change. If different: the version gate parse, and the README claim that feiyi stops auto-update.
- [ ] 10. Tools that run in `default` mode with no permission request. Close: in a chat in `default` mode ask the agent to
  run a shell command, write a file, fetch a URL and read a file; log which produce `session/request_permission`. If more
  run silently than the README says: the "Antigravity security" section, and consider refusing `default` mode.
- [ ] 11. RSS at idle and growth over 20 turns. Close: the memory measurement above. If over 600 MB after 20 turns: hold
  the release, or restart the process after N turns (new code in the reaper).
- [ ] 12. Helpers that leave the `agy acp` process group. Close: after turn 3, compare `pgrep -f agy` with the group
  list from `ps -o pgid= -g`; look for processes whose parent chain reaches `agy acp` but whose pgid differs. If any exist:
  the shutdown descendant scan in `src/providers/proc.rs` becomes the main path, not the fallback.
- [ ] 13. Whether a session's `cwd` (not the process cwd) is honoured for tools and file access. Close: start the process
  in directory A, create a session with `cwd` B, ask the agent for `pwd` and to read a file in B. If honoured: remove the
  restart-on-directory-change rule (S-4) and the README sentence about it.
- [ ] 14. Whether `session/set_mode` returns the active mode, or only `current_mode_update` reports it. Close: call
  `session/set_mode` for each of `default`, `accept-edits`, `plan` and read the response and any update. If only the update
  reports it: the read-back in the mode setter (S-5) waits on that update.
- [ ] 15. Whether `agy` asks before reads and external-path access, and its default mode after `session/new`. Close: after
  `session/new` read the current mode, then ask for a read of `/etc/hostname` and a write outside the project; log the
  requests. If it asks: the best-effort wording in the README and the external-path rule for non-bypass modes (S-6) tighten.
  If it never asks: the README sentence stands and the guard stays blind to reads.

## Limits

Timeline redaction covers a secret inside one streamed chunk, not one split across two chunks. Keep-warm only pre-starts the process (version check, sign-in, `initialize`); the first turn restarts it in the project directory until item 13 is closed.
