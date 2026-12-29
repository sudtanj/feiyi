//! One shared `agy acp` for every Antigravity agent in every project.
//!
//! The daemon spawns `agy acp` in its own process group and speaks JSON-RPC 2.0 over its stdio,
//! one object per line (the transport of `codex.rs`). One process holds a session per agent;
//! `session/update` notifications are routed by session id and applied only while that agent's
//! prompt is open. The group is killed as a whole, descendants included. It starts on first use
//! and stops after `antigravity_idle` with no running turn; idle kill is the only memory control.

use super::antigravity_events::{self as events, Readback, Stop, Timeouts, Update, UsageBook, Verdict};
use super::proc::{descendants, group_gone, group_rss_kb, kill_group_with, kill_pids, push_tail, start_time, sum_rss_mb, sweep_stale};
use super::{tools, AgentSpec, EventTx, ProviderEvent};
use crate::config::Config;
use crate::usage::Sample;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::future::Future;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Notify};

const KILL_GRACE: Duration = Duration::from_secs(3);
const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
const READBACK_WAIT: Duration = Duration::from_secs(2);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const START_WAIT: Duration = Duration::from_secs(10);
const TAIL_MAX: usize = 2048;
const LINE_MAX: usize = 8 * 1024 * 1024;
const STDERR_LINE_MAX: usize = 8192;
const MAX_TOOLS: usize = 256;
const MAX_PERMS: usize = 64;
const TIMED_OUT: &str = "timed out";
const PID_FILE: &str = "antigravity.pid";
const MODELS_FILE: &str = "antigravity-models.json";
const USAGE_FILE: &str = "antigravity-usage.json";
const WARM_DIR: &str = "antigravity-warm";
const BLOCKED: &str = "Antigravity is stopped while another CLI is active";

/// One line for the stdin writer, with an optional channel for the outcome of the write.
type Frame = (String, Option<oneshot::Sender<bool>>);

/// Requests waiting for their response, by id. Ids only grow, also across processes.
#[derive(Default)]
struct Pending {
    next: u64,
    waiting: HashMap<u64, oneshot::Sender<Result<Value, String>>>,
}

impl Pending {
    fn new() -> Pending {
        Pending::default()
    }

    fn register(&mut self) -> (u64, oneshot::Receiver<Result<Value, String>>) {
        self.next += 1;
        let (tx, rx) = oneshot::channel();
        self.waiting.insert(self.next, tx);
        (self.next, rx)
    }

    /// False when nothing waits for `id` (unknown, or already answered).
    fn resolve(&mut self, id: u64, result: Result<Value, String>) -> bool {
        match self.waiting.remove(&id) {
            Some(tx) => {
                let _ = tx.send(result);
                true
            }
            None => false,
        }
    }

    fn forget(&mut self, id: u64) {
        self.waiting.remove(&id);
    }

    fn fail_all(&mut self, why: &str) {
        for (_, tx) in self.waiting.drain() {
            let _ = tx.send(Err(why.to_string()));
        }
    }

    fn len(&self) -> usize {
        self.waiting.len()
    }
}

struct Proc {
    stdin: mpsc::UnboundedSender<Frame>,
    kill: Option<oneshot::Sender<()>>,
    generation: u64,
    pid: u32,
    /// The directory the process was started in (plan S-4).
    cwd: String,
    /// Started by keep-warm and not used by a turn yet: its directory is a private empty one, not a project.
    warm: bool,
    started_at: String,
}

/// An agent's running turn, from the moment `run_turn` registers it until one terminal event.
struct Turn {
    serial: u64,
    session: String,
    cwd: String,
    /// The app's mode when the turn started; a mode change applies to the next turn (D17).
    mode: String,
    /// True from the `session/prompt` frame until its answer: the only time updates apply (D2).
    accepting: bool,
    cancel: bool,
    prompt_id: Option<u64>,
    /// Wakes the startup stages of `run_turn` when the turn is cancelled.
    stage: Arc<Notify>,
    /// Wakes the open permission requests of the turn when it is cancelled or ends.
    perm_cancel: Arc<Notify>,
    /// callId -> (name, detail) of the start row, which later updates are merged into.
    tools: HashMap<String, (String, Value)>,
}

impl Turn {
    fn new(mode: &str) -> Turn {
        Turn { serial: 0, session: String::new(), cwd: String::new(), mode: mode.to_string(), accepting: false, cancel: false, prompt_id: None, stage: Arc::new(Notify::new()), perm_cancel: Arc::new(Notify::new()), tools: HashMap::new() }
    }

    fn begin_prompt(&mut self) {
        self.accepting = true;
    }

    fn end_prompt(&mut self) {
        self.accepting = false;
        self.prompt_id = None;
    }
}

#[derive(Default)]
struct Caps {
    load_session: bool,
    mcp_http: bool,
}

#[derive(Default)]
struct State {
    proc: Option<Proc>,
    /// The group was told to stop and is not confirmed gone yet.
    stopping: bool,
    generation: u64,
    next_serial: u64,
    pending: Pending,
    /// Sessions the running process knows (new or loaded since it started).
    loaded: HashSet<String>,
    /// Session of each agent with a turn in progress.
    session_agent: HashMap<String, String>,
    session_model: HashMap<String, String>,
    session_mode: HashMap<String, String>,
    /// The last mode a `current_mode_update` reported, per session.
    mode_seen: HashMap<String, String>,
    turns: HashMap<String, Turn>,
    perms: HashSet<String>,
    usage: UsageBook,
    caps: Caps,
    models: Option<Value>,
    /// The model list was rebuilt from a `session/new` of this run.
    models_fresh: bool,
    version: Option<String>,
    last_activity: Option<Instant>,
    stall_warned: bool,
    /// Set while another CLI is active: nothing may start the process.
    blocked: bool,
    /// A hung cancel left a turn behind: stop the group once no turn is left.
    kill_when_idle: bool,
    /// The stderr tail, redacted when pushed.
    tail: String,
    last_exit: Option<String>,
}

struct Inner {
    cfg: Config,
    timeouts: Timeouts,
    events: EventTx,
    start_lock: tokio::sync::Mutex<()>,
    version_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct Antigravity {
    inner: Arc<Inner>,
}

enum End {
    Completed,
    Canceled,
    Failed(String),
}

enum Asked {
    Answer(bool),
    Cancelled,
    Expired,
}

#[derive(Debug)]
pub enum Line {
    Text(Vec<u8>),
    TooLong(usize),
}

#[derive(Debug)]
pub enum AbortAction {
    KillGroup,
    EndTurnOnly,
}

fn touch(st: &mut State) {
    st.last_activity = Some(Instant::now());
    st.stall_warned = false;
}

/// Idle kill only: the idle limit passed with no turn and no open permission request.
fn should_reap(idle: Duration, limit: Duration, turns: usize, perms: usize) -> bool {
    !limit.is_zero() && turns == 0 && perms == 0 && idle >= limit
}

/// Whether a `/proc/<pid>/cmdline` is `<bin or agy> acp`, run directly or through `sh` or `node`.
fn is_agy_acp(cmdline: &[u8], bin: &str) -> bool {
    let name = bin.rsplit('/').next().unwrap_or(bin).as_bytes();
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    args.windows(2).any(|w| {
        let program = w[0].rsplit(|b| *b == b'/').next().unwrap_or_default();
        w[1] == b"acp" && !program.is_empty() && (program == name || program == b"agy")
    })
}

fn validate_cwd(cwd: &OsStr) -> Result<(), String> {
    let text = std::str::from_utf8(cwd.as_bytes()).map_err(|_| "the working directory is not valid UTF-8".to_string())?;
    if text.is_empty() || text.contains('\0') || !Path::new(text).is_absolute() || !Path::new(text).is_dir() {
        return Err(format!("the working directory {:?} is not an existing absolute directory", crate::util::truncate(text, 200)));
    }
    Ok(())
}

/// With one slot, a process started in another directory is replaced between turns (plan S-4).
fn needs_cwd_restart(max_active: usize, running_turns: usize, spawn_cwd: Option<&str>, cwd: &str) -> bool {
    max_active == 1 && running_turns == 0 && spawn_cwd.is_some_and(|c| c != cwd)
}

/// Whether the running process must be replaced for a turn in `cwd`. A keep-warm process sits in an
/// empty private directory: the first turn adopts it instead of paying a cold start, and from then
/// on it counts as started in that turn's directory.
fn restart_for(proc: Option<&mut Proc>, max_active: usize, running_turns: usize, counts_me: bool, cwd: &str) -> bool {
    match proc {
        Some(p) if p.warm && counts_me => {
            p.warm = false;
            p.cwd = cwd.to_string();
            false
        }
        Some(p) => needs_cwd_restart(max_active, running_turns, (!p.warm).then_some(p.cwd.as_str()), cwd),
        None => false,
    }
}

/// One line, at most `max` bytes kept. A longer one is read through its newline and reported by
/// length only. None at end of input.
async fn read_line_capped<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> std::io::Result<Option<Line>> {
    let mut kept = Vec::new();
    let mut total = 0usize;
    let mut any = false;
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            break;
        }
        any = true;
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(at) => (at, true),
            None => (chunk.len(), false),
        };
        if total + take <= max {
            kept.extend_from_slice(&chunk[..take]);
        } else {
            kept = Vec::new();
        }
        total += take;
        r.consume(take + usize::from(done));
        if done {
            break;
        }
    }
    Ok(match (any, total > max) {
        (false, _) => None,
        (true, true) => Some(Line::TooLong(total)),
        (true, false) => Some(Line::Text(kept)),
    })
}

/// A session update changes agent state only while its turn's prompt is open (D2).
fn update_applies(turn: Option<&Turn>) -> bool {
    turn.is_some_and(|t| t.accepting)
}

/// A prompt that does not return after `session/cancel` (D8).
fn abort_action(turns: usize) -> AbortAction {
    if turns == 1 {
        AbortAction::KillGroup
    } else {
        AbortAction::EndTurnOnly
    }
}

async fn with_timeout<T>(method: &str, limit: Duration, fut: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(limit, fut).await.unwrap_or_else(|_| Err(format!("Antigravity {method} {TIMED_OUT}")))
}

/// The mode id `agy` knows for an app mode. Bypass is the default mode plus auto-allow here.
fn acp_mode(app_mode: &str) -> &'static str {
    match app_mode {
        "acceptEdits" => "accept-edits",
        "plan" => "plan",
        _ => "default",
    }
}

fn missing_binary_message(bin: &str) -> String {
    format!("Antigravity ({bin}) was not found. Install the agy CLI from https://antigravity.google/cli, or set PASEO_ANTIGRAVITY_BIN to its path.")
}

