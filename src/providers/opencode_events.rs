//! Pure mapping from OpenCode events to feiyi timeline items, ledger samples and permission
//! answers. No I/O and no channels: `opencode.rs` feeds events in and acts on the `Step`s.
//! Unknown shapes are skipped, never a panic.

use super::opencode_http::valid_id;
use super::tools::{self, s};
use crate::usage::{Counters, Sample};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

const MAX_PARTS: usize = 512;
const MAX_TOOLS: usize = 256;
const MAX_STEPS: usize = 256;
const MAX_ROLES: usize = 256;
const MAX_STASH: usize = 64;
const MAX_STASH_PARTS: usize = 32;
/// Server and daemon share a clock; this much skew is tolerated when dating a message.
const CLOCK_SLACK_MS: u64 = 2000;

#[derive(Debug)]
pub enum Step {
    /// The session went busy; the adapter emits `TurnStarted` once.
    Busy,
    Timeline(Value),
    /// Deduplicated by part id.
    Spend(Sample),
    /// Prompt the user.
    Permission(Ask),
    /// Answer at once, no prompt.
    Reply { request_id: String, reply: &'static str },
    Idle,
    Failed(String),
    Aborted,
}

#[derive(Debug)]
pub struct Ask {
    pub request_id: String,
    pub request: Value,
}

#[derive(Debug)]
pub enum Verdict {
    Ask,
    Allow,
    Reject(String),
}

/// A map that forgets its oldest entry past `cap`, so one turn cannot grow it without bound.
struct Bounded<V> {
    name: &'static str,
    cap: usize,
    map: HashMap<String, V>,
    order: VecDeque<String>,
    warned: bool,
}

impl<V> Bounded<V> {
    fn new(name: &'static str, cap: usize) -> Bounded<V> {
        Bounded { name, cap, map: HashMap::new(), order: VecDeque::new(), warned: false }
    }

    fn get(&self, key: &str) -> Option<&V> {
        self.map.get(key)
    }

    fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    fn insert(&mut self, key: String, value: V) {
        if self.map.insert(key.clone(), value).is_some() {
            return;
        }
        self.order.push_back(key);
        if self.order.len() > self.cap {
            if let Some(oldest) = self.order.pop_front() {
                self.map.remove(&oldest);
            }
            if !std::mem::replace(&mut self.warned, true) {
                crate::log!("opencode: more than {} {} in one turn, forgetting the oldest", self.cap, self.name);
            }
        }
    }

    /// The entry for `key`, inserting `value` first when there is none.
    fn entry(&mut self, key: &str, value: V) -> &mut V {
        if !self.map.contains_key(key) {
            self.insert(key.to_string(), value);
        }
        self.map.get_mut(key).expect("inserted above")
    }

