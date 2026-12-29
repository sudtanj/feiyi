# Antigravity provider: engineering plan

Spec: `docs/plans/antigravity-provider/spec.md` (cited as AC n). Template and shape: `docs/plans/opencode-provider/plan.md` and the code of the OpenCode provider (PR #4). Step 0 starts only after PR #4 merges; this branch then rebases onto `main`. Code is cited by function name, never by line number. Nobody builds or tests on the planning or engineer VM (1 GB, shared with the daemon). CI runs `cargo test --bins` and `cargo test --test e2e -- --test-threads=4` (both already in `.github/workflows/build.yml`). No new crates.

## 1. Architecture decision

Antigravity becomes the fourth CLI. One `agy acp` child, speaking JSON-RPC 2.0 over stdio (one object per line), serves every Antigravity agent. The adapter copies the transport of `src/providers/codex.rs` (`spawn`, `request`, `handle_line`, `on_exit`, generation counter, pending map, stdin writer task, kill oneshot) and the lifecycle of `opencode.rs` (process group, pid-file sweep, `CliStopped`, `reap`, `is_stopping`). It reports through `ProviderEvent`; the manager owns agent state. There is no local port, so OpenCode's password and port-retry code has no counterpart.

Step 0 makes the manager table-driven first, so Antigravity adds a row and no new `if` branches.

### Lead decisions applied (final)

| # | Decision |
|---|---|
| L1 | No `--dangerously-skip-permissions`. Bypass auto-allows ACP `session/request_permission` after the secret-guard verdict, as OpenCode does. No restart on mode change; `session/set_mode` moves between `default`, `accept-edits`, `plan`. Bypass is `set_mode default` plus auto-allow. This supersedes AC 29, AC 46 and the spec's "restart on bypass" paragraph. |
| L1b | `session/set_mode` is always sent after every `session/new` and `session/load`, whatever `agy` reports as its default (S-5). The adapter reads the mode back and fails the turn when it differs. Amends AC 28. |
| L2 | Step 0 is a manager refactor (section 4) and moves the group-kill and pid-sweep helpers to `src/providers/proc.rs`. `run_turn` stays typed per adapter. |
| L3 | Config: flat `antigravity_*` fields. A `CliCfg` struct would touch about 40 call sites for no gain; the table reads `cfg` through small `fn(&Config)` pointers. |
| L4 | argv `agy acp --disable-telemetry`, cwd = project dir of the agent whose turn starts the process (supersedes AC 10's neutral dir), `process_group(0)`, `deprioritize`. With `max_active` 1 the process restarts when the next agent's cwd differs from the cwd it was spawned in (S-4). The rule is dropped only after the release gate proves a session's cwd is honoured (section 12, item 13). Env: `opencode_env` allowlist plus `AGY_CLI_DISABLE_AUTO_UPDATE=true`; `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`, `GEMINI_API_KEY`, `AGY_ADC_AUTH` and `DBUS_SESSION_BUS_ADDRESS` pass through only when set. |
| L5 | `agy --version` >= 1.5.1 gate, logged once, run with the same `antigravity_env`. `initialize` sends `protocolVersion: 1`. |
| L6 | Guard: `/.gemini/antigravity-cli` joins `SECRET_PATHS`; tool-call paths are canonicalised against the session cwd before matching, in the Antigravity path only. The cross-provider `path_candidates` refactor for OpenCode and the Claude hook is deferred by the lead, so OpenCode security finding F2 stays open. |
| L7 | MCP: zilong-router goes in `session/new` and `session/load` `mcpServers` with a Bearer header built at session start; never in argv, env, logs or a file feiyi writes. Skipped when the key cannot be kept out of logs. No feiyi debug MCP. |
| L8 | Memory: the release gate measures `agy acp` RSS over 20 turns with nothing killing it, hold threshold 600 MB. Idle kill (`PASEO_ANTIGRAVITY_IDLE_SECS`) is the only memory control. There is no RSS restart rule. `PASEO_AGENT_MB` stays a capacity estimate that feeds `peak_mb`. An exit by SIGKILL (137) is reported as "probably out of memory". Supersedes AC 53. |

### Planner decisions where the spec is silent

| # | Decision | Why |
|---|---|---|
| D1 | No standalone model listing. The list comes from the `session/new` response of the first real chat and is written to `antigravity-models.json` in `PASEO_LITE_HOME`. `list_models` reads the cache and never spawns `agy`. An empty list carries the note "Start an Antigravity chat to load models". | A listing session leaves a stray conversation in `agy` history and adds a second start path. AC 23 and 24 hold. |
| D2 | A `Turn` has an `accepting` flag. It turns true when the `session/prompt` frame has been written and false when the prompt answers or the turn ends. A `session/update` is applied only while its session's turn is `accepting`; every other update is dropped. The `session/load` response is not a gate. | `session/load` may replay history as updates before or after its response (S-7). |
| D3 | Never reply an `always` option. Allow picks kind `allow_once`, Deny picks `reject_once`. If the wanted kind is missing, Deny replies the `cancelled` outcome and Allow fails the turn naming the options. | An `always` option persists a rule inside `agy`. |
| D4 | Rows flagged `plain` (OpenCode, Antigravity) get no compact command, no company lead prompt and no usage-limit wait. | Replaces the three `provider != "opencode"` checks in the manager (compact, lead prompt, limit wait) with a flag. The Codex `COMPACT_COMMAND` branch stays (section 4). |
| D5 | Dropped by the lead (L8). No RSS restart rule, no RSS check in `reap()`, no restart-on-RSS test. `reap()` kills on idle only. | A 250 to 450 MB `agy` against the default `PASEO_AGENT_MB=300` would restart after most turns. |
| D6 | Usage baseline rule (B-2). `Counters` are kept per (agent, session id). The first cumulative reading after a `session/load` or a process start is a baseline and books nothing. Later readings in the same process book the diff. A lower reading re-baselines and books nothing. The last counters per agent are persisted to `antigravity-usage.json` in `PASEO_LITE_HOME` (0600, `util::write_atomic`); the booking rule does not read the file yet (open item, section 18). Replay updates never reach the counters (D2). A usage shape the code does not recognise books nothing. | A reload may echo lifetime totals; booking them would double-count. Supersedes the "lower value books the new value" half of AC 48. |
| D7 | The zilong key comes from `cfg.zilong_api_key`, already in daemon memory. The brief said "key file content"; reading `opencode-zilong.key` couples this branch to the OpenCode PR for the same value. | Smaller diff. Lead to confirm. |
| D8 | After `session/cancel`, a prompt that does not return within 10 s ends as canceled. When `turns.len() == 1` the group is killed (next turn reloads). When another turn runs, only this turn ends, its session leaves `loaded`, a late answer is ignored, and `kill_when_idle` makes `reap()` kill the group once `turns` is empty. | A hung `agy` must not pin the slot, and must not take another agent's turn down. |
| D9 | `run_turn` inserts the `Turn` into `turns` before `ensure_started`. Cancel sets `Turn.cancel` and wakes a `Notify`. Every stage (version gate, `initialize`, `session/new` or `load`, `set_model`, `set_mode`) is raced against that notify, and the flag is checked between stages. A cancelled turn skips `session/prompt` and emits TurnCanceled (S-1). A stage abandoned by cancel keeps running under `start_lock` when other turns need it (spawn and `initialize` run in their own task); `agy --version` dies with the dropped future (`kill_on_drop`). | A cancel during startup must not wait out a 30 s stage. |
| D10 | Stdout EOF counts as process death: kill the group, run `on_exit`. | `drop` scenario. |
| D11 | One test-only env, `PASEO_ANTIGRAVITY_TEST_TIMEOUTS=abort=2,perm=2,stage=2,stall=1` (seconds, any subset, parsed by the pure `Timeouts::parse`), shortens D8's 10 s, D12's 10 min, D14's 30 s and D15's stall wait. One `Config` field, `antigravity_timeouts`. Undocumented in the README, listed in `--help` as test-only. | Keeps e2e runs short without four knobs. |
| D12 | A permission request the app leaves unanswered for 10 minutes gets the reply `cancelled`, the app's prompt is cleared, `session/cancel` is sent and the turn ends canceled (S-3). | A walked-away user must not pin the slot for ever. |
| D13 | A failed permission reply (stdin closed, channel gone, write error) fails the turn with "could not answer a permission request", kills the group and runs `on_exit` (S-2). | An unanswered request leaves `agy` blocked on a turn feiyi thinks is alive. |
| D14 | `session/new`, `session/load`, `session/set_model` and `session/set_mode` each have a 30 s timeout. A timeout kills the group and fails the turn naming the method (S-11). `initialize` keeps its 30 s rule. Only `session/prompt` has no timeout. | The old blanket timeout never said what happens next. |
| D15 | Stall warning (S-10): while a turn runs, `reap()` compares `now - last_activity` with `STALL_WARN` (10 min) and logs one warning and adds one timeline notice per stall, re-armed by activity. No kill. `debug_status` shows `lastActivityMs`. | Long tool runs are legitimate; the user decides. |
| D16 | Inbound lines are capped at 8 MiB. A longer line is read and discarded up to its newline, logged by length only, and the stream continues. | A hostile or buggy child must not grow a buffer without bound. |
| D17 | `Turn.mode` is a snapshot taken at turn start. A mode change during a running turn applies to the next turn; the running turn keeps its auto-allow decision. | A mode change mid-turn must not flip a pending request's verdict. |

### Alternatives rejected

1. `--dangerously-skip-permissions` with a restart per bypass change (L1): blinds the guard and costs a cold start.
2. A shared `AcpClient` extracted from `codex.rs`: Codex is not ACP (no `jsonrpc` field, different framing); a refactor risks the working path. Copy the transport.
3. `enum Cli`: about 25 touch points; a name-keyed table keeps the diff small.
4. `async_trait` or boxed futures on every trait method: needs a crate or noise. Async work (`start`, `interrupt`, `warm`) sits in row closures.
5. `--process-per-session`: memory.
6. The `-p --output-format stream-json` fallback: non-goal.
7. A listing session at startup (D1).
8. Writing `~/.gemini/antigravity-cli/settings.json`: AC 18.
9. An RSS restart rule (D5): dropped by the lead; idle kill is the only memory control.
10. A cross-provider `path_candidates` refactor now: deferred by the lead.
11. Dropping the cwd restart now (S-4): needs the release gate to prove session cwd is honoured first.

## 2. File-by-file changes

New:

| File | Content |
|---|---|
| `src/providers/proc.rs` | Moved from `opencode.rs`: `group_gone`, `wait_group_gone`, `kill_group_with`, `proc_stat`, `group_rss_kb`, `sum_rss_mb`, `push_tail(tail, line, max)`, and `sweep_stale(pid_path, matches: fn(&[u8]) -> bool, label)` (the pid-file sweep with the cmdline matcher passed in). Their unit tests move with them. New: `descendants(leader_pid) -> Vec<i32>` (walks `/proc/*/stat` by parent pid; the stat parser is a pure function) and `kill_pids(&[i32])`. The `agy` shutdown collects `descendants` before the TERM and SIGKILLs any survivor afterwards (fallback for section 12, item 12). |
| `src/providers/antigravity.rs` | The `Antigravity` adapter (section 3). |
| `src/providers/antigravity_events.rs` | Pure functions: `parse_update`, `permission_verdict`, `pick_option`, `usage_book` and the baseline state, `build_models`, `parse_cache`, `parse_version`, `version_ok`, `tool_detail`, `stop_reason`, `redact`, `acp_error`, `Timeouts::parse`, `readback_mode`, `stall_due`, `is_external_path`. No IO, no clock, no `Config`. |

Changed:

| File | Change |
|---|---|
| `src/providers/opencode.rs` | Delete the moved helpers, call `proc::*`. Same behaviour. |
| `src/providers/codex.rs` | Step 0c: a real `stopping` flag and a `CliStopped` event (section 4). |
| `src/providers/mod.rs` | `pub mod antigravity, antigravity_events, proc`; `antigravity_modes()` (the four `claude_modes` rows), `default_mode("antigravity") = "default"`, `modes_for`, `is_supported` accepts `antigravity`. Tests: `gemini`, `agy`, `Antigravity` rejected. |
| `src/config.rs` | `antigravity_bin` (`PASEO_ANTIGRAVITY_BIN`, `agy`), `antigravity_idle` (`_IDLE_SECS`, 120, 0 = never reap), `antigravity_max_active` (`Mode::parse`, default `1`), `antigravity_keep_warm` (`_KEEP_WARM`, false), `antigravity_timeouts` (D11, test-only). Defaults test; README drift test. |
| `src/manager.rs` | Step 0 table (section 4); step 4 adds the row, the mode map rows and the `switch_provider` models closure. |
| `src/mcp.rs` | `antigravity_env(vars, passthrough)` (passthrough: `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`, `GEMINI_API_KEY`, `AGY_ADC_AUTH`, `DBUS_SESSION_BUS_ADDRESS`, each only when set) and `antigravity_mcp_servers(cfg, caps) -> Option<Value>`. |
| `src/guard.rs` | `SECRET_PATHS` gains `/.gemini/antigravity-cli`. New `pub(crate) fn path_forms(text, cwd, home) -> Vec<String>` (lexical normalise, `~` and `$HOME` expand, relative joined to cwd, plus `fs::canonicalize` when the path exists) and `names_secret_path_in(text, cwd, home, state)` that tries every form. Only the Antigravity path calls them. `denied()`, the Claude hook and OpenCode are untouched (L6, deferred). |
| `src/rpc.rs` | Provider lists, model-prefix parse, error text lists four providers, listing branch answers from cache. `provider_entries` takes a slice of `Listed { provider, label, bin, models }` instead of growing its positional arguments. |
| `src/rpc_ext.rs`, `src/schedules.rs` | Accept list gains `antigravity` (the same lines the OpenCode change touched). |
| `src/mcp_server.rs` | `daemon_status` config row and `debug_status` gain `antigravity`; `add_proc_info` gets the `antigravity` branch (pid, RSS, threads, idle, `lastActivityMs`); `agent_processes` lists it. The stall warning is D15, logged by `reap()`. |
| `src/main.rs` | HELP text: four variables plus the test-only one. |
| `src/usage.rs` | Ledger accepts provider `antigravity`; no pricing row (cost 0). |
| `contrib/feiyi.service` | Commented `PASEO_ANTIGRAVITY_BIN` line and a PATH reminder. |
| `README.md` | Section 8. |
| `tests/e2e.rs` | `fake_agy` helper and tests (section 10). |
| `.github/workflows/build.yml` | No change: the fake is a test-binary subprocess like `fake_opencode_server`. |

## 3. Module interfaces

### 3.1 The manager-side handle (step 0)

```rust
/// What the manager needs from any CLI adapter except the Claude pool.
pub(crate) trait CliHandle: Send + Sync {
    fn set_allowed(&self, allowed: bool);
    fn shutdown(&self);
    fn reap(&self);
    fn is_running(&self) -> bool;
    fn is_stopping(&self) -> bool;
    fn abandon(&self, agent_id: &str);
    fn rss_mb(&self) -> u64;
}
```

Implemented for `Codex`, `OpenCode` and `Antigravity` by forwarding to their inherent methods (cheap `Arc` clones). Codex returns 0 from `rss_mb`, as today. Codex `is_stopping` forwards `false` in step 0b and returns a real flag from step 0c (section 4).

### 3.2 `Antigravity`

```rust
#[derive(Clone)] pub struct Antigravity { inner: Arc<Inner> }
impl Antigravity {
    pub fn new(cfg: Config, events: EventTx) -> Antigravity;      // runs proc::sweep_stale on antigravity.pid
    pub async fn run_turn(&self, spec: AgentSpec, text: String) -> Result<(), String>;
    pub async fn interrupt(&self, agent_id: &str);                // session/cancel + D8 watchdog
    pub async fn warm_up(&self) -> Result<(), String>;            // version gate, spawn, initialize
    pub fn cached_models(&self) -> Option<Value>;
    pub fn clear_models(&self);
    pub fn forget(&self, agent_id: &str);
    pub fn debug_status(&self) -> Value;                          // pid, generation, version, sessions, lastActivityMs, caps, redacted tail
    // CliHandle: set_allowed, shutdown, reap (idle, stall warning, kill_when_idle), is_stopping, is_running, abandon, rss_mb
}
```

State sits in one `Mutex<State>`: `proc: Option<Proc{stdin, kill, generation, pid}>`, `generation`, `next_id`, `pending: HashMap<u64, Sender<Result<Value,String>>>`, `loaded: HashSet<session>`, `session_agent` (bounded 256), `turns: HashMap<agent, Turn{session, prompt_id, cancel, notify, cancelled_at, mode (snapshot, D17), accepting (D2)}>`, `spawn_cwd`, `kill_when_idle`, `perms` (bounded 64, each with its 10 min deadline), `counters` (bounded 256, D6), `caps{load_session, mcp_http}`, `models`, `version` (cached for the run, not cached on error), `last_activity`, `stall_warned`, `blocked`, `stopping`, `tail` (2 KiB, redacted at push time).

Transport rules (copy of `codex.rs`, with these changes). Outbound frames carry `"jsonrpc":"2.0"`. An inbound message with `method` and `id` is an agent request: only `session/request_permission` is answered, anything else gets `-32601`. `method` without `id` is a notification. `id` without `method` is a response; an unknown id is dropped. Every `request()` takes a caller-supplied timeout: 30 s for `initialize`, `session/new`, `session/load`, `session/set_model`, `session/set_mode` (D14), none for `session/prompt`. Inbound lines are read with an 8 MiB cap (D16). A separate stderr task fills the ring so a full pipe never blocks the child. `agy --version` runs with `env_clear().envs(antigravity_env(..))`, a 10 s timeout and `kill_on_drop`. Spawn: `Command::new(bin).args(["acp","--disable-telemetry"]).env_clear().envs(antigravity_env(..)).current_dir(project)`, stdio piped, `process_group(0)`, `deprioritize`, pid written to `antigravity.pid`. Group kill: collect `proc::descendants(pid)`, `proc::kill_group_with(pgid, 3 s)`, `kill_pids` on survivors, then `CliStopped { cli: "antigravity" }`. A child that ends by signal 9 or exit code 137 yields "Antigravity exited (137, probably out of memory): <tail>".

`run_turn` order: validate cwd (absolute, UTF-8, no NUL, `is_dir`); `blocked`; register the `Turn` in `turns` (D9); then these stages, each raced against `Turn.notify` and followed by a cancel check: version gate (once per run); cwd rule (S-4: `max_active` 1, no other turn running and `spawn_cwd` different from this cwd: kill the group and respawn); `ensure_started` under `start_lock` (spawn, `initialize` within 30 s, check `protocolVersion == 1`, record `agentCapabilities.loadSession` and `mcpCapabilities.http`); session (stored id already in `loaded`: nothing; stored id not loaded and `load_session`: `session/load`, where `-32002` falls back to `session/new` plus a timeline notice and a new SessionStarted, and any other error fails the turn; no id: `session/new` plus SessionStarted; the first `session/new` of a run builds and writes the model cache, a failed write is logged and ignored); model check (AC 27, skipped for an empty list) and `session/set_model` when it differs; `session/set_mode` after every `session/new` and `session/load`, and on a later turn only when the mode changed, then the read-back (the result's `currentModeId`, else a `current_mode_update` within 2 s, else one log line and trust the answer), where a differing mode fails the turn naming both; TurnStarted; set `accepting` and write `session/prompt` (system prompt prepended on a new session only); the reply's `stopReason` ends the turn (section 5). Each timeout of D14 kills the group and fails the turn naming the method. A cancel before TurnStarted ends in TurnCanceled; the engineer checks how `finish_turn` and the OpenCode precedent treat a TurnCanceled with no TurnStarted and emits a TurnStarted first only if the manager needs one. Section 10 pins the outcome: slot free, agent idle, no Completed or Failed.

## 4. Step 0: the table refactor (behaviour-free, then two small fixes)

Step 0 starts only after PR #4 merges. It replaces the CLI-name chains in `manager.rs`, found by function name: `cli_of`, `cli_label`, `may_start` and `opencode_may_start`, `must_wait_for_opencode` (becomes `must_wait_for_stopping`), the shutdown block of `run` (the 3 s wait), `housekeeping` (the `reap` calls), `keep_warm`, the pump loop's dispatch (`run_codex`, `run_opencode`), `slots`, `update_capacity`, `hand_machine_to`, `switch_cli` (the warm resets), `park_turn`, the cancel handler, `switch_provider` (models), the `abandon` calls, and `equivalent_mode`.

```rust
struct Cli {
    name: &'static str,                      // "claude" | "codex" | "opencode" | "antigravity"
    label: &'static str,
    handle: Option<Arc<dyn CliHandle>>,      // None only for Claude, whose pool keeps its own methods
    plain: bool,                             // no compact, no lead prompt, no limit wait (D4)
    list_may_start: fn(Option<&str>) -> bool, // per row, see item 1
    max_active: fn(&Config) -> Mode, keep_warm: fn(&Config) -> bool, bin: fn(&Config) -> &str,
    start: Arc<dyn Fn(AgentSpec, String) + Send + Sync>,   // calls the typed run_turn; sends TurnFailed on Err
    interrupt: Arc<dyn Fn(String) + Send + Sync>,          // spawns the typed interrupt
    warm: Arc<dyn Fn() -> BoxFuture<Result<(), String>> + Send + Sync>,
    models: Arc<dyn Fn() -> Option<Value> + Send + Sync>,
    warm_at: Option<Instant>,
}
```

`Manager.clis: Vec<Cli>` in fixed order, Claude first. Claude keeps explicit code where its pool differs (`reap()` returns ready agents, `stop_sub_agents`, `prewarm`, `live_count`); everything else loops over rows with a handle. `cli_of(provider)` finds the row whose `name` equals the provider, default `claude`. The typed fields `pub codex`, `pub opencode` stay for `rpc.rs`; rows hold clones.

What step 0b must preserve (S-8; each item has a test or a named existing test):

1. **`list_may_start` per row.** Today `may_start(active, cli)` is asymmetric: OpenCode lists only while it is the active CLI; Codex and Claude list unless Claude or OpenCode is active. The `opencode` and `antigravity` rows return `active == Some(name)`; the `codex` row returns `!matches!(active, Some("claude" | "opencode" | "antigravity"))` (the antigravity case is added in step 4, so 0b is identical to today); `claude` keeps its present rule. Antigravity never lists through a process (D1); the flag stops two cold starts racing.
2. **The Codex compact branch.** `COMPACT_COMMAND` equals `/compact`, and the Codex `start` closure still routes `text.trim() == COMPACT_COMMAND` to `codex.compact(spec)`. `CLAUDE_COMPACT_COMMAND` stays, and the existing test that pins both constants stays.
3. **One shared 3 s shutdown deadline.** The shutdown block calls `shutdown()` on every row, then polls once: `while any row is_stopping() && now < stop_by { sleep 50 ms }` with a single `stop_by = start + 3 s`. Not 3 s per row.
4. **`peak_mb` from the active row only.** `update_capacity` adds `rss_mb()` of the row named by `active_cli` (when it has a handle) to `peak_mb`; inactive rows add nothing.
5. **`hand_machine_to(cli)` order.** First `set_allowed(true)` on the target row, then `set_allowed(false)` and `shutdown()` on every other row (Claude keeps `claude.shutdown()`). The target is allowed before any shutdown starts.
6. **`keep_warm` guard.** "No other CLI process running" becomes `clis.iter().any(|c| c.name != me && c.handle.as_ref().is_some_and(|h| h.is_running()))`.
7. **Equivalence test.** `#[cfg(test)]` copies of the old `cli_of`, `cli_label`, `may_start` and `must_wait_for_opencode` sit in the test module as `old_*`. A test loops over `active` in `{None, claude, codex, opencode}` and `cli` in `{claude, codex, opencode}` and asserts the table gives the same answer for `cli_of`, the label, `list_may_start` and `must_wait_for_stopping` (with `stopping` true and false, driven by the opencode row). The antigravity row is checked separately.
8. The OpenCode e2e suite (queue order, group-gone before the next CLI, idle kill, listing) stays green and unedited.

**B-1: `must_wait_for_stopping` after `switch_cli` (step 0b2).** The old pump checks `must_wait_for_opencode` before `switch_cli`. A switch that starts a group kill in the same pass therefore lets the next CLI start while the old group is still dying. Step 0b2 keeps the first check and adds a second one directly after `switch_cli`: `if self.must_wait_for_stopping(cli) { break; }`. The turn stays at the head of `cli_queue`; the `CliStopped` event that ends the kill re-runs the pump. `must_wait_for_stopping(next, rows)` is true when any row other than `next` has `is_stopping()`. This changes OpenCode behaviour, so it is its own step with its own tests (section 10): a unit test where one pump pass runs `switch_cli` and then sees a stopping row, and the e2e `_switch_waits_for_a_slow_stop` with a fake that ignores SIGTERM for 1 s (inside the 3 s group-kill grace, so it needs no timeout knob).

**Codex `is_stopping` (step 0c).** `Codex::kill` only sends a oneshot to the task that owns the child, so the child can outlive `shutdown()` and Codex reports `false`. Decision: Codex gets a real flag, not an exemption. `stopping: AtomicBool` is set in `kill()` when a process existed and cleared by the child-owning task after `child.wait()`, which then sends `CliStopped { cli: "codex" }`. The manager's `CliStopped` handler already re-pumps for OpenCode; the table makes it name-driven. Test: a Codex fake that lingers 1 s after the kill holds back the next CLI until `CliStopped{codex}`.

Acceptance of 0b: `cargo test --bins` and `cargo test --test e2e` green in CI with no test edits except renaming `must_wait_for_opencode` and `cli_of_and_cli_label_are_three_way` (same assertions), plus the added equivalence test. `manager.rs` shrinks. The `proc.rs` move lands in step 0a; OpenCode tests pass from their new home.

## 5. Event mapping

ACP names below; every shape is unverified (section 12). A session update is dropped unless its session id has a `session_agent` entry and that agent's `Turn` is `accepting` (AC 38, D2).

| ACP | ProviderEvent or action |
|---|---|
| `agent_message_chunk` `content.text` | `Timeline{assistant_message, text}` (the manager merges chunks). Non-text content becomes `[image]`, no failure. |
| `agent_thought_chunk` | `Timeline{reasoning, text}` |
| `tool_call {toolCallId, title, kind, status, rawInput, locations}` | `Timeline{tool_call, callId, name: title, status: running, detail: tool_detail(kind, rawInput)}`. Also a best-effort secret check on `rawInput` and `locations`: on a match send `session/cancel`, then TurnFailed naming the path (covers tools `agy` runs without asking). |
| `tool_call_update {toolCallId, status, content, rawOutput}` | Same `callId`, `completed` or `failed`, output clipped by `tools::clip` (16 KiB). |
| `available_commands_update`, `plan`, `current_mode_update`, unknown | Ignored; debug log of the variant name only. `current_mode_update` also feeds the `set_mode` read-back while one is pending. |
| `session/request_permission {sessionId, toolCall, options}` | `permission_verdict`: `Reject` (guard, every mode) replies the deny option, tool row failed, no prompt. `Allow` (bypass, guard clean) replies the allow option. A request naming a path outside the session cwd (`is_external_path`, after `path_forms`) is never `Allow` in a non-bypass mode: it becomes `Ask` (S-6). `Ask`: `ProviderEvent::Permission{request, reply}`, await the oneshot for at most 10 min (D12: on expiry reply `cancelled`, clear the prompt, send `session/cancel`, the turn ends canceled), then reply `{outcome:{outcome:"selected",optionId}}`. Sender dropped (park, cancel, exit): reply `{outcome:{outcome:"cancelled"}}` if the process is alive. A reply that cannot be written fails the turn and kills the group (D13). |
| prompt result `end_turn` | `TurnCompleted` (TurnStarted was sent once before the prompt) |
| `max_tokens` | Notice "output was cut off", then `TurnCompleted` |
| `cancelled` | `TurnCanceled{reason:"canceled"}` |
| `refusal` | `TurnFailed{"Antigravity refused the request"}` |
| prompt error | `TurnFailed{acp_error(e)}`; auth codes give `SIGN_IN` |
| usage (`result.usage` or `_meta.usage`, cumulative) | Read only from the prompt response of an `accepting` turn. One `Spend{sample}` from `usage_book` (D6: the first reading after a load or process start is a baseline and books nothing); absent or unrecognised: nothing (AC 49) |
| exit or stdout EOF | `on_exit`: fail pending requests, `TurnFailed{"Antigravity exited: <tail>"}` per open turn ("Antigravity exited (137, probably out of memory): <tail>" for SIGKILL), drop `perms`, send `CliStopped` |

The request shown to the app for `Ask` has the shape `opencode_events::permission_request` builds (the engineer copies it). `session/set_mode` mapping: `default` to `default`, `acceptEdits` to `accept-edits`, `plan` to `plan`, `bypassPermissions` to `default` (auto-allow in the adapter). The mode is sent after every `session/new` and `session/load` and read back (S-5); a mode changed during a turn waits for the next turn (D17). The manager's mode-switch table (`equivalent_mode`) gains `full-access` to `bypassPermissions`, `read-only` to `plan`, `auto` to `default` for `antigravity`; Claude ids pass through.

## 6. Data and API contracts

Outbound requests, ids increasing from 1:

| Method | Params |
|---|---|
| `initialize` | `{protocolVersion:1, clientCapabilities:{fs:{readTextFile:false,writeTextFile:false},terminal:false}, clientInfo:{name:"feiyi",version}}` |
| `session/new` | `{cwd, mcpServers}`, result `{sessionId, models or configOptions}` |
| `session/load` | `{sessionId, cwd, mcpServers}` |
| `session/set_model`, `session/set_mode` | `{sessionId, modelId}`, `{sessionId, modeId}`; the `set_mode` result or a `current_mode_update` carries the read-back |
| `session/prompt` | `{sessionId, prompt:[{type:"text",text}]}` |
| `session/cancel` | notification `{sessionId}` |

The `mcpServers` entry is `{type:"http", name:"zilong-router", url, headers:[{name:"Authorization", value:"Bearer <key>"}]}`. It is sent only when `PASEO_ZILONG_MCP_URL` and a non-empty key are set and `caps.mcp_http` is true; otherwise `[]` and one log line. The frame is built in memory and goes straight to the stdin channel; the builder has no `Debug`. Inbound lines are capped at 8 MiB (D16). Logging policy: method name, id, size and error code only; never params, result bodies or raw bad lines (length only). `redact(text, secrets)` removes the `GEMINI_API_KEY` value, the zilong key and any `Bearer \S+`. It runs on every error string, on every tail line when pushed, and in `debug_status`.

`acp_error(e)` takes `error.message` only (never `error.data`), redacts, clips to 500 chars. Code `-32000` or a message containing `auth`, `login` or `sign in` gives `SIGN_IN`. Code `-32002` on load means a fresh session.

`SIGN_IN`: "Antigravity is not signed in. Run `agy login --no-browser` as the user that runs feiyi, or set GEMINI_API_KEY and modelProvider: gemini in ~/.gemini/antigravity-cli/settings.json. On a host with no keyring set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 in feiyi's environment."

Files: `antigravity.pid`, `antigravity-models.json` and `antigravity-usage.json` (D6) in `PASEO_LITE_HOME`, written with `util::write_atomic`, mode 0600. The models cache is a JSON array of `{provider:"antigravity", id, label, description, isDefault}`. Nothing under `~/.gemini/antigravity-cli` is touched (AC 18). Ledger rows: provider `antigravity`, the turn's model, cost 0.

## 7. Ordered steps and engineer briefs

Sizes: S under 150 changed lines, M 150-500, L 500-1200, XL over 1200, tests included. Step 0 starts only after PR #4 merges. Order: 0a, 0b, then 0b2 and 0c, then 1, 2 and 6a in parallel, then 3 with 5, then 4, then 6b, 7, 8. Step 6a is tests only in `tests/e2e.rs`; it can start right after the plan and does not touch `manager.rs`.

**Step 0a (S): `proc.rs` move.** Goal: shared helpers. Files: `src/providers/proc.rs` (new), `opencode.rs`, `providers/mod.rs`. Do: move the helpers named in section 2; `sweep_stale` takes the pid path, matcher and label; add `descendants` and `kill_pids` with a pure stat-line parser and tests; move their tests. Accept: the diff is a pure move plus those parameters and the two new helpers; OpenCode unit and e2e tests unchanged and green. Constraint: no behaviour change for OpenCode.

**Step 0b (L): manager table.** After 0a. Files: `src/manager.rs`; `cli_of` callers in `rpc.rs`, `schedules.rs`, `rpc_ext.rs` compile untouched. Do: section 4 items 1 to 8 with rows for claude, codex, opencode. Accept: section 4's list including the equivalence test; OpenCode e2e unedited and green. Constraints: `run_turn` stays typed (inside the `start` closure); no new crates, no `async_trait`; `cli_of` stays `pub(crate) fn(&str) -> &'static str`; no behaviour change. Merge on its own before step 3.

**Step 0b2 (S): re-check after `switch_cli` (B-1).** After 0b. Files: `manager.rs`. Do: the second `must_wait_for_stopping` check in the pump after `switch_cli`, with `break`. Accept: the same-pass unit test (a manager with a stopping row and a queue head for another CLI: `switch_cli` runs, the head stays queued, nothing starts) and the e2e `_switch_waits_for_a_slow_stop` pass; the old tests still pass. Constraint: the queue head is not popped before the check.

**Step 0c (S): Codex `is_stopping` (B-1).** After 0b. Files: `providers/codex.rs`, the `CliStopped` handler in `manager.rs`. Do: section 4, "Codex `is_stopping`". Accept: unit test of the flag set and cleared; a manager test where a stopping Codex holds back OpenCode until `CliStopped{codex}`. Constraint: Codex's turn path and event parsing do not change.

**Step 1 (M): registration, config, guard.** After 0b. Files: `providers/mod.rs`, `config.rs`, `guard.rs`, `main.rs`, `usage.rs`. Do: modes, `is_supported`, config fields (`antigravity_timeouts` included), `SECRET_PATHS`, `path_forms`, `names_secret_path_in`. Accept: AC 1, 2, 5; guard tests of section 10 pass; existing hook tests unchanged. Constraint: `guard::denied`, the Claude hook and the OpenCode paths behave exactly as before.

**Step 2 (L): `antigravity_events.rs`.** Parallel with 1 and 6a. Pure functions listed in section 2, with the unit tests of section 10. Accept: every function tested; an xorshift property loop (copy the helper in `opencode_events.rs` tests) over `usage_book` and `redact`. Constraint: no IO, no `Instant`, no `Config`.

**Step 3 (XL): the adapter.** After 1 and 2. Files: `antigravity.rs`, `mcp.rs` (`antigravity_env`). Do: sections 3, 5, 6 and decisions D2, D6, D8 to D17. Accept: the section 10 e2e scenarios pass; unit tests for `should_reap` (idle only), `stall_due`, the version gate, cwd validation, the `is_agy_acp` matcher (argv has `acp` and a program named like the configured binary or `agy`), the bounded line reader. Constraints: never hold the state lock across `.await`; every spawned task checks `generation`; no `unwrap()` on JSON; `session/cancel` is a notification; never log params; no RSS restart code.

**Step 4 (M): manager and rpc wiring.** After 3. Files: `manager.rs` (row, mode map, the `codex` row's `list_may_start` gains `antigravity`), `rpc.rs`, `rpc_ext.rs`, `schedules.rs`, `mcp_server.rs`. Accept: four provider entries; FIFO queue behaviour (AC 21, 22); `agent_processes` row (AC 54); `switch_provider` to and from antigravity keeps the mode. Constraint: one new row and no new chain branches; if one seems needed, extend the table.

**Step 5 (S): MCP and env.** Parallel with 3. `mcp.rs`: `antigravity_env` (with `DBUS_SESSION_BUS_ADDRESS`), `antigravity_mcp_servers`. Accept: AC 17, 50, 51, 52 unit tests.

**Step 6a (L): fake `agy` and red e2e tests.** Starts right after the plan. Section 10. Accept: compiles against the existing harness; each scenario has at least one test; tests fail until step 3 lands. The slow-stop fake for `_switch_waits_for_a_slow_stop` (SIGTERM ignored for 1 s) covers OpenCode too and can go green after step 0b2.

**Step 6b (S):** turn the tests green after steps 3 and 4; fix fake drift only.

**Step 7 (S): docs and unit file.** Section 8, `contrib/feiyi.service`, HELP text, README drift test.

**Step 8 (S): memory gate.** Add `docs/plans/antigravity-provider/release-gate.md` with the commands of section 9 and the section 12 items, shape 5 included. The lead fills the measured numbers into the README before release. Accept: AC 55 text present with figures; empty means the release is held.

## 8. README changes (AC 56)

A provider-table row for Antigravity. The "One CLI at a time" row names the fourth CLI and says shutdown kills the `agy acp` group. The idle-cost sentence includes `agy acp` and its measured RSS. Four variables with defaults in the env table and `--help`. Sign-in steps, the keyring flag, `GEMINI_API_KEY` with `modelProvider: gemini`. The version floor 1.5.1 and the tested version. Bypass auto-allows requests after the secret guard. Reads, and some other tools, run inside `agy` without a permission request, so the guard cannot see them: reads are unguarded and the guard is best effort there (AC 46). In non-bypass modes a request naming a path outside the project is always asked. What Antigravity lacks: compact, usage-limit wait, thinking picker, slash commands, images, debug MCP, models before the first chat. `PASEO_AGENT_MB` is a capacity estimate only; idle kill is the only memory control, and an exit 137 reads "probably out of memory". `DBUS_SESSION_BUS_ADDRESS` passes through when set. With one active CLI the process restarts when the next chat's directory differs. The README drift test in `config.rs` gets the four names.

## 9. Memory plan and release gate

One process, idle kill at 120 s, keep-warm off, one slot. `reap()` kills on idle only (L8; D5 dropped). `update_capacity` feeds the active row's `rss_mb()` into `peak_mb`, which is how `PASEO_AGENT_MB` is used. Gate (step 8), on a 1 GB VM with the daemon running: set `PASEO_ANTIGRAVITY_IDLE_SECS=0` so nothing kills the process; record the `agy acp` group RSS after `initialize`, after 1 turn and after 20 consecutive turns in one session; then record it after the idle kill with the default setting. Write the figures under the idle-cost sentence. Hold the release if RSS after 20 turns exceeds 600 MB. Also note whether the kernel OOM killer fired during the 20 turns and what the daemon showed (exit 137, "probably out of memory").

## 10. Test plan (qa)

CI runs everything; qa reads results and runs nothing heavy locally.

### Unit (`cargo test --bins`)

- `antigravity_events`: `parse_version` and `version_ok` over `1.5.1`, `1.5.0`, `1.10.0`, `v1.5.1`, `agy version 1.5.1 (abc)`, `1.5`, garbage, empty (AC 8, 9). `permission_verdict` per mode and per secret spelling (absolute, `~/`, `$HOME`, relative with `..`, a symlink in a temp dir, the token directory). `pick_option` with missing kinds (D3). `usage_book` (D6): first reading is a baseline and books nothing; rising books the diff; equal books nothing; lower re-baselines and books nothing; the first reading after a load re-baselines; an unrecognised shape books nothing. `readback_mode`: matching, differing, absent. `is_external_path`: inside, outside, `..`, symlink out. `Timeouts::parse`: empty, subset, garbage. `stall_due`: boundary and re-arm. `build_models` from `configOptions`, from `models.availableModels`, absent, malformed. `parse_cache` on corrupt bytes. `acp_error` ignores `data`. `redact` with the key once, twice, and a Bearer value. `parse_update` for every variant, missing fields, non-text content.
- `guard`: the token directory is a secret; `path_forms` follows a symlink and `..`; `~/.gemini-notes` and a project file `antigravity-cli.md` are not secrets; the Claude hook and OpenCode callers give the same answers as before.
- `antigravity`: `should_reap` boundaries (idle 0, equal, busy, pending permission, and no RSS input at all), `is_agy_acp`, cwd validation (relative, empty, NUL, non-UTF-8), ids increase, unknown response id dropped, each stage timeout through an injected `Duration` (D14), the cwd-change restart decision (`max_active` 1 yes, another turn running no), the bounded line reader (exactly 8 MiB, one byte over, over with a newline then a valid line), the `accepting` gate (update before, between and after the prompt), D8 kills only when `turns.len() == 1`, a mode change mid-turn keeps the snapshot.
- `mod`, `config`, `manager`: `is_supported`, modes, defaults, `cli_of`, `must_wait_for_stopping`, the table-versus-old equivalence test over the matrix of section 4, the same-pass test (`switch_cli` then a stopping row: head stays queued), Codex `stopping` set and cleared, the `clis` table has four unique names, mode map rows, `provider_entries` order `claude, codex, opencode, antigravity` with `unavailable` for a missing binary.
- `mcp`: `antigravity_env` allowlist, literal `AGY_CLI_DISABLE_AUTO_UPDATE=true`, passthrough (including `DBUS_SESSION_BUS_ADDRESS`) only when set, `PASEO_*` and `ANTHROPIC_API_KEY` dropped; `mcpServers` shape, absent with no key or no capability.
- Step 0 regression: existing OpenCode, Codex and manager unit tests unchanged. `proc::descendants` parser over sample stat lines (a `comm` with spaces and parentheses).

### Fake `agy` (mirrors `fake_opencode_server` in `tests/e2e.rs`)

`fake_agy` is an `#[ignore]` test function run through a launcher script exactly as `fake_opencode(dir, scenario, launcher)` does. Env: `FAKE_AGY_SCENARIO`, `FAKE_AGY_LOG` (argv, env key names, cwd and every request line), `FAKE_AGY_VERSION` (default `1.5.1`), `FAKE_AGY_STATE` (a file, for `exit_once` and `usage_restart_load`). It answers `--version` and reads JSON lines on stdin. Daemon env: `PASEO_ANTIGRAVITY_BIN` set to the launcher; small `_IDLE_SECS` where idle is tested; `PASEO_ANTIGRAVITY_TEST_TIMEOUTS` where a timeout is tested.

| Scenario | The fake does | Tests assert |
|---|---|---|
| `text` | `initialize` ok (v1, `loadSession`, http MCP); `session/new` with a model option (`flash` current, `pro`); prompt streams `Hel`, `lo`, a thought, `tool_call` then `tool_call_update completed`, usage, `end_turn` | order of timeline items, text merged to `Hello`, one row per `callId`, TurnStarted once then TurnCompleted once, cache written, argv is `acp --disable-telemetry`, cwd is the project dir, no `--dangerously-skip-permissions`, env has `AGY_CLI_DISABLE_AUTO_UPDATE=true` and none of the daemon's secrets |
| `permission` | asks with `allow_once`, `allow_always`, `reject_once`; streams "allowed" or "denied" after the reply | Allow replies the `allow_once` id, Deny the `reject_once` id, the turn still ends, never `allow_always`; bypass replies with no prompt event |
| `perm_reply_fails` | asks for permission, then closes its stdin read end so the reply write fails | the turn fails with "could not answer a permission request", group killed, slot free, next turn starts a new process (S-2) |
| `perm_timeout` | asks and never answers further; `perm=2` | the app prompt is cleared, `cancelled` is replied, `session/cancel` is sent, the turn ends TurnCanceled, a late app reply is ignored (S-3) |
| `permission_external` | asks to write a path outside the project and `../sibling/file`, in `acceptEdits`, `plan` and `default`, then in bypass | non-bypass: a Permission event reaches the app each time, never auto-allowed; bypass with a clean path auto-allows (S-6) |
| `allow_all_default` | `session/new` answers current mode `allow-all`; `set_mode` echoes what it is sent, or in a second run keeps `allow-all` | `session/set_mode default` is logged after `session/new` and again after `session/load`; with the stuck mode the turn fails naming both modes and no prompt is sent (S-5) |
| `mode_mid_turn` | holds a permission request open while the test switches the agent to bypass | the pending request still goes to the app; the next turn auto-allows (D17) |
| `permission_secret` | asks to read `../.gemini/antigravity-cli/token` (relative to cwd), a symlink to it, and `~/.gemini/antigravity-cli/x` | rejected with no prompt in default and bypass; tool row failed; one log line without file content |
| `cancel` | streams, waits for `session/cancel`, replies `cancelled` | only TurnCanceled; stop with no turn is a no-op (AC 37) |
| `cancel_in_init` | delays the `initialize` answer by 5 s; a second run delays `--version` by 5 s | cancel during each ends TurnCanceled within 1 s, no `session/new` or `session/prompt` in the log, slot free, the delayed `--version` child is gone (S-1) |
| `cancel_early` | cancel arrives right after the turn is queued, before TurnStarted | the outcome pinned in section 3.2: slot free, agent idle, no Completed or Failed |
| `stage_timeout` | one run each where `session/new`, `session/load`, `session/set_model`, `session/set_mode` never answer; `stage=2` | each fails the turn naming the method, kills the group, and the next turn starts a new process (S-11) |
| `hang` | never answers the prompt, ignores cancel | after cancel plus the shortened D8 wait the turn ends canceled, group killed, slot free, next turn works; with a second agent mid-turn the group stays until that turn ends (`turns.len() == 1` rule) |
| `stall` | streams one chunk, then stays silent longer than `stall=1` | one log warning and one timeline notice, no kill; a later chunk re-arms (S-10) |
| `die` | writes a fake `GEMINI_API_KEY` value to stderr, exits 137 mid-prompt | TurnFailed "Antigravity exited (137, probably out of memory)" with a tail that omits the value; slot free; next turn starts a new process |
| `drop` | closes stdout, keeps running | treated as exit (D10), group killed |
| `load_gone` | `session/load` answers `-32002` (and, in a second run, another code) | notice, new session id stored, turn completes; other code fails the turn and starts no session (AC 32) |
| `load_replay` | `session/load` replays `agent_message_chunk` updates before the load response and after it but before `session/prompt`, plus one late one after the prompt returns | none of the three reaches the timeline; updates during the prompt do (S-7) |
| `auth_fail` | `session/new` answers `-32000` with `data` holding a token-looking string | `SIGN_IN` text, no `authenticate` in the log, `data` absent from error and log |
| `no_models` | no model option | empty list plus note; a turn runs with no `set_model` |
| `usage` | cumulative counters over 3 turns, then a lower counter; a run with no usage fields; a run with an unrecognised shape | turn 1 books nothing (baseline), turns 2 and 3 book the diffs, the lower counter books nothing; no fields or an odd shape means no rows |
| `usage_restart_load` | turn 1 reports counters; the process exits; the next turn loads the session and reports counters lower, equal and higher in three runs | the first reading after the restart books nothing in all three runs; the turn after it books its own diff; `antigravity-usage.json` holds the last counters (B-2) |
| `usage_in_replay` | `session/load` replays history with usage-bearing updates before and after the load response | none is booked and none reaches the timeline; the prompt's own reading is the baseline |
| `two_sessions` | two agents' updates interleaved plus an update for an unknown session | each routed to its agent, unknown ignored; with `MAX_ACTIVE=2` both run (same cwd), with the default the second waits |
| `two_cwds` | records the process cwd and each `session/new` cwd; two agents in two project directories, `max_active` 1 | the second turn restarts the process (new pid, cwd = second dir) after the first ended; with `max_active` 2 and a running first turn there is no restart and one log line (S-4) |
| `version_too_old` | `--version` prints `1.5.0` (also `1.10.0`) | refused naming both versions; `1.10.0` passes; `--version` ran once across two turns |
| `exit_once` | first process exits after `initialize`; second works | first turn fails, second starts a new process and resumes |
| `slow_term` | ignores SIGTERM for 1 s, then exits; used for Antigravity and for OpenCode | a queued turn for the next CLI starts only after `CliStopped`, never in the same pump pass as the switch (B-1) |
| `bad_lines` | several consecutive non-JSON lines; a pretty-printed JSON object split over five lines; a chunk with no `content`; a 9 MiB line (over the 8 MiB cap); then valid lines | each bad line is skipped and logged by length only, the over-cap line is discarded up to its newline, the valid lines after it still parse, the turn completes (AC 39, D16) |
| `max_tokens_refusal` | `max_tokens`, then `refusal` | notice plus completed; TurnFailed and no TurnCompleted |
| `mcp` | records `session/new` params in the log; a run where `initialize` omits http MCP | header present in the frame, absent from argv, env, daemon log, `debug_status`; without the capability `mcpServers` is `[]` plus one log line |
| `dbus_env` | logs its env key names | `DBUS_SESSION_BUS_ADDRESS` reaches `agy` and `agy --version` when set in the daemon, and is absent when unset |

### E2E tests (names follow the OpenCode ones)

`antigravity_is_listed_with_its_modes`, `_spawns_the_configured_binary`, `_missing_binary_fails_the_turn_and_others_still_work`, `_turn_streams_text_reasoning_tools_and_usage`, `_permission_allow_and_deny`, `_bypass_auto_allows_and_guard_still_rejects`, `_permission_reply_failure_fails_the_turn`, `_permission_timeout_cancels_the_turn`, `_external_path_is_always_asked`, `_set_mode_is_sent_after_new_and_load`, `_mode_change_mid_turn_applies_next_turn`, `_cancel`, `_cancel_during_initialize`, `_cancel_during_version_gate`, `_cancel_before_turn_started`, `_hung_cancel_frees_the_slot`, `_hung_cancel_keeps_the_group_while_another_turn_runs`, `_stage_timeouts_fail_the_turn`, `_stall_warns_without_killing`, `_exit_during_turn`, `_exit_137_says_out_of_memory`, `_exit_once_recovers`, `_session_gone_starts_fresh`, `_load_replay_is_not_shown`, `_usage_baseline_after_restart_and_load`, `_usage_in_replay_is_ignored`, `_oversized_and_bad_lines_are_skipped`, `_auth_failure_message`, `_version_gate`, `_idle_child_is_stopped_and_idle_zero_keeps_it`, `_group_is_gone_before_the_next_cli_starts`, `_switch_waits_for_a_slow_stop` (OpenCode and Antigravity), `_takes_its_turn_in_the_one_cli_queue` (all four CLIs, FIFO), `_two_cwds_restart_the_process`, `_no_model_listing_spawn_while_other_cli_active`, `_leaves_the_gemini_dir_untouched` (mtimes), `_pid_file_sweep_kills_a_leftover_group`, `_env_has_no_daemon_secrets`, `_env_passes_dbus_only_when_set`, `_zilong_header_never_logged`, `_child_gets_agent_priority`, `_late_notifications_after_turn_end_are_ignored`. The existing OpenCode e2e suite must stay green through step 0.

Added to this section by the critic review: "cancel before TurnStarted" (`cancel_early`, `_cancel_before_turn_started`) and "mode change mid-turn" (`mode_mid_turn`, `_mode_change_mid_turn_applies_next_turn`).

Manual, release gate, real binary: one turn on `agy` >= 1.5.1; record every item of section 12 and the 20-turn RSS of section 9.

## 11. Failure-mode table

| Step | What fails | Detection | Behaviour | Test |
|---|---|---|---|---|
| spawn | binary missing | `spawn` error | turn fails with name, install link, `PASEO_ANTIGRAVITY_BIN`; others unaffected | `_missing_binary...` |
| version | below 1.5.1; unparsable; `--version` hangs (10 s) | `version_ok`; timeout | refuse with both versions; log and continue; log and continue | `version_too_old` |
| initialize | no answer in 30 s; protocol not 1 | request timeout; field check | kill group, TurnFailed with redacted 2 KiB tail; next turn retries | unit, `exit_once` |
| any stage | cancel during version gate, initialize, session, set_model or set_mode | `Turn.cancel` and notify | stage abandoned, TurnCanceled, no prompt sent | `cancel_in_init`, `cancel_early` |
| auth | not signed in | `-32000` or auth text | `SIGN_IN`; no `authenticate` call | `auth_fail` |
| session/new, load, set_model, set_mode | no answer in 30 s | per-method timeout | kill group, fail the turn naming the method | `stage_timeout` |
| session/load | `-32002`; other error; `loadSession` false | code, caps | fresh session plus notice; fail the turn; fresh session plus notice | `load_gone` |
| set_mode | mode after the call differs from the wanted one | read-back | fail the turn naming both modes | `allow_all_default` |
| model | id not in list | list check | fail before prompt naming the id; empty list skips the check | unit, `no_models` |
| prompt | child dies or stdout EOF | reader end | TurnFailed with tail, slot freed, perms cleared; exit 137 reads "probably out of memory" | `die`, `drop` |
| prompt | hang after cancel | D8 watchdog | end canceled; kill the group if it is the only turn, else `kill_when_idle` | `hang` |
| permission | app never answers | cancel or park drops sender; 10 min deadline | reply `cancelled`; on the deadline also `session/cancel` and TurnCanceled; a later app reply is ignored | `cancel`, `perm_timeout` |
| permission | reply cannot be written | write error or closed channel | fail the turn, kill the group | `perm_reply_fails` |
| permission | path outside cwd in a non-bypass mode | `is_external_path` | always `Ask` | `permission_external` |
| permission | no allow option | `pick_option` is None | Deny sends `cancelled`; Allow fails the turn naming the options | unit |
| update | bad JSON, missing field | parse | skip, debug log of length | `bad_lines` |
| update | line over 8 MiB | bounded reader | discard to the newline, log the length | `bad_lines` |
| update | wrong session, ended turn, or load replay | map lookup; `accepting` flag | drop | `two_sessions`, `load_replay` |
| turn | silent for 10 min | `stall_due` | one warning and notice, no kill | `stall` |
| spawn cwd | next agent's cwd differs, `max_active` 1 | `spawn_cwd` compare | restart the group between turns | `two_cwds` |
| usage | fields missing, unrecognised, decreasing, or first after a reload | `usage_book` | no rows; re-baseline | `usage`, `usage_restart_load`, `usage_in_replay` |
| mcp | no key; no http capability | cfg, caps | `mcpServers: []`, one log line | `mcp` |
| cache | write fails; corrupt file | io error; parse | log and ignore; rebuild | unit |
| reap | idle but a permission is pending | `perms` not empty | no kill | unit |
| reap | hung cancel while another turn runs | `kill_when_idle` | kill once `turns` is empty | `hang` |
| memory | the kernel kills `agy` (137) | exit status | "probably out of memory" in the failure text; no RSS rule exists | `die` |
| switch | next CLI chosen in the same pass as a slow stop | `must_wait_for_stopping` after `switch_cli` | head stays queued until `CliStopped` | `slow_term`, unit |
| shutdown | group survives SIGTERM | `group_gone` after 3 s | SIGKILL, wait 2 s, then `CliStopped` | existing OpenCode test via `proc` |
| shutdown | helpers left the group | `descendants` taken before the kill | SIGKILL any survivor | unit, release gate |
| daemon crash | leftover `agy acp` | pid file plus cmdline match | kill group, never attach | `_pid_file_sweep...` |

## 12. Unverified (needs a real `agy` >= 1.5.1; each is a release-gate item)

1. Every ACP wire shape in sections 5 and 6: method names, `stopReason` strings, permission option kinds, `tool_call` fields, `initialize` keys.
2. Whether `session/load` replays history as updates (D2 assumes yes, before or after the response) and whether a missing session gives `-32002`.
3. System prompt delivery: AC 41 prepends text to the first prompt; `agy` may have a better channel.
4. More than one session per process, and whether two prompts can overlap.
5. Usage fields: names, location (`result`, `_meta`, an update), cumulative or per prompt, and whether `session/load` echoes lifetime totals. Release-gate item: until it is closed the code books nothing for an unknown shape and treats the first reading after a load or restart as a baseline (D6).
6. Model list location: `configOptions` or `models.availableModels`.
7. HTTP MCP support, the `mcpServers` header field shape, and whether `session/load` takes `mcpServers`.
8. The token file path, and whether `/.gemini/antigravity-cli` covers the file-token store (it may sit under XDG).
9. `agy --version` output format; `AGY_CLI_DISABLE_AUTO_UPDATE` honoured.
10. Whether `agy` runs some tools in `default` mode with no permission request.
11. RSS at idle and its growth over 20 turns with nothing killing it.
12. Whether `agy acp` forks helpers that leave its process group. Fallback in code: the descendant scan at shutdown.
13. Whether a session's `cwd` (not the process cwd) is honoured for tools and file access. Closing it lets the S-4 restart rule go.
14. Whether `session/set_mode` returns the active mode, or only `current_mode_update` reports it (the S-5 read-back source).
15. Whether `agy` asks before reads and external-path access (S-6), and its default mode after `session/new`.

## 13. Pre-mortem

1. **Wire shapes differ from the notes.** The turn hangs or the timeline stays empty. Prevented by tolerant parsing with skip-and-log, the 30 s stage timeouts (D14), the cancel watchdog (D8), the stall warning (D15), and the manual real-binary gate before release.
2. **OOM on the 1 GB box.** There is no RSS restart (L8). Prevented by one slot, the 120 s idle kill, the 600 MB hold over 20 unkilled turns in the release gate, `deprioritize` (OOM score), and the queue never letting two CLIs hold a process. When the kernel does kill `agy`, the user reads "probably out of memory" instead of a bare exit code.
3. **Step 0 regresses Claude, Codex or OpenCode.** Prevented by merging step 0 green on its own before step 3 starts, no test edits beyond two renames, fixed row order, the table-versus-old equivalence test, the per-row asymmetries of section 4, the same-pass stop check, and the existing group-gone and queue e2e tests.
4. **Secret leak**: token directory read through a relative path or symlink, or a key in a log. Prevented by `path_forms`, the guard in every mode, `redact` at push time, no-params logging, and e2e tests that grep the daemon log and `debug_status` for fake secrets. Reads inside `agy` stay unguarded and the README says so.
5. **A leftover `agy` after daemon death, or helpers that survive the group kill.** Prevented by the pid-file sweep with a cmdline check, SIGKILL escalation, the descendant scan, `is_stopping` blocking the next CLI (checked again after `switch_cli`), and a release-gate check that no `agy` descendant outlives the group.

## 14. Invariants (qa property tests)

1. At most one CLI row has `is_running()` at any time; while one row `is_stopping()` no other row starts.
2. `usage_book` never books a negative amount; the first reading after a load or process start books nothing; when readings only rise, the booked amounts sum to the last reading minus the baseline.
3. Every `TurnStarted` is followed by exactly one of `TurnCompleted`, `TurnFailed`, `TurnCanceled`.
4. `redact(x, secrets)` never contains a secret as a substring, for any `x` built from random pieces and the secrets.
5. A permission reply is one of that request's `optionId`s or `cancelled`, and never an `always` kind.
6. `names_secret_path_in` is true for every spelling of a guarded path (absolute, `~`, `$HOME`, relative with `..`, symlinked) and false for the same names under a project directory.
7. `version_ok` is monotonic: if `a` passes and `b >= a` numerically, `b` passes.
8. JSON-RPC ids sent strictly increase; a response is delivered at most once.
9. After `on_exit`, `pending`, `perms` and `turns` are empty and every session needs `session/load` again.
10. Any byte sequence on stdout produces no panic and no state change beyond a skipped line.
11. A notification for a session with no open turn changes no agent state.
12. The child's environment is a subset of the allowlist plus the named variables, and `AGY_CLI_DISABLE_AUTO_UPDATE` equals `true`.
13. `shutdown()` twice equals once; `reap()` never kills while `turns` or `perms` is non-empty, and never because of RSS (no RSS input exists).
14. A cancelled stage sends no later request for that turn: no `session/prompt` follows a cancel.
15. A `session/update` changes agent state only while its session's turn is `accepting`.
16. Every `session/prompt` is preceded, since the last `session/new` or `session/load` of its session, by a `session/set_mode`.
17. In a non-bypass mode no request naming a path outside cwd is answered without the app.
18. No inbound line over 8 MiB is buffered whole, and the reader accepts the next line after any line.
19. In the pump, after `switch_cli`, no turn starts while any other row `is_stopping()`.
20. A registered `Turn` ends in exactly one of Completed, Failed, Canceled, even when cancelled before TurnStarted.

## 15. Edge-case checklist (feiyi-edge-cases)

- Inputs: handled. Empty prompt follows the manager. A cwd with spaces, `#` or non-ASCII goes as JSON and the `text` e2e checks the path round-trips. Relative, empty, NUL or non-UTF-8 cwd fails the turn with no request (unit). A long prompt is one JSON line; an inbound line over 8 MiB is discarded (D16, `bad_lines`). Duplicate chunks: ACP order trusted. Truncated or malformed frames and missing fields: `bad_lines`, `parse_update` tests.
- State: handled. First run with no cache: `no_models`. A corrupt cache is rebuilt. Daemon crash mid-turn: pid sweep, stored session id survives, next turn `session/load`. Failure after `session/new`: the id is stored, the next turn loads it. Replayed history and reloaded usage totals are ignored (D2, D6). A mode changed mid-turn applies next turn (D17). Retry is not idempotent: a prompt that failed after delivery may double-send on retry (open risk 4).
- Time and concurrency: handled. Two agents on one process (`two_sessions`), default one slot queues the second. Timeouts: 30 s on `initialize`, `session/new`, `session/load`, `set_model` and `set_mode`; none on `session/prompt`; 10 s on `--version`; D8 after cancel; 10 min on an unanswered permission (D12); a 10 min stall warning (D15). Cancel works at every startup stage (D9) and before TurnStarted. Late updates dropped, unknown response ids dropped. Only `Instant` is used, so clock changes do not matter. Starts serialise on `start_lock`. A slow SIGTERM exit is covered by the re-check after `switch_cli` (B-1).
- Resources: handled. One child, three tasks, a 2 KiB tail, bounded session, counter and permission maps (256, 256, 64), tool output clipped at 16 KiB, inbound lines capped at 8 MiB, no per-chunk logging. A failed cache write is ignored. Memory: section 9; there is no RSS kill, so a leak shows as an OOM kill, reported as such. A different cwd between agents restarts the process while `max_active` is 1 (S-4).
- Permissions and trust: handled. stdio only, no port. Allowlisted env, also for `--version`. Guard in every mode with canonical paths and the token directory (Antigravity path only; OpenCode and the Claude hook unchanged, F2 open). Reads inside `agy` are unguarded and documented. The agent directory comes from the stored record. No `always` replies. Secrets are redacted in errors, tail, logs and status.
- UI: handled by existing states: the empty-model note, the normal cold-start state, the failure messages above. No new screen, so empty, loading and disabled states are N/A beyond those. The engineer reports any hard-coded provider list in the app (the spec asks).

## 16. Rollout and rollback

Step 0 starts after PR #4 merges and lands alone first (0a, 0b, then the two small behaviour fixes 0b2 and 0c, each its own commit), so a regression is attributable. The provider needs no flag: without `agy` on PATH it lists as unavailable and nothing starts. Order: step 0, then the feature, then the lead runs the memory gate and one real-binary turn, then the README figures land. Rollback: revert the feature commit; the table refactor, 0b2 and 0c stay (revert them on their own if they regress OpenCode or Codex). Leftovers (`antigravity.pid`, `antigravity-models.json`, `antigravity-usage.json`) are harmless. Agents stored with provider `antigravity` fail with "not supported" after a rollback; the app's provider switch moves them. Post-deploy smoke test: the provider list shows Antigravity; one prompt completes; stop works, also during a cold start; `agent_processes` shows the pid; the idle kill fires after 120 s; `ps` shows no `agy` after a switch to Claude. Per the deploy gate, qa or a reviewer passes before deploy.

## 17. Assessments handed over

No sub-agent tool existed in this session, so the engineering manager wrote both assessments from the code, read-only with light commands. A second review by devops and security before the step 3 merge would be cheap.

### Devops assessment

- CI: no workflow change. Unit tests run in `cargo test --bins`, e2e in `cargo test --test e2e`. The fake `agy` is a test-binary subprocess like the OpenCode fake, so CI needs no `agy` install and no network. Required change folded into step 6a: about 40 new e2e tests, each under 10 s (D11 shortens the abort, permission, stage and stall waits; the 9 MiB line test is the largest payload), so the run time grows by under a minute at `--test-threads=4`. The real-binary test is `#[ignore]` and stays out of CI.
- Build: no new crates, so `Cargo.lock` is unchanged and the gnu x86_64, gnu aarch64 and macOS jobs are unaffected; a musl build is unaffected (no new C or TLS code). `proc.rs` reads procfs and already degrades to "unknown" on macOS; the descendant scan returns an empty list there.
- systemd: `contrib/feiyi.service` gets a commented `Environment=PASEO_ANTIGRAVITY_BIN=%h/.local/bin/agy` and a PATH reminder (a user unit's PATH is short). Finding to verify in step 7: the unit says `MemoryHigh=64M` and "agent children are not limited here", but children of a service share its cgroup, so the limit may throttle `agy`. Step 7 checks this and corrects the comment or moves agents out of the limit; no code change.
- Memory gate: a manual procedure on a real 1 GB VM (section 9, step 8), because CI runners cannot show 1 GB behaviour. Docker users get a `--pids-limit` note beside the OpenCode one (a Go binary with many threads); `agent_processes` shows threads.
- Sign-in under systemd: the unit's `HOME` must be the account that ran `agy login`; on a keyring-less host set `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` in the unit. A user unit that needs the session keyring may need `DBUS_SESSION_BUS_ADDRESS`; it passes through when set.
- Updates: `AGY_CLI_DISABLE_AUTO_UPDATE=true` is forced; the operator upgrades `agy`. The version gate catches too-old builds, not too-new ones that change ACP.

### Security assessment

Threat model: the daemon runs `agy acp` as its own user over stdio. Model-driven tool calls are the hostile input; the token store, `GEMINI_API_KEY` and the zilong key are the assets.

| # | Finding | Required change (folded in) |
|---|---|---|
| S1 | No listening port and no password, a smaller surface than OpenCode. A same-user process can still read the child's environment through procfs, which holds `GEMINI_API_KEY` when passed. | Accepted; README line. Passthrough only when set. |
| S2 | The token directory and the file-token fallback are readable by any tool call. A substring guard misses `..`, symlinks and `$HOME`. | `SECRET_PATHS` entry; `path_forms` with lexical and `canonicalize` forms (step 1), Antigravity path only. The shared refactor for the Claude hook and OpenCode (F2) is deferred by the lead and stays open. |
| S3 | Bypass auto-allows, so a missed guard match passes. `agy` may run some tools, reads included, without a request. | Guard before auto-allow in every mode; the `tool_call` update check cancels the turn; README states that reads are unguarded; external paths are always asked outside bypass; never an `always` reply. |
| S4 | JSON-RPC `error.data` and stderr can hold tokens or request echoes. | `acp_error` uses `message` only, redacts, clips; `redact` when a tail line is pushed; the `die` and `auth_fail` scenarios inject fake secrets. |
| S5 | The zilong key travels in a JSON frame; one logging slip leaks it. | No params logging; the builder has no `Debug`; the `mcp` test greps log and status; MCP skipped when the key is empty. Key stays out of argv and env. |
| S6 | A hostile child can flood logs or memory. | Bounded maps, 16 KiB tool clip, 2 KiB tail, 8 MiB inbound line cap, bad lines logged by length only. |
| S7 | A reused pid in the pid file. | Cmdline matcher (`acp` plus the program name) before `killpg`, as in OpenCode. |
| S8 | The agent cwd is a symlink to a sensitive directory. | cwd must be an absolute directory; the stored-record rule matches the other CLIs. |
| S9 | `agy` extensions or hooks in a project run code. | Non-goal; README says `agy` trusts project config like the other CLIs. |
| S10 | Passing `AGY_ADC_AUTH`, `GEMINI_API_KEY` and `DBUS_SESSION_BUS_ADDRESS` widens what the child sees. | Only when set by the operator; never logged; named in the README. |
| S11 | A permission reply that fails, or one that never comes, leaves `agy` blocked or half-trusting. | Reply failure kills the group; the 10 min timeout replies `cancelled`; the mode is a per-turn snapshot (D12, D13, D17). |
| S12 | `agy --version` would run with the daemon's full environment. | It runs with `antigravity_env`. |

## 18. Report-back items

Revised after the critic review. Lead decisions recorded: D5 dropped (no RSS restart), S-4 cwd restart kept until the gate proves session cwd, S-5 always `set_mode` with read-back, the L6 refactor deferred.

The lead confirms: D7 (key source), that L1 and L4 supersede AC 10 (neutral dir), 29 and 46, and the D11 test-only env. Unsettled until a real `agy` runs: the usage rule beyond the baseline (D6; `antigravity-usage.json` is written but does not affect booking), the mode read-back source (section 12, item 14), and whether session cwd is honoured (item 13). A real `agy` is needed to close section 12.