fn exit_message(code: Option<i32>, signal: Option<i32>, tail: &str) -> String {
    let oom = code == Some(137) || signal == Some(9);
    let status = match (code, signal) {
        (Some(code), _) => code.to_string(),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => "unknown status".to_string(),
    };
    let memory = if oom { ", probably out of memory" } else { "" };
    if tail.is_empty() {
        format!("Antigravity exited ({status}{memory})")
    } else {
        format!("Antigravity exited ({status}{memory}): {tail}")
    }
}

/// The version gate on the text `agy --version` printed: Some(version) when it passes, None when
/// the text holds no version (the protocol check is the gate then).
fn version_verdict(text: &str) -> Result<Option<(u64, u64, u64)>, String> {
    match events::parse_version(text) {
        Some(v) if !events::version_ok(v) => Err(format!("Antigravity {}.{}.{} is too old: feiyi needs 1.5.1 or newer. Update agy.", v.0, v.1, v.2)),
        other => Ok(other),
    }
}

fn agy_env() -> Vec<(String, String)> {
    crate::mcp::antigravity_env(std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))))
}

fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// The default model of a list `build_models` made.
fn default_model(list: &Value) -> Option<String> {
    list.as_array()?.iter().find(|m| m["isDefault"] == true)?["id"].as_str().map(str::to_string)
}

/// A JSON-RPC error reaches a caller as its JSON text, a transport failure as plain text.
fn session_gone(error: &str) -> bool {
    serde_json::from_str::<Value>(error).is_ok_and(|e| events::session_gone(&e))
}

impl Antigravity {
    pub fn new(cfg: Config, events: EventTx) -> Antigravity {
        let bin = cfg.antigravity_bin.clone();
        sweep_stale(&cfg.home.join(PID_FILE), |cmdline| is_agy_acp(cmdline, &bin), "antigravity");
        let models = std::fs::read(cfg.home.join(MODELS_FILE)).ok().and_then(|b| events::parse_cache(&b));
        let usage = std::fs::read(cfg.home.join(USAGE_FILE)).map(|b| UsageBook::from_json(&b)).unwrap_or_default();
        let state = State { models, usage, ..State::default() };
        let timeouts = cfg.antigravity_timeouts;
        Antigravity { inner: Arc::new(Inner { cfg, timeouts, events, start_lock: tokio::sync::Mutex::new(()), version_lock: tokio::sync::Mutex::new(()), state: Mutex::new(state) }) }
    }

    pub fn is_running(&self) -> bool {
        self.inner.state.lock().unwrap().proc.is_some()
    }

    pub fn is_stopping(&self) -> bool {
        self.inner.state.lock().unwrap().stopping
    }

    fn emit(&self, ev: ProviderEvent) {
        let _ = self.inner.events.send(ev);
    }

    fn notice(&self, agent_id: &str, level: &str, message: &str) {
        self.emit(ProviderEvent::Timeline { agent_id: agent_id.to_string(), item: json!({ "type": "notification", "level": level, "message": message }) });
    }

    fn current(&self, generation: u64) -> bool {
        self.inner.state.lock().unwrap().proc.as_ref().map(|p| p.generation) == Some(generation)
    }

    /// True when the turn ended, was replaced or was cancelled.
    fn is_cancelled(&self, agent_id: &str, serial: u64) -> bool {
        self.inner.state.lock().unwrap().turns.get(agent_id).map_or(true, |t| t.serial != serial || t.cancel)
    }

    /// `text` without the `GEMINI_API_KEY` value, the zilong key or any bearer value.
    fn redacted(&self, text: &str) -> String {
        let gemini = std::env::var("GEMINI_API_KEY").unwrap_or_default();
        let zilong = self.inner.cfg.zilong_api_key.as_deref().unwrap_or_default();
        events::redact(text, &[gemini.as_str(), zilong])
    }

    /// `item` with `redacted` applied to every string in it: message text, tool output and detail.
    fn redacted_item(&self, mut item: Value) -> Value {
        fn walk(this: &Antigravity, value: &mut Value) {
            match value {
                Value::String(text) => *text = this.redacted(text),
                Value::Array(list) => list.iter_mut().for_each(|v| walk(this, v)),
                Value::Object(map) => map.values_mut().for_each(|v| walk(this, v)),
                _ => {}
            }
        }
        walk(self, &mut item);
        item
    }

    /// An error for the user: a JSON-RPC error object through `acp_error`, any other text as it is.
    fn error_text(&self, error: &str) -> String {
        let text = match serde_json::from_str::<Value>(error) {
            Ok(e) if e.is_object() => events::acp_error(&e),
            _ => crate::util::truncate(error, 500),
        };
        self.redacted(&text)
    }

    fn push_tail(&self, line: &str) {
        let line = self.redacted(line);
        push_tail(&mut self.inner.state.lock().unwrap().tail, &line, TAIL_MAX);
    }

    fn tail_suffix(&self) -> String {
        let st = self.inner.state.lock().unwrap();
        match st.tail.trim() {
            "" => String::new(),
            tail => format!(": {tail}"),
        }
    }

    fn state_dir(&self) -> String {
        self.inner.cfg.home.to_string_lossy().into_owned()
    }

    // ---- transport ----

    fn send_frame(&self, frame: Value) -> bool {
        let st = self.inner.state.lock().unwrap();
        st.proc.as_ref().is_some_and(|p| p.stdin.send((frame.to_string(), None)).is_ok())
    }

