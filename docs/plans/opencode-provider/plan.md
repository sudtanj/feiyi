# OpenCode provider: engineering plan

Spec: `docs/plans/opencode-provider/spec.md` (authoritative for scope and acceptance criteria, cited below as AC n). Line numbers are for HEAD `2deebc2` and were checked with grep and the `outline` tool. Nobody runs `cargo build` or `cargo test` on the planning VM or the engineer VM. Every test runs in CI (`cargo test --bins`, `cargo test --test e2e -- --test-threads=4`, both already in `.github/workflows/build.yml`).

## 1. Architecture decision

OpenCode becomes the third agent CLI. One `opencode serve` child on 127.0.0.1 serves every OpenCode agent in every project. The daemon talks to it over plain HTTP/1.1 and one SSE stream. The adapter mirrors `src/providers/codex.rs` in shape: shared state behind a `Mutex`, a generation counter, `ensure_started`, `on_exit`, `reap`, `warm_up`, `abandon`, `interrupt`, `list_models` cached on disk, `debug_status`, `shutdown`, `set_allowed`. It reports through the same `ProviderEvent` channel, so the manager stays the single owner of agent state. One variant is new: `ProviderEvent::CliStopped { cli }`, sent when an OpenCode process group is confirmed gone, so the manager re-runs `pump()` without waiting for the 2 s tick (AC 16).

HTTP client (lead decision 1): `Cargo.toml` has no HTTP client and the plan adds none, and does not hand-roll a parallel one. `src/push.rs` already holds an HTTP/1.1 request path (`request_via`, `parse_response`, `dechunk`, tests at `push.rs:244-289`) that is TLS-only and lenient. The plan moves the response parsing into a small shared `src/http1.rs`, hardens it, and has both `push.rs` and the OpenCode adapter use it. Only the SSE reader is new code: a byte-limited incremental reader over `tokio::net::TcpStream` in `opencode_http.rs`.

### Lead decisions applied (final, not reopened)

| # | Decision |
|---|---|
| L1 | Shared `src/http1.rs`: `parse_response`, `dechunk`, `split_head`, `build_request`, `exchange` over any `AsyncRead + AsyncWrite` stream. `push.rs` keeps its public functions and its tests unchanged; its TLS `request_via` calls `http1::exchange`. Hardening listed in section 3.1. |
| L2 | The built-in `feiyi` debug MCP server is not passed to OpenCode. AC 44 is dropped for OpenCode. `zilong-router` is passed, with its key referenced as `{file:/abs/path}` pointing at a 0600 file under `PASEO_LITE_HOME`. Nothing secret appears in `OPENCODE_CONFIG_CONTENT` or in the child's variables. `{file:}` support is unverified; if the real binary does not support it, zilong is not injected for OpenCode and the daemon logs one line saying so. The key never goes in a variable. |
| L3 | `OPENCODE_CONFIG_CONTENT` always carries a `permission` block: `bash`, `edit`, `write`, `webfetch` set to `ask` for the build agent, and the plan agent read-only. Bypass answers `once` only for a session with a live bypass turn and never auto-allows `external_directory` or `doom_loop` (those are rejected). Every `permission.asked`, bypass included, is checked with the `guard.rs` matchers (`names_secret_path`, `reads_secret_env`) against its patterns and command; a match is rejected. OpenCode's `auth.json` path joins `SECRET_PATHS`. AC 45 relaxes to "no MCP entries when no MCP is configured" because the config content is always present. A guard plugin for OpenCode is deferred (non-goal), with the string-matching caveat in the README. |
| L4 | The child's variables are an allowlist: `PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`, `SHELL`, proxy and CA variables (`HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, lower-case forms, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `NODE_EXTRA_CA_CERTS`, `CURL_CA_BUNDLE`), `GH_TOKEN`; plus `OPENCODE_SERVER_PASSWORD`, `OPENCODE_CONFIG_CONTENT`, `OPENCODE_DISABLE_AUTOUPDATE=1`. Provider keys such as `ANTHROPIC_API_KEY` are not passed; the user logs in with `opencode auth login`. The README says plainly that the password protects against other local users and browsers, not against the agent's own shells, and names bwrap or a separate uid as the upgrade path. |
| L5 | The child runs in its own process group (`process_group(0)`). Kill is `libc::killpg` SIGTERM, wait up to 3 s, then SIGKILL on the group, and again after `child.wait()` returns, in `reap`, `abandon` release, `hand_machine_to` and `shutdown`. `PR_SET_PDEATHSIG` is a secondary measure: new code, set in a `pre_exec` from the runtime thread (the runtime is current-thread, `main.rs:125`). A pid file under the state dir backs a startup sweep: if `/proc/<pid>/cmdline` is `opencode serve`, the group is killed; the daemon never attaches. AC 16 now reads "old process group gone within 2 s", and the next CLI does not start until `CliStopped` arrives. |
| L6 | Port: the plan prefers `--port 0` and a bound port parsed from the ready line, but both are unverified (section 12), so the plan uses the free-port pick with 3 attempts in total (D7 confirmed). Switching to `--port 0` is a one-function change once a real install confirms the ready line. The password is never sent before the child printed the ready line and is still alive. Every address is the literal `127.0.0.1`. |
| L7 | Paths and ids: `encode_segment` encodes `/` and rejects `.`, `..` and empty. Session ids and permission request ids must match `^[A-Za-z0-9_-]{1,64}$` (hand-written check, no regex crate). `cwd` must be absolute, free of NUL, and is canonicalised. On resume the session's `directory` is compared with the agent's `cwd` and a mismatch fails the turn. SSE events are routed only for sessions in `session_agent`, and the envelope `directory` is cross-checked; unknown sessions are ignored (no prompt, no auto-allow, no usage). A reply id must belong to the agent that raised it. The neutral cwd is an empty 0700 directory outside the state dir. The e2e adds a `%`-containing cwd; if double decoding is real, such directories are refused. |
| L8 | Redaction: the password and any bearer value are stripped from every error string, log line, stderr tail, `debug_status` and `daemon_status`. `/config` bodies are never logged. |
| L9 | Capacity and monitoring: the OpenCode server's RSS plus its descendants feeds capacity `observe()`; `add_proc_info` gets an `opencode` branch; `debug_status` gains the fields in section 3.3; `daemon_status` warns when `lastEventSecs` exceeds `PASEO_STALL_SECS`; README gets pids-limit, systemd and Docker notes; the Usage card says "no cost reported" when OpenCode sent no cost. Release gate: measure `opencode serve` RSS, pids and threads on a 1 GB box before release. No `build.yml` change. |
| L10 | Critic fixes: `empty` and `fallback` fake scenarios; more unverified items; D4 stays with its note text tested; `"auth login"` is not added to `retryable_error` (the message already contains `not connected`); `forget` and the `Tracker` map bounds are specified; `slots("opencode")` on `auto` under-allows and is left as is; the permission request shape cites `codex_events.rs:186` and `:234`. |

### Planner decisions where the spec is silent

| # | Decision | Why |
|---|---|---|
| D2 | New files: `src/http1.rs`, `src/providers/opencode_http.rs` (SSE reader, encoders, id checks), `src/providers/opencode_events.rs`, `src/providers/opencode.rs`. | Lead named two; the shared HTTP piece and the transport helpers need homes that are testable alone. |
| D3 | Subscribe to `GET /global/event` first, fall back to `GET /event` on 404. The reader accepts the plain event and the envelope `{directory, payload}`. | OpenCode keeps one instance per directory, so `/event` may carry only one directory's events. Unverified; first item in section 12. |
| D4 | Model listing starts the OpenCode server only while `active_cli == Some("opencode")`. Otherwise it serves the cache, or an empty list with the note "Start an OpenCode chat to load models" (tested). | `codex_may_start` allows a start with no active CLI; two such CLIs on a first snapshot would both start. Cost: the picker is empty until the first OpenCode turn when no cache exists. |
| D5 | Modes are static; `GET /agent` is not called. | AC 2 is a pure function. |
| D6 | `PASEO_OPENCODE_IDLE_SECS=0` means never reap. | AC 14 boundary. |
| D7 | At most 3 spawn attempts in total for a daemon-chosen port; a fixed `PASEO_OPENCODE_PORT` gets one. | AC 10 reading. |
| D9 | Reasoning tokens add to `output` in the ledger. | `Counters` has no reasoning field. |
| D10 | Permission reply route `POST /permission/{id}/reply` with `{"reply":"once"\|"reject"}`; on 404 one retry on the legacy `POST /session/{sid}/permissions/{pid}` with `{"response":...}`. Never `always`. | `always` would persist a rule in OpenCode's state. |
| D11 | A missing binary lists as an unavailable provider. | `provider_entries` already does this for Claude and Codex. |
| D12 | Bypass mode id is `bypassPermissions`; the engineer checks the app's danger styling and reports. | Spec default. |
| D13 | The company lead prompt is not added for OpenCode. | Roles are a non-goal. |
| D14 | `list_commands` returns `[]` for OpenCode; a typed `/compact` goes through as text. | Slash commands are a non-goal. |
| D15 | Random per-launch `OPENCODE_SERVER_PASSWORD`, sent as HTTP Basic `opencode:<password>` only after the ready line. | A version that ignores it ignores the header. |
| D16 | No `Usage` events and no context window for OpenCode, so the context meter stays empty and `needs_compaction` is never true. | No auto-compact. |
| D17 | The neutral cwd is `<runtime dir>/feiyi-opencode-<uid>` created 0700 and empty. The runtime dir is `$XDG_RUNTIME_DIR` when set, else `std::env::temp_dir()`. It is never under `PASEO_LITE_HOME`. | The state dir holds secrets; OpenCode must not treat it as a project. |

### Alternatives rejected

1. `reqwest` or `hyper`: weight for a loopback need, and lead decision 1.
2. A parallel hand-rolled client next to `push.rs`: two parsers to harden. One shared `http1.rs` instead.
3. A shared provider trait or a refactor of `codex.rs`: large diff, risk to the working path.
4. `enum Cli` replacing `&'static str`: about 25 touch points in `schedules.rs`, `rpc_ext.rs`, `mcp_server.rs`. A `match` over the string plus helpers keeps the diff small.
5. One server per agent or per project: breaks the one-process memory goal.
6. Attaching to a running OpenCode: the spec forbids it.
7. Writing MCP entries into the user's `opencode.json`: forbidden by AC 46.
8. A separate `tests/opencode.rs`: the harness is private to `tests/e2e.rs` and CI runs only `--test e2e`.
9. A fake OpenCode inside the test process: the daemon picks the port and spawns a process anyway (section 8).
10. A guard plugin for OpenCode: deferred.
## 2. File-by-file changes

### New files

| File | Content |
|---|---|
| `src/http1.rs` | Shared HTTP/1.1 pieces used by `push.rs` and the OpenCode adapter: `split_head`, `parse_response` (hardened), `dechunk` (hardened), `build_request`, `exchange`. Pure except `exchange`. |
| `src/providers/opencode_http.rs` | `Client` (loopback, plain HTTP, non-streaming calls through `http1::exchange`), `SseReader` (new, byte-limited, incremental), `encode_segment`, `percent_encode`, `valid_id`, `basic_auth`. |
| `src/providers/opencode_events.rs` | Pure event mapping: `Tracker` per turn, `Step`, model list builder, model id splitter, delivery check, cache parser. No I/O, no channels. |
| `src/providers/opencode.rs` | The adapter: process group lifecycle, SSE task, turns, permissions, abort, models, status, pid file sweep. |

### Changed files

