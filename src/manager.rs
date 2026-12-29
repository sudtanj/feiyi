//! The manager actor: sole owner of agent state. Sessions and providers talk to
//! it over channels, so there are no locks around agent data and it never
//! awaits while handling a message.

use crate::config::Config;
use crate::directory_sync::Kind;
use crate::providers::antigravity::Antigravity;
use crate::providers::claude::{ClaudePool, SendOutcome};
use crate::providers::codex::Codex;
use crate::providers::opencode::OpenCode;
use crate::providers::{binary_available, modes_for, AgentSpec, ProviderEvent};
use crate::store::{AgentRecord, ProjectRecord, Row, Store, WorkspaceRecord};
use crate::util::{new_id, now_iso};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot};

pub type Out = mpsc::UnboundedSender<Arc<str>>;

/// Timeline epoch, new on every start. Apps drop timelines cached under an
/// older one: rows streamed but never saved (a full disk) left seq numbers the
/// restarted daemon hands out again, and apps skipped those rows as seen.
pub static EPOCH: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| format!("e{}", unix_now()));

/// Minimum gap between attempts to (re)start a keep-warm process, so a
/// broken binary or a vanished session can't spin in a restart loop.
const WARM_RETRY: Duration = Duration::from_secs(60);
/// No warm-up this long after idle processes were released for memory.
const RELEASE_QUIET: Duration = Duration::from_secs(300);

/// Prompt text that compacts the conversation (native in Claude Code; mapped
/// to `thread/compact/start` for Codex).
const COMPACT_COMMAND: &str = "/compact";

/// What Claude gets instead: the same command plus what the summary keeps.
const CLAUDE_COMPACT_COMMAND: &str = "/compact Keep: the user's goal and constraints; decisions made and why; files changed, with paths; open tasks and their state; verification results and anything not verified; running background work and its ids. Drop: tool output, file contents, exploration dead ends.";

/// A context of `used` tokens is at `pct` percent of `max` or at the token `cap` (0 = no cap).
fn context_reached(used: u64, max: Option<u64>, pct: u64, cap: u64) -> bool {
    (cap > 0 && used >= cap) || max.is_some_and(|max| used * 100 >= max * pct)
}

/// Every CLI the manager can run, in table order, with its display name.
static CLIS: [(&str, &str); 4] = [("claude", "Claude Code"), ("codex", "Codex"), ("opencode", "OpenCode"), ("antigravity", "Antigravity")];

/// The CLI that serves a provider.
pub(crate) fn cli_of(provider: &str) -> &'static str {
    CLIS.iter().find(|(name, _)| *name == provider).map_or("claude", |(name, _)| *name)
}

fn cli_label(cli: &str) -> &'static str {
    CLIS.iter().find(|(name, _)| *name == cli).map_or("Claude Code", |(_, label)| *label)
}

/// What the manager needs from a CLI adapter other than the Claude pool.
pub(crate) trait CliHandle: Send + Sync {
    fn set_allowed(&self, allowed: bool);
    fn shutdown(&self);
    fn reap(&self);
    fn is_running(&self) -> bool;
    fn is_stopping(&self) -> bool;
    fn abandon(&self, agent_id: &str);
    fn rss_mb(&self) -> u64;
}

impl CliHandle for Codex {
    fn set_allowed(&self, allowed: bool) { Codex::set_allowed(self, allowed) }
    fn shutdown(&self) { Codex::shutdown(self) }
    fn reap(&self) { Codex::reap(self) }
    fn is_running(&self) -> bool { Codex::is_running(self) }
    fn is_stopping(&self) -> bool { Codex::is_stopping(self) }
    fn abandon(&self, agent_id: &str) { Codex::abandon(self, agent_id) }
    fn rss_mb(&self) -> u64 { 0 }
}

impl CliHandle for OpenCode {
    fn set_allowed(&self, allowed: bool) { OpenCode::set_allowed(self, allowed) }
    fn shutdown(&self) { OpenCode::shutdown(self) }
    fn reap(&self) { OpenCode::reap(self) }
    fn is_running(&self) -> bool { OpenCode::is_running(self) }
    fn is_stopping(&self) -> bool { OpenCode::is_stopping(self) }
    fn abandon(&self, agent_id: &str) { OpenCode::abandon(self, agent_id) }
    fn rss_mb(&self) -> u64 { OpenCode::rss_mb(self) }
}

type Warm = std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send>>;

/// One row of the CLI table. Claude has no handle: its pool keeps its own methods.
pub(crate) struct Cli {
    name: &'static str,
    /// No compact command, no lead prompt, no usage-limit wait.
    plain: bool,
    handle: Option<Arc<dyn CliHandle>>,
    /// Whether side work (model listing) may start this CLI's process while `active` is the active CLI.
    list_may_start: fn(Option<&str>) -> bool,
    max_active: fn(&Config) -> crate::capacity::Mode,
    keep_warm: fn(&Config) -> bool,
    bin: fn(&Config) -> &str,
    start: Arc<dyn Fn(AgentSpec, String) + Send + Sync>,
    interrupt: Arc<dyn Fn(String) + Send + Sync>,
    warm: Arc<dyn Fn() -> Warm + Send + Sync>,
    models: Arc<dyn Fn() -> Option<Value> + Send + Sync>,
    warm_at: Option<Instant>,
}

impl Cli {
    /// The row for `name` with inert actions; the adapter's rows override them.
    fn new(name: &'static str, handle: Option<Arc<dyn CliHandle>>) -> Cli {
        let row = Cli {
            name,
            plain: false,
            handle,
            list_may_start: |active| !matches!(active, Some("claude" | "opencode" | "antigravity")),
            max_active: |c| c.claude_max_live,
            keep_warm: |c| c.claude_keep_warm,
            bin: |c| c.claude_bin.as_str(),
            start: Arc::new(|_: AgentSpec, _: String| {}),
            interrupt: Arc::new(|_: String| {}),
            warm: Arc::new(|| -> Warm { Box::pin(async { Ok(()) }) }),
            models: Arc::new(|| Some(crate::providers::claude_models())),
            warm_at: None,
        };
        match name {
            "codex" => Cli { max_active: |c| c.codex_max_active, keep_warm: |c| c.codex_keep_warm, bin: |c| c.codex_bin.as_str(), ..row },
            // Listing starts only while OpenCode is active, so two cold starts cannot race.
            "opencode" => Cli { plain: true, list_may_start: |active| active == Some("opencode"), max_active: |c| c.opencode_max_active, keep_warm: |c| c.opencode_keep_warm, bin: |c| c.opencode_bin.as_str(), ..row },
            // Antigravity lists no models through a process; the flag only keeps cold starts from racing.
            "antigravity" => Cli { plain: true, list_may_start: |active| active == Some("antigravity"), max_active: |c| c.antigravity_max_active, keep_warm: |c| c.antigravity_keep_warm, bin: |c| c.antigravity_bin.as_str(), ..row },
            _ => row,
        }
    }

}

fn cli_row<'a>(rows: &'a [Cli], name: &str) -> &'a Cli {
    rows.iter().find(|c| c.name == name).unwrap_or(&rows[0])
}

fn cli_row_mut<'a>(rows: &'a mut [Cli], name: &str) -> &'a mut Cli {
    let at = rows.iter().position(|c| c.name == name).unwrap_or(0);
    &mut rows[at]
}

/// True while a CLI other than `next_cli` is still stopping its processes.
fn must_wait_for_stopping(next_cli: &str, rows: &[Cli]) -> bool {
    rows.iter().any(|c| c.name != next_cli && c.handle.as_ref().is_some_and(|h| h.is_stopping()))
}

/// Whether a turn for `cli` must wait for a dying group: another CLI's, or its own (a start would be refused).
fn waits_for_stop(cli: &str, rows: &[Cli]) -> bool {
    must_wait_for_stopping(cli, rows) || cli_row(rows, cli).handle.as_ref().is_some_and(|h| h.is_stopping())
}

/// The table for the rows the daemon runs; `codex` and `opencode` are the typed adapters.
fn build_clis(codex: &Codex, opencode: &OpenCode, antigravity: &Antigravity, events: &mpsc::UnboundedSender<ProviderEvent>) -> Vec<Cli> {
    let (c, e) = (codex.clone(), events.clone());
    let (c2, c3, c4) = (codex.clone(), codex.clone(), codex.clone());
    let codex_row = Cli {
        start: Arc::new(move |spec: AgentSpec, text: String| {
            let (codex, events, id) = (c.clone(), e.clone(), spec.id.clone());
            tokio::spawn(async move {
                // `/compact` (typed, or queued by auto-compaction) maps to Codex's
                // native thread compaction; Claude handles the command itself.
                let result = if text.trim() == COMPACT_COMMAND { codex.compact(spec).await } else { codex.run_turn(spec, text).await };
                if let Err(error) = result {
                    let _ = events.send(ProviderEvent::TurnFailed { agent_id: id, error });
                }
            });
        }),
        interrupt: Arc::new(move |id: String| {
            let codex = c2.clone();
            tokio::spawn(async move { codex.interrupt(&id).await });
        }),
        warm: Arc::new(move || -> Warm {
            let codex = c3.clone();
            Box::pin(async move { codex.warm_up().await })
        }),
        models: Arc::new(move || c4.cached_models()),
        ..Cli::new("codex", Some(Arc::new(codex.clone())))
    };
    let (o, e) = (opencode.clone(), events.clone());
    let (o2, o3, o4) = (opencode.clone(), opencode.clone(), opencode.clone());
    let opencode_row = Cli {
        start: Arc::new(move |spec: AgentSpec, text: String| {
            let (opencode, events, id) = (o.clone(), e.clone(), spec.id.clone());
            tokio::spawn(async move {
                if let Err(error) = opencode.run_turn(spec, text).await {
                    let _ = events.send(ProviderEvent::TurnFailed { agent_id: id, error });
                }
            });
        }),
        interrupt: Arc::new(move |id: String| {
            let opencode = o2.clone();
            tokio::spawn(async move { opencode.interrupt(&id).await });
        }),
        warm: Arc::new(move || -> Warm {
            let opencode = o3.clone();
            Box::pin(async move { opencode.warm_up().await })
        }),
        models: Arc::new(move || o4.cached_models()),
        ..Cli::new("opencode", Some(Arc::new(opencode.clone())))
    };
    let (a, e) = (antigravity.clone(), events.clone());
    let (a2, a3, a4) = (antigravity.clone(), antigravity.clone(), antigravity.clone());
    let antigravity_row = Cli {
        start: Arc::new(move |spec: AgentSpec, text: String| {
            let (antigravity, events, id) = (a.clone(), e.clone(), spec.id.clone());
            tokio::spawn(async move {
                if let Err(error) = antigravity.run_turn(spec, text).await {
                    let _ = events.send(ProviderEvent::TurnFailed { agent_id: id, error });
                }
            });
        }),
        interrupt: Arc::new(move |id: String| {
            let antigravity = a2.clone();
            tokio::spawn(async move { antigravity.interrupt(&id).await });
        }),
        warm: Arc::new(move || -> Warm {
            let antigravity = a3.clone();
            Box::pin(async move { antigravity.warm_up().await })
        }),
        models: Arc::new(move || a4.cached_models()),
        ..Cli::new("antigravity", Some(Arc::new(antigravity.clone())))
    };
    vec![Cli::new("claude", None), codex_row, opencode_row, antigravity_row]
}

/// The mode on `provider` closest to `mode` from the other provider.
fn equivalent_mode<'a>(mode: &'a str, provider: &str) -> &'a str {
    match (mode, provider) {
        ("bypassPermissions", "codex") => "full-access",
        ("plan", "codex") => "read-only",
        ("full-access", "claude") => "bypassPermissions",
        ("read-only", "claude") => "plan",
        ("auto", "claude") => "acceptEdits",
        ("acceptEdits", "codex") => "auto",
        ("full-access", "opencode") => "bypassPermissions",
        ("read-only", "opencode") => "plan",
        ("full-access", "antigravity") => "bypassPermissions",
        ("read-only", "antigravity") => "plan",
        ("auto", "antigravity") => "default",
        _ if modes_for(provider).as_array().is_some_and(|ms| ms.iter().any(|x| x["id"] == mode)) => mode,
        _ => crate::providers::default_mode(provider),
    }
}

/// How long streamed text is held to be sent as one message.
const CHUNK_DELAY: Duration = Duration::from_millis(150);

async fn sleep_until_opt(deadline: Option<Instant>) {
    match deadline {
        Some(d) => tokio::time::sleep_until(d.into()).await,
        None => std::future::pending().await,
    }
}

/// Every app request waits behind the manager loop: name what held it up.
fn timed(what: &str, f: impl FnOnce()) {
    let started = Instant::now();
    f();
    let busy = started.elapsed();
    if busy >= Duration::from_millis(500) {
        crate::warn!("manager busy {}ms in {what}; app requests waited behind it", busy.as_millis());
    }
}

/// The agent of an event that must not overtake that agent's buffered text
/// (everything but timeline items, which buffer or flush themselves).
fn other_event_agent(ev: &ProviderEvent) -> Option<&str> {
    match ev {
        ProviderEvent::Timeline { .. } | ProviderEvent::CliStopped { .. } => None,
        ProviderEvent::SessionStarted { agent_id, .. }
        | ProviderEvent::TurnStarted { agent_id, .. }
        | ProviderEvent::Permission { agent_id, .. }
        | ProviderEvent::Usage { agent_id, .. }
        | ProviderEvent::Spend { agent_id, .. }
        | ProviderEvent::TurnCompleted { agent_id }
        | ProviderEvent::TurnFailed { agent_id, .. }
        | ProviderEvent::LimitHit { agent_id, .. }
        | ProviderEvent::TurnCanceled { agent_id, .. }
        | ProviderEvent::BackgroundTurn { agent_id }
        | ProviderEvent::ProcessExited { agent_id, .. } => Some(agent_id),
    }
}

pub enum Cmd {
    /// A session-level message (already unwrapped from the `session` envelope).
    Rpc { msg: Value, out: Out },
    /// Register a directory produced by background work (GitHub clone), then
    /// send `response` with `payload.project` filled in.
    RegisterProject { path: String, out: Out, response: Value },
    /// Push tokens Expo reported as dead.
    RevokePushTokens(Vec<String>),
    /// A tool of the built-in debug MCP server that reads manager state (mcp_server.rs).
    Debug { tool: String, args: Value, reply: oneshot::Sender<Result<Value, String>> },
    /// Finish background work (a worktree created or removed) on the manager.
    Run(Box<dyn FnOnce(&mut Manager) + Send>),
    /// Where a new terminal may start: its canonical directory and workspace (terminal.rs).
    TerminalTarget { cwd: String, workspace_id: Option<String>, reply: oneshot::Sender<Result<(String, Option<String>), String>> },
}

/// What a connected client last reported via `client_heartbeat`.
pub struct Presence {
    pub out: Out,
    pub focused_agent: Option<String>,
    pub app_visible: bool,
    pub active_at: Instant,
}

