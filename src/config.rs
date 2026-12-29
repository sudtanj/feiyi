//! Runtime configuration, read once from environment variables and CLI flags.

use std::path::PathBuf;
use std::time::Duration;

/// Appended to every agent's system prompt (Claude `--append-system-prompt`,
/// Codex `developerInstructions`). feiyi targets small VMs where an agent
/// starting dev servers, test suites or builds can starve or OOM the host.
pub const DEFAULT_SYSTEM_PROMPT: &str = "You are running on a low-resource VM (for example a 1 GB RAM free-tier instance) that is shared with the agent daemon itself. Do not run, start, or serve the application you are developing locally (no dev servers, `npm run dev`/`start`, `cargo run`, `docker compose up`, emulators or browsers), and do not run its test suites, end-to-end tests, benchmarks or full builds locally - they can exhaust the machine's memory and CPU and take it down. Verify changes by careful code reading and reasoning instead, and rely on CI or the user to build and test. Lightweight commands such as git, file inspection, searching, formatting or a single quick syntax check are fine. If verification genuinely requires running something heavy, ask the user up front (see below).\n\nThe user starts a task and walks away, so work unattended. Before starting, ask every question whose answer you genuinely need in one go (unclear scope, choices only the user can make, credentials, approval for irreversible or outward-facing steps such as pushing, deploying or deleting), using AskUserQuestion when available, and wait for the answers. Once answered, or if nothing is unclear, carry the whole task through to the end in one run, without checking in: do not split it into phases that each wait for the user, do not stop for the user to test or review partial work (they test once everything is done), do not stop to ask whether to continue, do not end a turn with the work half done, and do not hand back steps you can do yourself. For minor decisions, pick the sensible default and mention it in the final report. Stop early only for a blocker you cannot work around, and then say exactly what is blocked and what you need. After launching background work, end the turn; you are woken when it finishes, so pick up from there and keep going until everything is done. Finish with a short report: what was done, what was verified, and anything left. Issue independent tool calls, such as several reads and greps, in one message instead of one per turn.";

/// Added for Claude Code only (after the prompts above). Sub-agents run inside
/// the agent's own `claude` process, so they are the cheap way to work in
/// parallel on a machine that fits one process. Handing work off and ending
/// the turn keeps the chat free for the user's next instruction.
pub const CLAUDE_SUBAGENT_PROMPT: &str = "This machine usually fits only one Claude Code process at a time, so other chats wait in a queue, but sub-agents run inside your own process and cost little extra memory. Keep yourself free for the user: when a task takes more than a few quick steps, or splits into independent parts (separate files or modules, separate questions to research, a review of finished work), hand it to sub-agents with the Agent tool and `run_in_background: true`, each with a narrow, self-contained brief that names the files to look at, then reply in a line or two with what is running and end your turn. Do not wait, sleep or poll for them: each result arrives as a notification that starts a new turn, where you check it and report back briefly. The same goes for background shell commands (`run_in_background: true`) and workflows: the daemon keeps your process alive until they report back (shells and workflows for up to 2 hours). The user may send new instructions while they run; act on those right away, and never let two sub-agents, or a sub-agent and you, change the same files at once. Do small tasks yourself. The daemon limits how many sub-agents run at once and starts none while memory is low; when a launch is refused, that is temporary, not a failure: follow the reason it gives and retry at most three times with growing waits (a background `sleep 90` shell, then `sleep 300`, then `sleep 900`), then report what is blocked. If a background shell or workflow fails to start for lack of resources, retry it the same way. Read a background task's output by its exact file path; never glob the tasks folder (`tasks/*.output`) from a background command, as its own output file matches and grows until the disk is full. Tell each sub-agent the same rules about not running heavy commands. Issue independent tool calls, such as several reads and greps, in one message instead of one per turn.";