| File:line | Change |
|---|---|
| `Cargo.toml:5` | Description string. No dependency change. |
| `src/main.rs:47, 62-65` | `mod http1;`; HELP title names OpenCode; two new variable lines. |
| `src/config.rs:32, 57, 185-194` | Five fields: `opencode_bin`, `opencode_idle`, `opencode_max_active`, `opencode_keep_warm`, `opencode_port: Option<u16>`, with a pure `parse_port`. |
| `src/push.rs:160-211` | `request_via` calls `http1::exchange` and `http1::parse_response` in `Truncation::KeepWhole` mode and keeps its signature and semantics: a missing TLS close_notify is tolerated, and a read that fails after data arrived returns the bytes read so far; the cap truncates instead of erroring. `parse_response(&[u8]) -> Result<(u16, String), String>` and `dechunk(&str) -> String` stay as thin wrappers with their old signatures, so the callers at `usage.rs:233`, `backup.rs:445` and `graph/hook.rs:134` and the tests at `:244-289` (including `a_response_cut_off_mid_chunk_keeps_only_whole_chunks`) are untouched. Only `Truncation::Error`, used by OpenCode, fails on a cut-off stream. |
| `src/usage.rs:233`, `src/backup.rs:445`, `src/graph/hook.rs:134` | No edit; listed because they call `push::get`, `push::request` or `parse_response` and must keep compiling and behaving the same. |
| `src/guard.rs:25` | `SECRET_PATHS` gains OpenCode's `auth.json`: `/.local/share/opencode/auth.json` and `/opencode/auth.json` (covers `XDG_DATA_HOME`). Add a test beside the existing guard tests. |
| `src/providers/mod.rs:4-7` | `pub mod opencode; pub mod opencode_events; pub mod opencode_http;` |
| `src/providers/mod.rs:29-51` | New variant `CliStopped { cli: &'static str }`. |
| `src/providers/mod.rs:62-77, 139-141` | `opencode_modes()`, `default_mode`, three-arm `modes_for`, `is_supported`. |
| `src/providers/mod.rs:250-262` | Tests (AC 1, AC 2). |
| `src/usage.rs:25-37, 65, 92, 111` | `Counters.unpriced: u64` (`#[serde(default)]`): tokens booked with no reported cost. Summed in `add`. The three struct literals that build `Counters` without `..Default::default()` gain the field: `since` (`:65`, set to 0), `claude_sample` (`:92`) and `codex_sample` (`:111`), plus every `Counters { .. }` literal in the usage tests. |
| `src/usage.rs:78-82` | `Sample::Step { model: String, counters: Counters }` with `unpriced` set when the part carried no `cost`. |
| `src/usage.rs:290-312` | `Ledger::record` branch for `Sample::Step`: book as is, no LiteLLM pricing, leave `key` and `cursor` alone. |
| `src/usage.rs:~440` (`model_reports`) | When a model's `unpriced > 0` and its cost is 0, add a detail row `Cost: no cost reported`. The numeric balances stay. |
| `src/mcp.rs:1-15`, after `:264` | `opencode_config(cfg) -> Option<String>` (always `Some` now), `opencode_config_for`, `opencode_env(vars) -> Vec<(String,String)>` (allowlist), `write_opencode_key_file(cfg) -> io::Result<Option<PathBuf>>` (0600 file under `cfg.home`). |
| `src/capacity.rs:238` | No change to `observe`; the manager passes a larger `peak_mb` (see `manager.rs` row for `update_capacity`). |
| `src/manager.rs` | Section 4.1. |
| `src/rpc.rs`, `src/rpc_ext.rs`, `src/schedules.rs` | Section 4.2. |
| `src/mcp_server.rs:31, 149, 372, 424, 496, 590-650` | Section 4.2: `INSTRUCTIONS` text, tool description, `add_proc_info` branch, debug fields. Tool names unchanged. |
| `contrib/feiyi.service` | A commented `Environment=PATH=...` and `Environment=PASEO_OPENCODE_BIN=/abs/path/opencode` example with a note that systemd user units have a short `PATH`. |
| `tests/e2e.rs:164-211` and a new section | Default env `PASEO_OPENCODE_BIN=/nonexistent/opencode`; daemon stderr to `dir/daemon.log`; fake OpenCode and tests. |
| `README.md` | Section 9. |

No change needed (checked): `src/limits.rs` (`custom_endpoint` returns `true` for unknown providers, so `windows("opencode")` is empty), `src/daemon_config.rs` (`enabled`, `additionalModels` are keyed by provider id; the user-server flags stay claude and codex), `src/store.rs`, `src/company.rs`, `.github/workflows/build.yml`.
## 3. Module interfaces

### 3.1 `src/http1.rs` (shared) and `opencode_http.rs`

```rust
// http1.rs
pub enum Truncation { KeepWhole, Error }              // push.rs keeps whole chunks; OpenCode errors
pub struct Head { pub status: u16, pub headers: Vec<(String, String)>, pub body_start: usize }
pub fn split_head(raw: &[u8]) -> Result<Head, String>;
pub fn parse_response(raw: &[u8], max_body: u64, t: Truncation) -> Result<(u16, Vec<u8>), String>;
pub fn dechunk(body: &[u8], max_body: u64, t: Truncation) -> Result<Vec<u8>, String>;
pub fn build_request(method: &str, path: &str, host: &str, headers: &[(&str, &str)], body: Option<&[u8]>) -> Result<Vec<u8>, String>;
pub async fn exchange<S: AsyncRead + AsyncWrite + Unpin>(s: &mut S, request: &[u8], max: u64, timeout: Duration) -> Result<Vec<u8>, String>;  // write, flush, read to EOF with the cap enforced while reading
```

Hardening, all in `http1.rs` and all unit tested (lead decision 1 and security item 7):
- Head cap 64 KiB; no end of head inside the cap is an error.
- The status line must be `HTTP/1.x NNN` with a three-digit code.
- A header block containing a bare LF (not preceded by CR) or a NUL byte is rejected.
- `Content-Length` together with `Transfer-Encoding`, or two `Content-Length` headers, is rejected. A non-numeric `Content-Length` is rejected.
- A chunk size is hex, parsed as `u64` with checked arithmetic, at most 16 hex digits and never larger than the remaining body cap. Chunk extensions after `;` are skipped. A chunk not followed by CRLF is an error.
- The body cap is enforced while reading (`exchange` stops at `max + head cap` bytes and errors), not after.
- Text is decoded lossily (`String::from_utf8_lossy`) at the edge only.
- `build_request` writes the request line from fixed text plus values the caller already encoded; it rejects `\r`, `\n` and NUL in the method, path, and every header name and value, and writes `Host: 127.0.0.1:<port>` from the caller. The `Authorization` value is rejected on the same rule.

```rust
// opencode_http.rs
pub struct Client { /* 127.0.0.1:port, Authorization value */ }
impl Client {
    pub fn new(port: u16, password: &str) -> Result<Client, String>;      // password rejected if it holds \r \n NUL
    /// Whole call (connect, write, read) bounded by `timeout`; body cap 16 MiB. `dir` goes in the
    /// `directory` query and the `x-opencode-directory` header, percent-encoded.
    pub async fn request(&self, method: &str, path: &str, dir: Option<&str>, body: Option<&Value>, timeout: Duration) -> Result<(u16, Vec<u8>), String>;
    /// Non-2xx becomes `Err("HTTP {status}: {body, clipped, redacted}")`; empty body is `Value::Null`.
    pub async fn json(&self, method: &str, path: &str, dir: Option<&str>, body: Option<&Value>, timeout: Duration) -> Result<Value, String>;
    pub async fn open_events(&self, path: &str, dir: Option<&str>) -> Result<SseReader, String>;   // headers within 30 s; 404 is Err("HTTP 404")
}

/// New code. Reads a chunked or plain `text/event-stream` body from a `TcpStream`.
pub struct SseReader { /* stream, optional incremental ChunkReader, line buffer */ }
impl SseReader {
    /// The next event's joined `data:` lines, or `Ok(None)` on EOF.
    pub async fn next_event(&mut self) -> Result<Option<String>, String>;
}
```

`SseReader` rules: a byte-limited line reader; an event is capped at 1 MiB while it is being buffered (an over-long event is dropped, logged at debug, and reading continues after the next blank line); a line ending is CR, LF or CRLF; a leading BOM is ignored; invalid UTF-8 is replaced lossily; `data:` lines join with `\n`; `:` comments, `event:`, `id:` and `retry:` are ignored. The chunk layer is an incremental decoder with the same hex and cap rules as `dechunk`, because the stream has no end to decode.

```rust
pub fn percent_encode(s: &str) -> String;       // keeps A-Za-z0-9 - _ . ~ and '/'; encodes every other UTF-8 byte
pub fn encode_segment(s: &str) -> Result<String, String>;   // encodes '/' too; rejects "", ".", ".."
pub fn target(path: &str, dir: Option<&str>) -> String;     // appends ?directory= or &directory=
pub fn valid_id(s: &str) -> bool;               // ^[A-Za-z0-9_-]{1,64}$ without the regex crate
pub fn valid_cwd(s: &str) -> Result<std::path::PathBuf, String>;   // absolute, no NUL, canonicalised
pub fn basic_auth(password: &str) -> String;
```

Every path built from a stored or server-supplied id goes through `valid_id` first and `encode_segment` second.

### 3.2 `opencode_events.rs`

```rust
pub enum Step {
    Busy,                              // adapter emits TurnStarted once
    Timeline(Value),
    Spend(crate::usage::Sample),       // Sample::Step, deduplicated by part id
    Permission(Ask),                   // prompt the user
    Reply { request_id: String, reply: &'static str },   // adapter posts once or reject at once, no prompt
    Idle,
    Failed(String),
    Aborted,
}
pub struct Ask { pub request_id: String, pub request: Value }

pub struct Tracker { /* session, started_at_ms, fallback model, bypass, roles, part progress, steps seen, tool status, stash */ }
impl Tracker {
    pub fn new(session_id: &str, started_at_ms: u64, fallback_model: &str, bypass: bool) -> Tracker;
    pub fn apply(&mut self, event: &Value) -> Vec<Step>;          // other sessions give nothing
    pub fn apply_messages(&mut self, messages: &Value) -> Vec<Step>;   // reconcile after a stream gap
    pub fn close_open_tools(&mut self) -> Vec<Value>;
    pub fn busy_seen(&self) -> bool;
}
pub fn unwrap_event(v: &Value) -> (&Value, Option<&str>);    // event and the envelope directory, if any
pub fn session_of(event: &Value) -> Option<&str>;
pub fn is_connected(event: &Value) -> bool;
pub fn split_model(id: &str) -> Result<(String, String), String>;
pub fn build_models(providers: &Value, config: &Value) -> Value;
pub fn parse_cache(bytes: &[u8]) -> Option<Value>;
pub fn delivered(messages: &Value, text: &str, sent_at_ms: u64) -> bool;
pub fn tool_detail(tool: &str, input: &Value, output: Option<&str>) -> Value;
pub fn permission_verdict(permission: &str, patterns: &[String], command: Option<&str>, bypass: bool, state_dir: &str) -> Verdict;   // Ask | Allow | Reject(reason)
```

`Tracker` bounds, per turn: part progress at most 512 entries, tool status 256, steps seen 256, stash 64 messages with 32 parts each; past a bound the oldest entry is dropped and logged once at debug. All maps die with the turn. Delta text: the new suffix is taken with `text.get(emitted..)` after `text.starts_with(&previous)`; model text is never sliced by byte index. If the new text does not start with the previous text (the model rewrote it) or `get` returns `None` (not a char boundary), the part resets and emits nothing for that update. Tests use CJK, emoji and mutated text.

`permission_verdict` is where lead decision 3 lives: `external_directory` and `doom_loop` give `Reject` even in bypass; any pattern or command that matches `guard::names_secret_path` or `guard::reads_secret_env` gives `Reject` even in bypass (these two functions become `pub(crate)`); bypass otherwise gives `Allow` (reply `once`); other modes give `Ask`.

### 3.3 `opencode.rs`

```rust
#[derive(Clone)] pub struct OpenCode { inner: Arc<Inner> }
impl OpenCode {
    pub fn new(cfg: Config, events: EventTx) -> OpenCode;          // loads the disk cache; sweeps a stale pid file
    pub fn is_running(&self) -> bool;                              // true while stopping, until the group is confirmed gone
    pub fn is_stopping(&self) -> bool;                              // SIGTERM sent, group not yet confirmed gone
    pub async fn run_turn(&self, spec: AgentSpec, text: String) -> Result<(), String>;
    pub async fn interrupt(&self, agent_id: &str);
    pub fn abandon(&self, agent_id: &str);                          // retry parking, release_runtime, provider switch
    pub fn forget(&self, agent_id: &str);                           // removes routing, turn, pending permissions; called by abandon and when a turn ends
    pub async fn list_models(&self) -> Result<Value, String>;
    pub fn cached_models(&self) -> Option<Value>;
    pub fn clear_models(&self);
    pub async fn warm_up(&self) -> Result<(), String>;
    pub fn reap(&self);
    pub fn debug_status(&self) -> Value;
    pub fn rss_mb(&self) -> u64;                                    // server plus descendants, for capacity observe()
    pub fn shutdown(&self);
    pub fn set_allowed(&self, allowed: bool);
}

// Pure helpers, unit tested:
fn pick_port(fixed: Option<u16>) -> Result<u16, String>;
fn is_port_in_use(stderr: &str) -> bool;
fn is_ready_line(line: &str) -> bool;
async fn wait_ready(rx: oneshot::Receiver<()>, limit: Duration) -> Result<(), ReadyError>;
fn push_tail(tail: &mut String, line: &str);                        // 2 KiB ring, char boundary
fn redact(text: &str, secrets: &[&str]) -> String;                  // password, bearer values
fn missing_binary_message(bin: &str) -> String;
fn backoff(attempt: u32) -> Duration;
fn should_reap(keep_warm: bool, idle: Duration, since_activity: Duration, busy: bool) -> bool;
fn kill_group(pgid: i32) -> impl Future<Output = ()>;               // SIGTERM, up to 3 s, SIGKILL
fn is_opencode_serve(cmdline: &[u8]) -> bool;                       // for the startup sweep
fn prompt_body(...) -> Value;
```

State (`State`): `proc: Option<Proc{client, pgid, pid, port, generation, started_at, kill}>`, `generation`, `stream: {connected, last_event, reconnects, path}`, `session_agent`, `turns: HashMap<agent, Turn>`, `known_sessions`, `models` (+ fetched-at), `last_activity`, `blocked`, `stderr_tail`, `abort_retry`, `restarts`, `port_race_retries`, `last_exit`, `version`, `password`.

`debug_status` fields (lead decision 9): `running`, `pid`, `generation`, `port` and `portSource` (`fixed` or `picked`), `version` (from `opencode --version`, run once at the first spawn, 5 s timeout, cached), `sse {connected, lastEventSecs, reconnects, path}`, `startedAt`, `lastExit` (clipped, redacted tail), `restarts`, `portRaceRetries`, `modelCache {ageSecs, count}`, `binaryAvailable`, `activeTurns`, `idleSecs`. `lastEventSecs` is `null` when unknown. Nothing in it can hold the password or a bearer value (invariant 9). `daemon_status` adds a stall warning when `lastEventSecs` is above `PASEO_STALL_SECS` while turns are active.

