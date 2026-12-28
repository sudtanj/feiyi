# Antigravity provider: engineering plan

Spec: `docs/plans/antigravity-provider/spec.md` (cited as AC n). Template and shape: `docs/plans/opencode-provider/plan.md` and the code on branch `opencode-provider` (PR #4, merges first; this branch rebases onto it before step 0 starts). Line numbers refer to `opencode-provider` at `2795182`. Nobody builds or tests on the planning or engineer VM (1 GB, shared with the daemon). CI runs `cargo test --bins` and `cargo test --test e2e -- --test-threads=4` (both already in `.github/workflows/build.yml`). No new crates.

## 1. Architecture decision

Antigravity becomes the fourth CLI. One `agy acp` child, speaking JSON-RPC 2.0 over stdio (one object per line), serves every Antigravity agent. The adapter copies the transport of `src/providers/codex.rs` (`spawn`, `request`, `handle_line`, `on_exit`, generation counter, pending map, stdin writer task, kill oneshot) and the lifecycle of `opencode.rs` (process group, pid-file sweep, `CliStopped`, `reap`, `is_stopping`). It reports through `ProviderEvent`; the manager owns agent state. There is no local port, so OpenCode's password and port-retry code has no counterpart.

Step 0 makes the manager table-driven first, so Antigravity adds a row and no new `if` branches.

### Lead decisions applied (final)

| # | Decision |
|---|---|
| L1 | No `--dangerously-skip-permissions`. Bypass auto-allows ACP `session/request_permission` after the secret-guard verdict, as OpenCode does. No restart on mode change; `session/set_mode` moves between `default`, `accept-edits`, `plan`. Bypass is `set_mode default` plus auto-allow. This supersedes AC 29, AC 46 and the spec's "restart on bypass" paragraph. |
| L2 | Step 0 is a behaviour-free manager refactor (section 4) and moves the group-kill and pid-sweep helpers to `src/providers/proc.rs`. `run_turn` stays typed per adapter. |
| L3 | Config: four flat `antigravity_*` fields. A `CliCfg` struct would touch about 40 call sites for no gain; the table reads `cfg` through small `fn(&Config)` pointers. |
| L4 | argv `agy acp --disable-telemetry`, cwd = project dir of the agent whose turn starts the process (supersedes AC 10's neutral dir), `process_group(0)`, `deprioritize`. Env: `opencode_env` allowlist plus `AGY_CLI_DISABLE_AUTO_UPDATE=true`; `AGY_CLI_FORCE_FILE_TOKEN_STORAGE`, `GEMINI_API_KEY`, `AGY_ADC_AUTH` pass through only when set. |
| L5 | `agy --version` >= 1.5.1 gate, logged once. `initialize` sends `protocolVersion: 1`. |
| L6 | Guard: `/.gemini/antigravity-cli` joins `SECRET_PATHS`; tool-call paths are canonicalised against the session cwd before matching. The helper lives in `guard.rs`, so OpenCode and the Claude hook can use it (answers OpenCode security finding F2). |
| L7 | MCP: zilong-router goes in `session/new` and `session/load` `mcpServers` with a Bearer header built at session start; never in argv, env, logs or a file feiyi writes. Skipped when the key cannot be kept out of logs. No feiyi debug MCP. |
| L8 | Memory: the release gate measures `agy acp` RSS; idle kill; restart between turns when RSS exceeds `PASEO_AGENT_MB`. |

### Planner decisions where the spec is silent

| # | Decision | Why |
|---|---|---|
| D1 | No standalone model listing. The list comes from the `session/new` response of the first real chat and is written to `antigravity-models.json` in `PASEO_LITE_HOME`. `list_models` reads the cache and never spawns `agy`. An empty list carries the note "Start an Antigravity chat to load models". | A listing session leaves a stray conversation in `agy` history and adds a second start path. AC 23 and 24 hold. |
| D2 | `session/update` notifications for a session with no open prompt are dropped. | `session/load` may replay history as updates; they must not reach the timeline. |
| D3 | Never reply an `always` option. Allow picks kind `allow_once`, Deny picks `reject_once`. If the wanted kind is missing, Deny replies the `cancelled` outcome and Allow fails the turn naming the options. | An `always` option persists a rule inside `agy`. |
| D4 | Rows flagged `plain` (OpenCode, Antigravity) get no compact command, no company lead prompt and no usage-limit wait. | Replaces three `provider != "opencode"` checks (manager lines 689, 1008, 1068) with a flag. |
| D5 | The RSS check runs in `reap()` (2 s tick): no turn running, no permission pending, RSS above `agent_mb` kills the group. With the default `PASEO_AGENT_MB=300` and a 250 to 450 MB `agy`, it may restart after most turns. The README tells the user to raise the value (open risk). | L8, consequence stated. |
| D6 | Usage books the diff of cumulative counters kept per session id (`Counters`); a lower value books the new value, never negative. | AC 47, 48. |
| D7 | The zilong key comes from `cfg.zilong_api_key`, already in daemon memory. The brief said "key file content"; reading `opencode-zilong.key` couples this branch to the OpenCode PR for the same value. | Smaller diff. Lead to confirm. |
| D8 | After `session/cancel`, a prompt that does not return within 10 s ends as canceled and the group is killed (next turn reloads). | A hung `agy` must not pin the single slot. |
| D9 | A cancel arriving while `session/new` or `session/load` is in flight sets `Turn.cancel`; the adapter skips `session/prompt` and emits TurnCanceled. | Cancel race. |
| D10 | Stdout EOF counts as process death: kill the group, run `on_exit`. | `drop` scenario. |
| D11 | A test-only env `PASEO_ANTIGRAVITY_ABORT_SECS` shortens D8's 10 s. Undocumented in README, listed in `--help` as test-only. | A 10 s e2e test is acceptable once, not per scenario. |

### Alternatives rejected

1. `--dangerously-skip-permissions` with a restart per bypass change (L1): blinds the guard and costs a cold start.
2. A shared `AcpClient` extracted from `codex.rs`: Codex is not ACP (no `jsonrpc` field, different framing); a refactor risks the working path. Copy the transport.
3. `enum Cli`: about 25 touch points; a name-keyed table keeps the diff small.
4. `async_trait` or boxed futures on every trait method: needs a crate or noise. Async work (`start`, `interrupt`, `warm`) sits in row closures.
5. `--process-per-session`: memory.
6. The `-p --output-format stream-json` fallback: non-goal.
7. A listing session at startup (D1).
8. Writing `~/.gemini/antigravity-cli/settings.json`: AC 18.

## 2. File-by-file changes

New:

| File | Content |
|---|---|
| `src/providers/proc.rs` | Moved from `opencode.rs`: `group_gone`, `wait_group_gone`, `kill_group_with`, `proc_stat`, `group_rss_kb`, `sum_rss_mb`, `push_tail(tail, line, max)`, and `sweep_stale(pid_path, matches: fn(&[u8]) -> bool, label)` (the pid-file sweep with the cmdline matcher passed in). Their unit tests move with them. |
| `src/providers/antigravity.rs` | The `Antigravity` adapter (section 3). |
| `src/providers/antigravity_events.rs` | Pure functions: `parse_update`, `permission_verdict`, `pick_option`, `Counters` and `usage_delta`, `build_models`, `parse_cache`, `parse_version`, `version_ok`, `tool_detail`, `stop_reason`, `redact`, `acp_error`. No IO, no clock, no `Config`. |

Changed:

| File | Change |
|---|---|
| `src/providers/opencode.rs` | Delete the moved helpers, call `proc::*`. Same behaviour. |
| `src/providers/mod.rs` | `pub mod antigravity, antigravity_events, proc`; `antigravity_modes()` (the four `claude_modes` rows), `default_mode("antigravity") = "default"`, `modes_for`, `is_supported` accepts `antigravity`. Tests: `gemini`, `agy`, `Antigravity` rejected. |
| `src/config.rs` | `antigravity_bin` (`PASEO_ANTIGRAVITY_BIN`, `agy`), `antigravity_idle` (`_IDLE_SECS`, 120, 0 = never reap), `antigravity_max_active` (`Mode::parse`, default `1`), `antigravity_keep_warm` (`_KEEP_WARM`, false), `antigravity_abort` (D11). Defaults test; README drift test. |
| `src/manager.rs` | Step 0 table (section 4); step 4 adds the row, the mode map rows and the `switch_provider` models closure. |
| `src/mcp.rs` | `antigravity_env(vars, passthrough)` and `antigravity_mcp_servers(cfg, caps) -> Option<Value>`. |
| `src/guard.rs` | `SECRET_PATHS` gains `/.gemini/antigravity-cli`. New `pub(crate) fn path_candidates(text, cwd, home) -> Vec<String>` (lexical normalise, `~` and `$HOME` expand, relative joined to cwd, plus `fs::canonicalize` when the path exists) and `names_secret_path_in(text, cwd, home, state)` that tries every candidate. `denied()` passes the hook's `cwd` field when present. |
| `src/rpc.rs` | Provider lists, model-prefix parse, error text lists four providers, listing branch answers from cache. `provider_entries` takes a slice of `Listed { provider, label, bin, models }` instead of growing its positional arguments. |
| `src/rpc_ext.rs`, `src/schedules.rs` | Accept list gains `antigravity` (the same lines the OpenCode change touched). |
| `src/mcp_server.rs` | `daemon_status` config row and `debug_status` gain `antigravity`; `add_proc_info` gets the `antigravity` branch (pid, RSS, threads, idle); `agent_processes` lists it. No stall warning: there is no event stream to go silent. |
| `src/main.rs` | HELP text: four variables. |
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

Implemented for `Codex`, `OpenCode` and `Antigravity` by forwarding to their inherent methods (cheap `Arc` clones). Codex returns `false` from `is_stopping` and 0 from `rss_mb`, as today.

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
    // CliHandle: set_allowed, shutdown, reap (idle and RSS), is_running, is_stopping, abandon, rss_mb
}
```

State sits in one `Mutex<State>`: `proc: Option<Proc{stdin, kill, generation, pid}>`, `generation`, `next_id`, `pending: HashMap<u64, Sender<Result<Value,String>>>`, `loaded: HashSet<session>`, `session_agent` (bounded 256), `turns: HashMap<agent, Turn{session, prompt_id, cancel, cancelled_at, mode}>`, `perms` (bounded 64), `counters` (bounded 256), `caps{load_session, mcp_http}`, `models`, `version` (cached for the run, not cached on error), `last_activity`, `blocked`, `stopping`, `tail` (2 KiB, redacted at push time).

Transport rules (copy of `codex.rs`, with these changes). Outbound frames carry `"jsonrpc":"2.0"`. An inbound message with `method` and `id` is an agent request: only `session/request_permission` is answered, anything else gets `-32601`. `method` without `id` is a notification. `id` without `method` is a response; an unknown id is dropped. Every `request()` times out at 30 s except `session/prompt`, which has none. A separate stderr task fills the ring so a full pipe never blocks the child. Spawn: `Command::new(bin).args(["acp","--disable-telemetry"]).env_clear().envs(antigravity_env(..)).current_dir(project)`, stdio piped, `process_group(0)`, `deprioritize`, pid written to `antigravity.pid`. Group kill: `proc::kill_group_with(pgid, 3 s)`, then `CliStopped { cli: "antigravity" }`.

`run_turn` order: validate cwd (absolute, UTF-8, no NUL, `is_dir`); `blocked`; version gate (once per run); `ensure_started` under `start_lock` (spawn, `initialize` within 30 s, check `protocolVersion == 1`, record `agentCapabilities.loadSession` and `mcpCapabilities.http`); session (stored id already in `loaded`: nothing; stored id not loaded and `load_session`: `session/load`, where `-32002` falls back to `session/new` plus a timeline notice and a new SessionStarted, and any other error fails the turn; no id: `session/new` plus SessionStarted; the first `session/new` of a run builds and writes the model cache, a failed write is logged and ignored); model check (AC 27, skipped for an empty list) and `session/set_model` when it differs; `session/set_mode` when it differs; TurnStarted; `session/prompt` with the system prompt prepended on a new session only; the reply's `stopReason` ends the turn (section 5).

## 4. Step 0: the table refactor (behaviour-free)

It replaces the CLI-name chains in `manager.rs`: `cli_of` (45), `cli_label` (54), `may_start` (63), `must_wait_for_opencode` (71, becomes `must_wait_for_stopping(next_cli, any_other_stopping)`), shutdown (386-392), `housekeeping` reap (396-398), `keep_warm` (430-480), pump dispatch (798-815), `slots` (830), `update_capacity` (851), `hand_machine_to` (932), `switch_cli` warm resets (957), `park_turn` (1469), cancel (1535-1546), `switch_provider` models (1766-1770) and the `abandon` calls (1797, 1820).

```rust
struct Cli {
    name: &'static str,                      // "claude" | "codex" | "opencode" | "antigravity"
    label: &'static str,
    handle: Option<Arc<dyn CliHandle>>,      // None only for Claude, whose pool keeps its own methods
    plain: bool,                             // no compact, no lead prompt, no limit wait (D4)
    max_active: fn(&Config) -> Mode, keep_warm: fn(&Config) -> bool, bin: fn(&Config) -> &str,
    start: Arc<dyn Fn(AgentSpec, String) + Send + Sync>,   // calls the typed run_turn; sends TurnFailed on Err
    interrupt: Arc<dyn Fn(String) + Send + Sync>,          // spawns the typed interrupt
    warm: Arc<dyn Fn() -> BoxFuture<Result<(), String>> + Send + Sync>,
    models: Arc<dyn Fn() -> Option<Value> + Send + Sync>,
    warm_at: Option<Instant>,
}
```

`Manager.clis: Vec<Cli>` in fixed order, Claude first. Claude keeps explicit code where its pool differs (`reap()` returns ready agents, `stop_sub_agents`, `prewarm`, `live_count`); everything else loops over rows with a handle. `cli_of(provider)` finds the row whose `name` equals the provider, default `claude`. The typed fields `pub codex`, `pub opencode` stay for `rpc.rs`; rows hold clones. The `keep_warm` guard "no other CLI process running" becomes `clis.iter().any(|c| c.name != me && c.handle.as_ref().is_some_and(|h| h.is_running()))`. `hand_machine_to(cli)` loops: `set_allowed(name == cli)` and `shutdown()` for every other row (Claude keeps `claude.shutdown()`). `must_wait_for_stopping` is true when a row other than the target is stopping.

Acceptance: `cargo test --bins` and `cargo test --test e2e` green in CI with no test edits except renaming `must_wait_for_opencode` and `cli_of_and_cli_label_are_three_way` (same assertions). `manager.rs` shrinks. The `proc.rs` move lands in step 0a; OpenCode tests pass from their new home.

## 5. Event mapping

ACP names below; every shape is unverified (section 12). A session update whose session id has no `session_agent` entry, or no open turn, is dropped (AC 38, D2).

| ACP | ProviderEvent or action |
|---|---|
| `agent_message_chunk` `content.text` | `Timeline{assistant_message, text}` (the manager merges chunks). Non-text content becomes `[image]`, no failure. |
| `agent_thought_chunk` | `Timeline{reasoning, text}` |
| `tool_call {toolCallId, title, kind, status, rawInput, locations}` | `Timeline{tool_call, callId, name: title, status: running, detail: tool_detail(kind, rawInput)}`. Also a best-effort secret check on `rawInput` and `locations`: on a match send `session/cancel`, then TurnFailed naming the path (covers tools `agy` runs without asking). |
| `tool_call_update {toolCallId, status, content, rawOutput}` | Same `callId`, `completed` or `failed`, output clipped by `tools::clip` (16 KiB). |
| `available_commands_update`, `plan`, `current_mode_update`, unknown | Ignored; debug log of the variant name only. |
| `session/request_permission {sessionId, toolCall, options}` | `permission_verdict`: `Reject` (guard, every mode) replies the deny option, tool row failed, no prompt. `Allow` (bypass, guard clean) replies the allow option. `Ask`: `ProviderEvent::Permission{request, reply}`, await the oneshot, reply `{outcome:{outcome:"selected",optionId}}`. Sender dropped (park, cancel, exit): reply `{outcome:{outcome:"cancelled"}}` if the process is alive. |
| prompt result `end_turn` | `TurnCompleted` (TurnStarted was sent once before the prompt) |
| `max_tokens` | Notice "output was cut off", then `TurnCompleted` |
| `cancelled` | `TurnCanceled{reason:"canceled"}` |
| `refusal` | `TurnFailed{"Antigravity refused the request"}` |
| prompt error | `TurnFailed{acp_error(e)}`; auth codes give `SIGN_IN` |
| usage (`result.usage` or `_meta.usage`, cumulative) | One `Spend{sample}` of `usage_delta` before the turn ends; absent: nothing (AC 49) |
| exit or stdout EOF | `on_exit`: fail pending requests, `TurnFailed{"Antigravity exited: <tail>"}` per open turn, drop `perms`, send `CliStopped` |

The request shown to the app for `Ask` has the shape `opencode_events::permission_request` builds (the engineer copies it). `session/set_mode` mapping: `default` to `default`, `acceptEdits` to `accept-edits`, `plan` to `plan`, `bypassPermissions` to `default` (auto-allow in the adapter). The manager's mode-switch table (line 84) gains `full-access` to `bypassPermissions`, `read-only` to `plan`, `auto` to `default` for `antigravity`; Claude ids pass through.

## 6. Data and API contracts

Outbound requests, ids increasing from 1:

| Method | Params |
|---|---|
| `initialize` | `{protocolVersion:1, clientCapabilities:{fs:{readTextFile:false,writeTextFile:false},terminal:false}, clientInfo:{name:"feiyi",version}}` |
| `session/new` | `{cwd, mcpServers}`, result `{sessionId, models or configOptions}` |
| `session/load` | `{sessionId, cwd, mcpServers}` |
| `session/set_model`, `session/set_mode` | `{sessionId, modelId}`, `{sessionId, modeId}` |
| `session/prompt` | `{sessionId, prompt:[{type:"text",text}]}` |
| `session/cancel` | notification `{sessionId}` |

The `mcpServers` entry is `{type:"http", name:"zilong-router", url, headers:[{name:"Authorization", value:"Bearer <key>"}]}`. It is sent only when `PASEO_ZILONG_MCP_URL` and a non-empty key are set and `caps.mcp_http` is true; otherwise `[]` and one log line. The frame is built in memory and goes straight to the stdin channel; the builder has no `Debug`. Logging policy: method name, id, size and error code only; never params, result bodies or raw bad lines (length only). `redact(text, secrets)` removes the `GEMINI_API_KEY` value, the zilong key and any `Bearer \S+`. It runs on every error string, on every tail line when pushed, and in `debug_status`.

`acp_error(e)` takes `error.message` only (never `error.data`), redacts, clips to 500 chars. Code `-32000` or a message containing `auth`, `login` or `sign in` gives `SIGN_IN`. Code `-32002` on load means a fresh session.

`SIGN_IN`: "Antigravity is not signed in. Run `agy login --no-browser` as the user that runs feiyi, or set GEMINI_API_KEY and modelProvider: gemini in ~/.gemini/antigravity-cli/settings.json. On a host with no keyring set AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 in feiyi's environment."

Files: `antigravity.pid` and `antigravity-models.json` in `PASEO_LITE_HOME`, written with `util::write_atomic`, mode 0600. The cache is a JSON array of `{provider:"antigravity", id, label, description, isDefault}`. Nothing under `~/.gemini/antigravity-cli` is touched (AC 18). Ledger rows: provider `antigravity`, the turn's model, cost 0.

## 7. Ordered steps and engineer briefs

Sizes: S under 150 changed lines, M 150-500, L 500-1200, XL over 1200, tests included. Order: 0a, 0b, then 1, 2 and 6a in parallel, then 3 with 5, then 4, then 6b, 7, 8.

**Step 0a (S): `proc.rs` move.** Goal: shared helpers. Files: `src/providers/proc.rs` (new), `opencode.rs`, `providers/mod.rs`. Do: move the helpers named in section 2; `sweep_stale` takes the pid path, matcher and label; move their tests. Accept: the diff is a pure move plus those parameters; OpenCode unit and e2e tests unchanged and green. Constraint: no behaviour change.

**Step 0b (L): manager table.** After 0a. Files: `src/manager.rs`; `cli_of` callers in `rpc.rs`, `schedules.rs`, `rpc_ext.rs` compile untouched. Do: section 4 with rows for claude, codex, opencode. Accept: section 4's list and acceptance. Constraint: `run_turn` stays typed (inside the `start` closure); no new crates, no `async_trait`; `cli_of` stays `pub(crate) fn(&str) -> &'static str`. Merge on its own before step 3.

**Step 1 (M): registration, config, guard.** After 0b. Files: `providers/mod.rs`, `config.rs`, `guard.rs`, `main.rs`, `usage.rs`. Do: modes, `is_supported`, five config fields, `SECRET_PATHS`, `path_candidates`. Accept: AC 1, 2, 5; guard tests of section 10 pass; existing hook tests unchanged. Constraint: `guard::denied` still works for hook events with no `cwd`.

**Step 2 (L): `antigravity_events.rs`.** Parallel with 1 and 6a. Pure functions listed in section 2, with the unit tests of section 10. Accept: every function tested; an xorshift property loop (copy the helper in `opencode_events.rs` tests) over `usage_delta` and `redact`. Constraint: no IO, no `Instant`, no `Config`.

**Step 3 (XL): the adapter.** After 1 and 2. Files: `antigravity.rs`, `mcp.rs` (`antigravity_env`). Do: sections 3, 5, 6. Accept: the section 10 e2e scenarios pass; unit tests for `should_reap`, the RSS rule, the version gate, cwd validation, the `is_agy_acp` matcher (argv has `acp` and a program named like the configured binary or `agy`). Constraints: never hold the state lock across `.await`; every spawned task checks `generation`; no `unwrap()` on JSON; `session/cancel` is a notification; never log params.

**Step 4 (M): manager and rpc wiring.** After 3. Files: `manager.rs` (row, mode map), `rpc.rs`, `rpc_ext.rs`, `schedules.rs`, `mcp_server.rs`. Accept: four provider entries; FIFO queue behaviour (AC 21, 22); `agent_processes` row (AC 54); `switch_provider` to and from antigravity keeps the mode. Constraint: one new row and no new chain branches; if one seems needed, extend the table.

**Step 5 (S): MCP and env.** Parallel with 3. `mcp.rs`: `antigravity_env`, `antigravity_mcp_servers`. Accept: AC 17, 50, 51, 52 unit tests.

**Step 6a (L): fake `agy` and red e2e tests.** Starts right after the plan. Section 10. Accept: compiles against the existing harness; each scenario has at least one test; tests fail until step 3 lands.

**Step 6b (S):** turn the tests green after steps 3 and 4; fix fake drift only.

**Step 7 (S): docs and unit file.** Section 8, `contrib/feiyi.service`, HELP text, README drift test.

**Step 8 (S): memory gate.** Add `docs/plans/antigravity-provider/release-gate.md` with the commands of section 9. The lead fills the measured numbers into the README before release. Accept: AC 55 text present with figures; empty means the release is held.

## 8. README changes (AC 56)

A provider-table row for Antigravity. The "One CLI at a time" row names the fourth CLI and says shutdown kills the `agy acp` group. The idle-cost sentence includes `agy acp` and its measured RSS. Four variables with defaults in the env table and `--help`. Sign-in steps, the keyring flag, `GEMINI_API_KEY` with `modelProvider: gemini`. The version floor 1.5.1 and the tested version. Bypass auto-allows requests after the secret guard; `agy` may run some tools without asking, so the guard is best effort there. What Antigravity lacks: compact, usage-limit wait, thinking picker, slash commands, images, debug MCP, models before the first chat. The D5 note on `PASEO_AGENT_MB`. The README drift test in `config.rs` gets the four names.

## 9. Memory plan and release gate

One process, idle kill at 120 s, keep-warm off, one slot. `reap()` kills on idle, or on RSS above `agent_mb` with no turn running (D5). `update_capacity` feeds the active row's `rss_mb()` into `peak_mb`. Gate (step 8), on a 1 GB VM with the daemon running: record the `agy acp` group RSS after `initialize`, after 1 turn, after 20 turns and after the idle kill; write them under the idle-cost sentence. Hold the release if RSS after 20 turns exceeds 600 MB.

## 10. Test plan (qa)

CI runs everything; qa reads results and runs nothing heavy locally.

### Unit (`cargo test --bins`)

- `antigravity_events`: `parse_version` and `version_ok` over `1.5.1`, `1.5.0`, `1.10.0`, `v1.5.1`, `agy version 1.5.1 (abc)`, `1.5`, garbage, empty (AC 8, 9). `permission_verdict` per mode and per secret spelling (absolute, `~/`, `$HOME`, relative with `..`, a symlink in a temp dir, the token directory). `pick_option` with missing kinds (D3). `usage_delta`: first, rising, equal, lower. `build_models` from `configOptions`, from `models.availableModels`, absent, malformed. `parse_cache` on corrupt bytes. `acp_error` ignores `data`. `redact` with the key once, twice, and a Bearer value. `parse_update` for every variant, missing fields, non-text content.
- `guard`: the token directory is a secret; `path_candidates` follows a symlink and `..`; `~/.gemini-notes` and a project file `antigravity-cli.md` are not secrets.
- `antigravity`: `should_reap` boundaries (idle 0, equal, busy), the RSS rule, `is_agy_acp`, cwd validation (relative, empty, NUL, non-UTF-8), ids increase, unknown response id dropped, `initialize` timeout via an injected `Duration`.
- `mod`, `config`, `manager`: `is_supported`, modes, defaults, `cli_of`, `must_wait_for_stopping`, the `clis` table has four unique names, mode map rows, `provider_entries` order `claude, codex, opencode, antigravity` with `unavailable` for a missing binary.
- `mcp`: `antigravity_env` allowlist, literal `AGY_CLI_DISABLE_AUTO_UPDATE=true`, passthrough only when set, `PASEO_*` and `ANTHROPIC_API_KEY` dropped; `mcpServers` shape, absent with no key or no capability.
- Step 0 regression: existing OpenCode, Codex and manager unit tests unchanged.

### Fake `agy` (mirrors `fake_opencode_server` in `tests/e2e.rs`)

`fake_agy` is an `#[ignore]` test function run through a launcher script exactly as `fake_opencode(dir, scenario, launcher)` does. Env: `FAKE_AGY_SCENARIO`, `FAKE_AGY_LOG` (argv, env key names and every request line), `FAKE_AGY_VERSION` (default `1.5.1`), `FAKE_AGY_STATE` (a file, for `exit_once`). It answers `--version` and reads JSON lines on stdin. Daemon env: `PASEO_ANTIGRAVITY_BIN` set to the launcher; small `_IDLE_SECS` where idle is tested.

| Scenario | The fake does | Tests assert |
|---|---|---|
| `text` | `initialize` ok (v1, `loadSession`, http MCP); `session/new` with a model option (`flash` current, `pro`); prompt streams `Hel`, `lo`, a thought, `tool_call` then `tool_call_update completed`, usage, `end_turn` | order of timeline items, text merged to `Hello`, one row per `callId`, TurnStarted once then TurnCompleted once, cache written, argv is `acp --disable-telemetry`, cwd is the project dir, no `--dangerously-skip-permissions`, env has `AGY_CLI_DISABLE_AUTO_UPDATE=true` and none of the daemon's secrets |
| `permission` | asks with `allow_once`, `allow_always`, `reject_once`; streams "allowed" or "denied" after the reply | Allow replies the `allow_once` id, Deny the `reject_once` id, the turn still ends, never `allow_always`; bypass replies with no prompt event |
| `permission_secret` | asks to read `../.gemini/antigravity-cli/token` (relative to cwd), a symlink to it, and `~/.gemini/antigravity-cli/x` | rejected with no prompt in default and bypass; tool row failed; one log line without file content |
| `cancel` | streams, waits for `session/cancel`, replies `cancelled` | only TurnCanceled; stop with no turn is a no-op (AC 37) |
| `hang` | never answers the prompt, ignores cancel | after cancel plus the shortened D8 wait the turn ends canceled, group killed, slot free, next turn works |
| `die` | writes a fake `GEMINI_API_KEY` value to stderr, exits 137 mid-prompt | TurnFailed "Antigravity exited" with a tail that omits the value; slot free; next turn starts a new process |
| `drop` | closes stdout, keeps running | treated as exit (D10), group killed |
| `load_gone` | `session/load` answers `-32002` (and, in a second run, another code) | notice, new session id stored, turn completes; other code fails the turn and starts no session (AC 32) |
| `auth_fail` | `session/new` answers `-32000` with `data` holding a token-looking string | `SIGN_IN` text, no `authenticate` in the log, `data` absent from error and log |
| `no_models` | no model option | empty list plus note; a turn runs with no `set_model` |
| `usage` | cumulative counters over 2 turns, then a lower counter after a reload; a run with no usage fields | ledger rows equal the diffs, never negative; no fields means no rows |
| `two_sessions` | two agents' updates interleaved plus an update for an unknown session | each routed to its agent, unknown ignored; with `MAX_ACTIVE=2` both run, with the default the second waits |
| `version_too_old` | `--version` prints `1.5.0` (also `1.10.0`) | refused naming both versions; `1.10.0` passes; `--version` ran once across two turns |
| `exit_once` | first process exits after `initialize`; second works | first turn fails, second starts a new process and resumes |
| `bad_lines` | non-JSON lines, a chunk with no `content`, a very long line | skipped, turn completes (AC 39) |
| `max_tokens_refusal` | `max_tokens`, then `refusal` | notice plus completed; TurnFailed and no TurnCompleted |
| `mcp` | records `session/new` params in the log; a run where `initialize` omits http MCP | header present in the frame, absent from argv, env, daemon log, `debug_status`; without the capability `mcpServers` is `[]` plus one log line |

### E2E tests (names follow the OpenCode ones)

`antigravity_is_listed_with_its_modes`, `_spawns_the_configured_binary`, `_missing_binary_fails_the_turn_and_others_still_work`, `_turn_streams_text_reasoning_tools_and_usage`, `_permission_allow_and_deny`, `_bypass_auto_allows_and_guard_still_rejects`, `_cancel`, `_hung_cancel_frees_the_slot`, `_exit_during_turn`, `_exit_once_recovers`, `_session_gone_starts_fresh`, `_auth_failure_message`, `_version_gate`, `_idle_child_is_stopped_and_idle_zero_keeps_it`, `_group_is_gone_before_the_next_cli_starts`, `_takes_its_turn_in_the_one_cli_queue` (all four CLIs, FIFO), `_rss_over_budget_restarts_between_turns` (the fake pads memory through an env knob), `_no_model_listing_spawn_while_other_cli_active`, `_leaves_the_gemini_dir_untouched` (mtimes), `_pid_file_sweep_kills_a_leftover_group`, `_env_has_no_daemon_secrets`, `_zilong_header_never_logged`, `_child_gets_agent_priority`, `_late_notifications_after_turn_end_are_ignored`.

Manual, release gate, real binary: one turn on `agy` >= 1.5.1; record every item of section 12 and the RSS of section 9.

## 11. Failure-mode table

| Step | What fails | Detection | Behaviour | Test |
|---|---|---|---|---|
| spawn | binary missing | `spawn` error | turn fails with name, install link, `PASEO_ANTIGRAVITY_BIN`; others unaffected | `_missing_binary...` |
| version | below 1.5.1; unparsable; `--version` hangs (10 s) | `version_ok`; timeout | refuse with both versions; log and continue; log and continue | `version_too_old` |
| initialize | no answer in 30 s; protocol not 1 | request timeout; field check | kill group, TurnFailed with redacted 2 KiB tail; next turn retries | unit, `exit_once` |
| auth | not signed in | `-32000` or auth text | `SIGN_IN`; no `authenticate` call | `auth_fail` |
| session/load | `-32002`; other error; `loadSession` false | code, caps | fresh session plus notice; fail the turn; fresh session plus notice | `load_gone` |
| model | id not in list | list check | fail before prompt naming the id; empty list skips the check | unit, `no_models` |
| prompt | child dies or stdout EOF | reader end | TurnFailed with tail, slot freed, perms cleared | `die`, `drop` |
| prompt | hang after cancel | D8 watchdog | end canceled, kill group | `hang` |
| permission | app never answers | cancel or park drops sender | reply `cancelled`; a later app reply is ignored | `cancel`, unit |
| permission | no allow option | `pick_option` is None | Deny sends `cancelled`; Allow fails the turn naming the options | unit |
| update | bad JSON, missing field | parse | skip, debug log of length | `bad_lines` |
| update | wrong session or ended turn | map lookup | drop | `two_sessions` |
| usage | fields missing or decreasing | `usage_delta` | no rows; new value | `usage` |
| mcp | no key; no http capability | cfg, caps | `mcpServers: []`, one log line | `mcp` |
| cache | write fails; corrupt file | io error; parse | log and ignore; rebuild | unit |
| reap | idle but a permission is pending | `perms` not empty | no kill | unit |
| memory | RSS unreadable (no procfs) | `None` | treat as 0, no RSS kill | unit |
| shutdown | group survives SIGTERM | `group_gone` after 3 s | SIGKILL, wait 2 s, then `CliStopped` | existing OpenCode test via `proc` |
| daemon crash | leftover `agy acp` | pid file plus cmdline match | kill group, never attach | `_pid_file_sweep...` |

## 12. Unverified (needs a real `agy` >= 1.5.1; each is a release-gate item)

1. Every ACP wire shape in sections 5 and 6: method names, `stopReason` strings, permission option kinds, `tool_call` fields, `initialize` keys.
2. Whether `session/load` replays history as updates (D2 assumes yes) and whether a missing session gives `-32002`.
3. System prompt delivery: AC 41 prepends text to the first prompt; `agy` may have a better channel.
4. More than one session per process, and whether two prompts can overlap.
5. Usage fields: names, location (`result`, `_meta`, an update), cumulative or per prompt.
6. Model list location: `configOptions` or `models.availableModels`.
7. HTTP MCP support, the `mcpServers` header field shape, and whether `session/load` takes `mcpServers`.
8. The token file path, and whether `/.gemini/antigravity-cli` covers the file-token store (it may sit under XDG).
9. `agy --version` output format; `AGY_CLI_DISABLE_AUTO_UPDATE` honoured.
10. Whether `agy` runs some tools in `default` mode with no permission request.
11. RSS at idle and its growth over 20 turns.
12. Whether `agy acp` forks helpers that leave its process group.

## 13. Pre-mortem

1. **Wire shapes differ from the notes.** The turn hangs or the timeline stays empty. Prevented by tolerant parsing with skip-and-log, the 30 s `initialize` watchdog, the cancel watchdog (D8), and the manual real-binary gate before release.
2. **OOM on the 1 GB box.** Prevented by one slot, the 120 s idle kill, the RSS restart, the 600 MB hold in the release gate, `deprioritize` (OOM score), and the queue never letting two CLIs hold a process.
3. **Step 0 regresses Claude, Codex or OpenCode.** Prevented by merging step 0 green on its own before step 3 starts, no test edits beyond two renames, fixed row order, and the existing group-gone and queue e2e tests.
4. **Secret leak**: token directory read through a relative path or symlink, or a key in a log. Prevented by `path_candidates`, the guard in every mode, `redact` at push time, no-params logging, and e2e tests that grep the daemon log and `debug_status` for fake secrets.
5. **A leftover `agy` after daemon death, or helpers that survive the group kill.** Prevented by the pid-file sweep with a cmdline check, SIGKILL escalation, `is_stopping` blocking the next CLI, and a release-gate check that no `agy` descendant outlives the group.

## 14. Invariants (qa property tests)

1. At most one CLI row has `is_running()` at any time; while one row `is_stopping()` no other row starts.
2. `usage_delta` is never negative, and when counters only rise the deltas sum to the last counter.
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
13. `shutdown()` twice equals once; `reap()` never kills while `turns` or `perms` is non-empty.

## 15. Edge-case checklist (feiyi-edge-cases)

- Inputs: handled. Empty prompt follows the manager. A cwd with spaces, `#` or non-ASCII goes as JSON and the `text` e2e checks the path round-trips. Relative, empty, NUL or non-UTF-8 cwd fails the turn with no request (unit). A long prompt is one JSON line; a very long inbound line is `bad_lines`. Duplicate chunks: ACP order trusted. Truncated or malformed frames and missing fields: `bad_lines`, `parse_update` tests.
- State: handled. First run with no cache: `no_models`. A corrupt cache is rebuilt. Daemon crash mid-turn: pid sweep, stored session id survives, next turn `session/load`. Failure after `session/new`: the id is stored, the next turn loads it. Retry is not idempotent: a prompt that failed after delivery may double-send on retry (open risk 4).
- Time and concurrency: handled. Two agents on one process (`two_sessions`), default one slot queues the second. Timeouts: 30 s on every request but `session/prompt`, 10 s on `--version`, D8 after cancel. Late updates dropped, unknown response ids dropped. Only `Instant` is used, so clock changes do not matter. Starts serialise on `start_lock`.
- Resources: handled. One child, three tasks, a 2 KiB tail, bounded session, counter and permission maps (256, 256, 64), tool output clipped at 16 KiB, no per-chunk logging. A failed cache write is ignored. Memory: section 9.
- Permissions and trust: handled. stdio only, no port. Allowlisted env. Guard in every mode with canonical paths and the token directory. The agent directory comes from the stored record. No `always` replies. Secrets are redacted in errors, tail, logs and status.
- UI: handled by existing states: the empty-model note, the normal cold-start state, the failure messages above. No new screen, so empty, loading and disabled states are N/A beyond those. The engineer reports any hard-coded provider list in the app (the spec asks).

## 16. Rollout and rollback

Step 0 merges alone first, so a regression is attributable. The provider needs no flag: without `agy` on PATH it lists as unavailable and nothing starts. Order: step 0, then the feature, then the lead runs the memory gate and one real-binary turn, then the README figures land. Rollback: revert the feature commit; the table refactor stays. Leftovers (`antigravity.pid`, `antigravity-models.json`) are harmless. Agents stored with provider `antigravity` fail with "not supported" after a rollback; the app's provider switch moves them. Post-deploy smoke test: the provider list shows Antigravity; one prompt completes; stop works; `agent_processes` shows the pid; the idle kill fires after 120 s; `ps` shows no `agy` after a switch to Claude. Per the deploy gate, qa or a reviewer passes before deploy.

## 17. Assessments handed over

No sub-agent tool existed in this session, so the engineering manager wrote both assessments from the code, read-only with light commands. A second review by devops and security before the step 3 merge would be cheap.

### Devops assessment

- CI: no workflow change. Unit tests run in `cargo test --bins`, e2e in `cargo test --test e2e`. The fake `agy` is a test-binary subprocess like the OpenCode fake, so CI needs no `agy` install and no network. Required change folded into step 6a: about 24 new e2e tests, each under 10 s (D11 shortens the abort wait), so the run time stays flat. The real-binary test is `#[ignore]` and stays out of CI.
- Build: no new crates, so `Cargo.lock` is unchanged and the gnu x86_64, gnu aarch64 and macOS jobs are unaffected; a musl build is unaffected (no new C or TLS code). `proc.rs` reads procfs and already degrades to "unknown" on macOS (failure table, memory row).
- systemd: `contrib/feiyi.service` gets a commented `Environment=PASEO_ANTIGRAVITY_BIN=%h/.local/bin/agy` and a PATH reminder (a user unit's PATH is short). Finding to verify in step 7: the unit says `MemoryHigh=64M` and "agent children are not limited here", but children of a service share its cgroup, so the limit may throttle `agy`. Step 7 checks this and corrects the comment or moves agents out of the limit; no code change.
- Memory gate: a manual procedure on a real 1 GB VM (section 9, step 8), because CI runners cannot show 1 GB behaviour. Docker users get a `--pids-limit` note beside the OpenCode one (a Go binary with many threads); `agent_processes` shows threads.
- Sign-in under systemd: the unit's `HOME` must be the account that ran `agy login`; on a keyring-less host set `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` in the unit.
- Updates: `AGY_CLI_DISABLE_AUTO_UPDATE=true` is forced; the operator upgrades `agy`. The version gate catches too-old builds, not too-new ones that change ACP.

### Security assessment

Threat model: the daemon runs `agy acp` as its own user over stdio. Model-driven tool calls are the hostile input; the token store, `GEMINI_API_KEY` and the zilong key are the assets.

| # | Finding | Required change (folded in) |
|---|---|---|
| S1 | No listening port and no password, a smaller surface than OpenCode. A same-user process can still read the child's environment through procfs, which holds `GEMINI_API_KEY` when passed. | Accepted; README line. Passthrough only when set. |
| S2 | The token directory and the file-token fallback are readable by any tool call. A substring guard misses `..`, symlinks and `$HOME`. | `SECRET_PATHS` entry; `path_candidates` with lexical and `canonicalize` forms (step 1). Shared with the Claude hook and OpenCode (F2). |
| S3 | Bypass auto-allows, so a missed guard match passes. `agy` may run some tools without a request. | Guard before auto-allow in every mode; the `tool_call` update check cancels the turn; README states the limit; never an `always` reply. |
| S4 | JSON-RPC `error.data` and stderr can hold tokens or request echoes. | `acp_error` uses `message` only, redacts, clips; `redact` when a tail line is pushed; the `die` and `auth_fail` scenarios inject fake secrets. |
| S5 | The zilong key travels in a JSON frame; one logging slip leaks it. | No params logging; the builder has no `Debug`; the `mcp` test greps log and status; MCP skipped when the key is empty. Key stays out of argv and env. |
| S6 | A hostile child can flood logs or memory. | Bounded maps, 16 KiB tool clip, 2 KiB tail, bad lines logged by length only. |
| S7 | A reused pid in the pid file. | Cmdline matcher (`acp` plus the program name) before `killpg`, as in OpenCode. |
| S8 | The agent cwd is a symlink to a sensitive directory. | cwd must be an absolute directory; the stored-record rule matches the other CLIs. |
| S9 | `agy` extensions or hooks in a project run code. | Non-goal; README says `agy` trusts project config like the other CLIs. |
| S10 | Passing `AGY_ADC_AUTH` and `GEMINI_API_KEY` widens what the child sees. | Only when set by the operator; never logged; named in the README. |

## 18. Report-back items

The lead confirms: D7 (key source), D5 (restart at `PASEO_AGENT_MB`), that L1 and L4 supersede AC 10 (neutral dir), 29 and 46, and D11's test-only knob. A real `agy` is needed to close section 12.
