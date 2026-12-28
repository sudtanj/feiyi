//! One shared `opencode serve` for every OpenCode agent in every project.
//!
//! The daemon spawns the server on 127.0.0.1 in its own process group, reads one SSE stream and
//! routes events by session id; every request carries the agent's project directory. Turns map
//! onto sessions: `prompt_async` starts one, the stream reports it, `abort` stops it. The group
//! is killed as a whole (SIGTERM, then SIGKILL) because the npm launcher leaves a child behind
//! its parent. With `opencode_keep_warm` (the default) the manager starts it with the daemon;
//! otherwise it starts on first use and stops after `opencode_idle` with no running turns.

use super::opencode_events::{self as events, Ask, Step, Tracker};
use super::opencode_http::{self as http, redact, scrub, Client};
use super::{AgentSpec, EventTx, ProviderEvent};
use crate::config::Config;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const ABORT_TIMEOUT: Duration = Duration::from_secs(5);
/// A good abort should end the turn on its own; this is the wait before ending it here.
const ABORT_FALLBACK: Duration = Duration::from_secs(10);
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_DEAD: Duration = Duration::from_secs(60);
const KILL_GRACE: Duration = Duration::from_secs(3);
const TAIL_MAX: usize = 2048;
const LINE_MAX: usize = 8192;
const PID_FILE: &str = "opencode.pid";
const MODELS_FILE: &str = "opencode-models.json";
const NO_PROVIDER: &str = "No OpenCode provider is connected. Run `opencode auth login` on the machine running feiyi, then try again.";

struct Proc {
    /// None until the ready line was seen: the password is not used before.
    client: Option<Arc<Client>>,
    pgid: i32,
    pid: u32,
    port: u16,
    generation: u64,
    kill: Option<oneshot::Sender<()>>,
    started_at: String,
}

struct Turn {
    serial: u64,
    session: String,
    cwd: String,
    tracker: Tracker,
    /// Permission requests shown to the user and not answered yet.
    pending: HashSet<String>,
    aborting: bool,
}

#[derive(Default)]
struct Stream {
    connected: bool,
    last_event: Option<Instant>,
    reconnects: u64,
    path: &'static str,
}

#[derive(Default)]
struct State {
    proc: Option<Proc>,
    /// SIGTERM was sent and the group is not confirmed gone yet.
    stopping: bool,
    generation: u64,
    stream: Stream,
    session_agent: HashMap<String, String>,
    turns: HashMap<String, Turn>,
    /// Sessions already checked against their directory in this generation.
    known_sessions: HashSet<String>,
    models: Option<Value>,
    models_at: Option<Instant>,
    last_activity: Option<Instant>,
    /// Set while another CLI is active: nothing may start the server.
    blocked: bool,
    stderr_tail: String,
    /// agentId -> session whose abort failed; the next turn aborts it first.
    abort_retry: HashMap<String, String>,
    /// Agents canceled before their turn was registered (cold start); `start_turn` ends them.
    canceled: HashSet<String>,
    next_serial: u64,
    restarts: u64,
    port_race_retries: u64,
    last_exit: Option<String>,
    password: String,
}

struct Inner {
    stream_dead: Duration,
    abort_fallback: Duration,
    cfg: Config,
    events: EventTx,
    start_lock: tokio::sync::Mutex<()>,
    state: Mutex<State>,
}

#[derive(Clone)]
pub struct OpenCode {
    inner: Arc<Inner>,
}

enum End {
    Completed,
    Canceled,
    Failed(String),
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// A fixed port must be free right now; otherwise any free port.
fn pick_port(fixed: Option<u16>) -> Result<u16, String> {
    match fixed {
        Some(port) => std::net::TcpListener::bind(("127.0.0.1", port)).map(|_| port).map_err(|e| format!("port {port} (PASEO_OPENCODE_PORT) is in use or not available: {e}")),
        None => std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|l| l.local_addr()).map(|a| a.port()).map_err(|e| format!("no free port for OpenCode: {e}")),
    }
}

fn is_port_in_use(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("eaddrinuse") || t.contains("address already in use")
}

/// Three attempts in total on a daemon-chosen port (another process can take it between the pick
/// and the child's bind), one on a fixed port. Only an in-use failure is retried.
async fn spawn_with_retries<T, F, Fut>(fixed: Option<u16>, mut spawn: F) -> Result<T, String>
where
    F: FnMut(u16) -> Fut,
    Fut: Future<Output = Result<T, String>>,
{
    let attempts = if fixed.is_some() { 1 } else { 3 };
    let mut last = String::new();
    for _ in 0..attempts {
        match spawn(pick_port(fixed)?).await {
            Ok(done) => return Ok(done),
            Err(e) if is_port_in_use(&e) => last = e,
            Err(e) => return Err(e),
        }
    }
    Err(last)
}

fn is_ready_line(line: &str) -> bool {
    line.to_ascii_lowercase().contains("listening on")
}

async fn wait_ready(rx: oneshot::Receiver<()>, limit: Duration) -> Result<(), String> {
    match tokio::time::timeout(limit, rx).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("it exited or closed its output".into()),
        Err(_) => Err(format!("no ready line within {limit:?}")),
    }
}

/// Keep the newest `TAIL_MAX` bytes, cut on a character boundary.
fn push_tail(tail: &mut String, line: &str) {
    tail.push_str(line);
    tail.push('\n');
    if tail.len() > TAIL_MAX {
        let mut cut = tail.len() - TAIL_MAX;
        while !tail.is_char_boundary(cut) {
            cut += 1;
        }
        tail.drain(..cut);
    }
}

fn missing_binary_message(bin: &str) -> String {
    format!("OpenCode ({bin}) was not found. Install it with `npm i -g opencode-ai` or `curl -fsSL https://opencode.ai/install | bash`, or set PASEO_OPENCODE_BIN to its path.")
}

fn should_reap(keep_warm: bool, idle: Duration, since_activity: Duration, busy: bool) -> bool {
    !keep_warm && !idle.is_zero() && !busy && since_activity >= idle
}

/// 1, 2, 4, 8 s, then 10 s.
fn backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(4)).min(10))
}

/// Whether a `/proc/<pid>/cmdline` is `opencode serve`, run directly or through `node` or `sh`.
fn is_opencode_serve(cmdline: &[u8]) -> bool {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    args.windows(2).any(|w| w[1] == b"serve" && w[0].rsplit(|b| *b == b'/').next() == Some(b"opencode".as_slice()))
}

fn prompt_body(mode_id: &str, provider_id: &str, model_id: &str, system: &str, text: &str) -> Value {
    let mut body = json!({
        "agent": if mode_id == "plan" { "plan" } else { "build" },
        "model": { "providerID": provider_id, "modelID": model_id },
        "parts": [{ "type": "text", "text": text }],
    });
    if !system.is_empty() {
        body["system"] = json!(system);
    }
    body
}

fn sum_rss_mb(server_kb: u64, others_kb: &[u64]) -> u64 {
    others_kb.iter().fold(server_kb,|sum, kb| sum.saturating_add(*kb)) / 1024
}