Turn flow in `run_turn`:
1. `ensure_started` (below).
2. Validate the agent's `cwd` with `valid_cwd`; validate any stored session id with `valid_id`.
3. Resolve the model (`split_model`; check the in-memory list; on a miss refetch once; an empty list gives the `opencode auth login` message, AC 21; an unknown id gives the AC 22 text).
4. Session: none stored gives `POST /session`, validate the returned id with `valid_id`, emit `SessionStarted` (AC 25). Stored gives `GET /session/{id}` once per generation: 404 gives "OpenCode session {id} was not found" and no new session (AC 26); a `directory` that differs from the agent's `cwd` (compared canonicalised) fails the turn with a message naming both.
5. Insert the `Turn` and the session route before sending.
6. `POST /session/{id}/prompt_async` with `{agent, model:{providerID,modelID}, system?, parts:[{type:"text",text}]}`. `system` is omitted when empty (AC 27). If `uploads::image_paths(&text)` is non-empty, append one line saying images are not supported and emit a warning notification item.
7. On a transport timeout, `GET /session/{id}/message` and `delivered()` before any resend.
8. On any error remove the turn (call `forget`) and return `Err`.

`ensure_started` under `start_lock`: running with a live stream returns Ok; `blocked` returns Err; missing binary returns the AC 4 message. Create the neutral directory (D17). Up to 3 attempts (D7): `pick_port`; generate the password; spawn `opencode serve --hostname 127.0.0.1 --port N` with `current_dir(neutral)`, `process_group(0)`, `stdin(null)`, piped stdout and stderr, `kill_on_drop(true)`, `deprioritize`, a second `pre_exec` with `PR_SET_PDEATHSIG` (Linux), and `env_clear()` followed by `mcp::opencode_env(std::env::vars())` plus the three OpenCode variables (L4). Write the pid file. Two reader tasks keep draining stdout and stderr for the life of the child (not only until the ready line), pushing into the 2 KiB tail ring; the stdout reader sets the ready signal on the first line containing "listening on". `wait_ready` 30 s. An exit before ready with an in-use signature retries on a new port; any other failure kills the group and returns the redacted, clipped stderr tail (AC 11). Only after the ready line, with the child still alive, build the `Client` (this is the first time the password is used). Then the SSE task, then wait for `server.connected` up to 30 s (AC 12), then fetch the model list into the cache.

Stopping: `kill_group` sends SIGTERM to the group, waits up to 3 s for the group to disappear (`killpg(pgid, 0)` returns ESRCH), then SIGKILL, and runs again after `child.wait()` returns so grandchildren that outlived the leader are killed. When the group is gone the adapter removes the pid file and sends `ProviderEvent::CliStopped { cli: "opencode" }`. `reap`, `abandon` (when it was the last turn and the manager asked for release), `shutdown` and `hand_machine_to` all call it. `forget` is called by `abandon`, by the adapter when a turn reaches its terminal event, by `on_exit` for every active agent, and by `run_turn` on a failed start.

SSE task: `open_events("/global/event")`, fall back to `/event` on 404. Each event goes through `unwrap_event`; if the envelope carries a `directory` it must equal the directory of the agent that owns the session (canonicalised), otherwise the event is dropped and counted. Events for a session not in `session_agent` are ignored: no prompt, no auto-reply, no usage. Reconnect with `backoff`. After a reconnect, for each active turn `GET /session/status`: idle or absent means `apply_messages` then finish; busy means `apply_messages` and carry on. A stream down for 60 s fails every active turn with "lost the connection to the OpenCode server" and kills the group.

`on_exit(generation)`: clear `proc`, `known_sessions`, pending permission sets; send `TurnFailed("OpenCode server exited" + redacted stderr tail)` for every active turn; record `lastExit`.

Permission task per request: validate the request id with `valid_id` (invalid: reject path skipped, log, ignore); check that the id was raised by this agent's turn; `permission_verdict` decides. `Ask` sends the `Permission` event and waits on `rx`; if the id is no longer in the pending set when the answer arrives, nothing is posted. Allow posts `once`, anything else `reject`; a dropped sender posts `reject` best effort. `Reply` posts at once. Bypass applies only to a session whose `Turn` is live and was started in bypass mode.

Abort: `interrupt` finds the turn, ignores a second call, sets `aborting`, `POST /session/{id}/abort` with 5 s. Success: the next `Idle` or `Aborted` step emits `TurnCanceled`, with a 10 s fallback. Failure: emit `TurnCanceled` at once and add the agent to `abort_retry`; the next `run_turn` posts one abort first. An abort also ends any pending permission of that turn (the pending set is cleared first).
## 4. The three-way CLI change

Rule: `cli_of` and `cli_label` become three-way `match`es over `&'static str`. Every `if cli == "codex" { .. } else { claude }` becomes a `match`. A new helper `hand_machine_to(cli)` replaces the two separate "stop the other CLI" blocks. A pure `may_start(active, cli)` replaces `codex_may_start`'s inline test.

### 4.1 `src/manager.rs`

| Line | Change |
|---|---|
| 8 | `use crate::providers::opencode::OpenCode;` |
| 32 | Comment on `COMPACT_COMMAND`: OpenCode gets none. |
| 43-50 | `cli_of`: `"codex" => "codex"`, `"opencode" => "opencode"`, `_ => "claude"`. `cli_label`: add `"OpenCode"`. Without the new arm, `is_supported("opencode")` would route OpenCode turns to Claude silently. |
| 53-65 | `equivalent_mode`: add `("full-access","opencode") => "bypassPermissions"` and `("read-only","opencode") => "plan"`. The existing arm `("bypassPermissions","codex")` stays; `plan` to OpenCode and `bypassPermissions` to OpenCode fall to the `modes_for` check. |
| 176-179 | New field `pub opencode: OpenCode`; doc comment on `active_cli` lists three values. |
| 191 | New field `opencode_warm_at: Option<Instant>`. |
| 272-273 | `OpenCode::new(cfg.clone(), events_tx.clone())`; `auto` list adds `cfg.opencode_max_active`. |
| 278 | Struct literal gains `opencode`, `opencode_warm_at: None`. |
| 357 | `shutdown` (the async `run` tail, after `self.codex.shutdown()`): call `self.opencode.shutdown()`, then poll `self.opencode.is_stopping()` every 50 ms for up to 3 s so the SIGKILL escalation finishes before the daemon exits. Returns early when the group is already gone. |
| 363 | `housekeeping`: also `self.opencode.reap()`. |
| 395-416 | `keep_warm` startup: replace `if cli == "claude" { codex.set_allowed(false); codex.shutdown() }` with `self.hand_machine_to(cli)`. The adoption block at 412-416 also adopts a running OpenCode: `else if self.opencode.is_running() { Some("opencode") }`. |
| 418-428 | New `Some("opencode")` arm: `cfg.opencode_keep_warm && !self.strained() && !self.opencode.is_running() && due(self.opencode_warm_at) && binary_available(&cfg.opencode_bin)` then `tokio::spawn(opencode.warm_up())`, warning on failure. Line 431: the Claude warm-up condition adds `&& !self.opencode.is_running()`. |
| 643-651 | `spec()`: `lead` is `None` when the provider is `opencode` (D13). |
| 751-776 (`pump`) | `cli_of` already used. The dispatch at 764 becomes `match cli { "codex" => self.run_codex(spec, text), "opencode" => self.run_opencode(spec, text), _ => claude branch }`. |
| 781-787 (`slots`) | `match cli { "codex" => cfg.codex_max_active, "opencode" => cfg.opencode_max_active, _ => cfg.claude_max_live }`. |
| 863-867 | `codex_may_start` returns `may_start(self.active_cli, "codex")`; add `opencode_may_start` the same way. Pure `fn may_start(active: Option<&str>, cli: &str) -> bool`: for `"codex"` it is `!matches!(active, Some("claude") \| Some("opencode"))` (the old test `!= Some("claude")` would let Codex listing start while OpenCode is active); for `"opencode"` it is `active == Some("opencode")` (D4). |
| 870-888 | `switch_cli`: first line becomes `self.hand_machine_to(cli)`; add `self.opencode_warm_at = None`. |
| new, after `switch_cli` | `fn hand_machine_to(&mut self, cli: &'static str)`: `if cli != "claude" { self.claude.shutdown(); }`; `self.codex.set_allowed(cli == "codex"); if cli != "codex" { self.codex.shutdown(); }`; `self.opencode.set_allowed(cli == "opencode"); if cli != "opencode" { self.opencode.shutdown(); }`. Block first, then stop. `shutdown()` on OpenCode starts the group kill (L5). In `pump` (744), at the top of each loop iteration, after the front agent's `cli` is known and outside the `active_cli != Some(cli)` block: `if cli != "opencode" && self.opencode.is_stopping() { break; }`. It must sit outside that block because `switch_cli` sets `active_cli` before the group is gone, so a later iteration or call would otherwise skip the check. `OpenCode::is_running()` returns true while stopping, so the Codex warm-up (`manager.rs:420`), the Claude warm-up condition (`:431`, which already has `!self.opencode.is_running()`), `send_ready` and `keep_warm` cannot start Claude or Codex during the stop. |
| `manager.rs:952` | `start_compaction`: `let command = if provider == "codex" { COMPACT_COMMAND } else { CLAUDE_COMPACT_COMMAND }` gets a guard: `if provider == "opencode" { return; }` at the top of the function, so OpenCode is never sent a Claude-style compact command. |
| `handle_event` (~1470) | New arm `ProviderEvent::CliStopped { .. } => self.pump()`. `other_event_agent` (88-103) gets `CliStopped { .. } => None`. Without the wake, the queued turn would wait for the next 2 s housekeeping tick. |
| `update_capacity` (~798) | `peak_mb` passed to `capacity.update` becomes `self.claude.peak_rss_mb().max(self.opencode.rss_mb())` while OpenCode is the active CLI, so a heavy server lowers `auto` capacity (L9). `slots("opencode")` on `auto` uses `capacity.limit()`, which was sized from Claude's figure and may under-allow; accepted, not changed (L10). |
| new, after `run_codex` (890-902) | `fn run_opencode(&mut self, spec, text)`: same shape as `run_codex` without the compact branch. |
| 983 | `if self.cfg.resume_after_limit && provider_of(agent) != Some("opencode")`: waiting out limits is a non-goal for OpenCode. |
| 1383 | `park_turn`: `match provider { "codex" => codex.abandon, "opencode" => opencode.abandon, _ => claude.stop }`. |
| 1448-1458 | `cancel`: replace `is_codex` with a match; OpenCode spawns `opencode.interrupt(&id)` like Codex. |
| 1677 | `switch_provider` models: `match provider { "codex" => codex.cached_models(), "opencode" => opencode.cached_models(), _ => Some(claude_models()) }`. |
| 1702, 1724 | Add `self.opencode.abandon(agent_id)` beside `self.codex.abandon(agent_id)`. |
| 1790-1793 | `retryable_error` PERMANENT list: add `"pick another model"` and `"paseo_opencode_port"` (array length 12 to 14). `"login"` already matches "auth login", so the no-provider message is permanent. Do not add `"not connected"`: it would make `ENOTCONN` permanent for Claude and Codex. Without these two phrases an unknown model and a busy fixed port are retried three times. |
| 1875-1878, 1937-1941 | Tests: add the new `equivalent_mode` rows; `cli_of("opencode") == "opencode"`; `cli_label("opencode") == "OpenCode"`; new `may_start` table test. |

### 4.2 Other files

| Line | Change |
|---|---|
| `rpc.rs:213` | `Some((p @ ("claude" \| "codex" \| "opencode"), m))`. A model id like `ollama/llama3:8b` is safe: the prefix must match one of the three names. |
| `rpc.rs:237-257` | `list_provider_models_request`: new OpenCode branches. `!opencode_may_start()` answers from `opencode.cached_models()`, else `[]` with error text "Start an OpenCode chat to load models" (AC 17). Otherwise spawn `opencode.list_models()`. The final `else` (claude catalog for any unknown provider) stays for claude only. |
| `rpc.rs:262-266` | `list_available_providers`: add `{ "provider": "opencode", "available": binary_available(&cfg.opencode_bin) }`. |
| `rpc.rs:273-288` | Snapshot and refresh: pass `self.opencode.cached_models()`; on refresh `if self.opencode_may_start() { opencode.clear_models(); push_opencode_models() }`. Snapshot does not trigger an OpenCode fetch when the cache is empty (D4). |
| `rpc.rs:535-559` | `provider_entries_now` and `provider_entries` take both caches. `push_codex_models` and a new `push_opencode_models` read the other adapter's `cached_models()` before building entries, so one push does not blank the other provider's list. `push_opencode_models` is gated by `binary_available && opencode_may_start()`. |
| `rpc.rs:567` and `rpc_ext.rs:145` | Error text "(claude, codex, opencode)". |
| `rpc.rs:713-734` | `provider_entries(claude_bin, codex_bin, opencode_bin, codex_models, opencode_models, ov)`: third entry `entry("opencode","OpenCode", opencode_bin, opencode_models.unwrap_or(json!([])))`. |
| `rpc_ext.rs:277-281` | `list_commands`: `"opencode" => vec![]` (D14). |
| `rpc_ext.rs:370` | `runtime_status` gains `"opencode": { "serverRunning", "maxActive", "maxActiveMode", "keepWarm" }`. |
| `rpc_ext.rs:384`, `:446` | `daemon_status` providers list and the diagnostics line for OpenCode. |
| `rpc_ext.rs:597` | `USAGE_SOURCES: [(&str,&str); 3]` adds `("opencode", "OpenCode")`. |
| `mcp_server.rs:31, 149` | `INSTRUCTIONS` and the `agent_processes` tool description mention the OpenCode server next to the Claude and Codex processes. Tool names do not change. |
| `mcp_server.rs:424, 496, 590-650` | `debug_processes` gains `"opencode": self.opencode.debug_status()`; the config echo gains `opencode {bin, maxActive, keepWarm, idleSecs, port}` (no password, no key); `add_proc_info` enriches `opencode` with `descendants`, `rssMb`, `threads` and `fds` (count of `/proc/<pid>/fd`). `daemon_status` adds the stall warning from section 3.3. |
| `mcp_server.rs:372` | `"waitingForClaudeSlot": crate::manager::cli_of(&r.provider) == "claude" && ...` (was `r.provider != "codex"`, which is wrong for OpenCode; `cli_of` is already `pub(crate)`). |
| `schedules.rs:177` | Error text. |