pub struct Permission {
    pub request: Value,
    pub reply: Option<oneshot::Sender<Value>>,
}

pub struct Agent {
    pub rec: AgentRecord,
    pub status: &'static str,
    pub active_turn: Option<(String, String)>,
    /// Messages sent while a turn runs: (text, client message id).
    pub queue: VecDeque<(String, Option<String>)>,
    pub permissions: Vec<Permission>,
    pub timeline: Option<Vec<Row>>,
    pub dirty_rows: BTreeSet<u64>,
    pub last_touch: Instant,
    /// The active turn is a daemon-started compaction, not a user prompt.
    pub compacting: bool,
    /// The compaction was started to shrink the context before the idle process is evicted.
    pub evict_after_compact: bool,
    /// The user prompt of the running turn (resent when a retry has nothing to continue).
    pub turn_text: String,
    /// Automatic retries used by the running turn.
    pub attempts: u32,
    /// The turn produced output (assistant text, reasoning or a tool call).
    pub produced: bool,
    /// A user turn that began while background work already ran: its reply
    /// answers the user, so it notifies even if that work is still running.
    pub answers_during_background: bool,
    /// Last sign of life from the provider, for the stall watchdog.
    pub last_event: Instant,
    /// A retry is scheduled: when to re-dispatch and with which prompt.
    pub retry_at: Option<Instant>,
    pub retry_text: String,
    /// The provider reported the usage limit for the running turn (reset time when known).
    pub limit_hit: Option<Option<u64>>,
    /// The scheduled retry is a wait for the usage limit to reset.
    pub limit_wait: bool,
    /// When the running turn first hit the usage limit.
    pub limit_since: Option<Instant>,
}

pub struct Manager {
    pub cfg: Config,
    pub server_id: String,
    pub store: Store,
    pub agents: HashMap<String, Agent>,
    pub claude: ClaudePool,
    pub codex: Codex,
    pub opencode: OpenCode,
    pub antigravity: Antigravity,
    /// One row per CLI, Claude first; see `Cli`.
    clis: Vec<Cli>,
    /// The one CLI allowed to have a process ("claude" / "codex" / "opencode" / "antigravity"). Switching
    /// stops the other CLI first, so the two never run side by side.
    pub active_cli: Option<&'static str>,
    /// Agents whose turn currently holds a slot on the active CLI.
    pub running: HashSet<String>,
    /// Turns (agentId, prompt) waiting for the CLI, across all projects and
    /// both providers, strictly first come first served.
    pub cli_queue: VecDeque<(String, String)>,
    /// How many turns may run at once when a cap is `auto`, and the watch on
    /// the container's limits that frees memory before it runs out.
    pub capacity: crate::capacity::Capacity,
    /// When idle processes were last released for memory: no warm-up right after.
    released_at: Option<Instant>,
    pub bcast: broadcast::Sender<Arc<str>>,
    pub events_tx: mpsc::UnboundedSender<ProviderEvent>,
    pub agents_dirty: bool,
    /// Relay pairing link (None when the relay is disabled).
    pub pairing_url: Option<String>,
    /// Directories added as projects, in insertion order.
    pub projects: Vec<ProjectRecord>,
    /// Workspaces (including archived ones, kept for agent history).
    pub workspaces: Vec<WorkspaceRecord>,
    /// Lets background tasks hand results back to the manager.
    pub cmds_tx: mpsc::UnboundedSender<Cmd>,
    /// Live git diff subscriptions for the Changes panel.
    pub checkout: crate::checkout::Watcher,
    /// When the daemon started (`daemon.get_status`).
    pub started_at: String,
    /// Pending `wait_for_finish_request`s.
    pub waiters: Vec<Waiter>,
    /// Expo push tokens registered by phones.
    pub push_tokens: crate::push::TokenStore,
    /// Presence per connected client, for in-app vs push notifications.
    pub clients: Vec<Presence>,
    /// App-editable settings (custom models, appended system prompt).
    pub daemon_config: crate::daemon_config::DaemonConfig,
    /// Tokens and cost per provider and model.
    pub usage: crate::usage::Ledger,
    pub schedules: crate::schedules::Schedules,
    /// Change feeds for directory sync (directory_sync.rs).
    pub sync: crate::directory_sync::DirectorySync,
    /// Streamed text not sent yet, per agent: (kind, text). Deltas arrive a few
    /// tokens at a time; sending them in ~150 ms batches cuts the messages (and
    /// their envelopes) sent to the app by an order of magnitude.
    chunks: HashMap<String, (String, String)>,
    chunk_deadline: Option<Instant>,
    last_trim: Instant,
}

/// A client blocked in `wait_for_finish_request` until the agent stops
/// running, needs permission, or the deadline passes.
pub struct Waiter {
    pub agent_id: String,
    pub request_id: String,
    pub out: Out,
    pub deadline: Option<Instant>,
}

pub fn wrap(msg: Value) -> Arc<str> {
    Arc::from(json!({ "type": "session", "message": msg }).to_string())
}

pub fn reply(out: &Out, msg: Value) {
    let _ = out.send(wrap(msg));
}

impl Manager {
    pub fn new(
        cfg: Config,
        server_id: String,
        pairing_url: Option<String>,
        bcast: broadcast::Sender<Arc<str>>,
        cmds_tx: mpsc::UnboundedSender<Cmd>,
    ) -> (Manager, mpsc::UnboundedReceiver<ProviderEvent>) {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        crate::worktrees::set_home(&cfg.home);
        let store = Store::new(cfg.home.clone());
        let mut agents = HashMap::new();
        for rec in store.load_agents() {
            agents.insert(rec.id.clone(), Agent::new(rec));
        }
        let projects = store.load_projects();
        let workspaces = store.load_workspaces();
        let push_tokens = crate::push::TokenStore::load(&cfg.home);
        let daemon_config = crate::daemon_config::DaemonConfig::load(&cfg.home);
        crate::limits::load(&cfg.home);
        let usage = crate::usage::Ledger::load(&cfg.home);
        let schedules = crate::schedules::Schedules::load(&cfg.home, crate::schedules::now_ms());
        for p in &projects {
            crate::snapshot::set_project_name(&p.root_path, p.custom_name.as_deref());
        }
        crate::log!("loaded {} agents, {} projects, {} workspaces", agents.len(), projects.len(), workspaces.len());
        let mut claude = ClaudePool::new(cfg.clone(), events_tx.clone());
        let codex = Codex::new(cfg.clone(), events_tx.clone());
        let opencode = OpenCode::new(cfg.clone(), events_tx.clone());
        let antigravity = Antigravity::new(cfg.clone(), events_tx.clone());
        let auto = [cfg.claude_max_live, cfg.codex_max_active, cfg.opencode_max_active, cfg.antigravity_max_active].contains(&crate::capacity::Mode::Auto);
        let capacity = crate::capacity::Capacity::new(auto, cfg.agent_mb, cfg.auto_max_agents, cfg.auto_stable);
        if let crate::capacity::Mode::Fixed(n) = cfg.claude_max_live {
            claude.set_max_live(n);
        }
        let clis = build_clis(&codex, &opencode, &antigravity, &events_tx);
        let mut manager = Manager { cfg, server_id, store, agents, claude, codex, opencode, antigravity, clis, active_cli: None, running: HashSet::new(), cli_queue: VecDeque::new(), capacity, released_at: None, bcast, events_tx, agents_dirty: false, pairing_url, projects, workspaces, cmds_tx, checkout: crate::checkout::Watcher::start(), started_at: now_iso(), waiters: Vec::new(), push_tokens, clients: Vec::new(), daemon_config, usage, schedules, sync: crate::directory_sync::DirectorySync::new(), chunks: HashMap::new(), chunk_deadline: None, last_trim: Instant::now() };
        manager.migrate_agent_workspaces();
        (manager, events_rx)
    }

    /// Add a directory to the project registry (idempotent) and return its
    /// descriptor. `owned`: feiyi created the directory itself.
    pub fn register_project(&mut self, path: &str, owned: bool) -> Value {
        match self.projects.iter_mut().find(|p| p.root_path == path) {
            Some(p) => {
                if owned && !p.owned {
                    p.owned = true;
                    self.store.save_projects(&self.projects);
                }
            }
            None => {
                self.projects.push(ProjectRecord { root_path: path.to_string(), created_at: now_iso(), custom_name: None, owned });
                self.store.save_projects(&self.projects);
                crate::log!("project added: {path}");
            }
        }
        let project = crate::snapshot::project_descriptor(path);
        let mut payload = json!({ "kind": "upsert", "project": project });
        self.sync.stamp(Kind::Projects, path, &mut payload);
        self.broadcast(json!({ "type": "project.update", "payload": payload }));
        project
    }