    fn each_mut(&mut self, mut f: impl FnMut(&mut V)) {
        for key in &self.order {
            if let Some(v) = self.map.get_mut(key) {
                f(v);
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Text,
    Reasoning,
}

impl Kind {
    fn item_type(self) -> &'static str {
        match self {
            Kind::Text => "assistant_message",
            Kind::Reasoning => "reasoning",
        }
    }
}

/// The text of a part as far as it has been shown.
struct Shown {
    kind: Kind,
    text: String,
}

enum Incoming<'a> {
    Full(&'a str),
    Delta(&'a str),
}

enum Role {
    /// With its `providerID/modelID` when the server said.
    Assistant(Option<String>),
    /// The user's message, or one that predates this turn.
    Other,
}

struct ToolSeen {
    status: &'static str,
    input_hash: u64,
    /// The last item sent while the tool was running, to close it if the turn ends first.
    open: Option<Value>,
}

/// State of one turn of one session.
pub struct Tracker {
    session: String,
    started_at_ms: u64,
    fallback_model: String,
    bypass: bool,
    state_dir: String,
    /// The chat's directory, for resolving relative paths in permission requests.
    cwd: String,
    busy: bool,
    active: bool,
    ended: bool,
    roles: Bounded<Role>,
    parts: Bounded<Shown>,
    tools: Bounded<ToolSeen>,
    steps: Bounded<()>,
    /// Parts that arrived before their message's role: (message id, (part id, text)).
    stash: VecDeque<(String, Vec<(String, Shown)>)>,
}

impl Tracker {
    pub fn new(session_id: &str, started_at_ms: u64, fallback_model: &str, bypass: bool) -> Tracker {
        Tracker {
            session: session_id.to_string(),
            started_at_ms,
            fallback_model: fallback_model.to_string(),
            bypass,
            state_dir: crate::guard::state_dir(&std::env::var("HOME").unwrap_or_else(|_| ".".into())),
            cwd: String::new(),
            busy: false,
            active: false,
            ended: false,
            roles: Bounded::new("messages", MAX_ROLES),
            parts: Bounded::new("text parts", MAX_PARTS),
            tools: Bounded::new("tool calls", MAX_TOOLS),
            steps: Bounded::new("steps", MAX_STEPS),
            stash: VecDeque::new(),
        }
    }

    pub fn in_dir(mut self, cwd: &str) -> Tracker {
        self.cwd = cwd.to_string();
        self
    }

    pub fn busy_seen(&self) -> bool {
        self.busy
    }

    /// Steps for one event of this session; events of other sessions, and anything after the
    /// turn's terminal step, give nothing.
    pub fn apply(&mut self, event: &Value) -> Vec<Step> {
        let mut out = Vec::new();
        if self.ended || session_of(event) != Some(self.session.as_str()) {
            return out;
        }
        let props = &event["properties"];
        match event["type"].as_str() {
            Some("session.status") => match props.pointer("/status/type").and_then(Value::as_str) {
                Some("busy") => self.mark_busy(&mut out),
                Some("idle") => self.finish(&mut out),
                Some("retry") => {
                    let why = s(&props["status"], "message").unwrap_or_else(|| "trying again".into());
                    out.push(Step::Timeline(json!({ "type": "notification", "level": "warning", "message": format!("OpenCode is retrying: {why}") })));
                }
                _ => {}
            },
            Some("session.idle") => self.finish(&mut out),
            Some("session.error") => {
                let error = &props["error"];
                let text = error.as_str().map(String::from).or_else(|| s(&error["data"], "message")).or_else(|| s(error, "message")).or_else(|| s(error, "name")).unwrap_or_else(|| "OpenCode reported an error".into());
                self.ended = true;
                out.push(if s(error, "name").as_deref() == Some("MessageAbortedError") { Step::Aborted } else { Step::Failed(text) });
            }
            Some("message.updated") => self.info(&props["info"], &mut out),
            Some("message.part.updated") => self.part(&props["part"], None, &mut out),
            Some("message.part.delta") => self.delta(props, &mut out),
            Some("permission.asked") => self.permission(props, &mut out),
            _ => {}
        }
        out
    }

    /// Steps for the messages of `GET /session/{id}/message`, after the stream had a gap. Text,
    /// tools and spend that were already seen are not repeated.
    pub fn apply_messages(&mut self, messages: &Value) -> Vec<Step> {
        let mut out = Vec::new();
        let Some(list) = messages.as_array().filter(|_| !self.ended) else { return out };
        for message in list {
            let info = &message["info"];
            if info.get("sessionID").and_then(Value::as_str).is_some_and(|sid| sid != self.session) {
                continue;
            }
            self.info(info, &mut out);
            let id = s(info, "id");
            // Tool and step-finish parts carry no role check: earlier turns' would be booked again.
            if id.as_deref().and_then(|id| self.is_assistant(id)) != Some(true) {
                continue;
            }
            for part in message["parts"].as_array().into_iter().flatten() {
                self.part(part, id.as_deref(), &mut out);
            }
        }
        out
    }

    /// Tool rows still running, as canceled items; each is returned once.
    pub fn close_open_tools(&mut self) -> Vec<Value> {
        let mut closed = Vec::new();
        self.tools.each_mut(|t| {
            if let Some(mut item) = t.open.take() {
                item["status"] = json!("canceled");
                closed.push(item);
            }
        });
        closed
    }

    fn mark_busy(&mut self, out: &mut Vec<Step>) {
        if !std::mem::replace(&mut self.busy, true) {
            out.push(Step::Busy);
        }
    }

    /// An idle with no busy and no assistant output is a late event of the previous turn.
    fn finish(&mut self, out: &mut Vec<Step>) {
        if !self.busy && !self.active {
            return;
        }
        out.extend(self.close_open_tools().into_iter().map(Step::Timeline));
        self.ended = true;
        out.push(Step::Idle);
    }

    fn info(&mut self, info: &Value, out: &mut Vec<Step>) {
        let (Some(id), Some(role)) = (s(info, "id"), s(info, "role")) else { return };
        let before_turn = info.pointer("/time/created").and_then(Value::as_u64).is_some_and(|t| t.saturating_add(CLOCK_SLACK_MS) < self.started_at_ms);
        if role != "assistant" || before_turn {
            self.roles.insert(id.clone(), Role::Other);
            self.stash.retain(|(m, _)| *m != id);
            return;
        }
        let model = match (s(info, "providerID"), s(info, "modelID")) {
            (Some(p), Some(m)) => Some(format!("{p}/{m}")),
            _ => None,
        };
        self.roles.insert(id.clone(), Role::Assistant(model));
        if let Some(i) = self.stash.iter().position(|(m, _)| *m == id) {
            if let Some((_, parts)) = self.stash.remove(i) {
                for (part_id, shown) in parts {
                    self.active = true;
                    self.show(&part_id, shown.kind, Incoming::Full(&shown.text), out);
                }
            }
        }
    }

    fn is_assistant(&self, message: &str) -> Option<bool> {
        self.roles.get(message).map(|r| matches!(r, Role::Assistant(_)))
    }

    fn part(&mut self, part: &Value, message_hint: Option<&str>, out: &mut Vec<Step>) {
        let Some(part_id) = s(part, "id") else { return };
        let message = s(part, "messageID").or_else(|| message_hint.map(String::from));
        let kind = match part["type"].as_str() {
            Some("text") if part["synthetic"] != true && part["ignored"] != true => Kind::Text,
            Some("reasoning") => Kind::Reasoning,
            Some("tool") => return self.tool(part, &part_id, out),
            Some("step-finish") => return self.step_finish(part, &part_id, message.as_deref(), out),
            _ => return,
        };
        let (Some(message), Some(text)) = (message, part["text"].as_str()) else { return };
        match self.is_assistant(&message) {
            Some(true) => {
                self.active = true;
                self.show(&part_id, kind, Incoming::Full(text), out);
            }
            Some(false) => {}
            None => self.stash_part(&message, &part_id, kind, Incoming::Full(text)),
        }
    }

    fn delta(&mut self, props: &Value, out: &mut Vec<Step>) {
        let (Some(message), Some(part_id), Some(delta)) = (props["messageID"].as_str(), props["partID"].as_str(), props["delta"].as_str()) else { return };
        if props["field"] != "text" {
            return;
        }
        match self.is_assistant(message) {
            Some(true) => {
                self.active = true;
                self.show(part_id, Kind::Text, Incoming::Delta(delta), out);
            }
            Some(false) => {}
            None => self.stash_part(message, part_id, Kind::Text, Incoming::Delta(delta)),
        }
    }

    /// Emit what is new in a part's text. The new text is cut with `strip_prefix`, never by byte
    /// index. A shorter text is a transient and changes nothing; a text that is not an extension
    /// of what was shown restarts the part and emits nothing.
    fn show(&mut self, part_id: &str, kind: Kind, incoming: Incoming, out: &mut Vec<Step>) {
        let shown = self.parts.entry(part_id, Shown { kind, text: String::new() });
        let new = match incoming {
            Incoming::Delta(d) => {
                shown.text.push_str(d);
                d.to_string()
            }
            Incoming::Full(full) => match full.strip_prefix(shown.text.as_str()) {
                Some(rest) => {
                    let rest = rest.to_string();
                    shown.text.push_str(&rest);
                    rest
                }
                None if shown.text.starts_with(full) => String::new(),
                None => {
                    shown.text = full.to_string();
                    String::new()
                }
            },
        };
        if !new.is_empty() {
            out.push(Step::Timeline(json!({ "type": shown.kind.item_type(), "text": new })));
        }
    }

    fn stash_part(&mut self, message: &str, part_id: &str, kind: Kind, incoming: Incoming) {
        if !self.stash.iter().any(|(m, _)| m == message) {
            self.stash.push_back((message.to_string(), Vec::new()));
            if self.stash.len() > MAX_STASH {
                self.stash.pop_front();
            }
        }
        let Some((_, parts)) = self.stash.iter_mut().find(|(m, _)| m == message) else { return };
        match parts.iter_mut().find(|(p, _)| p == part_id) {
            Some((_, shown)) => match incoming {
                Incoming::Full(t) => shown.text = t.to_string(),
                Incoming::Delta(d) => shown.text.push_str(d),
            },
            None => {
                if parts.len() >= MAX_STASH_PARTS {
                    parts.remove(0);
                }
                let text = match incoming {
                    Incoming::Full(t) | Incoming::Delta(t) => t.to_string(),
                };
                parts.push((part_id.to_string(), Shown { kind, text }));
            }
        }
    }

    fn tool(&mut self, part: &Value, part_id: &str, out: &mut Vec<Step>) {
        self.active = true;
        let state = &part["state"];
        let status = match state["status"].as_str() {
            Some("completed") => "completed",
            Some("error") => "failed",
            _ => "running",
        };
        let call_id = s(part, "callID").unwrap_or_else(|| part_id.to_string());
        let name = s(part, "tool").unwrap_or_else(|| "tool".into());
        let input = &state["input"];
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        input.to_string().hash(&mut hasher);
        let input_hash = hasher.finish();
        if self.tools.get(&call_id).is_some_and(|t| t.status == status && t.input_hash == input_hash) {
            return;
        }
        let item = tools::tool_call(&call_id, &name, tool_detail(&name, input, state["output"].as_str()), status, s(state, "error"));
        let open = (status == "running").then(|| item.clone());
        self.tools.insert(call_id, ToolSeen { status, input_hash, open });
        out.push(Step::Timeline(item));
    }

    fn step_finish(&mut self, part: &Value, part_id: &str, message: Option<&str>, out: &mut Vec<Step>) {
        self.active = true;
        if self.steps.contains(part_id) {
            return;
        }
        self.steps.insert(part_id.to_string(), ());
        let tokens = &part["tokens"];
        let count = |path: &str| tokens.pointer(path).and_then(Value::as_u64).unwrap_or(0);
        let cost = part["cost"].as_f64().filter(|c| c.is_finite() && *c >= 0.0);
        let mut counters = Counters {
            input: count("/input"),
            cached: count("/cache/read"),
            cache_write: count("/cache/write"),
            output: count("/output").saturating_add(count("/reasoning")),
            cost: cost.unwrap_or(0.0),
            unpriced: 0,
        };
        if cost.is_none() {
            counters.unpriced = counters.tokens();
        }
        let model = match message.and_then(|m| self.roles.get(m)) {
            Some(Role::Assistant(Some(model))) => model.clone(),
            _ => self.fallback_model.clone(),
        };
        out.push(Step::Spend(Sample::Step { model, counters }));
    }

    fn permission(&mut self, props: &Value, out: &mut Vec<Step>) {
        let (Some(id), Some(permission)) = (props["id"].as_str().filter(|id| valid_id(id)), props["permission"].as_str()) else { return };
        let patterns: Vec<String> = props["patterns"].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
        let command = s(&props["metadata"], "command");
        let request_id = id.to_string();
        out.push(match permission_verdict(permission, &patterns, command.as_deref(), self.bypass, &self.state_dir, &self.cwd) {
            Verdict::Reject(why) => {
                crate::log!("opencode: rejected a {permission} request: {why}");
                Step::Reply { request_id, reply: "reject" }
            }
            Verdict::Allow => Step::Reply { request_id, reply: "once" },
            Verdict::Ask => {
                let request = permission_request(permission, &patterns, command.as_deref(), &props["metadata"]);
                Step::Permission(Ask { request_id, request })
            }
        });
    }
}

fn permission_request(permission: &str, patterns: &[String], command: Option<&str>, metadata: &Value) -> Value {
    let joined = patterns.join("\n");
    let (title, detail) = if permission == "bash" {
        ("Run command".to_string(), json!({ "type": "shell", "command": command.unwrap_or(&joined), "cwd": Value::Null }))
    } else {
        (format!("Allow {permission}"), json!({ "type": "plain_text", "label": permission, "text": joined }))
    };
    json!({
        "id": format!("perm-{}", crate::util::new_id()),
        "provider": "opencode",
        "name": permission,
        "kind": "tool",
        "title": title,
        "description": joined,
        "input": { "permission": permission, "patterns": patterns, "metadata": metadata },
        "detail": detail,
    })
}

/// The path `text` names once a relative one is joined to `cwd` or to the git root above it (OpenCode
/// reports edit and write paths relative to the project worktree) and symlinks are followed. A file
/// that does not exist yet resolves through its parent directory. None for a command or when
/// nothing resolves.
fn resolved_path(text: &str, cwd: &str) -> Option<String> {
    let path = Path::new(text);
    let mut bases = Vec::new();
    if path.is_absolute() {
        bases.push(PathBuf::new());
    } else if !cwd.is_empty() {
        bases.push(PathBuf::from(cwd));
        if let Some(root) = Path::new(cwd).ancestors().find(|a| a.join(".git").exists()).filter(|root| *root != Path::new(cwd)) {
            bases.push(root.to_path_buf());
        }
    }
    let fulls: Vec<PathBuf> = bases.iter().map(|b| b.join(path)).collect();
    let text_of = |p: PathBuf| p.to_string_lossy().into_owned();
    fulls
        .iter()
        .find_map(|f| std::fs::canonicalize(f).ok())
        .or_else(|| fulls.iter().filter(|f| !std::fs::symlink_metadata(f).is_ok_and(|m| m.is_symlink())).find_map(|f| Some(std::fs::canonicalize(f.parent()?).ok()?.join(f.file_name()?))))
        .map(text_of)
}

/// What to do with a permission request. Anything the secret guard names is rejected, bypass or
/// not, also when a pattern reaches it through a symlink. In bypass `external_directory` and
/// `doom_loop` are rejected too; otherwise they are asked like any other request.
pub fn permission_verdict(permission: &str, patterns: &[String], command: Option<&str>, bypass: bool, state_dir: &str, cwd: &str) -> Verdict {
    if bypass && matches!(permission, "external_directory" | "doom_loop") {
        return Verdict::Reject(format!("{permission} is never allowed in bypass mode"));
    }
    let home = std::env::var("HOME").unwrap_or_default();
    let real_state = std::fs::canonicalize(state_dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| state_dir.to_string());
    for text in patterns.iter().map(String::as_str).chain(command) {
        let text = if home.is_empty() { text.to_string() } else { text.replace("${HOME}", &home).replace("$HOME", &home).replace("~/", &format!("{home}/")) };
        let real = resolved_path(&text, cwd);
        if crate::guard::names_secret_path(&text, state_dir) || real.as_deref().is_some_and(|r| crate::guard::names_secret_path(r, state_dir) || crate::guard::names_secret_path(r, &real_state)) {
            return Verdict::Reject("that path holds daemon or user secrets".into());
        }
        if matches!(permission, "edit" | "write") && real.is_none() {
            return Verdict::Reject("that path cannot be resolved, so it cannot be checked".into());
        }
        if permission == "bash" && crate::guard::reads_secret_env(&text) {
            return Verdict::Reject("reading secrets from the environment is not allowed".into());
        }
    }
    if bypass {
        Verdict::Allow
    } else {
        Verdict::Ask
    }
}

/// The event and the `directory` of a `/global/event` envelope (`{directory, payload}`), if any.
pub fn unwrap_event(v: &Value) -> (&Value, Option<&str>) {
    match v.get("payload").filter(|p| p.is_object() && v.get("type").is_none()) {
        Some(payload) => (payload, v.get("directory").and_then(Value::as_str)),
        None => (v, None),
    }
}

pub fn session_of(event: &Value) -> Option<&str> {
    let props = event.get("properties")?;
    props.get("sessionID").or_else(|| props.pointer("/info/sessionID")).or_else(|| props.pointer("/part/sessionID"))?.as_str()
}

pub fn is_connected(event: &Value) -> bool {
    event["type"] == "server.connected"
}

/// `providerID/modelID`, split on the first slash (model ids may hold more).
pub fn split_model(id: &str) -> Result<(String, String), String> {
    match id.split_once('/') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => Ok((provider.to_string(), model.to_string())),
        _ => Err(format!("OpenCode model {id:?} is not a provider/model id; pick another model from the list")),
    }
}

/// The picker's models from `GET /provider` and `GET /config`: providers that are connected or
/// whose source is `api`. `models` may be an object keyed by id or an array.
pub fn build_models(providers: &Value, config: &Value) -> Value {
    let connected: Vec<&str> = providers["connected"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let mut models: Vec<(String, String, String)> = Vec::new();
    for provider in providers["all"].as_array().into_iter().flatten() {
        let Some(pid) = provider["id"].as_str() else { continue };
        if !connected.contains(&pid) && provider["source"] != "api" {
            continue;
        }
        let pname = provider["name"].as_str().unwrap_or(pid);
        let entries: Vec<(&str, &Value)> = match &provider["models"] {
            Value::Object(map) => map.iter().map(|(k, v)| (v["id"].as_str().unwrap_or(k), v)).collect(),
            Value::Array(list) => list.iter().filter_map(|v| Some((v["id"].as_str()?, v))).collect(),
            _ => Vec::new(),
        };
        for (mid, model) in entries {
            let label = format!("{pname} / {}", model["name"].as_str().unwrap_or(mid));
            models.push((label, format!("{pid}/{mid}"), pname.to_string()));
        }
    }
    models.sort();
    let wanted = config["model"].as_str();
    let default = models.iter().position(|m| Some(m.1.as_str()) == wanted).unwrap_or(0);
    Value::Array(
        models
            .into_iter()
            .enumerate()
            .map(|(i, (label, id, description))| json!({ "provider": "opencode", "id": id, "label": label, "description": description, "isDefault": i == default }))
            .collect(),
    )
}

/// The cached model list, or None when the file is empty, torn or not a list of models.
pub fn parse_cache(bytes: &[u8]) -> Option<Value> {
    let list: Value = serde_json::from_slice(bytes).ok()?;
    let ok = list.as_array().is_some_and(|a| !a.is_empty() && a.iter().all(|m| m["id"].as_str().is_some_and(|id| !id.is_empty())));
    ok.then_some(list)
}

/// Whether `GET /session/{id}/message` already holds the user message `text` sent at `sent_at_ms`.
pub fn delivered(messages: &Value, text: &str, sent_at_ms: u64) -> bool {
    messages.as_array().into_iter().flatten().any(|m| {
        m["info"]["role"] == "user"
            && m.pointer("/info/time/created").and_then(Value::as_u64).is_some_and(|t| t.saturating_add(CLOCK_SLACK_MS) >= sent_at_ms)
            && m["parts"].as_array().into_iter().flatten().any(|p| p["type"] == "text" && p["text"] == text)
    })
}

/// The detail of a tool row: OpenCode's tool names mapped onto the shapes the app knows.
pub fn tool_detail(tool: &str, input: &Value, output: Option<&str>) -> Value {
    let out = output.map(tools::clip);
    match tool {
        "bash" => json!({ "type": "shell", "command": s(input, "command").unwrap_or_default(), "output": out }),
        "read" => json!({ "type": "read", "filePath": s(input, "filePath").unwrap_or_default() }),
        "edit" => json!({
            "type": "edit",
            "filePath": s(input, "filePath").unwrap_or_default(),
            "oldString": s(input, "oldString").map(|x| tools::clip(&x)),
            "newString": s(input, "newString").map(|x| tools::clip(&x)),
        }),
        "write" => json!({ "type": "write", "filePath": s(input, "filePath").unwrap_or_default(), "content": s(input, "content").map(|x| tools::clip(&x)) }),
        "grep" | "glob" => json!({ "type": "search", "query": s(input, "pattern").unwrap_or_default(), "toolName": tool, "content": out }),
        "webfetch" => json!({ "type": "fetch", "url": s(input, "url").unwrap_or_default(), "prompt": s(input, "prompt"), "result": out }),
        "task" => json!({ "type": "sub_agent", "subAgentType": s(input, "subagent_type"), "description": s(input, "description"), "log": out.unwrap_or_default(), "actions": [] }),
        _ => json!({ "type": "unknown", "input": input, "output": out.map(Value::String).unwrap_or(Value::Null) }),
    }
}

// Event shapes follow plan section 5 and are unverified against a real OpenCode (plan section 12, items 3 and 14).
#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::Sample;
    use serde_json::{json, Value};

    const SID: &str = "ses_1";

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    fn ev(kind: &str, props: Value) -> Value {
        json!({ "type": kind, "properties": props })
    }
    fn busy(sid: &str) -> Value {
        ev("session.status", json!({ "sessionID": sid, "status": { "type": "busy" } }))
    }
    fn idle(sid: &str) -> Value {
        ev("session.idle", json!({ "sessionID": sid }))
    }
    fn role(sid: &str, mid: &str, role: &str) -> Value {
        ev("message.updated", json!({ "info": { "id": mid, "sessionID": sid, "role": role, "providerID": "prov", "modelID": "mod" } }))
    }
    fn part(sid: &str, mid: &str, pid: &str, kind: &str, extra: Value) -> Value {
        let mut p = json!({ "id": pid, "sessionID": sid, "messageID": mid, "type": kind });
        for (k, v) in extra.as_object().unwrap() {
            p[k] = v.clone();
        }
        ev("message.part.updated", json!({ "part": p }))
    }
    fn text(mid: &str, pid: &str, t: &str) -> Value {
        part(SID, mid, pid, "text", json!({ "text": t }))
    }
    fn delta(mid: &str, pid: &str, d: &str) -> Value {
        ev("message.part.delta", json!({ "sessionID": SID, "messageID": mid, "partID": pid, "field": "text", "delta": d }))
    }
    fn tool(call: &str, status: &str, output: Option<&str>, error: Option<&str>) -> Value {
        part(SID, "m1", &format!("prt_{call}"), "tool", json!({ "callID": call, "tool": "bash", "state": { "status": status, "input": { "command": "ls" }, "output": output, "error": error } }))
    }
    fn finish(pid: &str, tokens: Value, cost: Option<f64>) -> Value {
        let mut extra = json!({ "tokens": tokens });
        if let Some(c) = cost {
            extra["cost"] = json!(c);
        }
        part(SID, "m1", pid, "step-finish", extra)
    }
    fn asked(sid: &str, id: &str, permission: &str, patterns: &[&str], command: Option<&str>) -> Value {
        let metadata = command.map(|c| json!({ "command": c })).unwrap_or_else(|| json!({}));
        ev("permission.asked", json!({ "id": id, "sessionID": sid, "permission": permission, "patterns": patterns, "metadata": metadata }))
    }
    fn error(sid: &str, name: &str, data: Value) -> Value {
        ev("session.error", json!({ "sessionID": sid, "error": { "name": name, "data": data } }))
    }

    fn tracker() -> Tracker {
        Tracker::new(SID, 1_000, "prov/mod", false)
    }
    fn bypass_tracker() -> Tracker {
        Tracker::new(SID, 1_000, "prov/mod", true)
    }

    /// A tracker that already knows message `m1` is the assistant's, so its parts are not stashed.
    fn ready() -> Tracker {
        let mut t = tracker();
        t.apply(&role(SID, "m1", "assistant"));
        t
    }

    fn kind(s: &Step) -> &'static str {
        match s {
            Step::Busy => "busy",
            Step::Timeline(_) => "timeline",
            Step::Spend(_) => "spend",
            Step::Permission(_) => "permission",
            Step::Reply { .. } => "reply",
            Step::Idle => "idle",
            Step::Failed(_) => "failed",
            Step::Aborted => "aborted",
        }
    }
    fn kinds(steps: &[Step]) -> Vec<&'static str> {
        steps.iter().map(kind).collect()
    }
    fn texts(steps: &[Step], item_type: &str) -> Vec<String> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Timeline(v) if v["type"] == item_type => v["text"].as_str().map(String::from),
                _ => None,
            })
            .collect()
    }
    fn spend(steps: &[Step]) -> Vec<(String, crate::usage::Counters)> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Spend(Sample::Step { model, counters }) => Some((model.clone(), *counters)),
                _ => None,
            })
            .collect()
    }
    fn is_terminal(s: &Step) -> bool {
        matches!(s, Step::Idle | Step::Failed(_) | Step::Aborted)
    }

    // ---- text and reasoning (AC 28, invariant 1) ----

    #[test]
    fn text_updates_emit_only_new_suffix() {
        let mut t = ready();
        let mut got = Vec::new();
        for e in [text("m1", "p", "He"), text("m1", "p", "Hello"), delta("m1", "p", " wor"), text("m1", "p", "Hello wor"), text("m1", "p", "Hello wor")] {
            got.extend(texts(&t.apply(&e), "assistant_message"));
        }
        assert_eq!(got, ["He", "llo", " wor"]);
    }

    #[test]
    fn text_items_have_exactly_two_keys_so_the_manager_merges_them() {
        let steps = ready().apply(&text("m1", "p", "x"));
        let Step::Timeline(v) = &steps[0] else { panic!("{:?}", kinds(&steps)) };
        assert_eq!(v.as_object().unwrap().len(), 2, "{v}");
    }

    #[test]
    fn multibyte_text_is_cut_on_character_boundaries() {
        for (first, second, third) in [("\u{65e5}", "\u{65e5}\u{672c}", "\u{65e5}\u{672c}\u{8a9e}"), ("\u{1f600}", "\u{1f600}\u{1f600}", "\u{1f600}\u{1f600}!"), ("e", "e\u{301}", "e\u{301}x")] {
            let mut t = ready();
            let mut got = String::new();
            for e in [text("m1", "p", first), text("m1", "p", second), text("m1", "p", third)] {
                got += &texts(&t.apply(&e), "assistant_message").concat();
            }
            assert_eq!(got, third);
        }
        let mut t = ready();
        let mut got = String::new();
        for e in [delta("m1", "p", "\u{65e5}\u{672c}"), text("m1", "p", "\u{65e5}\u{672c}\u{8a9e}")] {
            got += &texts(&t.apply(&e), "assistant_message").concat();
        }
        assert_eq!(got, "\u{65e5}\u{672c}\u{8a9e}", "a delta moves the emitted length, the final update adds the rest");
    }

    #[test]
    fn rewritten_or_shorter_text_resets_without_panic_or_emission() {
        for (first, second) in [("\u{65e5}\u{672c}", "X\u{65e5}\u{672c}\u{8a9e}"), ("Hello", "Hell"), ("Hello", "Jello"), ("\u{65e5}\u{672c}\u{8a9e}", "\u{65e5}"), ("\u{1f600}x", "\u{1f601}x")] {
            let mut t = ready();
            t.apply(&text("m1", "p", first));
            assert!(texts(&t.apply(&text("m1", "p", second)), "assistant_message").is_empty(), "{first} -> {second}");
        }
        let mut t = ready();
        t.apply(&delta("m1", "p", "\u{e9}"));
        assert!(texts(&t.apply(&text("m1", "p", "\u{65e5}\u{672c}\u{8a9e}")), "assistant_message").is_empty(), "no common prefix with the delta text");
    }

    #[test]
    fn any_partition_of_a_text_emits_the_final_text() {
        let pool: Vec<char> = "ab Z\n\u{e9}\u{301}\u{65e5}\u{672c}\u{1f600}\u{202e}\u{5d0}".chars().collect();
        let mut seed = 99u64;
        for _ in 0..400 {
            let full: Vec<char> = (0..1 + xorshift(&mut seed) % 30).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect();
            for field in ["assistant_message", "reasoning"] {
                let part_kind = if field == "reasoning" { "reasoning" } else { "text" };
                let mut t = ready();
                let mut got = String::new();
                let mut at = 0;
                while at < full.len() {
                    let next = (at + 1 + (xorshift(&mut seed) % 5) as usize).min(full.len());
                    let so_far: String = full[..next].iter().collect();
                    let piece: String = full[at..next].iter().collect();
                    let update = part(SID, "m1", "p", part_kind, json!({ "text": so_far }));
                    let event = if xorshift(&mut seed) % 2 == 0 || field == "reasoning" { update.clone() } else { delta("m1", "p", &piece) };
                    got += &texts(&t.apply(&event), field).concat();
                    if xorshift(&mut seed) % 3 == 0 {
                        got += &texts(&t.apply(&update), field).concat();
                    }
                    at = next;
                }
                let last: String = full.iter().collect();
                got += &texts(&t.apply(&part(SID, "m1", "p", part_kind, json!({ "text": last }))), field).concat();
                assert_eq!(got, full.iter().collect::<String>(), "{field}");
            }
        }
    }

    #[test]
    fn user_text_never_becomes_assistant_text() {
        let mut t = tracker();
        t.apply(&role(SID, "u1", "user"));
        assert!(t.apply(&text("u1", "pu", "the prompt")).is_empty());
        assert!(t.apply(&text("m9", "pu2", "before its role")).is_empty(), "stashed until the role is known");
        let flushed = texts(&t.apply(&role(SID, "m9", "assistant")), "assistant_message");
        assert_eq!(flushed, ["before its role"]);
        t.apply(&text("m8", "pu3", "stashed user text"));
        assert!(texts(&t.apply(&role(SID, "m8", "user")), "assistant_message").is_empty(), "dropped when the role is user");
    }

    #[test]
    fn synthetic_and_ignored_text_is_not_shown() {
        let mut t = ready();
        assert!(t.apply(&part(SID, "m1", "s", "text", json!({ "text": "x", "synthetic": true }))).is_empty());
        assert!(t.apply(&part(SID, "m1", "i", "text", json!({ "text": "x", "ignored": true }))).is_empty());
    }

    #[test]
    fn the_stash_is_bounded() {
        let mut t = tracker();
        for i in 0..100 {
            t.apply(&text(&format!("m{i}"), &format!("p{i}"), &format!("t{i}")));
        }
        let flushed = (0..100).filter(|i| !t.apply(&role(SID, &format!("m{i}"), "assistant")).is_empty()).count();
        assert_eq!(flushed, 64, "at most 64 messages are kept, the oldest dropped");
        let mut t = tracker();
        for p in 0..100 {
            t.apply(&text("m0", &format!("p{p}"), "x"));
        }
        assert!(t.apply(&role(SID, "m0", "assistant")).len() <= 32, "32 parts per message");
    }

    #[test]
    fn per_turn_maps_are_bounded_and_recent_entries_still_dedupe() {
        let mut t = ready();
        for i in 0..1000 {
            t.apply(&text("m1", &format!("p{i}"), "x"));
            t.apply(&tool(&format!("c{i}"), "completed", Some("o"), None));
            t.apply(&finish(&format!("s{i}"), json!({ "input": 1 }), Some(0.0)));
        }
        assert!(texts(&t.apply(&text("m1", "p999", "x")), "assistant_message").is_empty());
        assert!(spend(&t.apply(&finish("s999", json!({ "input": 1 }), Some(0.0)))).is_empty());
    }

    // ---- tools (AC 29) ----

    #[test]
    fn tool_parts_update_one_row() {
        let mut t = ready();
        let running = t.apply(&tool("call_1", "running", None, None));
        let done = t.apply(&tool("call_1", "completed", Some("file.txt"), None));
        let repeat = t.apply(&tool("call_1", "completed", Some("file.txt"), None));
        let item = |s: &[Step]| match &s[0] {
            Step::Timeline(v) => v.clone(),
            _ => panic!("{:?}", kinds(s)),
        };
        assert_eq!((item(&running)["callId"].as_str(), item(&running)["status"].as_str()), (Some("call_1"), Some("running")));
        assert_eq!((item(&done)["callId"].as_str(), item(&done)["status"].as_str()), (Some("call_1"), Some("completed")));
        assert_eq!(item(&done)["type"], "tool_call");
        assert!(repeat.is_empty(), "an unchanged status emits nothing");
        let pending = ready().apply(&tool("c2", "pending", None, None));
        assert_eq!(item(&pending)["status"], "running");
    }

    #[test]
    fn a_failed_tool_carries_its_message() {
        let steps = ready().apply(&tool("c", "error", None, Some("permission denied")));
        let Step::Timeline(v) = &steps[0] else { panic!() };
        assert_eq!((v["status"].as_str(), v["error"].as_str()), (Some("failed"), Some("permission denied")));
    }

    #[test]
    fn an_open_tool_is_closed_when_the_session_goes_idle() {
        let mut t = ready();
        t.apply(&busy(SID));
        t.apply(&tool("left_open", "running", None, None));
        let steps = t.apply(&idle(SID));
        assert_eq!(*kinds(&steps).last().unwrap(), "idle");
        assert!(steps.iter().any(|s| matches!(s, Step::Timeline(v) if v["callId"] == "left_open" && v["status"] != "running")), "{:?}", kinds(&steps));
        assert!(t.close_open_tools().is_empty(), "nothing left to close");
    }

    #[test]
    fn tool_detail_maps_names_and_clips_output() {
        for (name, want) in [("bash", "shell"), ("read", "read"), ("edit", "edit"), ("write", "write"), ("grep", "search"), ("glob", "search"), ("webfetch", "fetch"), ("task", "sub_agent"), ("mystery", "unknown")] {
            let detail = tool_detail(name, &json!({ "command": "ls", "filePath": "a.txt", "pattern": "x", "url": "https://e.x", "oldString": "a", "newString": "b", "content": "c" }), Some("out"));
            assert_eq!(detail["type"], want, "{name}: {detail}");
        }
        let big = "x".repeat(100_000);
        let detail = tool_detail("bash", &json!({ "command": "ls" }), Some(&big));
        assert_eq!(detail["output"].as_str().unwrap(), crate::providers::tools::clip(&big));
        let _ = tool_detail("bash", &Value::Null, None);
        let _ = tool_detail("edit", &json!("not an object"), Some(""));
    }

    // ---- lifecycle (AC 30, 34) ----

    #[test]
    fn busy_then_idle_once() {
        let mut t = tracker();
        assert_eq!(kinds(&t.apply(&busy(SID))), ["busy"]);
        assert!(t.busy_seen());
        assert!(t.apply(&busy(SID)).is_empty(), "a second busy adds nothing");
        assert_eq!(kinds(&t.apply(&idle(SID))), ["idle"]);
        assert!(t.apply(&idle(SID)).is_empty());
    }

    #[test]
    fn idle_before_busy_is_ignored() {
        let mut t = tracker();
        assert!(t.apply(&idle(SID)).is_empty(), "a late idle of the previous turn");
        assert!(!t.busy_seen());
        assert_eq!(kinds(&t.apply(&busy(SID))), ["busy"]);
    }

    #[test]
    fn status_idle_is_the_same_as_session_idle_and_assistant_activity_counts_as_busy() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&ev("session.status", json!({ "sessionID": SID, "status": { "type": "idle" } })));
        assert_eq!(kinds(&steps), ["idle"]);
        let mut t = ready();
        t.apply(&text("m1", "p", "hi"));
        assert_eq!(kinds(&t.apply(&idle(SID))), ["idle"], "activity without a busy event still ends the turn");
    }

    #[test]
    fn retry_status_is_a_warning_notification() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&ev("session.status", json!({ "sessionID": SID, "status": { "type": "retry", "message": "slow down", "attempt": 2 } })));
        assert_eq!(kinds(&steps), ["timeline"]);
        let Step::Timeline(v) = &steps[0] else { panic!() };
        assert!(v.to_string().contains("OpenCode is retrying: slow down") && v.to_string().contains("warning"), "{v}");
    }

    #[test]
    fn ignored_event_types_give_nothing() {
        let mut t = ready();
        for kind in ["server.heartbeat", "session.updated", "session.diff", "file.edited", "lsp.updated", "todo.updated", "message.part.removed", "permission.replied", "no.such.event"] {
            assert!(t.apply(&ev(kind, json!({ "sessionID": SID }))).is_empty(), "{kind}");
        }
        for k in ["step-start", "file", "snapshot", "patch", "agent", "compaction", "retry"] {
            assert!(t.apply(&part(SID, "m1", &format!("x{k}"), k, json!({}))).is_empty(), "{k}");
        }
    }

    #[test]
    fn session_error_fails_with_text_unchanged() {
        for (event, want) in [
            (error(SID, "ProviderError", json!({ "message": "rate limit exceeded: try later" })), "rate limit exceeded: try later"),
            (ev("session.error", json!({ "sessionID": SID, "error": { "name": "X", "message": "plain message" } })), "plain message"),
            (ev("session.error", json!({ "sessionID": SID, "error": { "name": "OnlyName" } })), "OnlyName"),
        ] {
            let mut t = tracker();
            t.apply(&busy(SID));
            match t.apply(&event).as_slice() {
                [Step::Failed(text)] => assert_eq!(text, want),
                other => panic!("{:?}", kinds(other)),
            }
        }
        let mut t = tracker();
        t.apply(&busy(SID));
        assert_eq!(kinds(&t.apply(&error(SID, "MessageAbortedError", json!({ "message": "aborted" })))), ["aborted"]);
        assert!(tracker().apply(&ev("session.error", json!({ "error": { "name": "NoSession" } }))).is_empty(), "no session id: ignored");
    }

    #[test]
    fn a_terminal_step_is_final() {
        let events = [busy(SID), text("m1", "p", "hi"), idle(SID), error(SID, "E", json!({ "message": "m" })), error(SID, "MessageAbortedError", json!({})), idle(SID), busy(SID)];
        let mut seed = 5u64;
        for _ in 0..500 {
            let mut t = ready();
            let mut ended = false;
            let mut terminals = 0;
            for _ in 0..8 {
                let steps = t.apply(&events[(xorshift(&mut seed) % events.len() as u64) as usize]);
                assert!(!(ended && !steps.is_empty()), "nothing follows a terminal step: {:?}", kinds(&steps));
                for s in &steps {
                    if is_terminal(s) {
                        terminals += 1;
                        ended = true;
                    }
                }
            }
            assert!(terminals <= 1);
        }
    }

    // ---- sessions (AC 31, invariant 6) ----

    #[test]
    fn other_sessions_are_ignored() {
        let mut t = ready();
        t.apply(&busy(SID));
        let foreign = [
            busy("ses_2"),
            idle("ses_2"),
            role("ses_2", "m1", "assistant"),
            part("ses_2", "m1", "p", "text", json!({ "text": "x" })),
            asked("ses_2", "per_1", "bash", &["ls"], Some("ls")),
            error("ses_2", "E", json!({ "message": "m" })),
            part("ses_2", "m1", "s", "step-finish", json!({ "tokens": { "input": 5 } })),
        ];
        let mut seed = 3u64;
        for _ in 0..200 {
            let e = &foreign[(xorshift(&mut seed) % foreign.len() as u64) as usize];
            assert!(t.apply(e).is_empty());
        }
        assert!(bypass_tracker().apply(&asked("ses_2", "per_1", "bash", &["ls"], Some("ls"))).is_empty(), "no reply for a foreign request even in bypass");
    }

    #[test]
    fn unwrap_event_returns_the_envelope_directory() {
        let plain = ev("session.idle", json!({}));
        let (event, dir) = unwrap_event(&plain);
        assert_eq!((event["type"].as_str(), dir), (Some("session.idle"), None));
        let wrapped = json!({ "directory": "/work/a", "payload": plain });
        let (event, dir) = unwrap_event(&wrapped);
        assert_eq!((event["type"].as_str(), dir), (Some("session.idle"), Some("/work/a")));
        assert_eq!(session_of(&ev("session.idle", json!({ "sessionID": "ses_9" }))), Some("ses_9"));
        assert_eq!(session_of(&role("ses_9", "m", "user")), Some("ses_9"));
        assert_eq!(session_of(&text("m", "p", "x")), Some(SID));
        assert_eq!(session_of(&ev("server.heartbeat", json!({}))), None);
        assert!(is_connected(&ev("server.connected", json!({}))) && !is_connected(&idle(SID)));
    }

    #[test]
    fn unknown_shapes_never_panic() {
        let values = [
            Value::Null,
            json!(1),
            json!("s"),
            json!([]),
            json!({}),
            json!({ "sessionID": 5 }),
            json!({ "part": "x" }),
            json!({ "part": { "type": 7 } }),
            json!({ "info": [] }),
            json!({ "sessionID": SID, "status": "busy" }),
            json!({ "sessionID": SID, "error": "text" }),
            json!({ "sessionID": SID, "part": { "type": "step-finish", "tokens": "many", "cost": "free" } }),
        ];
        let kinds_list = ["session.status", "session.idle", "session.error", "message.updated", "message.part.updated", "message.part.delta", "permission.asked", "server.connected"];
        for k in kinds_list {
            for v in &values {
                let mut t = tracker();
                let _ = t.apply(&json!({ "type": k, "properties": v }));
                let _ = t.apply(&json!({ "type": k }));
                let _ = t.apply(v);
                let _ = t.apply_messages(v);
            }
        }
    }

    // ---- reconcile after a stream gap ----

    #[test]
    fn apply_messages_fills_gaps_without_repeating() {
        let messages = |t: &str| {
            json!([
                { "info": { "id": "m1", "sessionID": SID, "role": "user" }, "parts": [{ "id": "u", "type": "text", "text": "prompt" }] },
                { "info": { "id": "m2", "sessionID": SID, "role": "assistant", "providerID": "prov", "modelID": "mod" },
                  "parts": [{ "id": "p", "sessionID": SID, "messageID": "m2", "type": "text", "text": t },
                            { "id": "s", "sessionID": SID, "messageID": "m2", "type": "step-finish", "tokens": { "input": 4, "output": 1 }, "cost": 0.5 }] }
            ])
        };
        let mut t = tracker();
        t.apply(&busy(SID));
        let first = t.apply_messages(&messages("Hello"));
        assert_eq!(texts(&first, "assistant_message"), ["Hello"]);
        assert_eq!(spend(&first).len(), 1);
        let again = t.apply_messages(&messages("Hello"));
        assert!(texts(&again, "assistant_message").is_empty() && spend(&again).is_empty(), "nothing repeats");
        assert_eq!(texts(&t.apply_messages(&messages("Hello!")), "assistant_message"), ["!"]);
        assert!(spend(&t.apply(&finish("s", json!({ "input": 4, "output": 1 }), Some(0.5)))).is_empty(), "the part id was already booked");
    }

    #[test]
    fn apply_messages_skips_the_parts_of_earlier_turns() {
        let earlier = |id: &str| {
            json!({ "info": { "id": id, "sessionID": SID, "role": "assistant", "time": { "created": 1 } },
                    "parts": [{ "id": "old-s", "sessionID": SID, "messageID": id, "type": "step-finish", "tokens": { "input": 9, "output": 9 }, "cost": 9.0 },
                              { "id": "old-t", "sessionID": SID, "messageID": id, "type": "tool", "callID": "old", "tool": "bash", "state": { "status": "completed", "input": {}, "output": "x" } }] })
        };
        let current = json!({ "info": { "id": "m9", "sessionID": SID, "role": "assistant", "time": { "created": 100_000 }, "providerID": "prov", "modelID": "mod" },
            "parts": [{ "id": "s", "sessionID": SID, "messageID": "m9", "type": "step-finish", "tokens": { "input": 4, "output": 1 }, "cost": 0.5 }] });
        let mut t = Tracker::new(SID, 100_000, "prov/mod", false);
        t.apply(&busy(SID));
        let steps = t.apply_messages(&json!([earlier("m1"), current]));
        let got = spend(&steps);
        assert_eq!(got.len(), 1, "{steps:?}");
        assert_eq!(got[0].1.input, 4);
        assert!(!steps.iter().any(|s| matches!(s, Step::Timeline(_))), "an old tool row is not replayed");
    }

    // ---- usage (AC 39-42, invariant 2) ----

    fn tokens(i: u64, o: u64, r: u64, cr: u64, cw: u64) -> Value {
        json!({ "input": i, "output": o, "reasoning": r, "cache": { "read": cr, "write": cw } })
    }

    #[test]
    fn step_finish_books_every_counter_and_adds_reasoning_to_output() {
        let mut t = ready();
        let got = spend(&t.apply(&finish("s1", tokens(100, 20, 5, 10, 3), Some(0.25))));
        let (model, c) = &got[0];
        assert_eq!(model, "prov/mod");
        assert_eq!((c.input, c.cached, c.cache_write, c.output), (100, 10, 3, 25));
        assert_eq!((c.cost, c.unpriced), (0.25, 0));
    }

    #[test]
    fn step_finish_dedupes_by_part_id() {
        let mut t = ready();
        assert_eq!(spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(1.0)))).len(), 1);
        assert!(spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(1.0)))).is_empty());
        assert_eq!(spend(&t.apply(&finish("s2", tokens(1, 1, 0, 0, 0), Some(1.0)))).len(), 1);
    }

    #[test]
    fn step_finish_missing_fields_count_as_zero() {
        let mut t = ready();
        let got = spend(&t.apply(&finish("s1", json!({ "input": 7 }), None)));
        let c = got[0].1;
        assert_eq!((c.input, c.cached, c.cache_write, c.output, c.cost), (7, 0, 0, 0, 0.0));
        assert_eq!(c.unpriced, c.tokens(), "no cost reported: the tokens are unpriced");
        for (i, odd) in [json!({}), Value::Null, json!({ "input": "many", "cache": "none" }), json!({ "input": -3, "output": 1.5 })].into_iter().enumerate() {
            let _ = t.apply(&part(SID, "m1", &format!("odd{i}"), "step-finish", json!({ "tokens": odd })));
        }
    }

    #[test]
    fn a_reported_zero_cost_is_not_unpriced() {
        let got = spend(&ready().apply(&finish("s1", tokens(5, 5, 0, 0, 0), Some(0.0))));
        assert_eq!((got[0].1.cost, got[0].1.unpriced), (0.0, 0));
    }

    #[test]
    fn step_model_falls_back_to_the_turn_model() {
        let mut t = Tracker::new(SID, 0, "fallback/model", false);
        let got = spend(&t.apply(&finish("s1", tokens(1, 1, 0, 0, 0), Some(0.0))));
        assert_eq!(got[0].0, "fallback/model");
    }

    #[test]
    fn booked_totals_equal_the_distinct_parts_in_any_order_with_repeats() {
        let mut seed = 21u64;
        for _ in 0..200 {
            let parts: Vec<(String, u64, u64, f64)> = (0..1 + xorshift(&mut seed) % 8).map(|i| (format!("s{i}"), xorshift(&mut seed) % 1000, xorshift(&mut seed) % 100, (xorshift(&mut seed) % 50) as f64 / 8.0)).collect();
            let mut sequence: Vec<usize> = (0..parts.len()).collect();
            sequence.extend((0..parts.len() * 2).map(|_| (xorshift(&mut seed) % parts.len() as u64) as usize));
            for i in (1..sequence.len()).rev() {
                sequence.swap(i, (xorshift(&mut seed) % (i as u64 + 1)) as usize);
            }
            let mut t = ready();
            let (mut tokens_sum, mut cost_sum) = (0u64, 0.0f64);
            for i in sequence {
                let (id, input, output, cost) = &parts[i];
                for (_, c) in spend(&t.apply(&finish(id, json!({ "input": input, "output": output }), Some(*cost)))) {
                    tokens_sum += c.tokens();
                    cost_sum += c.cost;
                }
            }
            let want_tokens: u64 = parts.iter().map(|p| p.1 + p.2).sum();
            let want_cost: f64 = parts.iter().map(|p| p.3).sum();
            assert_eq!(tokens_sum, want_tokens);
            assert!((cost_sum - want_cost).abs() < 1e-9, "{cost_sum} vs {want_cost}");
        }
    }

    // ---- permissions (AC 36, 50, invariants 14 and 15) ----

    #[test]
    fn permission_asked_prompts_in_a_normal_mode() {
        let mut t = tracker();
        t.apply(&busy(SID));
        let steps = t.apply(&asked(SID, "per_abc", "bash", &["echo hi"], Some("echo hi")));
        let [Step::Permission(ask)] = steps.as_slice() else { panic!("{:?}", kinds(&steps)) };
        assert_eq!(ask.request_id, "per_abc");
        let r = &ask.request;
        assert!(r["id"].as_str().unwrap().starts_with("perm-"), "{r}");
        assert_eq!((r["provider"].as_str(), r["name"].as_str(), r["kind"].as_str()), (Some("opencode"), Some("bash"), Some("tool")));
        assert_eq!(r["detail"]["type"], "shell");
        assert!(r["detail"]["command"].as_str().unwrap().contains("echo hi"));
        let other = tracker().apply(&asked(SID, "per_r", "read", &["src/**"], None));
        let [Step::Permission(ask)] = other.as_slice() else { panic!() };
        assert_eq!(ask.request["detail"]["type"], "plain_text");
    }

    #[test]
    fn bypass_answers_once_without_a_prompt() {
        let steps = bypass_tracker().apply(&asked(SID, "per_abc", "bash", &["echo hi"], Some("echo hi")));
        match steps.as_slice() {
            [Step::Reply { request_id, reply }] => assert_eq!((request_id.as_str(), *reply), ("per_abc", "once")),
            other => panic!("{:?}", kinds(other)),
        }
    }

    #[test]
    fn permission_rejects_what_the_guard_names_in_every_mode() {
        let cases: [(&str, &str, Option<&str>); 7] = [
            ("bash", "cat ~/.local/share/opencode/auth.json", Some("cat ~/.local/share/opencode/auth.json")),
            ("read", "/home/u/.local/share/opencode/auth.json", None),
            ("read", "/data/xdg/opencode/auth.json", None),
            ("bash", "echo $PASEO_PASSWORD", Some("echo $PASEO_PASSWORD")),
            ("bash", "printenv", Some("printenv")),
            ("read", "/home/u/.ssh/id_rsa", None),
            ("bash", "cat /proc/self/environ", Some("cat /proc/self/environ")),
        ];
        for bypass in [false, true] {
            for (permission, pattern, command) in cases {
                let mut t = Tracker::new(SID, 0, "p/m", bypass);
                t.apply(&busy(SID));
                match t.apply(&asked(SID, "per_x", permission, &[pattern], command)).as_slice() {
                    [Step::Reply { reply, .. }] => assert_eq!(*reply, "reject", "{pattern} bypass={bypass}"),
                    other => panic!("{pattern} bypass={bypass}: {:?}", kinds(other)),
                }
            }
        }
    }

    #[test]
    fn external_directory_and_doom_loop_are_rejected_in_bypass_and_asked_otherwise() {
        for permission in ["external_directory", "doom_loop"] {
            let rejected = Tracker::new(SID, 0, "p/m", true).apply(&asked(SID, "per_x", permission, &["/etc/*"], None));
            assert!(matches!(rejected.as_slice(), [Step::Reply { reply: "reject", .. }]), "{permission} in bypass");
            let asked_steps = Tracker::new(SID, 0, "p/m", false).apply(&asked(SID, "per_x", permission, &["/etc/*"], None));
            assert!(matches!(asked_steps.as_slice(), [Step::Permission(_)]), "{permission} outside bypass: {:?}", kinds(&asked_steps));
        }
    }

    #[test]
    fn a_symlink_to_the_auth_file_is_rejected() {
        let dir = std::env::temp_dir().join(format!("feiyi-oc-link-{}", crate::util::new_id()));
        let auth_dir = dir.join("xdg-data").join("opencode");
        let project = dir.join("project");
        std::fs::create_dir_all(&auth_dir).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(auth_dir.join("auth.json"), "{}").unwrap();
        std::os::unix::fs::symlink(auth_dir.join("auth.json"), project.join("notes.txt")).unwrap();
        std::fs::write(project.join("plain.txt"), "x").unwrap();
        let (cwd, state) = (project.to_str().unwrap(), "/home/u/.paseo-lite");
        for bypass in [false, true] {
            let p = |s: &str| vec![s.to_string()];
            assert!(matches!(permission_verdict("read", &p("notes.txt"), None, bypass, state, cwd), Verdict::Reject(_)), "relative link, bypass={bypass}");
            assert!(matches!(permission_verdict("read", &p(project.join("notes.txt").to_str().unwrap()), None, bypass, state, cwd), Verdict::Reject(_)), "absolute link, bypass={bypass}");
            assert!(!matches!(permission_verdict("read", &p("plain.txt"), None, bypass, state, cwd), Verdict::Reject(_)), "an ordinary file");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_link_at_the_git_root_is_caught_from_a_subdirectory_chat() {
        let dir = std::env::temp_dir().join(format!("feiyi-oc-root-{}", crate::util::new_id()));
        let auth_dir = dir.join("xdg-data").join("opencode");
        let (root, sub) = (dir.join("project"), dir.join("project").join("sub"));
        std::fs::create_dir_all(&auth_dir).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(auth_dir.join("auth.json"), "{}").unwrap();
        std::os::unix::fs::symlink(auth_dir.join("auth.json"), root.join("notes.txt")).unwrap();
        let (cwd, state) = (sub.to_str().unwrap(), "/home/u/.paseo-lite");
        let p = |s: &str| vec![s.to_string()];
        for permission in ["edit", "write", "read"] {
            assert!(matches!(permission_verdict(permission, &p("notes.txt"), None, true, state, cwd), Verdict::Reject(_)), "{permission} through the git root");
        }
        assert!(matches!(permission_verdict("edit", &p("new.txt"), None, true, state, cwd), Verdict::Allow), "a new file in an existing directory");
        assert!(matches!(permission_verdict("edit", &p("gone/new.txt"), None, true, state, cwd), Verdict::Reject(_)), "an edit that resolves nowhere");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dangling_link_to_a_secret_is_not_a_new_file() {
        let dir = std::env::temp_dir().join(format!("feiyi-oc-dangle-{}", crate::util::new_id()));
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        std::os::unix::fs::symlink(dir.join("xdg-data").join("opencode").join("auth.json"), project.join("notes.txt")).unwrap();
        let (cwd, state) = (project.to_str().unwrap(), "/home/u/.paseo-lite");
        let p = |s: &str| vec![s.to_string()];
        for bypass in [false, true] {
            assert!(matches!(permission_verdict("write", &p("notes.txt"), None, bypass, state, cwd), Verdict::Reject(_)), "dangling link, bypass={bypass}");
            assert!(!matches!(permission_verdict("write", &p("fresh.txt"), None, bypass, state, cwd), Verdict::Reject(_)), "a plain new file, bypass={bypass}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn permission_verdicts() {
        let state = "/home/u/.paseo-lite";
        let reject = |v: Verdict| matches!(v, Verdict::Reject(_));
        let p = |s: &str| vec![s.to_string()];
        assert!(matches!(permission_verdict("bash", &p("ls"), Some("ls"), false, state, ""), Verdict::Ask));
        assert!(matches!(permission_verdict("bash", &p("ls"), Some("ls"), true, state, ""), Verdict::Allow));
        assert!(matches!(permission_verdict("edit", &p("a.rs"), None, false, state, std::env::temp_dir().to_str().unwrap()), Verdict::Ask));
        assert!(reject(permission_verdict("external_directory", &p("/x"), None, true, state, "")));
        assert!(reject(permission_verdict("doom_loop", &[], None, true, state, "")));
        assert!(matches!(permission_verdict("external_directory", &p("/x"), None, false, state, ""), Verdict::Ask), "asked outside bypass");
        assert!(reject(permission_verdict("read", &p("/home/u/.paseo-lite/claude-mcp.json"), None, true, state, "")), "the state dir is secret");
        assert!(matches!(permission_verdict("read", &p("/home/u/.paseo-lite/roles/a.md"), None, true, state, ""), Verdict::Allow), "roles stay readable");
        assert!(matches!(permission_verdict("read", &p("opencode.json"), None, true, state, ""), Verdict::Allow), "a project opencode.json is not the auth file");
    }

    #[test]
    fn hostile_permission_ids_get_no_step() {
        let long = "a".repeat(65);
        for id in ["../x", "a/b", "a%2fb", "", "a b", long.as_str()] {
            for mut t in [tracker(), bypass_tracker()] {
                assert!(t.apply(&asked(SID, id, "bash", &["ls"], Some("ls"))).is_empty(), "{id:?}");
            }
        }
    }

    // ---- model list, cache, delivery ----

    #[test]
    fn split_model_first_slash_only() {
        assert_eq!(split_model("openrouter/anthropic/claude-x").unwrap(), ("openrouter".into(), "anthropic/claude-x".into()));
        assert_eq!(split_model("a/b").unwrap(), ("a".into(), "b".into()));
        for bad in ["", "noslash", "/model", "provider/"] {
            assert!(split_model(bad).is_err(), "{bad:?}");
        }
        let mut seed = 13u64;
        let pool: Vec<char> = "abc-_.:\u{e9}\u{65e5}\u{1f600} ".chars().collect();
        for _ in 0..500 {
            let mut make = |min: u64| -> String { (0..min + xorshift(&mut seed) % 6).map(|_| pool[(xorshift(&mut seed) % pool.len() as u64) as usize]).collect() };
            let (p, m) = (make(1), format!("{}/{}", make(1), make(0)));
            assert_eq!(split_model(&format!("{p}/{m}")).unwrap(), (p, m));
        }
    }

    // Fixture shapes are unverified: `models` as an object keyed by id and as an array.
    fn catalog() -> Value {
        json!({
            "all": [
                { "id": "anthropic", "name": "Anthropic", "source": "env", "models": { "claude-x": { "id": "claude-x", "name": "Claude X" }, "claude-a": { "id": "claude-a", "name": "Claude A" } } },
                { "id": "openrouter", "name": "OpenRouter", "source": "env", "models": [{ "id": "anthropic/claude-x", "name": "Claude X via OR" }] },
                { "id": "hosted", "name": "Hosted", "source": "api", "models": { "m": { "id": "m", "name": "M" } } },
                { "id": "idle", "name": "Idle", "source": "env", "models": { "z": { "id": "z", "name": "Z" } } }
            ],
            "connected": ["anthropic", "openrouter"]
        })
    }

    #[test]
    fn models_only_from_connected_or_api_sources() {
        let list = build_models(&catalog(), &json!({}));
        let all = list.as_array().unwrap();
        let ids: Vec<&str> = all.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
        for want in ["anthropic/claude-x", "anthropic/claude-a", "openrouter/anthropic/claude-x", "hosted/m"] {
            assert!(ids.contains(&want), "{want} in {ids:?}");
        }
        assert!(!ids.contains(&"idle/z"));
        assert_eq!(all[0]["provider"], "opencode");
        let labels: Vec<&str> = all.iter().map(|m| m["label"].as_str().unwrap()).collect();
        let mut sorted = labels.clone();
        sorted.sort_unstable();
        assert_eq!(labels, sorted, "sorted by label");
        let claude = all.iter().find(|m| m["id"] == "anthropic/claude-a").unwrap();
        assert_eq!(claude["label"], "Anthropic / Claude A");
        assert_eq!(all.iter().filter(|m| m["isDefault"] == true).count(), 1);
        assert!(all.iter().all(|m| m.get("thinkingOptions").is_none()));
    }

    #[test]
    fn the_config_model_is_the_default_else_the_first() {
        let list = build_models(&catalog(), &json!({ "model": "openrouter/anthropic/claude-x" }));
        let default = list.as_array().unwrap().iter().find(|m| m["isDefault"] == true).unwrap();
        assert_eq!(default["id"], "openrouter/anthropic/claude-x");
        let list = build_models(&catalog(), &json!({ "model": "gone/model" }));
        assert_eq!(list.as_array().unwrap().iter().filter(|m| m["isDefault"] == true).count(), 1);
        assert_eq!(list[0]["isDefault"], true, "the first when the config model is not listed");
    }

    #[test]
    fn empty_or_odd_catalogs_give_an_empty_list() {
        for v in [json!({}), Value::Null, json!({ "all": [], "connected": [] }), json!({ "all": "x" }), json!({ "all": [{ "id": "p" }], "connected": ["p"] }), json!([])] {
            assert_eq!(build_models(&v, &Value::Null), json!([]), "{v}");
        }
    }

    #[test]
    fn bad_cache_is_ignored() {
        let good = json!([{ "provider": "opencode", "id": "p/m", "label": "P / M", "description": "P", "isDefault": true }]);
        assert_eq!(parse_cache(good.to_string().as_bytes()).unwrap(), good);
        for bad in [&b""[..], b"{not json", b"[{\"id\":", b"{}", b"\"x\"", b"[1,2]", b"[{\"label\":\"no id\"}]", b"\x00\x01\x02", b"null"] {
            assert!(parse_cache(bad).is_none(), "{}", String::from_utf8_lossy(bad).escape_debug());
        }
    }

    #[test]
    fn delivered_checks_text_and_time() {
        let user = |text: &str, created: u64| json!({ "info": { "role": "user", "time": { "created": created } }, "parts": [{ "type": "text", "text": text }] });
        let messages = json!([user("older", 100), user("the prompt", 10_500)]);
        assert!(delivered(&messages, "the prompt", 10_000));
        assert!(!delivered(&messages, "never sent", 10_000));
        assert!(!delivered(&json!([user("the prompt", 100)]), "the prompt", 10_000), "same text from an earlier turn");
        assert!(!delivered(&json!({}), "x", 0) && !delivered(&Value::Null, "x", 0) && !delivered(&json!([]), "x", 0));
        assert!(!delivered(&json!([{ "info": { "role": "assistant", "time": { "created": 10_500 } }, "parts": [{ "type": "text", "text": "the prompt" }] }]), "the prompt", 10_000), "assistant text is not delivery");
    }
}