## 5. Event mapping

OpenCode events arrive as `{"type": ..., "properties": {...}}`, possibly inside the `/global/event` envelope. `Tracker` ignores any event whose session is not its own. Part state is keyed by part id and kept for the turn only. The reader also takes the `{directory, payload}` envelope; an envelope directory that differs from the owning agent's `cwd` drops the event.

| OpenCode event | Condition | Result |
|---|---|---|
| `server.connected` | first on a stream | adapter marks the stream live (AC 12). Not a `Step`. |
| `server.heartbeat`, `session.updated`, `session.diff`, `file.*`, `lsp.*`, `todo.updated`, `message.part.removed` | any | ignored |
| `session.status` `busy` | turn exists | `Step::Busy` once, so `TurnStarted` once (AC 30) |
| `session.status` `idle` | busy or activity seen | same as `session.idle` |
| `session.status` `retry` | turn exists | `Timeline` notification, warning level, "OpenCode is retrying: {message}" |
| `session.idle` | turn exists and (busy seen or any assistant activity seen) | `close_open_tools()` items, then `Step::Idle`. The adapter emits `TurnCompleted`, or `TurnCanceled` when aborting. An idle with no prior busy or activity is a late event of the previous turn and is ignored. |
| `session.error` | session matches, name `MessageAbortedError` | `Step::Aborted` |
| `session.error` | session matches, otherwise | `Step::Failed(text)`. Text is `error.data.message`, else `error.message`, else `error.name`, unchanged (AC 34). No `TurnCompleted` follows. No session id: logged at debug, ignored. |
| `message.updated` | `info.role == "assistant"` | record role and `providerID/modelID` for the message; flush stashed parts |
| `message.updated` | `info.role == "user"` | record role; drop stashed parts |
| `message.part.updated` type `text`, assistant message, not `synthetic`/`ignored` | | `Timeline {type:"assistant_message", text: new suffix}` where the suffix is the text beyond what was already emitted for that part id, taken with `text.get(n..)` after `starts_with(previous)`, never by byte slicing. Exactly two keys, so `buffer_chunk` merges it (AC 28). A text that got shorter resets and emits nothing. |
| `message.part.updated` type `text`, message role unknown | | stashed (cap 64 messages), flushed or dropped when the role arrives |
| `message.part.delta` field `text` | part known | same suffix logic: the delta advances the emitted length, so the final `updated` carrying the full text adds nothing |
| `message.part.updated` type `reasoning` | | `Timeline {type:"reasoning", text: new suffix}` (AC 29) |
| `message.part.updated` type `tool` | status or input changed since last seen | `Timeline` = `tools::tool_call(callID, tool, tool_detail(..), status, error)`. `pending` and `running` map to `running`, `completed` to `completed`, `error` to `failed` with `state.error` (AC 29, AC 37). |
| `message.part.updated` type `step-finish` | part id not seen | `Spend(Sample::Step{ model, counters })`: `input = tokens.input`, `cached = tokens.cache.read`, `cache_write = tokens.cache.write`, `output = tokens.output + tokens.reasoning`, `cost = cost`. Missing numbers are 0 (AC 41). Model is the message's `providerID/modelID`, else the turn's resolved model. A repeat of the same part id books nothing (AC 40). Cost 0 stays 0 (AC 42). If `cost` is absent the tokens are also counted in `counters.unpriced`, so the Usage card can say "no cost reported" (a reported `0` is not unpriced). |
| `message.part.updated` types `step-start`, `file`, `snapshot`, `patch`, `agent`, `compaction`, `retry` | | ignored |
| `permission.asked` | request id fails `valid_id`, or session not in `session_agent` | ignored, logged at debug; no reply of any kind |
| `permission.asked` | `permission` is `external_directory` or `doom_loop` | `Step::Reply{reject}` in every mode (L3) |
| `permission.asked` | any pattern or the command matches `names_secret_path` or `reads_secret_env` | `Step::Reply{reject}` in every mode, bypass included (L3) |
| `permission.asked` | bypass turn, otherwise | `Step::Reply{once}`, no prompt (AC 24); only for a session whose live turn started in bypass |
| `permission.asked` | other turn | `Step::Permission(Ask)`. Request JSON follows the shape at `codex_events.rs:186` and `:234`: `{id:"perm-<id>", provider:"opencode", name: permission, kind:"tool", title, description, input:{permission, patterns, metadata}, detail}`. For `bash`, `detail` is `{type:"shell", command, cwd}`; otherwise `{type:"plain_text", label, text: patterns joined}`. |
| `permission.replied` | | ignored |

`tool_detail` maps OpenCode tool names to the existing detail shapes: `bash` to `shell`, `read` to `read`, `edit` to `edit` (clipped old and new strings), `write` to `write`, `grep` and `glob` to `search`, `webfetch` to `fetch`, `task` to `sub_agent`, anything else to `unknown`. Output is clipped by `tools::clip` (16 KiB).

## 6. Data and API contracts

### 6.1 HTTP calls the daemon makes

| Call | Used for | Notes |
|---|---|---|
| `GET /global/event`, fallback `GET /event` | the one SSE stream | headers within 30 s, no read timeout |
| `GET /provider` | model catalog | uses neutral directory; fields `all[].id/name/source/models`, `connected[]` |
| `GET /config` | default model | field `model` as `providerID/modelID` |
| `POST /session` | create | body `{}`; reply `id` |
| `GET /session/{id}` | resume check | 404 means "not found" (AC 26) |
| `GET /session/status` | after reconnect | map of session id to `{type}` |
| `GET /session/{id}/message` | reconcile, delivery check | |
| `POST /session/{id}/prompt_async` | send | 204 expected |
| `POST /session/{id}/abort` | stop | 5 s timeout |
| `POST /permission/{id}/reply` | answer | legacy fallback per D10 |

Every call except the SSE read has a 30 s timeout. Every call for an agent carries that agent's stored `cwd` as `directory` and `x-opencode-directory`, never a value from the app's request (spec trust rule).

### 6.2 Model object (also the cache file `PASEO_LITE_HOME/opencode-models.json`)

`{ "provider": "opencode", "id": "providerID/modelID", "label": "<Provider name> / <Model name>", "description": "<Provider name>", "isDefault": bool }`, sorted by label. Exactly one `isDefault`: the entry equal to `/config`'s `model` if present in the list, else the first. Included: models of providers in `connected` or with `source == "api"` (AC 19, literal reading; see section 12 item 2). No `thinkingOptions`. The cache is written only for a non-empty list; a file that fails `parse_cache` is ignored and rebuilt (AC 20).

### 6.3 Child process environment and injected config (L2, L3, L4)

Variables: `env_clear()`, then the allowlist from L4 (`PATH`, `HOME`, `LANG`, `LC_*`, `TERM`, `TMPDIR`, `XDG_*`, `USER`, `SHELL`, proxy and CA variables, `GH_TOKEN`), then `OPENCODE_SERVER_PASSWORD`, `OPENCODE_CONFIG_CONTENT`, `OPENCODE_DISABLE_AUTOUPDATE=1`. A new variable on the daemon is not passed until someone adds it to the allowlist. The e2e env dump must equal the allowlist subset of the daemon's own variables plus those three.

Key file: when `PASEO_ZILONG_API_KEY` is set, `mcp::write_opencode_key_file` writes the key (and nothing else, no newline) to `PASEO_LITE_HOME/opencode-zilong.key` with mode 0600 through `util::write_atomic(.., true)`. The file is rewritten at each start, removed when no key is set.

`OPENCODE_CONFIG_CONTENT` is always set:

```json
{ "permission": { "bash": "ask", "edit": "ask", "write": "ask", "webfetch": "ask" },
  "agent": { "plan": { "permission": { "edit": "deny", "write": "deny", "bash": "ask" } } },
  "mcp": { "zilong-router": { "type": "remote", "url": "<PASEO_ZILONG_MCP_URL>", "headers": { "Authorization": "Bearer {file:/abs/path/opencode-zilong.key}" } } } }
```

The `mcp` object is empty (`{}`) when `PASEO_ZILONG_MCP_URL` is unset, and `headers` is omitted when no key is set. The `feiyi` debug MCP server is never included (L2). Nothing in the string is secret: the key is a file reference. The `permission` keys and the plan agent's block follow OpenCode's documented schema from memory and are unverified (section 12). If the real binary rejects `{file:}` in a header value, the adapter drops the `zilong-router` entry, logs one line ("zilong-router not injected for OpenCode: this version does not read {file:}"), and does not fall back to a variable. How the adapter detects that (a startup `GET /config` response lacking the entry, or a `session.error`) is for the engineer to choose after the real-binary test; until then it logs nothing and injects.

### 6.4 Ledger

`Sample::Step { model, counters }` books under provider `opencode` and the model label `providerID/modelID`. `Counters.unpriced` carries tokens booked without a reported cost. The Usage screen already makes one card per model from `Ledger::model_reports("opencode", "OpenCode")`; a model with `unpriced > 0` and cost 0 gets the detail row "Cost: no cost reported". README notes that the per-chat `totalCostUsd` is not shown for OpenCode chats (no `Usage` event feeds it).
## 7. Ordered steps and engineer briefs

Each step leaves the tree compiling. Unused-code warnings are expected until step 7 wires the adapter in (the crate is a binary; CI does not use `-D warnings`). Nobody runs cargo; write the unit tests with the code and let CI run them. Match the surrounding Rust style: one-line closures, `crate::log!` and `crate::warn!`, no narrating comments. Property-style tests are deterministic loops with a xorshift generator; no new dev-dependency.

Parallelism: step 1 first. Steps 2, 4 and 5 may run in parallel after it only if they touch distinct lines: steps 3 and 4 both add `pub mod` lines to `providers/mod.rs`, and steps 4 and 5 both edit `guard.rs` (step 4 the `pub(crate)` visibility, step 5 `SECRET_PATHS`), so either run those steps in sequence or give each its own lines and rebase before merging. Step 3 needs 2. Step 6 needs 1 to 5. Step 7 needs 6. Step 8 needs 7. Step 9 needs 8. Step 10 can start once step 7 is merged.

### Step 1: configuration and the new event variant

Goal: five settings, help text, and `ProviderEvent::CliStopped { cli: &'static str }` with its two manager arms (`other_event_agent` returns `None`; `handle_event` calls `self.pump()`).
Files: `src/config.rs`, `src/main.rs`, `src/providers/mod.rs`, `src/manager.rs`, `Cargo.toml` (description only).
Acceptance (AC 3, AC 5): with the variables unset, `Config::load(&[])` gives bin `opencode`, keep-warm true, idle 300 s, max-active `Mode::Auto`, port `None`. `parse_port`: `Some("8123")` is `Some(8123)`; `"0"`, `"70000"`, `"abc"`, `""`, `None` give `None` (and a warning for the unusable ones). The existing tests compile.
Constraints: use `env`, `env_bool`, `env_secs`. No new dependency.

### Step 2: shared `http1.rs` and the `push.rs` switch (parallel with 4 and 5)

Goal: `src/http1.rs` per section 3.1 with all hardening; `push.rs` uses it.
Acceptance:
- The tests at `push.rs:244-289` pass unchanged, including the cut-off chunk (kept with `Truncation::KeepWhole`), the `;ext=1` extension, `Chunked` in mixed case, a 204 with no body.
- New tests: head over 64 KiB is an error; status line `HTTP/1.1 20` and `FOO 200` are errors; a bare LF inside the head is an error; a NUL in the head is an error; `Content-Length` plus `Transfer-Encoding` is an error; two `Content-Length` headers are an error; `Content-Length: abc` is an error; chunk size `ffffffffffffffffff` (17 digits) is an error; chunk size larger than the remaining cap is an error; `Truncation::Error` turns a cut-off chunk into an error; `exchange` against a loopback `TcpListener` stops reading at the cap and returns an error instead of buffering a 20 MiB body, and times out on a silent server.
- `build_request` rejects `\r`, `\n` and NUL in method, path and each header name and value, and writes `Host: 127.0.0.1:<port>` and `Connection: close`.
Constraints: no new dependency; no behaviour change for push. `Truncation::KeepWhole` returns the whole chunks decoded so far (or, for a plain body, the bytes read so far) when the stream is cut off or the read fails after data arrived, and truncates at the cap instead of erroring. `Truncation::Error` fails in those cases. "Remaining cap" in the chunk-size check means `max_body` minus the bytes already produced, never the bytes still buffered. Decoding to text is lossy and happens in the caller. Add a test that the old `request_via` behaviours hold through the wrapper: a server that closes without `close_notify` still yields the data.