    pub async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<Cmd>, mut events: mpsc::UnboundedReceiver<ProviderEvent>, mut shutdown: oneshot::Receiver<()>) {
        self.notify_lost_background_finishes();
        self.resume_interrupted();
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(cmd) = cmds.recv() => match cmd {
                    Cmd::Rpc { msg, out } => {
                        let kind = msg.get("type").and_then(|t| t.as_str()).unwrap_or("rpc").to_string();
                        timed(&kind, || self.handle_rpc(msg, &out))
                    }
                    Cmd::RegisterProject { path, out, mut response } => {
                        response["payload"]["project"] = self.register_project(&path, true);
                        reply(&out, response);
                    }
                    Cmd::Debug { tool, args, reply } => {
                        let _ = reply.send(self.debug_tool(&tool, &args));
                    }
                    Cmd::Run(work) => work(&mut self),
                    Cmd::TerminalTarget { cwd, workspace_id, reply } => {
                        let _ = reply.send(self.terminal_target(&cwd, workspace_id.as_deref()));
                    }
                    Cmd::RevokePushTokens(tokens) => {
                        for t in tokens {
                            self.push_tokens.revoke(&t);
                        }
                    }
                },
                Some(ev) = events.recv() => timed("provider event", || self.handle_event(ev)),
                _ = tick.tick() => timed("housekeeping", || self.housekeeping()),
                _ = sleep_until_opt(self.chunk_deadline) => self.flush_chunks(),
                _ = sleep_until_opt(self.schedule_deadline()) => self.run_due_schedules(),
                _ = &mut shutdown => break,
            }
            self.resolve_waiters();
            self.settle_schedule_runs();
        }
        // Background sub-agents die with their processes: wait briefly for the
        // failed cards, so they don't show as running after the restart.
        let mut stopping = self.claude.shutdown();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while stopping > 0 {
            match tokio::time::timeout_at(deadline, events.recv()).await {
                Ok(Some(ProviderEvent::ProcessExited { .. })) => stopping -= 1,
                Ok(Some(ProviderEvent::Timeline { agent_id, item })) if item.get("type").and_then(|t| t.as_str()) == Some("tool_call") => self.append_item(&agent_id, item),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        self.flush_all();
        for handle in self.clis.iter().filter_map(|c| c.handle.as_ref()) {
            handle.shutdown();
        }
        // The group kill escalates to SIGKILL after 3 s; leave only once it is done.
        let stop_by = Instant::now() + Duration::from_secs(4);
        while self.clis.iter().any(|c| c.handle.as_ref().is_some_and(|h| h.is_stopping())) && Instant::now() < stop_by {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    fn housekeeping(&mut self) {
        let ready = self.claude.reap();
        self.send_ready(ready);
        for handle in self.clis.iter().filter_map(|c| c.handle.as_ref()) {
            handle.reap();
        }
        self.notify_lost_background_finishes();
        self.update_capacity();
        #[cfg(unix)]
        if self.last_trim.elapsed() >= Duration::from_secs(30) {
            self.last_trim = Instant::now();
            tokio::task::spawn_blocking(|| {
                for file in crate::providers::trim_task_outputs() {
                    crate::warn!("emptied runaway background task output {} (over 256 MB)", file.display());
                }
            });
        }
        self.keep_warm();
        self.run_retries_and_watchdog();
        // The agents.json fsync runs off the manager task; shutdown still saves in line.
        self.flush_timelines();
        if self.agents_dirty {
            self.agents_dirty = false;
            self.store.save_agents_in_background(self.agents.values().map(|a| &a.rec));
        }
        self.usage.save_if_dirty();
        let unload = self.cfg.timeline_unload;
        for agent in self.agents.values_mut() {
            if agent.timeline.is_some() && agent.status != "running" && agent.dirty_rows.is_empty() && agent.last_touch.elapsed() >= unload {
                agent.timeline = None;
            }
        }
    }

    /// Keep the active CLI ready so prompts skip the cold start. Only the
    /// active CLI is ever warmed; the other one stays fully stopped.
    /// Runs every tick; the first tick fires right after startup.
    fn keep_warm(&mut self) {
        if self.active_cli.is_none() {
            // Startup: the CLI of the most recently used agent becomes active.
            self.active_cli = self
                .agents
                .values()
                .filter(|a| a.rec.archived_at.is_none() && a.rec.last_user_message_at.is_some())
                .max_by(|a, b| a.rec.last_user_message_at.cmp(&b.rec.last_user_message_at))
                .map(|a| cli_of(&a.rec.provider));
            if let Some(cli) = self.active_cli {
                crate::log!("active CLI: {cli} (last used)");
                self.hand_machine_to(cli);
            }
        }
        if self.active_cli.is_none() {
            // Started for model listing before any agent ran: it is the warm
            // CLI now, so a later Claude turn switches (and stops it) properly.
            self.active_cli = self.clis.iter().find(|c| c.handle.as_ref().is_some_and(|h| h.is_running())).map(|c| c.name);
        }
        let due = |t: Option<Instant>| t.map(|t| t.elapsed() >= WARM_RETRY).unwrap_or(true);
        let Some(active) = self.active_cli else { return };
        let others_running = |rows: &[Cli]| rows.iter().any(|c| c.name != active && c.handle.as_ref().is_some_and(|h| h.is_running()));
        match active {
            "claude" => {
                if self.cfg.claude_keep_warm && self.capacity.warm_room() && self.released_at.map(|t| t.elapsed() >= RELEASE_QUIET).unwrap_or(true) && self.claude.live_count() == 0 && !others_running(&self.clis) && self.running.is_empty() && self.cli_queue.is_empty() && due(cli_row(&self.clis, "claude").warm_at) && binary_available(&self.cfg.claude_bin) {
                    // The process is tied to one session and cwd, so warm the Claude
                    // agent most likely to get the next prompt: the last one used.
                    let candidate = self
                        .agents
                        .values()
                        .filter(|a| a.rec.provider == "claude" && a.status != "running" && a.rec.archived_at.is_none() && a.rec.session_id.is_some())
                        .filter(|a| std::path::Path::new(&a.rec.cwd).is_dir())
                        .max_by(|a, b| a.rec.last_user_message_at.as_ref().unwrap_or(&a.rec.updated_at).cmp(b.rec.last_user_message_at.as_ref().unwrap_or(&b.rec.updated_at)))
                        .map(|a| a.rec.id.clone());
                    if let Some(spec) = candidate.and_then(|id| self.spec(&id)) {
                        cli_row_mut(&mut self.clis, "claude").warm_at = Some(Instant::now());
                        if let Err(e) = self.claude.prewarm(&spec) {
                            crate::warn!("claude prewarm failed: {e}");
                        }
                    }
                }
            }
            name => {
                let c = cli_row(&self.clis, name);
                let Some(handle) = c.handle.as_ref() else { return };
                if (c.keep_warm)(&self.cfg) && !self.strained() && !handle.is_running() && !others_running(&self.clis) && due(c.warm_at) && binary_available((c.bin)(&self.cfg)) {
                    let warm = (c.warm)();
                    cli_row_mut(&mut self.clis, name).warm_at = Some(Instant::now());
                    tokio::spawn(async move {
                        if let Err(e) = warm.await {
                            crate::warn!("{name} warm-up failed: {e}");
                        }
                    });
                }
            }
        }
    }

    /// Read a cold agent's timeline off the manager task, install it unless
    /// something loaded it meanwhile, then run `then`. Agents with dirty rows or
    /// a running turn are kept resident, so a cold agent's file is current.
    pub(crate) fn load_timeline_then(&self, id: &str, then: impl FnOnce(&mut Manager) + Send + 'static) {
        let (store, id, cmds) = (self.store.clone(), id.to_string(), self.cmds_tx.clone());
        tokio::task::spawn_blocking(move || {
            let (rows, _) = store.read_timeline(&id);
            let _ = cmds.send(Cmd::Run(Box::new(move |m: &mut Manager| {
                if let Some(agent) = m.agents.get_mut(&id) {
                    agent.install_timeline(rows);
                }
                then(m);
            })));
        });
    }

    /// Timeline rows to disk (appends, no fsync).
    fn flush_timelines(&mut self) {
        self.flush_chunks();
        for agent in self.agents.values_mut() {
            agent.flush(&self.store);
        }
    }

    pub fn flush_all(&mut self) {
        self.flush_timelines();
        // Not gated on agents_dirty: a background write may still be queued, and the lock in write_agents waits for it.
        self.agents_dirty = false;
        self.store.save_agents(self.agents.values().map(|a| &a.rec));
        self.usage.save_if_dirty();
    }

    pub fn broadcast(&self, msg: Value) {
        let _ = self.bcast.send(wrap(msg));
    }

    pub fn touch(&mut self, agent_id: &str) {
        if let Some(a) = self.agents.get_mut(agent_id) {
            a.rec.updated_at = now_iso();
            a.last_touch = Instant::now();
        }
        self.agents_dirty = true;
    }

    pub fn publish_agent(&self, agent_id: &str) {
        if let Some(a) = self.agents.get(agent_id) {
            let mut payload = json!({ "kind": "upsert", "agent": a.snapshot(), "project": a.project() });
            self.sync.stamp(Kind::Agents, agent_id, &mut payload);
            self.broadcast(json!({ "type": "agent_update", "payload": payload }));
            // Workspace status/activity is derived from its agents.
            if let Some(ws) = &a.rec.workspace_id {
                self.publish_workspace(ws);
            }
        }
    }

    fn stream(&self, agent_id: &str, provider: &str, event: Value) {
        let _ = provider;
        self.broadcast(json!({
            "type": "agent_stream",
            "payload": { "agentId": agent_id, "event": event, "timestamp": now_iso() },
        }));
    }

    /// Append a timeline item, merging chunks / tool updates into existing rows.
    /// Append a timeline item, first sending any streamed text still buffered
    /// for the agent so rows keep their order.
    pub fn append_item(&mut self, agent_id: &str, item: Value) {
        self.flush_chunk(agent_id);
        self.append_now(agent_id, item);
    }

    /// Hold a streamed text delta briefly and merge it with the next ones;
    /// anything else is appended at once (after the held text).
    fn buffer_chunk(&mut self, agent_id: &str, item: Value) {
        let kind = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let text = item.get("text").and_then(|t| t.as_str());
        let (Some(text), true) = (text, item.as_object().map(|o| o.len() == 2).unwrap_or(false) && matches!(kind, "assistant_message" | "reasoning")) else {
            return self.append_item(agent_id, item);
        };
        match self.chunks.get_mut(agent_id).filter(|(k, _)| k == kind) {
            Some((_, held)) => held.push_str(text),
            None => {
                self.flush_chunk(agent_id);
                self.chunks.insert(agent_id.to_string(), (kind.to_string(), text.to_string()));
            }
        }
        if self.chunk_deadline.is_none() {
            self.chunk_deadline = Some(Instant::now() + CHUNK_DELAY);
        }
    }

    fn flush_chunk(&mut self, agent_id: &str) {
        if let Some((kind, text)) = self.chunks.remove(agent_id) {
            self.append_now(agent_id, json!({ "type": kind, "text": text }));
        }
    }

    fn flush_chunks(&mut self) {
        self.chunk_deadline = None;
        let ids: Vec<String> = self.chunks.keys().cloned().collect();
        for id in ids {
            self.flush_chunk(&id);
        }
    }

    fn append_now(&mut self, agent_id: &str, item: Value) {
        let item = crate::snapshot::clean(item);
        let store = &self.store;
        let Some(agent) = self.agents.get_mut(agent_id) else { return };
        agent.ensure_timeline(store);
        let seq = agent.rec.next_seq;
        agent.rec.next_seq += 1;
        let ts = now_iso();
        let turn_id = agent.active_turn.as_ref().map(|t| t.0.clone());
        let provider = agent.rec.provider.clone();
        let kind = item.get("type").and_then(|t| t.as_str()).unwrap_or("").to_string();
        let rows = agent.timeline.as_mut().expect("loaded");

        let mut merged_into: Option<usize> = None;
        if kind == "assistant_message" || kind == "reasoning" {
            if let Some(last) = rows.last_mut() {
                if last.item.get("type").and_then(|t| t.as_str()) == Some(kind.as_str()) && last.turn_id == turn_id {
                    let add = item.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    if let Some(Value::String(text)) = last.item.get_mut("text") {
                        text.push_str(add);
                    }
                    let tag = if kind == "assistant_message" { "assistant_merge" } else { "reasoning_merge" };
                    if !last.collapsed.iter().any(|c| c == tag) {
                        last.collapsed.push(tag.into());
                    }
                    merged_into = Some(rows.len() - 1);
                }
            }
        } else if kind == "tool_call" {
            let call_id = item.get("callId").and_then(|c| c.as_str()).unwrap_or("");
            let n = rows.len();
            if let Some(idx) = rows.iter().rev().take(256).position(|r| r.item.get("callId").and_then(|c| c.as_str()) == Some(call_id)).map(|p| n - 1 - p) {
                rows[idx].item = item.clone();
                if !rows[idx].collapsed.iter().any(|c| c == "tool_lifecycle") {
                    rows[idx].collapsed.push("tool_lifecycle".into());
                }
                merged_into = Some(idx);
            }
        }

        match merged_into {
            Some(idx) => {
                let row = &mut rows[idx];
                row.seq_end = seq;
                match row.ranges.last_mut() {
                    Some(r) if r.1 + 1 == seq => r.1 = seq,
                    _ => row.ranges.push((seq, seq)),
                }
                agent.dirty_rows.insert(row.seq_start);
            }
            None => {
                rows.push(Row { seq_start: seq, seq_end: seq, ranges: vec![(seq, seq)], collapsed: vec![], item: item.clone(), turn_id: turn_id.clone(), timestamp: ts.clone() });
                agent.dirty_rows.insert(seq);
            }
        }
        agent.last_touch = Instant::now();
        self.agents_dirty = true;
        let mut event = json!({ "type": "timeline", "provider": provider, "item": item });
        if let Some(t) = turn_id {
            event["turnId"] = json!(t);
        }
        self.broadcast(json!({
            "type": "agent_stream",
            "payload": { "agentId": agent_id, "event": event, "timestamp": ts, "seq": seq, "epoch": EPOCH.as_str() },
        }));
    }

    fn spec(&self, agent_id: &str) -> Option<AgentSpec> {
        let a = self.agents.get(agent_id)?;
        let roles = self.daemon_config.roles();
        if a.rec.provider == "codex" {
            // Codex reads roles from files: keep them in step with the config.
            crate::company::sync_codex(roles.as_ref());
        }
        crate::company::sync_skills(roles.is_some());
        Some(AgentSpec {
            id: a.rec.id.clone(),
            cwd: a.rec.cwd.clone(),
            model: a.rec.model.clone(),
            mode_id: a.rec.mode_id.clone(),
            session_id: a.rec.session_id.clone(),
            // Built-in default, then the app's appendSystemPrompt, then the
            // agent's own, the company lead's, then the Token Saver's Caveman /
            // Ponytail prompts.
            system_prompt: {
                let lead = roles.as_ref().filter(|_| !cli_row(&self.clis, cli_of(&a.rec.provider)).plain).map(crate::company::lead_prompt);
                let parts: Vec<String> = [self.cfg.default_system_prompt.clone(), self.daemon_config.append_system_prompt(), a.rec.system_prompt.clone(), lead, crate::token_saver::system_prompt(&self.cfg)]
                    .into_iter()
                    .flatten()
                    .filter(|p| !p.trim().is_empty())
                    .collect();
                (!parts.is_empty()).then(|| parts.join("\n\n"))
            },
            thinking: a.rec.thinking_option_id.clone(),
            agents: roles.filter(|_| a.rec.provider == "claude").map(|r| serde_json::Value::Object(r).to_string()),
        })
    }

    /// Accept a prompt: start now when idle, else queue behind the running turn.
    pub fn submit_prompt(&mut self, agent_id: &str, text: String, message_id: Option<String>) -> Result<(), String> {
        let agent = self.agents.get_mut(agent_id).ok_or("agent not found")?;
        if agent.rec.archived_at.is_some() {
            agent.rec.archived_at = None;
        }
        if agent.status == "running" {
            if agent.limit_wait && agent.retry_at.is_some() {
                // Waiting for the usage limit: a new message means "try now".
                // If the limit still holds, the wait is simply rescheduled.
                agent.retry_at = Some(Instant::now());
            }
            agent.queue.push_back((text, message_id));
            self.persist_pending(agent_id);
            return Ok(());
        }
        self.start_turn(agent_id, vec![(text, message_id)]);
        Ok(())
    }

    /// Start a turn for one or more user messages. Several messages (queued
    /// while the previous turn ran) each get their own bubble in the chat and
    /// are sent to the model together as one prompt.
    fn start_turn(&mut self, agent_id: &str, messages: Vec<(String, Option<String>)>) {
        let mut text = merged_prompt(&messages);
        let turn_id = new_id();
        let background = self.claude.working_in_background(agent_id);
        let provider = {
            let Some(agent) = self.agents.get_mut(agent_id) else { return };
            if agent.rec.handoff_pending && !text.trim_start().starts_with('/') {
                agent.rec.handoff_pending = false;
                agent.ensure_timeline(&self.store);
                let earlier = handoff_block(agent.timeline.as_deref().unwrap_or_default());
                text = format!("{earlier}{text}");
            }
            agent.status = "running";
            agent.answers_during_background = background;
            agent.turn_text = text.clone();
            agent.attempts = 0;
            agent.produced = false;
            agent.retry_at = None;
            agent.limit_hit = None;
            agent.limit_wait = false;
            agent.limit_since = None;
            agent.last_event = Instant::now();
            agent.active_turn = Some((turn_id.clone(), now_iso()));
            agent.rec.last_user_message_at = Some(now_iso());
            agent.rec.last_error = None;
            agent.rec.attention_reason = None;
            agent.rec.finish_deferred = false;
            if agent.rec.title.is_none() {
                let first = messages.first().map(|m| crate::uploads::bubble_text(&m.0)).unwrap_or_default();
                let first_line = first.lines().next().unwrap_or("").trim();
                agent.rec.title = Some(crate::util::truncate(first_line, 80));
            }
            agent.rec.provider.clone()
        };
        // One bubble per message, exactly as the user sent them.
        for (msg_text, message_id) in &messages {
            // The bubble shows what the user wrote (plus attachment names), not the notes for the agent.
            let mut user = json!({ "type": "user_message", "text": crate::uploads::bubble_text(msg_text), "messageId": message_id.clone().unwrap_or_else(new_id) });
            if let Some(id) = message_id {
                user["clientMessageId"] = json!(id);
            }
            self.append_item(agent_id, user);
        }
        self.stream(agent_id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
        self.touch(agent_id);
        self.publish_agent(agent_id);
        self.persist_pending(agent_id);
        self.dispatch(agent_id, text);
    }

    /// Queue a turn for the shared CLI and start whatever can run now.
    fn dispatch(&mut self, agent_id: &str, text: String) {
        self.cli_queue.push_back((agent_id.to_string(), text));
        self.pump();
        if let Some(pos) = self.cli_queue.iter().position(|(id, _)| id == agent_id) {
            let note = json!({ "type": "notification", "level": "info", "message": format!("Queued: waiting for the agent CLI ({} ahead)", self.running.len() + pos) });
            self.append_item(agent_id, note);
        }
    }

    /// Start queued turns in strict FIFO order. Only one CLI is active at a
    /// time: a turn for the other CLI waits until the active CLI's running
    /// turns end, then the active CLI is shut down and the other one cold
    /// starts and stays warm until the next switch.
    fn pump(&mut self) {
        while let Some((front, _)) = self.cli_queue.front() {
            let id = front.clone();
            let Some(provider) = self.agents.get(&id).filter(|a| a.status == "running").map(|a| a.rec.provider.clone()) else {
                self.cli_queue.pop_front();
                continue;
            };
            let cli = cli_of(&provider);
            // Every CLI waits while a group is dying; `CliStopped` pumps again.
            if waits_for_stop(cli, &self.clis) {
                break;
            }
            if self.active_cli != Some(cli) {
                if !self.running.is_empty() {
                    break;
                }
                self.switch_cli(cli, &id);
                // The switch itself may have started the stop.
                if waits_for_stop(cli, &self.clis) {
                    break;
                }
            }
            if self.running.len() >= self.slots(cli) {
                break;
            }
            let Some((id, text)) = self.cli_queue.pop_front() else { break };
            let Some(spec) = self.spec(&id) else { continue };
            self.running.insert(id.clone());
            if cli_row(&self.clis, cli).handle.is_some() {
                (cli_row(&self.clis, cli).start)(spec, text);
                continue;
            }
            match self.claude.send(spec, text) {
                SendOutcome::Failed(error) => self.finish_turn(&id, Err(error)),
                SendOutcome::Queued => {
                    let note = json!({ "type": "notification", "level": "info", "message": "Queued: waiting for another chat's Claude Code to finish (a turn, or background sub-agents while the machine is under load)" });
                    self.append_item(&id, note);
                }
                SendOutcome::Started => {}
            }
        }
    }

    /// How many turns `cli` may run at once: its fixed cap, or what the
    /// machine allows right now.
    pub fn slots(&self, cli: &str) -> usize {
        match (cli_row(&self.clis, cli).max_active)(&self.cfg) {
            crate::capacity::Mode::Fixed(n) => n,
            crate::capacity::Mode::Auto => self.capacity.limit(),
        }
    }

    /// Auto capacity: read the machine, let the Claude pool keep as many
    /// processes as the new limit allows, and start queued turns when it
    /// went up. When the container is about to run out, release every idle
    /// process so the daemon keeps the room it needs to stay in control.
    /// Runs every tick.
    fn update_capacity(&mut self) {
        let queued = self.cli_queue.len() + self.claude.waiting_count();
        let running = self.running.len();
        let (idle_mb, mut peak_mb) = (self.claude.idle_mb(), self.claude.peak_rss_mb());
        if let Some(handle) = self.active_cli.and_then(|name| cli_row(&self.clis, name).handle.as_ref()) {
            peak_mb = peak_mb.max(handle.rss_mb());
        }
        let change = self.capacity.update(running, queued, idle_mb, peak_mb);
        if change == crate::capacity::Change::Critical {
            let (freed, lost) = self.claude.release_idle(self.capacity.exhausted());
            self.released_at = Some(Instant::now());
            if freed > 0 {
                crate::warn!("capacity: released {freed} idle claude process(es) to free memory");
            }
            for agent_id in lost {
                self.relaunch_lost_work(&agent_id);
            }
        }
        // Sub-agents share their agent's process: under pressure no new ones start.
        crate::capacity::set_machine_strained(self.capacity.strained());
        self.claude.set_strained(self.capacity.strained(), self.capacity.critical());
        let max = self.slots("claude");
        if max != self.claude.max_live() {
            let ready = self.claude.set_max_live(max);
            self.send_ready(ready);
        }
        if change == crate::capacity::Change::Grew {
            // Growth may have counted warm idle memory as room: free it now,
            // before a waiting turn starts, instead of letting the kernel
            // swap or the next spawn find the container full.
            if self.capacity.room_short() && (!self.cli_queue.is_empty() || self.claude.waiting_count() > 0) {
                let keep: Vec<&str> = self.cli_queue.iter().map(|(id, _)| id.as_str()).collect();
                // A big context is reread uncached after an eviction: compact it first, while the cache is warm.
                // Half the auto-compact thresholds; never when memory is critical.
                let compacting_for_evict = self.agents.values().any(|a| a.evict_after_compact);
                let victim = self.claude.idle_victim(&keep).filter(|id| !compacting_for_evict && !self.capacity.critical() && self.agents.get(id).is_some_and(|a| a.status == "idle" && a.queue.is_empty()) && self.context_fills(id, 2));
                match victim {
                    Some(id) => {
                        crate::log!("claude: compacting agent {id} before releasing its idle process");
                        if let Some(a) = self.agents.get_mut(&id) {
                            a.evict_after_compact = true;
                        }
                        self.start_compaction(&id);
                    }
                    None => {
                        self.claude.release_one_idle(&keep);
                    }
                }
            }
            self.pump();
        }
    }

    /// Under pressure, optional work (warm-ups) waits.
    fn strained(&self) -> bool {
        self.capacity.strained()
    }

    /// Start Claude prompts the pool released from its waiting list.
    fn send_ready(&mut self, ready: Vec<(AgentSpec, String)>) {
        for (spec, text) in ready {
            let id = spec.id.clone();
            // The stall watchdog counts from when the prompt actually goes out.
            if let Some(a) = self.agents.get_mut(&id) {
                a.last_event = Instant::now();
            }
            if let SendOutcome::Failed(e) = self.claude.send(spec, text) {
                self.finish_turn(&id, Err(e));
            }
        }
    }

    /// Whether side work (model listing) may start the Codex app-server:
    /// never while Claude Code is the active CLI.
    pub fn codex_may_start(&self) -> bool {
        (cli_row(&self.clis, "codex").list_may_start)(self.active_cli)
    }

    /// Whether model listing may start `opencode serve`: only while OpenCode is the active CLI.
    pub fn opencode_may_start(&self) -> bool {
        (cli_row(&self.clis, "opencode").list_may_start)(self.active_cli)
    }

    /// Whether `agy` may be touched: only while Antigravity is the active CLI.
    pub fn antigravity_may_start(&self) -> bool {
        (cli_row(&self.clis, "antigravity").list_may_start)(self.active_cli)
    }

    /// Let only `cli` start a process and stop the others. The target is allowed first and each
    /// other row is blocked before it stops, so an in-flight warm-up can't restart it. Always
    /// runs, even with no active CLI recorded yet.
    fn hand_machine_to(&mut self, cli: &'static str) {
        if let Some(handle) = &cli_row(&self.clis, cli).handle {
            handle.set_allowed(true);
        }
        if cli != "claude" {
            self.claude.shutdown();
        }
        for other in self.clis.iter().filter(|c| c.name != cli) {
            if let Some(handle) = &other.handle {
                handle.set_allowed(false);
                handle.shutdown();
            }
        }
    }

    /// Stop the active CLI's processes and hand the machine to `cli`.
    fn switch_cli(&mut self, cli: &'static str, for_agent: &str) {
        self.hand_machine_to(cli);
        if let Some(old) = self.active_cli {
            crate::log!("switching CLI: {old} -> {cli}");
            let note = json!({ "type": "notification", "level": "info", "message": format!("Switching from {} to {} (starting {})", cli_label(old), cli_label(cli), cli_label(cli)) });
            self.append_item(for_agent, note);
        }
        self.active_cli = Some(cli);
        for c in &mut self.clis {
            c.warm_at = None;
        }
    }

    /// True when the agent's last turn left its context at or past
    /// `auto_compact_pct` of the window or `auto_compact_tokens`.
    fn needs_compaction(&self, agent_id: &str) -> bool {
        self.context_fills(agent_id, 1)
    }

    /// Like `needs_compaction` at `1/divisor` of both thresholds.
    fn context_fills(&self, agent_id: &str, divisor: u64) -> bool {
        let pct = self.cfg.auto_compact_pct as u64;
        let Some(a) = self.agents.get(agent_id) else { return false };
        if pct == 0 || a.rec.session_id.is_none() {
            return false;
        }
        let Some(usage) = &a.rec.last_usage else { return false };
        let get = |k: &str| usage.get(k).and_then(|v| v.as_u64()).filter(|n| *n > 0);
        let Some(used) = get("contextWindowUsedTokens") else { return false };
        context_reached(used, get("contextWindowMaxTokens"), pct.div_ceil(divisor), self.cfg.auto_compact_tokens.div_ceil(divisor))
    }

    /// Run `/compact` as its own turn, ahead of the agent's queued prompts,
    /// so the next prompt is sent with a summarised (smaller) context.
    fn start_compaction(&mut self, agent_id: &str) {
        // A plain CLI has no compact command to send.
        if self.agents.get(agent_id).is_some_and(|a| cli_row(&self.clis, cli_of(&a.rec.provider)).plain) {
            return;
        }
        let (provider, used) = {
            let Some(agent) = self.agents.get_mut(agent_id) else { return };
            let turn_id = new_id();
            agent.status = "running";
            agent.active_turn = Some((turn_id, now_iso()));
            agent.compacting = true;
            agent.last_event = Instant::now();
            agent.retry_at = None;
            // Wait for fresh numbers before considering another compaction.
            let used = match agent.rec.last_usage.as_mut() {
                Some(Value::Object(u)) => u.remove("contextWindowUsedTokens").and_then(|v| v.as_u64()),
                _ => None,
            };
            (agent.rec.provider.clone(), used)
        };
        crate::log!("auto-compacting context for agent {agent_id}");
        let turn_id = self.agents[agent_id].active_turn.as_ref().map(|t| t.0.clone());
        let message = match used {
            Some(n) => format!("Context is at {}K tokens; compacting to save tokens and data", n / 1000),
            None => "Compacting the context to save tokens and data".to_string(),
        };
        let note = json!({ "type": "notification", "level": "info", "message": message });
        self.append_item(agent_id, note);
        self.stream(agent_id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
        self.touch(agent_id);
        self.publish_agent(agent_id);
        let command = if provider == "codex" { COMPACT_COMMAND } else { CLAUDE_COMPACT_COMMAND };
        self.dispatch(agent_id, command.to_string());
    }

    /// End the active turn. `Ok(None)` completed, `Ok(Some(reason))` canceled, `Err` failed.
    pub fn finish_turn(&mut self, agent_id: &str, outcome: Result<Option<String>, String>) {
        self.flush_chunk(agent_id);
        let (compacting, evict) = match self.agents.get_mut(agent_id) {
            // A scheduled retry owns the turn; late events from the dead attempt are ignored.
            Some(a) if a.status == "running" && a.retry_at.is_none() => (std::mem::take(&mut a.compacting), std::mem::take(&mut a.evict_after_compact)),
            _ => return,
        };
        // `--resume` of a session the CLI no longer has fails every time: start a fresh one on the next turn.
        if matches!(&outcome, Err(e) if e.contains("No conversation found")) {
            if let Some(a) = self.agents.get_mut(agent_id) {
                a.rec.session_id = None;
                self.agents_dirty = true;
            }
        }
        // A failed auto-compaction is not the user's failure: note it and
        // carry on with the uncompacted context (the CLI's own limit still applies).
        let outcome = match outcome {
            Err(e) if compacting => {
                crate::warn!("auto-compaction failed for agent {agent_id}: {e}");
                self.append_item(agent_id, json!({ "type": "notification", "level": "warning", "message": format!("Auto-compaction failed: {e}") }));
                Ok(None)
            }
            other => other,
        };
        if !compacting {
            let hit = self.agents.get_mut(agent_id).and_then(|a| a.limit_hit.take());
            if self.cfg.resume_after_limit && self.agents.get(agent_id).is_some_and(|a| !cli_row(&self.clis, cli_of(&a.rec.provider)).plain) {
                let waiting = match &outcome {
                    Err(e) if hit.is_some() || crate::providers::is_usage_limit(e) => {
                        let resets_at = hit.flatten().or_else(|| crate::providers::reset_in_text(e));
                        self.schedule_limit_wait(agent_id, resets_at, false)
                    }
                    // The turn finished, but a sub-agent stopped on the limit with its work undone.
                    Ok(None) if hit.is_some() => self.schedule_limit_wait(agent_id, hit.flatten(), true),
                    _ => false,
                };
                if waiting {
                    return;
                }
            }
            if let Some(reason) = self.retry_reason(agent_id, &outcome) {
                if self.schedule_retry(agent_id, &reason) {
                    return;
                }
            }
        }
        // A turn that ends with background work still running is a pause, not
        // the end of the task: no "finished" notice until the last turn. Unless
        // the user asked something while that work ran: the reply is the answer.
        // Taken, so the CLI's own later turns don't inherit it.
        let answered = self.agents.get_mut(agent_id).is_some_and(|a| std::mem::take(&mut a.answers_during_background));
        let background = matches!(outcome, Ok(None)) && !answered && self.claude.working_in_background(agent_id);
        let (provider, turn_id) = {
            let Some(agent) = self.agents.get_mut(agent_id) else { return };
            let turn_id = agent.active_turn.take().map(|t| t.0);
            // Dropping the reply senders makes providers deny outstanding requests.
            let pending: Vec<String> = agent.permissions.drain(..).filter_map(|p| p.request.get("id").and_then(|i| i.as_str()).map(String::from)).collect();
            agent.status = if outcome.is_err() { "error" } else { "idle" };
            let reason = match &outcome {
                Ok(None) => (!background).then_some("finished"),
                Err(_) => Some("error"),
                Ok(Some(_)) => None,
            };
            // The user's turn already raised its attention; the compaction after it doesn't.
            if !compacting {
                agent.rec.finish_deferred = background;
                agent.rec.attention_reason = reason.map(String::from);
                agent.rec.attention_at = reason.map(|_| now_iso());
            }
            if let Err(e) = &outcome {
                agent.rec.last_error = Some(e.clone());
            }
            let provider = agent.rec.provider.clone();
            for id in pending {
                self.broadcast(json!({ "type": "agent_permission_resolved", "payload": { "agentId": agent_id, "requestId": id, "resolution": { "behavior": "deny", "message": "turn ended" } } }));
            }
            (provider, turn_id)
        };
        self.persist_pending(agent_id);
        let event = match &outcome {
            Ok(None) => {
                let mut ev = json!({ "type": "turn_completed", "provider": provider, "turnId": turn_id });
                if let Some(u) = self.agents[agent_id].rec.last_usage.clone() {
                    ev["usage"] = crate::snapshot::strip_nulls(u);
                }
                ev
            }
            Ok(Some(reason)) => json!({ "type": "turn_canceled", "provider": provider, "turnId": turn_id, "reason": reason }),
            Err(error) => {
                self.append_item(agent_id, json!({ "type": "error", "message": error }));
                json!({ "type": "turn_failed", "provider": provider, "turnId": turn_id, "error": error })
            }
        };
        self.stream(agent_id, &provider, event);
        if let Some(a) = self.agents.get_mut(agent_id) {
            a.flush(&self.store);
        }
        self.touch(agent_id);
        self.publish_agent(agent_id);
        self.checkout.poke();
        if !compacting {
            match &outcome {
                Ok(None) if !background => self.notify_attention(agent_id, "finished"),
                Err(_) => self.notify_attention(agent_id, "error"),
                Ok(_) => {}
            }
        }

        // Free the CLI slot (or the queue entry of a turn that never started).
        self.running.remove(agent_id);
        self.cli_queue.retain(|(id, _)| id != agent_id);
        if provider == "claude" {
            let ready = self.claude.turn_finished(agent_id);
            self.send_ready(ready);
            if evict && self.agents.get(agent_id).is_some_and(|a| a.queue.is_empty()) {
                self.claude.stop(agent_id);
            }
        }
        self.pump();
        if !compacting && matches!(outcome, Ok(None)) && self.needs_compaction(agent_id) {
            // Queued prompts for this agent run after the compaction finishes.
            self.start_compaction(agent_id);
            return;
        }
        // Everything the user queued for this chat runs as one turn: same
        // conversation, one round trip, context sent once.
        let batch = self.agents.get_mut(agent_id).map(|a| take_batch(&mut a.queue)).unwrap_or_default();
        if !batch.is_empty() {
            self.start_turn(agent_id, batch);
        }
    }

    fn save_agents_now(&mut self) {
        self.agents_dirty = false;
        self.store.save_agents(self.agents.values().map(|a| &a.rec));
    }

    /// Record the running turn and queued follow-ups in the agent record and
    /// save at once, so a hard kill (container replaced, OOM) can't lose them.
    fn persist_pending(&mut self, agent_id: &str) {
        let Some(a) = self.agents.get_mut(agent_id) else { return };
        let pending = (a.status == "running" && !a.compacting && !a.turn_text.is_empty()).then(|| a.turn_text.clone());
        let queue: Vec<String> = a.queue.iter().map(|(t, _)| t.clone()).collect();
        if a.rec.pending_turn == pending && a.rec.pending_queue == queue {
            return;
        }
        a.rec.pending_turn = pending;
        a.rec.pending_queue = queue;
        self.save_agents_now();
    }

    /// Send the "finished" notice a turn held back for background work that
    /// is gone now. Once: the flag is cleared.
    fn send_deferred_finish(&mut self, agent_id: &str) {
        let Some(a) = self.agents.get_mut(agent_id).filter(|a| a.rec.finish_deferred) else { return };
        a.rec.finish_deferred = false;
        if a.rec.archived_at.is_some() {
            // Dropped, not kept: unarchiving later must not bring back a stale notice.
            self.save_agents_now();
            return;
        }
        a.rec.attention_reason = Some("finished".into());
        a.rec.attention_at = Some(now_iso());
        crate::log!("agent {agent_id}: background work ended without reporting back; sending the held finished notice");
        self.save_agents_now();
        self.publish_agent(agent_id);
        self.notify_attention(agent_id, "finished");
    }

    /// An idle agent's background work is gone without reporting back (the
    /// old daemon died, or its process was reaped, evicted or stopped
    /// holding): nothing will report, so its held notice goes out now.
    fn notify_lost_background_finishes(&mut self) {
        let ids: Vec<String> = self
            .agents
            .values()
            .filter(|a| a.rec.finish_deferred && a.status != "running" && a.rec.pending_turn.is_none() && a.rec.pending_queue.is_empty() && !self.claude.holding(&a.rec.id))
            .map(|a| a.rec.id.clone())
            .collect();
        for id in ids {
            self.send_deferred_finish(&id);
        }
    }

    /// After a restart: continue every turn that was interrupted and restore
    /// the queued follow-ups, so the agent carries on without anyone noticing.
    fn resume_interrupted(&mut self) {
        let ids: Vec<String> = self.agents.values().filter(|a| a.rec.archived_at.is_none() && (a.rec.pending_turn.is_some() || !a.rec.pending_queue.is_empty())).map(|a| a.rec.id.clone()).collect();
        for id in ids {
            let store = &self.store;
            let Some(a) = self.agents.get_mut(&id) else { continue };
            a.ensure_timeline(store);
            a.queue = std::mem::take(&mut a.rec.pending_queue).into_iter().map(|t| (t, None)).collect();
            let Some(prompt) = a.rec.pending_turn.take() else {
                // Only follow-ups were waiting: start the next one.
                let batch = take_batch(&mut a.queue);
                if !batch.is_empty() {
                    self.start_turn(&id, batch);
                }
                continue;
            };
            // Did the turn get anywhere before the restart? Rows after the last user message.
            let rows = a.timeline.as_deref().unwrap_or_default();
            let after_user = rows.iter().rposition(|r| r.item.get("type").and_then(|t| t.as_str()) == Some("user_message")).map(|i| &rows[i + 1..]).unwrap_or_default();
            let produced = after_user.iter().any(|r| matches!(r.item.get("type").and_then(|t| t.as_str()), Some("assistant_message" | "reasoning" | "tool_call")));
            a.status = "running";
            a.active_turn = Some((new_id(), now_iso()));
            a.turn_text = prompt.clone();
            a.attempts = 0;
            a.produced = produced;
            a.compacting = false;
            a.evict_after_compact = false;
            a.retry_at = None;
            a.limit_hit = None;
            a.limit_wait = false;
            a.limit_since = None;
            a.last_event = Instant::now();
            let provider = a.rec.provider.clone();
            let turn_id = a.active_turn.as_ref().map(|t| t.0.clone());
            crate::log!("resuming interrupted turn for agent {id}");
            let note = json!({ "type": "notification", "level": "info", "message": "feiyi restarted while this agent was working. Resuming where it left off." });
            self.append_item(&id, note);
            self.stream(&id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
            self.publish_agent(&id);
            self.persist_pending(&id);
            // With progress already made, ask the model to pick up; otherwise resend the prompt.
            self.dispatch(&id, if produced { RESUME_PROMPT.to_string() } else { prompt });
        }
    }

    /// Why a finished turn should be retried automatically, if it should:
    /// a transient error, no output at all, or a stop in the middle of a
    /// tool call. Auth/quota errors and user cancels are never retried.
    fn retry_reason(&self, agent_id: &str, outcome: &Result<Option<String>, String>) -> Option<String> {
        if self.cfg.retry_max == 0 {
            return None;
        }
        let a = self.agents.get(agent_id)?;
        match outcome {
            Err(e) => retryable_error(e).then(|| e.clone()),
            Ok(None) if !a.produced => Some("the model returned no response".into()),
            Ok(None) => {
                let last = a.timeline.as_ref().and_then(|t| t.last())?;
                let kind = last.item.get("type").and_then(|t| t.as_str());
                let status = last.item.get("status").and_then(|t| t.as_str());
                // Work left running in the background (a sub-agent, shell or workflow) is not a stop: retrying would kill it.
                let background = status == Some("running");
                (kind == Some("tool_call") && matches!(status, Some("canceled") | Some("running")) && !background).then(|| "the model stopped in the middle of a tool call".into())
            }
            Ok(Some(_)) => None,
        }
    }

    /// Stop the failed attempt and re-dispatch after a backoff. False when the
    /// retries are used up (the failure is then reported as usual).
    fn schedule_retry(&mut self, agent_id: &str, reason: &str) -> bool {
        let (max, base) = (self.cfg.retry_max, self.cfg.retry_base);
        let Some(a) = self.agents.get_mut(agent_id) else { return false };
        if a.attempts >= max {
            return false;
        }
        a.attempts += 1;
        let attempt = a.attempts;
        let delay = (base * 2u32.saturating_pow(attempt - 1)).min(Duration::from_secs(60));
        a.retry_at = Some(Instant::now() + delay);
        a.limit_wait = false;
        // Output already streamed stays in the conversation: ask the model to
        // pick up from there. With nothing produced, resend the prompt.
        a.retry_text = if a.produced { CONTINUE_PROMPT.to_string() } else { a.turn_text.clone() };
        crate::warn!("agent {agent_id}: {reason}; retry {attempt}/{max} in {}s", delay.as_secs());
        let note = json!({ "type": "notification", "level": "warning", "message": format!("Something went wrong ({}). Retrying automatically in {}s (attempt {attempt} of {max})", crate::util::truncate(reason, 160), delay.as_secs()) });
        self.park_turn(agent_id, note);
        true
    }

    /// The account's usage or rate limit stopped the turn (or, with
    /// `subagents`, one of its sub-agents): keep the turn open, wait until the
    /// limit resets, then carry on. With no reset time (a rate limit), check
    /// back after a minute, then twice as long each time up to the poll
    /// interval. Queued messages run after it. False when the wait would be
    /// too long; the failure is then reported as usual.
    fn schedule_limit_wait(&mut self, agent_id: &str, resets_at: Option<u64>, subagents: bool) -> bool {
        let now = unix_now();
        let Some(a) = self.agents.get_mut(agent_id) else { return false };
        let since = *a.limit_since.get_or_insert_with(Instant::now);
        let poll = self.cfg.limit_poll;
        let (delay, known) = match resets_at {
            Some(t) if t > now => (Duration::from_secs(t - now) + LIMIT_GRACE, true),
            _ => (since.elapsed().clamp(LIMIT_FIRST_POLL.min(poll), poll), false),
        };
        if since.elapsed() + delay > LIMIT_MAX_WAIT {
            crate::warn!("agent {agent_id}: usage limit resets too far out ({}); not waiting", wait_text(delay));
            return false;
        }
        a.retry_at = Some(Instant::now() + delay);
        a.limit_wait = true;
        a.retry_text = if subagents { SUBAGENT_LIMIT_PROMPT.to_string() } else if a.produced { LIMIT_PROMPT.to_string() } else { a.turn_text.clone() };
        let what = if subagents { "A sub-agent stopped at the usage limit" } else { "Usage limit reached" };
        let message = if known {
            format!("{what}. Continuing the work automatically at {} (in {}). Send a message to try sooner, or stop to cancel.", reset_text(now + delay.as_secs()), wait_text(delay))
        } else {
            format!("{what}. Continuing the work automatically once it clears: next try in {}. Send a message to try sooner, or stop to cancel.", wait_text(delay))
        };
        crate::log!("agent {agent_id}: usage limit; continuing in {}", wait_text(delay));
        self.park_turn(agent_id, json!({ "type": "notification", "level": "warning", "message": message }));
        true
    }

    /// The CLI started a turn of its own while none was open here: background
    /// work (sub-agents, shells, workflows) reported back after the turn that
    /// launched it. Open one so the app shows the agent's reply (and notifies
    /// when it is done) instead of dropping it. A turn already running simply
    /// takes the output in.
    fn open_background_turn(&mut self, agent_id: &str) {
        let idle = self.agents.get(agent_id).map(|a| a.status != "running" && a.rec.archived_at.is_none()).unwrap_or(false);
        // A late report from a process already shut down opens nothing.
        if !idle || !self.claude.mark_busy(agent_id) {
            return;
        }
        let turn_id = new_id();
        let provider = {
            let Some(a) = self.agents.get_mut(agent_id) else { return };
            a.status = "running";
            a.active_turn = Some((turn_id.clone(), now_iso()));
            a.turn_text = SUBAGENT_REPORT_PROMPT.to_string();
            a.attempts = 0;
            // Retrying a quiet reply would restart the process mid-turn.
            a.produced = true;
            a.compacting = false;
            a.evict_after_compact = false;
            a.retry_at = None;
            a.limit_hit = None;
            a.limit_wait = false;
            a.limit_since = None;
            a.last_event = Instant::now();
            a.rec.last_error = None;
            a.rec.attention_reason = None;
            a.rec.provider.clone()
        };
        crate::log!("agent {agent_id}: background work reported back; the CLI continues on its own");
        // Its process already holds a slot: account for the turn on it.
        self.running.insert(agent_id.to_string());
        self.stream(agent_id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
        self.touch(agent_id);
        self.publish_agent(agent_id);
        self.persist_pending(agent_id);
    }

    /// The CLI ran a turn of its own while none was open here (background
    /// sub-agents reporting back) and it hit the limit: open a turn that
    /// waits for the reset and then has the unfinished work picked up.
    /// Background work died with its process, stopped to free memory: open a
    /// turn that asks the agent to launch it again once memory has had a
    /// moment to recover, so the task goes on instead of silently stopping.
    fn relaunch_lost_work(&mut self, agent_id: &str) {
        let turn_id = new_id();
        let provider = {
            let Some(a) = self.agents.get_mut(agent_id).filter(|a| a.status != "running" && a.rec.archived_at.is_none()) else { return };
            a.status = "running";
            a.active_turn = Some((turn_id.clone(), now_iso()));
            a.turn_text = BACKGROUND_LOST_PROMPT.to_string();
            a.retry_text = BACKGROUND_LOST_PROMPT.to_string();
            a.retry_at = Some(Instant::now() + RELAUNCH_DELAY);
            a.attempts = 0;
            a.produced = true;
            a.compacting = false;
            a.evict_after_compact = false;
            a.limit_hit = None;
            a.limit_wait = false;
            a.limit_since = None;
            a.last_event = Instant::now();
            a.rec.provider.clone()
        };
        crate::warn!("agent {agent_id}: background work stopped to free memory; relaunching in {}s", RELAUNCH_DELAY.as_secs());
        self.stream(agent_id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
        let note = json!({ "type": "notification", "level": "warning", "message": format!("The machine ran low on memory, so this agent's background work was stopped. Relaunching it automatically in {}s.", RELAUNCH_DELAY.as_secs()) });
        self.append_item(agent_id, note);
        self.touch(agent_id);
        self.publish_agent(agent_id);
        self.persist_pending(agent_id);
    }

    fn wait_out_idle_limit(&mut self, agent_id: &str, resets_at: Option<u64>) {
        let turn_id = new_id();
        let provider = {
            let Some(a) = self.agents.get_mut(agent_id) else { return };
            a.status = "running";
            a.active_turn = Some((turn_id.clone(), now_iso()));
            a.turn_text = SUBAGENT_LIMIT_PROMPT.to_string();
            a.attempts = 0;
            a.produced = true;
            a.compacting = false;
            a.evict_after_compact = false;
            a.retry_at = None;
            a.limit_hit = None;
            a.limit_wait = false;
            a.limit_since = None;
            a.last_event = Instant::now();
            a.rec.provider.clone()
        };
        crate::log!("agent {agent_id}: limit hit outside a turn (background sub-agents)");
        self.stream(agent_id, &provider, json!({ "type": "turn_started", "provider": provider, "turnId": turn_id }));
        if self.schedule_limit_wait(agent_id, resets_at, true) {
            self.touch(agent_id);
            self.persist_pending(agent_id);
            return;
        }
        if let Some(a) = self.agents.get_mut(agent_id) {
            a.status = "idle";
            a.active_turn = None;
        }
        self.stream(agent_id, &provider, json!({ "type": "turn_canceled", "provider": provider, "turnId": turn_id, "reason": "usage limit" }));
        self.publish_agent(agent_id);
    }

    /// Keep the turn open while the failed attempt is torn down: free its CLI
    /// slot, deny its open permission requests and note why in the chat.
    fn park_turn(&mut self, agent_id: &str, note: Value) {
        let Some(a) = self.agents.get_mut(agent_id) else { return };
        // Dropping the reply senders makes providers deny outstanding requests.
        a.permissions.clear();
        let provider = a.rec.provider.clone();
        // A clean slate: a fresh CLI process resumes the session; Codex's turn is interrupted.
        self.running.remove(agent_id);
        self.cli_queue.retain(|(id, _)| id != agent_id);
        match &cli_row(&self.clis, cli_of(&provider)).handle {
            Some(handle) => handle.abandon(agent_id),
            None => self.claude.stop(agent_id),
        }
        self.append_item(agent_id, note);
        self.publish_agent(agent_id);
        self.pump();
    }

    /// Housekeeping: re-dispatch due retries and unstick silent turns.
    fn run_retries_and_watchdog(&mut self) {
        let now = Instant::now();
        let due: Vec<(String, String)> = self.agents.values().filter(|a| a.retry_at.map(|t| now >= t).unwrap_or(false)).map(|a| (a.rec.id.clone(), a.retry_text.clone())).collect();
        for (id, text) in due {
            if let Some(a) = self.agents.get_mut(&id) {
                a.retry_at = None;
                a.limit_wait = false;
                a.last_event = Instant::now();
            }
            self.dispatch(&id, text);
        }
        let limit = self.cfg.stall_timeout;
        if limit.is_zero() || self.cfg.retry_max == 0 {
            return;
        }
        let stalled: Vec<String> = self
            .agents
            .values()
            .filter(|a| a.status == "running" && a.retry_at.is_none() && self.running.contains(&a.rec.id) && a.permissions.is_empty() && a.last_event.elapsed() >= limit)
            // Waiting for a Claude slot (another chat's turn or background sub-agents) is not a stall.
            .filter(|a| !self.claude.is_waiting(&a.rec.id))
            // The child still writes, or sub-agents or a compaction keep it busy; the last two only for 3x the limit.
            .filter(|a| (a.last_event.elapsed() >= limit * 3 || (!a.compacting && !self.claude.working_in_background(&a.rec.id))) && self.claude.quiet_for(&a.rec.id).map_or(true, |q| q >= limit))
            // A long-running tool call is quiet by nature.
            .filter(|a| !a.timeline.as_ref().and_then(|t| t.last()).map(|r| r.item.get("type").and_then(|t| t.as_str()) == Some("tool_call") && r.item.get("status").and_then(|s| s.as_str()) == Some("running")).unwrap_or(false))
            .map(|a| a.rec.id.clone())
            .collect();
        for id in stalled {
            crate::warn!("agent {id}: no output for {}s; treating the turn as stuck", limit.as_secs());
            self.finish_turn(&id, Err(format!("no output for {} minutes", (limit.as_secs() / 60).max(1))));
        }
    }

    pub fn cancel(&mut self, agent_id: &str) {
        let Some(agent) = self.agents.get_mut(agent_id) else { return };
        agent.queue.clear();
        self.persist_pending(agent_id);
        let Some(agent) = self.agents.get_mut(agent_id) else { return };
        if agent.status != "running" {
            // Only background sub-agents left: Stop ends them and frees the slot.
            if agent.rec.provider == "claude" {
                if let Some(ready) = self.claude.stop_sub_agents(agent_id) {
                    agent.rec.finish_deferred = false;
                    self.append_item(agent_id, json!({ "type": "notification", "level": "info", "message": "Stopped the background work" }));
                    self.send_ready(ready);
                    self.publish_agent(agent_id);
                }
            }
            return;
        }
        if agent.retry_at.take().is_some() {
            // Canceling while a retry is pending: the turn is simply over.
            self.finish_turn(agent_id, Ok(Some("canceled".into())));
            return;
        }
        let cli = cli_of(&agent.rec.provider);
        if self.cli_queue.iter().any(|(id, _)| id == agent_id) {
            self.finish_turn(agent_id, Ok(Some("canceled before start".into())));
            return;
        }
        if cli_row(&self.clis, cli).handle.is_some() {
            (cli_row(&self.clis, cli).interrupt)(agent_id.to_string());
        } else if let Some(ready) = self.claude.stop_sub_agents(agent_id) {
            // An interrupt would end the turn but leave background sub-agents running.
            self.send_ready(ready);
            self.finish_turn(agent_id, Ok(Some("canceled".into())));
        } else if self.claude.interrupt(agent_id) {
            self.finish_turn(agent_id, Ok(Some("canceled before start".into())));
        }
    }

    /// The model Codex uses for agents that didn't pick one.
    fn codex_default_model(&self) -> Option<String> {
        let models = self.codex.cached_models()?;
        let list = models.as_array()?;
        list.iter().find(|m| m.get("isDefault").and_then(|v| v.as_bool()) == Some(true)).or(list.first()).and_then(|m| m.get("id")).and_then(|v| v.as_str()).map(String::from)
    }

    fn handle_event(&mut self, ev: ProviderEvent) {
        if let Some(id) = other_event_agent(&ev) {
            self.flush_chunk(id);
        }
        match ev {
            ProviderEvent::SessionStarted { agent_id, session_id } => {
                if let Some(a) = self.agents.get_mut(&agent_id) {
                    a.rec.session_id = Some(session_id.clone());
                    let provider = a.rec.provider.clone();
                    self.agents_dirty = true;
                    // Losing the session id on a hard kill would orphan the conversation.
                    self.save_agents_now();
                    self.stream(&agent_id, &provider, json!({ "type": "thread_started", "provider": provider, "sessionId": session_id }));
                }
            }
            ProviderEvent::TurnStarted { .. } => {}
            ProviderEvent::Timeline { agent_id, item } => {
                if let Some(a) = self.agents.get_mut(&agent_id).filter(|a| a.status == "running" && a.retry_at.is_none()) {
                    a.last_event = Instant::now();
                    if matches!(item.get("type").and_then(|t| t.as_str()), Some("assistant_message" | "reasoning" | "tool_call")) {
                        a.produced = true;
                    }
                    self.buffer_chunk(&agent_id, item);
                } else if item.get("type").and_then(|t| t.as_str()) == Some("tool_call") && self.agents.contains_key(&agent_id) {
                    // Background work (sub-agents, shells, workflows) keeps
                    // updating its card after the turn that launched it, and
                    // gets its final status even when no turn opens for it.
                    self.append_item(&agent_id, item);
                }
            }
            ProviderEvent::Permission { agent_id, request, reply } => {
                let request = crate::snapshot::clean(request);
                let Some(a) = self.agents.get_mut(&agent_id) else { return };
                a.permissions.push(Permission { request: request.clone(), reply: Some(reply) });
                a.rec.attention_reason = Some("permission".into());
                a.rec.attention_at = Some(now_iso());
                let provider = a.rec.provider.clone();
                self.broadcast(json!({ "type": "agent_permission_request", "payload": { "agentId": agent_id, "request": request } }));
                self.stream(&agent_id, &provider, json!({ "type": "permission_requested", "provider": provider, "request": request }));
                self.publish_agent(&agent_id);
                self.notify_attention(&agent_id, "permission");
            }
            ProviderEvent::Usage { agent_id, usage } => {
                if let Some(a) = self.agents.get_mut(&agent_id) {
                    let mut usage = usage;
                    // Claude doesn't report its window size; derive it from the model.
                    if a.rec.provider == "claude" && usage.get("contextWindowMaxTokens").map(|v| v.is_null()).unwrap_or(true) {
                        // From the model catalog; unknown or default model -> the configured window.
                        let model = a.rec.model.as_deref().unwrap_or("");
                        let window = crate::providers::claude_context_window(model).unwrap_or(if model.to_ascii_lowercase().contains("[1m]") { 1_000_000 } else { self.cfg.claude_context_window });
                        usage["contextWindowMaxTokens"] = json!(window);
                    }
                    // Show what the agent has spent overall, not just this session.
                    if let Some(total) = self.usage.agent_total(&agent_id).filter(|t| t.cost > 0.0) {
                        usage["totalCostUsd"] = json!(total.cost);
                    }
                    a.rec.last_usage = Some(usage);
                }
            }
            ProviderEvent::Spend { agent_id, sample } => {
                let Some(a) = self.agents.get(&agent_id) else { return };
                let provider = a.rec.provider.clone();
                let model = a.rec.model.clone().filter(|m| !m.is_empty()).or_else(|| (provider == "codex").then(|| self.codex_default_model()).flatten()).unwrap_or_else(|| provider.clone());
                self.usage.record(&agent_id, &provider, &model, sample);
                let total = self.usage.agent_total(&agent_id).unwrap_or_default();
                if let Some(Value::Object(u)) = self.agents.get_mut(&agent_id).and_then(|a| a.rec.last_usage.as_mut()) {
                    if total.cost > 0.0 {
                        u.insert("totalCostUsd".into(), json!(total.cost));
                    }
                }
            }
            ProviderEvent::TurnCompleted { agent_id } => self.finish_turn(&agent_id, Ok(None)),
            ProviderEvent::TurnCanceled { agent_id, reason } => self.finish_turn(&agent_id, Ok(Some(reason))),
            ProviderEvent::BackgroundTurn { agent_id } => self.open_background_turn(&agent_id),
            ProviderEvent::LimitHit { agent_id, resets_at } => {
                let Some(a) = self.agents.get_mut(&agent_id) else { return };
                if a.status == "running" {
                    if a.retry_at.is_none() {
                        a.limit_hit = Some(resets_at);
                    }
                } else if a.rec.provider == "claude" && a.rec.archived_at.is_none() && self.cfg.resume_after_limit {
                    // Only the Claude CLI runs turns of its own; late Codex events are from canceled turns.
                    self.wait_out_idle_limit(&agent_id, resets_at);
                }
            }
            ProviderEvent::TurnFailed { agent_id, error } => self.finish_turn(&agent_id, Err(error)),
            ProviderEvent::ProcessExited { agent_id, generation } => {
                let (current, ready) = self.claude.process_exited(&agent_id, generation);
                let queued = self.claude.is_waiting(&agent_id) || self.cli_queue.iter().any(|(id, _)| id == &agent_id);
                let failed = current && self.agents.get(&agent_id).map(|a| a.status == "running").unwrap_or(false) && !queued;
                // Start the prompts that were waiting on this slot before
                // finish_turn drains the pool again, so they keep their order.
                self.send_ready(ready);
                if failed {
                    self.finish_turn(&agent_id, Err("claude exited unexpectedly".into()));
                } else if current && self.agents.get(&agent_id).is_some_and(|a| a.status != "running") {
                    self.send_deferred_finish(&agent_id);
                }
            }
            ProviderEvent::CliStopped { .. } => self.pump(),
        }
    }

    /// Record a `client_heartbeat` (focus, visibility, last activity).
    pub fn client_heartbeat(&mut self, msg: &Value, out: &Out) {
        self.clients.retain(|c| !c.out.is_closed());
        // Age of the client's last activity, from its own timestamp; never in the future.
        let age = msg
            .get("lastActivityAt")
            .and_then(|v| v.as_str())
            .and_then(|t| humantime::parse_rfc3339_weak(t).ok())
            .and_then(|t| std::time::SystemTime::now().duration_since(t).ok())
            .unwrap_or_default();
        let presence = Presence {
            out: out.clone(),
            focused_agent: msg.get("focusedAgentId").and_then(|v| v.as_str()).map(String::from),
            app_visible: msg.get("appVisible").and_then(|v| v.as_bool()).unwrap_or(false),
            active_at: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
        };
        match self.clients.iter_mut().find(|c| c.out.same_channel(out)) {
            Some(c) => *c = presence,
            None => self.clients.push(presence),
        }
    }

    /// Tell the user an agent needs them, like upstream: nothing if a present
    /// client is looking at that agent; an in-app notice to the most recently
    /// active present client; otherwise a phone push (not for errors).
    pub fn notify_attention(&mut self, agent_id: &str, reason: &'static str) {
        self.clients.retain(|c| !c.out.is_closed());
        // A backgrounded app (phone locked) is not present: it should get a push.
        let present: Vec<&Presence> = self.clients.iter().filter(|c| c.app_visible && c.active_at.elapsed() <= crate::push::PRESENCE_WINDOW).collect();
        if present.iter().any(|c| c.app_visible && c.focused_agent.as_deref() == Some(agent_id)) {
            return;
        }
        let recipient = present.iter().max_by_key(|c| c.active_at).map(|c| c.out.clone());
        // The workspace the app groups this agent under (same id as in its snapshot).
        let Some(workspace) = self.agents.get(agent_id).map(|a| a.rec.workspace_id.clone().unwrap_or_else(|| crate::snapshot::workspace_id(&a.rec.cwd))) else { return };
        let detail = match reason {
            "finished" => self.last_assistant_message(agent_id),
            "permission" => self.agents.get(agent_id).and_then(|a| a.permissions.last()).map(|p| {
                let title = p.request.get("title").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
                let desc = p.request.get("description").and_then(|t| t.as_str()).unwrap_or("").trim().to_string();
                match (title.is_empty(), desc.is_empty() || desc == title) {
                    (false, false) => format!("{title} - {desc}"),
                    (false, true) => title,
                    (true, false) => desc,
                    (true, true) => p.request.get("name").and_then(|n| n.as_str()).unwrap_or("tool").to_string(),
                }
            }),
            _ => None,
        };
        let payload = crate::push::attention_payload(reason, &self.server_id, &workspace, agent_id, detail.as_deref());
        match recipient {
            Some(out) => reply(&out, json!({ "type": "agent_attention_required", "payload": { "agentId": agent_id, "reason": reason, "timestamp": now_iso(), "shouldNotify": true, "notification": payload } })),
            None if reason != "error" => {
                let tokens = self.push_tokens.active();
                if tokens.is_empty() {
                    return;
                }
                crate::log!("push notification ({reason}) for agent {agent_id} to {} device(s)", tokens.len());
                let cmds = self.cmds_tx.clone();
                tokio::spawn(async move {
                    let dead = crate::push::send(tokens, payload).await;
                    if !dead.is_empty() {
                        let _ = cmds.send(Cmd::RevokePushTokens(dead));
                    }
                });
            }
            None => {}
        }
    }

    /// Errors are shown on the app's card, which stays open to try again.
    pub fn respond_permission(&mut self, agent_id: &str, request_id: &str, response: Value) -> Result<(), &'static str> {
        let Some(a) = self.agents.get_mut(agent_id) else { return Err("agent not found") };
        let Some(pos) = a.permissions.iter().position(|p| p.request.get("id").and_then(|i| i.as_str()) == Some(request_id)) else {
            return Err("This request is no longer pending (the turn ended or was restarted)");
        };
        let req = &a.permissions[pos].request;
        let allow = response.get("behavior").and_then(|b| b.as_str()) == Some("allow");
        if allow && req.get("kind").and_then(|k| k.as_str()) == Some("question") {
            let original = req.get("input").cloned().unwrap_or(Value::Null);
            if crate::providers::claude_stream::question_answer(response.get("updatedInput"), &original).is_none() {
                return Err("Answer at least one question");
            }
        }
        let mut perm = a.permissions.remove(pos);
        if let Some(tx) = perm.reply.take() {
            let _ = tx.send(response.clone());
        }
        if a.permissions.is_empty() && a.rec.attention_reason.as_deref() == Some("permission") {
            a.rec.attention_reason = None;
        }
        let provider = a.rec.provider.clone();
        self.broadcast(json!({ "type": "agent_permission_resolved", "payload": { "agentId": agent_id, "requestId": request_id, "resolution": response } }));
        self.stream(agent_id, &provider, json!({ "type": "permission_resolved", "provider": provider, "requestId": request_id, "resolution": response }));
        self.publish_agent(agent_id);
        Ok(())
    }

    /// Move an idle agent to the other provider: stop its old process or
    /// thread, drop the session, and mark the next turn to carry the earlier
    /// conversation. Mode and thinking carry over to their nearest equivalents.
    pub fn switch_provider(&mut self, agent_id: &str, provider: &str, model: Option<String>) -> Result<(), &'static str> {
        let models = (cli_row(&self.clis, cli_of(provider)).models)();
        if self.claude.holding(agent_id) {
            return Err("background work is still running: wait for it to finish before switching provider");
        }
        let agent = self.agents.get_mut(agent_id).ok_or("agent not found")?;
        if agent.status == "running" {
            return Err("the agent is running: wait for it to finish before switching provider");
        }
        let rec = &mut agent.rec;
        rec.provider = provider.to_string();
        rec.model = model;
        rec.session_id = None;
        rec.handoff_pending = true;
        // Keep the user's choices: carry mode and effort over to the nearest
        // equivalent on the new provider.
        rec.mode_id = rec.mode_id.take().map(|m| equivalent_mode(&m, provider).to_string());
        let mapped = rec.thinking_option_id.take().map(|t| match (t.as_str(), provider) {
            ("max", "codex") => "xhigh".to_string(),
            ("minimal", "claude") => "low".to_string(),
            _ => t,
        });
        // Drop a level the new model doesn't list, so the first turn isn't refused.
        let listed = models.as_ref().and_then(|ms| ms.as_array()?.iter().find(|m| rec.model.as_deref().map_or(m["isDefault"] == true, |id| m["id"] == id)).map(|m| m["thinkingOptions"].clone()));
        rec.thinking_option_id = mapped.filter(|t| listed.as_ref().map_or(true, |opts| opts.as_array().is_some_and(|o| o.iter().any(|x| x["id"] == t.as_str()))));
        self.claude.stop(agent_id);
        for handle in self.clis.iter().filter_map(|c| c.handle.as_ref()) {
            handle.abandon(agent_id);
        }
        self.append_item(agent_id, json!({ "type": "notification", "level": "info", "message": format!("Switched to {}", cli_label(cli_of(provider))) }));
        self.save_agents_now();
        Ok(())
    }

    /// Release every runtime resource held for an agent (process slot, thread route).
    pub fn release_runtime(&mut self, agent_id: &str) {
        if let Some(a) = self.agents.get_mut(agent_id) {
            a.queue.clear();
            a.permissions.clear();
            a.status = "idle";
            a.active_turn = None;
            a.compacting = false;
            a.evict_after_compact = false;
            a.retry_at = None;
        }
        self.persist_pending(agent_id);
        self.claude.stop(agent_id);
        self.cli_queue.retain(|(id, _)| id != agent_id);
        // Interrupt the turn in the shared app-server too, so the freed slot
        // doesn't overlap with an orphaned turn.
        for handle in self.clis.iter().filter_map(|c| c.handle.as_ref()) {
            handle.abandon(agent_id);
        }
        if self.running.remove(agent_id) {
            self.pump();
        }
    }
}

impl Agent {
    pub fn new(rec: AgentRecord) -> Agent {
        Agent { rec, status: "idle", active_turn: None, queue: VecDeque::new(), permissions: Vec::new(), timeline: None, dirty_rows: BTreeSet::new(), last_touch: Instant::now(), compacting: false, evict_after_compact: false, turn_text: String::new(), attempts: 0, produced: false, answers_during_background: false, last_event: Instant::now(), retry_at: None, retry_text: String::new(), limit_hit: None, limit_wait: false, limit_since: None }
    }

    pub fn ensure_timeline(&mut self, store: &Store) {
        if self.timeline.is_none() {
            self.install_timeline(store.load_timeline(&self.rec.id));
        }
        self.last_touch = Instant::now();
    }

    fn install_timeline(&mut self, rows: Vec<Row>) {
        if self.timeline.is_some() {
            return;
        }
        if let Some(last) = rows.last() {
            self.rec.next_seq = self.rec.next_seq.max(last.seq_end + 1);
        }
        self.timeline = Some(rows);
    }

    pub fn flush(&mut self, store: &Store) {
        if self.dirty_rows.is_empty() {
            return;
        }
        let Some(rows) = &self.timeline else { return };
        let dirty = std::mem::take(&mut self.dirty_rows);
        let out: Vec<&Row> = rows.iter().filter(|r| dirty.contains(&r.seq_start)).collect();
        store.append_rows(&self.rec.id, &out);
    }
}

/// Sent when an interrupted turn is retried after it had already produced output.
/// How long background work stopped to free memory waits before it is relaunched.
const RELAUNCH_DELAY: Duration = Duration::from_secs(60);
const BACKGROUND_LOST_PROMPT: &str = "Your background sub-agents, shell commands or workflows were stopped before they reported back: the machine ran low on memory and their process was shut down, so their results are lost. This is temporary, not a failure of the work. Launch the ones still needed again (fewer at once if memory is tight; if a launch is refused, retry later as its reason says), then continue the task to the end.";
const CONTINUE_PROMPT: &str = "Your previous response was interrupted unexpectedly. Continue from where you left off and finish the task.";

/// Sent when the daemon restarted in the middle of a turn that had already produced output.
const RESUME_PROMPT: &str = "The server was restarted while you were working, which interrupted your previous response. Continue from where you left off and finish the task.";

/// After a usage limit resets, wait a little longer before continuing, so the
/// first request doesn't race the reset.
const LIMIT_GRACE: Duration = Duration::from_secs(60);
/// Give up waiting for a usage limit after this long (weekly limits included).
const LIMIT_MAX_WAIT: Duration = Duration::from_secs(8 * 24 * 3600);
/// First check-back after a limit with no reset time (rate limits clear in minutes).
const LIMIT_FIRST_POLL: Duration = Duration::from_secs(60);

/// Sent when the usage limit has reset and a turn it stopped carries on.
const LIMIT_PROMPT: &str = "The usage or rate limit that stopped you has reset. Continue from where you left off and finish the task.";
/// Sent when the turn the CLI ran on background sub-agents' reports has to be retried.
const SUBAGENT_REPORT_PROMPT: &str = "Your background sub-agents, shell commands or workflows reported back while you were idle. Check their results and continue the task with them. If one failed, say so and re-launch it if the work is still needed.";
/// Sent when the limit that stopped sub-agents (yours or background ones) has reset.
const SUBAGENT_LIMIT_PROMPT: &str = "Some of your sub-agents stopped early because of the usage or rate limit, which has now reset. Check what they left unfinished and finish it, re-launching them if needed. If nothing is left to do, say so briefly.";

/// Transient failures are retried; auth, quota and setup problems won't fix
/// themselves, so those surface immediately.
fn retryable_error(error: &str) -> bool {
    const PERMANENT: [&str; 14] = [
        "not logged in", "log in", "login", "authentication", "unauthorized", "invalid api key", "credit balance", "usage limit", "quota", "failed to start", "no such file", "not found", "pick another model", "paseo_opencode_port",
    ];
    let e = error.to_ascii_lowercase();
    !PERMANENT.iter().any(|p| e.contains(p))
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// "2026-10-12 03:01 UTC"
fn reset_text(unix: u64) -> String {
    let at = std::time::UNIX_EPOCH + Duration::from_secs(unix);
    let iso = humantime::format_rfc3339_seconds(at).to_string();
    format!("{} UTC", iso.get(..16).unwrap_or(&iso).replace('T', " "))
}

/// "2h 14m", "3d 4h", "45m"
fn wait_text(d: Duration) -> String {
    let m = (d.as_secs() + 59) / 60;
    match (m / 1440, m % 1440 / 60, m % 60) {
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_thresholds() {
        let (pct, cap) = (40u64, 120_000u64);
        assert!(!context_reached(50_000, Some(200_000), pct, cap));
        assert!(context_reached(80_000, Some(200_000), pct, cap), "percent of the window");
        assert!(context_reached(120_000, Some(1_000_000), pct, cap), "token cap");
        assert!(!context_reached(70_000, Some(1_000_000), pct, 0), "0 = no cap");
        // Half the thresholds, as before an eviction.
        assert!(context_reached(50_000, Some(200_000), pct.div_ceil(2), cap.div_ceil(2)));
        assert!(context_reached(60_000, None, pct.div_ceil(2), cap.div_ceil(2)));
        assert!(!context_reached(30_000, Some(200_000), pct.div_ceil(2), cap.div_ceil(2)));
    }

    #[test]
    fn context_thresholds_edge_cases() {
        assert!(context_reached(80_000, Some(200_000), 40, 0), "exactly the percent");
        assert!(!context_reached(79_999, Some(200_000), 40, 0), "one token under");
        assert!(context_reached(120_000, None, 40, 120_000), "exactly the cap, window unknown");
        assert!(!context_reached(119_999, None, 40, 120_000));
        assert!(!context_reached(1_000_000, None, 40, 0), "no window and no cap never fills");
        // Halving rounds up, so an odd threshold is never lowered below half; 0 stays "no cap".
        assert_eq!(41u64.div_ceil(2), 21);
        assert_eq!(1u64.div_ceil(2), 1);
        assert_eq!(0u64.div_ceil(2), 0);
        assert!(!context_reached(41_000, Some(200_000), 41u64.div_ceil(2), 0));
        assert!(context_reached(42_000, Some(200_000), 41u64.div_ceil(2), 0));
    }

    #[test]
    fn compact_commands() {
        assert_eq!(COMPACT_COMMAND, "/compact", "Codex matches this by equality");
        assert!(CLAUDE_COMPACT_COMMAND.starts_with("/compact "));
        assert_ne!(CLAUDE_COMPACT_COMMAND, COMPACT_COMMAND);
        assert!(!CLAUDE_COMPACT_COMMAND.contains('\n'), "one line, one prompt");
    }

    #[test]
    fn limit_wait_is_described_plainly() {
        assert_eq!(reset_text(1_760_000_000), "2025-10-09 08:53 UTC");
        assert_eq!(wait_text(Duration::from_secs(59)), "1m");
        assert_eq!(wait_text(Duration::from_secs(45 * 60)), "45m");
        assert_eq!(wait_text(Duration::from_secs(2 * 3600 + 14 * 60)), "2h 14m");
        assert_eq!(wait_text(Duration::from_secs(3 * 86400 + 4 * 3600)), "3d 4h");
    }

    fn row(kind: &str, text: &str) -> Row {
        Row { seq_start: 0, seq_end: 0, ranges: vec![], collapsed: vec![], item: json!({ "type": kind, "text": text }), turn_id: None, timestamp: String::new() }
    }

    #[test]
    fn modes_map_to_the_nearest_equivalent() {
        for (from, to, want) in [
            ("bypassPermissions", "codex", "full-access"), ("full-access", "claude", "bypassPermissions"),
            ("plan", "codex", "read-only"), ("read-only", "claude", "plan"),
            ("acceptEdits", "codex", "auto"), ("auto", "claude", "acceptEdits"),
            ("default", "codex", "auto"), ("default", "claude", "default"),
        ] {
            assert_eq!(equivalent_mode(from, to), want, "{from} on {to}");
        }
    }

    #[test]
    fn handoff_keeps_the_newest_text_in_order_and_skips_other_items() {
        let rows = [row("user_message", "old question"), row("assistant_message", &"x".repeat(HANDOFF_BYTES)), row("user_message", "q"), row("tool_call", "ls"), row("assistant_message", "a")];
        let block = handoff_block(&rows);
        assert!(block.contains("User: q\n\nAssistant: a"), "{block}");
        assert!(!block.contains("old question") && !block.contains("xxx"), "{block}");
        assert_eq!(handoff_block(&[row("tool_call", "ls")]), "");
    }

    #[test]
    fn handoff_with_multibyte_text_stays_whole_and_within_the_limit() {
        let rows: Vec<Row> = (0..50).map(|i| row("assistant_message", &format!("{i:03}{}", "é".repeat(999)))).collect();
        let block = handoff_block(&rows);
        assert_eq!(block.matches("Assistant: ").count(), 20, "{}", block.len());
        assert!(block.contains(&format!("Assistant: 030{}", "é".repeat(999))) && block.contains("Assistant: 049"), "newest items kept whole");
        assert!(!block.contains("Assistant: 029"));
        assert!(block.len() < HANDOFF_BYTES + 400, "{}", block.len());
    }

    #[test]
    fn handoff_keeps_the_tail_of_a_newest_item_over_the_limit() {
        let long = format!("{}{}end", "é".repeat(HANDOFF_BYTES), "z".repeat(10));
        let block = handoff_block(&[row("user_message", "older"), row("assistant_message", &long)]);
        assert!(block.contains("Assistant: ") && block.contains("zzzzzzzzzzend\n\n[End") && !block.contains("older"), "{}", block.len());
        assert!(block.len() < HANDOFF_BYTES + 400, "{}", block.len());
    }

    #[test]
    fn handoff_skips_blank_text_and_trims_the_rest() {
        let rows = [row("user_message", "  hello \n"), row("assistant_message", "   "), row("assistant_message", "hi")];
        let block = handoff_block(&rows);
        assert!(block.contains("User: hello\n\nAssistant: hi\n\n[End"), "{block}");
        assert_eq!(handoff_block(&[row("user_message", " ")]), "");
        assert_eq!(handoff_block(&[]), "");
    }

    #[test]
    fn transient_errors_are_retryable() {
        assert!(retryable_error("claude exited unexpectedly"));
        assert!(retryable_error("codex app-server exited"));
        assert!(retryable_error("API Error: 529 overloaded"));
        assert!(retryable_error("no output for 10 minutes"));
    }

    #[test]
    fn permanent_errors_are_not_retried() {
        assert!(!retryable_error("Not logged in · Please run /login"));
        assert!(!retryable_error("Invalid API key"));
        assert!(!retryable_error("Credit balance is too low"));
        assert!(!retryable_error("failed to start claude: No such file or directory"));
    }

    #[test]
    fn cli_selection() {
        assert_eq!(cli_of("codex"), "codex");
        assert_eq!(cli_of("claude"), "claude");
        assert_eq!(cli_label("codex"), "Codex");
    }

    #[test]
    fn opencode_modes_map_to_their_equivalents() {
        for (from, to, want) in [
            ("full-access", "opencode", "bypassPermissions"), ("read-only", "opencode", "plan"),
            ("bypassPermissions", "opencode", "bypassPermissions"), ("plan", "opencode", "plan"),
            ("build", "opencode", "build"), ("default", "opencode", "build"),
            ("acceptEdits", "opencode", "build"), ("auto", "opencode", "build"),
            ("build", "claude", "default"), ("build", "codex", "auto"),
            ("bypassPermissions", "codex", "full-access"), ("plan", "claude", "plan"),
        ] {
            assert_eq!(equivalent_mode(from, to), want, "{from} on {to}");
        }
    }

    #[test]
    fn antigravity_modes_map_to_their_equivalents() {
        for (from, to, want) in [
            ("full-access", "antigravity", "bypassPermissions"), ("read-only", "antigravity", "plan"), ("auto", "antigravity", "default"),
            ("bypassPermissions", "antigravity", "bypassPermissions"), ("acceptEdits", "antigravity", "acceptEdits"),
            ("plan", "antigravity", "plan"), ("default", "antigravity", "default"),
            ("build", "antigravity", "default"), ("nonsense", "antigravity", "default"),
            ("bypassPermissions", "claude", "bypassPermissions"), ("plan", "codex", "read-only"),
        ] {
            assert_eq!(equivalent_mode(from, to), want, "{from} on {to}");
        }
    }

    #[test]
    fn the_antigravity_row() {
        let rows = cli_rows_for_tests();
        assert_eq!((cli_of("antigravity"), cli_label("antigravity")), ("antigravity", "Antigravity"));
        for no in ["gemini", "agy", "Antigravity", "antigravity "] {
            assert_eq!(cli_of(no), "claude", "{no:?}");
        }
        let agy = cli_row(&rows, "antigravity");
        for (active, want) in [(None, false), (Some("antigravity"), true), (Some("claude"), false), (Some("codex"), false), (Some("opencode"), false)] {
            assert_eq!((agy.list_may_start)(active), want, "active {active:?}");
        }
        assert!(!(cli_row(&rows, "codex").list_may_start)(Some("antigravity")), "codex does not list while antigravity is active");
        assert!((cli_row(&rows, "codex").list_may_start)(None) && (cli_row(&rows, "codex").list_may_start)(Some("codex")));
    }

    #[test]
    fn a_stopped_antigravity_cli_wakes_the_queue_without_naming_an_agent() {
        assert_eq!(other_event_agent(&ProviderEvent::CliStopped { cli: "antigravity" }), None);
    }

    #[test]
    fn cli_of_and_cli_label_are_four_way() {
        assert_eq!((cli_of("claude"), cli_of("codex"), cli_of("opencode")), ("claude", "codex", "opencode"));
        assert_eq!(cli_of("anything-else"), "claude");
        assert_eq!((cli_of("antigravity"), cli_label("opencode")), ("antigravity", "OpenCode"));
        assert_eq!((cli_label("codex"), cli_label("claude")), ("Codex", "Claude Code"));
    }

    #[test]
    fn may_start_table() {
        let rows = cli_rows_for_tests();
        for (active, cli, want) in [
            (None, "codex", true), (Some("codex"), "codex", true), (Some("claude"), "codex", false), (Some("opencode"), "codex", false),
            (None, "opencode", false), (Some("opencode"), "opencode", true), (Some("claude"), "opencode", false), (Some("codex"), "opencode", false),
        ] {
            assert_eq!((cli_row(&rows, cli).list_may_start)(active), want, "active {active:?}, listing {cli}");
        }
    }

    #[test]
    fn retryable_error_keeps_permanent_opencode_failures_out_of_the_retry_loop() {
        assert!(!retryable_error("No OpenCode provider is connected. Run opencode auth login"));
        assert!(!retryable_error("Model fakeprov/nope is not in the list. Pick another model from the list"));
        assert!(!retryable_error("PASEO_OPENCODE_PORT 8123 is already in use"));
        assert!(!retryable_error("OpenCode session ses_1 was not found"));
        assert!(retryable_error("OpenCode server exited: fatal"));
        assert!(retryable_error("lost the connection to the OpenCode server"));
        assert!(retryable_error("read: ENOTCONN: socket is not connected"), "`not connected` must not become permanent");
        assert!(!retryable_error("Not logged in") && retryable_error("connection reset by peer"));
    }

    #[test]
    fn a_stopped_opencode_cli_wakes_the_queue_without_naming_an_agent() {
        assert_eq!(other_event_agent(&ProviderEvent::CliStopped { cli: "opencode" }), None);
    }

    fn old_cli_of(provider: &str) -> &'static str {
        match provider {
            "codex" => "codex",
            "opencode" => "opencode",
            _ => "claude",
        }
    }

    fn old_cli_label(cli: &str) -> &'static str {
        match cli {
            "codex" => "Codex",
            "opencode" => "OpenCode",
            _ => "Claude Code",
        }
    }

    fn old_may_start(active: Option<&str>, cli: &str) -> bool {
        match cli {
            "opencode" => active == Some("opencode"),
            _ => !matches!(active, Some("claude") | Some("opencode")),
        }
    }

    fn old_must_wait_for_opencode(next_cli: &str, opencode_stopping: bool) -> bool {
        next_cli != "opencode" && opencode_stopping
    }

    struct Stub {
        running: std::sync::atomic::AtomicBool,
        stopping: std::sync::atomic::AtomicBool,
    }

    impl Stub {
        fn new() -> Arc<Stub> {
            Arc::new(Stub { running: false.into(), stopping: false.into() })
        }
    }

    impl CliHandle for Stub {
        fn set_allowed(&self, _: bool) {}
        fn shutdown(&self) {
            use std::sync::atomic::Ordering::SeqCst;
            if self.running.swap(false, SeqCst) {
                self.stopping.store(true, SeqCst);
            }
        }
        fn reap(&self) {}
        fn is_running(&self) -> bool {
            self.running.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn is_stopping(&self) -> bool {
            self.stopping.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn abandon(&self, _: &str) {}
        fn rss_mb(&self) -> u64 {
            0
        }
    }

    impl Cli {
        fn stub(name: &'static str, handle: Arc<dyn CliHandle>) -> Cli {
            Cli::new(name, Some(handle))
        }
    }

    fn cli_rows_for_tests() -> Vec<Cli> {
        vec![Cli::new("claude", None), Cli::stub("codex", Stub::new()), Cli::stub("opencode", Stub::new()), Cli::stub("antigravity", Stub::new())]
    }

    #[test]
    fn table_equals_the_old_chains_for_claude_codex_and_opencode() {
        let rows = cli_rows_for_tests();
        for provider in ["claude", "codex", "opencode", "gemini", "", "agy", "Codex", "claude-code"] {
            assert_eq!(cli_of(provider), old_cli_of(provider), "cli_of({provider:?})");
        }
        for cli in ["claude", "codex", "opencode"] {
            assert_eq!(cli_label(cli), old_cli_label(cli), "label {cli}");
            for active in [None, Some("claude"), Some("codex"), Some("opencode")] {
                assert_eq!((cli_row(&rows, cli).list_may_start)(active), old_may_start(active, cli), "list_may_start active {active:?} listing {cli}");
                for stopping in [false, true] {
                    let stub = Stub::new();
                    stub.running.store(stopping, std::sync::atomic::Ordering::SeqCst);
                    if stopping {
                        stub.shutdown();
                    }
                    let table: Vec<Cli> = rows.iter().map(|r| if r.name == "opencode" { Cli::stub("opencode", stub.clone()) } else { Cli::stub(r.name, Stub::new()) }).collect();
                    assert_eq!(must_wait_for_stopping(cli, &table), old_must_wait_for_opencode(cli, stopping), "next {cli}, opencode stopping {stopping}");
                }
            }
        }
    }

    #[test]
    fn rows_keep_their_fixed_order_and_flags() {
        let rows = cli_rows_for_tests();
        let names: Vec<&str> = rows.iter().map(|r| r.name).collect();
        assert_eq!(names, ["claude", "codex", "opencode", "antigravity"], "Claude first, unique names");
        assert!(cli_row(&rows, "opencode").plain && cli_row(&rows, "antigravity").plain && !cli_row(&rows, "codex").plain && !cli_row(&rows, "claude").plain);
        assert!(cli_row(&rows, "claude").handle.is_none() && cli_row(&rows, "codex").handle.is_some());
    }

    #[test]
    fn a_turn_for_another_cli_waits_while_any_row_is_stopping() {
        let (codex, opencode) = (Stub::new(), Stub::new());
        let rows = vec![Cli::stub("claude", Stub::new()), Cli::stub("codex", codex.clone()), Cli::stub("opencode", opencode.clone())];
        for next in ["claude", "codex", "opencode"] {
            assert!(!must_wait_for_stopping(next, &rows), "nothing is stopping: {next}");
        }
        codex.running.store(true, std::sync::atomic::Ordering::SeqCst);
        codex.shutdown();
        for next in ["claude", "opencode"] {
            assert!(must_wait_for_stopping(next, &rows), "{next} must not start while codex dies");
        }
        assert!(!must_wait_for_stopping("codex", &rows), "only rows other than the next one count");
        opencode.running.store(true, std::sync::atomic::Ordering::SeqCst);
        opencode.shutdown();
        assert!(must_wait_for_stopping("codex", &rows), "now opencode is stopping");
    }

    #[test]
    fn a_turn_waits_for_a_dying_group_of_another_cli_and_of_its_own() {
        let (codex, antigravity) = (Stub::new(), Stub::new());
        let rows = vec![Cli::stub("claude", Stub::new()), Cli::stub("codex", codex.clone()), Cli::stub("antigravity", antigravity.clone())];
        for cli in ["claude", "codex", "antigravity"] {
            assert!(!waits_for_stop(cli, &rows), "nothing is stopping: {cli}");
        }
        antigravity.running.store(true, std::sync::atomic::Ordering::SeqCst);
        antigravity.shutdown();
        assert!(waits_for_stop("antigravity", &rows), "its own row is stopping: a start would be refused");
        assert!(!must_wait_for_stopping("antigravity", &rows), "the other-row term alone does not see it");
        assert!(waits_for_stop("claude", &rows) && waits_for_stop("codex", &rows), "another row's start waits too");
        antigravity.stopping.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!waits_for_stop("antigravity", &rows));
    }

    #[test]
    fn a_stopping_codex_holds_back_opencode_until_cli_stopped() {
        let codex = Stub::new();
        let rows = vec![Cli::stub("claude", Stub::new()), Cli::stub("codex", codex.clone()), Cli::stub("opencode", Stub::new())];
        codex.running.store(true, std::sync::atomic::Ordering::SeqCst);
        codex.shutdown();
        assert!(must_wait_for_stopping("opencode", &rows) && must_wait_for_stopping("claude", &rows));
        assert_eq!(other_event_agent(&ProviderEvent::CliStopped { cli: "codex" }), None, "CliStopped wakes the queue without naming an agent");
        codex.stopping.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!must_wait_for_stopping("opencode", &rows));
    }

    #[test]
    fn after_a_switch_that_starts_a_kill_the_same_pass_starts_nothing() {
        // The pump checks, runs switch_cli (which shuts the old CLI down), then checks again (B-1).
        let opencode = Stub::new();
        let rows = vec![Cli::stub("claude", Stub::new()), Cli::stub("codex", Stub::new()), Cli::stub("opencode", opencode.clone())];
        opencode.running.store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(!must_wait_for_stopping("claude", &rows), "first check: nothing is stopping yet");
        cli_row(&rows, "opencode").handle.as_ref().unwrap().shutdown();
        assert!(must_wait_for_stopping("claude", &rows), "second check, same pass: the kill just started, the head stays queued");
        opencode.stopping.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(!must_wait_for_stopping("claude", &rows), "CliStopped cleared it: the next pump starts the turn");
    }

    #[test]
    fn at_most_one_cli_runs_and_a_stopping_one_blocks_the_rest_for_any_sequence() {
        let mut s = 0x4242u64;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..300 {
            let stubs: Vec<Arc<Stub>> = (0..4).map(|_| Stub::new()).collect();
            let names = ["claude", "codex", "opencode", "antigravity"];
            let rows: Vec<Cli> = names.iter().zip(&stubs).map(|(n, h)| Cli::stub(*n, h.clone())).collect();
            let mut active: Option<usize> = None;
            for _ in 0..30 {
                let want = (next() % 4) as usize;
                let waits = must_wait_for_stopping(names[want], &rows);
                assert_eq!(waits, stubs.iter().enumerate().any(|(i, s)| i != want && s.is_stopping()));
                if waits {
                    if let Some(i) = (0..4).find(|i| stubs[*i].is_stopping()) {
                        stubs[i].stopping.store(false, std::sync::atomic::Ordering::SeqCst);
                    }
                    continue;
                }
                if let Some(a) = active.filter(|a| *a != want) {
                    stubs[a].shutdown();
                    active = None;
                    continue;
                }
                stubs[want].running.store(true, std::sync::atomic::Ordering::SeqCst);
                active = Some(want);
                assert!(stubs.iter().filter(|s| s.is_running()).count() <= 1, "invariant 1");
            }
        }
    }
}

/// The next run of queued messages to send as one turn. Slash commands
/// (`/compact`, `/init`, ...) only work as a whole message, so a command is
/// always a turn of its own and ends a batch.
fn take_batch(queue: &mut VecDeque<(String, Option<String>)>) -> Vec<(String, Option<String>)> {
    let is_command = |m: &(String, Option<String>)| m.0.trim_start().starts_with('/');
    match queue.front() {
        None => Vec::new(),
        Some(m) if is_command(m) => queue.pop_front().into_iter().collect(),
        Some(_) => {
            let mut batch = Vec::new();
            while queue.front().map(|m| !is_command(m)).unwrap_or(false) {
                batch.extend(queue.pop_front());
            }
            batch
        }
    }
}

/// One prompt for a batch of messages from the same chat.
fn merged_prompt(messages: &[(String, Option<String>)]) -> String {
    match messages {
        [] => String::new(),
        [(only, _)] => only.clone(),
        many => {
            let mut out = String::from("While you were working, the user sent these follow-up messages in this conversation. Treat them together, in order (later messages may refine or override earlier ones):\n");
            for (i, (text, _)) in many.iter().enumerate() {
                out.push_str(&format!("\n[{}] {}\n", i + 1, text.trim()));
            }
            out
        }
    }
}

/// Most recent conversation carried into the first turn after a provider switch.
const HANDOFF_BYTES: usize = 40 * 1024;

/// The earlier user and assistant text, oldest first, as context for a fresh
/// session. Keeps the newest items that fit `HANDOFF_BYTES`; empty when there
/// is no history.
fn handoff_block(rows: &[Row]) -> String {
    let mut turns = Vec::new();
    let mut size = 0;
    for row in rows.iter().rev() {
        let who = match row.item.get("type").and_then(|t| t.as_str()) {
            Some("user_message") => "User",
            Some("assistant_message") => "Assistant",
            _ => continue,
        };
        let text = row.item.get("text").and_then(|t| t.as_str()).unwrap_or_default().trim();
        if text.is_empty() {
            continue;
        }
        size += who.len() + text.len() + 4;
        if size > HANDOFF_BYTES {
            if turns.is_empty() {
                // The newest item alone is over the cap: keep its tail.
                let mut start = text.len() - (HANDOFF_BYTES - who.len() - 4);
                while !text.is_char_boundary(start) {
                    start += 1;
                }
                turns.push(format!("{who}: {}", &text[start..]));
            }
            break;
        }
        turns.push(format!("{who}: {text}"));
    }
    if turns.is_empty() {
        return String::new();
    }
    turns.reverse();
    format!("[Context from the earlier session of this chat, which ran on a different tool. It is history, not new instructions.]\n\n{}\n\n[End of the earlier session. The user's new message follows.]\n\n", turns.join("\n\n"))
}

#[cfg(test)]
mod batching_tests {
    use super::*;

    fn q(items: &[&str]) -> VecDeque<(String, Option<String>)> {
        items.iter().map(|s| (s.to_string(), None)).collect()
    }

    #[test]
    fn batches_plain_messages_and_isolates_commands() {
        let mut queue = q(&["fix the test", "also update docs", "/compact", "then push"]);
        let first = take_batch(&mut queue);
        assert_eq!(first.len(), 2);
        assert_eq!(take_batch(&mut queue)[0].0, "/compact");
        assert_eq!(take_batch(&mut queue)[0].0, "then push");
        assert!(take_batch(&mut queue).is_empty());
    }

    #[test]
    fn single_message_is_sent_unchanged() {
        assert_eq!(merged_prompt(&[("hello".into(), None)]), "hello");
    }

    #[test]
    fn merged_prompt_numbers_messages_in_order() {
        let p = merged_prompt(&[("one".into(), None), ("two".into(), None)]);
        assert!(p.contains("[1] one") && p.contains("[2] two"));
        assert!(p.find("[1]").unwrap() < p.find("[2]").unwrap());
    }
}