    /// `session/cancel` is a notification: no id, no answer.
    fn cancel_session(&self, session: &str) {
        self.send_frame(json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": session } }));
    }

    fn send_request(&self, method: &str, params: Value) -> Result<(u64, oneshot::Receiver<Result<Value, String>>), String> {
        let mut st = self.inner.state.lock().unwrap();
        let Some(stdin) = st.proc.as_ref().map(|p| p.stdin.clone()) else { return Err("Antigravity is not running".into()) };
        let (id, rx) = st.pending.register();
        touch(&mut st);
        if stdin.send((json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string(), None)).is_err() {
            st.pending.forget(id);
            return Err("Antigravity is not running".into());
        }
        Ok((id, rx))
    }

    /// One request. A timeout stops the group: the process is not trusted after it (D14).
    async fn request(&self, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
        let (id, rx) = self.send_request(method, params)?;
        let result = with_timeout(method, limit, async { rx.await.map_err(|_| "Antigravity dropped the request".to_string())? }).await;
        if let Err(e) = &result {
            self.inner.state.lock().unwrap().pending.forget(id);
            if e.ends_with(TIMED_OUT) {
                crate::warn!("antigravity: {method} {TIMED_OUT}; stopping the process");
                self.stop();
            }
        }
        result
    }

    /// Writes one frame and says whether the write worked. A gone process has nothing to answer.
    async fn write_checked(&self, generation: u64, frame: Value) -> bool {
        let stdin = self.inner.state.lock().unwrap().proc.as_ref().filter(|p| p.generation == generation).map(|p| p.stdin.clone());
        let Some(stdin) = stdin else { return true };
        let (ack_tx, ack_rx) = oneshot::channel();
        if stdin.send((frame.to_string(), Some(ack_tx))).is_err() {
            return false;
        }
        matches!(tokio::time::timeout(REPLY_TIMEOUT, ack_rx).await, Ok(Ok(true)))
    }

    // ---- process ----

    /// `agy --version` once per run: the gate of plan L5. The child dies with a dropped future.
    async fn check_version(&self) -> Result<(), String> {
        let _guard = self.inner.version_lock.lock().await;
        if self.inner.state.lock().unwrap().version.is_some() {
            return Ok(());
        }
        let bin = &self.inner.cfg.antigravity_bin;
        if !super::binary_available(bin) {
            return Err(missing_binary_message(bin));
        }
        let mut cmd = Command::new(bin);
        cmd.arg("--version").env_clear().envs(agy_env()).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
        let out = match tokio::time::timeout(VERSION_TIMEOUT, cmd.output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => return Err(format!("failed to run {bin} --version: {e}")),
            Err(_) => {
                crate::log!("antigravity: `--version` gave no answer in {} s; going on", VERSION_TIMEOUT.as_secs());
                return Ok(());
            }
        };
        match version_verdict(&String::from_utf8_lossy(&out.stdout))? {
            Some((major, minor, patch)) => {
                let version = format!("{major}.{minor}.{patch}");
                crate::log!("antigravity: agy {version}");
                self.inner.state.lock().unwrap().version = Some(version);
            }
            None => crate::log!("antigravity: could not read the agy version; going on"),
        }
        Ok(())
    }

    /// The startup runs in its own task, so a cancelled turn never leaves it half done.
    async fn ensure_started(&self, cwd: &str, counts_me: bool) -> Result<(), String> {
        let (this, cwd) = (self.clone(), cwd.to_string());
        tokio::spawn(async move { this.start_process(&cwd, counts_me).await }).await.map_err(|e| format!("Antigravity did not start: {e}"))?
    }

    async fn start_process(&self, cwd: &str, counts_me: bool) -> Result<(), String> {
        let _guard = self.inner.start_lock.lock().await;
        let end = Instant::now() + START_WAIT;
        while self.is_stopping() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let max_active = match self.inner.cfg.antigravity_max_active {
            crate::capacity::Mode::Fixed(n) => n,
            crate::capacity::Mode::Auto => usize::MAX,
        };
        let restart = {
            let mut st = self.inner.state.lock().unwrap();
            if st.blocked {
                return Err(BLOCKED.into());
            }
            let turns = st.turns.len().saturating_sub(usize::from(counts_me));
            restart_for(st.proc.as_mut(), max_active, turns, counts_me, cwd)
        };
        if restart {
            crate::log!("antigravity: restarting in another project directory");
            self.kill_and_wait().await;
        }
        if self.is_running() {
            return Ok(());
        }
        self.spawn(cwd, !counts_me)?;
        let init = json!({
            "protocolVersion": 1,
            "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
            "clientInfo": { "name": "feiyi", "version": env!("CARGO_PKG_VERSION") },
        });
        let result = match self.request("initialize", init, self.inner.timeouts.stage).await {
            Ok(result) => result,
            Err(e) => {
                let text = self.error_text(&e);
                self.stop();
                return Err(if text.starts_with("Antigravity exited") || text == events::SIGN_IN { text } else { format!("Antigravity initialize failed: {text}{}", self.tail_suffix()) });
            }
        };
        if result["protocolVersion"].as_u64() != Some(1) {
            self.stop();
            return Err(format!("Antigravity speaks ACP protocol {}, feiyi needs 1", result["protocolVersion"]));
        }
        let caps = &result["agentCapabilities"];
        self.inner.state.lock().unwrap().caps = Caps { load_session: caps["loadSession"].as_bool().unwrap_or(false), mcp_http: caps["mcpCapabilities"]["http"].as_bool().unwrap_or(false) };
        Ok(())
    }

    fn spawn(&self, cwd: &str, warm: bool) -> Result<(), String> {
        let cfg = &self.inner.cfg;
        let mut cmd = Command::new(&cfg.antigravity_bin);
        cmd.args(["acp", "--disable-telemetry"]).env_clear().envs(agy_env()).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).process_group(0);
        super::deprioritize(&mut cmd, cfg);
        // Checked under the lock that installs the process, so a block after the checks in
        // `start_process` cannot let one more process start.
        let mut st = self.inner.state.lock().unwrap();
        if st.blocked {
            return Err(BLOCKED.into());
        }
        let mut child = cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { missing_binary_message(&cfg.antigravity_bin) } else { format!("failed to start {}: {e}", cfg.antigravity_bin) })?;
        let (Some(pid), Some(mut stdin), Some(stdout), Some(stderr)) = (child.id(), child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
            return Err("Antigravity exited as it started".into());
        };
        let pgid = pid as i32;
        let (frames, mut frame_rx) = mpsc::unbounded_channel::<Frame>();
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        st.generation += 1;
        st.tail.clear();
        st.caps = Caps::default();
        st.kill_when_idle = false;
        st.usage.rebaseline_all();
        touch(&mut st);
        let generation = st.generation;
        st.proc = Some(Proc { stdin: frames, kill: Some(kill_tx), generation, pid, cwd: cwd.to_string(), warm, started_at: crate::util::now_iso() });
        let pid_line = match start_time(pgid) {
            Some(started) => format!("{pid} {started}\n"),
            None => format!("{pid}\n"),
        };
        // Written under the lock, so the exit of an older process cannot remove this file.
        if let Err(e) = crate::util::write_atomic(&cfg.home.join(PID_FILE), pid_line.as_bytes(), true) {
            crate::warn!("could not write the Antigravity pid file: {e}");
        }
        drop(st);
        crate::log!("antigravity: agy acp started (generation {generation})");
        tokio::spawn(async move {
            while let Some((line, ack)) = frame_rx.recv().await {
                let ok = stdin.write_all(line.as_bytes()).await.is_ok() && stdin.write_all(b"\n").await.is_ok() && stdin.flush().await.is_ok();
                if let Some(ack) = ack {
                    let _ = ack.send(ok);
                }
                if !ok {
                    break;
                }
            }
        });
        let this = self.clone();
        let out = tokio::spawn(async move {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_line_capped(&mut reader, LINE_MAX).await {
                    Ok(Some(Line::Text(bytes))) => this.handle_line(generation, &bytes),
                    Ok(Some(Line::TooLong(n))) => crate::warn!("antigravity: skipped an output line of {n} bytes (over the {LINE_MAX} byte limit)"),
                    Ok(None) | Err(_) => break,
                }
            }
            // The output is closed: whatever the process is doing, it cannot answer any more.
            if this.current(generation) {
                this.stop();
            }
        });
        let this = self.clone();
        let err = tokio::spawn(async move {
            let mut reader = BufReader::new(stderr);
            while let Ok(Some(line)) = read_line_capped(&mut reader, STDERR_LINE_MAX).await {
                if let Line::Text(bytes) = line {
                    this.push_tail(&String::from_utf8_lossy(&bytes));
                }
            }
        });
        let this = self.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => {
                    // The leader is gone: new work waits for the cleanup below instead of using a dead process.
                    let mut guard = this.inner.state.lock().unwrap();
                    let st = &mut *guard;
                    if let Some(proc) = st.proc.as_mut().filter(|p| p.generation == generation) {
                        proc.kill.take();
                        st.stopping = true;
                    }
                    status
                }
                _ = &mut kill_rx => {
                    let helpers = descendants(pgid);
                    let status = tokio::join!(kill_group_with(pgid, KILL_GRACE), child.wait()).1;
                    kill_pids(&helpers);
                    status
                }
            };
            if !group_gone(pgid) {
                kill_group_with(pgid, KILL_GRACE).await;
            }
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                let _ = out.await;
                let _ = err.await;
            })
            .await;
            this.on_exit(generation, status.ok());
        });
        Ok(())
    }

    /// Ask the group to stop; `on_exit` runs when it is gone. Twice is the same as once.
    fn stop(&self) {
        let mut st = self.inner.state.lock().unwrap();
        if let Some(kill) = st.proc.as_mut().and_then(|p| p.kill.take()) {
            st.stopping = true;
            let _ = kill.send(());
        }
    }

    async fn kill_and_wait(&self) {
        self.stop();
        let end = Instant::now() + START_WAIT;
        while self.is_running() && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The group is gone: fail the turns whose prompt was out, wake the CLI queue. A turn still in
    /// its startup stages fails through its own request, which this fails too.
    fn on_exit(&self, generation: u64, status: Option<ExitStatus>) {
        let (message, failed) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.proc.as_ref().map(|p| p.generation) == Some(generation) {
                st.proc = None;
            }
            // Under the lock: a newer process writes its own pid file under it too.
            if st.proc.is_none() {
                let _ = std::fs::remove_file(self.inner.cfg.home.join(PID_FILE));
            }
            st.stopping = false;
            st.kill_when_idle = false;
            st.loaded.clear();
            st.session_agent.clear();
            st.session_model.clear();
            st.session_mode.clear();
            st.mode_seen.clear();
            st.perms.clear();
            let message = exit_message(status.and_then(|s| s.code()), status.and_then(|s| s.signal()), st.tail.trim());
            st.pending.fail_all(&message);
            st.last_exit = Some(crate::util::truncate(&message, TAIL_MAX));
            let ids: Vec<String> = st.turns.iter().filter(|(_, t)| t.prompt_id.is_some()).map(|(id, _)| id.clone()).collect();
            let failed: Vec<(String, Arc<Notify>)> = ids.into_iter().filter_map(|id| st.turns.remove(&id).map(|t| (id, t.perm_cancel))).collect();
            (message, failed)
        };
        crate::log!("antigravity: agy acp exited (generation {generation})");
        for (agent_id, wake) in failed {
            wake.notify_waiters();
            self.emit(ProviderEvent::TurnFailed { agent_id, error: message.clone() });
        }
        self.emit(ProviderEvent::CliStopped { cli: "antigravity" });
    }

    // ---- inbound ----

    fn handle_line(&self, generation: u64, bytes: &[u8]) {
        if !self.current(generation) {
            return;
        }
        let Ok(msg) = serde_json::from_slice::<Value>(bytes) else {
            crate::log!("antigravity: skipped a line that is not JSON ({} bytes)", bytes.len());
            return;
        };
        touch(&mut self.inner.state.lock().unwrap());
        match (msg["method"].as_str(), msg.get("id").filter(|id| !id.is_null())) {
            (Some("session/request_permission"), Some(id)) => {
                tokio::spawn(self.clone().answer_permission(generation, id.clone(), msg["params"].clone()));
            }
            (Some(_), Some(id)) => {
                self.send_frame(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": "method not found" } }));
            }
            (Some("session/update"), None) => self.on_update(&msg["params"]),
            (Some(_), None) => {}
            (None, Some(id)) => {
                let Some(id) = id.as_u64() else { return };
                let result = match msg.get("error").filter(|e| !e.is_null()) {
                    Some(error) => Err(error.to_string()),
                    None => Ok(msg["result"].clone()),
                };
                // Close the gate before the answer is delivered, so an update that follows it on the
                // same stream cannot slip in ahead of the turn task.
                let mut st = self.inner.state.lock().unwrap();
                if let Some(turn) = st.turns.values_mut().find(|t| t.prompt_id == Some(id)) {
                    turn.accepting = false;
                }
                st.pending.resolve(id, result);
            }
            (None, None) => {}
        }
    }

    fn on_update(&self, params: &Value) {
        let Some((session, update)) = events::parse_update(params) else { return };
        let mut guard = self.inner.state.lock().unwrap();
        let st = &mut *guard;
        let Some(agent) = st.session_agent.get(&session).cloned() else { return };
        if let Update::Mode(mode) = update {
            st.mode_seen.insert(session, mode);
            return;
        }
        let Some(turn) = st.turns.get_mut(&agent).filter(|t| t.accepting) else { return };
        let (cwd, serial) = (turn.cwd.clone(), turn.serial);
        let guarded = match update {
            Update::Item(mut item) => {
                if item["type"] == "tool_call" {
                    let known = item["callId"].as_str().and_then(|id| turn.tools.get(id));
                    match known {
                        Some((name, detail)) => {
                            if item["name"].is_null() {
                                item["name"] = json!(name);
                            }
                            let output = item["detail"]["output"].take();
                            let mut merged = detail.clone();
                            if !output.is_null() {
                                merged["output"] = output;
                            }
                            item["detail"] = merged;
                        }
                        None if item["name"].is_null() => item["name"] = json!("tool"),
                        None => {}
                    }
                }
                self.emit(ProviderEvent::Timeline { agent_id: agent.clone(), item: self.redacted_item(item) });
                None
            }
            Update::ToolCall { item, paths } => {
                if let (Some(id), true) = (item["callId"].as_str(), turn.tools.len() < MAX_TOOLS) {
                    turn.tools.insert(id.to_string(), (item["name"].as_str().unwrap_or("tool").to_string(), item["detail"].clone()));
                }
                self.emit(ProviderEvent::Timeline { agent_id: agent.clone(), item: self.redacted_item(item) });
                Some(paths)
            }
            Update::Mode(_) | Update::Ignored => None,
        };
        touch(st);
        drop(guard);
        // Tools `agy` runs without asking: the guard sees them only here, after the fact (best effort).
        if let Some(paths) = guarded {
            if let Some(hit) = events::secret_in(paths.as_deref(), &cwd, &home_dir(), &self.state_dir()) {
                crate::warn!("antigravity: stopped a tool call that names a protected path");
                self.cancel_session(&session);
                let hit = self.redacted(&hit.chars().take(200).collect::<String>());
                self.end_turn(&agent, serial, End::Failed(format!("feiyi guard: Antigravity used {hit}, which holds secrets, so the turn was stopped.")));
            }
        }
    }

    async fn answer_permission(self, generation: u64, rpc_id: Value, params: Value) {
        let session = params["sessionId"].as_str().unwrap_or_default().to_string();
        let found = {
            let st = self.inner.state.lock().unwrap();
            st.session_agent.get(&session).and_then(|agent| {
                let turn = st.turns.get(agent).filter(|t| t.accepting && !t.cancel)?;
                Some((agent.clone(), turn.serial, turn.mode == "bypassPermissions", turn.cwd.clone(), turn.perm_cancel.clone()))
            })
        };
        let Some((agent, serial, bypass, cwd, wake)) = found else {
            self.reply_outcome(generation, &rpc_id, None).await;
            return;
        };
        let allow = match events::permission_verdict(&params, bypass, &cwd, &home_dir(), &self.state_dir()) {
            Verdict::Reject => {
                crate::warn!("antigravity: rejected a permission request that names a protected path");
                self.show_blocked(&agent, &params);
                false
            }
            Verdict::Allow => true,
            Verdict::Ask => match self.ask_app(&agent, serial, &params, &wake).await {
                Asked::Answer(allow) => allow,
                Asked::Cancelled => {
                    self.reply_outcome(generation, &rpc_id, None).await;
                    return;
                }
                Asked::Expired => {
                    self.reply_outcome(generation, &rpc_id, None).await;
                    crate::log!("antigravity: a permission request was not answered in time; cancelling the turn");
                    self.cancel_session(&session);
                    self.end_turn(&agent, serial, End::Canceled);
                    return;
                }
            },
        };
        let option = events::pick_option(&params["options"], allow);
        if !self.reply_outcome(generation, &rpc_id, option.as_deref()).await {
            self.fail_and_kill(&agent, serial, "could not answer a permission request");
        } else if allow && option.is_none() {
            let kinds: Vec<&str> = params["options"].as_array().into_iter().flatten().filter_map(|o| o["kind"].as_str()).collect();
            self.cancel_session(&session);
            self.end_turn(&agent, serial, End::Failed(format!("Antigravity offered no allow_once option to answer a permission request (options: {})", kinds.join(", "))));
        }
    }

    /// Shows the app a request and waits for its answer: at most the permission deadline (D12).
    async fn ask_app(&self, agent: &str, serial: u64, params: &Value, wake: &Notify) -> Asked {
        let woken = wake.notified();
        let request = events::permission_request(params);
        let perm_id = request["id"].as_str().unwrap_or_default().to_string();
        {
            let mut st = self.inner.state.lock().unwrap();
            if st.perms.len() >= MAX_PERMS || st.turns.get(agent).map_or(true, |t| t.serial != serial || t.cancel) {
                return Asked::Cancelled;
            }
            st.perms.insert(perm_id.clone());
        }
        let (tx, rx) = oneshot::channel::<Value>();
        self.emit(ProviderEvent::Permission { agent_id: agent.to_string(), request, reply: tx });
        let asked = tokio::select! {
            answer = rx => match answer {
                Ok(answer) => Asked::Answer(answer["behavior"] == "allow"),
                Err(_) => Asked::Cancelled,
            },
            _ = tokio::time::sleep(self.inner.timeouts.perm) => Asked::Expired,
            _ = woken => Asked::Cancelled,
        };
        self.inner.state.lock().unwrap().perms.remove(&perm_id);
        asked
    }

    /// The tool row of a request the guard rejected, shown as failed.
    fn show_blocked(&self, agent: &str, params: &Value) {
        let call = &params["toolCall"];
        let kind = call["kind"].as_str().unwrap_or("other");
        let name = call["title"].as_str().filter(|t| !t.is_empty()).unwrap_or(kind);
        let item = tools::tool_call(call["toolCallId"].as_str().unwrap_or("blocked"), name, events::tool_detail(kind, &call["rawInput"]), "failed", Some("blocked by the feiyi secret guard".into()));
        self.emit(ProviderEvent::Timeline { agent_id: agent.to_string(), item });
    }

    /// Answers a permission request with an option, or `cancelled` for None. False when the write failed.
    async fn reply_outcome(&self, generation: u64, rpc_id: &Value, option: Option<&str>) -> bool {
        let outcome = match option {
            Some(id) => json!({ "outcome": "selected", "optionId": id }),
            None => json!({ "outcome": "cancelled" }),
        };
        self.write_checked(generation, json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "outcome": outcome } })).await
    }

    // ---- turns ----

    /// The only place a turn ends: it is removed first, so exactly one terminal event goes out.
    fn end_turn(&self, agent_id: &str, serial: u64, end: End) {
        let turn = {
            let mut st = self.inner.state.lock().unwrap();
            if st.turns.get(agent_id).map(|t| t.serial) != Some(serial) {
                return;
            }
            let turn = st.turns.remove(agent_id);
            st.session_agent.retain(|_, a| a != agent_id);
            touch(&mut st);
            turn
        };
        if let Some(turn) = turn {
            turn.perm_cancel.notify_waiters();
        }
        let agent_id = agent_id.to_string();
        self.emit(match end {
            End::Completed => ProviderEvent::TurnCompleted { agent_id },
            End::Canceled => ProviderEvent::TurnCanceled { agent_id, reason: "canceled".into() },
            End::Failed(error) => ProviderEvent::TurnFailed { agent_id, error },
        });
    }

    /// Ends the turn as failed, then stops the group: used where the process cannot be trusted.
    fn fail_and_kill(&self, agent_id: &str, serial: u64, error: &str) {
        self.end_turn(agent_id, serial, End::Failed(error.to_string()));
        self.stop();
    }

    pub fn forget(&self, agent_id: &str) {
        let mut st = self.inner.state.lock().unwrap();
        st.session_agent.retain(|_, a| a != agent_id);
        if let Some(turn) = st.turns.remove(agent_id) {
            turn.perm_cancel.notify_waiters();
        }
    }

    /// A stage of `run_turn`, given up when the turn is cancelled. None means cancelled.
    async fn stage<T>(&self, agent_id: &str, serial: u64, notify: &Notify, fut: impl Future<Output = Result<T, String>>) -> Result<Option<T>, String> {
        if self.is_cancelled(agent_id, serial) {
            return Ok(None);
        }
        tokio::select! {
            biased;
            _ = notify.notified() => Ok(None),
            result = fut => result.map(Some),
        }
    }

    pub async fn run_turn(&self, spec: AgentSpec, text: String) -> Result<(), String> {
        validate_cwd(OsStr::new(&spec.cwd))?;
        self.forget(&spec.id);
        let (serial, stage) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.blocked {
                return Err(BLOCKED.into());
            }
            st.next_serial += 1;
            let mut turn = Turn::new(spec.mode_id.as_deref().filter(|m| !m.is_empty()).unwrap_or("default"));
            (turn.serial, turn.cwd) = (st.next_serial, spec.cwd.clone());
            let stage = turn.stage.clone();
            st.turns.insert(spec.id.clone(), turn);
            touch(&mut st);
            (st.next_serial, stage)
        };
        let end = match self.drive(&spec, &text, serial, &stage).await {
            Ok(end) => end,
            Err(e) => End::Failed(self.error_text(&e)),
        };
        self.end_turn(&spec.id, serial, end);
        Ok(())
    }

    /// The stages of 3.2 in order, then the prompt. Err is a failure to report; a turn that ends
    /// elsewhere (cancel, exit, guard) comes back as any `End`, and `end_turn` finds it gone.
    async fn drive(&self, spec: &AgentSpec, text: &str, serial: u64, stage: &Notify) -> Result<End, String> {
        let id = spec.id.as_str();
        let mode = spec.mode_id.as_deref().filter(|m| !m.is_empty()).unwrap_or("default");
        let Some(()) = self.stage(id, serial, stage, self.check_version()).await? else { return Ok(End::Canceled) };
        let Some(()) = self.stage(id, serial, stage, self.ensure_started(&spec.cwd, true)).await? else { return Ok(End::Canceled) };
        let Some((session, fresh, model)) = self.stage(id, serial, stage, self.open_session(spec, mode)).await? else { return Ok(End::Canceled) };
        let sent = match spec.system_prompt.as_deref().filter(|p| fresh && !p.is_empty()) {
            Some(system) => format!("{system}\n\n{text}"),
            None => text.to_string(),
        };
        let params = json!({ "sessionId": session, "prompt": [{ "type": "text", "text": sent }] });
        let Some(rx) = self.start_prompt(id, serial, &session, params)? else { return Ok(End::Canceled) };
        let reply = rx.await.unwrap_or_else(|_| Err("Antigravity dropped the prompt".into()));
        let accepting = {
            let mut st = self.inner.state.lock().unwrap();
            match st.turns.get_mut(id).filter(|t| t.serial == serial) {
                Some(turn) => {
                    let accepting = turn.prompt_id.is_some();
                    turn.end_prompt();
                    accepting
                }
                None => return Ok(End::Canceled),
            }
        };
        match reply {
            Ok(result) => {
                if accepting {
                    self.book_usage(id, &session, &model, &result);
                }
                Ok(match events::stop_reason(&result) {
                    Stop::EndTurn | Stop::Other => End::Completed,
                    Stop::MaxTokens => {
                        self.notice(id, "warning", "Antigravity's output was cut off (it reached its token limit).");
                        End::Completed
                    }
                    Stop::Cancelled => End::Canceled,
                    Stop::Refusal => End::Failed("Antigravity refused the request".into()),
                })
            }
            Err(_) if self.is_cancelled(id, serial) => Ok(End::Canceled),
            Err(e) => Err(e),
        }
    }

    /// The agent's session with its model and mode set: (session id, new this turn, model for the ledger).
    async fn open_session(&self, spec: &AgentSpec, app_mode: &str) -> Result<(String, bool, String), String> {
        let limit = self.inner.timeouts.stage;
        let stored = spec.session_id.as_deref().filter(|s| !s.is_empty());
        let (known, load_session) = {
            let st = self.inner.state.lock().unwrap();
            (stored.is_some_and(|s| st.loaded.contains(s)), st.caps.load_session)
        };
        let mut lost = false;
        let mut session = None;
        if let (Some(id), false) = (stored, known) {
            if load_session {
                match self.request("session/load", self.session_params(&spec.cwd, json!({ "sessionId": id })), limit).await {
                    Ok(_) => {
                        let mut st = self.inner.state.lock().unwrap();
                        st.loaded.insert(id.to_string());
                        st.usage.rebaseline(&format!("{}\n{id}", spec.id));
                        session = Some(id.to_string());
                    }
                    Err(e) if session_gone(&e) => lost = true,
                    Err(e) => return Err(e),
                }
            } else {
                lost = true;
            }
        } else if let Some(id) = stored {
            session = Some(id.to_string());
        }
        let fresh = session.is_none();
        let session = match session {
            Some(session) => session,
            None => self.new_session(spec).await?,
        };
        if lost {
            self.notice(&spec.id, "warning", "The earlier Antigravity session could not be restored, so this chat continues in a new one.");
        }
        self.inner.state.lock().unwrap().session_agent.insert(session.clone(), spec.id.clone());
        let wanted = spec.model.as_deref().filter(|m| !m.is_empty() && *m != "default");
        if let Some(model) = wanted {
            let list = self.inner.state.lock().unwrap().models.clone();
            if list.as_ref().and_then(Value::as_array).is_some_and(|a| !a.is_empty() && !a.iter().any(|m| m["id"] == model)) {
                return Err(format!("Antigravity has no model {model}: pick one from the model list"));
            }
            let current = self.inner.state.lock().unwrap().session_model.get(&session).cloned();
            if current.as_deref() != Some(model) {
                self.request("session/set_model", json!({ "sessionId": session, "modelId": model }), limit).await?;
                self.inner.state.lock().unwrap().session_model.insert(session.clone(), model.to_string());
            }
        }
        self.set_mode(&session, acp_mode(app_mode)).await?;
        let label = {
            let st = self.inner.state.lock().unwrap();
            wanted.map(str::to_string).or_else(|| st.session_model.get(&session).cloned()).or_else(|| st.models.as_ref().and_then(default_model)).unwrap_or_else(|| "antigravity".into())
        };
        Ok((session, fresh, label))
    }

    fn session_params(&self, cwd: &str, mut params: Value) -> Value {
        let caps = self.inner.state.lock().unwrap().caps.mcp_http;
        params["cwd"] = json!(cwd);
        params["mcpServers"] = crate::mcp::antigravity_mcp_servers(&self.inner.cfg, caps).unwrap_or_else(|| json!([]));
        params
    }

    async fn new_session(&self, spec: &AgentSpec) -> Result<String, String> {
        let result = self.request("session/new", self.session_params(&spec.cwd, json!({})), self.inner.timeouts.stage).await?;
        let session = result["sessionId"].as_str().filter(|s| !s.is_empty()).ok_or("Antigravity returned no session id")?.to_string();
        let default = self.remember_models(&result);
        {
            let mut st = self.inner.state.lock().unwrap();
            st.loaded.insert(session.clone());
            if let Some(model) = default {
                st.session_model.insert(session.clone(), model);
            }
        }
        self.emit(ProviderEvent::SessionStarted { agent_id: spec.id.clone(), session_id: session.clone() });
        Ok(session)
    }

    /// The first `session/new` of a run builds the model cache. Returns the session's current model.
    fn remember_models(&self, result: &Value) -> Option<String> {
        let list = events::build_models(result);
        let write = {
            let mut st = self.inner.state.lock().unwrap();
            let build = !st.models_fresh;
            st.models_fresh = true;
            let usable = list.as_array().is_some_and(|a| !a.is_empty());
            if build && usable {
                st.models = Some(list.clone());
            }
            build && usable
        };
        if write {
            if let Err(e) = crate::util::write_atomic(&self.inner.cfg.home.join(MODELS_FILE), list.to_string().as_bytes(), true) {
                crate::warn!("could not cache the Antigravity models: {e}");
            }
        }
        default_model(&list)
    }

    /// `session/set_mode` after every new or loaded session, and later only when the mode changed.
    /// The answer, else a `current_mode_update`, must name the mode asked for (plan S-5).
    async fn set_mode(&self, session: &str, want: &str) -> Result<(), String> {
        let current = self.inner.state.lock().unwrap().session_mode.get(session).cloned();
        if current.as_deref() == Some(want) {
            return Ok(());
        }
        self.inner.state.lock().unwrap().mode_seen.remove(session);
        let result = self.request("session/set_mode", json!({ "sessionId": session, "modeId": want }), self.inner.timeouts.stage).await?;
        let got = match events::readback_mode(&result, want) {
            Readback::Match => None,
            Readback::Differs(got) => Some(got),
            Readback::Absent => {
                let end = Instant::now() + READBACK_WAIT;
                let mut seen = None;
                while seen.is_none() && Instant::now() < end {
                    seen = self.inner.state.lock().unwrap().mode_seen.get(session).cloned();
                    if seen.is_none() {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
                if seen.is_none() {
                    crate::log!("antigravity: set_mode gave no read-back; trusting the answer");
                }
                seen.filter(|m| m != want)
            }
        };
        if let Some(got) = got {
            return Err(format!("Antigravity is in mode {got:?} after session/set_mode, not the {want:?} feiyi asked for"));
        }
        self.inner.state.lock().unwrap().session_mode.insert(session.to_string(), want.to_string());
        Ok(())
    }

    /// Writes `session/prompt`. None when the turn is gone or was cancelled: nothing is sent then.
    fn start_prompt(&self, agent_id: &str, serial: u64, session: &str, params: Value) -> Result<Option<oneshot::Receiver<Result<Value, String>>>, String> {
        let mut guard = self.inner.state.lock().unwrap();
        let st = &mut *guard;
        let Some(stdin) = st.proc.as_ref().map(|p| p.stdin.clone()) else { return Err("Antigravity is not running".into()) };
        let Some(turn) = st.turns.get_mut(agent_id).filter(|t| t.serial == serial && !t.cancel) else { return Ok(None) };
        turn.session = session.to_string();
        turn.begin_prompt();
        let (id, rx) = st.pending.register();
        turn.prompt_id = Some(id);
        st.last_activity = Some(Instant::now());
        st.stall_warned = false;
        let _ = self.inner.events.send(ProviderEvent::TurnStarted { agent_id: agent_id.to_string(), turn_id: None });
        if stdin.send((json!({ "jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": params }).to_string(), None)).is_err() {
            turn.end_prompt();
            st.pending.forget(id);
            return Err("Antigravity is not running".into());
        }
        Ok(Some(rx))
    }

    /// Books the growth of the cumulative counters of a prompt answer (plan D6) and saves them.
    fn book_usage(&self, agent_id: &str, session: &str, model: &str, result: &Value) {
        let Some(reading) = events::usage_of(result) else { return };
        let (booked, saved) = {
            let mut st = self.inner.state.lock().unwrap();
            let booked = st.usage.book(&format!("{agent_id}\n{session}"), reading);
            (booked, st.usage.to_json().to_string())
        };
        if let Err(e) = crate::util::write_atomic(&self.inner.cfg.home.join(USAGE_FILE), saved.as_bytes(), true) {
            crate::warn!("could not save the Antigravity usage counters: {e}");
        }
        if let Some(counters) = booked {
            self.emit(ProviderEvent::Spend { agent_id: agent_id.to_string(), sample: Sample::Step { model: model.to_string(), counters } });
        }
    }

    pub async fn interrupt(&self, agent_id: &str) {
        let (serial, session, prompt_open) = {
            let mut st = self.inner.state.lock().unwrap();
            let Some(turn) = st.turns.get_mut(agent_id).filter(|t| !t.cancel) else { return };
            turn.cancel = true;
            turn.stage.notify_one();
            turn.perm_cancel.notify_waiters();
            (turn.serial, turn.session.clone(), turn.prompt_id.is_some())
        };
        if !prompt_open {
            return;
        }
        self.cancel_session(&session);
        tokio::time::sleep(self.inner.timeouts.abort).await;
        self.abort_hung(agent_id, serial);
    }

    /// The prompt did not return after `session/cancel`: end the turn, and stop the group when
    /// no other turn depends on it, else once the others are done (D8).
    fn abort_hung(&self, agent_id: &str, serial: u64) {
        let action = {
            let mut st = self.inner.state.lock().unwrap();
            let Some(turn) = st.turns.get(agent_id).filter(|t| t.serial == serial && t.prompt_id.is_some()) else { return };
            let session = turn.session.clone();
            let action = abort_action(st.turns.len());
            if let AbortAction::EndTurnOnly = action {
                st.loaded.remove(&session);
                st.kill_when_idle = true;
            }
            action
        };
        crate::warn!("antigravity: a cancelled prompt did not return; ending the turn");
        self.end_turn(agent_id, serial, End::Canceled);
        if let AbortAction::KillGroup = action {
            self.stop();
        }
    }

    /// Drop an agent's routing right away and cancel its running prompt in the background.
    pub fn abandon(&self, agent_id: &str) {
        let session = self.inner.state.lock().unwrap().turns.get(agent_id).filter(|t| t.prompt_id.is_some()).map(|t| t.session.clone());
        self.forget(agent_id);
        if let Some(session) = session {
            self.cancel_session(&session);
        }
    }

    // ---- housekeeping ----

    /// Stop the process after `antigravity_idle` with nothing to do, or once a hung cancel is
    /// the only thing left. Warns once about a turn that has been silent for a long time.
    pub fn reap(&self) {
        let (stalled, kill) = self.reap_step();
        if let Some((agents, since)) = stalled {
            crate::warn!("antigravity: silent for {} s while a turn runs", since.as_secs());
            for agent in agents {
                self.notice(&agent, "warning", &format!("Antigravity has been silent for {} s. The turn is still running; stop it if it is stuck.", since.as_secs()));
            }
        }
        if let Some(kill) = kill {
            crate::log!("antigravity: agy acp idle; stopping it");
            let _ = kill.send(());
        }
    }

    /// The decision to stop an idle process and the claim on its kill token are one step under
    /// the lock, with `stopping` set: a turn that registers right after sees a dying process and waits.
    fn reap_step(&self) -> (Option<(Vec<String>, Duration)>, Option<oneshot::Sender<()>>) {
        let cfg = &self.inner.cfg;
        let mut st = self.inner.state.lock().unwrap();
        if st.proc.is_none() || st.stopping {
            return (None, None);
        }
        let since = st.last_activity.map_or(Duration::MAX, |t| t.elapsed());
        let stalled = !st.turns.is_empty() && st.perms.is_empty() && events::stall_due(since, st.stall_warned, self.inner.timeouts.stall);
        if stalled {
            st.stall_warned = true;
        }
        let idle = !cfg.antigravity_keep_warm && should_reap(since, cfg.antigravity_idle, st.turns.len(), st.perms.len());
        let hung = st.kill_when_idle && st.turns.is_empty() && st.perms.is_empty();
        let kill = if idle || hung { st.proc.as_mut().and_then(|p| p.kill.take()) } else { None };
        st.stopping |= kill.is_some();
        (stalled.then(|| (st.turns.keys().cloned().collect::<Vec<_>>(), since)), kill)
    }

    pub fn shutdown(&self) {
        self.stop();
    }

    /// Allow or forbid starting the process (only one CLI runs at a time).
    pub fn set_allowed(&self, allowed: bool) {
        self.inner.state.lock().unwrap().blocked = !allowed;
    }

    /// The process plus everything in its group.
    pub fn rss_mb(&self) -> u64 {
        let pid = self.inner.state.lock().unwrap().proc.as_ref().map(|p| p.pid as i32);
        pid.map(group_rss_kb).map(|(server, others)| sum_rss_mb(server, &others)).unwrap_or(0)
    }

    /// The version gate, spawn and `initialize`, for keep-warm. A running process is left alone.
    /// It starts in an empty private directory, not a world-readable one such as `/tmp`.
    pub async fn warm_up(&self) -> Result<(), String> {
        if self.inner.state.lock().unwrap().blocked {
            return Err(BLOCKED.into());
        }
        if self.is_running() {
            return Ok(());
        }
        let dir = self.inner.cfg.home.join(WARM_DIR);
        std::fs::create_dir_all(&dir).and_then(|_| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        self.check_version().await?;
        self.ensure_started(&dir.to_string_lossy(), false).await
    }

    /// The model list of an earlier `session/new`, or its disk copy. Never starts anything.
    pub fn cached_models(&self) -> Option<Value> {
        let cached = self.inner.state.lock().unwrap().models.clone();
        cached.or_else(|| std::fs::read(self.inner.cfg.home.join(MODELS_FILE)).ok().and_then(|b| events::parse_cache(&b)))
    }

    /// Drop the cached list; the next `session/new` builds it again.
    pub fn clear_models(&self) {
        let mut st = self.inner.state.lock().unwrap();
        st.models = None;
        st.models_fresh = false;
    }

    pub fn debug_status(&self) -> Value {
        let cfg = &self.inner.cfg;
        let st = self.inner.state.lock().unwrap();
        let active: Vec<Value> = st.turns.iter().map(|(agent, t)| json!({ "agentId": agent, "sessionId": t.session, "accepting": t.accepting })).collect();
        json!({
            "running": st.proc.is_some(),
            "stopping": st.stopping,
            "pid": st.proc.as_ref().map(|p| p.pid),
            "generation": st.generation,
            "version": st.version,
            "startedAt": st.proc.as_ref().map(|p| p.started_at.clone()),
            "cwd": st.proc.as_ref().map(|p| p.cwd.clone()),
            "sessions": st.loaded.len(),
            "activeTurns": active,
            "pendingRequests": st.pending.len(),
            "openPermissions": st.perms.len(),
            "lastActivityMs": st.last_activity.map(|t| t.elapsed().as_millis() as u64),
            "caps": { "loadSession": st.caps.load_session, "mcpHttp": st.caps.mcp_http },
            "modelCount": st.models.as_ref().and_then(Value::as_array).map(Vec::len),
            "lastExit": st.last_exit.as_deref().map(|e| self.redacted(e)),
            "tail": self.redacted(st.tail.trim()),
            "binaryAvailable": super::binary_available(&cfg.antigravity_bin),
        })
    }
}

impl crate::manager::CliHandle for Antigravity {
    fn set_allowed(&self, allowed: bool) {
        Antigravity::set_allowed(self, allowed)
    }
    fn shutdown(&self) {
        Antigravity::shutdown(self)
    }
    fn reap(&self) {
        Antigravity::reap(self)
    }
    fn is_running(&self) -> bool {
        Antigravity::is_running(self)
    }
    fn is_stopping(&self) -> bool {
        Antigravity::is_stopping(self)
    }
    fn abandon(&self, agent_id: &str) {
        Antigravity::abandon(self, agent_id)
    }
    fn rss_mb(&self) -> u64 {
        Antigravity::rss_mb(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::time::Duration;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    // ---- reap (AC 14; invariant 13) ----

    #[test]
    fn should_reap_boundaries() {
        assert!(!should_reap(secs(119), secs(120), 0, 0));
        assert!(should_reap(secs(120), secs(120), 0, 0), "equal to the limit reaps");
        assert!(should_reap(secs(9999), secs(120), 0, 0));
        assert!(!should_reap(secs(9999), Duration::ZERO, 0, 0), "idle 0 means never");
        assert!(!should_reap(secs(9999), secs(120), 1, 0), "a running turn keeps the process");
        assert!(!should_reap(secs(9999), secs(120), 0, 1), "a pending permission keeps the process");
        assert!(!should_reap(secs(9999), secs(120), 3, 2));
    }

    // ---- matcher (S7) ----

    #[test]
    fn is_agy_acp_matches_only_agy_acp() {
        assert!(is_agy_acp(b"/usr/local/bin/agy\0acp\0--disable-telemetry\0", "agy"));
        assert!(is_agy_acp(b"agy\0acp\0", "agy"));
        assert!(is_agy_acp(b"/opt/fake/my-agy\0acp\0--disable-telemetry\0", "/opt/fake/my-agy"), "the configured binary");
        assert!(is_agy_acp(b"/bin/sh\0/home/u/bin/agy\0acp\0", "agy"), "a script wrapper: the program is an argument");
        for no in [&b"sleep\0600\0"[..], b"agy\0login\0", b"agy\0--version\0", b"vim\0acp\0", b"", b"\0", b"/bin/sh\0-c\0echo agy acp\0"] {
            assert!(!is_agy_acp(no, "agy"), "{:?}", String::from_utf8_lossy(no));
        }
    }

    // ---- cwd (edge cases: inputs) ----

    #[test]
    fn validate_cwd_rejects_what_cannot_be_a_project_directory() {
        let dir = std::env::temp_dir().join(format!("feiyi-agy-cwd-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(validate_cwd(dir.as_os_str()).is_ok());
        for bad in [OsStr::new(""), OsStr::new("relative/dir"), OsStr::new("."), OsStr::new("/nonexistent/agy-dir"), OsStr::from_bytes(b"/tmp/a\0b"), OsStr::from_bytes(b"/tmp/\xff\xfe")] {
            assert!(validate_cwd(bad).is_err(), "{bad:?}");
        }
        let file = dir.join("f");
        std::fs::write(&file, "x").unwrap();
        assert!(validate_cwd(file.as_os_str()).is_err(), "a file is not a directory");
        let odd = dir.join("caf\u{e9} #1 &x");
        std::fs::create_dir_all(&odd).unwrap();
        assert!(validate_cwd(odd.as_os_str()).is_ok(), "spaces, `#` and non-ASCII are fine");
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- request ids (invariant 8) ----

    #[test]
    fn ids_increase_and_a_response_is_delivered_at_most_once() {
        let mut p = Pending::new();
        let (a, mut rx_a) = p.register();
        let (b, _rx_b) = p.register();
        let (c, _rx_c) = p.register();
        assert!(a < b && b < c, "{a} {b} {c}");
        assert!(!p.resolve(9999, Ok(json!({}))), "an unknown id is dropped");
        assert!(p.resolve(a, Ok(json!({ "ok": 1 }))));
        assert_eq!(rx_a.try_recv().unwrap().unwrap(), json!({ "ok": 1 }));
        assert!(!p.resolve(a, Ok(json!({ "again": 1 }))), "the second answer for one id is dropped");
        assert_eq!(p.len(), 2);
    }

    #[test]
    fn fail_all_answers_every_pending_request_and_empties_the_table() {
        let mut p = Pending::new();
        let (_, mut rx1) = p.register();
        let (_, mut rx2) = p.register();
        p.fail_all("Antigravity exited");
        assert_eq!(p.len(), 0);
        for rx in [&mut rx1, &mut rx2] {
            assert!(rx.try_recv().unwrap().unwrap_err().contains("Antigravity exited"));
        }
        let (next, _rx) = p.register();
        assert!(next > 2, "ids never restart within a process");
    }

    // ---- cwd restart rule (S-4, AC 10) ----

    #[test]
    fn the_process_restarts_for_a_different_cwd_only_when_it_is_the_only_slot_and_idle() {
        assert!(needs_cwd_restart(1, 0, Some("/a"), "/b"));
        assert!(!needs_cwd_restart(1, 0, Some("/a"), "/a"), "same directory: no restart");
        assert!(!needs_cwd_restart(1, 1, Some("/a"), "/b"), "another turn is running: no restart");
        assert!(!needs_cwd_restart(2, 0, Some("/a"), "/b"), "max_active 2: no restart");
        assert!(!needs_cwd_restart(1, 0, None, "/b"), "no process yet: just spawn");
    }

    // ---- bounded line reader (AC 62, D16; invariants 10 and 18) ----

    async fn lines(input: Vec<u8>, max: usize) -> Vec<String> {
        let mut r = tokio::io::BufReader::with_capacity(4096, std::io::Cursor::new(input));
        let mut out = Vec::new();
        while let Some(line) = read_line_capped(&mut r, max).await.unwrap() {
            out.push(match line {
                Line::Text(t) => String::from_utf8_lossy(&t).into_owned(),
                Line::TooLong(n) => format!("<too long {n}>"),
            });
        }
        out
    }

    #[tokio::test]
    async fn a_line_of_exactly_the_cap_is_kept_and_one_byte_more_is_discarded() {
        let max = 8 * 1024 * 1024;
        let exact = "a".repeat(max);
        let got = lines(format!("{exact}\nnext\n").into_bytes(), max).await;
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].len(), max);
        assert_eq!(got[1], "next");
        let over = "b".repeat(max + 1);
        let got = lines(format!("{over}\nnext\n").into_bytes(), max).await;
        assert_eq!(got, [format!("<too long {}>", max + 1), "next".to_string()], "discarded up to the newline, then the next line parses");
    }

    #[tokio::test]
    async fn small_caps_for_the_other_shapes() {
        assert_eq!(lines(b"a\nb\n".to_vec(), 4).await, ["a", "b"]);
        assert_eq!(lines(b"a\nb".to_vec(), 4).await, ["a", "b"], "a last line without a newline");
        assert_eq!(lines(b"".to_vec(), 4).await, Vec::<String>::new());
        assert_eq!(lines(b"\n\n".to_vec(), 4).await, ["", ""]);
        assert_eq!(lines(b"abcdefghij\nok\n".to_vec(), 4).await, ["<too long 10>", "ok"]);
        assert_eq!(lines(b"abcdefghij".to_vec(), 4).await, ["<too long 10>"], "over the cap with no newline before EOF");
        assert_eq!(lines(b"\xff\xfe\nok\n".to_vec(), 8).await.len(), 2, "invalid UTF-8 is just a line to skip later");
    }

    #[tokio::test]
    async fn the_reader_never_buffers_more_than_the_cap_and_always_reaches_the_next_line() {
        let mut s = 0x5151u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..200 {
            let max = 1 + (next() % 20) as usize;
            let mut input = Vec::new();
            let mut want = Vec::new();
            for _ in 0..(next() % 8) {
                let len = (next() % 40) as usize;
                let line: Vec<u8> = (0..len).map(|_| b'a' + (next() % 26) as u8).collect();
                want.push(if len > max { format!("<too long {len}>") } else { String::from_utf8(line.clone()).unwrap() });
                input.extend(line);
                input.push(b'\n');
            }
            assert_eq!(lines(input, max).await, want, "max {max}");
        }
    }

    // ---- accepting gate (D2, AC 60; invariant 15) ----

    #[test]
    fn updates_apply_only_while_the_prompt_is_open() {
        assert!(!update_applies(None), "no turn: dropped");
        let mut t = Turn::new("default");
        assert!(!update_applies(Some(&t)), "before the prompt is written (load replay)");
        t.begin_prompt();
        assert!(update_applies(Some(&t)), "between the prompt frame and its answer");
        t.end_prompt();
        assert!(!update_applies(Some(&t)), "after the prompt answered");
        t.begin_prompt();
        assert!(update_applies(Some(&t)), "a later prompt of the same turn object reopens it");
    }

    #[test]
    fn a_turn_keeps_the_mode_it_started_with() {
        let t = Turn::new("default");
        let mut agent_mode = String::from("default");
        agent_mode.push_str("-changed");
        assert_eq!((t.mode.as_str(), agent_mode.as_str()), ("default", "default-changed"), "D17: a snapshot, not a reference");
    }

    // ---- hung prompt (D8) ----

    #[test]
    fn a_hung_prompt_kills_the_group_only_when_it_is_the_only_turn() {
        assert!(matches!(abort_action(1), AbortAction::KillGroup));
        assert!(matches!(abort_action(2), AbortAction::EndTurnOnly));
        assert!(matches!(abort_action(5), AbortAction::EndTurnOnly));
    }

    // ---- stage timeouts (D14, AC 58) ----

    #[tokio::test]
    async fn a_stage_that_never_answers_fails_naming_the_method() {
        for method in ["session/new", "session/load", "session/set_model", "session/set_mode", "initialize"] {
            let err = with_timeout::<()>(method, Duration::from_millis(50), std::future::pending()).await.unwrap_err();
            assert!(err.contains(method), "{err}");
        }
        let ok = with_timeout("session/new", Duration::from_millis(500), async { Ok::<_, String>(5) }).await;
        assert_eq!(ok, Ok(5));
        let failed = with_timeout::<()>("session/new", Duration::from_millis(500), async { Err("agy said no".to_string()) }).await;
        assert_eq!(failed, Err("agy said no".to_string()), "an answer, even an error, is passed through untouched");
    }

    // ---- messages (AC 4, 16, 53, 25 of section 6) ----

    #[test]
    fn the_modes_sent_to_agy() {
        assert_eq!(acp_mode("default"), "default");
        assert_eq!(acp_mode("acceptEdits"), "accept-edits");
        assert_eq!(acp_mode("plan"), "plan");
        assert_eq!(acp_mode("bypassPermissions"), "default", "bypass is default plus auto-allow, never a launch flag");
    }

    #[test]
    fn missing_binary_message_names_it_and_points_to_the_install_and_the_override() {
        let m = missing_binary_message("/nonexistent/agy");
        assert!(m.contains("/nonexistent/agy") && m.contains("PASEO_ANTIGRAVITY_BIN") && m.to_lowercase().contains("install"), "{m}");
    }

    #[test]
    fn exit_messages_say_out_of_memory_only_for_signal_9_or_code_137() {
        assert!(exit_message(Some(137), None, "tail").contains("Antigravity exited (137, probably out of memory): tail"));
        assert!(exit_message(None, Some(9), "tail").contains("probably out of memory"));
        for (code, signal) in [(Some(1), None), (Some(0), None), (None, Some(15)), (None, Some(11)), (None, None)] {
            let m = exit_message(code, signal, "boom");
            assert!(m.starts_with("Antigravity exited") && m.contains("boom") && !m.contains("out of memory"), "{code:?} {signal:?}: {m}");
        }
    }

    // ---- version gate (AC 8, 9) ----

    #[test]
    fn the_version_gate_refuses_old_builds_naming_both_versions_and_passes_the_rest() {
        let err = version_verdict("agy version 1.5.0 (abc)").unwrap_err();
        assert!(err.contains("1.5.0") && err.contains("1.5.1") && err.to_lowercase().contains("update"), "{err}");
        assert_eq!(version_verdict("1.10.0"), Ok(Some((1, 10, 0))), "numbers, not strings");
        assert_eq!(version_verdict("v1.5.1\n"), Ok(Some((1, 5, 1))));
        assert_eq!(version_verdict("garbage"), Ok(None), "no version in the text: the protocol check is the gate");
        assert_eq!(version_verdict(""), Ok(None));
    }

    // ---- adapter surface ----

    fn temp_cfg() -> crate::config::Config {
        let dir = std::env::temp_dir().join(format!("feiyi-agy-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::Config::load(&[]);
        cfg.home = dir;
        cfg.antigravity_bin = "/nonexistent/agy".into();
        cfg
    }

    fn spec(id: &str, cwd: &str) -> AgentSpec {
        AgentSpec { id: id.into(), cwd: cwd.into(), model: None, mode_id: Some("default".into()), session_id: None, system_prompt: None, thinking: None, agents: None }
    }

    #[tokio::test]
    async fn a_fresh_adapter_is_idle_and_reports_its_fields() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        assert!(!agy.is_running() && !agy.is_stopping());
        assert!(agy.cached_models().is_none());
        let status = agy.debug_status();
        for field in ["running", "stopping", "pid", "generation", "version", "sessions", "activeTurns", "lastActivityMs", "caps", "tail", "lastExit", "binaryAvailable"] {
            assert!(status.get(field).is_some(), "debug_status lacks {field}: {status}");
        }
        assert!(status["lastActivityMs"].is_null(), "unknown is null, so no stall warning");
        agy.reap();
        agy.shutdown();
        agy.shutdown();
    }

    #[tokio::test]
    async fn a_missing_binary_fails_the_turn_once_with_the_install_text() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = temp_cfg();
        let dir = cfg.home.to_string_lossy().into_owned();
        let agy = Antigravity::new(cfg, tx);
        agy.run_turn(spec("a1", &dir), "hi".into()).await.unwrap();
        match rx.try_recv() {
            Ok(ProviderEvent::TurnFailed { agent_id, error }) => assert!(agent_id == "a1" && error.contains("/nonexistent/agy") && error.contains("PASEO_ANTIGRAVITY_BIN"), "{error}"),
            _ => panic!("expected TurnFailed"),
        }
        assert!(rx.try_recv().is_err(), "exactly one terminal event");
        assert!(!agy.is_running());
        assert!(agy.debug_status()["activeTurns"].as_array().unwrap().is_empty(), "the turn is gone");
    }

    #[tokio::test]
    async fn a_bad_cwd_fails_before_anything_is_registered() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        for cwd in ["", "relative", "/nonexistent/agy-dir"] {
            assert!(agy.run_turn(spec("a1", cwd), "hi".into()).await.is_err(), "{cwd:?}");
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_turn_is_refused_while_another_cli_is_active() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = temp_cfg();
        let dir = cfg.home.to_string_lossy().into_owned();
        let agy = Antigravity::new(cfg, tx);
        agy.set_allowed(false);
        assert!(agy.run_turn(spec("a1", &dir), "hi".into()).await.unwrap_err().contains("another CLI"));
        agy.set_allowed(true);
    }

    #[tokio::test]
    async fn a_cancel_before_the_prompt_abandons_the_stage_and_nothing_is_written() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        let mut turn = Turn::new("default");
        turn.serial = 1;
        let stage = turn.stage.clone();
        agy.inner.state.lock().unwrap().turns.insert("a".into(), turn);
        agy.interrupt("a").await;
        agy.interrupt("a").await;
        assert!(agy.is_cancelled("a", 1));
        let stuck = agy.stage("a", 1, &stage, std::future::pending::<Result<(), String>>()).await;
        assert!(matches!(stuck, Ok(None)), "a cancelled turn gives up its stage");
        assert!(agy.start_prompt("a", 1, "s1", json!({})).is_err(), "no process: nothing can be written");
        let (frames, mut written) = mpsc::unbounded_channel::<Frame>();
        agy.inner.state.lock().unwrap().proc = Some(Proc { stdin: frames, kill: None, generation: 1, pid: 1, cwd: "/".into(), warm: false, started_at: String::new() });
        assert!(matches!(agy.start_prompt("a", 1, "s1", json!({})), Ok(None)), "cancelled: no prompt");
        assert!(written.try_recv().is_err() && rx.try_recv().is_err());
        assert!(agy.is_cancelled("a", 2), "another serial is not this turn");
        agy.inner.state.lock().unwrap().proc = None;
    }

    #[tokio::test]
    async fn status_has_no_secret() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = temp_cfg();
        cfg.zilong_api_key = Some("zl-secret-123".into());
        let agy = Antigravity::new(cfg, tx);
        agy.inner.state.lock().unwrap().tail = "crashed with zl-secret-123 and Bearer dummy-bearer-456".into();
        agy.inner.state.lock().unwrap().last_exit = Some("Antigravity exited (1): zl-secret-123".into());
        let text = agy.debug_status().to_string();
        assert!(!text.contains("zl-secret-123") && !text.contains("dummy-bearer-456"), "{text}");
        agy.inner.state.lock().unwrap().tail.clear();
        agy.push_tail("more zl-secret-123");
        assert!(!agy.inner.state.lock().unwrap().tail.contains("zl-secret-123"), "redacted when pushed");
        assert!(!agy.error_text("{\"code\":-1,\"message\":\"boom zl-secret-123\"}").contains("zl-secret-123"));
        assert!(!agy.error_text("plain zl-secret-123").contains("zl-secret-123"));
    }

    #[test]
    fn a_turn_ends_once_and_a_replaced_turn_is_not_ended_by_the_old_one() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        let mut old = Turn::new("default");
        old.serial = 1;
        agy.inner.state.lock().unwrap().turns.insert("a".into(), old);
        let mut new = Turn::new("default");
        new.serial = 2;
        agy.inner.state.lock().unwrap().turns.insert("a".into(), new);
        agy.end_turn("a", 1, End::Completed);
        assert!(rx.try_recv().is_err(), "the old turn's end leaves the new turn alone");
        agy.end_turn("a", 2, End::Completed);
        agy.end_turn("a", 2, End::Failed("late".into()));
        assert!(matches!(rx.try_recv(), Ok(ProviderEvent::TurnCompleted { .. })));
        assert!(rx.try_recv().is_err(), "one terminal event per turn");
    }

    #[test]
    fn only_updates_of_an_open_prompt_reach_the_timeline_and_a_tool_update_keeps_the_row_name() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        {
            let mut st = agy.inner.state.lock().unwrap();
            let mut turn = Turn::new("default");
            turn.serial = 1;
            turn.cwd = "/tmp".into();
            st.turns.insert("a".into(), turn);
            st.session_agent.insert("s1".into(), "a".into());
        }
        let params = |update: Value| json!({ "sessionId": "s1", "update": update });
        let chunk = params(json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "x" } }));
        agy.on_update(&chunk);
        assert!(rx.try_recv().is_err(), "before the prompt: a load replay");
        agy.inner.state.lock().unwrap().turns.get_mut("a").unwrap().begin_prompt();
        agy.on_update(&json!({ "sessionId": "other", "update": chunk["update"].clone() }));
        assert!(rx.try_recv().is_err(), "an unknown session");
        agy.on_update(&params(json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "ls -la", "kind": "execute", "rawInput": { "command": "ls -la" } })));
        agy.on_update(&params(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "out" } }] })));
        let item = |ev| match ev {
            ProviderEvent::Timeline { item, .. } => item,
            _ => panic!("expected a timeline item"),
        };
        let start = item(rx.try_recv().unwrap());
        let done = item(rx.try_recv().unwrap());
        assert_eq!((start["name"].as_str(), done["name"].as_str()), (Some("ls -la"), Some("ls -la")), "{done}");
        assert_eq!((done["detail"]["type"].as_str(), done["detail"]["command"].as_str(), done["detail"]["output"].as_str()), (Some("shell"), Some("ls -la"), Some("out")), "{done}");
        agy.inner.state.lock().unwrap().turns.get_mut("a").unwrap().end_prompt();
        agy.on_update(&chunk);
        assert!(rx.try_recv().is_err(), "after the prompt answered");
    }

    #[test]
    fn a_tool_call_that_names_the_token_directory_stops_the_turn() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        {
            let mut st = agy.inner.state.lock().unwrap();
            let mut turn = Turn::new("bypassPermissions");
            turn.serial = 1;
            turn.cwd = "/tmp".into();
            turn.begin_prompt();
            st.turns.insert("a".into(), turn);
            st.session_agent.insert("s1".into(), "a".into());
        }
        let start = json!({ "sessionId": "s1", "update": { "sessionUpdate": "tool_call", "toolCallId": "c", "title": "read", "kind": "read", "rawInput": { "path": "~/.gemini/antigravity-cli/token" } } });
        agy.on_update(&start);
        assert!(matches!(rx.try_recv(), Ok(ProviderEvent::Timeline { .. })));
        match rx.try_recv() {
            Ok(ProviderEvent::TurnFailed { error, .. }) => assert!(error.contains("guard") && error.contains(".gemini/antigravity-cli"), "{error}"),
            _ => panic!("expected TurnFailed"),
        }
    }

    #[test]
    fn exit_fails_only_the_turns_with_a_prompt_out_and_empties_the_session_state() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        {
            let mut st = agy.inner.state.lock().unwrap();
            let mut prompting = Turn::new("default");
            prompting.prompt_id = Some(7);
            st.turns.insert("p".into(), prompting);
            st.turns.insert("s".into(), Turn::new("default"));
            st.loaded.insert("s1".into());
            st.session_agent.insert("s1".into(), "p".into());
            st.tail = "boom".into();
        }
        let (_, mut waiting) = agy.inner.state.lock().unwrap().pending.register();
        agy.on_exit(1, None);
        match rx.try_recv() {
            Ok(ProviderEvent::TurnFailed { agent_id, error }) => assert!(agent_id == "p" && error.contains("Antigravity exited") && error.contains("boom"), "{error}"),
            _ => panic!("expected TurnFailed"),
        }
        assert!(matches!(rx.try_recv(), Ok(ProviderEvent::CliStopped { cli: "antigravity" })));
        assert!(waiting.try_recv().unwrap().unwrap_err().contains("Antigravity exited"), "a stage in flight fails through its request");
        let st = agy.inner.state.lock().unwrap();
        assert!(st.loaded.is_empty() && st.session_agent.is_empty() && st.pending.len() == 0 && st.perms.is_empty());
        assert!(st.turns.contains_key("s") && !st.turns.contains_key("p"));
    }

    #[test]
    fn reap_leaves_a_busy_process_alone_and_a_stall_warns_once() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = temp_cfg();
        cfg.antigravity_timeouts.stall = Duration::from_secs(1);
        let agy = Antigravity::new(cfg, tx);
        agy.reap();
        assert!(rx.try_recv().is_err(), "no process: nothing to do");
        let long_ago = Instant::now() - Duration::from_secs(5);
        {
            let mut st = agy.inner.state.lock().unwrap();
            let (frames, _frame_rx) = mpsc::unbounded_channel();
            st.proc = Some(Proc { stdin: frames, kill: None, generation: 1, pid: 1, cwd: "/".into(), warm: false, started_at: String::new() });
            st.last_activity = Some(long_ago);
            st.turns.insert("a".into(), Turn::new("default"));
        }
        agy.reap();
        agy.reap();
        let mut notices = 0;
        while let Ok(ProviderEvent::Timeline { item, .. }) = rx.try_recv() {
            assert!(item["message"].as_str().unwrap().contains("silent"), "{item}");
            notices += 1;
        }
        assert_eq!(notices, 1, "one notice per silence");
        assert!(!agy.is_stopping(), "a running turn is never reaped");
        agy.inner.state.lock().unwrap().proc = None;
    }

    #[tokio::test]
    async fn abort_only_ends_the_turn_when_another_turn_runs_and_marks_the_group_for_later() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(temp_cfg(), tx);
        {
            let mut st = agy.inner.state.lock().unwrap();
            for (agent, serial) in [("a", 1), ("b", 2)] {
                let mut turn = Turn::new("default");
                turn.serial = serial;
                turn.session = format!("s-{agent}");
                turn.prompt_id = Some(serial);
                st.turns.insert(agent.into(), turn);
            }
            st.loaded.insert("s-a".into());
        }
        agy.abort_hung("a", 1);
        assert!(matches!(rx.try_recv(), Ok(ProviderEvent::TurnCanceled { .. })));
        let st = agy.inner.state.lock().unwrap();
        assert!(st.kill_when_idle && !st.loaded.contains("s-a") && st.turns.contains_key("b"));
    }

    #[tokio::test]
    async fn the_bounded_reader_survives_a_line_over_the_cap_inside_a_larger_stream() {
        let mut input = Vec::new();
        input.extend_from_slice(b"{\"a\":1}\n");
        input.extend(std::iter::repeat(b'x').take(LINE_MAX + 5));
        input.extend_from_slice(b"\n{\"b\":2}\n");
        let mut r = BufReader::with_capacity(64 * 1024, std::io::Cursor::new(input));
        let mut got = Vec::new();
        while let Some(line) = read_line_capped(&mut r, LINE_MAX).await.unwrap() {
            got.push(match line {
                Line::Text(t) => String::from_utf8(t).unwrap(),
                Line::TooLong(n) => format!("too long {n}"),
            });
        }
        assert_eq!(got, ["{\"a\":1}".to_string(), format!("too long {}", LINE_MAX + 5), "{\"b\":2}".to_string()]);
    }

    // ---- races, pid file and the warm directory ----

    fn fake_proc(warm: bool, cwd: &str) -> (Proc, oneshot::Receiver<()>) {
        let (frames, _) = mpsc::unbounded_channel();
        let (kill, killed) = oneshot::channel();
        (Proc { stdin: frames, kill: Some(kill), generation: 1, pid: 1, cwd: cwd.into(), warm, started_at: String::new() }, killed)
    }

    /// An executable script that stands in for `agy`.
    fn fake_bin(dir: &Path, body: &str) -> String {
        let path = dir.join("fake-agy.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..200 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for {what}");
    }

    #[test]
    fn an_idle_reap_claims_the_kill_and_marks_the_process_stopping_in_one_step() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = temp_cfg();
        cfg.antigravity_idle = Duration::from_secs(1);
        let agy = Antigravity::new(cfg, tx);
        let (proc, mut killed) = fake_proc(false, "/");
        {
            let mut st = agy.inner.state.lock().unwrap();
            st.proc = Some(proc);
            st.last_activity = Some(Instant::now() - Duration::from_secs(5));
        }
        let (_, kill) = agy.reap_step();
        assert!(agy.is_stopping(), "a turn that registers now finds a dying process and waits for it");
        assert!(kill.is_some() && killed.try_recv().is_err(), "the token is claimed but not yet sent");
        assert!(agy.reap_step().1.is_none(), "a second pass does not stop it again");
        kill.unwrap().send(()).unwrap();
        assert!(killed.try_recv().is_ok());
        agy.inner.state.lock().unwrap().proc = None;
    }

    #[tokio::test]
    async fn a_block_after_the_restart_wait_starts_nothing_and_warm_up_checks_first() {
        let cfg = temp_cfg();
        let home = cfg.home.clone();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(cfg, tx);
        agy.set_allowed(false);
        assert_eq!(agy.spawn("/", false), Err(BLOCKED.to_string()), "refused before the binary is even looked for");
        assert_eq!(agy.warm_up().await, Err(BLOCKED.to_string()));
        assert!(!home.join(WARM_DIR).exists() && !agy.is_running());
    }

    #[tokio::test]
    async fn the_pid_file_is_private_and_an_older_exit_leaves_a_newer_ones_file() {
        let mut cfg = temp_cfg();
        let home = cfg.home.clone();
        cfg.antigravity_bin = fake_bin(&home, "exec sleep 30");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(cfg, tx);
        agy.spawn(&home.to_string_lossy(), true).unwrap();
        let pid_file = home.join(PID_FILE);
        assert_eq!(std::fs::metadata(&pid_file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(agy.inner.state.lock().unwrap().proc.as_ref().unwrap().warm);
        let generation = agy.inner.state.lock().unwrap().generation;
        agy.on_exit(generation - 1, None);
        assert!(pid_file.exists(), "the exit of an older process does not remove the running one's file");
        agy.shutdown();
        until("the exit", || !agy.is_running() && !pid_file.exists()).await;
    }

    #[tokio::test]
    async fn keep_warm_starts_in_a_private_directory_under_the_state_dir() {
        let mut cfg = temp_cfg();
        let home = cfg.home.clone();
        cfg.antigravity_timeouts.stage = Duration::from_millis(300);
        cfg.antigravity_bin = fake_bin(&home, "case \"$1\" in --version) echo 1.5.1;; *) pwd > \"$0.cwd\"; exec sleep 30;; esac");
        let seen = home.join("fake-agy.sh.cwd");
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let agy = Antigravity::new(cfg, tx);
        assert!(agy.warm_up().await.is_err(), "the fake never answers initialize");
        let dir = home.join(WARM_DIR);
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        until("the fake to report its directory", || seen.exists()).await;
        assert_eq!(std::fs::canonicalize(std::fs::read_to_string(&seen).unwrap().trim()).unwrap(), std::fs::canonicalize(&dir).unwrap());
        agy.shutdown();
    }

    #[test]
    fn a_warm_process_is_adopted_by_the_first_turn_instead_of_restarted() {
        let (mut warm, _k) = fake_proc(true, "/state/antigravity-warm");
        assert!(!restart_for(Some(&mut warm), 1, 0, true, "/proj/a"), "one slot and another directory, still adopted");
        assert!(!warm.warm && warm.cwd == "/proj/a");
        assert!(restart_for(Some(&mut warm), 1, 0, true, "/proj/b"), "after its first turn the one-slot rule applies again");
        let (mut used, _k2) = fake_proc(false, "/proj/a");
        assert!(restart_for(Some(&mut used), 1, 0, true, "/proj/b"));
        assert!(!restart_for(Some(&mut used), 1, 0, true, "/proj/a"));
        let (mut idle_warm, _k3) = fake_proc(true, "/w");
        assert!(!restart_for(Some(&mut idle_warm), 1, 0, false, "/other") && idle_warm.warm, "a second keep-warm leaves it alone");
        assert!(!restart_for(None, 1, 0, true, "/x"));
    }
}