### Step 3: `opencode_http.rs` (needs step 2)

Goal: `Client`, `SseReader`, `percent_encode`, `encode_segment`, `target`, `valid_id`, `valid_cwd`, `basic_auth` per 3.1; `pub mod opencode_http;`.
Acceptance:
- `percent_encode("/tmp/café 日本 😀 a#b&c")` is ASCII with no space, `#`, `&`, CR or LF, and decodes back to the input (invariant 3).
- `encode_segment("a/b")` is `a%2Fb`; `""`, `"."`, `".."` are errors; `encode_segment("%2f")` gives `%252f`.
- `valid_id`: accepts `ses_abc-123`; rejects `""`, 65 characters, `../x`, `a/b`, `a%2fb`, a string with NUL, a string with a space. `valid_cwd`: rejects relative paths and NUL, returns the canonical path for an existing directory.
- `Client::new` rejects a password containing `\r`, `\n` or NUL. A request carries the encoded `directory` query and header; the loopback test server sees the same decoded path for accented, CJK, emoji, space, `#`, `&` and `%41` directories.
- `SseReader`: identical events for every split point of the same bytes (loop over all split points); chunked and plain bodies; CR, LF and CRLF endings; a leading BOM; invalid UTF-8 replaced; an event over 1 MiB is dropped while buffering (memory never exceeds the cap plus one read) and the next event still parses; EOF gives `Ok(None)`; a chunk size over 16 hex digits is an error.
- `open_events` returns `Err("HTTP 404")` on a 404; headers over 30 s are an error.
- Error strings from `json` have the password and bearer values removed (`redact`).
Constraints: use `http1::exchange`, `http1::parse_response` and `http1::build_request` for every non-streaming call; the SSE reader is the only new transport code. Literal `127.0.0.1` only.

### Step 4: event mapping, permission verdict, ledger variant (parallel with 2 and 5)

Goal: `opencode_events.rs` per 3.2 and section 5; `Sample::Step`, `Counters.unpriced`, the `Ledger::record` branch and the card row; `pub mod opencode_events;`; `guard::names_secret_path` and `reads_secret_env` become `pub(crate)`.
Acceptance, one unit test per row of the section 5 table, plus:
- AC 28: updates `"He"`, `"Hello"`, delta `" wor"`, final `"Hello wor"` emit `He`, `llo`, ` wor` and nothing at the end. Repeat with `"日本"`, `"日本語"`, `"😀"`, and a mutation where the second update is `"X日本語"` (no common prefix): no panic, no emission, part resets. A delta that would end inside a character is handled by `get` returning `None` (no panic).
- User-role text never becomes `assistant_message`; a part arriving before its role is stashed, then flushed or dropped; the stash is bounded (feed 100 messages, assert at most 64 kept).
- AC 29: tool `running` then `completed` gives two `tool_call` items with the same `callId`; `error` gives `failed` with the message.
- AC 30: `busy` then `idle` gives `Busy` once and `Idle` once; `idle` first gives nothing; a second `busy` gives nothing.
- AC 31: events of another `sessionID` give no steps.
- AC 34: `session.error` gives `Failed(text)` unchanged; `MessageAbortedError` gives `Aborted`.
- AC 36 and L3: `permission.asked` gives `Permission` with name and arguments in a non-bypass tracker; a bypass tracker gives `Reply{once}`; `external_directory` and `doom_loop` give `Reply{reject}` in bypass; a bash command `cat ~/.local/share/opencode/auth.json` gives `Reply{reject}` in bypass; a command using `$PASEO_PASSWORD` gives `Reply{reject}`; an id like `../x` or 65 characters gives no step; an event for a session the tracker does not own gives no step.
- AC 39 to 42: two distinct `step-finish` parts add; the same part id twice counts once; missing `tokens.cache` and `cost` give zeros, no panic, and set `unpriced`; a reported `cost: 0` books cost 0 with `unpriced` 0 and the cost is not replaced by a LiteLLM price (set a price for the model name and assert 0); reasoning adds to `output`; a card for a model with `unpriced > 0` and cost 0 carries "no cost reported".
- `build_models` (fixtures marked "shape unverified"): both `models` as an object keyed by id and as an array parse; a provider not connected with source other than `api` is excluded; label shows both names; `/config` default marks one model, else the first; `openrouter/anthropic/claude-x` survives; empty input gives `[]`.
- `split_model`, `parse_cache`, `delivered`, `unwrap_event` (envelope returns the directory) as in the table of section 10.
- Counters literals: `unpriced` is added to the three constructors named in section 2 (`since` sets 0, `claude_sample`, `codex_sample`) and to the test literals; the file compiles with `#[serde(default)]` so an existing `usage.json` loads.
- `Ledger::record` for `Sample::Step` books into `days`, `agent.total` and `spent`, then returns before `agent.key = key; agent.cursor = current;`. Test: record a Claude sample (cursor set), then a Step, then the next Claude sample; the Claude delta is computed against the first sample's cursor and the Step is not counted twice.
- Invariants 1, 2, 5, 6 and 11 as loops.
Constraints: no I/O, no async. Unknown shapes are skipped, never a panic. Every map has the bound in 3.2.

### Step 5: config content, key file, env allowlist, guard path (parallel with 2 and 4)

Goal: `mcp::opencode_config`, `opencode_config_for`, `opencode_env`, `write_opencode_key_file`; `SECRET_PATHS` addition in `guard.rs`.
Acceptance (AC 43, 45, 47):
- With `zilong_mcp_url` and a key: `mcp["zilong-router"]` is type `remote`, has the URL, and its `Authorization` value is `Bearer {file:<abs path>}`; the serialised string contains no part of the key itself (assert `!json.contains(key)`). With no key: no `headers`. With no URL: `mcp` is `{}` and the `permission` block is still present (AC 45 relaxed). `PASEO_DEBUG_MCP` on or off changes nothing: no `feiyi` entry ever (AC 44 dropped for OpenCode).
- The `permission` block has `bash`, `edit`, `write`, `webfetch` equal to `ask`; the plan agent block denies `edit` and `write`.
- The key file: created with mode 0600 and the exact key bytes; rewritten on change; removed when no key is configured.
- `opencode_env`: from a sample environment containing `PATH`, `HOME`, `LANG`, `LC_ALL`, `TERM`, `TMPDIR`, `XDG_CONFIG_HOME`, `USER`, `SHELL`, `HTTPS_PROXY`, `https_proxy`, `NO_PROXY`, `SSL_CERT_FILE`, `NODE_EXTRA_CA_CERTS`, `GH_TOKEN`, `PASEO_PASSWORD`, `PASEO_ZILONG_API_KEY`, `PASEO_LITE_MCP_TOKEN`, `FEIYI_BACKUP_PASSPHRASE`, `CLAUDE_CODE_OAUTH_TOKEN`, `CODEX_API_KEY`, `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `RANDOM_THING`, it returns exactly the first fourteen names and none of the rest. There is no test that provider keys are kept (L4).
- `guard`: `names_secret_path("cat ~/.local/share/opencode/auth.json", state)` and `.../opencode/auth.json` under a custom `XDG_DATA_HOME` are true; an unrelated `opencode.json` in a project is false.
Constraints: build JSON with `serde_json::json!`. User-added MCP servers are not passed (non-goal). Never log the config string or the key.

### Step 6: the adapter (needs 1 to 5)

Goal: `src/providers/opencode.rs` per 3.3, `pub mod opencode;`. Not yet referenced by the manager.
Acceptance (unit tests in the file):
- `pick_port(Some(p))` with `p` held by a listener gives an error containing the port and `PASEO_OPENCODE_PORT`; a free `p` gives `p`; `pick_port(None)` gives a bindable port (AC 8, AC 9).
- `is_port_in_use` matches `EADDRINUSE` and `address already in use`, not `permission denied`.
- The spawn loop (spawn injected as a closure): 3 in-use failures give 3 calls and never 4; a fixed port gives 1 call (AC 10).
- `wait_ready` with a 50 ms limit and a silent sender gives the timeout error; `is_ready_line("opencode server listening on http://127.0.0.1:4096")` is true (AC 11).
- `push_tail` keeps at most 2048 bytes and never splits a UTF-8 character.
- `redact`: password and a bearer value are removed from an error string, a stderr tail and a debug JSON built by `debug_status` (invariant 9).
- `missing_binary_message("opencode")` has the name, "not found", `npm i -g opencode-ai` and `PASEO_OPENCODE_BIN` (AC 4).
- `should_reap` boundaries (AC 14); `backoff(0..6)` is 1, 2, 4, 8, 10, 10 s.
- `is_opencode_serve(b"opencode\0serve\0--port\0123\0")` is true; `b"vim\0opencode.md"` is false.
- `kill_group`, using a real child `sh -c 'sleep 30 & wait'` started with `process_group(0)`: both leader and grandchild are gone after the call; a child that ignores SIGTERM (`trap '' TERM`) is gone after the 3 s limit (use an injected 100 ms limit in the test).
- The prompt body builder: `system` omitted for an empty prompt and present otherwise (AC 27); `bypassPermissions` and `build` send `agent:"build"`, `plan` sends `plan` (AC 24); the model is split into two fields (AC 23).
- A session whose returned `directory` differs from the agent's `cwd` fails the turn with a message naming both; a returned id that fails `valid_id` is rejected.
- Stdout and stderr readers keep draining: a test child writing 256 KiB to stdout after the ready line exits normally.
Constraints: follow 3.3. Do not refactor `codex.rs`. No `await` while holding the `Mutex`. Every call except the SSE read has the 30 s timeout. The password is first used after the ready line with the child alive. Never log request bodies, `/config` bodies, the password or the config content. A turn ends with exactly one of `TurnCompleted`, `TurnFailed`, `TurnCanceled`, from one place. Events for an agent with no turn are dropped. `PDEATHSIG` is set in a `pre_exec` after `deprioritize`'s closure and only on Linux; note in a comment that it is new and relies on the current-thread runtime.

### Step 7: manager wiring

Goal: section 4.1 complete; `is_supported`, `opencode_modes`, `default_mode`, `modes_for` in `providers/mod.rs`.
Acceptance (AC 1, 2, 15 to 18 at unit level):
- `is_supported("opencode")` true, `is_supported("gemini")` false; modes exactly `build`, `plan`, `bypassPermissions`; default `build`; the bypass description reads "Never ask (dangerous)".
- `cli_of`, `cli_label`, `equivalent_mode`, `may_start` tests as in 4.1.
- `retryable_error("No OpenCode provider is connected. Run opencode auth login")` is false; `retryable_error("Pick another model from the list")` is false; `retryable_error("OpenCode server exited")` is true.
- `pump` leaves the next CLI waiting while `opencode.is_stopping()`, and the check runs on every loop iteration, also when `active_cli` already equals the new CLI (test the pure decision function with `active_cli = Some("claude")` and a stopping OpenCode). `is_running()` is true while stopping. `Manager::shutdown` waits for `is_stopping()` to clear, at most 3 s (test with an injected fake).
- The PR text pastes `rg '"codex"' src` and explains each remaining hit.
Constraints: `hand_machine_to` is the only place that stops another CLI. `switch_cli` still runs only with `running.is_empty()`. Do not touch `claude.rs`. An OpenCode turn never reaches the Claude pool.

### Step 8: RPC, status and monitoring wiring

Goal: section 4.2 complete.
Acceptance: a `provider_entries` test has three entries; the OpenCode entry is `unavailable` for a missing binary and `ready` for a present one; `providers.opencode.enabled` and `additionalModels` apply. `list_commands` for an OpenCode agent returns `[]`. `USAGE_SOURCES` has three entries. No path starts OpenCode unless `active_cli == Some("opencode")` (AC 17). `daemon_status` and `debug_status` JSON, built in a test with the password and a bearer value set on the adapter, contain neither (AC 47, L8). `debug_status` has every field in 3.3. The stall warning appears when `lastEventSecs` is above `PASEO_STALL_SECS` with an active turn, and is absent when `lastEventSecs` is `null`.
Constraints: no wire change to existing messages beyond one more array entry.

### Step 9: integration tests

Goal: the fake OpenCode and the tests of sections 8 and 10 in `tests/e2e.rs`, plus one `#[ignore]`d `opencode_real_binary` test (section 12).
Acceptance: every row of section 10 exists with its name. `start_with` sets `PASEO_OPENCODE_BIN=/nonexistent/opencode` by default and writes stderr to `dir/daemon.log`. Existing tests pass unchanged.
Constraints: the fake never touches the real OpenCode directories; AC 46 tests set `HOME` and `XDG_*` to temp directories. No wait over 20 s. The fake spawns a grandchild (`sleep`) in the group tests.

