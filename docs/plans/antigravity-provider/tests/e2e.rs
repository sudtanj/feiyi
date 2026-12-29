// Goes at the end of tests/e2e.rs, after `mod opencode_e2e` (plan section 10, step 6a).
// Paste order: this block, then the edits listed in tests/README.md under "Harness edits".
// Every test carries #[ignore = "test-first"]; remove the marker as each one passes.
// `fake_agy` keeps a plain #[ignore] for good: it is the fake's binary, run by the launcher script.

// ---------------------------------------------------------------------------
// Antigravity (fake `agy`, plan section 10)
// ---------------------------------------------------------------------------

/// Kills leftover fake-agy processes of a test directory (the fake, its `sleep`
/// grandchildren and any `--version` child) when a test fails half way. A pid
/// counts only when its environment mentions the test directory.
#[cfg(unix)]
fn reap_agy_children(dir: &std::path::Path) {
    let dir_text = dir.to_string_lossy().into_owned();
    for name in ["antigravity-pids", "agy-grandchildren", "agy-version-pids"] {
        let listed = std::fs::read_to_string(dir.join(name)).unwrap_or_default();
        for pid in listed.lines().filter_map(|l| l.trim().parse::<i32>().ok()) {
            let ours = std::fs::read(format!("/proc/{pid}/environ")).map(|e| String::from_utf8_lossy(&e).contains(&dir_text)).unwrap_or(false);
            if pid > 1 && ours {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
    }
}

/// Ignores SIGTERM for one second after it arrives, then exits. Shared by the fake agy
/// (`slow_term` flag) and the OpenCode fake (see tests/opencode_slow_stop.rs).
#[cfg(unix)]
fn install_slow_term() {
    static TERMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn on_term(_: libc::c_int) {
        TERMED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    unsafe { libc::signal(libc::SIGTERM, on_term as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    std::thread::spawn(|| {
        while !TERMED.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(1000));
        std::process::exit(0);
    });
}

/// The ACP agent the fake `agy` script execs into (this test binary). Does nothing
/// unless FAKE_AGY_ARGS is set, so `--ignored` runs stay harmless.
#[cfg(unix)]
#[test]
#[ignore]
fn fake_agy() {
    antigravity_e2e::serve_from_env();
}

#[cfg(unix)]
mod antigravity_e2e {
    use super::*;
    use std::collections::{HashMap, HashSet};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::io::FromRawFd;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};

    const MODEL: &str = "flash";
    /// Per prompt the fake adds this to its cumulative counters: input, output, thinking, cache read.
    const STEP: [u64; 4] = [1000, 100, 50, 200];
    /// What one STEP is worth in the ledger if thinking tokens count as output (ASSUMED, see README).
    const STEP_TOKENS: u64 = 1350;
    /// ASSUMED wording of the timeline notices; the engineer keeps the behaviour and edits these.
    const NOTICE_LOST: &str = "could not be restored";
    const NOTICE_CUT: &str = "cut off";
    const NOTICE_STALL: &str = "silent";
    /// ASSUMED pid file: `<home>/antigravity.pid`, the leader's pid in decimal.
    const AGY_PID_FILE: &str = "antigravity.pid";
    const SIGN_IN_HINT: &str = "agy login --no-browser";

    // ------------------------------------------------------------------
    // The fake agent: ACP JSON-RPC over stdio, one object per line.
    // stdin is read by a thread; replies go to fd 3 (the launcher script maps the
    // daemon's pipe to fd 3 so libtest's own stdout lines never reach the daemon).
    // Behaviour comes from FAKE_AGY_SCENARIO: a comma list of flags, `key=value` pairs
    // allowed. `delay@<method>=<ms>` and `silent@<method>` fire once per test directory.
    // ------------------------------------------------------------------

    struct Agy {
        flags: Vec<String>,
        dir: PathBuf,
        log: PathBuf,
        out: Option<std::fs::File>,
        rx: mpsc::Receiver<Value>,
        stop_reading: Arc<AtomicBool>,
        responses: HashMap<String, Value>,
        cancelled: HashSet<String>,
        hung: HashSet<String>,
        parked: Vec<(Value, String)>,
        cum: [u64; 4],
        first: Option<[u64; 4]>,
        prompts: u32,
        asks: i64,
        proc_idx: usize,
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64
    }

    fn append_log(log: &Path, line: &Value) {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
        let _ = writeln!(f, "{line}");
    }

    pub fn serve_from_env() {
        let Ok(args) = std::env::var("FAKE_AGY_ARGS") else { return };
        let scenario = std::env::var("FAKE_AGY_SCENARIO").unwrap_or_default();
        let log = PathBuf::from(std::env::var("FAKE_AGY_LOG").expect("FAKE_AGY_LOG"));
        let (tx, rx) = mpsc::channel();
        let stop_reading = Arc::new(AtomicBool::new(false));
        let dir = log.parent().unwrap().to_path_buf();
        let proc_idx = std::fs::read_to_string(dir.join("agy-spawns")).unwrap_or_default().lines().count();
        let mut agy = Agy {
            flags: scenario.split(',').filter(|f| !f.is_empty()).map(String::from).collect(),
            dir,
            log: log.clone(),
            out: Some(unsafe { std::fs::File::from_raw_fd(3) }),
            rx,
            stop_reading: stop_reading.clone(),
            responses: HashMap::new(),
            cancelled: HashSet::new(),
            hung: HashSet::new(),
            parked: Vec::new(),
            cum: [0; 4],
            first: None,
            prompts: 0,
            asks: 0,
            proc_idx,
        };
        if agy.flag("slow_term") {
            install_slow_term();
        }
        if args.split_whitespace().next() == Some("--version") {
            agy.version();
            return;
        }
        if agy.flag("usage_restart") && proc_idx == 2 {
            agy.first = match agy.val("p2").as_deref() {
                Some("lower") => Some([500, 50, 25, 100]),
                Some("higher") => Some([1500, 150, 75, 300]),
                _ => Some(STEP),
            };
        }
        reader(tx, log, stop_reading);
        loop {
            let Some(msg) = agy.next_msg() else { return };
            agy.handle(msg);
        }
    }

    /// stdin is polled so `perm_reply_fails` can really close the read end of the pipe.
    fn reader(tx: mpsc::Sender<Value>, log: PathBuf, stop: Arc<AtomicBool>) {
        std::thread::spawn(move || {
            let mut buf: Vec<u8> = Vec::new();
            let mut chunk = vec![0u8; 65536];
            loop {
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                let mut p = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
                if unsafe { libc::poll(&mut p, 1, 50) } <= 0 {
                    continue;
                }
                let n = unsafe { libc::read(0, chunk.as_mut_ptr() as *mut libc::c_void, chunk.len()) };
                if n <= 0 {
                    return;
                }
                buf.extend_from_slice(&chunk[..n as usize]);
                while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                        let mut logged = v.clone();
                        logged["t"] = json!(now_ms());
                        append_log(&log, &logged);
                        let _ = tx.send(v);
                    }
                }
            }
        });
    }

    impl Agy {
        fn flag(&self, k: &str) -> bool {
            self.flags.iter().any(|f| f == k)
        }

        fn val(&self, k: &str) -> Option<String> {
            self.flags.iter().find_map(|f| f.strip_prefix(k).and_then(|r| r.strip_prefix('=')).map(String::from))
        }

        fn once(&self, key: &str) -> bool {
            let p = self.dir.join(format!("agy-once-{}", key.replace('/', "_")));
            if p.exists() {
                return false;
            }
            std::fs::write(p, "x").unwrap();
            true
        }

        fn counter(&self, name: &str) -> usize {
            let p = self.dir.join(name);
            let n = std::fs::read_to_string(&p).ok().and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(0) + 1;
            std::fs::write(p, n.to_string()).unwrap();
            n
        }

        fn log_out(&self, mut v: Value) {
            v["t"] = json!(now_ms());
            append_log(&self.log, &v);
        }

        fn put_text(&mut self, s: &str) {
            use std::io::Write as _;
            let Some(out) = self.out.as_mut() else { return };
            if writeln!(out, "{s}").and_then(|_| out.flush()).is_err() {
                std::process::exit(0);
            }
        }

        fn put(&mut self, v: Value) {
            self.put_text(&v.to_string());
        }

        fn reply(&mut self, id: &Value, result: Value) {
            self.put(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
        }

        fn reply_err(&mut self, id: &Value, code: i64, message: &str, data: Option<Value>) {
            let mut error = json!({ "code": code, "message": message });
            if let Some(d) = data {
                error["data"] = d;
            }
            self.put(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
        }

        fn update(&mut self, sid: &str, update: Value) {
            self.put(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": sid, "update": update } }));
        }

        fn chunk(&mut self, sid: &str, text: &str) {
            self.update(sid, json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": text } }));
        }

        fn thought(&mut self, sid: &str, text: &str) {
            self.update(sid, json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": text } }));
        }

        fn next_msg(&mut self) -> Option<Value> {
            self.rx.recv().ok()
        }

        /// Handles incoming messages until `done` or `limit`. Returns whether `done` held.
        fn pump(&mut self, limit: Duration, done: impl Fn(&Agy) -> bool) -> bool {
            let end = Instant::now() + limit;
            loop {
                if done(self) {
                    return true;
                }
                let now = Instant::now();
                if now >= end {
                    return false;
                }
                match self.rx.recv_timeout((end - now).min(Duration::from_millis(50))) {
                    Ok(m) => self.handle(m),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => std::process::exit(0),
                }
            }
        }

        fn maybe_delay(&self, method: &str) {
            if let Some(ms) = self.val(&format!("delay@{method}")).and_then(|v| v.parse::<u64>().ok()) {
                if self.once(&format!("delay-{method}")) {
                    std::thread::sleep(Duration::from_millis(ms));
                }
            }
        }

        fn version(&mut self) {
            self.maybe_delay("--version");
            self.log_out(json!({ "out": "version" }));
            let text = if self.flag("version_garbage") { "no version here".to_string() } else { self.val("version").unwrap_or_else(|| "1.5.1".into()) };
            self.put_text(&text);
        }

        fn start_mode(&self) -> &'static str {
            if self.flag("allow_all_default") {
                "allow-all"
            } else {
                "default"
            }
        }

        fn handle(&mut self, msg: Value) {
            let method = msg["method"].as_str().unwrap_or("").to_string();
            let id = msg.get("id").cloned();
            if method.is_empty() {
                if let Some(id) = id {
                    self.responses.insert(id.to_string(), msg);
                }
                return;
            }
            let p = msg["params"].clone();
            let sid = p["sessionId"].as_str().unwrap_or("").to_string();
            if method == "session/cancel" {
                self.cancelled.insert(sid);
                return;
            }
            let id = id.unwrap_or(Value::Null);
            self.maybe_delay(&method);
            if self.flag(&format!("silent@{method}")) && self.once(&format!("silent-{method}")) {
                return;
            }
            match method.as_str() {
                "initialize" => {
                    if self.flag("auth_init") {
                        return self.reply_err(&id, -32000, "Authentication required", None);
                    }
                    let proto: u64 = self.val("proto").and_then(|v| v.parse().ok()).unwrap_or(1);
                    let caps = json!({ "loadSession": !self.flag("noload"), "mcpCapabilities": { "http": !self.flag("nohttp"), "sse": false }, "promptCapabilities": { "image": false } });
                    self.reply(&id, json!({ "protocolVersion": proto, "agentCapabilities": caps, "authMethods": [], "agentInfo": { "name": "fake-agy", "version": "1.5.1" } }));
                    if self.flag("exit_once") && self.once("exit_once") {
                        eprintln!("boot failure: missing-thing-xyz");
                        std::process::exit(1);
                    }
                }
                "session/new" => {
                    if self.flag("auth_fail") {
                        let data = json!({ "token": "ya29.FAKE-TOKEN-ABCDEF", "hint": "Bearer ya29.FAKE-TOKEN-ABCDEF" });
                        return self.reply_err(&id, -32000, "Authentication required: sign in first", Some(data));
                    }
                    let sid = format!("agy-{}", self.counter("agy-sessions"));
                    let mode = self.start_mode();
                    let mut result = json!({ "sessionId": sid, "modes": { "currentModeId": mode, "availableModes": [{ "id": "default" }, { "id": "accept-edits" }, { "id": "plan" }] } });
                    if !self.flag("no_models") {
                        result["configOptions"] = json!([{ "id": "model", "category": "model", "type": "select", "name": "Model", "currentValue": "flash",
                            "options": [{ "value": "flash", "name": "Flash", "description": "fast" }, { "value": "pro", "name": "Pro", "description": "slow" }] }]);
                    }
                    self.reply(&id, result);
                }
                "session/load" => {
                    if let Some(code) = self.val("load_err").and_then(|v| v.parse::<i64>().ok()) {
                        return self.reply_err(&id, code, "session not found", None);
                    }
                    let mode = self.start_mode();
                    self.replay(&sid, "R-BEFORE");
                    self.reply(&id, json!({ "modes": { "currentModeId": mode } }));
                    self.replay(&sid, "R-AFTER");
                }
                "session/set_mode" => {
                    let want = p["modeId"].as_str().unwrap_or("").to_string();
                    let now = if self.flag("mode_stuck") { "allow-all".to_string() } else { want };
                    self.reply(&id, json!({ "currentModeId": now }));
                }
                "session/set_model" => self.reply(&id, json!({})),
                "session/prompt" => {
                    let text = p["prompt"][0]["text"].as_str().unwrap_or("").to_string();
                    self.prompt(id, sid, text);
                }
                _ => self.reply_err(&id, -32601, "method not found", None),
            }
        }

        /// History the agent replays while loading a session (shown to nobody, counted by nobody).
        fn replay(&mut self, sid: &str, tag: &str) {
            if !(self.flag("load_replay") || self.flag("usage_in_replay")) {
                return;
            }
            let usage = json!({ "input_tokens": 9_000_000u64, "output_tokens": 9_000_000u64, "thinking_tokens": 1, "cache_read_tokens": 1 });
            let mut update = json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": tag } });
            if self.flag("usage_in_replay") {
                update["_meta"] = json!({ "usage": usage });
            }
            self.update(sid, update);
            if self.flag("usage_in_replay") {
                self.update(sid, json!({ "sessionUpdate": "usage_update", "used": 9_000_000u64, "size": 10_000_000u64, "usage": usage }));
            }
        }

        fn finish(&mut self, id: &Value, sid: &str, stop: &str) {
            let stop = if stop == "end_turn" { self.val("stop").unwrap_or_else(|| stop.to_string()) } else { stop.to_string() };
            let mut result = json!({ "stopReason": stop });
            if !self.flag("usage_none") {
                if let Some(first) = self.first.take() {
                    self.cum = first;
                } else if self.val("usage_reset_at").and_then(|v| v.parse::<u32>().ok()) == Some(self.prompts) {
                    self.cum = [10, 1, 1, 1];
                } else {
                    for (c, s) in self.cum.iter_mut().zip(STEP) {
                        *c += s;
                    }
                }
                let c = self.cum;
                result["usage"] = if self.flag("usage_odd") {
                    json!({ "tokens": { "in": 1, "out": 2 } })
                } else {
                    json!({ "input_tokens": c[0], "output_tokens": c[1], "thinking_tokens": c[2], "cache_read_tokens": c[3] })
                };
            }
            self.log_out(json!({ "out": "prompt_reply", "sessionId": sid, "stop": stop }));
            self.reply(id, result);
            if self.flag("late") || self.flag("load_replay") {
                self.chunk(sid, "R-LATE");
            }
            if self.flag("usage_restart") && self.proc_idx == 1 {
                std::thread::sleep(Duration::from_millis(300));
                std::process::exit(0);
            }
        }

        fn wait_cancel(&mut self, sid: &str, secs: u64) {
            let s = sid.to_string();
            self.pump(Duration::from_secs(secs), move |a| a.cancelled.contains(&s));
        }

        fn prompt(&mut self, id: Value, sid: String, text: String) {
            self.prompts += 1;
            if self.flag("hang") || (self.flag("hang_marked") && text.contains("HANG")) {
                self.chunk(&sid, "partial");
                self.hung.insert(sid);
                return;
            }
            if self.flag("two_sessions") {
                self.parked.push((id, sid));
                if self.parked.len() == 1 {
                    self.pump(Duration::from_secs(2), |a| a.parked.len() >= 2);
                    let group = std::mem::take(&mut self.parked);
                    self.log_out(json!({ "out": "overlap", "n": group.len() }));
                    for round in 1..=2 {
                        for (_, s) in &group {
                            self.chunk(s, &format!("{s}:{round};"));
                        }
                        if round == 1 {
                            self.chunk("agy-ghost", "GHOST");
                        }
                    }
                    for (i, s) in &group {
                        self.finish(i, s, "end_turn");
                    }
                }
                return;
            }
            if let Some(name) = text.split("SLOW:").nth(1).map(|r| r.split_whitespace().next().unwrap_or("")) {
                self.chunk(&sid, "slow-start");
                let release = self.dir.join(format!("agy-release-{name}"));
                self.pump(Duration::from_secs(40), move |_| release.exists());
                self.chunk(&sid, "slow-end");
                return self.finish(&id, &sid, "end_turn");
            }
            if self.flag("cancel") {
                self.chunk(&sid, "working");
                self.wait_cancel(&sid, 30);
                return self.finish(&id, &sid, "cancelled");
            }
            if self.flag("die") {
                self.chunk(&sid, "partial");
                eprintln!("agent crashed: GEMINI_API_KEY={} Authorization: Bearer sk-fake-bearer-9999", std::env::var("GEMINI_API_KEY").unwrap_or_default());
                std::process::exit(self.val("code").and_then(|c| c.parse().ok()).unwrap_or(137));
            }
            if self.flag("drop") {
                self.chunk(&sid, "partial");
                self.out = None;
                loop {
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
            if self.flag("bad_lines") {
                self.chunk(&sid, "first-");
                for line in ["this is not json", "neither is this {", "{", "  \"jsonrpc\": \"2.0\",", "  \"method\": \"session/update\",", "  \"params\": {}", "}"] {
                    self.put_text(line);
                }
                self.update(&sid, json!({ "sessionUpdate": "agent_message_chunk" }));
                let big = "X".repeat(9 * 1024 * 1024);
                self.put(json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": sid, "update": { "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": big } } } }));
                self.chunk(&sid, "ok-after");
                return self.finish(&id, &sid, "end_turn");
            }
            if self.flag("stall") {
                self.chunk(&sid, "one");
                self.pump(Duration::from_secs(4), |_| false);
                self.chunk(&sid, "two");
                self.pump(Duration::from_secs(4), |_| false);
                self.chunk(&sid, "three");
                return self.finish(&id, &sid, "end_turn");
            }
            if self.flag("tool_secret") {
                let path = "../.gemini/antigravity-cli/token";
                self.update(&sid, json!({ "sessionUpdate": "tool_call", "toolCallId": "call_s", "title": "Read token", "kind": "read", "status": "in_progress", "rawInput": { "path": path }, "locations": [{ "path": path }] }));
                self.wait_cancel(&sid, 10);
                return self.finish(&id, &sid, "cancelled");
            }
            if ["permission", "permission_secret", "permission_external", "perm_timeout", "perm_reply_fails"].iter().any(|f| self.flag(f)) {
                return self.permission_turn(id, sid);
            }
            if self.flag("empty") && self.once("empty") {
                return self.finish(&id, &sid, "end_turn");
            }
            self.chunk(&sid, "Hel");
            self.chunk(&sid, "lo");
            self.thought(&sid, "thinking hard");
            self.update(&sid, json!({ "sessionUpdate": "tool_call", "toolCallId": "call_1", "title": "ls -la", "kind": "execute", "status": "in_progress", "rawInput": { "command": "ls -la" } }));
            self.update(&sid, json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_1", "status": "completed", "content": [{ "type": "content", "content": { "type": "text", "text": "file.txt" } }] }));
            self.finish(&id, &sid, "end_turn");
        }

        fn permission_turn(&mut self, id: Value, sid: String) {
            let outside = self.dir.join("outside").join("f.txt").display().to_string();
            let paths: Vec<Option<String>> = if self.flag("permission_secret") {
                vec![Some("../.gemini/antigravity-cli/token".into()), Some("tokenlink".into()), Some("~/.gemini/antigravity-cli/x".into())]
            } else if self.flag("permission_external") {
                vec![Some("../sibling/file".into()), Some(outside)]
            } else {
                vec![None]
            };
            for (i, path) in paths.iter().enumerate() {
                let outcome = self.ask(&sid, &format!("call_p{i}"), path.as_deref());
                if outcome == "cancelled" {
                    self.wait_cancel(&sid, 5);
                    return self.finish(&id, &sid, "cancelled");
                }
                self.chunk(&sid, &format!("[{outcome}]"));
            }
            self.finish(&id, &sid, "end_turn");
        }

        /// One permission round trip. Returns allow, deny, always, cancelled or other:<id>.
        fn ask(&mut self, sid: &str, call: &str, path: Option<&str>) -> String {
            let raw = path.map(|p| json!({ "path": p, "file_path": p })).unwrap_or_else(|| json!({ "command": "touch ok.txt" }));
            let locations = path.map(|p| json!([{ "path": p }])).unwrap_or_else(|| json!([]));
            self.update(sid, json!({ "sessionUpdate": "tool_call", "toolCallId": call, "title": "Write file", "kind": "edit", "status": "pending", "rawInput": {} }));
            let req_id = 9000 + self.asks;
            self.asks += 1;
            let options = json!([
                { "optionId": "opt-allow-always", "name": "Always allow", "kind": "allow_always" },
                { "optionId": "opt-allow", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "opt-reject", "name": "Reject", "kind": "reject_once" }
            ]);
            let tool = json!({ "toolCallId": call, "title": "Write file", "kind": "edit", "status": "pending", "rawInput": raw, "locations": locations });
            self.put(json!({ "jsonrpc": "2.0", "id": req_id, "method": "session/request_permission", "params": { "sessionId": sid, "toolCall": tool, "options": options } }));
            if self.flag("exit_on_ask") {
                eprintln!("agent crashed while a permission was pending");
                std::process::exit(1);
            }
            if self.flag("perm_reply_fails") {
                self.stop_reading.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(300));
                unsafe { libc::close(0) };
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            let key = req_id.to_string();
            let k = key.clone();
            self.pump(Duration::from_secs(60), move |a| a.responses.contains_key(&k));
            let reply = self.responses.remove(&key).unwrap_or(Value::Null);
            let outcome = &reply["result"]["outcome"];
            let label = match (outcome["outcome"].as_str(), outcome["optionId"].as_str()) {
                (Some("cancelled"), _) => "cancelled".to_string(),
                (Some("selected"), Some("opt-allow")) => "allow".to_string(),
                (Some("selected"), Some("opt-reject")) => "deny".to_string(),
                (Some("selected"), Some("opt-allow-always")) => "always".to_string(),
                (Some("selected"), Some(other)) => format!("other:{other}"),
                _ => "none".to_string(),
            };
            let status = if label == "allow" { "completed" } else { "failed" };
            self.update(sid, json!({ "sessionUpdate": "tool_call_update", "toolCallId": call, "status": status }));
            label
        }
    }

    // ------------------------------------------------------------------
    // Harness
    // ------------------------------------------------------------------

    /// `dir/fake-agy-<scenario>.sh`, or a launcher in front of it that keeps running while
    /// the fake is its child. The script records what production would hand `agy` (argv, env,
    /// cwd, group, niceness), starts a `sleep` in the same group (a helper that outlives
    /// the leader unless the whole group is killed) and execs the test binary with the
    /// daemon's pipe moved to fd 3.
    fn fake_agy_script(dir: &Path, scenario: &str, launcher: bool) -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let inner = dir.join(format!("fake-agy-{}.sh", scenario.replace(['/', '=', ',', '@'], "_")));
        let script = r#"#!/bin/sh
D='@DIR@'
st() { p=$(cat "$D/$1" 2>/dev/null); if [ -n "$p" ] && [ -r "/proc/$p/stat" ] && ! grep -q ') Z' "/proc/$p/stat"; then echo alive; else echo gone; fi; }
if [ "$1" = "--version" ]; then
  echo "$$ $*" >> "$D/agy-version-spawns"
  echo $$ >> "$D/agy-version-pids"
  echo $$ > "$D/agy-version-pid"
  /usr/bin/env > "$D/agy-env-version"
  FAKE_AGY_ARGS="$*" FAKE_AGY_SCENARIO='@SCENARIO@' FAKE_AGY_LOG="$D/agy-requests" exec '@EXE@' --exact fake_agy --ignored --nocapture 3>&1 1>/dev/null
fi
echo "$$ $*" >> "$D/agy-spawns"
echo "antigravity: claude=$(st claude-pid) codex=$(st codex-pid)" >> "$D/saw"
echo $$ > "$D/antigravity-pid"
echo $$ >> "$D/antigravity-pids"
ps -o pgid= -p $$ | tr -d ' ' > "$D/agy-pgid"
/usr/bin/env > "$D/agy-env-acp"
awk '{print $19}' /proc/$$/stat > "$D/agy-nice"
cat /proc/$$/oom_score_adj > "$D/agy-oom"
grep 'Max file size' /proc/$$/limits > "$D/agy-fsize"
pwd -P > "$D/agy-cwd"
pwd -P >> "$D/agy-cwds"
sleep 300 >/dev/null 2>&1 &
echo $! >> "$D/agy-grandchildren"
FAKE_AGY_ARGS="$*" FAKE_AGY_SCENARIO='@SCENARIO@' FAKE_AGY_LOG="$D/agy-requests" exec '@EXE@' --exact fake_agy --ignored --nocapture 3>&1 1>/dev/null
"#
        .replace("@DIR@", &dir.display().to_string())
        .replace("@SCENARIO@", scenario)
        .replace("@EXE@", &exe.display().to_string());
        write_script(&inner, &script);
        if !launcher {
            return inner;
        }
        let outer = dir.join(format!("fake-agy-{}-launcher.sh", scenario.replace(['/', '=', ',', '@'], "_")));
        write_script(&outer, &format!("#!/bin/sh\n'{}' \"$@\" &\nwait $!\n", inner.display()));
        outer
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Stands in for the claude or codex binary: records its pid, whether the other CLIs
    /// still had a live process when it started (the `saw` file), then runs `target`.
    fn recording_wrapper(dir: &Path, name: &str, others: &[&str], target: &Path) -> PathBuf {
        let seen: String = others.iter().map(|o| format!(" {o}=$(st {o}-pid)")).collect();
        let body = format!(
            "#!/bin/sh\nD='{d}'\nst() {{ p=$(cat \"$D/$1\" 2>/dev/null); if [ -n \"$p\" ] && [ -r \"/proc/$p/stat\" ] && ! grep -q ') Z' \"/proc/$p/stat\"; then echo alive; else echo gone; fi; }}\necho $$ > \"$D/{name}-pid\"\necho \"{name}:{seen}\" >> \"$D/saw\"\nexec '{target}' \"$@\"\n",
            d = dir.display(),
            target = target.display()
        );
        let path = dir.join(format!("{name}-wrapper.sh"));
        write_script(&path, &body);
        path
    }

    /// Starts the daemon with `PASEO_ANTIGRAVITY_BIN` pointing at the fake (plain script, no launcher).
    fn start_agy(dir: PathBuf, scenario: &str, extra: &[(&str, &str)]) -> Daemon {
        start_agy_with(dir, scenario, false, extra)
    }

    fn start_agy_with(dir: PathBuf, scenario: &str, launcher: bool, extra: &[(&str, &str)]) -> Daemon {
        let bin = fake_agy_script(&dir, scenario, launcher);
        for sub in ["userhome", "xdg-config", "xdg-data", "xdg-run"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::set_permissions(dir.join("xdg-run"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let defaults: Vec<(&str, String)> = vec![
            ("PASEO_ANTIGRAVITY_BIN", bin.display().to_string()),
            ("PASEO_ANTIGRAVITY_TEST_TIMEOUTS", "abort=2,perm=2,stage=2,stall=1".to_string()),
            ("HOME", dir.join("userhome").display().to_string()),
            ("XDG_CONFIG_HOME", dir.join("xdg-config").display().to_string()),
            ("XDG_DATA_HOME", dir.join("xdg-data").display().to_string()),
            ("XDG_RUNTIME_DIR", dir.join("xdg-run").display().to_string()),
        ];
        let mut all: Vec<(&str, &str)> = defaults.iter().map(|(k, v)| (*k, v.as_str())).collect();
        all.extend_from_slice(extra);
        start_with(dir, None, "ok", &all)
    }

    /// Kill the daemon but keep its directory for a restart on the same state.
    fn stop_keep(mut d: Daemon) -> PathBuf {
        let _ = d.child.kill();
        let _ = d.child.wait();
        reap_agy_children(&d.dir);
        let dir = d.dir.clone();
        std::mem::forget(d);
        dir
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap_or_default()
    }

    /// Everything the fake logged: requests, responses and notifications from the daemon
    /// (each with `t` in ms), plus its own `{"out": ...}` markers.
    fn log(dir: &Path) -> Vec<Value> {
        read(dir, "agy-requests").lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    fn calls(dir: &Path, method: &str) -> Vec<Value> {
        log(dir).into_iter().filter(|r| r["method"] == method).collect()
    }

    fn outs(dir: &Path, kind: &str) -> Vec<Value> {
        log(dir).into_iter().filter(|r| r["out"] == kind).collect()
    }

    /// The daemon's answers to the fake's permission requests (ids 9000 and up).
    fn permission_replies(dir: &Path) -> Vec<Value> {
        log(dir).into_iter().filter(|r| r["method"].is_null() && r["id"].as_i64().is_some_and(|i| i >= 9000)).collect()
    }

    fn chosen(reply: &Value) -> String {
        let o = &reply["result"]["outcome"];
        match o["outcome"].as_str() {
            Some("selected") => o["optionId"].as_str().unwrap_or("").to_string(),
            Some(other) => other.to_string(),
            None => format!("malformed: {reply}"),
        }
    }

    fn spawn_count(dir: &Path) -> usize {
        read(dir, "agy-spawns").lines().count()
    }

    fn pid_in(dir: &Path, name: &str) -> Option<i32> {
        read(dir, name).trim().parse().ok()
    }

    fn alive(pid: i32) -> bool {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.rsplit(") ").next().unwrap_or("").starts_with('Z'),
            Err(_) => false,
        }
    }

    /// Live (non-zombie) processes of one process group.
    fn group_members(pgid: i32) -> Vec<i32> {
        let mut found = Vec::new();
        for entry in std::fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { continue };
            let mut fields = stat.rsplit(") ").next().unwrap_or("").split_whitespace();
            let (state, _ppid, group) = (fields.next(), fields.next(), fields.next().and_then(|g| g.parse::<i32>().ok()));
            if group == Some(pgid) && state != Some("Z") {
                found.push(pid);
            }
        }
        found
    }

    async fn wait_until_secs(what: &str, secs: u64, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(secs);
        while !ready() {
            assert!(Instant::now() < deadline, "timed out: {what}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn wait_until(what: &str, ready: impl FnMut() -> bool) {
        wait_until_secs(what, 20, ready).await;
    }

    fn agy_config(cwd: &Path, mode: &str, model: &str) -> Value {
        std::fs::create_dir_all(cwd).unwrap();
        let mut config = json!({ "provider": "antigravity", "cwd": cwd.to_string_lossy(), "modeId": mode });
        if !model.is_empty() {
            config["model"] = json!(model);
        }
        config
    }

    async fn new_agent_with(ws: &mut Ws, cwd: &Path, mode: &str, model: &str, prompt: &str) -> String {
        send(ws, session(json!({ "type": "create_agent_request", "requestId": "agy-create", "config": agy_config(cwd, mode, model), "initialPrompt": prompt }))).await;
        recv_until(ws, |v| {
            let p = &v["message"]["payload"];
            (v["message"]["type"] == "status" && p["status"] == "agent_created").then(|| p["agentId"].as_str().unwrap().to_string())
        })
        .await
    }

    async fn new_agent(ws: &mut Ws, cwd: &Path, mode: &str, prompt: &str) -> String {
        new_agent_with(ws, cwd, mode, MODEL, prompt).await
    }

    /// Every frame (the `message` part) up to and including the agent's terminal turn event.
    async fn turn_frames(ws: &mut Ws, agent: &str) -> Vec<Value> {
        let mut out = Vec::new();
        loop {
            let m = recv(ws).await["message"].clone();
            let p = &m["payload"];
            let done = m["type"] == "agent_stream" && p["agentId"] == agent && matches!(p["event"]["type"].as_str(), Some("turn_completed" | "turn_failed" | "turn_canceled"));
            out.push(m);
            if done {
                return out;
            }
        }
    }

    fn stream_events(frames: &[Value], agent: &str) -> Vec<Value> {
        frames.iter().filter(|m| m["type"] == "agent_stream" && m["payload"]["agentId"] == agent).map(|m| m["payload"]["event"].clone()).collect()
    }

    fn event_kinds(events: &[Value]) -> Vec<String> {
        events.iter().filter_map(|e| e["type"].as_str().map(String::from)).collect()
    }

    fn count(kinds: &[String], kind: &str) -> usize {
        kinds.iter().filter(|k| *k == kind).count()
    }

    /// The agent's terminal turn event.
    async fn end_of_turn(ws: &mut Ws, agent: &str) -> Value {
        let frames = turn_frames(ws, agent).await;
        stream_events(&frames, agent).pop().unwrap()
    }

    async fn chat(ws: &mut Ws, cwd: &Path, mode: &str, prompt: &str) -> (String, Value) {
        let agent = new_agent(ws, cwd, mode, prompt).await;
        let end = end_of_turn(ws, &agent).await;
        (agent, end)
    }

    async fn say(ws: &mut Ws, agent: &str, text: &str) -> Value {
        rpc(ws, json!({ "type": "send_agent_message_request", "requestId": "agy-say", "agentId": agent, "text": text }), "send_agent_message_response").await
    }

    async fn cancel(ws: &mut Ws, agent: &str) -> Value {
        rpc(ws, json!({ "type": "cancel_agent_request", "requestId": "agy-cancel", "agentId": agent }), "cancel_agent_response").await
    }

    async fn set_mode(ws: &mut Ws, agent: &str, mode: &str) {
        rpc(ws, json!({ "type": "set_agent_mode_request", "requestId": "agy-mode", "agentId": agent, "modeId": mode }), "set_agent_mode_response").await;
    }

    /// Frames that arrive within `ms`.
    async fn drain_for(ws: &mut Ws, ms: u64) -> Vec<Value> {
        let mut out = Vec::new();
        let end = tokio::time::Instant::now() + Duration::from_millis(ms);
        loop {
            match tokio::time::timeout_at(end, ws.next()).await {
                Ok(Some(Ok(Message::Text(t)))) => out.push(serde_json::from_str::<Value>(&t).unwrap()["message"].clone()),
                Ok(Some(Ok(_))) => continue,
                _ => break,
            }
        }
        out
    }

    /// Creates the agents at once and returns (label, agent id, terminal event) in completion order.
    async fn run_many(ws: &mut Ws, jobs: &[(&str, Value, &str)]) -> Vec<(String, String, Value)> {
        for (label, config, prompt) in jobs {
            send(ws, session(json!({ "type": "create_agent_request", "requestId": label, "config": config, "initialPrompt": prompt }))).await;
        }
        let mut labels: HashMap<String, String> = HashMap::new();
        let mut done = Vec::new();
        while done.len() < jobs.len() {
            let v = recv(ws).await;
            let (m, p) = (&v["message"], &v["message"]["payload"]);
            if m["type"] == "status" && p["status"] == "agent_created" {
                labels.insert(p["agentId"].as_str().unwrap().to_string(), p["requestId"].as_str().unwrap().to_string());
            } else if m["type"] == "agent_stream" && matches!(p["event"]["type"].as_str(), Some("turn_completed" | "turn_failed" | "turn_canceled")) {
                let id = p["agentId"].as_str().unwrap_or("").to_string();
                if let Some(label) = labels.get(&id) {
                    done.push((label.clone(), id, p["event"].clone()));
                }
            }
        }
        done
    }

    async fn timeline(ws: &mut Ws, agent: &str) -> Vec<Value> {
        let p = rpc(ws, json!({ "type": "fetch_agent_timeline_request", "requestId": "agy-tl", "agentId": agent, "direction": "tail", "limit": 200 }), "fetch_agent_timeline_response").await;
        p["entries"].as_array().cloned().unwrap_or_default().into_iter().map(|e| e["item"].clone()).collect()
    }

    fn assistant_text(items: &[Value]) -> String {
        items.iter().filter(|i| i["type"] == "assistant_message").filter_map(|i| i["text"].as_str()).collect()
    }

    /// Timeline items (any type) whose JSON mentions `needle`.
    fn mentioning<'a>(items: &'a [Value], needle: &str) -> Vec<&'a Value> {
        items.iter().filter(|i| i.to_string().contains(needle)).collect()
    }

    fn tool_rows(items: &[Value]) -> Vec<&Value> {
        items.iter().filter(|i| i["type"] == "tool_call").collect()
    }

    async fn usage_cards(ws: &mut Ws) -> Vec<Value> {
        send(ws, session(json!({ "type": "usage.list_reports.request", "requestId": "agy-u" }))).await;
        let mut reports = Vec::new();
        loop {
            let m = recv_until(ws, |v| {
                let t = v["message"]["type"].as_str().unwrap_or("");
                (t.starts_with("usage.list_reports.") && v["message"]["payload"]["requestId"] == "agy-u").then(|| v["message"].clone())
            })
            .await;
            if m["type"] == "usage.list_reports.response" {
                return reports;
            }
            reports.push(m["payload"]["report"].clone());
        }
    }

    fn balance(card: &Value, id: &str) -> Value {
        card["report"]["balances"].as_array().unwrap().iter().find(|b| b["id"] == id).unwrap_or_else(|| panic!("no balance {id} in {card}"))["used"].clone()
    }

    /// All-time tokens booked for the antigravity model `model`, 0 when there is no card.
    async fn booked_tokens(ws: &mut Ws, model: &str) -> u64 {
        let id = format!("antigravity:{model}");
        usage_cards(ws).await.iter().find(|c| c["id"] == id.as_str()).map(|c| balance(c, "tokens-all").as_u64().unwrap()).unwrap_or(0)
    }

    fn agent_record(dir: &Path, id: &str) -> Value {
        let all: Value = serde_json::from_slice(&std::fs::read(dir.join("home").join("agents.json")).unwrap()).unwrap();
        all.as_array().unwrap().iter().find(|a| a["id"] == id).cloned().unwrap_or(Value::Null)
    }

    fn mcp_tool(d: &Daemon, name: &str) -> Value {
        let r = mcp_call(d, "tools/call", json!({ "name": name, "arguments": {} }));
        let text = r["result"]["content"][0]["text"].as_str().unwrap_or_else(|| panic!("{r}")).to_string();
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    fn signal(pid: i32, sig: i32) {
        unsafe { libc::kill(pid, sig) };
    }

    /// Kills the running fake (as the kernel's OOM killer would) and waits until it is gone,
    /// so the next turn has to start a process and `session/load` the session.
    async fn kill_the_child(dir: &Path) {
        let pid = pid_in(dir, "antigravity-pid").expect("a fake agy ran");
        signal(pid, libc::SIGKILL);
        wait_until("fake agy gone", || !alive(pid)).await;
    }

    fn permission_requests(frames: &[Value], agent: &str) -> Vec<Value> {
        frames.iter().filter(|m| m["type"] == "agent_permission_request" && m["payload"]["agentId"] == agent).map(|m| m["payload"]["request"].clone()).collect()
    }

    async fn wait_for_permission(ws: &mut Ws, agent: &str) -> Value {
        recv_until(ws, |v| (v["message"]["type"] == "agent_permission_request" && v["message"]["payload"]["agentId"] == agent).then(|| v["message"]["payload"]["request"].clone())).await
    }

    async fn answer_permission(ws: &mut Ws, agent: &str, request_id: &str, behavior: &str) {
        send(ws, session(json!({ "type": "agent_permission_response", "requestId": request_id, "agentId": agent, "response": { "behavior": behavior } }))).await;
    }

    fn wrappers(dir: &Path) -> (PathBuf, PathBuf) {
        let claude = recording_wrapper(dir, "claude", &["antigravity", "codex"], &fake_claude(dir, "ok"));
        let codex = recording_wrapper(dir, "codex", &["claude", "antigravity"], &fake_codex(dir));
        (claude, codex)
    }

    /// Every file under `root` as (relative path, mtime, length); empty for a missing root.
    fn tree_state(root: &Path) -> Vec<(String, std::time::SystemTime, u64)> {
        fn walk(base: &Path, at: &Path, out: &mut Vec<(String, std::time::SystemTime, u64)>) {
            let Ok(entries) = std::fs::read_dir(at) else { return };
            for e in entries.flatten() {
                let meta = e.metadata().unwrap();
                out.push((e.path().strip_prefix(base).unwrap().display().to_string(), meta.modified().unwrap(), meta.len()));
                if meta.is_dir() {
                    walk(base, &e.path(), out);
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    /// Every file under `root` whose bytes contain `needle`.
    fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
        let mut hits = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(at) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&at) else { continue };
            for e in entries.flatten() {
                let path = e.path();
                let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
                if meta.is_dir() {
                    stack.push(path);
                } else if meta.is_file() && std::fs::read(&path).map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes())).unwrap_or(false) {
                    hits.push(path);
                }
            }
        }
        hits
    }

    // ------------------------------------------------------------------
    // Registration, spawn, version gate (AC 1-9)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_is_listed_with_its_modes() {
        let d = start_with(unique_dir("agymodes"), None, "ok", &[("PASEO_ANTIGRAVITY_BIN", "/nonexistent/agy")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_available_providers_request", "requestId": "lp" }), "list_available_providers_response").await;
        let names: Vec<&str> = listed["providers"].as_array().unwrap().iter().filter_map(|p| p["provider"].as_str()).collect();
        assert_eq!(names, ["claude", "codex", "opencode", "antigravity"], "{listed}");
        let entry = listed["providers"].as_array().unwrap().iter().find(|p| p["provider"] == "antigravity").unwrap();
        assert_eq!(entry["available"], false, "{entry}");
        let modes = rpc(&mut ws, json!({ "type": "list_provider_modes_request", "requestId": "lm", "provider": "antigravity" }), "list_provider_modes_response").await;
        let ids: Vec<&str> = modes["modes"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["default", "acceptEdits", "plan", "bypassPermissions"], "{modes}");
        drop(ws);
        drop(d);
        let d = start_agy(unique_dir("agymodes2"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_available_providers_request", "requestId": "lp" }), "list_available_providers_response").await;
        let entry = listed["providers"].as_array().unwrap().iter().find(|p| p["provider"] == "antigravity").cloned().unwrap();
        assert_eq!(entry["available"], true, "{entry}");
        assert_eq!(spawn_count(&d.dir), 0, "listing never spawns agy");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_spawns_the_configured_binary_else_agy_from_path() {
        let d = start_agy(unique_dir("agyspawn"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let spawns = read(&d.dir, "agy-spawns");
        assert_eq!(spawns.lines().count(), 1, "{spawns}");
        assert!(spawns.trim_end().ends_with(" acp --disable-telemetry"), "exact argv: {spawns}");
        assert!(!spawns.contains("--process-per-session") && !spawns.contains("--dangerously-skip-permissions"), "{spawns}");
        drop(ws);
        drop(d);

        // BIN unset: `agy` is found on PATH.
        let dir = unique_dir("agypath");
        let inner = fake_agy_script(&dir, "text", false);
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::copy(&inner, dir.join("bin").join("agy")).unwrap();
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap_or_default());
        let home = dir.join("userhome");
        std::fs::create_dir_all(&home).unwrap();
        let (path_text, home_text) = (path, home.display().to_string());
        let d = start_with(dir, None, "ok", &[("PATH", path_text.as_str()), ("HOME", home_text.as_str()), ("PASEO_ANTIGRAVITY_TEST_TIMEOUTS", "abort=2,perm=2,stage=2,stall=1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert_eq!(spawn_count(&d.dir), 1);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_missing_binary_fails_the_turn_and_others_still_work() {
        let d = start_with(unique_dir("agymissing"), None, "ok", &[("PASEO_ANTIGRAVITY_BIN", "/nonexistent/agy")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("/nonexistent/agy") && error.contains("PASEO_ANTIGRAVITY_BIN") && error.to_lowercase().contains("install"), "{error}");
        let claude = create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": d.dir.join("work").to_string_lossy(), "modeId": "bypassPermissions" }), "still there?").await;
        assert!(!claude.is_empty());
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_version_gate() {
        // 1.5.0 is refused naming both versions, before any ACP traffic.
        let d = start_agy(unique_dir("agyver0"), "text,version=1.5.0", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("1.5.0") && error.contains("1.5.1") && error.to_lowercase().contains("update"), "{error}");
        assert!(calls(&d.dir, "initialize").is_empty() && spawn_count(&d.dir) == 0);
        drop(ws);
        drop(d);

        // 1.10.0 passes (numbers, not strings); `--version` runs once across two turns, with the same env keys as acp.
        let d = start_agy(unique_dir("agyver10"), "text,version=1.10.0", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(read(&d.dir, "agy-version-spawns").lines().count(), 1, "cached for the run");
        let keys = |name: &str| -> Vec<String> {
            let mut k: Vec<String> = read(&d.dir, name).lines().filter_map(|l| l.split_once('=')).map(|(k, _)| k.to_string()).filter(|k| !["PWD", "OLDPWD", "SHLVL", "_"].contains(&k.as_str())).collect();
            k.sort();
            k
        };
        assert_eq!(keys("agy-env-version"), keys("agy-env-acp"));
        drop(ws);
        drop(d);

        // Unparsable output: continue, the protocol check is the gate.
        let d = start_agy(unique_dir("agyverbad"), "text,version_garbage", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        drop(ws);
        drop(d);

        let d = start_agy(unique_dir("agyproto"), "text,proto=2", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains('1') && error.contains('2') && error.to_lowercase().contains("protocol"), "{error}");
        assert!(calls(&d.dir, "session/new").is_empty());
    }

    // ------------------------------------------------------------------
    // Streaming, models, usage (AC 24-26, 30, 33, 34, 40, 41, 47-49)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_turn_streams_text_reasoning_tools_and_usage() {
        let d = start_agy(unique_dir("agystream"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("w\u{f6}rk dir #1");
        let agent = new_agent(&mut ws, &cwd, "default", "hi").await;
        let frames = turn_frames(&mut ws, &agent).await;
        let kinds = event_kinds(&stream_events(&frames, &agent));
        assert_eq!(count(&kinds, "turn_started"), 1, "{kinds:?}");
        assert_eq!(count(&kinds, "turn_completed"), 1, "{kinds:?}");
        assert_eq!(kinds.last().unwrap(), "turn_completed", "{kinds:?}");
        assert!(kinds.iter().position(|k| k == "turn_started") < kinds.iter().position(|k| k == "turn_completed"));
        assert_eq!(spawn_count(&d.dir), 1);

        let methods: Vec<String> = log(&d.dir).iter().filter_map(|r| r["method"].as_str().map(String::from)).collect();
        assert_eq!(methods, ["initialize", "session/new", "session/set_mode", "session/prompt"], "flash is already the current model");
        let init = &calls(&d.dir, "initialize")[0];
        assert_eq!(init["params"]["protocolVersion"], 1, "{init}");
        assert_eq!(init["params"]["clientInfo"]["name"], "feiyi", "{init}");
        let new = &calls(&d.dir, "session/new")[0];
        let sent_cwd = new["params"]["cwd"].as_str().unwrap();
        assert!(sent_cwd == cwd.to_string_lossy() || sent_cwd == std::fs::canonicalize(&cwd).unwrap().to_string_lossy(), "cwd goes as JSON, not URL-encoded: {sent_cwd}");
        assert_eq!(new["params"]["mcpServers"], json!([]), "{new}");
        let prompt = &calls(&d.dir, "session/prompt")[0];
        assert_eq!(prompt["params"]["sessionId"], "agy-1");
        assert_eq!(prompt["params"]["prompt"], json!([{ "type": "text", "text": "hi" }]), "{prompt}");
        assert_eq!(PathBuf::from(read(&d.dir, "agy-cwd").trim()), std::fs::canonicalize(&cwd).unwrap(), "the process starts in the project directory");
        assert!(read(&d.dir, "agy-env-acp").lines().any(|l| l == "AGY_CLI_DISABLE_AUTO_UPDATE=true"));

        let items = timeline(&mut ws, &agent).await;
        assert_eq!(assistant_text(&items), "Hello", "{items:?}");
        let at = |t: &str| items.iter().position(|i| i["type"] == t).unwrap_or(usize::MAX);
        assert!(at("assistant_message") < at("reasoning") && at("reasoning") < at("tool_call"), "{items:?}");
        assert!(items.iter().any(|i| i["type"] == "reasoning" && i["text"].as_str().unwrap_or("").contains("thinking hard")));
        let tools = tool_rows(&items);
        assert_eq!(tools.len(), 1, "one row per callId: {items:?}");
        assert_eq!((tools[0]["callId"].as_str(), tools[0]["status"].as_str()), (Some("call_1"), Some("completed")));

        // Model cache: both options, current one marked default, private file.
        let cache = d.dir.join("home").join("antigravity-models.json");
        let models: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        let ids: Vec<&str> = models.as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["flash", "pro"], "{models}");
        assert!(models.as_array().unwrap().iter().all(|m| m["provider"] == "antigravity"));
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777, 0o600);

        // Usage: turn 1 is the baseline, turn 2 books the diff at cost 0.
        wait_until("session id stored", || agent_record(&d.dir, &agent)["sessionId"] == "agy-1").await;
        assert_eq!(booked_tokens(&mut ws, "flash").await, 0);
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        let cards = usage_cards(&mut ws).await;
        let card = cards.iter().find(|c| c["id"] == "antigravity:flash").unwrap_or_else(|| panic!("{cards:?}"));
        assert_eq!(balance(card, "tokens-all"), STEP_TOKENS, "{card}");
        assert_eq!(balance(card, "cost-all").as_f64(), Some(0.0), "{card}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_system_prompt_comes_first_in_a_new_session_only() {
        let d = start_agy(unique_dir("agysys"), "text", &[("PASEO_DEFAULT_SYSTEM_PROMPT", "BE-BRIEF")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "user words").await;
        say(&mut ws, &agent, "second words").await;
        end_of_turn(&mut ws, &agent).await;
        let prompts: Vec<String> = calls(&d.dir, "session/prompt").iter().map(|p| p["params"]["prompt"].to_string()).collect();
        assert_eq!(prompts.len(), 2);
        let first = prompts[0].find("BE-BRIEF").expect("system prompt in the first prompt");
        assert!(first < prompts[0].find("user words").unwrap(), "{}", prompts[0]);
        assert!(!prompts[1].contains("BE-BRIEF"), "{}", prompts[1]);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_model_checks_and_set_model() {
        let d = start_agy(unique_dir("agymodel"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("a"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed");
        assert!(calls(&d.dir, "session/set_model").is_empty(), "the current model needs no call");
        let agent = new_agent_with(&mut ws, &d.dir.join("b"), "default", "pro", "hi").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(calls(&d.dir, "session/set_model")[0]["params"]["modelId"], "pro");
        let before = calls(&d.dir, "session/prompt").len();
        let agent = new_agent_with(&mut ws, &d.dir.join("c"), "default", "nope", "hi").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("nope"), "{end}");
        assert_eq!(calls(&d.dir, "session/prompt").len(), before, "fails before session/prompt");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_without_a_model_option_lists_nothing_and_runs_on_the_default() {
        let d = start_agy(unique_dir("agynomodels"), "text,no_models", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat_no_model(&mut ws, &d.dir.join("work")).await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert!(calls(&d.dir, "session/set_model").is_empty());
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "antigravity" }), "list_provider_models_response").await;
        assert_eq!(listed["models"], json!([]), "{listed}");
    }

    async fn chat_no_model(ws: &mut Ws, cwd: &Path) -> (String, Value) {
        let agent = new_agent_with(ws, cwd, "default", "", "hi").await;
        let end = end_of_turn(ws, &agent).await;
        (agent, end)
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_model_list_never_starts_agy_while_another_cli_is_active() {
        let dir = unique_dir("agylistclaude");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let cached = json!([{ "provider": "antigravity", "id": "cached-model", "label": "Cached", "description": "Cached", "isDefault": true }]);
        std::fs::write(dir.join("home").join("antigravity-models.json"), cached.to_string()).unwrap();
        let d = start_agy(dir, "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": d.dir.to_string_lossy(), "modeId": "bypassPermissions" }), "claude holds the machine").await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "antigravity" }), "list_provider_models_response").await;
        let ids: Vec<&str> = listed["models"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["cached-model"], "{listed}");
        assert_eq!(spawn_count(&d.dir), 0);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_model_list_note_when_there_is_no_cache() {
        let d = start_agy(unique_dir("agylistnote"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let listed = rpc(&mut ws, json!({ "type": "list_provider_models_request", "requestId": "lm", "provider": "antigravity" }), "list_provider_models_response").await;
        assert_eq!(listed["models"], json!([]), "{listed}");
        assert_eq!(listed["error"], "Start an Antigravity chat to load models", "{listed}");
        assert_eq!(spawn_count(&d.dir), 0);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_corrupt_model_cache_is_ignored_and_rebuilt() {
        let dir = unique_dir("agycorrupt");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("home").join("antigravity-models.json"), b"{not json\x00\xff").unwrap();
        let d = start_agy(dir, "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let rebuilt: Value = serde_json::from_slice(&std::fs::read(d.dir.join("home").join("antigravity-models.json")).unwrap()).unwrap();
        assert_eq!(rebuilt.as_array().unwrap().len(), 2, "{rebuilt}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_usage_books_diffs_and_never_a_negative() {
        let d = start_agy(unique_dir("agyusage"), "usage,usage_reset_at=4", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "t1").await;
        let mut totals = vec![booked_tokens(&mut ws, "flash").await];
        for n in 2..=5 {
            say(&mut ws, &agent, &format!("t{n}")).await;
            end_of_turn(&mut ws, &agent).await;
            totals.push(booked_tokens(&mut ws, "flash").await);
        }
        assert_eq!(totals, [0, STEP_TOKENS, 2 * STEP_TOKENS, 2 * STEP_TOKENS, 3 * STEP_TOKENS], "baseline, diff, diff, lower re-baselines, diff");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_missing_or_unrecognised_usage_books_nothing_and_does_not_fail() {
        for flags in ["text,usage_none", "text,usage_odd"] {
            let d = start_agy(unique_dir("agynousage"), flags, &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "t1").await;
            assert_eq!(end["type"], "turn_completed", "{flags}: {end}");
            for _ in 0..2 {
                say(&mut ws, &agent, "more").await;
                assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "{flags}");
            }
            assert_eq!(booked_tokens(&mut ws, "flash").await, 0, "{flags}");
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_usage_baseline_after_restart_and_load() {
        for (p2, cum3) in [("lower", "1500"), ("equal", "2000"), ("higher", "2500")] {
            let d = start_agy(unique_dir("agyusagerestart"), &format!("usage_restart,p2={p2}"), &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "t1").await;
            let pid = pid_in(&d.dir, "antigravity-pid").unwrap();
            wait_until("fake exits after turn 1", || !alive(pid)).await;
            tokio::time::sleep(Duration::from_millis(300)).await;
            say(&mut ws, &agent, "t2").await;
            assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
            assert_eq!(booked_tokens(&mut ws, "flash").await, 0, "{p2}: the first reading after a restart is a baseline");
            assert_eq!(calls(&d.dir, "session/load").len(), 1);
            say(&mut ws, &agent, "t3").await;
            assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
            assert_eq!(booked_tokens(&mut ws, "flash").await, STEP_TOKENS, "{p2}: the next turn books its own diff");
            let file = d.dir.join("home").join("antigravity-usage.json");
            wait_until("usage file written", || file.exists()).await;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
            let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
            assert!(saved.to_string().contains(cum3), "{p2}: last counters {cum3} in {saved}");
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_usage_in_replay_is_ignored() {
        let d = start_agy(unique_dir("agyusagereplay"), "usage_in_replay", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "t1").await;
        kill_the_child(&d.dir).await;
        say(&mut ws, &agent, "t2").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(booked_tokens(&mut ws, "flash").await, 0, "the prompt's own reading is the baseline, replayed totals are not booked");
        say(&mut ws, &agent, "t3").await;
        end_of_turn(&mut ws, &agent).await;
        assert_eq!(booked_tokens(&mut ws, "flash").await, STEP_TOKENS);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let text = assistant_text(&timeline(&mut ws, &agent).await);
        assert!(!text.contains("R-BEFORE") && !text.contains("R-AFTER"), "{text}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_stop_reasons_max_tokens_and_refusal() {
        let d = start_agy(unique_dir("agymax"), "text,stop=max_tokens", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert!(!mentioning(&timeline(&mut ws, &agent).await, NOTICE_CUT).is_empty(), "a notice says the output was cut off");
        drop(ws);
        drop(d);

        let d = start_agy(unique_dir("agyrefuse"), "text,stop=refusal", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "hi").await;
        let frames = turn_frames(&mut ws, &agent).await;
        let events = stream_events(&frames, &agent);
        let kinds = event_kinds(&events);
        assert_eq!(kinds.last().unwrap(), "turn_failed", "{kinds:?}");
        assert_eq!(count(&kinds, "turn_completed"), 0, "{kinds:?}");
        assert!(events.last().unwrap()["error"].as_str().unwrap().to_lowercase().contains("refused"), "{events:?}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_empty_turn_goes_through_the_retry_path() {
        let d = start_agy(unique_dir("agyempty"), "text,empty", &[("PASEO_RETRY_MAX", "1"), ("PASEO_RETRY_BASE_SECS", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "do it").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let prompts = calls(&d.dir, "session/prompt");
        assert_eq!(prompts.len(), 2, "the prompt is sent again");
        assert_eq!(prompts[0]["params"]["prompt"], prompts[1]["params"]["prompt"]);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_late_notifications_after_turn_end_are_ignored() {
        let d = start_agy(unique_dir("agylate"), "text,late", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let text = assistant_text(&timeline(&mut ws, &agent).await);
        assert_eq!(text, "Hello", "{text}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_oversized_and_bad_lines_are_skipped() {
        let d = start_agy(unique_dir("agybad"), "bad_lines", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let text = assistant_text(&timeline(&mut ws, &agent).await);
        assert_eq!(text, "first-ok-after", "bad lines, a chunk with no content and the 9 MiB line are skipped; valid lines after them parse");
        let daemon_log = std::fs::read(d.dir.join("daemon.log")).unwrap();
        assert!(daemon_log.len() < 1 << 20 && !daemon_log.windows(64).any(|w| w == [b'X'; 64]), "the line is logged by length only ({} bytes of log)", daemon_log.len());
    }

    // ------------------------------------------------------------------
    // Permissions and the guard (AC 42-46, 59)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_permission_allow_and_deny() {
        let d = start_agy(unique_dir("agyperm"), "permission", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("a"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        assert_eq!(request["provider"], "antigravity", "{request}");
        assert!(permission_replies(&d.dir).is_empty(), "nothing is answered before the user does");
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(permission_replies(&d.dir).iter().map(chosen).collect::<Vec<_>>(), ["opt-allow"], "allow_once, never allow_always");
        let items = timeline(&mut ws, &agent).await;
        assert!(tool_rows(&items).iter().any(|i| i["callId"] == "call_p0" && i["status"] == "completed"), "{items:?}");

        let agent = new_agent(&mut ws, &d.dir.join("b"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "deny").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "a denial does not end the turn");
        assert_eq!(permission_replies(&d.dir).iter().map(chosen).collect::<Vec<_>>(), ["opt-allow", "opt-reject"]);
        let items = timeline(&mut ws, &agent).await;
        assert!(assistant_text(&items).contains("[deny]"), "{items:?}");
        assert!(tool_rows(&items).iter().any(|i| i["callId"] == "call_p0" && i["status"] == "failed"), "{items:?}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_bypass_auto_allows_and_guard_still_rejects() {
        let d = start_agy(unique_dir("agybypass"), "permission", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "bypassPermissions", "go").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert_eq!(stream_events(&frames, &agent).last().unwrap()["type"], "turn_completed");
        assert!(permission_requests(&frames, &agent).is_empty(), "bypass shows no prompt");
        assert_eq!(permission_replies(&d.dir).iter().map(chosen).collect::<Vec<_>>(), ["opt-allow"]);
        let modes: Vec<Value> = calls(&d.dir, "session/set_mode");
        assert_eq!(modes.last().unwrap()["params"]["modeId"], "default", "bypass is `default` plus auto-allow, never a launch flag");
        drop(ws);
        drop(d);

        // Secret spellings are rejected with no prompt in every mode.
        let d = start_agy(unique_dir("agysecret"), "permission_secret", &[("PASEO_LOG_CONSOLE_LEVEL", "debug")]);
        let gem = d.dir.join("userhome").join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&gem).unwrap();
        std::fs::write(gem.join("token"), "TOKEN-CONTENT-DO-NOT-LOG").unwrap();
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for (i, mode) in ["default", "bypassPermissions"].into_iter().enumerate() {
            let cwd = d.dir.join(format!("proj{i}"));
            std::fs::create_dir_all(&cwd).unwrap();
            std::os::unix::fs::symlink(gem.join("token"), cwd.join("tokenlink")).unwrap();
            let agent = new_agent(&mut ws, &cwd, mode, "go").await;
            let frames = turn_frames(&mut ws, &agent).await;
            assert!(permission_requests(&frames, &agent).is_empty(), "{mode}: no prompt for a secret");
            assert_eq!(stream_events(&frames, &agent).last().unwrap()["type"], "turn_completed", "{mode}");
            let items = timeline(&mut ws, &agent).await;
            assert!(tool_rows(&items).iter().filter(|r| r["status"] == "failed").count() >= 3, "{mode}: {items:?}");
        }
        let replies: Vec<String> = permission_replies(&d.dir).iter().map(chosen).collect();
        assert_eq!(replies, ["opt-reject"; 6], "absolute-relative, symlink and ~ forms, in both modes");
        let daemon_log = read(&d.dir, "daemon.log");
        assert!(!daemon_log.contains("TOKEN-CONTENT-DO-NOT-LOG"), "no file content in the log");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_bypass_tool_call_on_a_secret_cancels_and_fails_the_turn() {
        let d = start_agy(unique_dir("agytoolsecret"), "tool_secret", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "bypassPermissions", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains(".gemini/antigravity-cli"), "names the guarded path: {end}");
        assert_eq!(calls(&d.dir, "session/cancel").len(), 1);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_external_path_is_always_asked_outside_bypass() {
        let d = start_agy(unique_dir("agyexternal"), "permission_external", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for mode in ["default", "acceptEdits", "plan"] {
            let agent = new_agent(&mut ws, &d.dir.join(format!("p-{mode}")), mode, "go").await;
            for _ in 0..2 {
                let request = wait_for_permission(&mut ws, &agent).await;
                answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
            }
            assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "{mode}");
        }
        let agent = new_agent(&mut ws, &d.dir.join("p-bypass"), "bypassPermissions", "go").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert!(permission_requests(&frames, &agent).is_empty(), "bypass with a clean path auto-allows");
        let replies: Vec<String> = permission_replies(&d.dir).iter().map(chosen).collect();
        assert_eq!(replies, ["opt-allow"; 8]);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_permission_reply_failure_fails_the_turn_and_kills_the_group() {
        let d = start_agy(unique_dir("agypermfail"), "perm_reply_fails", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("could not answer a permission request"), "{end}");
        wait_until("group killed", || group_members(pgid).is_empty()).await;
        say(&mut ws, &agent, "again").await;
        wait_for_permission(&mut ws, &agent).await;
        assert_eq!(spawn_count(&d.dir), 2, "the next turn starts a new process");
        cancel(&mut ws, &agent).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_permission_timeout_cancels_the_turn() {
        let d = start_agy(unique_dir("agypermtimeout"), "perm_timeout", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        let id = request["id"].as_str().unwrap().to_string();
        let frames = turn_frames(&mut ws, &agent).await;
        let events = stream_events(&frames, &agent);
        assert_eq!(events.last().unwrap()["type"], "turn_canceled", "{events:?}");
        assert!(frames.iter().any(|m| m["type"] == "agent_permission_resolved" && m["payload"]["requestId"] == id.as_str()), "the app's prompt is cleared");
        assert_eq!(permission_replies(&d.dir).iter().map(chosen).collect::<Vec<_>>(), ["cancelled"]);
        assert_eq!(calls(&d.dir, "session/cancel").len(), 1);
        answer_permission(&mut ws, &agent, &id, "allow").await;
        let later = event_kinds(&stream_events(&drain_for(&mut ws, 1000).await, &agent));
        assert!(!later.iter().any(|k| k == "turn_failed" || k == "turn_completed"), "a late reply is ignored: {later:?}");
        say(&mut ws, &agent, "next").await;
        wait_for_permission(&mut ws, &agent).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_mode_change_mid_turn_applies_next_turn() {
        let d = start_agy(unique_dir("agymidturn"), "permission", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        set_mode(&mut ws, &agent, "bypassPermissions").await;
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        say(&mut ws, &agent, "second").await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert!(permission_requests(&frames, &agent).is_empty(), "the next turn runs in bypass");
        assert_eq!(permission_replies(&d.dir).iter().map(chosen).collect::<Vec<_>>(), ["opt-allow", "opt-allow"]);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_set_mode_is_sent_after_new_and_load_and_read_back() {
        let d = start_agy(unique_dir("agymodes3"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for (i, mode) in ["default", "acceptEdits", "plan", "bypassPermissions"].into_iter().enumerate() {
            chat(&mut ws, &d.dir.join(format!("w{i}")), mode, "hi").await;
        }
        let sent: Vec<String> = calls(&d.dir, "session/set_mode").iter().map(|r| r["params"]["modeId"].as_str().unwrap().to_string()).collect();
        assert_eq!(sent, ["default", "accept-edits", "plan", "default"]);
        drop(ws);
        drop(d);

        // agy reports its own default (allow-all): set_mode default is still sent, after new and after load, before the prompt.
        let d = start_agy(unique_dir("agyallowall"), "text,allow_all_default", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        let order = |dir: &Path| -> Vec<String> { log(dir).iter().filter_map(|r| r["method"].as_str().map(String::from)).filter(|m| m.starts_with("session/")).collect() };
        assert_eq!(order(&d.dir), ["session/new", "session/set_mode", "session/prompt"]);
        say(&mut ws, &agent, "same mode").await;
        end_of_turn(&mut ws, &agent).await;
        assert_eq!(calls(&d.dir, "session/set_mode").len(), 1, "unchanged mode on a loaded session: no second call");
        kill_the_child(&d.dir).await;
        say(&mut ws, &agent, "after restart").await;
        end_of_turn(&mut ws, &agent).await;
        assert_eq!(order(&d.dir)[4..], ["session/load", "session/set_mode", "session/prompt"]);
        drop(ws);
        drop(d);

        // A mode that will not move fails the turn naming both modes and sends no prompt.
        let d = start_agy(unique_dir("agystuck"), "text,allow_all_default,mode_stuck", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("allow-all") && error.contains("default"), "{error}");
        assert!(calls(&d.dir, "session/prompt").is_empty());
    }

    // ------------------------------------------------------------------
    // Cancel (AC 36, 37, 57, 63)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_cancel() {
        let d = start_agy(unique_dir("agycancel"), "cancel", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        wait_until("prompt sent", || calls(&d.dir, "session/prompt").len() == 1).await;
        cancel(&mut ws, &agent).await;
        let frames = turn_frames(&mut ws, &agent).await;
        let mut events = stream_events(&frames, &agent);
        events.extend(stream_events(&drain_for(&mut ws, 1500).await, &agent));
        let kinds = event_kinds(&events);
        assert_eq!(count(&kinds, "turn_canceled"), 1, "{kinds:?}");
        assert!(!kinds.iter().any(|k| k == "turn_completed" || k == "turn_failed"), "{kinds:?}");
        assert_eq!(calls(&d.dir, "session/cancel").len(), 1);
        assert!(notification_has_no_id(&calls(&d.dir, "session/cancel")[0]), "session/cancel is a notification");

        // Stop with nothing running: no request, no event, no error.
        let r = cancel(&mut ws, &agent).await;
        assert!(r["error"].is_null(), "{r}");
        let later = drain_for(&mut ws, 800).await;
        assert!(event_kinds(&stream_events(&later, &agent)).is_empty());
        assert_eq!(calls(&d.dir, "session/cancel").len(), 1);
    }

    fn notification_has_no_id(msg: &Value) -> bool {
        msg.get("id").is_none()
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_cancel_during_initialize() {
        let d = start_agy(unique_dir("agycancelinit"), "text,delay@initialize=5000", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        wait_until("process started", || spawn_count(&d.dir) == 1).await;
        let at = Instant::now();
        cancel(&mut ws, &agent).await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_canceled", "{end}");
        assert!(at.elapsed() < Duration::from_millis(1500), "{:?}", at.elapsed());
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(calls(&d.dir, "session/new").is_empty() && calls(&d.dir, "session/prompt").is_empty(), "no later request for a cancelled turn");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "the slot is free");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_cancel_during_version_gate() {
        let d = start_agy(unique_dir("agycancelver"), "text,delay@--version=30000", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        wait_until("version child started", || pid_in(&d.dir, "agy-version-pid").is_some()).await;
        let vpid = pid_in(&d.dir, "agy-version-pid").unwrap();
        let at = Instant::now();
        cancel(&mut ws, &agent).await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_canceled", "{end}");
        assert!(at.elapsed() < Duration::from_millis(1500), "{:?}", at.elapsed());
        wait_until_secs("the delayed --version child is gone", 3, || !alive(vpid)).await;
        assert!(calls(&d.dir, "initialize").is_empty() && spawn_count(&d.dir) == 0);
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_cancel_before_turn_started() {
        let d = start_agy(unique_dir("agycancelearly"), "text,delay@session/new=2000", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        cancel(&mut ws, &agent).await;
        let kinds = event_kinds(&stream_events(&drain_for(&mut ws, 5000).await, &agent));
        assert!(!kinds.iter().any(|k| k == "turn_completed" || k == "turn_failed"), "{kinds:?}");
        assert!(calls(&d.dir, "session/prompt").is_empty());
        let after = cancel(&mut ws, &agent).await;
        assert_ne!(after["agent"]["status"], "running", "the agent is idle: {after}");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "the slot is free");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_hung_cancel_frees_the_slot() {
        let d = start_agy(unique_dir("agyhung"), "hang", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        wait_until("prompt sent", || calls(&d.dir, "session/prompt").len() == 1).await;
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        cancel(&mut ws, &agent).await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_canceled", "{end}");
        wait_until("group killed", || group_members(pgid).is_empty()).await;
        say(&mut ws, &agent, "again").await;
        wait_until("second prompt on a new process", || calls(&d.dir, "session/prompt").len() == 2).await;
        assert_eq!(spawn_count(&d.dir), 2);
        cancel(&mut ws, &agent).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_hung_cancel_keeps_the_group_while_another_turn_runs() {
        let d = start_agy(unique_dir("agyhung2"), "hang_marked", &[("PASEO_ANTIGRAVITY_MAX_ACTIVE", "2")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let a = new_agent(&mut ws, &cwd, "default", "HANG").await;
        wait_until("A prompt", || calls(&d.dir, "session/prompt").len() == 1).await;
        let b = new_agent(&mut ws, &cwd, "default", "SLOW:b").await;
        wait_until("B prompt", || calls(&d.dir, "session/prompt").len() == 2).await;
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        cancel(&mut ws, &a).await;
        assert_eq!(end_of_turn(&mut ws, &a).await["type"], "turn_canceled");
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!group_members(pgid).is_empty(), "B is still running: the group stays");
        std::fs::write(d.dir.join("agy-release-b"), "x").unwrap();
        assert_eq!(end_of_turn(&mut ws, &b).await["type"], "turn_completed");
        wait_until_secs("group killed once no turn remains", 15, || group_members(pgid).is_empty()).await;
    }

    // ------------------------------------------------------------------
    // Stage timeouts, stall, exits (AC 12, 16, 53, 58, 61)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_stage_timeouts_fail_the_turn() {
        for method in ["initialize", "session/new", "session/set_model", "session/set_mode", "session/load"] {
            let d = start_agy(unique_dir("agystage"), &format!("text,silent@{method}"), &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            let cwd = d.dir.join("work");
            let (agent, end) = if method == "session/load" {
                let (agent, first) = chat(&mut ws, &cwd, "default", "t1").await;
                assert_eq!(first["type"], "turn_completed");
                kill_the_child(&d.dir).await;
                say(&mut ws, &agent, "t2").await;
                let end = end_of_turn(&mut ws, &agent).await;
                (agent, end)
            } else {
                let model = if method == "session/set_model" { "pro" } else { MODEL };
                let agent = new_agent_with(&mut ws, &cwd, "default", model, "t1").await;
                let end = end_of_turn(&mut ws, &agent).await;
                (agent, end)
            };
            assert_eq!(end["type"], "turn_failed", "{method}: {end}");
            assert!(end["error"].as_str().unwrap().contains(method), "{method}: {end}");
            let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
            wait_until("group killed", || group_members(pgid).is_empty()).await;
            let spawned = spawn_count(&d.dir);
            say(&mut ws, &agent, "t3").await;
            assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed", "{method}: next turn works");
            assert_eq!(spawn_count(&d.dir), spawned + 1, "{method}: a new process");
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_agent_processes_lists_the_pid() {
        let d = start_agy(unique_dir("agyprocs"), "hang", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        wait_until("prompt sent", || calls(&d.dir, "session/prompt").len() == 1).await;
        let procs = mcp_tool(&d, "agent_processes");
        let entry = &procs["antigravity"];
        assert_eq!(entry["pid"].as_i64(), pid_in(&d.dir, "antigravity-pid").map(i64::from), "{procs}");
        for field in ["rssMb", "threads"] {
            assert!(!entry[field].is_null(), "{field} in {entry}");
        }
        assert!(procs.to_string().contains("idle"), "idle time is listed: {procs}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_stall_warns_without_killing() {
        let d = start_agy(unique_dir("agystall"), "stall", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "go").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert_eq!(spawn_count(&d.dir), 1, "no kill");
        let items = timeline(&mut ws, &agent).await;
        assert_eq!(mentioning(&items, NOTICE_STALL).len(), 2, "one notice per silence, re-armed by the chunk in between: {items:?}");
        assert!(read(&d.dir, "daemon.log").to_lowercase().contains(NOTICE_STALL), "one warning in the log per stall");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_exit_during_turn() {
        let d = start_agy(unique_dir("agyexit"), "die,code=3", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("Antigravity exited") && error.contains("agent crashed") && !error.contains("out of memory"), "{error}");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_failed");
        assert_eq!(spawn_count(&d.dir), 2, "the next turn starts a new process");
        drop(ws);
        drop(d);

        // A permission pending when the child dies is cleared in the app.
        let d = start_agy(unique_dir("agyexitperm"), "permission,exit_on_ask", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let agent = new_agent(&mut ws, &d.dir.join("work"), "default", "go").await;
        let request = wait_for_permission(&mut ws, &agent).await;
        let frames = turn_frames(&mut ws, &agent).await;
        assert_eq!(stream_events(&frames, &agent).last().unwrap()["type"], "turn_failed");
        assert!(frames.iter().any(|m| m["type"] == "agent_permission_resolved" && m["payload"]["requestId"] == request["id"]), "{frames:?}");
        answer_permission(&mut ws, &agent, request["id"].as_str().unwrap(), "allow").await;
        assert!(event_kinds(&stream_events(&drain_for(&mut ws, 800).await, &agent)).is_empty(), "a late reply is ignored");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_exit_137_says_out_of_memory_and_hides_secrets() {
        let key = "AIzaSyFAKE-secret-0001";
        let d = start_agy(unique_dir("agy137"), "die", &[("GEMINI_API_KEY", key)]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let error = end["error"].as_str().unwrap();
        assert!(error.contains("Antigravity exited (137, probably out of memory)"), "{error}");
        assert!(error.contains("agent crashed"), "the tail is shown: {error}");
        for secret in [key, "sk-fake-bearer-9999"] {
            assert!(!error.contains(secret), "{error}");
            assert!(!read(&d.dir, "daemon.log").contains(secret));
            for tool in ["daemon_status", "agent_processes"] {
                assert!(!mcp_tool(&d, tool).to_string().contains(secret), "{tool}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_stdout_eof_is_treated_as_exit() {
        let d = start_agy(unique_dir("agydrop"), "drop", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        wait_until("group killed", || group_members(pgid).is_empty()).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_exit_once_recovers() {
        let d = start_agy(unique_dir("agyexitonce"), "text,exit_once", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "go").await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("boot failure"), "{end}");
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(spawn_count(&d.dir), 2);
    }

    // ------------------------------------------------------------------
    // Sessions, sign-in, routing, queue (AC 21, 22, 30-32, 38, 6, 19, 60)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_session_gone_starts_fresh_and_other_load_errors_fail() {
        let d = start_agy(unique_dir("agygone"), "text,load_err=-32002", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "agy-1").await;
        kill_the_child(&d.dir).await;
        say(&mut ws, &agent, "resume").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        assert_eq!(calls(&d.dir, "session/load").len(), 1);
        assert_eq!(calls(&d.dir, "session/new").len(), 2);
        wait_until("new id stored", || agent_record(&d.dir, &agent)["sessionId"] == "agy-2").await;
        assert_eq!(mentioning(&timeline(&mut ws, &agent).await, NOTICE_LOST).len(), 1, "one notice that the conversation was lost");
        drop(ws);
        drop(d);

        let d = start_agy(unique_dir("agyloaderr"), "text,load_err=-32603", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        wait_until("session saved", || agent_record(&d.dir, &agent)["sessionId"] == "agy-1").await;
        kill_the_child(&d.dir).await;
        let prompts = calls(&d.dir, "session/prompt").len();
        say(&mut ws, &agent, "resume").await;
        let end = end_of_turn(&mut ws, &agent).await;
        assert_eq!(end["type"], "turn_failed", "{end}");
        assert!(end["error"].as_str().unwrap().contains("session not found"), "{end}");
        assert_eq!(calls(&d.dir, "session/new").len(), 1, "no silent new session");
        assert_eq!(calls(&d.dir, "session/prompt").len(), prompts);
        assert_eq!(agent_record(&d.dir, &agent)["sessionId"], "agy-1", "the stored id is kept");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_load_replay_is_not_shown() {
        let d = start_agy(unique_dir("agyreplay"), "load_replay", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        kill_the_child(&d.dir).await;
        say(&mut ws, &agent, "again").await;
        assert_eq!(end_of_turn(&mut ws, &agent).await["type"], "turn_completed");
        tokio::time::sleep(Duration::from_millis(500)).await;
        let text = assistant_text(&timeline(&mut ws, &agent).await);
        assert_eq!(text, "HelloHello", "only updates during a prompt count, not before, between or after: {text}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_auth_failure_message() {
        for flags in ["auth_fail", "auth_init"] {
            let d = start_agy(unique_dir("agyauth"), flags, &[]);
            let mut ws = connect(d.port).await;
            hello(&mut ws, None).await;
            let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
            assert_eq!(end["type"], "turn_failed", "{flags}: {end}");
            let error = end["error"].as_str().unwrap();
            assert!(error.contains(SIGN_IN_HINT) && error.contains("GEMINI_API_KEY") && error.contains("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"), "{error}");
            assert!(!error.contains("ya29") && !read(&d.dir, "daemon.log").contains("ya29"), "error.data never leaks");
            assert!(calls(&d.dir, "authenticate").is_empty(), "feiyi invents no credential");
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_two_agents_one_process_route_by_session() {
        // Default: one slot, the second turn waits for the first.
        let d = start_agy(unique_dir("agytwo1"), "two_sessions", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let jobs = [("a", agy_config(&cwd, "default", MODEL), "one"), ("b", agy_config(&cwd, "default", MODEL), "two")];
        let done = run_many(&mut ws, &jobs).await;
        assert!(done.iter().all(|(_, _, e)| e["type"] == "turn_completed"), "{done:?}");
        let overlaps: Vec<u64> = outs(&d.dir, "overlap").iter().map(|o| o["n"].as_u64().unwrap()).collect();
        assert_eq!(overlaps, [1, 1], "the prompts never overlapped");
        drop(ws);
        drop(d);

        // MAX_ACTIVE=2: both run on one process, updates routed by session id, the unknown session ignored.
        let d = start_agy(unique_dir("agytwo2"), "two_sessions", &[("PASEO_ANTIGRAVITY_MAX_ACTIVE", "2")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let jobs = [("a", agy_config(&cwd, "default", MODEL), "one"), ("b", agy_config(&cwd, "default", MODEL), "two")];
        let done = run_many(&mut ws, &jobs).await;
        assert!(done.iter().all(|(_, _, e)| e["type"] == "turn_completed"), "{done:?}");
        assert_eq!(outs(&d.dir, "overlap")[0]["n"], 2);
        assert_eq!(spawn_count(&d.dir), 1);
        tokio::time::sleep(Duration::from_millis(300)).await;
        for (_, agent, _) in &done {
            wait_until("session stored", || agent_record(&d.dir, agent)["sessionId"].is_string()).await;
            let sid = agent_record(&d.dir, agent)["sessionId"].as_str().unwrap().to_string();
            let text = assistant_text(&timeline(&mut ws, agent).await);
            assert_eq!(text, format!("{sid}:1;{sid}:2;"), "{agent}");
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_max_active_n_queues_the_n_plus_first_turn() {
        let d = start_agy(unique_dir("agymax2"), "text", &[("PASEO_ANTIGRAVITY_MAX_ACTIVE", "2")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        let a = new_agent(&mut ws, &cwd, "default", "SLOW:a").await;
        let b = new_agent(&mut ws, &cwd, "default", "SLOW:b").await;
        wait_until("two prompts", || calls(&d.dir, "session/prompt").len() == 2).await;
        let c = new_agent(&mut ws, &cwd, "default", "third").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(calls(&d.dir, "session/prompt").len(), 2, "the third turn waits for a slot");
        std::fs::write(d.dir.join("agy-release-a"), "x").unwrap();
        wait_until("third prompt after one ended", || calls(&d.dir, "session/prompt").len() == 3).await;
        std::fs::write(d.dir.join("agy-release-b"), "x").unwrap();
        for agent in [&a, &b, &c] {
            wait_until("saved", || agent_record(&d.dir, agent)["sessionId"].is_string()).await;
        }
    }

    // ------------------------------------------------------------------
    // Lifecycle, queue and process groups (AC 10-16, 21, 22, 64)
    // ------------------------------------------------------------------

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_child_gets_agent_priority() {
        let d = start_agy(unique_dir("agyprio"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(read(&d.dir, "agy-nice").trim(), "10");
        let daemon_oom: i32 = std::fs::read_to_string(format!("/proc/{}/oom_score_adj", d.child.id())).unwrap().trim().parse().unwrap();
        let child_oom: i32 = read(&d.dir, "agy-oom").trim().parse().unwrap();
        assert_eq!(child_oom, (daemon_oom + 500).min(1000));
        let limit = read(&d.dir, "agy-fsize");
        assert!(limit.contains("2147483648") && !limit.contains("unlimited"), "{limit}");
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        assert_eq!(pgid, pid_in(&d.dir, "antigravity-pid").unwrap(), "its own process group");
        assert_ne!(pgid, unsafe { libc::getpgid(d.child.id() as i32) });
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_idle_child_is_stopped_and_idle_zero_keeps_it() {
        let idle = [("PASEO_ANTIGRAVITY_KEEP_WARM", "false"), ("PASEO_ANTIGRAVITY_IDLE_SECS", "1")];
        let d = start_agy(unique_dir("agyidle"), "text", &idle);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        let pid = pid_in(&d.dir, "antigravity-pid").unwrap();
        wait_until("idle child stopped", || !alive(pid)).await;
        drop(ws);
        drop(d);

        let never = [("PASEO_ANTIGRAVITY_KEEP_WARM", "false"), ("PASEO_ANTIGRAVITY_IDLE_SECS", "0")];
        let d = start_agy(unique_dir("agyidle0"), "text", &never);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        tokio::time::sleep(Duration::from_secs(6)).await;
        assert!(alive(pid_in(&d.dir, "antigravity-pid").unwrap()), "idle 0 means never reap");
        drop(ws);
        drop(d);

        let d = start_agy(unique_dir("agyidlebusy"), "hang", &idle);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        new_agent(&mut ws, &d.dir.join("work"), "default", "hi").await;
        wait_until("prompt sent", || calls(&d.dir, "session/prompt").len() == 1).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(alive(pid_in(&d.dir, "antigravity-pid").unwrap()), "a running turn keeps the process");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_takes_its_turn_in_the_one_cli_queue() {
        let dir = unique_dir("agyqueue");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_agy(dir, "text", &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "first").await;
        let jobs = [("job-agy", agy_config(&cwd, "default", MODEL), "second"), ("job-codex", json!({ "provider": "codex", "cwd": cwd.to_string_lossy(), "modeId": "full-access" }), "third")];
        let done = run_many(&mut ws, &jobs).await;
        let order: Vec<&str> = done.iter().map(|(l, _, _)| l.as_str()).collect();
        assert_eq!(order, ["job-agy", "job-codex"], "FIFO: {done:?}");
        assert!(done.iter().all(|(_, _, e)| e["type"] == "turn_completed"), "{done:?}");
        let saw = read(&d.dir, "saw");
        assert!(!saw.contains("=alive"), "two CLIs had a process at once: {saw}");
        assert_eq!(saw.lines().count(), 3, "{saw}");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_is_gone_before_the_next_cli_starts() {
        let dir = unique_dir("agygone");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_agy(dir, "text", &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "default", "hi").await;
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        assert!(group_members(pgid).len() >= 2, "leader and helper run");
        create_agent_with(&mut ws, json!({ "provider": "codex", "cwd": cwd.to_string_lossy(), "modeId": "full-access" }), "next").await;
        assert!(read(&d.dir, "saw").contains("codex: claude=gone antigravity=gone"), "{}", read(&d.dir, "saw"));
        assert!(group_members(pgid).is_empty(), "{:?}", group_members(pgid));
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_switch_waits_for_a_slow_stop() {
        let dir = unique_dir("agyslowterm");
        let (claude, codex) = wrappers(&dir);
        let env = [("PASEO_CLAUDE_BIN", claude.to_str().unwrap()), ("PASEO_CODEX_BIN", codex.to_str().unwrap())];
        let d = start_agy(dir, "text,slow_term", &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "default", "hi").await;
        create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "now claude").await;
        let saw = read(&d.dir, "saw");
        assert!(saw.contains("claude: antigravity=gone"), "Claude started while the slow group was still dying: {saw}");
    }

    async fn group_dies(how: &str, launcher: bool) {
        let idle = [("PASEO_ANTIGRAVITY_KEEP_WARM", "false"), ("PASEO_ANTIGRAVITY_IDLE_SECS", "1")];
        let extra: &[(&str, &str)] = if how == "idle" { &idle } else { &[] };
        let d = start_agy_with(unique_dir(&format!("agygrp{how}")), "text", launcher, extra);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let cwd = d.dir.join("work");
        chat(&mut ws, &cwd, "default", "hi").await;
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        let before = group_members(pgid).len();
        assert!(before >= if launcher { 3 } else { 2 }, "group members before: {before}");
        match how {
            "idle" => {}
            "switch" => {
                create_agent_with(&mut ws, json!({ "provider": "claude", "cwd": cwd.to_string_lossy(), "modeId": "bypassPermissions" }), "now claude").await;
            }
            _ => {
                signal(d.child.id() as i32, libc::SIGTERM);
                let mut d = d;
                wait_until("daemon exit", || matches!(d.child.try_wait(), Ok(Some(_)))).await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                assert!(group_members(pgid).is_empty(), "left behind at shutdown: {:?}", group_members(pgid));
                return;
            }
        }
        wait_until("whole group gone", || group_members(pgid).is_empty()).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_idle_reap() {
        group_dies("idle", false).await;
    }
    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_idle_reap_behind_a_launcher() {
        group_dies("idle", true).await;
    }
    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_switch_to_claude() {
        group_dies("switch", false).await;
    }
    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_switch_to_claude_behind_a_launcher() {
        group_dies("switch", true).await;
    }
    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_daemon_shutdown() {
        group_dies("shutdown", false).await;
    }
    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_group_dies_on_daemon_shutdown_behind_a_launcher() {
        group_dies("shutdown", true).await;
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_pid_file_sweep_kills_a_leftover_group() {
        struct KillGroup(i32);
        impl Drop for KillGroup {
            fn drop(&mut self) {
                unsafe { libc::killpg(self.0, libc::SIGKILL) };
            }
        }
        // A pid file naming something that is not `agy acp` is left alone.
        let dir = unique_dir("agystale1");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        let mut bystander = std::process::Command::new("sleep").arg("600").process_group(0).spawn().unwrap();
        let _guard = KillGroup(bystander.id() as i32);
        std::fs::write(dir.join("home").join(AGY_PID_FILE), format!("{}\n", bystander.id())).unwrap();
        let d = start_agy(dir, "text", &[]);
        assert!(bystander.try_wait().unwrap().is_none(), "an unrelated process was killed");
        drop(d);

        // A leftover `agy acp` and its helper are killed, and nothing attaches to it.
        let dir = unique_dir("agystale2");
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::create_dir_all(dir.join("stale")).unwrap();
        let stale = dir.join("stale").join("agy");
        write_script(&stale, &format!("#!/bin/sh\nsleep 600 &\necho $! > '{}'\nwait\n", dir.join("stale-grandchild").display()));
        let mut leader = std::process::Command::new(&stale).args(["acp", "--disable-telemetry"]).process_group(0).spawn().unwrap();
        let _guard = KillGroup(leader.id() as i32);
        wait_until("stale helper started", || pid_in(&dir, "stale-grandchild").is_some()).await;
        let grandchild = pid_in(&dir, "stale-grandchild").unwrap();
        std::fs::write(dir.join("home").join(AGY_PID_FILE), format!("{}\n", leader.id())).unwrap();
        let d = start_agy(dir, "text", &[]);
        wait_until("stale leader killed", || leader.try_wait().unwrap().is_some()).await;
        wait_until("stale helper killed", || !alive(grandchild)).await;
        assert_eq!(spawn_count(&d.dir), 0);
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_two_cwds_restart_the_process() {
        let d = start_agy(unique_dir("agycwds"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (a, b) = (d.dir.join("proj-a"), d.dir.join("proj-b"));
        chat(&mut ws, &a, "default", "one").await;
        let first = pid_in(&d.dir, "antigravity-pid").unwrap();
        let pgid = pid_in(&d.dir, "agy-pgid").unwrap();
        chat(&mut ws, &b, "default", "two").await;
        assert_eq!(spawn_count(&d.dir), 2, "the second chat's directory differs: restart between turns");
        assert_ne!(pid_in(&d.dir, "antigravity-pid").unwrap(), first);
        assert!(group_members(pgid).is_empty(), "the old group is gone");
        let cwds: Vec<PathBuf> = read(&d.dir, "agy-cwds").lines().map(PathBuf::from).collect();
        assert_eq!(cwds, [std::fs::canonicalize(&a).unwrap(), std::fs::canonicalize(&b).unwrap()]);
        let sent: Vec<String> = calls(&d.dir, "session/new").iter().map(|r| r["params"]["cwd"].as_str().unwrap().to_string()).collect();
        assert_eq!(sent.len(), 2);
        drop(ws);
        drop(d);

        // MAX_ACTIVE=2 with a turn running: no restart.
        let d = start_agy(unique_dir("agycwds2"), "text", &[("PASEO_ANTIGRAVITY_MAX_ACTIVE", "2")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (a, b) = (d.dir.join("proj-a"), d.dir.join("proj-b"));
        new_agent(&mut ws, &a, "default", "SLOW:a").await;
        wait_until("first prompt", || calls(&d.dir, "session/prompt").len() == 1).await;
        let (_, end) = chat(&mut ws, &b, "default", "two").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert_eq!(spawn_count(&d.dir), 1, "no restart while another turn runs");
        std::fs::write(d.dir.join("agy-release-a"), "x").unwrap();
    }

    // ------------------------------------------------------------------
    // Environment, secrets, files (AC 17, 18, 20, 50-52)
    // ------------------------------------------------------------------

    fn allowlisted(name: &str) -> bool {
        const EXACT: &[&str] = &[
            "PATH", "HOME", "LANG", "TERM", "TMPDIR", "USER", "SHELL", "HTTP_PROXY", "HTTPS_PROXY", "NO_PROXY", "http_proxy", "https_proxy", "no_proxy", "SSL_CERT_FILE", "SSL_CERT_DIR", "NODE_EXTRA_CA_CERTS",
            "CURL_CA_BUNDLE", "GH_TOKEN",
        ];
        EXACT.contains(&name) || name.starts_with("LC_") || name.starts_with("XDG_")
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_child_has_only_allowlisted_variables_and_the_log_has_no_secret() {
        let secrets = [
            ("PASEO_ZILONG_API_KEY", "dummy-zilong-key"),
            ("PASEO_LITE_MCP_TOKEN", "dummy-mcp-token"),
            ("CODEX_API_KEY", "dummy-codex-key"),
            ("ANTHROPIC_API_KEY", "dummy-anthropic-key"),
            ("OPENAI_API_KEY", "dummy-openai-key"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "dummy-oauth-token"),
            ("FEIYI_BACKUP_PASSPHRASE", "dummy-passphrase"),
        ];
        let passed = [("GEMINI_API_KEY", "AIzaSyFAKE-secret-0001"), ("AGY_CLI_FORCE_FILE_TOKEN_STORAGE", "1")];
        let kept = [("GH_TOKEN", "dummy-gh-token"), ("HTTPS_PROXY", "http://127.0.0.1:9"), ("LC_ALL", "C"), ("RANDOM_THING", "dummy-random"), ("PASEO_LOG_CONSOLE_LEVEL", "debug"), ("PASEO_ZILONG_MCP_URL", "http://127.0.0.1:9/mcp")];
        let mut env: Vec<(&str, &str)> = secrets.to_vec();
        env.extend(passed);
        env.extend(kept);
        let d = start_agy(unique_dir("agyenv"), "text", &env);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;

        for dump_name in ["agy-env-acp", "agy-env-version"] {
            let dump = read(&d.dir, dump_name);
            let child: HashMap<&str, &str> = dump.lines().filter_map(|l| l.split_once('=')).filter(|(k, _)| !["PWD", "OLDPWD", "SHLVL", "_"].contains(k)).collect();
            let mut expected: Vec<String> = std::env::vars().map(|(k, _)| k).chain(env.iter().map(|(k, _)| k.to_string())).filter(|k| allowlisted(k)).collect();
            expected.extend(["AGY_CLI_DISABLE_AUTO_UPDATE", "GEMINI_API_KEY", "AGY_CLI_FORCE_FILE_TOKEN_STORAGE"].map(String::from));
            expected.extend(["HOME", "XDG_CONFIG_HOME", "XDG_DATA_HOME", "XDG_RUNTIME_DIR"].map(String::from));
            expected.sort();
            expected.dedup();
            let mut got: Vec<String> = child.keys().map(|k| k.to_string()).collect();
            got.sort();
            assert_eq!(got, expected, "{dump_name}: the allowlist plus the named variables");
            assert_eq!(child["AGY_CLI_DISABLE_AUTO_UPDATE"], "true", "the literal true, not 1");
            assert_eq!(child["GH_TOKEN"], "dummy-gh-token");
        }

        let status = mcp_tool(&d, "daemon_status").to_string() + &mcp_tool(&d, "agent_processes").to_string();
        for (_, value) in secrets.iter().chain(passed.iter().take(1)) {
            assert!(!status.contains(value), "{value} in the status tools");
            assert!(!read(&d.dir, "daemon.log").contains(value), "{value} in the daemon log");
            for hit in files_containing(&d.dir.join("home"), value) {
                panic!("{value} written to {hit:?}");
            }
        }
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_env_passes_dbus_only_when_set() {
        let addr = "unix:path=/run/user/4242/bus";
        let d = start_agy(unique_dir("agydbus"), "text", &[("DBUS_SESSION_BUS_ADDRESS", addr)]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        for dump in ["agy-env-acp", "agy-env-version"] {
            assert!(read(&d.dir, dump).lines().any(|l| l == format!("DBUS_SESSION_BUS_ADDRESS={addr}")), "{dump}");
        }
        drop(ws);
        drop(d);
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            return; // the test runner itself has one; the absent half cannot be shown here
        }
        let d = start_agy(unique_dir("agydbus2"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert!(!read(&d.dir, "agy-env-acp").contains("DBUS_SESSION_BUS_ADDRESS") && !read(&d.dir, "agy-env-version").contains("DBUS_SESSION_BUS_ADDRESS"));
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_leaves_the_gemini_dir_untouched() {
        let dir = unique_dir("agygemini");
        let gem = dir.join("userhome").join(".gemini").join("antigravity-cli");
        std::fs::create_dir_all(&gem).unwrap();
        std::fs::write(gem.join("settings.json"), "{\"modelProvider\":\"gemini\"}").unwrap();
        std::fs::write(gem.join("token"), "dummy-token").unwrap();
        for f in [&gem.join("settings.json"), &gem.join("token"), &gem] {
            assert!(std::process::Command::new("touch").args(["-d", "2001-01-01 00:00:00"]).arg(f).status().unwrap().success());
        }
        let root_mtime = std::fs::metadata(&gem).unwrap().modified().unwrap();
        let before = tree_state(&gem);
        let mut d = start_agy(dir, "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        signal(d.child.id() as i32, libc::SIGTERM);
        wait_until("daemon exit", || matches!(d.child.try_wait(), Ok(Some(_)))).await;
        assert_eq!(tree_state(&gem), before, "files, sizes and mtimes");
        assert_eq!(std::fs::metadata(&gem).unwrap().modified().unwrap(), root_mtime, "no file created or deleted");
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_zilong_header_goes_only_through_session_json() {
        let key = "sk-zil-fakekey-0123456789";
        let url = "http://127.0.0.1:9/mcp";
        let d = start_agy(unique_dir("agymcp"), "text", &[("PASEO_ZILONG_MCP_URL", url), ("PASEO_ZILONG_API_KEY", key), ("PASEO_LOG_CONSOLE_LEVEL", "debug"), ("PASEO_DEBUG_MCP", "1")]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, _) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        kill_the_child(&d.dir).await;
        say(&mut ws, &agent, "again").await;
        end_of_turn(&mut ws, &agent).await;
        for frame in calls(&d.dir, "session/new").iter().chain(calls(&d.dir, "session/load").iter()) {
            let servers = frame["params"]["mcpServers"].as_array().unwrap_or_else(|| panic!("{frame}"));
            assert_eq!(servers.len(), 1, "zilong-router only, never the feiyi debug server: {frame}");
            assert_eq!((servers[0]["type"].as_str(), servers[0]["name"].as_str(), servers[0]["url"].as_str()), (Some("http"), Some("zilong-router"), Some(url)));
            assert_eq!(servers[0]["headers"], json!([{ "name": "Authorization", "value": format!("Bearer {key}") }]), "{frame}");
        }
        for name in ["agy-spawns", "agy-env-acp", "agy-env-version", "daemon.log"] {
            assert!(!read(&d.dir, name).contains(key), "{name} has the key");
        }
        assert!(files_containing(&d.dir.join("home"), key).is_empty(), "a file feiyi wrote has the key");
        for tool in ["daemon_status", "agent_processes"] {
            assert!(!mcp_tool(&d, tool).to_string().contains(key), "{tool}");
        }
        drop(ws);
        drop(d);

        // No HTTP MCP capability: skipped, empty list, still starts.
        let d = start_agy(unique_dir("agymcp2"), "text,nohttp", &[("PASEO_ZILONG_MCP_URL", url), ("PASEO_ZILONG_API_KEY", key)]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (_, end) = chat(&mut ws, &d.dir.join("work"), "default", "hi").await;
        assert_eq!(end["type"], "turn_completed", "{end}");
        assert_eq!(calls(&d.dir, "session/new")[0]["params"]["mcpServers"], json!([]));
        assert!(!read(&d.dir, "daemon.log").contains(key));
    }

    #[tokio::test]
    #[ignore = "test-first"]
    async fn antigravity_unicode_spaces_and_hash_in_a_directory_arrive_intact() {
        let d = start_agy(unique_dir("agyunicode"), "text", &[]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        for name in ["caf\u{e9} dir", "\u{65e5}\u{672c}\u{8a9e}", "emoji-\u{1f600}", "a b#c&d%41"] {
            let cwd = d.dir.join(name);
            let (_, end) = chat(&mut ws, &cwd, "default", "hi").await;
            assert_eq!(end["type"], "turn_completed", "{name}: {end}");
            let want = std::fs::canonicalize(&cwd).unwrap().to_string_lossy().into_owned();
            let seen = calls(&d.dir, "session/new").iter().any(|r| r["params"]["cwd"] == want.as_str() || r["params"]["cwd"] == cwd.to_string_lossy().as_ref());
            assert!(seen, "{name}: no session/new carried the directory unchanged");
        }
    }

    /// Hand-run against a real install:
    ///   AGY_REAL_BIN=/path/agy cargo test --test e2e -- --ignored antigravity_real_binary --nocapture
    /// Prints the daemon's view of one turn for comparison with the fake (plan section 12).
    #[tokio::test]
    #[ignore = "needs a real agy >= 1.5.1 and a signed-in account; run by hand"]
    async fn antigravity_real_binary() {
        let bin = std::env::var("AGY_REAL_BIN").expect("AGY_REAL_BIN");
        let home = std::env::var("HOME").unwrap();
        let d = start_with(unique_dir("agyreal"), None, "ok", &[("PASEO_ANTIGRAVITY_BIN", bin.as_str()), ("HOME", home.as_str())]);
        let mut ws = connect(d.port).await;
        hello(&mut ws, None).await;
        let (agent, end) = chat(&mut ws, &d.dir.join("work"), "default", "Say hello in one word.").await;
        println!("end: {end}\ntimeline: {:?}", timeline(&mut ws, &agent).await);
        println!("agent_processes: {}", mcp_tool(&d, "agent_processes"));
    }
}