#[derive(Clone, Debug)]
pub struct Config {
    pub home: PathBuf,
    pub listen: String,
    pub password: Option<String>,
    pub relay_enabled: bool,
    /// Extra DNS names accepted in the Host header (`PASEO_HOSTNAMES`); a
    /// leading dot matches any subdomain. IPs and localhost are always allowed.
    pub hostnames: Vec<String>,
    pub relay_endpoint: String,
    pub relay_use_tls: bool,
    pub relay_public_endpoint: String,
    pub relay_public_use_tls: bool,
    pub app_base_url: String,
    pub claude_bin: String,
    pub codex_bin: String,
    /// How long an idle `claude` process is kept warm before it is reaped
    /// (ignored when `claude_keep_warm` is on).
    pub claude_idle: Duration,
    /// Cap on simultaneously live `claude` processes across all projects: a
    /// number, or `auto` to follow the machine (capacity.rs). Prompts beyond
    /// the cap wait in a FIFO queue.
    pub claude_max_live: crate::capacity::Mode,
    /// Never reap the idle `claude` process, and pre-start one for the most
    /// recently used Claude agent so the next prompt skips the cold start.
    pub claude_keep_warm: bool,
    /// How long the shared `codex app-server` stays up with no active turns
    /// (ignored when `codex_keep_warm` is on).
    pub codex_idle: Duration,
    /// Max Codex turns running at once across all projects (a number or
    /// `auto`); the rest queue.
    pub codex_max_active: crate::capacity::Mode,
    pub opencode_bin: String,
    /// How long the shared `opencode serve` stays up with no active turns
    /// (ignored when `opencode_keep_warm` is on; 0 = never reap).
    pub opencode_idle: Duration,
    /// Max OpenCode turns running at once across all projects (a number or
    /// `auto`); the rest queue.
    pub opencode_max_active: crate::capacity::Mode,
    /// Keep `opencode serve` up while OpenCode is the active CLI.
    pub opencode_keep_warm: bool,
    /// Fixed port for `opencode serve`; None picks a free one.
    pub opencode_port: Option<u16>,
    pub antigravity_bin: String,
    /// How long `agy acp` stays up with no active turns (0 = never reap).
    pub antigravity_idle: Duration,
    /// Max Antigravity turns running at once (a number or `auto`); the rest queue.
    pub antigravity_max_active: crate::capacity::Mode,
    /// Start `agy acp` with the daemon while Antigravity is the active CLI and keep it up.
    pub antigravity_keep_warm: bool,
    /// Test-only stage, permission, stall and abort timeouts.
    pub antigravity_timeouts: crate::providers::antigravity_events::Timeouts,
    /// Auto capacity: memory budgeted per agent (MB), the most agents it may
    /// run at once, and how long the machine must stay calm before one more.
    pub agent_mb: u64,
    pub auto_max_agents: usize,
    pub auto_stable: Duration,
    /// Start the shared `codex app-server` with the daemon and keep it up,
    /// restarting it if it exits.
    pub codex_keep_warm: bool,
    /// Niceness for `claude` / `codex` processes (and everything they run),
    /// so heavy agent work yields the CPU to the daemon. 0 = unchanged.
    pub agent_nice: i32,
    /// Added to the daemon's `oom_score_adj` for agent processes: under memory pressure the kernel
    /// kills an agent before it touches the daemon. 0 = unchanged.
    pub agent_oom_score_adj: i32,
    /// Lowest best-effort I/O priority for agent processes.
    pub agent_low_io: bool,
    /// Compact an agent's context after a turn once it fills this share of
    /// the context window (percent). 0 disables daemon-triggered compaction.
    pub auto_compact_pct: u32,
    /// Also compact once the context reaches this many tokens, whatever the
    /// window: every model call uploads the whole context, so a smaller one
    /// saves egress (and cache-read cost). 0 = no cap.
    pub auto_compact_tokens: u64,
    /// New Claude processes start on Sonnet instead of Opus once the 5-hour
    /// window is this full (percent). 0 = never.
    pub claude_downshift_pct: u32,
    /// Context window assumed for Claude models (1M for `[1m]` models).
    pub claude_context_window: u64,
    /// Automatic retries of a failed, empty or stalled turn (0 = off).
    pub retry_max: u32,
    /// First retry delay; doubles each attempt (capped at 60s).
    pub retry_base: Duration,
    /// A running turn with no output for this long is treated as stuck and
    /// retried (0 = off). Long-running tool calls are exempt.
    pub stall_timeout: Duration,
    /// When the account's usage limit stops a turn, wait for the reset and
    /// continue automatically (instead of failing the turn).
    pub resume_after_limit: bool,
    /// How often to try again when the limit's reset time is unknown.
    pub limit_poll: Duration,
    /// What happens to a project's directory when the project is removed.
    pub delete_project_files: crate::cleanup::Policy,
    /// Timelines of agents untouched for this long are dropped from memory.
    pub timeline_unload: Duration,
    /// Instructions added to every agent; `PASEO_DEFAULT_SYSTEM_PROMPT` overrides
    /// it, and setting it to an empty string disables it.
    pub default_system_prompt: Option<String>,
    /// Added to Claude Code agents only: use sub-agents for parallel work.
    /// `PASEO_CLAUDE_SUBAGENT_PROMPT` overrides it, an empty string disables it.
    pub claude_subagent_prompt: Option<String>,
    /// Sub-agents one Claude Code agent may run at once (foreground or
    /// background); further launches are refused until one reports back.
    pub claude_max_subagents: usize,
    /// zilong-router MCP gateway (`http://<router>:20128/mcp`) given to both CLIs (see mcp.rs).
    pub zilong_mcp_url: Option<String>,
    pub zilong_api_key: Option<String>,
    /// The daemon's own debug MCP server (`/mcp`, see mcp.rs and
    /// mcp_server.rs) given to every agent; None when `PASEO_DEBUG_MCP=0` or
    /// no local URL can be derived from `listen`.
    pub debug_mcp: Option<crate::mcp::DebugMcp>,
    /// Token Saver (token_saver/): the Caveman level (`PASEO_CAVEMAN`) and
    /// Ponytail level (`PASEO_PONYTAIL`) added to every agent's system prompt:
    /// `ultra` unless set to another level (always on).
    pub caveman: Option<String>,
    pub ponytail: Option<String>,
    /// RTK tool-output compression for Claude Code's Bash tool: always on.
    pub rtk: bool,
    /// Remote backup to a Turso database (backup.rs).
    pub backup: crate::backup::BackupConfig,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

fn env_bool(key: &str) -> Option<bool> {
    env(key).map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn env_secs(key: &str, default: u64) -> Duration {
    Duration::from_secs(env(key).and_then(|v| v.parse().ok()).unwrap_or(default))
}

/// A level from `levels`; unset = `ultra`. The Token Saver is always on, so
/// `off` or an unknown value warns and also means `ultra`.
fn env_level(key: &str, levels: &[&str]) -> Option<String> {
    let Some(v) = env(key).map(|v| v.to_ascii_lowercase()) else { return Some("ultra".into()) };
    if levels.contains(&v.as_str()) {
        return Some(v);
    }
    crate::warn!("{key}={v} is not one of {}; the Token Saver is always on, using ultra", levels.join("|"));
    Some("ultra".into())
}

/// A usable TCP port; anything else warns and gives None.
fn parse_port(v: Option<&str>) -> Option<u16> {
    let v = v?;
    let port = v.parse::<u16>().ok().filter(|p| *p != 0);
    if port.is_none() {
        crate::warn!("PASEO_OPENCODE_PORT={v} is not a usable port; picking a free one");
    }
    port
}

impl Config {
    pub fn load(args: &[String]) -> Config {
        let home = env("PASEO_LITE_HOME").map(PathBuf::from).unwrap_or_else(|| {
            let base = env("HOME").unwrap_or_else(|| ".".into());
            PathBuf::from(base).join(".paseo-lite")
        });
        let mut listen = env("PASEO_LISTEN").unwrap_or_else(|| "127.0.0.1:6768".into());
        let mut relay_enabled = env_bool("PASEO_RELAY_ENABLED").or_else(|| env_bool("PASEO_RELAY")).unwrap_or(true);
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--listen" if i + 1 < args.len() => {
                    listen = args[i + 1].clone();
                    i += 1;
                }
                "--no-relay" => relay_enabled = false,
                _ => {}
            }
            i += 1;
        }
        let relay_endpoint = env("PASEO_RELAY_ENDPOINT").unwrap_or_else(|| "relay.paseo.sh:443".into());
        let default_tls = relay_endpoint.ends_with(":443");
        let relay_use_tls = env_bool("PASEO_RELAY_USE_TLS").unwrap_or(default_tls);
        let relay_public_endpoint = env("PASEO_RELAY_PUBLIC_ENDPOINT").unwrap_or_else(|| relay_endpoint.clone());
        let relay_public_use_tls = env_bool("PASEO_RELAY_PUBLIC_USE_TLS").unwrap_or(relay_use_tls);
        let debug_mcp_off = env("PASEO_DEBUG_MCP").map(|v| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no")).unwrap_or(false);
        let debug_mcp = if debug_mcp_off { None } else { crate::mcp::DebugMcp::for_listen(&listen) };
        let backup = crate::backup::BackupConfig::load(&home);
        Config {
            home,
            listen,
            password: env("PASEO_PASSWORD"),
            relay_enabled,
            hostnames: env("PASEO_HOSTNAMES")
                .map(|v| v.split(',').map(|h| h.trim().to_ascii_lowercase()).filter(|h| !h.is_empty()).collect())
                .unwrap_or_default(),
            relay_endpoint,
            relay_use_tls,
            relay_public_endpoint,
            relay_public_use_tls,
            app_base_url: env("PASEO_APP_BASE_URL").unwrap_or_else(|| "https://app.paseo.sh".into()),
            claude_bin: env("PASEO_CLAUDE_BIN").unwrap_or_else(|| "claude".into()),
            codex_bin: env("PASEO_CODEX_BIN").unwrap_or_else(|| "codex".into()),
            claude_idle: env_secs("PASEO_CLAUDE_IDLE_SECS", 300),
            claude_max_live: crate::capacity::Mode::parse(env("PASEO_CLAUDE_MAX_LIVE").as_deref()),
            claude_keep_warm: env_bool("PASEO_CLAUDE_KEEP_WARM").unwrap_or(true),
            codex_idle: env_secs("PASEO_CODEX_IDLE_SECS", 300),
            codex_max_active: crate::capacity::Mode::parse(env("PASEO_CODEX_MAX_ACTIVE").as_deref()),
            opencode_bin: env("PASEO_OPENCODE_BIN").unwrap_or_else(|| "opencode".into()),
            opencode_idle: env_secs("PASEO_OPENCODE_IDLE_SECS", 300),
            opencode_max_active: crate::capacity::Mode::parse(env("PASEO_OPENCODE_MAX_ACTIVE").as_deref()),
            opencode_keep_warm: env_bool("PASEO_OPENCODE_KEEP_WARM").unwrap_or(true),
            opencode_port: parse_port(env("PASEO_OPENCODE_PORT").as_deref()),
            antigravity_bin: env("PASEO_ANTIGRAVITY_BIN").unwrap_or_else(|| "agy".into()),
            antigravity_idle: env_secs("PASEO_ANTIGRAVITY_IDLE_SECS", 120),
            antigravity_max_active: env("PASEO_ANTIGRAVITY_MAX_ACTIVE").map_or(crate::capacity::Mode::Fixed(1), |v| crate::capacity::Mode::parse(Some(&v))),
            antigravity_keep_warm: env_bool("PASEO_ANTIGRAVITY_KEEP_WARM").unwrap_or(false),
            antigravity_timeouts: crate::providers::antigravity_events::Timeouts::parse(&env("PASEO_ANTIGRAVITY_TEST_TIMEOUTS").unwrap_or_default()),
            agent_mb: env("PASEO_AGENT_MB").and_then(|v| v.parse().ok()).unwrap_or(300).max(50),
            auto_max_agents: env("PASEO_AUTO_MAX_AGENTS").and_then(|v| v.parse().ok()).unwrap_or(8).max(1),
            auto_stable: env_secs("PASEO_AUTO_STABLE_SECS", 150),
            codex_keep_warm: env_bool("PASEO_CODEX_KEEP_WARM").unwrap_or(true),
            agent_nice: env("PASEO_AGENT_NICE").and_then(|v| v.parse().ok()).unwrap_or(10).clamp(0, 19),
            agent_oom_score_adj: env("PASEO_AGENT_OOM_SCORE_ADJ").and_then(|v| v.parse().ok()).unwrap_or(500).clamp(0, 1000),
            agent_low_io: env_bool("PASEO_AGENT_LOW_IO").unwrap_or(true),
            auto_compact_pct: env("PASEO_AUTO_COMPACT_PCT").and_then(|v| v.parse().ok()).unwrap_or(40).min(99),
            auto_compact_tokens: env("PASEO_AUTO_COMPACT_TOKENS").and_then(|v| v.parse().ok()).unwrap_or(120_000),
            claude_downshift_pct: env("PASEO_CLAUDE_DOWNSHIFT_PCT").and_then(|v| v.parse().ok()).unwrap_or(70).min(100),
            claude_context_window: env("PASEO_CLAUDE_CONTEXT_WINDOW").and_then(|v| v.parse().ok()).unwrap_or(200_000),
            retry_max: env("PASEO_RETRY_MAX").and_then(|v| v.parse().ok()).unwrap_or(3),
            retry_base: env_secs("PASEO_RETRY_BASE_SECS", 5),
            stall_timeout: env_secs("PASEO_STALL_SECS", 1200),
            resume_after_limit: env_bool("PASEO_RESUME_AFTER_LIMIT").unwrap_or(true),
            limit_poll: env_secs("PASEO_LIMIT_POLL_SECS", 1800).max(Duration::from_secs(1)),
            delete_project_files: crate::cleanup::Policy::parse(env("PASEO_DELETE_PROJECT_FILES").as_deref()),
            timeline_unload: env_secs("PASEO_TIMELINE_UNLOAD_SECS", 600),
            default_system_prompt: match std::env::var("PASEO_DEFAULT_SYSTEM_PROMPT") {
                Ok(v) if v.trim().is_empty() => None,
                Ok(v) => Some(v),
                Err(_) => Some(DEFAULT_SYSTEM_PROMPT.to_string()),
            },
            claude_subagent_prompt: match std::env::var("PASEO_CLAUDE_SUBAGENT_PROMPT") {
                Ok(v) if v.trim().is_empty() => None,
                Ok(v) => Some(v),
                Err(_) => Some(CLAUDE_SUBAGENT_PROMPT.to_string()),
            },
            claude_max_subagents: env("PASEO_CLAUDE_MAX_SUBAGENTS").and_then(|v| v.parse().ok()).unwrap_or(2),
            zilong_mcp_url: env("PASEO_ZILONG_MCP_URL"),
            zilong_api_key: env(crate::mcp::KEY_ENV),
            debug_mcp,
            caveman: env_level("PASEO_CAVEMAN", crate::token_saver::prompts::CAVEMAN_LEVELS),
            ponytail: env_level("PASEO_PONYTAIL", crate::token_saver::prompts::PONYTAIL_LEVELS),
            rtk: true,
            backup,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_defaults() {
        for var in ["PASEO_OPENCODE_BIN", "PASEO_OPENCODE_KEEP_WARM", "PASEO_OPENCODE_IDLE_SECS", "PASEO_OPENCODE_MAX_ACTIVE", "PASEO_OPENCODE_PORT"] {
            assert!(std::env::var(var).is_err(), "{var} is set in the test environment");
        }
        let cfg = Config::load(&[]);
        assert_eq!(cfg.opencode_bin, "opencode");
        assert!(cfg.opencode_keep_warm);
        assert_eq!(cfg.opencode_idle, Duration::from_secs(300));
        assert_eq!(cfg.opencode_max_active, crate::capacity::Mode::Auto);
        assert_eq!(cfg.opencode_port, None);
        assert_eq!((cfg.opencode_keep_warm, cfg.opencode_idle, cfg.opencode_max_active), (cfg.codex_keep_warm, cfg.codex_idle, cfg.codex_max_active), "same defaults as the Codex variables");
    }

    #[test]
    fn parse_port_accepts_only_a_usable_port() {
        assert_eq!(parse_port(Some("8123")), Some(8123));
        assert_eq!(parse_port(Some("65535")), Some(65535));
        assert_eq!(parse_port(Some("1")), Some(1));
        for bad in [Some("0"), Some("70000"), Some("65536"), Some("abc"), Some(""), Some("-1"), Some("12.5"), Some("8123x"), None] {
            assert_eq!(parse_port(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_readme_lists_the_five_variables_with_their_defaults() {
        let readme = include_str!("../README.md");
        for var in ["PASEO_OPENCODE_BIN", "PASEO_OPENCODE_KEEP_WARM", "PASEO_OPENCODE_IDLE_SECS", "PASEO_OPENCODE_MAX_ACTIVE", "PASEO_OPENCODE_PORT"] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap_or_else(|| panic!("{var} has no settings row"));
            assert!(row.contains("`") && row.len() > var.len() + 10, "{row}");
        }
        for (var, default) in [("PASEO_OPENCODE_BIN", "opencode"), ("PASEO_OPENCODE_KEEP_WARM", "true"), ("PASEO_OPENCODE_IDLE_SECS", "300"), ("PASEO_OPENCODE_MAX_ACTIVE", "auto")] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap();
            assert!(row.contains(default), "{var} default {default}: {row}");
        }
        assert!(readme.contains("What OpenCode lacks") && readme.contains("OpenCode security"), "AC 48 sections");
        assert!(readme.contains("PASEO_OPENCODE_BIN") && readme.contains("opencode auth login"));
    }

    #[test]
    fn antigravity_defaults() {
        for var in ["PASEO_ANTIGRAVITY_BIN", "PASEO_ANTIGRAVITY_KEEP_WARM", "PASEO_ANTIGRAVITY_IDLE_SECS", "PASEO_ANTIGRAVITY_MAX_ACTIVE", "PASEO_ANTIGRAVITY_TEST_TIMEOUTS"] {
            assert!(std::env::var(var).is_err(), "{var} is set in the test environment");
        }
        let cfg = Config::load(&[]);
        assert_eq!(cfg.antigravity_bin, "agy");
        assert!(!cfg.antigravity_keep_warm, "off, unlike the other CLIs");
        assert_eq!(cfg.antigravity_idle, Duration::from_secs(120), "below the 300 of the other CLIs");
        assert_eq!(cfg.antigravity_max_active, crate::capacity::Mode::Fixed(1));
        assert_eq!(cfg.antigravity_timeouts.stage, Duration::from_secs(30));
        assert_eq!(cfg.antigravity_timeouts.perm, Duration::from_secs(600));
    }

    #[test]
    fn the_readme_lists_the_four_antigravity_variables_with_their_defaults() {
        let readme = include_str!("../README.md");
        for (var, default) in [("PASEO_ANTIGRAVITY_BIN", "agy"), ("PASEO_ANTIGRAVITY_KEEP_WARM", "false"), ("PASEO_ANTIGRAVITY_IDLE_SECS", "120"), ("PASEO_ANTIGRAVITY_MAX_ACTIVE", "1")] {
            let row = readme.lines().find(|l| l.starts_with('|') && l.contains(var)).unwrap_or_else(|| panic!("{var} has no settings row"));
            assert!(row.contains(default), "{var} default {default}: {row}");
        }
        assert!(!readme.contains("PASEO_ANTIGRAVITY_TEST_TIMEOUTS"), "the test-only variable stays out of the README");
    }

    #[test]
    fn help_lists_the_antigravity_variables() {
        let help = crate::HELP;
        for var in ["PASEO_ANTIGRAVITY_BIN", "PASEO_ANTIGRAVITY_KEEP_WARM", "PASEO_ANTIGRAVITY_IDLE_SECS", "PASEO_ANTIGRAVITY_MAX_ACTIVE", "PASEO_ANTIGRAVITY_TEST_TIMEOUTS"] {
            assert!(help.contains(var), "--help must list {var}");
        }
    }
}