### Step 10: README and contrib (needs step 7)

Goal: section 9 text and the `contrib/feiyi.service` example lines.
Acceptance (AC 48): every item of section 9 is present; `rg -n "Claude Code and Codex" README.md` shows only intentional hits.
Constraints: stop-slop rules, no em dashes, state only what the code does. A tested OpenCode version appears only if the engineer ran it; otherwise "not yet verified against a real install". No measured memory figure unless measured.
## 8. Fake OpenCode for the integration tests

The daemon spawns `opencode serve`, picks the port and passes it on the command line, so the fake is a child process. It lives in `tests/e2e.rs` and uses the test binary itself as the server:

- `fn fake_opencode(dir, scenario, launcher: bool) -> PathBuf` writes `dir/fake-opencode-<scenario>.sh`. The script appends a line to `dir/opencode-spawns`, writes `$$` to `dir/opencode-pid`, dumps its variables to `dir/opencode-env` and `$OPENCODE_CONFIG_CONTENT` to `dir/opencode-config`, records its nice value (`awk '{print $19}' /proc/$$/stat`), `oom_score_adj`, the `Max file size` limit, its process group id (`ps -o pgid= -p $$`) and its working directory, then `exec <current_exe> --exact fake_opencode_server --ignored --nocapture` with `FAKE_OPENCODE_ARGS="$*"`, `FAKE_OPENCODE_SCENARIO` and `FAKE_OPENCODE_LOG=dir/opencode-requests`. With `launcher: true` the script is a wrapper that starts the real fake with `exec` through a second script, as the npm launcher does, so the group-kill test covers a launcher in front of the server.
- `#[test] #[ignore] fn fake_opencode_server()` returns at once when `FAKE_OPENCODE_ARGS` is unset. Otherwise it parses `--port`, builds a current-thread runtime, binds `127.0.0.1:port`, prints `opencode server listening on http://127.0.0.1:<port>`, spawns a grandchild `sleep 600` whose pid goes to `dir/opencode-grandchild`, and serves. In scenario `noisy` it writes 256 KiB to stdout and stderr right after the ready line.
- The server is a hand-rolled loop on `tokio::net::TcpListener`. Per request it logs one JSON line: method, path, query, decoded `directory` query, decoded `x-opencode-directory`, whether `authorization` was present, body.
- Routes: `GET /global/event` (chunked SSE, envelope shape), `GET /event` (404, or plain shape in `fallback`), `GET /provider`, `GET /config`, `POST /session`, `GET /session/{id}`, `GET /session/status`, `GET /session/{id}/message`, `POST /session/{id}/prompt_async` (204, then the script runs against the open stream), `POST /session/{id}/abort`, `POST /permission/{id}/reply`.
- Scenarios: `text` (busy, reasoning, text with a repeated update, tool running then completed, two `step-finish` parts one repeated, idle), `permission` (asks, waits for the reply route, completes or fails the tool by the reply), `permission_secret` (asks to read `auth.json`, and separately `external_directory`), `hang`, `abort_fails`, `error`, `die`, `drop`, `inuse_once`, `inuse_always`, `two_sessions`, `no_provider`, `slow_ack`, `gone`, `wrong_dir` (session exists but reports another directory), `foreign_session` (events for a session the daemon never created, including a `permission.asked`), `empty` (busy then idle with no parts, AC 35), `fallback` (`/global/event` 404, plain events on `/event`), `noisy`, `no_cost` (a `step-finish` with no `cost`).
- Rejected: a Rust server inside the test process (the daemon picks the port and spawns a process anyway).

## 9. README changes (AC 48)

| README place | Change |
|---|---|
| line 7 and the table header | Three providers. |
| new row after line 23 (`Codex`) | OpenCode: one shared `opencode serve` on 127.0.0.1, one SSE stream, per-request project directory, model list cached on disk. |
| line 25 `One CLI at a time` | Three CLIs; OpenCode model listing starts the server only when OpenCode is the active CLI; the old OpenCode process group is gone before the next CLI starts. |
| line 30 `Usage` | OpenCode tokens and cost per model from OpenCode's own per-step figures; free and local models show 0; "no cost reported" when OpenCode sent none; the per-chat total cost is not shown for OpenCode chats. |
| line 31 `Usage limits` | OpenCode excluded; a rate-limit error fails the turn. |
| line 34 `MCP servers` | OpenCode gets zilong-router only; the `feiyi` debug MCP server is not given to OpenCode; servers added in the app are not passed. |
| line 37 idle cost | Add `opencode serve` and the variables. Say it has not been measured, or give the measured figure. |
| lines 107, 222-223 install | Official script or `npm i -g opencode-ai`, then `opencode auth login` once. feiyi never stores API keys and never reads OpenCode's data directory (it holds transcripts and plaintext provider keys; the daemon only adds its path to the secret-guard list). `PASEO_OPENCODE_BIN` for a binary outside `PATH`. |
| settings table after line 246 | Five rows: `PASEO_OPENCODE_BIN`, `PASEO_OPENCODE_KEEP_WARM` (`true`), `PASEO_OPENCODE_IDLE_SECS` (`300`, 0 = never), `PASEO_OPENCODE_MAX_ACTIVE` (`auto`), `PASEO_OPENCODE_PORT` (unset; a port in use fails the start). |
| lines 249, 255, 260, 270 | Auto-compact and resume-after-limit do not apply. The prompt goes in the `system` field. The child gets an allowlisted environment only. |
| new subsection "OpenCode security" | Permissions: `ask` for bash, edit, write and webfetch; plan is read-only; bypass answers `once` but never `external_directory` or `doom_loop`, and every request is string-matched against the secret-path and secret-variable rules, which is not a sandbox. A guard plugin is deferred. The server password protects against other local users and browsers, not against the agent's own shells, which can read it; for real isolation run OpenCode under bwrap or as a separate uid. The `{file:}` key reference is unverified against a real install. |
| new subsection "What OpenCode lacks" | Waiting on usage limits, auto-compact, roles and sub-agents, slash commands, images (text arrives with a note), reasoning-effort picker, plan or limit windows, RTK, per-server MCP toggles, Paseo's tool bridge, the guard plugin. Cold start on every switch. Empty model picker until the first OpenCode turn when no cache exists (note text: "Start an OpenCode chat to load models"). OpenCode's own network traffic (providers, sharing) is outside feiyi's control; feiyi sets `OPENCODE_DISABLE_AUTOUPDATE=1`. |
| capacity guidance (near line 27) | The OpenCode server needs well over 64 pids; with `--pids-limit` use at least 256 until measured. |
| systemd and Docker notes (near line 219) | A systemd user unit has a short `PATH`: set `Environment=PATH=...` and `PASEO_OPENCODE_BIN=/abs/path`. In Docker, add the binary by bind mount or a derived image and keep `auth.json` on a volume. |
| line 329 and 383 | `agent_processes` lists the OpenCode server; source map gains `src/providers/opencode*.rs` and `src/http1.rs`. |
## 9. README changes (AC 48)

| README place | Change |
|---|---|
| line 7 and the comparison table header | Three providers: Claude Code, Codex, OpenCode. |
| new table row after line 23 (`Codex`) | OpenCode: Paseo has no equivalent row; feiyi runs one shared `opencode serve` on 127.0.0.1 with one SSE stream, per-request project directory, model list cached on disk. |
| line 25 `One CLI at a time` | Three CLIs. OpenCode model listing never starts OpenCode unless OpenCode is the active CLI. |
| line 30 `Usage` | OpenCode tokens and cost per model, taken from OpenCode's own per-step figures (not the LiteLLM list); free and local models show cost 0. |
| line 31 `Usage limits` | OpenCode excluded: a rate-limit error fails the turn. |
| line 34 `MCP servers` | zilong-router and feiyi are also given to OpenCode. |
| line 37 idle-cost sentence | Add `opencode serve` and the new keep-warm and idle variables. State that it is the heaviest of the three only if measured; otherwise say it has not been measured. |
| lines 222-223 install note | Install OpenCode with the official script or `npm i -g opencode-ai`, then `opencode auth login` once on the machine. feiyi never stores API keys. `PASEO_OPENCODE_BIN` for a binary outside `PATH`. |
| settings table after line 246 | Five rows: `PASEO_OPENCODE_BIN` (`opencode`), `PASEO_OPENCODE_KEEP_WARM` (`true`), `PASEO_OPENCODE_IDLE_SECS` (`300`, 0 means never), `PASEO_OPENCODE_MAX_ACTIVE` (`auto`), `PASEO_OPENCODE_PORT` (unset, a free port is chosen; a port in use fails the start). |
| lines 249, 255, 260, 270 | Auto-compact and resume-after-limit do not apply to OpenCode. System prompt goes in the `system` field. The secret strip applies to the OpenCode child, and `OPENCODE_CONFIG_CONTENT` carries the MCP keys, so tools that OpenCode runs can read them from their environment. |
| lines 277-321 (both MCP sections), 329 | OpenCode gets the two built-in servers through `OPENCODE_CONFIG_CONTENT`; servers added in the app are not passed. `agent_processes` lists the OpenCode server. |
| new short subsection "What OpenCode lacks" | No waiting for usage limits, no auto-compact, no company roles or sub-agents, no slash commands, no image attachments (the text arrives with a note), no reasoning-effort picker, no plan or limit windows, no Token Saver RTK, no per-server MCP toggles, no Paseo tool bridge. Names the cold-start cost on a switch, the empty model picker until the first OpenCode turn when no cache exists, and that OpenCode's own network traffic (provider calls, updates, sharing) is outside feiyi's control. States whether the tested OpenCode version enforced the server password, and says a local user on a shared machine can reach the port if it did not. |
| line 383 (source map) | Add `src/providers/opencode*.rs`. |

## 10. Test plan

CI jobs: unit = `cargo test --bins`; e2e = `cargo test --test e2e -- --test-threads=4`. Test names are the names the engineer uses.