fn group_gone(pgid: i32) -> bool {
    // SAFETY: signal 0 only probes for the group.
    unsafe { libc::killpg(pgid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
}

async fn wait_group_gone(pgid: i32, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    loop {
        if group_gone(pgid) {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// SIGTERM to the group, SIGKILL when it is still there after `grace`.
async fn kill_group_with(pgid: i32, grace: Duration) {
    if pgid <= 1 {
        return;
    }
    // SAFETY: killpg only signals the group; pgid is the leader pid of a child this daemon spawned.
    unsafe { libc::killpg(pgid, libc::SIGTERM) };
    if !wait_group_gone(pgid, grace).await {
        unsafe { libc::killpg(pgid, libc::SIGKILL) };
        wait_group_gone(pgid, Duration::from_secs(2)).await;
    }
}

fn proc_stat(pid: i32) -> Option<(i32, u64)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit(") ").next()?.split_whitespace();
    let pgrp = fields.nth(2)?.parse().ok()?;
    let statm = std::fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no preconditions.
    let page_kb = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64) / 1024;
    Some((pgrp, pages * page_kb))
}

/// Resident size, in kB, of the group leader and of every other member of its group.
fn group_rss_kb(pgid: i32) -> (u64, Vec<u64>) {
    let mut server = 0;
    let mut others = Vec::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        match proc_stat(pid) {
            Some((group, kb)) if group == pgid && pid == pgid => server = kb,
            Some((group, kb)) if group == pgid => others.push(kb),
            _ => {}
        }
    }
    (server, others)
}

fn same_dir(reported: &str, cwd: &str) -> bool {
    reported == cwd || std::fs::canonicalize(reported).is_ok_and(|p| p == Path::new(cwd))
}

/// Start time of a process in clock ticks since boot (field 22 of `/proc/<pid>/stat`).
fn start_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(") ").next()?.split_whitespace().nth(19)?.parse().ok()
}

/// Kill an `opencode serve` group a crashed daemon left behind. Nothing ever attaches to it.
/// The pid file holds `<pid> <start time>`; a reused pid has another start time and is left alone.
fn sweep_stale(cfg: &Config) {
    let path = cfg.home.join(PID_FILE);
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut fields = text.split_whitespace();
    let Some(pid) = fields.next().and_then(|t| t.parse::<i32>().ok()) else { return };
    let started = fields.next().and_then(|t| t.parse::<u64>().ok());
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    if pid > 1 && started.is_some() && start_time(pid) == started && is_opencode_serve(&cmdline) {
        crate::log!("opencode: stopping a server left behind by an earlier daemon (pid {pid})");
        // SAFETY: the pid file names a group leader this daemon started; its start time and cmdline guard against a reused pid.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
    let _ = std::fs::remove_file(&path);
}

/// An empty 0700 directory outside the state dir: OpenCode must not treat the state dir as a project.
fn neutral_dir() -> Result<PathBuf, String> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(std::env::temp_dir);
    // SAFETY: geteuid has no preconditions.
    let dir = base.join(format!("feiyi-opencode-{}", unsafe { libc::geteuid() }));
    std::fs::create_dir_all(&dir).and_then(|_| std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

impl OpenCode {
    pub fn new(cfg: Config, events: EventTx) -> OpenCode {
        sweep_stale(&cfg);
        let models = Self::disk_models(&cfg);
        let state = State { models, ..State::default() };
        // Tests only: `PASEO_OPENCODE_TEST_TIMEOUTS=<ms>` shortens both waits; unset, nothing changes.
        let short = std::env::var("PASEO_OPENCODE_TEST_TIMEOUTS").ok().and_then(|v| v.parse().ok()).filter(|ms: &u64| *ms > 0).map(Duration::from_millis);
        let (stream_dead, abort_fallback) = (short.unwrap_or(STREAM_DEAD), short.unwrap_or(ABORT_FALLBACK));
        OpenCode { inner: Arc::new(Inner { stream_dead, abort_fallback, cfg, events, start_lock: tokio::sync::Mutex::new(()), state: Mutex::new(state) }) }
    }

    fn models_path(cfg: &Config) -> PathBuf {
        cfg.home.join(MODELS_FILE)
    }

    fn disk_models(cfg: &Config) -> Option<Value> {
        std::fs::read(Self::models_path(cfg)).ok().and_then(|b| events::parse_cache(&b))
    }

    /// True while the group is being stopped too, until it is confirmed gone.
    pub fn is_running(&self) -> bool {
        self.inner.state.lock().unwrap().proc.is_some()
    }

    pub fn is_stopping(&self) -> bool {
        self.inner.state.lock().unwrap().stopping
    }

    fn emit(&self, ev: ProviderEvent) {
        let _ = self.inner.events.send(ev);
    }

    fn current(&self, generation: u64) -> bool {
        let st = self.inner.state.lock().unwrap();
        !st.stopping && st.proc.as_ref().map(|p| p.generation) == Some(generation)
    }

    fn client(&self) -> Option<Arc<Client>> {
        self.inner.state.lock().unwrap().proc.as_ref().and_then(|p| p.client.clone())
    }

    fn with_turn<R>(&self, agent_id: &str, f: impl FnOnce(&mut Turn) -> R) -> Option<R> {
        self.inner.state.lock().unwrap().turns.get_mut(agent_id).map(f)
    }

    fn take_turn(&self, agent_id: &str) -> Option<Turn> {
        let mut st = self.inner.state.lock().unwrap();
        st.session_agent.retain(|_, a| a != agent_id);
        st.turns.remove(agent_id)
    }

    /// The only place a turn ends: it is removed first, so exactly one terminal event goes out.
    fn end_turn(&self, agent_id: &str, end: End) {
        if self.take_turn(agent_id).is_none() {
            return;
        }
        self.inner.state.lock().unwrap().last_activity = Some(Instant::now());
        let agent_id = agent_id.to_string();
        self.emit(match end {
            End::Completed => ProviderEvent::TurnCompleted { agent_id },
            End::Canceled => ProviderEvent::TurnCanceled { agent_id, reason: "interrupted".into() },
            End::Failed(error) => ProviderEvent::TurnFailed { agent_id, error },
        });
    }

    fn fail_turns(&self, error: &str) {
        let agents: Vec<String> = self.inner.state.lock().unwrap().turns.keys().cloned().collect();
        for agent_id in agents {
            self.end_turn(&agent_id, End::Failed(error.to_string()));
        }
    }

    pub fn forget(&self, agent_id: &str) {
        self.take_turn(agent_id);
    }

    // ---- process ----

    async fn ensure_started(&self) -> Result<Arc<Client>, String> {
        let _guard = self.inner.start_lock.lock().await;
        let cfg = &self.inner.cfg;
        {
            let st = self.inner.state.lock().unwrap();
            if st.stopping {
                return Err("OpenCode is still stopping".into());
            }
            if let Some(client) = st.proc.as_ref().and_then(|p| p.client.clone()) {
                return Ok(client);
            }
            if st.blocked {
                return Err("OpenCode is stopped while another CLI is active".into());
            }
        }
        if !super::binary_available(&cfg.opencode_bin) {
            return Err(missing_binary_message(&cfg.opencode_bin));
        }
        let neutral = neutral_dir()?;
        let password = format!("{}{}", crate::util::new_id(), crate::util::new_id());
        let client = spawn_with_retries(cfg.opencode_port, |port| {
            let (this, neutral, password) = (self.clone(), neutral.clone(), password.clone());
            async move {
                if this.inner.state.lock().unwrap().blocked {
                    return Err("OpenCode is stopped while another CLI is active".to_string());
                }
                let started = this.start_server(port, &neutral, &password).await;
                if started.as_ref().is_err_and(|e| is_port_in_use(e)) {
                    this.inner.state.lock().unwrap().port_race_retries += 1;
                }
                started
            }
        })
        .await?;
        self.inner.state.lock().unwrap().last_activity = Some(Instant::now());
        Ok(client)
    }

    fn spawn_child(&self, port: u16, password: &str, neutral: &Path) -> Result<Child, String> {
        let cfg = &self.inner.cfg;
        let vars = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        let mut cmd = Command::new(&cfg.opencode_bin);
        cmd.arg("serve")
            .args(["--hostname", "127.0.0.1", "--port"])
            .arg(port.to_string())
            .current_dir(neutral)
            .env_clear()
            .envs(crate::mcp::opencode_env(vars))
            .env("OPENCODE_SERVER_PASSWORD", password)
            .env(crate::mcp::OPENCODE_NO_UPDATE.0, crate::mcp::OPENCODE_NO_UPDATE.1)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        if let Some(config) = crate::mcp::opencode_config(cfg) {
            cmd.env("OPENCODE_CONFIG_CONTENT", config);
        }
        super::deprioritize(&mut cmd, cfg);
        // New: the server dies with the daemon even when the daemon is killed. The kernel ties this
        // to the spawning thread, which is the main thread because the runtime is current-thread.
        #[cfg(target_os = "linux")]
        // SAFETY: the closure runs between fork and exec and only calls prctl.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong, 0 as libc::c_ulong);
                Ok(())
            });
        }
        cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { missing_binary_message(&cfg.opencode_bin) } else { format!("failed to start {}: {e}", cfg.opencode_bin) })
    }

    /// Reads a pipe for the life of the child, so it never blocks on a full pipe. Lines go into the
    /// stderr tail; the first ready line fires `ready`.
    fn drain<R: AsyncRead + Unpin + Send + 'static>(&self, mut pipe: R, mut ready: Option<oneshot::Sender<()>>) -> JoinHandle<()> {
        let this = self.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            let mut line: Vec<u8> = Vec::new();
            loop {
                let n = match pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                for &b in &buf[..n] {
                    if b != b'\n' {
                        if line.len() < LINE_MAX {
                            line.push(b);
                        }
                        continue;
                    }
                    this.on_line(&String::from_utf8_lossy(&line), &mut ready);
                    line.clear();
                }
            }
            if !line.is_empty() {
                this.on_line(&String::from_utf8_lossy(&line), &mut ready);
            }
        })
    }

    fn on_line(&self, line: &str, ready: &mut Option<oneshot::Sender<()>>) {
        if is_ready_line(line) {
            if let Some(tx) = ready.take() {
                let _ = tx.send(());
            }
        }
        push_tail(&mut self.inner.state.lock().unwrap().stderr_tail, line);
    }

    /// One attempt: spawn, wait for the ready line, then open the stream. The password is first
    /// used after the ready line, with the child still alive.
    async fn start_server(&self, port: u16, neutral: &Path, password: &str) -> Result<Arc<Client>, String> {
        if let Err(e) = crate::mcp::write_opencode_key_file(&self.inner.cfg) {
            crate::warn!("could not write the OpenCode key file: {e}");
        }
        let mut child = self.spawn_child(port, password, neutral)?;
        let (Some(pid), Some(stdout), Some(stderr)) = (child.id(), child.stdout.take(), child.stderr.take()) else {
            return Err("OpenCode exited as it started".into());
        };
        let pgid = pid as i32;
        let (ready_tx, ready_rx) = oneshot::channel();
        let (kill_tx, mut kill_rx) = oneshot::channel::<()>();
        let generation = {
            let mut st = self.inner.state.lock().unwrap();
            st.generation += 1;
            if st.generation > 1 {
                st.restarts += 1;
            }
            st.password = password.to_string();
            st.stderr_tail.clear();
            st.last_activity = Some(Instant::now());
            let generation = st.generation;
            st.proc = Some(Proc { client: None, pgid, pid, port, generation, kill: Some(kill_tx), started_at: crate::util::now_iso() });
            generation
        };
        let pid_line = match start_time(pid as i32) {
            Some(started) => format!("{pid} {started}\n"),
            None => format!("{pid}\n"),
        };
        if let Err(e) = crate::util::write_atomic(&self.inner.cfg.home.join(PID_FILE), pid_line.as_bytes(), false) {
            crate::warn!("could not write the OpenCode pid file: {e}");
        }
        crate::log!("opencode serve started (generation {generation}, port {port})");
        let out = self.drain(stdout, Some(ready_tx));
        let err = self.drain(stderr, None);
        let this = self.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                status = child.wait() => status,
                _ = &mut kill_rx => tokio::join!(kill_group_with(pgid, KILL_GRACE), child.wait()).1,
            };
            // The leader is gone; a launcher's child or a tool's process may not be.
            kill_group_with(pgid, KILL_GRACE).await;
            let _ = tokio::time::timeout(Duration::from_secs(1), async {
                let _ = out.await;
                let _ = err.await;
            })
            .await;
            this.on_exit(generation, status.ok());
        });

        if let Err(why) = wait_ready(ready_rx, READY_TIMEOUT).await {
            self.kill_and_wait().await;
            return Err(format!("OpenCode server did not start ({why}): {}", self.tail()));
        }
        if !self.current(generation) {
            self.kill_and_wait().await;
            return Err(format!("OpenCode server exited right after starting: {}", self.tail()));
        }
        let client = Arc::new(Client::new(port, password)?.redacting(self.inner.cfg.zilong_api_key.as_deref().unwrap_or_default()));
        // Something else may hold the port, or the server may ignore the password: 401 or nothing is trusted.
        let probe = client.status_without_password("/session", CALL_TIMEOUT).await;
        if !matches!(probe, Ok(401)) {
            self.kill_and_wait().await;
            return Err(match probe {
                Ok(status) => format!("OpenCode answered {status} without the password, so feiyi did not use it. Check the OpenCode version and what else listens on port {port}."),
                Err(e) => format!("OpenCode did not answer the password check: {e}"),
            });
        }
        if let Some(p) = self.inner.state.lock().unwrap().proc.as_mut() {
            p.client = Some(client.clone());
        }
        let (connected_tx, connected_rx) = oneshot::channel();
        tokio::spawn(self.clone().stream_loop(client.clone(), generation, Some(connected_tx)));
        if !matches!(tokio::time::timeout(READY_TIMEOUT, connected_rx).await, Ok(Ok(()))) {
            self.kill_and_wait().await;
            return Err("OpenCode did not open its event stream within 30 s".into());
        }
        Ok(client)
    }

    fn tail(&self) -> String {
        let st = self.inner.state.lock().unwrap();
        scrub(st.stderr_tail.trim(), &st.password)
    }

    /// Error text from the server or its stream, without the password, bearer values or the zilong key.
    fn scrubbed(&self, text: &str) -> String {
        let text = scrub(text, &self.inner.state.lock().unwrap().password);
        redact(&text, &[self.inner.cfg.zilong_api_key.as_deref().unwrap_or_default()])
    }

    fn stop(&self) {
        let mut st = self.inner.state.lock().unwrap();
        let kill = st.proc.as_mut().and_then(|p| p.kill.take());
        if let Some(kill) = kill {
            st.stopping = true;
            let _ = kill.send(());
        }
    }

    async fn kill_and_wait(&self) {
        self.stop();
        for _ in 0..200 {
            if !self.is_running() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// The group is gone: fail what was running, wake the CLI queue.
    fn on_exit(&self, generation: u64, status: Option<ExitStatus>) {
        let tail = {
            let mut st = self.inner.state.lock().unwrap();
            if st.proc.as_ref().map(|p| p.generation) == Some(generation) {
                st.proc = None;
            }
            // Before `stopping` clears: the next start rewrites the key, and must not lose it to this.
            if st.proc.is_none() {
                let _ = crate::mcp::remove_opencode_key_file(&self.inner.cfg);
            }
            st.stopping = false;
            st.known_sessions.clear();
            st.stream = Stream::default();
            let tail = scrub(st.stderr_tail.trim(), &st.password);
            let code = status.map(|s| s.to_string()).unwrap_or_else(|| "unknown status".into());
            st.last_exit = Some(crate::util::truncate(&format!("{code}: {tail}"), TAIL_MAX));
            tail
        };
        let _ = std::fs::remove_file(self.inner.cfg.home.join(PID_FILE));
        crate::log!("opencode serve exited (generation {generation})");
        self.fail_turns(&if tail.is_empty() { "OpenCode server exited".to_string() } else { format!("OpenCode server exited: {tail}") });
        self.emit(ProviderEvent::CliStopped { cli: "opencode" });
    }

    /// Stop the server when nothing has used it for `opencode_idle`.
    pub fn reap(&self) {
        let cfg = &self.inner.cfg;
        let idle = {
            let st = self.inner.state.lock().unwrap();
            let since = st.last_activity.map(|t| t.elapsed()).unwrap_or(Duration::MAX);
            st.proc.is_some() && !st.stopping && should_reap(cfg.opencode_keep_warm, cfg.opencode_idle, since, !st.turns.is_empty())
        };
        if idle {
            crate::log!("opencode serve idle; stopping it");
            self.stop();
        }
    }

    pub fn shutdown(&self) {
        self.stop();
        let _ = crate::mcp::remove_opencode_key_file(&self.inner.cfg);
    }

    /// Allow or forbid starting the server (only one CLI runs at a time).
    pub fn set_allowed(&self, allowed: bool) {
        self.inner.state.lock().unwrap().blocked = !allowed;
    }

    /// The server plus everything in its process group, for capacity `observe()`.
    pub fn rss_mb(&self) -> u64 {
        let pgid = self.inner.state.lock().unwrap().proc.as_ref().map(|p| p.pgid);
        pgid.map(group_rss_kb).map(|(server, others)| sum_rss_mb(server, &others)).unwrap_or(0)
    }

    pub async fn warm_up(&self) -> Result<(), String> {
        let client = self.ensure_started().await?;
        self.fetch_models(&client).await.map(|_| ())
    }

    pub fn debug_status(&self) -> Value {
        let cfg = &self.inner.cfg;
        let st = self.inner.state.lock().unwrap();
        let password = st.password.as_str();
        let active: Vec<Value> = st.turns.iter().map(|(agent, t)| json!({ "agentId": agent, "sessionId": t.session })).collect();
        json!({
            "running": st.proc.is_some(),
            "stopping": st.stopping,
            "pid": st.proc.as_ref().map(|p| p.pid),
            "generation": st.generation,
            "port": st.proc.as_ref().map(|p| p.port),
            "portSource": if cfg.opencode_port.is_some() { "fixed" } else { "picked" },
            "version": Value::Null,
            "sse": {
                "connected": st.stream.connected,
                "lastEventSecs": st.stream.last_event.map(|t| t.elapsed().as_secs()),
                "reconnects": st.stream.reconnects,
                "path": st.stream.path,
            },
            "startedAt": st.proc.as_ref().map(|p| p.started_at.clone()),
            // The status only: the output tail is in the failed turn's error, and a status cannot hold a secret.
            "lastExit": st.last_exit.as_deref().and_then(|e| e.split(':').next()).map(|e| scrub(e, password)),
            "restarts": st.restarts,
            "portRaceRetries": st.port_race_retries,
            "modelCache": {
                "ageSecs": st.models_at.map(|t| t.elapsed().as_secs()),
                "count": st.models.as_ref().and_then(|m| m.as_array()).map(|a| a.len()),
            },
            "binaryAvailable": super::binary_available(&cfg.opencode_bin),
            "activeTurns": active,
            "idleSecs": st.last_activity.map(|t| t.elapsed().as_secs()),
        })
    }

    // ---- models ----

    async fn fetch_models(&self, client: &Client) -> Result<Value, String> {
        let providers = client.json("GET", "/provider", None, None, CALL_TIMEOUT).await?;
        let config = client.json("GET", "/config", None, None, CALL_TIMEOUT).await.unwrap_or(Value::Null);
        let models = events::build_models(&providers, &config);
        if models.as_array().is_some_and(|a| !a.is_empty()) {
            {
                let mut st = self.inner.state.lock().unwrap();
                st.models = Some(models.clone());
                st.models_at = Some(Instant::now());
            }
            if let Err(e) = crate::util::write_atomic(&Self::models_path(&self.inner.cfg), models.to_string().as_bytes(), false) {
                crate::warn!("could not cache OpenCode models: {e}");
            }
        }
        Ok(models)
    }

    pub async fn list_models(&self) -> Result<Value, String> {
        let cached = self.inner.state.lock().unwrap().models.clone();
        if let Some(models) = cached {
            return Ok(models);
        }
        let client = self.ensure_started().await?;
        self.fetch_models(&client).await
    }

    /// The model list from an earlier fetch, without starting anything. Falls back to the disk copy.
    pub fn cached_models(&self) -> Option<Value> {
        let cached = self.inner.state.lock().unwrap().models.clone();
        cached.or_else(|| Self::disk_models(&self.inner.cfg))
    }

    /// Drop the cached list so the next `list_models` asks the server again.
    pub fn clear_models(&self) {
        self.inner.state.lock().unwrap().models = None;
    }

    /// `(providerID, modelID)` for a turn: the agent's model, or the list's default.
    async fn resolve_model(&self, client: &Client, wanted: Option<&str>) -> Result<(String, String), String> {
        if let Some(id) = wanted {
            events::split_model(id)?;
        }
        let mut models = self.inner.state.lock().unwrap().models.clone();
        let mut fetched = false;
        loop {
            let list = match models.take() {
                Some(list) => list,
                None => {
                    fetched = true;
                    self.fetch_models(client).await?
                }
            };
            let entries = list.as_array().cloned().unwrap_or_default();
            if entries.is_empty() {
                return Err(NO_PROVIDER.into());
            }
            let found = entries.iter().find(|m| match wanted {
                Some(id) => m["id"] == id,
                None => m["isDefault"] == true,
            });
            if let Some(m) = found.or_else(|| wanted.is_none().then(|| &entries[0])) {
                return events::split_model(m["id"].as_str().unwrap_or_default());
            }
            if fetched {
                return Err(format!("OpenCode model {:?} is not available; pick another model from the list", wanted.unwrap_or_default()));
            }
        }
    }

    // ---- turns ----

    pub async fn run_turn(&self, spec: AgentSpec, text: String) -> Result<(), String> {
        self.inner.state.lock().unwrap().canceled.remove(&spec.id);
        let result = self.start_turn(&spec, &text).await;
        if result.is_err() {
            self.forget(&spec.id);
        }
        result
    }

    async fn start_turn(&self, spec: &AgentSpec, text: &str) -> Result<(), String> {
        let cwd = http::valid_cwd(&spec.cwd)?.to_string_lossy().into_owned();
        let stored = spec.session_id.as_deref().filter(|s| !s.is_empty());
        if let Some(id) = stored.filter(|id| !http::valid_id(id)) {
            return Err(format!("OpenCode session id {id:?} not found: it is not a valid id"));
        }
        let wanted = spec.model.as_deref().filter(|m| !m.is_empty() && *m != "default");
        if let Some(id) = wanted {
            events::split_model(id)?;
        }
        let client = self.ensure_started().await?;
        let mode = spec.mode_id.as_deref().unwrap_or("build");
        let (provider, model) = self.resolve_model(&client, wanted).await?;
        let retry = self.inner.state.lock().unwrap().abort_retry.remove(&spec.id);
        if let Some(old) = retry {
            self.post_abort(&client, &old, &cwd).await;
            // Its events are in flight; let them pass before the new turn can see them.
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let session = self.session_for(&client, spec, stored, &cwd).await?;
        let note = (!crate::uploads::image_paths(text).is_empty()).then_some("Note: images are not supported by OpenCode in feiyi, so the attached images were not sent.");
        let sent = match note {
            Some(note) => format!("{text}\n\n{note}"),
            None => text.to_string(),
        };
        self.forget(&spec.id);
        {
            let mut st = self.inner.state.lock().unwrap();
            st.next_serial += 1;
            let serial = st.next_serial;
            let tracker = Tracker::new(&session, now_ms(), &format!("{provider}/{model}"), mode == "bypassPermissions").in_dir(&cwd);
            st.session_agent.insert(session.clone(), spec.id.clone());
            st.turns.insert(spec.id.clone(), Turn { serial, session: session.clone(), cwd: cwd.clone(), tracker, pending: HashSet::new(), aborting: false });
            st.last_activity = Some(Instant::now());
        }
        if self.inner.state.lock().unwrap().canceled.remove(&spec.id) {
            self.end_turn(&spec.id, End::Canceled);
            return Ok(());
        }
        if let Some(note) = note {
            self.emit(ProviderEvent::Timeline { agent_id: spec.id.clone(), item: json!({ "type": "notification", "level": "warning", "message": note }) });
        }
        let body = prompt_body(mode, &provider, &model, spec.system_prompt.as_deref().unwrap_or(""), &sent);
        self.post_prompt(&client, &session, &cwd, &body, &sent).await
    }

    /// The agent's session: the stored one (checked once per generation against its directory),
    /// or a new one in the agent's directory.
    async fn session_for(&self, client: &Client, spec: &AgentSpec, stored: Option<&str>, cwd: &str) -> Result<String, String> {
        let Some(id) = stored else {
            let created = client.json("POST", "/session", Some(cwd), Some(&json!({})), CALL_TIMEOUT).await?;
            let id = created["id"].as_str().filter(|id| http::valid_id(id)).ok_or("OpenCode returned a session id feiyi cannot use")?.to_string();
            self.inner.state.lock().unwrap().known_sessions.insert(id.clone());
            self.emit(ProviderEvent::SessionStarted { agent_id: spec.id.clone(), session_id: id.clone() });
            return Ok(id);
        };
        let known = self.inner.state.lock().unwrap().known_sessions.contains(id);
        if !known {
            let path = format!("/session/{}", http::encode_segment(id)?);
            let info = client.json("GET", &path, Some(cwd), None, CALL_TIMEOUT).await.map_err(|e| if e.starts_with("HTTP 404") { format!("OpenCode session {id} was not found") } else { e })?;
            if let Some(dir) = info["directory"].as_str().filter(|d| !same_dir(d, cwd)) {
                return Err(format!("OpenCode session {id} was not found in {cwd}: it belongs to {dir}"));
            }
            self.inner.state.lock().unwrap().known_sessions.insert(id.to_string());
        }
        Ok(id.to_string())
    }

    /// A call that timed out may still have arrived: look for the message before sending again.
    async fn post_prompt(&self, client: &Client, session: &str, cwd: &str, body: &Value, text: &str) -> Result<(), String> {
        let seg = http::encode_segment(session)?;
        let path = format!("/session/{seg}/prompt_async");
        let sent_at = now_ms();
        match client.json("POST", &path, Some(cwd), Some(body), CALL_TIMEOUT).await {
            Err(e) if e == "timed out" => {
                let messages = client.json("GET", &format!("/session/{seg}/message"), Some(cwd), None, CALL_TIMEOUT).await?;
                if events::delivered(&messages, text, sent_at) {
                    return Ok(());
                }
                client.json("POST", &path, Some(cwd), Some(body), CALL_TIMEOUT).await.map(|_| ())
            }
            other => other.map(|_| ()),
        }
    }

    async fn post_abort(&self, client: &Client, session: &str, cwd: &str) -> bool {
        let Ok(seg) = http::encode_segment(session) else { return false };
        match client.json("POST", &format!("/session/{seg}/abort"), Some(cwd), None, ABORT_TIMEOUT).await {
            Ok(_) => true,
            Err(e) => {
                crate::warn!("opencode: abort failed: {e}");
                false
            }
        }
    }

    pub async fn interrupt(&self, agent_id: &str) {
        let client = self.client();
        let target = {
            let mut guard = self.inner.state.lock().unwrap();
            let st = &mut *guard;
            match (st.turns.get_mut(agent_id), client) {
                (Some(t), Some(client)) if !t.aborting => {
                    t.aborting = true;
                    t.pending.clear();
                    Some((t.session.clone(), t.cwd.clone(), t.serial, client))
                }
                (None, _) => {
                    st.canceled.insert(agent_id.to_string());
                    None
                }
                _ => None,
            }
        };
        let Some((session, cwd, serial, client)) = target else { return };
        if self.post_abort(&client, &session, &cwd).await {
            let (this, agent) = (self.clone(), agent_id.to_string());
            tokio::spawn(async move {
                tokio::time::sleep(this.inner.abort_fallback).await;
                if this.with_turn(&agent, |t| t.serial == serial) == Some(true) {
                    this.end_turn(&agent, End::Canceled);
                }
            });
        } else {
            self.inner.state.lock().unwrap().abort_retry.insert(agent_id.to_string(), session);
            self.end_turn(agent_id, End::Canceled);
        }
    }

    /// Drop an agent's routing right away and abort its running turn in the background.
    pub fn abandon(&self, agent_id: &str) {
        let client = self.client();
        let turn = self.take_turn(agent_id);
        if let (Some(turn), Some(client)) = (turn, client) {
            let this = self.clone();
            tokio::spawn(async move {
                this.post_abort(&client, &turn.session, &turn.cwd).await;
            });
        }
    }

    // ---- events ----

    async fn stream_loop(self, client: Arc<Client>, generation: u64, mut connected: Option<oneshot::Sender<()>>) {
        let mut path = "/global/event";
        let mut attempt = 0u32;
        let mut down_since: Option<Instant> = None;
        while self.current(generation) {
            match client.open_events(path, None).await {
                Ok(mut reader) => {
                    self.inner.state.lock().unwrap().stream.path = path;
                    loop {
                        let data = match reader.next_event().await {
                            Ok(Some(data)) => data,
                            Ok(None) => break,
                            Err(e) => {
                                crate::log!("opencode: event stream read failed: {e}");
                                break;
                            }
                        };
                        down_since = None;
                        attempt = 0;
                        self.on_data(&data, &mut connected, &client);
                    }
                    let mut st = self.inner.state.lock().unwrap();
                    st.stream.connected = false;
                    st.stream.reconnects += 1;
                }
                Err(e) if path == "/global/event" && e.starts_with("HTTP 404") => {
                    crate::warn!("opencode: /global/event not found, using /event (events of other projects may be missed)");
                    path = "/event";
                    continue;
                }
                Err(e) => crate::log!("opencode: event stream: {e}"),
            }
            if down_since.get_or_insert_with(Instant::now).elapsed() >= self.inner.stream_dead {
                crate::warn!("opencode: event stream down for {:?}, stopping the server", self.inner.stream_dead);
                self.fail_turns("lost the connection to the OpenCode server");
                self.stop();
                return;
            }
            tokio::time::sleep(backoff(attempt)).await;
            attempt += 1;
        }
    }

    fn on_data(&self, data: &str, connected: &mut Option<oneshot::Sender<()>>, client: &Arc<Client>) {
        let Ok(value) = serde_json::from_str::<Value>(data) else { return };
        let (event, dir) = events::unwrap_event(&value);
        let reconnected = {
            let mut st = self.inner.state.lock().unwrap();
            st.stream.last_event = Some(Instant::now());
            if events::is_connected(event) {
                st.stream.connected = true;
            }
            st.stream.reconnects > 0
        };
        if events::is_connected(event) {
            match connected.take() {
                Some(tx) => {
                    let _ = tx.send(());
                }
                None if reconnected => {
                    tokio::spawn(self.clone().reconcile(client.clone()));
                }
                None => {}
            }
            return;
        }
        self.route(event, dir);
    }

    /// Give the event to the turn that owns its session; anything else is dropped.
    fn route(&self, event: &Value, dir: Option<&str>) {
        let Some(session) = events::session_of(event) else { return };
        let owner = {
            let st = self.inner.state.lock().unwrap();
            st.session_agent.get(session).and_then(|agent| st.turns.get(agent).map(|t| (agent.clone(), t.cwd.clone())))
        };
        let Some((agent, cwd)) = owner else { return };
        if dir.is_some_and(|d| !same_dir(d, &cwd)) {
            crate::log!("opencode: dropped an event whose directory is not the chat's");
            return;
        }
        let steps = self.with_turn(&agent, |t| t.tracker.apply(event)).unwrap_or_default();
        self.handle_steps(&agent, steps);
    }

    /// After a gap in the stream: read what happened from the server and finish turns that ended.
    async fn reconcile(self, client: Arc<Client>) {
        let turns: Vec<(String, String, String)> = self.inner.state.lock().unwrap().turns.iter().map(|(a, t)| (a.clone(), t.session.clone(), t.cwd.clone())).collect();
        for (agent, session, cwd) in turns {
            let Ok(seg) = http::encode_segment(&session) else { continue };
            let status = client.json("GET", "/session/status", Some(&cwd), None, CALL_TIMEOUT).await;
            let busy = status.map(|s| s[&session]["type"] == "busy").unwrap_or(true);
            let steps = match client.json("GET", &format!("/session/{seg}/message"), Some(&cwd), None, CALL_TIMEOUT).await {
                Ok(messages) => self.with_turn(&agent, |t| t.tracker.apply_messages(&messages)).unwrap_or_default(),
                Err(e) => {
                    crate::log!("opencode: could not read the messages of a session after a gap: {e}");
                    Vec::new()
                }
            };
            let any = !steps.is_empty();
            self.handle_steps(&agent, steps);
            let Some((seen_busy, aborting)) = self.with_turn(&agent, |t| (t.tracker.busy_seen(), t.aborting)) else { continue };
            if !busy && (seen_busy || any) {
                for item in self.with_turn(&agent, |t| t.tracker.close_open_tools()).unwrap_or_default() {
                    self.emit(ProviderEvent::Timeline { agent_id: agent.clone(), item });
                }
                self.end_turn(&agent, if aborting { End::Canceled } else { End::Completed });
            }
        }
    }

    fn handle_steps(&self, agent_id: &str, steps: Vec<Step>) {
        for step in steps {
            let agent = agent_id.to_string();
            match step {
                Step::Busy => self.emit(ProviderEvent::TurnStarted { agent_id: agent, turn_id: None }),
                Step::Timeline(item) => self.emit(ProviderEvent::Timeline { agent_id: agent, item }),
                Step::Spend(sample) => self.emit(ProviderEvent::Spend { agent_id: agent, sample }),
                Step::Permission(ask) => self.ask_user(agent_id, ask),
                Step::Reply { request_id, reply } => {
                    let this = self.clone();
                    tokio::spawn(async move { this.post_reply(&agent, &request_id, reply, false).await });
                }
                Step::Idle => {
                    let aborting = self.with_turn(agent_id, |t| t.aborting).unwrap_or(false);
                    self.end_turn(agent_id, if aborting { End::Canceled } else { End::Completed });
                }
                Step::Failed(error) => self.end_turn(agent_id, End::Failed(self.scrubbed(&error))),
                Step::Aborted => self.end_turn(agent_id, End::Canceled),
            }
        }
    }

    fn ask_user(&self, agent_id: &str, ask: Ask) {
        if !self.with_turn(agent_id, |t| t.pending.insert(ask.request_id.clone())).unwrap_or(false) {
            return;
        }
        let (tx, rx) = oneshot::channel::<Value>();
        self.emit(ProviderEvent::Permission { agent_id: agent_id.to_string(), request: ask.request, reply: tx });
        let (this, agent, id) = (self.clone(), agent_id.to_string(), ask.request_id);
        tokio::spawn(async move {
            let answer = rx.await.unwrap_or_else(|_| json!({ "behavior": "deny" }));
            let reply = if answer["behavior"] == "allow" { "once" } else { "reject" };
            this.post_reply(&agent, &id, reply, true).await;
        });
    }

    /// Answer a permission request: `once` or `reject`, never `always`. A request the user was
    /// asked about is answered only while it is still pending, so a late answer posts nothing.
    async fn post_reply(&self, agent_id: &str, request_id: &str, reply: &str, asked: bool) {
        let target = {
            let mut st = self.inner.state.lock().unwrap();
            let client = st.proc.as_ref().and_then(|p| p.client.clone());
            match (st.turns.get_mut(agent_id), client) {
                (Some(t), Some(client)) => (!asked || t.pending.remove(request_id)).then(|| (t.session.clone(), t.cwd.clone(), client)),
                _ => None,
            }
        };
        let Some((session, cwd, client)) = target else { return };
        let (Ok(id), Ok(seg)) = (http::encode_segment(request_id), http::encode_segment(&session)) else { return };
        let send = || async {
            let route = client.json("POST", &format!("/permission/{id}/reply"), Some(&cwd), Some(&json!({ "reply": reply })), CALL_TIMEOUT).await;
            match route {
                Err(e) if e.starts_with("HTTP 404") => client.json("POST", &format!("/session/{seg}/permissions/{id}"), Some(&cwd), Some(&json!({ "response": reply })), CALL_TIMEOUT).await,
                other => other,
            }
        };
        let result = match send().await {
            Err(_) => send().await,
            ok => ok,
        };
        if let Err(e) = result {
            crate::warn!("opencode: could not answer a permission request: {e}");
            self.post_abort(&client, &session, &cwd).await;
            self.end_turn(agent_id, End::Failed("could not answer a permission request".into()));
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::time::Duration;

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn temp_cfg() -> crate::config::Config {
        let dir = std::env::temp_dir().join(format!("feiyi-oc-{}", crate::util::new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::Config::load(&[]);
        cfg.home = dir;
        cfg.opencode_bin = "/nonexistent/opencode".into();
        cfg
    }

    // ---- ports (AC 8, 9, 10) ----

    #[test]
    fn pick_port_fixed_free_and_busy() {
        let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = held.local_addr().unwrap().port();
        let err = pick_port(Some(busy)).unwrap_err();
        assert!(err.contains(&busy.to_string()) && err.contains("PASEO_OPENCODE_PORT"), "{err}");
        drop(held);
        // A parallel test can take the freed port (macOS reuses ephemeral ports fast), so try a few.
        let rebound = (0..5).any(|_| {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let p = l.local_addr().unwrap().port();
            drop(l);
            pick_port(Some(p)) == Ok(p)
        });
        assert!(rebound, "a freed port is never picked");
        let picked = pick_port(None).unwrap();
        assert!(picked > 0 && std::net::TcpListener::bind(("127.0.0.1", picked)).is_ok());
    }

    #[test]
    fn port_in_use_signatures() {
        assert!(is_port_in_use("Error: listen EADDRINUSE: address already in use 127.0.0.1:4096"));
        assert!(is_port_in_use("bind: Address already in use"));
        assert!(!is_port_in_use("listen EACCES: permission denied 127.0.0.1:80"));
        assert!(!is_port_in_use("") && !is_port_in_use("boot failure"));
    }

    // ASSUMED: the spawn loop is `async fn spawn_with_retries<T>(fixed: Option<u16>, spawn: impl FnMut(u16) -> Fut) -> Result<T, String>`
    // where `Fut: Future<Output = Result<T, String>>` and the Err string is the child's stderr tail.
    #[tokio::test]
    async fn port_race_stops_after_three_attempts() {
        let calls = std::cell::Cell::new(0u32);
        let result: Result<(), String> = spawn_with_retries(None, |_port| {
            calls.set(calls.get() + 1);
            async { Err("Error: listen EADDRINUSE: address already in use".to_string()) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.get(), 3, "three attempts in total, never a fourth");

        let calls = std::cell::Cell::new(0u32);
        let result: Result<(), String> = spawn_with_retries(Some(free_port_for_test()), |_port| {
            calls.set(calls.get() + 1);
            async { Err("EADDRINUSE".to_string()) }
        })
        .await;
        assert!(result.is_err());
        assert_eq!(calls.get(), 1, "a fixed port gets one attempt");

        let calls = std::cell::Cell::new(0u32);
        let result = spawn_with_retries(None, |port| {
            calls.set(calls.get() + 1);
            let first = calls.get() == 1;
            async move { if first { Err("address already in use".to_string()) } else { Ok(port) } }
        })
        .await;
        assert!(result.is_ok() && calls.get() == 2);

        let calls = std::cell::Cell::new(0u32);
        let result: Result<(), String> = spawn_with_retries(None, |_port| {
            calls.set(calls.get() + 1);
            async { Err("some other failure".to_string()) }
        })
        .await;
        assert!(result.unwrap_err().contains("some other failure") && calls.get() == 1, "only an in-use failure is retried");
    }

    fn free_port_for_test() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    // ---- readiness and output (AC 11) ----

    #[test]
    fn ready_line() {
        assert!(is_ready_line("opencode server listening on http://127.0.0.1:4096"));
        assert!(!is_ready_line("") && !is_ready_line("starting up") && !is_ready_line("listening failed"));
    }

    #[tokio::test]
    async fn ready_timeout() {
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started = std::time::Instant::now();
        assert!(wait_ready(rx, Duration::from_millis(50)).await.is_err(), "a silent child times out");
        assert!(started.elapsed() < Duration::from_secs(2));
        drop(tx);
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tx.send(()).unwrap();
        assert!(wait_ready(rx, Duration::from_secs(5)).await.is_ok());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        drop(tx);
        assert!(wait_ready(rx, Duration::from_secs(5)).await.is_err(), "the reader ended without a ready line");
    }

    #[test]
    fn push_tail_clips_at_2_kib() {
        let mut tail = String::new();
        for i in 0..500 {
            push_tail(&mut tail, &format!("line {i} {}", "\u{e9}\u{65e5}\u{1f600}".repeat(5)));
            assert!(tail.len() <= 2048, "{}", tail.len());
        }
        assert!(tail.contains("line 499"), "the newest output is kept");
        let mut one = String::new();
        push_tail(&mut one, &"\u{65e5}".repeat(10_000));
        assert!(one.len() <= 2048 && one.chars().all(|c| c == '\u{65e5}' || c == '\n'));
        let mut mixed = String::new();
        let mut seed = 17u64;
        for _ in 0..300 {
            let line: String = (0..xorshift(&mut seed) % 400).map(|_| ['a', '\u{e9}', '\u{65e5}', '\u{1f600}'][(xorshift(&mut seed) % 4) as usize]).collect();
            push_tail(&mut mixed, &line);
            assert!(mixed.len() <= 2048);
        }
    }

    #[test]
    fn missing_binary_message_names_it() {
        let m = missing_binary_message("/opt/none/opencode");
        assert!(m.contains("/opt/none/opencode") && m.contains("not found") && m.contains("npm i -g opencode-ai") && m.contains("PASEO_OPENCODE_BIN"), "{m}");
    }

    // ---- redaction (AC 52, invariant 9) ----

    #[test]
    fn redact_removes_every_secret() {
        let out = redact("failed with dummy-password and Bearer dummy-bearer-key twice dummy-password", &["dummy-password", "dummy-bearer-key"]);
        assert!(!out.contains("dummy-password") && !out.contains("dummy-bearer-key"), "{out}");
        assert!(out.starts_with("failed with"));
    }

    #[test]
    fn redact_cannot_assemble_a_secret_from_what_is_left() {
        assert!(!redact("passpasswordword", &["password"]).contains("password"));
        assert!(!redact("abcabcd", &["abcd", "abc"]).contains("abc"));
        assert!(!redact("aab", &["ab", "a"]).contains('a'));
    }

    #[test]
    fn redact_ignores_empty_secrets_and_handles_overlaps() {
        assert_eq!(redact("abc", &[""]), "abc");
        assert_eq!(redact("abc", &[]), "abc");
        assert!(!redact("xabcdefx", &["abcd", "cdef"]).contains("cd"));
        assert!(!redact("\u{65e5}secret\u{65e5}", &["secret"]).contains("secret"));
    }

    #[test]
    fn redact_holds_for_random_text_and_positions() {
        let secrets = ["dummy-password-123", "dummy-bearer-456"];
        let pool: Vec<char> = "ab -\n\u{e9}\u{65e5}dummy-password-1bearer456".chars().collect();
        let mut seed = 77u64;
        for _ in 0..2000 {
            let mut text = String::new();
            for _ in 0..xorshift(&mut seed) % 6 {
                match xorshift(&mut seed) % 3 {
                    0 => text.push_str(secrets[(xorshift(&mut seed) % 2) as usize]),
                    _ => text.extend((0..xorshift(&mut seed) % 10).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize])),
                }
            }
            let out = redact(&text, &secrets);
            assert!(secrets.iter().all(|s| !out.contains(s)), "{text:?} -> {out:?}");
        }
    }

    // ---- timers and gating (AC 14, invariant 10) ----

    #[test]
    fn should_reap_boundaries() {
        let s = Duration::from_secs;
        assert!(should_reap(false, s(300), s(300), false), "idle for exactly the limit");
        assert!(should_reap(false, s(300), s(301), false));
        assert!(!should_reap(false, s(300), s(299), false));
        assert!(!should_reap(true, s(300), s(9999), false), "keep warm");
        assert!(!should_reap(false, s(0), s(9999), false), "idle 0 means never");
        assert!(!should_reap(false, s(300), s(9999), true), "a turn is running");
        for keep in [false, true] {
            for idle in [0u64, 1, 300] {
                for since in [0u64, 1, 299, 300, 100_000] {
                    for busy in [false, true] {
                        if keep || idle == 0 || busy {
                            assert!(!should_reap(keep, s(idle), s(since), busy));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn backoff_doubles_to_ten_seconds() {
        let got: Vec<u64> = (0..6).map(|n| backoff(n).as_secs()).collect();
        assert_eq!(got, [1, 2, 4, 8, 10, 10]);
        assert_eq!(backoff(u32::MAX).as_secs(), 10);
    }

    #[test]
    fn stale_pid_files_only_match_opencode_serve() {
        assert!(is_opencode_serve(b"opencode\0serve\0--port\0123\0"));
        assert!(is_opencode_serve(b"/home/u/.opencode/bin/opencode\0serve\0--hostname\0127.0.0.1\0"));
        // The npm launcher runs the script through node (plan section 12, item 22).
        assert!(is_opencode_serve(b"node\0/usr/lib/node_modules/opencode-ai/bin/opencode\0serve\0--port\0123\0"));
        for no in [&b"vim\0opencode.md\0"[..], b"opencode\0run\0", b"grep\0opencode serve\0", b"", b"\0\0", b"serve\0opencode\0", b"opencode-serve\0"] {
            assert!(!is_opencode_serve(no), "{}", String::from_utf8_lossy(no).escape_debug());
        }
    }

    // ---- request body (AC 23, 24, 27) ----

    // ASSUMED signature: prompt_body(mode_id: &str, provider_id: &str, model_id: &str, system: &str, text: &str) -> Value
    #[test]
    fn prompt_body_fields() {
        let plan = prompt_body("plan", "openrouter", "anthropic/claude-x", "", "hello");
        assert_eq!(plan["agent"], "plan");
        assert_eq!(plan["model"], serde_json::json!({ "providerID": "openrouter", "modelID": "anthropic/claude-x" }));
        assert_eq!(plan["parts"], serde_json::json!([{ "type": "text", "text": "hello" }]));
        assert!(plan.get("system").is_none(), "an empty system prompt is omitted");
        for mode in ["build", "bypassPermissions"] {
            assert_eq!(prompt_body(mode, "p", "m", "be brief", "x")["agent"], "build", "{mode}");
        }
        assert_eq!(prompt_body("build", "p", "m", "be brief", "x")["system"], "be brief");
    }

    // ---- capacity (plan section 11, "capacity") ----

    // ASSUMED: sum_rss_mb(server_rss_kb: u64, descendants_rss_kb: &[u64]) -> u64
    #[test]
    fn rss_feeds_capacity_observe() {
        assert_eq!(sum_rss_mb(300 * 1024, &[100 * 1024, 50 * 1024]), 450);
        assert_eq!(sum_rss_mb(0, &[]), 0);
        assert_eq!(sum_rss_mb(u64::MAX / 2, &[u64::MAX / 2, u64::MAX / 2]) > 0, true, "no overflow panic");
    }

    // ---- adapter surface ----

    #[tokio::test]
    async fn a_fresh_adapter_is_idle_and_reports_its_fields() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let oc = OpenCode::new(temp_cfg(), tx);
        assert!(!oc.is_running() && !oc.is_stopping());
        assert!(oc.cached_models().is_none());
        let status = oc.debug_status();
        for field in ["running", "pid", "generation", "port", "portSource", "version", "sse", "startedAt", "lastExit", "restarts", "portRaceRetries", "modelCache", "binaryAvailable", "activeTurns", "idleSecs"] {
            assert!(status.get(field).is_some(), "debug_status lacks {field}: {status}");
        }
        assert_eq!(status["running"], false);
        assert!(status["sse"]["lastEventSecs"].is_null(), "unknown is null, so no stall warning");
        oc.shutdown();
    }

    #[tokio::test]
    async fn a_missing_binary_fails_the_turn_with_the_install_text() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = temp_cfg();
        let dir = cfg.home.clone();
        let oc = OpenCode::new(cfg, tx);
        let spec = crate::providers::AgentSpec { id: "a1".into(), cwd: dir.to_string_lossy().into(), model: Some("p/m".into()), mode_id: Some("build".into()), session_id: None, system_prompt: None, thinking: None, agents: None };
        let err = oc.run_turn(spec, "hi".into()).await.unwrap_err();
        assert!(err.contains("/nonexistent/opencode") && err.contains("npm i -g opencode-ai"), "{err}");
        assert!(!oc.is_running());
    }

    // ASSUMED: State fields are reachable from this module as `oc.inner.state.lock()`, with `password: String`,
    // `stderr_tail: String` and `last_exit: Option<String>`. Adjust to the final field types.
    #[tokio::test]
    async fn status_has_no_secret() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let oc = OpenCode::new(temp_cfg(), tx);
        {
            let mut st = oc.inner.state.lock().unwrap();
            st.password = "dummy-password-123".into();
            st.stderr_tail = "crashed with dummy-password-123 and Bearer dummy-bearer-456".into();
            st.last_exit = Some("exit 1: dummy-password-123 dummy-bearer-456".into());
        }
        let text = oc.debug_status().to_string();
        assert!(!text.contains("dummy-password-123") && !text.contains("dummy-bearer-456"), "{text}");
    }

    // ---- process groups (AC 51, invariant 12) ----

    fn group_gone(pgid: i32) -> bool {
        unsafe { libc::killpg(pgid, 0) == -1 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) }
    }

    // ASSUMED: kill_group_with(pgid: i32, grace: Duration) is the body of kill_group(pgid), which passes 3 s.
    async fn run_group(script: &str) -> (tokio::process::Child, i32) {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.args(["-c", script]).process_group(0).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        let child = cmd.spawn().unwrap();
        let pgid = child.id().unwrap() as i32;
        tokio::time::sleep(Duration::from_millis(150)).await;
        (child, pgid)
    }

    async fn reap(mut child: tokio::process::Child) {
        let _ = child.wait().await;
    }

    #[tokio::test]
    async fn kill_group_takes_the_leader_and_its_grandchild() {
        let (child, pgid) = run_group("sleep 30 & wait").await;
        assert!(!group_gone(pgid));
        let waiter = tokio::spawn(reap(child));
        let started = std::time::Instant::now();
        kill_group_with(pgid, Duration::from_secs(3)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid), "leader and grandchild are gone after the call");
        assert!(started.elapsed() < Duration::from_secs(2), "SIGTERM was enough");
    }

    #[tokio::test]
    async fn kill_group_escalates_to_sigkill_when_sigterm_is_ignored() {
        let (child, pgid) = run_group("trap '' TERM; sleep 30 & wait").await;
        let waiter = tokio::spawn(reap(child));
        let started = std::time::Instant::now();
        kill_group_with(pgid, Duration::from_millis(100)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid));
        assert!(started.elapsed() >= Duration::from_millis(90), "it waited for the grace period first");
    }

    #[tokio::test]
    async fn kill_group_also_kills_a_grandchild_that_outlives_the_leader() {
        let (child, pgid) = run_group("(trap '' TERM; exec sleep 30) & wait").await;
        let waiter = tokio::spawn(reap(child));
        kill_group_with(pgid, Duration::from_millis(100)).await;
        let _ = waiter.await;
        assert!(group_gone(pgid), "SIGKILL again after the leader exited");
    }
}