| AC | Level | Test |
|---|---|---|
| 1 | unit | `providers::tests::only_known_providers_are_supported` (extended) |
| 2 | unit | `providers::tests::opencode_modes_and_default` |
| 3 | unit | `config::tests::opencode_defaults`; e2e `opencode_spawns_the_configured_binary` (fake path ran, log shows `serve --hostname 127.0.0.1 --port`) |
| 4 | e2e | `opencode_missing_binary_fails_the_turn_and_claude_still_works` (turn on opencode fails with name and install text, then a claude turn completes); unit `opencode::tests::missing_binary_message_names_it` |
| 5 | unit | `config::tests::opencode_defaults`; README grep in step 9 |
| 6 | e2e | `opencode_turn_streams_text_reasoning_tools_and_usage` (one spawn; neutral cwd is `home/opencode-cwd`; prompt only after `server.connected`, checked by request order in the log) |
| 7 | e2e | `opencode_two_projects_share_one_server_with_their_own_directories` (one spawn, per-request `directory` query equals `x-opencode-directory`, equals each cwd) |
| 8, 9 | unit + e2e | `opencode::tests::pick_port_*`; e2e `opencode_fixed_port_is_used` and `opencode_busy_fixed_port_fails_naming_it` |
| 10 | unit + e2e | `opencode::tests::port_race_stops_after_three_attempts`; e2e `opencode_port_race_retries_then_gives_up` (spawn counter 3, never 4) and `opencode_port_race_once_recovers` |
| 11 | unit + e2e | `opencode::tests::ready_timeout`, `push_tail_clips_at_2_kib`; e2e `opencode_exit_before_ready_reports_stderr_and_next_turn_restarts` |
| 12 | e2e | same test as AC 6 (request order) |
| 13 | e2e | `opencode_child_gets_agent_priority` (nice 10, `oom_score_adj` at least the daemon's, file size limit set) |
| 14 | unit + e2e | `opencode::tests::should_reap_boundaries`; e2e `opencode_idle_child_is_stopped_and_idle_zero_keeps_it` |
| 15 | e2e | `opencode_takes_its_turn_in_the_one_cli_queue` (claude, then opencode, then codex fake; FIFO order of completions; no sample has two CLI processes) |
| 16 | e2e | `opencode_group_is_gone_before_the_next_cli_starts` (reworded AC 16: old process group, including the fake's grandchild, gone within 2 s of the switch; the next CLI's first spawn happens after the `CliStopped` wake, checked by timestamps) plus unit `manager::tests::pump_waits_while_opencode_is_stopping` |
| 17 | unit + e2e | `manager::tests::may_start_table`; e2e `opencode_model_list_never_starts_the_server_while_another_cli_is_active` (cache served, no spawn; empty list and note without cache) |
| 18 | e2e | `opencode_max_active_one_queues_the_second_turn` (`PASEO_OPENCODE_MAX_ACTIVE=1`, two agents, the second waits) |
| 19 | unit | `opencode_events::tests::models_only_from_connected_or_api_sources` |
| 20 | unit + e2e | `opencode_events::tests::bad_cache_is_ignored`; e2e `opencode_model_cache_survives_restart_and_corrupt_file_is_rebuilt` |
| 21 | e2e | `opencode_no_provider_connected_fails_with_auth_login_text` (scenario `no_provider`; also not retried) |
| 22 | e2e | `opencode_unknown_or_slashless_model_fails_before_prompt_async` (log has no `prompt_async`) |
| 23 | unit + e2e | `opencode_events::tests::split_model_first_slash_only`; e2e checks the `prompt_async` body has `providerID: openrouter`, `modelID: anthropic/claude-x` |
| 24 | e2e | `opencode_modes_send_agent_and_bypass_allows_without_a_prompt` |
| 25 | e2e | `opencode_new_agent_creates_a_session_in_its_directory` (SessionStarted persisted as `sessionId`) |
| 26 | e2e | `opencode_resumes_a_stored_session_and_reports_a_missing_one` (scenario `gone`: failure text says "not found", `agents.json` keeps the stored id, no `POST /session`) |
| 27 | e2e | `opencode_sends_the_system_prompt_only_when_set` (daemon started with `PASEO_DEFAULT_SYSTEM_PROMPT` empty and non-empty) |
| 28 | unit + e2e | `opencode_events::tests::text_updates_emit_only_new_suffix`; e2e asserts the stored timeline has the text once |
| 29 | unit + e2e | `opencode_events::tests::tool_parts_update_one_row`; e2e asserts one `tool_call` row by `callId`, status `completed` |
| 30 | unit + e2e | `opencode_events::tests::busy_then_idle_once`; e2e asserts `turn_started` once then `turn_completed` once |
| 31 | unit + e2e | `opencode_events::tests::other_sessions_are_ignored`; e2e `opencode_two_agents_streaming_at_once_do_not_mix` |
| 32 | e2e | `opencode_stop_aborts_and_cancels` (abort route called, `turn_canceled`, no completed or failed) |
| 33 | e2e | `opencode_stop_while_idle_is_a_no_op` (no abort request in the log, no error) |
| 34 | unit + e2e | `opencode_events::tests::session_error_fails_with_text_unchanged`; e2e `opencode_session_error_fails_the_turn` |
| 35 | e2e | `opencode_empty_turn_goes_through_the_retry_path` (scenario `empty`) (`PASEO_RETRY_MAX=1`, second prompt is sent) |
| 36 | e2e | `opencode_permission_prompt_allow` (agent shows the request, approve posts `once`) |
| 37 | e2e | `opencode_permission_deny_continues_and_tool_fails` |
| 38 | e2e | `opencode_cancel_and_server_death_clear_pending_permission` (resolved event broadcast, late approve ignored) |
| 39 to 42 | unit + e2e | `usage::tests::opencode_step_*`, `opencode_events::tests::step_finish_*`; e2e reads the usage report card `opencode:<model>` and checks tokens and cost |
| 43 | unit + e2e | `mcp::tests::opencode_config_zilong_uses_a_file_reference`; e2e reads `dir/opencode-config` and `dir/opencode-env` and asserts no bearer value appears in either |
| 44 | dropped for OpenCode | `mcp::tests::opencode_config_never_has_the_feiyi_server` (replaces AC 44) |
| 46 | e2e | `opencode_never_writes_the_users_config_dir` (mtimes and file list of the temp `XDG_CONFIG_HOME`, `XDG_DATA_HOME` and `HOME/.config/opencode` equal before and after) |
| 45 | unit + e2e | `mcp::tests::opencode_config_without_mcp_has_permission_only` (relaxed AC 45: config always present, no MCP entries) |
| 47 | unit + e2e | `mcp::tests::opencode_env_allowlist`, `opencode::tests::redact_*`, `opencode::tests::status_has_no_secret`; e2e `opencode_child_has_only_allowlisted_variables_and_the_log_has_no_secret` (env dump equals the allowlist subset plus the three OpenCode variables; `daemon.log`, `daemon_status` and `agent_processes` lack the password and any bearer value) |
| 48 | review | README checklist in step 10 |
| edge: server dies | e2e | `opencode_server_death_mid_turn_fails_the_turn_and_next_turn_restarts` |
| edge: SSE drop | e2e | `opencode_stream_drop_reconnects_and_finishes_the_turn` (scenario `drop`; and a unit test of `backoff`) |
| edge: abort fails | e2e | `opencode_failed_abort_cancels_locally_and_next_turn_aborts_first` |
| edge: non-ASCII dirs | e2e | `opencode_directory_with_unicode_spaces_hash_and_ampersand_arrives_intact` (accented, CJK, emoji; space, `#`, `&`) |
| edge: restart mid-turn | e2e | `opencode_daemon_restart_resumes_by_session_id` (kill daemon, child gone, restart, send, `prompt_async` on stored id) |
| edge: prompt timeout | e2e | `opencode_slow_prompt_ack_is_not_sent_twice` (scenario `slow_ack`; exactly one user message) |
| edge: images | e2e | `opencode_image_attachment_sends_text_and_a_note` |
| edge: provider switch | e2e | `switching_provider_to_opencode_maps_mode_and_drops_session` |
| new AC 49 (stream drop) | e2e | `opencode_stream_drop_reconnects_and_finishes_the_turn`; also `opencode_fallback_event_path_when_global_is_404` (scenario `fallback`) |
| new AC 50 (permission hardening) | unit + e2e | `opencode_events::tests::permission_*`; e2e `opencode_bypass_rejects_external_directory_and_secret_reads` (scenario `permission_secret`: reject posted, no prompt), `opencode_bypass_applies_only_to_the_live_bypass_turn`, `opencode_events_for_foreign_sessions_get_no_reply_and_no_usage` (scenario `foreign_session`) |
| new AC 51 (process group) | e2e | `opencode_group_dies_on_idle_reap`, `opencode_group_dies_on_switch_to_claude`, `opencode_group_dies_on_daemon_shutdown`, each with the plain fake and the launcher-style fake, asserting the grandchild pid is gone; `opencode_stale_pid_file_is_swept_at_start`; `opencode_output_over_64_kib_does_not_block_the_child` (scenario `noisy`) |
| new AC 52 (redaction) | unit + e2e | covered by the AC 47 row |
| new AC 53 (directory binding) | unit + e2e | `opencode_resume_with_a_different_session_directory_fails` (scenario `wrong_dir`); `opencode_hostile_ids_are_rejected_before_any_request` (stored session id `../x`, `a%2fb`, NUL, 65 characters: no request in the log); `opencode_directory_containing_a_percent_sequence_arrives_intact_or_is_refused` |
| edge: no cost | unit + e2e | `usage::tests::opencode_no_cost_reported_card`; e2e scenario `no_cost` |
| edge: capacity | unit | `opencode::tests::rss_feeds_capacity_observe` (pure function that sums server plus descendants) |
| edge: D4 note | e2e | `opencode_model_list_note_text_when_no_cache_and_not_active` (asserts the exact text "Start an OpenCode chat to load models") |

Property-style tests use deterministic loops, no new dev-dependency (section 14).

## 11. Failure-mode table

| Step | What can fail | Detection | Behaviour | Test |
|---|---|---|---|---|
| spawn | binary missing | `binary_available` false, or spawn ENOENT | turn fails with install text; other CLIs unaffected | `opencode_missing_binary_*` |
| spawn | fixed port busy | pre-bind fails | fail naming port and variable, no spawn, no other port | `opencode_busy_fixed_port_*` |
| spawn | chosen port taken in the gap | child exits before ready with in-use text | new port, at most 3 attempts total | `opencode_port_race_*` |
| ready | no "listening on" in 30 s, or early exit | `wait_ready`, child exit | kill, fail with last 2 KiB of stderr, next turn starts again | `opencode_exit_before_ready_*` |
| stream | `server.connected` never arrives | 30 s wait | kill, fail, restart on next turn | unit `ready_timeout` |
| stream | `/global/event` returns 404 | `Err("HTTP 404")` | fall back to `/event`, warn that other projects' events may be missed | e2e fallback scenario |
| stream | connection drops | read error or EOF | reconnect 1 s doubling to 10 s; status check, reconcile | `opencode_stream_drop_*` |
| stream | down for 60 s | timer in the SSE task | fail active turns, kill child | unit on the timer helper |
| session | stored id gone | `GET /session/{id}` 404 | fail "session not found", keep the stored id, no new session | `opencode_resumes_*` |
| prompt | `prompt_async` HTTP error | status not 2xx | remove the turn, fail with the body text clipped | e2e error scenario |
| prompt | `prompt_async` times out | transport timeout | `delivered()` check on messages; resend only if absent | `opencode_slow_prompt_ack_*` |
| turn | `session.error` | event | `TurnFailed` with OpenCode's text; limit text is not waited out | `opencode_session_error_*` |
| turn | server exits mid-turn | child exit | `TurnFailed("OpenCode server exited" + stderr tail)`; permissions cleared; slot freed | `opencode_server_death_*` |
| turn | late event after the turn ended | no turn found | dropped | unit `idle_before_busy_is_ignored` |
| abort | abort request fails | HTTP error | local `TurnCanceled`; `abort_retry` flag; next turn aborts first | `opencode_failed_abort_*` |
| abort | no idle after a good abort | 10 s timer | emit `TurnCanceled` anyway | unit on the timer helper |
| permission | answer after the turn ended | id not in the pending set | ignored, no POST, no error | `opencode_cancel_and_server_death_*` |
| permission | reply route 404 | HTTP 404 | one retry on the legacy route | unit on the path builder |
| usage | missing token or cost field | `as_u64` is `None` | counts as 0 | `step_finish_missing_fields` |
| usage | repeated `step-finish` | part id in the seen set | counted once | `step_finish_dedupes_by_part_id` |
| models | provider list call fails | HTTP error | list error to the app, cache kept | e2e |
| models | cache file corrupt or write fails | parse fails or write errors | ignore and rebuild; write error logged, not fatal | `opencode_model_cache_*` |
| queue | next CLI starts while OpenCode still has a process | none expected | `hand_machine_to` blocks, then stops, before the next start | `opencode_takes_its_turn_in_the_one_cli_queue` |
| shutdown | daemon killed | none | child dies with it (`PDEATHSIG`); next start cannot reuse a port it does not own | `opencode_daemon_restart_*` |
| config | bad `PASEO_OPENCODE_PORT` text | `parse_port` | warn and pick a free port | unit |
| spawn | grandchild or launcher outlives the leader | group check after `child.wait()` | `killpg` SIGTERM, 3 s, SIGKILL, again after wait; `CliStopped` only when the group is gone | `opencode_group_dies_*` |
| spawn | stale child from a crashed daemon | pid file plus `/proc/<pid>/cmdline` is `opencode serve` | kill its group at start; never attach | `opencode_stale_pid_file_is_swept_at_start` |
| spawn | child output fills a pipe | child blocks | readers drain for the life of the child | scenario `noisy` |
| start | password sent too early | n/a by construction | `Client` is built after the ready line with the child alive | unit |
| ids | hostile session or request id | `valid_id`, `encode_segment` fail | no request sent; turn fails with a message | `opencode_hostile_ids_*` |
| session | session belongs to another directory | `directory` differs from `cwd` | turn fails, nothing sent | `opencode_resume_with_a_different_session_directory_fails` |
| stream | event for an unknown session, or envelope directory mismatch | not in `session_agent`, or directory differs | dropped; no prompt, no reply, no usage | `opencode_events_for_foreign_sessions_*` |
| permission | request names a secret path or variable, or is `external_directory` or `doom_loop` | `permission_verdict` | reject, in bypass too | `opencode_bypass_rejects_*` |
| config | `{file:}` not supported by the real binary | real-binary test or a `session.error` | zilong not injected, one log line, key never in a variable | real-binary test (manual) |
| status | stream silent with an active turn | `lastEventSecs` above `PASEO_STALL_SECS` | warning in `daemon_status` | step 8 test |
| capacity | the server grows | `rss_mb` into `observe()` | `auto` capacity falls | unit |

## 12. Open risks and what cannot be verified without a real OpenCode install

Nobody ran OpenCode while planning. The fake server proves the daemon's own logic against the shapes in this plan, not that OpenCode speaks them. For the final report, these are unverified:

1. Stream path and scope: that `GET /global/event` exists in 1.x, wraps events as `{directory, payload}`, and carries events of every directory (D3). If not, multi-project use degrades to the neutral directory's events only. Real check: two agents in two directories at once.
2. The model filter: AC 19 says "connected or source is api". If `source: "api"` marks every catalog provider on a real server, the list will be huge. The fix is one function, `build_models`. Real check: compare the list with `opencode models`.
3. Event shapes: `permission.asked` properties (`id`, `sessionID`, `permission`, `patterns`, `metadata`), `message.part.delta`, `step-finish` token and cost fields, `session.status` types, and the error name `MessageAbortedError`. Older 1.x emits `permission.updated`, which this plan does not handle.
4. Routes: the permission reply route and its legacy fallback; `GET /session/status`; `prompt_async` returning 204.
5. The "listening on" line and the in-use error text (`EADDRINUSE`, "address already in use"). A different text turns the AC 10 retry into a plain failure with stderr shown.
6. `OPENCODE_SERVER_PASSWORD` enforcement and the `opencode` basic-auth username.
7. `directory` decoding: the server may decode the query value twice (URL parser, then `decodeURIComponent`). A cwd containing a literal `%41`-style sequence could then arrive altered. The test covers a path with spaces, `#`, `&`, accents, CJK and emoji only.
8. Whether `OPENCODE_CONFIG_CONTENT` accepts the `mcp` `remote` shape with `headers`, and that a bad entry does not stop the server.
9. Resident memory of one `opencode serve` with one session (open question 5) and the cold-start time on a 1 GB machine. The lead decides whether `PASEO_AGENT_MB` guidance changes.
10. Which OpenCode version range works (open question 3).
11. The app side: provider icon fallback, danger styling for `bypassPermissions`, and whether the app sends `opencode:<model>` ids when switching provider (assumed from the Codex precedent).
12. Whether OpenCode's tool shells inherit `OPENCODE_CONFIG_CONTENT`. If they do (likely), a tool command can read the MCP keys. The README says so.
13. D4 trade-off: an empty OpenCode model picker until the first OpenCode turn on a fresh install. The lead may prefer to allow listing at no active CLI and accept the two-process race; that needs a one-time arbitration, which this plan does not design.

One end-to-end test against the real binary, `#[ignore]`d and run by hand (`cargo test --test e2e -- --ignored opencode_real_binary`), is part of step 9: it runs one turn with a free model and checks `turn_completed`. It covers items 1, 3, 4, 5 and 8 once a human runs it.


Added after review (lead decision 10):

14. The `/provider` response shape: `models` may be an object keyed by id or an array, and `source` and `connected` semantics may differ. Test fixtures are marked "shape unverified" and cover both forms.
15. The `prompt_async` body: field names `agent`, `model`, `system`, `parts`, and whether a `system` field is accepted.
16. `opencode serve` flags: `--hostname`, `--port`, and whether `--port 0` works and the ready line prints the bound port. Until confirmed the plan uses the free-port pick (L6).
17. Whether the server sends `server.heartbeat` and how often. The plan does not rely on it (no read timeout).
18. What abort does to a pending permission request. The plan clears its own pending set first, so a late answer is ignored either way.
19. Whether the password is visible in tool shells. The plan assumes yes (the child's variables are inherited), and the README says so.
20. The `permission` and `agent.plan.permission` keys in `OPENCODE_CONFIG_CONTENT`, and whether `ask` is the right value name.
21. Whether `{file:/abs/path}` substitution works inside a header value of an `mcp` entry (L2).
22. The launcher: whether `opencode serve` run through the npm shim leaves a child that outlives its parent. The group kill covers it; the launcher-style fake tests the shape, not the real shim.

The ignored real-binary test (`opencode_real_binary`) runs one turn against a real install and prints the version, the first SSE event names and the `/provider` shape for the engineer to compare with the fixtures. It is a release gate together with the measurement of `opencode serve` RSS, pids and threads on a 1 GB machine.
## 13. Pre-mortem

Assume it shipped and broke. The five likeliest causes:

1. Event shapes differ from the plan, so no text appears or turns never end. Prevention: unknown shapes are skipped; a turn also finishes through the post-reconnect status check and the stall watchdog (`PASEO_STALL_SECS`); the real-binary test; the README states the tested version. Detection in production: `agent_processes` shows `activeTurns` with no events.
2. Two CLIs run at once after the three-way change (a missed two-way branch, or `codex_may_start` left as `!= Some("claude")`). Prevention: `hand_machine_to` is the single stopper, `may_start` is pure and table-tested, the PR greps for remaining `"codex"` comparisons, the queue e2e samples child pids.
3. OpenCode turns routed to the Claude pool because `cli_of` defaults to Claude. Prevention: `is_supported` flips only in step 6 together with `cli_of`; unit test for `cli_of("opencode")`; e2e shows no Claude process for an OpenCode agent.
4. Daemon secrets, the server password or an MCP key leak through the child's variables, the config string, a log line or a status JSON. Prevention: `env_clear` plus an allowlist, the key in a 0600 file referenced by `{file:}`, `redact` on every error and tail, status tests that look for the values, an e2e that diffs the env dump against the allowlist. The password still reaches the agent's own shells, which the README states.
5. Orphaned or stuck `opencode serve` or its grandchildren (launcher shim, crash, kill that misses the group). Prevention: `process_group(0)`, group SIGTERM then SIGKILL (also after `wait`), `CliStopped` gating the next CLI, `PDEATHSIG`, a pid file sweep at start, e2e with a grandchild and a launcher-style fake for idle, switch and shutdown.

## 14. Invariants for QA property tests

Deterministic loops with a xorshift generator; no new dev-dependency.

1. For any partition of a part's text into `updated` and `delta` events, with repeats, the concatenated `assistant_message` text equals the final text. Same for reasoning.
2. The booked total of N `step-finish` parts equals the sum over distinct part ids, in any order and with any number of repeats; booked cost never exceeds the sum of reported costs.
3. `percent_encode` output is ASCII with no space, CR or LF, and decoding returns the input, for any string including NUL, newline, RTL marks, emoji.
4. `ChunkDecoder` and `SseParser` output does not depend on how the byte stream is split.
5. For any event sequence, a `Tracker` yields at most one terminal step (`Idle`, `Failed`, `Aborted`); after it, nothing.
6. `Tracker` yields nothing for events of other sessions, for any interleaving.
7. `split_model(format!("{p}/{m}"))` returns `(p, m)` for any `p` without `/` and non-empty `m`.
8. After any sequence of `hand_machine_to(cli)` calls, exactly one adapter is allowed to start (`set_allowed`) and the others are shut down.
9. No log line produced by the adapter contains the password, a bearer key or the config text, for any input.
10. `should_reap` is false whenever keep-warm is on, idle is 0, or a turn is active.
11. After `TurnFailed` or `TurnCanceled` no `TurnCompleted` follows for the same turn.

12. After any sequence of `run_turn`, `abandon`, `reap`, `shutdown` and exits, no process of an earlier generation survives longer than 3 s plus the SIGKILL, and `CliStopped` is sent once per generation.
13. For any hostile string (path traversal, `%2f`, NUL, CR, LF, 10 KiB) given as a session id, permission id or cwd, no request is written to the socket.
14. For any `permission.asked` with a secret-path or secret-variable match, or `external_directory` or `doom_loop`, the verdict is `Reject` in every mode.
15. No request or reply is made for a session absent from `session_agent`, for any event sequence.
## 15. Edge-case checklist (feiyi-edge-cases), answered for this plan

| Group | Answer |
|---|---|
| Inputs: empty, one, max, over | Empty prompt follows the manager's rule, nothing special. Long prompt is one request body, no daemon limit, 30 s timeout; the response body cap is 16 MiB, an SSE event cap 8 MiB (dropped, logged at debug). Empty model list handled (AC 21). Handled by `opencode_no_provider_*`, unit cap tests. |
| Inputs: duplicates | Repeated events: text by emitted length, tools by status change, `step-finish` by part id. Handled by invariants 1 and 2. |
| Inputs: Unicode and odd strings | Directory and path segments are percent-encoded; NUL and newlines cannot reach a header. `cwd` is a Rust `String`, so non-UTF-8 paths cannot reach the adapter (N/A by type). Handled by the unicode-directory e2e and invariant 3. |
| Inputs: malformed or missing fields | Missing numbers are 0, unknown shapes skipped, bad JSON or SSE lines logged at debug and skipped. Handled by the step 4 tests. |
| State: first run | No cache, no config content, no session: all handled (AC 17, AC 25, AC 45). |
| State: older data | The cache file and `Sample::Step` are new; an unknown ledger variant is never written to disk (the ledger stores `Counters`). N/A. |
| State: crash or restart mid-operation | Child dies with the daemon; stored session id resumes; the running turn ends failed through the existing restart path. Handled by `opencode_daemon_restart_*`. |
| State: partial failure | Session created but prompt fails: id is stored, next turn resumes. Spawn succeeds but stream fails: child killed. Handled by the failure table. |
| State: retry safety | `prompt_async` retry is guarded by `delivered()`; permission reply on a cleared request does nothing; abort twice is a no-op. Handled by `opencode_slow_prompt_ack_*`. |
| Time and concurrency: two callers | Two agents on one server: routing by session id (AC 31). Double send in one chat uses the manager's combine rule. Two `ensure_started` callers serialise on `start_lock`. |
| Time: timeouts | 30 s on every call, 5 s on abort, 30 s ready, 30 s stream connect, 60 s dead stream. |
| Time: clock, ordering | The reconcile filter compares server timestamps with the daemon's clock on the same machine; late and out-of-order events are handled by the idle-needs-busy rule and per-turn state. Clock jumps could widen or narrow the 2 s slack in the reconcile filter; the filter only decides which messages to re-read, and re-reading is idempotent. |
| Resources: disk | Only the cache file is written; failure logged and ignored. |
| Resources: large input | Timeline items clipped to 16 KiB by `tools::clip`; message list reads capped at 16 MiB. |
| Resources: dependency slow or garbage | Timeouts, `Err` strings, skipped events. |
| Resources: unbounded growth | Per-turn tracker maps are bounded (512 parts, 256 tools, 256 steps, 64 stashed messages); SSE event 1 MiB and body 16 MiB caps enforced while reading; stderr tail 2 KiB; stdout and stderr drained so pipes never fill. |
| Resources: smallest machine | One extra child, inside the one-CLI queue, with the agent OOM score and nice level. Memory unmeasured (section 12 item 9). |
| Permissions and trust | Loopback only, random per-launch password sent only after the ready line, `directory` taken from the stored agent record and canonicalised, session ids and request ids validated and encoded, sessions bound to their directory, foreign sessions ignored, env allowlist, no secret in the config string, permission block of `ask`, bypass rejects `external_directory`, `doom_loop` and anything the guard matchers flag. Remaining exposure in section 17. |
| UI: empty, loading, error, offline, disabled | Empty list with note (AC 17); loading is the normal cold-start state; errors are failed turns with the texts of the spec; an unavailable provider shows as unavailable; `enabled:false` already works through `ProviderOverrides`. The app was not inspected (section 12 item 11). |
| UI: slow response, repeated taps, leaving mid-request | Repeated stop is a no-op; repeated send combines; the manager owns state, so leaving the screen changes nothing. |

## 16. Rollout and rollback

Rollout: merge steps in order; CI must be green on `unit` and `e2e` after each. The provider is inert until a user installs OpenCode: with the binary missing it lists as unavailable and nothing spawns. No data migration, no new persistent state except `opencode-models.json` and ledger entries under provider `opencode`. Release notes mention the five variables. Then the lead's own daemon runs the 30-day metric from the spec. Smoke test after deploy (per the deploy gate): `list_available_providers` shows OpenCode, one chat on a cheap connected model completes, stop works, the Usage screen shows the card, `agent_processes` shows the server pid and it disappears after a switch to Claude.

Rollback: revert the merge commit; the pid file and `opencode-zilong.key` are inert files under the state dir and can be deleted. Agents saved with `provider: "opencode"` in `agents.json` would then fail to load as supported; before reverting on a daemon that has such agents, switch them to Claude or Codex with `set_agent_model_request`, or archive them. The ledger keeps the `opencode` rows harmlessly. A softer off switch without a revert: `providers.opencode.enabled=false` through `set_daemon_config`, or leave the binary off `PATH`.

## 17. Assessments handed over by the lead

### Devops infrastructure assessment (findings applied)

- No `build.yml` change: the existing `cargo test --bins` and `cargo test --test e2e` cover everything, and the fake OpenCode needs only `sh`, `awk`, `ps` and `sleep`, present on `ubuntu-latest`.
- Capacity: the OpenCode server plus its descendants feeds `observe()` (step 7, step 8) so `auto` capacity reacts to its real size. `slots("opencode")` on `auto` may under-allow because it reuses the Claude-sized figure; accepted.
- Monitoring: `debug_status` fields, `add_proc_info` enrichment (descendants, rssMb, threads, fds), a one-time `opencode --version` log, and a stall warning in `daemon_status`.
- Packaging notes go to the README and `contrib/feiyi.service`: pids-limit of at least 256 until measured, a systemd `PATH` and absolute `PASEO_OPENCODE_BIN`, Docker binary by bind mount or derived image, `auth.json` on a volume, and that feiyi never reads OpenCode's data directory.
- Release gate: measure `opencode serve` RSS, pids and threads on a 1 GB machine with one session before release. Not a risk to accept; a blocker for the release, not for the merge.

### Security assessment (findings applied)

- Child variables are an allowlist; provider keys are not passed (L4).
- The zilong key lives in a 0600 file referenced with `{file:}`; the debug MCP server is not passed (L2).
- Permissions: `ask` block, read-only plan, bypass limited to live bypass turns, `external_directory` and `doom_loop` always rejected, guard matchers on every request, `auth.json` in `SECRET_PATHS` (L3). The matchers are string matching and not a sandbox; a guard plugin is deferred.
- HTTP hardening in `http1.rs` and the SSE reader; request line built from fixed text plus encoded values (security item 7).
- Ids, cwd and directory binding (L7); redaction (L8).
- Process containment: own group, group kill, pid file sweep, `PDEATHSIG` as a second measure (L5).
- Accepted exposure: the server password and the allowlisted variables are visible to the agent's own shells. The password defends against other local users and browsers, not against the agent. Upgrade path: bwrap or a separate uid.
## 18. Report back items for the lead

Done criteria for the build: all steps merged, CI green. To be reported as not verified: everything in section 12. Decisions applied from the lead are L1 to L10 (section 1). The only lead decision not applied as written: L6's preference for `--port 0`; the unverified list does not allow it, so the plan uses the free-port pick with 3 attempts, which L6 names as the fallback. Planner decisions the lead may want to reverse: D2 (extra files), D3 (global stream), D4 (listing only when OpenCode is active), D12 (bypass id).
